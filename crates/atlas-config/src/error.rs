//! Configuration Hub 错误模型：稳定错误码 + 结构化上下文（不含 secret 值）。

use std::fmt;

use atlas_core::config::ConfigValue;

use crate::json;

/// 统一错误码（需求列表 + 少量明确标注的扩展码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigErrorCode {
    // 需求 §19 列出的错误码
    ConfigNotFound,
    ConfigNotRegistered,
    ConfigFormatUnsupported,
    ConfigParseError,
    ConfigSchemaError,
    ConfigValidationError,
    ConfigPermissionDenied,
    ConfigPathForbidden,
    ConfigSecretRedacted,
    ConfigRevisionConflict,
    ConfigExternalModification,
    ConfigConcurrentModification,
    ConfigWriteFailed,
    ConfigBackupFailed,
    ConfigRollbackFailed,
    ConfigReloadUnsupported,
    ConfigRestartRequired,
    ConfigProviderError,
    ConfigTimeout,
    ConfigCancelled,
    ConfigInternalError,
    // Phase 0 方案明确新增的扩展码
    ConfigInvalidArgument,
    ConfigValueTooLarge,
    ConfigUnsupportedEdit,
    ConfigFieldReadOnly,
    ConfigIdConflict,
    ConfigIdempotencyConflict,
    ConfigTargetMismatch,
    ConfigUnverifiedWrite,
    ConfigRateLimited,
}

impl ConfigErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigErrorCode::ConfigNotFound => "CONFIG_NOT_FOUND",
            ConfigErrorCode::ConfigNotRegistered => "CONFIG_NOT_REGISTERED",
            ConfigErrorCode::ConfigFormatUnsupported => "CONFIG_FORMAT_UNSUPPORTED",
            ConfigErrorCode::ConfigParseError => "CONFIG_PARSE_ERROR",
            ConfigErrorCode::ConfigSchemaError => "CONFIG_SCHEMA_ERROR",
            ConfigErrorCode::ConfigValidationError => "CONFIG_VALIDATION_ERROR",
            ConfigErrorCode::ConfigPermissionDenied => "CONFIG_PERMISSION_DENIED",
            ConfigErrorCode::ConfigPathForbidden => "CONFIG_PATH_FORBIDDEN",
            ConfigErrorCode::ConfigSecretRedacted => "CONFIG_SECRET_REDACTED",
            ConfigErrorCode::ConfigRevisionConflict => "CONFIG_REVISION_CONFLICT",
            ConfigErrorCode::ConfigExternalModification => "CONFIG_EXTERNAL_MODIFICATION",
            ConfigErrorCode::ConfigConcurrentModification => "CONFIG_CONCURRENT_MODIFICATION",
            ConfigErrorCode::ConfigWriteFailed => "CONFIG_WRITE_FAILED",
            ConfigErrorCode::ConfigBackupFailed => "CONFIG_BACKUP_FAILED",
            ConfigErrorCode::ConfigRollbackFailed => "CONFIG_ROLLBACK_FAILED",
            ConfigErrorCode::ConfigReloadUnsupported => "CONFIG_RELOAD_UNSUPPORTED",
            ConfigErrorCode::ConfigRestartRequired => "CONFIG_RESTART_REQUIRED",
            ConfigErrorCode::ConfigProviderError => "CONFIG_PROVIDER_ERROR",
            ConfigErrorCode::ConfigTimeout => "CONFIG_TIMEOUT",
            ConfigErrorCode::ConfigCancelled => "CONFIG_CANCELLED",
            ConfigErrorCode::ConfigInternalError => "CONFIG_INTERNAL_ERROR",
            ConfigErrorCode::ConfigInvalidArgument => "CONFIG_INVALID_ARGUMENT",
            ConfigErrorCode::ConfigValueTooLarge => "CONFIG_VALUE_TOO_LARGE",
            ConfigErrorCode::ConfigUnsupportedEdit => "CONFIG_UNSUPPORTED_EDIT",
            ConfigErrorCode::ConfigFieldReadOnly => "CONFIG_FIELD_READ_ONLY",
            ConfigErrorCode::ConfigIdConflict => "CONFIG_ID_CONFLICT",
            ConfigErrorCode::ConfigIdempotencyConflict => "CONFIG_IDEMPOTENCY_CONFLICT",
            ConfigErrorCode::ConfigTargetMismatch => "CONFIG_TARGET_MISMATCH",
            ConfigErrorCode::ConfigUnverifiedWrite => "CONFIG_UNVERIFIED_WRITE",
            ConfigErrorCode::ConfigRateLimited => "CONFIG_RATE_LIMITED",
        }
    }
}

/// 结构化配置错误。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError {
    pub code: ConfigErrorCode,
    pub message: String,
    pub config_id: Option<String>,
    pub path: Option<String>,
    pub revision: Option<u64>,
    pub expected_revision: Option<u64>,
    pub details: Option<ConfigValue>,
    pub retryable: bool,
}

impl ConfigError {
    pub fn new(code: ConfigErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            config_id: None,
            path: None,
            revision: None,
            expected_revision: None,
            details: None,
            retryable: false,
        }
    }

    pub fn with_config_id(mut self, id: impl Into<String>) -> Self {
        self.config_id = Some(id.into());
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_revisions(mut self, revision: Option<u64>, expected_revision: Option<u64>) -> Self {
        self.revision = revision;
        self.expected_revision = expected_revision;
        self
    }

    pub fn with_details(mut self, details: ConfigValue) -> Self {
        self.details = Some(details);
        self
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ConfigErrorCode::ConfigInvalidArgument, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ConfigErrorCode::ConfigInternalError, message)
    }

    /// 转为 JSON 结构（`{code,message,config_id?,path?,revision?,expected_revision?,details?,retryable}`）。
    pub fn to_json(&self) -> ConfigValue {
        let mut fields: Vec<(String, ConfigValue)> = vec![
            (
                "code".to_owned(),
                ConfigValue::Str(self.code.as_str().to_owned()),
            ),
            ("message".to_owned(), ConfigValue::Str(self.message.clone())),
        ];
        if let Some(id) = &self.config_id {
            fields.push(("config_id".to_owned(), ConfigValue::Str(id.clone())));
        }
        if let Some(path) = &self.path {
            fields.push(("path".to_owned(), ConfigValue::Str(path.clone())));
        }
        if let Some(revision) = self.revision {
            fields.push((
                "revision".to_owned(),
                ConfigValue::Int(revision.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(expected) = self.expected_revision {
            fields.push((
                "expected_revision".to_owned(),
                ConfigValue::Int(expected.min(i64::MAX as u64) as i64),
            ));
        }
        if let Some(details) = &self.details {
            fields.push(("details".to_owned(), details.clone()));
        }
        fields.push(("retryable".to_owned(), ConfigValue::Bool(self.retryable)));
        ConfigValue::Map(fields)
    }

    pub fn to_json_string(&self) -> String {
        json::to_json(&self.to_json())
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)?;
        if let Some(id) = &self.config_id {
            write!(f, " [config_id={id}]")?;
        }
        if let Some(path) = &self.path {
            write!(f, " [path={path}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

pub type ConfigResult<T> = Result<T, ConfigError>;
