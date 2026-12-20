//! 配置注册表模型：ConfigId、ConfigEntry、能力/权限描述、文件指纹、摘要/描述序列化。

use atlas_core::config::ConfigValue;

use crate::document::{ConfigCategory, ConfigFormat, ConfigSource, ConfigStatus, ReloadStrategy};
use crate::error::ConfigError;
use crate::schema::{schema_summary, ConfigSchema};

/// 配置唯一 ID（`^[a-z][a-z0-9_]*(\.[a-z0-9_][a-z0-9_-]*)+$`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigId(String);

impl ConfigId {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let trimmed = text.trim();
        let valid = !trimmed.is_empty()
            && trimmed.len() <= 128
            && trimmed
                .split('.')
                .all(|segment| !segment.is_empty() && segment.len() <= 64)
            && trimmed
                .chars()
                .next()
                .map(|ch| ch.is_ascii_lowercase())
                .unwrap_or(false)
            && trimmed.chars().all(|ch| {
                ch.is_ascii_lowercase()
                    || ch.is_ascii_digit()
                    || ch == '.'
                    || ch == '_'
                    || ch == '-'
            });
        if valid && trimmed.contains('.') {
            Ok(Self(trimmed.to_owned()))
        } else {
            Err(ConfigError::invalid_argument(format!(
                "配置 ID 非法（需小写字母/数字/._-，含 `.`，1–128 字节）：`{text}`"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn category(&self) -> ConfigCategory {
        ConfigCategory::from_str(self.0.split('.').next().unwrap_or(""))
    }

    /// 是否受保护 ID（普通 config.* 类别权限不适用；不可被 grants 覆盖）。
    pub fn is_protected(&self) -> bool {
        matches!(
            self.0.as_str(),
            "atlas.permission" | "atlas.node" | "atlas.node_settings" | "atlas.runtime"
        )
    }

    /// 是否插件私有配置 ID（`plugin.<id>.config`）及其插件 ID。
    pub fn plugin_owner(&self) -> Option<&str> {
        let parts: Vec<&str> = self.0.split('.').collect();
        if parts.len() == 3 && parts[0] == "plugin" && parts[2] == "config" {
            Some(parts[1])
        } else {
            None
        }
    }
}

impl std::fmt::Display for ConfigId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 配置能力（注册信息的一部分；写权限仍受权限/保护/只读/Schema 约束）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigCapabilities {
    pub readable: bool,
    pub writable: bool,
    pub schema_validated: bool,
    pub reloadable: bool,
    pub runtime_backed: bool,
    /// 未经 Schema 语义校验（只读/受限修改）。
    pub unvalidated: bool,
}

impl ConfigCapabilities {
    pub fn standard(schema_validated: bool) -> Self {
        Self {
            readable: true,
            writable: true,
            schema_validated,
            reloadable: false,
            runtime_backed: false,
            unvalidated: !schema_validated,
        }
    }

    pub fn readonly(schema_validated: bool) -> Self {
        Self {
            readable: true,
            writable: false,
            schema_validated,
            reloadable: false,
            runtime_backed: false,
            unvalidated: !schema_validated,
        }
    }

    pub fn to_value(&self) -> ConfigValue {
        ConfigValue::Map(vec![
            ("readable".to_owned(), ConfigValue::Bool(self.readable)),
            ("writable".to_owned(), ConfigValue::Bool(self.writable)),
            (
                "schema_validated".to_owned(),
                ConfigValue::Bool(self.schema_validated),
            ),
            ("reloadable".to_owned(), ConfigValue::Bool(self.reloadable)),
            (
                "runtime_backed".to_owned(),
                ConfigValue::Bool(self.runtime_backed),
            ),
            (
                "unvalidated".to_owned(),
                ConfigValue::Bool(self.unvalidated),
            ),
        ])
    }
}

/// 注册信息中建议的权限（用于 describe/管理模块展示）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigPermissions {
    pub read: Vec<String>,
    pub write: Vec<String>,
    pub secret_read: Vec<String>,
    pub secret_write: Vec<String>,
    pub reload: Vec<String>,
}

impl ConfigPermissions {
    pub fn to_value(&self) -> ConfigValue {
        ConfigValue::Map(vec![
            (
                "read".to_owned(),
                ConfigValue::List(
                    self.read
                        .iter()
                        .map(|perm| ConfigValue::Str(perm.clone()))
                        .collect(),
                ),
            ),
            (
                "write".to_owned(),
                ConfigValue::List(
                    self.write
                        .iter()
                        .map(|perm| ConfigValue::Str(perm.clone()))
                        .collect(),
                ),
            ),
            (
                "secret_read".to_owned(),
                ConfigValue::List(
                    self.secret_read
                        .iter()
                        .map(|perm| ConfigValue::Str(perm.clone()))
                        .collect(),
                ),
            ),
            (
                "secret_write".to_owned(),
                ConfigValue::List(
                    self.secret_write
                        .iter()
                        .map(|perm| ConfigValue::Str(perm.clone()))
                        .collect(),
                ),
            ),
            (
                "reload".to_owned(),
                ConfigValue::List(
                    self.reload
                        .iter()
                        .map(|perm| ConfigValue::Str(perm.clone()))
                        .collect(),
                ),
            ),
        ])
    }
}

/// 文件指纹（外部修改/替换检测；不用于安全认证）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    pub size: u64,
    pub modified_ms: u64,
    /// Unix inode/dev 或 Windows 文件索引摘要（跨平台尽力而为，可为 None）。
    pub identity: Option<String>,
}

/// 注册来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationOrigin {
    Builtin,
    Discovered,
    Plugin,
    User,
}

impl RegistrationOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            RegistrationOrigin::Builtin => "builtin",
            RegistrationOrigin::Discovered => "discovered",
            RegistrationOrigin::Plugin => "plugin",
            RegistrationOrigin::User => "user",
        }
    }
}

/// 注册的配置项（含运行时状态；内部结构）。
#[derive(Debug, Clone)]
pub struct ConfigEntry {
    pub id: ConfigId,
    pub name: String,
    pub description: Option<String>,
    pub category: ConfigCategory,
    pub format: ConfigFormat,
    pub source: ConfigSource,
    pub schema: Option<ConfigSchema>,
    pub capabilities: ConfigCapabilities,
    pub permissions: ConfigPermissions,
    /// 当前内容 revision（首次成功加载为 1；缺失文件为 0）。
    pub revision: u64,
    /// 运行时已应用到的 revision（不把写文件当生效）。
    pub applied_revision: Option<u64>,
    /// 待应用状态（reload/restart）。
    pub pending_apply: Option<PendingApply>,
    pub status: ConfigStatus,
    pub content_hash: String,
    pub file_fingerprint: Option<FileFingerprint>,
    pub registered_by: RegistrationOrigin,
    pub last_error: Option<ConfigError>,
    /// 是否被显式禁用。
    pub disabled: bool,
}

/// 待应用状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingApply {
    PendingReload { since_revision: u64 },
    PendingRestart { since_revision: u64 },
}

impl PendingApply {
    pub fn as_str(&self) -> &'static str {
        match self {
            PendingApply::PendingReload { .. } => "reload",
            PendingApply::PendingRestart { .. } => "restart",
        }
    }

    pub fn since_revision(&self) -> u64 {
        match self {
            PendingApply::PendingReload { since_revision }
            | PendingApply::PendingRestart { since_revision } => *since_revision,
        }
    }
}

/// 注册请求（内置/测试/未来用户注册）。
#[derive(Debug, Clone)]
pub struct RegisterRequest {
    pub id: ConfigId,
    pub name: String,
    pub description: Option<String>,
    pub category: ConfigCategory,
    pub source: ConfigSource,
    pub schema: Option<ConfigSchema>,
    pub capabilities: ConfigCapabilities,
    pub registered_by: RegistrationOrigin,
}

impl ConfigEntry {
    pub fn summary_value(&self) -> ConfigValue {
        ConfigValue::Map(vec![
            (
                "id".to_owned(),
                ConfigValue::Str(self.id.as_str().to_owned()),
            ),
            ("name".to_owned(), ConfigValue::Str(self.name.clone())),
            (
                "category".to_owned(),
                ConfigValue::Str(self.category.as_str().to_owned()),
            ),
            (
                "format".to_owned(),
                ConfigValue::Str(self.format.as_str().to_owned()),
            ),
            (
                "revision".to_owned(),
                ConfigValue::Int(self.revision.min(i64::MAX as u64) as i64),
            ),
            (
                "status".to_owned(),
                ConfigValue::Str(self.status.as_str().to_owned()),
            ),
            ("capabilities".to_owned(), self.capabilities.to_value()),
        ])
    }

    /// 详细描述（不含 secret 当前值；本地绝对路径不暴露给远程）。
    pub fn description_value(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "id".to_owned(),
                ConfigValue::Str(self.id.as_str().to_owned()),
            ),
            ("name".to_owned(), ConfigValue::Str(self.name.clone())),
            (
                "category".to_owned(),
                ConfigValue::Str(self.category.as_str().to_owned()),
            ),
            (
                "format".to_owned(),
                ConfigValue::Str(self.format.as_str().to_owned()),
            ),
            (
                "revision".to_owned(),
                ConfigValue::Int(self.revision.min(i64::MAX as u64) as i64),
            ),
            (
                "status".to_owned(),
                ConfigValue::Str(self.status.as_str().to_owned()),
            ),
            ("capabilities".to_owned(), self.capabilities.to_value()),
            ("permissions".to_owned(), self.permissions.to_value()),
            ("source".to_owned(), self.source_value()),
            (
                "content_hash".to_owned(),
                ConfigValue::Str(self.content_hash.clone()),
            ),
            (
                "registered_by".to_owned(),
                ConfigValue::Str(self.registered_by.as_str().to_owned()),
            ),
        ];
        if let Some(description) = &self.description {
            fields.push((
                "description".to_owned(),
                ConfigValue::Str(description.clone()),
            ));
        }
        if let Some(applied) = self.applied_revision {
            fields.push((
                "applied_revision".to_owned(),
                ConfigValue::Int(applied.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(pending) = &self.pending_apply {
            fields.push((
                "pending".to_owned(),
                ConfigValue::Str(pending.as_str().to_owned()),
            ));
            fields.push((
                "pending_since_revision".to_owned(),
                ConfigValue::Int(pending.since_revision().min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(schema) = &self.schema {
            fields.push(("schema".to_owned(), schema_summary(schema)));
        } else {
            fields.push(("schema".to_owned(), ConfigValue::Null));
        }
        if let Some(error) = &self.last_error {
            fields.push(("last_error".to_owned(), error.to_json()));
        }
        ConfigValue::Map(fields)
    }

    pub fn source_value(&self) -> ConfigValue {
        match &self.source {
            ConfigSource::File {
                root,
                relative_path,
                format,
            } => ConfigValue::Map(vec![
                ("kind".to_owned(), ConfigValue::Str("file".to_owned())),
                (
                    "root".to_owned(),
                    ConfigValue::Str(root.as_str().to_owned()),
                ),
                (
                    "relative_path".to_owned(),
                    ConfigValue::Str(relative_path.clone()),
                ),
                (
                    "format".to_owned(),
                    ConfigValue::Str(format.as_str().to_owned()),
                ),
            ]),
            ConfigSource::Runtime { provider, key } => ConfigValue::Map(vec![
                ("kind".to_owned(), ConfigValue::Str("runtime".to_owned())),
                ("provider".to_owned(), ConfigValue::Str(provider.clone())),
                ("key".to_owned(), ConfigValue::Str(key.clone())),
            ]),
            ConfigSource::Virtual { provider } => ConfigValue::Map(vec![
                ("kind".to_owned(), ConfigValue::Str("virtual".to_owned())),
                ("provider".to_owned(), ConfigValue::Str(provider.clone())),
            ]),
        }
    }
}

/// 摘要/注册序列化辅助。
pub fn entries_to_json(entries: &[ConfigEntry]) -> ConfigValue {
    ConfigValue::List(entries.iter().map(|entry| entry.summary_value()).collect())
}

/// 从 entry 推导默认 reload 策略（字段级可由 Schema 覆盖；此处为 Config 级兜底）。
pub fn entry_reload_strategy(entry: &ConfigEntry) -> ReloadStrategy {
    if let Some(schema) = &entry.schema {
        if let Some(strategy) = schema.reload_strategy_for(&crate::value::ConfigPath::root()) {
            return strategy;
        }
    }
    if entry.capabilities.runtime_backed {
        ReloadStrategy::None
    } else {
        ReloadStrategy::None
    }
}

pub type ConfigRevision = u64;
