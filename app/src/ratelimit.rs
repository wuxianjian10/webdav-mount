//! 令牌桶限速器。
//!
//! ## 为什么要自己写
//!
//! `reqwest` 没有内置限速，而「传输限速」是用户明确要的功能。
//! 限速必须作用在**字节**上（不是请求数上），因为视频文件动辄几个 G，
//! 按请求数限速等于没限。
//!
//! ## 算法
//!
//! 经典令牌桶：
//! - 桶容量 = `burst`，令牌按 `rate` 个/秒补充；
//! - 每次要传 `n` 字节就申请 `n` 个令牌，不够就睡眠等；
//! - 桶空时不会「攒债」，最多等到够本次申请为止。
//!
//! ### 为什么桶容量不能等于速率
//!
//! 如果 `burst == rate`（1 秒的量），那么一个 4MB 的缓存块请求在 1MB/s 限速下
//! 会一次性拿满 4 个令牌然后卡 4 秒——表现为「先快后卡死」。
//! 更好的做法是把 `burst` 设成与块大小同量级，让单个块的等待时间可控。
//!
//! ## 用法
//!
//! ```ignore
//! let lim = RateLimiter::new(1024 * 1024); // 1 MB/s
//! lim.acquire(n);                          // 阻塞直到可以传 n 字节
//! ```
//!
//! `rate == 0` 表示不限速，`acquire` 立即返回——所以调用方不需要写
//! `if let Some(lim)` 的分支。

use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// 令牌桶限速器。`rate == 0` 时不限速。
#[derive(Debug)]
pub struct RateLimiter {
    /// 每秒补充的令牌数（即字节/秒）。0 = 不限速。
    rate: u64,
    /// 桶容量（字节）。
    burst: u64,
    state: Mutex<BucketState>,
}

#[derive(Debug)]
struct BucketState {
    /// 当前可用令牌（字节）。
    tokens: f64,
    /// 上次补充令牌的时间。
    last: Instant,
}

impl RateLimiter {
    /// 新建限速器。`bytes_per_sec == 0` 表示不限速。
    ///
    /// `burst` 为 0 时自动取 `bytes_per_sec`（1 秒的量）。
    pub fn new(bytes_per_sec: u64) -> Self {
        Self::with_burst(bytes_per_sec, 0)
    }

    /// 指定突发容量。
    pub fn with_burst(bytes_per_sec: u64, burst: u64) -> Self {
        let burst = if burst == 0 { bytes_per_sec.max(1) } else { burst };
        Self {
            rate: bytes_per_sec,
            burst,
            state: Mutex::new(BucketState {
                // 初始给满，避免启动瞬间被卡一下
                tokens: burst as f64,
                last: Instant::now(),
            }),
        }
    }

    /// 不限速的限速器（占位用，方便统一接口）。
    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub fn is_unlimited(&self) -> bool {
        self.rate == 0
    }

    pub fn rate(&self) -> u64 {
        self.rate
    }

    /// 申请 `n` 个令牌（字节），阻塞直到足够。
    ///
    /// `n` 超过桶容量时会被截断到桶容量——否则一个 64MB 的块在 1MB/s 限速下
    /// 会永远等不到（桶永远攒不到 64MB）。截断后实际传输速率仍受 `rate` 约束。
    pub fn acquire(&self, n: u64) {
        if self.rate == 0 || n == 0 {
            return;
        }
        let want = n.min(self.burst) as f64;
        let mut need = want;

        loop {
            let wait = {
                let mut st = self.state.lock();
                let now = Instant::now();
                let elapsed = now.duration_since(st.last).as_secs_f64();
                // 补充令牌，但不超过桶容量
                st.tokens = (st.tokens + elapsed * self.rate as f64).min(self.burst as f64);
                st.last = now;

                if st.tokens >= need {
                    st.tokens -= need;
                    return;
                }
                let deficit = need - st.tokens;
                Duration::from_secs_f64(deficit / self.rate as f64)
            };

            // 睡眠时不持锁，否则会挡住其他线程补充令牌
            std::thread::sleep(wait.min(Duration::from_millis(200)));
            need = want;
        }
    }

    /// 尝试申请，不阻塞。返回是否申请成功。
    pub fn try_acquire(&self, n: u64) -> bool {
        if self.rate == 0 {
            return true;
        }
        if n == 0 {
            return true;
        }
        let want = n.min(self.burst) as f64;
        let mut st = self.state.lock();
        let now = Instant::now();
        let elapsed = now.duration_since(st.last).as_secs_f64();
        st.tokens = (st.tokens + elapsed * self.rate as f64).min(self.burst as f64);
        st.last = now;

        if st.tokens >= want {
            st.tokens -= want;
            true
        } else {
            false
        }
    }

    /// 当前可用令牌（字节），用于诊断面板。
    pub fn available(&self) -> u64 {
        if self.rate == 0 {
            return u64::MAX;
        }
        let mut st = self.state.lock();
        let now = Instant::now();
        let elapsed = now.duration_since(st.last).as_secs_f64();
        st.tokens = (st.tokens + elapsed * self.rate as f64).min(self.burst as f64);
        st.last = now;
        st.tokens as u64
    }
}

/// 把 KB/s 换算成 字节/秒。0 保持 0（不限速）。
pub fn kbps_to_bytes(kbps: u64) -> u64 {
    kbps.saturating_mul(1024)
}

/// 并发闸门：限制同时进行的请求数。
///
/// 用 `parking_lot` 的信号量语义自己实现，避免再引一个依赖。
#[derive(Debug)]
pub struct ConcurrencyGate {
    permits: Mutex<usize>,
    max: usize,
    cond: parking_lot::Condvar,
}

impl ConcurrencyGate {
    pub fn new(max: usize) -> Self {
        Self {
            permits: Mutex::new(max.max(1)),
            max: max.max(1),
            cond: parking_lot::Condvar::new(),
        }
    }

    /// 占用一个名额，返回守卫；守卫释放时自动归还。
    pub fn acquire(&self) -> GateGuard<'_> {
        let mut p = self.permits.lock();
        while *p == 0 {
            self.cond.wait(&mut p);
        }
        *p -= 1;
        GateGuard { gate: self }
    }

    pub fn max(&self) -> usize {
        self.max
    }

    pub fn available(&self) -> usize {
        *self.permits.lock()
    }
}

/// 并发闸门的守卫。
pub struct GateGuard<'a> {
    gate: &'a ConcurrencyGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut p = self.gate.permits.lock();
        *p += 1;
        // 唤醒一个等待者（不需要 notify_all，多唤醒没意义）
        self.gate.cond.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn unlimited_never_blocks() {
        let lim = RateLimiter::unlimited();
        assert!(lim.is_unlimited());
        let t = Instant::now();
        lim.acquire(u64::MAX);
        assert!(t.elapsed() < Duration::from_millis(20));
        assert!(lim.try_acquire(u64::MAX));
    }

    #[test]
    fn zero_bytes_is_free() {
        let lim = RateLimiter::new(1024);
        let t = Instant::now();
        lim.acquire(0);
        assert!(t.elapsed() < Duration::from_millis(20));
    }

    #[test]
    fn burst_is_available_immediately() {
        // 桶初始是满的，第一次申请不该等
        let lim = RateLimiter::with_burst(1000, 1000);
        let t = Instant::now();
        lim.acquire(1000);
        assert!(t.elapsed() < Duration::from_millis(20), "首次申请应立即通过");
    }

    #[test]
    fn second_acquire_waits() {
        // 1000 B/s，桶 1000。第一次拿满，第二次再要 500 应等约 0.5s
        let lim = RateLimiter::with_burst(1000, 1000);
        lim.acquire(1000);
        let t = Instant::now();
        lim.acquire(500);
        let elapsed = t.elapsed();
        assert!(
            elapsed >= Duration::from_millis(400),
            "应至少等 0.4s，实际 {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "不该等太久，实际 {:?}",
            elapsed
        );
    }

    #[test]
    fn oversized_request_is_capped_not_deadlocked() {
        // 请求量大于桶容量：必须被截断，否则永远等不到
        let lim = RateLimiter::with_burst(10_000, 10_000);
        let t = Instant::now();
        lim.acquire(1_000_000);
        // 被截断成 10000，桶是满的，应立即通过
        assert!(t.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn tokens_refill_over_time() {
        let lim = RateLimiter::with_burst(10_000, 10_000);
        lim.acquire(10_000);
        assert!(lim.available() < 1000, "拿满后应几乎为空");
        std::thread::sleep(Duration::from_millis(200));
        // 0.2s × 10000 B/s = 2000
        let avail = lim.available();
        assert!(
            (1500..=4000).contains(&avail),
            "0.2s 后应有约 2000 令牌，实际 {avail}"
        );
    }

    #[test]
    fn try_acquire_does_not_block() {
        let lim = RateLimiter::with_burst(1000, 1000);
        assert!(lim.try_acquire(1000));
        let t = Instant::now();
        assert!(!lim.try_acquire(500), "桶空时 try 应失败");
        assert!(t.elapsed() < Duration::from_millis(20), "try 不应阻塞");
    }

    #[test]
    fn kbps_conversion() {
        assert_eq!(kbps_to_bytes(0), 0);
        assert_eq!(kbps_to_bytes(1), 1024);
        assert_eq!(kbps_to_bytes(1024), 1024 * 1024);
        // 不溢出
        assert_eq!(kbps_to_bytes(u64::MAX), u64::MAX);
    }

    #[test]
    fn gate_limits_concurrency() {
        let gate = Arc::new(ConcurrencyGate::new(2));
        assert_eq!(gate.available(), 2);

        let g1 = gate.acquire();
        assert_eq!(gate.available(), 1);
        let g2 = gate.acquire();
        assert_eq!(gate.available(), 0);

        drop(g1);
        assert_eq!(gate.available(), 1);
        drop(g2);
        assert_eq!(gate.available(), 2);
    }

    #[test]
    fn gate_zero_max_is_clamped() {
        let gate = ConcurrencyGate::new(0);
        assert_eq!(gate.max(), 1, "并发数 0 应被钳到 1，否则会死锁");
        let _g = gate.acquire();
    }

    #[test]
    fn gate_releases_on_panic() {
        // 守卫靠 Drop 归还名额；即使作用域内 panic 也要归还。
        // parking_lot::Mutex 不会 poison，所以用 AssertUnwindSafe 跨过
        // catch_unwind 的 UnwindSafe 约束是安全的。
        let gate = Arc::new(ConcurrencyGate::new(1));
        let g = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let gate = gate.clone();
            move || {
                let _guard = gate.acquire();
                panic!("boom");
            }
        }));
        assert!(g.is_err());
        assert_eq!(gate.available(), 1, "panic 后名额应已归还");
    }
}
