//! 心跳与重连退避（§5.5、FR-XS-05）。
//!
//! - 节点每 10 秒心跳；30 秒未收到判**降级**、90 秒未收到判**离线**（收到任意帧即刷新）；
//! - 重连采用指数退避加全抖动，上限 60 秒；首次重连额外附加 0–5 秒随机延迟；
//! - 模块返回「稍后重试」时按其建议时长执行（同样不超过重连上限）。

/// 心跳间隔默认值（毫秒）。
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 10_000;
/// 判降级阈值（毫秒）。
pub const DEFAULT_DEGRADED_AFTER_MS: u64 = 30_000;
/// 判离线阈值（毫秒）。
pub const DEFAULT_OFFLINE_AFTER_MS: u64 = 90_000;
/// 退避基数（毫秒）。
pub const DEFAULT_BACKOFF_BASE_MS: u64 = 1_000;
/// 退避上限（毫秒）。
pub const DEFAULT_BACKOFF_MAX_MS: u64 = 60_000;
/// 首次重连附加随机延迟上限（毫秒）。
pub const DEFAULT_FIRST_RECONNECT_EXTRA_MS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatConfig {
    pub interval_ms: u64,
    pub degraded_after_ms: u64,
    pub offline_after_ms: u64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            degraded_after_ms: DEFAULT_DEGRADED_AFTER_MS,
            offline_after_ms: DEFAULT_OFFLINE_AFTER_MS,
        }
    }
}

/// 节点与模块之间的连接状态（按未收到帧的时长判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    Alive,
    Degraded,
    Offline,
}

/// 心跳状态机（sans-IO；`now_ms` 由调用方提供）。
#[derive(Debug, Clone)]
pub struct Heartbeat {
    config: HeartbeatConfig,
    last_sent_ms: Option<u64>,
    last_received_ms: u64,
}

impl Heartbeat {
    /// 以 `started_ms` 作为初始"最近收到"时间。
    pub fn new(config: HeartbeatConfig, started_ms: u64) -> Self {
        Self {
            config,
            last_sent_ms: None,
            last_received_ms: started_ms,
        }
    }

    pub fn config(&self) -> &HeartbeatConfig {
        &self.config
    }

    pub fn last_sent_ms(&self) -> Option<u64> {
        self.last_sent_ms
    }

    pub fn last_received_ms(&self) -> u64 {
        self.last_received_ms
    }

    /// 收到任意一帧（心跳应答、事件、裁决等）都刷新活性。
    pub fn on_frame_received(&mut self, now_ms: u64) {
        self.last_received_ms = self.last_received_ms.max(now_ms);
    }

    /// 当前连接状态：安静时长 ≥ 离线阈值 → `Offline`；≥ 降级阈值 → `Degraded`；否则 `Alive`。
    pub fn status(&self, now_ms: u64) -> LinkStatus {
        let silence = now_ms.saturating_sub(self.last_received_ms);
        if silence >= self.config.offline_after_ms {
            LinkStatus::Offline
        } else if silence >= self.config.degraded_after_ms {
            LinkStatus::Degraded
        } else {
            LinkStatus::Alive
        }
    }

    /// 是否到发送心跳的时机；到点则记录发送时间并返回 `true`。
    pub fn tick(&mut self, now_ms: u64) -> bool {
        match self.last_sent_ms {
            Some(last) if now_ms.saturating_sub(last) < self.config.interval_ms => false,
            _ => {
                self.last_sent_ms = Some(now_ms);
                true
            }
        }
    }
}

/// 重连退避：指数退避 + 全抖动；首次重连额外附加 `first_extra_ms` 内随机延迟。
#[derive(Debug, Clone)]
pub struct Backoff {
    base_ms: u64,
    max_ms: u64,
    first_extra_ms: u64,
    attempt: u32,
    rng_state: u64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

impl Backoff {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        Self::with_seed(
            DEFAULT_BACKOFF_BASE_MS,
            DEFAULT_BACKOFF_MAX_MS,
            DEFAULT_FIRST_RECONNECT_EXTRA_MS,
            seed,
        )
    }

    pub fn with_seed(base_ms: u64, max_ms: u64, first_extra_ms: u64, seed: u64) -> Self {
        Self {
            base_ms,
            max_ms: max_ms.max(1),
            first_extra_ms,
            attempt: 0,
            rng_state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    /// 已发生的重连次数（首次重连前为 0）。
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// 模块建议的「稍后重试」时长，不超过重连上限。
    pub fn delay_for_retry_after(&self, retry_after_ms: u64) -> u64 {
        retry_after_ms.min(self.max_ms)
    }

    /// 按模块建议退避：记录一次重连尝试并返回建议时长（上限内）。
    pub fn next_retry_after(&mut self, retry_after_ms: u64) -> u64 {
        self.attempt = self.attempt.saturating_add(1);
        self.delay_for_retry_after(retry_after_ms)
    }

    fn next_unit(&mut self) -> f64 {
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        let value = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((value >> 11) as f64) / ((1u64 << 53) as f64)
    }

    /// 下一次重连延迟（毫秒）：`jitter(0..=cap)`，`cap = min(base * 2^attempt, max)`；
    /// 首次重连（attempt == 0）再加 `0..=first_extra_ms` 的延迟。
    pub fn next_delay(&mut self) -> u64 {
        let jitter = self.next_unit();
        let extra = self.next_unit();
        self.next_delay_with(jitter, extra)
    }

    /// 确定性版本：`jitter` 与 `extra` 取值 `[0, 1]`，便于测试。
    pub fn next_delay_with(&mut self, jitter: f64, extra: f64) -> u64 {
        let cap = self
            .base_ms
            .saturating_mul(1u64.checked_shl(self.attempt.min(32)).unwrap_or(u64::MAX))
            .min(self.max_ms);
        let mut delay = (cap as f64 * jitter.clamp(0.0, 1.0)) as u64;
        if self.attempt == 0 {
            delay =
                delay.saturating_add((self.first_extra_ms as f64 * extra.clamp(0.0, 1.0)) as u64);
        }
        self.attempt = self.attempt.saturating_add(1);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_defaults_follow_section_5_5() {
        let config = HeartbeatConfig::default();
        assert_eq!(config.interval_ms, 10_000);
        assert_eq!(config.degraded_after_ms, 30_000);
        assert_eq!(config.offline_after_ms, 90_000);

        let mut heartbeat = Heartbeat::new(config, 0);
        assert_eq!(heartbeat.status(29_999), LinkStatus::Alive);
        assert_eq!(heartbeat.status(30_000), LinkStatus::Degraded);
        assert_eq!(heartbeat.status(89_999), LinkStatus::Degraded);
        assert_eq!(heartbeat.status(90_000), LinkStatus::Offline);

        // 收到任意帧后恢复。
        heartbeat.on_frame_received(30_000);
        assert_eq!(heartbeat.status(30_000), LinkStatus::Alive);
        assert_eq!(heartbeat.status(59_999), LinkStatus::Alive);
        assert_eq!(heartbeat.status(60_000), LinkStatus::Degraded);
        assert_eq!(heartbeat.last_received_ms(), 30_000);
    }

    #[test]
    fn heartbeat_ticks_every_interval_without_affecting_status() {
        let mut heartbeat = Heartbeat::new(HeartbeatConfig::default(), 0);
        assert!(heartbeat.tick(0));
        assert_eq!(heartbeat.last_sent_ms(), Some(0));
        assert!(!heartbeat.tick(9_999));
        assert!(heartbeat.tick(10_000));
        assert!(!heartbeat.tick(10_001));
        assert!(heartbeat.tick(20_000));
        assert_eq!(heartbeat.last_sent_ms(), Some(20_000));

        // 发送心跳不等于收到帧：静默 30 秒仍判降级。
        assert_eq!(heartbeat.status(30_000), LinkStatus::Degraded);

        // 收到帧后重新计时。
        heartbeat.on_frame_received(20_000);
        assert_eq!(heartbeat.status(49_999), LinkStatus::Alive);
        assert_eq!(heartbeat.status(50_000), LinkStatus::Degraded);
    }

    #[test]
    fn backoff_is_exponential_full_jitter_with_first_reconnect_extra() {
        let mut backoff = Backoff::with_seed(1_000, 60_000, 5_000, 7);
        assert_eq!(backoff.attempt(), 0);
        // 首次重连：指数分量 1000 的抖动 + 0–5 秒附加延迟。
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 6_000);
        assert_eq!(backoff.attempt(), 1);
        // 后续：1000 → 2000 → 4000 → 8000 → 16000 → 32000 → 封顶 60000。
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 2_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 4_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 8_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 16_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 32_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 60_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 60_000);
        assert_eq!(backoff.next_delay_with(0.0, 0.0), 0);

        // reset 后重新从首次重连开始。
        backoff.reset();
        assert_eq!(backoff.attempt(), 0);
        assert_eq!(backoff.next_delay_with(1.0, 0.0), 1_000);
        assert_eq!(backoff.next_delay_with(1.0, 1.0), 2_000);
    }

    #[test]
    fn backoff_random_delays_stay_within_bounds() {
        let mut backoff = Backoff::with_seed(1_000, 60_000, 5_000, 99);
        let first = backoff.next_delay();
        assert!(first <= 6_000, "first delay {first}");
        for attempt in 1..30 {
            let delay = backoff.next_delay();
            assert!(delay <= 60_000, "attempt {attempt} delay {delay}");
        }
        assert_eq!(backoff.attempt(), 30);
    }

    #[test]
    fn retry_after_respects_module_suggestion_within_cap() {
        let mut backoff = Backoff::with_seed(1_000, 60_000, 5_000, 3);
        assert_eq!(backoff.delay_for_retry_after(2_500), 2_500);
        assert_eq!(backoff.delay_for_retry_after(120_000), 60_000);
        assert_eq!(backoff.next_retry_after(2_500), 2_500);
        assert_eq!(backoff.attempt(), 1);
    }
}
