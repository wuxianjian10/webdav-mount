//! 隔离基准测试：复现「每次读固定开销」与「统计口径虚高」两个问题。
//!
//! ## 为什么要独立成文件
//!
//! 运行中的 `webdav-mount`（PID 2764）正挂着 H:，mpv 在播视频。
//! 这里**完全隔离**：
//! - 不挂载、不碰 H:
//! - 不读写 `%LOCALAPPDATA%\WebDAVMount\cache`（那是运行中实例的）
//! - 缓存目录只用 `std::env::temp_dir()` 下带进程号的一次性目录
//! - 数据源是内存里的 `FakeSource`，不发任何网络请求
//!
//! ## 复现的两个问题
//!
//! 1. `load_block` 用 `std::fs::read` 读整块。mpv 每次只要 64 KB，
//!    却要搬运 16 MB，表现为与读取量无关的固定延迟（实测 ~6 ms）。
//! 2. `bytes_from_cache` 累加的是整块长度而非调用方实际取走的字节数，
//!    统计虚高 256 倍（16 MB / 64 KB），状态页因此显示 300 多 G。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use webdav_mount::cache::ReadCache;
use webdav_mount::config::CacheConfig;
use webdav_mount::datasource::DataSource;
use webdav_mount::webdav::{DavEntry, DavError};

/// 与真实配置一致的块大小：16 MiB。
const BLOCK: usize = 16 * 1024 * 1024;
/// mpv 的典型小块读：64 KiB。
const SMALL: usize = 64 * 1024;

/// 内存数据源。记录区间请求，断言「预热后不再走网络」。
struct FakeSource {
    data: Vec<u8>,
    range_calls: std::sync::atomic::AtomicUsize,
}

impl FakeSource {
    fn new(size: usize) -> Self {
        Self {
            data: (0..size).map(|i| (i % 251) as u8).collect(),
            range_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.range_calls.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl DataSource for FakeSource {
    fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
        Ok(Some(DavEntry {
            path: path.to_string(),
            name: "bench.mkv".to_string(),
            is_dir: false,
            size: self.data.len() as u64,
            mtime: None,
            ctime: None,
            etag: Some("v1".to_string()),
        }))
    }

    fn read_range(
        &self,
        _path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, DavError> {
        self.range_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let s = offset as usize;
        let e = (s + len as usize).min(self.data.len());
        Ok(Some(self.data[s..e].to_vec()))
    }

    fn read_all(&self, _path: &str) -> Result<Vec<u8>, DavError> {
        Ok(self.data.clone())
    }

    fn list(&self, _dir: &str) -> Result<Vec<DavEntry>, DavError> {
        Ok(Vec::new())
    }
}

fn cfg() -> CacheConfig {
    CacheConfig {
        dir: String::new(),
        // 留足空间，避免测试中途触发 LRU 淘汰干扰计时
        max_bytes: 2 * 1024 * 1024 * 1024,
        block_size: BLOCK as u32,
        // 关掉预取：只测读路径本身，不让后台线程抢 IO
        read_ahead_blocks: 0,
        prefetch_next_episode: false,
        prefetch_threshold: 0.45,
        prefetch_max_file_bytes: 4 * 1024 * 1024 * 1024,
        write_cache: true,
        max_dirty_bytes: 512 * 1024 * 1024,
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "wdm-iso-bench-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("建临时目录");
    base
}

/// 预热：把前 `blocks` 个块整块读进缓存，让后续读全部命中磁盘缓存。
fn warmup(cache: &ReadCache, path: &str, total: u64, blocks: usize) {
    for bi in 0..blocks {
        let off = (bi * BLOCK) as u64;
        let len = BLOCK.min((total - off) as usize) as u64;
        cache.read(path, "e:v1", total, off, len).expect("预热读");
    }
}

/// 问题 1（已修复）：命中缓存时，64 KB 读不该有固定的大额开销。
///
/// 修复前走整块 `std::fs::read`（16 MiB），64 KB 读平均 6.24 ms，
/// 且耗时几乎不随读取量变化（4 MiB 读也只要 6.5 ms）。
/// 改成按需偏移读后，64 KB 读应降到 1 ms 以内，且耗时随数据量变化。
#[test]
fn small_read_has_no_fixed_overhead() {
    let dir = temp_dir("fixed");
    let total = (BLOCK * 2) as u64;
    let src = Arc::new(FakeSource::new(total as usize));
    let cache = ReadCache::new(&dir, cfg(), src.clone()).expect("建缓存");

    warmup(&cache, "/b.mkv", total, 2);
    let net_after_warm = src.calls();

    // 小块读 200 次
    let mut small_ms = Vec::with_capacity(200);
    for i in 0..200u64 {
        let off = (i * SMALL as u64) % BLOCK as u64;
        let t = Instant::now();
        let got = cache.read("/b.mkv", "e:v1", total, off, SMALL as u64).unwrap();
        small_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(got.len(), SMALL);
    }

    // 大块读 20 次（同一块内）
    let mut large_ms = Vec::with_capacity(20);
    for i in 0..20u64 {
        let off = i * (BLOCK as u64 / 20);
        let t = Instant::now();
        let got = cache
            .read("/b.mkv", "e:v1", total, off, (BLOCK / 20) as u64)
            .unwrap();
        large_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(got.len(), BLOCK / 20);
    }

    assert_eq!(
        src.calls(),
        net_after_warm,
        "预热后不应再走网络；若有则测试前提不成立"
    );

    let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let sa = avg(&small_ms);
    let la = avg(&large_ms);
    println!(
        "\n[固定开销] 64KB 读平均 {sa:.3} ms；838KB 读平均 {la:.3} ms\n\
         耗时比 = {:.1} 倍（读取量相差 13 倍）\n\
         修复前：64KB 读 6.24 ms、838KB 读 6.52 ms，耗时几乎不随数据量变化",
        la / sa.max(1e-9),
    );

    // 回归断言：按需偏移读后，64 KB 读不应再有搬运整块的固定开销。
    // 修复前是 6.24 ms；给 2 ms 的余量，避免在慢机器上误报。
    assert!(
        sa < 2.0,
        "64KB 读平均 {sa:.3} ms，超过 2 ms —— 说明又退回整块搬运了（修复前为 6.24 ms）"
    );

    cache.clear();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 问题 2（已修复）：`bytes_from_cache` 统计口径。
///
/// 读 200 次 × 64 KB，应用层真实取回 13.11 MB。
/// 修复前按整块记账会记成 200 × 16 MB = 3355 MB（虚高 256 倍），
/// 状态页因此显示「缓存读取 300 多 G」。修复后应与真实取回量相等。
#[test]
fn cache_byte_stats_match_real_reads() {
    let dir = temp_dir("stats");
    let total = BLOCK as u64;
    let src = Arc::new(FakeSource::new(total as usize));
    let cache = ReadCache::new(&dir, cfg(), src.clone()).expect("建缓存");

    warmup(&cache, "/s.mkv", total, 1);
    let before = cache.stats.snapshot();

    let rounds = 200u64;
    let mut really_read = 0u64;
    for i in 0..rounds {
        let off = (i * SMALL as u64) % (BLOCK as u64 - SMALL as u64);
        let got = cache.read("/s.mkv", "e:v1", total, off, SMALL as u64).unwrap();
        really_read += got.len() as u64;
    }

    let after = cache.stats.snapshot();
    let counted = after.bytes_from_cache - before.bytes_from_cache;
    let hits = after.hits - before.hits;

    let ratio = counted as f64 / really_read as f64;
    println!(
        "\n[统计口径] 命中 {hits} 次\n\
         应用层真实取回 = {:.2} MB\n\
         bytes_from_cache 记成 = {:.2} MB\n\
         记账倍数 = {ratio:.2} 倍（修复前为 256.0 倍）",
        really_read as f64 / 1e6,
        counted as f64 / 1e6,
    );

    assert_eq!(
        hits, rounds,
        "这 {rounds} 次读应当全部命中缓存，否则统计对比无意义"
    );
    assert_eq!(really_read, rounds * SMALL as u64);

    // 修复后的回归断言：统计必须按「调用方实际取走的字节数」记账。
    // 修复前按整块（16 MiB）记账，虚高 256 倍；现在应等于真实取回量。
    assert!(
        ratio < 1.05,
        "统计应按实际取走字节记账（ratio≈1.0）；实得 {ratio:.1} 倍。\
         ratio 明显大于 1 说明又退回按整块记账了"
    );

    cache.clear();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 对照组：跨块边界的读必须拼出正确数据。
///
/// 按需偏移读最容易在这里出错——块内偏移与跨块拼接都要对。
#[test]
fn cross_block_reads_are_correct() {
    let dir = temp_dir("cross");
    let total = (BLOCK * 3) as u64;
    let src = Arc::new(FakeSource::new(total as usize));
    let cache = ReadCache::new(&dir, cfg(), src.clone()).expect("建缓存");

    warmup(&cache, "/c.mkv", total, 3);

    // 起点落在块中间，长度跨到下一块
    let cases: &[(u64, u64)] = &[
        (BLOCK as u64 - 1000, 2000),
        (BLOCK as u64 - 1, 2),
        (BLOCK as u64, SMALL as u64),
        (0, 1),
        (total - 1, 1),
        (BLOCK as u64 / 2, BLOCK as u64),
    ];

    for &(off, len) in cases {
        let got = cache.read("/c.mkv", "e:v1", total, off, len).unwrap();
        let want: Vec<u8> = (off..off + len).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            got.len(),
            want.len(),
            "offset={off} len={len} 长度不符：{} vs {}",
            got.len(),
            want.len()
        );
        assert_eq!(
            got, want,
            "offset={off} len={len} 数据不符（按需偏移读回归）"
        );
    }

    println!("\n[跨块] {} 组边界用例全部通过", cases.len());

    cache.clear();
    let _ = std::fs::remove_dir_all(&dir);
}
