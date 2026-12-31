//! 读缓存引擎：分块缓存 + LRU 淘汰 + 顺序读预取 + 同目录下一集预取。
//!
//! ## 设计目标
//!
//! 用户的核心诉求是「电视剧连播切下一集不卡」。这需要三层保障，
//! 缺一层都会在某个环节卡住：
//!
//! | 层 | 机制 | 解决什么 |
//! |---|---|---|
//! | 1 | 顺序读检测 + 大块预取 | 播放过程中不因等网络而停顿 |
//! | 2 | 整文件后台预热 | 拖进度条/跳集时命中缓存 |
//! | 3 | **同目录下一集自动预取** | 切到下一集时整集已在本地 |
//!
//! 第 3 层是这个工具区别于普通网盘挂载的关键。播放器（mpv/PotPlayer）
//! 在播完一集时会打开同目录的下一个文件——如果那时才开始拉几百 MB，
//! 必然卡顿。所以我们在**当前文件播到阈值（默认 45%）时**就后台把
//! 下一集整份拉下来。
//!
//! ## 块（block）模型
//!
//! 文件按固定块大小（默认 4 MiB）切分，每块一个磁盘文件：
//!
//! ```text
//! <cache_dir>/
//!   blocks/
//!     3f/3fa9c2...blk      ← 文件名 = 128 位哈希(路径 + 版本 + 块号)
//!   index.json             ← 键 → 文件名 + 大小 + 最后访问时间
//! ```
//!
//! 为什么不用「一个文件对应一个缓存文件」：
//! - 视频文件动辄几个 G，整份缓存没法边下边用；
//! - 拖进度条跳到 80% 时，整文件方案要么等下完、要么重头下。
//!
//! 为什么文件名用哈希而不是原路径：
//! - Windows 文件名有长度上限（255 字符/段），WebDAV 路径可能超长；
//! - 路径里可能有 Windows 非法字符（`:`、`?`、`*`）；
//! - 哈希定长，目录项数量可控。
//!
//! 128 位哈希的碰撞概率在 100 万块时约 1.5e-27，可以忽略。
//!
//! ## 版本绑定
//!
//! 每块都绑定到文件的 [`version_of`]（ETag 或 mtime+size）。
//! 远端文件被替换后版本变化，旧块自动失效——**宁可慢，不可返回过期数据**。
//! 这类「文件改了但读到的还是旧的」问题极难排查，必须从设计上杜绝。
//!
//! ## 内存占用
//!
//! 索引只存「键 + 文件名 + 大小 + 访问时间」，不含数据。
//! 100 万块约 100MB 索引——所以默认缓存 8 GiB / 4 MiB 块 = 2048 块，
//! 索引只有几百 KB。数据本身全在磁盘上。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::CacheConfig;
use crate::datasource::{is_video, natural_cmp, version_of, DataSource};
use crate::webdav::{normalize_path, DavEntry, DavError};

/// 一块的标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockId {
    pub path: String,
    pub version: String,
    pub index: u64,
}

/// 一块的索引元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockMeta {
    file: String,
    size: u64,
    /// 单调递增的访问序号，用于 LRU 排序。
    last_access: u64,
}

/// 磁盘索引（会被持久化成 `index.json`）。
#[derive(Debug, Default, Serialize, Deserialize)]
struct DiskIndex {
    version: u32,
    blocks: Vec<(BlockId, BlockMeta)>,
}

const INDEX_FORMAT: u32 = 1;

/// 每新增多少块就主动把索引落盘一次。
///
/// 索引只在 `Drop` 里落盘是不够的：任务管理器结束进程、断电、崩溃时
/// `Drop` 不会执行，索引就全丢了——磁盘上几百个块全部变成孤儿，
/// 下次启动只能重新下载。实测线上就出现过「索引 8 条 vs 磁盘 322 个块」。
///
/// 64 块（4 MiB 块时约 256 MiB）的代价是一次几十 KB 的 JSON 写入，
/// 可以接受。
const FLUSH_EVERY_WRITES: u32 = 64;

/// 点播预取的**重复投递冷却**。
///
/// ## 为什么需要它
///
/// 实测（2026-12-30）同一个文件被投递预取 **158 次**（E393）、141 次（E392），
/// 每 10 秒一次，持续半小时以上。根因是「任务跑完立刻摘去重标记」：
/// 缓存装不下整份文件时，块刚落地就被 LRU 淘汰，`all_cached` 永远为
/// `false`，于是下一轮轮询又投一次——下载、写盘、淘汰、再下载，
/// 一天写掉 19 GB 磁盘、淘汰 3855 块。
///
/// 冷却**不解决**「装不下」（那由 [`PREFETCH_BUDGET_RATIO`] 管），
/// 它解决的是「刚跑完就又投」的抖动：同一路径两次投递至少隔这么久。
const PREFETCH_REFIRE_COOLDOWN: Duration = Duration::from_secs(120);

/// 点播预取的**预算比例**：预取占用的缓存不得超过上限的这个比例。
///
/// ## 为什么需要它
///
/// 预取目标总大小（实测 13.7 GiB）可能远超缓存上限（8 GiB）。
/// 没有任何预算校验时，预取会把缓存**整个**占满并持续颠簸——
/// 正在播的那集被挤掉、轮播目标被挤掉，只剩下「反复重下」这一个结果。
///
/// 留出余量（默认 0.8）是为了给「正在播的文件」和顺序读预取腾地方：
/// 预取是锦上添花，前台读才是刚需。
const PREFETCH_BUDGET_RATIO: f64 = 0.8;

/// 预取预算的**占用**怎么算：只统计保留集里的块，还是统计全部块。
///
/// ## 为什么不能算全部
///
/// 统计全部块时，**已播完但还没清理的垃圾**会占掉预取预算：
/// 垃圾占预算 → 新预取被判定「装不下」而跳过 → 垃圾自己又因为
/// 「没人催」一直不被清 → 死锁。实测（2026-12-30）E196 因此被连续
/// 跳过 33 次、停摆 1 小时 4 分钟。
///
/// 只算保留集时，垃圾不占预算，新预取能正常投递；而垃圾会在下一轮
/// [`ReadCache::prune_finished`] 里被删掉，空间自然就腾出来了。
///
/// `keep` 为空（还没拿到过点播状态）时退化为 `All`——
/// 那时不知道哪些是垃圾，宁可保守。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetScope {
    /// 全部块都算占用（保守，等于旧行为）。
    All,
    /// 只算保留集里的块；`keep` 之外的块视为垃圾，不占预算。
    KeepOnly,
}

/// 按给定口径算「预取已占用」的字节数。
///
/// 抽成纯函数是为了能直接写回归测试——这个口径算错的后果是
/// 「缓存停摆」，而停摆只在真实流量下才暴露。
///
/// - `this_path` 的块**永远不算**：本路径的缺口由调用方单独算进去，
///   否则同一个文件会永远判定为超预算（它自己越下越占，越占越不让下）。
pub(crate) fn budget_used_bytes(
    blocks: &HashMap<BlockId, BlockMeta>,
    keep: &HashSet<String>,
    this_path: &str,
    scope: BudgetScope,
) -> u64 {
    blocks
        .iter()
        .filter(|(id, _)| id.path != this_path)
        .filter(|(id, _)| match scope {
            BudgetScope::All => true,
            // 保留集为空时不知道哪些是垃圾，退回保守口径。
            BudgetScope::KeepOnly if keep.is_empty() => true,
            BudgetScope::KeepOnly => keep.contains(&id.path),
        })
        .map(|(_, m)| m.size)
        .sum()
}

/// 内存索引。
#[derive(Debug, Default)]
struct Index {
    blocks: HashMap<BlockId, BlockMeta>,
    total_bytes: u64,
    tick: u64,
    /// 有改动需要落盘。
    dirty: bool,
    /// 自上次落盘以来新增/变更了多少块。超过阈值就主动落盘一次，
    /// 避免进程被强杀时索引全丢、缓存块全变孤儿。
    writes_since_flush: u32,
}

impl Index {
    fn touch(&mut self, id: &BlockId) -> Option<u64> {
        self.tick += 1;
        let tick = self.tick;
        let meta = self.blocks.get_mut(id)?;
        meta.last_access = tick;
        self.dirty = true;
        Some(meta.size)
    }

    fn insert(&mut self, id: BlockId, mut meta: BlockMeta) {
        self.tick += 1;
        // 必须在这里盖上访问时间戳。如果沿用调用方给的 0，
        // 新块就成了「最久未用」，下一步淘汰会把它自己删掉——
        // 表现为「缓存永远存不进去」，且只在接近上限时才暴露。
        meta.last_access = self.tick;
        let size = meta.size;
        if let Some(old) = self.blocks.insert(id, meta) {
            self.total_bytes = self.total_bytes.saturating_sub(old.size);
        }
        self.total_bytes += size;
        self.dirty = true;
    }

    fn remove(&mut self, id: &BlockId) -> Option<BlockMeta> {
        let meta = self.blocks.remove(id)?;
        self.total_bytes = self.total_bytes.saturating_sub(meta.size);
        self.dirty = true;
        Some(meta)
    }
}

/// 统计信息（诊断面板用）。全部用原子量，读统计不阻塞读路径。
#[derive(Debug, Default)]
pub struct CacheStats {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub bytes_from_cache: AtomicU64,
    pub bytes_from_net: AtomicU64,
    pub evictions: AtomicU64,
    pub prefetched_blocks: AtomicU64,
    pub prefetched_episodes: AtomicU64,
    pub range_unsupported: AtomicU64,
    pub errors: AtomicU64,
    /// 被 CDN **真风控**（HTTP 403/429）拦下的次数。
    ///
    /// 这个数持续增长说明并发太高，需要调低预取线程数或限速。
    /// 5xx 不算（那是上游故障，见 `upstream_errors`）。
    pub throttled: AtomicU64,
    /// 上游故障（HTTP 5xx）次数。增长说明远端坏了，调并发没用。
    pub upstream_errors: AtomicU64,
    /// 后台预取主动让路的次数。**这是正常行为**，不是错误。
    pub bg_yields: AtomicU64,
}

impl CacheStats {
    /// 命中率（0.0–1.0）。没有任何请求时返回 0。
    pub fn hit_rate(&self) -> f64 {
        let h = self.hits.load(Ordering::Relaxed) as f64;
        let m = self.misses.load(Ordering::Relaxed) as f64;
        if h + m == 0.0 {
            0.0
        } else {
            h / (h + m)
        }
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bytes_from_cache: self.bytes_from_cache.load(Ordering::Relaxed),
            bytes_from_net: self.bytes_from_net.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            prefetched_blocks: self.prefetched_blocks.load(Ordering::Relaxed),
            prefetched_episodes: self.prefetched_episodes.load(Ordering::Relaxed),
            range_unsupported: self.range_unsupported.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            throttled: self.throttled.load(Ordering::Relaxed),
            upstream_errors: self.upstream_errors.load(Ordering::Relaxed),
            bg_yields: self.bg_yields.load(Ordering::Relaxed),
        }
    }
}

/// 统计快照（可跨线程传递、可序列化）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub hits: u64,
    pub misses: u64,
    pub bytes_from_cache: u64,
    pub bytes_from_net: u64,
    pub evictions: u64,
    pub prefetched_blocks: u64,
    pub prefetched_episodes: u64,
    pub range_unsupported: u64,
    pub errors: u64,
    pub throttled: u64,
    /// 上游故障（HTTP 5xx）次数。
    #[serde(default)]
    pub upstream_errors: u64,
    /// 后台预取主动让路次数（正常行为）。
    #[serde(default)]
    pub bg_yields: u64,
}

impl StatsSnapshot {
    pub fn hit_rate(&self) -> f64 {
        let total = (self.hits + self.misses) as f64;
        if total == 0.0 {
            0.0
        } else {
            self.hits as f64 / total
        }
    }
}

/// 每个文件的读取状态，用于顺序读检测。
#[derive(Debug, Default, Clone)]
struct ReadState {
    /// 上一次读取的结束偏移。
    last_end: u64,
    /// 连续「紧接上次」的读取次数。
    streak: u32,
}

/// 后台预取任务。
#[derive(Debug)]
enum Job {
    /// 拉指定块。
    Blocks {
        path: String,
        version: String,
        file_size: u64,
        blocks: Vec<u64>,
    },
    /// 拉整份文件。
    WholeFile {
        path: String,
        version: String,
        file_size: u64,
    },
    /// 找并预取下一集。
    NextEpisode { current: String, dir: String },
}

/// 读缓存引擎。
pub struct ReadCache {
    dir: PathBuf,
    blocks_dir: PathBuf,
    cfg: CacheConfig,
    source: Arc<dyn DataSource>,
    index: Arc<Mutex<Index>>,
    pub stats: Arc<CacheStats>,
    read_state: Mutex<HashMap<String, ReadState>>,
    /// 每个路径最后一次被**读**的墙钟时间。
    ///
    /// 主动清理（[`Self::prune_finished`]）要判断「这个文件是不是已经没人碰了」。
    /// 索引里的 `last_access` 是**单调递增的序号**，不是时间——只能比先后，
    /// 比不出「隔了多久」，所以必须另外记一份墙钟时间。
    ///
    /// 本进程没读过的块（启动时的存量）没有记录，清理时退到块文件的修改时间。
    last_read_at: Mutex<HashMap<String, std::time::Instant>>,
    /// 已在队列里、还没完成的块，避免重复投递。
    ///
    /// 与预取线程**共享**同一个 `Arc`：读路径负责插入，
    /// 预取线程处理完（无论成败）负责摘除。
    pending: Arc<Mutex<HashSet<BlockId>>>,
    /// 已经为哪些「当前文件」投递过下一集预取，避免每读一次都投一次。
    next_episode_fired: Mutex<HashSet<String>>,
    /// 已经为哪些路径投递过「点播列表」预取，避免每轮轮询都重复投递。
    ///
    /// 与预取线程**共享**同一个 `Arc`：整份预取任务跑完（无论成败）必须摘掉，
    /// 否则这个路径在进程生命周期内**永远**不会再被投递——
    /// 队列满时被丢弃、让路中断、块被 LRU 淘汰，全都补不回来。
    playlist_fired: Arc<Mutex<HashSet<String>>>,
    /// 每个路径**上一次投递点播预取**的墙钟时间（冷却用）。
    ///
    /// 与 `playlist_fired` 是两件事：`fired` 防的是「同一时刻重复投递」，
    /// 这个表防的是「任务刚跑完、下一轮轮询立刻又投」。
    /// 实测没有冷却时同一集被投 158 次，见 [`PREFETCH_REFIRE_COOLDOWN`]。
    playlist_last_fire: Mutex<HashMap<String, std::time::Instant>>,
    /// 上游连续 5xx 时**暂停点播预取**的截止时间。
    ///
    /// 远端给不出数据时，预取每投递一次就是白打一次网络。
    /// 实测 09:00–10:00 两个小时里 `offset=0` 同一块被重试 **3329 次**。
    /// 前台读不受影响（用户在等），只有后台预取让路。
    upstream_pause_until: Mutex<Option<std::time::Instant>>,
    /// 点播跟随是否已开启。
    ///
    /// 开启时**关闭「同目录下一集」按文件名猜**的那套预取：
    /// 点播软件已经明确给出接下来播什么，再猜一次就是白拉几 GB，
    /// 而且猜出来的往往不是真正要播的那一集。
    playlist_follow: AtomicBool,
    /// 最近一次从点播状态拿到的**保留集**（正在播 + 即将播的路径）。
    ///
    /// 预取预算闸靠它区分「该留的」和「垃圾」：
    /// 不在保留集里的块是**已播完、等着被清理**的垃圾，
    /// 它们不该占用预取预算——否则垃圾会把新预取挤掉，
    /// 垃圾自己又因为「没人催」而一直不被清，形成死锁。
    ///
    /// 实测（2026-12-30）：E196 因为垃圾占满预算被连续跳过 33 次、
    /// 停摆 1 小时 4 分钟。空集表示还没拿到过点播状态，
    /// 这时预算闸退化为「全部块都算占用」的保守口径。
    keep_hint: Mutex<HashSet<String>>,
    /// 服务端不支持 Range 时置位，之后不再反复尝试。
    no_range: AtomicBool,
    /// 已警告过「不支持 Range」，避免刷屏。
    no_range_warned: AtomicBool,
    job_tx: Option<Sender<Job>>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ReadCache {
    /// 创建缓存引擎并启动后台预取线程。
    ///
    /// `cache_dir` 会被创建；目录不可写时返回错误——
    /// 这必须在挂载前暴露，否则用户会看到「挂上了但什么都读不出来」。
    pub fn new(
        cache_dir: &Path,
        cfg: CacheConfig,
        source: Arc<dyn DataSource>,
    ) -> std::io::Result<Self> {
        let blocks_dir = cache_dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir)?;

        // 探测可写性：真正建一个文件再删掉。
        // 只查 `create_dir_all` 成功不够，目录可能只读。
        let probe = cache_dir.join(".wdm-write-probe");
        std::fs::write(&probe, b"x")?;
        let _ = std::fs::remove_file(&probe);

        let index = Self::load_index(cache_dir);
        Self::sweep_orphans(&blocks_dir, &index);

        let (tx, rx) = bounded::<Job>(256);
        let stop = Arc::new(AtomicBool::new(false));

        let engine = Self {
            dir: cache_dir.to_path_buf(),
            blocks_dir,
            cfg,
            source,
            index: Arc::new(Mutex::new(index)),
            stats: Arc::new(CacheStats::default()),
            read_state: Mutex::new(HashMap::new()),
            last_read_at: Mutex::new(HashMap::new()),
            pending: Arc::new(Mutex::new(HashSet::new())),
            next_episode_fired: Mutex::new(HashSet::new()),
            playlist_fired: Arc::new(Mutex::new(HashSet::new())),
            playlist_last_fire: Mutex::new(HashMap::new()),
            upstream_pause_until: Mutex::new(None),
            playlist_follow: AtomicBool::new(false),
            keep_hint: Mutex::new(HashSet::new()),
            no_range: AtomicBool::new(false),
            no_range_warned: AtomicBool::new(false),
            job_tx: Some(tx),
            stop: stop.clone(),
            worker: Mutex::new(None),
        };

        // 后台线程持有引擎的弱引用会引入生命周期复杂度；
        // 这里用 Arc<Inner> 的方式把工作线程需要的部分传过去。
        let handle = engine.spawn_worker(rx, stop);
        *engine.worker.lock() = Some(handle);

        Ok(engine)
    }

    // -----------------------------------------------------------------
    // 读路径
    // -----------------------------------------------------------------

    /// 读一段数据。
    ///
    /// 这是 WinFsp `read` 回调直接调用的入口。
    ///
    /// `file_size` 由调用方（文件系统层）从 `stat` 结果里带来——
    /// 缓存引擎自己不额外发一次 `stat`，避免每个读请求多一次往返。
    pub fn read(
        &self,
        path: &str,
        version: &str,
        file_size: u64,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, DavError> {
        if len == 0 || offset >= file_size {
            return Ok(Vec::new());
        }
        let len = len.min(file_size - offset);
        // 记一次墙钟读取时间：主动清理靠它判断「这个文件是不是没人碰了」。
        // 放在最前面，早退路径（len == 0）也要覆盖——播放器偶尔会发零长读。
        self.last_read_at
            .lock()
            .insert(path.to_string(), std::time::Instant::now());

        let bs = self.cfg.block_size as u64;
        let first = offset / bs;
        let last = (offset + len - 1) / bs;

        let mut out = Vec::with_capacity(len as usize);
        let mut cur = offset;
        let end = offset + len;

        for bi in first..=last {
            let block_start = bi * bs;
            let block_len = bs.min(file_size.saturating_sub(block_start));
            if block_len == 0 {
                break;
            }

            let within = cur.saturating_sub(block_start);
            let want = ((end - cur) as usize).min(block_len.saturating_sub(within) as usize);
            if want == 0 {
                break;
            }

            let id = BlockId {
                path: path.to_string(),
                version: version.to_string(),
                index: bi,
            };

            // 1. 命中：只从磁盘读**需要的那个片段**。
            //    原来这里走 get_block → load_block → std::fs::read 整块，
            //    播放器每次 64 KB 的读都要搬运 16 MiB，固定开销约 6 ms。
            if let Some(part) = self.load_block_range(&id, block_len, within, want) {
                self.stats.hits.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .bytes_from_cache
                    .fetch_add(part.len() as u64, Ordering::Relaxed);
                // 命中日志：区分「卡在磁盘」还是「卡在网络」的关键。
                tracing::trace!(
                    "[缓存] 命中 {path}#{bi} 取 {} 字节（磁盘）",
                    part.len()
                );
                out.extend_from_slice(&part);
                cur += part.len() as u64;

                if cur >= end {
                    break;
                }
                continue;
            }

            // 2. 未命中：整块从远端拉 + 存盘，再切出需要的片段。
            //    整块拉取是必须的——缓存要按块存，不能只存半个块。
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            // 未命中是「播放卡顿」最直接的来源，必须留痕。
            tracing::debug!(
                "[缓存] 未命中 {path}#{bi}（块 {block_start}..{}，共 {} MiB），开始拉取",
                block_start + block_len,
                block_len / (1024 * 1024)
            );
            let t0 = std::time::Instant::now();
            let data = self.fetch_block(path, &id, bi, block_len)?;
            tracing::debug!(
                "[缓存] 拉取完成 {path}#{bi}：{} 字节，耗时 {:?}",
                data.len(),
                t0.elapsed()
            );

            let avail = data.len().saturating_sub(within as usize);
            let take = avail.min((end - cur) as usize);
            if take == 0 {
                break;
            }
            out.extend_from_slice(&data[within as usize..within as usize + take]);
            cur += take as u64;

            if cur >= end {
                break;
            }
        }

        self.note_read(path, version, file_size, offset, len);
        Ok(out)
    }

    /// 从远端拉取一块并存进缓存（不做命中判断）。
    ///
    /// 拆出来是为了让 `read()` 的按需偏移读路径能复用同一套拉取逻辑：
    /// 命中时只读磁盘上的一个片段，未命中时才整块拉取。
    fn fetch_block(
        &self,
        path: &str,
        id: &BlockId,
        bi: u64,
        block_len: u64,
    ) -> Result<Vec<u8>, DavError> {
        // 从远端拉
        let bs = self.cfg.block_size as u64;
        let start = bi * bs;

        let data = if self.no_range.load(Ordering::Relaxed) {
            self.fetch_block_no_range(path, bi, block_len)?
        } else {
            match self.source.read_range(path, start, block_len) {
                Ok(Some(d)) => {
                    self.stats
                        .bytes_from_net
                        .fetch_add(d.len() as u64, Ordering::Relaxed);
                    d
                }
                Ok(None) => {
                    // 服务端忽略了 Range。标记下来，后续走整文件路径。
                    self.no_range.store(true, Ordering::Relaxed);
                    self.stats
                        .range_unsupported
                        .fetch_add(1, Ordering::Relaxed);
                    self.warn_no_range(path);
                    self.fetch_block_no_range(path, bi, block_len)?
                }
                Err(e) => {
                    // 重试与冷却已由 WebDavClient + Governor 处理，这里只做统计。
                    //
                    // **三类必须分开计**，否则健康摘要会误导排查：
                    // - 403/429 = 真风控（我们太吵）→ 要调低并发/限速；
                    // - 5xx = 上游自己坏了 → 调并发没用，得去修远端；
                    // - Throttled = 后台预取主动让路 → 这是**正常行为**，不是错误。
                    //
                    // 旧实现把三者都算进 `throttled`，于是「风控 29」实际全是
                    // 上游 500，看着像并发太高，方向完全错了。
                    match &e {
                        DavError::Forbidden => {
                            self.stats.throttled.fetch_add(1, Ordering::Relaxed);
                        }
                        DavError::Status { status, .. } if *status == 429 => {
                            self.stats.throttled.fetch_add(1, Ordering::Relaxed);
                        }
                        DavError::Status { status, .. } if (500..600).contains(status) => {
                            self.stats.upstream_errors.fetch_add(1, Ordering::Relaxed);
                            // 上游连续故障 → 暂停后台预取。
                            //
                            // 实测 2026-12-30：09:00–10:00 两个小时里同一块被重试
                            // 3329 次，其中绝大部分是后台预取白打的网络。
                            // 远端给不出数据时，预取每投一次都是浪费——
                            // 还会和前台读抢带宽，把「远端坏了」放大成「播放也卡」。
                            //
                            // **只挡后台**：前台读（用户在等）必须继续试。
                            if let Some(g) = self.source.governor_snapshot() {
                                if g.upstream_fails >= 3 {
                                    self.pause_prefetch_for_upstream(30);
                                }
                            }
                        }
                        DavError::Throttled => {
                            self.stats.bg_yields.fetch_add(1, Ordering::Relaxed);
                            // 后台让路不是错误，不计入 errors
                            return Err(e);
                        }
                        _ => {}
                    }
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            }
        };

        // 存进缓存（存之前先淘汰腾空间）
        self.store_block(id, &data);
        Ok(data)
    }

    /// 服务端不支持 Range 时的退路：整文件读，再切出需要的块。
    ///
    /// 如果文件大小在预算内，顺手把**所有**块都存进缓存——
    /// 这样后续读全部命中，不必每次都整文件下载。
    /// 超出预算时只存当前块（再整文件读会很慢，但正确性优先）。
    fn fetch_block_no_range(
        &self,
        path: &str,
        bi: u64,
        block_len: u64,
    ) -> Result<Vec<u8>, DavError> {
        let all = self.source.read_all(path)?;
        self.stats
            .bytes_from_net
            .fetch_add(all.len() as u64, Ordering::Relaxed);

        let bs = self.cfg.block_size as u64;
        let start = (bi * bs) as usize;
        let end = (start + block_len as usize).min(all.len());
        let data = if start < all.len() {
            all[start..end].to_vec()
        } else {
            Vec::new()
        };

        // 能否把整份文件都缓存下来？
        let budget = self.cfg.max_bytes / 2;
        if all.len() as u64 <= budget && all.len() as u64 <= self.cfg.prefetch_max_file_bytes {
            let version = self
                .source
                .stat(path)
                .ok()
                .flatten()
                .map(|e| version_of(&e))
                .unwrap_or_default();
            if !version.is_empty() {
                let total_blocks = all.len().div_ceil(bs as usize);
                for i in 0..total_blocks {
                    let s = i * bs as usize;
                    let e = (s + bs as usize).min(all.len());
                    let id = BlockId {
                        path: path.to_string(),
                        version: version.clone(),
                        index: i as u64,
                    };
                    self.store_block(&id, &all[s..e]);
                }
                tracing::info!(
                    "服务端不支持 Range，已整份缓存 {}（{} 块）",
                    path,
                    total_blocks
                );
            }
        }

        Ok(data)
    }

    fn warn_no_range(&self, path: &str) {
        if !self.no_range_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "WebDAV 服务端不支持 Range 请求（{}）。\
                 已退回整文件读取，缓存效率会明显下降；\
                 建议换用支持 Range 的服务端。",
                path
            );
        }
    }

    // -----------------------------------------------------------------
    // 块存取
    // -----------------------------------------------------------------

    /// 从磁盘加载一块里的**一个片段**。命中返回 `Some`。
    ///
    /// 不做整块 `std::fs::read`，而是
    /// `open` → `seek(within)` → `read_exact(take)`，只搬运调用方
    /// 真正要的那一段。
    ///
    /// 为什么需要它：播放器（mpv）是小块高频读者，实测每次读只有
    /// 64 KB 量级。整块读（16 MiB）会让**每次读请求都有约 6 ms 的
    /// 固定开销**——耗时几乎不随读取量变化，播放就变成「几秒卡一下」。
    /// 改成按需偏移读后，这个固定开销降到亚毫秒。
    ///
    /// 失败语义：索引缺失、大小不符、文件损坏一律返回 `None`
    /// （调用方按未命中处理），并顺手清掉脏索引。
    /// 锁只在查索引时持有，读文件期间不占锁。
    fn load_block_range(
        &self,
        id: &BlockId,
        expect_len: u64,
        within: u64,
        take: usize,
    ) -> Option<Vec<u8>> {
        if take == 0 || within.saturating_add(take as u64) > expect_len {
            return None;
        }

        let file = {
            let mut idx = self.index.lock();
            let size = idx.touch(id)?;
            if size != expect_len {
                tracing::debug!(
                    "块大小不符（索引 {} vs 期望 {}），丢弃 {}#{}",
                    size,
                    expect_len,
                    id.path,
                    id.index
                );
                idx.remove(id);
                return None;
            }
            idx.blocks.get(id)?.file.clone()
        };

        let path = self.block_path(&file);
        let mut f = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                // 文件被外部删掉了，索引也清掉
                tracing::debug!("缓存块文件打开失败（{e}），丢弃 {}", id.path);
                self.index.lock().remove(id);
                return None;
            }
        };

        // 校验磁盘上的实际长度，防止文件被截断后读到垃圾数据。
        // 这一步必须做——原来整块读靠 `data.len() == expect_len` 兜底，
        // 现在只读片段，不校验就发现不了截断。
        let actual = match f.metadata() {
            Ok(m) => m.len(),
            Err(e) => {
                tracing::debug!("缓存块文件元数据读取失败（{e}），丢弃 {}", id.path);
                self.index.lock().remove(id);
                return None;
            }
        };
        if actual != expect_len {
            tracing::warn!("缓存块文件长度异常，丢弃：{}", path.display());
            self.index.lock().remove(id);
            let _ = std::fs::remove_file(&path);
            return None;
        }

        if f.seek(SeekFrom::Start(within)).is_err() {
            return None;
        }
        let mut buf = vec![0u8; take];
        if f.read_exact(&mut buf).is_err() {
            tracing::warn!("缓存块文件片段读取失败，丢弃：{}", path.display());
            self.index.lock().remove(id);
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(buf)
    }

    /// 存一块到磁盘并登记索引。
    fn store_block(&self, id: &BlockId, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        // 单块就超过整个缓存上限：缓存没有意义
        if data.len() as u64 > self.cfg.max_bytes {
            return;
        }

        let Some(file) = write_block_file(&self.blocks_dir, id, data) else {
            return;
        };

        let should_flush = {
            let mut idx = self.index.lock();
            idx.insert(
                id.clone(),
                BlockMeta {
                    file,
                    size: data.len() as u64,
                    // last_access 由 Index::insert 统一盖章，这里给占位值
                    last_access: 0,
                },
            );
            let over = idx.total_bytes.saturating_sub(self.cfg.max_bytes);
            if over > 0 {
                evict_blocks(&self.blocks_dir, &self.stats, &mut idx, over);
            }
            idx.writes_since_flush += 1;
            idx.writes_since_flush >= FLUSH_EVERY_WRITES
        };

        // 定期落盘：只在 Drop 里落盘的话，进程被强杀就丢光索引
        if should_flush {
            self.flush_index();
        }
    }

    fn block_path(&self, file: &str) -> PathBuf {
        block_path_in(&self.blocks_dir, file)
    }

    // -----------------------------------------------------------------
    // 顺序读检测与预取
    // -----------------------------------------------------------------

    /// 记录一次读，判断是否顺序读，并按需投递预取。
    fn note_read(&self, path: &str, version: &str, file_size: u64, offset: u64, len: u64) {
        let end = offset + len;
        let bs = self.cfg.block_size as u64;

        let (sequential, last_block) = {
            let mut states = self.read_state.lock();
            let st = states.entry(path.to_string()).or_default();
            // 允许 1 个块以内的跳跃仍算顺序（播放器偶尔会回退一点重读）
            let gap_ok = offset >= st.last_end
                && offset - st.last_end <= bs
                && offset >= st.last_end.saturating_sub(bs);
            if gap_ok {
                st.streak = st.streak.saturating_add(1);
            } else {
                st.streak = 0;
            }
            st.last_end = end;
            let seq = st.streak >= 2;
            let lb = (end.saturating_sub(1)) / bs;
            (seq, lb)
        };

        // 顺序读 → 预取后续块
        if sequential && self.cfg.read_ahead_blocks > 0 {
            let total_blocks = file_size.div_ceil(bs);
            let start = last_block + 1;
            let stop = (start + self.cfg.read_ahead_blocks as u64).min(total_blocks);
            if start < stop {
                // 过滤掉已在队列里的块：播放器连续顺序读时会反复触发预取，
                // 不去重的话队列会被同一个块塞满，真正需要预取的块反而被挤掉。
                let blocks: Vec<u64> = {
                    let mut pending = self.pending.lock();
                    (start..stop)
                        .filter(|&bi| {
                            pending.insert(BlockId {
                                path: path.to_string(),
                                version: version.to_string(),
                                index: bi,
                            })
                        })
                        .collect()
                };
                if !blocks.is_empty() {
                    let queued = self.enqueue(Job::Blocks {
                        path: path.to_string(),
                        version: version.to_string(),
                        file_size,
                        blocks: blocks.clone(),
                    });
                    if !queued {
                        // 任务被丢弃（队列满/已停止）：必须把这几块从 pending 里摘掉。
                        // 否则它们会被永远当成「已在队列里」，之后再也不会被预取——
                        // 顺序读预取就此静默失效。
                        let mut pending = self.pending.lock();
                        for bi in &blocks {
                            pending.remove(&BlockId {
                                path: path.to_string(),
                                version: version.to_string(),
                                index: *bi,
                            });
                        }
                    }
                }
            }
        }

        // 下一集预取
        //
        // 点播跟随开启时**不做**这套按文件名猜的预取：点播软件已经明确
        // 给出接下来播什么（队列 / 轮播 / 续播点），猜出来的下一集往往
        // 根本不会播，白白占掉几 GB 带宽和缓存空间。
        if self.cfg.prefetch_next_episode
            && file_size > 0
            && !self.playlist_follow.load(Ordering::Relaxed)
        {
            let progress = end as f64 / file_size as f64;
            if progress >= self.cfg.prefetch_threshold {
                let file_name = crate::webdav::file_name_of(path);
                if is_video(&file_name) {
                    let already = {
                        let mut fired = self.next_episode_fired.lock();
                        !fired.insert(path.to_string())
                    };
                    if !already {
                        let dir = parent_dir(path);
                        tracing::info!(
                            "{} 已播到 {:.0}%，开始预取下一集",
                            path,
                            progress * 100.0
                        );
                        let queued = self.enqueue(Job::NextEpisode {
                            current: path.to_string(),
                            dir,
                        });
                        if !queued {
                            // 投递失败要摘掉去重标记，否则这一集再也等不到预取。
                            self.next_episode_fired.lock().remove(path);
                        }
                    }
                }
            }
        }
    }

    /// 投递预取任务。队列满或已停止时静默丢弃——
    /// 预取是优化，不该阻塞或报错。
    ///
    /// 返回是否真的投进去了。调用方需要据此决定「要不要把去重标记摘掉」：
    /// 任务被丢弃时若不摘标记，这个目标在进程内就**永远**不会再被投递。
    fn enqueue(&self, job: Job) -> bool {
        let Some(tx) = &self.job_tx else { return false };
        match tx.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::trace!("预取队列已满，丢弃任务");
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn spawn_worker(&self, rx: Receiver<Job>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
        // 线程需要的字段都 clone 一份，避免与引擎主结构共享 `&self`
        let dir = self.blocks_dir.clone();
        let cache_dir = self.dir.clone();
        let cfg = self.cfg.clone();
        let source = self.source.clone();
        let stats = self.stats.clone();
        let pending = self.pending.clone();
        let index = self.index.clone();
        let playlist_fired = self.playlist_fired.clone();

        // 并行预取线程数。
        //
        // 实测依据（AList + 115 CDN，2026-12-06）：
        // - 串行预取：每个 Range 请求有 1.5–2s 固定开销（302 + TLS + CDN 鉴权），
        //   吞吐只有 1.5–2 MiB/s。
        // - 并发 4×8 MiB：15.69 MiB/s，吞吐提升近 10 倍。
        //
        // **但并发不能高**：实测 3 线程并发预取时，115 CDN 返回 HTTP 403/500
        // （风控限流），而同样请求串行发 6 次全部 206。
        //
        // 旧版这里硬编码 2，结果「顺序预取 2 线程 + 点播预取 2 个整文件 +
        // 前台读」把 CDN 打到返回 500，前台读直接失败 → 播放卡顿。
        //
        // 现在真正的并发上限由 [`crate::governor::Governor`] 控制
        // （`limits.prefetch_concurrency`，默认 1），它还会在风控冷却期
        // 把后台配额压到 0。这里保持 2 个消费者线程：闸门排队时
        // 多一个线程能减少空转，实际并发仍由协调器裁决。
        const PREFETCH_THREADS: usize = 2;

        std::thread::Builder::new()
            .name("wdm-prefetch".into())
            .spawn(move || {
                let ctx = WorkerCtx {
                    dir: cache_dir,
                    blocks_dir: dir,
                    cfg,
                    source,
                    stats,
                    pending,
                    index,
                    playlist_fired,
                    stop,
                };

                // 用 scoped 线程并行消费同一个队列：
                // crossbeam 的 Receiver 是 MPMC，可以直接克隆给多个线程。
                std::thread::scope(|s| {
                    for i in 0..PREFETCH_THREADS {
                        let ctx = &ctx;
                        let rx = &rx;
                        s.spawn(move || {
                            while let Ok(job) = ctx.recv(rx) {
                                ctx.run(job);
                            }
                            tracing::debug!("预取线程 {i} 退出");
                        });
                    }
                });
            })
            .expect("启动预取线程失败")
    }

    // -----------------------------------------------------------------
    // 管理接口
    // -----------------------------------------------------------------

    /// 当前缓存占用（字节）。
    pub fn used_bytes(&self) -> u64 {
        self.index.lock().total_bytes
    }

    /// 缓存块数量。
    pub fn block_count(&self) -> usize {
        self.index.lock().blocks.len()
    }

    /// 只更新**保留集提示**，不做任何清理。
    ///
    /// 预算闸靠保留集区分「该留的」和「垃圾」。轮询每 5 秒一轮，
    /// 保留集必须跟着刷新——否则预算闸会拿 60 秒前的旧保留集去判断，
    /// 把刚播完的那一集仍当成「该留的」而算进占用。
    ///
    /// 与 [`Self::prune_finished`] 分开是因为两者频率不同：
    /// 这个每轮都调（只是覆盖一个 `HashSet`，极便宜），
    /// 清理要扫索引 + stat 磁盘，由调用方自己节流。
    pub fn set_keep_hint(&self, keep: &HashSet<String>) {
        let mut hint = self.keep_hint.lock();
        hint.clear();
        hint.extend(keep.iter().cloned());
    }

    /// 按点播状态**主动**清理已经播完的缓存。
    ///
    /// ## 为什么必须有这一层
    ///
    /// 淘汰（[`evict_blocks`]）完全是**被动**的：它只在 `store_block` 里作为
    /// 副作用触发，必须同时满足「有新块写入」**且**「已超上限」才会执行。
    ///
    /// 缓存顶满、命中率 100%、没有新数据进来时（实测 2026-12-07：
    /// 占用 8190/8192 MiB、`淘汰 0`、网络 0 MiB），播完的视频会**永久**躺着。
    /// 实测滞留 3.4 GiB，最久的一块 12.7 小时没人碰过。
    ///
    /// 所以清理必须由外部驱动：点播软件说「这些还要播」，其余的整份删掉。
    ///
    /// ## 什么一定不会被删
    ///
    /// - `keep` 里的路径（正在播 / 队列 / 轮播目标 / 续播点）；
    /// - 最近 `min_idle` 内被读过的路径（播放器可能还开着句柄）；
    /// - 正在预取的路径（`pending` / `playlist_fired` 里还有它）。
    ///
    /// `keep` 为空时**直接返回**——那意味着调用方没拿到点播状态，
    /// 这时候删缓存等于闭着眼睛删，宁可留着。
    ///
    /// ## 空闲时间怎么算
    ///
    /// 优先用本进程记的读时间；本进程没读过（启动时的存量块）就退到
    /// 块文件的修改时间——块是先落盘再登记索引的，写入时间能代表
    /// 「最后一次动它」。两个都拿不到就**不删**。
    ///
    /// 返回释放的字节数。
    pub fn prune_finished(&self, keep: &HashSet<String>, min_idle: Duration) -> u64 {
        if keep.is_empty() {
            return 0;
        }

        // 记下保留集，预算闸靠它区分「该留的」和「垃圾」。
        // 加锁顺序必须与预算闸一致（都是「keep_hint → 索引」），
        // 两处顺序相反就是经典死锁。这里先取 keep_hint 再取索引。
        {
            let mut hint = self.keep_hint.lock();
            hint.clear();
            hint.extend(keep.iter().cloned());
        }

        // 分阶段取快照，**不嵌套持锁**——清理一分钟才跑一次，
        // 多拷贝几百条元数据远比引入死锁风险划算。
        let per_path: HashMap<String, Vec<(BlockId, String)>> = {
            let idx = self.index.lock();
            let mut m: HashMap<String, Vec<(BlockId, String)>> = HashMap::new();
            for (id, meta) in idx.blocks.iter() {
                m.entry(id.path.clone())
                    .or_default()
                    .push((id.clone(), meta.file.clone()));
            }
            m
        };
        let busy: HashSet<String> = {
            let pending = self.pending.lock();
            let fired = self.playlist_fired.lock();
            let mut s: HashSet<String> = pending.iter().map(|id| id.path.clone()).collect();
            s.extend(fired.iter().cloned());
            s
        };
        let read_at: HashMap<String, std::time::Instant> = {
            self.last_read_at.lock().clone()
        };

        let now = std::time::Instant::now();
        let mut victims: Vec<(BlockId, String)> = Vec::new();
        let mut victim_paths: Vec<String> = Vec::new();

        for (path, blocks) in &per_path {
            if keep.contains(path) || busy.contains(path) {
                continue;
            }
            let idle = match read_at.get(path) {
                Some(t) => now.saturating_duration_since(*t),
                None => {
                    // 本进程没读过：退到最新一块的修改时间。
                    let newest = blocks
                        .iter()
                        .filter_map(|(_, f)| std::fs::metadata(self.block_path(f)).ok())
                        .filter_map(|md| md.modified().ok())
                        .max();
                    match newest {
                        Some(mt) => std::time::SystemTime::now()
                            .duration_since(mt)
                            .unwrap_or(Duration::ZERO),
                        // 拿不到时间就不删——宁可留着垃圾。
                        None => continue,
                    }
                }
            };
            if idle < min_idle {
                continue;
            }
            victim_paths.push(path.clone());
            victims.extend(blocks.iter().cloned());
        }

        if victims.is_empty() {
            return 0;
        }

        let mut freed = 0u64;
        {
            let mut idx = self.index.lock();
            for (id, file) in &victims {
                if let Some(meta) = idx.remove(id) {
                    freed += meta.size;
                    let _ = std::fs::remove_file(self.block_path(file));
                }
            }
        }

        // 被整份删掉的路径，状态表也要一起清，否则残留的顺序读状态
        // 和「下一集已预取」标记会让它再也不会被重新预取。
        {
            let mut rs = self.read_state.lock();
            let mut nf = self.next_episode_fired.lock();
            let mut ra = self.last_read_at.lock();
            for p in &victim_paths {
                rs.remove(p);
                nf.remove(p);
                ra.remove(p);
            }
        }

        for p in &victim_paths {
            tracing::info!(
                "已清理播完的缓存：{}（{} 块）",
                crate::webdav::file_name_of(p),
                per_path.get(p).map(|b| b.len()).unwrap_or(0)
            );
        }
        tracing::info!(
            "缓存清理完成：{} 个文件共 {} 块，释放 {} MiB",
            victim_paths.len(),
            victims.len(),
            freed / (1024 * 1024)
        );
        self.flush_index();
        freed
    }

    /// 丢弃某个路径**所有版本**的缓存块。
    ///
    /// 远端文件更新后调用，避免旧块继续占空间。
    pub fn invalidate_path(&self, path: &str) {
        let victims: Vec<(BlockId, String)> = {
            let idx = self.index.lock();
            idx.blocks
                .iter()
                .filter(|(k, _)| k.path == path)
                .map(|(k, m)| (k.clone(), m.file.clone()))
                .collect()
        };
        if victims.is_empty() {
            return;
        }
        let mut idx = self.index.lock();
        for (id, file) in victims {
            idx.remove(&id);
            let _ = std::fs::remove_file(self.block_path(&file));
        }
        tracing::debug!("已失效 {} 的 {} 个缓存块", path, idx.blocks.len());
    }

    /// 丢弃所有版本不是 `keep_version` 的块。
    pub fn drop_stale_versions(&self, path: &str, keep_version: &str) {
        let victims: Vec<(BlockId, String)> = {
            let idx = self.index.lock();
            idx.blocks
                .iter()
                .filter(|(k, _)| k.path == path && k.version != keep_version)
                .map(|(k, m)| (k.clone(), m.file.clone()))
                .collect()
        };
        if victims.is_empty() {
            return;
        }
        let mut idx = self.index.lock();
        for (id, file) in victims {
            idx.remove(&id);
            let _ = std::fs::remove_file(self.block_path(&file));
        }
    }

    /// 清空缓存。
    pub fn clear(&self) {
        let files: Vec<String> = {
            let idx = self.index.lock();
            idx.blocks.values().map(|m| m.file.clone()).collect()
        };
        {
            let mut idx = self.index.lock();
            idx.blocks.clear();
            idx.total_bytes = 0;
            idx.dirty = true;
        }
        for f in files {
            let _ = std::fs::remove_file(self.block_path(&f));
        }
        // 目录里可能还有索引里没记的孤儿文件，一并清掉
        if let Ok(rd) = std::fs::read_dir(&self.blocks_dir) {
            for e in rd.flatten() {
                if let Ok(sub) = std::fs::read_dir(e.path()) {
                    for f in sub.flatten() {
                        let _ = std::fs::remove_file(f.path());
                    }
                }
            }
        }
        self.read_state.lock().clear();
        self.last_read_at.lock().clear();
        self.next_episode_fired.lock().clear();
        self.playlist_fired.lock().clear();
        self.playlist_last_fire.lock().clear();
        self.upstream_pause_until.lock().take();
        self.pending.lock().clear();
    }

    /// 把索引落盘。退出前应调用，否则重启后缓存块会变成孤儿文件。
    pub fn flush_index(&self) {
        flush_index_to(&self.dir, &self.index);
    }

    fn load_index(dir: &Path) -> Index {
        let path = dir.join("index.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Index::default();
        };
        let Ok(disk) = serde_json::from_str::<DiskIndex>(&raw) else {
            tracing::warn!("缓存索引损坏，已忽略（缓存块会被重新下载）");
            return Index::default();
        };
        if disk.version != INDEX_FORMAT {
            tracing::info!(
                "缓存索引格式版本 {} 与当前 {} 不符，已忽略",
                disk.version,
                INDEX_FORMAT
            );
            return Index::default();
        }

        let mut idx = Index::default();
        let mut missing = 0usize;
        for (id, meta) in disk.blocks {
            // 只收磁盘上确实存在的块
            let shard = &meta.file[..2.min(meta.file.len())];
            if !dir.join("blocks").join(shard).join(&meta.file).is_file() {
                missing += 1;
                continue;
            }
            idx.total_bytes += meta.size;
            idx.tick = idx.tick.max(meta.last_access);
            idx.blocks.insert(id, meta);
        }
        if missing > 0 {
            tracing::info!("索引里有 {missing} 个块的磁盘文件缺失，已剔除");
        }
        idx
    }

    /// 清理索引外的孤儿块文件。
    ///
    /// ## 孤儿是怎么来的
    ///
    /// - 进程被强杀，索引还没落盘；
    /// - 旧版本 bug：预取写盘后不登记索引（已修，见 `prefetch_blocks`）；
    /// - 写到一半的临时文件（`*.tmp`）。
    ///
    /// 这些文件读路径**永远命中不了**（命中按索引查），却白占空间，
    /// 还让缓存目录可以无限膨胀——实测线上积了 322 个块、约 5 GB，
    /// 而索引里只有 8 条。
    ///
    /// ## 只删什么
    ///
    /// 只删 `blocks/` 下、以 `.blk` 或 `.tmp` 结尾、且不在索引里的文件。
    /// 不递归删除目录，不动索引里的任何块。
    ///
    /// ## 为什么还要看修改时间
    ///
    /// 「不在索引里」有两种可能：真的垃圾，或者**另一个实例正在写**
    /// （块先落盘、索引后登记，中间有个窗口）。
    /// 如果无条件删，同时跑两个实例时后启动的那个会把先启动那个刚写好的块删掉——
    /// 实测在并行测试里偶发复现过一次。
    ///
    /// 所以只删修改时间超过 10 分钟的文件。线上积压的孤儿都是小时级的，
    /// 照样能清干净；正在写入的块一定不会被误删。
    /// 拿不到修改时间时**不删**（宁可留着垃圾，也不能删掉有效数据）。
    fn sweep_orphans(blocks_dir: &Path, index: &Index) {
        const MIN_AGE: Duration = Duration::from_secs(600);

        let keep: HashSet<String> = index.blocks.values().map(|m| m.file.clone()).collect();
        let now = std::time::SystemTime::now();

        let Ok(shards) = std::fs::read_dir(blocks_dir) else {
            return;
        };

        let mut removed = 0usize;
        let mut freed = 0u64;

        for shard in shards.flatten() {
            if !shard.path().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            for f in files.flatten() {
                let name = f.file_name().to_string_lossy().to_string();

                let is_tmp = name.ends_with(".tmp");
                let is_blk = name.ends_with(".blk");
                if !is_tmp && !is_blk {
                    continue;
                }
                // 索引里的块一律不动
                if is_blk && keep.contains(&name) {
                    continue;
                }

                let Ok(meta) = f.metadata() else {
                    continue;
                };
                let old_enough = meta
                    .modified()
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age >= MIN_AGE);
                if !old_enough {
                    continue;
                }

                let size = meta.len();
                match std::fs::remove_file(f.path()) {
                    Ok(()) => {
                        removed += 1;
                        freed += size;
                    }
                    Err(e) => {
                        tracing::debug!("清理孤儿块 {} 失败：{e}", f.path().display());
                    }
                }
            }
        }

        if removed > 0 {
            tracing::info!(
                "清理了 {removed} 个索引外的孤儿缓存块，释放 {} MiB",
                freed / (1024 * 1024)
            );
        }
    }

    /// 预取线程是否已停止。
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// 后台预热整份文件。
    ///
    /// 用途：用户「手动预取」按钮，以及已知即将访问某文件时提前拉取。
    /// 已在磁盘上的块会被跳过，不重复下载。
    pub fn prefetch_whole_file(&self, path: &str, version: &str, file_size: u64) {
        if file_size == 0 || version.is_empty() {
            return;
        }
        self.enqueue(Job::WholeFile {
            path: path.to_string(),
            version: version.to_string(),
            file_size,
        });
    }

    /// 等待预取队列排空（测试与「立即停止」用）。
    pub fn pending_jobs(&self) -> usize {
        self.job_tx.as_ref().map(|tx| tx.len()).unwrap_or(0)
    }

    /// 周期性健康摘要（每 30 秒一行）。
    ///
    /// ## 为什么需要它
    ///
    /// 用户报「播放卡顿」时，最难的是判断问题出在哪一层：
    /// 缓存命中率低？网络慢？还是被风控挡住？
    /// 逐条请求日志要翻几百行才能得出结论，而这一行摘要直接给答案：
    ///
    /// - `命中率` 低 → 预取没跟上，或块被淘汰；
    /// - `风控` 在涨 → 并发太高，需要调低；
    /// - `上游` 在涨 → 远端自己坏了（5xx），调并发没用；
    /// - `让路` 在涨但前台正常 → 协调器在正常工作；
    /// - `未命中` 耗时高但风控/上游都是 0 → 远端/网络本身慢。
    pub fn health_summary(&self) -> String {
        let s = &self.stats;
        let hits = s.hits.load(Ordering::Relaxed);
        let misses = s.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let rate = if total > 0 {
            hits as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        format!(
            "命中 {hits}/{total}（{rate:.1}%）| 网络 {} MiB | 磁盘 {} MiB | 预取块 {} | 淘汰 {} | \
             风控 {} | 上游 {} | 让路 {} | 错误 {} | 队列 {} | 占用 {} MiB{}",
            s.bytes_from_net.load(Ordering::Relaxed) / (1024 * 1024),
            s.bytes_from_cache.load(Ordering::Relaxed) / (1024 * 1024),
            s.prefetched_blocks.load(Ordering::Relaxed),
            s.evictions.load(Ordering::Relaxed),
            s.throttled.load(Ordering::Relaxed),
            s.upstream_errors.load(Ordering::Relaxed),
            s.bg_yields.load(Ordering::Relaxed),
            s.errors.load(Ordering::Relaxed),
            self.pending_jobs(),
            self.used_bytes() / (1024 * 1024),
            self.upstream_note(),
        )
    }

    /// 上游故障附注：远端挂了就必须在这里点明，否则看日志的人会以为是我们的问题。
    fn upstream_note(&self) -> String {
        let Some(g) = self.source.governor_snapshot() else {
            return String::new();
        };
        if g.upstream_fails == 0 {
            return String::new();
        }
        format!(
            " | ⚠ 上游故障 连续 {} 次（累计 {}）：{}",
            g.upstream_fails, g.upstream_errors, g.last_upstream_detail
        )
    }

    /// 按点播列表预取一个文件。
    ///
    /// 与 [`Self::prefetch_whole_file`] 的区别有两点：
    ///
    /// 1. **自己 stat**。点播列表只给路径（有时连大小都没有），
    ///    版本标识必须自己问远端要——版本错了预取下来的块全部作废。
    /// 2. **去重**。轮询是每几秒一次，不去重的话同一个文件会被反复投递，
    ///    队列被同一个任务塞满，真正需要的反而挤不进去。
    ///
    /// ## 去重标记的生命周期
    ///
    /// 旧实现是「投过就永久标记」，结果这个路径在进程内**再也**不会被投递：
    /// 队列满被丢弃、上游 5xx 中途放弃、块被 LRU 淘汰——全都补不回来。
    /// 现在的规则是：
    ///
    /// - 投递失败 → 立刻摘标记，下一轮重试；
    /// - 整份任务跑完（无论成败）→ 预取线程摘标记，下一轮可以补投；
    /// - **已经整份在缓存里** → 不投递任务（省一次队列往返），
    ///   标记照常摘掉，这样块被淘汰后下一轮还能补上。
    ///
    /// `known_size` 只是提示；与 stat 结果不一致时以 stat 为准。
    pub fn prefetch_playlist_file(&self, path: &str, known_size: u64, reason: &str) {
        if path.is_empty() {
            return;
        }

        // ---- 第 1 道闸：上游故障熔断 ----
        //
        // 远端连续 5xx 时预取每投一次就是白打一次网络。实测 2026-12-30
        // 09:00–10:00 两个小时里同一块被重试 3329 次。
        //
        // **只挡后台预取**：前台读（用户在等）必须继续试。
        if let Some(until) = *self.upstream_pause_until.lock() {
            if until > std::time::Instant::now() {
                tracing::debug!(
                    "点播预取（{reason}）：上游故障暂停中（剩余 {}s），跳过 {path}",
                    until.saturating_duration_since(std::time::Instant::now()).as_secs()
                );
                return;
            }
        }

        // ---- 第 2 道闸：重复投递冷却 ----
        //
        // 实测同一集被投 158 次（每 10 秒一次）。任务跑完立刻摘 `fired`
        // 标记，下一轮又能投——缓存装不下时就变成无限重下。
        {
            let mut last = self.playlist_last_fire.lock();
            let now = std::time::Instant::now();
            if let Some(prev) = last.get(path) {
                let since = now.saturating_duration_since(*prev);
                if since < PREFETCH_REFIRE_COOLDOWN {
                    tracing::debug!(
                        "点播预取（{reason}）：{path} 距上次投递仅 {}s，冷却中（{}s）",
                        since.as_secs(),
                        PREFETCH_REFIRE_COOLDOWN.as_secs()
                    );
                    return;
                }
            }
            last.insert(path.to_string(), now);
        }

        // 去重：正在预取中的路径直接跳过。
        {
            let mut fired = self.playlist_fired.lock();
            if !fired.insert(path.to_string()) {
                return;
            }
        }

        let entry = match self.source.stat(path) {
            Ok(Some(e)) => e,
            Ok(None) => {
                tracing::debug!("点播预取：{path} 在远端不存在");
                self.playlist_fired.lock().remove(path);
                return;
            }
            Err(e) => {
                // stat 失败可能是临时的，下一轮允许重试
                tracing::debug!("点播预取：stat {path} 失败：{e}");
                self.playlist_fired.lock().remove(path);
                return;
            }
        };
        if entry.is_dir || entry.size == 0 {
            self.playlist_fired.lock().remove(path);
            return;
        }
        if entry.size > self.cfg.prefetch_max_file_bytes {
            tracing::info!(
                "点播预取：{} 有 {} MiB，超过上限 {} MiB，跳过",
                path,
                entry.size / (1024 * 1024),
                self.cfg.prefetch_max_file_bytes / (1024 * 1024)
            );
            self.playlist_fired.lock().remove(path);
            return;
        }
        let version = version_of(&entry);
        if version.is_empty() {
            tracing::debug!("点播预取：{path} 拿不到版本标识，跳过");
            self.playlist_fired.lock().remove(path);
            return;
        }
        let _ = known_size;

        // 已经整份在缓存里：不投递任务。
        // 每 5 秒一轮的轮询里，这是最常见的情况——不去重的话同一个
        // WholeFile 任务会被反复塞进队列，虽然块都会被跳过，但白占队列位置。
        let bs = self.cfg.block_size as u64;
        let total_blocks = entry.size.div_ceil(bs);
        let mut missing_bytes = 0u64;
        // 保留集必须在取索引锁**之前**读出来。
        // 预算闸的加锁顺序是「索引 → keep_hint」，`prune_finished` 是
        // 「keep_hint → 索引」；两处顺序相反就是经典死锁。
        let keep = self.keep_hint.lock().clone();
        let scope = if keep.is_empty() {
            BudgetScope::All
        } else {
            BudgetScope::KeepOnly
        };
        let mut over_budget = false;
        {
            let idx = self.index.lock();
            let mut all_cached = true;
            for bi in 0..total_blocks {
                let have = idx.blocks.contains_key(&BlockId {
                    path: path.to_string(),
                    version: version.clone(),
                    index: bi,
                });
                if !have {
                    all_cached = false;
                    let start = bi * bs;
                    missing_bytes += bs.min(entry.size.saturating_sub(start));
                }
            }
            if all_cached {
                tracing::debug!("点播预取（{reason}）：{path} 已整份在缓存中，无需投递");
                drop(idx);
                self.playlist_fired.lock().remove(path);
                return;
            }

            // ---- 第 3 道闸：预取预算 ----
            //
            // 预取目标总大小可能远超缓存上限（实测 13.7 GiB vs 8 GiB）。
            // 不做预算校验时，预取会把缓存整个占满并持续颠簸：
            // 正在播的那集被挤掉、轮播目标被挤掉，只剩「反复重下」。
            //
            // 预算 = 上限 × 比例 − 预取已占用的字节。
            // 「预取已占用」只算**本路径之外**的块——本路径的缺口单独算，
            // 否则同一个文件永远判定为超预算。
            //
            // 占用只算**保留集里的块**：保留集之外的是已播完的垃圾，
            // 它们不该占预算，否则「垃圾占预算 → 预取跳过 → 垃圾没人催 →
            // 一直不清」会把自己锁死（实测 E196 停摆 1 小时 4 分钟）。
            let budget = (self.cfg.max_bytes as f64 * PREFETCH_BUDGET_RATIO) as u64;
            let used_by_prefetch = budget_used_bytes(&idx.blocks, &keep, path, scope);
            let after = used_by_prefetch.saturating_add(missing_bytes);
            if after > budget {
                tracing::info!(
                    "点播预取（{reason}）：跳过 {}（还缺 {} MiB，预取已占 {} MiB，预算 {} MiB）——\
                     装不下就不下，避免缓存颠簸",
                    crate::webdav::file_name_of(path),
                    missing_bytes / (1024 * 1024),
                    used_by_prefetch / (1024 * 1024),
                    budget / (1024 * 1024)
                );
                over_budget = true;
            }
        }

        if over_budget {
            // 装不下时**立刻**清一次垃圾再走。
            //
            // 平时清理由轮询线程按 `min_idle` 节流（默认 60 秒），
            // 但「预取被拒」说明空间已经紧张到影响功能了——
            // 这时候等下一轮就是白等，垃圾占着的空间本来也该腾出来。
            // 这里传 `Duration::ZERO`：保留集之外的块立刻删。
            // 保留集本身一个字都不会动，安全性由 `prune_finished` 保证。
            if !keep.is_empty() {
                let freed = self.prune_finished(&keep, Duration::ZERO);
                if freed > 0 {
                    tracing::info!(
                        "预取被拒后紧急清理：释放 {} MiB，下一轮重新评估",
                        freed / (1024 * 1024)
                    );
                }
            }
            self.playlist_fired.lock().remove(path);
            return;
        }

        tracing::info!(
            "点播预取（{reason}）：{}（{} MiB，还缺 {} MiB）",
            path,
            entry.size / (1024 * 1024),
            missing_bytes / (1024 * 1024)
        );
        let queued = self.enqueue(Job::WholeFile {
            path: path.to_string(),
            version,
            file_size: entry.size,
        });
        if !queued {
            // 队列满 / 已停止：摘标记，否则这个目标永远等不到预取。
            self.playlist_fired.lock().remove(path);
        }
    }

    /// 上游连续故障时暂停点播预取一段时间。
    ///
    /// 由读路径在**连续**遇到 5xx 时调用。前台读不受影响——
    /// 用户在等，不能因为远端抖动就不给数据。
    pub fn pause_prefetch_for_upstream(&self, secs: u64) {
        let until = std::time::Instant::now() + Duration::from_secs(secs.max(1));
        let mut slot = self.upstream_pause_until.lock();
        // 只延长不缩短：多个读线程同时撞 5xx 时，先撞的不该被后撞的覆盖。
        if slot.is_none_or(|u| u < until) {
            *slot = Some(until);
            tracing::info!("上游连续故障：后台点播预取暂停 {}s（前台读不受影响）", secs);
        }
    }

    /// 点播跟随开关。开启时关闭「同目录下一集」的按文件名猜测预取。
    pub fn set_playlist_follow(&self, on: bool) {
        let was = self.playlist_follow.swap(on, Ordering::Relaxed);
        if was != on {
            tracing::info!(
                "点播跟随{}：{}",
                if on { "已开启" } else { "已关闭" },
                if on {
                    "改由点播列表决定预取目标，同目录下一集猜测已停用"
                } else {
                    "恢复同目录下一集猜测预取"
                }
            );
        }
    }
}

impl Drop for ReadCache {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 断开发送端，让工作线程的 recv 返回 Err 并退出
        self.job_tx.take();
        if let Some(h) = self.worker.lock().take() {
            let _ = h.join();
        }
        self.flush_index();
    }
}

/// 预取线程的上下文。
struct WorkerCtx {
    /// 缓存根目录（落盘索引要用）。
    dir: PathBuf,
    blocks_dir: PathBuf,
    cfg: CacheConfig,
    source: Arc<dyn DataSource>,
    stats: Arc<CacheStats>,
    /// 与主线程**共享**的索引。
    ///
    /// 预取下来的块必须登记进索引，否则读路径命中不了——
    /// 旧版就是漏了这一步，导致预取完全无效且留下大量孤儿文件。
    index: Arc<Mutex<Index>>,
    /// 与主线程共享的「已在队列里」集合，预取完一块就移除，
    /// 这样后续的顺序读能重新投递同一块（万一它被淘汰了）。
    pending: Arc<Mutex<HashSet<BlockId>>>,
    /// 与主线程共享的「点播预取去重」集合。
    ///
    /// 整份任务跑完必须摘掉，否则这个路径在进程内永远不会再被投递——
    /// 队列满被丢弃、让路中断、块被 LRU 淘汰，全都补不回来。
    playlist_fired: Arc<Mutex<HashSet<String>>>,
    stop: Arc<AtomicBool>,
}

impl WorkerCtx {
    /// 写块并登记索引（与 `ReadCache::store_block` 同一套逻辑）。
    fn store_block(&self, id: &BlockId, data: &[u8]) {
        if data.is_empty() || data.len() as u64 > self.cfg.max_bytes {
            return;
        }
        let Some(file) = write_block_file(&self.blocks_dir, id, data) else {
            return;
        };
        let should_flush = {
            let mut idx = self.index.lock();
            idx.insert(
                id.clone(),
                BlockMeta {
                    file,
                    size: data.len() as u64,
                    last_access: 0,
                },
            );
            let over = idx.total_bytes.saturating_sub(self.cfg.max_bytes);
            if over > 0 {
                evict_blocks(&self.blocks_dir, &self.stats, &mut idx, over);
            }
            idx.writes_since_flush += 1;
            idx.writes_since_flush >= FLUSH_EVERY_WRITES
        };

        // 预取是缓存块的主要来源，必须也能定期落盘，
        // 否则预取期间进程被强杀照样丢索引。
        if should_flush {
            flush_index_to(&self.dir, &self.index);
        }
    }

    fn recv(&self, rx: &Receiver<Job>) -> Result<Job, crossbeam_channel::RecvError> {
        rx.recv()
    }

    fn done(&self, path: &str, version: &str, bi: u64) {
        self.pending.lock().remove(&BlockId {
            path: path.to_string(),
            version: version.to_string(),
            index: bi,
        });
    }

    fn run(&self, job: Job) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        match job {
            Job::Blocks {
                path,
                version,
                file_size,
                blocks,
            } => self.prefetch_blocks(&path, &version, file_size, &blocks),
            Job::WholeFile {
                path,
                version,
                file_size,
            } => {
                let bs = self.cfg.block_size as u64;
                let all: Vec<u64> = (0..file_size.div_ceil(bs)).collect();
                self.prefetch_blocks(&path, &version, file_size, &all);
                // 无论成败都摘掉去重标记：这一轮可能因为让路/上游故障只下了一部分，
                // 下一轮点播轮询要能重新投递把剩下的补上。
                self.playlist_fired.lock().remove(&path);
            }
            Job::NextEpisode { current, dir } => self.prefetch_next_episode(&current, &dir),
        }
    }

    /// 预取一块。
    ///
    /// ## 为什么重试逻辑变了
    ///
    /// 旧实现只对 403 退避重试（1s、3s），其他错误直接放弃；而且退避是
    /// **每个预取线程各自**做的——两个线程同时撞风控、各自退避，
    /// 冷却期互相踩踏。
    ///
    /// 现在重试与全局冷却都下沉到 [`crate::webdav::WebDavClient::read_range_bg`]
    /// 与 [`crate::governor::Governor`]：撞到风控会触发**全局**冷却，
    /// 冷却期间所有预取一起让路，前台读优先。
    ///
    /// 返回 `None` 表示这一块本次放弃（让路或失败）。
    fn read_range_with_backoff(
        &self,
        path: &str,
        block_start: u64,
        block_len: u64,
        bi: u64,
    ) -> Option<Vec<u8>> {
        if self.stop.load(Ordering::Relaxed) {
            return None;
        }
        match self.source.read_range_bg(path, block_start, block_len) {
            Ok(Some(d)) => Some(d),
            Ok(None) => {
                // 服务端不支持 Range：整文件读一次
                match self.source.read_all(path) {
                    Ok(all) => {
                        let s = block_start as usize;
                        let e = (s + block_len as usize).min(all.len());
                        Some(all.get(s..e).unwrap_or(&[]).to_vec())
                    }
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!("预取 {path}#{bi} 整文件读失败：{e}");
                        None
                    }
                }
            }
            Err(DavError::Throttled) => {
                // 主动让路：不是错误，不计入 errors。
                // 这一块之后会被读路径重新拉，或下一轮预取补上。
                tracing::debug!("预取 {path}#{bi} 让路给前台读");
                None
            }
            Err(e) => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                tracing::debug!("预取 {path}#{bi} 失败：{e}");
                None
            }
        }
    }

    /// 预取指定块。已存在的块直接跳过，不重复下载。
    fn prefetch_blocks(&self, path: &str, version: &str, file_size: u64, blocks: &[u64]) {
        let bs = self.cfg.block_size as u64;

        // 连续这么多块都失败/让路就停本轮任务，避免对着挂掉的远端空转。
        const MAX_CONSECUTIVE_PREFETCH_FAIL: u32 = 3;
        let mut consecutive_fail = 0u32;

        for &bi in blocks {
            // 无论成功失败都要从 pending 里摘掉，否则该块永远无法再被投递
            self.done(path, version, bi);

            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let block_start = bi * bs;
            let block_len = bs.min(file_size.saturating_sub(block_start));
            if block_len == 0 {
                continue;
            }

            let id = BlockId {
                path: path.to_string(),
                version: version.to_string(),
                index: bi,
            };

            // 「已在缓存里」的判断必须查索引，不能查磁盘。
            //
            // 原实现查磁盘文件是否存在，于是「磁盘上有、索引里没有」的块
            // 会被当成已缓存跳过——但读路径是按索引命中的，索引里没有就
            // 等于没缓存。这正是历史上 322 个孤儿块（5 GB）的来源。
            if self.index.lock().blocks.contains_key(&id) {
                continue;
            }

            let data = match self.read_range_with_backoff(path, block_start, block_len, bi) {
                Some(d) => d,
                None => {
                    // 让路或失败：单块放弃，不要把整个任务打成一串错误。
                    // 注意 `done()` 已在上面调用，该块之后可以被重新投递。
                    //
                    // 让路时**继续下一块**而不是终止任务：让路是「现在别打 CDN」，
                    // 不是「这个文件放弃」。终止的话整份预取就白费了，
                    // 切集时照样卡。但连续失败要停，避免对着挂掉的远端空转。
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    consecutive_fail += 1;
                    if consecutive_fail >= MAX_CONSECUTIVE_PREFETCH_FAIL {
                        tracing::debug!(
                            "预取 {path} 连续 {consecutive_fail} 块失败/让路，暂停本轮任务"
                        );
                        return;
                    }
                    continue;
                }
            };
            consecutive_fail = 0;

            if self.stop.load(Ordering::Relaxed) {
                return;
            }

            // 必须走 store_block：它除了写盘还会 **登记索引** 并参与 LRU 淘汰。
            //
            // 原实现在这里手写了「建目录 → 写临时文件 → 改名」，写完只加了
            // 统计计数，**没有登记索引**。后果有三个：
            // 1. 预取下来的块前台一个都命中不了——读路径按索引命中，
            //    等于「下一集预取」白拉，切集时照样走网络；
            // 2. 这些文件成了索引外的孤儿，缓存目录可以无限膨胀；
            // 3. total_bytes 不含它们，缓存上限统计失真，LRU 也不会淘汰它们。
            self.store_block(&id, &data);

            self.stats
                .prefetched_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.stats
                .bytes_from_net
                .fetch_add(data.len() as u64, Ordering::Relaxed);
        }
    }

    /// 找出同目录的下一个视频文件并整份预取。
    fn prefetch_next_episode(&self, current: &str, dir: &str) {
        let entries = match self.source.list(dir) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("列目录 {dir} 失败，无法预取下一集：{e}");
                return;
            }
        };

        // 只看视频文件，按**自然序**排——这是「下一集」正确与否的关键
        let mut videos: Vec<DavEntry> = entries
            .into_iter()
            .filter(|e| !e.is_dir && is_video(&e.name))
            .collect();
        videos.sort_by(|a, b| natural_cmp(&a.name, &b.name));

        let cur = normalize_path(current);
        let Some(pos) = videos.iter().position(|e| normalize_path(&e.path) == cur) else {
            tracing::debug!("当前文件 {cur} 不在目录视频列表里，跳过下一集预取");
            return;
        };
        let Some(next) = videos.get(pos + 1) else {
            tracing::debug!("{cur} 已是最后一集");
            return;
        };

        if next.size > self.cfg.prefetch_max_file_bytes {
            tracing::info!(
                "下一集 {} 有 {} 字节，超过预取上限 {}，跳过",
                next.name,
                next.size,
                self.cfg.prefetch_max_file_bytes
            );
            return;
        }
        if next.size == 0 {
            return;
        }

        let version = version_of(next);
        if version.is_empty() {
            tracing::warn!("下一集 {} 拿不到版本标识，跳过预取", next.name);
            return;
        }

        tracing::info!(
            "预取下一集：{}（{} MiB）",
            next.name,
            next.size / (1024 * 1024)
        );
        self.stats.prefetched_episodes.fetch_add(1, Ordering::Relaxed);

        let bs = self.cfg.block_size as u64;
        let all: Vec<u64> = (0..next.size.div_ceil(bs)).collect();
        self.prefetch_blocks(&next.path, &version, next.size, &all);
    }
}

/// 把索引落盘（先写临时文件再改名）。
///
/// 抽成自由函数是因为**预取线程也要落盘**：预取是缓存块的主要来源，
/// 只让主线程落盘的话，预取期间进程被强杀照样丢索引。
///
/// ## 改名失败时保留旧索引
///
/// 旧实现是「目标存在就先删掉、再改名」。Windows 上目标文件被占用时
/// 改名会失败，这样一删一失败就把索引**弄丢了**——比留着旧版本糟得多。
/// 现在改名失败时保留磁盘上的旧索引（只是这次不更新），并清掉临时文件。
fn flush_index_to(dir: &Path, index: &Mutex<Index>) {
    let snapshot = {
        let mut idx = index.lock();
        if !idx.dirty {
            return;
        }
        idx.dirty = false;
        idx.writes_since_flush = 0;
        DiskIndex {
            version: INDEX_FORMAT,
            blocks: idx
                .blocks
                .iter()
                .map(|(k, m)| (k.clone(), m.clone()))
                .collect(),
        }
    };

    let json = match serde_json::to_string(&snapshot) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("索引序列化失败：{e}");
            return;
        }
    };

    let path = dir.join("index.json");
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json.as_bytes()) {
        tracing::warn!("索引写入失败：{e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        if path.is_file() {
            tracing::debug!("索引文件被占用，保留旧版本：{e}");
            let _ = std::fs::remove_file(&tmp);
        } else {
            tracing::warn!("索引改名失败：{e}");
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 块文件路径：按前 2 个十六进制字符分桶，避免单目录几万个文件拖慢目录枚举。
fn block_path_in(blocks_dir: &Path, file: &str) -> PathBuf {
    let shard = &file[..2.min(file.len())];
    blocks_dir.join(shard).join(file)
}

/// 把一块写到磁盘（临时文件 + 改名）。成功返回块文件名。
///
/// 抽成自由函数是因为**读路径和预取线程都要写块**，两边必须走同一套逻辑，
/// 否则很容易出现「一边登记索引、一边不登记」的偏差——这正是旧版预取
/// 留下 5 GB 孤儿块的根因。
///
/// ## 临时文件名必须唯一
///
/// 预取是多线程的（实测并发 4×8 MiB 可达 15.69 MiB/s）。
/// 若临时名固定为 `blk.tmp`，同一目录下两个线程会互相覆盖对方的临时文件，
/// 改名时源文件已被别的线程移走 → rename 失败。
/// 加上线程 id + 递增序号保证唯一。
fn write_block_file(blocks_dir: &Path, id: &BlockId, data: &[u8]) -> Option<String> {
    let file = block_file_name(id);
    let path = block_path_in(blocks_dir, &file);

    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("创建缓存子目录失败：{e}");
            return None;
        }
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tid = std::thread::current().id();
    let tmp = path.with_extension(format!("blk.{:?}.{seq}.tmp", tid));

    if let Err(e) = std::fs::write(&tmp, data) {
        tracing::warn!("写入缓存块失败：{e}");
        return None;
    }

    // ## Windows 上目标已存在时 rename 会失败
    //
    // 旧实现在这里「先删目标、再重试 rename」。这个做法有个致命窗口：
    // 如果重试也失败（临时文件被并发清理、文件被占用等），块就**丢了**——
    // 磁盘上没有、索引里却登记了。实测在并行测试里偶发复现过。
    //
    // 正确做法：同一块的内容必然相同（文件名就是 path+version+index 的哈希），
    // 所以目标已存在时**保留磁盘上那份**，只删掉自己的临时文件。
    // 万一留下的是截断文件也不怕——读路径会用 `metadata().len()` 校验长度，
    // 对不上就当未命中重新拉。
    if let Err(e) = std::fs::rename(&tmp, &path) {
        if path.is_file() {
            tracing::debug!("缓存块已存在，保留磁盘上的版本：{}（{e}）", path.display());
            let _ = std::fs::remove_file(&tmp);
            return Some(file);
        }
        tracing::warn!("缓存块改名失败：{e}");
        let _ = std::fs::remove_file(&tmp);
        return None;
    }

    Some(file)
}

/// LRU 淘汰，直到腾出 `need` 字节。调用方必须持有索引写锁。
fn evict_blocks(blocks_dir: &Path, stats: &CacheStats, idx: &mut Index, need: u64) {
    // 按最后访问时间升序排，最久没用的先走
    let mut order: Vec<(BlockId, u64)> = idx
        .blocks
        .iter()
        .map(|(k, m)| (k.clone(), m.last_access))
        .collect();
    order.sort_by_key(|(_, t)| *t);

    let mut freed = 0u64;
    for (id, _) in order {
        if freed >= need {
            break;
        }
        if let Some(meta) = idx.remove(&id) {
            let path = block_path_in(blocks_dir, &meta.file);
            let _ = std::fs::remove_file(&path);
            freed += meta.size;
            stats.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }

    if freed < need {
        tracing::warn!(
            "缓存淘汰未能腾出足够空间（需 {}，释放 {}），可能是外部文件占用",
            need,
            freed
        );
    }
}

/// 块文件名：128 位哈希（两路 FNV-1a，不同初值与乘数）。
///
/// 不用原路径做文件名是因为：
/// - Windows 单段文件名上限 255 字符，WebDAV 路径可能超长；
/// - 路径里可能有 `:`、`?`、`*` 等 Windows 非法字符；
/// - 哈希定长，目录项大小可控。
pub fn block_file_name(id: &BlockId) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;

    const P1: u64 = 0x0000_0100_0000_01b3;
    const P2: u64 = 0x0000_0100_0000_01b5;

    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h1 ^= b as u64;
            h1 = h1.wrapping_mul(P1);
            h2 = h2.wrapping_add(b as u64);
            h2 = h2.rotate_left(5) ^ h2.wrapping_mul(P2);
        }
    };

    feed(id.path.as_bytes());
    feed(b"\0");
    feed(id.version.as_bytes());
    feed(b"\0");
    feed(&id.index.to_le_bytes());

    format!("{h1:016x}{h2:016x}.blk")
}

/// 取父目录路径。根返回 `/`。
fn parent_dir(path: &str) -> String {
    let n = normalize_path(path);
    match n.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => n[..i].to_string(),
        None => "/".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// 轮询等待条件成立，超时返回。
    ///
    /// 后台预取是异步的，断言前必须等它干完；用轮询而不是固定 sleep，
    /// 这样既不会在慢机器上误判失败，也不会在快机器上白等。
    fn wait_for(cond: impl Fn() -> bool, timeout_ms: u64) -> bool {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        cond()
    }

    // -----------------------------------------------------------------
    // 测试用假数据源
    // -----------------------------------------------------------------

    /// 内存里的假 WebDAV。记录每个区间请求，用来断言预取行为。
    struct FakeSource {
        files: Mutex<HashMap<String, (Vec<u8>, Option<String>)>>,
        /// 记录 (path, offset, len)
        range_calls: Mutex<Vec<(String, u64, u64)>>,
        /// 记录整文件读次数
        all_calls: AtomicUsize,
        /// 模拟不支持 Range
        no_range: bool,
        /// 让 read_range 返回错误
        fail: bool,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                files: Mutex::new(HashMap::new()),
                range_calls: Mutex::new(Vec::new()),
                all_calls: AtomicUsize::new(0),
                no_range: false,
                fail: false,
            }
        }

        fn add(&self, path: &str, data: Vec<u8>, etag: Option<&str>) {
            self.files
                .lock()
                .insert(path.to_string(), (data, etag.map(|s| s.to_string())));
        }

        fn range_call_count(&self) -> usize {
            self.range_calls.lock().len()
        }

        fn requested_offsets(&self, path: &str) -> Vec<u64> {
            self.range_calls
                .lock()
                .iter()
                .filter(|(p, _, _)| p == path)
                .map(|(_, o, _)| *o)
                .collect()
        }
    }

    impl DataSource for FakeSource {
        fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
            let files = self.files.lock();
            let Some((data, etag)) = files.get(path) else {
                return Ok(None);
            };
            Ok(Some(DavEntry {
                path: path.to_string(),
                name: crate::webdav::file_name_of(path),
                is_dir: false,
                size: data.len() as u64,
                mtime: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
                ctime: None,
                etag: etag.clone(),
            }))
        }

        fn read_range(
            &self,
            path: &str,
            offset: u64,
            len: u64,
        ) -> Result<Option<Vec<u8>>, DavError> {
            if self.fail {
                return Err(DavError::Network("injected".into()));
            }
            self.range_calls
                .lock()
                .push((path.to_string(), offset, len));
            if self.no_range {
                return Ok(None);
            }
            let files = self.files.lock();
            let Some((data, _)) = files.get(path) else {
                return Err(DavError::NotFound(path.to_string()));
            };
            let s = offset as usize;
            let e = (s + len as usize).min(data.len());
            if s >= data.len() {
                return Ok(Some(Vec::new()));
            }
            Ok(Some(data[s..e].to_vec()))
        }

        fn read_all(&self, path: &str) -> Result<Vec<u8>, DavError> {
            self.all_calls.fetch_add(1, Ordering::Relaxed);
            let files = self.files.lock();
            let Some((data, _)) = files.get(path) else {
                return Err(DavError::NotFound(path.to_string()));
            };
            Ok(data.clone())
        }

        fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError> {
            let files = self.files.lock();
            let prefix = if dir == "/" {
                "/".to_string()
            } else {
                format!("{}/", dir.trim_end_matches('/'))
            };
            let mut out = Vec::new();
            for (p, (data, etag)) in files.iter() {
                if p.starts_with(&prefix) && !p[prefix.len()..].contains('/') {
                    out.push(DavEntry {
                        path: p.clone(),
                        name: crate::webdav::file_name_of(p),
                        is_dir: false,
                        size: data.len() as u64,
                        mtime: Some(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                        ),
                        ctime: None,
                        etag: etag.clone(),
                    });
                }
            }
            Ok(out)
        }
    }

    /// 小配置：块 1 KiB，方便用小数据测。
    fn small_cfg() -> CacheConfig {
        CacheConfig {
            dir: String::new(),
            max_bytes: 64 * 1024,
            block_size: 1024,
            read_ahead_blocks: 2,
            prefetch_next_episode: false,
            prefetch_threshold: 0.45,
            prefetch_max_file_bytes: 1024 * 1024,
            write_cache: true,
            max_dirty_bytes: 1024 * 1024,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "wdm-cache-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    /// 确定性数据：第 i 个字节 = i % 251。
    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    // -----------------------------------------------------------------
    // 基本读写
    // -----------------------------------------------------------------

    #[test]
    fn read_returns_correct_bytes() {
        let dir = temp_dir("basic");
        let src = Arc::new(FakeSource::new());
        let data = pattern(4096);
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        let got = cache.read("/a.bin", "e:v1", 4096, 0, 4096).unwrap();
        assert_eq!(got, data);
        cache.clear();
    }

    #[test]
    fn read_middle_range() {
        let dir = temp_dir("middle");
        let src = Arc::new(FakeSource::new());
        let data = pattern(4096);
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        let got = cache.read("/a.bin", "e:v1", 4096, 1500, 700).unwrap();
        assert_eq!(got, &data[1500..2200]);
        cache.clear();
    }

    #[test]
    fn read_spanning_multiple_blocks() {
        let dir = temp_dir("span");
        let src = Arc::new(FakeSource::new());
        let data = pattern(4096);
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        // 跨块 0、1、2
        let got = cache.read("/a.bin", "e:v1", 4096, 900, 2000).unwrap();
        assert_eq!(got, &data[900..2900]);
        cache.clear();
    }

    #[test]
    fn read_past_eof_is_clamped() {
        let dir = temp_dir("eof");
        let src = Arc::new(FakeSource::new());
        let data = pattern(1000);
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        // 读到 EOF 之外：应截断到文件长度
        let got = cache.read("/a.bin", "e:v1", 1000, 900, 5000).unwrap();
        assert_eq!(got.len(), 100);
        assert_eq!(got, &data[900..1000]);

        // 完全在 EOF 之外：空
        let got2 = cache.read("/a.bin", "e:v1", 1000, 2000, 100).unwrap();
        assert!(got2.is_empty());
        cache.clear();
    }

    #[test]
    fn zero_length_read_is_free() {
        let dir = temp_dir("zerolen");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(100), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        let got = cache.read("/a.bin", "e:v1", 100, 0, 0).unwrap();
        assert!(got.is_empty());
        assert_eq!(src.range_call_count(), 0, "零长度读不应发网络请求");
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 缓存命中
    // -----------------------------------------------------------------

    #[test]
    fn second_read_hits_cache() {
        let dir = temp_dir("hit");
        let src = Arc::new(FakeSource::new());
        let data = pattern(2048);
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        let calls_after_first = src.range_call_count();
        assert_eq!(calls_after_first, 2, "2048 字节 / 1 KiB 块 = 2 块");

        cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(
            src.range_call_count(),
            calls_after_first,
            "第二次读应完全命中缓存，不再发请求"
        );

        let snap = cache.stats.snapshot();
        assert_eq!(snap.hits, 2);
        assert_eq!(snap.misses, 2);
        assert!((snap.hit_rate() - 0.5).abs() < 1e-9);
        cache.clear();
    }

    #[test]
    fn version_change_invalidates_cache() {
        let dir = temp_dir("version");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(1024), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        cache.read("/a.bin", "e:v1", 1024, 0, 1024).unwrap();
        let first = src.range_call_count();

        // 版本变了：必须重新拉，不能返回旧数据
        cache.read("/a.bin", "e:v2", 1024, 0, 1024).unwrap();
        assert!(
            src.range_call_count() > first,
            "版本变化后应重新请求远端"
        );
        cache.clear();
    }

    #[test]
    fn invalidate_path_frees_blocks() {
        let dir = temp_dir("invalidate");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(2048), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(cache.block_count(), 2);
        assert_eq!(cache.used_bytes(), 2048);

        cache.invalidate_path("/a.bin");
        assert_eq!(cache.block_count(), 0);
        assert_eq!(cache.used_bytes(), 0);
        cache.clear();
    }

    #[test]
    fn drop_stale_versions_keeps_current() {
        let dir = temp_dir("stale");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(1024), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        cache.read("/a.bin", "e:v1", 1024, 0, 1024).unwrap();
        cache.read("/a.bin", "e:v2", 1024, 0, 1024).unwrap();
        assert_eq!(cache.block_count(), 2);

        cache.drop_stale_versions("/a.bin", "e:v2");
        assert_eq!(cache.block_count(), 1, "应只留下 v2 的块");
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 淘汰
    // -----------------------------------------------------------------

    #[test]
    fn lru_eviction_respects_limit() {
        let dir = temp_dir("evict");
        let src = Arc::new(FakeSource::new());
        // 16 KiB 文件 = 16 块；上限 8 KiB → 只能留 8 块
        src.add("/a.bin", pattern(16 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.max_bytes = 8 * 1024;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/a.bin", "e:v1", 16 * 1024, 0, 16 * 1024).unwrap();

        assert!(
            cache.used_bytes() <= 8 * 1024,
            "占用 {} 应不超过上限 8192",
            cache.used_bytes()
        );
        assert!(cache.stats.snapshot().evictions > 0, "应发生过淘汰");
        cache.clear();
    }

    #[test]
    fn eviction_keeps_most_recent() {
        let dir = temp_dir("lru-order");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(16 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.max_bytes = 4 * 1024; // 只留 4 块
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        // 先读前 4 块
        cache.read("/a.bin", "e:v1", 16 * 1024, 0, 4 * 1024).unwrap();
        // 再读后 4 块 → 前面的应被淘汰
        cache
            .read("/a.bin", "e:v1", 16 * 1024, 12 * 1024, 4 * 1024)
            .unwrap();

        // 回头读第 0 块：应未命中（已被淘汰），需要重新拉
        let before = src.range_call_count();
        cache.read("/a.bin", "e:v1", 16 * 1024, 0, 1024).unwrap();
        assert!(
            src.range_call_count() > before,
            "最久未用的块应已被淘汰，需重新拉取"
        );
        cache.clear();
    }

    #[test]
    fn block_larger_than_cache_is_not_stored() {
        let dir = temp_dir("toobig");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.max_bytes = 2048; // 比单块（1024）大，但比两块小
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        let got = cache.read("/a.bin", "e:v1", 4096, 0, 4096).unwrap();
        assert_eq!(got.len(), 4096, "读仍要正确");
        assert!(cache.used_bytes() <= 2048);
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 不支持 Range
    // -----------------------------------------------------------------

    #[test]
    fn falls_back_when_server_ignores_range() {
        let dir = temp_dir("norange");
        let src = Arc::new(FakeSource::new());
        let data = pattern(2048);
        src.add("/a.bin", data.clone(), Some("v1"));
        let src = Arc::new(FakeSource {
            no_range: true,
            ..FakeSource::new()
        });
        src.add("/a.bin", data.clone(), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        let got = cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(got, data, "不支持 Range 时仍要读对");
        assert_eq!(cache.stats.snapshot().range_unsupported, 1);
        assert!(src.all_calls.load(Ordering::Relaxed) >= 1);
        cache.clear();
    }

    #[test]
    fn no_range_caches_whole_file_when_affordable() {
        let dir = temp_dir("norange-whole");
        let data = pattern(2048);
        let src = Arc::new(FakeSource {
            no_range: true,
            ..FakeSource::new()
        });
        src.add("/a.bin", data.clone(), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.read("/a.bin", "e:v1", 2048, 0, 1024).unwrap();
        // 整份文件都应被缓存（2 块）
        assert_eq!(cache.block_count(), 2, "不支持 Range 时应整份缓存");

        let all_before = src.all_calls.load(Ordering::Relaxed);
        cache.read("/a.bin", "e:v1", 2048, 1024, 1024).unwrap();
        assert_eq!(
            src.all_calls.load(Ordering::Relaxed),
            all_before,
            "第二次读应命中缓存，不再整文件下载"
        );
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 预取
    // -----------------------------------------------------------------

    #[test]
    fn sequential_reads_trigger_read_ahead() {
        let dir = temp_dir("readahead");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(32 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 3;
        cfg.prefetch_next_episode = false;

        let cache = ReadCache::new(&dir, cfg.clone(), src.clone()).unwrap();
        let bs = 1024u64;

        // 连续顺序读 4 次（每次一块），应触发预取
        for i in 0..4 {
            cache
                .read("/a.bin", "e:v1", 32 * 1024, i * bs, bs)
                .unwrap();
        }

        // 期望值从配置推导，不写死：改了默认 read_ahead_blocks 这个测试不该跟着红。
        let want = (3 + cfg.read_ahead_blocks as u64) * bs;

        // 直接等「目标偏移被请求过」，不要等调用次数。
        //
        // 并行预取跑得比主线程读还快时，主线程的读会**命中预取块**，
        // 反而不再调用 source——按调用次数等待会超时，然后在预取没跑完时就断言。
        wait_for(
            || {
                src.requested_offsets("/a.bin")
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    >= want
            },
            5000,
        );

        let offsets = src.requested_offsets("/a.bin");
        let max_off = offsets.iter().copied().max().unwrap_or(0);
        assert!(
            max_off >= want,
            "预取应拉到第 {} 块之后（偏移 {want}），实际最大偏移 {max_off}",
            3 + cfg.read_ahead_blocks
        );
        cache.clear();
    }

    #[test]
    fn random_reads_do_not_trigger_read_ahead() {
        let dir = temp_dir("norandom");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(32 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 3;
        cfg.prefetch_next_episode = false;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        let bs = 1024u64;

        // 跳着读：0, 20, 5, 28, 2 —— 不构成顺序
        for &i in &[0u64, 20, 5, 28, 2] {
            cache.read("/a.bin", "e:v1", 32 * 1024, i * bs, bs).unwrap();
        }

        std::thread::sleep(std::time::Duration::from_millis(300));
        let offsets = src.requested_offsets("/a.bin");
        assert_eq!(offsets.len(), 5, "随机读不应触发任何预取");
        cache.clear();
    }

    #[test]
    fn next_episode_is_prefetched_at_threshold() {
        let dir = temp_dir("nextep");
        let src = Arc::new(FakeSource::new());
        // 三集，自然序 E1 < E2 < E10
        for name in ["E1.mp4", "E2.mp4", "E10.mp4"] {
            src.add(&format!("/{name}"), pattern(4096), Some("v"));
        }

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.45;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 读 E1 到 50%，越过阈值
        cache.read("/E1.mp4", "e:v", 4096, 0, 2048).unwrap();

        wait_for(|| src.requested_offsets("/E2.mp4").len() >= 4, 3000);

        let next = src.requested_offsets("/E2.mp4");
        assert!(
            !next.is_empty(),
            "E1 播过阈值后应预取下一集 E2（自然序，不是 E10）"
        );
        assert_eq!(
            cache.stats.snapshot().prefetched_episodes,
            1,
            "应只触发一次下一集预取"
        );
        cache.clear();
    }

    #[test]
    fn next_episode_uses_natural_order_not_lexicographic() {
        let dir = temp_dir("natural");
        let src = Arc::new(FakeSource::new());
        for name in ["E2.mp4", "E10.mp4"] {
            src.add(&format!("/{name}"), pattern(2048), Some("v"));
        }

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        // 播 E2 → 下一集应是 E10（字典序会错选成 E2 自己之后的 E10，
        // 但如果顺序是 E10、E2，字典序会把 E10 排在 E2 前）
        cache.read("/E2.mp4", "e:v", 2048, 0, 1024).unwrap();

        wait_for(|| !src.requested_offsets("/E10.mp4").is_empty(), 3000);
        assert!(
            !src.requested_offsets("/E10.mp4").is_empty(),
            "E2 的下一集应是 E10"
        );
        cache.clear();
    }

    #[test]
    fn next_episode_not_fired_below_threshold() {
        let dir = temp_dir("below-th");
        let src = Arc::new(FakeSource::new());
        for name in ["E1.mp4", "E2.mp4"] {
            src.add(&format!("/{name}"), pattern(4096), Some("v"));
        }

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.9;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/E1.mp4", "e:v", 4096, 0, 1024).unwrap(); // 只到 25%

        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            src.requested_offsets("/E2.mp4").is_empty(),
            "未到阈值不应预取下一集"
        );
        cache.clear();
    }

    #[test]
    fn next_episode_skips_non_video_siblings() {
        let dir = temp_dir("nonvideo");
        let src = Arc::new(FakeSource::new());
        for name in ["E1.mp4", "E1.srt", "cover.jpg", "E2.mkv"] {
            src.add(&format!("/{name}"), pattern(4096), Some("v"));
        }

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/E1.mp4", "e:v", 4096, 0, 1024).unwrap();

        wait_for(|| !src.requested_offsets("/E2.mkv").is_empty(), 3000);
        assert!(!src.requested_offsets("/E2.mkv").is_empty());
        assert!(
            src.requested_offsets("/E1.srt").is_empty(),
            "字幕文件不应被当成下一集"
        );
        assert!(
            src.requested_offsets("/cover.jpg").is_empty(),
            "封面图不应被当成下一集"
        );
        cache.clear();
    }

    #[test]
    fn next_episode_respects_size_cap() {
        let dir = temp_dir("cap");
        let src = Arc::new(FakeSource::new());
        src.add("/E1.mp4", pattern(4096), Some("v"));
        src.add("/E2.mp4", pattern(8192), Some("v"));

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;
        cfg.prefetch_max_file_bytes = 4096; // 下一集 8192 超过上限

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/E1.mp4", "e:v", 4096, 0, 1024).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            src.requested_offsets("/E2.mp4").is_empty(),
            "超过预取大小上限的下一集应跳过"
        );
        cache.clear();
    }

    #[test]
    fn last_episode_has_no_next() {
        let dir = temp_dir("lastep");
        let src = Arc::new(FakeSource::new());
        src.add("/E1.mp4", pattern(4096), Some("v"));
        src.add("/E2.mp4", pattern(4096), Some("v"));

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        // 播最后一集
        cache.read("/E2.mp4", "e:v", 4096, 0, 1024).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(500));
        // 不应崩溃，也不应预取 E1（那是上一集）
        assert!(src.requested_offsets("/E1.mp4").is_empty());
        cache.clear();
    }

    #[test]
    fn next_episode_fired_only_once_per_file() {
        let dir = temp_dir("once");
        let src = Arc::new(FakeSource::new());
        src.add("/E1.mp4", pattern(4096), Some("v"));
        src.add("/E2.mp4", pattern(4096), Some("v"));

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        for i in 0..4 {
            cache
                .read("/E1.mp4", "e:v", 4096, i * 1024, 1024)
                .unwrap();
        }

        std::thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(
            cache.stats.snapshot().prefetched_episodes,
            1,
            "同一文件多次越阈值只应触发一次"
        );
        cache.clear();
    }

    /// 点播跟随开启时，必须停掉「同目录下一集」的按文件名猜测。
    ///
    /// 回归依据（2026-12-07）：点播软件已经明确给出队列与轮播目标，
    /// 引擎却还在按文件名猜「下一集」，白拉几 GB 而且往往猜错。
    #[test]
    fn playlist_follow_disables_next_episode_guess() {
        let dir = temp_dir("followoff");
        let src = Arc::new(FakeSource::new());
        src.add("/E1.mp4", pattern(4096), Some("v"));
        src.add("/E2.mp4", pattern(4096), Some("v"));

        let mut cfg = small_cfg();
        cfg.prefetch_next_episode = true;
        cfg.prefetch_threshold = 0.1;
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.set_playlist_follow(true);
        cache.read("/E1.mp4", "e:v", 4096, 0, 1024).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            src.requested_offsets("/E2.mp4").is_empty(),
            "点播跟随开启时不应再按文件名猜下一集"
        );
        assert_eq!(cache.stats.snapshot().prefetched_episodes, 0);

        // 关掉跟随后应立刻恢复猜测
        cache.set_playlist_follow(false);
        cache.read("/E1.mp4", "e:v", 4096, 1024, 1024).unwrap();
        assert!(
            wait_for(
                || !src.requested_offsets("/E2.mp4").is_empty(),
                2000
            ),
            "关闭跟随后应恢复同目录下一集预取"
        );
        cache.clear();
    }

    /// 点播预取的去重标记必须在任务跑完后释放，否则该路径永远补不回来。
    #[test]
    fn playlist_fired_is_released_after_job() {
        let dir = temp_dir("firedrelease");
        let src = Arc::new(FakeSource::new());
        src.add("/E2.mp4", pattern(4096), Some("v"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.prefetch_playlist_file("/E2.mp4", 0, "queue");

        assert!(
            wait_for(|| cache.block_count() > 0, 2000),
            "整份预取应已落地"
        );
        // 任务跑完后标记必须摘掉
        assert!(
            wait_for(
                || !cache.playlist_fired.lock().contains("/E2.mp4"),
                2000
            ),
            "任务完成后应释放去重标记，否则永远无法补投"
        );

        // 已整份在缓存里：再次投递不应再产生任何网络请求
        let before = src.range_call_count();
        cache.prefetch_playlist_file("/E2.mp4", 0, "queue");
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(
            src.range_call_count(),
            before,
            "已整份缓存的目标不应重复下载"
        );

        // 块被清掉后必须能重新预取（自愈）
        cache.clear();
        cache.prefetch_playlist_file("/E2.mp4", 0, "queue");
        assert!(
            wait_for(|| cache.block_count() > 0, 2000),
            "缓存被清空后应能重新预取"
        );
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 持久化
    // -----------------------------------------------------------------

    #[test]
    fn index_persists_across_restart() {
        let dir = temp_dir("persist");
        let data = pattern(2048);

        {
            let src = Arc::new(FakeSource::new());
            src.add("/a.bin", data.clone(), Some("v1"));
            let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
            cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
            assert_eq!(cache.block_count(), 2);
            cache.flush_index();
        } // 引擎销毁

        // 重新创建：索引应被载入，读取应命中缓存
        let src2 = Arc::new(FakeSource::new());
        src2.add("/a.bin", data.clone(), Some("v1"));
        let cache2 = ReadCache::new(&dir, small_cfg(), src2.clone()).unwrap();
        assert_eq!(cache2.block_count(), 2, "索引应从磁盘恢复");

        cache2.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(
            src2.range_call_count(),
            0,
            "重启后应命中磁盘缓存，不再请求远端"
        );
        cache2.clear();
    }

    #[test]
    fn corrupt_index_is_ignored_not_fatal() {
        let dir = temp_dir("corrupt");
        std::fs::write(dir.join("index.json"), b"{ this is not json").unwrap();

        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(1024), Some("v1"));
        // 损坏的索引不应让引擎创建失败
        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        assert_eq!(cache.block_count(), 0);
        let got = cache.read("/a.bin", "e:v1", 1024, 0, 1024).unwrap();
        assert_eq!(got.len(), 1024);
        cache.clear();
    }

    #[test]
    fn missing_block_files_are_dropped_from_index() {
        let dir = temp_dir("orphan");
        let data = pattern(2048);

        {
            let src = Arc::new(FakeSource::new());
            src.add("/a.bin", data.clone(), Some("v1"));
            let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
            cache.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
            cache.flush_index();
        }

        // 外部把块文件删了
        for e in std::fs::read_dir(dir.join("blocks")).unwrap().flatten() {
            for f in std::fs::read_dir(e.path()).unwrap().flatten() {
                let _ = std::fs::remove_file(f.path());
            }
        }

        let src2 = Arc::new(FakeSource::new());
        src2.add("/a.bin", data.clone(), Some("v1"));
        let cache2 = ReadCache::new(&dir, small_cfg(), src2.clone()).unwrap();
        assert_eq!(cache2.block_count(), 0, "磁盘上不存在的块应从索引剔除");
        let got = cache2.read("/a.bin", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(got.len(), 2048, "仍要能正常读");
        cache2.clear();
    }

    // -----------------------------------------------------------------
    // 错误处理
    // -----------------------------------------------------------------

    #[test]
    fn source_error_propagates() {
        let dir = temp_dir("err");
        let src = Arc::new(FakeSource {
            fail: true,
            ..FakeSource::new()
        });
        src.add("/a.bin", pattern(1024), Some("v1"));

        let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
        let r = cache.read("/a.bin", "e:v1", 1024, 0, 1024);
        assert!(r.is_err(), "远端错误应向上传播");
        assert!(cache.stats.snapshot().errors > 0);
        cache.clear();
    }

    #[test]
    fn unwritable_cache_dir_is_rejected() {
        // 用一个「文件」当目录用，创建必然失败
        let dir = temp_dir("notwritable");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();

        let src = Arc::new(FakeSource::new());
        let r = ReadCache::new(&blocker, small_cfg(), src);
        assert!(r.is_err(), "缓存目录不可用时必须报错，而不是静默失败");
    }

    // -----------------------------------------------------------------
    // 哈希与路径
    // -----------------------------------------------------------------

    #[test]
    fn block_file_name_is_stable_and_unique() {
        let mk = |p: &str, v: &str, i: u64| BlockId {
            path: p.to_string(),
            version: v.to_string(),
            index: i,
        };
        let a = block_file_name(&mk("/a.mp4", "e:1", 0));
        assert_eq!(a, block_file_name(&mk("/a.mp4", "e:1", 0)), "应稳定");
        assert_ne!(a, block_file_name(&mk("/a.mp4", "e:1", 1)), "块号应影响");
        assert_ne!(a, block_file_name(&mk("/a.mp4", "e:2", 0)), "版本应影响");
        assert_ne!(a, block_file_name(&mk("/b.mp4", "e:1", 0)), "路径应影响");
        assert!(a.ends_with(".blk"));
        assert_eq!(a.len(), 32 + 4, "128 位哈希 = 32 十六进制字符 + .blk");
    }

    #[test]
    fn block_file_name_no_separator_collision() {
        // "a" + "bc" 与 "ab" + "c" 不应撞哈希（靠 \0 分隔符）
        let mk = |p: &str, v: &str| BlockId {
            path: p.to_string(),
            version: v.to_string(),
            index: 0,
        };
        assert_ne!(
            block_file_name(&mk("/a", "bc")),
            block_file_name(&mk("/ab", "c"))
        );
    }

    #[test]
    fn parent_dir_cases() {
        assert_eq!(parent_dir("/a/b/c.mp4"), "/a/b");
        assert_eq!(parent_dir("/c.mp4"), "/");
        assert_eq!(parent_dir("/"), "/");
    }

    #[test]
    fn stats_snapshot_hit_rate() {
        let s = StatsSnapshot::default();
        assert_eq!(s.hit_rate(), 0.0, "无请求时命中率应为 0 而不是 NaN");
        let s2 = StatsSnapshot {
            hits: 3,
            misses: 1,
            ..Default::default()
        };
        assert!((s2.hit_rate() - 0.75).abs() < 1e-9);
    }

    // -----------------------------------------------------------------
    // 回归：预取必须登记索引
    // -----------------------------------------------------------------

    /// 预取下来的块，前台读必须直接命中，不再走网络。
    ///
    /// 旧实现在 `prefetch_blocks` 里手写了写盘逻辑，**没有登记索引**，
    /// 于是预取块前台一个都命中不了——「下一集预取」等于白拉，
    /// 还留下大量索引外的孤儿文件。这个测试锁住修复。
    #[test]
    fn prefetched_blocks_are_hit_by_foreground_reads() {
        let dir = temp_dir("prefetch-hit");
        let src = Arc::new(FakeSource::new());
        let data = pattern(16 * 1024);
        src.add("/a.bin", data.clone(), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0; // 关掉顺序预取，只测显式整文件预取
        cfg.prefetch_next_episode = false;

        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.prefetch_whole_file("/a.bin", "e:v1", 16 * 1024);

        assert!(
            wait_for(|| cache.block_count() >= 16, 5000),
            "预取应把 16 个块都登记进索引，实际只有 {} 个",
            cache.block_count()
        );

        let before = src.range_call_count();
        let got = cache.read("/a.bin", "e:v1", 16 * 1024, 0, 16 * 1024).unwrap();
        assert_eq!(got, data, "预取后的前台读应返回正确数据");
        assert_eq!(
            src.range_call_count(),
            before,
            "预取过的块前台读不应再走网络"
        );

        cache.clear();
    }

    // -----------------------------------------------------------------
    // 回归：启动时清理孤儿块
    // -----------------------------------------------------------------

    /// 索引外的 `.blk` 和残留 `.tmp` 应在启动时被清掉，索引里的块必须保留。
    #[test]
    fn orphan_blocks_are_swept_on_startup() {
        // 注意：tag 必须唯一。`temp_dir` 只按 tag + pid 区分目录，
        // 与已有的 `temp_dir("orphan")` 测试重名会在并行执行时互相删文件。
        let dir = temp_dir("orphan-sweep");
        let src = Arc::new(FakeSource::new());
        src.add("/a.bin", pattern(4096), Some("v1"));

        let kept = block_file_name(&BlockId {
            path: "/a.bin".to_string(),
            version: "e:v1".to_string(),
            index: 0,
        });

        {
            let cache = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();
            cache.read("/a.bin", "e:v1", 4096, 0, 4096).unwrap();
            cache.flush_index();
            assert!(cache.block_count() > 0, "应当已有缓存块");
        } // drop：预取线程停止

        // 手工造一个索引外的孤儿块，和一个进程被杀留下的半截临时文件
        let orphan = block_file_name(&BlockId {
            path: "/ghost.bin".to_string(),
            version: "e:v1".to_string(),
            index: 0,
        });
        let shard_dir = dir.join("blocks").join(&orphan[..2]);
        std::fs::create_dir_all(&shard_dir).unwrap();
        let orphan_path = shard_dir.join(&orphan);
        std::fs::write(&orphan_path, b"orphan-data").unwrap();
        let tmp_path = shard_dir.join("dead.blk.ThreadId(1).0.tmp");
        std::fs::write(&tmp_path, b"half-written").unwrap();

        // 真实孤儿都是小时级的：把修改时间拨到 1 小时前
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        for p in [&orphan_path, &tmp_path] {
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(old).unwrap();
        }

        // 再造一个「刚刚写入」的索引外块：它可能属于另一个正在运行的实例，
        // 清理必须放过它。
        let fresh = shard_dir.join(block_file_name(&BlockId {
            path: "/fresh.bin".to_string(),
            version: "e:v1".to_string(),
            index: 0,
        }));
        std::fs::write(&fresh, b"just-written").unwrap();

        // 重新启动
        let cache2 = ReadCache::new(&dir, small_cfg(), src.clone()).unwrap();

        assert!(!orphan_path.exists(), "索引外的旧孤儿块应被清理");
        assert!(!tmp_path.exists(), "残留临时文件应被清理");
        assert!(
            fresh.exists(),
            "刚写入的块不应被清理——它可能属于另一个正在运行的实例"
        );
        // 诊断：失败时把 blocks 目录的实际内容打出来
        let mut actual: Vec<(String, u64)> = Vec::new();
        if let Ok(shards) = std::fs::read_dir(dir.join("blocks")) {
            for s in shards.flatten() {
                if let Ok(files) = std::fs::read_dir(s.path()) {
                    for f in files.flatten() {
                        actual.push((
                            f.file_name().to_string_lossy().to_string(),
                            f.metadata().map(|m| m.len()).unwrap_or(0),
                        ));
                    }
                }
            }
        }
        actual.sort();

        assert!(
            dir.join("blocks").join(&kept[..2]).join(&kept).is_file(),
            "索引里的块必须保留；kept={kept}，blocks 实际内容={actual:?}，cache2 索引块数={}",
            cache2.block_count()
        );

        cache2.clear();
    }

    // -----------------------------------------------------------------
    // 主动清理已播完的缓存
    // -----------------------------------------------------------------

    /// 保留集里的文件绝对不能删——正在播的那一集就在里面。
    #[test]
    fn prune_keeps_everything_in_keep_set() {
        let dir = temp_dir("prune-keep");
        let src = Arc::new(FakeSource::new());
        src.add("/playing.mp4", pattern(2048), Some("v1"));
        src.add("/queued.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/playing.mp4", "e:v1", 2048, 0, 2048).unwrap();
        cache.read("/queued.mp4", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(cache.block_count(), 4);

        let keep: HashSet<String> =
            ["/playing.mp4".to_string(), "/queued.mp4".to_string()].into();
        // min_idle 设成 0：就算「立刻就闲置」也不能删，保留集是硬保护。
        let freed = cache.prune_finished(&keep, Duration::ZERO);

        assert_eq!(freed, 0, "保留集里的文件一个字节都不能删");
        assert_eq!(cache.block_count(), 4);
        cache.clear();
    }

    /// 保留集为空 = 调用方没拿到点播状态 → 一律不动。
    ///
    /// 这是「点播软件没启动时绝不能闭着眼睛删缓存」这条底线的回归。
    #[test]
    fn prune_with_empty_keep_set_is_a_no_op() {
        let dir = temp_dir("prune-empty");
        let src = Arc::new(FakeSource::new());
        src.add("/a.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/a.mp4", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(cache.block_count(), 2);

        let freed = cache.prune_finished(&HashSet::new(), Duration::ZERO);

        assert_eq!(freed, 0, "保留集为空时必须什么都不删");
        assert_eq!(cache.block_count(), 2, "块应原封不动");
        cache.clear();
    }

    /// 不在保留集、且空闲够久的文件，整份删掉。
    #[test]
    fn prune_removes_idle_files_outside_keep_set() {
        let dir = temp_dir("prune-stale");
        let src = Arc::new(FakeSource::new());
        src.add("/done.mp4", pattern(2048), Some("v1"));
        src.add("/playing.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/done.mp4", "e:v1", 2048, 0, 2048).unwrap();
        cache.read("/playing.mp4", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(cache.block_count(), 4);

        // 空闲阈值设成 0：本进程刚读过也照样算「够久」，只让保留集起作用。
        let keep: HashSet<String> = ["/playing.mp4".to_string()].into();
        let freed = cache.prune_finished(&keep, Duration::ZERO);

        assert_eq!(freed, 2048, "应释放已播完那一集的全部字节");
        assert_eq!(cache.block_count(), 2, "只应剩下正在播的那一集");
        assert!(
            !cache.last_read_at.lock().contains_key("/done.mp4"),
            "被清掉的路径，读取时间记录也要一起清"
        );
        cache.clear();
    }

    /// 空闲时间不够的文件不删——播放器可能还开着句柄。
    #[test]
    fn prune_respects_min_idle() {
        let dir = temp_dir("prune-idle");
        let src = Arc::new(FakeSource::new());
        src.add("/just-read.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/just-read.mp4", "e:v1", 2048, 0, 2048).unwrap();

        // 刚读过，阈值 1 小时 → 不该删。
        let keep: HashSet<String> = ["/something-else.mp4".to_string()].into();
        let freed = cache.prune_finished(&keep, Duration::from_secs(3600));

        assert_eq!(freed, 0, "刚读过的文件不应被清理");
        assert_eq!(cache.block_count(), 2);
        cache.clear();
    }

    /// 启动时的存量块（本进程没读过）按块文件修改时间兜底。
    ///
    /// 这是「新版本启动后自动回收上个版本滞留的 3.4 GiB」那条路径的回归。
    #[test]
    fn prune_uses_block_mtime_for_blocks_never_read_in_this_process() {
        let dir = temp_dir("prune-legacy");
        let src = Arc::new(FakeSource::new());
        src.add("/legacy.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/legacy.mp4", "e:v1", 2048, 0, 2048).unwrap();
        assert_eq!(cache.block_count(), 2);

        // 模拟「另一个进程留下的存量」：抹掉本进程的读时间记录。
        cache.last_read_at.lock().clear();

        // 块文件是刚写的 → 阈值 1 小时不该删。
        let keep: HashSet<String> = ["/other.mp4".to_string()].into();
        assert_eq!(
            cache.prune_finished(&keep, Duration::from_secs(3600)),
            0,
            "块文件刚写入，不应按存量清理"
        );
        assert_eq!(cache.block_count(), 2);

        // 阈值设成 0 → 没有读记录时按 mtime 兜底，mtime 早于 now，必然够久。
        let freed = cache.prune_finished(&keep, Duration::ZERO);
        assert_eq!(freed, 2048, "存量块应按 mtime 兜底被清掉");
        assert_eq!(cache.block_count(), 0);
        cache.clear();
    }

    /// 正在预取的路径不能删——删了预取线程会把块写进一个已被摘掉的路径。
    #[test]
    fn prune_skips_paths_being_prefetched() {
        let dir = temp_dir("prune-busy");
        let src = Arc::new(FakeSource::new());
        src.add("/prefetching.mp4", pattern(2048), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();
        cache.read("/prefetching.mp4", "e:v1", 2048, 0, 2048).unwrap();

        // 假装这个路径正在被点播预取。
        cache
            .playlist_fired
            .lock()
            .insert("/prefetching.mp4".to_string());

        let keep: HashSet<String> = ["/other.mp4".to_string()].into();
        let freed = cache.prune_finished(&keep, Duration::ZERO);

        assert_eq!(freed, 0, "正在预取的路径不能删");
        assert_eq!(cache.block_count(), 2);
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 缓存颠簸防护（v0.2.6）
    //
    // 实测 2026-12-30：预取目标 13.7 GiB vs 缓存上限 8 GiB，
    // 同一集被投递 158 次、写盘 19 GB、淘汰 3855 块。
    // -----------------------------------------------------------------

    /// 同一路径在冷却期内不会被重复投递。
    ///
    /// 这是「任务跑完立刻摘 fired 标记 → 下一轮又投」的直接防线。
    #[test]
    fn playlist_refire_respects_cooldown() {
        let dir = temp_dir("refire-cooldown");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 第一次投递
        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        // 等任务跑完，fired 标记会被摘掉——这正是旧实现能无限重投的原因
        assert!(
            wait_for(|| !cache.playlist_fired.lock().contains("/ep.mp4"), 3000),
            "任务跑完后应摘掉 fired 标记"
        );

        // 冷却期内立刻再投：必须被挡住
        let before = src.range_call_count();
        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        assert!(
            !cache.playlist_fired.lock().contains("/ep.mp4"),
            "冷却期内不应重新投递"
        );
        assert_eq!(
            src.range_call_count(),
            before,
            "冷却期内不应产生新的网络请求"
        );
        cache.clear();
    }

    /// 冷却表人为拨到过去之后，允许重新投递。
    ///
    /// 反向断言：不能因为加了冷却就「永远不补投」——
    /// 块被淘汰后必须还能补回来。
    #[test]
    fn playlist_refire_allowed_after_cooldown_expires() {
        let dir = temp_dir("refire-expired");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        assert!(wait_for(
            || !cache.playlist_fired.lock().contains("/ep.mp4"),
            3000
        ));

        // 模拟「块被 LRU 淘汰」：把索引里这个路径的块全摘掉。
        // 不这么做的话第二次投递会走 `all_cached` 早退，
        // 测出来的就不是冷却到期、而是「已缓存」。
        {
            let mut idx = cache.index.lock();
            let gone: Vec<BlockId> = idx
                .blocks
                .keys()
                .filter(|id| id.path == "/ep.mp4")
                .cloned()
                .collect();
            for id in gone {
                idx.remove(&id);
            }
        }
        assert_eq!(cache.block_count(), 0, "应已模拟出「块被淘汰」的状态");

        // 把上次投递时间拨到很久以前，模拟冷却到期
        cache.playlist_last_fire.lock().insert(
            "/ep.mp4".to_string(),
            std::time::Instant::now() - PREFETCH_REFIRE_COOLDOWN - Duration::from_secs(1),
        );

        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        assert!(
            cache.playlist_fired.lock().contains("/ep.mp4"),
            "冷却到期后应允许补投，否则块被淘汰后永远补不回来"
        );
        cache.clear();
    }

    /// 预取超预算时跳过投递。
    ///
    /// 缓存上限 64 KiB、预算 80% = 51 KiB；另一个文件先占满 48 KiB，
    /// 再预取 32 KiB 的文件就超预算了。
    #[test]
    fn playlist_prefetch_skipped_when_over_budget() {
        let dir = temp_dir("over-budget");
        let src = Arc::new(FakeSource::new());
        src.add("/big.mp4", pattern(48 * 1024), Some("v1"));
        src.add("/next.mp4", pattern(32 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024;
        cfg.prefetch_max_file_bytes = 1024 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 先把 big 整份读进缓存（48 KiB）
        cache.read("/big.mp4", "e:v1", 48 * 1024, 0, 48 * 1024).unwrap();
        assert_eq!(cache.block_count(), 48);

        // 预算 = 64 KiB × 0.8 = 51.2 KiB；已占 48 KiB，再加 32 KiB = 80 KiB > 预算
        let before = src.range_call_count();
        cache.prefetch_playlist_file("/next.mp4", 32 * 1024, "rotation");

        assert!(
            !cache.playlist_fired.lock().contains("/next.mp4"),
            "超预算时不应投递"
        );
        assert_eq!(
            src.range_call_count(),
            before,
            "超预算时一个网络请求都不该发"
        );
        cache.clear();
    }

    /// 预算充足时正常投递——反向断言，不能把预取彻底废掉。
    #[test]
    fn playlist_prefetch_allowed_within_budget() {
        let dir = temp_dir("within-budget");
        let src = Arc::new(FakeSource::new());
        src.add("/small.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 缓存空着，4096 字节远小于预算 51 KiB
        cache.prefetch_playlist_file("/small.mp4", 4096, "rotation");
        assert!(
            wait_for(|| cache.block_count() > 0, 3000),
            "预算充足时应正常预取"
        );
        cache.clear();
    }

    /// 本路径已缓存的块不计入「已占用预算」——否则同一文件永远判定超预算。
    #[test]
    fn playlist_budget_excludes_own_cached_blocks() {
        let dir = temp_dir("budget-self");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(16 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 先缓存前 8 KiB（8 块）
        cache.read("/ep.mp4", "e:v1", 16 * 1024, 0, 8 * 1024).unwrap();
        assert_eq!(cache.block_count(), 8);

        // 预算 51.2 KiB；本路径的 8 KiB 不算「已占用」，缺口 8 KiB → 应放行
        cache.prefetch_playlist_file("/ep.mp4", 16 * 1024, "rotation");
        assert!(
            cache.playlist_fired.lock().contains("/ep.mp4"),
            "本路径已缓存的块不应把自己挡在预算外"
        );
        cache.clear();
    }

    /// 上游故障暂停期间不投递预取。
    #[test]
    fn playlist_prefetch_paused_during_upstream_outage() {
        let dir = temp_dir("upstream-pause");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.pause_prefetch_for_upstream(30);
        let before = src.range_call_count();
        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");

        assert!(
            !cache.playlist_fired.lock().contains("/ep.mp4"),
            "上游故障暂停期间不应投递"
        );
        assert_eq!(src.range_call_count(), before, "暂停期间不应发网络请求");
        cache.clear();
    }

    /// 暂停到期后恢复投递——不能「一次故障永久停摆」。
    #[test]
    fn playlist_prefetch_resumes_after_pause_expires() {
        let dir = temp_dir("upstream-resume");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 手动把截止时间拨到过去
        *cache.upstream_pause_until.lock() =
            Some(std::time::Instant::now() - Duration::from_secs(1));

        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        assert!(
            cache.playlist_fired.lock().contains("/ep.mp4"),
            "暂停到期后应恢复预取，否则一次故障就永久停摆"
        );
        cache.clear();
    }

    /// 暂停只延长不缩短：多个读线程同时撞 5xx 时不能互相覆盖。
    #[test]
    fn upstream_pause_only_extends() {
        let dir = temp_dir("pause-extend");
        let src = Arc::new(FakeSource::new());
        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.pause_prefetch_for_upstream(300);
        let long = *cache.upstream_pause_until.lock();

        // 后来的短暂停不应把 300s 缩成 30s
        cache.pause_prefetch_for_upstream(30);
        let after = *cache.upstream_pause_until.lock();

        assert_eq!(long, after, "暂停只应延长，不应被后来的短值覆盖");
        cache.clear();
    }

    /// clear() 必须把冷却表和暂停标记一起清掉。
    ///
    /// 否则用户「清空缓存」之后预取还是被旧的冷却挡着，
    /// 表现成「清了缓存反而什么都不预取了」。
    #[test]
    fn clear_resets_cooldown_and_pause() {
        let dir = temp_dir("clear-resets");
        let src = Arc::new(FakeSource::new());
        src.add("/ep.mp4", pattern(4096), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.prefetch_playlist_file("/ep.mp4", 4096, "rotation");
        cache.pause_prefetch_for_upstream(300);
        assert!(!cache.playlist_last_fire.lock().is_empty());
        assert!(cache.upstream_pause_until.lock().is_some());

        cache.clear();

        assert!(
            cache.playlist_last_fire.lock().is_empty(),
            "clear 后冷却表必须清空"
        );
        assert!(
            cache.upstream_pause_until.lock().is_none(),
            "clear 后上游暂停必须解除"
        );
    }

    /// 颠簸回归：反复轮询同一个装不下的目标，磁盘写入必须收敛。
    ///
    /// 这是本次修复的核心断言——旧实现在这个场景下会无限重下。
    #[test]
    fn repeated_polls_do_not_thrash_when_cache_too_small() {
        let dir = temp_dir("no-thrash");
        let src = Arc::new(FakeSource::new());
        // 目标 32 KiB，但缓存上限只有 16 KiB（预算 12.8 KiB）
        src.add("/big.mp4", pattern(32 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 16 * 1024;
        cfg.prefetch_max_file_bytes = 1024 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 模拟 20 轮轮询
        for _ in 0..20 {
            cache.prefetch_playlist_file("/big.mp4", 32 * 1024, "rotation");
            std::thread::sleep(Duration::from_millis(5));
        }
        // 等最后一轮任务跑完
        std::thread::sleep(Duration::from_millis(300));

        let calls = src.range_call_count();
        assert!(
            calls <= 64,
            "装不下时反复轮询不应持续重下（实际发了 {calls} 个请求，预期 ≤64）"
        );
        cache.clear();
    }

    // -----------------------------------------------------------------
    // 预算口径：垃圾不能占预取预算（v0.2.7）
    // -----------------------------------------------------------------

    /// 造一个只含单块的索引条目。
    fn one_block(path: &str, index: u64, size: u64) -> (BlockId, BlockMeta) {
        (
            BlockId {
                path: path.to_string(),
                version: "v1".to_string(),
                index,
            },
            BlockMeta {
                file: format!("{path}-{index}.blk"),
                size,
                last_access: index + 1,
            },
        )
    }

    /// **核心回归**：保留集之外的垃圾不占预取预算。
    ///
    /// 实测（2026-12-30）旧口径把垃圾算进占用，E196 被连续跳过 33 次、
    /// 停摆 1 小时 4 分钟——垃圾占预算 → 预取跳过 → 垃圾没人催 → 一直不清。
    #[test]
    fn garbage_does_not_consume_prefetch_budget() {
        let mut blocks = HashMap::new();
        for (id, meta) in [
            one_block("/keep.mp4", 0, 100),
            one_block("/garbage.mp4", 0, 900),
        ] {
            blocks.insert(id, meta);
        }
        let keep: HashSet<String> = ["/keep.mp4".to_string()].into_iter().collect();

        // 旧口径：全部块都算，垃圾的 900 会被算进去。
        let all = budget_used_bytes(&blocks, &keep, "/new.mp4", BudgetScope::All);
        assert_eq!(all, 1000, "All 口径应统计全部块");

        // 新口径：只算保留集，垃圾不占预算。
        let keep_only = budget_used_bytes(&blocks, &keep, "/new.mp4", BudgetScope::KeepOnly);
        assert_eq!(
            keep_only, 100,
            "保留集之外的垃圾不该占预取预算，否则会把新预取挤掉"
        );
    }

    /// 本路径自己的块永远不算占用。
    ///
    /// 否则同一个文件会永远判定为超预算：它自己越下越占，越占越不让下。
    #[test]
    fn own_blocks_never_count_against_budget() {
        let mut blocks = HashMap::new();
        for i in 0..4 {
            let (id, meta) = one_block("/self.mp4", i, 100);
            blocks.insert(id, meta);
        }
        let keep: HashSet<String> = ["/self.mp4".to_string()].into_iter().collect();

        assert_eq!(
            budget_used_bytes(&blocks, &keep, "/self.mp4", BudgetScope::KeepOnly),
            0,
            "本路径的块不能算进占用"
        );
    }

    /// 保留集为空时退回保守口径（等于旧行为）。
    ///
    /// 没拿到过点播状态时不知道哪些是垃圾，宁可保守——
    /// 这时乱删缓存比少预取危险得多。
    #[test]
    fn empty_keep_falls_back_to_conservative_scope() {
        let mut blocks = HashMap::new();
        let (id, meta) = one_block("/whatever.mp4", 0, 500);
        blocks.insert(id, meta);

        let empty: HashSet<String> = HashSet::new();
        assert_eq!(
            budget_used_bytes(&blocks, &empty, "/new.mp4", BudgetScope::KeepOnly),
            500,
            "保留集为空时应退回保守口径，把全部块都算进去"
        );
    }

    /// 端到端：垃圾塞满缓存时，新预取**不被**垃圾挡住。
    ///
    /// 这是「缓存顶到 8G 就不工作了」那个问题的直接回归测试。
    /// 旧口径下垃圾算进占用，48 KiB 垃圾 + 4 KiB 新目标会超 51.2 KiB 预算，
    /// 新预取被跳过；新口径只算保留集，垃圾不占预算。
    #[test]
    fn prefetch_proceeds_when_only_garbage_fills_the_cache() {
        let dir = temp_dir("garbage-budget");
        let src = Arc::new(FakeSource::new());
        // 垃圾文件几乎占满预算，新目标只有 4 KiB。
        src.add("/garbage.mp4", pattern(48 * 1024), Some("v1"));
        src.add("/next.mp4", pattern(4 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024; // 预算 = 51.2 KiB
        cfg.prefetch_max_file_bytes = 1024 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        // 先把垃圾整份读进缓存。
        cache.read("/garbage.mp4", "e:v1", 48 * 1024, 0, 48 * 1024)
            .unwrap();
        assert!(cache.used_bytes() > 40 * 1024, "垃圾应已占住缓存");

        // 告诉缓存：只有 /next.mp4 该留，garbage 是垃圾。
        let keep: HashSet<String> = ["/next.mp4".to_string()].into_iter().collect();
        cache.set_keep_hint(&keep);

        cache.prefetch_playlist_file("/next.mp4", 4 * 1024, "queue");

        // 关键断言：垃圾占着 48 KiB，新预取**照样**能投出去。
        assert!(
            wait_for(|| src.requested_offsets("/next.mp4").len() > 0, 3000),
            "垃圾不该挡住新预取——预算只算保留集"
        );
        cache.clear();
    }

    /// 保留集自己就超预算时，预取被拒会**立刻**清掉垃圾。
    ///
    /// 这条覆盖「预取被拒 → 紧急清理」那条路径：不靠 60 秒节流，
    /// 也不等空闲阈值，当场把保留集之外的块删掉腾空间。
    #[test]
    fn rejected_prefetch_emergency_prunes_garbage() {
        let dir = temp_dir("emergency");
        let src = Arc::new(FakeSource::new());
        // 保留集里两集就超预算了，垃圾另有 16 KiB。
        src.add("/keep1.mp4", pattern(32 * 1024), Some("v1"));
        src.add("/keep2.mp4", pattern(32 * 1024), Some("v1"));
        src.add("/garbage.mp4", pattern(16 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024; // 预算 = 51.2 KiB
        cfg.prefetch_max_file_bytes = 1024 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        for p in ["/keep1.mp4", "/keep2.mp4", "/garbage.mp4"] {
            let n = if p == "/garbage.mp4" { 16 * 1024 } else { 32 * 1024 };
            cache.read(p, "e:v1", n as u64, 0, n as u64).unwrap();
        }

        let keep: HashSet<String> = ["/keep1.mp4".to_string(), "/keep2.mp4".to_string()]
            .into_iter()
            .collect();
        cache.set_keep_hint(&keep);

        // 保留集 64 KiB > 预算 51.2 KiB → 必然被拒 → 应触发紧急清理。
        cache.prefetch_playlist_file("/keep1.mp4", 32 * 1024, "queue");

        // 垃圾被清掉了（保留集两个文件不能动）。
        assert!(
            wait_for(|| cache.used_bytes() <= 64 * 1024, 3000),
            "预取被拒时应立刻清掉垃圾（当前占用 {} 字节）",
            cache.used_bytes()
        );
        assert!(
            cache.read("/keep1.mp4", "e:v1", 32 * 1024, 0, 1024).is_ok(),
            "保留集里的文件必须还能读"
        );
        cache.clear();
    }

    /// 保留集里的文件一个字节都不能删——即使紧急清理。
    ///
    /// 紧急清理传的是 `Duration::ZERO`（不等空闲），这是最危险的一条路径，
    /// 必须有测试钉住「保留集绝对不动」。
    #[test]
    fn emergency_prune_never_touches_the_keep_set() {
        let dir = temp_dir("emergency-keep");
        let src = Arc::new(FakeSource::new());
        src.add("/keep.mp4", pattern(8 * 1024), Some("v1"));
        src.add("/gone.mp4", pattern(8 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.read("/keep.mp4", "e:v1", 8 * 1024, 0, 8 * 1024).unwrap();
        cache.read("/gone.mp4", "e:v1", 8 * 1024, 0, 8 * 1024).unwrap();
        assert_eq!(cache.block_count(), 16);

        let keep: HashSet<String> = ["/keep.mp4".to_string()].into_iter().collect();
        // 空闲阈值为 0 —— 最激进的情况。
        let freed = cache.prune_finished(&keep, Duration::ZERO);

        assert!(freed > 0, "保留集之外的文件应被清掉");
        assert_eq!(
            cache.block_count(),
            8,
            "保留集里的 /keep.mp4 必须一个字节都不动"
        );
        // 还在缓存里 → 再读一次必须命中，不该再发网络请求。
        let before = src.range_call_count();
        cache.read("/keep.mp4", "e:v1", 8 * 1024, 0, 8 * 1024).unwrap();
        assert_eq!(
            src.range_call_count(),
            before,
            "保留集里的文件被删了——这是致命 bug，播放会当场卡住"
        );
        cache.clear();
    }

    /// `set_keep_hint` 必须真的更新预算口径。
    ///
    /// 保留集每 5 秒刷新一次；如果这个接口没生效，预算闸会一直拿
    /// 旧保留集判断，刚播完的那一集会被继续算进占用——等于没修。
    #[test]
    fn set_keep_hint_updates_the_budget_scope() {
        let dir = temp_dir("keep-hint");
        let src = Arc::new(FakeSource::new());
        src.add("/old.mp4", pattern(48 * 1024), Some("v1"));
        src.add("/new.mp4", pattern(4 * 1024), Some("v1"));

        let mut cfg = small_cfg();
        cfg.read_ahead_blocks = 0;
        cfg.block_size = 1024;
        cfg.max_bytes = 64 * 1024; // 预算 51.2 KiB
        cfg.prefetch_max_file_bytes = 1024 * 1024;
        let cache = ReadCache::new(&dir, cfg, src.clone()).unwrap();

        cache.read("/old.mp4", "e:v1", 48 * 1024, 0, 48 * 1024).unwrap();

        // 保留集里还留着 old（它还是「该留的」）→ 预取应被预算挡住。
        let stale: HashSet<String> = ["/old.mp4".to_string(), "/new.mp4".to_string()]
            .into_iter()
            .collect();
        cache.set_keep_hint(&stale);
        cache.prefetch_playlist_file("/new.mp4", 4 * 1024, "queue");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            src.requested_offsets("/new.mp4").len(),
            0,
            "old 还在保留集里时，48 KiB 占用应挡住 4 KiB 的新预取"
        );

        // 保留集刷新：old 播完了，不再保留 → 预算释放，预取应放行。
        let fresh: HashSet<String> = ["/new.mp4".to_string()].into_iter().collect();
        cache.set_keep_hint(&fresh);
        // 清掉投递冷却与去重标记，否则第二次投递会被第 2 道闸挡掉，
        // 测的就不是预算口径了。
        cache.playlist_last_fire.lock().remove("/new.mp4");
        cache.playlist_fired.lock().clear();
        cache.prefetch_playlist_file("/new.mp4", 4 * 1024, "queue");
        assert!(
            wait_for(|| src.requested_offsets("/new.mp4").len() > 0, 3000),
            "保留集刷新后 old 变成垃圾，不该再占预算"
        );
        cache.clear();
    }
}
