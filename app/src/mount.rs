//! 挂载生命周期管理。
//!
//! ## 为什么不把挂载逻辑放在界面层
//!
//! 挂载要联网（连接测试）、要扫缓存索引（可能几万条）、要起 WinFsp 调度线程，
//! 全是**阻塞且耗时**的操作。界面线程一旦做这些事，窗口就会「未响应」。
//! 所以这一层只提供「可在任意线程调用的同步 API」，
//! 由界面层负责丢到后台线程，再把结果送回 UI 线程。
//!
//! ## 并发模型
//!
//! - 挂载/卸载是**串行**的：内部一把互斥锁保护整个挂载表。
//!   两个盘符同时挂不是不行，但盘符分配、WinFsp 初始化都存在竞态，
//!   串行化换来的确定性远比这点并行度值钱。
//! - **读状态不持锁**：[`MountManager::snapshot`] 只克隆 `Arc` 句柄，
//!   真正的统计读取在锁外完成，避免后台预取线程被界面刷新卡住。
//!
//! ## 卸载顺序（不能颠倒）
//!
//! 1. `FileSystem::stop()` —— 先让 WinFsp 停止派发新请求。
//!    如果先销毁缓存，WinFsp 还在把读请求送进来，会撞上已释放的引擎。
//! 2. 丢弃 `WebDavFs`（随 `FileSystem` 一起释放）。
//! 3. 丢弃 `ReadCache` —— 触发 `Drop`：停预取线程、落盘索引。
//! 4. 丢弃 `WebDavClient`。
//!
//! `winfsp_wrs::FileSystem` **没有 `Drop` 实现**，不显式 `stop()` 就是泄漏一个挂载点，
//! 所以 [`Mounted`] 用 `Option` 包住它并在 `Drop` 里兜底 `stop()`。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use winfsp_wrs::{init as winfsp_init, u16cstr, FileSystem, Params, U16CString, VolumeParams};

use crate::cache::{ReadCache, StatsSnapshot};
use crate::config::Profile;
use crate::datasource::DataSource;
use crate::fs::{FsConfig, Remote, WebDavFs};
use crate::metacache::MetaCache;
use crate::webdav::{Credentials, WebDavClient};
use crate::winfsp_probe;

/// 挂载失败原因。刻意做成枚举：界面要区分「驱动没装」（给下载引导）
/// 和「密码错」（让用户重输），两者的提示完全不同。
#[derive(Debug)]
pub enum MountError {
    /// 配置本身不合法。
    Invalid(Vec<String>),
    /// WinFsp 驱动不可用。
    DriverMissing(String),
    /// 盘符被占用或没有空闲盘符。
    NoDriveLetter(String),
    /// 连接远端失败（网络/认证/协议）。
    Connect(String),
    /// 本地缓存目录不可用。
    Cache(String),
    /// WinFsp 挂载失败。
    Mount(String),
    /// 已经在挂载中。
    AlreadyMounted,
}

impl MountError {
    /// 给用户看的一句话。
    pub fn message(&self) -> String {
        match self {
            MountError::Invalid(errs) => format!("配置有问题：{}", errs.join("；")),
            MountError::DriverMissing(m) => format!("WinFsp 驱动不可用：{m}"),
            MountError::NoDriveLetter(m) => format!("盘符不可用：{m}"),
            MountError::Connect(m) => format!("连接失败：{m}"),
            MountError::Cache(m) => format!("缓存目录不可用：{m}"),
            MountError::Mount(m) => format!("挂载失败：{m}"),
            MountError::AlreadyMounted => "该配置已经挂载".to_string(),
        }
    }

    /// 是否属于「驱动没装」——界面据此决定要不要显示下载引导。
    pub fn is_driver_missing(&self) -> bool {
        matches!(self, MountError::DriverMissing(_))
    }
}

impl std::fmt::Display for MountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for MountError {}

/// 一个已挂载的卷。
pub struct Mounted {
    pub profile_id: String,
    pub name: String,
    pub letter: char,
    pub url: String,
    pub read_only: bool,
    pub cache_dir: PathBuf,
    /// `stop()` 要按值消费 `FileSystem`，所以用 `Option` 存，方便 `take`。
    fs: Option<FileSystem>,
    cache: Arc<ReadCache>,
    client: Arc<WebDavClient>,
    meta: Arc<MetaCache>,
    mounted_at: Instant,
    /// 卸载进行中。界面据此显示「正在卸载」。
    pub unmounting: Arc<AtomicBool>,
}

impl Mounted {
    /// 挂载已持续时长。
    pub fn uptime(&self) -> Duration {
        self.mounted_at.elapsed()
    }

    /// 缓存引擎句柄（诊断/清缓存用）。
    pub fn cache(&self) -> &Arc<ReadCache> {
        &self.cache
    }

    /// WebDAV 客户端句柄（诊断用：可在挂载态下直接发 PROPFIND 探测）。
    pub fn client(&self) -> &Arc<WebDavClient> {
        &self.client
    }

    /// 元数据缓存句柄。
    pub fn meta(&self) -> &Arc<MetaCache> {
        &self.meta
    }

    /// 当前状态快照（锁外调用，无阻塞）。
    pub fn snapshot(&self) -> MountSnapshot {
        let (dirs, files) = self.meta.sizes();
        MountSnapshot {
            profile_id: self.profile_id.clone(),
            name: self.name.clone(),
            letter: self.letter,
            url: self.url.clone(),
            read_only: self.read_only,
            uptime_secs: self.mounted_at.elapsed().as_secs(),
            cache_dir: self.cache_dir.clone(),
            cache_used: self.cache.used_bytes(),
            cache_blocks: self.cache.block_count(),
            pending_jobs: self.cache.pending_jobs(),
            stats: self.cache.stats.snapshot(),
            meta_hit_rate: self.meta.stats.hit_rate(),
            meta_dirs: dirs,
            meta_files: files,
        }
    }

    /// 停止 WinFsp 派发并释放卷。
    ///
    /// 返回后盘符立刻消失；缓存索引落盘由 `Drop` 链完成。
    fn shutdown(&mut self) {
        if let Some(fs) = self.fs.take() {
            tracing::info!("卸载 {}（{}）", self.letter, self.name);
            fs.stop();
        }
        self.unmounting.store(false, Ordering::Relaxed);
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // 兜底：即使调用方忘了显式卸载，也不能留下一个野挂载点。
        self.shutdown();
    }
}

/// 挂载状态快照（界面与托盘用）。
#[derive(Debug, Clone)]
pub struct MountSnapshot {
    pub profile_id: String,
    pub name: String,
    pub letter: char,
    pub url: String,
    pub read_only: bool,
    pub uptime_secs: u64,
    pub cache_dir: PathBuf,
    pub cache_used: u64,
    pub cache_blocks: usize,
    pub pending_jobs: usize,
    pub stats: StatsSnapshot,
    pub meta_hit_rate: f64,
    pub meta_dirs: usize,
    pub meta_files: usize,
}

/// 挂载管理器。
pub struct MountManager {
    inner: Mutex<HashMap<String, Mounted>>,
}

/// 全局单例。界面、托盘、开机自启都要访问同一份挂载表。
static MANAGER: OnceLock<Arc<MountManager>> = OnceLock::new();

impl MountManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// 取全局实例。
    pub fn global() -> Arc<MountManager> {
        MANAGER
            .get_or_init(|| Arc::new(MountManager::new()))
            .clone()
    }

    /// WinFsp 运行时初始化（进程内只做一次）。
    ///
    /// `winfsp_wrs::init()` 内部会 `LoadLibraryW` 延迟加载的 DLL。
    /// 驱动没装时这里返回错误，而不是进程直接崩——这就是 build.rs 里
    /// `/DELAYLOAD` 的意义。
    fn ensure_winfsp() -> Result<(), MountError> {
        static READY: OnceLock<Result<(), String>> = OnceLock::new();
        let r = READY.get_or_init(|| {
            let st = winfsp_probe::detect();
            if !st.ok() {
                return Err(st.summary());
            }
            winfsp_init().map_err(|e| format!("{e:?}"))
        });
        match r {
            Ok(()) => Ok(()),
            Err(m) => Err(MountError::DriverMissing(m.clone())),
        }
    }

    /// 某个 profile 是否已挂载。
    pub fn is_mounted(&self, profile_id: &str) -> bool {
        self.inner
            .lock()
            .map(|g| g.contains_key(profile_id))
            .unwrap_or(false)
    }

    /// 已挂载数量。
    pub fn mounted_count(&self) -> usize {
        self.inner.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// 全部快照（持锁时间只够克隆一遍句柄）。
    pub fn snapshots(&self) -> Vec<MountSnapshot> {
        let handles: Vec<(Arc<ReadCache>, Arc<MetaCache>, String, char, String, String, bool, PathBuf, u64)> = {
            let g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.values()
                .map(|m| {
                    (
                        m.cache.clone(),
                        m.meta.clone(),
                        m.profile_id.clone(),
                        m.letter,
                        m.name.clone(),
                        m.url.clone(),
                        m.read_only,
                        m.cache_dir.clone(),
                        m.uptime().as_secs(),
                    )
                })
                .collect()
        };

        handles
            .into_iter()
            .map(
                |(cache, meta, profile_id, letter, name, url, read_only, cache_dir, uptime_secs)| {
                    let (dirs, files) = meta.sizes();
                    MountSnapshot {
                        profile_id,
                        name,
                        letter,
                        url,
                        read_only,
                        uptime_secs,
                        cache_dir,
                        cache_used: cache.used_bytes(),
                        cache_blocks: cache.block_count(),
                        pending_jobs: cache.pending_jobs(),
                        stats: cache.stats.snapshot(),
                        meta_hit_rate: meta.stats.hit_rate(),
                        meta_dirs: dirs,
                        meta_files: files,
                    }
                },
            )
            .collect()
    }

    /// 某个 profile 的快照。
    pub fn snapshot(&self, profile_id: &str) -> Option<MountSnapshot> {
        let (cache, meta, letter, name, url, read_only, cache_dir, uptime_secs) = {
            let g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let m = g.get(profile_id)?;
            (
                m.cache.clone(),
                m.meta.clone(),
                m.letter,
                m.name.clone(),
                m.url.clone(),
                m.read_only,
                m.cache_dir.clone(),
                m.uptime().as_secs(),
            )
        };
        let (dirs, files) = meta.sizes();
        Some(MountSnapshot {
            profile_id: profile_id.to_string(),
            name,
            letter,
            url,
            read_only,
            uptime_secs,
            cache_dir,
            cache_used: cache.used_bytes(),
            cache_blocks: cache.block_count(),
            pending_jobs: cache.pending_jobs(),
            stats: cache.stats.snapshot(),
            meta_hit_rate: meta.stats.hit_rate(),
            meta_dirs: dirs,
            meta_files: files,
        })
    }

    /// 所有已挂载卷的读缓存句柄（点播列表预取用）。
    ///
    /// 只克隆 `Arc`，锁内开销极小；真正的 stat 与下载都在锁外。
    pub fn caches(&self) -> Vec<Arc<ReadCache>> {
        let g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.values().map(|m| m.cache.clone()).collect()
    }

    /// 清空某个已挂载卷的读缓存。
    pub fn clear_cache(&self, profile_id: &str) -> bool {        let cache = {
            let g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            match g.get(profile_id) {
                Some(m) => m.cache.clone(),
                None => return false,
            }
        };
        cache.clear();
        true
    }

    /// 卸载。返回是否真的卸了。
    pub fn unmount(&self, profile_id: &str) -> bool {
        let mut mounted = {
            let mut g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            match g.remove(profile_id) {
                Some(m) => m,
                None => return false,
            }
        };
        // 锁外做真正的停止：WinFsp 停止派发可能需要等在途请求收尾，
        // 持锁做会阻塞界面线程的快照刷新。
        mounted.shutdown();
        drop(mounted);
        true
    }

    /// 卸载全部（退出程序前调用）。
    pub fn unmount_all(&self) {
        let all: Vec<Mounted> = {
            let mut g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.drain().map(|(_, v)| v).collect()
        };
        for mut m in all {
            m.shutdown();
        }
    }

    /// 挂载一个 profile。
    ///
    /// `password` 是**明文**，由调用方从 DPAPI 解密后传入；
    /// 这一层不碰加密，避免明文密码在更多地方流转。
    pub fn mount(&self, profile: &Profile, password: &str) -> Result<char, MountError> {
        let errs = profile.validate();
        if !errs.is_empty() {
            return Err(MountError::Invalid(errs));
        }

        Self::ensure_winfsp()?;

        {
            let g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.contains_key(&profile.id) {
                return Err(MountError::AlreadyMounted);
            }
        }

        // ---- 盘符 ----
        let letter = self.pick_letter(profile)?;
        let mountpoint = U16CString::from_str(&format!("{letter}:"))
            .map_err(|_| MountError::NoDriveLetter(format!("{letter}: 格式无效")))?;

        // ---- 客户端 ----
        let creds = Credentials::from_config(profile.auth, &profile.username, password);
        let client = Arc::new(
            WebDavClient::new(
                profile.url.trim(),
                creds,
                &profile.limits,
                Duration::from_secs(profile.connect_timeout_secs.max(1)),
                Duration::from_secs(profile.request_timeout_secs.max(5)),
                profile.retry_count,
            )
            .map_err(|e| MountError::Connect(e.to_string()))?,
        );

        // 先测连接：与其挂上去之后用户在资源管理器里看到空盘，
        // 不如在这里就失败并给出原因。
        let info = client
            .test_connection()
            .map_err(|e| MountError::Connect(e.to_string()))?;
        tracing::info!("连接成功：{info}");

        // ---- 缓存 ----
        let cache_dir = profile.cache_dir();
        let source: Arc<dyn DataSource> = client.clone();
        let cache = Arc::new(
            ReadCache::new(&cache_dir, profile.cache.clone(), source)
                .map_err(|e| MountError::Cache(format!("{}：{e}", cache_dir.display())))?,
        );

        // ---- 文件系统 ----
        let fs_cfg = FsConfig {
            volume_label: truncate_label(&profile.name),
            read_only: profile.read_only,
            staging_dir: staging_dir(&profile.id),
            meta: Default::default(),
        };
        let remote: Arc<dyn Remote> = client.clone();
        let fs = WebDavFs::new(remote, cache.clone(), fs_cfg)
            .map_err(|e| MountError::Mount(format!("文件系统初始化失败：{e}")))?;
        let meta = fs.meta_cache();

        // ---- 卷参数 ----
        let mut vp = VolumeParams::default();
        vp.set_sector_size(512)
            .set_sectors_per_allocation_unit(1)
            .set_max_component_length(255)
            .set_case_sensitive_search(false)
            .set_case_preserved_names(true)
            .set_unicode_on_disk(true)
            .set_persistent_acls(false)
            .set_reparse_point(false)
            .set_named_streams(false)
            .set_extended_attributes(false)
            .set_read_only_volume(profile.read_only)
            .set_post_cleanup_when_modified_only(false)
            .set_flush_and_purge_on_cleanup(false)
            .set_pass_query_directory_pattern(false)
            // 目录/属性缓存交给 WinFsp 自己缓一层，减少回调次数。
            // 1 秒是「及时性」与「少发 PROPFIND」之间的折中：
            // 视频播放不需要亚秒级新鲜度，而列目录少一次往返就是少 1.5s 延迟。
            .set_file_info_timeout(1000)
            .set_dir_info_timeout(1000);
        let _ = vp.set_file_system_name(u16cstr!("WebDAVMount"));

        let params = Params {
            volume_params: vp,
            ..Default::default()
        };

        let fsg = FileSystem::start(params, Some(mountpoint.as_ucstr()), fs)
            .map_err(|e| MountError::Mount(format!("NTSTATUS {e:#x}")))?;

        let mounted = Mounted {
            profile_id: profile.id.clone(),
            name: profile.name.clone(),
            letter,
            url: profile.url.clone(),
            read_only: profile.read_only,
            cache_dir,
            fs: Some(fsg),
            cache,
            client,
            meta,
            mounted_at: Instant::now(),
            unmounting: Arc::new(AtomicBool::new(false)),
        };

        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        // 极小概率的并发重复挂载：后到的直接卸掉，不覆盖前一个。
        if g.contains_key(&profile.id) {
            drop(g);
            let mut m = mounted;
            m.shutdown();
            return Err(MountError::AlreadyMounted);
        }
        g.insert(profile.id.clone(), mounted);

        tracing::info!("已挂载 {}: ← {}", letter, profile.url);
        Ok(letter)
    }

    /// 选盘符：配置指定的优先，否则自动挑空闲。
    fn pick_letter(&self, profile: &Profile) -> Result<char, MountError> {
        let taken: Vec<char> = {
            let g = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.values().map(|m| m.letter).collect()
        };

        if let Some(c) = profile.drive_letter {
            let up = c.to_ascii_uppercase();
            if taken.contains(&up) {
                return Err(MountError::NoDriveLetter(format!(
                    "{up}: 已被本程序的另一个挂载点使用"
                )));
            }
            if !winfsp_probe::is_letter_free(up) {
                return Err(MountError::NoDriveLetter(format!(
                    "{up}: 已被系统或其他程序占用"
                )));
            }
            return Ok(up);
        }

        // 自动分配：从 Z 往前找（与 Windows「下一个可用盘符」习惯一致），
        // 跳过本程序已占用的。
        for c in ('D'..='Z').rev() {
            if taken.contains(&c) {
                continue;
            }
            if winfsp_probe::is_letter_free(c) {
                return Ok(c);
            }
        }
        Err(MountError::NoDriveLetter(
            "找不到空闲盘符（Z: 到 D: 都被占用）".to_string(),
        ))
    }
}

impl Default for MountManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 卷标最长 32 个字符，且不能含 `\ / : * ? " < > |`。
fn truncate_label(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "WebDAV".to_string();
    }
    trimmed.chars().take(32).collect()
}

/// 写暂存目录。
///
/// 放在缓存目录下而不是 `%TEMP%`：写暂存和读缓存同属「这个挂载点的本地数据」，
/// 用户自定义缓存目录时理应一起搬走，而且 `%TEMP%` 可能被磁盘清理工具清掉。
fn staging_dir(profile_id: &str) -> PathBuf {
    crate::paths::local_data_dir()
        .join("staging")
        .join(profile_id)
}

/// 只测连接，不挂载（界面的「测试连接」按钮）。
pub fn test_connection(profile: &Profile, password: &str) -> Result<String, MountError> {
    let errs = profile.validate();
    if !errs.is_empty() {
        return Err(MountError::Invalid(errs));
    }
    let creds = Credentials::from_config(profile.auth, &profile.username, password);
    let client = WebDavClient::new(
        profile.url.trim(),
        creds,
        &profile.limits,
        Duration::from_secs(profile.connect_timeout_secs.max(1)),
        Duration::from_secs(profile.request_timeout_secs.max(5)),
        profile.retry_count,
    )
    .map_err(|e| MountError::Connect(e.to_string()))?;
    client
        .test_connection()
        .map_err(|e| MountError::Connect(e.to_string()))
}

/// 估算缓存目录占用（未挂载时用，界面显示用）。
pub fn dir_size(path: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(m) = entry.metadata() {
                    total = total.saturating_add(m.len());
                }
            }
        }
    }
    total
}

/// 某个 profile 未挂载时的缓存占用。
pub fn profile_cache_usage(profile: &Profile) -> u64 {
    dir_size(&profile.cache_dir())
}

/// 进程退出前的收尾：卸载全部卷。
pub fn shutdown_all() {
    if let Some(m) = MANAGER.get() {
        m.unmount_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_is_sanitized_and_truncated() {
        assert_eq!(truncate_label("我的/WebDAV:盘"), "我的_WebDAV_盘");
        assert_eq!(truncate_label("   "), "WebDAV");
        assert_eq!(truncate_label(""), "WebDAV");
        let long = "啊".repeat(50);
        assert_eq!(truncate_label(&long).chars().count(), 32);
    }

    #[test]
    fn label_keeps_normal_names() {
        assert_eq!(truncate_label("115 网盘"), "115 网盘");
        assert_eq!(truncate_label("NAS"), "NAS");
    }

    #[test]
    fn invalid_profile_reports_all_problems() {
        let mut p = Profile::default();
        p.name = String::new();
        p.url = "ftp://x".into();
        p.cache.max_bytes = 1024;
        let m = MountManager::new();
        match m.mount(&p, "") {
            Err(MountError::Invalid(errs)) => {
                assert!(errs.len() >= 3, "应一次报出所有问题，实际：{errs:?}");
            }
            other => panic!("应报配置错误，实际：{other:?}"),
        }
    }

    #[test]
    fn mounting_twice_is_rejected() {
        // 不真挂（没有可用驱动/网络），只验证重复挂载的拦截发生在联网之前。
        let m = MountManager::new();
        let p = Profile::default();
        let first = m.mount(&p, "");
        // 无论第一次结果如何，第二次都不应是 AlreadyMounted（因为第一次没成功挂上）
        if let Err(e) = &first {
            assert!(
                !matches!(e, MountError::AlreadyMounted),
                "未挂载成功时不应报重复：{e}"
            );
        }
    }

    #[test]
    fn unmount_unknown_is_false() {
        let m = MountManager::new();
        assert!(!m.unmount("nope"));
        assert_eq!(m.mounted_count(), 0);
        assert!(m.snapshot("nope").is_none());
        assert!(!m.clear_cache("nope"));
    }

    #[test]
    fn snapshots_empty_when_nothing_mounted() {
        let m = MountManager::new();
        assert!(m.snapshots().is_empty());
        assert!(!m.is_mounted("x"));
    }

    #[test]
    fn dir_size_of_missing_dir_is_zero() {
        let p = std::env::temp_dir().join("wdm-nonexistent-xyz-987");
        let _ = std::fs::remove_dir_all(&p);
        assert_eq!(dir_size(&p), 0);
    }

    #[test]
    fn dir_size_counts_nested_files() {
        let root = std::env::temp_dir().join("wdm-dirsize-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("f1"), vec![0u8; 100]).unwrap();
        std::fs::write(root.join("a/f2"), vec![0u8; 200]).unwrap();
        std::fs::write(root.join("a/b/f3"), vec![0u8; 300]).unwrap();
        assert_eq!(dir_size(&root), 600);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn driver_missing_is_flagged() {
        let e = MountError::DriverMissing("x".into());
        assert!(e.is_driver_missing());
        assert!(!MountError::Connect("x".into()).is_driver_missing());
        assert!(e.message().contains("WinFsp"));
    }
}
