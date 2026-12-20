//! Provider Trait 与 Provider 注册表。

use std::collections::HashMap;
use std::sync::Arc;

use atlas_core::config::ConfigValue;

use crate::document::{
    ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, EditOutcome, ProviderCapabilities,
    RewritePolicy, TextEncoding,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};

/// 解析/编辑限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_file_bytes: usize,
    pub max_depth: usize,
    pub max_items: usize,
    pub max_value_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_depth: 32,
            max_items: 100_000,
            max_value_bytes: 256 * 1024,
        }
    }
}

/// 配置提供者统一接口（同步；错误返回结构化 `ConfigError`）。
pub trait ConfigProvider: Send + Sync {
    fn format(&self) -> ConfigFormat;

    fn capabilities(&self) -> ProviderCapabilities;

    /// 解析文本；`source` 用于错误定位（不读取文件）。
    fn load(
        &self,
        source: &ConfigSource,
        text: &str,
        encoding: TextEncoding,
        limits: &Limits,
    ) -> ConfigResult<ConfigDocument>;

    /// 应用最小编辑；`PreserveOnly` 下无法保留结构时返回 `CONFIG_UNSUPPORTED_EDIT`。
    fn apply_edits(
        &self,
        doc: &ConfigDocument,
        edits: &[ConfigEdit],
        policy: RewritePolicy,
        limits: &Limits,
    ) -> ConfigResult<EditOutcome>;

    /// 规范化整文档重写（新文件/`apply_document` 的 Canonical 路径）；不保证注释保留。
    fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String>;
}

/// Provider 注册表：内置 YAML/JSON/TOML/Properties；`Custom(name)` 可由嵌入方注册。
#[derive(Default)]
pub struct ProviderRegistry {
    providers: HashMap<String, Arc<dyn ConfigProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册内置四种文件格式 Provider。
    pub fn builtin() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(crate::providers::properties::PropertiesProvider));
        registry.register(Arc::new(crate::providers::json::JsonProvider));
        registry.register(Arc::new(crate::providers::toml::TomlProvider));
        registry.register(Arc::new(crate::providers::yaml::YamlProvider));
        registry
    }

    pub fn register(&mut self, provider: Arc<dyn ConfigProvider>) {
        self.providers
            .insert(provider.format().as_str().to_owned(), provider);
    }

    pub fn unregister(&mut self, format: &ConfigFormat) -> Option<Arc<dyn ConfigProvider>> {
        self.providers.remove(format.as_str())
    }

    pub fn get(&self, format: &ConfigFormat) -> Option<Arc<dyn ConfigProvider>> {
        self.providers.get(format.as_str()).cloned()
    }

    pub fn require(&self, format: &ConfigFormat) -> ConfigResult<Arc<dyn ConfigProvider>> {
        self.get(format).ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::ConfigFormatUnsupported,
                format!("未注册的配置格式：{format}"),
            )
        })
    }

    pub fn formats(&self) -> Vec<String> {
        let mut formats: Vec<String> = self.providers.keys().cloned().collect();
        formats.sort();
        formats
    }
}

/// 由调用方注册的自定义 Provider（Phase 1 仅接口 + 测试示例；生态适配器在 Phase 5）。
pub struct CustomProvider {
    format: ConfigFormat,
    capabilities: ProviderCapabilities,
}

impl CustomProvider {
    pub fn new(name: impl Into<String>, capabilities: ProviderCapabilities) -> Self {
        Self {
            format: ConfigFormat::Custom(name.into()),
            capabilities,
        }
    }
}

impl ConfigProvider for CustomProvider {
    fn format(&self) -> ConfigFormat {
        self.format.clone()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities
    }

    fn load(
        &self,
        _source: &ConfigSource,
        _text: &str,
        _encoding: TextEncoding,
        _limits: &Limits,
    ) -> ConfigResult<ConfigDocument> {
        Err(ConfigError::new(
            ConfigErrorCode::ConfigProviderError,
            format!(
                "自定义 Provider `{}` 未实现 load（请在嵌入方注册具体实现）",
                self.format.as_str()
            ),
        ))
    }

    fn apply_edits(
        &self,
        _doc: &ConfigDocument,
        _edits: &[ConfigEdit],
        _policy: RewritePolicy,
        _limits: &Limits,
    ) -> ConfigResult<EditOutcome> {
        Err(ConfigError::new(
            ConfigErrorCode::ConfigProviderError,
            format!(
                "自定义 Provider `{}` 未实现 apply_edits",
                self.format.as_str()
            ),
        ))
    }

    fn serialize(&self, _value: &ConfigValue, _limits: &Limits) -> ConfigResult<String> {
        Err(ConfigError::new(
            ConfigErrorCode::ConfigProviderError,
            format!(
                "自定义 Provider `{}` 未实现 serialize",
                self.format.as_str()
            ),
        ))
    }
}
