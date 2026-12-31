//! 配置模型与持久化。
//!
//! ## 存储位置
//!
//! - 配置：`%APPDATA%\WebDAVMount\config.json`
//! - 密码：**不落明文**，用 DPAPI 加密后以 base64 存在配置里（见 [`crate::dpapi`]）
//!
//! ## 设计取舍
//!
//! - 用 JSON 而不是 TOML：配置文件里有嵌套结构且未来可能加数组，JSON 更直白；
//!   而且手写改动后 TOML 容易因为缩进/引号出错，JSON 出错时 `serde_json` 的
//!   报错位置也更准。
//! - 每个挂载点是一个 [`Profile`]，可以有多份（多配置管理需求）。
//! - 盘符用 `Option<char>`：`None` 表示「自动挑一个空闲盘符」，避免用户
//!   手动填错或与已有盘符撞车。
//!
//! ## 原子写入
//!
//! 配置写入走「临时文件 + 重命名」，避免写到一半进程被杀导致配置损坏。
//! Windows 上 `std::fs::rename` 对已存在的目标会失败，所以先尝试 `rename`，
//! 失败时退回 `remove_file` + `rename` 的两步走（两步之间仍有极小窗口，
//! 但配置本身还有 `.bak` 兜底）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 配置文件的格式版本。结构发生不兼容变化时递增，迁移逻辑据此判断。
pub const CONFIG_VERSION: u32 = 1;

/// 一个挂载点的完整配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    /// 稳定标识，用于目录命名（缓存目录按 id 隔离）与引用，不随改名变化。
    pub id: String,

    /// 显示名，用户可随意改。
    pub name: String,

    /// WebDAV 服务地址，例如 `http://192.168.1.10:8080/dav`。
    pub url: String,

    /// 用户名。空字符串表示匿名。
    #[serde(default)]
    pub username: String,

    /// DPAPI 加密后的密码（base64）。空字符串表示无密码。
    ///
    /// 这里**绝不能**存明文。加密/解密在 [`crate::dpapi`]。
    #[serde(default)]
    pub password_encrypted: String,

    /// 认证方式。
    #[serde(default)]
    pub auth: AuthKind,

    /// 挂载盘符（单个大写字母，不含冒号）。`None` 表示自动分配空闲盘符。
    #[serde(default)]
    pub drive_letter: Option<char>,

    /// 该挂载点是否随开机自启自动挂载。
    #[serde(default)]
    pub auto_mount: bool,

    /// 只读挂载。开启后所有写操作（创建/写入/删除/重命名）直接拒绝。
    #[serde(default = "default_true")]
    pub read_only: bool,

    /// 缓存设置。
    #[serde(default)]
    pub cache: CacheConfig,

    /// 传输限制。
    #[serde(default)]
    pub limits: LimitsConfig,

    /// 连接超时（秒）。
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,

    /// 单次请求超时（秒）。视频文件很大，读超时不能太小。
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,

    /// 失败重试次数。
    #[serde(default = "default_retries")]
    pub retry_count: u32,
}

/// 认证方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    /// HTTP Basic。绝大多数自建 WebDAV（Nextcloud 之外的）都用这个。
    #[default]
    Basic,
    /// HTTP Digest。少数老服务（如某些 NAS）用。
    Digest,
    /// 不认证。
    None,
}

/// 缓存设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// 缓存目录。空字符串表示用默认目录
    /// `%LOCALAPPDATA%\WebDAVMount\cache\<profile-id>`。
    ///
    /// 用户明确要求「缓存目录自定义」，所以这里必须是可填的路径。
    #[serde(default)]
    pub dir: String,

    /// 缓存上限（字节）。超出后按 LRU 淘汰。
    #[serde(default = "default_cache_size")]
    pub max_bytes: u64,

    /// 缓存块大小（字节）。视频读取按块取，块太小时请求数多，太大时浪费带宽。
    #[serde(default = "default_block_size")]
    pub block_size: u32,

    /// 顺序读预取块数。检测到连续顺序读时提前往后拉多少块。
    ///
    /// 这是「视频播放不卡」的第一道保障。
    #[serde(default = "default_read_ahead")]
    pub read_ahead_blocks: u32,

    /// 是否启用「同目录下一集自动预取」。
    ///
    /// 这是「电视剧连播切集不卡」的核心：当前播放到某文件的后半段时，
    /// 后台把同目录下按文件名排序的下一个视频文件整份拉到缓存。
    #[serde(default = "default_true")]
    pub prefetch_next_episode: bool,

    /// 下一集预取的触发阈值（占当前文件进度比例，0.0–1.0）。
    ///
    /// 设得早就更不容易卡，但更费带宽；设得晚则网络慢时来不及。
    #[serde(default = "default_prefetch_threshold")]
    pub prefetch_threshold: f64,

    /// 预取的文件大小上限（字节）。超过这个大小的文件不整份预取，
    /// 避免一个 50GB 的原盘被拉进缓存。
    #[serde(default = "default_prefetch_max_file")]
    pub prefetch_max_file_bytes: u64,

    /// 写缓存是否启用。关闭后写操作直接同步上传（更安全但更慢）。
    #[serde(default = "default_true")]
    pub write_cache: bool,

    /// 写缓存的脏数据上限（字节）。超过就阻塞写入，强制等上传追上。
    #[serde(default = "default_dirty_limit")]
    pub max_dirty_bytes: u64,
}

/// 传输限制。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    /// 下载限速（KB/s）。0 表示不限速。
    #[serde(default)]
    pub download_kbps: u64,

    /// 上传限速（KB/s）。0 表示不限速。
    #[serde(default)]
    pub upload_kbps: u64,

    /// 最大并发请求数。
    #[serde(default = "default_concurrency")]
    pub max_concurrent: u32,

    /// 是否启用风控保护（全局冷却 + 前台优先 + 预取让路）。
    ///
    /// 实测 115 CDN 在并发偏高时返回 403/429。
    /// 开启后：撞到 **403/429** 会触发**全局**冷却（指数退避），
    /// 冷却期间后台预取完全让路，前台读优先。
    ///
    /// **5xx 不走冷却**（远端自己坏了，退避只会把播放拖死），
    /// 只停后台预取并定期放行试探；传输断流也不冷却。
    ///
    /// 关闭后恢复旧行为（各请求自行其是），仅在服务端没有风控时才该关。
    #[serde(default = "default_true")]
    pub risk_guard: bool,

    /// 后台预取的最大并发数。
    ///
    /// 默认 1：实测 3 并发就触发 115 风控。预取慢一点没人察觉，
    /// 播放卡顿用户立刻就能感觉到。
    #[serde(default = "default_prefetch_concurrency")]
    pub prefetch_concurrency: u32,

    /// 任意两次请求之间的最小间隔（毫秒）。0 表示不限。
    ///
    /// CDN 风控常按「单位时间请求数」判定，不只是并发数。
    /// 调大可以打散突发，代价是预取吞吐下降。
    #[serde(default)]
    pub min_request_gap_ms: u64,
}

/// 应用级设置（与具体挂载点无关）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// 开机自启（注册表 `HKCU\...\Run`）。用户明确要求的功能。
    #[serde(default)]
    pub auto_start: bool,

    /// 启动时是否直接最小化到托盘。
    ///
    /// 默认**关闭**：第一次运行必须让用户看到窗口，
    /// 否则只会看到一个托盘图标，会以为程序没启动。
    /// 开机自启走的是 `--minimized` 命令行参数，不依赖这一项。
    #[serde(default)]
    pub start_minimized: bool,

    /// 点击关闭按钮时是退出还是收进托盘。
    #[serde(default = "default_true")]
    pub close_to_tray: bool,

    /// 日志级别：`error` / `warn` / `info` / `debug` / `trace`。
    #[serde(default = "default_log_level")]
    pub log_level: String,

    /// 日志文件保留天数。
    #[serde(default = "default_log_keep_days")]
    pub log_keep_days: u32,

    /// 是否跟随外部点播软件的播放列表预取。
    ///
    /// 开启后本程序会轮询 [`Self::playlist_url`]，读取点播软件的
    /// 「当前播放 / 队列 / 片库」状态，算出接下来要播的文件并提前整份拉进缓存。
    /// 这是「切集不卡」最准的一层：比按文件名猜下一集可靠得多。
    #[serde(default)]
    pub playlist_follow: bool,

    /// 点播软件的状态接口地址。
    #[serde(default = "default_playlist_url")]
    pub playlist_url: String,

    /// 是否自动从点播软件进程发现状态接口。
    ///
    /// 开启时优先用进程监听端口反推地址，找不到才回落到 [`Self::playlist_url`]，
    /// 这样用户改了端口、或者手填地址过期时仍然能连上。
    ///
    /// **关闭后本程序完全不碰点播软件**，只做正常挂载——
    /// 不枚举进程、不试探端口、不发任何请求。
    #[serde(default = "default_true")]
    pub playlist_auto_discover: bool,

    /// 自定义进程名（逗号分隔）。
    ///
    /// 自动识别时除了内置的 `斗鱼点播影院` / `DouyuVod*` / `node`，
    /// 还会匹配这里列出的名字。用户换了打包方式、改了进程名时用。
    #[serde(default)]
    pub playlist_process_names: String,

    /// 自定义软件路径（可执行文件或它的安装目录）。
    ///
    /// 填了之后会按**路径**匹配进程：进程的镜像路径以它开头就算候选。
    /// 这比按名字匹配更准——同一个 node.exe 可以是任何项目，
    /// 但路径是唯一的。
    #[serde(default)]
    pub playlist_app_path: String,

    /// 点播软件的播放快照文件（`playback.json`）路径。
    ///
    /// **为什么需要它**：点播软件的 `/api/state` 没有暴露轮播指针
    /// `libraryIndex`，正在播点播视频时，光靠接口算不出下一集轮播是哪一集。
    /// 但点播软件自己会把指针落盘到 `<数据根>/data/playback.json`，
    /// 那是它重启时恢复用的权威值。
    ///
    /// 留空时自动从点播软件进程所在目录探测（`data\playback.json`），
    /// 探测不到就退回「只预取队列」，不会乱猜。
    #[serde(default)]
    pub playlist_state_file: String,

    /// 轮询间隔（秒）。
    #[serde(default = "default_playlist_poll_secs")]
    pub playlist_poll_secs: u64,

    /// 提前预取几集（含队列与轮播）。
    #[serde(default = "default_playlist_ahead")]
    pub playlist_ahead: u32,

    /// 是否按点播状态主动清理已播完的缓存。
    ///
    /// **为什么需要它**：缓存淘汰只在「写入新块且超上限」时才触发。
    /// 缓存顶满、命中率 100%、没有新数据进来时，播完的视频会永久占着空间
    /// （实测滞留 3.4 GiB、最久 12.7 小时没人碰）。
    ///
    /// 开启后会定期把「正在播 + 队列 + 轮播目标 + 续播点」之外的缓存整份删掉。
    /// **拿不到点播状态时一次都不会清**——宁可留着垃圾，也不闭着眼睛删。
    #[serde(default = "default_true")]
    pub playlist_prune_finished: bool,

    /// 判定「已播完」的空闲时间（秒）。
    ///
    /// 一个文件这么久没被读过、且不在保留集里，才会被删。
    ///
    /// ## 为什么是 60 秒而不是 15 分钟
    ///
    /// 原来的 900 秒让播完的视频躺 15 分钟才删，这 15 分钟里它一直占着
    /// 预取预算——实测（2026-12-30）E196 因此被连续跳过 33 次、
    /// 停摆 1 小时 4 分钟。点播软件切集后旧文件就不再被读了，
    /// 60 秒足够覆盖「播放器还没关句柄 / 用户刚拖回去」的情况。
    ///
    /// 另有兜底，不依赖这个值：预取被预算拒绝时会**立刻**清一次
    /// （见 `ReadCache::prefetch_playlist_file`）。
    #[serde(default = "default_playlist_prune_idle_secs")]
    pub playlist_prune_idle_secs: u64,
}

/// 顶层配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// 格式版本。
    #[serde(default)]
    pub version: u32,

    /// 应用级设置。
    #[serde(default)]
    pub settings: AppSettings,

    /// 所有挂载点配置。
    #[serde(default)]
    pub profiles: Vec<Profile>,

    /// 上次选中的挂载点 id（界面记忆）。
    #[serde(default)]
    pub last_selected: Option<String>,

    /// 保留字段：写配置时把这里不认识的键原样带回去，
    /// 避免新版配置被旧版程序打开后丢字段。
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn default_true() -> bool {
    true
}
fn default_cache_size() -> u64 {
    8 * 1024 * 1024 * 1024 // 8 GiB
}
fn default_block_size() -> u32 {
    // 16 MiB。
    //
    // 实测依据（AList + 115 CDN，2026-12-06）：每个 Range 请求有 **1.5–2s 的固定开销**
    // （302 跳转 + 新建 TLS 握手 + CDN 签名鉴权），之后才是 ~12 MiB/s 的真实带宽。
    // 因此块越小，固定开销占比越高：
    //   单次 32 MiB → 10.75 MiB/s
    //   单次 16 MiB →  8.76 MiB/s
    //   4 个 4 MiB 串行 → 1.5–2 MiB/s   ← 旧默认值，慢了 6 倍
    //
    // 16 MiB 是「首块延迟」与「吞吐」的折中：首块约 1.5s 固定 + 1.4s 传输，
    // 之后靠预取跟上，播放器不会察觉。
    16 * 1024 * 1024
}
fn default_read_ahead() -> u32 {
    // 2 块（32 MiB）。
    //
    // 块已经加大到 16 MiB，预取块数要相应减少，否则一次预取就是 64 MiB，
    // 在 12 MiB/s 下要 5 秒多，反而挤占当前播放所需带宽。
    // 实测「并发 4×8 MiB」可达 15.69 MiB/s，说明并行预取确实有效。
    2
}
fn default_prefetch_threshold() -> f64 {
    0.45
}
fn default_prefetch_max_file() -> u64 {
    4 * 1024 * 1024 * 1024 // 4 GiB
}
fn default_dirty_limit() -> u64 {
    512 * 1024 * 1024 // 512 MiB
}
fn default_concurrency() -> u32 {
    6
}
fn default_prefetch_concurrency() -> u32 {
    1
}
fn default_connect_timeout() -> u64 {
    10
}
fn default_request_timeout() -> u64 {
    120
}
fn default_retries() -> u32 {
    3
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_log_keep_days() -> u32 {
    7
}
fn default_playlist_url() -> String {
    "http://127.0.0.1:8080/api/state".to_string()
}
fn default_playlist_poll_secs() -> u64 {
    5
}
fn default_playlist_ahead() -> u32 {
    2
}
fn default_playlist_prune_idle_secs() -> u64 {
    60
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            max_bytes: default_cache_size(),
            block_size: default_block_size(),
            read_ahead_blocks: default_read_ahead(),
            prefetch_next_episode: true,
            prefetch_threshold: default_prefetch_threshold(),
            prefetch_max_file_bytes: default_prefetch_max_file(),
            write_cache: true,
            max_dirty_bytes: default_dirty_limit(),
        }
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            download_kbps: 0,
            upload_kbps: 0,
            max_concurrent: default_concurrency(),
            risk_guard: true,
            prefetch_concurrency: default_prefetch_concurrency(),
            min_request_gap_ms: 0,
        }
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_start: false,
            start_minimized: false,
            close_to_tray: true,
            log_level: default_log_level(),
            log_keep_days: default_log_keep_days(),
            playlist_follow: false,
            playlist_url: default_playlist_url(),
            playlist_auto_discover: true,
            playlist_process_names: String::new(),
            playlist_app_path: String::new(),
            playlist_state_file: String::new(),
            playlist_poll_secs: default_playlist_poll_secs(),
            playlist_ahead: default_playlist_ahead(),
            playlist_prune_finished: true,
            playlist_prune_idle_secs: default_playlist_prune_idle_secs(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            settings: AppSettings::default(),
            profiles: Vec::new(),
            last_selected: None,
            extra: BTreeMap::new(),
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: new_profile_id(),
            name: "新的挂载点".to_string(),
            url: String::new(),
            username: String::new(),
            password_encrypted: String::new(),
            auth: AuthKind::default(),
            drive_letter: None,
            auto_mount: false,
            read_only: true,
            cache: CacheConfig::default(),
            limits: LimitsConfig::default(),
            connect_timeout_secs: default_connect_timeout(),
            request_timeout_secs: default_request_timeout(),
            retry_count: default_retries(),
        }
    }
}

impl Profile {
    /// 解析后的缓存目录。`dir` 为空时回落到默认位置。
    pub fn cache_dir(&self) -> PathBuf {
        if !self.cache.dir.trim().is_empty() {
            return PathBuf::from(self.cache.dir.trim());
        }
        crate::paths::default_cache_dir(&self.id)
    }

    /// 校验配置是否可用于挂载，返回所有问题（不只第一个）。
    ///
    /// 返回全部错误而不是第一个，是为了让界面能一次性把问题都标红，
    /// 而不是用户改一个报一个。
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();

        if self.name.trim().is_empty() {
            errs.push("名称不能为空".to_string());
        }
        if self.url.trim().is_empty() {
            errs.push("WebDAV 地址不能为空".to_string());
        } else {
            match url::Url::parse(self.url.trim()) {
                Ok(u) => {
                    if !matches!(u.scheme(), "http" | "https") {
                        errs.push(format!(
                            "地址协议必须是 http 或 https，当前是 {}",
                            u.scheme()
                        ));
                    }
                    if u.host_str().is_none() {
                        errs.push("地址缺少主机名".to_string());
                    }
                }
                Err(e) => errs.push(format!("地址格式无效：{e}")),
            }
        }

        if let Some(c) = self.drive_letter {
            if !c.is_ascii_alphabetic() {
                errs.push(format!("盘符 {c} 无效，只能是 A–Z"));
            }
        }

        if self.cache.max_bytes < 64 * 1024 * 1024 {
            errs.push("缓存大小不能小于 64 MB".to_string());
        }
        if self.cache.block_size < 64 * 1024 {
            errs.push("缓存块大小不能小于 64 KB".to_string());
        }
        if self.cache.block_size > 128 * 1024 * 1024 {
            errs.push("缓存块大小不能大于 128 MB".to_string());
        }
        if !(0.0..=1.0).contains(&self.cache.prefetch_threshold) {
            errs.push("下一集预取阈值必须在 0 到 1 之间".to_string());
        }
        if self.limits.max_concurrent == 0 {
            errs.push("并发数必须至少为 1".to_string());
        }

        errs
    }
}

/// 生成一个新的 profile id。
///
/// 用时间戳 + 进程内计数，够用且不需要额外随机源依赖。
pub fn new_profile_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("p{millis:x}{n:02x}")
}

// ---------------------------------------------------------------------------
// 持久化
// ---------------------------------------------------------------------------

/// 配置读写器。
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// 用默认路径（`%APPDATA%\WebDAVMount\config.json`）构造。
    pub fn new_default() -> Self {
        Self {
            path: crate::paths::config_file(),
        }
    }

    /// 用指定路径构造（测试或便携模式用）。
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取配置。
    ///
    /// 文件不存在时返回默认配置（首次运行）；解析失败时**不覆盖原文件**，
    /// 而是把它改名成 `config.json.bad-<时间戳>` 留证，然后返回默认配置。
    /// 这一点很重要：用户可能只是手改配置时少了个逗号，静默清空会丢光他的配置。
    pub fn load(&self) -> AppConfig {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("配置文件不存在，使用默认配置：{}", self.path.display());
                return AppConfig::default();
            }
            Err(e) => {
                tracing::warn!("读取配置失败（{}），使用默认配置", e);
                return AppConfig::default();
            }
        };

        match serde_json::from_str::<AppConfig>(&raw) {
            Ok(mut cfg) => {
                cfg.migrate();
                cfg
            }
            Err(e) => {
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let bad = self.path.with_extension(format!("bad-{stamp}"));
                let _ = std::fs::rename(&self.path, &bad);
                tracing::error!(
                    "配置解析失败（{e}）。原文件已保留为 {}，使用默认配置。",
                    bad.display()
                );
                AppConfig::default()
            }
        }
    }

    /// 保存配置（原子写入）。
    pub fn save(&self, cfg: &AppConfig) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut cfg = cfg.clone();
        cfg.version = CONFIG_VERSION;

        let json = serde_json::to_string_pretty(&cfg)?;
        let tmp = self.path.with_extension("json.tmp");

        // 备份当前配置，解析失败时能救回来
        if self.path.exists() {
            let _ = std::fs::copy(&self.path, self.path.with_extension("json.bak"));
        }

        std::fs::write(&tmp, json)?;

        // Windows 上 rename 到已存在目标会失败，需要先删
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            if self.path.exists() {
                let _ = std::fs::remove_file(&self.path);
            }
            std::fs::rename(&tmp, &self.path).map_err(|e2| {
                anyhow::anyhow!("写入配置失败（首次重命名错误：{e}）：{e2}")
            })?;
        }

        Ok(())
    }
}

impl AppConfig {
    /// 版本迁移。目前只有 v1，保留钩子以便未来加字段时平滑升级。
    fn migrate(&mut self) {
        if self.version < CONFIG_VERSION {
            tracing::info!(
                "配置版本 {} → {}，已迁移",
                self.version,
                CONFIG_VERSION
            );
            self.version = CONFIG_VERSION;
        }
    }

    /// 供「导入配置」用的迁移入口。
    ///
    /// 导入的配置可能来自旧版本，必须先迁到当前版本再写回，
    /// 否则下次启动会再迁一次，而中间这段时间界面读到的字段是缺的。
    pub fn migrate_public(&mut self) {
        self.migrate();
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn profile_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    /// 新增一个 profile（id 冲突时重新生成）。
    pub fn add_profile(&mut self, mut p: Profile) -> String {
        while self.profiles.iter().any(|x| x.id == p.id) {
            p.id = new_profile_id();
        }
        let id = p.id.clone();
        self.profiles.push(p);
        id
    }

    pub fn remove_profile(&mut self, id: &str) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.id != id);
        if self.last_selected.as_deref() == Some(id) {
            self.last_selected = None;
        }
        self.profiles.len() != before
    }

    /// 检查某个盘符是否被本程序的其他 profile 占用。
    pub fn drive_letter_taken(&self, letter: char, except_id: Option<&str>) -> bool {
        let up = letter.to_ascii_uppercase();
        self.profiles
            .iter()
            .filter(|p| Some(p.id.as_str()) != except_id)
            .any(|p| p.drive_letter.map(|c| c.to_ascii_uppercase()) == Some(up))
    }
}
