//! 配置文档/格式/来源/编辑指令等共享模型。

use std::fmt;

use atlas_core::config::ConfigValue;

use crate::value::ConfigPath;

/// 配置格式。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConfigFormat {
    Yaml,
    Json,
    Toml,
    Properties,
    Runtime,
    Custom(String),
}

impl ConfigFormat {
    pub fn as_str(&self) -> &str {
        match self {
            ConfigFormat::Yaml => "yaml",
            ConfigFormat::Json => "json",
            ConfigFormat::Toml => "toml",
            ConfigFormat::Properties => "properties",
            ConfigFormat::Runtime => "runtime",
            ConfigFormat::Custom(name) => name.as_str(),
        }
    }

    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "yml" | "yaml" => Some(ConfigFormat::Yaml),
            "json" => Some(ConfigFormat::Json),
            "toml" => Some(ConfigFormat::Toml),
            "properties" => Some(ConfigFormat::Properties),
            _ => None,
        }
    }
}

impl fmt::Display for ConfigFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 文本编码（当前文件 Provider 以 UTF-8 为主；Properties 可检测 Latin-1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Latin1,
}

impl TextEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            TextEncoding::Utf8 => "utf-8",
            TextEncoding::Utf8Bom => "utf-8-bom",
            TextEncoding::Latin1 => "iso-8859-1",
        }
    }
}

/// 配置类别（决定默认权限类别）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConfigCategory {
    Minecraft,
    Mod,
    Plugin,
    Atlas,
    Discovered,
    Custom(String),
}

impl ConfigCategory {
    pub fn as_str(&self) -> &str {
        match self {
            ConfigCategory::Minecraft => "minecraft",
            ConfigCategory::Mod => "mod",
            ConfigCategory::Plugin => "plugin",
            ConfigCategory::Atlas => "atlas",
            ConfigCategory::Discovered => "discovered",
            ConfigCategory::Custom(name) => name.as_str(),
        }
    }

    pub fn from_str(text: &str) -> Self {
        match text {
            "minecraft" => ConfigCategory::Minecraft,
            "mod" => ConfigCategory::Mod,
            "plugin" => ConfigCategory::Plugin,
            "atlas" => ConfigCategory::Atlas,
            "discovered" => ConfigCategory::Discovered,
            other => ConfigCategory::Custom(other.to_owned()),
        }
    }
}

impl fmt::Display for ConfigCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 重载策略（不把“写文件”当“运行时生效”）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadStrategy {
    /// 仅文件写入；组件按需读取；Hub 不声称运行时已生效。
    None,
    /// 组件支持热重载（需要配置命令/适配器）。
    HotReload,
    /// 需要重载插件（复用插件重载流程）。
    PluginReload,
    /// 需要重启服务端。
    ServerRestart,
    /// 组件自定义策略（适配器实现）。
    Custom(String),
}

impl ReloadStrategy {
    pub fn as_str(&self) -> &str {
        match self {
            ReloadStrategy::None => "none",
            ReloadStrategy::HotReload => "hot_reload",
            ReloadStrategy::PluginReload => "plugin_reload",
            ReloadStrategy::ServerRestart => "server_restart",
            ReloadStrategy::Custom(name) => name.as_str(),
        }
    }

    pub fn from_str(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "none" | "file_only" | "manual" => ReloadStrategy::None,
            "hot_reload" | "hot" | "reload" => ReloadStrategy::HotReload,
            "plugin_reload" | "plugin" => ReloadStrategy::PluginReload,
            "server_restart" | "restart" | "restart_required" => ReloadStrategy::ServerRestart,
            other => ReloadStrategy::Custom(other.to_owned()),
        }
    }
}

/// 配置条目状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigStatus {
    Ready,
    Unvalidated,
    ParseError,
    Unsupported,
    Disabled,
    NotFound,
}

impl ConfigStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigStatus::Ready => "ready",
            ConfigStatus::Unvalidated => "unvalidated",
            ConfigStatus::ParseError => "parse_error",
            ConfigStatus::Unsupported => "unsupported",
            ConfigStatus::Disabled => "disabled",
            ConfigStatus::NotFound => "not_found",
        }
    }
}

/// 配置来源根（序列化时不暴露绝对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRoot {
    Workdir,
    Server,
    Extra(String),
}

impl SourceRoot {
    pub fn as_str(&self) -> &str {
        match self {
            SourceRoot::Workdir => "workdir",
            SourceRoot::Server => "server",
            SourceRoot::Extra(name) => name.as_str(),
        }
    }
}

/// 配置来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    File {
        root: SourceRoot,
        relative_path: String,
        format: ConfigFormat,
    },
    Runtime {
        provider: String,
        key: String,
    },
    Virtual {
        provider: String,
    },
}

impl ConfigSource {
    pub fn format(&self) -> ConfigFormat {
        match self {
            ConfigSource::File { format, .. } => format.clone(),
            ConfigSource::Runtime { .. } | ConfigSource::Virtual { .. } => ConfigFormat::Runtime,
        }
    }

    pub fn is_file(&self) -> bool {
        matches!(self, ConfigSource::File { .. })
    }
}

/// Provider 能力声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderCapabilities {
    /// 能否在保留原文/注释/顺序的前提下做最小编辑。
    pub preserve_comments: bool,
    pub preserve_formatting: bool,
    pub preserve_order: bool,
    /// 是否支持添加新键/数组元素。
    pub structural_edits: bool,
    /// 是否支持整文档重写。
    pub canonical_rewrite: bool,
}

/// 校验/解析警告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    pub code: String,
    pub message: String,
    pub path: Option<String>,
}

impl ConfigWarning {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            path: None,
        }
    }

    pub fn at(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
}

/// 编辑级别策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewritePolicy {
    /// 默认：只做保留原文的最小编辑；无法保留时报错。
    PreserveOnly,
    /// 显式允许整文档规范化重写（可能丢失注释/格式，返回警告）。
    Canonical,
}

/// 最小编辑指令。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigEdit {
    Set {
        path: ConfigPath,
        value: ConfigValue,
    },
    Delete {
        path: ConfigPath,
    },
    /// 整文档替换（apply_document / canonical rewrite）。
    SetDocument {
        value: ConfigValue,
    },
}

/// Provider 编辑结果（新文本 + 警告）。
#[derive(Debug, Clone, PartialEq)]
pub struct EditOutcome {
    pub text: String,
    pub canonical: bool,
    pub warnings: Vec<ConfigWarning>,
}

/// 字节区间（半开 `[start, end)`，按 UTF-8 字节偏移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 文本行的缩进/换行风格（供最小编辑使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextStyle {
    pub indent: String,
    pub newline: String,
    pub pretty: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            indent: "  ".to_owned(),
            newline: "\n".to_owned(),
            pretty: true,
        }
    }
}

/// Provider 解析后的语法树（含 span）。
#[derive(Debug, Clone)]
pub enum SyntaxTree {
    Yaml(crate::providers::yaml::YamlDoc),
    Json(crate::providers::json::JsonDoc),
    Toml(crate::providers::toml::TomlDoc),
    Properties(crate::providers::properties::PropertiesDoc),
    Runtime,
    Custom,
    None,
}

/// 配置文档：解析后的值 + 原文 + 语法树。
#[derive(Debug, Clone)]
pub struct ConfigDocument {
    pub format: ConfigFormat,
    pub root: ConfigValue,
    pub original: String,
    pub encoding: TextEncoding,
    pub style: TextStyle,
    pub syntax: SyntaxTree,
    pub warnings: Vec<ConfigWarning>,
}

impl ConfigDocument {
    pub fn new(
        format: ConfigFormat,
        root: ConfigValue,
        original: String,
        encoding: TextEncoding,
        style: TextStyle,
        syntax: SyntaxTree,
    ) -> Self {
        Self {
            format,
            root,
            original,
            encoding,
            style,
            syntax,
            warnings: Vec::new(),
        }
    }
}

/// 校验问题级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueSeverity {
    Error,
    Warning,
}

impl IssueSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueSeverity::Error => "error",
            IssueSeverity::Warning => "warning",
        }
    }
}

/// 单条校验问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub severity: IssueSeverity,
    pub code: String,
    pub path: String,
    pub message: String,
}

/// 校验结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ValidationResult {
    pub ok: bool,
    pub issues: Vec<ValidationIssue>,
    /// 经 Schema 校验的字段路径（全部/已检查）。
    pub checked_paths: usize,
    /// 是否有 Schema（false 表示未做语义校验，不能声称完整安全）。
    pub schema_validated: bool,
}

impl ValidationResult {
    pub fn valid(schema_validated: bool) -> Self {
        Self {
            ok: true,
            issues: Vec::new(),
            checked_paths: 0,
            schema_validated,
        }
    }

    pub fn errors(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == IssueSeverity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == IssueSeverity::Warning)
    }
}
