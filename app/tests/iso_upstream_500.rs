//! 隔离验证：上游 5xx 时必须**快速失败**，且日志里要带上远端的真实原因。
//!
//! 背景（实测 2026-12-06）：AList 向 115 要直链时被阿里云 WAF 拦（405 拦截页），
//! WebDAV 层只能吐一个 21 字节的裸 500。旧实现把 5xx 当风控处理：
//! 4 次尝试 × 指数冷却（最长 30s），单次读实测 **95 秒**——这就是「播放一卡一卡」。
//!
//! 这里用本地 mock server 复现，断言三件事：
//! 1. 单次读耗时很短（不是 95 秒）；
//! 2. 只发有限个请求（不是 4 次 + 长冷却）；
//! 3. 响应体里的原因被摘要出来（AList JSON / WAF 拦截页）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use webdav_mount::config::LimitsConfig;
use webdav_mount::governor::GovernorConfig;
use webdav_mount::webdav::{summarize_upstream_body, Credentials, WebDavClient};

/// 起一个「所有请求都回 500」的 mock server，返回 (地址, 请求计数)。
fn mock_500(body: &'static str) -> (String, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicU32::new(0));
    let hits2 = hits.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            hits2.fetch_add(1, Ordering::Relaxed);
            // 读掉请求头（读到空行为止），避免对端写阻塞
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });

    (format!("http://{addr}/dav"), hits)
}

fn client(url: &str) -> WebDavClient {
    WebDavClient::new(
        url,
        Credentials::None,
        &LimitsConfig::default(),
        Duration::from_secs(5),
        Duration::from_secs(10),
        1,
    )
    .expect("建客户端")
}

// ---------------------------------------------------------------------------
// 响应体摘要
// ---------------------------------------------------------------------------

#[test]
fn alist_json_message_is_extracted() {
    let raw = r#"{"code":500,"message":"failed link: failed get link: <!doctype html>...","data":null}"#;
    let s = summarize_upstream_body(raw);
    assert!(s.starts_with("failed link:"), "应抽出 message，实际：{s}");
    assert!(!s.contains("\"code\""), "不应保留 JSON 外壳");
}

#[test]
fn aliyun_waf_page_is_named() {
    let raw = r#"<!doctype html><html lang="zh-cn"><meta name="data-spm"content="a3c0e"><title>405</title><img src="https://errors.aliyun.com/images/x.png">"#;
    let s = summarize_upstream_body(raw);
    assert!(
        s.contains("阿里云 WAF 拦截页"),
        "拦截页必须点名，否则日志里只有天书：{s}"
    );
}

#[test]
fn empty_body_is_reported_not_blank() {
    assert_eq!(summarize_upstream_body(""), "（响应体为空）");
    assert_eq!(summarize_upstream_body("   \n\t "), "（响应体为空）");
}

#[test]
fn multiline_body_is_flattened() {
    let s = summarize_upstream_body("line1\nline2\r\nline3");
    assert!(!s.contains('\n'), "摘要必须是一行：{s}");
    assert!(s.contains("line1") && s.contains("line3"));
}

#[test]
fn long_body_is_clipped_without_splitting_utf8() {
    // 全中文，300 字符上限；按字节切会 panic
    let raw = "错".repeat(1000);
    let s = summarize_upstream_body(&raw);
    assert!(s.chars().count() <= 301, "应被截断：{}", s.chars().count());
    assert!(s.ends_with('…'));
}

// ---------------------------------------------------------------------------
// 5xx 快速失败
// ---------------------------------------------------------------------------

#[test]
fn upstream_500_fails_fast_instead_of_hanging() {
    let (url, hits) = mock_500("Internal Server Error");
    let c = client(&url);

    let t = Instant::now();
    let r = c.read_range("/x.mkv", 0, 131072);
    let elapsed = t.elapsed();

    assert!(r.is_err(), "500 必须返回错误");
    println!("单次读耗时 {:?}，共发 {} 个请求", elapsed, hits.load(Ordering::Relaxed));

    assert!(
        elapsed < Duration::from_secs(5),
        "上游 5xx 必须快速失败，不能像旧实现那样拖 95 秒（实际 {elapsed:?}）"
    );
    assert!(
        hits.load(Ordering::Relaxed) <= 3,
        "5xx 不该反复重试（实际 {} 次）",
        hits.load(Ordering::Relaxed)
    );
}

#[test]
fn upstream_500_is_not_treated_as_throttle() {
    let (url, _hits) = mock_500("Internal Server Error");
    let c = client(&url);

    let _ = c.read_range("/x.mkv", 0, 131072);
    let snap = c.governor.snapshot();

    println!(
        "throttles={} cooldowns={} upstream_errors={} upstream_fails={}",
        snap.throttles, snap.cooldowns, snap.upstream_errors, snap.upstream_fails
    );

    assert_eq!(
        snap.cooldowns, 0,
        "5xx 是远端故障，不该进风控冷却——冷却会拖死前台读"
    );
    assert!(snap.upstream_errors >= 1, "应记为上游故障");
    assert!(snap.upstream_fails >= 1);
}

#[test]
fn background_prefetch_stops_when_upstream_is_down() {
    let (url, _hits) = mock_500("Internal Server Error");
    let c = client(&url);

    // 连续两次上游故障 → 后台预取必须完全停掉
    let _ = c.read_range("/x.mkv", 0, 131072);
    let _ = c.read_range("/x.mkv", 0, 131072);

    assert!(c.governor.upstream_down(), "连续 5xx 应判定上游故障");
    assert_eq!(
        c.governor.snapshot().bg_limit,
        0,
        "上游挂着时预取纯属浪费，还要加重远端负担"
    );
}

#[test]
fn error_message_carries_upstream_reason() {
    let (url, _hits) = mock_500("failed link: failed get link: 405");
    let c = client(&url);

    let err = c.read_range("/x.mkv", 0, 131072).expect_err("应失败");
    let msg = err.to_string();
    println!("错误消息：{msg}");
    assert!(
        msg.contains("failed link"),
        "错误里必须带上远端说的那句话，否则没法判断哪一层坏了：{msg}"
    );
}

#[test]
fn governor_recovers_after_upstream_heals() {
    // 直接测协调器：上游故障后一次成功就应清零
    let g = webdav_mount::governor::Governor::new(GovernorConfig::default());
    g.report_upstream_error("boom");
    g.report_upstream_error("boom");
    assert!(g.upstream_down());
    g.report(false);
    assert!(!g.upstream_down(), "一次成功就应判定恢复");
    assert_eq!(g.upstream_fails(), 0);
}
