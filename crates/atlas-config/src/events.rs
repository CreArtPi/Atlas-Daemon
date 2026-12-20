//! 配置事件（`atlas.config.*`）；payload 脱敏（不含 secret 值）。

use atlas_core::config::ConfigValue;

use crate::error::ConfigError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigEventKind {
    Registered,
    Discovered,
    Changed,
    ExternalChanged,
    ReloadRequested,
    Reloaded,
    ValidationFailed,
    Conflict,
    BackupCreated,
    Rollback,
}

impl ConfigEventKind {
    pub fn name(self) -> &'static str {
        match self {
            ConfigEventKind::Registered => "atlas.config.registered",
            ConfigEventKind::Discovered => "atlas.config.discovered",
            ConfigEventKind::Changed => "atlas.config.changed",
            ConfigEventKind::ExternalChanged => "atlas.config.external_changed",
            ConfigEventKind::ReloadRequested => "atlas.config.reload_requested",
            ConfigEventKind::Reloaded => "atlas.config.reloaded",
            ConfigEventKind::ValidationFailed => "atlas.config.validation_failed",
            ConfigEventKind::Conflict => "atlas.config.conflict",
            ConfigEventKind::BackupCreated => "atlas.config.backup_created",
            ConfigEventKind::Rollback => "atlas.config.rollback",
        }
    }
}

/// 配置事件（payload 为脱敏 JSON 映射；供事件总线/直投/审计使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigEvent {
    pub kind: ConfigEventKind,
    pub config_id: Option<String>,
    pub revision: Option<u64>,
    pub revision_before: Option<u64>,
    pub changed_paths: Vec<String>,
    pub source: String,
    pub timestamp_ms: u64,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub persisted: Option<bool>,
    pub applied: Option<bool>,
    pub pending: Option<String>,
    pub valid: Option<bool>,
    pub error: Option<ConfigError>,
    /// 附加脱敏信息（如 rollback_of、backup_id）；不得含 secret 值。
    pub extra: Vec<(String, ConfigValue)>,
}

impl ConfigEvent {
    pub fn new(
        kind: ConfigEventKind,
        config_id: Option<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            config_id,
            revision: None,
            revision_before: None,
            changed_paths: Vec::new(),
            source: source.into(),
            timestamp_ms: crate::audit::now_ms(),
            request_id: None,
            trace_id: None,
            persisted: None,
            applied: None,
            pending: None,
            valid: None,
            error: None,
            extra: Vec::new(),
        }
    }

    pub fn changed(
        config_id: &str,
        revision_before: Option<u64>,
        revision: u64,
        changed_paths: Vec<String>,
        source: impl Into<String>,
        persisted: bool,
        applied: bool,
        pending: Option<&str>,
    ) -> Self {
        Self {
            kind: ConfigEventKind::Changed,
            config_id: Some(config_id.to_owned()),
            revision: Some(revision),
            revision_before,
            changed_paths,
            source: source.into(),
            timestamp_ms: crate::audit::now_ms(),
            request_id: None,
            trace_id: None,
            persisted: Some(persisted),
            applied: Some(applied),
            pending: pending.map(str::to_owned),
            valid: Some(true),
            error: None,
            extra: Vec::new(),
        }
    }

    pub fn with_request(mut self, request_id: Option<String>, trace_id: Option<String>) -> Self {
        self.request_id = request_id;
        self.trace_id = trace_id;
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: ConfigValue) -> Self {
        self.extra.push((key.into(), value));
        self
    }

    pub fn to_value(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "event".to_owned(),
                ConfigValue::Str(self.kind.name().to_owned()),
            ),
            ("source".to_owned(), ConfigValue::Str(self.source.clone())),
            (
                "timestamp".to_owned(),
                ConfigValue::Int(self.timestamp_ms.min(i64::MAX as u64) as i64),
            ),
            (
                "changed_paths".to_owned(),
                ConfigValue::List(
                    self.changed_paths
                        .iter()
                        .map(|path| ConfigValue::Str(path.clone()))
                        .collect(),
                ),
            ),
        ];
        if let Some(id) = &self.config_id {
            fields.push(("config_id".to_owned(), ConfigValue::Str(id.clone())));
        }
        if let Some(revision) = self.revision {
            fields.push((
                "revision".to_owned(),
                ConfigValue::Int(revision.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(before) = self.revision_before {
            fields.push((
                "revision_before".to_owned(),
                ConfigValue::Int(before.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(request_id) = &self.request_id {
            fields.push((
                "request_id".to_owned(),
                ConfigValue::Str(request_id.clone()),
            ));
        }
        if let Some(trace_id) = &self.trace_id {
            fields.push(("trace_id".to_owned(), ConfigValue::Str(trace_id.clone())));
        }
        if let Some(persisted) = self.persisted {
            fields.push(("persisted".to_owned(), ConfigValue::Bool(persisted)));
        }
        if let Some(applied) = self.applied {
            fields.push(("applied".to_owned(), ConfigValue::Bool(applied)));
        }
        if let Some(pending) = &self.pending {
            fields.push(("pending".to_owned(), ConfigValue::Str(pending.clone())));
        }
        if let Some(valid) = self.valid {
            fields.push(("valid".to_owned(), ConfigValue::Bool(valid)));
        }
        if let Some(error) = &self.error {
            fields.push(("error".to_owned(), error.to_json()));
        }
        for (key, value) in &self.extra {
            fields.push((key.clone(), value.clone()));
        }
        ConfigValue::Map(fields)
    }

    pub fn to_json(&self) -> String {
        crate::json::to_json(&self.to_value())
    }
}
