//! ConfigService：统一配置读取、校验、修改、历史、备份、回滚、审计与事件队列。
//!
//! Phase 1 同步实现：单文件原子提交（临时文件 + fsync + rename）、revision/hash 冲突检测、
//! 进程内 + 跨进程锁、Schema 校验、secret 脱敏、dry-run、历史/备份/回滚。
//! 所有调用方（CLI；Phase 3 插件；Phase 4 远程）都经本服务，不各自实现文件读写。

use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use atlas_core::config::{Config, ConfigValue};
use sha2::{Digest, Sha256};

use crate::audit::{audit_identity, event_source, now_ms, ConfigAuditRecord, ConfigAuditSink};
use crate::builtins;
use crate::discovery::{self, DiscoveredConfig, DiscoveryOptions, DiscoveryReport};
use crate::document::{
    ConfigCategory, ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, ConfigStatus,
    ConfigWarning, IssueSeverity, ProviderCapabilities, ReloadStrategy, RewritePolicy, SourceRoot,
    TextEncoding, ValidationIssue, ValidationResult,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::events::{ConfigEvent, ConfigEventKind};
use crate::permissions::{self, ConfigOperation, ConfigPrincipal, RemoteConfigPolicy};
use crate::provider::{ConfigProvider, Limits, ProviderRegistry};
use crate::registry::{
    ConfigCapabilities, ConfigEntry, ConfigId, ConfigPermissions, FileFingerprint, PendingApply,
    RegisterRequest, RegistrationOrigin,
};
use crate::schema::{default_for_path, validate_value, ConfigSchema};
use crate::value::{diff_values, get_value, normalize_path_for_format, ConfigPath, ValueDiff};

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 节点侧 Hub 配置（`config.yml` → `config_hub.*`；Phase 1 可选，缺省按默认）。
#[derive(Debug, Clone)]
pub struct ConfigHubOptions {
    pub max_file_bytes: usize,
    pub max_depth: usize,
    pub history_keep: usize,
    pub backup_keep: usize,
    pub require_backup: bool,
    pub unvalidated_write: bool,
    pub max_lock_wait_ms: u64,
    pub audit_dry_run: bool,
    pub remote: RemoteConfigPolicy,
    /// Phase 2：Minecraft/Atlas 自动发现选项（`config_hub.discovery.*` + `working_directory`）。
    pub discovery: DiscoveryOptions,
    /// Phase 2：主循环 watcher（`config_hub.watch.*`）。
    pub watch_enabled: bool,
    pub watch_interval_seconds: u64,
    /// Phase 2：主循环自动 reload/restart 开关（默认 false；显式 `config apply` 才应用）。
    pub auto_restart: bool,
    pub auto_reload: bool,
}

impl Default for ConfigHubOptions {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_depth: 32,
            history_keep: 200,
            backup_keep: 20,
            require_backup: true,
            unvalidated_write: false,
            max_lock_wait_ms: 2000,
            audit_dry_run: true,
            remote: RemoteConfigPolicy::default(),
            discovery: DiscoveryOptions::default(),
            watch_enabled: true,
            watch_interval_seconds: 2,
            auto_restart: false,
            auto_reload: false,
        }
    }
}

impl ConfigHubOptions {
    /// 从旧 `Config`（`config.yml`）读取 `config_hub.*`；缺失/非法回退默认。
    pub fn from_legacy_config(config: &Config) -> Self {
        let defaults = Self::default();
        let bool_at = |key: &str, default: bool| config.get_bool(key).unwrap_or(default);
        let u64_at = |key: &str, default: u64| -> u64 {
            match config.get(key) {
                Some(ConfigValue::Int(value)) if *value >= 0 => *value as u64,
                Some(ConfigValue::Str(text)) => text.trim().parse::<u64>().unwrap_or(default),
                _ => default,
            }
        };
        let list_at = |key: &str| -> Vec<String> {
            match config.get(key) {
                Some(ConfigValue::List(items)) => items
                    .iter()
                    .filter_map(ConfigValue::as_str)
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
                    .collect(),
                Some(ConfigValue::Str(text)) => text
                    .split(',')
                    .map(|part| part.trim().to_owned())
                    .filter(|part| !part.is_empty())
                    .collect(),
                _ => Vec::new(),
            }
        };
        Self {
            max_file_bytes: u64_at("config_hub.max_file_bytes", defaults.max_file_bytes as u64)
                .clamp(1024, 16 * 1024 * 1024) as usize,
            max_depth: u64_at("config_hub.max_depth", defaults.max_depth as u64).clamp(1, 128)
                as usize,
            history_keep: u64_at("config_hub.history_keep", defaults.history_keep as u64)
                .clamp(1, 10_000) as usize,
            backup_keep: u64_at("config_hub.backup_keep", defaults.backup_keep as u64)
                .clamp(1, 10_000) as usize,
            require_backup: bool_at("config_hub.require_backup", defaults.require_backup),
            unvalidated_write: bool_at("config_hub.unvalidated_write", defaults.unvalidated_write),
            max_lock_wait_ms: u64_at("config_hub.max_lock_wait_ms", defaults.max_lock_wait_ms)
                .clamp(1, 60_000),
            audit_dry_run: bool_at("config_hub.audit_dry_run", defaults.audit_dry_run),
            remote: RemoteConfigPolicy {
                enabled: bool_at("config_hub.remote.enabled", defaults.remote.enabled),
                allow_write: bool_at("config_hub.remote.allow_write", defaults.remote.allow_write),
                allow_secret: bool_at(
                    "config_hub.remote.allow_secret",
                    defaults.remote.allow_secret,
                ),
                allow_protected: bool_at(
                    "config_hub.remote.allow_protected",
                    defaults.remote.allow_protected,
                ),
                allowed_categories: list_at("config_hub.remote.allowed_categories"),
                allowed_ids: list_at("config_hub.remote.allowed_ids"),
            },
            discovery: DiscoveryOptions {
                working_directory: config.get_str("working_directory").map(str::to_owned),
                extra_roots: list_at("config_hub.discovery.extra_roots"),
                max_files: u64_at("config_hub.discovery.max_files", 300).clamp(1, 5000) as usize,
                max_depth: u64_at("config_hub.discovery.max_depth", 6).clamp(1, 32) as usize,
                max_file_bytes: defaults.discovery.max_file_bytes,
            },
            watch_enabled: bool_at("config_hub.watch.enabled", defaults.watch_enabled),
            watch_interval_seconds: u64_at(
                "config_hub.watch.interval_seconds",
                defaults.watch_interval_seconds,
            )
            .clamp(0, 3600),
            auto_restart: bool_at("config_hub.reload.auto_restart", defaults.auto_restart),
            auto_reload: bool_at("config_hub.reload.auto_reload", defaults.auto_reload),
        }
    }

    pub fn limits(&self) -> Limits {
        Limits {
            max_file_bytes: self.max_file_bytes,
            max_depth: self.max_depth,
            max_items: 200_000,
            max_value_bytes: 256 * 1024,
        }
    }
}

/// 请求上下文：身份 + 请求/追踪 ID。
#[derive(Debug, Clone)]
pub struct ConfigContext {
    pub principal: ConfigPrincipal,
    pub request_id: String,
    pub trace_id: String,
    /// 旧路径（`config.yml`/`permission.yml` 兼容适配器）的审计身份覆盖：
    /// `(source, actor, principal)`（与 `audit_identity` 返回顺序一致）。
    /// 仅由受信任的桥接层设置；不影响权限判定（仍使用 `principal`）。
    pub legacy_identity: Option<(String, String, String)>,
}

impl ConfigContext {
    pub fn new(principal: ConfigPrincipal) -> Self {
        let request_id = format!(
            "req-{}-{}",
            now_ms(),
            REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            principal,
            trace_id: request_id.clone(),
            request_id,
            legacy_identity: None,
        }
    }

    /// 本地 CLI/控制台操作者（owner；仍审计）。
    pub fn console() -> Self {
        Self::new(ConfigPrincipal::Console)
    }

    pub fn with_ids(mut self, request_id: impl Into<String>, trace_id: impl Into<String>) -> Self {
        self.request_id = request_id.into();
        self.trace_id = trace_id.into();
        self
    }

    /// 兼容适配器：使用 `System` 权限但按旧路径的 actor/principal/source 审计（不提升权限判定）。
    pub fn legacy(
        actor: impl Into<String>,
        principal: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        let mut context = Self::new(ConfigPrincipal::System);
        let actor = actor.into();
        let principal = principal.into();
        let source = source.into();
        context.legacy_identity = Some((source, actor, principal));
        context
    }

    /// 兼容适配器 + 指定 request/trace ID。
    pub fn legacy_with_ids(
        actor: impl Into<String>,
        principal: impl Into<String>,
        source: impl Into<String>,
        request_id: impl Into<String>,
        trace_id: impl Into<String>,
    ) -> Self {
        Self::legacy(actor, principal, source).with_ids(request_id, trace_id)
    }
}

fn context_identity(ctx: &ConfigContext) -> (String, String, String) {
    ctx.legacy_identity
        .clone()
        .unwrap_or_else(|| audit_identity(&ctx.principal))
}

fn context_source(ctx: &ConfigContext) -> String {
    ctx.legacy_identity
        .as_ref()
        .map(|(source, _, _)| source.clone())
        .unwrap_or_else(|| event_source(&ctx.principal))
}

/// `get` 结果（含 revision/生效状态与脱敏标记）。
#[derive(Debug, Clone)]
pub struct ConfigGetResult {
    pub config_id: String,
    pub revision: u64,
    pub value: ConfigValue,
    pub redacted: bool,
    pub schema_validated: bool,
    pub applied_revision: Option<u64>,
    pub pending: Option<String>,
    pub status: String,
    pub default: Option<ConfigValue>,
    pub requested_path: Option<String>,
}

impl ConfigGetResult {
    pub fn to_value(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "config_id".to_owned(),
                ConfigValue::Str(self.config_id.clone()),
            ),
            (
                "revision".to_owned(),
                ConfigValue::Int(self.revision.min(i64::MAX as u64) as i64),
            ),
            ("value".to_owned(), self.value.clone()),
            ("redacted".to_owned(), ConfigValue::Bool(self.redacted)),
            (
                "schema_validated".to_owned(),
                ConfigValue::Bool(self.schema_validated),
            ),
            ("status".to_owned(), ConfigValue::Str(self.status.clone())),
        ];
        if let Some(applied) = self.applied_revision {
            fields.push((
                "applied_revision".to_owned(),
                ConfigValue::Int(applied.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(pending) = &self.pending {
            fields.push(("pending".to_owned(), ConfigValue::Str(pending.clone())));
        }
        if let Some(default) = &self.default {
            fields.push(("default".to_owned(), default.clone()));
        }
        if let Some(path) = &self.requested_path {
            fields.push(("path".to_owned(), ConfigValue::Str(path.clone())));
        }
        ConfigValue::Map(fields)
    }
}

/// 修改结果（结构化；`persisted=true` 不代表运行时已生效）。
#[derive(Debug, Clone)]
pub struct ConfigMutationResult {
    pub config_id: String,
    pub operation: String,
    pub persisted: bool,
    pub dry_run: bool,
    pub revision_before: Option<u64>,
    pub revision: Option<u64>,
    pub changed_paths: Vec<String>,
    pub diff: Option<ConfigValue>,
    pub warnings: Vec<ConfigWarning>,
    pub persisted_state: String,
    pub applied: bool,
    pub apply_state: String,
    pub pending: Option<String>,
    pub reload_strategy: Option<String>,
    pub restart_required: bool,
    pub backup: Option<ConfigValue>,
    pub validation: Option<ConfigValue>,
}

impl ConfigMutationResult {
    pub fn to_value(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "config_id".to_owned(),
                ConfigValue::Str(self.config_id.clone()),
            ),
            (
                "operation".to_owned(),
                ConfigValue::Str(self.operation.clone()),
            ),
            ("ok".to_owned(), ConfigValue::Bool(true)),
            ("persisted".to_owned(), ConfigValue::Bool(self.persisted)),
            ("dry_run".to_owned(), ConfigValue::Bool(self.dry_run)),
            (
                "changed_paths".to_owned(),
                ConfigValue::List(
                    self.changed_paths
                        .iter()
                        .map(|path| ConfigValue::Str(path.clone()))
                        .collect(),
                ),
            ),
            (
                "warnings".to_owned(),
                ConfigValue::List(
                    self.warnings
                        .iter()
                        .map(|warning| {
                            let mut map = vec![
                                ("code".to_owned(), ConfigValue::Str(warning.code.clone())),
                                (
                                    "message".to_owned(),
                                    ConfigValue::Str(warning.message.clone()),
                                ),
                            ];
                            if let Some(path) = &warning.path {
                                map.push(("path".to_owned(), ConfigValue::Str(path.clone())));
                            }
                            ConfigValue::Map(map)
                        })
                        .collect(),
                ),
            ),
            (
                "persisted_state".to_owned(),
                ConfigValue::Str(self.persisted_state.clone()),
            ),
            ("applied".to_owned(), ConfigValue::Bool(self.applied)),
            (
                "apply_state".to_owned(),
                ConfigValue::Str(self.apply_state.clone()),
            ),
            (
                "restart_required".to_owned(),
                ConfigValue::Bool(self.restart_required),
            ),
        ];
        if let Some(before) = self.revision_before {
            fields.push((
                "revision_before".to_owned(),
                ConfigValue::Int(before.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(revision) = self.revision {
            fields.push((
                "revision".to_owned(),
                ConfigValue::Int(revision.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(diff) = &self.diff {
            fields.push(("diff".to_owned(), diff.clone()));
        }
        if let Some(pending) = &self.pending {
            fields.push(("pending".to_owned(), ConfigValue::Str(pending.clone())));
        }
        if let Some(strategy) = &self.reload_strategy {
            fields.push((
                "reload_strategy".to_owned(),
                ConfigValue::Str(strategy.clone()),
            ));
        }
        if let Some(backup) = &self.backup {
            fields.push(("backup".to_owned(), backup.clone()));
        }
        if let Some(validation) = &self.validation {
            fields.push(("validation".to_owned(), validation.clone()));
        }
        ConfigValue::Map(fields)
    }
}

/// `config reload` / `config apply` 的离线/进程内结果（不把写文件当运行时生效）。
#[derive(Debug, Clone)]
pub struct ConfigApplyResult {
    pub config_id: String,
    pub operation: String,
    pub revision: u64,
    pub applied_revision: Option<u64>,
    pub applied: bool,
    pub pending: Option<String>,
    pub apply_state: String,
    pub restart_required: bool,
    pub restart_requested: bool,
    pub already_applied: bool,
    pub reload_strategy: Option<String>,
    pub message: String,
}

impl ConfigApplyResult {
    pub fn to_value(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "config_id".to_owned(),
                ConfigValue::Str(self.config_id.clone()),
            ),
            (
                "operation".to_owned(),
                ConfigValue::Str(self.operation.clone()),
            ),
            ("ok".to_owned(), ConfigValue::Bool(true)),
            (
                "revision".to_owned(),
                ConfigValue::Int(self.revision.min(i64::MAX as u64) as i64),
            ),
            ("applied".to_owned(), ConfigValue::Bool(self.applied)),
            (
                "apply_state".to_owned(),
                ConfigValue::Str(self.apply_state.clone()),
            ),
            (
                "restart_required".to_owned(),
                ConfigValue::Bool(self.restart_required),
            ),
            (
                "restart_requested".to_owned(),
                ConfigValue::Bool(self.restart_requested),
            ),
            (
                "already_applied".to_owned(),
                ConfigValue::Bool(self.already_applied),
            ),
            ("message".to_owned(), ConfigValue::Str(self.message.clone())),
        ];
        if let Some(applied) = self.applied_revision {
            fields.push((
                "applied_revision".to_owned(),
                ConfigValue::Int(applied.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(pending) = &self.pending {
            fields.push(("pending".to_owned(), ConfigValue::Str(pending.clone())));
        }
        if let Some(strategy) = &self.reload_strategy {
            fields.push((
                "reload_strategy".to_owned(),
                ConfigValue::Str(strategy.clone()),
            ));
        }
        ConfigValue::Map(fields)
    }
}

/// `mark_applied` 的模式：`Reload` 只清除待重载；`Restart` 清除待重启（重启已执行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    Reload,
    Restart,
    /// 节点启动装载：`atlas.node` 已由节点加载（服务端尚未启动），清 pending 并标记 applied。
    Startup,
}

/// `config discover` 结果（发现候选 + 注册情况）。
#[derive(Debug, Clone)]
pub struct ConfigDiscoveryResult {
    pub report: DiscoveryReport,
    pub newly_registered: Vec<String>,
    pub already_registered: Vec<String>,
}

impl ConfigDiscoveryResult {
    pub fn to_value(&self) -> ConfigValue {
        let mut value = self.report.to_value();
        if let ConfigValue::Map(fields) = &mut value {
            fields.push((
                "newly_registered".to_owned(),
                ConfigValue::List(
                    self.newly_registered
                        .iter()
                        .map(|id| ConfigValue::Str(id.clone()))
                        .collect(),
                ),
            ));
            fields.push((
                "already_registered".to_owned(),
                ConfigValue::List(
                    self.already_registered
                        .iter()
                        .map(|id| ConfigValue::Str(id.clone()))
                        .collect(),
                ),
            ));
        }
        value
    }
}

/// 显式备份记录。
#[derive(Debug, Clone)]
pub struct BackupRecord {
    pub backup_id: String,
    pub config_id: String,
    pub revision: u64,
    pub relative_path: String,
    pub created_ms: u64,
    pub size: usize,
    pub content_hash: String,
}

impl BackupRecord {
    pub fn to_value(&self) -> ConfigValue {
        ConfigValue::Map(vec![
            (
                "backup_id".to_owned(),
                ConfigValue::Str(self.backup_id.clone()),
            ),
            (
                "config_id".to_owned(),
                ConfigValue::Str(self.config_id.clone()),
            ),
            (
                "revision".to_owned(),
                ConfigValue::Int(self.revision.min(i64::MAX as u64) as i64),
            ),
            (
                "relative_path".to_owned(),
                ConfigValue::Str(self.relative_path.clone()),
            ),
            (
                "created_ms".to_owned(),
                ConfigValue::Int(self.created_ms.min(i64::MAX as u64) as i64),
            ),
            ("size".to_owned(), ConfigValue::Int(self.size as i64)),
            (
                "content_hash".to_owned(),
                ConfigValue::Str(self.content_hash.clone()),
            ),
        ])
    }
}

/// diff 结果。
#[derive(Debug, Clone)]
pub struct ConfigDiffResult {
    pub config_id: String,
    pub from_revision: u64,
    pub to_revision: u64,
    pub changed_paths: Vec<String>,
    pub diff: ConfigValue,
}

impl ConfigDiffResult {
    pub fn to_value(&self) -> ConfigValue {
        ConfigValue::Map(vec![
            (
                "config_id".to_owned(),
                ConfigValue::Str(self.config_id.clone()),
            ),
            (
                "from_revision".to_owned(),
                ConfigValue::Int(self.from_revision.min(i64::MAX as u64) as i64),
            ),
            (
                "to_revision".to_owned(),
                ConfigValue::Int(self.to_revision.min(i64::MAX as u64) as i64),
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
            ("diff".to_owned(), self.diff.clone()),
        ])
    }
}

#[derive(Debug, Clone)]
struct EntryRuntime {
    entry: ConfigEntry,
    doc: Option<ConfigDocument>,
    path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct PersistedState {
    revision: u64,
    content_hash: String,
    applied_revision: Option<u64>,
    pending: Option<String>,
}

#[derive(Debug, Default)]
struct ServiceState {
    entries: BTreeMap<String, EntryRuntime>,
    order: Vec<String>,
}

struct Inner {
    workdir: PathBuf,
    state_dir: PathBuf,
    options: ConfigHubOptions,
    audit: Arc<dyn ConfigAuditSink>,
    providers: RwLock<ProviderRegistry>,
    state: Mutex<ServiceState>,
    events: Mutex<Vec<ConfigEvent>>,
}

/// 统一配置服务（共享句柄：`Arc<ConfigService>`）。
#[derive(Clone)]
pub struct ConfigService {
    inner: Arc<Inner>,
}

impl ConfigService {
    /// 打开工作目录：从 `config.yml` 的 `config_hub.*` 读取选项；注册内置 Atlas 配置。
    pub fn open(
        workdir: impl Into<PathBuf>,
        audit: Arc<dyn ConfigAuditSink>,
    ) -> ConfigResult<Self> {
        let workdir = workdir.into();
        let legacy = fs::read_to_string(workdir.join("config.yml"))
            .ok()
            .and_then(|text| Config::parse(&text).ok())
            .unwrap_or_default();
        let options = ConfigHubOptions::from_legacy_config(&legacy);
        Self::open_with_options(workdir, options, audit)
    }

    pub fn open_with_options(
        workdir: impl Into<PathBuf>,
        options: ConfigHubOptions,
        audit: Arc<dyn ConfigAuditSink>,
    ) -> ConfigResult<Self> {
        let workdir = workdir.into();
        let state_dir = workdir.join(".atlas").join("config-hub");
        for dir in [
            state_dir.clone(),
            state_dir.join("history"),
            state_dir.join("backups"),
            state_dir.join("manual-backups"),
            state_dir.join("locks"),
        ] {
            fs::create_dir_all(&dir).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigWriteFailed,
                    format!("创建 Config Hub 状态目录失败 {}：{error}", dir.display()),
                )
            })?;
        }
        let service = Self {
            inner: Arc::new(Inner {
                workdir,
                state_dir,
                options,
                audit,
                providers: RwLock::new(ProviderRegistry::builtin()),
                state: Mutex::new(ServiceState::default()),
                events: Mutex::new(Vec::new()),
            }),
        };
        service.bootstrap()?;
        Ok(service)
    }

    pub fn workdir(&self) -> &Path {
        &self.inner.workdir
    }

    pub fn options(&self) -> &ConfigHubOptions {
        &self.inner.options
    }

    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }

    /// 注册或替换一个格式 Provider；后续读取/校验/编辑立即使用新的注册表。
    /// 重复注册同一种格式以最后一次为准。
    pub fn register_provider(&self, provider: Arc<dyn ConfigProvider>) {
        self.inner
            .providers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .register(provider);
    }

    /// 取当前已注册的格式 Provider；读锁只用于克隆 `Arc`，不跨解析/写文件持有。
    fn provider(&self, format: &ConfigFormat) -> ConfigResult<Arc<dyn ConfigProvider>> {
        self.inner
            .providers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .require(format)
    }

    // ---------------- 初始化/状态 ----------------

    fn bootstrap(&self) -> ConfigResult<()> {
        let persisted = self.load_state();
        let builtin_specs = [
            (
                "atlas.node",
                "Atlas 节点配置",
                "config.yml（MCDR 兼容键名 + Atlas 扩展键）",
                "config.yml",
                ConfigFormat::Yaml,
            ),
            (
                "atlas.node_settings",
                "Atlas 节点侧设置",
                ".atlas/node.yml（节点日志保留等）",
                ".atlas/node.yml",
                ConfigFormat::Yaml,
            ),
            (
                "atlas.permission",
                "Atlas 权限文件",
                "permission.yml（MCDR 兼容权限等级列表；受保护，写需 config.permissions.write）",
                "permission.yml",
                ConfigFormat::Yaml,
            ),
        ];
        let mut external_events: Vec<ConfigEvent> = Vec::new();
        let mut builtin_ids: Vec<String> = Vec::new();
        for (id, name, description, relative, format) in builtin_specs {
            let id_value = ConfigId::parse(id)?;
            let schema = builtins::builtin_schema(id);
            let path = self.inner.workdir.join(relative);
            let saved = persisted.get(id);
            let runtime = self.load_or_placeholder(
                RegisterRequest {
                    id: id_value.clone(),
                    name: name.to_owned(),
                    description: Some(description.to_owned()),
                    category: ConfigCategory::Atlas,
                    source: ConfigSource::File {
                        root: SourceRoot::Workdir,
                        relative_path: relative.to_owned(),
                        format,
                    },
                    schema,
                    capabilities: ConfigCapabilities::standard(true),
                    registered_by: RegistrationOrigin::Builtin,
                },
                &path,
                saved,
                &mut external_events,
            )?;
            self.inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?
                .entries
                .insert(id.to_owned(), runtime);
            builtin_ids.push(id.to_owned());
        }
        // 运行时只读视图
        let runtime_schema = builtins::builtin_schema("atlas.runtime");
        let runtime_value = builtins::runtime_snapshot();
        let runtime_doc = ConfigDocument::new(
            ConfigFormat::Runtime,
            runtime_value.clone(),
            String::new(),
            TextEncoding::Utf8,
            crate::document::TextStyle::default(),
            crate::document::SyntaxTree::Runtime,
        );
        let runtime_entry = ConfigEntry {
            id: ConfigId::parse("atlas.runtime")?,
            name: "Atlas 运行时视图".to_owned(),
            description: Some(
                "只读运行时状态（server_running/server_pid/players_online 等；由主循环刷新；不落盘）"
                    .to_owned(),
            ),
            category: ConfigCategory::Atlas,
            format: ConfigFormat::Runtime,
            source: ConfigSource::Runtime {
                provider: "atlas.runtime".to_owned(),
                key: "snapshot".to_owned(),
            },
            schema: runtime_schema,
            capabilities: ConfigCapabilities::readonly(true),
            permissions: builtins::builtin_permissions("atlas.runtime"),
            revision: 1,
            applied_revision: Some(1),
            pending_apply: None,
            status: ConfigStatus::Ready,
            content_hash: sha256_hex(crate::json::to_json(&runtime_value).as_bytes()),
            file_fingerprint: None,
            registered_by: RegistrationOrigin::Builtin,
            last_error: None,
            disabled: false,
        };
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            state.entries.insert(
                "atlas.runtime".to_owned(),
                EntryRuntime {
                    entry: runtime_entry,
                    doc: Some(runtime_doc),
                    path: None,
                },
            );
        }
        // Phase 2：自动发现并注册 Minecraft/Atlas 配置（发现不授予写权限；泛发现默认只读/未校验）。
        let report = match discovery::discover(&self.inner.workdir, &self.inner.options.discovery) {
            Ok(report) => report,
            Err(error) => {
                eprintln!("[config-hub] 配置发现失败（继续启动）：{error}");
                DiscoveryReport::default()
            }
        };
        let mut discovered_ids: Vec<String> = Vec::new();
        for candidate in report.configs {
            if builtin_ids.iter().any(|id| id == candidate.id.as_str()) {
                continue;
            }
            let already = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?
                .entries
                .contains_key(candidate.id.as_str());
            if already {
                continue;
            }
            let schema = candidate
                .schema_id
                .as_deref()
                .and_then(builtins::builtin_schema);
            let is_known = candidate.known && schema.is_some();
            let capabilities = ConfigCapabilities {
                readable: true,
                writable: if is_known {
                    true
                } else {
                    self.inner.options.unvalidated_write
                },
                schema_validated: schema.is_some(),
                reloadable: false,
                runtime_backed: false,
                unvalidated: schema.is_none(),
            };
            let request = RegisterRequest {
                id: candidate.id.clone(),
                name: candidate.name.clone(),
                description: Some(candidate.description.clone()),
                category: candidate.category.clone(),
                source: ConfigSource::File {
                    root: candidate.root.clone(),
                    relative_path: candidate.relative_path.clone(),
                    format: candidate.format.clone(),
                },
                schema,
                capabilities,
                registered_by: if is_known {
                    RegistrationOrigin::Builtin
                } else {
                    RegistrationOrigin::Discovered
                },
            };
            let path = self.inner.workdir.join(&candidate.relative_path);
            let saved = persisted.get(candidate.id.as_str());
            let runtime = self.load_or_placeholder(request, &path, saved, &mut external_events)?;
            self.inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?
                .entries
                .insert(candidate.id.as_str().to_owned(), runtime);
            discovered_ids.push(candidate.id.as_str().to_owned());
        }
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            let mut order = builtin_ids;
            order.push("atlas.runtime".to_owned());
            order.extend(discovered_ids);
            state.order = order;
        }
        if !external_events.is_empty() {
            if let Ok(mut events) = self.inner.events.lock() {
                events.extend(external_events);
            }
        }
        self.save_state()?;
        Ok(())
    }

    fn load_or_placeholder(
        &self,
        request: RegisterRequest,
        path: &Path,
        saved: Option<&PersistedState>,
        external_events: &mut Vec<ConfigEvent>,
    ) -> ConfigResult<EntryRuntime> {
        let mut entry = ConfigEntry {
            id: request.id.clone(),
            name: request.name.clone(),
            description: request.description.clone(),
            category: request.category.clone(),
            format: request.source.format(),
            source: request.source.clone(),
            schema: request.schema.clone(),
            capabilities: request.capabilities,
            permissions: ConfigPermissions::default(),
            revision: 0,
            applied_revision: None,
            pending_apply: None,
            status: ConfigStatus::NotFound,
            content_hash: String::new(),
            file_fingerprint: None,
            registered_by: request.registered_by,
            last_error: None,
            disabled: false,
        };
        entry.permissions = suggested_permissions(&entry.id, &entry.category);
        if !path.exists() {
            entry.capabilities = ConfigCapabilities {
                readable: false,
                writable: false,
                schema_validated: false,
                reloadable: false,
                runtime_backed: false,
                unvalidated: true,
            };
            entry.last_error = Some(
                ConfigError::new(
                    ConfigErrorCode::ConfigNotFound,
                    format!(
                        "配置文件不存在：{}（可先运行 atlas-cli init）",
                        path.display()
                    ),
                )
                .with_config_id(entry.id.as_str()),
            );
            return Ok(EntryRuntime {
                entry,
                doc: None,
                path: Some(path.to_path_buf()),
            });
        }
        let bytes = fs::read(path).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("读取配置失败 {}：{error}", path.display()),
            )
            .with_config_id(entry.id.as_str())
        })?;
        let (text, encoding) = decode_text(&bytes, &entry.format)?;
        let hash = sha256_hex(&bytes);
        let provider = self.provider(&entry.format)?;
        let limits = self.inner.options.limits();
        let load_result = provider.load(&entry.source, &text, encoding, &limits);
        let previous = saved;
        let (revision, applied_revision, pending, external_changed, external_valid) = match previous
        {
            // 初始基线：当前磁盘内容视为节点基线（applied_revision=revision）；后续变更才进入 pending。
            None => (1u64, Some(1u64), None, false, true),
            Some(saved) => {
                if saved.content_hash == hash {
                    let applied = saved.applied_revision.or(Some(saved.revision.max(1)));
                    (
                        saved.revision.max(1),
                        applied,
                        saved.pending.as_deref().map(parse_pending).unwrap_or(None),
                        false,
                        true,
                    )
                } else {
                    // 外部修改：有效文件 → revision+1；解析失败 → 不推进有效 revision
                    let new_revision = saved.revision.saturating_add(1).max(2);
                    let pending =
                        pending_from_strategy(entry.schema.as_ref(), &[ConfigPath::root()])
                            .and_then(|strategy| match strategy {
                                ReloadStrategy::ServerRestart => {
                                    Some(PendingApply::PendingRestart {
                                        since_revision: new_revision,
                                    })
                                }
                                ReloadStrategy::HotReload
                                | ReloadStrategy::PluginReload
                                | ReloadStrategy::Custom(_) => Some(PendingApply::PendingReload {
                                    since_revision: new_revision,
                                }),
                                ReloadStrategy::None => None,
                            });
                    let applied = saved.applied_revision.or(Some(saved.revision.max(1)));
                    match &load_result {
                        Ok(_) => (new_revision, applied, pending, true, true),
                        Err(_) => (
                            saved.revision.max(1),
                            applied,
                            saved.pending.as_deref().map(parse_pending).unwrap_or(None),
                            true,
                            false,
                        ),
                    }
                }
            }
        };
        entry.revision = revision;
        entry.applied_revision = applied_revision;
        entry.pending_apply = pending;
        entry.content_hash = hash.clone();
        entry.file_fingerprint = file_fingerprint(path);
        match load_result {
            Ok(doc) => {
                let validation = validate_value(entry.schema.as_ref(), &doc.root);
                let mut warnings: Vec<ConfigWarning> = doc
                    .warnings
                    .iter()
                    .cloned()
                    .chain(validation.warnings().map(|issue| {
                        ConfigWarning::new(issue.code.clone(), issue.message.clone())
                            .at(issue.path.clone())
                    }))
                    .collect();
                if entry.schema.is_none() {
                    warnings.push(ConfigWarning::new(
                        "unvalidated",
                        "无 Schema：仅做解析/基础校验，不能声称完整语义安全",
                    ));
                }
                if !validation.ok {
                    entry.status = ConfigStatus::ParseError;
                    entry.last_error = Some(
                        ConfigError::new(
                            ConfigErrorCode::ConfigValidationError,
                            format!("配置校验失败（{} 项错误）", validation.errors().count()),
                        )
                        .with_config_id(entry.id.as_str())
                        .with_details(validation_to_value(&validation)),
                    );
                    entry.capabilities = ConfigCapabilities::readonly(false);
                    let mut doc = doc;
                    doc.warnings = warnings;
                    if external_changed {
                        external_events.push(external_event(
                            &entry,
                            revision,
                            false,
                            Some(&entry.last_error.clone().unwrap()),
                            &[],
                        ));
                    }
                    return Ok(EntryRuntime {
                        entry,
                        doc: Some(doc),
                        path: Some(path.to_path_buf()),
                    });
                }
                entry.capabilities = ConfigCapabilities {
                    readable: true,
                    writable: if entry.schema.is_some() {
                        true
                    } else {
                        self.inner.options.unvalidated_write
                    },
                    schema_validated: entry.schema.is_some(),
                    reloadable: false,
                    runtime_backed: false,
                    unvalidated: entry.schema.is_none(),
                };
                entry.status = if entry.schema.is_none() {
                    ConfigStatus::Unvalidated
                } else {
                    ConfigStatus::Ready
                };
                let mut doc = doc;
                doc.warnings = warnings;
                if external_changed && external_valid {
                    let _ = self.write_snapshot(&entry, revision, &bytes);
                    let previous_revision = saved.map(|state| state.revision).unwrap_or(0);
                    // 与上一 revision 快照比较：注释/空白/仅格式变化不产生 changed_paths，也不误置 pending。
                    let previous_doc = saved
                        .map(|state| state.revision)
                        .and_then(|previous| {
                            fs::read(self.snapshot_path(entry.id.as_str(), &entry.format, previous))
                                .ok()
                        })
                        .and_then(|previous_bytes| decode_text(&previous_bytes, &entry.format).ok())
                        .and_then(|(previous_text, previous_encoding)| {
                            provider
                                .load(&entry.source, &previous_text, previous_encoding, &limits)
                                .ok()
                        });
                    let (external_changed_paths, external_diff) = if let Some(old_doc) =
                        previous_doc
                    {
                        let diff = diff_values(&old_doc.root, &doc.root);
                        let changed_paths = diff.changed_paths();
                        let strategy =
                            pending_from_strategy(entry.schema.as_ref(), &diff_paths(&diff));
                        entry.pending_apply = strategy.and_then(|strategy| match strategy {
                            ReloadStrategy::ServerRestart => Some(PendingApply::PendingRestart {
                                since_revision: revision,
                            }),
                            ReloadStrategy::HotReload
                            | ReloadStrategy::PluginReload
                            | ReloadStrategy::Custom(_) => Some(PendingApply::PendingReload {
                                since_revision: revision,
                            }),
                            ReloadStrategy::None => None,
                        });
                        (
                            changed_paths,
                            Some(diff_to_value_redacted(entry.schema.as_ref(), &diff)),
                        )
                    } else {
                        // 无上一快照可比较：保守按根策略（已在 revision 计算时置 pending）并标 `*`。
                        (vec!["*".to_owned()], None)
                    };
                    let record = self.history_record(
                        &entry,
                        previous_revision,
                        revision,
                        "external",
                        "external",
                        "watcher",
                        &external_changed_paths,
                        external_diff.as_ref(),
                        None,
                        "external",
                    );
                    let _ = self.write_history(entry.id.as_str(), revision, &record);
                    external_events.push(external_event(
                        &entry,
                        revision,
                        true,
                        None,
                        &external_changed_paths,
                    ));
                } else if revision == 1 || !self.snapshot_exists(entry.id.as_str(), revision) {
                    let _ = self.write_snapshot(&entry, revision, &bytes);
                }
                Ok(EntryRuntime {
                    entry,
                    doc: Some(doc),
                    path: Some(path.to_path_buf()),
                })
            }
            Err(error) => {
                entry.status = ConfigStatus::ParseError;
                entry.capabilities = ConfigCapabilities::readonly(false);
                entry.last_error = Some(error.clone());
                if external_changed {
                    external_events.push(external_event(
                        &entry,
                        revision,
                        false,
                        Some(&error),
                        &[],
                    ));
                }
                Ok(EntryRuntime {
                    entry,
                    doc: None,
                    path: Some(path.to_path_buf()),
                })
            }
        }
    }

    // ---------------- 查询 ----------------

    pub fn list(
        &self,
        ctx: &ConfigContext,
        category: Option<&str>,
    ) -> ConfigResult<Vec<ConfigEntry>> {
        let entries = self.snapshot_entries()?;
        let filtered: Vec<ConfigEntry> = entries
            .into_iter()
            .filter(|entry| match category {
                Some(wanted) => entry.category.as_str() == wanted,
                None => true,
            })
            .filter(|entry| !entry.disabled)
            .collect();
        let mut result = Vec::new();
        let mut first_error: Option<ConfigError> = None;
        for entry in filtered {
            match permissions::authorize(
                &ctx.principal,
                &self.inner.options.remote,
                &entry,
                ConfigOperation::Describe,
                &[],
            ) {
                Ok(()) => result.push(entry),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if result.is_empty() {
            if let Some(error) = first_error {
                // 若完全没有可读项，则返回首个权限错误（无权限读取测试）
                return Err(error.with_config_id(""));
            }
        }
        Ok(result)
    }

    pub fn describe(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<ConfigEntry> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Describe,
            &[],
        ) {
            self.audit(ctx, "config.describe", id, "denied");
            return Err(error.with_config_id(id));
        }
        Ok(entry)
    }

    pub fn get(
        &self,
        ctx: &ConfigContext,
        id: &str,
        path: Option<&ConfigPath>,
    ) -> ConfigResult<ConfigGetResult> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        let normalized_path = normalize_service_path(path.cloned(), &entry.format);
        let request_path = normalized_path.clone().unwrap_or_else(ConfigPath::root);
        let check_paths = if request_path.is_root() {
            Vec::new()
        } else {
            vec![request_path.clone()]
        };
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Read,
            &check_paths,
        ) {
            self.audit(ctx, "config.get", &audit_target(id, path), "denied");
            return Err(error.with_config_id(id).with_path(request_path.display()));
        }
        if entry.status == ConfigStatus::NotFound {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigNotFound,
                "配置文件不存在（可先运行 atlas-cli init）",
            )
            .with_config_id(id));
        }
        if let Some(error) = &entry.last_error {
            if entry.status == ConfigStatus::ParseError || entry.status == ConfigStatus::Unsupported
            {
                return Err(error.clone().with_config_id(id));
            }
        }
        let runtime = self.runtime_entry(&config_id)?;
        let doc = runtime.doc.as_ref().ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置未加载").with_config_id(id)
        })?;
        let raw_value = if request_path.is_root() {
            doc.root.clone()
        } else {
            get_value(&doc.root, &request_path)
                .cloned()
                .ok_or_else(|| {
                    ConfigError::new(
                        ConfigErrorCode::ConfigNotFound,
                        format!("路径不存在：{}", request_path.display()),
                    )
                    .with_config_id(id)
                    .with_path(request_path.display())
                })?
        };
        let explicit_secret = !request_path.is_root()
            && entry
                .schema
                .as_ref()
                .map(|schema| schema.read_requires_secret(&request_path))
                .unwrap_or(false);
        let can_read_secrets =
            permissions::may_read_secret_fields(&ctx.principal, &self.inner.options.remote, &entry);
        let (value, redacted) = if can_read_secrets {
            (raw_value, false)
        } else {
            let redacted_value = redact_value(entry.schema.as_ref(), &request_path, &raw_value);
            let changed = redacted_value != raw_value;
            (redacted_value, changed)
        };
        if explicit_secret && can_read_secrets {
            self.audit(
                ctx,
                "config.secret_read",
                &audit_target(id, Some(&request_path)),
                "ok",
            );
        }
        let default = default_for_path(entry.schema.as_ref(), &request_path);
        Ok(ConfigGetResult {
            config_id: id.to_owned(),
            revision: entry.revision,
            value,
            redacted,
            schema_validated: entry.schema.is_some(),
            applied_revision: entry.applied_revision,
            pending: entry
                .pending_apply
                .as_ref()
                .map(|pending| pending.as_str().to_owned()),
            status: entry.status.as_str().to_owned(),
            default,
            requested_path: if request_path.is_root() {
                None
            } else {
                Some(request_path.display())
            },
        })
    }

    /// 原子读取配置原文及 revision（同一次状态快照）。供需要“读取—修改—按旧 revision
    /// 写回”的旧格式适配器做乐观并发控制；普通调用方优先使用结构化 `get`。
    pub fn read_raw_text(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<(String, u64)> {
        let config_id = ConfigId::parse(id)?;
        let runtime = self.runtime_entry(&config_id)?;
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &runtime.entry,
            ConfigOperation::Read,
            &[],
        ) {
            self.audit(ctx, "config.read_text", id, "denied");
            return Err(error.with_config_id(id));
        }
        let doc = runtime.doc.as_ref().ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置未加载").with_config_id(id)
        })?;
        Ok((doc.original.clone(), runtime.entry.revision))
    }

    pub fn validate(
        &self,
        ctx: &ConfigContext,
        id: &str,
        candidate: Option<&str>,
        patch: Option<&[(ConfigPath, ConfigValue)]>,
    ) -> ConfigResult<ValidationResult> {
        let config_id = ConfigId::parse(id)?;
        if candidate.is_some() && patch.is_some() {
            return Err(ConfigError::invalid_argument(
                "candidate 与 patch 不能同时提供（请选择整文档校验或增量 patch 校验）",
            )
            .with_config_id(id));
        }
        let entry = self.entry_or_err(&config_id)?;
        let operation = if patch.is_some() {
            ConfigOperation::Write
        } else {
            ConfigOperation::Read
        };
        let mut paths = Vec::new();
        if let Some(items) = patch {
            for (path, _) in items {
                let normalized = checked_service_path(path.clone(), &entry.format)
                    .map_err(|error| error.with_config_id(id))?;
                paths.push(normalized);
            }
        }
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            operation,
            &paths,
        )
        .map_err(|error| error.with_config_id(id))?;
        let provider = self.provider(&entry.format)?;
        let limits = self.inner.options.limits();
        let (value, warnings) = if let Some(text) = candidate {
            if text.len() > limits.max_file_bytes {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigValueTooLarge,
                    "候选内容超过文件大小上限",
                )
                .with_config_id(id));
            }
            let doc = provider
                .load(&entry.source, text, TextEncoding::Utf8, &limits)
                .map_err(|error| error.with_config_id(id))?;
            (doc.root, doc.warnings)
        } else {
            let runtime = self.runtime_entry(&config_id)?;
            let doc = runtime.doc.as_ref().ok_or_else(|| {
                ConfigError::new(ConfigErrorCode::ConfigParseError, "配置未加载").with_config_id(id)
            })?;
            if let Some(patch) = patch {
                let current = provider
                    .load(&entry.source, &doc.original, doc.encoding, &limits)
                    .map_err(|error| error.with_config_id(id))?;
                let mut edits = Vec::with_capacity(patch.len());
                for (path, value) in patch {
                    edits.push(ConfigEdit::Set {
                        path: checked_service_path(path.clone(), &entry.format)
                            .map_err(|error| error.with_config_id(id))?,
                        value: normalize_value_for_format(entry.format.clone(), value.clone())
                            .map_err(|error| error.with_config_id(id))?,
                    });
                }
                let outcome = provider
                    .apply_edits(&current, &edits, RewritePolicy::PreserveOnly, &limits)
                    .map_err(|error| error.with_config_id(id))?;
                let new_doc = provider
                    .load(&entry.source, &outcome.text, current.encoding, &limits)
                    .map_err(|error| error.with_config_id(id))?;
                (new_doc.root, outcome.warnings)
            } else {
                (doc.root.clone(), doc.warnings.clone())
            }
        };
        let mut result = validate_value(entry.schema.as_ref(), &value);
        for warning in warnings {
            result.issues.push(ValidationIssue {
                severity: IssueSeverity::Warning,
                code: warning.code,
                path: warning.path.unwrap_or_default(),
                message: warning.message,
            });
        }
        Ok(result)
    }

    pub fn diff(
        &self,
        ctx: &ConfigContext,
        id: &str,
        from_revision: Option<u64>,
        to_revision: Option<u64>,
    ) -> ConfigResult<ConfigDiffResult> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Diff,
            &[],
        )
        .map_err(|error| error.with_config_id(id))?;
        if !entry.source.is_file() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigUnsupportedEdit,
                "运行时/虚拟配置不支持历史快照 diff",
            )
            .with_config_id(id));
        }
        let current = entry.revision.max(1);
        let to = to_revision.unwrap_or(current);
        let from = match from_revision {
            Some(value) => value,
            None => current.saturating_sub(1).max(1),
        };
        if from == to {
            return Ok(ConfigDiffResult {
                config_id: id.to_owned(),
                from_revision: from,
                to_revision: to,
                changed_paths: Vec::new(),
                diff: empty_diff_value(),
            });
        }
        let from_text = self.read_snapshot(id, &entry, from)?;
        let to_text = if to == entry.revision {
            let runtime = self.runtime_entry(&config_id)?;
            runtime
                .doc
                .as_ref()
                .map(|doc| doc.original.clone())
                .ok_or_else(|| {
                    ConfigError::new(ConfigErrorCode::ConfigParseError, "配置未加载")
                        .with_config_id(id)
                })?
        } else {
            self.read_snapshot(id, &entry, to)?
        };
        let provider = self.provider(&entry.format)?;
        let limits = self.inner.options.limits();
        let from_doc = provider
            .load(
                &entry.source,
                &from_text,
                entry_encoding(&from_text, &entry.format),
                &limits,
            )
            .map_err(|error| error.with_config_id(id))?;
        let to_doc = provider
            .load(
                &entry.source,
                &to_text,
                entry_encoding(&to_text, &entry.format),
                &limits,
            )
            .map_err(|error| error.with_config_id(id))?;
        let diff = diff_values(&from_doc.root, &to_doc.root);
        let diff_value = diff_to_value_redacted(entry.schema.as_ref(), &diff);
        Ok(ConfigDiffResult {
            config_id: id.to_owned(),
            from_revision: from,
            to_revision: to,
            changed_paths: diff.changed_paths(),
            diff: diff_value,
        })
    }

    pub fn history(
        &self,
        ctx: &ConfigContext,
        id: &str,
        limit: Option<usize>,
    ) -> ConfigResult<Vec<ConfigValue>> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::History,
            &[],
        )
        .map_err(|error| error.with_config_id(id))?;
        let dir = self.inner.state_dir.join("history").join(safe_id(id));
        let mut revisions: Vec<u64> = Vec::new();
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(rev) = parse_revision_file(name, "rev-", ".json") {
                        revisions.push(rev);
                    }
                }
            }
        }
        revisions.sort_unstable();
        let limit = limit.unwrap_or(self.inner.options.history_keep);
        if revisions.len() > limit {
            let keep = revisions.len() - limit;
            revisions.drain(..keep);
        }
        let mut records = Vec::new();
        for revision in revisions {
            let path = dir.join(format!("rev-{revision}.json"));
            if let Ok(text) = fs::read_to_string(&path) {
                if let Ok(value) = crate::json::parse_value(&text) {
                    records.push(value);
                }
            }
        }
        Ok(records)
    }

    // ---------------- 修改 ----------------

    pub fn set(
        &self,
        ctx: &ConfigContext,
        id: &str,
        path: &ConfigPath,
        value: ConfigValue,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        self.mutate(
            ctx,
            id,
            Mutation::Set {
                path: path.clone(),
                value,
            },
            expected_revision,
            dry_run,
            RewritePolicy::PreserveOnly,
        )
    }

    pub fn patch(
        &self,
        ctx: &ConfigContext,
        id: &str,
        items: &[(ConfigPath, ConfigValue)],
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        self.mutate(
            ctx,
            id,
            Mutation::Patch {
                items: items.to_vec(),
            },
            expected_revision,
            dry_run,
            RewritePolicy::PreserveOnly,
        )
    }

    pub fn delete_field(
        &self,
        ctx: &ConfigContext,
        id: &str,
        path: &ConfigPath,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        self.mutate(
            ctx,
            id,
            Mutation::Delete { path: path.clone() },
            expected_revision,
            dry_run,
            RewritePolicy::PreserveOnly,
        )
    }

    /// 恢复默认值：有 Schema 默认值则写入默认值，否则删除该字段（若存在）。
    pub fn reset_field(
        &self,
        ctx: &ConfigContext,
        id: &str,
        path: &ConfigPath,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        let normalized = normalize_service_path(Some(path.clone()), &entry.format)
            .unwrap_or_else(ConfigPath::root);
        let default = default_for_path(entry.schema.as_ref(), &normalized);
        let mutation = match default {
            Some(value) => Mutation::Set {
                path: normalized,
                value,
            },
            None => Mutation::Delete { path: normalized },
        };
        self.mutate(
            ctx,
            id,
            mutation,
            expected_revision,
            dry_run,
            RewritePolicy::PreserveOnly,
        )
    }

    pub fn apply_document(
        &self,
        ctx: &ConfigContext,
        id: &str,
        value: ConfigValue,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        self.mutate(
            ctx,
            id,
            Mutation::ApplyDocument { value },
            expected_revision,
            dry_run,
            RewritePolicy::Canonical,
        )
    }

    /// 兼容适配器：以调用方提供的整文档文本写入（例如 `PermissionFile::to_yaml()` 保留 MDR 格式/头部元数据）；
    /// 仍经权限、Schema、只读字段、revision/hash 冲突、原子写、快照/历史/审计/事件。
    pub fn apply_text(
        &self,
        ctx: &ConfigContext,
        id: &str,
        text: &str,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        self.mutate(
            ctx,
            id,
            Mutation::ApplyText {
                text: text.to_owned(),
            },
            expected_revision,
            dry_run,
            RewritePolicy::Canonical,
        )
    }

    // ---------------- Phase 2：发现 / watcher / reload / apply ----------------

    /// 发现 Minecraft/Atlas 配置；`register=true` 时把尚未注册的候选登记进注册表（默认只读/未校验策略不变）。
    pub fn discover(
        &self,
        ctx: &ConfigContext,
        register: bool,
    ) -> ConfigResult<ConfigDiscoveryResult> {
        if let Err(error) =
            permissions::authorize_discovery(&ctx.principal, &self.inner.options.remote)
        {
            self.audit(ctx, "config.discover", "discovery", "denied");
            return Err(error);
        }
        let report = discovery::discover(&self.inner.workdir, &self.inner.options.discovery)?;
        let existing: Vec<String> = self
            .snapshot_entries()?
            .into_iter()
            .map(|entry| entry.id.as_str().to_owned())
            .collect();
        let mut newly_registered = Vec::new();
        let mut already_registered = Vec::new();
        for candidate in &report.configs {
            if existing.iter().any(|id| id == candidate.id.as_str()) {
                already_registered.push(candidate.id.as_str().to_owned());
                continue;
            }
            if register {
                self.register_discovered_candidate(candidate)?;
                newly_registered.push(candidate.id.as_str().to_owned());
            }
        }
        if register && !newly_registered.is_empty() {
            self.audit(ctx, "config.discover", "discovery", "ok");
            for id in &newly_registered {
                let event = ConfigEvent::new(
                    ConfigEventKind::Discovered,
                    Some(id.clone()),
                    context_source(ctx),
                )
                .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                self.push_event(event);
            }
        }
        Ok(ConfigDiscoveryResult {
            report,
            newly_registered,
            already_registered,
        })
    }

    /// 主循环 watcher：发现新文件并注册；刷新已注册文件的外部变更；返回本次产生的事件。
    pub fn watch_tick(&self, ctx: &ConfigContext) -> ConfigResult<Vec<ConfigEvent>> {
        let mut events = Vec::new();
        let report = match discovery::discover(&self.inner.workdir, &self.inner.options.discovery) {
            Ok(report) => report,
            Err(error) => {
                eprintln!("[config-hub] watcher 发现失败：{error}");
                DiscoveryReport::default()
            }
        };
        let existing: Vec<String> = self
            .snapshot_entries()?
            .into_iter()
            .map(|entry| entry.id.as_str().to_owned())
            .collect();
        for candidate in &report.configs {
            if existing.iter().any(|id| id == candidate.id.as_str()) {
                continue;
            }
            match self.register_discovered_candidate(candidate) {
                Ok(()) => {
                    let event = ConfigEvent::new(
                        ConfigEventKind::Discovered,
                        Some(candidate.id.as_str().to_owned()),
                        context_source(ctx),
                    )
                    .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                    self.push_event(event.clone());
                    events.push(event);
                }
                Err(error) => {
                    eprintln!(
                        "[config-hub] watcher 注册 `{}` 失败：{error}",
                        candidate.id.as_str()
                    );
                }
            }
        }
        let refreshed = self.refresh(ctx)?;
        events.extend(refreshed);
        Ok(events)
    }

    /// 注册一个发现候选（内部辅助；发现入口/启动/watcher 共用；不写入文件）。
    fn register_discovered_candidate(&self, candidate: &DiscoveredConfig) -> ConfigResult<()> {
        {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if state.entries.contains_key(candidate.id.as_str()) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigIdConflict,
                    format!("配置 ID 已存在：{}", candidate.id),
                ));
            }
        }
        let schema = candidate
            .schema_id
            .as_deref()
            .and_then(builtins::builtin_schema);
        let is_known = candidate.known && schema.is_some();
        let capabilities = ConfigCapabilities {
            readable: true,
            writable: if is_known {
                true
            } else {
                self.inner.options.unvalidated_write
            },
            schema_validated: schema.is_some(),
            reloadable: false,
            runtime_backed: false,
            unvalidated: schema.is_none(),
        };
        let request = RegisterRequest {
            id: candidate.id.clone(),
            name: candidate.name.clone(),
            description: Some(candidate.description.clone()),
            category: candidate.category.clone(),
            source: ConfigSource::File {
                root: candidate.root.clone(),
                relative_path: candidate.relative_path.clone(),
                format: candidate.format.clone(),
            },
            schema,
            capabilities,
            registered_by: if is_known {
                RegistrationOrigin::Builtin
            } else {
                RegistrationOrigin::Discovered
            },
        };
        let persisted = self.load_state();
        let saved = persisted.get(candidate.id.as_str());
        let path = self.inner.workdir.join(&candidate.relative_path);
        let mut external_events = Vec::new();
        let runtime = self.load_or_placeholder(request, &path, saved, &mut external_events)?;
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            state
                .entries
                .insert(candidate.id.as_str().to_owned(), runtime);
            if !state.order.iter().any(|id| id == candidate.id.as_str()) {
                state.order.push(candidate.id.as_str().to_owned());
            }
        }
        for event in external_events {
            self.push_event(event);
        }
        self.save_state()?;
        Ok(())
    }

    /// 更新 `atlas.runtime` 只读视图（由主循环按运行状态刷新；不落盘、不写历史）。返回是否变化。
    pub fn update_runtime_snapshot(
        &self,
        server_running: bool,
        server_pid: Option<u32>,
        players_online: usize,
    ) -> ConfigResult<bool> {
        let new_value = ConfigValue::Map(vec![
            (
                "api_version".to_owned(),
                ConfigValue::Int(crate::CONFIG_HUB_API_VERSION as i64),
            ),
            (
                "config_hub_version".to_owned(),
                ConfigValue::Int(crate::CONFIG_HUB_API_VERSION as i64),
            ),
            (
                "node_version".to_owned(),
                ConfigValue::Str(env!("CARGO_PKG_VERSION").to_owned()),
            ),
            (
                "server_running".to_owned(),
                ConfigValue::Bool(server_running),
            ),
            (
                "server_pid".to_owned(),
                server_pid
                    .map(|pid| ConfigValue::Int(pid as i64))
                    .unwrap_or(ConfigValue::Null),
            ),
            (
                "players_online".to_owned(),
                ConfigValue::Int(players_online.min(i64::MAX as usize) as i64),
            ),
            ("runtime_backed".to_owned(), ConfigValue::Bool(true)),
        ]);
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        let Some(runtime) = state.entries.get_mut("atlas.runtime") else {
            return Ok(false);
        };
        if runtime
            .doc
            .as_ref()
            .map(|doc| doc.root == new_value)
            .unwrap_or(false)
        {
            return Ok(false);
        }
        let new_revision = runtime.entry.revision.saturating_add(1);
        let text = crate::json::to_json(&new_value);
        let doc = ConfigDocument::new(
            ConfigFormat::Runtime,
            new_value.clone(),
            text.clone(),
            TextEncoding::Utf8,
            crate::document::TextStyle::default(),
            crate::document::SyntaxTree::Runtime,
        );
        runtime.doc = Some(doc);
        runtime.entry.revision = new_revision;
        runtime.entry.applied_revision = Some(new_revision);
        runtime.entry.content_hash = sha256_hex(text.as_bytes());
        runtime.entry.status = ConfigStatus::Ready;
        runtime.entry.pending_apply = None;
        Ok(true)
    }

    /// 标记已应用：`Reload` 清除待重载（不处理待重启）；`Restart` 清除待重启；`Startup` 为节点启动装载。
    /// 只有真实执行了重载/重启/启动装载后才应调用；不把写文件当生效。
    pub fn mark_applied(
        &self,
        ctx: &ConfigContext,
        id: &str,
        mode: ApplyMode,
    ) -> ConfigResult<ConfigApplyResult> {
        let config_id = ConfigId::parse(id)?;
        let action = match mode {
            ApplyMode::Reload => "config.reload",
            ApplyMode::Restart | ApplyMode::Startup => "config.apply",
        };
        let entry = self.entry_or_err(&config_id)?;
        if !entry.source.is_file() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFieldReadOnly,
                "运行时/虚拟配置不支持应用状态变更",
            )
            .with_config_id(id));
        }
        let operation = match mode {
            ApplyMode::Reload => ConfigOperation::Reload,
            ApplyMode::Restart | ApplyMode::Startup => ConfigOperation::Apply,
        };
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            operation,
            &[],
        ) {
            self.audit(ctx, action, id, "denied");
            return Err(error.with_config_id(id));
        }
        let _lock = self.acquire_file_lock(&config_id)?;
        let entry = self.entry_or_err(&config_id)?;
        let pending_before = entry.pending_apply.clone();
        let mut applied_revision = entry.applied_revision;
        let mut pending = pending_before.clone();
        let mut applied = false;
        let mut already_applied = false;
        let apply_state;
        let mut reload_strategy: Option<String> = None;
        let message: String;
        match mode {
            ApplyMode::Reload => match &pending_before {
                Some(PendingApply::PendingRestart { .. }) => {
                    let error = ConfigError::new(
                        ConfigErrorCode::ConfigRestartRequired,
                        "存在待重启变更：`reload` 不会重启服务端；请使用 `config apply --restart` 或 `!!atlas server restart`（重启成功后标记 applied）",
                    )
                    .with_config_id(id)
                    .with_revisions(Some(entry.revision), None);
                    self.audit(ctx, action, id, "error");
                    return Err(error);
                }
                Some(PendingApply::PendingReload { .. }) => {
                    pending = None;
                    applied_revision = Some(entry.revision);
                    applied = true;
                    apply_state = "applied";
                    reload_strategy = Some("reload".to_owned());
                    message = format!("已标记 revision {} 为已应用（重载完成）", entry.revision);
                }
                None => {
                    if applied_revision == Some(entry.revision) {
                        applied = true;
                        already_applied = true;
                        apply_state = "applied";
                        message = format!("revision {} 已是应用状态（无需重载）", entry.revision);
                    } else {
                        apply_state = "file_only";
                        message = "仅文件写入（组件自行读取）；未推进 applied_revision".to_owned();
                    }
                }
            },
            ApplyMode::Restart => match &pending_before {
                Some(pending_item) => {
                    reload_strategy = Some(match pending_item {
                        PendingApply::PendingRestart { .. } => "server_restart".to_owned(),
                        PendingApply::PendingReload { .. } => "reload".to_owned(),
                    });
                    pending = None;
                    applied_revision = Some(entry.revision);
                    applied = true;
                    apply_state = "applied";
                    message = format!(
                        "已标记 revision {} 为已应用（重启/应用完成）",
                        entry.revision
                    );
                }
                None => {
                    if applied_revision == Some(entry.revision) {
                        applied = true;
                        already_applied = true;
                        apply_state = "applied";
                        message = format!("revision {} 已是应用状态", entry.revision);
                    } else {
                        apply_state = "file_only";
                        message = "仅文件写入（无待重启变更）；未推进 applied_revision".to_owned();
                    }
                }
            },
            ApplyMode::Startup => {
                pending = None;
                applied_revision = Some(entry.revision);
                applied = true;
                apply_state = "applied";
                reload_strategy = pending_before
                    .as_ref()
                    .map(|pending_item| match pending_item {
                        PendingApply::PendingRestart { .. } => "server_restart".to_owned(),
                        PendingApply::PendingReload { .. } => "reload".to_owned(),
                    });
                message = format!("节点启动装载：revision {} 标记为已应用", entry.revision);
            }
        }
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if let Some(runtime) = state.entries.get_mut(id) {
                runtime.entry.pending_apply = pending.clone();
                runtime.entry.applied_revision = applied_revision;
            }
        }
        self.save_state()?;
        self.audit(ctx, action, id, "ok");
        let mut event = ConfigEvent::new(
            ConfigEventKind::Reloaded,
            Some(id.to_owned()),
            context_source(ctx),
        )
        .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
        event.revision = Some(entry.revision);
        event.revision_before = Some(entry.revision);
        event.persisted = Some(true);
        event.applied = Some(applied);
        event.pending = pending.as_ref().map(|item| item.as_str().to_owned());
        self.push_event(event);
        Ok(ConfigApplyResult {
            config_id: id.to_owned(),
            operation: if matches!(mode, ApplyMode::Reload) {
                "reload"
            } else {
                "apply"
            }
            .to_owned(),
            revision: entry.revision,
            applied_revision,
            applied,
            pending: pending.as_ref().map(|item| item.as_str().to_owned()),
            apply_state: apply_state.to_owned(),
            restart_required: false,
            restart_requested: false,
            already_applied,
            reload_strategy,
            message,
        })
    }

    /// `config reload <id>`：离线语义——不执行组件/插件命令，也不重启服务端。
    /// - 无待应用变更 → 已应用 / file-only；
    /// - 待重启 → `CONFIG_RESTART_REQUIRED`（提示 `apply --restart` / `!!atlas server restart`）；
    /// - 待重载 → `CONFIG_RELOAD_UNSUPPORTED`（Phase 3/4 在运行节点内执行后调用 `mark_applied`）。
    pub fn reload(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<ConfigApplyResult> {
        self.reload_or_apply(ctx, id, false, false)
    }

    /// `config apply <id> [--restart]`：`--restart` 时离线仅**请求重启**（保留/置 pending_restart，不推进 applied）；
    /// 实际重启由运行中的主循环/远程/插件执行，完成后调用 `mark_applied(Restart)`。
    pub fn apply(
        &self,
        ctx: &ConfigContext,
        id: &str,
        restart: bool,
    ) -> ConfigResult<ConfigApplyResult> {
        self.reload_or_apply(ctx, id, true, restart)
    }

    fn reload_or_apply(
        &self,
        ctx: &ConfigContext,
        id: &str,
        is_apply: bool,
        restart: bool,
    ) -> ConfigResult<ConfigApplyResult> {
        let config_id = ConfigId::parse(id)?;
        let action = if is_apply {
            "config.apply"
        } else {
            "config.reload"
        };
        let entry = self.entry_or_err(&config_id)?;
        let operation = if is_apply {
            ConfigOperation::Apply
        } else {
            ConfigOperation::Reload
        };
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            operation,
            &[],
        ) {
            self.audit(ctx, action, id, "denied");
            return Err(error.with_config_id(id));
        }
        if !entry.source.is_file() {
            let error = ConfigError::new(
                ConfigErrorCode::ConfigFieldReadOnly,
                "运行时/虚拟配置不支持 reload/apply",
            )
            .with_config_id(id);
            self.audit(ctx, action, id, "error");
            return Err(error);
        }
        let _lock = self.acquire_file_lock(&config_id)?;
        let entry = self.entry_or_err(&config_id)?;
        let pending_before = entry.pending_apply.clone();
        let applied_revision = entry.applied_revision;
        let already = applied_revision == Some(entry.revision);
        let operation_name = if is_apply { "apply" } else { "reload" };

        if is_apply && restart {
            if let Some(pending_item) = &pending_before {
                // 离线 CLI 不执行重启：保留/置 pending_restart，等待运行中的主循环/远程/插件执行。
                let pending_after = match pending_item {
                    PendingApply::PendingRestart { .. } => pending_before.clone(),
                    PendingApply::PendingReload { .. } => Some(PendingApply::PendingRestart {
                        since_revision: entry.revision,
                    }),
                };
                {
                    let mut state = self
                        .inner
                        .state
                        .lock()
                        .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
                    if let Some(runtime) = state.entries.get_mut(id) {
                        runtime.entry.pending_apply = pending_after.clone();
                    }
                }
                self.save_state()?;
                self.audit(ctx, action, id, "ok");
                let mut event = ConfigEvent::new(
                    ConfigEventKind::ReloadRequested,
                    Some(id.to_owned()),
                    context_source(ctx),
                )
                .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                event.revision = Some(entry.revision);
                event.revision_before = Some(entry.revision);
                event.persisted = Some(true);
                event.applied = Some(false);
                event.pending = Some("restart".to_owned());
                self.push_event(event);
                return Ok(ConfigApplyResult {
                    config_id: id.to_owned(),
                    operation: "apply".to_owned(),
                    revision: entry.revision,
                    applied_revision: pending_after.as_ref().and_then(|_| applied_revision),
                    applied: false,
                    pending: Some("restart".to_owned()),
                    apply_state: "pending_restart".to_owned(),
                    restart_required: true,
                    restart_requested: true,
                    already_applied: false,
                    reload_strategy: Some("server_restart".to_owned()),
                    message: format!(
                        "已请求重启（revision {}）：离线 CLI 不执行重启；运行中的节点请使用 `!!atlas server restart`（或远程/插件在主循环触发），重启完成后标记 applied",
                        entry.revision
                    ),
                });
            }
            if already {
                self.audit(ctx, action, id, "ok");
                let mut event = ConfigEvent::new(
                    ConfigEventKind::Reloaded,
                    Some(id.to_owned()),
                    context_source(ctx),
                )
                .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                event.revision = Some(entry.revision);
                event.revision_before = Some(entry.revision);
                event.persisted = Some(true);
                event.applied = Some(true);
                self.push_event(event);
                return Ok(ConfigApplyResult {
                    config_id: id.to_owned(),
                    operation: "apply".to_owned(),
                    revision: entry.revision,
                    applied_revision,
                    applied: true,
                    pending: None,
                    apply_state: "applied".to_owned(),
                    restart_required: false,
                    restart_requested: false,
                    already_applied: true,
                    reload_strategy: None,
                    message: format!("revision {} 已是应用状态；无需重启", entry.revision),
                });
            }
            // 无待应用变更且 applied_revision 未跟上（file-only 策略）：不凭空请求重启。
            self.audit(ctx, action, id, "ok");
            let mut event = ConfigEvent::new(
                ConfigEventKind::Reloaded,
                Some(id.to_owned()),
                context_source(ctx),
            )
            .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
            event.revision = Some(entry.revision);
            event.revision_before = Some(entry.revision);
            event.persisted = Some(true);
            event.applied = Some(false);
            self.push_event(event);
            return Ok(ConfigApplyResult {
                config_id: id.to_owned(),
                operation: "apply".to_owned(),
                revision: entry.revision,
                applied_revision,
                applied: false,
                pending: None,
                apply_state: "file_only".to_owned(),
                restart_required: false,
                restart_requested: false,
                already_applied: false,
                reload_strategy: None,
                message: "仅文件写入（无待重启变更；组件自行读取）；未请求重启，也未推进 applied_revision".to_owned(),
            });
        }

        match &pending_before {
            Some(PendingApply::PendingRestart { .. }) => {
                let error = ConfigError::new(
                    ConfigErrorCode::ConfigRestartRequired,
                    "存在待重启变更：`reload` 不会重启服务端；请使用 `config apply <id> --restart`（离线仅请求重启）或运行中的 `!!atlas server restart`",
                )
                .with_config_id(id)
                .with_revisions(Some(entry.revision), None);
                self.audit(ctx, action, id, "error");
                Err(error)
            }
            Some(PendingApply::PendingReload { .. }) => {
                let error = ConfigError::new(
                    ConfigErrorCode::ConfigReloadUnsupported,
                    "存在待热重载/插件重载变更：CLI 离线模式不执行组件/插件重载；请在运行中的节点内触发（Phase 3 插件 / Phase 4 远程 / 主循环适配器）后标记 applied",
                )
                .with_config_id(id);
                self.audit(ctx, action, id, "error");
                Err(error)
            }
            None => {
                let applied = already;
                let apply_state = if applied { "applied" } else { "file_only" };
                self.audit(ctx, action, id, "ok");
                let mut event = ConfigEvent::new(
                    ConfigEventKind::Reloaded,
                    Some(id.to_owned()),
                    context_source(ctx),
                )
                .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                event.revision = Some(entry.revision);
                event.revision_before = Some(entry.revision);
                event.persisted = Some(true);
                event.applied = Some(applied);
                self.push_event(event);
                let message = if applied {
                    format!("revision {} 已是应用状态（无需重载）", entry.revision)
                } else {
                    "仅文件写入（组件自行读取）；未推进 applied_revision".to_owned()
                };
                Ok(ConfigApplyResult {
                    config_id: id.to_owned(),
                    operation: operation_name.to_owned(),
                    revision: entry.revision,
                    applied_revision,
                    applied,
                    pending: None,
                    apply_state: apply_state.to_owned(),
                    restart_required: false,
                    restart_requested: false,
                    already_applied: applied,
                    reload_strategy: None,
                    message,
                })
            }
        }
    }

    fn mutate(
        &self,
        ctx: &ConfigContext,
        id: &str,
        mutation: Mutation,
        expected_revision: Option<u64>,
        dry_run: bool,
        rewrite_policy: RewritePolicy,
    ) -> ConfigResult<ConfigMutationResult> {
        let action = match &mutation {
            Mutation::Set { .. } => "config.set",
            Mutation::Delete { .. } => "config.delete",
            Mutation::Patch { .. } => "config.patch",
            Mutation::ApplyDocument { .. } | Mutation::ApplyText { .. } => "config.apply",
        };
        let target = audit_target(id, mutation_target_path(&mutation).as_ref());
        match self.mutate_inner(
            ctx,
            id,
            mutation,
            expected_revision,
            dry_run,
            rewrite_policy,
        ) {
            Ok(result) => Ok(result),
            Err(error) => {
                let result = if is_denied(&error) { "denied" } else { "error" };
                self.audit(ctx, action, &target, result);
                let config_id = ConfigId::parse(id).ok();
                if error.code == ConfigErrorCode::ConfigValidationError {
                    self.push_event(ConfigEvent {
                        kind: ConfigEventKind::ValidationFailed,
                        config_id: Some(id.to_owned()),
                        revision: None,
                        revision_before: None,
                        changed_paths: Vec::new(),
                        source: context_source(ctx),
                        timestamp_ms: now_ms(),
                        request_id: Some(ctx.request_id.clone()),
                        trace_id: Some(ctx.trace_id.clone()),
                        persisted: Some(false),
                        applied: None,
                        pending: None,
                        valid: Some(false),
                        error: Some(error.clone()),
                        extra: Vec::new(),
                    });
                }
                if matches!(
                    error.code,
                    ConfigErrorCode::ConfigRevisionConflict
                        | ConfigErrorCode::ConfigExternalModification
                        | ConfigErrorCode::ConfigConcurrentModification
                ) {
                    let mut event = ConfigEvent::new(
                        ConfigEventKind::Conflict,
                        Some(id.to_owned()),
                        context_source(ctx),
                    )
                    .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                    event.valid = Some(false);
                    event.error = Some(error.clone());
                    if let Some(revision) = error.revision {
                        event
                            .extra
                            .push(("revision".to_owned(), ConfigValue::Int(revision as i64)));
                    }
                    if let Some(expected) = error.expected_revision {
                        event.extra.push((
                            "expected_revision".to_owned(),
                            ConfigValue::Int(expected as i64),
                        ));
                    }
                    self.push_event(event);
                }
                let _ = config_id;
                Err(error)
            }
        }
    }

    fn mutate_inner(
        &self,
        ctx: &ConfigContext,
        id: &str,
        mutation: Mutation,
        expected_revision: Option<u64>,
        dry_run: bool,
        rewrite_policy: RewritePolicy,
    ) -> ConfigResult<ConfigMutationResult> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        let operation = match &mutation {
            Mutation::Set { .. }
            | Mutation::Delete { .. }
            | Mutation::Patch { .. }
            | Mutation::ApplyDocument { .. }
            | Mutation::ApplyText { .. } => ConfigOperation::Write,
        };
        let paths: Vec<ConfigPath> = mutation_paths(&mutation, &entry.format);
        // 权限（含 secret；写整个文档时 paths 传 root）
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            operation,
            &paths,
        )
        .map_err(|error| error.with_config_id(id))?;
        // 状态/可写性
        if !entry.source.is_file() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFieldReadOnly,
                "运行时/虚拟配置当前只读（不写入文件）",
            )
            .with_config_id(id));
        }
        if entry.status == ConfigStatus::NotFound {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigNotFound,
                "配置文件不存在（可先运行 atlas-cli init）",
            )
            .with_config_id(id));
        }
        if let Some(error) = &entry.last_error {
            if entry.status == ConfigStatus::ParseError || entry.status == ConfigStatus::Unsupported
            {
                return Err(error.clone().with_config_id(id));
            }
            if entry.status == ConfigStatus::NotFound {
                return Err(error.clone().with_config_id(id));
            }
        }
        if !entry.capabilities.writable
            && !(entry.capabilities.unvalidated || entry.status == ConfigStatus::Unvalidated)
        {
            return Err(
                ConfigError::new(ConfigErrorCode::ConfigFieldReadOnly, "该配置为只读")
                    .with_config_id(id),
            );
        }
        if entry.schema.is_none()
            || entry.capabilities.unvalidated
            || entry.status == ConfigStatus::Unvalidated
        {
            if !self.inner.options.unvalidated_write {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnverifiedWrite,
                    "未经 Schema 校验的配置默认只读（可显式设置 config_hub.unvalidated_write=true）",
                )
                .with_config_id(id));
            }
            if matches!(
                mutation,
                Mutation::ApplyDocument { .. } | Mutation::ApplyText { .. }
            ) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnverifiedWrite,
                    "未经 Schema 校验的配置不支持整文档替换（仅允许已有字段的基础修改）",
                )
                .with_config_id(id));
            }
        }
        // 只读字段检查
        if let Some(schema) = &entry.schema {
            if let Some(violation) = paths.iter().find(|path| schema.read_only_for(path)) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigFieldReadOnly,
                    format!("字段为只读：{}", violation.display()),
                )
                .with_config_id(id)
                .with_path(violation.display()));
            }
        }
        // 锁（进程内 + 跨进程）
        let _file_lock = self.acquire_file_lock(&config_id)?;

        let path = self.entry_path(&config_id)?.ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置路径缺失").with_config_id(id)
        })?;
        // 读取当前磁盘内容并做冲突检查
        let fresh_bytes = fs::read(&path).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("读取配置失败：{error}"),
            )
            .with_config_id(id)
        })?;
        let fresh_hash = sha256_hex(&fresh_bytes);
        ensure_safe_target(&self.inner.workdir, &path)?;
        if let Some(expected) = expected_revision {
            if expected != entry.revision {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigRevisionConflict,
                    format!("revision 冲突：期望 {expected}，当前 {}", entry.revision),
                )
                .with_config_id(id)
                .with_revisions(Some(entry.revision), Some(expected)));
            }
        }
        if entry.revision > 0 && fresh_hash != entry.content_hash {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigExternalModification,
                "配置文件已被外部修改（hash 与缓存 revision 不一致，拒绝覆盖；请先 refresh/重新读取）",
            )
            .with_config_id(id)
            .with_revisions(Some(entry.revision), expected_revision));
        }
        let (text, encoding) = decode_text(&fresh_bytes, &entry.format)?;
        let provider = self.provider(&entry.format)?;
        let limits = self.inner.options.limits();
        let current_doc = provider
            .load(&entry.source, &text, encoding, &limits)
            .map_err(|error| error.with_config_id(id))?;
        // 构建候选文本：`ApplyText` 直接使用调用方全文（PermissionFile 等旧路径适配器，保留其格式/元数据）；
        // 其余经 Provider 最小编辑（`ApplyDocument` 强制 Canonical）。
        let (candidate_text, candidate_warnings) = match &mutation {
            Mutation::ApplyText { text: supplied } => {
                if supplied.len() > limits.max_file_bytes {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigValueTooLarge,
                        "候选内容超过文件大小上限",
                    )
                    .with_config_id(id));
                }
                (supplied.clone(), Vec::new())
            }
            Mutation::ApplyDocument { .. } => {
                let (edits, _) = build_edits(&mutation, &entry.format)?;
                let outcome = provider
                    .apply_edits(&current_doc, &edits, RewritePolicy::Canonical, &limits)
                    .map_err(|error| {
                        error
                            .with_config_id(id)
                            .with_path(paths.first().map(ConfigPath::display).unwrap_or_default())
                    })?;
                (outcome.text, outcome.warnings)
            }
            _ => {
                let (edits, _) = build_edits(&mutation, &entry.format)?;
                let outcome = provider
                    .apply_edits(&current_doc, &edits, rewrite_policy, &limits)
                    .map_err(|error| {
                        error
                            .with_config_id(id)
                            .with_path(paths.first().map(ConfigPath::display).unwrap_or_default())
                    })?;
                (outcome.text, outcome.warnings)
            }
        };
        if candidate_text == current_doc.original {
            // 无实际变化：不写文件、不产生 revision
            if dry_run && self.inner.options.audit_dry_run {
                self.audit(
                    ctx,
                    "config.dry_run",
                    &audit_target(id, paths.first()),
                    "dry_run",
                );
            }
            return Ok(ConfigMutationResult {
                config_id: id.to_owned(),
                operation: mutation_operation(&mutation).to_owned(),
                persisted: false,
                dry_run,
                revision_before: Some(entry.revision),
                revision: Some(entry.revision),
                changed_paths: Vec::new(),
                diff: Some(empty_diff_value()),
                warnings: candidate_warnings,
                persisted_state: if dry_run { "dry_run" } else { "unchanged" }.to_owned(),
                applied: false,
                apply_state: if dry_run { "dry_run" } else { "not_applied" }.to_owned(),
                pending: entry
                    .pending_apply
                    .as_ref()
                    .map(|pending| pending.as_str().to_owned()),
                reload_strategy: None,
                restart_required: false,
                backup: None,
                validation: None,
            });
        }
        let new_doc = provider
            .load(&entry.source, &candidate_text, encoding, &limits)
            .map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigParseError,
                    format!("编辑后配置重新解析失败：{}", error.message),
                )
                .with_config_id(id)
            })?;
        let validation = validate_value(entry.schema.as_ref(), &new_doc.root);
        if !validation.ok {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValidationError,
                format!("Schema 校验失败（{} 项错误）", validation.errors().count()),
            )
            .with_config_id(id)
            .with_details(validation_to_value(&validation)));
        }
        let diff = diff_values(&current_doc.root, &new_doc.root);
        let changed_paths = diff.changed_paths();
        // 只读字段实际变更检查（apply/rollback/结构修改时）
        if let Some(schema) = &entry.schema {
            for changed in &changed_paths {
                if let Ok(changed_path) = ConfigPath::parse(changed) {
                    if schema.read_only_for(&changed_path) {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigFieldReadOnly,
                            format!("字段为只读：{changed}"),
                        )
                        .with_config_id(id)
                        .with_path(changed));
                    }
                }
            }
        }
        let strategy = pending_from_strategy(entry.schema.as_ref(), &diff_paths(&diff));
        let strategy_name = strategy.as_ref().map(reload_strategy_name);
        let restart_required = matches!(strategy, Some(ReloadStrategy::ServerRestart));
        let pending_for_result = match strategy {
            Some(ReloadStrategy::ServerRestart) => Some("restart".to_owned()),
            Some(ReloadStrategy::HotReload)
            | Some(ReloadStrategy::PluginReload)
            | Some(ReloadStrategy::Custom(_)) => Some("reload".to_owned()),
            _ => None,
        };
        let apply_state = match strategy {
            Some(ReloadStrategy::ServerRestart) => "pending_restart",
            Some(ReloadStrategy::HotReload)
            | Some(ReloadStrategy::PluginReload)
            | Some(ReloadStrategy::Custom(_)) => "pending_reload",
            _ => "not_applied",
        };
        let diff_redacted = diff_to_value_redacted(entry.schema.as_ref(), &diff);
        let mut warnings = candidate_warnings.clone();
        if entry.schema.is_none() {
            warnings.push(ConfigWarning::new(
                "unvalidated",
                "无 Schema：仅做解析/基础校验，不能声称完整语义安全",
            ));
        }
        warnings.extend(validation.warnings().map(|issue| {
            ConfigWarning::new(issue.code.clone(), issue.message.clone()).at(issue.path.clone())
        }));
        // dry-run：不写文件/不改 revision
        if dry_run {
            if self.inner.options.audit_dry_run {
                self.audit(
                    ctx,
                    &format!("config.{}", mutation_operation(&mutation)),
                    &audit_target(id, paths.first()),
                    "dry_run",
                );
            }
            return Ok(ConfigMutationResult {
                config_id: id.to_owned(),
                operation: mutation_operation(&mutation).to_owned(),
                persisted: false,
                dry_run: true,
                revision_before: Some(entry.revision),
                revision: Some(entry.revision),
                changed_paths,
                diff: Some(diff_redacted),
                warnings,
                persisted_state: "dry_run".to_owned(),
                applied: false,
                apply_state: "dry_run".to_owned(),
                pending: pending_for_result,
                reload_strategy: strategy_name,
                restart_required,
                backup: None,
                validation: Some(validation_to_value(&validation)),
            });
        }
        // 提交：新 revision、快照、目标原子写
        let new_revision = entry.revision.saturating_add(1);
        let new_bytes = encode_text(&candidate_text, encoding)?;
        let new_hash = sha256_hex(&new_bytes);
        // 新 revision 快照（回滚/差异用；失败是否阻止由 require_backup 决定）
        let snapshot_written =
            match self.write_snapshot_with_revision(id, &entry.format, new_revision, &new_bytes) {
                Ok(()) => true,
                Err(error) => {
                    if self.inner.options.require_backup {
                        return Err(error.with_config_id(id));
                    }
                    warnings.push(ConfigWarning::new(
                        "backup_failed",
                        format!(
                            "快照写入失败，已继续提交（require_backup=false）：{}",
                            error.message
                        ),
                    ));
                    false
                }
            };
        // rename 前再次确认磁盘未变化（其他进程可能未遵守锁）
        let latest = fs::read(&path).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("提交前读取失败：{error}"),
            )
            .with_config_id(id)
        })?;
        if sha256_hex(&latest) != fresh_hash {
            if snapshot_written {
                let _ = fs::remove_file(self.snapshot_path(id, &entry.format, new_revision));
            }
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigExternalModification,
                "提交前检测到文件被并发修改（拒绝覆盖）",
            )
            .with_config_id(id)
            .with_revisions(Some(entry.revision), expected_revision));
        }
        atomic_write(&self.inner.workdir, &path, &new_bytes)?;
        // 更新运行时状态
        let new_pending =
            merge_pending(entry.pending_apply.clone(), strategy.clone(), new_revision);
        let new_status = if entry.schema.is_none() {
            ConfigStatus::Unvalidated
        } else {
            ConfigStatus::Ready
        };
        let fingerprint = file_fingerprint(&path);
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if let Some(runtime) = state.entries.get_mut(id) {
                runtime.entry.revision = new_revision;
                runtime.entry.content_hash = new_hash.clone();
                runtime.entry.file_fingerprint = fingerprint;
                runtime.entry.status = new_status;
                runtime.entry.last_error = None;
                runtime.entry.pending_apply = new_pending.clone();
                runtime.entry.capabilities = ConfigCapabilities {
                    readable: true,
                    writable: if entry.schema.is_some() {
                        true
                    } else {
                        self.inner.options.unvalidated_write
                    },
                    schema_validated: entry.schema.is_some(),
                    reloadable: entry.capabilities.reloadable,
                    runtime_backed: entry.capabilities.runtime_backed,
                    unvalidated: entry.schema.is_none(),
                };
                runtime.doc = Some(new_doc);
            }
        }
        let record = self.history_record(
            &entry,
            entry.revision,
            new_revision,
            &context_identity(ctx).1,
            &context_identity(ctx).2,
            &context_source(ctx),
            &changed_paths,
            Some(&diff_redacted),
            Some((&ctx.request_id, &ctx.trace_id)),
            &mutation_operation(&mutation),
        );
        let _ = self.write_history(id, new_revision, &record);
        self.save_state()?;
        let _ = self.prune_snapshots(id, &entry.format);
        let _ = self.prune_history(id);
        self.audit(
            ctx,
            &format!("config.{}", mutation_operation(&mutation)),
            &audit_target(id, paths.first()),
            "ok",
        );
        let event = ConfigEvent::changed(
            id,
            Some(entry.revision),
            new_revision,
            changed_paths.clone(),
            context_source(ctx),
            true,
            false,
            pending_for_result.as_deref(),
        )
        .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
        self.push_event(event);
        let backup = if snapshot_written {
            Some(ConfigValue::Map(vec![
                (
                    "revision".to_owned(),
                    ConfigValue::Int(new_revision.min(i64::MAX as u64) as i64),
                ),
                (
                    "snapshot".to_owned(),
                    ConfigValue::Str(relative_to(
                        &self.inner.state_dir,
                        &self.snapshot_path(id, &entry.format, new_revision),
                    )),
                ),
            ]))
        } else {
            None
        };
        Ok(ConfigMutationResult {
            config_id: id.to_owned(),
            operation: mutation_operation(&mutation).to_owned(),
            persisted: true,
            dry_run: false,
            revision_before: Some(entry.revision),
            revision: Some(new_revision),
            changed_paths,
            diff: Some(diff_redacted),
            warnings,
            persisted_state: "persisted".to_owned(),
            applied: false,
            apply_state: apply_state.to_owned(),
            pending: pending_for_result,
            reload_strategy: strategy_name,
            restart_required,
            backup,
            validation: Some(validation_to_value(&validation)),
        })
    }

    // ---------------- 备份/回滚 ----------------

    pub fn backup(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<BackupRecord> {
        match self.backup_inner(ctx, id) {
            Ok(record) => Ok(record),
            Err(error) => {
                self.audit(
                    ctx,
                    "config.backup",
                    id,
                    if is_denied(&error) { "denied" } else { "error" },
                );
                Err(error)
            }
        }
    }

    fn backup_inner(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<BackupRecord> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Backup,
            &[ConfigPath::root()],
        )
        .map_err(|error| error.with_config_id(id))?;
        if !entry.source.is_file() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFieldReadOnly,
                "运行时/虚拟配置不支持备份文件",
            )
            .with_config_id(id));
        }
        if entry.status == ConfigStatus::NotFound {
            return Err(
                ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置文件不存在")
                    .with_config_id(id),
            );
        }
        if let Some(error) = &entry.last_error {
            if entry.status == ConfigStatus::ParseError {
                return Err(error.clone().with_config_id(id));
            }
        }
        let _file_lock = self.acquire_file_lock(&config_id)?;
        let path = self.entry_path(&config_id)?.ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置路径缺失").with_config_id(id)
        })?;
        let bytes = fs::read(&path).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigBackupFailed,
                format!("读取配置失败：{error}"),
            )
            .with_config_id(id)
        })?;
        let hash = sha256_hex(&bytes);
        if entry.revision > 0 && hash != entry.content_hash {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigExternalModification,
                "配置文件已被外部修改，请先 refresh 后再备份",
            )
            .with_config_id(id)
            .with_revisions(Some(entry.revision), None));
        }
        let created_ms = now_ms();
        let backup_id = format!("manual-{created_ms}-rev{}", entry.revision);
        let ext = format_extension(&entry.format);
        let dir = self
            .inner
            .state_dir
            .join("manual-backups")
            .join(safe_id(id));
        fs::create_dir_all(&dir).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigBackupFailed,
                format!("创建备份目录失败：{error}"),
            )
            .with_config_id(id)
        })?;
        let file_path = dir.join(format!("{backup_id}.{ext}"));
        atomic_write(&self.inner.workdir, &file_path, &bytes).map_err(|error| {
            ConfigError::new(ConfigErrorCode::ConfigBackupFailed, error.message).with_config_id(id)
        })?;
        let _ = prune_dir_keep(&dir, self.inner.options.backup_keep);
        let record = BackupRecord {
            backup_id: backup_id.clone(),
            config_id: id.to_owned(),
            revision: entry.revision,
            relative_path: relative_to(&self.inner.state_dir, &file_path),
            created_ms,
            size: bytes.len(),
            content_hash: hash,
        };
        self.audit(ctx, "config.backup", &format!("{id}#{backup_id}"), "ok");
        self.push_event(
            ConfigEvent::new(
                ConfigEventKind::BackupCreated,
                Some(id.to_owned()),
                context_source(ctx),
            )
            .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()))
            .with_extra("backup_id", ConfigValue::Str(backup_id))
            .with_extra(
                "revision",
                ConfigValue::Int(entry.revision.min(i64::MAX as u64) as i64),
            ),
        );
        Ok(record)
    }

    pub fn rollback(
        &self,
        ctx: &ConfigContext,
        id: &str,
        target_revision: u64,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        match self.rollback_inner(ctx, id, target_revision, expected_revision, dry_run) {
            Ok(result) => Ok(result),
            Err(error) => {
                self.audit(
                    ctx,
                    "config.rollback",
                    &format!("{id}@rev{target_revision}"),
                    if is_denied(&error) { "denied" } else { "error" },
                );
                Err(error)
            }
        }
    }

    fn rollback_inner(
        &self,
        ctx: &ConfigContext,
        id: &str,
        target_revision: u64,
        expected_revision: Option<u64>,
        dry_run: bool,
    ) -> ConfigResult<ConfigMutationResult> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Rollback,
            &[ConfigPath::root()],
        )
        .map_err(|error| error.with_config_id(id))?;
        if !entry.source.is_file() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigRollbackFailed,
                "运行时/虚拟配置不支持回滚",
            )
            .with_config_id(id));
        }
        if entry.status == ConfigStatus::NotFound {
            return Err(
                ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置文件不存在")
                    .with_config_id(id),
            );
        }
        if let Some(error) = &entry.last_error {
            if entry.status == ConfigStatus::ParseError {
                return Err(error.clone().with_config_id(id));
            }
        }
        if target_revision == 0 || target_revision >= entry.revision.saturating_add(1) {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigRollbackFailed,
                format!(
                    "目标 revision {target_revision} 非法（当前 {}）",
                    entry.revision
                ),
            )
            .with_config_id(id));
        }
        let _file_lock = self.acquire_file_lock(&config_id)?;
        let path = self.entry_path(&config_id)?.ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置路径缺失").with_config_id(id)
        })?;
        let fresh_bytes = fs::read(&path).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigRollbackFailed,
                format!("读取当前配置失败：{error}"),
            )
            .with_config_id(id)
        })?;
        let fresh_hash = sha256_hex(&fresh_bytes);
        if let Some(expected) = expected_revision {
            if expected != entry.revision {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigRevisionConflict,
                    format!("revision 冲突：期望 {expected}，当前 {}", entry.revision),
                )
                .with_config_id(id)
                .with_revisions(Some(entry.revision), Some(expected)));
            }
        }
        if entry.revision > 0 && fresh_hash != entry.content_hash {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigExternalModification,
                "配置文件已被外部修改，拒绝回滚（请先 refresh/重新读取）",
            )
            .with_config_id(id)
            .with_revisions(Some(entry.revision), expected_revision));
        }
        let (current_text, encoding) = decode_text(&fresh_bytes, &entry.format)?;
        let provider = self.provider(&entry.format)?;
        let limits = self.inner.options.limits();
        let current_doc = provider
            .load(&entry.source, &current_text, encoding, &limits)
            .map_err(|error| error.with_config_id(id))?;
        let snapshot_path = self.snapshot_path(id, &entry.format, target_revision);
        let target_bytes = fs::read(&snapshot_path).map_err(|_| {
            ConfigError::new(
                ConfigErrorCode::ConfigRollbackFailed,
                format!("目标 revision {target_revision} 的快照不存在（可能已被保留策略清理）"),
            )
            .with_config_id(id)
        })?;
        let (target_text, target_encoding) = decode_text(&target_bytes, &entry.format)?;
        let target_doc = provider
            .load(&entry.source, &target_text, target_encoding, &limits)
            .map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigRollbackFailed,
                    format!("目标快照解析失败：{}", error.message),
                )
                .with_config_id(id)
            })?;
        let validation = validate_value(entry.schema.as_ref(), &target_doc.root);
        if !validation.ok {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigRollbackFailed,
                format!(
                    "目标快照未通过当前 Schema 校验（{} 项错误）",
                    validation.errors().count()
                ),
            )
            .with_config_id(id)
            .with_details(validation_to_value(&validation)));
        }
        let diff = diff_values(&current_doc.root, &target_doc.root);
        let changed_paths = diff.changed_paths();
        if let Some(schema) = &entry.schema {
            for changed in &changed_paths {
                if let Ok(changed_path) = ConfigPath::parse(changed) {
                    if schema.read_only_for(&changed_path) {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigFieldReadOnly,
                            format!("回滚会变更只读字段：{changed}"),
                        )
                        .with_config_id(id)
                        .with_path(changed));
                    }
                }
            }
        }
        let diff_redacted = diff_to_value_redacted(entry.schema.as_ref(), &diff);
        let strategy = pending_from_strategy(entry.schema.as_ref(), &diff_paths(&diff));
        let strategy_name = strategy.as_ref().map(reload_strategy_name);
        let restart_required = matches!(strategy, Some(ReloadStrategy::ServerRestart));
        let pending_for_result = match strategy {
            Some(ReloadStrategy::ServerRestart) => Some("restart".to_owned()),
            Some(ReloadStrategy::HotReload)
            | Some(ReloadStrategy::PluginReload)
            | Some(ReloadStrategy::Custom(_)) => Some("reload".to_owned()),
            _ => None,
        };
        let apply_state = match strategy {
            Some(ReloadStrategy::ServerRestart) => "pending_restart",
            Some(ReloadStrategy::HotReload)
            | Some(ReloadStrategy::PluginReload)
            | Some(ReloadStrategy::Custom(_)) => "pending_reload",
            _ => "not_applied",
        };
        if dry_run {
            if self.inner.options.audit_dry_run {
                self.audit(
                    ctx,
                    "config.rollback",
                    &format!("{id}@rev{target_revision}"),
                    "dry_run",
                );
            }
            return Ok(ConfigMutationResult {
                config_id: id.to_owned(),
                operation: "rollback".to_owned(),
                persisted: false,
                dry_run: true,
                revision_before: Some(entry.revision),
                revision: Some(entry.revision),
                changed_paths,
                diff: Some(diff_redacted),
                warnings: Vec::new(),
                persisted_state: "dry_run".to_owned(),
                applied: false,
                apply_state: "dry_run".to_owned(),
                pending: pending_for_result,
                reload_strategy: strategy_name,
                restart_required,
                backup: None,
                validation: Some(validation_to_value(&validation)),
            });
        }
        let new_revision = entry.revision.saturating_add(1);
        let new_bytes = if target_encoding == encoding {
            target_bytes.clone()
        } else {
            encode_text(&target_text, encoding)?
        };
        // 回滚目标作为新 revision 快照
        self.write_snapshot_with_revision(id, &entry.format, new_revision, &new_bytes)?;
        atomic_write(&self.inner.workdir, &path, &new_bytes)?;
        let new_hash = sha256_hex(&new_bytes);
        let new_pending =
            merge_pending(entry.pending_apply.clone(), strategy.clone(), new_revision);
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if let Some(runtime) = state.entries.get_mut(id) {
                runtime.entry.revision = new_revision;
                runtime.entry.content_hash = new_hash;
                runtime.entry.file_fingerprint = file_fingerprint(&path);
                runtime.entry.status = if entry.schema.is_none() {
                    ConfigStatus::Unvalidated
                } else {
                    ConfigStatus::Ready
                };
                runtime.entry.pending_apply = new_pending;
                runtime.entry.last_error = None;
                runtime.doc = Some(target_doc);
            }
        }
        let mut record = self.history_record(
            &entry,
            entry.revision,
            new_revision,
            &context_identity(ctx).1,
            &context_identity(ctx).2,
            &context_source(ctx),
            &changed_paths,
            Some(&diff_redacted),
            Some((&ctx.request_id, &ctx.trace_id)),
            "rollback",
        );
        if let ConfigValue::Map(entries) = &mut record {
            entries.push((
                "rollback_of".to_owned(),
                ConfigValue::Int(target_revision.min(i64::MAX as u64) as i64),
            ));
        }
        let _ = self.write_history(id, new_revision, &record);
        self.save_state()?;
        let _ = self.prune_snapshots(id, &entry.format);
        let _ = self.prune_history(id);
        self.audit(
            ctx,
            "config.rollback",
            &format!("{id}@rev{target_revision}"),
            "ok",
        );
        self.push_event(
            ConfigEvent::new(
                ConfigEventKind::Rollback,
                Some(id.to_owned()),
                context_source(ctx),
            )
            .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()))
            .with_extra(
                "rollback_of",
                ConfigValue::Int(target_revision.min(i64::MAX as u64) as i64),
            )
            .with_extra("revision_before", ConfigValue::Int(entry.revision as i64))
            .with_extra(
                "revision",
                ConfigValue::Int(new_revision.min(i64::MAX as u64) as i64),
            ),
        );
        Ok(ConfigMutationResult {
            config_id: id.to_owned(),
            operation: "rollback".to_owned(),
            persisted: true,
            dry_run: false,
            revision_before: Some(entry.revision),
            revision: Some(new_revision),
            changed_paths,
            diff: Some(diff_redacted),
            warnings: Vec::new(),
            persisted_state: "persisted".to_owned(),
            applied: false,
            apply_state: apply_state.to_owned(),
            pending: pending_for_result,
            reload_strategy: strategy_name,
            restart_required,
            backup: Some(ConfigValue::Map(vec![
                (
                    "revision".to_owned(),
                    ConfigValue::Int(new_revision.min(i64::MAX as u64) as i64),
                ),
                (
                    "rollback_of".to_owned(),
                    ConfigValue::Int(target_revision.min(i64::MAX as u64) as i64),
                ),
            ])),
            validation: Some(validation_to_value(&validation)),
        })
    }

    // ---------------- 刷新/外部修改 ----------------

    /// 重新读取磁盘并采纳外部修改（不覆盖外部内容；有效变更 revision+1 并记录 external_changed）。
    /// 外部修改解析/Schema 失败：保留磁盘内容与最后有效 revision，状态置 `ParseError` + last_error，
    /// 后续写入被拒绝（直到外部恢复合法或 refresh 采纳）。
    fn mark_entry_external_error(&self, id: &str, error: &ConfigError) {
        if let Ok(mut state) = self.inner.state.lock() {
            if let Some(runtime) = state.entries.get_mut(id) {
                runtime.entry.status = ConfigStatus::ParseError;
                runtime.entry.last_error = Some(error.clone());
                runtime.entry.capabilities = ConfigCapabilities::readonly(false);
            }
        }
    }

    pub fn refresh(&self, ctx: &ConfigContext) -> ConfigResult<Vec<ConfigEvent>> {
        let ids: Vec<String> = {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            state
                .entries
                .iter()
                .filter(|(_, runtime)| runtime.entry.source.is_file())
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut events = Vec::new();
        for id in ids {
            let Some(path) = self.entry_path_str(&id)? else {
                continue;
            };
            // 先取得写锁，再读取缓存快照和磁盘内容：避免“锁外读旧缓存 → 其他线程提交 →
            // 本线程拿到锁后用旧 revision/hash 覆盖”的 TOCTOU。hash 快路径也必须在锁内，
            // 否则可能把另一写线程刚提交的新 hash 误判为未变化。
            let _file_lock = self.acquire_file_lock(&ConfigId::parse(&id)?)?;
            let (entry, old_doc) = {
                let state = self
                    .inner
                    .state
                    .lock()
                    .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
                let Some(runtime) = state.entries.get(&id) else {
                    continue;
                };
                (runtime.entry.clone(), runtime.doc.clone())
            };
            if !path.exists() {
                // 外部删除：不把缓存当有效内容；标记 NotFound/不可写并发出 valid=false 事件（不推进 revision）。
                if entry.status != ConfigStatus::NotFound {
                    let error = ConfigError::new(
                        ConfigErrorCode::ConfigNotFound,
                        "配置文件已被外部删除（保留最后有效快照；重新创建后可恢复）",
                    )
                    .with_config_id(&id);
                    {
                        let mut state = self
                            .inner
                            .state
                            .lock()
                            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
                        if let Some(runtime) = state.entries.get_mut(&id) {
                            runtime.entry.status = ConfigStatus::NotFound;
                            runtime.entry.last_error = Some(error.clone());
                            runtime.entry.capabilities = ConfigCapabilities::readonly(false);
                        }
                    }
                    self.audit(ctx, "config.external_changed", &id, "error");
                    events.push(external_event_with_error(
                        &id,
                        &ctx.principal,
                        entry.revision,
                        &error,
                    ));
                }
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            let hash = sha256_hex(&bytes);
            if hash == entry.content_hash {
                if entry.status == ConfigStatus::ParseError {
                    // 外部内容恢复为最后有效 revision 的原文：清除 ParseError 状态（不推进 revision）。
                    {
                        let mut state = self
                            .inner
                            .state
                            .lock()
                            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
                        if let Some(runtime) = state.entries.get_mut(&id) {
                            runtime.entry.status = if entry.schema.is_none() {
                                ConfigStatus::Unvalidated
                            } else {
                                ConfigStatus::Ready
                            };
                            runtime.entry.last_error = None;
                            runtime.entry.capabilities = ConfigCapabilities {
                                readable: true,
                                writable: if entry.schema.is_some() {
                                    true
                                } else {
                                    self.inner.options.unvalidated_write
                                },
                                schema_validated: entry.schema.is_some(),
                                reloadable: false,
                                runtime_backed: false,
                                unvalidated: entry.schema.is_none(),
                            };
                        }
                    }
                    self.audit(ctx, "config.external_changed", &id, "ok");
                    let mut event = ConfigEvent::new(
                        ConfigEventKind::ExternalChanged,
                        Some(id.clone()),
                        "watcher",
                    )
                    .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                    event.revision = Some(entry.revision);
                    event.revision_before = Some(entry.revision);
                    event.valid = Some(true);
                    event.pending = entry
                        .pending_apply
                        .as_ref()
                        .map(|pending| pending.as_str().to_owned());
                    events.push(event);
                }
                continue;
            }
            let (text, encoding) = match decode_text(&bytes, &entry.format) {
                Ok(value) => value,
                Err(error) => {
                    self.mark_entry_external_error(&id, &error);
                    self.audit(ctx, "config.external_changed", &id, "error");
                    events.push(external_event_with_error(
                        &id,
                        &ctx.principal,
                        entry.revision,
                        &error,
                    ));
                    continue;
                }
            };
            let provider = self.provider(&entry.format)?;
            let limits = self.inner.options.limits();
            match provider.load(&entry.source, &text, encoding, &limits) {
                Ok(doc) => {
                    let validation = validate_value(entry.schema.as_ref(), &doc.root);
                    if !validation.ok {
                        let error = ConfigError::new(
                            ConfigErrorCode::ConfigValidationError,
                            "外部修改未通过 Schema 校验（保留磁盘内容，不覆盖）",
                        )
                        .with_config_id(&id)
                        .with_details(validation_to_value(&validation));
                        self.mark_entry_external_error(&id, &error);
                        self.audit(ctx, "config.external_changed", &id, "error");
                        events.push(external_event_with_error(
                            &id,
                            &ctx.principal,
                            entry.revision,
                            &error,
                        ));
                        continue;
                    }
                    let new_revision = entry.revision.saturating_add(1).max(2);
                    let diff = old_doc
                        .as_ref()
                        .map(|old| diff_values(&old.root, &doc.root))
                        .unwrap_or_default();
                    let diff_redacted = diff_to_value_redacted(entry.schema.as_ref(), &diff);
                    let changed_paths = diff.changed_paths();
                    let strategy = pending_from_strategy(entry.schema.as_ref(), &diff_paths(&diff));
                    let new_pending =
                        merge_pending(entry.pending_apply.clone(), strategy, new_revision);
                    self.write_snapshot_with_revision(&id, &entry.format, new_revision, &bytes)?;
                    {
                        let mut state = self
                            .inner
                            .state
                            .lock()
                            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
                        if let Some(runtime) = state.entries.get_mut(&id) {
                            runtime.entry.revision = new_revision;
                            runtime.entry.content_hash = hash;
                            runtime.entry.file_fingerprint = file_fingerprint(&path);
                            runtime.entry.pending_apply = new_pending;
                            runtime.entry.status = if entry.schema.is_none() {
                                ConfigStatus::Unvalidated
                            } else {
                                ConfigStatus::Ready
                            };
                            runtime.entry.last_error = None;
                            runtime.entry.capabilities = ConfigCapabilities {
                                readable: true,
                                writable: if entry.schema.is_some() {
                                    true
                                } else {
                                    self.inner.options.unvalidated_write
                                },
                                schema_validated: entry.schema.is_some(),
                                reloadable: false,
                                runtime_backed: false,
                                unvalidated: entry.schema.is_none(),
                            };
                            runtime.doc = Some(doc);
                        }
                    }
                    let record = self.history_record(
                        &entry,
                        entry.revision,
                        new_revision,
                        "external",
                        "external",
                        "watcher",
                        &changed_paths,
                        Some(&diff_redacted),
                        Some((&ctx.request_id, &ctx.trace_id)),
                        "external_changed",
                    );
                    self.write_history(&id, new_revision, &record)?;
                    self.audit(ctx, "config.external_changed", &id, "ok");
                    let mut event = ConfigEvent::new(
                        ConfigEventKind::ExternalChanged,
                        Some(id.clone()),
                        "watcher",
                    )
                    .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone()));
                    event.revision_before = Some(entry.revision);
                    event.revision = Some(new_revision);
                    event.changed_paths = changed_paths;
                    event.valid = Some(true);
                    events.push(event);
                }
                Err(error) => {
                    self.mark_entry_external_error(&id, &error);
                    self.audit(ctx, "config.external_changed", &id, "error");
                    events.push(external_event_with_error(
                        &id,
                        &ctx.principal,
                        entry.revision,
                        &error,
                    ));
                }
            }
        }
        self.save_state()?;
        for event in &events {
            self.push_event(event.clone());
        }
        Ok(events)
    }

    // ---------------- 注册/注销/Schema ----------------

    pub fn register(
        &self,
        ctx: &ConfigContext,
        request: RegisterRequest,
    ) -> ConfigResult<ConfigEntry> {
        if let Err(error) = permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &placeholder_entry(&request.id),
            ConfigOperation::Register,
            &[],
        ) {
            self.audit(ctx, "config.register", request.id.as_str(), "denied");
            return Err(error);
        }
        {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if state.entries.contains_key(request.id.as_str()) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigIdConflict,
                    format!("配置 ID 已存在：{}", request.id),
                ));
            }
        }
        let path = match &request.source {
            ConfigSource::File { relative_path, .. } => {
                Some(self.inner.workdir.join(relative_path))
            }
            _ => None,
        };
        let id = request.id.clone();
        let mut external_events = Vec::new();
        let runtime = match &path {
            Some(path) => self.load_or_placeholder(request, path, None, &mut external_events)?,
            None => EntryRuntime {
                entry: placeholder_entry(&id),
                doc: None,
                path: None,
            },
        };
        let entry = runtime.entry.clone();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            state.entries.insert(id.as_str().to_owned(), runtime);
            if !state.order.contains(&id.as_str().to_owned()) {
                state.order.push(id.as_str().to_owned());
            }
        }
        self.save_state()?;
        self.audit(ctx, "config.register", id.as_str(), "ok");
        self.push_event(
            ConfigEvent::new(
                ConfigEventKind::Registered,
                Some(id.as_str().to_owned()),
                context_source(ctx),
            )
            .with_request(Some(ctx.request_id.clone()), Some(ctx.trace_id.clone())),
        );
        Ok(entry)
    }

    pub fn unregister(&self, ctx: &ConfigContext, id: &str) -> ConfigResult<()> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::Unregister,
            &[],
        )?;
        if entry.registered_by == RegistrationOrigin::Builtin {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigPermissionDenied,
                "内置配置不能注销",
            )
            .with_config_id(id));
        }
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            state.entries.remove(id);
            state.order.retain(|item| item != id);
        }
        self.save_state()?;
        self.audit(ctx, "config.unregister", id, "ok");
        Ok(())
    }

    pub fn set_schema(
        &self,
        ctx: &ConfigContext,
        id: &str,
        schema: Option<ConfigSchema>,
    ) -> ConfigResult<ConfigEntry> {
        let config_id = ConfigId::parse(id)?;
        let entry = self.entry_or_err(&config_id)?;
        permissions::authorize(
            &ctx.principal,
            &self.inner.options.remote,
            &entry,
            ConfigOperation::SetSchema,
            &[],
        )?;
        let runtime = self.runtime_entry(&config_id)?;
        if let Some(doc) = &runtime.doc {
            let validation = validate_value(schema.as_ref(), &doc.root);
            if !validation.ok {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigValidationError,
                    "当前配置内容不符合新 Schema",
                )
                .with_config_id(id)
                .with_details(validation_to_value(&validation)));
            }
        }
        let mut updated = entry.clone();
        updated.schema = schema;
        updated.capabilities.schema_validated = updated.schema.is_some();
        updated.capabilities.unvalidated = updated.schema.is_none();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
            if let Some(runtime) = state.entries.get_mut(id) {
                runtime.entry = updated.clone();
            }
        }
        self.save_state()?;
        self.audit(ctx, "config.set_schema", id, "ok");
        Ok(updated)
    }

    // ---------------- 事件/审计 ----------------

    pub fn drain_events(&self) -> Vec<ConfigEvent> {
        self.inner
            .events
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    pub fn pending_event_count(&self) -> usize {
        self.inner
            .events
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0)
    }

    fn push_event(&self, event: ConfigEvent) {
        if let Ok(mut events) = self.inner.events.lock() {
            events.push(event);
        }
    }

    fn audit(&self, ctx: &ConfigContext, action: &str, target: &str, result: &str) {
        let (_, actor, principal) = context_identity(ctx);
        self.inner.audit.record(ConfigAuditRecord {
            source: "config".to_owned(),
            actor,
            principal,
            action: action.to_owned(),
            target: target.to_owned(),
            result: result.to_owned(),
            event_id: ctx.request_id.clone(),
            trace_id: ctx.trace_id.clone(),
        });
    }

    // ---------------- 内部辅助 ----------------

    fn snapshot_entries(&self) -> ConfigResult<Vec<ConfigEntry>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        let mut entries: Vec<ConfigEntry> = state
            .entries
            .values()
            .map(|runtime| runtime.entry.clone())
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(entries)
    }

    fn entry_or_err(&self, id: &ConfigId) -> ConfigResult<ConfigEntry> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        state
            .entries
            .get(id.as_str())
            .map(|runtime| runtime.entry.clone())
            .ok_or_else(|| {
                ConfigError::new(
                    ConfigErrorCode::ConfigNotRegistered,
                    format!("配置未注册：{id}"),
                )
                .with_config_id(id.as_str())
            })
    }

    fn runtime_entry(&self, id: &ConfigId) -> ConfigResult<EntryRuntime> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        state.entries.get(id.as_str()).cloned().ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::ConfigNotRegistered,
                format!("配置未注册：{id}"),
            )
            .with_config_id(id.as_str())
        })
    }

    fn entry_path(&self, id: &ConfigId) -> ConfigResult<Option<PathBuf>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        Ok(state
            .entries
            .get(id.as_str())
            .and_then(|runtime| runtime.path.clone()))
    }

    fn entry_path_str(&self, id: &str) -> ConfigResult<Option<PathBuf>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        Ok(state
            .entries
            .get(id)
            .and_then(|runtime| runtime.path.clone()))
    }

    fn acquire_file_lock(&self, id: &ConfigId) -> ConfigResult<FileLock> {
        acquire_file_lock_at(
            &self
                .inner
                .state_dir
                .join("locks")
                .join(format!("{}.lock", safe_id(id.as_str()))),
            Duration::from_millis(self.inner.options.max_lock_wait_ms.max(1)),
        )
        .map_err(|error| error.with_config_id(id.as_str()))
    }

    // ---- 状态持久化 ----

    fn state_path(&self) -> PathBuf {
        self.inner.state_dir.join("state.json")
    }

    fn load_state(&self) -> BTreeMap<String, PersistedState> {
        let mut map = BTreeMap::new();
        let Ok(text) = fs::read_to_string(self.state_path()) else {
            return map;
        };
        let Ok(value) = crate::json::parse_value(&text) else {
            return map;
        };
        let ConfigValue::Map(entries) = value else {
            return map;
        };
        let Some(ConfigValue::Map(entry_map)) =
            entries.iter().find(|(k, _)| k == "entries").map(|(_, v)| v)
        else {
            return map;
        };
        for (id, item) in entry_map {
            let ConfigValue::Map(fields) = item else {
                continue;
            };
            let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v);
            let revision = get("revision")
                .and_then(ConfigValue::as_i64)
                .unwrap_or(1)
                .max(1) as u64;
            let content_hash = get("content_hash")
                .and_then(ConfigValue::as_str)
                .unwrap_or("")
                .to_owned();
            let applied_revision = get("applied_revision")
                .and_then(ConfigValue::as_i64)
                .filter(|value| *value >= 0)
                .map(|value| value as u64);
            let pending = get("pending")
                .and_then(ConfigValue::as_str)
                .map(str::to_owned);
            map.insert(
                id.clone(),
                PersistedState {
                    revision,
                    content_hash,
                    applied_revision,
                    pending,
                },
            );
        }
        map
    }

    fn save_state(&self) -> ConfigResult<()> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ConfigError::internal("配置状态锁中毒"))?;
        let mut entries: Vec<(String, ConfigValue)> = Vec::new();
        for (id, runtime) in &state.entries {
            if !runtime.entry.source.is_file() {
                continue;
            }
            let mut fields: Vec<(String, ConfigValue)> = vec![
                (
                    "revision".to_owned(),
                    ConfigValue::Int(runtime.entry.revision.min(i64::MAX as u64) as i64),
                ),
                (
                    "content_hash".to_owned(),
                    ConfigValue::Str(runtime.entry.content_hash.clone()),
                ),
            ];
            if let Some(applied) = runtime.entry.applied_revision {
                fields.push((
                    "applied_revision".to_owned(),
                    ConfigValue::Int(applied.min(i64::MAX as u64) as i64),
                ));
            }
            if let Some(pending) = &runtime.entry.pending_apply {
                fields.push((
                    "pending".to_owned(),
                    ConfigValue::Str(pending.as_str().to_owned()),
                ));
            }
            entries.push((id.clone(), ConfigValue::Map(fields)));
        }
        let value = ConfigValue::Map(vec![
            ("schema_version".to_owned(), ConfigValue::Int(1)),
            ("entries".to_owned(), ConfigValue::Map(entries)),
        ]);
        let bytes = crate::json::to_json_pretty(&value).into_bytes();
        atomic_write(&self.inner.workdir, &self.state_path(), &bytes)
    }

    // ---- 快照/历史 ----

    fn snapshot_path(&self, id: &str, format: &ConfigFormat, revision: u64) -> PathBuf {
        self.inner
            .state_dir
            .join("backups")
            .join(safe_id(id))
            .join(format!("rev-{revision}.{}", format_extension(format)))
    }

    fn snapshot_exists(&self, id: &str, revision: u64) -> bool {
        let dir = self.inner.state_dir.join("backups").join(safe_id(id));
        fs::read_dir(dir)
            .map(|read| {
                read.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .map(|name| {
                            parse_revision_file(name, "rev-", "").is_some()
                                && name.starts_with(&format!("rev-{revision}."))
                        })
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    }

    fn write_snapshot(&self, entry: &ConfigEntry, revision: u64, bytes: &[u8]) -> ConfigResult<()> {
        self.write_snapshot_with_revision(entry.id.as_str(), &entry.format, revision, bytes)
    }

    fn write_snapshot_with_revision(
        &self,
        id: &str,
        format: &ConfigFormat,
        revision: u64,
        bytes: &[u8],
    ) -> ConfigResult<()> {
        let path = self.snapshot_path(id, format, revision);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigBackupFailed,
                    format!("创建快照目录失败：{error}"),
                )
            })?;
        }
        atomic_write(&self.inner.workdir, &path, bytes).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigBackupFailed,
                format!("写入 revision {revision} 快照失败：{}", error.message),
            )
        })
    }

    fn read_snapshot(&self, id: &str, entry: &ConfigEntry, revision: u64) -> ConfigResult<String> {
        let path = self.snapshot_path(id, &entry.format, revision);
        let bytes = fs::read(&path).map_err(|_| {
            ConfigError::new(
                ConfigErrorCode::ConfigNotFound,
                format!("revision {revision} 的快照不存在（可能已被保留策略清理）"),
            )
            .with_config_id(id)
        })?;
        let (text, _) = decode_text(&bytes, &entry.format)?;
        Ok(text)
    }

    fn prune_snapshots(&self, id: &str, format: &ConfigFormat) -> ConfigResult<()> {
        let dir = self.inner.state_dir.join("backups").join(safe_id(id));
        let mut revisions: Vec<u64> = Vec::new();
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(rev) =
                        parse_revision_file(name, "rev-", &format!(".{}", format_extension(format)))
                    {
                        revisions.push(rev);
                    }
                }
            }
        }
        revisions.sort_unstable();
        let keep = self.inner.options.backup_keep;
        if revisions.len() > keep {
            let remove_count = revisions.len() - keep;
            for revision in revisions.into_iter().take(remove_count) {
                let _ = fs::remove_file(self.snapshot_path(id, format, revision));
            }
        }
        Ok(())
    }

    fn write_history(&self, id: &str, revision: u64, record: &ConfigValue) -> ConfigResult<()> {
        let dir = self.inner.state_dir.join("history").join(safe_id(id));
        fs::create_dir_all(&dir).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("创建历史目录失败：{error}"),
            )
        })?;
        let path = dir.join(format!("rev-{revision}.json"));
        let bytes = crate::json::to_json_pretty(record).into_bytes();
        atomic_write(&self.inner.workdir, &path, &bytes)
    }

    fn prune_history(&self, id: &str) -> ConfigResult<()> {
        let dir = self.inner.state_dir.join("history").join(safe_id(id));
        let mut revisions: Vec<u64> = Vec::new();
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(rev) = parse_revision_file(name, "rev-", ".json") {
                        revisions.push(rev);
                    }
                }
            }
        }
        revisions.sort_unstable();
        let keep = self.inner.options.history_keep;
        if revisions.len() > keep {
            let remove_count = revisions.len() - keep;
            for revision in revisions.into_iter().take(remove_count) {
                let _ = fs::remove_file(dir.join(format!("rev-{revision}.json")));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn history_record(
        &self,
        entry: &ConfigEntry,
        revision_before: u64,
        revision_after: u64,
        actor: &str,
        principal: &str,
        source: &str,
        changed_paths: &[String],
        diff_redacted: Option<&ConfigValue>,
        request: Option<(&String, &String)>,
        result: &str,
    ) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "config_id".to_owned(),
                ConfigValue::Str(entry.id.as_str().to_owned()),
            ),
            (
                "revision_before".to_owned(),
                ConfigValue::Int(revision_before.min(i64::MAX as u64) as i64),
            ),
            (
                "revision_after".to_owned(),
                ConfigValue::Int(revision_after.min(i64::MAX as u64) as i64),
            ),
            ("actor".to_owned(), ConfigValue::Str(actor.to_owned())),
            (
                "principal".to_owned(),
                ConfigValue::Str(principal.to_owned()),
            ),
            ("source".to_owned(), ConfigValue::Str(source.to_owned())),
            (
                "changed_paths".to_owned(),
                ConfigValue::List(
                    changed_paths
                        .iter()
                        .map(|path| ConfigValue::Str(path.clone()))
                        .collect(),
                ),
            ),
            (
                "timestamp".to_owned(),
                ConfigValue::Int((now_ms() / 1000) as i64),
            ),
            ("result".to_owned(), ConfigValue::Str(result.to_owned())),
            (
                "revision".to_owned(),
                ConfigValue::Int(revision_after.min(i64::MAX as u64) as i64),
            ),
        ];
        if let Some(diff) = diff_redacted {
            fields.push(("diff".to_owned(), diff.clone()));
        }
        if let Some((request_id, trace_id)) = request {
            fields.push((
                "request_id".to_owned(),
                ConfigValue::Str(request_id.clone()),
            ));
            fields.push(("trace_id".to_owned(), ConfigValue::Str(trace_id.clone())));
        }
        ConfigValue::Map(fields)
    }
}

// ---------------- 文件锁 ----------------
// 写互斥使用操作系统对同一锁文件的独占锁（跨进程 + 同进程多线程）。
// 锁文件保留在磁盘上，由内核在句柄关闭或进程退出时自动释放，避免通过删除旧文件破锁：
// 删除后其他进程会在新 inode 上创建一把不同的锁，导致旧持有者与新持有者并发写入。

struct FileLock {
    _file: fs::File,
}

fn acquire_file_lock_at(path: &Path, timeout: Duration) -> ConfigResult<FileLock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("创建锁目录失败：{error}"),
            )
        })?;
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("打开配置锁文件失败：{error}"),
            )
        })?;
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => {
                // 锁内写入仅用于诊断；锁文件本身不删除。
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                let _ = writeln!(file, "pid={} ts_ms={}", std::process::id(), now_ms());
                let _ = file.sync_all();
                return Ok(FileLock { _file: file });
            }
            Err(fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= timeout {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigConcurrentModification,
                        "配置写锁等待超时（可能有其他进程正在修改）",
                    )
                    .retryable());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigWriteFailed,
                    format!("获取配置写锁失败（当前平台可能不支持文件锁）：{error}"),
                ));
            }
        }
    }
}

// ---------------- 原子写/文件安全 ----------------

fn atomic_write(workdir: &Path, target: &Path, bytes: &[u8]) -> ConfigResult<()> {
    ensure_safe_target(workdir, target)?;
    let parent = target
        .parent()
        .ok_or_else(|| ConfigError::new(ConfigErrorCode::ConfigWriteFailed, "目标没有父目录"))?;
    check_disk_space(parent, bytes.len() as u64 + 64 * 1024)?;
    let temp = parent.join(format!(
        ".atlas-config-tmp-{}-{}-{}",
        std::process::id(),
        now_ms(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, target)
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigWriteFailed,
            format!("原子写入失败：{error}"),
        ));
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn ensure_safe_target(workdir: &Path, target: &Path) -> ConfigResult<()> {
    if let Ok(metadata) = fs::symlink_metadata(target) {
        if metadata.file_type().is_symlink() {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigPathForbidden,
                "目标是符号链接，拒绝写入（防符号链接逃逸）",
            ));
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| ConfigError::new(ConfigErrorCode::ConfigPathForbidden, "目标没有父目录"))?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        ConfigError::new(
            ConfigErrorCode::ConfigWriteFailed,
            format!("父目录不可访问：{error}"),
        )
    })?;
    // 状态目录（.atlas/config-hub）与工作目录内均允许；要求位于 workdir 内。
    let canonical_workdir = fs::canonicalize(workdir).map_err(|error| {
        ConfigError::new(
            ConfigErrorCode::ConfigWriteFailed,
            format!("工作目录不可访问：{error}"),
        )
    })?;
    if !canonical_parent.starts_with(&canonical_workdir) {
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigPathForbidden,
            "目标父目录不在工作目录内，拒绝写入",
        ));
    }
    Ok(())
}

fn check_disk_space(parent: &Path, needed: u64) -> ConfigResult<()> {
    use sysinfo::Disks;
    let disks = Disks::new_with_refreshed_list();
    let mut best: Option<u64> = None;
    for disk in disks.list() {
        let mount = disk.mount_point();
        if parent.starts_with(mount) {
            let available = disk.available_space();
            best = Some(
                best.map(|current| current.max(available))
                    .unwrap_or(available),
            );
        }
    }
    if let Some(available) = best {
        if available < needed {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigWriteFailed,
                format!("磁盘可用空间不足：需要约 {needed} 字节，剩余 {available} 字节"),
            ));
        }
    }
    Ok(())
}

// ---------------- 文本编解码/哈希/指纹 ----------------

fn decode_text(bytes: &[u8], format: &ConfigFormat) -> ConfigResult<(String, TextEncoding)> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = String::from_utf8(bytes[3..].to_vec()).map_err(|_| {
            ConfigError::new(ConfigErrorCode::ConfigParseError, "UTF-8（BOM）解码失败")
        })?;
        return Ok((text, TextEncoding::Utf8Bom));
    }
    match String::from_utf8(bytes.to_vec()) {
        Ok(text) => Ok((text, TextEncoding::Utf8)),
        Err(_) if matches!(format, ConfigFormat::Properties) => Ok((
            bytes.iter().map(|byte| *byte as char).collect(),
            TextEncoding::Latin1,
        )),
        Err(_) => Err(ConfigError::new(
            ConfigErrorCode::ConfigFormatUnsupported,
            "仅支持 UTF-8 文本（Properties 支持 ISO-8859-1）",
        )),
    }
}

fn encode_text(text: &str, encoding: TextEncoding) -> ConfigResult<Vec<u8>> {
    match encoding {
        TextEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        TextEncoding::Utf8Bom => {
            let mut bytes = vec![0xEF, 0xBB, 0xBF];
            bytes.extend_from_slice(text.as_bytes());
            Ok(bytes)
        }
        TextEncoding::Latin1 => {
            let mut bytes = Vec::with_capacity(text.len());
            for ch in text.chars() {
                let code = ch as u32;
                if code <= 0xFF {
                    bytes.push(code as u8);
                } else {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigFormatUnsupported,
                        format!("Latin-1 无法编码字符 U+{code:04X}"),
                    ));
                }
            }
            Ok(bytes)
        }
    }
}

fn entry_encoding(text: &str, format: &ConfigFormat) -> TextEncoding {
    let _ = (text, format);
    TextEncoding::Utf8
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = fs::metadata(path).ok()?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}", metadata.dev(), metadata.ino()))
    };
    #[cfg(not(unix))]
    let identity = None;
    Some(FileFingerprint {
        size: metadata.len(),
        modified_ms,
        identity,
    })
}

// ---------------- 修改请求/结果辅助 ----------------

#[derive(Debug, Clone)]
enum Mutation {
    Set {
        path: ConfigPath,
        value: ConfigValue,
    },
    Delete {
        path: ConfigPath,
    },
    Patch {
        items: Vec<(ConfigPath, ConfigValue)>,
    },
    ApplyDocument {
        value: ConfigValue,
    },
    /// 调用方提供整文档文本（旧路径适配器：`PermissionFile::to_yaml` 等）；
    /// 仍经解析/Schema/只读/冲突/原子写/历史/审计。
    ApplyText {
        text: String,
    },
}

impl Mutation {
    fn target_path(&self) -> Option<&ConfigPath> {
        match self {
            Mutation::Set { path, .. } | Mutation::Delete { path } => Some(path),
            Mutation::Patch { items } => items.first().map(|(path, _)| path),
            Mutation::ApplyDocument { .. } | Mutation::ApplyText { .. } => None,
        }
    }
}

fn mutation_target_path(mutation: &Mutation) -> Option<ConfigPath> {
    mutation.target_path().cloned()
}

fn mutation_operation(mutation: &Mutation) -> &'static str {
    match mutation {
        Mutation::Set { .. } => "set",
        Mutation::Delete { .. } => "delete",
        Mutation::Patch { .. } => "patch",
        Mutation::ApplyDocument { .. } | Mutation::ApplyText { .. } => "apply",
    }
}

fn mutation_paths(mutation: &Mutation, format: &ConfigFormat) -> Vec<ConfigPath> {
    let normalize = |path: &ConfigPath| {
        normalize_service_path(Some(path.clone()), format).unwrap_or_else(ConfigPath::root)
    };
    match mutation {
        Mutation::Set { path, .. } | Mutation::Delete { path } => {
            vec![normalize(path)]
        }
        Mutation::Patch { items } => items.iter().map(|(path, _)| normalize(path)).collect(),
        Mutation::ApplyDocument { .. } | Mutation::ApplyText { .. } => vec![ConfigPath::root()],
    }
}

fn normalize_service_path(path: Option<ConfigPath>, format: &ConfigFormat) -> Option<ConfigPath> {
    let path = path?;
    if matches!(format, ConfigFormat::Properties) {
        normalize_path_for_format(path.raw(), format.clone()).ok()
    } else {
        Some(path)
    }
}

/// `validate` 使用的严格路径规范化：非法路径/不可表示值必须返回参数错误，
/// 不能退回 root 或原值后得到看似有效的校验结果。
fn checked_service_path(path: ConfigPath, format: &ConfigFormat) -> ConfigResult<ConfigPath> {
    if matches!(format, ConfigFormat::Properties) {
        normalize_path_for_format(path.raw(), format.clone())
    } else {
        Ok(path)
    }
}

fn normalize_value_for_format(
    format: ConfigFormat,
    value: ConfigValue,
) -> ConfigResult<ConfigValue> {
    if matches!(format, ConfigFormat::Properties) {
        match value {
            ConfigValue::Str(text) => Ok(ConfigValue::Str(text)),
            ConfigValue::Int(number) => Ok(ConfigValue::Str(number.to_string())),
            ConfigValue::Float(number) if number.is_finite() => {
                Ok(ConfigValue::Str(number.to_string()))
            }
            ConfigValue::Bool(flag) => Ok(ConfigValue::Str(flag.to_string())),
            ConfigValue::Null => Ok(ConfigValue::Str(String::new())),
            _ => Err(ConfigError::invalid_argument(
                "Properties 只支持标量值（字符串/数字/布尔/null→空串）",
            )),
        }
    } else {
        Ok(value)
    }
}

fn build_edits(
    mutation: &Mutation,
    format: &ConfigFormat,
) -> ConfigResult<(Vec<ConfigEdit>, RewritePolicy)> {
    let normalize_path = |path: &ConfigPath| {
        normalize_service_path(Some(path.clone()), format).unwrap_or_else(ConfigPath::root)
    };
    let normalize_value =
        |value: &ConfigValue| normalize_value_for_format(format.clone(), value.clone());
    let edits = match mutation {
        Mutation::Set { path, value } => vec![ConfigEdit::Set {
            path: normalize_path(path),
            value: normalize_value(value)?,
        }],
        Mutation::Delete { path } => vec![ConfigEdit::Delete {
            path: normalize_path(path),
        }],
        Mutation::Patch { items } => {
            if items.is_empty() {
                return Err(ConfigError::invalid_argument("patch 不能为空"));
            }
            let mut edits = Vec::new();
            for (path, value) in items {
                edits.push(ConfigEdit::Set {
                    path: normalize_path(path),
                    value: normalize_value(value)?,
                });
            }
            edits
        }
        Mutation::ApplyText { .. } => {
            return Err(ConfigError::invalid_argument(
                "ApplyText 不通过 build_edits 构造编辑",
            ));
        }
        Mutation::ApplyDocument { value } => {
            let value = match format {
                ConfigFormat::Properties => {
                    let ConfigValue::Map(entries) = value else {
                        return Err(ConfigError::invalid_argument(
                            "Properties 根文档必须是键值映射",
                        ));
                    };
                    let mut normalized = Vec::new();
                    for (key, item) in entries {
                        normalized.push((key.clone(), normalize_value(item)?));
                    }
                    ConfigValue::Map(normalized)
                }
                _ => value.clone(),
            };
            vec![ConfigEdit::SetDocument { value }]
        }
    };
    Ok((edits, RewritePolicy::PreserveOnly))
}

fn pending_from_strategy(
    schema: Option<&ConfigSchema>,
    paths: &[ConfigPath],
) -> Option<ReloadStrategy> {
    let schema = schema?;
    let mut best: Option<ReloadStrategy> = None;
    let rank = |strategy: &ReloadStrategy| -> u8 {
        match strategy {
            ReloadStrategy::None => 0,
            ReloadStrategy::HotReload => 1,
            ReloadStrategy::PluginReload => 2,
            ReloadStrategy::ServerRestart => 3,
            ReloadStrategy::Custom(_) => 4,
        }
    };
    for path in paths {
        if let Some(strategy) = schema.reload_strategy_for(path) {
            let replace = match &best {
                Some(existing) => rank(&strategy) >= rank(existing),
                None => true,
            };
            if replace {
                best = Some(strategy);
            }
        }
    }
    best.filter(|strategy| !matches!(strategy, ReloadStrategy::None))
}

fn reload_strategy_name(strategy: &ReloadStrategy) -> String {
    match strategy {
        ReloadStrategy::None => "none".to_owned(),
        ReloadStrategy::HotReload => "hot_reload".to_owned(),
        ReloadStrategy::PluginReload => "plugin_reload".to_owned(),
        ReloadStrategy::ServerRestart => "server_restart".to_owned(),
        ReloadStrategy::Custom(name) => name.clone(),
    }
}

fn merge_pending(
    existing: Option<PendingApply>,
    strategy: Option<ReloadStrategy>,
    new_revision: u64,
) -> Option<PendingApply> {
    let new_pending = match strategy {
        Some(ReloadStrategy::ServerRestart) => Some(PendingApply::PendingRestart {
            since_revision: new_revision,
        }),
        Some(ReloadStrategy::HotReload)
        | Some(ReloadStrategy::PluginReload)
        | Some(ReloadStrategy::Custom(_)) => Some(PendingApply::PendingReload {
            since_revision: new_revision,
        }),
        _ => None,
    };
    match (existing, new_pending) {
        (
            Some(PendingApply::PendingRestart { since_revision }),
            Some(PendingApply::PendingReload { .. }),
        ) => Some(PendingApply::PendingRestart { since_revision }),
        (_, Some(pending)) => Some(pending),
        (existing, None) => existing,
    }
}

fn parse_pending(text: &str) -> Option<PendingApply> {
    match text {
        "restart" => Some(PendingApply::PendingRestart { since_revision: 0 }),
        "reload" => Some(PendingApply::PendingReload { since_revision: 0 }),
        _ => None,
    }
}

fn diff_paths(diff: &ValueDiff) -> Vec<ConfigPath> {
    diff.changed_paths()
        .into_iter()
        .filter_map(|path| {
            ConfigPath::parse(&path)
                .ok()
                .or_else(|| Some(ConfigPath::literal(path)))
        })
        .collect()
}

fn is_denied(error: &ConfigError) -> bool {
    matches!(
        error.code,
        ConfigErrorCode::ConfigPermissionDenied
            | ConfigErrorCode::ConfigPathForbidden
            | ConfigErrorCode::ConfigFieldReadOnly
            | ConfigErrorCode::ConfigUnverifiedWrite
            | ConfigErrorCode::ConfigSecretRedacted
    )
}

fn audit_target(id: &str, path: Option<&ConfigPath>) -> String {
    match path {
        Some(path) if !path.is_root() => format!("{id}#{}", path.display()),
        _ => id.to_owned(),
    }
}

fn suggested_permissions(id: &ConfigId, category: &ConfigCategory) -> ConfigPermissions {
    use crate::permissions::*;
    let (read, write) = match category {
        ConfigCategory::Atlas => {
            return builtins::builtin_permissions(id.as_str());
        }
        ConfigCategory::Minecraft | ConfigCategory::Discovered => {
            let mut read = vec![CONFIG_MINECRAFT_READ.to_owned()];
            let mut write = vec![CONFIG_MINECRAFT_WRITE.to_owned()];
            if id.as_str() == "minecraft.server.properties" {
                read.push(CONFIG_SERVER_PROPERTIES_READ.to_owned());
                write.push(CONFIG_SERVER_PROPERTIES_WRITE.to_owned());
            }
            (read, write)
        }
        ConfigCategory::Mod => (
            vec![CONFIG_MOD_READ.to_owned()],
            vec![CONFIG_MOD_WRITE.to_owned()],
        ),
        ConfigCategory::Plugin => (
            vec![CONFIG_PLUGIN_READ.to_owned()],
            vec![CONFIG_PLUGIN_WRITE.to_owned()],
        ),
        ConfigCategory::Custom(name) => (
            vec![format!("config.{name}.read")],
            vec![format!("config.{name}.write")],
        ),
    };
    ConfigPermissions {
        read,
        write,
        secret_read: vec![CONFIG_SECRET_READ.to_owned()],
        secret_write: vec![CONFIG_SECRET_WRITE.to_owned()],
        reload: vec![CONFIG_RELOAD.to_owned(), CONFIG_APPLY.to_owned()],
    }
}

fn placeholder_entry(id: &ConfigId) -> ConfigEntry {
    ConfigEntry {
        id: id.clone(),
        name: id.as_str().to_owned(),
        description: None,
        category: id.category(),
        format: ConfigFormat::Yaml,
        source: ConfigSource::Virtual {
            provider: "placeholder".to_owned(),
        },
        schema: None,
        capabilities: ConfigCapabilities::default(),
        permissions: ConfigPermissions::default(),
        revision: 0,
        applied_revision: None,
        pending_apply: None,
        status: ConfigStatus::Disabled,
        content_hash: String::new(),
        file_fingerprint: None,
        registered_by: RegistrationOrigin::User,
        last_error: None,
        disabled: false,
    }
}

// ---------------- 脱敏/diff/校验序列化 ----------------

/// 将值中的 secret 字段脱敏（`[REDACTED]`）；无 Schema 时无法识别 secret（保持原值并依赖上层权限）。
fn redact_value(
    schema: Option<&ConfigSchema>,
    path: &ConfigPath,
    value: &ConfigValue,
) -> ConfigValue {
    let Some(schema) = schema else {
        return value.clone();
    };
    if path.is_root() {
        return redact_node_at(schema, &schema.root, &ConfigPath::root(), value);
    }
    match schema_node_for(schema, path) {
        Some(node) => redact_node_at(schema, node, path, value),
        None => {
            if node_contains_secret_at(schema, path) {
                ConfigValue::Str("[REDACTED]".to_owned())
            } else {
                value.clone()
            }
        }
    }
}

/// Schema 路径查找：先按段解析；失败时对含 `.` 的扁平键（Properties）回退为字面量键。
fn schema_node_for<'a>(
    schema: &'a ConfigSchema,
    path: &ConfigPath,
) -> Option<&'a crate::schema::SchemaNode> {
    if let Some(node) = schema.node_at_path(path) {
        return Some(node);
    }
    if path.segments().len() > 1 {
        return schema.node_at_path(&ConfigPath::literal(path.raw()));
    }
    None
}

fn node_contains_secret_at(schema: &ConfigSchema, path: &ConfigPath) -> bool {
    let Some(node) = schema_node_for(schema, path) else {
        return false;
    };
    fn contains(node: &crate::schema::SchemaNode) -> bool {
        if node.secret {
            return true;
        }
        match &node.kind {
            crate::schema::SchemaType::Object => {
                node.properties.iter().any(|(_, child)| contains(child))
            }
            crate::schema::SchemaType::Array => {
                node.items.as_deref().map(contains).unwrap_or(false)
            }
            _ => false,
        }
    }
    contains(node)
}

fn redact_node_at(
    schema: &ConfigSchema,
    node: &crate::schema::SchemaNode,
    path: &ConfigPath,
    value: &ConfigValue,
) -> ConfigValue {
    if node.secret {
        return ConfigValue::Str("[REDACTED]".to_owned());
    }
    match (value, &node.kind) {
        (ConfigValue::Map(entries), crate::schema::SchemaType::Object) => ConfigValue::Map(
            entries
                .iter()
                .map(|(key, item)| {
                    let child_path = path.with_key(key);
                    match node.property(key) {
                        Some(child_node) => (
                            key.clone(),
                            redact_node_at(schema, child_node, &child_path, item),
                        ),
                        None => (
                            key.clone(),
                            if schema.write_requires_secret(&child_path) {
                                ConfigValue::Str("[REDACTED]".to_owned())
                            } else {
                                item.clone()
                            },
                        ),
                    }
                })
                .collect(),
        ),
        (ConfigValue::List(items), crate::schema::SchemaType::Array) => ConfigValue::List(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let child_path = path.with_index(index);
                    match &node.items {
                        Some(item_node) => redact_node_at(schema, item_node, &child_path, item),
                        None => item.clone(),
                    }
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn diff_to_value_redacted(schema: Option<&ConfigSchema>, diff: &ValueDiff) -> ConfigValue {
    let redact_at = |path: &str, value: &ConfigValue| -> ConfigValue {
        let config_path = ConfigPath::parse(path).unwrap_or_else(|_| ConfigPath::literal(path));
        redact_value(schema, &config_path, value)
    };
    let added: Vec<ConfigValue> = diff
        .added
        .iter()
        .map(|(path, value)| {
            ConfigValue::Map(vec![
                ("path".to_owned(), ConfigValue::Str(path.clone())),
                ("value".to_owned(), redact_at(path, value)),
            ])
        })
        .collect();
    let removed: Vec<ConfigValue> = diff
        .removed
        .iter()
        .map(|(path, value)| {
            ConfigValue::Map(vec![
                ("path".to_owned(), ConfigValue::Str(path.clone())),
                ("value".to_owned(), redact_at(path, value)),
            ])
        })
        .collect();
    let changed: Vec<ConfigValue> = diff
        .changed
        .iter()
        .map(|(path, before, after)| {
            ConfigValue::Map(vec![
                ("path".to_owned(), ConfigValue::Str(path.clone())),
                ("before".to_owned(), redact_at(path, before)),
                ("after".to_owned(), redact_at(path, after)),
            ])
        })
        .collect();
    ConfigValue::Map(vec![
        ("added".to_owned(), ConfigValue::List(added)),
        ("removed".to_owned(), ConfigValue::List(removed)),
        ("changed".to_owned(), ConfigValue::List(changed)),
    ])
}

fn empty_diff_value() -> ConfigValue {
    ConfigValue::Map(vec![
        ("added".to_owned(), ConfigValue::List(Vec::new())),
        ("removed".to_owned(), ConfigValue::List(Vec::new())),
        ("changed".to_owned(), ConfigValue::List(Vec::new())),
    ])
}

fn validation_to_value(result: &ValidationResult) -> ConfigValue {
    let issues: Vec<ConfigValue> = result
        .issues
        .iter()
        .map(|issue| {
            ConfigValue::Map(vec![
                (
                    "severity".to_owned(),
                    ConfigValue::Str(issue.severity.as_str().to_owned()),
                ),
                ("code".to_owned(), ConfigValue::Str(issue.code.clone())),
                ("path".to_owned(), ConfigValue::Str(issue.path.clone())),
                (
                    "message".to_owned(),
                    ConfigValue::Str(issue.message.clone()),
                ),
            ])
        })
        .collect();
    ConfigValue::Map(vec![
        ("ok".to_owned(), ConfigValue::Bool(result.ok)),
        ("issues".to_owned(), ConfigValue::List(issues)),
        (
            "checked_paths".to_owned(),
            ConfigValue::Int(result.checked_paths as i64),
        ),
        (
            "schema_validated".to_owned(),
            ConfigValue::Bool(result.schema_validated),
        ),
    ])
}

fn external_event(
    entry: &ConfigEntry,
    revision: u64,
    valid: bool,
    error: Option<&ConfigError>,
    changed_paths: &[String],
) -> ConfigEvent {
    let mut event = ConfigEvent::new(
        ConfigEventKind::ExternalChanged,
        Some(entry.id.as_str().to_owned()),
        "watcher",
    );
    event.revision = Some(revision);
    event.changed_paths = changed_paths.to_vec();
    event.valid = Some(valid);
    event.error = error.cloned();
    event
}

fn external_event_with_error(
    id: &str,
    principal: &ConfigPrincipal,
    revision: u64,
    error: &ConfigError,
) -> ConfigEvent {
    let _ = principal;
    let mut event = ConfigEvent::new(
        ConfigEventKind::ExternalChanged,
        Some(id.to_owned()),
        "watcher",
    );
    event.revision = Some(revision);
    event.valid = Some(false);
    event.error = Some(error.clone());
    event
}

// ---------------- 路径/文件名辅助 ----------------

fn safe_id(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn format_extension(format: &ConfigFormat) -> &'static str {
    match format {
        ConfigFormat::Yaml => "yml",
        ConfigFormat::Json => "json",
        ConfigFormat::Toml => "toml",
        ConfigFormat::Properties => "properties",
        ConfigFormat::Runtime => "runtime",
        ConfigFormat::Custom(_) => "custom",
    }
}

fn parse_revision_file(name: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let rest = name.strip_prefix(prefix)?;
    let rest = if suffix.is_empty() {
        rest.split('.').next()?
    } else {
        rest.strip_suffix(suffix)?
    };
    rest.parse::<u64>().ok()
}

fn prune_dir_keep(dir: &Path, keep: usize) -> std::io::Result<()> {
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(metadata) = entry.metadata() {
            if metadata.is_file() {
                entries.push((metadata.modified().unwrap_or(UNIX_EPOCH), entry.path()));
            }
        }
    }
    entries.sort_by_key(|(time, _)| *time);
    let remove_count = entries.len().saturating_sub(keep);
    for (_, path) in entries.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

fn relative_to(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .map(|value| value.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().to_string())
}

/// Phase 1：`ConfigService::open_with_providers` 计划；当前 ProviderRegistry 内置四种格式。
/// 自定义 Provider 可通过后续 API 注入（Phase 5）；`CustomProvider` 为占位实现。
pub fn builtin_provider_formats() -> Vec<String> {
    ProviderRegistry::builtin().formats()
}

/// 辅助：供测试/CLI 检查某个 Provider 能力（文档/兼容）。
pub fn provider_capabilities(format: &ConfigFormat) -> Option<ProviderCapabilities> {
    ProviderRegistry::builtin()
        .get(format)
        .map(|provider| provider.capabilities())
}

/// 测试/嵌入辅助：读取 `ConfigHubOptions`（从旧 Config）。
pub fn options_from_config(config: &Config) -> ConfigHubOptions {
    ConfigHubOptions::from_legacy_config(config)
}

/// 只读运行时视图值（供测试）。
pub fn runtime_snapshot() -> ConfigValue {
    builtins::runtime_snapshot()
}

/// 预留给 `ConfigService` 的错误构造（测试辅助）。
pub fn config_not_found(id: &str) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigNotFound, "配置不存在").with_config_id(id)
}

/// 预留给 `ConfigService` 的错误构造（测试辅助）。
pub fn config_not_registered(id: &str) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigNotRegistered, "配置未注册").with_config_id(id)
}
