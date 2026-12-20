//! FR-XS-25：远程指令与文件接口的滥用防护（按来源维度的速率限制与并发上限）。
//!
//! - **来源维度**：按 `source` 键独立计数（当前链路下行来源统一为 `module`；模块用户身份接入后
//!   可改传 `atlas:<模块用户ID>`，限流器接口不变；未来文件接口复用同一限流器）。
//! - **速率限制**：每来源令牌桶（`rate_per_second` 令牌/秒、`burst` 容量，按毫秒差补令牌，
//!   上限 cap 为 `burst`）；每受理一条远程动作消耗 1 令牌；令牌不足 → 拒绝。
//! - **并发上限**：按「当前动作 + 队列中待执行动作」计数（`pending_including_current`）；
//!   超过 `max_concurrent` → 拒绝。主循环当前同步执行动作，故该上限同时约束排队积压。
//! - **超限处理**：拒绝（不执行动作）；写审计 `result="denied"`；输出告警/写节点日志；
//!   回 `node.result@v1` 失败（`error_code=NP.limit.rate_limited` / `NP.limit.concurrency_exceeded`，
//!   `related_event_id` 为下行事件 ID）；审计与 `node.result` 均由主循环产生。
//! - 配置（`config.yml` 的 `remote_limits.*`）：`enabled`（默认 `true`）、`rate_per_second`（默认 20）、
//!   `burst`（默认 40）、`max_concurrent`（默认 32）；`rate_per_second`/`burst` 为 0 关闭速率限制，
//!   `max_concurrent` 为 0 关闭并发限制；`enabled: false` 关闭全部限制；缺失/非法回退默认。
//!
//! 范围说明：当前节点未实现模块侧文件接口（`file.read/write/upload@1` 属 M1），故仅远程下行动作
//! 接入限流；插件 `atlas.file_*` 属插件沙箱权限/配额体系（FR-CAP-03），不在本限流器内。

use std::collections::BTreeMap;

use atlas_core::config::Config;

use crate::storage::{config_bool, config_u64};

/// 远程指令限流配置（默认值见模块文档）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLimitsOptions {
    pub enabled: bool,
    pub rate_per_second: u64,
    pub burst: u64,
    pub max_concurrent: u64,
}

impl Default for RemoteLimitsOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            rate_per_second: 20,
            burst: 40,
            max_concurrent: 32,
        }
    }
}

impl RemoteLimitsOptions {
    /// 从 `config.yml` 读取 `remote_limits.*`；缺失/非法回退默认。
    pub fn from_config(config: &Config) -> Self {
        let defaults = Self::default();
        Self {
            enabled: config_bool(config, "remote_limits.enabled", defaults.enabled)
                .unwrap_or(defaults.enabled),
            rate_per_second: config_u64(
                config,
                "remote_limits.rate_per_second",
                defaults.rate_per_second,
            )
            .unwrap_or(defaults.rate_per_second),
            burst: config_u64(config, "remote_limits.burst", defaults.burst)
                .unwrap_or(defaults.burst),
            max_concurrent: config_u64(
                config,
                "remote_limits.max_concurrent",
                defaults.max_concurrent,
            )
            .unwrap_or(defaults.max_concurrent),
        }
    }
}

/// 拒绝原因（映射到 `NP.limit.*` 错误码与审计/日志文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    RateLimited,
    ConcurrencyExceeded,
}

impl RejectReason {
    /// 节点协议错误码（`limit` 域）。
    pub fn error_code(self) -> &'static str {
        match self {
            RejectReason::RateLimited => "NP.limit.rate_limited",
            RejectReason::ConcurrencyExceeded => "NP.limit.concurrency_exceeded",
        }
    }

    /// 中文原因（日志/摘要用）。
    pub fn label(self) -> &'static str {
        match self {
            RejectReason::RateLimited => "速率超限",
            RejectReason::ConcurrencyExceeded => "并发超限",
        }
    }
}

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    last_refill_ms: u64,
}

/// 按来源维度的远程指令限流器（主循环单线程持有）。
#[derive(Debug, Clone)]
pub struct RemoteLimiter {
    options: RemoteLimitsOptions,
    buckets: BTreeMap<String, Bucket>,
}

impl RemoteLimiter {
    pub fn from_config(config: &Config) -> Self {
        Self::with_options(RemoteLimitsOptions::from_config(config))
    }

    pub fn with_options(options: RemoteLimitsOptions) -> Self {
        Self {
            options,
            buckets: BTreeMap::new(),
        }
    }

    /// 判断一条远程动作是否受理。
    ///
    /// - `source`：来源维度键（当前为 `module`）；
    /// - `now_ms`：当前单调时间（Unix 毫秒；用于令牌桶补令牌）；
    /// - `pending_including_current`：当前动作 + 队列中待执行动作数（并发上限判定）。
    ///
    /// 返回 `Ok(())` 时已消耗该来源 1 个令牌；`Err` 时拒绝且不消耗令牌。
    pub fn admit(
        &mut self,
        source: &str,
        now_ms: u64,
        pending_including_current: u64,
    ) -> Result<(), RejectReason> {
        if !self.options.enabled {
            return Ok(());
        }
        if self.options.max_concurrent > 0
            && pending_including_current > self.options.max_concurrent
        {
            return Err(RejectReason::ConcurrencyExceeded);
        }
        if self.options.rate_per_second == 0 || self.options.burst == 0 {
            return Ok(());
        }
        let burst = self.options.burst as f64;
        let rate = self.options.rate_per_second as f64;
        let bucket = self
            .buckets
            .entry(source.to_owned())
            .or_insert_with(|| Bucket {
                tokens: burst,
                last_refill_ms: now_ms,
            });
        if now_ms > bucket.last_refill_ms {
            let elapsed_seconds = (now_ms - bucket.last_refill_ms) as f64 / 1000.0;
            bucket.tokens = (bucket.tokens + elapsed_seconds * rate).min(burst);
            bucket.last_refill_ms = now_ms;
        }
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(RejectReason::RateLimited)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_defaults_overrides_and_zero_values() {
        let defaults =
            RemoteLimitsOptions::from_config(&Config::parse("handler: vanilla\n").unwrap());
        assert_eq!(defaults, RemoteLimitsOptions::default());
        assert!(defaults.enabled);
        assert_eq!(defaults.rate_per_second, 20);
        assert_eq!(defaults.burst, 40);
        assert_eq!(defaults.max_concurrent, 32);

        let config = Config::parse(
            "remote_limits:\n  enabled: false\n  rate_per_second: 5\n  burst: 0\n  max_concurrent: 0\n",
        )
        .unwrap();
        let options = RemoteLimitsOptions::from_config(&config);
        assert!(!options.enabled);
        assert_eq!(options.rate_per_second, 5);
        assert_eq!(options.burst, 0);
        assert_eq!(options.max_concurrent, 0);

        let invalid =
            Config::parse("remote_limits:\n  rate_per_second: nope\n  max_concurrent: bad\n")
                .unwrap();
        let fallback = RemoteLimitsOptions::from_config(&invalid);
        assert_eq!(fallback.rate_per_second, 20);
        assert_eq!(fallback.max_concurrent, 32);
    }

    #[test]
    fn rate_limit_bucket_burst_refill_and_source_isolation() {
        let options = RemoteLimitsOptions {
            enabled: true,
            rate_per_second: 1,
            burst: 2,
            max_concurrent: 0,
        };
        let mut limiter = RemoteLimiter::with_options(options);
        // burst=2：t=0 连续受理 2 条，第 3 条被拒。
        assert_eq!(limiter.admit("module", 1_000, 1), Ok(()));
        assert_eq!(limiter.admit("module", 1_000, 1), Ok(()));
        assert_eq!(
            limiter.admit("module", 1_000, 1),
            Err(RejectReason::RateLimited)
        );
        // 500ms 后补 0.5 令牌（仍不足 1）→ 拒绝；再 500ms 后补到 1 → 受理。
        assert_eq!(
            limiter.admit("module", 1_500, 1),
            Err(RejectReason::RateLimited)
        );
        assert_eq!(limiter.admit("module", 2_000, 1), Ok(()));
        // 来源隔离：另一个来源仍有完整 burst。
        assert_eq!(limiter.admit("atlas:user-1", 2_000, 1), Ok(()));
        assert_eq!(limiter.admit("atlas:user-1", 2_000, 1), Ok(()));
        assert_eq!(
            limiter.admit("atlas:user-1", 2_000, 1),
            Err(RejectReason::RateLimited)
        );
        assert_eq!(
            RejectReason::RateLimited.error_code(),
            "NP.limit.rate_limited"
        );
    }

    #[test]
    fn concurrency_limit_disabled_and_zero_limits() {
        let options = RemoteLimitsOptions {
            enabled: true,
            rate_per_second: 100,
            burst: 100,
            max_concurrent: 2,
        };
        let mut limiter = RemoteLimiter::with_options(options.clone());
        // 当前动作 + 排队 = 3 > 2 → 并发超限；2 与 1 放行。
        assert_eq!(
            limiter.admit("module", 0, 3),
            Err(RejectReason::ConcurrencyExceeded)
        );
        assert_eq!(limiter.admit("module", 0, 2), Ok(()));
        assert_eq!(limiter.admit("module", 0, 1), Ok(()));
        assert_eq!(
            RejectReason::ConcurrencyExceeded.error_code(),
            "NP.limit.concurrency_exceeded"
        );
        // max_concurrent=0 关闭并发限制；burst=0 关闭速率限制。
        let mut no_conc = RemoteLimiter::with_options(RemoteLimitsOptions {
            max_concurrent: 0,
            ..options
        });
        assert_eq!(no_conc.admit("module", 0, 999), Ok(()));
        let mut no_rate = RemoteLimiter::with_options(RemoteLimitsOptions {
            enabled: true,
            rate_per_second: 0,
            burst: 0,
            max_concurrent: 2,
        });
        assert_eq!(no_rate.admit("module", 0, 2), Ok(()));
        assert_eq!(no_rate.admit("module", 0, 2), Ok(()));
        // enabled=false 关闭全部限制。
        let mut disabled = RemoteLimiter::with_options(RemoteLimitsOptions {
            enabled: false,
            ..options
        });
        assert_eq!(disabled.admit("module", 0, 999), Ok(()));
    }
}
