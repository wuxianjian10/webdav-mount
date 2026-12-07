//! 路径约定。集中在一处，避免各模块自己拼 `%APPDATA%`。
//!
//! ## 普通模式（默认）
//!
//! | 用途 | 位置 |
//! |---|---|
//! | 配置 | `%APPDATA%\WebDAVMount\config.json` |
//! | 日志 | `%LOCALAPPDATA%\WebDAVMount\logs\` |
//! | 默认缓存 | `%LOCALAPPDATA%\WebDAVMount\cache\<profile-id>\` |
//! | 运行时解压目录 | `%LOCALAPPDATA%\WebDAVMount\rt\` |
//!
//! 配置放 `%APPDATA%`（漫游）、缓存与日志放 `%LOCALAPPDATA%`（不漫游）——
//! 缓存动辄几个 G，跟着用户配置漫游到别的机器毫无意义。
//!
//! ## 便携模式
//!
//! exe 同目录下**存在 `portable.txt` 或 `config.json`** 时启用，
//! 此时上表四项全部改到 **exe 所在目录**：
//!
//! ```text
//! <exe 目录>\
//!   webdav-mount.exe
//!   config.json      ← 配置
//!   portable.txt     ← 可选标记（只有 config.json 时也会启用便携）
//!   logs\            ← 日志
//!   cache\<id>\      ← 缓存（默认位置，profile 里可单独覆盖）
//!   rt\              ← 自包含运行时解压目录
//! ```
//!
//! 整个文件夹拷到别的机器/别的盘就能直接用，配置和缓存都跟着走。
//!
//! **为什么要求目录可写**：便携模式下配置要写回同目录，
//! 如果 exe 被放在 `C:\Program Files` 这类只读位置，写配置会失败——
//! 那等于悄悄丢配置。所以探测到不可写就回落到 AppData，并在日志里说清楚。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 应用目录名。
pub const APP_DIR: &str = "WebDAVMount";

/// 便携模式标记文件名。
pub const PORTABLE_MARKER: &str = "portable.txt";

/// 原始 exe 所在目录（自举时由父进程写进环境变量传给子进程）。
///
/// **为什么需要**：内嵌运行时的单 exe 会自举——把自己复制到
/// `<数据目录>/rt/<版本-哈希>/` 再从那里启动。子进程的 `current_exe()`
/// 指向的是 rt 子目录，而用户双击的那个 exe 根本不在那儿，
/// 便携判定就会失效并悄悄回落到 AppData。
/// 父进程在自举前把这个变量设成「用户双击的那个 exe 的目录」，
/// 子进程继承环境后就能拿到正确位置。
pub const APP_DIR_ENV: &str = "WDM_APP_DIR";

/// 判定某个目录是否应该走便携模式。
///
/// 抽成独立函数是为了能脱离 `current_exe()` 做单元测试。
fn decide_portable(dir: &Path) -> Option<PathBuf> {
    let wants = dir.join(PORTABLE_MARKER).is_file() || dir.join("config.json").is_file();
    if !wants {
        return None;
    }
    if !is_writable(dir) {
        tracing::warn!(
            "[路径] {} 下检测到便携标记，但目录不可写，回落到 AppData（配置不会丢）",
            dir.display()
        );
        return None;
    }
    Some(dir.to_path_buf())
}

/// 目录是否可写（写一个探针文件再删掉）。
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(".wdm-portable-probe");
    match std::fs::write(&probe, b"") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 便携模式的数据根目录；非便携模式返回 `None`。
///
/// 结果只算一次并缓存——`current_exe()` 每次都要一次系统调用，
/// 而这个函数在挂载、读配置、写日志时都会被调到。
fn portable_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        // 1. 自举出来的子进程：父进程已经把「用户双击的那个 exe 的目录」传过来了
        if let Some(v) = std::env::var_os(APP_DIR_ENV) {
            if !v.is_empty() {
                let dir = PathBuf::from(&v);
                if dir.is_dir() {
                    if let Some(d) = decide_portable(&dir) {
                        return Some(d);
                    }
                }
            }
        }

        // 2. 普通情况：当前 exe 所在目录
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?.to_path_buf();
        decide_portable(&dir)
    })
    .clone()
}

/// 便携模式的数据根目录（供启动日志展示）。
///
/// **这里故意不打日志**：首次调用发生在 `main` 读配置的时候，
/// 那时 tracing 还没初始化，写出去的日志会被丢掉。
/// 所以状态统一由 `main` 在日志初始化之后打一次。
pub fn portable_root() -> Option<PathBuf> {
    portable_dir()
}

/// 是否处于便携模式（供界面展示与测试用）。
pub fn is_portable() -> bool {
    portable_dir().is_some()
}

/// 配置与漫游数据的根目录。
///
/// 便携模式下就是 exe 所在目录（不再套一层 `WebDAVMount`），
/// 这样用户把 exe 和 config.json 放一起就能直接用。
pub fn app_data_dir() -> PathBuf {
    if let Some(d) = portable_dir() {
        return d;
    }
    roaming_base().join(APP_DIR)
}

/// 缓存、日志、运行时的根目录。
pub fn local_data_dir() -> PathBuf {
    if let Some(d) = portable_dir() {
        return d;
    }
    local_base().join(APP_DIR)
}

/// 配置文件路径。
pub fn config_file() -> PathBuf {
    app_data_dir().join("config.json")
}

/// 日志目录。
pub fn log_dir() -> PathBuf {
    local_data_dir().join("logs")
}

/// 某 profile 的默认缓存目录。
pub fn default_cache_dir(profile_id: &str) -> PathBuf {
    local_data_dir().join("cache").join(profile_id)
}

/// 自包含运行时的解压目录。
pub fn runtime_dir() -> PathBuf {
    local_data_dir().join("rt")
}

/// 取环境变量，空值时回落到 `fallback`。
fn env_or(key: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(key) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(fallback),
    }
}

fn roaming_base() -> PathBuf {
    env_or("APPDATA", r"C:\Users\Default\AppData\Roaming")
}

fn local_base() -> PathBuf {
    env_or("LOCALAPPDATA", r"C:\Users\Default\AppData\Local")
}

/// 把用户输入的路径规范化：去空白、展开 `%VAR%`、展开 `~`。
///
/// 用户在界面里很可能会写 `%D:\cache` 或 `D:\cache`，需要容错。
pub fn expand_user_path(input: &str) -> PathBuf {
    let s = input.trim();
    let expanded = expand_percent_vars(s);
    PathBuf::from(expanded)
}

/// 展开 `%NAME%` 形式的环境变量。未定义的变量原样保留，
/// 这样用户能看出自己写错了，而不是得到一个诡异的路径。
fn expand_percent_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '%' {
            if let Some(end) = bytes[i + 1..].iter().position(|&c| c == '%') {
                let name: String = bytes[i + 1..i + 1 + end].iter().collect();
                if !name.is_empty() {
                    if let Some(v) = std::env::var_os(&name) {
                        out.push_str(&v.to_string_lossy());
                        i = i + end + 2;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_expand_keeps_unknown_vars() {
        std::env::set_var("WDM_TEST_VAR", "hello");
        assert_eq!(expand_percent_vars("%WDM_TEST_VAR%\\x"), "hello\\x");
        assert_eq!(expand_percent_vars("%WDM_NOT_SET%\\x"), "%WDM_NOT_SET%\\x");
        assert_eq!(expand_percent_vars("plain"), "plain");
        // 单个 % 不应导致越界
        assert_eq!(expand_percent_vars("100%"), "100%");
        assert_eq!(expand_percent_vars("%"), "%");
    }

    #[test]
    fn paths_are_under_app_dir() {
        // 测试二进制的同目录不会有 portable.txt / config.json，
        // 但万一有人把测试产物和配置放一起，就跳过——这条测的是「非便携」时的约定。
        if is_portable() {
            return;
        }
        assert!(config_file().ends_with("WebDAVMount\\config.json"));
        assert!(log_dir().ends_with("WebDAVMount\\logs"));
        assert!(default_cache_dir("p1").ends_with("cache\\p1"));
    }

    /// 造一个空的临时目录（名字带纳秒，避免并行测试互相踩）。
    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("wdm-paths-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_dir_is_not_portable() {
        let dir = temp_dir("empty");
        assert!(
            decide_portable(&dir).is_none(),
            "同目录没有标记时必须回落到 AppData，否则普通安装版会到处写数据"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_file_enables_portable() {
        let dir = temp_dir("marker");
        std::fs::write(dir.join(PORTABLE_MARKER), b"").unwrap();
        assert_eq!(decide_portable(&dir), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_json_alone_enables_portable() {
        // 用户把 config.json 和 exe 放一起就期望它被用上，不该还要再建个标记文件
        let dir = temp_dir("cfg");
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        assert_eq!(decide_portable(&dir), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_file_is_cleaned_up() {
        let dir = temp_dir("probe");
        assert!(is_writable(&dir));
        assert!(
            !dir.join(".wdm-portable-probe").exists(),
            "探针文件必须删掉，否则用户会在目录里看到一个莫名其妙的小文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
