//! WebDAV 客户端。
//!
//! ## 覆盖的方法
//!
//! | 方法 | 用途 |
//! |---|---|
//! | `PROPFIND`（Depth 0/1） | 列目录、取属性 |
//! | `GET`（含 Range） | 读文件，缓存引擎按块拉 |
//! | `HEAD` | 只取大小/ETag |
//! | `PUT` | 上传（写缓存异步回写） |
//! | `MKCOL` | 建目录 |
//! | `DELETE` | 删除 |
//! | `MOVE` | 重命名/移动 |
//!
//! ## 三个容易踩的坑（已在实现里处理）
//!
//! 1. **href 的三种形态**。服务端返回的 `<D:href>` 可能是
//!    完整 URL（`http://host/dav/a.txt`）、绝对路径（`/dav/a.txt`）、
//!    或相对路径。而且**一定被 percent-encoding 过**，
//!    中文文件名会是 `%E4%B8%AD.txt`。解析时必须先按 URL 规范拆，
//!    再对 path 部分解码，且要按 **UTF-8** 解（不是本地代码页）。
//!
//! 2. **目录的 href 结尾带 `/`**。这是判断目录的主要依据（比
//!    `<D:resourcetype><D:collection/></D:resourcetype>` 更可靠，
//!    因为有些服务端不给 collection 元素）。
//!
//! 3. **PROPFIND 响应里包含「自己」**。Depth 1 时返回的列表第一项
//!    通常是被查询的目录本身，必须按路径比对剔除，否则列目录会多出一项。
//!
//! ## 认证
//!
//! - Basic：直接加 `Authorization` 头。
//! - Digest：reqwest 不支持，手写。首次请求不带凭据，服务端返回
//!   `401 + WWW-Authenticate: Digest ...`，解析出 nonce/qop/algorithm，
//!   之后按 RFC 7616 计算响应。nonce 缓存起来复用，失效（401）时重新挑战。
//! - 都不带凭据时的匿名访问。

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use url::Url;

use crate::config::{AuthKind, LimitsConfig};
use crate::governor::{BgGuard, FgGuard, Governor, GovernorConfig, Priority};
use crate::ratelimit::{ConcurrencyGate, GateGuard, RateLimiter};

/// 路径里需要转义的字符集。
///
/// 比 `CONTROLS` 多转义了 `"`、`#`、`?`、`%`、`<`、`>`、`{`、`}`、
/// `|`、`\`、`^`、`` ` `` 和空格——这些在 Windows 文件名里非法，
/// 或者在 URL 里有特殊含义。
const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'|')
    .add(b'\\')
    .add(b'^');

/// 手动跟随重定向的最大跳数。超过即视为重定向环。
const MAX_REDIRECTS: u32 = 5;

/// 判断 `url` 是否与挂载根**同源**（协议、主机、端口都一致）。
///
/// 只有同源才允许附带 `Authorization` 头。AList 会把大文件 302 到
/// 115/阿里云盘的 CDN——那是第三方主机，把 Basic 凭据发过去
/// 等于把账号密码明文交给别人。
fn same_origin(base: &Url, url: &Url) -> bool {
    if base.scheme() != url.scheme() {
        return false;
    }
    if base.host_str() != url.host_str() {
        return false;
    }
    // 端口要按「已知默认值」比，否则 `http://h` 与 `http://h:80` 会被判成不同源
    base.port_or_known_default() == url.port_or_known_default()
}

/// 按字符数截断（不能按字节切，会把 UTF-8 劈开）。
fn clip_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// 把远端响应体压成一行可读摘要。
///
/// 三种情况分别处理，因为它们指向完全不同的故障层：
/// 1. AList / OpenList 的业务错误是 JSON：`{"code":500,"message":"failed link: ..."}`，
///    `message` 里往往直接写着哪一步坏了；
/// 2. CDN / WAF 的拦截页是一大坨 HTML，需要点明身份，否则日志里只有天书；
/// 3. 其它：原样截断。
pub fn summarize_upstream_body(raw: &str) -> String {
    let one: String = raw
        .chars()
        .map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c })
        .collect();
    let t = one.trim();
    if t.is_empty() {
        return "（响应体为空）".to_string();
    }

    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            return clip_chars(m, 300);
        }
    }

    // 拦截页要**点名**。实测 115 的接口被阿里云 WAF 挡时返回的就是这种页面，
    // 不点名的话日志里只有一坨 HTML，根本看不出是谁拦的。
    let hint = if t.contains("errors.aliyun.com") || t.contains("data-spm") {
        "【阿里云 WAF 拦截页】"
    } else if t.contains("<title>405</title>") {
        "【405 拦截页】"
    } else if t.to_ascii_lowercase().contains("captcha") {
        "【人机验证页】"
    } else {
        ""
    };

    format!("{hint}{}", clip_chars(t, 300))
}

/// 读出响应体并摘要（最多读 2 KB，避免服务端返回大 body 时把内存吃掉）。
///
/// 同时带上关键响应头：排查 5xx 时，`Content-Type: text/html` 本身就说明
/// 这是拦截页而不是业务错误；`Content-Length: 21` 说明远端只吐了一句废话。
/// 上一轮能定位到阿里云 WAF 405 拦截页靠的是运气（那次 body 恰好是 HTML），
/// 现在把这些头一起记下来，body 为空时也至少有线索。
fn body_summary(resp: reqwest::blocking::Response) -> String {
    use std::io::Read;

    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let ct = header("content-type");
    let cl = header("content-length");
    let server = header("server");
    let retry_after = header("retry-after");

    let mut buf = Vec::new();
    // 读失败不影响主流程：拿不到 body 就当空的
    let _ = resp.take(2048).read_to_end(&mut buf);
    let body = summarize_upstream_body(&String::from_utf8_lossy(&buf));

    let mut meta: Vec<String> = Vec::new();
    if !ct.is_empty() {
        meta.push(format!("Content-Type={ct}"));
    }
    if !cl.is_empty() {
        meta.push(format!("Content-Length={cl}"));
    }
    if !server.is_empty() {
        meta.push(format!("Server={server}"));
    }
    if !retry_after.is_empty() {
        meta.push(format!("Retry-After={retry_after}"));
    }

    if meta.is_empty() {
        body
    } else {
        format!("{body} [{}]", meta.join(", "))
    }
}

/// WebDAV 操作错误。
#[derive(Debug, thiserror::Error)]
pub enum DavError {
    #[error("网络错误：{0}")]
    Network(String),

    #[error("认证失败（HTTP {0}），请检查用户名和密码")]
    Unauthorized(u16),

    #[error("权限不足（HTTP 403）")]
    Forbidden,

    #[error("被风控协调器让路（后台请求主动放弃）")]
    Throttled,

    #[error("路径不存在：{0}")]
    NotFound(String),

    #[error("路径已存在：{0}")]
    AlreadyExists(String),

    #[error("服务端返回 HTTP {status}：{message}")]
    Status { status: u16, message: String },

    #[error("响应解析失败：{0}")]
    Parse(String),

    #[error("地址无效：{0}")]
    BadUrl(String),

    #[error("请求被取消")]
    Cancelled,

    #[error("超时")]
    Timeout,

    #[error("限速器错误：{0}")]
    RateLimit(String),
}

impl DavError {
    /// 是否值得重试。认证/权限/404 这类确定性失败重试没有意义，
    /// 白白增加服务端压力和用户等待。
    pub fn retryable(&self) -> bool {
        match self {
            DavError::Network(_) | DavError::Timeout => true,
            DavError::Status { status, .. } => {
                // 408 Request Timeout / 429 Too Many Requests / 5xx
                *status == 408 || *status == 429 || (500..600).contains(status)
            }
            _ => false,
        }
    }

    /// 映射到 WinFsp 的 NTSTATUS 语义所需的分类。
    pub fn is_not_found(&self) -> bool {
        matches!(self, DavError::NotFound(_))
    }
}

/// 一个远程条目（文件或目录）。
#[derive(Debug, Clone, PartialEq)]
pub struct DavEntry {
    /// 相对于挂载根的路径，以 `/` 开头、不带结尾 `/`（目录也是）。
    /// 根目录本身是 `/`。
    pub path: String,

    /// 文件名（`path` 的最后一段）。
    pub name: String,

    pub is_dir: bool,

    /// 文件大小（字节）。目录为 0。
    pub size: u64,

    /// 最后修改时间。
    pub mtime: Option<SystemTime>,

    /// 创建时间（多数服务端不给，用 mtime 兜底）。
    pub ctime: Option<SystemTime>,

    /// ETag，用于判断远端文件是否变化。
    pub etag: Option<String>,
}

impl DavEntry {
    /// 父目录路径。根目录返回 `None`。
    pub fn parent(&self) -> Option<String> {
        if self.path == "/" {
            return None;
        }
        match self.path.rfind('/') {
            Some(0) => Some("/".to_string()),
            Some(i) => Some(self.path[..i].to_string()),
            None => None,
        }
    }
}

/// 认证凭据（明文，只在内存里）。
#[derive(Debug, Clone)]
pub enum Credentials {
    None,
    Basic { user: String, pass: String },
    Digest { user: String, pass: String },
}

impl Credentials {
    pub fn from_config(kind: AuthKind, user: &str, pass: &str) -> Self {
        if user.is_empty() && pass.is_empty() {
            return Credentials::None;
        }
        match kind {
            AuthKind::None => Credentials::None,
            AuthKind::Basic => Credentials::Basic {
                user: user.to_string(),
                pass: pass.to_string(),
            },
            AuthKind::Digest => Credentials::Digest {
                user: user.to_string(),
                pass: pass.to_string(),
            },
        }
    }
}

/// Digest 认证的挑战参数。
#[derive(Debug, Clone)]
struct DigestChallenge {
    realm: String,
    nonce: String,
    qop: Option<String>,
    algorithm: String,
    opaque: Option<String>,
}

/// WebDAV 客户端。线程安全（内部可 `Arc` 共享）。
pub struct WebDavClient {
    http: reqwest::blocking::Client,
    /// 挂载根 URL（末尾**不带** `/`）。
    base: Url,
    /// base 的 path 部分（末尾不带 `/`），用来把 href 还原成相对路径。
    base_path: String,
    creds: Credentials,
    /// Digest 挑战缓存。
    digest: Mutex<Option<DigestChallenge>>,
    /// 下载限速。
    pub down_limiter: Arc<RateLimiter>,
    /// 上传限速。
    pub up_limiter: Arc<RateLimiter>,
    /// 并发闸门。
    pub gate: Arc<ConcurrencyGate>,
    /// 全局风控协调器：撞到 403/429 时全局冷却，前台优先于后台预取。
    /// 5xx 走 `report_upstream_error`（不冷却），断流走 `report_transport_error`。
    ///
    /// 客户端与缓存引擎的预取线程**共享**同一个实例——
    /// 预取要靠它让路，前台读要靠它等冷却。
    pub governor: Arc<Governor>,
    /// 重试次数。
    retries: u32,
}

/// PROPFIND 请求体：只问我们要用的属性。
///
/// 少问属性不仅省带宽，也避免某些服务端在返回大量属性时变慢。
const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:resourcetype/>
    <d:getcontentlength/>
    <d:getlastmodified/>
    <d:creationdate/>
    <d:getetag/>
  </d:prop>
</d:propfind>"#;

/// 持有许可的响应：**许可守卫活到 body 读完为止**。
///
/// ## 为什么需要它
///
/// 旧实现里 `acquire_fg/acquire_bg` 和并发闸门的守卫在 `send_follow`
/// 返回（只拿到**响应头**）时就 drop 了，而 body 是在之后用
/// `ThrottledReader` 读的。后果有两个：
///
/// 1. `max_concurrent` 实际**不限制并发传输**——16 MiB 块传输期间
///    闸门名额已经还回去了；
/// 2. 传输期间 `fg_inflight == 0`，后台预取会**在前台传输中插队**，
///    「前台优先」在最关键的传输阶段失效。
///
/// 把守卫和响应绑在一起，作用域结束（body 读完）才归还。
pub struct HeldResponse<'a> {
    /// 远端响应（已通过状态检查的判断由调用方做）。
    pub resp: reqwest::blocking::Response,
    /// 并发闸门名额。
    _permit: GateGuard<'a>,
    /// 协调器许可（前台或后台）。
    _gov: GovHold<'a>,
}

impl HeldResponse<'_> {
    /// 取出响应体，**保留**许可守卫（守卫随 `self` 一起在作用域末释放）。
    pub fn into_resp(self) -> reqwest::blocking::Response {
        self.resp
    }

    /// 响应状态码。
    pub fn status(&self) -> reqwest::StatusCode {
        self.resp.status()
    }
}

/// 协调器许可的持有者（前台或后台二选一）。
///
/// 字段从不被读取——它的唯一作用是**持有守卫**，让许可活到 body 读完。
#[allow(dead_code)]
enum GovHold<'a> {
    Fg(FgGuard<'a>),
    Bg(BgGuard<'a>),
}

impl WebDavClient {
    /// 构造客户端。
    ///
    /// `base_url` 会被规范化：去掉末尾 `/`，这样拼子路径时不会出 `//`。
    pub fn new(
        base_url: &str,
        creds: Credentials,
        limits: &LimitsConfig,
        connect_timeout: Duration,
        request_timeout: Duration,
        retries: u32,
    ) -> Result<Self, DavError> {
        let mut base = Url::parse(base_url.trim())
            .map_err(|e| DavError::BadUrl(format!("{base_url}：{e}")))?;

        if !matches!(base.scheme(), "http" | "https") {
            return Err(DavError::BadUrl(format!(
                "只支持 http/https，收到 {}",
                base.scheme()
            )));
        }

        // 去掉 query/fragment——WebDAV 根地址不该带它们
        base.set_query(None);
        base.set_fragment(None);

        // 规范化 path：去掉结尾 '/'
        let mut base_path = base.path().to_string();
        while base_path.ends_with('/') && base_path.len() > 1 {
            base_path.pop();
        }
        if base_path.is_empty() {
            base_path = String::new();
        }
        base.set_path(&base_path);

        let http = reqwest::blocking::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            // 视频文件很大，关掉 reqwest 自己的重定向跟随：
            // WebDAV 的 302 有时是「换路径」而非真重定向，跟随后 PROPFIND 会发到错误位置
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("WebDAVMount/", env!("CARGO_PKG_VERSION")))
            .pool_max_idle_per_host(8)
            .build()
            .map_err(|e| DavError::Network(e.to_string()))?;

        Ok(Self {
            http,
            base,
            base_path,
            creds,
            digest: Mutex::new(None),
            down_limiter: Arc::new(RateLimiter::new(crate::ratelimit::kbps_to_bytes(
                limits.download_kbps,
            ))),
            up_limiter: Arc::new(RateLimiter::new(crate::ratelimit::kbps_to_bytes(
                limits.upload_kbps,
            ))),
            gate: Arc::new(ConcurrencyGate::new(limits.max_concurrent as usize)),
            governor: Arc::new(Governor::new(GovernorConfig {
                enabled: limits.risk_guard,
                max_bg_inflight: limits.prefetch_concurrency.max(1) as usize,
                min_gap: Duration::from_millis(limits.min_request_gap_ms),
                ..Default::default()
            })),
            retries: retries.max(1),
        })
    }

    /// 挂载根 URL。
    pub fn base_url(&self) -> &str {
        self.base.as_str()
    }

    // -----------------------------------------------------------------
    // 高层操作
    // -----------------------------------------------------------------

    /// 列目录（Depth 1）。返回的条目**不含**目录自身。
    pub fn list(&self, dir: &str) -> Result<Vec<DavEntry>, DavError> {
        let entries = self.propfind(dir, 1)?;
        let self_path = normalize_path(dir);
        Ok(entries
            .into_iter()
            .filter(|e| e.path != self_path)
            .collect())
    }

    /// 取单个条目的属性。路径不存在返回 `Ok(None)`。
    pub fn stat(&self, path: &str) -> Result<Option<DavEntry>, DavError> {
        let entries = self.propfind(path, 0)?;
        Ok(entries.into_iter().next())
    }

    /// 读一段字节（Range 请求）。
    ///
    /// 这是缓存引擎的核心：按块拉取，不整文件下载。
    /// 返回 `None` 表示服务端不支持 Range（返回 200 而非 206），调用方需要退回整文件读。
    ///
    /// 默认**前台**优先级：这是播放器正在等的数据。
    pub fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Option<Vec<u8>>, DavError> {
        self.read_range_prio(path, offset, len, Priority::Foreground)
    }

    /// 后台优先级的 Range 读（预取用）。
    ///
    /// 与前台版的区别：会**给前台让路**。前台有读在途、或全局正在冷却时，
    /// 它会等一小段时间；等不到就返回 [`DavError::Throttled`]，
    /// 调用方应当跳过这一块（预取是优化，不该跟播放抢）。
    pub fn read_range_bg(
        &self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, DavError> {
        self.read_range_prio(path, offset, len, Priority::Background)
    }

    /// 带优先级与风控重试的 Range 读。
    ///
    /// ## 为什么要在这里重试
    ///
    /// 实测 115 CDN 在并发偏高时返回 **403 / 429 / 500**，而同一个请求
    /// 换条连接就成功。旧实现只对 403 退避，**500/429 直接把错误抛给播放器**——
    /// 表现就是「播放一卡一卡」。这里统一处理：
    ///
    /// 1. 撞到风控状态码 → 立即上报协调器（触发**全局**冷却，不只自己退避）；
    /// 2. 退避后重试，退避时长由协调器的冷却期决定（它会等冷却结束才放行）；
    /// 3. 前台重试次数更多（用户在等），后台更少（失败就跳过）。
    fn read_range_prio(
        &self,
        path: &str,
        offset: u64,
        len: u64,
        prio: Priority,
    ) -> Result<Option<Vec<u8>>, DavError> {
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let end = offset.saturating_add(len).saturating_sub(1);
        let range = format!("bytes={offset}-{end}");

        // 前台多重试一次：用户在等，多给一次机会比卡住强。
        let mut max_attempts: u32 = match prio {
            Priority::Foreground => 4,
            Priority::Background => 2,
        };

        let mut last_err: Option<DavError> = None;

        for attempt in 1..=max_attempts {
            // 请求级日志：定位「到底卡在哪一层」的第一手证据。
            // 用 debug 级别——正常播放时每块一条，不会刷屏；
            // 排查时把日志级别调到 debug 就能看到完整时序。
            tracing::debug!(
                "[读] {path} offset={offset} len={len} prio={prio:?} 第 {attempt}/{max_attempts} 次",
            );

            let Some(held) = self.request_range(path, &range, prio)? else {
                // 后台让路：不是错误，是「现在别打 CDN」
                tracing::debug!("[读] {path} offset={offset} 后台让路，放弃本块");
                return Err(DavError::Throttled);
            };
            // 拆出许可守卫：它们活到本次迭代结束（= body 读完），
            // 保证传输期间并发闸门与「前台优先」都真正生效。
            let HeldResponse {
                resp,
                _permit: permit,
                _gov: gov,
            } = held;
            let status_code = resp.status();
            let status = status_code.as_u16();

            if status == 416 {
                // Range Not Satisfiable：请求范围超出文件，实际是 EOF
                self.governor.report(false);
                return Ok(Some(Vec::new()));
            }

            if status == 206 {
                let mut buf = Vec::with_capacity(len as usize);
                let mut reader = ThrottledReader::new(resp, self.down_limiter.clone());
                match reader.read_to_end(&mut buf) {
                    Ok(_) => {
                        tracing::debug!(
                            "[读] {path} offset={offset} HTTP 206 拿到 {} 字节（第 {attempt} 次）",
                            buf.len()
                        );
                        self.governor.report(false);
                        return Ok(Some(buf));
                    }
                    Err(e) => {
                        // 传输中途断流：**不是风控**。旧实现调 report(true)，
                        // 一次网络抖动就让所有请求一起进全局冷却（1s→30s），
                        // 播放被自己的冷却卡住。这里只计数 + 短暂退避后重试。
                        let de = DavError::Network(e.to_string());
                        tracing::warn!(
                            "[读] {path} offset={offset} 传输中断（第 {attempt}/{max_attempts} 次）：{e}"
                        );
                        self.governor.report_transport_error(&e.to_string());
                        last_err = Some(de);
                        if attempt >= max_attempts {
                            break;
                        }
                        // 先归还许可再退避，别占着名额睡觉。
                        drop(permit);
                        drop(gov);
                        std::thread::sleep(Duration::from_millis(150 * attempt as u64));
                        continue;
                    }
                }
            }

            if status == 200 {
                // 服务端忽略了 Range，返回了整文件。调用方需要自己截取。
                tracing::debug!("[读] {path} offset={offset} 服务端忽略 Range（HTTP 200）");
                self.governor.report(false);
                return Ok(None);
            }

            // 读响应体（限 2 KB）——这是定位「哪一层出问题」的唯一证据。
            //
            // 旧实现只取 `canonical_reason()`，body 被整个丢弃，所以日志里那句
            // 「Internal Server Error」是我们自己拼的，远端真实原因一个字都没留下。
            // 实测就靠这个才查出：AList 向 115 要直链时被阿里云 WAF 拦（405 拦截页），
            // AList 只能吐一个 21 字节的裸 500。
            let detail = body_summary(resp);
            let err = self.status_error_with(status_code, path, &detail);

            if matches!(status, 403 | 429) {
                // 风控：我们太吵。退避有意义，且要**全局**冷却（只自己退避没用，
                // 别的请求还在猛打）。
                self.governor.report(true);
                tracing::warn!(
                    "[读] {path} offset={offset} len={len} 撞到风控 HTTP {status}（第 {attempt}/{max_attempts} 次，prio={prio:?}）：{detail}"
                );
                last_err = Some(err);
                if attempt >= max_attempts {
                    break;
                }
                continue;
            }

            if (500..600).contains(&status) {
                // 上游故障：远端自己坏了。
                //
                // **刻意不进风控冷却、也不长重试**。旧实现把 5xx 当风控处理：
                // 4 次尝试 × 指数冷却（最长 30s），实测单次读要 95 秒——
                // 这正是「播放一卡一卡」的直接原因。远端给不出数据时，
                // 等再久也一样，不如快速失败让播放器马上知道。
                self.governor.report_upstream_error(&detail);
                tracing::warn!(
                    "[读] {path} offset={offset} len={len} 上游故障 HTTP {status}（第 {attempt} 次，prio={prio:?}）：{detail}"
                );
                last_err = Some(err);
                // 最多再试一次就放弃：前台 2 次、后台 1 次。
                max_attempts = max_attempts.min(attempt + 1);
                if attempt >= max_attempts {
                    break;
                }
                continue;
            }

            // 401/404 这类确定性失败：重试没有意义
            tracing::warn!("[读] {path} offset={offset} 确定性失败 HTTP {status}，不重试：{err}");
            self.governor.report(false);
            return Err(err);
        }

        tracing::error!(
            "[读] {path} offset={offset} len={len} 重试 {max_attempts} 次仍失败（prio={prio:?}）：{}",
            last_err
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "未知".into())
        );
        Err(last_err.unwrap_or_else(|| DavError::Network("重试次数耗尽".to_string())))
    }

    /// 整文件读取（Range 不可用时的退路，以及预热整文件用）。
    pub fn read_all(&self, path: &str) -> Result<Vec<u8>, DavError> {
        let held = self
            .request_range(path, "", Priority::Foreground)?
            .ok_or(DavError::Throttled)?;
        if !held.status().is_success() {
            return Err(self.status_error(held.status(), path));
        }
        // 许可守卫留到 body 读完
        let HeldResponse {
            resp,
            _permit,
            _gov,
        } = held;
        let mut buf = Vec::new();
        let mut reader = ThrottledReader::new(resp, self.down_limiter.clone());
        reader
            .read_to_end(&mut buf)
            .map_err(|e| DavError::Network(e.to_string()))?;
        Ok(buf)
    }

    /// 流式读取（视频预取用，边下边落盘，不在内存里攒几 G）。
    ///
    /// 返回一个已通过状态检查的响应，调用方负责读 body。
    /// **必须把返回值活到 body 读完**——许可守卫绑在上面，
    /// 提前 drop 会让并发闸门和「前台优先」在传输阶段失效。
    pub fn open_read(&self, path: &str) -> Result<HeldResponse<'_>, DavError> {
        let held = self
            .request_range(path, "", Priority::Foreground)?
            .ok_or(DavError::Throttled)?;
        if !held.status().is_success() {
            return Err(self.status_error(held.status(), path));
        }
        Ok(held)
    }

    /// 上传整个文件。
    pub fn put(&self, path: &str, body: Vec<u8>) -> Result<(), DavError> {
        // 上传前先按限速预扣令牌（一次性，因为 body 已在内存里）
        self.up_limiter.acquire(body.len() as u64);

        let url = self.build_url(path)?;
        let resp = self.send_with_retry(|| {
            let mut req = self
                .http
                .request(reqwest::Method::PUT, url.clone())
                .body(body.clone());
            req = self.apply_auth(req);
            req.send()
        }, path)?;

        if !resp.status().is_success() {
            return Err(self.status_error(resp.status(), path));
        }
        Ok(())
    }

    /// 建目录。
    pub fn mkcol(&self, path: &str) -> Result<(), DavError> {
        let url = self.build_url(path)?;
        let method = reqwest::Method::from_bytes(b"MKCOL").unwrap();
        let resp = self.send_with_retry(|| {
            let mut req = self.http.request(method.clone(), url.clone());
            req = self.apply_auth(req);
            req.send()
        }, path)?;

        match resp.status().as_u16() {
            200..=299 => Ok(()),
            405 => Err(DavError::AlreadyExists(path.to_string())),
            _ => Err(self.status_error(resp.status(), path)),
        }
    }

    /// 删除文件或目录。
    pub fn delete(&self, path: &str) -> Result<(), DavError> {
        let url = self.build_url(path)?;
        let resp = self.send_with_retry(|| {
            let mut req = self.http.request(reqwest::Method::DELETE, url.clone());
            req = self.apply_auth(req);
            req.send()
        }, path)?;

        if !resp.status().is_success() {
            return Err(self.status_error(resp.status(), path));
        }
        Ok(())
    }

    /// 移动/重命名。
    pub fn move_to(&self, src: &str, dst: &str, overwrite: bool) -> Result<(), DavError> {
        let src_url = self.build_url(src)?;
        let dst_url = self.build_url(dst)?;
        let method = reqwest::Method::from_bytes(b"MOVE").unwrap();

        let resp = self.send_with_retry(|| {
            let mut req = self.http.request(method.clone(), src_url.clone());
            req = req.header("Destination", dst_url.as_str());
            req = req.header("Overwrite", if overwrite { "T" } else { "F" });
            req = self.apply_auth(req);
            req.send()
        }, src)?;

        match resp.status().as_u16() {
            200..=299 => Ok(()),
            412 => Err(DavError::AlreadyExists(dst.to_string())),
            _ => Err(self.status_error(resp.status(), src)),
        }
    }

    /// 只取大小与 ETag（HEAD）。不存在返回 `None`。
    pub fn head(&self, path: &str) -> Result<Option<(u64, Option<String>)>, DavError> {
        // 同样要跟随重定向：AList 的 HEAD 也会 302 到 CDN，
        // 不跟随的话拿到的是跳转页的 Content-Length（几百字节），会被当成文件大小。
        let resp = self.send_follow(reqwest::Method::HEAD, path, "")?;

        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(self.status_error(resp.status(), path));
        }

        let size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());

        Ok(Some((size, etag)))
    }

    // -----------------------------------------------------------------
    // 底层
    // -----------------------------------------------------------------

    /// 发 PROPFIND 并解析 multistatus 响应。
    fn propfind(&self, path: &str, depth: u8) -> Result<Vec<DavEntry>, DavError> {
        let url = self.build_url(path)?;

        let resp = self.send_with_retry(|| {
            let mut req = self
                .http
                .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), url.clone())
                .header("Depth", depth.to_string())
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(PROPFIND_BODY);
            req = self.apply_auth(req);
            req.send()
        }, path)?;

        let status = resp.status().as_u16();
        if status == 404 {
            return Err(DavError::NotFound(path.to_string()));
        }
        if status == 401 {
            return Err(DavError::Unauthorized(401));
        }
        if !(200..300).contains(&status) {
            return Err(self.status_error(resp.status(), path));
        }

        let body = resp
            .text()
            .map_err(|e| DavError::Network(format!("读取响应体失败：{e}")))?;

        parse_multistatus(&body, &self.base_path)
    }

    /// 发 GET/HEAD 并手动跟随重定向。
    ///
    /// ## 为什么必须跟随
    ///
    /// AList 这类服务端会把大文件 GET **302 到 CDN**（115/阿里云盘等）。
    /// 客户端关掉了自动跟随（见 [`Self::new`] 里 `Policy::none()` 的理由），
    /// 不手动跟的话拿到的是一个 399 字节的 HTML 页面——表现是「视频打不开」，
    /// 而且因为状态码是 302 而非 4xx/5xx，日志里看不出任何错误。
    ///
    /// ## 为什么不能直接交给 reqwest 自动跟
    ///
    /// 自动跟随会把 `Authorization` 头原样发给重定向目标。CDN 是**第三方主机**，
    /// Basic 凭据等于明文交出去。所以这里逐跳判断：只有与挂载根同源才带认证头。
    fn send_follow(
        &self,
        method: reqwest::Method,
        path: &str,
        range: &str,
    ) -> Result<reqwest::blocking::Response, DavError> {
        let mut url = self.build_url(path)?;
        let mut hops = 0u32;

        loop {
            let cur = url.clone();
            let resp = self.send_with_retry(
                || {
                    let mut req = self.http.request(method.clone(), cur.clone());
                    if !range.is_empty() {
                        req = req.header(reqwest::header::RANGE, range.to_string());
                    }
                    if same_origin(&self.base, &cur) {
                        req = self.apply_auth(req);
                    }
                    req.send()
                },
                path,
            )?;

            let status = resp.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }

            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(DavError::Network(format!(
                    "{path}：重定向超过 {MAX_REDIRECTS} 次，疑似重定向环"
                )));
            }

            let Some(loc) = resp.headers().get(reqwest::header::LOCATION) else {
                // 有重定向状态码却没有 Location：无法跟随，交回调用方按状态码处理
                return Ok(resp);
            };
            let loc = loc
                .to_str()
                .map_err(|e| DavError::Network(format!("{path}：Location 头非法：{e}")))?
                .to_string();
            // 先释放这一跳的响应体，避免连接池被占着
            drop(resp);

            let next = cur
                .join(&loc)
                .map_err(|e| DavError::Network(format!("{path}：Location 无法解析（{loc}）：{e}")))?;

            if !matches!(next.scheme(), "http" | "https") {
                return Err(DavError::Network(format!(
                    "{path}：拒绝跟随到非 http(s) 协议：{}",
                    next.scheme()
                )));
            }
            if !same_origin(&self.base, &next) {
                tracing::debug!(
                    "{path}：重定向到外部主机 {}，已剥离认证头",
                    next.host_str().unwrap_or("?")
                );
            }
            url = next;
        }
    }

    /// 发 GET（可带 Range）。`range` 为空串表示不要 Range。
    ///
    /// 走协调器拿许可：前台请求只等冷却，后台请求还要给前台让路。
    /// 拿不到后台许可时返回 `Ok(None)`，调用方应当**放弃本次预取**，
    /// 而不是排队死等——预取是优化，不该跟正在播放的读抢 CDN。
    ///
    /// 返回的 [`HeldResponse`] **带着许可守卫**：调用方必须把它活到
    /// body 读完，否则「前台优先」和并发闸门在传输阶段就失效了。
    fn request_range<'a>(
        &'a self,
        path: &str,
        range: &str,
        prio: Priority,
    ) -> Result<Option<HeldResponse<'a>>, DavError> {
        // 后台最多等 2 秒让路窗口；等不到就放弃这一块。
        const BG_YIELD_WAIT: Duration = Duration::from_millis(2000);

        match prio {
            Priority::Foreground => {
                let fg = self.governor.acquire_fg();
                let permit = self.gate.acquire();
                let resp = self.send_follow(reqwest::Method::GET, path, range)?;
                Ok(Some(HeldResponse {
                    resp,
                    _permit: permit,
                    _gov: GovHold::Fg(fg),
                }))
            }
            Priority::Background => {
                let Some(bg) = self.governor.acquire_bg(BG_YIELD_WAIT) else {
                    return Ok(None);
                };
                let permit = self.gate.acquire();
                let resp = self.send_follow(reqwest::Method::GET, path, range)?;
                Ok(Some(HeldResponse {
                    resp,
                    _permit: permit,
                    _gov: GovHold::Bg(bg),
                }))
            }
        }
    }

    /// 带重试的发送。
    ///
    /// 重试只针对 [`DavError::retryable`] 的错误；401/403/404 直接失败，
    /// 避免把用户的错误凭据重试三遍（有些服务端会因此锁账号）。
    fn send_with_retry<F>(
        &self,
        mut make: F,
        path: &str,
    ) -> Result<reqwest::blocking::Response, DavError>
    where
        F: FnMut() -> reqwest::Result<reqwest::blocking::Response>,
    {
        let mut last: Option<DavError> = None;

        for attempt in 0..self.retries {
            if attempt > 0 {
                // 指数退避：0.5s、1s、2s... 上限 8s
                let backoff = Duration::from_millis((500u64 << (attempt - 1)).min(8000));
                tracing::debug!(
                    "重试 {}/{}（{}），等待 {:?}",
                    attempt + 1,
                    self.retries,
                    path,
                    backoff
                );
                std::thread::sleep(backoff);
            }

            match make() {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status == 401 && self.is_digest() {
                        // Digest 凭据被拒：清掉缓存的挑战，下一轮重新握手
                        *self.digest.lock() = None;
                        last = Some(DavError::Unauthorized(401));
                        continue;
                    }
                    if status == 401 {
                        return Err(DavError::Unauthorized(401));
                    }
                    if status == 403 {
                        return Err(DavError::Forbidden);
                    }
                    if status == 404 {
                        return Err(DavError::NotFound(path.to_string()));
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    let de = if e.is_timeout() {
                        DavError::Timeout
                    } else {
                        DavError::Network(e.to_string())
                    };
                    if !de.retryable() {
                        return Err(de);
                    }
                    last = Some(de);
                }
            }
        }

        Err(last.unwrap_or_else(|| DavError::Network("重试次数耗尽".to_string())))
    }

    fn is_digest(&self) -> bool {
        matches!(self.creds, Credentials::Digest { .. })
    }

    /// 把状态码转成结构化错误。
    fn status_error(&self, status: reqwest::StatusCode, path: &str) -> DavError {
        self.status_error_with(status, path, "（未读取响应体）")
    }

    /// 同 [`Self::status_error`]，但把远端响应体里的原因带上。
    ///
    /// 排查「读取失败」时，光有状态码几乎没用——500 的 body 里往往写着
    /// 到底是哪一步坏了（AList 的 JSON message、CDN 的拦截页等）。
    fn status_error_with(
        &self,
        status: reqwest::StatusCode,
        path: &str,
        detail: &str,
    ) -> DavError {
        match status.as_u16() {
            401 => DavError::Unauthorized(401),
            403 => DavError::Forbidden,
            404 => DavError::NotFound(path.to_string()),
            405 => DavError::AlreadyExists(path.to_string()),
            s => {
                let reason = status.canonical_reason().unwrap_or("未知");
                // detail 里已经含同一句话时不重复拼接——
                // 旧日志出现过「…：Internal Server Error；Internal Server Error」。
                let message = if detail.contains(reason) {
                    format!("{path}：{detail}")
                } else {
                    format!("{path}：{reason}；{detail}")
                };
                DavError::Status {
                    status: s,
                    message,
                }
            }
        }
    }

    /// 把相对路径拼成完整 URL。
    ///
    /// 每段单独 percent-encode，但**保留** `/` 作为分隔符——
    /// 这是 WebDAV 路径处理的正确做法：整个 path 一起编码会把 `/` 编成 `%2F`，
    /// 服务端会当成一个文件名。
    fn build_url(&self, path: &str) -> Result<Url, DavError> {
        let rel = normalize_path(path);
        let rel = rel.trim_start_matches('/');

        let encoded: String = rel
            .split('/')
            .map(|seg| utf8_percent_encode(seg, PATH_SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/");

        let full = if encoded.is_empty() {
            self.base.clone()
        } else {
            let mut u = self.base.clone();
            let new_path = format!("{}/{}", self.base_path.trim_end_matches('/'), encoded);
            u.set_path(&new_path);
            u
        };

        Ok(full)
    }

    /// 加认证头。Digest 需要先拿到挑战，所以可能发两次。
    fn apply_auth(&self, req: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        match &self.creds {
            Credentials::None => req,
            Credentials::Basic { user, pass } => {
                req.basic_auth(user, Some(pass))
            }
            Credentials::Digest { user, pass } => {
                let guard = self.digest.lock();
                match guard.as_ref() {
                    Some(ch) => {
                        let uri = req
                            .try_clone()
                            .and_then(|r| r.build().ok())
                            .map(|r| r.url().path().to_string())
                            .unwrap_or_default();
                        req.header(
                            reqwest::header::AUTHORIZATION,
                            digest_response(ch, user, pass, "GET", &uri, 1),
                        )
                    }
                    // 还没有挑战：先不带凭据发，服务端会回 401 + WWW-Authenticate。
                    // 这里返回一个占位请求，由调用方在 401 后走握手。
                    None => req,
                }
            }
        }
    }

    /// Digest 握手：发一次无凭据请求，从 401 响应里解析挑战。
    pub fn digest_handshake(&self, probe_path: &str) -> Result<(), DavError> {
        let url = self.build_url(probe_path)?;
        let resp = self
            .http
            .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), url)
            .header("Depth", "0")
            .body(PROPFIND_BODY)
            .send()
            .map_err(|e| DavError::Network(e.to_string()))?;

        if resp.status().as_u16() != 401 {
            // 不需要 Digest 认证（服务端直接放行或用别的方式）
            return Ok(());
        }

        let header = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| DavError::Parse("401 响应缺少 WWW-Authenticate 头".to_string()))?;

        let ch = parse_digest_challenge(header)
            .ok_or_else(|| DavError::Parse(format!("无法解析 Digest 挑战：{header}")))?;
        *self.digest.lock() = Some(ch);
        tracing::info!("Digest 握手完成");
        Ok(())
    }

    /// 连通性测试（界面上的「测试连接」按钮）。
    pub fn test_connection(&self) -> Result<String, DavError> {
        if self.is_digest() {
            self.digest_handshake("/")?;
        }
        let entries = self.propfind("/", 0)?;
        let root = entries.into_iter().next();
        Ok(match root {
            Some(e) => format!(
                "连接成功：{}（{}）",
                self.base_url(),
                if e.is_dir { "目录" } else { "文件" }
            ),
            None => format!("连接成功：{}", self.base_url()),
        })
    }
}

// ---------------------------------------------------------------------------
// 带限速的读取器
// ---------------------------------------------------------------------------

/// 包装响应体，读数据前先向限速器申请令牌。
///
/// 限速粒度是「每次读到的块」，不是「整个响应」——否则大文件会先攒满再限速，
/// 完全失去限速意义。
struct ThrottledReader {
    inner: reqwest::blocking::Response,
    limiter: Arc<RateLimiter>,
}

impl ThrottledReader {
    fn new(inner: reqwest::blocking::Response, limiter: Arc<RateLimiter>) -> Self {
        Self { inner, limiter }
    }
}

impl Read for ThrottledReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.limiter.acquire(n as u64);
        }
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// 路径处理
// ---------------------------------------------------------------------------

/// 规范化路径：统一用 `/`、去掉重复 `/`、去掉结尾 `/`（根除外）。
pub fn normalize_path(p: &str) -> String {
    let unified = p.replace('\\', "/");
    let mut out = String::with_capacity(unified.len() + 1);
    let mut prev_slash = false;
    for c in unified.chars() {
        if c == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// 把 WebDAV href 还原成相对于挂载根的路径。
///
/// 处理三种 href 形态 + percent-decoding + base_path 前缀剥离。
/// 无法归属到 base 下的 href 返回 `None`（调用方应忽略）。
pub fn href_to_rel_path(href: &str, base_path: &str) -> Option<String> {
    // 1. 取出 path 部分
    let raw_path = if href.starts_with("http://") || href.starts_with("https://") {
        Url::parse(href).ok()?.path().to_string()
    } else if let Some(q) = href.find('?') {
        href[..q].to_string()
    } else {
        href.to_string()
    };

    // 2. percent-decode（WebDAV 规定 href 是编码过的）
    let decoded = percent_decode_str(&raw_path)
        .decode_utf8()
        .ok()?
        .to_string();

    // 3. 剥离 base 前缀
    let base = base_path.trim_end_matches('/');
    let rel = if base.is_empty() {
        decoded.clone()
    } else if decoded == base {
        // 就是根自己
        String::new()
    } else if let Some(rest) = decoded.strip_prefix(base) {
        rest.to_string()
    } else {
        // 不在挂载根下（比如服务端返回了父级路径），忽略
        return None;
    };

    let n = normalize_path(&rel);
    if n.is_empty() {
        Some("/".to_string())
    } else {
        Some(n)
    }
}

/// 取路径最后一段作为文件名。
pub fn file_name_of(path: &str) -> String {
    let n = normalize_path(path);
    match n.rfind('/') {
        Some(i) => n[i + 1..].to_string(),
        None => n,
    }
}

// ---------------------------------------------------------------------------
// multistatus 解析
// ---------------------------------------------------------------------------

/// 解析 PROPFIND 的 multistatus 响应。
pub fn parse_multistatus(xml: &str, base_path: &str) -> Result<Vec<DavEntry>, DavError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut buf = Vec::new();

    // 当前正在解析的 response 块
    let mut cur: Option<Partial> = None;
    // 当前的元素名栈（只用 local name，忽略命名空间前缀）
    let mut stack: Vec<String> = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "response" {
                    cur = Some(Partial::default());
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                // 自闭合元素：`<D:collection/>` 是目录的标志
                let name = local_name(e.name().as_ref());
                if name == "collection" {
                    if let Some(p) = cur.as_mut() {
                        p.is_collection = true;
                    }
                }
            }
            Ok(Event::Text(t)) => {
                let text = t
                    .unescape()
                    .map_err(|e| DavError::Parse(format!("XML 文本解码失败：{e}")))?
                    .to_string();
                apply_text(&mut cur, &stack, &text);
            }
            Ok(Event::CData(c)) => {
                let text = String::from_utf8_lossy(c.as_ref()).to_string();
                apply_text(&mut cur, &stack, &text);
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "response" {
                    if let Some(p) = cur.take() {
                        if let Some(entry) = p.finish(base_path) {
                            out.push(entry);
                        }
                    }
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(DavError::Parse(format!("XML 解析失败：{e}"))),
            _ => {}
        }
        buf.clear();
    }

    // quick-xml 是流式解析器，遇到未闭合的标签只会返回 Eof 而不报错。
    // 但对 WebDAV 来说，「标签没闭合」几乎总是响应被截断（网络中断、
    // 服务端超时），此时如果把已读到的部分当成完整列表返回，
    // 用户会看到「目录里少了文件」却没有任何提示——必须显式报错。
    if !stack.is_empty() {
        return Err(DavError::Parse(format!(
            "XML 响应不完整，还有 {} 个标签未闭合",
            stack.len()
        )));
    }

    Ok(out)
}

/// 去掉命名空间前缀，只留 local name，并转小写。
fn local_name(qname: &[u8]) -> String {
    let s = String::from_utf8_lossy(qname);
    match s.rfind(':') {
        Some(i) => s[i + 1..].to_ascii_lowercase(),
        None => s.to_ascii_lowercase(),
    }
}

/// 正在解析的一个 `<response>`。
#[derive(Default)]
struct Partial {
    href: Option<String>,
    is_collection: bool,
    size: Option<u64>,
    mtime: Option<SystemTime>,
    ctime: Option<SystemTime>,
    etag: Option<String>,
}

fn apply_text(cur: &mut Option<Partial>, stack: &[String], text: &str) {
    let Some(p) = cur.as_mut() else { return };
    let Some(tag) = stack.last() else { return };

    match tag.as_str() {
        "href" => {
            if p.href.is_none() {
                p.href = Some(text.to_string());
            }
        }
        "getcontentlength" => {
            if let Ok(n) = text.trim().parse::<u64>() {
                p.size = Some(n);
            }
        }
        "getlastmodified" => p.mtime = parse_http_date(text),
        "creationdate" => p.ctime = parse_iso8601(text),
        "getetag" => p.etag = Some(text.trim_matches('"').to_string()),
        _ => {}
    }
}

impl Partial {
    fn finish(self, base_path: &str) -> Option<DavEntry> {
        let href = self.href?;
        let path = href_to_rel_path(&href, base_path)?;

        // 目录判定：href 以 `/` 结尾，或 resourcetype 里有 collection。
        // 两个条件都看，是为了兼容不给 collection 元素的服务端。
        let is_dir = self.is_collection || href.ends_with('/');

        let mtime = self.mtime;
        Some(DavEntry {
            name: file_name_of(&path),
            path,
            is_dir,
            size: if is_dir { 0 } else { self.size.unwrap_or(0) },
            mtime,
            // 多数服务端不给 creationdate，用 mtime 兜底（Windows 需要一个 ctime）
            ctime: self.ctime.or(mtime),
            etag: self.etag,
        })
    }
}

/// 解析 HTTP 日期（RFC 1123 / RFC 850 / asctime）。
///
/// WebDAV 的 `getlastmodified` 主要是 RFC 1123 格式，例如
/// `Mon, 12 Jan 2026 10:30:00 GMT`。也有服务端给 RFC 850。
pub fn parse_http_date(s: &str) -> Option<SystemTime> {
    let t = s.trim();

    // RFC 1123: "Mon, 12 Jan 2026 10:30:00 GMT"
    if let Some(ts) = parse_rfc1123(t) {
        return Some(ts);
    }
    // RFC 850: "Monday, 12-Jan-26 10:30:00 GMT"
    if let Some(ts) = parse_rfc850(t) {
        return Some(ts);
    }
    // asctime: "Mon Jan 12 10:30:00 2026"
    parse_asctime(t)
}

fn parse_rfc1123(s: &str) -> Option<SystemTime> {
    // 跳过星期几
    let rest = s.split_once(", ")?.1;
    let mut it = rest.split_whitespace();
    let day: u32 = it.next()?.parse().ok()?;
    let mon = month_from_str(it.next()?)?;
    let year: i64 = it.next()?.parse().ok()?;
    let time = it.next()?;
    let secs = parse_hms(time)?;
    ymd_hms_to_systemtime(year, mon, day, secs)
}

fn parse_rfc850(s: &str) -> Option<SystemTime> {
    let rest = s.split_once(", ")?.1;
    let mut it = rest.split_whitespace();
    let date = it.next()?;
    let time = it.next()?;
    // "12-Jan-26"
    let mut dparts = date.split('-');
    let day: u32 = dparts.next()?.parse().ok()?;
    let mon = month_from_str(dparts.next()?)?;
    let yy: i64 = dparts.next()?.parse().ok()?;
    // RFC 850 的两位年份：按 RFC 2616 的规则推算
    let year = if yy < 70 { 2000 + yy } else { 1900 + yy };
    let secs = parse_hms(time)?;
    ymd_hms_to_systemtime(year, mon, day, secs)
}

fn parse_asctime(s: &str) -> Option<SystemTime> {
    let mut it = s.split_whitespace();
    it.next()?; // 星期
    let mon = month_from_str(it.next()?)?;
    let day: u32 = it.next()?.parse().ok()?;
    let secs = parse_hms(it.next()?)?;
    let year: i64 = it.next()?.parse().ok()?;
    ymd_hms_to_systemtime(year, mon, day, secs)
}

fn parse_hms(t: &str) -> Option<u32> {
    let mut p = t.split(':');
    let h: u32 = p.next()?.parse().ok()?;
    let m: u32 = p.next()?.parse().ok()?;
    let s: u32 = p.next()?.parse().ok()?;
    Some(h * 3600 + m * 60 + s)
}

fn month_from_str(s: &str) -> Option<u32> {
    Some(match s.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    })
}

/// 解析 ISO 8601（`getcreationdate` 常见格式）。
pub fn parse_iso8601(s: &str) -> Option<SystemTime> {
    let t = s.trim();
    // 形如 2026-01-12T10:30:00Z 或 2026-01-12T10:30:00.123Z
    let t = t.strip_suffix('Z').or_else(|| t.strip_suffix('z'))?;
    let (date, time) = t.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let mon: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    // 去掉小数秒
    let time = time.split('.').next()?;
    // 可能有 +08:00 之类的偏移，这里只处理 Z（UTC）
    let secs = parse_hms(time)?;
    ymd_hms_to_systemtime(year, mon, day, secs)
}

/// `年月日时分秒`（UTC）→ `SystemTime`。
///
/// 用 Howard Hinnant 的 `days_from_civil` 算法，避免引 chrono。
///
/// ## 为什么 1970 年前返回 `None` 而不是真的算出来
///
/// AList 对没有真实时间的条目（典型是挂载根）会返回 `0001-01-01T00:00:00Z`。
/// 那个值换算成秒是极大的负数，`UNIX_EPOCH - Duration` 在 Windows 上直接
/// panic（`overflow when subtracting duration from SystemTime`）。
///
/// 而且**即使能算出来也不能用**：WinFsp 用 FILETIME（1601 年起），
/// 负时间戳无法表示，迟早会在文件系统层炸掉。所以这里统一把
/// 「早于 Unix 纪元」当作「服务端没给有效时间」，返回 `None` 让调用方兜底。
fn ymd_hms_to_systemtime(year: i64, month: u32, day: u32, secs_of_day: u32) -> Option<SystemTime> {
    // 先做范围校验再进算法：`days_from_civil` 内部全是裸算术，
    // 超大年份会在 `y - era * 400` 那里就溢出，事后 checked 已经晚了。
    //
    // 下界取 1970：早于纪元的时间 WinFsp 的 FILETIME 表示不了。
    // 上界取 9999：FILETIME 的极限是 30828 年，但 WebDAV 现实中不会超过 4 位年份，
    // 收紧到 9999 能把「服务端返回脏数据」和「真实时间」清楚分开。
    if !(1970..=9999).contains(&year) {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || secs_of_day >= 86_400 {
        return None;
    }

    let days = days_from_civil(year, month as i64, day as i64);
    let total = days
        .checked_mul(86_400)
        .and_then(|v| v.checked_add(secs_of_day as i64))?;
    if total < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(total as u64))
}

/// 从 1970-01-01 起的天数（Hinnant 算法）。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

// ---------------------------------------------------------------------------
// Digest 认证
// ---------------------------------------------------------------------------

/// 解析 `WWW-Authenticate: Digest realm="...", nonce="...", qop="auth", ...`
fn parse_digest_challenge(header: &str) -> Option<DigestChallenge> {
    let rest = header.trim().strip_prefix("Digest ").or_else(|| {
        // 有些服务端大小写不同
        let lower = header.to_ascii_lowercase();
        let idx = lower.find("digest ")?;
        Some(&header[idx + 7..])
    })?;

    let mut realm = String::new();
    let mut nonce = String::new();
    let mut qop = None;
    let mut algorithm = "MD5".to_string();
    let mut opaque = None;

    for part in split_auth_params(rest) {
        let Some((k, v)) = part.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim().trim_matches('"').to_string();
        match k.as_str() {
            "realm" => realm = v,
            "nonce" => nonce = v,
            "qop" => qop = Some(v),
            "algorithm" => algorithm = v,
            "opaque" => opaque = Some(v),
            _ => {}
        }
    }

    if nonce.is_empty() {
        return None;
    }
    Some(DigestChallenge {
        realm,
        nonce,
        qop,
        algorithm,
        opaque,
    })
}

/// 按逗号切分认证参数，跳过引号内的逗号。
fn split_auth_params(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in s.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' if !in_quotes => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// 计算 Digest 响应头（RFC 2617 / RFC 7616，MD5 / MD5-sess，qop=auth）。
fn digest_response(
    ch: &DigestChallenge,
    user: &str,
    pass: &str,
    method: &str,
    uri: &str,
    nc: u32,
) -> String {
    let ha1 = md5_hex(format!("{user}:{}:{pass}", ch.realm));
    let ha2 = md5_hex(format!("{method}:{uri}"));

    let (response, qop_part, nc_part) = match ch.qop.as_deref() {
        Some(q) if q.split(',').any(|x| x.trim() == "auth") => {
            let cnonce = format!("{:08x}", nc.wrapping_mul(2654435761));
            let nc_str = format!("{nc:08x}");
            let resp = md5_hex(format!(
                "{ha1}:{}:{nc_str}:{cnonce}:auth:{ha2}",
                ch.nonce
            ));
            (
                resp,
                ", qop=auth".to_string(),
                format!(", nc={nc_str}, cnonce=\"{cnonce}\""),
            )
        }
        _ => (
            md5_hex(format!("{ha1}:{}:{ha2}", ch.nonce)),
            String::new(),
            String::new(),
        ),
    };

    let mut header = format!(
        "Digest username=\"{user}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\"{qop_part}{nc_part}",
        ch.realm, ch.nonce
    );
    if let Some(op) = &ch.opaque {
        header.push_str(&format!(", opaque=\"{op}\""));
    }
    if !ch.algorithm.is_empty() {
        header.push_str(&format!(", algorithm={}", ch.algorithm));
    }
    header
}

/// MD5 十六进制摘要。
///
/// Digest 认证规定用 MD5，这里自己实现是为了不引 `md-5` crate
/// （它的用途被限定在协议要求上，不涉及安全存储）。
fn md5_hex(input: String) -> String {
    let digest = md5(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 1321 的 MD5 实现。
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    // 填充：原长 + 0x80 + 若干 0 + 8 字节小端长度
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);

        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------- 同源判断（重定向时决定是否带认证头） ----------------

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn same_origin_identical() {
        assert!(same_origin(&u("http://192.0.2.10:5244/dav"), &u("http://192.0.2.10:5244/dav/115/x.mkv")));
    }

    #[test]
    fn same_origin_default_port_equivalence() {
        // `http://h` 与 `http://h:80` 是同一个源，不能因为写法不同就剥离认证头
        assert!(same_origin(&u("http://example.com/dav"), &u("http://example.com:80/dav/f")));
        assert!(same_origin(&u("https://example.com/dav"), &u("https://example.com:443/dav/f")));
    }

    #[test]
    fn same_origin_rejects_cdn_host() {
        // AList 把大文件 302 到 115 CDN —— 凭据绝不能跟过去
        assert!(!same_origin(
            &u("http://192.0.2.10:5244/dav"),
            &u("https://cdnfhnfile.115cdn.net/abc/x.mkv?t=1&k=2")
        ));
    }

    #[test]
    fn same_origin_rejects_scheme_and_port_change() {
        // 协议降级：https -> http 会让 Basic 凭据明文上网络
        assert!(!same_origin(&u("https://example.com/dav"), &u("http://example.com/dav/f")));
        // 同主机不同端口也是不同源
        assert!(!same_origin(&u("http://example.com:5244/dav"), &u("http://example.com:8080/dav/f")));
    }

    #[test]
    fn same_origin_subdomain_is_not_same() {
        // 子域名算不同主机，不能凭「看起来像一家」就发凭据
        assert!(!same_origin(&u("https://dav.example.com/"), &u("https://cdn.example.com/x")));
    }

    // ---------------- 路径 ----------------

    #[test]
    fn normalize_path_basics() {
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/a/b"), "/a/b");
        assert_eq!(normalize_path("/a/b/"), "/a/b");
        assert_eq!(normalize_path("a/b"), "a/b");
        assert_eq!(normalize_path("//a//b//"), "/a/b");
        assert_eq!(normalize_path("\\a\\b\\"), "/a/b");
    }

    #[test]
    fn file_name_of_works() {
        assert_eq!(file_name_of("/a/b/c.txt"), "c.txt");
        assert_eq!(file_name_of("/c.txt"), "c.txt");
        assert_eq!(file_name_of("/"), "");
    }

    #[test]
    fn href_absolute_url() {
        assert_eq!(
            href_to_rel_path("http://host:8080/dav/a.txt", "/dav"),
            Some("/a.txt".to_string())
        );
    }

    #[test]
    fn href_absolute_path() {
        assert_eq!(
            href_to_rel_path("/dav/a.txt", "/dav"),
            Some("/a.txt".to_string())
        );
    }

    #[test]
    fn href_root_itself() {
        assert_eq!(href_to_rel_path("/dav/", "/dav"), Some("/".to_string()));
        assert_eq!(href_to_rel_path("/dav", "/dav"), Some("/".to_string()));
    }

    #[test]
    fn href_percent_decoded_as_utf8() {
        // 中文文件名
        assert_eq!(
            href_to_rel_path("/dav/%E4%B8%AD%E6%96%87.txt", "/dav"),
            Some("/中文.txt".to_string())
        );
    }

    #[test]
    fn href_outside_base_is_rejected() {
        assert_eq!(href_to_rel_path("/other/a.txt", "/dav"), None);
    }

    #[test]
    fn href_with_query_is_trimmed() {
        assert_eq!(
            href_to_rel_path("/dav/a.txt?x=1", "/dav"),
            Some("/a.txt".to_string())
        );
    }

    #[test]
    fn href_empty_base_path() {
        // 挂在站点根
        assert_eq!(
            href_to_rel_path("/a.txt", ""),
            Some("/a.txt".to_string())
        );
    }

    // ---------------- multistatus 解析 ----------------

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/dav/</d:href>
    <d:propstat>
      <d:prop>
        <d:resourcetype><d:collection/></d:resourcetype>
        <d:getlastmodified>Mon, 12 Jan 2026 10:30:00 GMT</d:getlastmodified>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/E01.mp4</d:href>
    <d:propstat>
      <d:prop>
        <d:resourcetype/>
        <d:getcontentlength>1048576</d:getcontentlength>
        <d:getlastmodified>Tue, 13 Jan 2026 11:00:00 GMT</d:getlastmodified>
        <d:getetag>"abc123"</d:getetag>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/%E7%AC%AC%E4%B8%80%E9%9B%86/</d:href>
    <d:propstat>
      <d:prop>
        <d:resourcetype><d:collection/></d:resourcetype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn parse_multistatus_basic() {
        let entries = parse_multistatus(SAMPLE, "/dav").unwrap();
        assert_eq!(entries.len(), 3);

        let root = &entries[0];
        assert_eq!(root.path, "/");
        assert!(root.is_dir);
        assert_eq!(root.size, 0, "目录大小应为 0");

        let file = &entries[1];
        assert_eq!(file.path, "/E01.mp4");
        assert_eq!(file.name, "E01.mp4");
        assert!(!file.is_dir);
        assert_eq!(file.size, 1_048_576);
        assert_eq!(file.etag.as_deref(), Some("abc123"));
        assert!(file.mtime.is_some());
        assert!(file.ctime.is_some(), "缺 creationdate 时用 mtime 兜底");

        let dir = &entries[2];
        assert_eq!(dir.path, "/第一集");
        assert!(dir.is_dir, "href 结尾带 / 应判为目录");
    }

    #[test]
    fn parse_multistatus_dir_by_trailing_slash_only() {
        // 有些服务端不给 collection 元素，只靠 href 结尾的 /
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response>
          <d:href>/dav/sub/</d:href>
          <d:propstat><d:prop><d:resourcetype/></d:prop></d:propstat>
        </d:response></d:multistatus>"#;
        let entries = parse_multistatus(xml, "/dav").unwrap();
        assert!(entries[0].is_dir);
    }

    #[test]
    fn parse_multistatus_ignores_outside_base() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response>
          <d:href>/other/x.txt</d:href>
          <d:propstat><d:prop><d:getcontentlength>1</d:getcontentlength></d:prop></d:propstat>
        </d:response></d:multistatus>"#;
        let entries = parse_multistatus(xml, "/dav").unwrap();
        assert!(entries.is_empty(), "不在 base 下的 href 应被丢弃");
    }

    #[test]
    fn parse_multistatus_missing_size_defaults_zero() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response>
          <d:href>/dav/a.bin</d:href>
          <d:propstat><d:prop><d:resourcetype/></d:prop></d:propstat>
        </d:response></d:multistatus>"#;
        let entries = parse_multistatus(xml, "/dav").unwrap();
        assert_eq!(entries[0].size, 0);
        assert!(!entries[0].is_dir);
    }

    #[test]
    fn parse_multistatus_empty_is_ok() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"></d:multistatus>"#;
        assert!(parse_multistatus(xml, "/dav").unwrap().is_empty());
    }

    #[test]
    fn parse_multistatus_broken_xml_is_error() {
        // 标签未闭合 = 响应被截断，必须报错而不是返回残缺列表
        assert!(parse_multistatus("<d:multistatus><unclosed>", "/dav").is_err());
        // 语法上根本无法解析
        assert!(parse_multistatus("<<<not xml", "/dav").is_err());
        // 正常闭合的才放行
        assert!(parse_multistatus(
            r#"<d:multistatus xmlns:d="DAV:"></d:multistatus>"#,
            "/dav"
        )
        .is_ok());
    }

    #[test]
    fn parent_path() {
        let mk = |p: &str| DavEntry {
            path: p.to_string(),
            name: file_name_of(p),
            is_dir: false,
            size: 0,
            mtime: None,
            ctime: None,
            etag: None,
        };
        assert_eq!(mk("/a/b/c.txt").parent().as_deref(), Some("/a/b"));
        assert_eq!(mk("/a.txt").parent().as_deref(), Some("/"));
        assert_eq!(mk("/").parent(), None);
    }

    // ---------------- 日期解析 ----------------

    #[test]
    fn http_date_rfc1123() {
        let t = parse_http_date("Mon, 12 Jan 2026 10:30:00 GMT").unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        // 2026-01-12T10:30:00Z
        assert_eq!(secs, 1_768_213_800);
    }

    #[test]
    fn http_date_rfc850() {
        let t = parse_http_date("Monday, 12-Jan-26 10:30:00 GMT").unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_768_213_800);
    }

    #[test]
    fn http_date_asctime() {
        let t = parse_http_date("Mon Jan 12 10:30:00 2026").unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_768_213_800);
    }

    #[test]
    fn iso8601_utc() {
        let t = parse_iso8601("2026-01-12T10:30:00Z").unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_768_213_800);

        // 带小数秒
        let t2 = parse_iso8601("2026-01-12T10:30:00.123Z").unwrap();
        assert_eq!(t2.duration_since(UNIX_EPOCH).unwrap().as_secs(), secs);
    }

    #[test]
    fn epoch_day_zero() {
        // 算法自检：1970-01-01 必须是 0
        let t = ymd_hms_to_systemtime(1970, 1, 1, 0).unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 0);
    }

    #[test]
    fn leap_day_is_handled() {
        // 2024-02-29 存在
        let t = ymd_hms_to_systemtime(2024, 2, 29, 0).unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_709_164_800);
    }

    #[test]
    fn pre_epoch_dates_return_none_instead_of_overflowing() {
        // 真实踩到的：AList 对挂载根返回 `0001-01-01T00:00:00Z`，
        // 换算成秒是巨大负数，原实现 `UNIX_EPOCH - Duration` 直接 panic。
        assert!(ymd_hms_to_systemtime(1, 1, 1, 0).is_none());
        assert!(ymd_hms_to_systemtime(1601, 1, 1, 0).is_none(), "FILETIME 起点也早于纪元");
        assert!(ymd_hms_to_systemtime(1969, 12, 31, 86399).is_none(), "纪元前一秒");
        // 解析入口同样不能 panic
        assert!(parse_iso8601("0001-01-01T00:00:00Z").is_none());
        assert!(parse_http_date("Mon, 01 Jan 0001 00:00:00 GMT").is_none());
    }

    #[test]
    fn absurd_future_years_return_none_instead_of_overflowing() {
        // 脏数据里的超大年份会让 `UNIX_EPOCH + Duration` 溢出
        assert!(ymd_hms_to_systemtime(i64::MAX, 1, 1, 0).is_none());
        assert!(ymd_hms_to_systemtime(999_999_999, 1, 1, 0).is_none());
    }

    #[test]
    fn bad_dates_return_none() {
        assert!(parse_http_date("not a date").is_none());
        assert!(parse_http_date("Mon, 99 Xyz 2026 10:30:00 GMT").is_none());
        assert!(parse_iso8601("2026-01-12 10:30:00").is_none(), "缺 T");
        assert!(parse_iso8601("garbage").is_none());
    }

    // ---------------- Digest ----------------

    #[test]
    fn md5_known_vectors() {
        assert_eq!(md5_hex("".to_string()), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("a".to_string()), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(
            md5_hex("abc".to_string()),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            md5_hex("message digest".to_string()),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn md5_long_input() {
        // 跨多个 64 字节块
        let s = "a".repeat(1000);
        assert_eq!(
            md5_hex(s),
            "cabe45dcc9ae5b66ba86600cca6b8ba8"
        );
    }

    #[test]
    fn parse_digest_challenge_basic() {
        let h = r#"Digest realm="WebDAV", nonce="dcd98b7102dd2f0e", qop="auth,auth-int", algorithm=MD5, opaque="5ccc069c""#;
        let ch = parse_digest_challenge(h).unwrap();
        assert_eq!(ch.realm, "WebDAV");
        assert_eq!(ch.nonce, "dcd98b7102dd2f0e");
        assert_eq!(ch.qop.as_deref(), Some("auth,auth-int"));
        assert_eq!(ch.algorithm, "MD5");
        assert_eq!(ch.opaque.as_deref(), Some("5ccc069c"));
    }

    #[test]
    fn parse_digest_challenge_without_nonce_fails() {
        assert!(parse_digest_challenge(r#"Digest realm="x""#).is_none());
    }

    #[test]
    fn parse_digest_challenge_handles_comma_in_quotes() {
        let h = r#"Digest realm="a,b", nonce="n1""#;
        let ch = parse_digest_challenge(h).unwrap();
        assert_eq!(ch.realm, "a,b");
        assert_eq!(ch.nonce, "n1");
    }

    #[test]
    fn digest_response_header_shape() {
        let ch = DigestChallenge {
            realm: "testrealm@host.com".to_string(),
            nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".to_string(),
            qop: Some("auth".to_string()),
            algorithm: "MD5".to_string(),
            opaque: None,
        };
        let h = digest_response(&ch, "Mufasa", "Circle Of Life", "GET", "/dir/index.html", 1);
        assert!(h.starts_with("Digest username=\"Mufasa\""));
        assert!(h.contains("realm=\"testrealm@host.com\""));
        assert!(h.contains("uri=\"/dir/index.html\""));
        assert!(h.contains("qop=auth"));
        assert!(h.contains("nc=00000001"));
        assert!(h.contains("response=\""));
    }

    #[test]
    fn digest_response_no_qop() {
        let ch = DigestChallenge {
            realm: "r".to_string(),
            nonce: "n".to_string(),
            qop: None,
            algorithm: String::new(),
            opaque: None,
        };
        let h = digest_response(&ch, "u", "p", "GET", "/", 1);
        assert!(!h.contains("qop="), "无 qop 时不应带 qop 参数");
        assert!(h.contains("response=\""));
    }

    // ---------------- 错误分类 ----------------

    #[test]
    fn retryable_classification() {
        assert!(DavError::Timeout.retryable());
        assert!(DavError::Network("x".into()).retryable());
        assert!(DavError::Status { status: 503, message: String::new() }.retryable());
        assert!(DavError::Status { status: 429, message: String::new() }.retryable());
        assert!(!DavError::Unauthorized(401).retryable());
        assert!(!DavError::Forbidden.retryable());
        assert!(!DavError::NotFound("/x".into()).retryable());
        assert!(!DavError::Status { status: 400, message: String::new() }.retryable());
    }

    // ---------------- URL 拼装 ----------------

    #[test]
    fn build_url_keeps_slashes_and_encodes_segments() {
        let c = WebDavClient::new(
            "http://h:8080/dav/",
            Credentials::None,
            &LimitsConfig::default(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            1,
        )
        .unwrap();

        // 普通路径：斜杠必须保留
        assert_eq!(c.build_url("/a/b.txt").unwrap().as_str(), "http://h:8080/dav/a/b.txt");
        // 根
        assert_eq!(c.build_url("/").unwrap().as_str(), "http://h:8080/dav");
        // 中文按段编码
        assert_eq!(
            c.build_url("/第一集/E01.mp4").unwrap().as_str(),
            "http://h:8080/dav/%E7%AC%AC%E4%B8%80%E9%9B%86/E01.mp4"
        );
        // 空格编码
        assert_eq!(
            c.build_url("/a b.txt").unwrap().as_str(),
            "http://h:8080/dav/a%20b.txt"
        );
    }

    #[test]
    fn build_url_rejects_bad_scheme() {
        let r = WebDavClient::new(
            "ftp://h/x",
            Credentials::None,
            &LimitsConfig::default(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            1,
        );
        assert!(matches!(r, Err(DavError::BadUrl(_))));
    }

    #[test]
    fn base_url_normalization() {
        let c = WebDavClient::new(
            "http://h:8080/dav///?x=1#frag",
            Credentials::None,
            &LimitsConfig::default(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            1,
        )
        .unwrap();
        // 尾部斜杠、query、fragment 都被清掉
        assert_eq!(c.base_url(), "http://h:8080/dav");
    }

    #[test]
    fn credentials_from_config() {
        assert!(matches!(
            Credentials::from_config(AuthKind::Basic, "", ""),
            Credentials::None
        ));
        assert!(matches!(
            Credentials::from_config(AuthKind::None, "u", "p"),
            Credentials::None
        ));
        assert!(matches!(
            Credentials::from_config(AuthKind::Digest, "u", "p"),
            Credentials::Digest { .. }
        ));
    }
}
