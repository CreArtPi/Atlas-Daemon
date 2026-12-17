//! 配置存储（M0）：MCDR 风格 YAML 子集的解析、补齐、写回与路径访问。
//!
//! 对应《Atlas-MCDR-rust》FR-CFG-01（兼容结构与键名、缺失项自动补齐写回）、
//! FR-CFG-02（首次启动生成默认配置）、FR-CFG-05（新增配置项提供默认值、不改变既有键语义）。
//!
//! 支持的 YAML 子集（够承载 MCDR config.yml 的常见结构）：
//! - 块映射 `key: value`、嵌套映射（缩进 ≥ 2 空格）；
//! - 块列表 `- item`、列表项为映射 `- key: value`（后续缩进行的键并入同一映射）；
//! - 行内列表 `[a, "b", 3]`、空列表 `[]`、空映射 `{}`；
//! - 标量：字符串（可带单/双引号与转义）、整数、浮点、布尔、`null`/`~`；
//! - 注释 `#`（引号内不生效）与空行。
//!
//! 有意不支持：多文档、锚点/别名、块标量 `|` / `>`、行内非空映射 `{a: b}`、多行 plain scalar。
//! 列表项内联映射的首个键若需要嵌套值（`- key:` 后跟更深缩进），请改用 `-` 单独一行再缩进映射。

use std::fmt;

/// 配置值。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<ConfigValue>),
    Map(Vec<(String, ConfigValue)>),
}

impl ConfigValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            ConfigValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ConfigValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            ConfigValue::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ConfigValue::Float(v) => Some(*v),
            ConfigValue::Int(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[ConfigValue]> {
        match self {
            ConfigValue::List(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&[(String, ConfigValue)]> {
        match self {
            ConfigValue::Map(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// 行内缺少 `key: value` 结构。
    MalformedLine(usize),
    /// 缩进层级不一致或首行有缩进。
    BadIndent(usize),
    /// 行内列表 `[` 未闭合。
    UnterminatedList(usize),
    /// 根节点不是映射。
    InvalidRoot,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::MalformedLine(line) => {
                write!(f, "config.yml:{line}: expected `key: value`")
            }
            ConfigError::BadIndent(line) => write!(f, "config.yml:{line}: unexpected indentation"),
            ConfigError::UnterminatedList(line) => {
                write!(f, "config.yml:{line}: unterminated inline list")
            }
            ConfigError::InvalidRoot => write!(f, "config.yml: root must be a mapping"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// 配置树（根为映射）。
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    root: ConfigValue,
}

#[derive(Debug, Clone)]
struct Line {
    indent: usize,
    text: String,
    no: usize,
}

fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '#' {
                    return &line[..idx];
                }
            }
        }
    }
    line
}

fn preprocess(text: &str) -> Result<Vec<Line>, ConfigError> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let no = i + 1;
        let stripped = strip_comment(raw);
        if stripped.trim().is_empty() {
            continue;
        }
        let lead: String = stripped.chars().take_while(|c| c.is_whitespace()).collect();
        if lead.contains('\t') {
            return Err(ConfigError::BadIndent(no));
        }
        out.push(Line {
            indent: lead.len(),
            text: stripped.trim().to_owned(),
            no,
        });
    }
    Ok(out)
}

fn unquote(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_owned()
}

fn quote_str(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.trim() != value
        || value.chars().any(|c| {
            matches!(
                c,
                '#' | ':' | '"' | '\'' | '[' | ']' | ',' | '{' | '}' | '\n' | '\r'
            )
        });
    if !needs_quote {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// 在引号外找到 `:` 且其后为空白或行尾，切出 key 与 value。
fn split_key_value(text: &str) -> Option<(String, String)> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == ':' {
                    let rest = &text[idx + 1..];
                    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                        let key = text[..idx].trim().to_owned();
                        if key.is_empty() {
                            return None;
                        }
                        return Some((key, rest.trim().to_owned()));
                    }
                }
            }
        }
    }
    None
}

fn is_seq_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn parse_scalar(raw: &str) -> ConfigValue {
    let s = raw.trim();
    if s.is_empty() {
        return ConfigValue::Null;
    }
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return ConfigValue::Str(unquote(s));
    }
    match s {
        "null" | "Null" | "NULL" | "~" => return ConfigValue::Null,
        "true" | "True" | "TRUE" => return ConfigValue::Bool(true),
        "false" | "False" | "FALSE" => return ConfigValue::Bool(false),
        _ => {}
    }
    if let Ok(i) = s.parse::<i64>() {
        return ConfigValue::Int(i);
    }
    if s.chars().any(|c| c == '.' || c == 'e' || c == 'E') {
        if let Ok(f) = s.parse::<f64>() {
            return ConfigValue::Float(f);
        }
    }
    ConfigValue::Str(s.to_owned())
}

fn parse_inline_list(raw: &str, line_no: usize) -> Result<Vec<ConfigValue>, ConfigError> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or(ConfigError::UnterminatedList(line_no))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    current.push(ch);
                    escaped = true;
                } else if ch == q {
                    current.push(ch);
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    out.push(parse_scalar(&current));
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if !current.trim().is_empty() {
        out.push(parse_scalar(&current));
    }
    Ok(out)
}

fn parse_value_after_colon(
    lines: &[Line],
    idx: &mut usize,
    indent: usize,
    raw_value: &str,
    line_no: usize,
) -> Result<ConfigValue, ConfigError> {
    let raw_value = raw_value.trim();
    if raw_value.is_empty() {
        *idx += 1;
        if *idx < lines.len() && lines[*idx].indent > indent {
            let (value, next) = parse_block(lines, *idx, lines[*idx].indent)?;
            *idx = next;
            Ok(value)
        } else {
            Ok(ConfigValue::Null)
        }
    } else if raw_value.starts_with('[') {
        *idx += 1;
        Ok(ConfigValue::List(parse_inline_list(raw_value, line_no)?))
    } else if raw_value == "{}" {
        *idx += 1;
        Ok(ConfigValue::Map(Vec::new()))
    } else if raw_value.starts_with('{') {
        Err(ConfigError::MalformedLine(line_no))
    } else {
        *idx += 1;
        Ok(parse_scalar(raw_value))
    }
}

fn parse_map(
    lines: &[Line],
    mut idx: usize,
    indent: usize,
) -> Result<(ConfigValue, usize), ConfigError> {
    let mut entries: Vec<(String, ConfigValue)> = Vec::new();
    while idx < lines.len() {
        let line = &lines[idx];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(ConfigError::BadIndent(line.no));
        }
        if is_seq_item(&line.text) {
            break;
        }
        let (key_raw, value_raw) =
            split_key_value(&line.text).ok_or(ConfigError::MalformedLine(line.no))?;
        let key = unquote(&key_raw);
        let value = parse_value_after_colon(lines, &mut idx, indent, &value_raw, line.no)?;
        if let Some(pos) = entries.iter().position(|(k, _)| k == &key) {
            entries[pos].1 = value;
        } else {
            entries.push((key, value));
        }
    }
    Ok((ConfigValue::Map(entries), idx))
}

fn parse_seq(
    lines: &[Line],
    mut idx: usize,
    indent: usize,
) -> Result<(ConfigValue, usize), ConfigError> {
    let mut items = Vec::new();
    while idx < lines.len() {
        let line = &lines[idx];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(ConfigError::BadIndent(line.no));
        }
        let rest = if line.text == "-" {
            ""
        } else if let Some(r) = line.text.strip_prefix("- ") {
            r.trim()
        } else {
            break;
        };
        if rest.is_empty() {
            idx += 1;
            if idx < lines.len() && lines[idx].indent > indent {
                let (value, next) = parse_block(lines, idx, lines[idx].indent)?;
                items.push(value);
                idx = next;
            } else {
                items.push(ConfigValue::Null);
            }
        } else if let Some((key_raw, value_raw)) = split_key_value(rest) {
            // `- key: value`：首个键值对，后续更深缩进的行并入同一映射。
            let key = unquote(&key_raw);
            let first = if value_raw.trim().is_empty() {
                ConfigValue::Null
            } else if value_raw.trim().starts_with('[') {
                ConfigValue::List(parse_inline_list(value_raw.trim(), line.no)?)
            } else if value_raw.trim() == "{}" {
                ConfigValue::Map(Vec::new())
            } else {
                parse_scalar(value_raw.trim())
            };
            let mut entries = vec![(key, first)];
            idx += 1;
            if idx < lines.len() && lines[idx].indent > indent {
                let child_indent = lines[idx].indent;
                let (nested, next) = parse_block(lines, idx, child_indent)?;
                match nested {
                    ConfigValue::Map(more) => entries.extend(more),
                    _ => return Err(ConfigError::BadIndent(lines[idx].no)),
                }
                idx = next;
            }
            items.push(ConfigValue::Map(entries));
        } else {
            items.push(parse_scalar(rest));
            idx += 1;
        }
    }
    Ok((ConfigValue::List(items), idx))
}

fn parse_block(
    lines: &[Line],
    idx: usize,
    indent: usize,
) -> Result<(ConfigValue, usize), ConfigError> {
    if idx >= lines.len() {
        return Ok((ConfigValue::Null, idx));
    }
    if is_seq_item(&lines[idx].text) {
        parse_seq(lines, idx, indent)
    } else {
        parse_map(lines, idx, indent)
    }
}

fn render_map(entries: &[(String, ConfigValue)], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (key, value) in entries {
        let rendered_key = quote_str(key);
        match value {
            ConfigValue::List(items) if items.is_empty() => {
                out.push_str(&format!("{pad}{rendered_key}: []\n"));
            }
            ConfigValue::Map(m) if m.is_empty() => {
                out.push_str(&format!("{pad}{rendered_key}: {{}}\n"));
            }
            ConfigValue::List(_) | ConfigValue::Map(_) => {
                out.push_str(&format!("{pad}{rendered_key}:\n"));
                render_value(value, indent + 2, out);
            }
            scalar => {
                out.push_str(&format!("{pad}{rendered_key}: {}\n", render_scalar(scalar)));
            }
        }
    }
}

fn render_scalar(value: &ConfigValue) -> String {
    match value {
        ConfigValue::Null => "null".to_owned(),
        ConfigValue::Bool(v) => v.to_string(),
        ConfigValue::Int(v) => v.to_string(),
        ConfigValue::Float(v) => format!("{v:?}"),
        ConfigValue::Str(s) => quote_str(s),
        ConfigValue::List(_) | ConfigValue::Map(_) => unreachable!("not a scalar"),
    }
}

fn render_value(value: &ConfigValue, indent: usize, out: &mut String) {
    match value {
        ConfigValue::List(items) => {
            let pad = " ".repeat(indent);
            for item in items {
                match item {
                    ConfigValue::List(_) | ConfigValue::Map(_) => {
                        out.push_str(&format!("{pad}-\n"));
                        render_value(item, indent + 2, out);
                    }
                    scalar => out.push_str(&format!("{pad}- {}\n", render_scalar(scalar))),
                }
            }
        }
        ConfigValue::Map(entries) => render_map(entries, indent, out),
        _ => unreachable!("not a container"),
    }
}

fn merge_into(target: &mut Vec<(String, ConfigValue)>, defaults: &[(String, ConfigValue)]) -> bool {
    let mut changed = false;
    for (key, default_value) in defaults {
        match target.iter_mut().find(|(k, _)| k.as_str() == key.as_str()) {
            None => {
                target.push((key.clone(), default_value.clone()));
                changed = true;
            }
            Some((_, current)) => {
                if let (ConfigValue::Map(current_map), ConfigValue::Map(default_map)) =
                    (current, default_value)
                {
                    if merge_into(current_map, default_map) {
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

fn remove_in(map: &mut Vec<(String, ConfigValue)>, parts: &[&str]) -> bool {
    let Some((first, rest)) = parts.split_first() else {
        return false;
    };
    if rest.is_empty() {
        if let Some(position) = map.iter().position(|(key, _)| key.as_str() == *first) {
            map.remove(position);
            return true;
        }
        return false;
    }
    match map.iter_mut().find(|(key, _)| key.as_str() == *first) {
        Some((_, ConfigValue::Map(entries))) => remove_in(entries, rest),
        _ => false,
    }
}

fn set_in(map: &mut Vec<(String, ConfigValue)>, parts: &[&str], value: ConfigValue) {
    let Some((first, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        if let Some(pos) = map.iter().position(|(k, _)| k.as_str() == *first) {
            map[pos].1 = value;
        } else {
            map.push(((*first).to_owned(), value));
        }
        return;
    }
    let pos = match map.iter().position(|(k, _)| k.as_str() == *first) {
        Some(pos) => {
            if !matches!(map[pos].1, ConfigValue::Map(_)) {
                map[pos].1 = ConfigValue::Map(Vec::new());
            }
            pos
        }
        None => {
            map.push(((*first).to_owned(), ConfigValue::Map(Vec::new())));
            map.len() - 1
        }
    };
    if let ConfigValue::Map(entries) = &mut map[pos].1 {
        set_in(entries, rest, value);
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: ConfigValue::Map(Vec::new()),
        }
    }
}

impl Config {
    /// 解析 YAML 子集；空文本视为空配置。
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        // 容忍 Windows 编辑器/工具写入的 UTF-8 BOM（否则首个键会带 `\u{feff}` 前缀）。
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let lines = preprocess(text)?;
        if lines.is_empty() {
            return Ok(Self::default());
        }
        if lines[0].indent != 0 {
            return Err(ConfigError::BadIndent(lines[0].no));
        }
        let (value, next) = parse_block(&lines, 0, 0)?;
        if next != lines.len() {
            return Err(ConfigError::BadIndent(lines[next].no));
        }
        match value {
            ConfigValue::Map(_) => Ok(Self { root: value }),
            _ => Err(ConfigError::InvalidRoot),
        }
    }

    /// 用给定顶层条目构造配置（不做文本解析；用于 manifest 的 `config` 默认值等）。
    pub fn from_entries(entries: Vec<(String, ConfigValue)>) -> Self {
        Self {
            root: ConfigValue::Map(entries),
        }
    }

    /// 渲染为规范 YAML 文本（可被 `parse` 还原）。
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        if let ConfigValue::Map(entries) = &self.root {
            render_map(entries, 0, &mut out);
        }
        out
    }

    /// 顶层键列表（按出现顺序）；用于校验不允许未知键的配置（如插件 manifest）。
    pub fn keys(&self) -> Vec<&str> {
        match &self.root {
            ConfigValue::Map(entries) => entries.iter().map(|(key, _)| key.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    /// 按点分路径取配置值，如 `handler`、`nested.timeout`。
    pub fn get(&self, path: &str) -> Option<&ConfigValue> {
        let mut current = &self.root;
        for segment in path.split('.') {
            let ConfigValue::Map(entries) = current else {
                return None;
            };
            current = entries
                .iter()
                .find(|(k, _)| k.as_str() == segment)
                .map(|(_, v)| v)?;
        }
        Some(current)
    }

    pub fn get_str(&self, path: &str) -> Option<&str> {
        self.get(path).and_then(ConfigValue::as_str)
    }

    pub fn get_bool(&self, path: &str) -> Option<bool> {
        self.get(path).and_then(ConfigValue::as_bool)
    }

    pub fn get_i64(&self, path: &str) -> Option<i64> {
        self.get(path).and_then(ConfigValue::as_i64)
    }

    pub fn get_f64(&self, path: &str) -> Option<f64> {
        self.get(path).and_then(ConfigValue::as_f64)
    }

    pub fn get_list(&self, path: &str) -> Option<&[ConfigValue]> {
        self.get(path).and_then(ConfigValue::as_list)
    }

    /// 按点分路径删除值（返回是否删除成功；父路径不存在/非映射时返回 `false`）。
    pub fn remove(&mut self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('.').collect();
        let ConfigValue::Map(entries) = &mut self.root else {
            return false;
        };
        remove_in(entries, &parts)
    }

    /// 按点分路径设置值；中间缺失的映射会自动创建。
    pub fn set(&mut self, path: &str, value: ConfigValue) {
        let parts: Vec<&str> = path.split('.').collect();
        let root = &mut self.root;
        if !matches!(root, ConfigValue::Map(_)) {
            *root = ConfigValue::Map(Vec::new());
        }
        if let ConfigValue::Map(entries) = root {
            set_in(entries, &parts, value);
        }
    }

    /// 用默认值补齐缺失项：只补不改（既有键值保持不变，嵌套映射递归补齐）。
    /// 返回是否有新增项（对应 FR-CFG-01 的「缺失配置项自动补齐并写回」）。
    pub fn fill_defaults(&mut self, defaults: &Config) -> bool {
        let ConfigValue::Map(default_entries) = &defaults.root else {
            return false;
        };
        if !matches!(self.root, ConfigValue::Map(_)) {
            self.root = ConfigValue::Map(Vec::new());
        }
        if let ConfigValue::Map(entries) = &mut self.root {
            merge_into(entries, default_entries)
        } else {
            false
        }
    }
}
