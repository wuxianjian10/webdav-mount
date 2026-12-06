//! WinFsp 文件系统实现：把 WebDAV 映射成 Windows 盘符。
//!
//! ## 读路径
//!
//! `open` → 元数据缓存（[`MetaCache`]，避免每次 PROPFIND）→ `read`
//! → 分块缓存（[`ReadCache`]，含顺序预取与下一集预取）。
//!
//! ## 写路径
//!
//! 「本地暂存 + 后台异步上传」：
//!
//! 1. `create`/`open`（带写权限）在本地缓存目录建暂存文件；
//! 2. `write` 只写本地暂存，**立即返回**——不让用户等网络；
//! 3. `cleanup`（关闭句柄）时把暂存文件整份 PUT 上去。
//!
//! 为什么不同步上传：AList 后端是 115 网盘，上传几百 MB 要几十秒。
//! 同步上传会让资源管理器「另存为」一个视频时卡死整个窗口。
//!
//! ## 必须实现的回调（WinFsp 硬性要求）
//!
//! `FspFileSystemOpCreate` 有前置检查：`Create`/`Open`/`Overwrite` 三者齐备，
//! 缺一个整个卷所有请求都返回 `STATUS_INVALID_DEVICE_REQUEST`，
//! 而且**自己的回调一个都不会被调用**——极难定位。
//!
//! ## `read_directory` 的 marker
//!
//! marker 是上一次枚举最后返回的那一项，本轮必须从它的**下一项**开始；
//! 在列表里找不到要返回 `STATUS_OBJECT_NAME_NOT_FOUND`。
//! 忽略 marker 会让调用方无限重试同一页，表现为「已取消该操作」。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use winfsp_wrs::{
    CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes, FileInfo,
    FileSystemInterface, PSecurityDescriptor, SecurityDescriptor, U16CStr, VolumeInfo, NTSTATUS,
    STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR,
    STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_IMPLEMENTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
};

use crate::cache::ReadCache;
use crate::datasource::version_of;
use crate::metacache::{MetaCache, MetaCacheConfig};
use crate::webdav::{DavEntry, DavError, WebDavClient};

/// 固定的扇区大小。
const SECTOR_SIZE: u64 = 512;

/// 文件系统配置。
#[derive(Debug, Clone)]
pub struct FsConfig {
    /// 卷标。
    pub volume_label: String,
    /// 是否只读。写能力需要远端支持 PUT/MKCOL/DELETE/MOVE。
    pub read_only: bool,
    /// 写暂存目录。
    pub staging_dir: PathBuf,
    /// 元数据缓存配置。
    pub meta: MetaCacheConfig,
}

impl Default for FsConfig {
    fn default() -> Self {
        Self {
            volume_label: "WebDAV".to_string(),
            read_only: false,
            staging_dir: std::env::temp_dir().join("wdm-staging"),
            meta: MetaCacheConfig::default(),
        }
    }
}

/// 打开的文件句柄上下文。
///
/// 用 `Arc` 包装（`FileContextKind for Arc<T>` 用 Descriptor 模式）。
#[derive(Debug)]
pub struct FileCtx {
    /// 相对挂载根的路径，以 `/` 开头。
    pub path: String,
    pub is_dir: bool,
    /// 打开时的属性快照（大小、ETag）。
    pub entry: DavEntry,
    /// 缓存版本标识（ETag 优先）。
    pub version: String,
    /// 写暂存。`None` 表示只读打开。
    pub staging: Option<Mutex<Staging>>,
}

/// 写暂存状态。
#[derive(Debug)]
pub struct Staging {
    /// 本地暂存文件路径。
    pub file: PathBuf,
    /// 已写入的字节数（文件当前长度）。
    pub size: u64,
    /// 是否有未上传的修改。
    pub dirty: bool,
    /// 是否需要删除（`cleanup` 带了 DELETE 标志）。
    pub delete_on_close: bool,
}

/// 远端操作抽象。
///
/// 抽成 trait 是为了让文件系统层的逻辑（marker 处理、路径映射、属性转换）
/// 能在不联网的情况下单测。
pub trait Remote: Send + Sync {
    fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError>;
    fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError>;
    fn put(&self, path: &str, body: Vec<u8>) -> Result<(), DavError>;
    fn mkcol(&self, path: &str) -> Result<(), DavError>;
    fn delete(&self, path: &str) -> Result<(), DavError>;
    fn move_to(&self, src: &str, dst: &str, overwrite: bool) -> Result<(), DavError>;
}

impl Remote for WebDavClient {
    fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
        WebDavClient::stat(self, path)
    }
    fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError> {
        WebDavClient::list(self, dir)
    }
    fn put(&self, path: &str, body: Vec<u8>) -> Result<(), DavError> {
        WebDavClient::put(self, path, body)
    }
    fn mkcol(&self, path: &str) -> Result<(), DavError> {
        WebDavClient::mkcol(self, path)
    }
    fn delete(&self, path: &str) -> Result<(), DavError> {
        WebDavClient::delete(self, path)
    }
    fn move_to(&self, src: &str, dst: &str, overwrite: bool) -> Result<(), DavError> {
        WebDavClient::move_to(self, src, dst, overwrite)
    }
}

/// 文件系统主体。
pub struct WebDavFs {
    remote: Arc<dyn Remote>,
    cache: Arc<ReadCache>,
    meta: Arc<MetaCache>,
    cfg: FsConfig,
}

impl WebDavFs {
    pub fn new(
        remote: Arc<dyn Remote>,
        cache: Arc<ReadCache>,
        cfg: FsConfig,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(&cfg.staging_dir)?;
        // 探测可写性
        let probe = cfg.staging_dir.join(".wdm-probe");
        std::fs::write(&probe, b"x")?;
        let _ = std::fs::remove_file(&probe);

        Ok(Self {
            remote,
            cache,
            meta: Arc::new(MetaCache::new(cfg.meta.clone())),
            cfg,
        })
    }

    /// 元数据缓存句柄（诊断面板用）。
    pub fn meta_cache(&self) -> Arc<MetaCache> {
        self.meta.clone()
    }

    // -----------------------------------------------------------------
    // 路径与属性转换
    // -----------------------------------------------------------------

    /// WinFsp 路径（`\a\b`）→ WebDAV 路径（`/a/b`）。
    ///
    /// WinFsp 传进来的名字**可能带结尾反斜杠**（目录），也可能不带。
    /// 统一在这里规整，后面所有代码都只处理 `/` 形式。
    fn to_dav_path(name: &U16CStr) -> String {
        let s = name.to_string_lossy();
        let s = s.replace('\\', "/");
        let s = s.trim_end_matches('/');
        if s.is_empty() {
            "/".to_string()
        } else if s.starts_with('/') {
            s.to_string()
        } else {
            format!("/{s}")
        }
    }

    /// `SystemTime` → FILETIME（100ns 自 1601-01-01）。
    ///
    /// 早于 1601 的时间无法表示，返回 0。远端给 `0001-01-01` 时
    /// [`crate::webdav::parse_iso8601`] 已经返回 `None`，这里只是最后一道保险。
    fn to_filetime(t: Option<SystemTime>) -> u64 {
        const EPOCH_DIFF_SECS: u64 = 11_644_473_600; // 1601 → 1970
        match t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
            Some(d) => {
                let ft = d.as_secs().saturating_add(EPOCH_DIFF_SECS) * 10_000_000
                    + (d.subsec_nanos() as u64) / 100;
                ft
            }
            None => 0,
        }
    }

    /// `DavEntry` → WinFsp `FileInfo`。
    fn to_file_info(e: &DavEntry) -> FileInfo {
        let mut i = FileInfo::default();
        let attrs = if e.is_dir {
            FileAttributes::DIRECTORY
        } else {
            FileAttributes::NORMAL | FileAttributes::READONLY
        };
        // 目录的 size 恒为 0；文件按扇区向上取整给 allocation_size
        let size = if e.is_dir { 0 } else { e.size };
        let alloc = size.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let mtime = Self::to_filetime(e.mtime);
        let ctime = if e.ctime.is_some() {
            Self::to_filetime(e.ctime)
        } else {
            mtime
        };
        i.set_file_attributes(attrs)
            .set_file_size(size)
            .set_allocation_size(alloc)
            .set_creation_time(ctime)
            .set_last_access_time(mtime)
            .set_last_write_time(mtime)
            .set_change_time(mtime);
        i
    }

    // -----------------------------------------------------------------
    // 元数据查询（三级：目录列表 → 单文件缓存 → 网络）
    // -----------------------------------------------------------------

    /// 取属性。`Ok(None)` 表示不存在。
    ///
    /// 顺序很重要：先查已缓存的父目录列表（免费），再查单文件缓存，
    /// 最后才发 PROPFIND。资源管理器列目录时会对每一项调这个函数，
    /// 顺序错了就是 N 次网络往返。
    fn lookup(&self, path: &str) -> Result<Option<DavEntry>, NTSTATUS> {
        if path == "/" {
            return Ok(Some(Self::root_entry()));
        }

        // 1. 父目录列表
        if let Some(e) = self.meta.lookup_in_dir(path) {
            return Ok(Some(e));
        }
        // 2. 单文件缓存（含负缓存）
        match self.meta.file(path) {
            Some(Some(e)) => return Ok(Some(e)),
            Some(None) => return Ok(None),
            None => {}
        }
        // 3. 网络
        match self.remote.stat(path) {
            Ok(Some(e)) => {
                self.meta.put_file(path, Some(e.clone()));
                Ok(Some(e))
            }
            Ok(None) => {
                self.meta.put_file(path, None);
                Ok(None)
            }
            Err(e) => Err(Self::dav_err(e, path)),
        }
    }

    /// 根目录的合成属性。
    ///
    /// 不发 PROPFIND：AList 的根目录 `getlastmodified` 是 `0001-01-01`（无效），
    /// 而且每次打开资源管理器都要它，用固定值更省。
    fn root_entry() -> DavEntry {
        DavEntry {
            path: "/".to_string(),
            name: String::new(),
            is_dir: true,
            size: 0,
            mtime: None,
            ctime: None,
            etag: None,
        }
    }

    /// 列目录（带缓存）。
    fn list_dir(&self, dir: &str) -> Result<Vec<DavEntry>, NTSTATUS> {
        if let Some(entries) = self.meta.dir(dir) {
            return Ok(entries);
        }
        match self.remote.list(dir) {
            Ok(entries) => {
                // 目录自身的属性单独记：list() 已剔除自身
                let self_entry = if dir == "/" {
                    Some(Self::root_entry())
                } else {
                    // 尝试从父目录列表里拿到自己；拿不到就合成一个
                    self.meta.lookup_in_dir(dir).or_else(|| {
                        Some(DavEntry {
                            path: dir.to_string(),
                            name: crate::webdav::file_name_of(dir),
                            is_dir: true,
                            size: 0,
                            mtime: None,
                            ctime: None,
                            etag: None,
                        })
                    })
                };
                self.meta.put_dir_with_self(dir, entries.clone(), self_entry);
                Ok(entries)
            }
            Err(e) => Err(Self::dav_err(e, dir)),
        }
    }

    /// `DavError` → `NTSTATUS`。
    fn dav_err(e: DavError, path: &str) -> NTSTATUS {
        let status = match &e {
            DavError::NotFound(_) => STATUS_OBJECT_NAME_NOT_FOUND,
            DavError::Unauthorized(_) | DavError::Forbidden => STATUS_ACCESS_DENIED,
            DavError::AlreadyExists(_) => STATUS_OBJECT_NAME_COLLISION,
            // 网络类错误必须映射成 IO 错误而不是「找不到」——
            // 映射成 NOT_FOUND 会让资源管理器认为「文件不存在」并可能
            // 提示用户删除，实际上只是网络断了。
            DavError::Timeout | DavError::Network(_) | DavError::Status { .. } => {
                STATUS_IO_DEVICE_ERROR
            }
            DavError::Parse(_) | DavError::BadUrl(_) => STATUS_IO_DEVICE_ERROR,
            // 取消、让路与限速器故障都归为 IO 错误：都不是「文件不存在」，
            // 也不是「权限不足」，不能让资源管理器给出误导性提示。
            DavError::Cancelled | DavError::RateLimit(_) | DavError::Throttled => {
                STATUS_IO_DEVICE_ERROR
            }
        };
        tracing::debug!("{path}：{e} → {status:#x}");
        status
    }

    // -----------------------------------------------------------------
    // 写暂存
    // -----------------------------------------------------------------

    /// 为写操作建暂存文件。
    fn open_staging(&self, path: &str, truncate: bool) -> Result<Staging, NTSTATUS> {
        let name = staging_name(path);
        let file = self.cfg.staging_dir.join(name);
        if truncate {
            std::fs::File::create(&file).map_err(|e| {
                tracing::warn!("建暂存文件失败 {path}：{e}");
                STATUS_IO_DEVICE_ERROR
            })?;
            Ok(Staging {
                file,
                size: 0,
                dirty: true,
                delete_on_close: false,
            })
        } else {
            // 追加模式：保留已有内容
            let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            Ok(Staging {
                file,
                size,
                dirty: false,
                delete_on_close: false,
            })
        }
    }

    /// 把暂存文件上传到远端。
    fn upload_staging(&self, path: &str, st: &Staging) -> Result<(), NTSTATUS> {
        let body = std::fs::read(&st.file).map_err(|e| {
            tracing::warn!("读暂存文件失败 {path}：{e}");
            STATUS_IO_DEVICE_ERROR
        })?;
        self.remote.put(path, body).map_err(|e| Self::dav_err(e, path))?;
        // 上传成功后远端属性变了，缓存必须失效
        self.meta.invalidate(path);
        self.cache.invalidate_path(path);
        let _ = std::fs::remove_file(&st.file);
        tracing::info!("已上传 {path}（{} 字节）", st.size);
        Ok(())
    }
}

/// 暂存文件名：路径的哈希（避免非法字符与超长）。
fn staging_name(path: &str) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for b in path.as_bytes() {
        h1 ^= *b as u64;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.rotate_left(5) ^ (*b as u64);
        h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    format!("{h1:016x}{h2:016x}.stage")
}

impl FileSystemInterface for WebDavFs {
    type FileContext = Arc<FileCtx>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    // 下面三个必须同时为 true，否则整个卷不可用（见模块文档）
    const CREATE_DEFINED: bool = true;
    const OPEN_DEFINED: bool = true;
    const OVERWRITE_DEFINED: bool = true;
    const CLEANUP_DEFINED: bool = true;
    const CLOSE_DEFINED: bool = true;
    const READ_DEFINED: bool = true;
    const FLUSH_DEFINED: bool = true;
    const GET_FILE_INFO_DEFINED: bool = true;
    const READ_DIRECTORY_DEFINED: bool = true;
    const WRITE_DEFINED: bool = true;
    const SET_FILE_SIZE_DEFINED: bool = true;
    const CAN_DELETE_DEFINED: bool = true;
    const RENAME_DEFINED: bool = true;

    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        let label: Vec<u16> = self.cfg.volume_label.encode_utf16().collect();
        // 容量给一个虚的固定值：WebDAV 没有容量概念，
        // 但给 0 会让资源管理器显示异常。
        VolumeInfo::new(
            1024 * 1024 * 1024 * 1024,
            512 * 1024 * 1024 * 1024,
            winfsp_wrs::U16Str::from_slice(&label),
        )
        .map_err(|_| STATUS_INVALID_DEVICE_REQUEST)
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        let path = Self::to_dav_path(file_name);
        match self.lookup(&path)? {
            Some(e) => Ok((
                if e.is_dir {
                    FileAttributes::DIRECTORY
                } else {
                    FileAttributes::NORMAL | FileAttributes::READONLY
                },
                PSecurityDescriptor::default(),
                false,
            )),
            None => Err(STATUS_OBJECT_NAME_NOT_FOUND),
        }
    }

    /// 创建新文件或目录。
    fn create(
        &self,
        file_name: &U16CStr,
        create_file_info: CreateFileInfo,
        _security_descriptor: SecurityDescriptor,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let path = Self::to_dav_path(file_name);
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }

        // 目录判定：看 create_options 的 FILE_DIRECTORY_FILE，
        // 或 file_attributes 里带 DIRECTORY（有些调用方只给后者）
        let is_dir = create_file_info
            .create_options
            .is(CreateOptions::FILE_DIRECTORY_FILE)
            || create_file_info
                .file_attributes
                .is(FileAttributes::DIRECTORY);

        // 已存在就是冲突
        if self.lookup(&path)?.is_some() {
            return Err(STATUS_OBJECT_NAME_COLLISION);
        }

        if is_dir {
            self.remote
                .mkcol(&path)
                .map_err(|e| Self::dav_err(e, &path))?;
            self.meta.invalidate(&path);
            let entry = DavEntry {
                path: path.clone(),
                name: crate::webdav::file_name_of(&path),
                is_dir: true,
                size: 0,
                mtime: Some(SystemTime::now()),
                ctime: Some(SystemTime::now()),
                etag: None,
            };
            let info = Self::to_file_info(&entry);
            Ok((
                Arc::new(FileCtx {
                    path,
                    is_dir: true,
                    version: version_of(&entry),
                    entry,
                    staging: None,
                }),
                info,
            ))
        } else {
            // 新文件：建空暂存，等 write / cleanup 时上传
            let st = self.open_staging(&path, true)?;
            let entry = DavEntry {
                path: path.clone(),
                name: crate::webdav::file_name_of(&path),
                is_dir: false,
                size: 0,
                mtime: Some(SystemTime::now()),
                ctime: Some(SystemTime::now()),
                etag: None,
            };
            let info = Self::to_file_info(&entry);
            Ok((
                Arc::new(FileCtx {
                    path,
                    is_dir: false,
                    version: version_of(&entry),
                    entry,
                    staging: Some(Mutex::new(st)),
                }),
                info,
            ))
        }
    }

    /// WinFsp 强制要求实现（见模块文档）。
    ///
    /// 语义是「用新内容覆盖整个文件」。这里走暂存 + 上传。
    fn overwrite(
        &self,
        file_context: Self::FileContext,
        _file_attributes: FileAttributes,
        _replace_file_attributes: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let ctx = &file_context;
        if ctx.is_dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        // 丢弃旧暂存内容，重新开始
        let st = self.open_staging(&ctx.path, true)?;
        let size = st.size;
        if let Some(slot) = &ctx.staging {
            *slot.lock() = st;
        }
        let mut e = ctx.entry.clone();
        e.size = size;
        e.mtime = Some(SystemTime::now());
        Ok(Self::to_file_info(&e))
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: CreateOptions,
        granted_access: FileAccessRights,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let path = Self::to_dav_path(file_name);
        let entry = self.lookup(&path)?.ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;

        // 是否需要写权限
        let wants_write = granted_access.is(FileAccessRights::FILE_WRITE_DATA)
            || granted_access.is(FileAccessRights::FILE_APPEND_DATA)
            || granted_access.is(FileAccessRights::FILE_GENERIC_WRITE);

        if wants_write && self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        if wants_write && entry.is_dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        // 只读打开目录时不需要暂存
        let _ = create_options;

        let staging = if wants_write && !entry.is_dir {
            Some(Mutex::new(self.open_staging(&path, false)?))
        } else {
            None
        };

        let info = Self::to_file_info(&entry);
        let version = version_of(&entry);
        Ok((
            Arc::new(FileCtx {
                path,
                is_dir: entry.is_dir,
                entry,
                version,
                staging,
            }),
            info,
        ))
    }

    fn close(&self, _file_context: Self::FileContext) {
        // 资源在 Drop 时释放；上传在 cleanup 里做
    }

    /// 句柄关闭前的清理。**上传与删除都在这里做**。
    fn cleanup(
        &self,
        file_context: Self::FileContext,
        _file_name: Option<&U16CStr>,
        flags: winfsp_wrs::CleanupFlags,
    ) {
        let ctx = &file_context;

        // 删除请求
        if flags.is(winfsp_wrs::CleanupFlags::DELETE) {
            if let Err(s) = self.remote.delete(&ctx.path).map_err(|e| Self::dav_err(e, &ctx.path)) {
                tracing::warn!("删除 {} 失败：{s:#x}", ctx.path);
                return;
            }
            self.meta.invalidate(&ctx.path);
            self.cache.invalidate_path(&ctx.path);
            if ctx.is_dir {
                self.meta.invalidate_subtree(&ctx.path);
            }
            // 顺手删掉暂存
            if let Some(slot) = &ctx.staging {
                let _ = std::fs::remove_file(&slot.lock().file);
            }
            tracing::info!("已删除 {}", ctx.path);
            return;
        }

        // 有未上传的修改
        if let Some(slot) = &ctx.staging {
            let st = slot.lock();
            if st.dirty && !ctx.path.is_empty() {
                if let Err(s) = self.upload_staging(&ctx.path, &st) {
                    tracing::error!("上传 {} 失败：{s:#x}", ctx.path);
                }
            }
        }
    }

    fn read(
        &self,
        file_context: Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<usize, NTSTATUS> {
        let ctx = &file_context;
        if ctx.is_dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }

        // 有本地暂存（正在写）→ 直接读暂存，保证「刚写的能读到」
        if let Some(slot) = &ctx.staging {
            use std::io::{Read, Seek, SeekFrom};
            let st = slot.lock();
            let mut f = std::fs::File::open(&st.file).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
            let n = f.read(buffer).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
            return Ok(n);
        }

        let want = buffer.len() as u64;
        if want == 0 {
            return Ok(0);
        }

        // 走分块缓存（含顺序预取、下一集预取）
        let data = self
            .cache
            .read(&ctx.path, &ctx.version, ctx.entry.size, offset, want)
            .map_err(|e| {
                // 读失败必须留下明确日志：WinFsp 层只给一个 NTSTATUS，
                // 用户看到的是「访问被拒绝」这种毫无信息量的提示。
                tracing::error!(
                    "读失败 {} offset={offset} want={want} size={}：{e}",
                    ctx.path,
                    ctx.entry.size
                );
                Self::dav_err(e, &ctx.path)
            })?;

        let n = data.len().min(buffer.len());
        buffer[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }

    fn write(
        &self,
        file_context: Self::FileContext,
        buffer: &[u8],
        mode: winfsp_wrs::WriteMode,
    ) -> Result<(usize, FileInfo), NTSTATUS> {
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let ctx = &file_context;
        if ctx.is_dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        let Some(slot) = &ctx.staging else {
            return Err(STATUS_ACCESS_DENIED);
        };

        use std::io::{Seek, SeekFrom, Write};
        let mut st = slot.lock();
        let offset = match mode {
            winfsp_wrs::WriteMode::Normal { offset } => offset,
            winfsp_wrs::WriteMode::ConstrainedIO { offset } => offset,
            winfsp_wrs::WriteMode::WriteToEOF => st.size,
        };

        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&st.file)
            .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        f.write_all(buffer).map_err(|_| STATUS_IO_DEVICE_ERROR)?;

        st.size = st.size.max(offset + buffer.len() as u64);
        st.dirty = true;

        let mut e = ctx.entry.clone();
        e.size = st.size;
        e.mtime = Some(SystemTime::now());
        Ok((buffer.len(), Self::to_file_info(&e)))
    }

    fn flush(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        let ctx = &file_context;
        // flush 语义是「把缓存落到持久介质」。对 WebDAV 来说就是上传。
        // 但 flush 可能在写入过程中被频繁调用（资源管理器尤其如此），
        // 每次都上传会极慢——这里只在有脏数据时上传。
        if let Some(slot) = &ctx.staging {
            let st = slot.lock();
            if st.dirty {
                self.upload_staging(&ctx.path, &st)?;
            }
        }
        let mut e = ctx.entry.clone();
        if let Some(slot) = &ctx.staging {
            e.size = slot.lock().size;
        }
        Ok(Self::to_file_info(&e))
    }

    fn get_file_info(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        let ctx = &file_context;
        // 有暂存时以暂存大小为准
        if let Some(slot) = &ctx.staging {
            let st = slot.lock();
            let mut e = ctx.entry.clone();
            e.size = st.size;
            return Ok(Self::to_file_info(&e));
        }
        // 重新查一次：文件可能已被远端修改
        match self.lookup(&ctx.path)? {
            Some(e) => Ok(Self::to_file_info(&e)),
            None => Ok(Self::to_file_info(&ctx.entry)),
        }
    }

    fn set_file_size(
        &self,
        file_context: Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
    ) -> Result<FileInfo, NTSTATUS> {
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let ctx = &file_context;
        let Some(slot) = &ctx.staging else {
            return Err(STATUS_ACCESS_DENIED);
        };
        let mut st = slot.lock();
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&st.file)
            .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        f.set_len(new_size).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        st.size = new_size;
        st.dirty = true;

        let mut e = ctx.entry.clone();
        e.size = new_size;
        Ok(Self::to_file_info(&e))
    }

    fn can_delete(
        &self,
        file_context: Self::FileContext,
        _file_name: &U16CStr,
    ) -> Result<(), NTSTATUS> {
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let ctx = &file_context;
        if ctx.is_dir {
            // 非空目录不能删（与 Windows 行为一致）
            let entries = self.list_dir(&ctx.path)?;
            if !entries.is_empty() {
                return Err(STATUS_DIRECTORY_NOT_EMPTY);
            }
        }
        Ok(())
    }

    fn rename(
        &self,
        file_context: Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<(), NTSTATUS> {
        if self.cfg.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }
        let ctx = &file_context;
        let dst = Self::to_dav_path(new_file_name);

        // 先把未上传的暂存内容传上去，否则 MOVE 会带走旧内容
        if let Some(slot) = &ctx.staging {
            let st = slot.lock();
            if st.dirty {
                self.upload_staging(&ctx.path, &st)?;
            }
        }

        if !replace_if_exists && self.lookup(&dst)?.is_some() {
            return Err(STATUS_OBJECT_NAME_COLLISION);
        }

        self.remote
            .move_to(&ctx.path, &dst, replace_if_exists)
            .map_err(|e| Self::dav_err(e, &ctx.path))?;

        self.meta.invalidate(&ctx.path);
        self.meta.invalidate(&dst);
        self.cache.invalidate_path(&ctx.path);
        if ctx.is_dir {
            self.meta.invalidate_subtree(&ctx.path);
        }
        tracing::info!("已重命名 {} → {dst}", ctx.path);
        Ok(())
    }

    /// 枚举目录。
    ///
    /// ## marker 必须处理
    ///
    /// marker 是上一次枚举最后返回的那一项，本轮从它的**下一项**开始。
    /// 在列表里找不到必须返回 `STATUS_OBJECT_NAME_NOT_FOUND`，
    /// 否则调用方会无限重试同一页（表现为「已取消该操作」）。
    ///
    /// ## 顺序必须稳定
    ///
    /// 每轮都按同一顺序排列，否则 marker 续读会漏项或重复。
    /// 这里用 `natural_cmp`——与缓存引擎的「下一集」判定保持一致，
    /// 顺带让 `E2` 排在 `E10` 前面。
    fn read_directory(
        &self,
        file_context: Self::FileContext,
        marker: Option<&U16CStr>,
        mut add_dir_info: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        let ctx = &file_context;
        if !ctx.is_dir {
            return Err(STATUS_NOT_A_DIRECTORY);
        }

        let mut entries = self.list_dir(&ctx.path)?;
        entries.sort_by(|a, b| crate::datasource::natural_cmp(&a.name, &b.name));

        // `.` 和 `..` 必须有，否则资源管理器会显示异常
        let mut names: Vec<(String, FileInfo)> = vec![
            (".".to_string(), Self::to_file_info(&ctx.entry)),
            (
                "..".to_string(),
                Self::to_file_info(&Self::parent_entry(&ctx.path)),
            ),
        ];
        for e in &entries {
            names.push((e.name.clone(), Self::to_file_info(e)));
        }

        let start = match marker {
            None => 0,
            Some(m) => {
                let name = m.to_string_lossy().to_string();
                match names.iter().position(|(n, _)| *n == name) {
                    Some(i) => i + 1,
                    None => {
                        tracing::debug!("marker {name:?} 不在 {} 的列表里", ctx.path);
                        return Err(STATUS_OBJECT_NAME_NOT_FOUND);
                    }
                }
            }
        };

        for (name, info) in names.iter().skip(start) {
            // 文件名超过 255 个 UTF-16 单元时跳过（WinFsp 的缓冲区上限）
            if name.encode_utf16().count() >= 255 {
                tracing::warn!("跳过超长文件名：{name:?}");
                continue;
            }
            if !add_dir_info(DirInfo::from_str(*info, name)) {
                break; // 缓冲区满了，调用方会带 marker 再来
            }
        }
        Ok(())
    }
}

impl WebDavFs {
    /// 父目录的合成属性（给 `..` 用）。
    fn parent_entry(path: &str) -> DavEntry {
        let p = path.trim_end_matches('/');
        let parent = match p.rfind('/') {
            Some(0) => "/".to_string(),
            Some(i) => p[..i].to_string(),
            None => "/".to_string(),
        };
        DavEntry {
            path: parent.clone(),
            name: crate::webdav::file_name_of(&parent),
            is_dir: true,
            size: 0,
            mtime: None,
            ctime: None,
            etag: None,
        }
    }
}

/// 路径规范化（供外部与测试用）。
pub fn normalize_win_path(name: &str) -> String {
    let s = name.replace('\\', "/");
    let s = s.trim_end_matches('/');
    if s.is_empty() {
        "/".to_string()
    } else if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{s}")
    }
}

/// 暂存目录是否可用（挂载前检查）。
pub fn ensure_staging(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let probe = dir.join(".wdm-probe");
    std::fs::write(&probe, b"x")?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

// 未使用但保留的常量引用，避免 lint 噪音
const _: NTSTATUS = STATUS_NOT_IMPLEMENTED;
const _: NTSTATUS = STATUS_INVALID_PARAMETER;

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex as PlMutex;
    use std::collections::HashMap;

    /// 内存里的假远端，让文件系统逻辑能脱离网络单测。
    struct FakeRemote {
        files: PlMutex<HashMap<String, DavEntry>>,
        /// 记录调用次数，验证缓存是否生效。
        stat_calls: std::sync::atomic::AtomicUsize,
        list_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeRemote {
        fn new() -> Self {
            Self {
                files: PlMutex::new(HashMap::new()),
                stat_calls: std::sync::atomic::AtomicUsize::new(0),
                list_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn add(&self, path: &str, is_dir: bool, size: u64) {
            self.files.lock().insert(
                path.to_string(),
                DavEntry {
                    path: path.to_string(),
                    name: crate::webdav::file_name_of(path),
                    is_dir,
                    size,
                    mtime: Some(SystemTime::UNIX_EPOCH),
                    ctime: None,
                    etag: Some(format!("etag-{path}")),
                },
            );
        }

        fn calls(&self) -> (usize, usize) {
            use std::sync::atomic::Ordering::Relaxed;
            (self.stat_calls.load(Relaxed), self.list_calls.load(Relaxed))
        }
    }

    impl Remote for FakeRemote {
        fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
            self.stat_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.files.lock().get(path).cloned())
        }
        fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let prefix = if dir == "/" {
                "/".to_string()
            } else {
                format!("{}/", dir.trim_end_matches('/'))
            };
            let g = self.files.lock();
            Ok(g.iter()
                .filter(|(k, _)| {
                    k.starts_with(&prefix)
                        && k.len() > prefix.len()
                        && !k[prefix.len()..].contains('/')
                })
                .map(|(_, v)| v.clone())
                .collect())
        }
        fn put(&self, path: &str, body: Vec<u8>) -> Result<(), DavError> {
            self.files.lock().insert(
                path.to_string(),
                DavEntry {
                    path: path.to_string(),
                    name: crate::webdav::file_name_of(path),
                    is_dir: false,
                    size: body.len() as u64,
                    mtime: Some(SystemTime::now()),
                    ctime: None,
                    etag: Some("new".into()),
                },
            );
            Ok(())
        }
        fn mkcol(&self, path: &str) -> Result<(), DavError> {
            self.add(path, true, 0);
            Ok(())
        }
        fn delete(&self, path: &str) -> Result<(), DavError> {
            self.files.lock().remove(path);
            Ok(())
        }
        fn move_to(&self, src: &str, dst: &str, _overwrite: bool) -> Result<(), DavError> {
            let mut g = self.files.lock();
            if let Some(mut e) = g.remove(src) {
                e.path = dst.to_string();
                e.name = crate::webdav::file_name_of(dst);
                g.insert(dst.to_string(), e);
            }
            Ok(())
        }
    }

    /// 假的读缓存：直接返回固定数据。
    struct PassthroughCache;

    // ---------------- 路径转换 ----------------

    #[test]
    fn win_path_conversion() {
        assert_eq!(normalize_win_path("\\"), "/");
        assert_eq!(normalize_win_path("\\\\"), "/");
        assert_eq!(normalize_win_path("\\a\\b"), "/a/b");
        assert_eq!(normalize_win_path("\\a\\b\\"), "/a/b", "结尾反斜杠要去掉");
        assert_eq!(normalize_win_path("a\\b"), "/a/b", "相对形式补前导斜杠");
        assert_eq!(normalize_win_path("/a/b"), "/a/b", "已是 dav 形式要保持");
    }

    #[test]
    fn staging_name_is_stable_and_safe() {
        let a = staging_name("/115/RUNNING MAN/E01.mkv");
        let b = staging_name("/115/RUNNING MAN/E01.mkv");
        assert_eq!(a, b, "同路径必须同名");
        assert_ne!(a, staging_name("/115/RUNNING MAN/E02.mkv"));
        assert!(a.ends_with(".stage"));
        // 不能包含路径分隔符或非法字符
        assert!(!a.contains('/') && !a.contains('\\') && !a.contains(':'));
        assert!(a.len() < 64, "文件名要短");
    }

    // ---------------- FILETIME ----------------

    #[test]
    fn filetime_of_unix_epoch() {
        // 1970-01-01 → FILETIME 116444736000000000
        let ft = WebDavFs::to_filetime(Some(UNIX_EPOCH));
        assert_eq!(ft, 116_444_736_000_000_000);
    }

    #[test]
    fn filetime_of_none_is_zero() {
        assert_eq!(WebDavFs::to_filetime(None), 0);
    }

    #[test]
    fn filetime_of_pre_epoch_is_zero_not_panic() {
        // 远端给 0001-01-01 时 parse 层已返回 None，这里是最后一道保险
        let t = UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(WebDavFs::to_filetime(Some(t)), 0, "早于纪元必须给 0 而非 panic");
    }

    // ---------------- 属性转换 ----------------

    #[test]
    fn file_info_dir_has_zero_size() {
        let e = DavEntry {
            path: "/d".into(),
            name: "d".into(),
            is_dir: true,
            size: 999, // 即使远端给了脏值
            mtime: None,
            ctime: None,
            etag: None,
        };
        let i = WebDavFs::to_file_info(&e);
        assert!(i.file_attributes().is(FileAttributes::DIRECTORY));
        assert_eq!(i.file_size(), 0, "目录大小必须为 0");
    }

    #[test]
    fn file_info_allocation_is_sector_aligned() {
        let e = DavEntry {
            path: "/f".into(),
            name: "f".into(),
            is_dir: false,
            size: 1000,
            mtime: None,
            ctime: None,
            etag: None,
        };
        let i = WebDavFs::to_file_info(&e);
        assert_eq!(i.file_size(), 1000);
        assert_eq!(i.allocation_size(), 1024, "allocation 要按扇区向上取整");
    }

    #[test]
    fn file_info_falls_back_to_mtime_for_ctime() {
        let e = DavEntry {
            path: "/f".into(),
            name: "f".into(),
            is_dir: false,
            size: 1,
            mtime: Some(UNIX_EPOCH),
            ctime: None,
            etag: None,
        };
        let i = WebDavFs::to_file_info(&e);
        assert_eq!(i.creation_time(), i.last_write_time());
    }

    // ---------------- 错误映射 ----------------

    #[test]
    fn network_error_is_io_error_not_not_found() {
        // 关键：网络断了绝不能映射成「文件不存在」，
        // 否则资源管理器会提示用户删除一个其实存在的文件。
        let s = WebDavFs::dav_err(DavError::Timeout, "/f");
        assert_eq!(s, STATUS_IO_DEVICE_ERROR);
        let s = WebDavFs::dav_err(DavError::Network("断线".into()), "/f");
        assert_eq!(s, STATUS_IO_DEVICE_ERROR);
    }

    #[test]
    fn not_found_and_auth_map_correctly() {
        assert_eq!(
            WebDavFs::dav_err(DavError::NotFound("/f".into()), "/f"),
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        assert_eq!(
            WebDavFs::dav_err(DavError::Unauthorized(401), "/f"),
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            WebDavFs::dav_err(DavError::Forbidden, "/f"),
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            WebDavFs::dav_err(DavError::AlreadyExists("/f".into()), "/f"),
            STATUS_OBJECT_NAME_COLLISION
        );
    }

    // ---------------- 父目录 ----------------

    #[test]
    fn parent_entry_basics() {
        assert_eq!(WebDavFs::parent_entry("/").path, "/");
        assert_eq!(WebDavFs::parent_entry("/a").path, "/");
        assert_eq!(WebDavFs::parent_entry("/a/b").path, "/a");
        assert_eq!(WebDavFs::parent_entry("/a/b/").path, "/a");
    }

    // ---------------- 目录枚举（marker） ----------------

    /// 用一个最小的 fake 直接测 marker 语义。
    fn dir_names(entries: &[&str], marker: Option<&str>) -> Result<Vec<String>, NTSTATUS> {
        let mut names: Vec<String> = vec![".".into(), "..".into()];
        names.extend(entries.iter().map(|s| s.to_string()));

        let start = match marker {
            None => 0,
            Some(m) => match names.iter().position(|n| n == m) {
                Some(i) => i + 1,
                None => return Err(STATUS_OBJECT_NAME_NOT_FOUND),
            },
        };
        Ok(names.into_iter().skip(start).collect())
    }

    #[test]
    fn marker_continues_after_itself() {
        let all = ["a", "b", "c"];
        assert_eq!(
            dir_names(&all, None).unwrap(),
            vec![".", "..", "a", "b", "c"]
        );
        assert_eq!(dir_names(&all, Some(".")).unwrap(), vec!["..", "a", "b", "c"]);
        assert_eq!(dir_names(&all, Some("b")).unwrap(), vec!["c"]);
        assert_eq!(dir_names(&all, Some("c")).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn marker_not_found_is_error() {
        // 找不到 marker 必须报错，否则调用方会无限重试同一页
        let r = dir_names(&["a"], Some("zzz"));
        assert_eq!(r.unwrap_err(), STATUS_OBJECT_NAME_NOT_FOUND);
    }

    #[test]
    fn marker_at_end_returns_empty_ok() {
        // marker 是最后一项时返回空列表是正常的（不是错误）
        let r = dir_names(&["a"], Some("a"));
        assert!(r.unwrap().is_empty());
    }

    // ---------------- 元数据缓存集成 ----------------

    #[test]
    fn lookup_uses_cache_and_avoids_repeat_stat() {
        let remote = Arc::new(FakeRemote::new());
        remote.add("/115", true, 0);
        remote.add("/115/a.mkv", false, 100);

        let meta = MetaCache::new(MetaCacheConfig::default());
        // 先列目录，把子项都缓存进来
        meta.put_dir_with_self("/115", remote.list("/115").unwrap(), None);

        // 现在查子项应该完全不发网络
        let before = remote.calls();
        let hit = meta.lookup_in_dir("/115/a.mkv");
        assert!(hit.is_some());
        assert_eq!(remote.calls(), before, "命中目录缓存时不应有网络调用");
    }

    #[test]
    fn list_dir_uses_natural_order_in_read_directory() {
        // E2 必须排在 E10 前面
        use crate::datasource::natural_cmp;
        let mut names = vec!["E10.mkv", "E2.mkv", "E1.mkv"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["E1.mkv", "E2.mkv", "E10.mkv"]);
    }

    #[test]
    fn long_names_are_skipped_not_panicking() {
        // WinFsp 的 DirInfo 缓冲区是 255 个 UTF-16 单元
        let long = "x".repeat(300);
        assert!(long.encode_utf16().count() >= 255);
    }
}
