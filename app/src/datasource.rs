//! 数据源抽象。
//!
//! 缓存引擎需要向远端要数据，但它**不应该**直接依赖 `reqwest`：
//!
//! 1. **可测性**。缓存淘汰、顺序读检测、下一集预取这些逻辑必须在
//!    不起 HTTP 服务、不挂载的情况下验证。用 trait 隔离后，单测可以塞一个
//!    内存里的假数据源，把「文件有多大、哪些块被请求过」都记下来断言。
//! 2. **可替换**。将来若要支持非 WebDAV 后端（SMB、对象存储），
//!    只需再加一个实现。
//!
//! ## 为什么方法这么少
//!
//! 缓存引擎真正需要的只有三件事：知道文件多大（`stat`）、
//! 按区间取字节（`read_range`）、列目录（`list`，用于找下一集）。
//! 写路径不在这里——写缓存有自己的一套，见 [`crate::cache::WriteCache`]。

use crate::webdav::{DavEntry, DavError, WebDavClient};

/// 远端数据源。
pub trait DataSource: Send + Sync {
    /// 取条目属性。路径不存在返回 `Ok(None)`。
    fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError>;

    /// 按区间读取。
    ///
    /// 返回 `Ok(None)` 表示**服务端不支持 Range**（返回了 200 整文件），
    /// 调用方需要自己退回整文件读。这是缓存引擎必须处理的情况，
    /// 因为有些简陋的 WebDAV 实现会忽略 `Range` 头。
    fn read_range(&self, path: &str, offset: u64, len: u64)
        -> Result<Option<Vec<u8>>, DavError>;

    /// **后台**优先级的区间读（预取用）。
    ///
    /// 与 [`Self::read_range`] 的区别：会主动给前台读让路。
    /// 前台有请求在途、或远端正在风控冷却时，它会放弃并返回
    /// [`DavError::Throttled`]，调用方应跳过这一块。
    ///
    /// 默认实现退回前台读——测试用的假数据源不需要区分优先级。
    fn read_range_bg(
        &self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, DavError> {
        self.read_range(path, offset, len)
    }

    /// 整文件读取（Range 不可用时的退路）。
    fn read_all(&self, path: &str) -> Result<Vec<u8>, DavError>;

    /// 列目录（不含目录自身）。
    fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError>;

    /// 风控/上游故障协调器的状态快照（健康摘要用）。
    ///
    /// 默认 `None`：测试用的假数据源没有协调器。
    fn governor_snapshot(&self) -> Option<crate::governor::GovSnapshot> {
        None
    }
}

impl DataSource for WebDavClient {
    fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
        WebDavClient::stat(self, path)
    }

    fn read_range(
        &self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, DavError> {
        WebDavClient::read_range(self, path, offset, len)
    }

    fn read_range_bg(
        &self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, DavError> {
        WebDavClient::read_range_bg(self, path, offset, len)
    }

    fn read_all(&self, path: &str) -> Result<Vec<u8>, DavError> {
        WebDavClient::read_all(self, path)
    }

    fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError> {
        WebDavClient::list(self, dir)
    }

    fn governor_snapshot(&self) -> Option<crate::governor::GovSnapshot> {
        Some(self.governor.snapshot())
    }
}

/// 由条目属性推导「版本标识」。
///
/// 缓存块必须绑定到文件的具体版本，否则远端文件被替换后，
/// 我们会把旧数据当成新数据返回——用户看到的是「文件明明改了却没生效」，
/// 而且这种问题极难排查。
///
/// 优先用 ETag（服务端保证内容变了就变）；没有 ETag 时用
/// `mtime + size` 组合。两者都没有时返回空串，
/// 此时缓存引擎会**禁用该文件的缓存**——宁可慢，不可错。
pub fn version_of(entry: &DavEntry) -> String {
    if let Some(tag) = entry.etag.as_deref() {
        let t = tag.trim();
        if !t.is_empty() {
            return format!("e:{t}");
        }
    }
    match (entry.mtime, entry.size) {
        (Some(mt), size) => {
            let secs = mt
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // 秒级 mtime 可能分辨不出 1 秒内的两次修改，但这是没有 ETag 时
            // 能做到的最好结果；size 变化仍能捕获大部分「重新上传」场景。
            format!("m:{secs}:{size}")
        }
        (None, size) => format!("s:{size}"),
    }
}

/// 视频文件扩展名（小写，不含点）。
///
/// 用来判断「哪个是下一集」。只认常见视频格式，
/// 避免把同目录的字幕、封面图也当成下一集去预取。
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "flv", "wmv", "ts", "m2ts", "mts", "webm", "m4v", "mpg", "mpeg",
    "rmvb", "rm", "vob", "3gp", "asf", "f4v", "ogv", "divx", "dat",
];

/// 判断文件名是否是视频。
pub fn is_video(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    match lower.rfind('.') {
        Some(i) => VIDEO_EXTS.contains(&&lower[i + 1..]),
        None => false,
    }
}

/// 自然序比较：把数字段按数值比，而不是按字符比。
///
/// **这个函数是「连播」能否正确找到下一集的关键。**
/// 纯字典序下 `E10` 排在 `E2` 前面、`第10集` 排在 `第2集` 前面，
/// 预取就会拉到完全错误的文件。用户点播库是 `E01`–`E691`（零填充），
/// 字典序恰好正确，但用户的其他目录未必。
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    // 双方都是数字：取出完整数字段按数值比
                    let na = take_number(&mut ia);
                    let nb = take_number(&mut ib);
                    match na.cmp(&nb) {
                        Ordering::Equal => continue,
                        other => return other,
                    }
                } else {
                    // 按字符比（忽略大小写，避免 "A" 排在 "a" 前这类无意义差异）
                    let la = ca.to_ascii_lowercase();
                    let lb = cb.to_ascii_lowercase();
                    match la.cmp(&lb) {
                        Ordering::Equal => {
                            ia.next();
                            ib.next();
                            continue;
                        }
                        other => return other,
                    }
                }
            }
        }
    }
}

/// 取出一段连续的数字，返回其数值。
///
/// 前导零不影响数值（`E01` 与 `E1` 的数字段都是 1），
/// 这样零填充与不填充的文件名能正确对齐。
fn take_number(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> u128 {
    let mut digits = String::new();
    while let Some(c) = it.peek().copied() {
        if c.is_ascii_digit() {
            digits.push(c);
            it.next();
        } else {
            break;
        }
    }
    digits.parse::<u128>().unwrap_or(u128::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;
    use std::time::{Duration, UNIX_EPOCH};

    fn entry(etag: Option<&str>, mtime: Option<u64>, size: u64) -> DavEntry {
        DavEntry {
            path: "/a.mp4".into(),
            name: "a.mp4".into(),
            is_dir: false,
            size,
            mtime: mtime.map(|s| UNIX_EPOCH + Duration::from_secs(s)),
            ctime: None,
            etag: etag.map(|s| s.to_string()),
        }
    }

    #[test]
    fn version_prefers_etag() {
        let v = version_of(&entry(Some("abc"), Some(100), 10));
        assert_eq!(v, "e:abc");
    }

    #[test]
    fn version_falls_back_to_mtime_size() {
        let v = version_of(&entry(None, Some(100), 10));
        assert_eq!(v, "m:100:10");
        // size 变了版本就变
        let v2 = version_of(&entry(None, Some(100), 11));
        assert_ne!(v, v2);
        // mtime 变了版本也变
        let v3 = version_of(&entry(None, Some(101), 10));
        assert_ne!(v, v3);
    }

    #[test]
    fn version_without_mtime_uses_size() {
        let v = version_of(&entry(None, None, 10));
        assert_eq!(v, "s:10");
    }

    #[test]
    fn version_ignores_blank_etag() {
        let v = version_of(&entry(Some("   "), Some(100), 10));
        assert_eq!(v, "m:100:10", "空白 ETag 应回落到 mtime");
    }

    #[test]
    fn video_detection() {
        assert!(is_video("E01.mp4"));
        assert!(is_video("E01.MKV"));
        assert!(is_video("a.b.mp4"), "多点文件名应取最后一段扩展名");
        assert!(!is_video("E01.srt"));
        assert!(!is_video("cover.jpg"));
        assert!(!is_video("noext"));
        assert!(!is_video(""));
    }

    #[test]
    fn natural_order_fixes_numeric_runs() {
        assert_eq!(natural_cmp("E2", "E10"), Ordering::Less);
        assert_eq!(natural_cmp("E10", "E2"), Ordering::Greater);
        assert_eq!(natural_cmp("E01", "E1"), Ordering::Equal);
        assert_eq!(natural_cmp("E01", "E02"), Ordering::Less);
    }

    #[test]
    fn natural_order_chinese_episodes() {
        // 字典序会把 第10集 排在 第2集 前面，自然序不会
        assert_eq!(natural_cmp("第2集", "第10集"), Ordering::Less);
        assert_eq!(natural_cmp("第10集", "第9集"), Ordering::Greater);
    }

    #[test]
    fn natural_order_case_insensitive() {
        assert_eq!(natural_cmp("abc", "ABC"), Ordering::Equal);
        assert_eq!(natural_cmp("abc", "ABD"), Ordering::Less);
    }

    #[test]
    fn natural_order_prefix() {
        assert_eq!(natural_cmp("E1", "E1x"), Ordering::Less);
        assert_eq!(natural_cmp("E1x", "E1"), Ordering::Greater);
        assert_eq!(natural_cmp("E1", "E1"), Ordering::Equal);
    }

    #[test]
    fn natural_order_large_numbers() {
        assert_eq!(natural_cmp("E999", "E1000"), Ordering::Less);
        assert_eq!(natural_cmp("E1000", "E999"), Ordering::Greater);
    }

    #[test]
    fn natural_order_sorts_episode_list() {
        let mut v = vec!["E10.mp4", "E2.mp4", "E1.mp4", "E100.mp4", "E20.mp4"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["E1.mp4", "E2.mp4", "E10.mp4", "E20.mp4", "E100.mp4"]);
    }

    #[test]
    fn natural_order_empty_strings() {
        assert_eq!(natural_cmp("", ""), Ordering::Equal);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
        assert_eq!(natural_cmp("a", ""), Ordering::Greater);
    }
}
