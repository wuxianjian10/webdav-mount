//! 全局风控协调器（governor）。
//!
//! ## 为什么需要它
//!
//! 实测（AList + 115 CDN，2026-12-06）：同一个文件、同一个 Range，
//! **换一条连接就成功**，而并发一高就返回 403 / 500。这说明失败不是路径或
//! 代码错误，而是 CDN 的并发风控。
//!
//! 旧实现有三个叠加问题：
//!
//! 1. 前台读、顺序预取（2 线程）、点播列表预取（2 个整文件）**共用**一个
//!    `max_concurrent` 闸门，闸门只限制「同时几个请求」，不限制「谁先发」。
//!    后台预取满速拉 1.7 GB 时，前台读被挤在后面，且一起把 CDN 打到风控。
//! 2. **前台读对 HTTP 500 / 429 完全不重试**——只有 403 有退避。
//!    一旦撞上风控就读失败直接抛给播放器，表现就是「播放一卡一卡」。
//! 3. 没有任何「撞到风控就全局降速」的机制。单个请求各自退避，
//!    其余请求继续猛打，风控只会越来越严。
//!
//! ## 三个机制
//!
//! | 机制 | 作用 |
//! |---|---|
//! | 全局冷却 | 任何请求撞到 **403/429** → 所有请求一起停，指数退避（1s→2s→…→30s） |
//! | 前台优先 | 前台读在途时，后台预取**不发起新请求**；冷却期后台完全让路 |
//! | 自适应配额 | 撞过风控后后台并发降到 1，连续成功 N 次才逐步恢复 |
//! | 上游故障 | **5xx 不冷却**（远端自己坏了，退避无意义），只停后台预取并定期试探 |
//!
//! 关键点是**宁可让预取慢，不可让前台失败**：预取是优化，前台读是用户正在等的。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// 请求优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// 前台读：用户在等（播放器、编辑器）。冷却期结束后总是放行。
    Foreground,
    /// 后台预取：可让路。冷却期、前台在途、后台配额满时一律不发起。
    Background,
}

/// 协调器配置。
#[derive(Debug, Clone)]
pub struct GovernorConfig {
    /// 总开关。关闭后 coordinator 退化成「什么都不管」，与旧行为一致。
    pub enabled: bool,

    /// 首次撞风控的冷却时长。之后每次翻倍。
    pub base_cooldown: Duration,

    /// 冷却时长上限。太高会让播放器等太久。
    pub max_cooldown: Duration,

    /// 后台预取的最大并发。撞过风控后会被压到 1。
    pub max_bg_inflight: usize,

    /// 连续成功多少次才把风控计数减一（逐步恢复）。
    pub recover_after_ok: u32,

    /// 任意两次请求之间的最小间隔。0 表示不限。
    ///
    /// 用来打散突发——CDN 风控往往按「单位时间请求数」判定，
    /// 而不只是并发数。
    pub min_gap: Duration,

    /// 上游连续故障后，隔多久放行**一个**后台试探请求。
    ///
    /// 没有它预取会永久停摆：`upstream_fails` 只能在请求成功时清零，
    /// 而后台配额为 0 时没人发请求，也就没有成功来复位——形成死锁。
    pub upstream_probe_after: Duration,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_cooldown: Duration::from_millis(1000),
            max_cooldown: Duration::from_secs(30),
            // 1 而不是 2：实测 3 并发就触发 115 风控，后台压到 1 最安全。
            // 吞吐损失由「前台不再失败」补偿——预取慢一点没人察觉，
            // 播放卡顿用户立刻就骂。
            max_bg_inflight: 1,
            recover_after_ok: 24,
            min_gap: Duration::ZERO,
            // 60 秒：远端故障通常几分钟内自愈；试探太频繁会加重它负担，
            // 太稀疏会让预取停摆太久（下一集开播时才重新预取就来不及了）。
            upstream_probe_after: Duration::from_secs(60),
        }
    }
}

#[derive(Debug)]
struct GovState {
    /// 冷却截止时刻。`None` 表示没在冷却。
    cooldown_until: Option<Instant>,
    /// 连续撞风控的次数（决定退避倍数）。
    strikes: u32,
    /// 连续成功次数。
    ok_streak: u32,
    /// 在途前台请求数。
    fg_inflight: usize,
    /// 在途后台请求数。
    bg_inflight: usize,
    /// 上一次发起请求的时刻（用于最小间隔）。
    last_request: Option<Instant>,
    /// **连续**上游故障（5xx）次数。与风控分开统计——
    /// 5xx 是远端自己坏了，退避重试没有意义；403/429 才是「我们太吵」。
    upstream_fails: u32,
    /// 最近一次上游故障的时刻（用于「隔多久放行一次试探」）。
    last_upstream_fail: Option<Instant>,
    /// 最近一次上游故障的摘要（响应体里捞出来的那句话）。
    last_upstream_detail: String,
}

impl Default for GovState {
    fn default() -> Self {
        Self {
            cooldown_until: None,
            strikes: 0,
            ok_streak: 0,
            fg_inflight: 0,
            bg_inflight: 0,
            last_request: None,
            upstream_fails: 0,
            last_upstream_fail: None,
            last_upstream_detail: String::new(),
        }
    }
}

/// 风控协调器。线程安全，可 `Arc` 共享给所有客户端与预取线程。
pub struct Governor {
    cfg: GovernorConfig,
    st: Mutex<GovState>,
    cond: Condvar,

    /// 撞到风控（403/429/5xx）的次数。
    pub throttles: AtomicU64,
    /// 进入冷却的次数。
    pub cooldowns: AtomicU64,
    /// 后台预取因为让路而放弃的次数。
    pub bg_yields: AtomicU64,
    /// **前台在途时**后台仍拿到许可的次数。
    ///
    /// 这个数应该恒为 0。它在 `acquire_bg` 的同一把锁内统计，
    /// 不受「先快照再取许可」的竞态影响——外部测量会误判。
    pub bg_started_under_fg: AtomicU64,
    /// 前台读因为冷却而等待的次数。
    pub fg_waits: AtomicU64,
    /// 上游故障（5xx）累计次数。
    pub upstream_errors: AtomicU64,
    /// 传输中途断流累计次数（**不进冷却**，见 [`Governor::report_transport_error`]）。
    pub transport_errors: AtomicU64,
}

impl Governor {
    pub fn new(cfg: GovernorConfig) -> Self {
        Self {
            cfg,
            st: Mutex::new(GovState::default()),
            cond: Condvar::new(),
            throttles: AtomicU64::new(0),
            cooldowns: AtomicU64::new(0),
            bg_yields: AtomicU64::new(0),
            bg_started_under_fg: AtomicU64::new(0),
            fg_waits: AtomicU64::new(0),
            upstream_errors: AtomicU64::new(0),
            transport_errors: AtomicU64::new(0),
        }
    }

    /// 当前后台并发配额。
    fn bg_limit(&self, st: &GovState) -> usize {
        if !self.cfg.enabled {
            return usize::MAX;
        }
        // 冷却期：后台完全让路。这是「前台优先」最关键的一步——
        // 冷却期里前台读本来就要等，再让预取进来只会延长冷却。
        if st.cooldown_until.is_some_and(|t| t > Instant::now()) {
            return 0;
        }
        // 上游已经连续报 5xx：预取纯属浪费——远端根本给不出数据，
        // 再打只会加重它的负担。前台仍会继续试（用户在等）。
        //
        // 但**必须留一个试探口子**：`upstream_fails` 只能被成功请求清零，
        // 而配额为 0 时后台不发请求、前台没流量时也没人发，
        // 于是「上游恢复」永远没人知道，预取永久停摆（实测已复现）。
        // 距上次故障超过 `upstream_probe_after` 就放行 1 个试探请求。
        if st.upstream_fails >= 2 {
            let since = st
                .last_upstream_fail
                .map(|t| Instant::now().saturating_duration_since(t))
                .unwrap_or(Duration::ZERO);
            if since < self.cfg.upstream_probe_after {
                return 0;
            }
            return 1.min(self.cfg.max_bg_inflight.max(1));
        }
        if st.strikes > 0 {
            // 刚撞过风控：压到 1，观察一段时间
            return 1.min(self.cfg.max_bg_inflight.max(1));
        }
        self.cfg.max_bg_inflight.max(1)
    }

    /// 前台请求许可。**必然拿到**——只等冷却和最小间隔，不看后台。
    pub fn acquire_fg(&self) -> FgGuard<'_> {
        if !self.cfg.enabled {
            let mut st = self.st.lock();
            st.fg_inflight += 1;
            return FgGuard { gov: self };
        }

        let mut st = self.st.lock();
        loop {
            let now = Instant::now();
            let mut wait = Duration::ZERO;

            if let Some(until) = st.cooldown_until {
                if until > now {
                    wait = until - now;
                }
            }
            if wait.is_zero() {
                if let Some(last) = st.last_request {
                    wait = self.cfg.min_gap.saturating_sub(now.saturating_duration_since(last));
                }
            }

            if wait.is_zero() {
                break;
            }

            self.fg_waits.fetch_add(1, Ordering::Relaxed);
            // 分片等待：report() 会 notify_all，分片保证不会睡过冷却结束
            self.cond.wait_for(&mut st, wait.min(Duration::from_millis(500)));
        }

        st.fg_inflight += 1;
        st.last_request = Some(Instant::now());
        FgGuard { gov: self }
    }

    /// 后台请求许可。最多等 `timeout`；拿不到返回 `None`（让路）。
    ///
    /// 让路的四种情况：冷却中、前台在途、后台配额已满、最小间隔未到。
    pub fn acquire_bg(&self, timeout: Duration) -> Option<BgGuard<'_>> {
        if !self.cfg.enabled {
            let mut st = self.st.lock();
            st.bg_inflight += 1;
            return Some(BgGuard { gov: self });
        }

        let deadline = Instant::now() + timeout;
        let mut st = self.st.lock();

        loop {
            let now = Instant::now();
            let cooling = st.cooldown_until.is_some_and(|t| t > now);

            // 冷却期：立即放弃，**不等待**。
            //
            // 等待没有意义——冷却正是为了让 CDN 喘气，后台在冷却结束的
            // 瞬间立刻又打上去，冷却就白费了。前台读会等冷却结束
            // （它必须成功），后台直接跳过这一块即可。
            if cooling {
                self.bg_yields.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    "[风控] 后台让路：全局冷却中（剩余 {}ms，strikes={}）",
                    st.cooldown_until
                        .and_then(|t| t.checked_duration_since(now))
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                    st.strikes
                );
                return None;
            }

            let fg_busy = st.fg_inflight > 0;
            let bg_full = st.bg_inflight >= self.bg_limit(&st);
            let gap_ok = st
                .last_request
                .is_none_or(|last| now.saturating_duration_since(last) >= self.cfg.min_gap);

            if !fg_busy && !bg_full && gap_ok {
                st.bg_inflight += 1;
                st.last_request = Some(now);
                // 同一把锁内统计：此刻 fg_inflight 必然为 0。
                // 防御性断言——若这里不为 0，说明放行逻辑有漏洞。
                if st.fg_inflight > 0 {
                    self.bg_started_under_fg.fetch_add(1, Ordering::Relaxed);
                }
                return Some(BgGuard { gov: self });
            }

            if now >= deadline {
                self.bg_yields.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    "[风控] 后台让路：等待 {}ms 未拿到许可（前台在途={}，后台在途={}/{}，间隔未到={}）",
                    timeout.as_millis(),
                    fg_busy,
                    st.bg_inflight,
                    self.bg_limit(&st),
                    !gap_ok
                );
                return None;
            }

            let step = Duration::from_millis(120).min(deadline - now);
            self.cond.wait_for(&mut st, step);
        }
    }

    /// 上报一次请求结果。
    ///
    /// `throttled = true` 表示撞到了 **403/429**——立即进入全局冷却，
    /// 并把风控计数加一（退避翻倍）。
    ///
    /// **5xx 不要走这里**，用 [`Self::report_upstream_error`]；
    /// 传输断流用 [`Self::report_transport_error`]。两者都不该触发冷却。
    pub fn report(&self, throttled: bool) {
        if !self.cfg.enabled {
            return;
        }

        let mut st = self.st.lock();

        if throttled {
            st.strikes = (st.strikes + 1).min(8);
            st.ok_streak = 0;

            let shift = (st.strikes - 1).min(6);
            let cd = self
                .cfg
                .base_cooldown
                .saturating_mul(1u32 << shift)
                .min(self.cfg.max_cooldown);
            let until = Instant::now() + cd;

            // 冷却只延长不缩短：多个请求同时撞风控时，
            // 先撞的那个不该被后撞的覆盖成更短的冷却。
            let extended = st.cooldown_until.is_none_or(|u| u < until);
            if extended {
                st.cooldown_until = Some(until);
            }

            self.throttles.fetch_add(1, Ordering::Relaxed);
            self.cooldowns.fetch_add(1, Ordering::Relaxed);

            // 这条日志是排查「播放卡顿」的第一手证据：
            // 出现频率、冷却时长、当时在途数一起看，就能判断是并发太高
            // 还是远端本身有问题。
            tracing::warn!(
                "[风控] 撞到风控，进入全局冷却 {}ms（strikes={}，前台在途={}，后台在途={}/{}，{}）",
                cd.as_millis(),
                st.strikes,
                st.fg_inflight,
                st.bg_inflight,
                self.bg_limit(&st),
                if extended { "冷却已延长" } else { "已有更长冷却" }
            );
        } else {
            st.ok_streak = st.ok_streak.saturating_add(1);
            if st.upstream_fails > 0 {
                tracing::info!(
                    "[上游] 远端恢复正常（此前连续 {} 次 5xx：{}）",
                    st.upstream_fails,
                    st.last_upstream_detail
                );
                st.upstream_fails = 0;
                st.last_upstream_fail = None;
                st.last_upstream_detail.clear();
            }
            if st.ok_streak >= self.cfg.recover_after_ok {
                st.ok_streak = 0;
                if st.strikes > 0 {
                    st.strikes -= 1;
                    tracing::info!(
                        "[风控] 连续 {} 次成功，风控计数降到 {}（后台配额 {}）",
                        self.cfg.recover_after_ok,
                        st.strikes,
                        self.bg_limit(&st)
                    );
                }
            }
        }

        drop(st);
        // 前台/后台许可都可能因此可以放行
        self.cond.notify_all();
    }

    /// 上报一次**上游故障**（HTTP 5xx）。
    ///
    /// 与 [`Self::report`] 的区别很重要，这里刻意**不进入风控冷却**：
    ///
    /// - 403/429 = 我们太吵，退避能让远端消气；
    /// - 5xx = 远端自己坏了（实测：AList 向 115 要直链时被阿里云 WAF 拦，
    ///   返回 405 拦截页，AList 只能吐一个裸 500）。这种情况退避再久也一样，
    ///   反而把播放器的每次读拖成一分半钟——这就是「一卡一卡」的来源。
    ///
    /// 所以这里只做三件事：计数、记住远端说的那句话、连续失败时停掉后台预取。
    pub fn report_upstream_error(&self, detail: &str) {
        self.upstream_errors.fetch_add(1, Ordering::Relaxed);

        let mut st = self.st.lock();
        st.upstream_fails = st.upstream_fails.saturating_add(1);
        st.last_upstream_fail = Some(Instant::now());
        st.last_upstream_detail = detail.to_string();

        let fails = st.upstream_fails;
        let bg = self.bg_limit(&st);
        drop(st);

        // 第一次就 warn，之后每 20 次重复一次，避免刷屏但不会彻底静默
        if fails == 1 || fails % 20 == 0 {
            tracing::warn!(
                "[上游] 远端返回 5xx（连续第 {fails} 次）：{detail}；后台预取配额={bg}"
            );
        }
        self.cond.notify_all();
    }

    /// 上报一次**传输中途断流**（已拿到 206，body 读到一半断了）。
    ///
    /// ## 为什么不能当风控处理
    ///
    /// 旧实现直接 `report(true)`，结果一次网络抖动就让**所有**请求一起进
    /// 全局冷却（1s → 30s 指数退避）。但断流绝大多数是 CDN 限速、
    /// 链路抖动或服务端提前关闭连接，跟「我们太吵」不是一回事；
    /// 误判的代价是播放被自己的冷却卡住。
    ///
    /// 所以这里只计数 + 日志，**不冷却、不加 strikes、不停后台**。
    /// 调用方自己的重试次数已经限制了总请求数。
    pub fn report_transport_error(&self, detail: &str) {
        self.transport_errors.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            "[传输] 中途断流（累计 {} 次）：{detail}；不计入风控冷却",
            self.transport_errors.load(Ordering::Relaxed)
        );
        self.cond.notify_all();
    }

    /// 上游是否处于持续故障状态。
    pub fn upstream_down(&self) -> bool {
        self.st.lock().upstream_fails >= 2
    }

    /// 连续上游故障次数。
    pub fn upstream_fails(&self) -> u32 {
        self.st.lock().upstream_fails
    }

    /// 是否正在冷却。
    pub fn is_cooling(&self) -> bool {
        self.st
            .lock()
            .cooldown_until
            .is_some_and(|t| t > Instant::now())
    }

    /// 连续撞风控次数（0 表示健康）。
    pub fn strikes(&self) -> u32 {
        self.st.lock().strikes
    }

    /// 状态快照（诊断面板用）。
    pub fn snapshot(&self) -> GovSnapshot {
        let st = self.st.lock();
        let cooling_left = st
            .cooldown_until
            .and_then(|t| t.checked_duration_since(Instant::now()))
            .unwrap_or(Duration::ZERO);
        GovSnapshot {
            enabled: self.cfg.enabled,
            cooling_ms: cooling_left.as_millis() as u64,
            strikes: st.strikes,
            fg_inflight: st.fg_inflight,
            bg_inflight: st.bg_inflight,
            bg_limit: self.bg_limit(&st),
            throttles: self.throttles.load(Ordering::Relaxed),
            cooldowns: self.cooldowns.load(Ordering::Relaxed),
            bg_yields: self.bg_yields.load(Ordering::Relaxed),
            bg_started_under_fg: self.bg_started_under_fg.load(Ordering::Relaxed),
            fg_waits: self.fg_waits.load(Ordering::Relaxed),
            upstream_errors: self.upstream_errors.load(Ordering::Relaxed),
            transport_errors: self.transport_errors.load(Ordering::Relaxed),
            upstream_fails: st.upstream_fails,
            last_upstream_detail: st.last_upstream_detail.clone(),
        }
    }
}

/// 协调器状态快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GovSnapshot {
    pub enabled: bool,
    pub cooling_ms: u64,
    pub strikes: u32,
    pub fg_inflight: usize,
    pub bg_inflight: usize,
    pub bg_limit: usize,
    pub throttles: u64,
    pub cooldowns: u64,
    pub bg_yields: u64,
    pub bg_started_under_fg: u64,
    pub fg_waits: u64,
    pub upstream_errors: u64,
    /// 传输中途断流累计次数（不进冷却）。
    pub transport_errors: u64,
    /// 连续上游故障次数（0 表示远端健康）。
    pub upstream_fails: u32,
    /// 最近一次上游故障的摘要。
    pub last_upstream_detail: String,
}

/// 前台许可守卫。作用域结束自动归还。
pub struct FgGuard<'a> {
    gov: &'a Governor,
}

impl Drop for FgGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gov.st.lock();
        st.fg_inflight = st.fg_inflight.saturating_sub(1);
        drop(st);
        // 前台读完了，后台预取可以上了
        self.gov.cond.notify_all();
    }
}

/// 后台许可守卫。作用域结束自动归还。
pub struct BgGuard<'a> {
    gov: &'a Governor,
}

impl Drop for BgGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gov.st.lock();
        st.bg_inflight = st.bg_inflight.saturating_sub(1);
        drop(st);
        self.gov.cond.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn gov() -> Arc<Governor> {
        Arc::new(Governor::new(GovernorConfig {
            base_cooldown: Duration::from_millis(80),
            max_cooldown: Duration::from_millis(400),
            max_bg_inflight: 2,
            recover_after_ok: 3,
            min_gap: Duration::ZERO,
            ..Default::default()
        }))
    }

    #[test]
    fn foreground_always_gets_permit() {
        let g = gov();
        let _a = g.acquire_fg();
        let _b = g.acquire_fg();
        let _c = g.acquire_fg();
        assert_eq!(g.snapshot().fg_inflight, 3, "前台不受配额限制");
    }

    #[test]
    fn foreground_permit_released_on_drop() {
        let g = gov();
        {
            let _a = g.acquire_fg();
            assert_eq!(g.snapshot().fg_inflight, 1);
        }
        assert_eq!(g.snapshot().fg_inflight, 0);
    }

    #[test]
    fn background_yields_while_foreground_inflight() {
        let g = gov();
        let _fg = g.acquire_fg();
        // 前台在途 → 后台必须让路
        let bg = g.acquire_bg(Duration::from_millis(50));
        assert!(bg.is_none(), "前台在途时后台不应发起请求");
        assert_eq!(g.snapshot().bg_yields, 1);
    }

    #[test]
    fn background_proceeds_when_foreground_idle() {
        let g = gov();
        let bg = g.acquire_bg(Duration::from_millis(50));
        assert!(bg.is_some(), "前台空闲时后台应能拿到许可");
    }

    #[test]
    fn background_respects_quota() {
        let g = gov();
        let _a = g.acquire_bg(Duration::from_millis(50)).expect("第 1 个");
        let _b = g.acquire_bg(Duration::from_millis(50)).expect("第 2 个");
        // max_bg_inflight = 2，第三个必须让路
        assert!(g.acquire_bg(Duration::from_millis(50)).is_none());
    }

    #[test]
    fn throttle_triggers_global_cooldown() {
        let g = gov();
        assert!(!g.is_cooling());
        g.report(true);
        assert!(g.is_cooling(), "撞风控后必须进入冷却");
        assert_eq!(g.strikes(), 1);
        assert_eq!(g.snapshot().throttles, 1);
    }

    #[test]
    fn background_fully_yields_during_cooldown() {
        let g = gov();
        g.report(true);
        // 冷却期后台配额为 0
        assert_eq!(g.snapshot().bg_limit, 0);
        let t = Instant::now();
        let got = g.acquire_bg(Duration::from_millis(30));
        assert!(got.is_none(), "冷却期后台必须完全让路");
        assert!(
            t.elapsed() < Duration::from_millis(20),
            "冷却期后台应立即放弃，不该等待（实际 {:?}）",
            t.elapsed()
        );
    }

    #[test]
    fn cooldown_expires_and_background_resumes() {
        let g = gov();
        g.report(true);
        std::thread::sleep(Duration::from_millis(120));
        assert!(!g.is_cooling(), "冷却应在 base_cooldown 后结束");
        assert!(g.acquire_bg(Duration::from_millis(50)).is_some());
    }

    #[test]
    fn background_does_not_wait_out_long_cooldown() {
        let g = Arc::new(Governor::new(GovernorConfig {
            base_cooldown: Duration::from_secs(5),
            max_cooldown: Duration::from_secs(30),
            ..Default::default()
        }));
        g.report(true);
        // 即使给足 10 秒等待窗口，冷却期也必须立刻放弃
        let t = Instant::now();
        assert!(g.acquire_bg(Duration::from_secs(10)).is_none());
        assert!(
            t.elapsed() < Duration::from_millis(50),
            "冷却期后台必须立即放弃，不能耗到冷却结束（实际 {:?}）",
            t.elapsed()
        );
    }

    #[test]
    fn cooldown_grows_exponentially_and_caps() {
        let g = gov();
        for _ in 0..10 {
            g.report(true);
        }
        // strikes 上限 8，退避被 max_cooldown 夹住
        assert_eq!(g.strikes(), 8);
        let snap = g.snapshot();
        assert!(
            snap.cooling_ms <= 400,
            "冷却不得超过 max_cooldown，实际 {}ms",
            snap.cooling_ms
        );
    }

    #[test]
    fn cooldown_never_shrinks_when_multiple_requests_throttle() {
        let g = gov();
        g.report(true);
        let first = g.snapshot().cooling_ms;
        // 立刻又撞一次：冷却应该更长，不该被覆盖成更短
        g.report(true);
        let second = g.snapshot().cooling_ms;
        assert!(second >= first, "冷却只延长不缩短：{first} → {second}");
    }

    #[test]
    fn background_quota_drops_to_one_after_throttle() {
        let g = gov();
        // 健康时配额 2
        assert_eq!(g.snapshot().bg_limit, 2);
        g.report(true);
        // 等冷却结束
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(g.snapshot().bg_limit, 1, "撞过风控后后台压到 1");
    }

    #[test]
    fn success_streak_recovers_strikes() {
        let g = gov();
        g.report(true);
        g.report(true);
        assert_eq!(g.strikes(), 2);
        // recover_after_ok = 3：连续 3 次成功减 1
        for _ in 0..3 {
            g.report(false);
        }
        assert_eq!(g.strikes(), 1);
        for _ in 0..3 {
            g.report(false);
        }
        assert_eq!(g.strikes(), 0, "持续成功后应完全恢复");
    }

    #[test]
    fn throttle_resets_success_streak() {
        let g = gov();
        g.report(true);
        g.report(false);
        g.report(false);
        g.report(true);
        // 中途撞风控 → 之前的成功不算
        assert_eq!(g.strikes(), 2);
    }

    #[test]
    fn disabled_governor_never_blocks() {
        let g = Arc::new(Governor::new(GovernorConfig {
            enabled: false,
            ..Default::default()
        }));
        let _fg = g.acquire_fg();
        // 关闭后后台也不让路
        assert!(g.acquire_bg(Duration::from_millis(1)).is_some());
        g.report(true);
        assert!(!g.is_cooling(), "关闭后不应有冷却");
    }

    #[test]
    fn min_gap_delays_subsequent_requests() {
        let g = Arc::new(Governor::new(GovernorConfig {
            min_gap: Duration::from_millis(60),
            ..Default::default()
        }));
        let _a = g.acquire_fg();
        let t = Instant::now();
        let _b = g.acquire_fg();
        assert!(
            t.elapsed() >= Duration::from_millis(50),
            "最小间隔应生效，实际 {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn foreground_waits_out_cooldown() {
        let g = gov();
        g.report(true);
        let t = Instant::now();
        let _fg = g.acquire_fg();
        let waited = t.elapsed();
        assert!(
            waited >= Duration::from_millis(60),
            "前台应等冷却结束，实际 {:?}",
            waited
        );
        assert!(!g.is_cooling());
    }

    #[test]
    fn concurrent_foreground_requests_all_proceed() {
        let g = gov();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let g = g.clone();
            handles.push(std::thread::spawn(move || {
                let _p = g.acquire_fg();
                std::thread::sleep(Duration::from_millis(5));
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(g.snapshot().fg_inflight, 0, "所有许可都应归还");
    }

    /// 回归：上游连续 5xx 后预取**不能永久停摆**。
    ///
    /// 旧实现 `upstream_fails >= 2 → 后台配额 0`，而 `upstream_fails`
    /// 只能被成功请求清零 —— 配额为 0 就没人发请求，也就没有成功，
    /// 死锁。实测复现：连续三次健康摘要网络流量全为 0、队列 0。
    #[test]
    fn upstream_failure_does_not_permanently_stop_prefetch() {
        let g = Arc::new(Governor::new(GovernorConfig {
            upstream_probe_after: Duration::from_millis(120),
            max_bg_inflight: 2,
            ..Default::default()
        }));

        g.report_upstream_error("boom");
        g.report_upstream_error("boom");
        assert_eq!(g.snapshot().bg_limit, 0, "刚故障时后台必须全停");
        assert!(
            g.acquire_bg(Duration::from_millis(20)).is_none(),
            "试探间隔内不应放行"
        );

        std::thread::sleep(Duration::from_millis(160));
        assert_eq!(
            g.snapshot().bg_limit,
            1,
            "超过试探间隔后应放行 1 个试探请求，否则预取永久停摆"
        );
        let probe = g
            .acquire_bg(Duration::from_millis(50))
            .expect("试探请求应能发出");
        drop(probe);

        // 试探成功 → 完全恢复
        g.report(false);
        assert_eq!(g.snapshot().bg_limit, 2, "一次成功就应恢复配额");
        assert_eq!(g.upstream_fails(), 0);
    }

    /// 回归：传输断流不能触发全局冷却。
    #[test]
    fn transport_error_does_not_trigger_cooldown() {
        let g = gov();
        g.report_transport_error("connection reset by peer");
        assert!(!g.is_cooling(), "断流不是风控，不该进冷却");
        assert_eq!(g.strikes(), 0, "断流不该加 strikes");
        assert_eq!(g.snapshot().transport_errors, 1);
        assert!(
            g.acquire_bg(Duration::from_millis(20)).is_some(),
            "断流不该连累后台预取"
        );
    }
}
