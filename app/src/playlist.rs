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
//! 1. 队列里的条目，按队列顺序；
//! 2. 若队列为空或不够 [`PlaylistSettings::ahead`] 集，接片库轮播：
//!    从「当前条目在片库中的下标」往后取；
//! 3. 暂停态（`paused`）下把 `pausedLibrary` 提到最前——它才是恢复后真正要播的。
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
}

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

/// 预测接下来要播的条目。
///
/// 返回的顺序就是预取优先级：队列优先，其次轮播。
/// 已在播放的那一集不会出现在结果里。
pub fn predict(state: &PlaylistState, ahead: u32) -> Vec<Target> {
    let ahead = ahead.clamp(1, 10) as usize;
    let mut out: Vec<Target> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let current_id = state
        .current
        .as_ref()
        .map(|c| c.video_id.as_str())
        .unwrap_or("");

    let mut push = |id: &str, reason: &'static str, out: &mut Vec<Target>| {
        if id.is_empty() || id == current_id || out.len() >= ahead {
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

    // 暂停态：恢复后要播的是续播点，优先级最高。
    if state.paused {
        if let Some(p) = &state.paused_library {
            push(&p.video_id, "paused-resume", &mut out);
        }
    }

    // 队列：观众点播，一定播。
    for q in &state.queue {
        push(&q.video_id, "queue", &mut out);
    }

    // 轮播：从当前条目（或续播点）在片库里的下标往后取。
    if out.len() < ahead && !state.library.is_empty() {
        let base = state
            .current
            .as_ref()
            .and_then(|c| state.library.iter().position(|x| x.id == c.video_id))
            .or_else(|| {
                state
                    .paused_library
                    .as_ref()
                    .and_then(|p| p.library_index)
                    .filter(|&i| i < state.library.len())
            });
        if let Some(pos) = base {
            let total = state.library.len();
            // 从下一条开始，最多绕一整圈，避免死循环。
            for step in 1..=total {
                if out.len() >= ahead {
                    break;
                }
                let idx = (pos + step) % total;
                let id = state.library[idx].id.clone();
                push(&id, "rotation", &mut out);
            }
        }
    }

    out
}

/// 解析状态 JSON。
pub fn parse_state(raw: &str) -> Result<PlaylistState, serde_json::Error> {
    serde_json::from_str::<PlaylistState>(raw)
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

/// 启动轮询线程。
///
/// `settings` 每次轮询都重新读一遍（通过闭包），这样用户在界面上改了开关
/// **不用重启程序**就能生效——这正是「设置里加个开关」该有的手感。
///
/// `on_target` 在每个待预取目标上调用；它应该只投递任务、不阻塞。
pub fn spawn<F, G>(mut read_settings: F, mut on_target: G)
where
    F: FnMut() -> PlaylistSettings + Send + 'static,
    G: FnMut(Target) + Send + 'static,
{
    std::thread::Builder::new()
        .name("wdm-playlist".into())
        .spawn(move || {
            let mut last_logged: Vec<String> = Vec::new();
            // 自动发现的结果缓存：进程与端口不会频繁变，
            // 每轮都重新枚举进程 + 试探端口太浪费（枚举本身要几十毫秒）。
            let mut discovered: Option<crate::discover::Discovered> = None;
            let mut discover_fail_logged = false;

            loop {
                if is_stopped() {
                    break;
                }
                let cfg = read_settings();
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
                        1
                    } else if let Some(state) = fetch_state(&url) {
                        let targets = predict(&state, cfg.ahead);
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
                        for t in targets {
                            on_target(t);
                        }
                        cfg.poll_secs.max(1)
                    } else {
                        // 拉取失败：清掉发现缓存，下一轮重新找。
                        // 点播软件重启后端口可能变，缓存住旧地址就永远连不上了。
                        discovered = None;
                        cfg.poll_secs.max(1)
                    }
                } else {
                    // 没开启时别空转，1 秒醒一次只为及时响应开关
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

    #[test]
    fn queue_takes_priority_over_rotation() {
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "v1".into(),
            }),
            queue: vec![QueueItem {
                video_id: "v9".into(),
            }],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
                lib("v9", r"H:\b", "other.mp4", 300),
            ],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 2);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].path, "/b/other.mp4", "队列里的应排第一");
        assert_eq!(t[0].reason, "queue");
        assert_eq!(t[1].path, "/a/e2.mp4", "再接轮播下一条");
        assert_eq!(t[1].reason, "rotation");
    }

    #[test]
    fn current_video_is_never_prefetched() {
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "v1".into(),
            }),
            queue: vec![QueueItem {
                video_id: "v1".into(),
            }],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
            ],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 2);
        assert!(
            t.iter().all(|x| x.path != "/a/e1.mp4"),
            "正在播的不能被预取"
        );
    }

    #[test]
    fn rotation_follows_library_order_not_filename() {
        // 片库顺序与文件名顺序故意不一致：轮播按片库下标走。
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "v2".into(),
            }),
            queue: vec![],
            library: vec![
                lib("v1", r"H:\a", "zzz.mp4", 100),
                lib("v2", r"H:\a", "aaa.mp4", 200),
                lib("v3", r"H:\a", "mmm.mp4", 300),
            ],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 1);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].path, "/a/mmm.mp4");
    }

    #[test]
    fn rotation_wraps_around_at_end() {
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "v3".into(),
            }),
            queue: vec![],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
                lib("v3", r"H:\a", "e3.mp4", 300),
            ],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 1);
        assert_eq!(t[0].path, "/a/e1.mp4", "最后一条应绕回第一条");
    }

    #[test]
    fn paused_resume_point_wins() {
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "v1".into(),
            }),
            queue: vec![],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
                lib("v7", r"H:\a", "e7.mp4", 700),
            ],
            paused_library: Some(PausedLibrary {
                video_id: "v7".into(),
                library_index: Some(2),
            }),
            paused: true,
        };
        let t = predict(&state, 1);
        assert_eq!(t[0].path, "/a/e7.mp4");
        assert_eq!(t[0].reason, "paused-resume");
    }

    #[test]
    fn paused_index_used_when_current_not_in_library() {
        let state = PlaylistState {
            current: Some(CurrentItem {
                video_id: "unknown".into(),
            }),
            queue: vec![],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
                lib("v3", r"H:\a", "e3.mp4", 300),
            ],
            paused_library: Some(PausedLibrary {
                video_id: String::new(),
                library_index: Some(0),
            }),
            paused: false,
        };
        let t = predict(&state, 1);
        assert_eq!(t[0].path, "/a/e2.mp4");
    }

    #[test]
    fn remote_url_items_are_skipped() {
        let mut item = lib("v1", r"H:\a", "e1.mp4", 100);
        item.url = Some("http://cdn/x.m3u8".into());
        let state = PlaylistState {
            current: None,
            queue: vec![QueueItem {
                video_id: "v1".into(),
            }],
            library: vec![item, lib("v2", r"H:\a", "e2.mp4", 200)],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 2);
        assert!(
            t.iter().all(|x| x.path != "/a/e1.mp4"),
            "直链条目不走挂载盘，不该预取"
        );
    }

    #[test]
    fn unknown_queue_id_is_ignored() {
        let state = PlaylistState {
            current: None,
            queue: vec![QueueItem {
                video_id: "ghost".into(),
            }],
            library: vec![lib("v1", r"H:\a", "e1.mp4", 100)],
            paused_library: None,
            paused: false,
        };
        let t = predict(&state, 2);
        assert!(t.iter().all(|x| x.reason != "queue"));
    }

    #[test]
    fn ahead_is_clamped() {
        let state = PlaylistState {
            current: None,
            queue: vec![],
            library: vec![
                lib("v1", r"H:\a", "e1.mp4", 100),
                lib("v2", r"H:\a", "e2.mp4", 200),
                lib("v3", r"H:\a", "e3.mp4", 300),
            ],
            paused_library: None,
            paused: false,
        };
        assert!(predict(&state, 0).len() <= 1, "0 应被夹到 1");
        assert!(predict(&state, 99).len() <= 10, "超大值应被夹到 10");
    }

    #[test]
    fn parse_real_shape() {
        // 真实接口的字段名（camelCase）与多余字段都必须能吃下。
        let raw = r#"{
          "library": [
            {"id":"v1","title":"t","file":"a.mp4","dir":"H:\\115\\S1",
             "fileSize":123,"url":null,"sourceType":"local"},
            {"id":"v2","title":"t2","file":"b.mp4","dir":"H:\\115\\S1",
             "fileSize":456,"url":null,"sourceType":"local"}
          ],
          "queue": [{"videoId":"v2","bid":100}],
          "current": {"videoId":"v1"},
          "paused": false,
          "settings": {"roomId":"1"},
          "log": [{"type":"chat"}]
        }"#;
        let s = parse_state(raw).expect("应能解析");
        assert_eq!(s.library.len(), 2);
        assert_eq!(s.library[0].size(), 123);
        let t = predict(&s, 2);
        assert_eq!(t[0].path, "/115/S1/b.mp4");
        assert_eq!(t[0].size, 456);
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
