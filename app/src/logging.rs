//! 日志与诊断。
//!
//! ## 两路输出
//!
//! 1. **文件**：`%LOCALAPPDATA%\WebDAVMount\logs\wdm-YYYYMMDD.log`，按天分文件，
//!    超过保留天数自动删旧文件。
//! 2. **内存环形缓冲**：最近 N 条，供界面「日志与诊断面板」实时显示。
//!    容量固定（默认 5000 条），满了丢最旧的，**内存占用有上界**——
//!    这是长时间挂载的关键，否则挂一天日志能把内存吃光。
//!
//! ## 为什么不用 `tracing-subscriber` 的 fmt 层直接搞定
//!
//! `tracing-subscriber` 能写文件，但它的 `fmt` 层不提供「环形缓冲 + 供 UI 拉取」
//! 的能力。所以文件输出交给 `tracing-subscriber`，环形缓冲我们自己实现一个
//! [`tracing_subscriber::Layer`]，两者通过同一个 `tracing` 事件流驱动。
//!
//! ## 敏感信息
//!
//! 日志里**不能出现密码、不能出现 Authorization 头**。[`redact`] 负责把 URL 里的
//! `user:pass@` 抹掉。所有打印 URL 的地方都应该走它。

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Layer, Registry};

/// 环形缓冲默认容量。
pub const DEFAULT_CAPACITY: usize = 5000;

/// 一条日志记录。
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// 单调递增序号，UI 用来判断「有没有新日志」。
    pub seq: u64,
    /// Unix 毫秒时间戳。
    pub ts_millis: u64,
    pub level: LogLevel,
    /// 来源模块（`tracing` 的 target）。
    pub target: String,
    pub message: String,
}

/// 日志级别（脱开 `tracing` 的类型，便于跨模块传递与序列化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Trace => "TRACE",
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }

    fn from_tracing(l: &tracing::Level) -> Self {
        match *l {
            tracing::Level::TRACE => LogLevel::Trace,
            tracing::Level::DEBUG => LogLevel::Debug,
            tracing::Level::INFO => LogLevel::Info,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::ERROR => LogLevel::Error,
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "trace" => LogLevel::Trace,
            "debug" => LogLevel::Debug,
            "warn" | "warning" => LogLevel::Warn,
            "error" => LogLevel::Error,
            _ => LogLevel::Info,
        }
    }
}

/// 环形缓冲。`Seq` 用来让 UI 只拉「上次之后的新日志」，避免每次全量拷贝。
///
/// 锁在内部：调用方拿到的始终是 `&self`，不用关心同步细节，
/// 也避免「外面一层锁 + 里面一层锁」的双重加锁。
#[derive(Debug)]
pub struct RingBuffer {
    entries: RwLock<VecDeque<LogEntry>>,
    capacity: usize,
    next_seq: AtomicU64,
    /// 累计被丢弃的条数（缓冲满时）。诊断面板里显示出来，
    /// 让用户知道「日志不完整」，而不是误以为没发生问题。
    dropped: AtomicU64,
}

impl RingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: RwLock::new(VecDeque::with_capacity(capacity.min(1024))),
            capacity: capacity.max(1),
            next_seq: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
        }
    }

    pub fn push(&self, mut e: LogEntry) {
        e.seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.entries.write();
        if guard.len() >= self.capacity {
            guard.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        guard.push_back(e);
    }

    /// 取 `after_seq` 之后的日志（最多 `limit` 条）。
    pub fn since(&self, after_seq: u64, limit: usize) -> Vec<LogEntry> {
        let guard = self.entries.read();
        guard
            .iter()
            .filter(|e| e.seq > after_seq)
            .take(limit)
            .cloned()
            .collect()
    }

    /// 取最近 `limit` 条（倒序，最新在前）。
    pub fn tail(&self, limit: usize) -> Vec<LogEntry> {
        let guard = self.entries.read();
        guard.iter().rev().take(limit).cloned().collect()
    }

    /// 全部日志（按时间正序），用于「导出日志」。
    pub fn all(&self) -> Vec<LogEntry> {
        self.entries.read().iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.entries.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.read().is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn clear(&self) {
        self.entries.write().clear();
    }
}

/// 全局日志句柄。UI 拿它拉日志。
#[derive(Clone)]
pub struct LogHandle {
    pub ring: Arc<RingBuffer>,
}

impl LogHandle {
    pub fn new(capacity: usize) -> Self {
        Self {
            ring: Arc::new(RingBuffer::new(capacity)),
        }
    }

    pub fn since(&self, after_seq: u64, limit: usize) -> Vec<LogEntry> {
        self.ring.since(after_seq, limit)
    }

    pub fn tail(&self, limit: usize) -> Vec<LogEntry> {
        self.ring.tail(limit)
    }

    pub fn all(&self) -> Vec<LogEntry> {
        self.ring.all()
    }

    pub fn dropped(&self) -> u64 {
        self.ring.dropped()
    }

    pub fn clear(&self) {
        self.ring.clear();
    }
}

/// 把 `tracing` 事件写进环形缓冲的 Layer。
struct RingLayer {
    handle: LogHandle,
}

impl<S> Layer<S> for RingLayer
where
    S: tracing::Subscriber,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);

        let entry = LogEntry {
            seq: 0,
            ts_millis: now_millis(),
            level: LogLevel::from_tracing(event.metadata().level()),
            target: event.metadata().target().to_string(),
            message: visitor.finish(),
        };
        self.handle.ring.push(entry);
    }
}

/// 收集事件里的字段。`message` 之外的字段拼成 `key=value` 附在后面。
#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let v = format!("{value:?}");
        if field.name() == "message" {
            self.message = v;
        } else {
            self.fields.push((field.name().to_string(), v));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

impl MessageVisitor {
    fn finish(self) -> String {
        if self.fields.is_empty() {
            return self.message;
        }
        let extra: Vec<String> = self
            .fields
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if self.message.is_empty() {
            extra.join(" ")
        } else {
            format!("{} {}", self.message, extra.join(" "))
        }
    }
}

/// 全局日志句柄。`init` 之后界面层用 [`handle`] 取。
static GLOBAL: std::sync::OnceLock<LogHandle> = std::sync::OnceLock::new();

/// 取全局日志句柄（未初始化时返回 `None`）。
pub fn handle() -> Option<LogHandle> {
    GLOBAL.get().cloned()
}

/// 初始化日志系统。
///
/// `level` 来自配置（`error`/`warn`/`info`/`debug`/`trace`）。
/// 环境变量 `WDM_LOG` 优先级更高，方便临时开 trace 排查问题而不用改配置。
///
/// 返回 [`LogHandle`]，UI 用它读日志。
pub fn init(level: &str) -> anyhow::Result<LogHandle> {
    let handle = LogHandle::new(DEFAULT_CAPACITY);
    let _ = GLOBAL.set(handle.clone());

    let filter = match std::env::var("WDM_LOG") {
        Ok(v) if !v.trim().is_empty() => EnvFilter::new(v),
        _ => EnvFilter::default().add_directive(parse_level(level).into()),
    };

    let file_layer = match open_log_file() {
        Some(f) => Some(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(f))
                .with_target(true)
                .boxed(),
        ),
        None => None,
    };

    let ring_layer = RingLayer {
        handle: handle.clone(),
    };

    // try_init：重复初始化不算致命错误（单测/多入口场景）
    let _ = Registry::default()
        .with(filter)
        .with(file_layer)
        .with(ring_layer)
        .try_init();

    cleanup_old_logs();

    Ok(handle)
}

fn parse_level(s: &str) -> LevelFilter {
    match s.trim().to_ascii_lowercase().as_str() {
        "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "warn" | "warning" => LevelFilter::WARN,
        "error" => LevelFilter::ERROR,
        _ => LevelFilter::INFO,
    }
}

/// 打开当天的日志文件（追加）。失败时返回 `None`——日志写不了不该让程序起不来。
fn open_log_file() -> Option<std::fs::File> {
    let dir = crate::paths::log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let name = format!("wdm-{}.log", today_ymd());
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .ok()
}

fn today_ymd() -> String {
    // 用本地时间，文件名要和用户看到的日期一致
    let now = chrono_like_local();
    format!("{:04}{:02}{:02}", now.0, now.1, now.2)
}

/// 极简本地日期计算（避免引入 chrono）。
///
/// 用 `GetLocalTime` 拿本地时间，避免自己算时区。
fn chrono_like_local() -> (u32, u32, u32) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime 无参数、只写栈上的 SYSTEMTIME，无失败可能
    let st = unsafe { GetLocalTime() };
    (st.wYear as u32, st.wMonth as u32, st.wDay as u32)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 删除超过保留天数的日志文件。失败静默（清理是尽力而为）。
pub fn cleanup_old_logs() {
    let keep_days = 7u32;
    let dir = crate::paths::log_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return };

    let now = std::time::SystemTime::now();
    let keep = std::time::Duration::from_secs(keep_days as u64 * 24 * 3600);

    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("wdm-") || !name.ends_with(".log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else { continue };
        if now.duration_since(modified).map(|d| d > keep).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 把 URL 里的 `user:password@` 抹掉，避免密码进日志。
///
/// 例：`http://admin:secret@192.168.1.10:8080/dav`
/// → `http://admin:***@192.168.1.10:8080/dav`
pub fn redact(url: &str) -> String {
    // 只处理 scheme:// 之后、第一个 '/' 或 '?' 之前的部分
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest_start = scheme_end + 3;
    let authority_end = url[rest_start..]
        .find(['/', '?', '#'])
        .map(|i| rest_start + i)
        .unwrap_or(url.len());
    let authority = &url[rest_start..authority_end];

    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let userinfo = &authority[..at];
    let host = &authority[at + 1..];

    let masked_userinfo = match userinfo.find(':') {
        Some(colon) => format!("{}:***", &userinfo[..colon]),
        None => userinfo.to_string(),
    };

    format!(
        "{}{}@{}{}",
        &url[..rest_start],
        masked_userinfo,
        host,
        &url[authority_end..]
    )
}

/// 导出全部日志到文本，供「诊断面板 → 导出」用。
pub fn export_text(handle: &LogHandle) -> String {
    let mut out = String::new();
    out.push_str("# WebDAV Mount 诊断日志\n");
    out.push_str(&format!("# 导出时间：{}\n", format_datetime(now_millis())));
    out.push_str(&format!(
        "# 环形缓冲条数：{}，已丢弃：{}\n\n",
        handle.ring.len(),
        handle.dropped()
    ));

    for e in handle.all() {
        out.push_str(&format_line(&e));
        out.push('\n');
    }
    out
}

/// 一条日志的显示文本：`MM-DD HH:MM:SS [LEVEL] target message`。
pub fn format_line(e: &LogEntry) -> String {
    format!(
        "{} [{}] {} {}",
        format_datetime(e.ts_millis),
        e.level.as_str(),
        e.target,
        e.message
    )
}

/// Unix 毫秒 → `MM-DD HH:MM:SS`（本地时间）。
pub fn format_datetime(ts_millis: u64) -> String {
    let (_y, mo, d, h, mi, s) = civil_from_millis(ts_millis);
    format!("{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

/// Unix 毫秒 → `HH:MM:SS`（本地时间）。
pub fn format_time(ts_millis: u64) -> String {
    let (_, _, _, h, mi, s) = civil_from_millis(ts_millis);
    format!("{h:02}:{mi:02}:{s:02}")
}

/// 本地时区相对 UTC 的偏移（分钟）。
///
/// 用「同一瞬间的本地时间与 UTC 时间之差」来算，比读注册表时区简单，
/// 而且自动包含夏令时。启动时算一次缓存起来——进程运行期间时区变化很少见，
/// 真变了也只是日志时间差几个小时，不影响诊断。
fn local_offset_minutes() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
        // SAFETY: 两个函数都无参数、无副作用
        unsafe {
            let l = GetLocalTime();
            let u = GetSystemTime();
            let lmin = l.wHour as i64 * 60 + l.wMinute as i64;
            let umin = u.wHour as i64 * 60 + u.wMinute as i64;
            let mut diff = lmin - umin;
            // 跨日/跨月时差值会超出 ±12h，折回来
            if diff > 720 {
                diff -= 1440;
            } else if diff < -720 {
                diff += 1440;
            }
            diff
        }
    })
}

/// Unix 毫秒 → 本地时间 `(年, 月, 日, 时, 分, 秒)`。
fn civil_from_millis(ts_millis: u64) -> (i64, u32, u32, u32, u32, u32) {
    let total_secs = (ts_millis / 1000) as i64 + local_offset_minutes() * 60;
    civil_from_secs(total_secs)
}

/// Unix 秒（UTC）→ `(年, 月, 日, 时, 分, 秒)`。
///
/// 用 Howard Hinnant 的 `civil_from_days` 算法：纯整数运算、无分支溢出风险，
/// 不需要引入 `chrono`。
fn civil_from_secs(total_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);

    // civil_from_days：1970-01-01 是 day 0
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };

    let h = (secs_of_day / 3600) as u32;
    let mi = ((secs_of_day % 3600) / 60) as u32;
    let s = (secs_of_day % 60) as u32;
    (y, m, d, h, mi, s)
}

/// 把日志写到指定文件（诊断面板的「导出到文件」）。
pub fn export_to_file(handle: &LogHandle, path: &std::path::Path) -> anyhow::Result<()> {
    let text = export_text(handle);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::File::create(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_masks_password() {
        assert_eq!(
            redact("http://admin:secret@192.168.1.10:8080/dav"),
            "http://admin:***@192.168.1.10:8080/dav"
        );
        // 没有密码
        assert_eq!(
            redact("http://192.168.1.10:8080/dav"),
            "http://192.168.1.10:8080/dav"
        );
        // 只有用户名
        assert_eq!(
            redact("http://admin@host/dav"),
            "http://admin@host/dav"
        );
        // 不是 URL
        assert_eq!(redact("not a url"), "not a url");
        // 密码里含 @ 的情况：应该按最后一个 @ 切
        assert_eq!(
            redact("http://u:p@ss@host/x"),
            "http://u:***@host/x"
        );
    }

    #[test]
    fn ring_buffer_respects_capacity() {
        let rb = RingBuffer::new(3);
        for i in 0..5 {
            rb.push(LogEntry {
                seq: 0,
                ts_millis: i,
                level: LogLevel::Info,
                target: "t".into(),
                message: format!("m{i}"),
            });
        }
        assert_eq!(rb.len(), 3);
        assert_eq!(rb.dropped(), 2);
        // 保留的是最新三条
        let all = rb.all();
        assert_eq!(all[0].message, "m2");
        assert_eq!(all[2].message, "m4");
    }

    #[test]
    fn since_returns_only_newer() {
        let rb = RingBuffer::new(10);
        for i in 0..5 {
            rb.push(LogEntry {
                seq: 0,
                ts_millis: i,
                level: LogLevel::Info,
                target: "t".into(),
                message: format!("m{i}"),
            });
        }
        let all = rb.all();
        let cutoff = all[2].seq;
        let newer = rb.since(cutoff, 100);
        assert_eq!(newer.len(), 2);
        assert!(newer.iter().all(|e| e.seq > cutoff));
    }

    #[test]
    fn tail_is_newest_first() {
        let rb = RingBuffer::new(10);
        for i in 0..3 {
            rb.push(LogEntry {
                seq: 0,
                ts_millis: i,
                level: LogLevel::Info,
                target: "t".into(),
                message: format!("m{i}"),
            });
        }
        let tail = rb.tail(2);
        assert_eq!(tail[0].message, "m2");
        assert_eq!(tail[1].message, "m1");
    }

    #[test]
    fn civil_from_secs_epoch() {
        assert_eq!(civil_from_secs(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn civil_from_secs_leap_day() {
        // 2024-02-29T12:34:56Z
        assert_eq!(civil_from_secs(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }

    #[test]
    fn civil_from_secs_year_end() {
        // 2023-12-31T23:59:59Z
        assert_eq!(civil_from_secs(1_704_067_199), (2023, 12, 31, 23, 59, 59));
    }

    #[test]
    fn civil_from_secs_negative_is_pre_epoch() {
        // 1969-12-31T23:59:59Z
        assert_eq!(civil_from_secs(-1), (1969, 12, 31, 23, 59, 59));
    }

    #[test]
    fn civil_from_millis_applies_local_offset() {
        let off = local_offset_minutes();
        assert_eq!(civil_from_millis(0), civil_from_secs(off * 60));
        assert_eq!(
            civil_from_millis(1_709_210_096_000),
            civil_from_secs(1_709_210_096 + off * 60)
        );
    }

    #[test]
    fn civil_from_millis_ignores_sub_second() {
        let a = civil_from_millis(1_000);
        let b = civil_from_millis(1_999);
        assert_eq!(a, b);
    }

    #[test]
    fn format_helpers_have_expected_shape() {
        let dt = format_datetime(1_709_210_096_000);
        assert_eq!(dt.len(), 14, "实际：{dt}");
        assert_eq!(dt.as_bytes()[2], b'-');
        assert_eq!(dt.as_bytes()[5], b' ');
        assert_eq!(dt.as_bytes()[8], b':');

        let t = format_time(1_709_210_096_000);
        assert_eq!(t.len(), 8);
        assert_eq!(t.as_bytes()[2], b':');
    }

    #[test]
    fn format_line_contains_level_and_message() {
        let e = LogEntry {
            seq: 1,
            ts_millis: 1_709_210_096_000,
            level: LogLevel::Warn,
            target: "wdm::fs".into(),
            message: "something happened".into(),
        };
        let s = format_line(&e);
        assert!(s.contains("[WARN]"), "{s}");
        assert!(s.contains("wdm::fs"), "{s}");
        assert!(s.contains("something happened"), "{s}");
    }

    #[test]
    fn local_offset_is_within_bounds() {
        let off = local_offset_minutes();
        assert!((-720..=840).contains(&off), "偏移异常：{off}");
    }
}
