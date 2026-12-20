//! 原生插件 manifest、版本与依赖约束（FR-PLG-02、FR-PLG-11、FR-PLG-13/14 的校验基础）。
//!
//! manifest 文本为 YAML（`manifest.yml`，开发形态与 `.atlas` 包内共用同一份内容）：
//!
//! ```yaml
//! id: demo_plugin
//! version: 1.2.3
//! entry: plugin.wasm
//! permissions:
//!   - event.listen
//!   - command.register
//! dependencies:
//!   - "base@^1.0.0"
//! ```
//!
//! - `id`：小写字母开头，`[a-z0-9_]`，最长 64；
//! - `version`：`major.minor.patch`（不支持预发布/构建元数据）；
//! - `entry`：包内单个文件名（不得含路径分隔符，不得是 manifest 自身）；
//! - `permissions`：**可声明权限清单**为 [`KNOWN_PERMISSIONS`]（原型草案：M0 须按 FR-PLG-11 定稿），
//!   未登记权限在加载前被拒绝；
//! - `dependencies`：`"<id>@<约束>"`（省略约束等价 `*`）；约束支持 `*`、`=x.y.z`/`==x.y.z`、
//!   `>=`、`<=`、`>`、`<`、`^x.y.z`（Cargo 风格兼容约束）；也接受 `{id, requirement}` 映射形式；
//! - `limits`：可选，插件声明的沙箱配额（FR-PLG-15；只能低于或等于宿主上限，未声明字段沿用宿主默认）：
//!   `memory_bytes`、`fuel_per_call`、`epoch_deadline_ticks`、`max_wasm_stack_bytes`、`max_handles`、
//!   `max_instances`（宿主当前单实例/插件，上限 1）；
//! - 未知顶层字段被拒绝（避免拼写错误被静默忽略）。

use std::fmt;
use std::str::FromStr;

use atlas_core::config::{Config, ConfigValue};

/// manifest 文件名（开发形态目录内；`.atlas` 包内为内嵌文本）。
pub const MANIFEST_FILE_NAME: &str = "manifest.yml";
/// 插件 ID 最大长度。
pub const MAX_PLUGIN_ID_LEN: usize = 64;

/// 原生插件 API 版本（FR-EVO-05）：宿主的当前主/次版本。
/// 兼容承诺：同主版本内，次版本 ≤ 宿主次版本的插件可加载；次版本更高或主版本不同则拒绝。
pub const PLUGIN_API_MAJOR: u16 = 1;
pub const PLUGIN_API_MINOR: u16 = 0;
pub const PLUGIN_API_VERSION: &str = "1.0";

/// 已弃用的宿主导入 `(名称, 弃用起始 API 版本, 计划移除主版本)`。
/// 仍可加载但宿主会记录弃用告警；计划在下一个主版本移除。
pub const DEPRECATED_HOST_IMPORTS: [(&str, &str, &str); 2] = [
    ("register_command", "1.0", "2.0"),
    ("set_command_args", "1.0", "2.0"),
];
/// 可声明权限清单（原型草案，待 M0 按 FR-PLG-11 定稿）。
pub const KNOWN_PERMISSIONS: [&str; 18] = [
    "event.listen",
    "command.register",
    "config.read",
    "config.write",
    "storage.read",
    "storage.write",
    "files.read",
    "files.write",
    "files.external",
    "http.request",
    "rpc.call",
    "rpc.export",
    "system.read",
    "permission.read",
    "permission.write",
    "server.write",
    "task.spawn",
    "gate.decide",
];

/// 插件域错误（manifest 校验、包读取、依赖求解共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginError {
    Manifest(String),
    Package(String),
    Dependency(String),
    Io(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PluginError::Manifest(what) => write!(f, "invalid plugin manifest: {what}"),
            PluginError::Package(what) => write!(f, "invalid .atlas package: {what}"),
            PluginError::Dependency(what) => write!(f, "plugin dependency error: {what}"),
            PluginError::Io(what) => write!(f, "plugin io error: {what}"),
        }
    }
}

impl std::error::Error for PluginError {}

impl From<atlas_core::config::ConfigError> for PluginError {
    fn from(value: atlas_core::config::ConfigError) -> Self {
        PluginError::Manifest(format!("manifest YAML 解析失败：{value}"))
    }
}

impl From<std::io::Error> for PluginError {
    fn from(value: std::io::Error) -> Self {
        PluginError::Io(value.to_string())
    }
}

/// 插件版本：`major.minor.patch`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(text: &str) -> Result<Self, PluginError> {
        let raw = text.trim();
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() != 3 {
            return Err(PluginError::Manifest(format!(
                "版本号必须为 `major.minor.patch`，得到 `{raw}`"
            )));
        }
        let mut numbers = [0u64; 3];
        for (index, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PluginError::Manifest(format!(
                    "版本号 `{raw}` 含非数字段 `{part}`"
                )));
            }
            if part.len() > 1 && part.starts_with('0') {
                return Err(PluginError::Manifest(format!(
                    "版本号 `{raw}` 不允许前导零（`{part}`）"
                )));
            }
            numbers[index] = part.parse::<u64>().map_err(|_| {
                PluginError::Manifest(format!("版本号 `{raw}` 的数值段溢出 `{part}`"))
            })?;
        }
        Ok(Self::new(numbers[0], numbers[1], numbers[2]))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for Version {
    type Err = PluginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 版本约束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionRequirement {
    Any,
    Exact(Version),
    AtLeast(Version),
    AtMost(Version),
    Greater(Version),
    Less(Version),
    /// Cargo 风格兼容约束：`^1.2.3` = `>=1.2.3, <2.0.0`；`^0.2.3` = `>=0.2.3, <0.3.0`；
    /// `^0.0.3` = `>=0.0.3, <0.0.4`。
    Compatible(Version),
}

impl VersionRequirement {
    pub fn parse(text: &str) -> Result<Self, PluginError> {
        let spec = text.trim();
        if spec.is_empty() || spec == "*" {
            return Ok(Self::Any);
        }
        let table: [(&str, fn(Version) -> Self); 7] = [
            ("==", Self::Exact),
            (">=", Self::AtLeast),
            ("<=", Self::AtMost),
            ("^", Self::Compatible),
            (">", Self::Greater),
            ("<", Self::Less),
            ("=", Self::Exact),
        ];
        for (prefix, ctor) in table {
            if let Some(rest) = spec.strip_prefix(prefix) {
                let version = Version::parse(rest.trim()).map_err(|error| {
                    PluginError::Dependency(format!("无效的版本约束 `{spec}`：{error}"))
                })?;
                return Ok(ctor(version));
            }
        }
        let version = Version::parse(spec).map_err(|error| {
            PluginError::Dependency(format!("无效的版本约束 `{spec}`：{error}"))
        })?;
        Ok(Self::Exact(version))
    }

    pub fn matches(&self, version: Version) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(required) => version == *required,
            Self::AtLeast(min) => version >= *min,
            Self::AtMost(max) => version <= *max,
            Self::Greater(min) => version > *min,
            Self::Less(max) => version < *max,
            Self::Compatible(min) => {
                if version < *min {
                    return false;
                }
                if min.major > 0 {
                    version.major == min.major
                } else if min.minor > 0 {
                    version.major == 0 && version.minor == min.minor
                } else {
                    version == *min
                }
            }
        }
    }
}

impl fmt::Display for VersionRequirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Exact(v) => write!(f, "={v}"),
            Self::AtLeast(v) => write!(f, ">={v}"),
            Self::AtMost(v) => write!(f, "<={v}"),
            Self::Greater(v) => write!(f, ">{v}"),
            Self::Less(v) => write!(f, "<{v}"),
            Self::Compatible(v) => write!(f, "^{v}"),
        }
    }
}

impl FromStr for VersionRequirement {
    type Err = PluginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 校验插件 ID：小写字母开头，仅 `[a-z0-9_]`，非空且不超过 64 字符。
pub fn validate_plugin_id(id: &str) -> Result<(), PluginError> {
    let id = id.trim();
    if id.is_empty() {
        return Err(PluginError::Manifest("插件 ID 不能为空".to_owned()));
    }
    if id.len() > MAX_PLUGIN_ID_LEN {
        return Err(PluginError::Manifest(format!(
            "插件 ID 过长（{} 字符，上限 {MAX_PLUGIN_ID_LEN}）",
            id.len()
        )));
    }
    let mut bytes = id.bytes();
    let first = bytes.next().expect("non-empty checked");
    if !first.is_ascii_lowercase() {
        return Err(PluginError::Manifest(format!(
            "插件 ID `{id}` 必须以小写字母开头"
        )));
    }
    if let Some(bad) = bytes.find(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_'))
    {
        return Err(PluginError::Manifest(format!(
            "插件 ID `{id}` 含非法字符 `{}`（仅允许小写字母、数字与下划线）",
            bad as char
        )));
    }
    Ok(())
}

/// 校验入口文件名：包内单文件，不得含路径分隔符、不得以 `.` 开头、不得是 manifest。
pub fn validate_entry(entry: &str) -> Result<(), PluginError> {
    let entry = entry.trim();
    if entry.is_empty() {
        return Err(PluginError::Manifest("entry 不能为空".to_owned()));
    }
    if entry.starts_with('.') {
        return Err(PluginError::Manifest(format!(
            "entry `{entry}` 不得以 `.` 开头"
        )));
    }
    if entry.contains('/') || entry.contains('\\') {
        return Err(PluginError::Manifest(format!(
            "entry `{entry}` 必须是包内单个文件名（不得含路径分隔符）"
        )));
    }
    if entry == MANIFEST_FILE_NAME {
        return Err(PluginError::Manifest(
            "entry 不能指向 manifest 文件本身".to_owned(),
        ));
    }
    if !entry
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return Err(PluginError::Manifest(format!(
            "entry `{entry}` 含非法字符（仅允许字母、数字、`_`、`-`、`.`）"
        )));
    }
    Ok(())
}

/// 插件依赖声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDependency {
    pub id: String,
    pub requirement: VersionRequirement,
}

impl PluginDependency {
    /// 解析 `"<id>@<约束>"` 或 `"<id>"`（等价 `*`）。
    pub fn parse(spec: &str) -> Result<Self, PluginError> {
        let spec = spec.trim();
        let (id, requirement) = match spec.split_once('@') {
            Some((id, requirement)) => (id.trim(), requirement.trim()),
            None => (spec, "*"),
        };
        validate_plugin_id(id)?;
        let requirement = VersionRequirement::parse(requirement)?;
        Ok(Self {
            id: id.to_owned(),
            requirement,
        })
    }

    pub fn describe(&self) -> String {
        format!("{}@{}", self.id, self.requirement)
    }
}

/// 插件声明的沙箱配额（FR-PLG-15；只能收紧，不得超过宿主上限）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginLimits {
    pub memory_bytes: Option<u64>,
    pub fuel_per_call: Option<u64>,
    pub epoch_deadline_ticks: Option<u64>,
    pub max_wasm_stack_bytes: Option<u64>,
    pub max_handles: Option<u64>,
    pub max_instances: Option<u64>,
}

impl PluginLimits {
    /// 是否声明了任何配额。
    pub fn is_empty(&self) -> bool {
        self.memory_bytes.is_none()
            && self.fuel_per_call.is_none()
            && self.epoch_deadline_ticks.is_none()
            && self.max_wasm_stack_bytes.is_none()
            && self.max_handles.is_none()
            && self.max_instances.is_none()
    }
}

const LIMIT_FIELDS: [&str; 6] = [
    "memory_bytes",
    "fuel_per_call",
    "epoch_deadline_ticks",
    "max_wasm_stack_bytes",
    "max_handles",
    "max_instances",
];

/// 原生插件 manifest。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    pub id: String,
    pub version: Version,
    pub entry: String,
    pub permissions: Vec<String>,
    pub dependencies: Vec<PluginDependency>,
    /// `config` 默认值（规范 YAML 映射文本；空 = 未声明默认值）。
    ///
    /// 加载插件时宿主将其合并进 `<config>/<plugin_id>/config.yml`（仅补缺失键，不覆盖已有值）。
    pub config_defaults_yaml: String,
    /// 沙箱配额声明（FR-PLG-15；默认全部沿用宿主上限）。
    pub limits: PluginLimits,
    /// 插件声明的原生插件 API 版本（`"major.minor"`，FR-EVO-05；缺失按宿主当前版本 1.0 处理）。
    pub api_version: Option<String>,
}

const ALLOWED_FIELDS: [&str; 8] = [
    "id",
    "version",
    "entry",
    "permissions",
    "dependencies",
    "config",
    "limits",
    "api_version",
];

impl PluginManifest {
    pub fn new(
        id: impl Into<String>,
        version: Version,
        entry: impl Into<String>,
        permissions: Vec<String>,
        dependencies: Vec<PluginDependency>,
    ) -> Result<Self, PluginError> {
        let manifest = Self {
            id: id.into(),
            version,
            entry: entry.into(),
            permissions,
            dependencies,
            config_defaults_yaml: String::new(),
            limits: PluginLimits::default(),
            api_version: None,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// 设置 `config` 默认值（加载时合并进插件配置；仅补缺失键）。
    pub fn with_config_defaults(mut self, defaults: &Config) -> Self {
        self.config_defaults_yaml = defaults.to_yaml();
        self
    }

    /// 设置沙箱配额声明（FR-PLG-15；加载时由执行器校验不得超过宿主上限）。
    pub fn with_limits(mut self, limits: PluginLimits) -> Self {
        self.limits = limits;
        self
    }

    /// 设置插件声明的原生插件 API 版本（`"major.minor"`，FR-EVO-05）。
    pub fn with_api_version(mut self, version: &str) -> Self {
        self.api_version = Some(version.to_owned());
        self
    }

    /// 解析后的 `config` 默认值；未声明时返回 `None`。
    pub fn config_defaults(&self) -> Option<Config> {
        if self.config_defaults_yaml.trim().is_empty() {
            return None;
        }
        Config::parse(&self.config_defaults_yaml).ok()
    }

    /// 是否声明了 `config` 默认值。
    pub fn has_config_defaults(&self) -> bool {
        !self.config_defaults_yaml.trim().is_empty()
    }

    /// 结构校验（不涉及依赖是否已安装）。
    pub fn validate(&self) -> Result<(), PluginError> {
        validate_plugin_id(&self.id)?;
        validate_entry(&self.entry)?;
        if let Some(api_version) = &self.api_version {
            parse_api_version(api_version).map_err(|error| {
                PluginError::Manifest(format!("字段 `api_version` 无效：{error}"))
            })?;
        }
        let mut seen_permissions: Vec<&str> = Vec::new();
        for permission in &self.permissions {
            if !KNOWN_PERMISSIONS.contains(&permission.as_str()) {
                return Err(PluginError::Manifest(format!(
                    "未知权限 `{permission}`（可声明清单：{}）",
                    KNOWN_PERMISSIONS.join(", ")
                )));
            }
            if seen_permissions.contains(&permission.as_str()) {
                return Err(PluginError::Manifest(format!(
                    "权限 `{permission}` 重复声明"
                )));
            }
            seen_permissions.push(permission.as_str());
        }
        let mut seen_deps: Vec<&str> = Vec::new();
        for dependency in &self.dependencies {
            validate_plugin_id(&dependency.id)?;
            if dependency.id == self.id {
                return Err(PluginError::Manifest(format!(
                    "插件 `{}` 不能依赖自身",
                    self.id
                )));
            }
            if seen_deps.contains(&dependency.id.as_str()) {
                return Err(PluginError::Manifest(format!(
                    "依赖 `{}` 重复声明",
                    dependency.id
                )));
            }
            seen_deps.push(&dependency.id);
        }
        for (name, value) in [
            ("memory_bytes", self.limits.memory_bytes),
            ("fuel_per_call", self.limits.fuel_per_call),
            ("epoch_deadline_ticks", self.limits.epoch_deadline_ticks),
            ("max_wasm_stack_bytes", self.limits.max_wasm_stack_bytes),
            ("max_handles", self.limits.max_handles),
            ("max_instances", self.limits.max_instances),
        ] {
            if value == Some(0) {
                return Err(PluginError::Manifest(format!("limits.{name} 必须为正整数")));
            }
        }
        Ok(())
    }

    /// 从解析后的 YAML 配置构造；拒绝未知顶层字段。
    pub fn from_config(config: &Config) -> Result<Self, PluginError> {
        for key in config.keys() {
            if !ALLOWED_FIELDS.contains(&key) {
                return Err(PluginError::Manifest(format!(
                    "未知的 manifest 字段 `{key}`（允许：{}）",
                    ALLOWED_FIELDS.join(", ")
                )));
            }
        }
        let id = required_str(config, "id")?;
        let version_text = required_str(config, "version")?;
        let version = Version::parse(&version_text)
            .map_err(|error| PluginError::Manifest(format!("字段 `version` 无效：{error}")))?;
        let entry = required_str(config, "entry")?;
        let permissions = parse_permissions(config)?;
        let dependencies = parse_dependencies(config)?;
        let config_defaults_yaml = parse_config_defaults(config)?;
        let limits = parse_limits(config)?;
        let api_version = parse_api_version_field(config)?;
        let manifest = Self {
            id,
            version,
            entry,
            permissions,
            dependencies,
            config_defaults_yaml,
            limits,
            api_version,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn from_yaml(text: &str) -> Result<Self, PluginError> {
        let config = Config::parse(text)?;
        Self::from_config(&config)
    }

    /// 渲染为规范 YAML（可被 [`PluginManifest::from_yaml`] 还原）。
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("id: {}\n", self.id));
        out.push_str(&format!("version: {}\n", self.version));
        out.push_str(&format!("entry: {}\n", self.entry));
        if let Some(api_version) = &self.api_version {
            out.push_str(&format!("api_version: \"{api_version}\"\n"));
        }
        if self.permissions.is_empty() {
            out.push_str("permissions: []\n");
        } else {
            out.push_str("permissions:\n");
            for permission in &self.permissions {
                out.push_str(&format!("  - {permission}\n"));
            }
        }
        if self.dependencies.is_empty() {
            out.push_str("dependencies: []\n");
        } else {
            out.push_str("dependencies:\n");
            for dependency in &self.dependencies {
                out.push_str(&format!("  - \"{}\"\n", dependency.describe()));
            }
        }
        if !self.limits.is_empty() {
            out.push_str("limits:\n");
            for (key, value) in [
                ("memory_bytes", self.limits.memory_bytes),
                ("fuel_per_call", self.limits.fuel_per_call),
                ("epoch_deadline_ticks", self.limits.epoch_deadline_ticks),
                ("max_wasm_stack_bytes", self.limits.max_wasm_stack_bytes),
                ("max_handles", self.limits.max_handles),
                ("max_instances", self.limits.max_instances),
            ] {
                if let Some(value) = value {
                    out.push_str(&format!("  {key}: {value}\n"));
                }
            }
        }
        if !self.config_defaults_yaml.trim().is_empty() {
            out.push_str("config:\n");
            for line in self.config_defaults_yaml.lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
        out
    }

    /// 是否声明了某项权限。
    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }
}

fn required_str(config: &Config, key: &str) -> Result<String, PluginError> {
    match config.get(key) {
        Some(ConfigValue::Str(value)) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        Some(_) => Err(PluginError::Manifest(format!(
            "字段 `{key}` 必须是非空字符串"
        ))),
        None => Err(PluginError::Manifest(format!("缺少字段 `{key}`"))),
    }
}

fn parse_config_defaults(config: &Config) -> Result<String, PluginError> {
    match config.get("config") {
        None => Ok(String::new()),
        Some(ConfigValue::Map(entries)) => {
            for (key, value) in entries {
                if value.as_map().is_none()
                    && value.as_list().is_none()
                    && value.as_str().is_none()
                    && value.as_bool().is_none()
                    && value.as_i64().is_none()
                    && value.as_f64().is_none()
                {
                    return Err(PluginError::Manifest(format!(
                        "字段 `config` 的默认值 `{key}` 不能为 null"
                    )));
                }
            }
            let defaults = Config::from_entries(entries.clone());
            Ok(defaults.to_yaml())
        }
        Some(_) => Err(PluginError::Manifest(
            "字段 `config` 必须是映射（键 → 默认值）".to_owned(),
        )),
    }
}

fn parse_permissions(config: &Config) -> Result<Vec<String>, PluginError> {
    match config.get("permissions") {
        None => Ok(Vec::new()),
        Some(ConfigValue::List(items)) => {
            let mut permissions = Vec::with_capacity(items.len());
            for item in items {
                let Some(permission) = item.as_str() else {
                    return Err(PluginError::Manifest(
                        "字段 `permissions` 的每一项都必须是字符串".to_owned(),
                    ));
                };
                permissions.push(permission.trim().to_owned());
            }
            Ok(permissions)
        }
        Some(_) => Err(PluginError::Manifest(
            "字段 `permissions` 必须是列表".to_owned(),
        )),
    }
}

fn parse_limits(config: &Config) -> Result<PluginLimits, PluginError> {
    let Some(value) = config.get("limits") else {
        return Ok(PluginLimits::default());
    };
    let ConfigValue::Map(entries) = value else {
        return Err(PluginError::Manifest(
            "字段 `limits` 必须是映射（配额名 → 正整数）".to_owned(),
        ));
    };
    let mut limits = PluginLimits::default();
    for (key, value) in entries {
        if !LIMIT_FIELDS.contains(&key.as_str()) {
            return Err(PluginError::Manifest(format!(
                "未知的 limits 字段 `{key}`（允许：{}）",
                LIMIT_FIELDS.join(", ")
            )));
        }
        let Some(number) = value.as_i64() else {
            return Err(PluginError::Manifest(format!("limits.{key} 必须是正整数")));
        };
        if number <= 0 {
            return Err(PluginError::Manifest(format!("limits.{key} 必须为正整数")));
        }
        let number = Some(number as u64);
        match key.as_str() {
            "memory_bytes" => limits.memory_bytes = number,
            "fuel_per_call" => limits.fuel_per_call = number,
            "epoch_deadline_ticks" => limits.epoch_deadline_ticks = number,
            "max_wasm_stack_bytes" => limits.max_wasm_stack_bytes = number,
            "max_handles" => limits.max_handles = number,
            "max_instances" => limits.max_instances = number,
            _ => {}
        }
    }
    Ok(limits)
}

fn parse_dependencies(config: &Config) -> Result<Vec<PluginDependency>, PluginError> {
    match config.get("dependencies") {
        None => Ok(Vec::new()),
        Some(ConfigValue::List(items)) => {
            let mut dependencies = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    ConfigValue::Str(spec) => dependencies.push(PluginDependency::parse(spec)?),
                    ConfigValue::Map(entries) => {
                        let id = entries
                            .iter()
                            .find(|(key, _)| key == "id")
                            .and_then(|(_, value)| value.as_str())
                            .ok_or_else(|| {
                                PluginError::Manifest(
                                    "dependencies 映射项缺少字符串字段 `id`".to_owned(),
                                )
                            })?;
                        let requirement = entries
                            .iter()
                            .find(|(key, _)| key == "requirement")
                            .map(|(_, value)| {
                                value.as_str().ok_or_else(|| {
                                    PluginError::Manifest(
                                        "dependencies 的 `requirement` 必须是字符串".to_owned(),
                                    )
                                })
                            })
                            .transpose()?
                            .unwrap_or("*");
                        dependencies.push(PluginDependency {
                            id: id.trim().to_owned(),
                            requirement: VersionRequirement::parse(requirement)?,
                        });
                    }
                    _ => {
                        return Err(PluginError::Manifest(
                            "字段 `dependencies` 的每一项必须是 `id@约束` 字符串或 `{id, requirement}` 映射"
                                .to_owned(),
                        ));
                    }
                }
            }
            Ok(dependencies)
        }
        Some(_) => Err(PluginError::Manifest(
            "字段 `dependencies` 必须是列表".to_owned(),
        )),
    }
}

/// 解析 `"major.minor"` 形式的插件 API 版本（FR-EVO-05）。
pub fn parse_api_version(text: &str) -> Result<(u16, u16), String> {
    let text = text.trim();
    let Some((major, minor)) = text.split_once('.') else {
        return Err(format!("`{text}` 应为 `major.minor`（如 1.0）"));
    };
    if minor.contains('.') {
        return Err(format!("`{text}` 应为 `major.minor`（如 1.0）"));
    }
    let major = major
        .parse::<u16>()
        .map_err(|_| format!("主版本 `{major}` 不是数字"))?;
    let minor = minor
        .parse::<u16>()
        .map_err(|_| format!("次版本 `{minor}` 不是数字"))?;
    Ok((major, minor))
}

fn parse_api_version_field(config: &Config) -> Result<Option<String>, PluginError> {
    match config.get("api_version") {
        None => Ok(None),
        Some(ConfigValue::Str(text)) if !text.trim().is_empty() => {
            parse_api_version(text).map_err(|error| {
                PluginError::Manifest(format!("字段 `api_version` 无效：{error}"))
            })?;
            Ok(Some(text.trim().to_owned()))
        }
        Some(_) => Err(PluginError::Manifest(
            "字段 `api_version` 必须是非空字符串（`major.minor`，如 \"1.0\"）".to_owned(),
        )),
    }
}

/// 校验插件声明的 API 版本与本宿主的兼容性（FR-EVO-05；缺失按 1.0 兼容处理）。
/// 兼容承诺：同主版本且插件次版本 ≤ 宿主次版本 → 兼容；主版本不同或次版本更高 → 拒绝。
pub fn check_plugin_api_version(manifest: &PluginManifest) -> Result<(), PluginError> {
    let (major, minor) = match &manifest.api_version {
        Some(text) => parse_api_version(text).map_err(|error| {
            PluginError::Manifest(format!(
                "插件 `{}` 的 api_version 无效：{error}",
                manifest.id
            ))
        })?,
        None => (PLUGIN_API_MAJOR, PLUGIN_API_MINOR),
    };
    if major != PLUGIN_API_MAJOR {
        return Err(PluginError::Manifest(format!(
            "插件 `{}` 要求原生插件 API {major}.{minor}，与当前宿主 API {PLUGIN_API_VERSION} 主版本不兼容（仅支持 {PLUGIN_API_MAJOR}.x）",
            manifest.id
        )));
    }
    if minor > PLUGIN_API_MINOR {
        return Err(PluginError::Manifest(format!(
            "插件 `{}` 要求原生插件 API {major}.{minor}，高于当前宿主支持的 {PLUGIN_API_VERSION}（请升级宿主或改用 ≤{PLUGIN_API_VERSION} 的 API）",
            manifest.id
        )));
    }
    Ok(())
}
