//! 隔离验证：对真实 AList/115 CDN 发请求，确认风控协调器的默认参数够用。
//!
//! **不碰运行中的挂载服务**，用独立的 WebDavClient。
//! 验证三件事：
//! 1. 串行请求（协调器默认行为）能否稳定 206；
//! 2. 协调器在真实网络上是否会把后台压住；
//! 3. 前台读在有后台预取时是否仍然成功。
//!
//! 凭据从配置 + DPAPI 解出，**不打印**。

use std::sync::Arc;
use std::time::{Duration, Instant};

use webdav_mount::config::ConfigStore;
use webdav_mount::dpapi;
use webdav_mount::webdav::{Credentials, WebDavClient};

const PATH: &str = "/115/RUNNING MAN (2010)/Season 1/RUNNING MAN - S01E288 - 160228 七个汤匙特辑 - 20160228 - 720p.H264.mkv";

fn client() -> WebDavClient {
    let cfg = ConfigStore::new_default().load();
    let p = cfg.profiles.first().expect("应有 profile");
    let plain = dpapi::unprotect_password(&p.password_encrypted).expect("应能解密");
    let creds = Credentials::from_config(p.auth, &p.username, &plain);
    WebDavClient::new(
        p.url.trim(),
        creds,
        &p.limits,
        Duration::from_secs(10),
        Duration::from_secs(60),
        1,
    )
    .expect("建客户端")
}

#[test]
#[ignore = "需要真实 AList，只在排查时手动跑"]
fn serial_foreground_reads_all_succeed() {
    let c = client();
    let mut ok = 0;
    let mut fail = 0;
    let t = Instant::now();

    // 串行读 6 次，每次 1 MiB，间隔 300ms（模拟协调器的最小间隔）
    for i in 0..6u64 {
        let offset = i * 1024 * 1024 * 8;
        match c.read_range(PATH, offset, 1024 * 1024) {
            Ok(Some(d)) => {
                ok += 1;
                println!("  #{i} OK {} bytes", d.len());
            }
            Ok(None) => println!("  #{i} 不支持 Range"),
            Err(e) => {
                fail += 1;
                println!("  #{i} FAIL: {e}");
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    println!("串行 6 次：成功 {ok}，失败 {fail}，耗时 {:?}", t.elapsed());
    let snap = c.governor.snapshot();
    println!(
        "协调器：throttles={} cooldowns={} strikes={}",
        snap.throttles, snap.cooldowns, snap.strikes
    );
    assert!(ok >= 5, "串行请求应基本全部成功（实际 {ok}/6）");
}

#[test]
#[ignore = "需要真实 AList，只在排查时手动跑"]
fn foreground_succeeds_while_background_prefetches() {
    let c = Arc::new(client());
    let fg_ok = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fg_fail = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bg_ok = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bg_yield = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // 后台：2 个线程拼命预取（模拟旧行为的并发压力）
    let mut handles = Vec::new();
    for t in 0..2u64 {
        let c = c.clone();
        let bg_ok = bg_ok.clone();
        let bg_yield = bg_yield.clone();
        handles.push(std::thread::spawn(move || {
            let start = Instant::now();
            let mut i = 0u64;
            while start.elapsed() < Duration::from_secs(20) {
                let offset = (t * 100 + i) * 1024 * 1024 * 16;
                match c.read_range_bg(PATH, offset, 1024 * 1024) {
                    Ok(Some(_)) => {
                        bg_ok.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(None) => {}
                    Err(webdav_mount::webdav::DavError::Throttled) => {
                        bg_yield.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => {
                        println!("  后台失败：{e}");
                    }
                }
                i += 1;
            }
        }));
    }

    // 前台：同时持续读（模拟 mpv）
    let fg = {
        let c = c.clone();
        let fg_ok = fg_ok.clone();
        let fg_fail = fg_fail.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut i = 0u64;
            while start.elapsed() < Duration::from_secs(20) {
                let offset = i * 1024 * 1024 * 4;
                match c.read_range(PATH, offset, 1024 * 1024) {
                    Ok(Some(_)) => {
                        fg_ok.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        fg_fail.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        println!("  前台失败：{e}");
                    }
                }
                i += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };

    fg.join().unwrap();
    for h in handles {
        h.join().unwrap();
    }

    let fok = fg_ok.load(std::sync::atomic::Ordering::Relaxed);
    let ffail = fg_fail.load(std::sync::atomic::Ordering::Relaxed);
    let bok = bg_ok.load(std::sync::atomic::Ordering::Relaxed);
    let byield = bg_yield.load(std::sync::atomic::Ordering::Relaxed);
    let snap = c.governor.snapshot();

    println!("=== 结果 ===");
    println!("前台：成功 {fok}，失败 {ffail}");
    println!("后台：成功 {bok}，让路 {byield}");
    println!(
        "协调器：throttles={} cooldowns={} strikes={} bg_started_under_fg={}",
        snap.throttles, snap.cooldowns, snap.strikes, snap.bg_started_under_fg
    );

    assert_eq!(
        snap.bg_started_under_fg, 0,
        "前台在途时后台绝不能发起新请求"
    );
    assert!(
        ffail == 0 || fok > ffail * 5,
        "前台读应基本全部成功（成功 {fok}，失败 {ffail}）"
    );
}
