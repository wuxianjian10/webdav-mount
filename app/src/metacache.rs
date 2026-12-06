//! 元数据缓存（目录列表 + 单文件属性）。
//!
//! ## 为什么必须有这一层
//!
//! Windows 打开一个文件会连发 `get_security_by_name` → `open` → `get_file_info`，
//! 资源管理器列目录还会对**每一项**再补一次 `get_file_info`。如果每次都发 PROPFIND，
//! 打开一个目录就是 1 + N 次往返，776 个文件的目录要几十秒——用户会以为卡死了。
//!
//! ## 两个必须分开的 TTL
//!
//! - **目录列表**（[`DirEntry`] 的集合）TTL 短：远端新增/删除文件要能较快看到。
//! - **单文件属性** TTL 长：文件大小和 ETag 极少变，而读路径每次都要用到。
//!
//! 混用一个 TTL 会导致「要么目录刷新太慢，要么读文件时每个块都重新 PROPFIND」。
//!
//! ## 负缓存
//!
//! 不存在的路径也要缓存（[`MetaCache::lookup`] 返回 `None` 表示已知不存在）。
//! 否则「打开一个不存在的文件」会每次都打一次网络——`GetFileAttributes` 在
//! 循环里调用时会变成网络风暴。负缓存 TTL 单独设置且更短。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::webdav::DavEntry;

/// 缓存的单个条目。
#[derive(Debug, Clone)]
pub struct CachedMeta {
    pub entry: DavEntry,
    /// 写入缓存的时刻。
    pub at: Instant,
}

/// 一个目录的完整列表。
#[derive(Debug, Clone)]
struct CachedDir {
    /// 该目录下所有条目（**不含**目录自身）。
    entries: Vec<DavEntry>,
    at: Instant,
}

/// 元数据缓存配置。
#[derive(Debug, Clone)]
pub struct MetaCacheConfig {
    /// 目录列表 TTL。默认 30 秒。
    pub dir_ttl: Duration,
    /// 单文件属性 TTL。默认 5 分钟。
    pub file_ttl: Duration,
    /// 负缓存（已知不存在）TTL。默认 10 秒。
    pub negative_ttl: Duration,
    /// 最多缓存多少个目录。默认 512。
    ///
    /// 防止用户在整个网盘上「随便逛」时把内存吃光。淘汰最久未访问的。
    pub max_dirs: usize,
    /// 最多缓存多少个单文件属性。默认 8192。
    pub max_files: usize,
}

impl Default for MetaCacheConfig {
    fn default() -> Self {
        Self {
            dir_ttl: Duration::from_secs(30),
            file_ttl: Duration::from_secs(300),
            negative_ttl: Duration::from_secs(10),
            max_dirs: 512,
            max_files: 8192,
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    dirs: HashMap<String, CachedDir>,
    /// 目录访问顺序（用于 LRU）。前是旧、后是新。
    dir_order: Vec<String>,
    /// 单文件属性。`None` 值表示「已知不存在」，同样带时间戳——
    /// 负缓存必须有 TTL，否则远端后来创建了文件，用户永远看不到。
    files: HashMap<String, (Option<DavEntry>, Instant)>,
    file_order: Vec<String>,
    /// 目录自身的属性（根目录等没有父目录列表可依赖的条目）。
    self_meta: HashMap<String, CachedMeta>,
}

/// 元数据缓存。
pub struct MetaCache {
    cfg: MetaCacheConfig,
    inner: Mutex<Inner>,
    /// 统计：命中 / 未命中 / 负命中，供诊断面板展示。
    pub stats: Arc<MetaStats>,
}

/// 缓存统计。
#[derive(Debug, Default)]
pub struct MetaStats {
    pub dir_hits: std::sync::atomic::AtomicU64,
    pub dir_misses: std::sync::atomic::AtomicU64,
    pub file_hits: std::sync::atomic::AtomicU64,
    pub file_misses: std::sync::atomic::AtomicU64,
    pub negative_hits: std::sync::atomic::AtomicU64,
    /// 被 `invalidate` 主动清掉的次数（写操作后必须调用）。
    pub invalidations: std::sync::atomic::AtomicU64,
}

impl MetaStats {
    fn inc(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 命中率（0.0–1.0）。没有任何查询时返回 0。
    pub fn hit_rate(&self) -> f64 {
        use std::sync::atomic::Ordering::Relaxed;
        let hits = self.dir_hits.load(Relaxed) + self.file_hits.load(Relaxed);
        let total = hits
            + self.dir_misses.load(Relaxed)
            + self.file_misses.load(Relaxed);
        if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        }
    }
}

impl MetaCache {
    pub fn new(cfg: MetaCacheConfig) -> Self {
        Self {
            cfg,
            inner: Mutex::new(Inner::default()),
            stats: Arc::new(MetaStats::default()),
        }
    }

    // -----------------------------------------------------------------
    // 目录列表
    // -----------------------------------------------------------------

    /// 取缓存的目录列表。过期或不存在返回 `None`。
    pub fn dir(&self, path: &str) -> Option<Vec<DavEntry>> {
        let mut g = self.inner.lock();
        let hit = match g.dirs.get(path) {
            Some(c) if c.at.elapsed() < self.cfg.dir_ttl => Some(c.entries.clone()),
            _ => None,
        };
        if hit.is_some() {
            MetaStats::inc(&self.stats.dir_hits);
            // 刷新 LRU 位置
            if let Some(i) = g.dir_order.iter().position(|p| p == path) {
                let p = g.dir_order.remove(i);
                g.dir_order.push(p);
            }
        } else {
            // 过期的条目顺手清掉，避免占位
            if g.dirs.remove(path).is_some() {
                g.dir_order.retain(|p| p != path);
            }
            MetaStats::inc(&self.stats.dir_misses);
        }
        hit
    }

    /// 写入目录列表。
    ///
    /// `self_entry` 是目录自身的属性。**必须单独传**：`list()` 返回的列表
    /// 已剔除目录自身，而根目录又没有父目录列表可查，不单独记就永远查不到。
    pub fn put_dir(&self, path: &str, entries: Vec<DavEntry>) {
        self.put_dir_with_self(path, entries, None)
    }

    /// 写入目录列表，并同时记下目录自身的属性。
    pub fn put_dir_with_self(
        &self,
        path: &str,
        entries: Vec<DavEntry>,
        self_entry: Option<DavEntry>,
    ) {
        let mut g = self.inner.lock();
        let self_entry = self_entry.or_else(|| entries.iter().find(|e| e.path == path).cloned());
        if let Some(e) = self_entry {
            g.self_meta.insert(
                path.to_string(),
                CachedMeta {
                    entry: e,
                    at: Instant::now(),
                },
            );
        }
        if !g.dirs.contains_key(path) {
            g.dir_order.push(path.to_string());
        }
        g.dirs.insert(
            path.to_string(),
            CachedDir {
                entries,
                at: Instant::now(),
            },
        );
        // LRU 淘汰
        while g.dir_order.len() > self.cfg.max_dirs {
            let oldest = g.dir_order.remove(0);
            g.dirs.remove(&oldest);
        }
    }

    /// 单独记一个目录自身的属性（不涉及列表）。
    pub fn put_self(&self, path: &str, entry: DavEntry) {
        let mut g = self.inner.lock();
        g.self_meta.insert(
            path.to_string(),
            CachedMeta {
                entry,
                at: Instant::now(),
            },
        );
    }

    /// 在已缓存的目录列表里查单个条目（不发网络）。
    ///
    /// 这是 `get_security_by_name` / `open` 的快路径：目录刚被列过，
    /// 里面每个文件的大小、ETag、是否目录都已知，不必再 PROPFIND。
    ///
    /// 查找顺序：先查目录自身（`self_meta`），再查父目录的列表。
    /// 顺序不能反——查 `/115` 时若先去父目录 `/` 的列表里找，会找不到
    /// （列表里只有子项，不含目录自身）。
    pub fn lookup_in_dir(&self, path: &str) -> Option<DavEntry> {
        let g = self.inner.lock();

        // 1. 目录自身
        if let Some(m) = g.self_meta.get(path) {
            if m.at.elapsed() < self.cfg.dir_ttl {
                return Some(m.entry.clone());
            }
        }

        // 2. 父目录列表里的子项
        let parent = parent_of(path);
        let name = name_of(path);
        if name.is_empty() {
            return None; // 根目录没有父目录
        }
        let dir = g.dirs.get(&parent)?;
        if dir.at.elapsed() >= self.cfg.dir_ttl {
            return None;
        }
        dir.entries.iter().find(|e| e.name == name).cloned()
    }

    // -----------------------------------------------------------------
    // 单文件属性
    // -----------------------------------------------------------------

    /// 取单文件属性缓存。
    ///
    /// 返回值语义要分清：
    /// - `Some(Some(entry))` —— 命中，条目存在
    /// - `Some(None)` —— 负命中，已知不存在（在 `negative_ttl` 内）
    /// - `None` —— 没缓存或已过期，需要查网络
    pub fn file(&self, path: &str) -> Option<Option<DavEntry>> {
        let mut g = self.inner.lock();
        let found = match g.files.get(path) {
            Some((Some(e), at)) => {
                if at.elapsed() < self.cfg.file_ttl {
                    Some(Some(e.clone()))
                } else {
                    None
                }
            }
            Some((None, at)) => {
                if at.elapsed() < self.cfg.negative_ttl {
                    Some(None)
                } else {
                    None
                }
            }
            None => None,
        };

        if found.is_none() {
            // 过期的条目顺手清掉，避免占位
            if g.files.remove(path).is_some() {
                g.file_order.retain(|p| p != path);
            }
            MetaStats::inc(&self.stats.file_misses);
            return None;
        }

        match &found {
            Some(Some(_)) => {
                MetaStats::inc(&self.stats.file_hits);
                if let Some(i) = g.file_order.iter().position(|p| p == path) {
                    let p = g.file_order.remove(i);
                    g.file_order.push(p);
                }
            }
            Some(None) => MetaStats::inc(&self.stats.negative_hits),
            None => unreachable!("上面已处理"),
        }
        found
    }

    /// 写入单文件属性。`None` 表示记一条负缓存（按 `negative_ttl` 过期）。
    pub fn put_file(&self, path: &str, entry: Option<DavEntry>) {
        let mut g = self.inner.lock();
        if !g.files.contains_key(path) {
            g.file_order.push(path.to_string());
        }
        g.files.insert(path.to_string(), (entry, Instant::now()));
        while g.file_order.len() > self.cfg.max_files {
            let oldest = g.file_order.remove(0);
            g.files.remove(&oldest);
        }
    }

    // -----------------------------------------------------------------
    // 失效
    // -----------------------------------------------------------------

    /// 让某个路径及其父目录的缓存失效。
    ///
    /// **任何写操作（创建/删除/重命名/覆盖）之后都必须调用**，
    /// 否则用户会「删了文件却还能看到」——这是最难排查的一类 bug。
    pub fn invalidate(&self, path: &str) {
        let mut g = self.inner.lock();
        MetaStats::inc(&self.stats.invalidations);
        g.files.remove(path);
        g.file_order.retain(|p| p != path);
        g.self_meta.remove(path);

        let parent = parent_of(path);
        g.dirs.remove(&parent);
        g.dir_order.retain(|p| p != &parent);
        g.self_meta.remove(&parent);
    }

    /// 让整棵子树失效（删除目录时用）。
    pub fn invalidate_subtree(&self, path: &str) {
        let mut g = self.inner.lock();
        MetaStats::inc(&self.stats.invalidations);
        let prefix = format!("{}/", path.trim_end_matches('/'));

        g.dirs.retain(|k, _| !k.starts_with(&prefix) && k != path);
        g.dir_order.retain(|p| !p.starts_with(&prefix) && p != path);
        g.files.retain(|k, _| !k.starts_with(&prefix) && k != path);
        g.file_order.retain(|p| !p.starts_with(&prefix) && p != path);
        g.self_meta.retain(|k, _| !k.starts_with(&prefix) && k != path);
    }

    /// 清空全部缓存。
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        MetaStats::inc(&self.stats.invalidations);
        g.dirs.clear();
        g.dir_order.clear();
        g.files.clear();
        g.file_order.clear();
        g.self_meta.clear();
    }

    /// 当前缓存规模（诊断面板用）。
    pub fn sizes(&self) -> (usize, usize) {
        let g = self.inner.lock();
        (g.dirs.len(), g.files.len())
    }
}

/// 父目录路径。根返回 `/`。
fn parent_of(path: &str) -> String {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        return "/".to_string();
    }
    match p.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => "/".to_string(),
    }
}

/// 最后一段名字。根返回空串。
fn name_of(path: &str) -> String {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        return String::new();
    }
    match p.rfind('/') {
        Some(i) => p[i + 1..].to_string(),
        None => p.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn entry(path: &str, is_dir: bool, size: u64) -> DavEntry {
        DavEntry {
            path: path.to_string(),
            name: name_of(path),
            is_dir,
            size,
            mtime: Some(SystemTime::UNIX_EPOCH),
            ctime: None,
            etag: Some("etag-1".to_string()),
        }
    }

    fn cache() -> MetaCache {
        MetaCache::new(MetaCacheConfig::default())
    }

    // ---------------- 路径辅助 ----------------

    #[test]
    fn parent_of_basics() {
        assert_eq!(parent_of("/"), "/");
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(parent_of("/a/b"), "/a");
        assert_eq!(parent_of("/a/b/c.mkv"), "/a/b");
        assert_eq!(parent_of("/a/"), "/", "结尾斜杠要忽略");
    }

    #[test]
    fn name_of_basics() {
        assert_eq!(name_of("/"), "");
        assert_eq!(name_of("/a"), "a");
        assert_eq!(name_of("/a/b.mkv"), "b.mkv");
        assert_eq!(name_of("/a/b/"), "b");
    }

    // ---------------- 目录列表 ----------------

    #[test]
    fn dir_miss_then_hit() {
        let c = cache();
        assert!(c.dir("/115").is_none());
        c.put_dir("/115", vec![entry("/115/x.mkv", false, 100)]);
        let got = c.dir("/115").expect("应命中");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "x.mkv");
    }

    #[test]
    fn dir_expires_after_ttl() {
        let c = MetaCache::new(MetaCacheConfig {
            dir_ttl: Duration::from_millis(30),
            ..Default::default()
        });
        c.put_dir("/d", vec![]);
        assert!(c.dir("/d").is_some());
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.dir("/d").is_none(), "过期后必须重新拉取");
    }

    #[test]
    fn lookup_in_dir_finds_child() {
        let c = cache();
        c.put_dir(
            "/115",
            vec![
                entry("/115/a.mkv", false, 10),
                entry("/115/sub", true, 0),
            ],
        );
        let a = c.lookup_in_dir("/115/a.mkv").expect("应找到");
        assert_eq!(a.size, 10);
        assert!(!a.is_dir);
        let sub = c.lookup_in_dir("/115/sub").expect("应找到");
        assert!(sub.is_dir);
        assert!(c.lookup_in_dir("/115/nope.mkv").is_none());
    }

    #[test]
    fn lookup_in_dir_respects_ttl() {
        let c = MetaCache::new(MetaCacheConfig {
            dir_ttl: Duration::from_millis(30),
            ..Default::default()
        });
        c.put_dir("/d", vec![entry("/d/f", false, 1)]);
        assert!(c.lookup_in_dir("/d/f").is_some());
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.lookup_in_dir("/d/f").is_none(), "目录过期后子项查找也要失效");
    }

    #[test]
    fn lookup_in_dir_returns_dir_self() {
        let c = cache();
        // put_dir 会把目录自身也记进 self_meta
        c.put_dir("/115", vec![entry("/115", true, 0), entry("/115/x", false, 1)]);
        let self_e = c.lookup_in_dir("/115").expect("目录自身应可查");
        assert!(self_e.is_dir);
    }

    #[test]
    fn lookup_in_dir_finds_dir_self_when_list_excludes_it() {
        // 真实场景：`list()` 已剔除目录自身，self_entry 必须单独传
        let c = cache();
        c.put_dir_with_self(
            "/115",
            vec![entry("/115/x", false, 1)],
            Some(entry("/115", true, 0)),
        );
        let self_e = c.lookup_in_dir("/115").expect("目录自身应可查");
        assert!(self_e.is_dir);
        // 子项也照样能查到
        assert!(c.lookup_in_dir("/115/x").is_some());
    }

    #[test]
    fn put_self_records_root() {
        // 根目录没有父目录列表，只能靠 put_self
        let c = cache();
        c.put_self("/", entry("/", true, 0));
        let root = c.lookup_in_dir("/").expect("根目录应可查");
        assert!(root.is_dir);
    }

    // ---------------- 单文件 ----------------

    #[test]
    fn file_hit_and_negative() {
        let c = cache();
        assert!(c.file("/a").is_none(), "没缓存");
        c.put_file("/a", Some(entry("/a", false, 5)));
        match c.file("/a") {
            Some(Some(e)) => assert_eq!(e.size, 5),
            other => panic!("应命中正缓存，实际 {other:?}"),
        }
        c.put_file("/b", None);
        assert!(
            matches!(c.file("/b"), Some(None)),
            "负缓存应返回 Some(None)"
        );
    }

    #[test]
    fn file_expires_after_ttl() {
        let c = MetaCache::new(MetaCacheConfig {
            file_ttl: Duration::from_millis(30),
            ..Default::default()
        });
        c.put_file("/a", Some(entry("/a", false, 5)));
        assert!(matches!(c.file("/a"), Some(Some(_))));
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.file("/a").is_none(), "过期后要重新 stat");
    }

    #[test]
    fn negative_cache_expires() {
        // 负缓存必须有 TTL，否则远端后来创建了文件，用户永远看不到
        let c = MetaCache::new(MetaCacheConfig {
            negative_ttl: Duration::from_millis(30),
            ..Default::default()
        });
        c.put_file("/a", None);
        assert!(matches!(c.file("/a"), Some(None)), "刚写入应负命中");
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.file("/a").is_none(), "过期后必须重新 stat");
    }

    #[test]
    fn negative_and_positive_use_different_ttls() {
        let c = MetaCache::new(MetaCacheConfig {
            file_ttl: Duration::from_secs(300),
            negative_ttl: Duration::from_millis(30),
            ..Default::default()
        });
        c.put_file("/pos", Some(entry("/pos", false, 1)));
        c.put_file("/neg", None);
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            matches!(c.file("/pos"), Some(Some(_))),
            "正缓存 TTL 更长，应仍有效"
        );
        assert!(c.file("/neg").is_none(), "负缓存应已过期");
    }

    // ---------------- 失效 ----------------

    #[test]
    fn invalidate_clears_file_and_parent_dir() {
        let c = cache();
        c.put_dir("/d", vec![entry("/d/f", false, 1)]);
        c.put_file("/d/f", Some(entry("/d/f", false, 1)));
        assert!(c.dir("/d").is_some());

        c.invalidate("/d/f");
        assert!(c.dir("/d").is_none(), "父目录列表必须失效");
        assert!(c.file("/d/f").is_none(), "自身属性必须失效");
    }

    #[test]
    fn invalidate_subtree_removes_descendants() {
        let c = cache();
        c.put_dir("/a", vec![]);
        c.put_dir("/a/b", vec![]);
        c.put_dir("/a/b/c", vec![]);
        c.put_dir("/other", vec![]);
        c.put_file("/a/b/c/f.mkv", Some(entry("/a/b/c/f.mkv", false, 1)));

        c.invalidate_subtree("/a");

        assert!(c.dir("/a").is_none());
        assert!(c.dir("/a/b").is_none());
        assert!(c.dir("/a/b/c").is_none());
        assert!(c.file("/a/b/c/f.mkv").is_none());
        assert!(c.dir("/other").is_some(), "无关目录不能被误清");
    }

    #[test]
    fn invalidate_subtree_does_not_match_sibling_prefix() {
        // `/ab` 不该被 `/a` 的子树失效误伤
        let c = cache();
        c.put_dir("/a", vec![]);
        c.put_dir("/ab", vec![]);
        c.invalidate_subtree("/a");
        assert!(c.dir("/a").is_none());
        assert!(c.dir("/ab").is_some(), "/ab 不是 /a 的子树");
    }

    #[test]
    fn clear_removes_everything() {
        let c = cache();
        c.put_dir("/a", vec![]);
        c.put_file("/a/f", Some(entry("/a/f", false, 1)));
        c.clear();
        assert!(c.dir("/a").is_none());
        assert!(c.file("/a/f").is_none());
        assert_eq!(c.sizes(), (0, 0));
    }

    // ---------------- LRU 上界 ----------------

    #[test]
    fn dir_cache_respects_max_dirs() {
        let c = MetaCache::new(MetaCacheConfig {
            max_dirs: 3,
            ..Default::default()
        });
        for i in 0..5 {
            c.put_dir(&format!("/d{i}"), vec![]);
        }
        let (dirs, _) = c.sizes();
        assert!(dirs <= 3, "目录缓存应受上界约束，实际 {dirs}");
        assert!(c.dir("/d0").is_none(), "最久未用的应被淘汰");
        assert!(c.dir("/d4").is_some(), "最新的应保留");
    }

    #[test]
    fn file_cache_respects_max_files() {
        let c = MetaCache::new(MetaCacheConfig {
            max_files: 4,
            ..Default::default()
        });
        for i in 0..10 {
            c.put_file(&format!("/f{i}"), Some(entry(&format!("/f{i}"), false, 1)));
        }
        let (_, files) = c.sizes();
        assert!(files <= 4, "文件缓存应受上界约束，实际 {files}");
    }

    #[test]
    fn dir_access_refreshes_lru_position() {
        let c = MetaCache::new(MetaCacheConfig {
            max_dirs: 2,
            ..Default::default()
        });
        c.put_dir("/a", vec![]);
        c.put_dir("/b", vec![]);
        // 访问 /a 让它变新
        assert!(c.dir("/a").is_some());
        c.put_dir("/c", vec![]);
        assert!(c.dir("/a").is_some(), "刚访问过的 /a 不该被淘汰");
        assert!(c.dir("/b").is_none(), "最久未用的 /b 应被淘汰");
    }

    // ---------------- 统计 ----------------

    #[test]
    fn stats_count_hits_and_misses() {
        let c = cache();
        c.dir("/x"); // miss
        c.put_dir("/x", vec![]);
        c.dir("/x"); // hit
        assert_eq!(
            c.stats.dir_misses.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            c.stats.dir_hits.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let rate = c.stats.hit_rate();
        assert!((rate - 0.5).abs() < 1e-9, "命中率应为 0.5，实际 {rate}");
    }

    #[test]
    fn hit_rate_is_zero_without_queries() {
        let c = cache();
        assert_eq!(c.stats.hit_rate(), 0.0);
    }
}
