//! 开机自启（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
//!
//! ## 为什么用 HKCU 而不是任务计划或服务
//!
//! - **不需要管理员权限**。任务计划里「不管用户是否登录都运行」需要 SYSTEM 或
//!   管理员；服务更是如此。而挂载 WebDAV 是**当前用户**的事（DPAPI 密码只有
//!   当前用户能解、盘符只在当前会话可见），用 HKCU 语义上正好。
//! - **不需要额外进程**。服务方式要额外做会话切换，复杂度远超收益。
//!
//! ## 写什么值
//!
//! 值内容是「exe 完整路径 + `--minimized`」，整体加引号。
//! 加引号是必须的：路径里只要有空格（`C:\Program Files\...`），
//! 不加引号 Windows 会把前半截当成程序名，启动直接失败。
//!
//! `--minimized` 让开机启动时直接进托盘，不弹主窗口。

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "WebDAVMount";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_run_key(access: REG_SAM_FLAGS) -> Result<HKEY> {
    let mut key = HKEY::default();
    let path = wide(RUN_KEY);
    // SAFETY: path 是以 NUL 结尾的宽字符串；key 由 RegCloseKey 关闭
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            access,
            &mut key,
        )
    };
    if rc != ERROR_SUCCESS {
        anyhow::bail!("打开注册表 Run 项失败：{rc:?}");
    }
    Ok(key)
}

/// 当前 exe 路径。
pub fn exe_path() -> Result<std::path::PathBuf> {
    std::env::current_exe().context("取当前 exe 路径失败")
}

/// 拼出注册表里应该写的命令行。
fn command_line() -> Result<String> {
    let exe = exe_path()?;
    Ok(format!("\"{}\" --minimized", exe.display()))
}

/// 读取当前注册表里的启动命令（未设置返回 `None`）。
pub fn current_command() -> Option<String> {
    let key = open_run_key(KEY_READ).ok()?;
    let name = wide(VALUE_NAME);
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let mut ty = REG_SZ;

    // SAFETY: buf 长度以字节计并通过 len 传入；REG_SZ 内容为宽字符
    let rc = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len),
        )
    };
    // SAFETY: key 由 open_run_key 打开，这里是唯一一次关闭
    unsafe {
        let _ = RegCloseKey(key);
    }

    if rc != ERROR_SUCCESS {
        return None;
    }
    let chars = (len as usize / 2).saturating_sub(1).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..chars]);
    let s = s.trim_end_matches('\0').to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 是否已启用自启。
pub fn is_enabled() -> bool {
    current_command().is_some()
}

/// 自启命令是否指向**当前这个** exe。
///
/// 用户把程序挪了位置后，旧的自启项会指向一个不存在的路径，
/// 这时界面上「已开启」是假的，必须能识别出来并提示重新登记。
pub fn points_to_current_exe() -> bool {
    match (current_command(), command_line()) {
        (Some(cur), Ok(now)) => cur.eq_ignore_ascii_case(&now),
        _ => false,
    }
}

/// 开启自启。
pub fn enable() -> Result<()> {
    let cmd = command_line()?;
    let key = open_run_key(KEY_SET_VALUE)?;
    let name = wide(VALUE_NAME);
    let data = wide(&cmd);

    // REG_SZ 的数据必须**含结尾 NUL**（字节数 = (字符数 + 1) * 2）。
    // 投影后的 RegSetValueExW 直接吃 `&[u8]`，长度由切片长度决定，
    // 所以这里手动把 NUL 算进去。
    let bytes: Vec<u8> = data.iter().flat_map(|c| c.to_le_bytes()).collect();

    // SAFETY: bytes 是以 NUL 结尾的宽字符串的字节视图，长度与内容一致
    let rc = unsafe {
        RegSetValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            REG_SZ,
            Some(bytes.as_slice()),
        )
    };
    // SAFETY: 唯一一次关闭
    unsafe {
        let _ = RegCloseKey(key);
    }
    if rc != ERROR_SUCCESS {
        anyhow::bail!("写入自启项失败：{rc:?}");
    }
    tracing::info!("已开启开机自启：{cmd}");
    Ok(())
}

/// 关闭自启。
pub fn disable() -> Result<()> {
    let key = open_run_key(KEY_SET_VALUE)?;
    let name = wide(VALUE_NAME);
    // SAFETY: 删除不存在的值会返回错误码，忽略即可
    let rc = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
    // SAFETY: 唯一一次关闭
    unsafe {
        let _ = RegCloseKey(key);
    }
    if rc != ERROR_SUCCESS {
        tracing::debug!("删除自启项返回 {rc:?}（可能本来就不存在）");
    }
    tracing::info!("已关闭开机自启");
    Ok(())
}

/// 按期望状态设置。
pub fn set_enabled(on: bool) -> Result<()> {
    if on {
        enable()
    } else {
        disable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_is_quoted_and_minimized() {
        let cmd = command_line().unwrap();
        assert!(cmd.starts_with('"'), "路径必须加引号：{cmd}");
        assert!(cmd.ends_with("\" --minimized"), "应带 --minimized：{cmd}");
        // 引号数量必须是偶数
        assert_eq!(cmd.matches('"').count(), 2);
    }

    #[test]
    fn wide_strings_are_nul_terminated() {
        let w = wide("abc");
        assert_eq!(w.len(), 4);
        assert_eq!(w[3], 0);
    }

    // 注意：不在单测里真的写注册表——那会污染用户机器。
    // enable/disable 的正确性靠实机验证。
}
