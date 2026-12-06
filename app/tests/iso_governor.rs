//! 隔离验证：风控协调器在真实并发下的行为。
//!
//! 不挂载、不碰运行中的服务，只验证 governor 本身的三个承诺：
//! 1. 撞到风控后**全局**冷却（不是各请求各自退避）；
//! 2. 前台读在途时，后台预取**不发起新请求**；
//! 3. 前台读永远优先，不会被后台饿死。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use webdav_mount::governor::{Governor, GovernorConfig};

fn gov() -> Arc<Governor> {
    Arc::new(Governor::new(GovernorConfig {
        base_cooldown: Duration::from_millis(150),
        max_cooldown: Duration::from_millis(1200),
        max_bg_inflight: 2,
        recover_after_ok: 4,
        min_gap: Duration::ZERO,
        ..Default::default()
    }))
}

#[test]
fn background_never_starts_while_foreground_inflight() {
    let g = gov();

    // 前台持续读 1.5 秒
    let fg = {
        let g = g.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let mut n = 0u64;
            while t.elapsed() < Duration::from_millis(1500) {
                let _p = g.acquire_fg();
                n += 1;
                std::thread::sleep(Duration::from_millis(3));
            }
            n
        })
    };

    // 后台同时拼命想预取
    let bg = {
        let g = g.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let mut yielded = 0u64;
            let mut got = 0u64;
            while t.elapsed() < Duration::from_millis(1500) {
                match g.acquire_bg(Duration::from_millis(40)) {
                    Some(_p) => {
                        got += 1;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    None => yielded += 1,
                }
            }
            (got, yielded)
        })
    };

    let fg_n = fg.join().unwrap();
    let (bg_got, bg_yield) = bg.join().unwrap();
    let snap = g.snapshot();

    println!(
        "前台读 {fg_n} 次；后台拿到许可 {bg_got} 次、让路 {bg_yield} 次；\
         前台在途时后台新发起 {} 次（协调器内部统计）",
        snap.bg_started_under_fg
    );

    // 用协调器**内部**的计数，而不是外部快照比对：
    // 外部先快照再取许可之间，前台可能已经释放许可，会误判。
    assert_eq!(
        snap.bg_started_under_fg, 0,
        "前台在途时后台绝不能发起新请求"
    );
    assert!(fg_n > 50, "前台读不应被后台饿死（实际 {fg_n} 次）");
    assert!(bg_yield > 0, "前台持续读时后台应该让路");
}

#[test]
fn throttle_stops_all_background_immediately() {
    let g = gov();
    // 先让后台跑起来
    let _a = g.acquire_bg(Duration::from_millis(50)).expect("健康时应能拿到");
    drop(_a);

    // 撞风控
    g.report(true);
    assert!(g.is_cooling());

    // 即使给足 5 秒等待窗口，冷却期也必须**立刻**放弃：
    // 等到冷却结束再打上去，冷却就白费了。
    let t = Instant::now();
    let got = g.acquire_bg(Duration::from_secs(5));
    assert!(got.is_none(), "冷却期后台必须完全让路");
    assert!(
        t.elapsed() < Duration::from_millis(50),
        "冷却期后台应立即放弃，不该死等（实际 {:?}）",
        t.elapsed()
    );
}

#[test]
fn foreground_survives_repeated_throttle() {
    let g = gov();
    // 连续撞 5 次风控：冷却会翻倍到上限
    for _ in 0..5 {
        g.report(true);
    }
    let snap = g.snapshot();
    println!("连续 5 次风控后：strikes={} cooling={}ms", snap.strikes, snap.cooling_ms);
    assert!(snap.cooling_ms <= 1200, "冷却必须有上限");

    // 前台仍然必须能拿到许可（等冷却结束）
    let t = Instant::now();
    let _p = g.acquire_fg();
    let waited = t.elapsed();
    println!("前台等待 {waited:?} 后拿到许可");
    assert!(waited < Duration::from_millis(1500), "前台等待不能超过冷却上限");
}

#[test]
fn prefetch_quota_recovers_after_sustained_success() {
    let g = gov();
    g.report(true);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(g.snapshot().bg_limit, 1, "撞风控后压到 1");

    // 持续成功
    for _ in 0..(4 * 8) {
        g.report(false);
    }
    assert_eq!(g.snapshot().strikes, 0, "持续成功后 strikes 归零");
    assert_eq!(g.snapshot().bg_limit, 2, "恢复后回到配置配额");
}

#[test]
fn many_background_threads_still_respect_quota() {
    let g = gov();
    let peak = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let g = g.clone();
        let peak = peak.clone();
        handles.push(std::thread::spawn(move || {
            let t = Instant::now();
            while t.elapsed() < Duration::from_millis(600) {
                if let Some(_p) = g.acquire_bg(Duration::from_millis(30)) {
                    let n = g.snapshot().bg_inflight as u64;
                    peak.fetch_max(n, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let p = peak.load(Ordering::Relaxed);
    println!("8 个后台线程并发，峰值在途 = {p}");
    assert!(p <= 2, "后台在途数不得超过配额（实际 {p}）");
    assert_eq!(g.snapshot().bg_inflight, 0, "全部归还");
}

#[test]
fn foreground_never_blocked_by_background_saturation() {
    let g = gov();
    // 后台把配额占满
    let _b1 = g.acquire_bg(Duration::from_millis(50)).expect("占满配额");
    let _b2 = g.acquire_bg(Duration::from_millis(50)).expect("占满配额");

    // 前台必须立刻拿到，不能等后台
    let t = Instant::now();
    let _fg = g.acquire_fg();
    let waited = t.elapsed();
    println!("后台占满配额时，前台等待 {waited:?}");
    assert!(
        waited < Duration::from_millis(50),
        "前台不能被后台配额阻塞（实际 {waited:?}）"
    );
}

#[test]
fn min_gap_paces_requests_without_starving() {
    let g = Arc::new(Governor::new(GovernorConfig {
        min_gap: Duration::from_millis(40),
        ..Default::default()
    }));

    let t = Instant::now();
    for _ in 0..5 {
        let _p = g.acquire_fg();
    }
    let took = t.elapsed();
    println!("5 次请求最小间隔 40ms，总耗时 {took:?}");
    assert!(
        took >= Duration::from_millis(150),
        "最小间隔应生效（实际 {took:?}）"
    );
    assert!(
        took < Duration::from_millis(600),
        "最小间隔不该把吞吐压死（实际 {took:?}）"
    );
}
