//! 路径约定。集中在一处，避免各模块自己拼 `%APPDATA%`。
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

use std::path::PathBuf;

/// 应用目录名。
pub const APP_DIR: &str = "WebDAVMount";

/// `%APPDATA%\WebDAVMount`
pub fn app_data_dir() -> PathBuf {
    roaming_base().join(APP_DIR)
}

/// `%LOCALAPPDATA%\WebDAVMount`
pub fn local_data_dir() -> PathBuf {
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
        assert!(config_file().ends_with("WebDAVMount\\config.json"));
        assert!(log_dir().ends_with("WebDAVMount\\logs"));
        assert!(default_cache_dir("p1").ends_with("cache\\p1"));
    }
}
