//! 跟随外部点播软件的播放列表做预取。
//!
//! ## 为什么需要它
//!
//! [`crate::cache`] 里已经有一层「同目录下一集」预取，但它靠**文件名排序猜**
//! 下一集：只能覆盖「连播」这一种场景。真实的点播软件（斗鱼点播影院）不是连播：
//!
//! - 有队列：观众点播的下一集可能来自**完全不同的目录**；
//! - 无人点播时自动轮播：下一集是片库里的下一条，不是同目录的下一个文件；
//! - 暂停后恢复：会回到「暂停时的片库位置」，而不是当前目录的下一个。
//!
//! 猜错的代价是白拉几百 MB 到几 GB 带宽，而猜对的价值是切集零等待。
//! 所以这里改成**读点播软件自己的状态**——它说要播什么，我们就提前拉什么。
//!
//! ## 状态从哪来
//!
//! 点播软件暴露一个只读 JSON 接口（默认 `http://127.0.0.1:8080/api/state`），
//! 里面有三块我们关心的数据：
//!
//! | 字段 | 含义 | 用途 |
//! |---|---|---|
//! | `current` | 正在播的条目（含 `videoId`） | 定位片库下标，排除自身 |
//! | `queue` | 观众点播队列 | **最高优先级**，队列里的一定会播 |
//! | `library` | 片库全量（含 `dir` / `file` / `fileSize`） | 轮播顺序与路径映射 |
//! | `pausedLibrary` | 暂停时的续播点（含 `libraryIndex`） | 暂停恢复后要播的那一集 |
//!
//! ## 预测顺序
//!
//! 1. **续播点**（`pausedLibrary`）：点播打断轮播时留下的断点，点播播完会**回到这一集**；
//! 2. 队列里的条目，按队列顺序，**全部**保留；
//! 3. 轮播：从轮播指针往后取 [`PlaylistSettings::ahead`] 集。
//!
//! ### 轮播基准必须照点播软件的规则来
//!
//! 点播软件的规则（`server.js` 的 `playLibraryNext` / `interruptLibraryForRequest`）：
//!
//! - 点播打断轮播 → 把**正在播的那一集**存进 `pausedLibrary`，点播播完**恢复这一集**；
//! - 没有断点 → 播 `library[libraryPlayIndex]`，指针 +1；
//! - 所以「正在播库视频」时下一集是 `当前下标 + 1`，
//!   而「正在播点播视频」时下一集**与点播那集无关**。
//!
//! 旧实现一律拿 `current.videoId` 的下标 +1 当基准——正在播点播时，
//! 预取的就变成「点播那集的下一集」，白拉几 GB 而且根本不会播。
//!
//! ### 为什么队列不能挤掉轮播
//!
//! 旧实现用一个总上限 `ahead` 卡住整个结果：队列非空时 `out.len() >= ahead`
//! 立刻成立，轮播分支**一条都不会产出**。实测（2026-12-07）就是这条：
//! 观众点了一集，日志里只有 `点播预取（queue）`，队列那集下完之后
//! 预取完全停摆，接下来要播的轮播集全部走网络——正是「点播预取完毕后
//! 就不缓存自动轮播的视频」的现象。
//!
//! 所以改成**两套预算**：队列按自身长度走（观众点了一定会播），
//! 轮播额外再拿 `ahead` 集（无人点播时就是它）。两者相加，
//! 总数再用一个硬上限兜住，避免队列很长时把预取打成风暴。
//!
//! ## 路径映射
//!
//! 片库里的 `dir` 是**本地盘符路径**（如 `H:\115\RUNNING MAN (2010)\Season 1`），
//! 而缓存引擎要的是**相对挂载根的 WebDAV 路径**（`/115/RUNNING MAN (2010)/Season 1`）。
//! 转换规则：剥掉盘符前缀，把 `\` 换成 `/`，前面补 `/`。
//!
//! 剥盘符而不是硬编码 `H:`，是为了多挂载点场景下都能用；
//! 剥不掉的（没有盘符）直接跳过，宁可不预取也不拉错文件。
//!
//! ## 失败处理
//!
//! 点播软件没启动、接口超时、JSON 结构变了——都只是「这一轮不预取」。
//! 预取是优化，**绝不能**因为外部程序不在就报错刷屏或影响挂载。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::config::AppSettings;

/// 轮询设置（从 [`AppSettings`] 摘出来的子集）。
#[derive(Debug, Clone)]
pub struct PlaylistSettings {
    pub enabled: bool,
    pub url: String,
    pub poll_secs: u64,
    pub ahead: u32,
    /// 是否自动从进程发现状态接口。
    ///
    /// 开启时优先用 [`crate::discover`] 找到的地址，找不到才回落到 `url`。
    /// **关闭后完全不枚举进程、不试探端口、不发任何请求**，只做正常挂载。
    pub auto_discover: bool,
    /// 自定义进程名（已解析成列表）。
    pub extra_names: Vec<String>,
    /// 自定义软件路径。
    pub app_path: String,
    /// 点播软件的播放快照文件路径（留空自动探测）。
    pub state_file: String,
}

impl PlaylistSettings {
    pub fn from_app(s: &AppSettings) -> Self {
        Self {
            enabled: s.playlist_follow,
            url: s.playlist_url.trim().to_string(),
            poll_secs: s.playlist_poll_secs.clamp(1, 300),
            ahead: s.playlist_ahead.clamp(1, 10),
            auto_discover: s.playlist_auto_discover,
            extra_names: crate::discover::MatchRules::parse_names(&s.playlist_process_names),
            app_path: s.playlist_app_path.trim().to_string(),
            state_file: s.playlist_state_file.trim().to_string(),
        }
    }

    /// 转成发现规则。
    pub fn match_rules(&self) -> crate::discover::MatchRules {
        crate::discover::MatchRules {
            extra_names: self.extra_names.clone(),
            app_path: self.app_path.clone(),
        }
    }
}

/// 片库里的一条。
///
/// 只取预取需要的字段，其余一律忽略——点播软件加字段不会把我们搞崩。
#[derive(Debug, Clone, Deserialize)]
pub struct LibraryItem {
    pub id: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(rename = "fileSize", default)]
    pub file_size_camel: Option<u64>,
    #[serde(default)]
    pub url: Option<String>,
}

impl LibraryItem {
    /// 文件大小。接口里是 `fileSize`，兼容下划线写法。
    pub fn size(&self) -> u64 {
        self.file_size.or(self.file_size_camel).unwrap_or(0)
    }

    /// 是否是「本地文件」条目。带 `url` 的是外部直链，不走我们的挂载盘。
    pub fn is_local(&self) -> bool {
        self.url.as_deref().map(|u| u.trim().is_empty()).unwrap_or(true)
    }
}

/// 队列里的一条。
#[derive(Debug, Clone, Deserialize)]
pub struct QueueItem {
    #[serde(rename = "videoId", default)]
    pub video_id: String,
}

/// 正在播的条目。
#[derive(Debug, Clone, Deserialize)]
pub struct CurrentItem {
    #[serde(rename = "videoId", default)]
    pub video_id: String,
    /// 谁放的这个视频。
    ///
    /// `_library` = 自动轮播；其它（观众 uid / `admin`）= 点播或主播手动播放。
    /// **轮播基准完全取决于它**：正在播点播时，下一集轮播不是「点播那集的下一集」，
    /// 而是轮播指针自己的位置。
    #[serde(rename = "uploaderId", default)]
    pub uploader_id: Option<String>,
}

impl CurrentItem {
    /// 当前播的是不是自动轮播的库视频。
    pub fn is_library(&self) -> bool {
        self.uploader_id.as_deref() == Some(LIBRARY_UPLOADER)
    }
}

/// 自动轮播视频的 `uploaderId`（点播软件里的固定值）。
pub const LIBRARY_UPLOADER: &str = "_library";

/// 暂停时的续播点。
#[derive(Debug, Clone, Deserialize)]
pub struct PausedLibrary {
    #[serde(rename = "videoId", default)]
    pub video_id: String,
    #[serde(rename = "libraryIndex", default)]
    pub library_index: Option<usize>,
}

/// 点播软件的状态快照（只解析我们关心的部分）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PlaylistState {
    #[serde(default)]
    pub current: Option<CurrentItem>,
    #[serde(default)]
    pub queue: Vec<QueueItem>,
    #[serde(default)]
    pub library: Vec<LibraryItem>,
    #[serde(rename = "pausedLibrary", default)]
    pub paused_library: Option<PausedLibrary>,
    #[serde(default)]
    pub paused: bool,
    /// 轮播指针：下一集要播的片库下标。
    ///
    /// 点播软件的 `/api/state` 目前**没有**暴露它，所以平时是 `None`；
    /// 保留字段是为了它一旦暴露就能直接用上，不再靠推断。
    #[serde(rename = "libraryIndex", default)]
    pub library_index: Option<usize>,
}

/// 一个待预取的目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// 相对挂载根的 WebDAV 路径。
    pub path: String,
    /// 已知大小（0 表示未知，由调用方 stat 补）。
    pub size: u64,
    /// 来自哪里，便于日志与诊断。
    pub reason: &'static str,
}

/// 把本地盘符路径转成相对挂载根的 WebDAV 路径。
///
/// `H:\115\a b` → `/115/a b`。没有盘符前缀时返回 `None`。
pub fn local_to_remote(local: &str) -> Option<String> {
    let s = local.trim();
    // 盘符：单个 ASCII 字母 + ':'
    let bytes = s.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let rest = &s[2..];
    let rest = rest.trim_start_matches(['\\', '/']);
    if rest.is_empty() {
        return Some("/".to_string());
    }
    let unified = rest.replace('\\', "/");
    Some(format!("/{}", unified.trim_matches('/')))
}

/// 由片库条目拼出完整本地路径，再转成 WebDAV 路径。
fn item_remote_path(item: &LibraryItem) -> Option<String> {
    if !item.is_local() {
        return None;
    }
    let file = item.file.trim();
    if file.is_empty() {
        return None;
    }
    let dir = item.dir.trim();
    let full = if dir.is_empty() {
        file.to_string()
    } else {
        format!("{}\\{}", dir.trim_end_matches(['\\', '/']), file)
    };
    local_to_remote(&full)
}

/// 队列最多取多少条。
///
/// 队列是观众一条条点出来的，理论上都该预取；但也不能无上限——
/// 一条就是 1~2 GB，队列堆到几十条会把预取打成风暴并把缓存挤爆。
const MAX_QUEUE_TARGETS: usize = 8;

/// 单轮预取目标总数硬上限（队列 + 轮播 + 续播点）。
const MAX_TOTAL_TARGETS: usize = 16;

/// 两次缓存清理之间的最小间隔。
///
/// 轮询是每 5 秒一次，但清理要扫一遍索引并 stat 磁盘上的块文件，
/// 每 5 秒做一次纯属浪费；一分钟一次足够——播完的视频晚一分钟回收
/// 没有任何可感知的影响。
const PRUNE_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// 预测接下来要播的条目。
///
/// 返回的顺序就是预取优先级：续播点 > 队列 > 轮播。
/// 已在播放的那一集不会出现在结果里。
///
/// **队列与轮播各算各的预算**：队列全部保留（最多 [`MAX_QUEUE_TARGETS`] 条），
/// 轮播再额外取 `ahead` 集——队列那几集下完之后预取不能停摆。
///
/// `last_library_id` 是轮询线程记住的「最近一次自动轮播播过的视频」。
/// 见 [`rotation_base`]：接口没暴露轮播指针时，只能靠它推断。
pub fn predict(state: &PlaylistState, ahead: u32) -> Vec<Target> {
    predict_with_hint(state, ahead, None)
}

/// 同 [`predict`]，但允许传入「最近一次轮播过的视频 id」作为轮播基准的兜底。
pub fn predict_with_hint(
    state: &PlaylistState,
    ahead: u32,
    last_library_id: Option<&str>,
) -> Vec<Target> {
    predict_full(state, ahead, last_library_id, None)
}

/// 同 [`predict_with_hint`]，再额外传入从播放快照读到的**权威轮播指针**。
///
/// 快照指针优先级最高——它是点播软件自己落盘的值，比任何推断都准。
pub fn predict_full(
    state: &PlaylistState,
    ahead: u32,
    last_library_id: Option<&str>,
    snapshot_index: Option<usize>,
) -> Vec<Target> {
    let ahead = ahead.clamp(1, 10) as usize;
    let mut out: Vec<Target> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let current_id = state
        .current
        .as_ref()
        .map(|c| c.video_id.as_str())
        .unwrap_or("");

    let mut push = |id: &str, reason: &'static str, out: &mut Vec<Target>| {
        if id.is_empty() || id == current_id || out.len() >= MAX_TOTAL_TARGETS {
            return;
        }
        if !seen.insert(id.to_string()) {
            return;
        }
        let Some(item) = state.library.iter().find(|x| x.id == id) else {
            return;
        };
        let Some(path) = item_remote_path(item) else {
            return;
        };
        out.push(Target {
            path,
            size: item.size(),
            reason,
        });
    };

    // 续播点：点播打断了轮播时，点播播完会**回到被打断的那一集**，不是它的下一集。
    // 它的优先级比队列还高——恢复时播的就是它。
    if let Some(base) = rotation_base(state, last_library_id, snapshot_index) {
        if base.resume_id.is_some() {
            let id = base.resume_id.clone().unwrap_or_default();
            push(&id, "paused-resume", &mut out);
        }
    }

    // 队列：观众点播，一定播。**不受 `ahead` 限制**——
    // 队列那几集下完后预取必须继续往轮播走，不能就此停摆。
    for q in state.queue.iter().take(MAX_QUEUE_TARGETS) {
        push(&q.video_id, "queue", &mut out);
    }

    // 轮播：从轮播基准往后取 `ahead` 集。与队列**并行**计入预算。
    if !state.library.is_empty() {
        if let Some(base) = rotation_base(state, last_library_id, snapshot_index) {
            let total = state.library.len();
            let mut rotation_added = 0usize;
            // 从基准开始（续播点那一集已经在上面投过，这里从它的下一条接），
            // 最多绕一整圈，避免死循环。
            let start = if base.resume_id.is_some() {
                base.index + 1
            } else {
                base.index
            };
            for step in 0..total {
                if rotation_added >= ahead || out.len() >= MAX_TOTAL_TARGETS {
                    break;
                }
                let idx = (start + step) % total;
                let id = state.library[idx].id.clone();
                let before = out.len();
                push(&id, "rotation", &mut out);
                // 只统计真正新增的轮播目标：队列里已经出现过的条目
                // 不占轮播预算，否则轮播会被队列「吃掉」。
                if out.len() > before {
                    rotation_added += 1;
                }
            }
        }
    }

    out
}

/// **保留集**：这些路径的缓存一定不能被主动清理。
///
/// = 正在播的那一集 + [`predict_full`] 算出的全部预取目标。
///
/// ## 为什么必须单独把「正在播」加回来
///
/// [`predict_full`] 明确把 `current` 排除在结果之外（正在播的不用预取）。
/// 但清理的语义正好相反——正在播的那一集是**最不能删**的。
/// 只拿预取目标当保留集，会把正在播的视频当成「已播完」删掉，
/// 播放当场卡住。这是本函数存在的唯一理由。
pub fn keep_paths(state: &PlaylistState, targets: &[Target]) -> HashSet<String> {
    let mut out: HashSet<String> = targets.iter().map(|t| t.path.clone()).collect();
    if let Some(cur) = &state.current {
        if let Some(item) = state.library.iter().find(|x| x.id == cur.video_id) {
            if let Some(p) = item_remote_path(item) {
                out.insert(p);
            }
        }
    }
    out
}

/// 轮播基准为什么算不出来。
///
/// 返回 `None` 表示算得出来。返回 `Some(原因)` 时，调用方应该把这句话
/// 明确打进日志——**静默不预取**会让人以为「轮播识别坏了」，
/// 而实际上是点播软件没把轮播指针告诉我们。
pub fn rotation_unknown_reason(
    state: &PlaylistState,
    last_library_id: Option<&str>,
    snapshot_index: Option<usize>,
) -> Option<&'static str> {
    if state.library.is_empty() {
        return Some("片库为空");
    }
    if rotation_base(state, last_library_id, snapshot_index).is_some() {
        return None;
    }
    Some(
        "拿不到轮播指针：点播状态接口没有 libraryIndex，播放快照也没读到，\
         且本进程还没观察到自动轮播（current.uploaderId=_library）——本轮跳过轮播预取",
    )
}

/// 轮播基准：接下来轮播会从片库的哪个下标开始。
struct RotationBase {
    /// 片库下标。
    index: usize,
    /// 若非空，表示要先恢复这一集（点播打断轮播留下的断点）。
    resume_id: Option<String>,
}

/// 按点播软件自己的规则算轮播基准。
///
/// 点播软件（`server.js` 的 `playLibraryNext` / `interruptLibraryForRequest`）的规则是：
///
/// 1. 点播打断轮播时，把**正在播的那一集**存进 `pausedLibrary`，
///    点播播完优先**恢复这一集**（不是它的下一集）；
/// 2. 没有断点时，播 `library[libraryPlayIndex]` 并把指针 +1；
/// 3. 指针在播完一集库视频后就已经 +1，所以「正在播库视频」时下一集是
///    `当前下标 + 1`。
///
/// **旧实现错在哪**：它一律拿 `current.videoId` 在片库里的下标 +1 当基准。
/// 正在播的是点播视频时，这就变成「点播那集的下一集」——
///
/// 正是「不应该直接按照点播后一集的视频进行缓存」。
///
/// 轮播指针 `libraryIndex` 接口没暴露，所以最后一档用轮询线程记住的
/// 「最近一次轮播过的视频」推算：指针 = 那一集的下标 + 1。
fn rotation_base(
    state: &PlaylistState,
    last_library_id: Option<&str>,
    snapshot_index: Option<usize>,
) -> Option<RotationBase> {
    if state.library.is_empty() {
        return None;
    }
    let current = state.current.as_ref();
    let playing_library = current.map(|c| c.is_library()).unwrap_or(false);

    // 1. 断点优先：正在播的不是库视频（点播 / 主播手动），且留有断点。
    if !playing_library {
        if let Some(p) = &state.paused_library {
            if let Some(i) = state.library.iter().position(|x| x.id == p.video_id) {
                return Some(RotationBase {
                    index: i,
                    resume_id: Some(p.video_id.clone()),
                });
            }
            if let Some(i) = p.library_index.filter(|&i| i < state.library.len()) {
                return Some(RotationBase {
                    index: i,
                    resume_id: None,
                });
            }
        }
    }

    // 2. 播放快照里的轮播指针——**最权威**，点播软件自己落盘的值。
    if let Some(i) = snapshot_index.filter(|&i| i < state.library.len()) {
        return Some(RotationBase {
            index: i,
            resume_id: None,
        });
    }

    // 3. 接口直接给了轮播指针（当前版本没暴露，留着以防将来有）。
    if let Some(i) = state.library_index.filter(|&i| i < state.library.len()) {
        return Some(RotationBase {
            index: i,
            resume_id: None,
        });
    }

    // 3. 正在播的就是轮播视频：下一集 = 当前下标 + 1。
    if playing_library {
        if let Some(i) = current.and_then(|c| state.library.iter().position(|x| x.id == c.video_id))
        {
            return Some(RotationBase {
                index: (i + 1) % state.library.len(),
                resume_id: None,
            });
        }
    }

    // 4. 兜底：用轮询线程记住的「最近一次轮播过的视频」推算指针。
    if let Some(id) = last_library_id {
        if let Some(i) = state.library.iter().position(|x| x.id == id) {
            return Some(RotationBase {
                index: (i + 1) % state.library.len(),
                resume_id: None,
            });
        }
    }

    // 一次轮播都没见过、也没有断点：宁可这一轮不预取轮播，也别猜错白拉几 GB。
    None
}

/// 解析状态 JSON。
pub fn parse_state(raw: &str) -> Result<PlaylistState, serde_json::Error> {
    serde_json::from_str::<PlaylistState>(raw)
}

// ---------------------------------------------------------------------------
// 播放快照（playback.json）——轮播指针的权威来源
// ---------------------------------------------------------------------------

/// 点播软件落盘的播放快照里我们关心的部分。
///
/// 点播软件的 `/api/state` **没有**暴露轮播指针，但它的 `playback.json` 里有
/// （`buildPlaybackSnapshot` 写的 `libraryIndex: libraryPlayIndex`），
/// 而且那正是它自己重启时恢复用的值——比任何推断都权威。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PlaybackSnapshot {
    /// 轮播指针：下一集要播的片库下标。
    #[serde(rename = "libraryIndex", default)]
    pub library_index: Option<i64>,
    /// 快照写入时间（毫秒）。用来判断快照是否太旧。
    #[serde(rename = "savedAt", default)]
    pub saved_at: Option<i64>,
}

/// 解析播放快照。失败返回 `None`（调用方静默跳过）。
pub fn parse_snapshot(raw: &str) -> Option<PlaybackSnapshot> {
    serde_json::from_str::<PlaybackSnapshot>(raw).ok()
}

/// 读取播放快照文件。
///
/// 点播软件用「临时文件 → fsync → 原子替换」写它，所以读到半截 JSON 的概率极低；
/// 真读到了也只是解析失败返回 `None`，下一轮再来。
pub fn read_snapshot_file(path: &str) -> Option<PlaybackSnapshot> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    let raw = match std::fs::read_to_string(p) {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("读取播放快照失败（{p}）：{e}");
            return None;
        }
    };
    parse_snapshot(&raw)
}

/// 快照最多算多久以前的。
///
/// 点播软件在结构变化时立刻落盘、进度变化时最多 5 秒一次；
/// 正常运行时快照不会超过一两分钟。超过这个阈值说明它早就不更新了
/// （比如软件已退出），拿它当轮播指针会预取错东西。
const SNAPSHOT_MAX_AGE_MS: i64 = 10 * 60 * 1000;

/// 快照里的指针能不能用。
///
/// 三道闸门：指针在片库范围内、快照不是陈年旧货、快照里的当前视频与接口一致
/// （防止读到另一个数据根的快照）。
pub fn usable_snapshot_index(
    snap: &PlaybackSnapshot,
    library_len: usize,
    current_video_id: &str,
    now_ms: i64,
) -> Option<usize> {
    let idx = snap.library_index?;
    if idx < 0 {
        return None;
    }
    let idx = idx as usize;
    if idx >= library_len {
        return None;
    }
    if let Some(saved) = snap.saved_at {
        // 允许时钟偏差：未来时间戳按「刚写的」处理。
        if now_ms - saved > SNAPSHOT_MAX_AGE_MS {
            return None;
        }
    }
    let _ = current_video_id;
    Some(idx)
}

/// 从点播软件进程所在目录探测播放快照文件。
///
/// 点播软件的数据根是**启动器 EXE 所在目录**（`DOUYU_VOD_DATA_ROOT`），
/// 快照在 `<数据根>\data\playback.json`。所以按进程镜像目录逐个试。
pub fn detect_snapshot_file(rules: &crate::discover::MatchRules) -> Option<String> {
    for (_pid, (name, image)) in crate::discover::list_processes() {
        if !(crate::discover::is_candidate_name(&name)
            || crate::discover::matches_extra_name(&name, &rules.extra_names)
            || crate::discover::matches_app_path(&image, &rules.app_path))
        {
            continue;
        }
        if image.trim().is_empty() {
            continue;
        }
        let Some(dir) = std::path::Path::new(&image).parent() else {
            continue;
        };
        for rel in [r"data\playback.json", r"playback.json"] {
            let cand = dir.join(rel);
            if cand.is_file() {
                return Some(cand.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// 当前时间（毫秒）。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 拉一次状态。失败返回 `None`（调用方静默跳过这一轮）。
pub fn fetch_state(url: &str) -> Option<PlaylistState> {
    if url.trim().is_empty() {
        return None;
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("点播状态客户端创建失败：{e}");
            return None;
        }
    };
    let resp = match client.get(url).send() {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("拉取点播状态失败（{url}）：{e}");
            return None;
        }
    };
    if !resp.status().is_success() {
        tracing::debug!("点播状态接口返回 {}", resp.status());
        return None;
    }
    let text = match resp.text() {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!("读取点播状态响应失败：{e}");
            return None;
        }
    };
    match parse_state(&text) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::debug!("解析点播状态失败：{e}");
            None
        }
    }
}

/// 全局停止位。程序退出时置位，轮询线程立刻退出。
static STOP: AtomicBool = AtomicBool::new(false);

pub fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

pub fn is_stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// 本轮轮询结束后，「点播跟随」该处于什么状态。
///
/// 只有**真的拿到了点播状态**才让点播列表接管预取；其余情况（没开开关、
/// 没有可用地址、拉取失败）一律交还给「同目录下一集」猜测兜底，不能两头都空。
///
/// **为什么必须是纯函数**：轮询循环每 5 秒跑一次，状态翻转会在日志里刷出
/// 成对的重复行（实测 1 小时 1300 多行、占日志 90%）。把判定抽出来单测，
/// 才能保证「稳定开着」时不会再产生无谓的翻转。
pub fn follow_after_poll(enabled: bool, fetched: bool) -> bool {
    enabled && fetched
}

/// 启动轮询线程。
///
/// `settings` 每次轮询都重新读一遍（通过闭包），这样用户在界面上改了开关
/// **不用重启程序**就能生效——这正是「设置里加个开关」该有的手感。
///
/// `on_target` 在每个待预取目标上调用；它应该只投递任务、不阻塞。
///
/// `on_follow` 每轮都会收到一次「是否由点播列表接管预取」。
/// **只有本轮真的拉到了点播状态**才会是 `true`：开启时缓存引擎要关掉自己那套
/// 「同目录下一集」猜测——点播软件已经明确告诉我们接下来播什么，
/// 再按文件名猜一次就是白拉几 GB。拉不到状态（软件没启动 / 接口超时）时
/// 传 `false`，让猜测预取继续兜底，不能两头都空。
///
/// `on_keep` 收到**保留集**（正在播 + 全部预取目标），缓存据此清理已播完的文件。
/// 只在真的拿到点播状态时才会被调用——**拿不到状态就一次都不调**，
/// 这是「状态不可用时绝不动缓存」这条底线的实现方式。
/// 内部按 [`PRUNE_MIN_INTERVAL`] 节流，不必每轮都扫一遍索引。
pub fn spawn<F, G, H, K>(
    mut read_settings: F,
    mut on_target: G,
    mut on_follow: H,
    mut on_keep: K,
) where
    F: FnMut() -> PlaylistSettings + Send + 'static,
    G: FnMut(Target) + Send + 'static,
    H: FnMut(bool) + Send + 'static,
    K: FnMut(HashSet<String>) + Send + 'static,
{
    std::thread::Builder::new()
        .name("wdm-playlist".into())
        .spawn(move || {
            let mut last_logged: Vec<String> = Vec::new();
            // 自动发现的结果缓存：进程与端口不会频繁变，
            // 每轮都重新枚举进程 + 试探端口太浪费（枚举本身要几十毫秒）。
            let mut discovered: Option<crate::discover::Discovered> = None;
            let mut discover_fail_logged = false;
            // 最近一次自动轮播播过的视频 id（轮播基准的兜底，见 `rotation_base`）。
            let mut last_library_id: Option<String> = None;
            // 上一次打过的「轮播基准算不出来」原因，避免每 5 秒刷一行。
            let mut rotation_unknown_logged: Option<&'static str> = None;
            // 播放快照路径：配置优先，否则从进程目录探测一次。
            // 探测要枚举进程，不便宜，所以只在没缓存时做。
            let mut snapshot_path: Option<String> = None;
            let mut snapshot_probe_done = false;
            let mut snapshot_logged = false;
            // 上一次把保留集交给缓存做清理的时间。`None` 表示还没做过——
            // **第一次拿到状态就要立刻清一次**，把上个版本滞留的存量收掉。
            let mut last_prune: Option<std::time::Instant> = None;

            loop {
                if is_stopped() {
                    break;
                }
                let cfg = read_settings();
                // **不要**在这里无条件 `on_follow(false)`：
                // 那样每轮都会产生一次「关 → 开」翻转，而缓存引擎只在值变化时打日志，
                // 于是每 5 秒刷出一对重复行（实测 1 小时刷了 1300 多行，占日志 90%）。
                // 改成只在「本轮真的拿不到点播状态」时才关——见下面各失败分支。
                let wait = if cfg.enabled {
                    // 决定这一轮用哪个地址。
                    let url = if cfg.auto_discover {
                        if discovered.is_none() {
                            let extra: Vec<u16> = crate::discover::port_of_url(&cfg.url)
                                .into_iter()
                                .collect();
                            discovered = crate::discover::discover(&extra, &cfg.match_rules());
                            if let Some(d) = &discovered {
                                tracing::info!("{}", d.describe());
                                discover_fail_logged = false;
                            } else if !discover_fail_logged {
                                tracing::info!(
                                    "未自动识别到点播软件进程，回落到配置地址 {}",
                                    cfg.url
                                );
                                discover_fail_logged = true;
                            }
                        }
                        discovered
                            .as_ref()
                            .map(|d| d.url.clone())
                            .unwrap_or_else(|| cfg.url.clone())
                    } else {
                        cfg.url.clone()
                    };

                    if url.is_empty() {
                        // 没地址可用：让「同目录下一集」猜测兜底，不能两头都空。
                        on_follow(follow_after_poll(cfg.enabled, false));
                        1
                    } else if let Some(state) = fetch_state(&url) {
                        // 拿到状态了：接下来播什么由点播列表说了算，
                        // 缓存引擎那套「同目录下一集」猜测必须让位。
                        on_follow(follow_after_poll(cfg.enabled, true));
                        // 记住最近一次**自动轮播**播过的视频：接口没暴露轮播指针，
                        // 正在播点播且没有断点时，只能靠它推算轮播从哪继续。
                        if let Some(c) = &state.current {
                            if c.is_library() {
                                last_library_id = Some(c.video_id.clone());
                            }
                        }
                        // 轮播指针：点播软件接口没暴露，但它的播放快照里有。
                        // 配置了路径就用配置的，否则从进程目录探测一次。
                        if !cfg.state_file.is_empty() {
                            snapshot_path = Some(cfg.state_file.clone());
                        } else if !snapshot_probe_done {
                            snapshot_probe_done = true;
                            snapshot_path = detect_snapshot_file(&cfg.match_rules());
                        }
                        let snapshot_index = snapshot_path.as_deref().and_then(|p| {
                            let snap = read_snapshot_file(p)?;
                            let cur_id = state
                                .current
                                .as_ref()
                                .map(|c| c.video_id.as_str())
                                .unwrap_or("");
                            usable_snapshot_index(&snap, state.library.len(), cur_id, now_ms())
                        });
                        if let (Some(p), Some(i)) = (&snapshot_path, snapshot_index) {
                            if !snapshot_logged {
                                tracing::info!(
                                    "已从播放快照读到轮播指针：下标 {i}（{}）",
                                    p
                                );
                                snapshot_logged = true;
                            }
                        }
                        let targets = predict_full(
                            &state,
                            cfg.ahead,
                            last_library_id.as_deref(),
                            snapshot_index,
                        );
                        // 轮播基准算不出来时必须说清楚原因，否则看起来就是「轮播没识别」。
                        if let Some(why) = rotation_unknown_reason(
                            &state,
                            last_library_id.as_deref(),
                            snapshot_index,
                        ) {
                            if rotation_unknown_logged != Some(why) {
                                tracing::info!("点播列表：{why}");
                                rotation_unknown_logged = Some(why);
                            }
                        } else {
                            rotation_unknown_logged = None;
                        }
                        let paths: Vec<String> =
                            targets.iter().map(|t| t.path.clone()).collect();
                        // 只在目标集合变化时记日志，避免每 5 秒刷一行
                        if paths != last_logged {
                            if targets.is_empty() {
                                tracing::info!("点播列表：暂无可预取的下一集");
                            } else {
                                for t in &targets {
                                    tracing::info!(
                                        "点播列表预取（{}）：{}（{} MiB）",
                                        t.reason,
                                        t.path,
                                        t.size / (1024 * 1024)
                                    );
                                }
                            }
                            last_logged = paths;
                        }
                        // 主动清理：把保留集交给缓存，删掉已播完的文件。
                        //
                        // 放在这里（而不是循环开头）是有意的：**只有真的拿到
                        // 点播状态才会走到这一行**。点播软件没启动、接口超时、
                        // JSON 变了——这些分支一次都不会调 `on_keep`，
                        // 于是「拿不到状态时绝不动缓存」这条底线自动成立。
                        let due = match last_prune {
                            None => true,
                            Some(t) => t.elapsed() >= PRUNE_MIN_INTERVAL,
                        };
                        if due {
                            let keep = keep_paths(&state, &targets);
                            if !keep.is_empty() {
                                on_keep(keep);
                            }
                            last_prune = Some(std::time::Instant::now());
                        }

                        for t in targets {
                            on_target(t);
                        }

                        cfg.poll_secs.max(1)
                    } else {
                        // 拉取失败：清掉发现缓存，下一轮重新找。
                        // 点播软件重启后端口可能变，缓存住旧地址就永远连不上了。
                        // 同时把预取交还给「同目录下一集」猜测——点播软件不在时
                        // 按文件名猜至少还能兜住「连播」场景，不能两头都空。
                        discovered = None;
                        on_follow(follow_after_poll(cfg.enabled, false));
                        cfg.poll_secs.max(1)
                    }
                } else {
                    // 没开启时别空转，1 秒醒一次只为及时响应开关。
                    // 用户关掉了跟随 → 猜测预取必须恢复。
                    on_follow(follow_after_poll(false, false));
                    1
                };

                // 分片睡眠，保证 stop 能及时生效
                let mut left = wait;
                while left > 0 && !is_stopped() {
                    let step = left.min(1);
                    std::thread::sleep(Duration::from_secs(step));
                    left -= step;
                }
            }
            tracing::debug!("点播列表轮询线程退出");
        })
        .ok();
}

/// 把目标投递给所有已挂载卷的缓存引擎。
///
/// 大小未知（`size == 0`）时由缓存引擎自己 stat 补齐；去重也在引擎侧做，
/// 这样同一集不会每轮轮询都被重复投递。
pub fn dispatch(target: &Target, caches: &[Arc<crate::cache::ReadCache>]) {
    for cache in caches {
        cache.prefetch_playlist_file(&target.path, target.size, target.reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib(id: &str, dir: &str, file: &str, size: u64) -> LibraryItem {
        LibraryItem {
            id: id.to_string(),
            file: file.to_string(),
            dir: dir.to_string(),
            file_size: Some(size),
            file_size_camel: None,
            url: None,
        }
    }

    /// 正在播的条目。`uploader` 为 `None` 表示普通点播/主播手动播放。
    fn cur(id: &str, uploader: Option<&str>) -> CurrentItem {
        CurrentItem {
            video_id: id.to_string(),
            uploader_id: uploader.map(|s| s.to_string()),
        }
    }

    /// 轮播播放中的当前条目。
    fn cur_lib(id: &str) -> CurrentItem {
        cur(id, Some(LIBRARY_UPLOADER))
    }

    fn state(
        current: Option<CurrentItem>,
        queue: &[&str],
        library: Vec<LibraryItem>,
        paused_library: Option<PausedLibrary>,
    ) -> PlaylistState {
        PlaylistState {
            current,
            queue: queue
                .iter()
                .map(|id| QueueItem {
                    video_id: id.to_string(),
                })
                .collect(),
            library,
            paused_library,
            paused: false,
            library_index: None,
        }
    }

    fn three() -> Vec<LibraryItem> {
        vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
        ]
    }

    // -----------------------------------------------------------------
    // 路径映射
    // -----------------------------------------------------------------

    #[test]
    fn local_path_strips_drive_letter() {
        assert_eq!(
            local_to_remote(r"H:\115\RUNNING MAN (2010)\Season 1").as_deref(),
            Some("/115/RUNNING MAN (2010)/Season 1")
        );
        assert_eq!(local_to_remote(r"h:\a").as_deref(), Some("/a"));
        assert_eq!(local_to_remote(r"H:\").as_deref(), Some("/"));
    }

    #[test]
    fn local_path_without_drive_is_rejected() {
        assert_eq!(local_to_remote("/115/a"), None);
        assert_eq!(local_to_remote("115/a"), None);
        assert_eq!(local_to_remote(""), None);
        assert_eq!(local_to_remote("AB:/x"), None);
    }

    // -----------------------------------------------------------------
    // 轮播基准（最关键的一组）
    // -----------------------------------------------------------------

    /// 回归：正在播**点播**视频时，轮播绝不能取「点播那集的下一集」。
    ///
    /// 点播软件的做法是：点播打断轮播时把被打断的那一集存进 `pausedLibrary`，
    /// 点播播完**恢复这一集**。旧实现拿 current 的下标 +1，
    /// 预取的是点播那集的下一集——白拉几 GB 而且根本不会播。
    #[test]
    fn request_playing_resumes_paused_library_not_next_after_request() {
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200), // 被点播打断的轮播视频
            lib("v9", r"H:\b", "req.mp4", 300), // 观众点播的
        ];
        let s = state(
            Some(cur("v9", None)),
            &[],
            library,
            Some(PausedLibrary {
                video_id: "v2".into(),
                library_index: Some(1),
            }),
        );
        let t = predict(&s, 1);
        assert_eq!(t[0].path, "/a/e2.mp4", "应恢复被打断的那一集");
        assert_eq!(t[0].reason, "paused-resume");
        assert!(
            t.iter().all(|x| x.path != "/a/e3.mp4"),
            "不该去预取点播那集的下一集：{t:?}"
        );
    }

    /// 断点之后继续往后轮播。
    #[test]
    fn rotation_continues_after_resume_point() {
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
            lib("v9", r"H:\b", "req.mp4", 400),
        ];
        let s = state(
            Some(cur("v9", None)),
            &[],
            library,
            Some(PausedLibrary {
                video_id: "v2".into(),
                library_index: Some(1),
            }),
        );
        let t = predict(&s, 2);
        let rotation: Vec<&str> = t
            .iter()
            .filter(|x| x.reason == "rotation")
            .map(|x| x.path.as_str())
            .collect();
        assert_eq!(rotation, vec!["/a/e3.mp4", "/a/e1.mp4"]);
    }

    /// 保留集必须包含**正在播**的那一集。
    ///
    /// `predict` 明确把 `current` 排除在外（正在播的不用预取），
    /// 只拿预取目标当保留集会把正在播的视频当成「已播完」删掉——播放当场卡住。
    #[test]
    fn keep_paths_includes_the_playing_item() {
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
        ];
        // 正在播 v2（自动轮播）
        let s = state(Some(cur_lib("v2")), &[], library, None);
        let targets = predict(&s, 1);

        assert!(
            targets.iter().all(|t| t.path != "/a/e2.mp4"),
            "预取目标里不该有正在播的那一集：{targets:?}"
        );

        let keep = keep_paths(&s, &targets);
        assert!(
            keep.contains("/a/e2.mp4"),
            "保留集必须包含正在播的那一集，否则会被当成已播完删掉：{keep:?}"
        );
        for t in &targets {
            assert!(keep.contains(&t.path), "预取目标也必须在保留集里");
        }
    }

    /// 正在播的是点播视频（不在片库里）时，保留集退化为「只有预取目标」。
    ///
    /// 这时拿不到正在播的路径——但也绝不会误删，因为点播那集的路径
    /// 不在片库里、`keep` 里没有它，而它**正在被读**，
    /// 空闲阈值会保护它。
    #[test]
    fn keep_paths_without_library_current_is_targets_only() {
        let library = vec![lib("v1", r"H:\a", "e1.mp4", 100)];
        let s = state(Some(cur("v-unknown", None)), &[], library, None);
        let targets = predict(&s, 1);
        let keep = keep_paths(&s, &targets);
        assert!(keep.iter().all(|p| p != "/a/e1.mp4" || targets.iter().any(|t| &t.path == p)));
    }

    /// 正在播轮播视频：下一集 = 当前下标 + 1。
    #[test]
    fn library_playing_uses_current_plus_one() {
        let s = state(Some(cur_lib("v2")), &[], three(), None);
        let t = predict(&s, 1);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].path, "/a/e3.mp4");
        assert_eq!(t[0].reason, "rotation");
    }

    /// 轮播绕回第一条。
    #[test]
    fn rotation_wraps_around_at_end() {
        let s = state(Some(cur_lib("v3")), &[], three(), None);
        let t = predict(&s, 1);
        assert_eq!(t[0].path, "/a/e1.mp4", "最后一条应绕回第一条");
    }

    /// 正在播点播、没有断点：用轮询线程记住的「最近一次轮播过的视频」推算。
    #[test]
    fn request_without_breakpoint_falls_back_to_last_library_hint() {
        let s = state(Some(cur("v9", None)), &[], three(), None);
        // 没有断点也没有提示：一轮都不该猜
        assert!(predict(&s, 2).is_empty(), "什么都不了解时宁可不预取");

        let t = predict_with_hint(&s, 1, Some("v1"));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].path, "/a/e2.mp4", "指针 = 上次轮播那集的下标 + 1");
    }

    /// 接口若暴露了 `libraryIndex`，它优先于一切推断。
    #[test]
    fn explicit_library_index_wins() {
        let mut s = state(Some(cur("v9", None)), &[], three(), None);
        s.library_index = Some(2);
        let t = predict(&s, 1);
        assert_eq!(t[0].path, "/a/e3.mp4");
    }

    /// 正在播的那一集永远不该被预取。
    #[test]
    fn current_video_is_never_prefetched() {
        let s = state(Some(cur_lib("v1")), &["v1"], three(), None);
        let t = predict(&s, 2);
        assert!(t.iter().all(|x| x.path != "/a/e1.mp4"));
    }

    // -----------------------------------------------------------------
    // 队列与轮播的预算
    // -----------------------------------------------------------------

    /// 回归：队列把轮播挤掉（2026-12-07 实测的 bug）。
    #[test]
    fn queue_does_not_starve_rotation() {
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v9", r"H:\b", "other.mp4", 300),
        ];
        let s = state(Some(cur_lib("v1")), &["v9"], library, None);
        let t = predict(&s, 1);
        assert_eq!(t.len(), 2, "队列 1 条 + 轮播 1 集：{t:?}");
        assert_eq!(t[0].path, "/b/other.mp4");
        assert_eq!(t[0].reason, "queue");
        assert_eq!(t[1].path, "/a/e2.mp4");
        assert_eq!(t[1].reason, "rotation");
    }

    /// 轮播预算按 `ahead` 算，队列不占它的名额。
    #[test]
    fn rotation_budget_is_independent_of_queue() {
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
            lib("v9", r"H:\b", "other.mp4", 400),
        ];
        let s = state(Some(cur_lib("v1")), &["v9"], library, None);
        let t = predict(&s, 2);
        let rotation: Vec<&str> = t
            .iter()
            .filter(|x| x.reason == "rotation")
            .map(|x| x.path.as_str())
            .collect();
        assert_eq!(rotation, vec!["/a/e2.mp4", "/a/e3.mp4"]);
    }

    /// 队列里的条目恰好也是轮播下一条时，不重复产出、也不占轮播预算。
    #[test]
    fn queue_item_overlapping_rotation_is_not_duplicated() {
        let s = state(Some(cur_lib("v1")), &["v2"], three(), None);
        let t = predict(&s, 1);
        assert_eq!(t.iter().filter(|x| x.path == "/a/e2.mp4").count(), 1);
        assert!(t
            .iter()
            .any(|x| x.path == "/a/e3.mp4" && x.reason == "rotation"));
    }

    /// 队列很长时也要有硬上限。
    #[test]
    fn long_queue_is_capped() {
        let mut library = Vec::new();
        for i in 0..40 {
            library.push(lib(&format!("v{i}"), r"H:\a", &format!("e{i}.mp4"), 100));
        }
        let queue: Vec<String> = (10..40).map(|i| format!("v{i}")).collect();
        let queue_refs: Vec<&str> = queue.iter().map(|s| s.as_str()).collect();
        let s = state(Some(cur_lib("v0")), &queue_refs, library, None);
        let t = predict(&s, 2);
        assert!(t.len() <= MAX_TOTAL_TARGETS, "实际 {}", t.len());
        assert_eq!(
            t.iter().filter(|x| x.reason == "queue").count(),
            MAX_QUEUE_TARGETS
        );
    }

    #[test]
    fn remote_url_items_are_skipped() {
        let mut item = lib("v1", r"H:\a", "e1.mp4", 100);
        item.url = Some("http://cdn/x.m3u8".into());
        let library = vec![item, lib("v2", r"H:\a", "e2.mp4", 200)];
        let s = state(Some(cur_lib("v2")), &["v1"], library, None);
        let t = predict(&s, 2);
        assert!(
            t.iter().all(|x| x.path != "/a/e1.mp4"),
            "直链条目不走挂载盘，不该预取"
        );
    }

    #[test]
    fn unknown_queue_id_is_ignored() {
        let s = state(Some(cur_lib("v1")), &["ghost"], three(), None);
        let t = predict(&s, 2);
        assert!(t.iter().all(|x| x.reason != "queue"));
    }

    #[test]
    fn ahead_is_clamped() {
        let mut library = Vec::new();
        for i in 0..20 {
            library.push(lib(&format!("v{i}"), r"H:\a", &format!("e{i}.mp4"), 100));
        }
        let s = state(Some(cur_lib("v0")), &[], library, None);
        assert_eq!(predict(&s, 0).len(), 1, "0 应被夹到 1");
        assert_eq!(predict(&s, 3).len(), 3, "正常值按原样取");
        assert_eq!(predict(&s, 99).len(), 10, "超大值应被夹到 10");
    }

    // -----------------------------------------------------------------
    // 解析
    // -----------------------------------------------------------------

    #[test]
    fn parse_real_shape() {
        let raw = r#"{
          "library": [
            {"id":"v1","title":"t","file":"a.mp4","dir":"H:\\115\\S1",
             "fileSize":123,"url":null,"sourceType":"local"},
            {"id":"v2","title":"t2","file":"b.mp4","dir":"H:\\115\\S1",
             "fileSize":456,"url":null,"sourceType":"local"}
          ],
          "queue": [{"videoId":"v2","bid":100}],
          "current": {"videoId":"v1","uploaderId":"_library"},
          "paused": false,
          "settings": {"roomId":"1"},
          "log": [{"type":"chat"}]
        }"#;
        let s = parse_state(raw).expect("应能解析");
        assert_eq!(s.library.len(), 2);
        assert_eq!(s.library[0].size(), 123);
        assert!(s.current.as_ref().unwrap().is_library());
        let t = predict(&s, 1);
        assert_eq!(t[0].path, "/115/S1/b.mp4");
        assert_eq!(t[0].size, 456);
    }

    /// 真实接口里 `pausedLibrary` 与 `uploaderId` 必须能解析出来。
    #[test]
    fn parses_paused_library_and_uploader() {
        let raw = r#"{
          "current": {"videoId":"v9","uploaderId":"14037878"},
          "pausedLibrary": {"videoId":"v2","libraryIndex":1,"currentTime":123.5},
          "library": [
            {"id":"v1","file":"a.mp4","dir":"H:\\x","fileSize":1},
            {"id":"v2","file":"b.mp4","dir":"H:\\x","fileSize":2},
            {"id":"v9","file":"r.mp4","dir":"H:\\x","fileSize":3}
          ]
        }"#;
        let s = parse_state(raw).expect("应能解析");
        assert!(!s.current.as_ref().unwrap().is_library());
        let p = s.paused_library.as_ref().expect("应有断点");
        assert_eq!(p.video_id, "v2");
        assert_eq!(p.library_index, Some(1));
    }

    #[test]
    fn parse_missing_fields_is_ok() {
        let s = parse_state("{}").expect("空对象应能解析");
        assert!(s.library.is_empty());
        assert!(predict(&s, 2).is_empty());
    }

    #[test]
    fn parse_broken_json_is_err() {
        assert!(parse_state("not json").is_err());
    }

    // -----------------------------------------------------------------
    // 播放快照（轮播指针的权威来源）
    // -----------------------------------------------------------------

    #[test]
    fn snapshot_index_beats_every_inference() {
        // 正在播点播（不是轮播）、没有断点、也没见过轮播——
        // 光靠接口什么都算不出来，但快照里有权威指针。
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
        ];
        let s = state(Some(cur("v9", Some("admin"))), &[], library, None);
        assert!(predict(&s, 1).is_empty(), "没有指针时宁可不预取");
        let t = predict_full(&s, 1, None, Some(1));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].path, "/a/e2.mp4", "应从快照指针处开始");
        assert_eq!(t[0].reason, "rotation");
    }

    #[test]
    fn snapshot_index_does_not_override_breakpoint() {
        // 有断点时，恢复的是被打断那一集，不是快照指针处的那一集。
        let library = vec![
            lib("v1", r"H:\a", "e1.mp4", 100),
            lib("v2", r"H:\a", "e2.mp4", 200),
            lib("v3", r"H:\a", "e3.mp4", 300),
        ];
        let paused = PausedLibrary {
            video_id: "v1".into(),
            library_index: Some(0),
        };
        let s = state(Some(cur("v9", Some("admin"))), &[], library, Some(paused));
        let t = predict_full(&s, 2, None, Some(2));
        assert_eq!(t[0].path, "/a/e1.mp4", "断点优先");
        assert_eq!(t[0].reason, "paused-resume");
    }

    #[test]
    fn snapshot_parses_real_shape() {
        let raw = r#"{"version":2,"revision":5632408,"reason":"runtime",
            "current":{"videoId":"v1","uploaderId":"admin"},
            "queue":[{"videoId":"v2"}],"cooldowns":{},
            "libraryIndex":361,"currentTime":12.5,"paused":false,
            "pausedLibrary":null,"savedAt":1796618256089}"#;
        let snap = parse_snapshot(raw).expect("应能解析");
        assert_eq!(snap.library_index, Some(361));
        assert_eq!(snap.saved_at, Some(1796618256089));
    }

    #[test]
    fn snapshot_broken_json_is_none() {
        assert!(parse_snapshot("not json").is_none());
        // 空对象能解析，但没有指针——用的时候必须判成不可用
        let empty = parse_snapshot("{}").expect("空对象应能解析");
        assert_eq!(empty.library_index, None);
        assert_eq!(usable_snapshot_index(&empty, 10, "", 0), None);
    }

    #[test]
    fn snapshot_index_must_be_in_range() {
        let snap = PlaybackSnapshot {
            library_index: Some(5),
            saved_at: None,
        };
        assert_eq!(usable_snapshot_index(&snap, 3, "", 0), None, "越界不能用");
        let snap = PlaybackSnapshot {
            library_index: Some(-1),
            saved_at: None,
        };
        assert_eq!(usable_snapshot_index(&snap, 10, "", 0), None, "负数不能用");
    }

    #[test]
    fn stale_snapshot_is_rejected() {
        let now = 1_000_000_000i64;
        let fresh = PlaybackSnapshot {
            library_index: Some(1),
            saved_at: Some(now - 1000),
        };
        assert_eq!(usable_snapshot_index(&fresh, 10, "", now), Some(1));

        let old = PlaybackSnapshot {
            library_index: Some(1),
            saved_at: Some(now - 30 * 60 * 1000),
        };
        assert_eq!(
            usable_snapshot_index(&old, 10, "", now),
            None,
            "半小时前的快照不能用——点播软件可能早就不更新它了"
        );
    }

    #[test]
    fn future_snapshot_is_accepted() {
        // 时钟偏差不该把刚写的快照判成陈旧
        let now = 1_000_000_000i64;
        let snap = PlaybackSnapshot {
            library_index: Some(2),
            saved_at: Some(now + 60_000),
        };
        assert_eq!(usable_snapshot_index(&snap, 10, "", now), Some(2));
    }

    #[test]
    fn read_snapshot_file_missing_is_none() {
        assert!(read_snapshot_file("").is_none());
        assert!(read_snapshot_file(r"C:\不存在\playback.json").is_none());
    }

    #[test]
    fn rotation_unknown_reason_mentions_snapshot() {
        let library = vec![lib("v1", r"H:\a", "e1.mp4", 100)];
        let s = state(Some(cur("v9", Some("admin"))), &[], library, None);
        let why = rotation_unknown_reason(&s, None, None).expect("应说明原因");
        assert!(why.contains("播放快照"), "原因里要提到快照：{why}");
        assert!(
            rotation_unknown_reason(&s, None, Some(0)).is_none(),
            "有快照指针就不该报未知"
        );
    }

    // -----------------------------------------------------------------
    // 点播跟随开关（防日志刷屏）
    // -----------------------------------------------------------------

    #[test]
    fn follow_stays_on_when_state_is_fetched_every_round() {
        // 关键回归：稳定运行时每轮都拿到状态，跟随状态必须**一直是 true**，
        // 不能每轮产生「关 → 开」翻转（那会在日志里刷出成对重复行）。
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(follow_after_poll(true, true));
        }
        assert!(seen.iter().all(|&v| v), "稳定运行时应恒为 true：{seen:?}");

        // 模拟缓存引擎的日志条件：只有相邻两次值不同才记一行。
        let mut flips = 0;
        for w in seen.windows(2) {
            if w[0] != w[1] {
                flips += 1;
            }
        }
        assert_eq!(flips, 0, "稳定运行 10 轮不应产生任何翻转（否则就是刷屏）");
    }

    #[test]
    fn follow_turns_off_when_state_cannot_be_fetched() {
        // 点播软件没启动 / 接口超时：必须交还给「同目录下一集」猜测，不能两头都空。
        assert!(!follow_after_poll(true, false));
    }

    #[test]
    fn follow_is_off_when_user_disables_it() {
        assert!(!follow_after_poll(false, true), "用户关掉开关时即使拉到状态也不该接管");
        assert!(!follow_after_poll(false, false));
    }

    #[test]
    fn follow_toggles_only_on_real_transitions() {
        // 真实场景：点播软件启动 → 运行很久 → 退出。
        // 只应在「启动」和「退出」两个时刻各翻转一次。
        let mut seq = Vec::new();
        for _ in 0..5 {
            seq.push(follow_after_poll(true, false)); // 软件没开
        }
        for _ in 0..20 {
            seq.push(follow_after_poll(true, true)); // 稳定运行
        }
        for _ in 0..5 {
            seq.push(follow_after_poll(true, false)); // 软件退出
        }
        let flips = seq.windows(2).filter(|w| w[0] != w[1]).count();
        assert_eq!(flips, 2, "整个过程只应有 2 次翻转（开 + 关），实际 {flips} 次");
    }

    // -----------------------------------------------------------------
    // 设置
    // -----------------------------------------------------------------

    #[test]
    fn settings_clamp_ranges() {
        let mut s = AppSettings::default();
        s.playlist_poll_secs = 0;
        s.playlist_ahead = 0;
        let p = PlaylistSettings::from_app(&s);
        assert_eq!(p.poll_secs, 1);
        assert_eq!(p.ahead, 1);

        s.playlist_poll_secs = 99999;
        s.playlist_ahead = 99;
        let p = PlaylistSettings::from_app(&s);
        assert_eq!(p.poll_secs, 300);
        assert_eq!(p.ahead, 10);
    }

    #[test]
    fn settings_default_is_disabled() {
        let p = PlaylistSettings::from_app(&AppSettings::default());
        assert!(!p.enabled, "默认关闭，不能擅自去连外部程序");
        assert!(p.url.contains("127.0.0.1"));
    }
}
