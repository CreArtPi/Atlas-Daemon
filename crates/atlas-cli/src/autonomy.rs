//! FR-XS-23：模块长期不可达时的自治模式（节点侧）。
//!
//! 节点侧落地范围与对应关系：
//! - **心跳阈值感知**：`autonomy.heartbeat_*` 配置同时驱动链路的 `HeartbeatConfig`（判降级/判离线阈值）
//!   与自治监视器；节点在状态变化时记录 `[autonomy] 心跳降级/离线` 日志。
//! - **离线时长超过阈值后的降级动作**：不可达（`degraded`/`offline`，即非 `online`）累计时长达到
//!   `autonomy.offline_downgrade_seconds`（默认 300 秒；0=不进入）后进入**自治模式**：写日志
//!   `[MCDR] 模块不可达已 X 秒……进入自治模式`、指标 `atlas_autonomy_mode=1`；本地事件/插件/服务端
//!   继续运行；模块恢复 `online` 后退出自治模式并记录日志/指标归 0。`autonomy.enabled=false` 关闭本机制。
//! - **远程指令积压上限与丢弃策略**：由 P33 `remote_limits` 承担（`max_concurrent` = 当前动作 + 队列待执行；
//!   超限拒绝并写审计；模块离线时无下行指令、不额外缓存）。
//! - **跨服消息缓冲上限与溢出策略**：由既有链路 outbox（P0/P1/P2 可丢性、P2→P1 丢最旧、P0 不丢、容量上限）
//!   与日志上报队列（`log_report.max_queue` 满丢最旧）承担；入站 `event.bridge@v1` 在线时立即派发、离线时
//!   无入站消息，不另设自治缓冲；本模块不新增第二套缓冲。
//! - **权限变更延后应用**：`PendingPermissions` 只保留**最新**一条待写入的 `perm.apply@v1` 载荷（旧待应用被覆盖，
//!   计数 `superseded`）；写入失败（如 `permission.yml` 暂不可解析/不可写）时保留待应用并在后续循环重试
//!   （约 500ms 间隔）；写入成功即按既有 `perm.written@v1` 回报。恢复/重连后模块重发的最新快照会整体覆盖
//!   五级名单（**撤销优先**：最新快照中不存在的玩家即被撤销）；加载生效仍沿用既有 `reload permission`/重启语义。
//!
//! 说明：模块侧在节点离线期间对权限变更的排队/最终一致性由模块负责（本仓库仅节点端）；节点侧保证
//! 「待写入只保留最新、整表覆盖、写入恢复后补写、撤销不会因旧待应用回滚」。

#[cfg(test)]
use std::path::Path;

use atlas_core::config::Config;
use atlas_link::heartbeat::HeartbeatConfig;

use crate::link::PermissionPayload;
use crate::storage::{config_bool, config_u64};

/// 自治模式配置（默认值见模块文档）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomyOptions {
    pub enabled: bool,
    /// 模块不可达累计达到该秒数后进入自治模式（0=不进入）。
    pub offline_downgrade_seconds: u64,
    /// 心跳间隔（秒；传给链路心跳状态机，默认 10）。
    pub heartbeat_interval_seconds: u64,
    /// 未收到心跳判定降级（秒；默认 30）。
    pub heartbeat_degraded_seconds: u64,
    /// 未收到心跳判定离线（秒；默认 90）。
    pub heartbeat_offline_seconds: u64,
}

impl Default for AutonomyOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            offline_downgrade_seconds: 300,
            heartbeat_interval_seconds: 10,
            heartbeat_degraded_seconds: 30,
            heartbeat_offline_seconds: 90,
        }
    }
}

impl AutonomyOptions {
    /// 从 `config.yml` 读取 `autonomy.*`；缺失/非法回退默认；保证 `interval ≤ degraded ≤ offline`。
    pub fn from_config(config: &Config) -> Self {
        let defaults = Self::default();
        let interval = config_u64(
            config,
            "autonomy.heartbeat_interval_seconds",
            defaults.heartbeat_interval_seconds,
        )
        .unwrap_or(defaults.heartbeat_interval_seconds)
        .clamp(1, 3600);
        let degraded = config_u64(
            config,
            "autonomy.heartbeat_degraded_seconds",
            defaults.heartbeat_degraded_seconds,
        )
        .unwrap_or(defaults.heartbeat_degraded_seconds)
        .clamp(1, 86_400)
        .max(interval);
        let offline = config_u64(
            config,
            "autonomy.heartbeat_offline_seconds",
            defaults.heartbeat_offline_seconds,
        )
        .unwrap_or(defaults.heartbeat_offline_seconds)
        .clamp(1, 86_400)
        .max(degraded);
        Self {
            enabled: config_bool(config, "autonomy.enabled", defaults.enabled)
                .unwrap_or(defaults.enabled),
            offline_downgrade_seconds: config_u64(
                config,
                "autonomy.offline_downgrade_seconds",
                defaults.offline_downgrade_seconds,
            )
            .unwrap_or(defaults.offline_downgrade_seconds)
            .min(86_400),
            heartbeat_interval_seconds: interval,
            heartbeat_degraded_seconds: degraded,
            heartbeat_offline_seconds: offline,
        }
    }

    /// 转为链路 `HeartbeatConfig`（毫秒；供 `LinkOptions.heartbeat`）。
    pub fn heartbeat_config(&self) -> HeartbeatConfig {
        HeartbeatConfig {
            interval_ms: self.heartbeat_interval_seconds.saturating_mul(1000),
            degraded_after_ms: self.heartbeat_degraded_seconds.saturating_mul(1000),
            offline_after_ms: self.heartbeat_offline_seconds.saturating_mul(1000),
        }
    }
}

/// 自治监视器事件（由主循环转成日志/指标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutonomyEvent {
    HeartbeatDegraded {
        unreachable_seconds: u64,
        threshold_seconds: u64,
    },
    HeartbeatOffline {
        unreachable_seconds: u64,
        threshold_seconds: u64,
    },
    EnterAutonomy {
        unreachable_seconds: u64,
        threshold_seconds: u64,
    },
    ExitAutonomy {
        unreachable_seconds: u64,
    },
}

/// 模块可达性/自治模式监视器（主循环单线程持有）。
#[derive(Debug, Clone)]
pub struct AutonomyMonitor {
    options: AutonomyOptions,
    last_state: Option<String>,
    unreachable_since_ms: Option<u64>,
    autonomy: bool,
}

impl AutonomyMonitor {
    pub fn new(options: AutonomyOptions) -> Self {
        Self {
            options,
            last_state: None,
            unreachable_since_ms: None,
            autonomy: false,
        }
    }

    #[allow(dead_code)]
    pub fn from_config(config: &Config) -> Self {
        Self::new(AutonomyOptions::from_config(config))
    }

    /// 当前是否处于自治模式。
    pub fn in_autonomy(&self) -> bool {
        self.autonomy
    }

    /// 当前不可达累计秒数（`online`/无链路时为 0）。
    pub fn unreachable_seconds(&self, now_ms: u64) -> u64 {
        self.unreachable_since_ms
            .map(|since| now_ms.saturating_sub(since) / 1000)
            .unwrap_or(0)
    }

    #[allow(dead_code)]
    pub fn last_state(&self) -> Option<&str> {
        self.last_state.as_deref()
    }

    /// 观察链路状态（`online`/`degraded`/`offline`；`None` = 未启用 `--link`；空串按 `offline`）。
    ///
    /// 不可达（非 `online`）从首次观察到 `degraded`/`offline` 起累计；达到
    /// `offline_downgrade_seconds` 进入自治模式；回到 `online` 退出自治模式。
    pub fn observe(&mut self, state: Option<&str>, now_ms: u64) -> Vec<AutonomyEvent> {
        let mut events = Vec::new();
        if !self.options.enabled {
            return events;
        }
        let Some(raw_state) = state else {
            self.last_state = None;
            self.unreachable_since_ms = None;
            self.autonomy = false;
            return events;
        };
        let state = match raw_state {
            "online" => "online",
            "degraded" => "degraded",
            "" | "offline" => "offline",
            _ => "offline",
        };
        if state == "online" {
            let unreachable_seconds = self.unreachable_seconds(now_ms);
            if self.autonomy {
                events.push(AutonomyEvent::ExitAutonomy {
                    unreachable_seconds,
                });
            }
            self.autonomy = false;
            self.unreachable_since_ms = None;
            self.last_state = Some("online".to_owned());
            return events;
        }
        let since = *self.unreachable_since_ms.get_or_insert(now_ms);
        let unreachable_seconds = now_ms.saturating_sub(since) / 1000;
        if self.last_state.as_deref() != Some(state) {
            match state {
                "degraded" => events.push(AutonomyEvent::HeartbeatDegraded {
                    unreachable_seconds,
                    threshold_seconds: self.options.heartbeat_degraded_seconds,
                }),
                "offline" => events.push(AutonomyEvent::HeartbeatOffline {
                    unreachable_seconds,
                    threshold_seconds: self.options.heartbeat_offline_seconds,
                }),
                _ => {}
            }
        }
        if !self.autonomy
            && self.options.offline_downgrade_seconds > 0
            && unreachable_seconds >= self.options.offline_downgrade_seconds
        {
            self.autonomy = true;
            events.push(AutonomyEvent::EnterAutonomy {
                unreachable_seconds,
                threshold_seconds: self.options.offline_downgrade_seconds,
            });
        }
        self.last_state = Some(state.to_owned());
        events
    }
}

/// 待写入的权限下发（只保留最新一条）。
#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub payload: PermissionPayload,
    pub event_id: String,
    #[allow(dead_code)]
    pub queued_at: u64,
}

/// 权限变更延后应用队列：最新状态覆盖旧待应用；写入恢复后补写；整表覆盖保证撤销优先。
#[derive(Debug, Default)]
pub struct PendingPermissions {
    pending: Option<PendingPermission>,
    superseded: u64,
}

impl PendingPermissions {
    /// 入队（替换旧待应用）；返回是否覆盖了旧条目。
    pub fn enqueue(
        &mut self,
        payload: PermissionPayload,
        event_id: impl Into<String>,
        now_ms: u64,
    ) -> bool {
        let replaced = self.pending.is_some();
        if replaced {
            self.superseded = self.superseded.saturating_add(1);
        }
        self.pending = Some(PendingPermission {
            payload,
            event_id: event_id.into(),
            queued_at: now_ms,
        });
        replaced
    }

    #[allow(dead_code)]
    pub fn pending(&self) -> Option<&PendingPermission> {
        self.pending.as_ref()
    }

    #[allow(dead_code)]
    pub fn superseded(&self) -> u64 {
        self.superseded
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_none()
    }

    /// 清除待应用（写入已成功或不再需要）；返回是否清除了条目。
    pub fn clear(&mut self) -> bool {
        self.pending.take().is_some()
    }

    /// 尝试补写待应用载荷；无待应用返回 `None`；成功后清除待应用并返回被写入条目。
    #[cfg(test)]
    pub fn retry(
        &mut self,
        path: &Path,
        write_time: i64,
    ) -> Option<Result<PendingPermission, (&'static str, String)>> {
        self.retry_with(write_time, |payload, write_time| {
            crate::apply_permission_push(path, payload, write_time)
        })
    }

    /// 与 [`Self::retry`] 相同，但由调用方提供写入实现（Phase 2：运行中的 `run` 经 Hub 桥写入；
    /// 旧 `retry` 保留给旧路径/测试）。
    pub fn retry_with<F>(
        &mut self,
        write_time: i64,
        mut write: F,
    ) -> Option<Result<PendingPermission, (&'static str, String)>>
    where
        F: FnMut(&crate::link::PermissionPayload, i64) -> Result<(), (&'static str, String)>,
    {
        let pending = self.pending.clone()?;
        match write(&pending.payload, write_time) {
            Ok(()) => {
                self.pending = None;
                Some(Ok(pending))
            }
            Err(error) => Some(Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-autonomy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn payload(version: &str, admin: &[&str], user: &[&str]) -> PermissionPayload {
        PermissionPayload {
            version: version.to_owned(),
            owner: Vec::new(),
            admin: admin.iter().map(|name| (*name).to_owned()).collect(),
            helper: Vec::new(),
            user: user.iter().map(|name| (*name).to_owned()).collect(),
            guest: Vec::new(),
        }
    }

    #[test]
    fn options_defaults_clamps_and_heartbeat_mapping() {
        let defaults = AutonomyOptions::from_config(&Config::parse("handler: vanilla\n").unwrap());
        assert_eq!(defaults, AutonomyOptions::default());
        assert!(defaults.enabled);
        assert_eq!(defaults.offline_downgrade_seconds, 300);
        let hb = defaults.heartbeat_config();
        assert_eq!(hb.interval_ms, 10_000);
        assert_eq!(hb.degraded_after_ms, 30_000);
        assert_eq!(hb.offline_after_ms, 90_000);

        let config = Config::parse(
            "autonomy:\n  enabled: false\n  offline_downgrade_seconds: 5\n  heartbeat_interval_seconds: 2\n  heartbeat_degraded_seconds: 1\n  heartbeat_offline_seconds: 1\n",
        )
        .unwrap();
        let options = AutonomyOptions::from_config(&config);
        assert!(!options.enabled);
        assert_eq!(options.offline_downgrade_seconds, 5);
        // 保证 interval ≤ degraded ≤ offline。
        assert_eq!(options.heartbeat_interval_seconds, 2);
        assert_eq!(options.heartbeat_degraded_seconds, 2);
        assert_eq!(options.heartbeat_offline_seconds, 2);
        let hb = options.heartbeat_config();
        assert_eq!(hb.interval_ms, 2_000);
        assert_eq!(hb.degraded_after_ms, 2_000);
        assert_eq!(hb.offline_after_ms, 2_000);

        // offline_downgrade_seconds=0 表示不进入自治模式，其余心跳感知仍生效。
        let zero = Config::parse("autonomy:\n  offline_downgrade_seconds: 0\n").unwrap();
        assert_eq!(
            AutonomyOptions::from_config(&zero).offline_downgrade_seconds,
            0
        );
        // 非法值回退默认。
        let invalid =
            Config::parse("autonomy:\n  offline_downgrade_seconds: nope\n  enabled: maybe\n")
                .unwrap();
        let fallback = AutonomyOptions::from_config(&invalid);
        assert!(fallback.enabled);
        assert_eq!(fallback.offline_downgrade_seconds, 300);
    }

    #[test]
    fn monitor_heartbeat_awareness_autonomy_entry_and_recovery() {
        let mut monitor = AutonomyMonitor::new(AutonomyOptions {
            enabled: true,
            offline_downgrade_seconds: 5,
            heartbeat_interval_seconds: 10,
            heartbeat_degraded_seconds: 30,
            heartbeat_offline_seconds: 90,
        });
        // 无 --link：不产生事件、不进入自治。
        assert!(monitor.observe(None, 0).is_empty());
        assert!(!monitor.in_autonomy());
        // 初始离线：首次观察产生心跳离线事件；累计 5 秒后进入自治。
        let events = monitor.observe(Some("offline"), 1_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::HeartbeatOffline {
                unreachable_seconds: 0,
                threshold_seconds: 90
            }]
        );
        assert!(!monitor.in_autonomy());
        assert!(monitor.observe(Some("offline"), 5_000).is_empty());
        let events = monitor.observe(Some("offline"), 6_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::EnterAutonomy {
                unreachable_seconds: 5,
                threshold_seconds: 5
            }]
        );
        assert!(monitor.in_autonomy());
        assert!(monitor.observe(Some("offline"), 9_000).is_empty());
        // 恢复 online：退出自治并清零不可达时长。
        let events = monitor.observe(Some("online"), 12_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::ExitAutonomy {
                unreachable_seconds: 11
            }]
        );
        assert!(!monitor.in_autonomy());
        assert_eq!(monitor.unreachable_seconds(12_000), 0);
        // 先降级后离线：产生心跳降级/离线事件；不可达从降级开始累计。
        let events = monitor.observe(Some("degraded"), 20_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::HeartbeatDegraded {
                unreachable_seconds: 0,
                threshold_seconds: 30
            }]
        );
        let events = monitor.observe(Some("offline"), 22_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::HeartbeatOffline {
                unreachable_seconds: 2,
                threshold_seconds: 90
            }]
        );
        assert!(monitor.observe(Some("offline"), 24_000).is_empty());
        // 24_000-20_000=4s <5；25_000 → 5s 进入自治。
        let events = monitor.observe(Some("offline"), 25_000);
        assert_eq!(
            events,
            vec![AutonomyEvent::EnterAutonomy {
                unreachable_seconds: 5,
                threshold_seconds: 5
            }]
        );
    }

    #[test]
    fn monitor_disabled_and_zero_downgrade_never_enter_autonomy() {
        let mut disabled = AutonomyMonitor::new(AutonomyOptions {
            enabled: false,
            ..AutonomyOptions::default()
        });
        assert!(disabled.observe(Some("offline"), 0).is_empty());
        assert!(disabled.observe(Some("offline"), 1_000_000).is_empty());
        assert!(!disabled.in_autonomy());

        let mut no_downgrade = AutonomyMonitor::new(AutonomyOptions {
            offline_downgrade_seconds: 0,
            ..AutonomyOptions::default()
        });
        let events = no_downgrade.observe(Some("offline"), 0);
        assert!(matches!(
            events.as_slice(),
            [AutonomyEvent::HeartbeatOffline { .. }]
        ));
        assert!(no_downgrade.observe(Some("offline"), 10_000_000).is_empty());
        assert!(!no_downgrade.in_autonomy());
    }

    #[test]
    fn pending_permissions_latest_wins_and_revokes_after_retry() {
        let dir = temp_dir("pending-perm");
        let path = dir.join("permission.yml");
        // 先写入不可解析的 permission.yml，让写入失败 → 进入待应用。
        std::fs::write(&path, "default_level: [unclosed\n").unwrap();
        let mut pending = PendingPermissions::default();
        assert!(pending.retry(&path, 1).is_none(), "无待应用时不重试");
        assert!(!pending.enqueue(payload("v1", &["Alice"], &["Bob"]), "ev-1", 1_000));
        let first = pending.retry(&path, 1_001);
        assert!(matches!(first, Some(Err(_))), "公开文件损坏时补写失败");
        assert!(!pending.is_empty());
        // 新快照（撤销 Alice/Bob、授予 Carol）覆盖旧待应用（latest wins）。
        assert!(pending.enqueue(payload("v2", &[], &["Carol"]), "ev-2", 2_000));
        assert_eq!(pending.superseded(), 1);
        assert_eq!(
            pending.pending().map(|p| p.payload.version.as_str()),
            Some("v2")
        );

        // 恢复可写：补写成功并清除待应用；整表覆盖 → Alice/Bob 被撤销，Carol 保留。
        std::fs::write(&path, "default_level: user\n").unwrap();
        let result = pending.retry(&path, 2_001);
        let written = match result {
            Some(Ok(entry)) => entry,
            other => panic!("期望补写成功：{other:?}"),
        };
        assert_eq!(written.payload.version, "v2");
        assert_eq!(written.event_id, "ev-2");
        assert!(pending.is_empty());
        assert!(pending.retry(&path, 2_002).is_none());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# atlas-version: v2"), "{text}");
        assert!(text.contains("Carol"), "{text}");
        assert!(!text.contains("Alice"), "旧待应用/旧状态不得回滚：{text}");
        assert!(!text.contains("Bob"), "撤销优先：{text}");
        assert!(text.contains("default_level: user"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
