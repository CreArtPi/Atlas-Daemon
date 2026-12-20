//! 配置 Schema：字段类型/约束/默认值来源/只读/secret/reload 策略，及校验与路径查询。

use atlas_core::config::ConfigValue;

use crate::document::{
    ConfigFormat, ConfigSource, IssueSeverity, ReloadStrategy, TextEncoding, ValidationIssue,
    ValidationResult,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::provider::{ConfigProvider, Limits};
use crate::value::{get_value, ConfigPath, PathSegment};

/// 默认值来源：不把 Schema 示例值当成组件/版本默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSource {
    Schema,
    Component,
    None,
}

impl DefaultSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DefaultSource::Schema => "schema",
            DefaultSource::Component => "component",
            DefaultSource::None => "none",
        }
    }

    pub fn from_str(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "schema" => DefaultSource::Schema,
            "component" => DefaultSource::Component,
            _ => DefaultSource::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SchemaType {
    Any,
    String,
    Boolean,
    Integer,
    Float,
    Number,
    Array,
    Object,
    Enum(Vec<ConfigValue>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchemaConstraints {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub pattern: Option<String>,
    pub enum_values: Option<Vec<ConfigValue>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AdditionalProperties {
    Allow,
    Deny,
    Schema(Box<SchemaNode>),
}

impl Default for AdditionalProperties {
    fn default() -> Self {
        AdditionalProperties::Allow
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SchemaNode {
    pub kind: SchemaType,
    pub nullable: bool,
    pub optional: bool,
    pub default: Option<ConfigValue>,
    pub default_source: DefaultSource,
    pub description: Option<String>,
    pub deprecated: bool,
    pub read_only: bool,
    pub secret: bool,
    pub restart_required: bool,
    pub reload_strategy: Option<ReloadStrategy>,
    pub constraints: SchemaConstraints,
    pub properties: Vec<(String, SchemaNode)>,
    pub additional_properties: AdditionalProperties,
    pub items: Option<Box<SchemaNode>>,
}

impl Default for SchemaNode {
    fn default() -> Self {
        Self {
            kind: SchemaType::Any,
            nullable: false,
            optional: true,
            default: None,
            default_source: DefaultSource::None,
            description: None,
            deprecated: false,
            read_only: false,
            secret: false,
            restart_required: false,
            reload_strategy: None,
            constraints: SchemaConstraints::default(),
            properties: Vec::new(),
            additional_properties: AdditionalProperties::Allow,
            items: None,
        }
    }
}

impl SchemaNode {
    pub fn description_text(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn property(&self, key: &str) -> Option<&SchemaNode> {
        self.properties
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, node)| node)
    }

    /// 收集 secret 字段路径（追加到 `out`）。
    pub fn collect_secret_paths(&self, prefix: &ConfigPath, out: &mut Vec<ConfigPath>) {
        if self.secret {
            out.push(prefix.clone());
        }
        match &self.kind {
            SchemaType::Object => {
                for (name, node) in &self.properties {
                    node.collect_secret_paths(&prefix.with_key(name), out);
                }
            }
            SchemaType::Array => {
                if let Some(items) = &self.items {
                    items.collect_secret_paths(&prefix.with_index(0), out);
                }
            }
            _ => {}
        }
    }

    /// 收集 read_only 字段路径。
    pub fn collect_read_only_paths(&self, prefix: &ConfigPath, out: &mut Vec<ConfigPath>) {
        if self.read_only {
            out.push(prefix.clone());
        }
        if let SchemaType::Object = &self.kind {
            for (name, node) in &self.properties {
                node.collect_read_only_paths(&prefix.with_key(name), out);
            }
        }
        if let SchemaType::Array = &self.kind {
            if let Some(items) = &self.items {
                items.collect_read_only_paths(&prefix.with_index(0), out);
            }
        }
    }

    /// 按路径查找 Schema 节点（数组按任意下标匹配 items；未知字段返回 None）。
    pub fn node_at_path(&self, path: &ConfigPath) -> Option<&SchemaNode> {
        let mut current = self;
        for segment in path.segments() {
            match segment {
                PathSegment::Key(key) => {
                    if !matches!(current.kind, SchemaType::Object) {
                        return None;
                    }
                    current = current.property(key)?;
                }
                PathSegment::Index(_) => {
                    if !matches!(current.kind, SchemaType::Array) {
                        return None;
                    }
                    current = current.items.as_deref()?;
                }
            }
        }
        Some(current)
    }

    /// 路径（含通配数组下标）是否与 secret 路径相关（等于/祖先/后代）。
    fn matches_secret(&self, segments: &[PathSegment], depth: usize, prefix_secret: bool) -> bool {
        let is_secret = prefix_secret || self.secret;
        if segments.is_empty() {
            return is_secret;
        }
        match (&segments[0], &self.kind) {
            (PathSegment::Key(key), SchemaType::Object) => {
                // 若当前对象自身是 secret，写入其任意子路径也需要 secret 权限
                if is_secret {
                    return true;
                }
                match self.property(key) {
                    Some(child) => child.matches_secret(&segments[1..], depth + 1, false),
                    None => false,
                }
            }
            (PathSegment::Index(_), SchemaType::Array) => match &self.items {
                Some(child) => {
                    if is_secret {
                        return true;
                    }
                    child.matches_secret(&segments[1..], depth + 1, false)
                }
                None => is_secret,
            },
            // 未知字段/类型不匹配：不视为 secret（由校验报错）
            _ => false,
        }
    }

    /// 路径是否触及 secret 字段（读/写权限检查用）。
    pub fn path_is_secret(&self, path: &ConfigPath) -> bool {
        self.matches_secret(path.segments(), 0, false)
    }

    /// 路径及其任何后代是否包含 secret 字段（例如写入整个对象时）。
    fn contains_secret(&self) -> bool {
        if self.secret {
            return true;
        }
        match &self.kind {
            SchemaType::Object => self
                .properties
                .iter()
                .any(|(_, node)| node.contains_secret()),
            SchemaType::Array => self
                .items
                .as_deref()
                .map(|node| node.contains_secret())
                .unwrap_or(false),
            _ => false,
        }
    }

    /// 读路径是否必须 `config.secret.read`：目标本身或任一路径祖先为 secret 字段。
    pub fn read_requires_secret(&self, path: &ConfigPath) -> bool {
        let mut current = self;
        if current.secret {
            return true;
        }
        for segment in path.segments() {
            let child = match segment {
                PathSegment::Key(key) if matches!(current.kind, SchemaType::Object) => {
                    current.property(key)
                }
                PathSegment::Index(_) if matches!(current.kind, SchemaType::Array) => {
                    current.items.as_deref()
                }
                _ => None,
            };
            match child {
                Some(node) => {
                    if node.secret {
                        return true;
                    }
                    current = node;
                }
                None => return false,
            }
        }
        false
    }

    /// 写路径是否必须 `config.secret.write`：
    /// 写 secret 字段/其子路径，或写一个包含 secret 子字段的祖先对象/数组。
    pub fn write_requires_secret(&self, path: &ConfigPath) -> bool {
        let mut current = self;
        if path.is_root() {
            return current.contains_secret();
        }
        for (index, segment) in path.segments().iter().enumerate() {
            if current.secret {
                return true;
            }
            let child = match segment {
                PathSegment::Key(key) if matches!(current.kind, SchemaType::Object) => {
                    current.property(key)
                }
                PathSegment::Index(_) if matches!(current.kind, SchemaType::Array) => {
                    current.items.as_deref()
                }
                _ => None,
            };
            match child {
                Some(node) => {
                    if node.secret {
                        return true;
                    }
                    if index + 1 == path.segments().len() {
                        return node.contains_secret();
                    }
                    current = node;
                }
                None => return false,
            }
        }
        false
    }

    /// 该路径字段的 reload 策略（含祖先对象，取最严格）。
    pub fn reload_strategy_for(&self, path: &ConfigPath) -> Option<ReloadStrategy> {
        fn rank(strategy: &ReloadStrategy) -> u8 {
            match strategy {
                ReloadStrategy::None => 0,
                ReloadStrategy::HotReload => 1,
                ReloadStrategy::PluginReload => 2,
                ReloadStrategy::ServerRestart => 3,
                ReloadStrategy::Custom(_) => 4,
            }
        }
        let mut best: Option<ReloadStrategy> = None;
        let mut current = self;
        let mut consider = |node: &SchemaNode, best: &mut Option<ReloadStrategy>| {
            if let Some(strategy) = &node.reload_strategy {
                let replace = match best {
                    Some(existing) => rank(strategy) >= rank(existing),
                    None => true,
                };
                if replace {
                    *best = Some(strategy.clone());
                }
            }
            if node.restart_required && best.as_ref().map(rank).unwrap_or(0) < 3 {
                *best = Some(ReloadStrategy::ServerRestart);
            }
        };
        consider(current, &mut best);
        for segment in path.segments() {
            let child = match segment {
                PathSegment::Key(key) if matches!(current.kind, SchemaType::Object) => {
                    current.property(key)
                }
                PathSegment::Index(_) if matches!(current.kind, SchemaType::Array) => {
                    current.items.as_deref()
                }
                _ => None,
            };
            match child {
                Some(node) => {
                    current = node;
                    consider(current, &mut best);
                }
                None => break,
            }
        }
        best
    }

    pub fn read_only_for(&self, path: &ConfigPath) -> bool {
        let mut current = self;
        if current.read_only {
            return true;
        }
        for segment in path.segments() {
            let child = match segment {
                PathSegment::Key(key) if matches!(current.kind, SchemaType::Object) => {
                    current.property(key)
                }
                PathSegment::Index(_) if matches!(current.kind, SchemaType::Array) => {
                    current.items.as_deref()
                }
                _ => None,
            };
            match child {
                Some(node) => {
                    current = node;
                    if current.read_only {
                        return true;
                    }
                }
                None => break,
            }
        }
        false
    }

    /// 校验一个值；`path` 为当前路径（用于错误定位）。
    pub fn validate(&self, value: &ConfigValue, path: &ConfigPath, out: &mut ValidationResult) {
        out.checked_paths += 1;
        if value == &ConfigValue::Null {
            if self.nullable || self.optional {
                return;
            }
            out.issues.push(ValidationIssue {
                severity: IssueSeverity::Error,
                code: "type_null".to_owned(),
                path: path.display(),
                message: "字段不可为 null".to_owned(),
            });
            return;
        }
        if self.deprecated {
            out.issues.push(ValidationIssue {
                severity: IssueSeverity::Warning,
                code: "deprecated".to_owned(),
                path: path.display(),
                message: "字段已弃用".to_owned(),
            });
        }
        match &self.kind {
            SchemaType::Any => {}
            SchemaType::String => match value {
                ConfigValue::Str(text) => {
                    self.check_string_constraints(text, path, out);
                }
                other => out.issues.push(type_error(path, "string", other)),
            },
            SchemaType::Boolean => {
                if !matches!(value, ConfigValue::Bool(_)) {
                    out.issues.push(type_error(path, "boolean", value));
                }
            }
            SchemaType::Integer => match value {
                ConfigValue::Int(number) => {
                    self.check_number_constraints(*number as f64, path, out)
                }
                _ => out.issues.push(type_error(path, "integer", value)),
            },
            SchemaType::Float | SchemaType::Number => match value {
                ConfigValue::Int(number) => {
                    self.check_number_constraints(*number as f64, path, out)
                }
                ConfigValue::Float(number) => self.check_number_constraints(*number, path, out),
                _ => out.issues.push(type_error(path, "number", value)),
            },
            SchemaType::Array => match value {
                ConfigValue::List(items) => {
                    self.check_length_constraints(items.len(), path, out);
                    if let Some(item_schema) = &self.items {
                        for (index, item) in items.iter().enumerate() {
                            item_schema.validate(item, &path.with_index(index), out);
                        }
                    }
                }
                _ => out.issues.push(type_error(path, "array", value)),
            },
            SchemaType::Object => match value {
                ConfigValue::Map(entries) => {
                    for (key, item_value) in entries {
                        let child_path = path.with_key(key);
                        match self.property(key) {
                            Some(child_schema) => {
                                child_schema.validate(item_value, &child_path, out)
                            }
                            None => match &self.additional_properties {
                                AdditionalProperties::Allow => out.issues.push(ValidationIssue {
                                    severity: IssueSeverity::Warning,
                                    code: "unknown_field".to_owned(),
                                    path: child_path.display(),
                                    message: "字段未在 Schema 中描述（保留原值，不做语义校验）"
                                        .to_owned(),
                                }),
                                AdditionalProperties::Deny => out.issues.push(ValidationIssue {
                                    severity: IssueSeverity::Error,
                                    code: "unknown_field".to_owned(),
                                    path: child_path.display(),
                                    message: "Schema 不允许未声明字段".to_owned(),
                                }),
                                AdditionalProperties::Schema(extra_schema) => {
                                    extra_schema.validate(item_value, &child_path, out)
                                }
                            },
                        }
                    }
                    // 必填字段
                    for (key, child_schema) in &self.properties {
                        let present = entries.iter().any(|(k, _)| k == key);
                        if !present && !child_schema.optional && child_schema.default.is_none() {
                            out.issues.push(ValidationIssue {
                                severity: IssueSeverity::Error,
                                code: "missing_required".to_owned(),
                                path: path.with_key(key).display(),
                                message: "缺少必填字段".to_owned(),
                            });
                        }
                    }
                }
                _ => out.issues.push(type_error(path, "object", value)),
            },
            SchemaType::Enum(options) => {
                if !options.iter().any(|option| option == value) {
                    out.issues.push(ValidationIssue {
                        severity: IssueSeverity::Error,
                        code: "enum".to_owned(),
                        path: path.display(),
                        message: "值不在枚举允许范围内".to_owned(),
                    });
                }
            }
        }
        if self.secret && !path.is_root() {
            // secret 字段本身不做值回显；错误信息不包含值
        }
    }

    fn check_string_constraints(&self, text: &str, path: &ConfigPath, out: &mut ValidationResult) {
        let length = text.chars().count();
        if let Some(min_length) = self.constraints.min_length {
            if length < min_length {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "min_length".to_owned(),
                    path: path.display(),
                    message: format!("字符串长度 {length} 小于最小长度 {min_length}"),
                });
            }
        }
        if let Some(max_length) = self.constraints.max_length {
            if length > max_length {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "max_length".to_owned(),
                    path: path.display(),
                    message: format!("字符串长度 {length} 超过最大长度 {max_length}"),
                });
            }
        }
        if let Some(pattern) = &self.constraints.pattern {
            if !pattern_match(pattern, text) {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "pattern".to_owned(),
                    path: path.display(),
                    message: format!("字符串不匹配模式 `{pattern}`"),
                });
            }
        }
        if let Some(options) = &self.constraints.enum_values {
            if !options
                .iter()
                .any(|option| option == &ConfigValue::Str(text.to_owned()))
            {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "enum".to_owned(),
                    path: path.display(),
                    message: "值不在枚举允许范围内".to_owned(),
                });
            }
        }
    }

    fn check_length_constraints(
        &self,
        length: usize,
        path: &ConfigPath,
        out: &mut ValidationResult,
    ) {
        if let Some(min_length) = self.constraints.min_length {
            if length < min_length {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "min_length".to_owned(),
                    path: path.display(),
                    message: format!("数组长度 {length} 小于最小长度 {min_length}"),
                });
            }
        }
        if let Some(max_length) = self.constraints.max_length {
            if length > max_length {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "max_length".to_owned(),
                    path: path.display(),
                    message: format!("数组长度 {length} 超过最大长度 {max_length}"),
                });
            }
        }
    }

    fn check_number_constraints(&self, number: f64, path: &ConfigPath, out: &mut ValidationResult) {
        if let Some(min) = self.constraints.min {
            if number < min {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "minimum".to_owned(),
                    path: path.display(),
                    message: format!("值 {number} 小于最小值 {min}"),
                });
            }
        }
        if let Some(max) = self.constraints.max {
            if number > max {
                out.issues.push(ValidationIssue {
                    severity: IssueSeverity::Error,
                    code: "maximum".to_owned(),
                    path: path.display(),
                    message: format!("值 {number} 大于最大值 {max}"),
                });
            }
        }
    }
}

fn type_error(path: &ConfigPath, expected: &str, value: &ConfigValue) -> ValidationIssue {
    let actual = match value {
        ConfigValue::Null => "null",
        ConfigValue::Bool(_) => "boolean",
        ConfigValue::Int(_) => "integer",
        ConfigValue::Float(_) => "number",
        ConfigValue::Str(_) => "string",
        ConfigValue::List(_) => "array",
        ConfigValue::Map(_) => "object",
    };
    ValidationIssue {
        severity: IssueSeverity::Error,
        code: "type_mismatch".to_owned(),
        path: path.display(),
        message: format!("期望 {expected}，实际 {actual}"),
    }
}

/// 受限正则子集：字面量、`.`、`*`、`+`、`?`、`[abc]`/`[a-z]`/`[^...]`、`\d`/`\w`/`\s`、转义、`^`/`$`。
/// 不支持分组/反向引用/环视（文档明确）；其它字符按字面量处理。
pub fn pattern_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let anchored_start = p.first() == Some(&'^');
    let anchored_end = p.last() == Some(&'$') && p.len() > 1;
    let start = if anchored_start { 1 } else { 0 };
    let end = if anchored_end { p.len() - 1 } else { p.len() };
    let tokens = &p[start..end];
    if anchored_start && anchored_end {
        return match_here(tokens, 0, &t, 0, &mut |pi, ti| {
            pi == tokens.len() && ti == t.len()
        });
    }
    if anchored_start {
        return match_here(tokens, 0, &t, 0, &mut |pi, _| pi == tokens.len());
    }
    if anchored_end {
        return (0..=t.len()).any(|start_ti| {
            match_here(tokens, 0, &t, start_ti, &mut |pi, ti| {
                pi == tokens.len() && ti == t.len()
            })
        });
    }
    (0..=t.len())
        .any(|start_ti| match_here(tokens, 0, &t, start_ti, &mut |pi, _| pi == tokens.len()))
}

fn match_here(
    pattern: &[char],
    mut pi: usize,
    text: &[char],
    mut ti: usize,
    accept: &mut dyn FnMut(usize, usize) -> bool,
) -> bool {
    loop {
        if pi >= pattern.len() {
            return accept(pi, ti);
        }
        // 解析一个原子（字符/类/转义）与量词
        let (atom_end, next_pi, matcher): (usize, usize, Box<dyn Fn(char) -> bool>) =
            if pattern[pi] == '\\' && pi + 1 < pattern.len() {
                let ch = pattern[pi + 1];
                let matcher: Box<dyn Fn(char) -> bool> = match ch {
                    'd' => Box::new(|c: char| c.is_ascii_digit()),
                    'w' => Box::new(|c: char| c.is_ascii_alphanumeric() || c == '_'),
                    's' => Box::new(|c: char| c.is_whitespace()),
                    other => Box::new(move |c: char| c == other),
                };
                (pi + 2, pi + 2, matcher)
            } else if pattern[pi] == '[' {
                let mut cursor = pi + 1;
                let negate = cursor < pattern.len() && pattern[cursor] == '^';
                if negate {
                    cursor += 1;
                }
                let mut ranges: Vec<(char, char)> = Vec::new();
                while cursor < pattern.len() && pattern[cursor] != ']' {
                    let first = if pattern[cursor] == '\\' && cursor + 1 < pattern.len() {
                        cursor += 1;
                        pattern[cursor]
                    } else {
                        pattern[cursor]
                    };
                    cursor += 1;
                    let last = if cursor + 1 < pattern.len()
                        && pattern[cursor] == '-'
                        && pattern[cursor + 1] != ']'
                    {
                        cursor += 1;
                        let end = if pattern[cursor] == '\\' && cursor + 1 < pattern.len() {
                            cursor += 1;
                            pattern[cursor]
                        } else {
                            pattern[cursor]
                        };
                        cursor += 1;
                        end
                    } else {
                        first
                    };
                    ranges.push((first, last));
                }
                if cursor >= pattern.len() {
                    // 未闭合 `[`：按字面量处理
                    let literal = pattern[pi];
                    (pi + 1, pi + 1, Box::new(move |c: char| c == literal))
                } else {
                    cursor += 1; // skip ']'
                    let matcher: Box<dyn Fn(char) -> bool> = Box::new(move |c: char| {
                        let hit = ranges.iter().any(|(lo, hi)| c >= *lo && c <= *hi);
                        if negate {
                            !hit
                        } else {
                            hit
                        }
                    });
                    (cursor, cursor, matcher)
                }
            } else {
                let literal = pattern[pi];
                let matcher: Box<dyn Fn(char) -> bool> = if literal == '.' {
                    Box::new(|_| true)
                } else {
                    Box::new(move |c: char| c == literal)
                };
                (pi + 1, pi + 1, matcher)
            };
        let mut quantifier = None;
        let mut cursor = atom_end;
        if cursor < pattern.len() && matches!(pattern[cursor], '*' | '+' | '?') {
            quantifier = Some(pattern[cursor]);
            cursor += 1;
        }
        let rest_pi = cursor;
        match quantifier {
            None => {
                if ti < text.len() && matcher(text[ti]) {
                    pi = rest_pi;
                    ti += 1;
                    continue;
                }
                return false;
            }
            Some('?') => {
                if ti < text.len() && matcher(text[ti]) {
                    if match_here(pattern, rest_pi, text, ti + 1, accept) {
                        return true;
                    }
                }
                pi = rest_pi;
                continue;
            }
            Some('*') => {
                let mut count = 0usize;
                while ti + count < text.len() && matcher(text[ti + count]) {
                    count += 1;
                }
                for take in (0..=count).rev() {
                    if match_here(pattern, rest_pi, text, ti + take, accept) {
                        return true;
                    }
                }
                return false;
            }
            Some('+') => {
                let mut count = 0usize;
                while ti + count < text.len() && matcher(text[ti + count]) {
                    count += 1;
                }
                if count == 0 {
                    return false;
                }
                for take in (1..=count).rev() {
                    if match_here(pattern, rest_pi, text, ti + take, accept) {
                        return true;
                    }
                }
                return false;
            }
            _ => unreachable!(),
        }
    }
}

/// 配置 Schema。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigSchema {
    pub schema_version: u32,
    pub root: SchemaNode,
}

impl ConfigSchema {
    /// 解析 Schema YAML/JSON 文本（Schema 定义自身非法 → `CONFIG_SCHEMA_ERROR`）。
    pub fn parse_yaml(text: &str) -> ConfigResult<Self> {
        let provider = crate::providers::yaml::YamlProvider;
        let limits = Limits::default();
        let doc = provider
            .load(
                &ConfigSource::Virtual {
                    provider: "schema".to_owned(),
                },
                text,
                TextEncoding::Utf8,
                &limits,
            )
            .map_err(|error| schema_error(format!("Schema YAML 解析失败：{}", error.message)))?;
        Self::from_value(&doc.root)
    }

    pub fn from_value(value: &ConfigValue) -> ConfigResult<Self> {
        let ConfigValue::Map(entries) = value else {
            return Err(schema_error("Schema 根必须是映射"));
        };
        let mut schema_version = 1u32;
        let mut explicit_schema: Option<&ConfigValue> = None;
        let mut node_entries: Vec<(String, ConfigValue)> = Vec::new();
        for (key, item) in entries {
            if key == "schema_version" {
                if let Some(number) = item.as_i64() {
                    if number > 0 {
                        schema_version = number as u32;
                    }
                }
            } else if key == "schema" {
                explicit_schema = Some(item);
            } else {
                node_entries.push((key.clone(), item.clone()));
            }
        }
        let root = match explicit_schema {
            Some(item) => parse_schema_node(item)?,
            None => {
                if node_entries.is_empty() {
                    return Err(schema_error(
                        "Schema 缺少根定义（`schema:` 或顶层 `type:`/`properties:`）",
                    ));
                }
                parse_schema_node(&ConfigValue::Map(node_entries))?
            }
        };
        Ok(Self {
            schema_version,
            root,
        })
    }

    pub fn from_json(text: &str) -> ConfigResult<Self> {
        let value = crate::json::parse_value(text)
            .map_err(|error| schema_error(format!("Schema JSON 解析失败：{}", error.message)))?;
        Self::from_value(&value)
    }

    pub fn validate(&self, value: &ConfigValue) -> ValidationResult {
        let mut result = ValidationResult {
            ok: true,
            issues: Vec::new(),
            checked_paths: 0,
            schema_validated: true,
        };
        self.root.validate(value, &ConfigPath::root(), &mut result);
        result.ok = result
            .issues
            .iter()
            .all(|issue| issue.severity != IssueSeverity::Error);
        result
    }

    pub fn secret_paths(&self) -> Vec<ConfigPath> {
        let mut paths = Vec::new();
        self.root
            .collect_secret_paths(&ConfigPath::root(), &mut paths);
        paths
    }

    pub fn read_only_paths(&self) -> Vec<ConfigPath> {
        let mut paths = Vec::new();
        self.root
            .collect_read_only_paths(&ConfigPath::root(), &mut paths);
        paths
    }

    pub fn read_requires_secret(&self, path: &ConfigPath) -> bool {
        self.root.read_requires_secret(path)
    }

    pub fn write_requires_secret(&self, path: &ConfigPath) -> bool {
        self.root.write_requires_secret(path)
    }

    pub fn read_only_for(&self, path: &ConfigPath) -> bool {
        self.root.read_only_for(path)
    }

    pub fn reload_strategy_for(&self, path: &ConfigPath) -> Option<ReloadStrategy> {
        self.root.reload_strategy_for(path)
    }

    pub fn node_at_path(&self, path: &ConfigPath) -> Option<&SchemaNode> {
        self.root.node_at_path(path)
    }

    /// Schema 摘要（供 describe/JSON 输出；不包含 secret 值）。
    pub fn to_value(&self) -> ConfigValue {
        let mut fields = vec![(
            "schema_version".to_owned(),
            ConfigValue::Int(self.schema_version as i64),
        )];
        fields.push(("root".to_owned(), schema_node_to_value(&self.root)));
        ConfigValue::Map(fields)
    }
}

fn schema_error(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigSchemaError, message)
}

fn parse_schema_node(value: &ConfigValue) -> ConfigResult<SchemaNode> {
    let ConfigValue::Map(entries) = value else {
        return Err(schema_error("Schema 节点必须是映射"));
    };
    let mut node = SchemaNode::default();
    let get = |key: &str| entries.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    for (key, _) in entries {
        if !matches!(
            key.as_str(),
            "type"
                | "properties"
                | "items"
                | "additional_properties"
                | "nullable"
                | "optional"
                | "default"
                | "default_source"
                | "description"
                | "deprecated"
                | "read_only"
                | "secret"
                | "restart_required"
                | "reload_strategy"
                | "minimum"
                | "maximum"
                | "min"
                | "max"
                | "min_length"
                | "max_length"
                | "pattern"
                | "enum"
        ) {
            return Err(schema_error(format!("Schema 节点未知键 `{key}`")));
        }
    }
    let type_name = get("type").and_then(ConfigValue::as_str).unwrap_or("any");
    node.kind = match type_name {
        "any" => SchemaType::Any,
        "string" => SchemaType::String,
        "boolean" | "bool" => SchemaType::Boolean,
        "integer" | "int" => SchemaType::Integer,
        "float" | "number" => {
            if type_name == "float" {
                SchemaType::Float
            } else {
                SchemaType::Number
            }
        }
        "array" => SchemaType::Array,
        "object" => SchemaType::Object,
        "enum" => SchemaType::Enum(Vec::new()),
        other => return Err(schema_error(format!("未知 Schema 类型 `{other}`"))),
    };
    if let Some(values) = get("enum").and_then(ConfigValue::as_list) {
        node.constraints.enum_values = Some(values.to_vec());
        if matches!(node.kind, SchemaType::Enum(_)) {
            node.kind = SchemaType::Enum(values.to_vec());
        }
    }
    node.nullable = get("nullable")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(false);
    node.optional = get("optional")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(true);
    node.default = get("default").cloned();
    node.default_source = get("default_source")
        .and_then(ConfigValue::as_str)
        .map(DefaultSource::from_str)
        .unwrap_or_else(|| {
            if node.default.is_some() {
                DefaultSource::Schema
            } else {
                DefaultSource::None
            }
        });
    node.description = get("description")
        .and_then(ConfigValue::as_str)
        .map(str::to_owned);
    node.deprecated = get("deprecated")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(false);
    node.read_only = get("read_only")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(false);
    node.secret = get("secret")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(false);
    node.restart_required = get("restart_required")
        .and_then(ConfigValue::as_bool)
        .unwrap_or(false);
    node.reload_strategy = get("reload_strategy")
        .and_then(ConfigValue::as_str)
        .map(ReloadStrategy::from_str);
    node.constraints.min = get("minimum")
        .or_else(|| get("min"))
        .and_then(ConfigValue::as_f64);
    node.constraints.max = get("maximum")
        .or_else(|| get("max"))
        .and_then(ConfigValue::as_f64);
    node.constraints.min_length = get("min_length")
        .and_then(ConfigValue::as_i64)
        .and_then(|value| usize::try_from(value).ok());
    node.constraints.max_length = get("max_length")
        .and_then(ConfigValue::as_i64)
        .and_then(|value| usize::try_from(value).ok());
    node.constraints.pattern = get("pattern")
        .and_then(ConfigValue::as_str)
        .map(str::to_owned);
    if let Some(properties) = get("properties").and_then(ConfigValue::as_map) {
        if !matches!(node.kind, SchemaType::Object | SchemaType::Any) {
            return Err(schema_error("只有 object 类型可声明 properties"));
        }
        if matches!(node.kind, SchemaType::Any) {
            node.kind = SchemaType::Object;
        }
        for (name, child) in properties {
            node.properties
                .push((name.clone(), parse_schema_node(child)?));
        }
    }
    if let Some(items) = get("items") {
        if !matches!(node.kind, SchemaType::Array | SchemaType::Any) {
            return Err(schema_error("只有 array 类型可声明 items"));
        }
        if matches!(node.kind, SchemaType::Any) {
            node.kind = SchemaType::Array;
        }
        node.items = Some(Box::new(parse_schema_node(items)?));
    }
    if let Some(additional) = get("additional_properties") {
        node.additional_properties = match additional {
            ConfigValue::Bool(true) => AdditionalProperties::Allow,
            ConfigValue::Bool(false) => AdditionalProperties::Deny,
            ConfigValue::Map(_) => {
                AdditionalProperties::Schema(Box::new(parse_schema_node(additional)?))
            }
            _ => {
                return Err(schema_error(
                    "additional_properties 须为 bool 或 Schema 映射",
                ))
            }
        };
    }
    Ok(node)
}

fn schema_node_to_value(node: &SchemaNode) -> ConfigValue {
    let type_name = match &node.kind {
        SchemaType::Any => "any",
        SchemaType::String => "string",
        SchemaType::Boolean => "boolean",
        SchemaType::Integer => "integer",
        SchemaType::Float => "float",
        SchemaType::Number => "number",
        SchemaType::Array => "array",
        SchemaType::Object => "object",
        SchemaType::Enum(_) => "enum",
    };
    let mut fields: Vec<(String, ConfigValue)> = vec![
        ("type".to_owned(), ConfigValue::Str(type_name.to_owned())),
        ("nullable".to_owned(), ConfigValue::Bool(node.nullable)),
        ("optional".to_owned(), ConfigValue::Bool(node.optional)),
        ("read_only".to_owned(), ConfigValue::Bool(node.read_only)),
        ("secret".to_owned(), ConfigValue::Bool(node.secret)),
        (
            "restart_required".to_owned(),
            ConfigValue::Bool(node.restart_required),
        ),
        (
            "default_source".to_owned(),
            ConfigValue::Str(node.default_source.as_str().to_owned()),
        ),
    ];
    if let Some(default) = &node.default {
        fields.push(("default".to_owned(), default.clone()));
    }
    if let Some(description) = &node.description {
        fields.push((
            "description".to_owned(),
            ConfigValue::Str(description.clone()),
        ));
    }
    if node.deprecated {
        fields.push(("deprecated".to_owned(), ConfigValue::Bool(true)));
    }
    if let Some(strategy) = &node.reload_strategy {
        fields.push((
            "reload_strategy".to_owned(),
            ConfigValue::Str(strategy.as_str().to_owned()),
        ));
    }
    if let Some(min) = node.constraints.min {
        fields.push(("minimum".to_owned(), ConfigValue::Float(min)));
    }
    if let Some(max) = node.constraints.max {
        fields.push(("maximum".to_owned(), ConfigValue::Float(max)));
    }
    if let Some(min_length) = node.constraints.min_length {
        fields.push(("min_length".to_owned(), ConfigValue::Int(min_length as i64)));
    }
    if let Some(max_length) = node.constraints.max_length {
        fields.push(("max_length".to_owned(), ConfigValue::Int(max_length as i64)));
    }
    if let Some(pattern) = &node.constraints.pattern {
        fields.push(("pattern".to_owned(), ConfigValue::Str(pattern.clone())));
    }
    if let Some(values) = &node.constraints.enum_values {
        fields.push(("enum".to_owned(), ConfigValue::List(values.clone())));
    }
    if !node.properties.is_empty() {
        fields.push((
            "properties".to_owned(),
            ConfigValue::Map(
                node.properties
                    .iter()
                    .map(|(name, child)| (name.clone(), schema_node_to_value(child)))
                    .collect(),
            ),
        ));
    }
    if let Some(items) = &node.items {
        fields.push(("items".to_owned(), schema_node_to_value(items)));
    }
    if !matches!(node.additional_properties, AdditionalProperties::Allow) {
        fields.push((
            "additional_properties".to_owned(),
            match &node.additional_properties {
                AdditionalProperties::Allow => ConfigValue::Bool(true),
                AdditionalProperties::Deny => ConfigValue::Bool(false),
                AdditionalProperties::Schema(schema) => schema_node_to_value(schema),
            },
        ));
    }
    ConfigValue::Map(fields)
}

/// 校验值（无 Schema 时：仅标记未校验，不做语义约束）。
pub fn validate_value(schema: Option<&ConfigSchema>, value: &ConfigValue) -> ValidationResult {
    match schema {
        Some(schema) => schema.validate(value),
        None => {
            let mut result = ValidationResult::valid(false);
            result.checked_paths = 1;
            result
        }
    }
}

/// 供 `describe` 使用：把 Schema 摘要转 JSON 值。
pub fn schema_summary(schema: &ConfigSchema) -> ConfigValue {
    schema.to_value()
}

/// 给定 Schema 的某字段描述（不存在返回 None）。
pub fn field_description(schema: Option<&ConfigSchema>, path: &ConfigPath) -> Option<ConfigValue> {
    let schema = schema?;
    let node = schema.node_at_path(path)?;
    let mut fields: Vec<(String, ConfigValue)> = vec![
        (
            "type".to_owned(),
            ConfigValue::Str(
                match &node.kind {
                    SchemaType::Any => "any",
                    SchemaType::String => "string",
                    SchemaType::Boolean => "boolean",
                    SchemaType::Integer => "integer",
                    SchemaType::Float => "float",
                    SchemaType::Number => "number",
                    SchemaType::Array => "array",
                    SchemaType::Object => "object",
                    SchemaType::Enum(_) => "enum",
                }
                .to_owned(),
            ),
        ),
        ("nullable".to_owned(), ConfigValue::Bool(node.nullable)),
        ("optional".to_owned(), ConfigValue::Bool(node.optional)),
        ("read_only".to_owned(), ConfigValue::Bool(node.read_only)),
        ("secret".to_owned(), ConfigValue::Bool(node.secret)),
        (
            "default_source".to_owned(),
            ConfigValue::Str(node.default_source.as_str().to_owned()),
        ),
    ];
    if let Some(default) = &node.default {
        fields.push(("default".to_owned(), default.clone()));
    }
    if let Some(description) = &node.description {
        fields.push((
            "description".to_owned(),
            ConfigValue::Str(description.clone()),
        ));
    }
    if let Some(strategy) = &node.reload_strategy {
        fields.push((
            "reload_strategy".to_owned(),
            ConfigValue::Str(strategy.as_str().to_owned()),
        ));
    }
    if let Some(constraints) = Some(&node.constraints) {
        if let Some(min) = constraints.min {
            fields.push(("minimum".to_owned(), ConfigValue::Float(min)));
        }
        if let Some(max) = constraints.max {
            fields.push(("maximum".to_owned(), ConfigValue::Float(max)));
        }
        if let Some(min_length) = constraints.min_length {
            fields.push(("min_length".to_owned(), ConfigValue::Int(min_length as i64)));
        }
        if let Some(max_length) = constraints.max_length {
            fields.push(("max_length".to_owned(), ConfigValue::Int(max_length as i64)));
        }
        if let Some(pattern) = &constraints.pattern {
            fields.push(("pattern".to_owned(), ConfigValue::Str(pattern.clone())));
        }
        if let Some(values) = &constraints.enum_values {
            fields.push(("enum".to_owned(), ConfigValue::List(values.clone())));
        }
    }
    Some(ConfigValue::Map(fields))
}

/// 读取 Schema 默认值（用于 `get`/`describe` 区分 schema 默认值；不臆造组件默认值）。
pub fn default_for_path(schema: Option<&ConfigSchema>, path: &ConfigPath) -> Option<ConfigValue> {
    schema
        .and_then(|schema| schema.node_at_path(path))
        .and_then(|node| node.default.clone())
}

/// 校验配置文件中字段类型是否与 Provider 能力匹配（供 service 使用）。
pub fn format_supports_type(format: &ConfigFormat, value: &ConfigValue) -> bool {
    if matches!(format, ConfigFormat::Properties) {
        matches!(value, ConfigValue::Str(_))
    } else {
        true
    }
}

/// 路径是否等于/位于某 read_only 路径（用于写权限/只读检查）。
pub fn path_hits(path: &ConfigPath, candidates: &[ConfigPath]) -> bool {
    candidates.iter().any(|candidate| path.related(candidate))
}

/// 判断某个待写路径是否命中只读字段（含其祖先/后代）。
pub fn read_only_violation(schema: Option<&ConfigSchema>, path: &ConfigPath) -> bool {
    schema
        .map(|schema| schema.read_only_for(path))
        .unwrap_or(false)
}

/// 读取 get 的默认值（仅用于对外展示；未实现字段级默认合并）。
pub fn lookup_default(schema: Option<&ConfigSchema>, value: &ConfigValue) -> Option<ConfigValue> {
    let _ = get_value;
    let _ = schema;
    let _ = value;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins;

    const SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
properties:
  name: { type: string, min_length: 1, max_length: 8, pattern: "^[a-z]+$" }
  count: { type: integer, minimum: 1, maximum: 10, default: 3 }
  mode: { type: string, enum: [fast, safe] }
  secret_key: { type: string, secret: true }
  locked: { type: integer, read_only: true }
  nested:
    type: object
    reload_strategy: server_restart
    additional_properties: false
    properties:
      enabled: { type: boolean, default: true }
      tags: { type: array, max_length: 2, items: { type: string } }
  required_field: { type: string, optional: false }
"#;

    fn schema() -> ConfigSchema {
        ConfigSchema::parse_yaml(SCHEMA).unwrap()
    }

    fn map(entries: Vec<(&str, ConfigValue)>) -> ConfigValue {
        ConfigValue::Map(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    #[test]
    fn validate_types_constraints_enum_unknown_and_required() {
        let schema = schema();
        let valid = map(vec![
            ("name", ConfigValue::Str("abc".to_owned())),
            ("count", ConfigValue::Int(5)),
            ("mode", ConfigValue::Str("safe".to_owned())),
            (
                "nested",
                map(vec![
                    ("enabled", ConfigValue::Bool(false)),
                    (
                        "tags",
                        ConfigValue::List(vec![ConfigValue::Str("a".to_owned())]),
                    ),
                ]),
            ),
            ("required_field", ConfigValue::Str("x".to_owned())),
            ("extra", ConfigValue::Int(1)),
        ]);
        let result = schema.validate(&valid);
        assert!(result.ok, "{:?}", result.issues);
        assert!(result.schema_validated);
        assert!(
            result
                .issues
                .iter()
                .any(|issue| issue.code == "unknown_field"
                    && issue.severity == IssueSeverity::Warning)
        );

        let bad = map(vec![
            ("name", ConfigValue::Str("ABC123".to_owned())),
            ("count", ConfigValue::Int(99)),
            ("mode", ConfigValue::Str("turbo".to_owned())),
            ("locked", ConfigValue::Int(1)),
            (
                "nested",
                map(vec![
                    ("enabled", ConfigValue::Str("yes".to_owned())),
                    (
                        "tags",
                        ConfigValue::List(vec![
                            ConfigValue::Str("a".to_owned()),
                            ConfigValue::Str("b".to_owned()),
                            ConfigValue::Str("c".to_owned()),
                        ]),
                    ),
                    ("oops", ConfigValue::Int(1)),
                ]),
            ),
        ]);
        let result = schema.validate(&bad);
        assert!(!result.ok);
        for code in [
            "pattern",
            "maximum",
            "enum",
            "missing_required",
            "type_mismatch",
            "max_length",
            "unknown_field",
        ] {
            assert!(
                result
                    .issues
                    .iter()
                    .any(|issue| issue.code == code && issue.severity == IssueSeverity::Error),
                "missing {code}: {:?}",
                result.issues
            );
        }
        // 未知字段默认仅告警（nested additional_properties=false 时为错误）
    }

    #[test]
    fn secret_read_only_and_reload_paths() {
        let schema = schema();
        let secret = ConfigPath::parse("secret_key").unwrap();
        assert!(schema.read_requires_secret(&secret));
        assert!(schema.write_requires_secret(&secret));
        let nested = ConfigPath::parse("nested.enabled").unwrap();
        assert!(!schema.read_requires_secret(&nested));
        assert!(!schema.write_requires_secret(&nested));
        // 写整个含 secret 的对象：requires secret.write
        assert!(schema.write_requires_secret(&ConfigPath::root()));
        let secret_paths = schema.secret_paths();
        assert_eq!(secret_paths, vec![secret.clone()]);
        let read_only = schema.read_only_paths();
        assert_eq!(read_only, vec![ConfigPath::parse("locked").unwrap()]);
        assert!(schema.read_only_for(&ConfigPath::parse("locked").unwrap()));
        assert!(!schema.read_only_for(&ConfigPath::parse("name").unwrap()));
        // reload：nested 祖先为 server_restart；未声明字段默认 None
        assert_eq!(
            schema.reload_strategy_for(&ConfigPath::parse("nested.enabled").unwrap()),
            Some(ReloadStrategy::ServerRestart)
        );
        assert_eq!(
            schema.reload_strategy_for(&ConfigPath::parse("name").unwrap()),
            None
        );
    }

    #[test]
    fn pattern_subset_and_parse_errors() {
        assert!(pattern_match("^[a-z]+$", "abc"));
        assert!(!pattern_match("^[a-z]+$", "Abc"));
        assert!(pattern_match("^view-\\d+$", "view-12"));
        assert!(!pattern_match("^view-\\d+$", "view-x"));
        assert!(pattern_match("^[^0-9]+$", "abc"));
        assert!(pattern_match("^a.*z$", "abcz"));
        assert!(pattern_match("foo", "xxfooyy"));
        assert!(!pattern_match("^foo$", "xxfooyy"));
        assert!(ConfigSchema::parse_yaml("schema_version: 1\ntype: nope\n").is_err());
        assert!(ConfigSchema::parse_yaml(
            "schema_version: 1\ntype: object\nproperties:\n  a:\n    type: string\n    bogus: 1\n"
        )
        .is_err());
        assert!(ConfigSchema::parse_yaml("schema_version: 1\n").is_err());
    }

    #[test]
    fn builtin_atlas_node_schema_accepts_default_config() {
        let schema = builtins::builtin_schema("atlas.node").unwrap();
        let provider = crate::providers::yaml::YamlProvider;
        let doc = provider
            .load(
                &ConfigSource::Virtual {
                    provider: "test".to_owned(),
                },
                atlas_core::node::DEFAULT_CONFIG_YAML,
                TextEncoding::Utf8,
                &Limits::default(),
            )
            .unwrap();
        let result = schema.validate(&doc.root);
        assert!(
            result.ok,
            "default config should validate: {:?}",
            result.issues
        );
        assert_eq!(result.errors().count(), 0);
        // 默认配置中的 config_hub 段可解析
        assert!(get_value(
            &doc.root,
            &ConfigPath::parse("config_hub.remote.enabled").unwrap()
        )
        .is_some());
        // 运行时 Schema 只读
        let runtime = builtins::builtin_schema("atlas.runtime").unwrap();
        let result = runtime.validate(&builtins::runtime_snapshot());
        assert!(result.ok, "{:?}", result.issues);
        assert!(runtime.root.read_only);
    }
}
