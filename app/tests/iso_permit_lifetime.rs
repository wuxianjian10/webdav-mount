//! 隔离验证：并发闸门与协调器许可必须**覆盖 body 传输阶段**。
//!
//! ## 修的什么缺陷
//!
//! 旧实现里 `acquire_fg/acquire_bg` 和 `gate.acquire()` 在 `send_follow`
//! 返回（只拿到**响应头**）时就 drop 了，body 是之后用 `ThrottledReader` 读的。
//! 两个后果：
//!
//! 1. `max_concurrent` 实际不限制并发传输——16 MiB 块传输期间名额已归还；
//! 2. 传输期间 `fg_inflight == 0`，后台预取会在前台传输中插队，
//!    「前台优先」在最关键的传输阶段失效。
//!
//! 这里用「响应头立刻返回、body 慢 400ms」的 mock server 复现：
//! 服务端侧统计**同时处于 body 传输阶段**的连接数峰值，必须等于闸门上限。
//!
//! 不挂载、不碰运行中的服务。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use webdav_mount::config::LimitsConfig;
use webdav_mount::webdav::{Credentials, DavError, WebDavClient};

const BODY_LEN: usize = 262_144;

/// 起一个「响应头立刻给、body 延迟 `delay`」的 mock server。
/// 返回 (地址, body 阶段并发峰值)。
fn mock_slow_body(delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let peak = Arc::new(AtomicUsize::new(0));
    let cur = Arc::new(AtomicUsize::new(0));

    let peak2 = peak.clone();
    let cur2 = cur.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let peak = peak2.clone();
            let cur = cur2.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Type: application/octet-stream\r\n\
                     Content-Length: {BODY_LEN}\r\n\
                     Content-Range: bytes 0-{}/{}\r\n\
                     Connection: close\r\n\r\n",
                    BODY_LEN - 1,
                    BODY_LEN * 4
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.flush();

                // —— 从这里开始算「body 传输阶段」——
                let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(delay);
                let _ = s.write_all(&vec![0u8; BODY_LEN]);
                let _ = s.flush();
                cur.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    (format!("http://{addr}/dav"), peak)
}

fn client(url: &str, max_concurrent: u32) -> WebDavClient {
    WebDavClient::new(
        url,
        Credentials::None,
        &LimitsConfig {
            max_concurrent,
            ..Default::default()
        },
        Duration::from_secs(5),
        Duration::from_secs(20),
        1,
    )
    .expect("建客户端")
}

#[test]
fn gate_permit_covers_body_transfer() {
    let (url, peak) = mock_slow_body(Duration::from_millis(400));
    let c = Arc::new(client(&url, 1));

    // 第一个前台读：headers 立刻到，body 要 400ms
    let c1 = c.clone();
    let h1 = std::thread::spawn(move || c1.read_range("/x.mkv", 0, BODY_LEN as u64));

    // 等它进入 body 阶段（响应头已到、许可**不应**已归还）
    std::thread::sleep(Duration::from_millis(150));
    let snap = c.governor.snapshot();
    println!(
        "body 传输中：fg_inflight={} 闸门剩余名额={}",
        snap.fg_inflight,
        c.gate.available()
    );
    assert_eq!(
        snap.fg_inflight, 1,
        "body 传输期间前台许可必须仍然持有（旧实现此刻已归还）"
    );
    assert_eq!(
        c.gate.available(),
        0,
        "body 传输期间并发闸门名额必须被占用（旧实现此刻已归还）"
    );

    // 再发两个前台读：必须排在闸门后面，不能与第一个并行传输
    let mut handles = vec![h1];
    for _ in 0..2 {
        let c = c.clone();
        handles.push(std::thread::spawn(move || {
            c.read_range("/x.mkv", 0, BODY_LEN as u64)
        }));
    }

    for h in handles {
        let r = h.join().unwrap().expect("读应成功");
        assert_eq!(r.map(|v| v.len()).unwrap_or(0), BODY_LEN);
    }

    let p = peak.load(Ordering::SeqCst);
    println!("body 阶段并发峰值 = {p}（闸门上限 1）");
    assert_eq!(
        p, 1,
        "并发闸门必须覆盖 body 传输阶段：峰值应等于上限 1，实际 {p}"
    );
    assert_eq!(
        c.governor.snapshot().bg_started_under_fg,
        0,
        "前台在途时后台绝不能发起新请求"
    );
    assert_eq!(c.governor.snapshot().fg_inflight, 0, "全部许可应归还");
}

#[test]
fn background_yields_while_foreground_body_in_flight() {
    let (url, peak) = mock_slow_body(Duration::from_millis(400));
    // 闸门给 2 个名额：若「前台优先」在 body 阶段失效，
    // 后台会拿到第 2 个名额并行传输，服务端峰值就会变成 2。
    let c = Arc::new(client(&url, 2));

    let c1 = c.clone();
    let h1 = std::thread::spawn(move || c1.read_range("/x.mkv", 0, BODY_LEN as u64));
    std::thread::sleep(Duration::from_millis(150));

    // 前台 body 还在传输：后台必须让路
    let t = std::time::Instant::now();
    let bg = c.read_range_bg("/x.mkv", 0, BODY_LEN as u64);
    let waited = t.elapsed();
    println!(
        "后台等待 {waited:?} 后返回（让路={}）",
        matches!(bg, Err(DavError::Throttled))
    );

    // 让路窗口 2 秒，前台 400ms 就结束：后台要么让路、要么等前台结束后才发。
    // 两种都合法，但**绝不能与前台 body 并行**。
    match bg {
        Err(DavError::Throttled) | Ok(_) => {}
        Err(e) => panic!("后台只应让路或成功，却拿到其它错误：{e}"),
    }

    h1.join().unwrap().expect("前台读应成功");

    let p = peak.load(Ordering::SeqCst);
    println!("前台 + 后台同时请求时，body 阶段并发峰值 = {p}");
    assert_eq!(
        p, 1,
        "后台预取不能在前台 body 传输期间插队（峰值应恒为 1，实际 {p}）"
    );
    assert_eq!(
        c.governor.snapshot().bg_started_under_fg,
        0,
        "前台在途时后台绝不能发起新请求"
    );
}
