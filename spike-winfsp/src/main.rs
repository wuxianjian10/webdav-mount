//! WinFsp 挂载冒烟测试：内存文件系统挂到指定盘符。
//!
//! 验证目标：Rust 能否真正挂出一个盘符，目录枚举与文件读取是否正常。
//! 用法：`spike-winfsp [盘符] [保持秒数]`，默认 `W:` 保持 60 秒。

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use winfsp_wrs::{
    init, u16cstr, CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes,
    FileInfo, FileSystem, FileSystemInterface, Params, PSecurityDescriptor, SecurityDescriptor,
    U16CStr, U16CString, U16Str, VolumeInfo, VolumeParams, NTSTATUS, STATUS_ACCESS_DENIED,
    STATUS_INVALID_DEVICE_REQUEST, STATUS_OBJECT_NAME_NOT_FOUND,
};

const HELLO: &[u8] = b"hello from rust + winfsp_wrs\n";

/// 固定的 FILETIME，避免每次调用取时间
const NOW: u64 = 133_500_000_000_000_000;

fn log(msg: &str) {
    let path = std::env::temp_dir().join("wdm-winfsp-log.txt");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

#[derive(Debug)]
enum Ctx {
    Root,
    Hello,
}

struct MemFs;

fn info(is_dir: bool, size: u64) -> FileInfo {
    let mut i = FileInfo::default();
    i.set_file_attributes(if is_dir {
        FileAttributes::DIRECTORY
    } else {
        FileAttributes::NORMAL
    })
    .set_file_size(size)
    .set_allocation_size(size.div_ceil(512) * 512)
    .set_creation_time(NOW)
    .set_last_access_time(NOW)
    .set_last_write_time(NOW)
    .set_change_time(NOW);
    i
}

impl FileSystemInterface for MemFs {
    type FileContext = Arc<Ctx>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    const CREATE_DEFINED: bool = true;
    const OPEN_DEFINED: bool = true;
    const OVERWRITE_DEFINED: bool = true;
    const CLOSE_DEFINED: bool = true;
    const CLEANUP_DEFINED: bool = true;
    const READ_DEFINED: bool = true;
    const FLUSH_DEFINED: bool = true;
    const GET_FILE_INFO_DEFINED: bool = true;
    const READ_DIRECTORY_DEFINED: bool = true;

    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        log("get_volume_info: enter");
        let label: Vec<u16> = "WebDAVMount".encode_utf16().collect();
        let r = VolumeInfo::new(
            1024 * 1024 * 1024,
            512 * 1024 * 1024,
            U16Str::from_slice(&label),
        )
        .map_err(|_| STATUS_INVALID_DEVICE_REQUEST);
        log(&format!("get_volume_info: {:?}", r.is_ok()));
        r
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        let name = file_name.to_string_lossy();
        log(&format!("get_security_by_name: {name:?}"));
        match name.as_str() {
            "\\" => Ok((
                FileAttributes::DIRECTORY,
                PSecurityDescriptor::default(),
                false,
            )),
            "\\hello.txt" => Ok((
                FileAttributes::NORMAL,
                PSecurityDescriptor::default(),
                false,
            )),
            _ => {
                log("  -> NOT_FOUND");
                Err(STATUS_OBJECT_NAME_NOT_FOUND)
            }
        }
    }

    /// WinFsp 的 IRP_MJ_CREATE 主入口。`FILE_OPEN` 也会走这里，
    /// 只实现 `open` 的话整个卷会返回 STATUS_INVALID_DEVICE_REQUEST。
    fn create(
        &self,
        file_name: &U16CStr,
        _create_file_info: CreateFileInfo,
        _security_descriptor: SecurityDescriptor,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let name = file_name.to_string_lossy();
        log(&format!("create: {name:?}"));
        match name.as_str() {
            "\\" => Ok((Arc::new(Ctx::Root), info(true, 0))),
            "\\hello.txt" => Ok((Arc::new(Ctx::Hello), info(false, HELLO.len() as u64))),
            _ => {
                log("  -> NOT_FOUND");
                Err(STATUS_OBJECT_NAME_NOT_FOUND)
            }
        }
    }

    /// WinFsp 的 `FspFileSystemOpCreate` 要求 Create/Open/Overwrite 三者齐备，
    /// 缺 Overwrite 的话整个卷所有请求都返回 STATUS_INVALID_DEVICE_REQUEST。
    fn overwrite(
        &self,
        _file_context: Self::FileContext,
        _file_attributes: FileAttributes,
        _replace_file_attributes: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        log("overwrite -> ACCESS_DENIED (read-only)");
        Err(STATUS_ACCESS_DENIED)
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: CreateOptions,
        _granted_access: FileAccessRights,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let name = file_name.to_string_lossy();
        log(&format!("open: {name:?}"));
        match name.as_str() {
            "\\" => Ok((Arc::new(Ctx::Root), info(true, 0))),
            "\\hello.txt" => Ok((Arc::new(Ctx::Hello), info(false, HELLO.len() as u64))),
            _ => {
                log("  -> NOT_FOUND");
                Err(STATUS_OBJECT_NAME_NOT_FOUND)
            }
        }
    }

    fn close(&self, _file_context: Self::FileContext) {
        log("close");
    }

    fn cleanup(
        &self,
        _file_context: Self::FileContext,
        _file_name: Option<&U16CStr>,
        _flags: winfsp_wrs::CleanupFlags,
    ) {
        log("cleanup");
    }

    fn read(
        &self,
        file_context: Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<usize, NTSTATUS> {
        log(&format!("read: offset={offset} len={}", buffer.len()));
        let Ctx::Hello = *file_context else {
            log("  -> INVALID (not a file)");
            return Err(STATUS_INVALID_DEVICE_REQUEST);
        };
        let offset = offset as usize;
        if offset >= HELLO.len() {
            return Ok(0);
        }
        let n = buffer.len().min(HELLO.len() - offset);
        buffer[..n].copy_from_slice(&HELLO[offset..offset + n]);
        Ok(n)
    }

    fn flush(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        log("flush");
        self.get_file_info(file_context)
    }

    fn get_file_info(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        log("get_file_info");
        Ok(match *file_context {
            Ctx::Root => info(true, 0),
            Ctx::Hello => info(false, HELLO.len() as u64),
        })
    }

    fn read_directory(
        &self,
        _file_context: Self::FileContext,
        marker: Option<&U16CStr>,
        mut add_dir_info: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        log(&format!(
            "read_directory: marker={:?}",
            marker.map(|m| m.to_string_lossy())
        ));

        // 条目顺序必须稳定，marker 续读才能定位。
        let entries = [
            (".", true, 0u64),
            ("..", true, 0),
            ("hello.txt", false, HELLO.len() as u64),
        ];

        // marker 是上一次枚举最后返回的那一项，本轮要从它的下一项开始。
        // 找不到 marker 必须返回 STATUS_OBJECT_NAME_NOT_FOUND，否则调用方会一直重试同一页。
        let start = match marker {
            None => 0,
            Some(m) => {
                let name = m.to_string_lossy();
                match entries.iter().position(|(n, _, _)| *n == name) {
                    Some(i) => i + 1,
                    None => {
                        log(&format!("  marker {name} not found -> NOT_FOUND"));
                        return Err(STATUS_OBJECT_NAME_NOT_FOUND);
                    }
                }
            }
        };

        for (name, is_dir, size) in entries.iter().skip(start) {
            let more = add_dir_info(DirInfo::from_str(info(*is_dir, *size), name));
            log(&format!("  add {name}: more={more}"));
            if !more {
                break;
            }
        }
        Ok(())
    }
}

fn main() {
    let letter = std::env::args().nth(1).unwrap_or_else(|| "W:".to_string());
    let secs: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);

    let _ = std::fs::remove_file(std::env::temp_dir().join("wdm-winfsp-log.txt"));

    if let Err(e) = init() {
        eprintln!("winfsp init failed: {e:?}");
        std::process::exit(1);
    }
    log("init ok");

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
        .set_read_only_volume(true)
        .set_post_cleanup_when_modified_only(false)
        .set_flush_and_purge_on_cleanup(false)
        .set_pass_query_directory_pattern(false);
    let _ = vp.set_file_system_name(u16cstr!("WebDAVMount"));

    let params = Params {
        volume_params: vp,
        ..Default::default()
    };

    let mountpoint = U16CString::from_str(&letter).expect("bad drive letter");
    let fs = match FileSystem::start(params, Some(mountpoint.as_ucstr()), MemFs) {
        Ok(fs) => fs,
        Err(status) => {
            eprintln!("mount failed: 0x{:08x}", status as u32);
            std::process::exit(1);
        }
    };

    log("MOUNTED");
    println!("MOUNTED at {letter}");
    println!("holding for {secs}s ...");
    std::thread::sleep(Duration::from_secs(secs));

    fs.stop();
    log("UNMOUNTED");
    println!("UNMOUNTED");
}
