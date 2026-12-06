//! WinFsp 驱动探测。
//!
//! ## 方案背景
//!
//! 原计划是「exe 内嵌 WinFsp 安装包，首次自动静默安装」。审计后发现用户机器上
//! **RaiDrive 已经装了 WinFsp 2.2，并且 H 盘正挂着一个 WebDAV**。
//! 内嵌安装包会带来两个问题：
//!
//! 1. 内嵌版本与已装版本不一致时，覆盖安装/降级会**直接打断 RaiDrive 的挂载**；
//! 2. 静默装驱动需要管理员提权，会触发 UAC 弹窗，和「双击即用」的体验冲突。
//!
//! 所以改成：**探测复用，不内嵌安装包**。
//! - 已装 → 直接用（`winfsp_wrs::init()` 内部就是从注册表读路径 + `LoadLibraryW`）
//! - 未装 → 给明确的下载引导，不静默安装、不动别人的驱动
//!
//! ## 探测什么
//!
//! | 项 | 用途 |
//! |---|---|
//! | 注册表 `InstallDir` | 判断是否安装、拿 DLL 路径 |
//! | DLL 是否存在 | 排除「注册表残留但文件被删」 |
//! | DLL 版本号 | 诊断面板展示；判断是否低于最低可用版本 |
//! | 盘符是否空闲 | 自动分配盘符、避免撞车 |
//!
//! ## 为什么不用 `fsptool lsvol`
//!
//! `fsptool` 是 WinFsp 自带的命令行工具，解析它的输出既脆弱又依赖外部进程。
//! 判断盘符是否空闲用 `GetLogicalDrives` 位掩码就够了——
//! 我们只关心「这个字母有没有被占用」，不关心它是不是 WinFsp 挂的。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::LibraryLoader::LoadLibraryExW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    KEY_WOW64_32KEY, REG_VALUE_TYPE,
};

/// 最低可用版本。低于这个版本的 WinFsp 缺少我们要用的接口，或有已知缺陷。
pub const MIN_VERSION: (u16, u16) = (2, 0);

/// WinFsp 注册表键（32 位视图，64 位系统上 WinFsp 也写这里）。
const REG_KEY: &str = r"SOFTWARE\WOW6432Node\WinFsp";
const REG_VALUE_INSTALL_DIR: &str = "InstallDir";

/// 探测结果。
#[derive(Debug, Clone)]
pub struct WinFspStatus {
    /// 是否可用（注册表有记录 + DLL 存在 + 能加载）。
    pub available: bool,
    /// 安装目录。
    pub install_dir: Option<PathBuf>,
    /// 我们要用的那个架构的 DLL 路径。
    pub dll_path: Option<PathBuf>,
    /// 版本号 `(major, minor, build, revision)`。
    pub version: Option<(u16, u16, u16, u16)>,
    /// 版本字符串，便于直接显示。
    pub version_text: String,
    /// 不可用的原因（给用户看的中文说明）。
    pub problem: Option<String>,
}

impl WinFspStatus {
    /// 能否满足挂载要求（可用且版本不低于 [`MIN_VERSION`]）。
    pub fn ok(&self) -> bool {
        if !self.available {
            return false;
        }
        match self.version {
            Some((maj, min, ..)) => (maj, min) >= MIN_VERSION,
            // 拿不到版本但 DLL 能加载：按可用处理，不因版本探测失败而拦用户
            None => true,
        }
    }

    /// 给用户看的一句话状态。
    pub fn summary(&self) -> String {
        if self.ok() {
            format!("WinFsp {} 已就绪", self.version_text)
        } else if let Some(p) = &self.problem {
            p.clone()
        } else {
            format!(
                "WinFsp 版本过低（{}），需要 {}.{} 或更高",
                self.version_text, MIN_VERSION.0, MIN_VERSION.1
            )
        }
    }
}

/// 探测 WinFsp 是否可用。
pub fn detect() -> WinFspStatus {
    let dll_name = dll_name_for_arch();

    // 1. 读注册表
    let install_dir = match read_install_dir() {
        Ok(v) => v,
        Err(e) => {
            return WinFspStatus {
                available: false,
                install_dir: None,
                dll_path: None,
                version: None,
                version_text: String::new(),
                problem: Some(format!(
                    "未检测到 WinFsp 驱动（{e}）。请先安装 WinFsp：https://winfsp.dev/"
                )),
            };
        }
    };

    // 2. DLL 是否存在
    let dll_path = install_dir.join("bin").join(dll_name);
    if !dll_path.is_file() {
        return WinFspStatus {
            available: false,
            install_dir: Some(install_dir),
            dll_path: None,
            version: None,
            version_text: String::new(),
            problem: Some(format!(
                "WinFsp 注册表记录存在，但找不到 {}。驱动可能被不完整卸载，请重新安装 WinFsp。",
                dll_path.display()
            )),
        };
    }

    // 3. 能否真正加载（架构不匹配、文件损坏都会在这里暴露）
    if let Err(e) = probe_load(&dll_path) {
        return WinFspStatus {
            available: false,
            install_dir: Some(install_dir),
            dll_path: Some(dll_path),
            version: None,
            version_text: String::new(),
            problem: Some(format!("WinFsp DLL 无法加载：{e}")),
        };
    }

    let version = file_version(&dll_path);
    let version_text = version
        .map(|(a, b, c, d)| format!("{a}.{b}.{c}.{d}"))
        .unwrap_or_else(|| "未知版本".to_string());

    let mut status = WinFspStatus {
        available: true,
        install_dir: Some(install_dir),
        dll_path: Some(dll_path),
        version,
        version_text,
        problem: None,
    };

    if !status.ok() {
        status.problem = Some(format!(
            "WinFsp 版本过低（{}），需要 {}.{} 或更高。请升级 WinFsp。",
            status.version_text, MIN_VERSION.0, MIN_VERSION.1
        ));
    }

    status
}

/// 当前进程架构对应的 WinFsp DLL 名。
fn dll_name_for_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        // 理论上不会走到这里（build.rs 已经 panic），兜底用 x64
        _ => "winfsp-x64.dll",
    }
}

/// 从注册表读 `InstallDir`。
fn read_install_dir() -> anyhow::Result<PathBuf> {
    let subkey: Vec<u16> = to_wide(REG_KEY);
    let value_name: Vec<u16> = to_wide(REG_VALUE_INSTALL_DIR);

    // KEY_WOW64_32KEY：即使我们的进程是 64 位，也要读 32 位视图，
    // 因为 WinFsp 的安装程序固定写在 WOW6432Node 下。
    let mut hkey = HKEY::default();
    // SAFETY: subkey 是以 NUL 结尾的宽字符串；hkey 由我们关闭
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ | KEY_WOW64_32KEY,
            &mut hkey,
        )
    };
    if rc.is_err() {
        return Err(anyhow::anyhow!("注册表项 {} 不存在", REG_KEY));
    }

    // 先问长度
    let mut data_len: u32 = 0;
    let mut ty = REG_VALUE_TYPE::default();
    // SAFETY: 传 null 缓冲区 + 长度指针是 RegQueryValueExW 的标准「查询大小」用法
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut data_len),
        )
    };
    if rc.is_err() || data_len == 0 {
        // SAFETY: hkey 已成功打开
        unsafe { let _ = RegCloseKey(hkey); }
        return Err(anyhow::anyhow!("注册表项缺少 InstallDir"));
    }

    let mut buf = vec![0u8; data_len as usize];
    // SAFETY: buf 长度与 data_len 一致，RegQueryValueExW 按字节写
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut data_len),
        )
    };
    // SAFETY: hkey 已成功打开，只关闭一次
    unsafe { let _ = RegCloseKey(hkey); }

    if rc.is_err() {
        return Err(anyhow::anyhow!("读取 InstallDir 失败"));
    }

    // REG_SZ 是 UTF-16LE，可能带结尾 NUL，可能不带
    let u16s: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    let s = String::from_utf16_lossy(&u16s);
    if s.trim().is_empty() {
        return Err(anyhow::anyhow!("InstallDir 为空"));
    }
    Ok(PathBuf::from(s.trim()))
}

/// 尝试加载 DLL 再立刻释放，确认它可用。
///
/// 用 `LOAD_LIBRARY_AS_DATAFILE` 的反面对比：这里要真正 `LoadLibrary`，
/// 因为我们要验证的是「依赖都能解析、架构匹配」，而不仅仅是文件存在。
fn probe_load(path: &Path) -> anyhow::Result<()> {
    use windows::Win32::System::LibraryLoader::LOAD_WITH_ALTERED_SEARCH_PATH;

    let wide = wide_from_path(path);
    // SAFETY: wide 以 NUL 结尾；加载成功后必须 FreeLibrary，且只释放一次
    unsafe {
        let h: HMODULE = LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let _ = FreeLibrary(h);
    }
    Ok(())
}

/// 读 DLL 的文件版本号。
fn file_version(path: &Path) -> Option<(u16, u16, u16, u16)> {
    let wide = wide_from_path(path);

    // SAFETY:
    // - GetFileVersionInfoSizeW 返回所需缓冲区大小，0 表示失败
    // - GetFileVersionInfoW 写入 buf，缓冲区大小与查询结果一致
    // - VerQueryValueW 返回的指针指向 buf 内部，生命周期受 buf 约束，
    //   我们在同一个作用域内读完就丢弃
    unsafe {
        let mut handle: u32 = 0;
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle));
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            Some(handle),
            size,
            buf.as_mut_ptr() as *mut _,
        )
        .ok()?;

        let subblock = to_wide("\\");
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        // 注意：`VerQueryValueW` 在 windows 里绑定成返回 `BOOL`，
        // `BOOL::ok()` 给的是 `Result<()>` 而不是 `Option`，所以这里直接看布尔值。
        let ok = VerQueryValueW(
            buf.as_ptr() as *const std::ffi::c_void,
            PCWSTR(subblock.as_ptr()),
            &mut ptr,
            &mut len,
        )
        .as_bool();
        if !ok {
            return None;
        }

        if ptr.is_null() || (len as usize) < 8 {
            return None;
        }

        // VS_FIXEDFILEINFO 的前 4 个字段：
        // dwSignature(u32) dwStrucVersion(u32) dwFileVersionMS(u32) dwFileVersionLS(u32)
        let words = std::slice::from_raw_parts(ptr as *const u32, 4);
        let ms = words[2];
        let ls = words[3];
        Some((
            (ms >> 16) as u16,
            (ms & 0xFFFF) as u16,
            (ls >> 16) as u16,
            (ls & 0xFFFF) as u16,
        ))
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn wide_from_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

// ---------------------------------------------------------------------------
// 盘符分配
// ---------------------------------------------------------------------------

/// 当前已被占用的盘符位掩码（bit0 = A:，bit25 = Z:）。
pub fn logical_drives_mask() -> u32 {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    // SAFETY: 无参数、无失败可能
    unsafe { GetLogicalDrives() }
}

/// 某个盘符是否空闲。
pub fn is_letter_free(letter: char) -> bool {
    let up = letter.to_ascii_uppercase();
    if !up.is_ascii_alphabetic() {
        return false;
    }
    let bit = 1u32 << (up as u32 - 'A' as u32);
    logical_drives_mask() & bit == 0
}

/// 自动挑一个空闲盘符。
///
/// 从 Z 往 D 扫：用户机器上 C 是系统盘、D/E 常被数据盘和光驱占着，
/// 从高字母往下找最不容易撞上「看起来像系统盘」的位置。
///
/// 跳过 `I`（和数字 1 长得太像，命令行里容易搞错）。
pub fn pick_free_letter() -> Option<char> {
    const SKIP: &[char] = &['I'];
    for c in ('D'..='Z').rev() {
        if SKIP.contains(&c) {
            continue;
        }
        if is_letter_free(c) {
            return Some(c);
        }
    }
    None
}

/// 把 `W` / `w` / `W:` 统一成大写单字母。非法返回 `None`。
pub fn normalize_letter(input: &str) -> Option<char> {
    let t = input.trim().trim_end_matches(':').trim();
    let mut chars = t.chars();
    let c = chars.next()?;
    if chars.next().is_some() || !c.is_ascii_alphabetic() {
        return None;
    }
    Some(c.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_letter_accepts_common_forms() {
        assert_eq!(normalize_letter("W"), Some('W'));
        assert_eq!(normalize_letter("w"), Some('W'));
        assert_eq!(normalize_letter("W:"), Some('W'));
        assert_eq!(normalize_letter(" w: "), Some('W'));
        assert_eq!(normalize_letter(""), None);
        assert_eq!(normalize_letter("WW"), None);
        assert_eq!(normalize_letter("1"), None);
        assert_eq!(normalize_letter(":"), None);
    }

    #[test]
    fn c_drive_is_never_free() {
        // C 盘必然存在；这条断言同时验证位掩码的位序没搞反
        assert!(!is_letter_free('C'));
        assert!(!is_letter_free('c'));
    }

    #[test]
    fn mask_bit_order_is_a_to_z() {
        let mask = logical_drives_mask();
        // C 是第 3 个字母 → bit 2
        assert_ne!(mask & (1 << 2), 0, "C 盘应被标记为已占用");
    }

    #[test]
    fn picked_letter_is_free_and_not_i() {
        if let Some(c) = pick_free_letter() {
            assert!(is_letter_free(c));
            assert_ne!(c, 'I');
            assert!(c >= 'D' && c <= 'Z');
        }
        // 26 个盘符全满时返回 None，不 panic
    }

    #[test]
    fn detect_does_not_panic() {
        // 不管装没装，探测都不能 panic
        let s = detect();
        if s.available {
            assert!(s.dll_path.is_some());
            assert!(s.install_dir.is_some());
        } else {
            assert!(s.problem.is_some(), "不可用时必须给出原因");
        }
    }
}
