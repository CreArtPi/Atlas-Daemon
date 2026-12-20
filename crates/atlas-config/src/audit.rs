//! 配置审计：动作/结果/actor/principal 映射与 `ConfigAuditSink`（由 CLI 接入 `AuditLog`）。

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::permissions::ConfigPrincipal;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 一条配置审计记录（不含 secret 值；`AuditLog` 负责时间/哈希链字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigAuditRecord {
    pub source: String,
    pub actor: String,
    pub principal: String,
    pub action: String,
    pub target: String,
    pub result: String,
    pub event_id: String,
    pub trace_id: String,
}

/// 审计落盘接口：CLI 实现为 `AuditLog::record_traced`；测试/嵌入方可自定义。
pub trait ConfigAuditSink: Send + Sync {
    fn record(&self, record: ConfigAuditRecord);
}

/// 不落盘（无审计环境）。
#[derive(Debug, Default)]
pub struct NoopAuditSink;

impl ConfigAuditSink for NoopAuditSink {
    fn record(&self, _record: ConfigAuditRecord) {}
}

/// 测试/嵌入方用：内存记录。
#[derive(Debug, Default)]
pub struct RecordingAuditSink {
    records: Mutex<Vec<ConfigAuditRecord>>,
}

impl RecordingAuditSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<ConfigAuditRecord> {
        self.records
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl ConfigAuditSink for RecordingAuditSink {
    fn record(&self, record: ConfigAuditRecord) {
        if let Ok(mut guard) = self.records.lock() {
            guard.push(record);
        }
    }
}

/// 由 Principal 推导审计 `(source, actor, principal)`。
/// 远程 `asserted` 仅作为模块声明记录，不提升权限。
pub fn audit_identity(principal: &ConfigPrincipal) -> (String, String, String) {
    match principal {
        ConfigPrincipal::Console => (
            "config".to_owned(),
            "cli".to_owned(),
            "atlas:owner".to_owned(),
        ),
        ConfigPrincipal::Plugin { id, .. } => (
            "config".to_owned(),
            format!("plugin:{id}"),
            format!("atlas:plugin:{id}"),
        ),
        ConfigPrincipal::Remote {
            module_session,
            asserted,
            ..
        } => {
            let principal_name = match asserted {
                Some(value) if !value.is_empty() => format!("atlas:module/{value}"),
                _ => "atlas:module".to_owned(),
            };
            (
                "config".to_owned(),
                "module".to_owned(),
                format!("{principal_name} (session={module_session})"),
            )
        }
        ConfigPrincipal::System => (
            "config".to_owned(),
            "system".to_owned(),
            "atlas:watcher".to_owned(),
        ),
    }
}

/// 事件 `source` 字段（`plugin:<id>` / `remote:<principal>` / `console` / `watcher` / `system`）。
pub fn event_source(principal: &ConfigPrincipal) -> String {
    match principal {
        ConfigPrincipal::Console => "cli".to_owned(),
        ConfigPrincipal::Plugin { id, .. } => format!("plugin:{id}"),
        ConfigPrincipal::Remote { asserted, .. } => match asserted {
            Some(value) if !value.is_empty() => format!("remote:{value}"),
            _ => "remote".to_owned(),
        },
        ConfigPrincipal::System => "watcher".to_owned(),
    }
}
