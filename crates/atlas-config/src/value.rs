//! 配置路径与值辅助：路径解析、按路径读写/删除、值遍历、大小/深度限制、diff。

use atlas_core::config::ConfigValue;

use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};

/// 路径段：对象键或数组下标。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PathSegment {
    Key(String),
    Index(usize),
}

/// 配置路径。`raw` 保留调用方原文；`segments` 为解析后的结构化路径。
///
/// 语法：对象字段用 `.` 分隔；数组下标用 `[n]`；键中的 `.`/`\`/`[`/`]` 可用 `\` 转义。
/// 空字符串表示根路径。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigPath {
    raw: String,
    segments: Vec<PathSegment>,
}

impl ConfigPath {
    pub fn root() -> Self {
        Self {
            raw: String::new(),
            segments: Vec::new(),
        }
    }

    /// Properties 等扁平键空间：整个 `raw` 作为单个 Key 段（不拆分 `.`）。
    pub fn literal(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let segments = if raw.is_empty() {
            Vec::new()
        } else {
            vec![PathSegment::Key(raw.clone())]
        };
        Self { raw, segments }
    }

    pub fn parse(raw: &str) -> ConfigResult<Self> {
        if raw.is_empty() {
            return Ok(Self::root());
        }
        let mut segments = Vec::new();
        let mut current = String::new();
        let mut chars = raw.chars().peekable();
        let mut have_key = false;
        let mut after_dot = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err(ConfigError::invalid_argument("路径转义不完整（末尾为 \\）"));
                    };
                    current.push(escaped);
                    have_key = true;
                    after_dot = false;
                }
                '.' => {
                    if after_dot {
                        return Err(ConfigError::invalid_argument(format!(
                            "路径存在空段：`{raw}`"
                        )));
                    }
                    if !current.is_empty() || have_key {
                        segments.push(PathSegment::Key(std::mem::take(&mut current)));
                        have_key = false;
                    } else if segments.is_empty() {
                        return Err(ConfigError::invalid_argument(format!(
                            "路径存在空段：`{raw}`"
                        )));
                    }
                    after_dot = true;
                }
                '[' => {
                    if after_dot {
                        return Err(ConfigError::invalid_argument(format!(
                            "路径存在空段：`{raw}`"
                        )));
                    }
                    if have_key || !current.is_empty() {
                        segments.push(PathSegment::Key(std::mem::take(&mut current)));
                        have_key = false;
                    }
                    after_dot = false;
                    let mut digits = String::new();
                    let mut closed = false;
                    for inner in chars.by_ref() {
                        if inner == ']' {
                            closed = true;
                            break;
                        }
                        digits.push(inner);
                    }
                    if !closed || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                        return Err(ConfigError::invalid_argument(format!(
                            "路径数组下标非法：`{raw}`"
                        )));
                    }
                    let index = digits.parse::<usize>().map_err(|_| {
                        ConfigError::invalid_argument(format!("路径数组下标溢出：`{raw}`"))
                    })?;
                    segments.push(PathSegment::Index(index));
                    have_key = false;
                }
                ']' => {
                    return Err(ConfigError::invalid_argument(format!(
                        "路径存在多余 `]`：`{raw}`"
                    )))
                }
                _ => {
                    current.push(ch);
                    have_key = true;
                    after_dot = false;
                }
            }
        }
        if after_dot {
            return Err(ConfigError::invalid_argument(format!(
                "路径存在空段：`{raw}`"
            )));
        }
        if have_key || !current.is_empty() {
            segments.push(PathSegment::Key(current));
        }
        Ok(Self {
            raw: raw.to_owned(),
            segments,
        })
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn segments(&self) -> &[PathSegment] {
        &self.segments
    }

    pub fn is_root(&self) -> bool {
        self.segments.is_empty()
    }

    /// 路径的显示形式（用于审计/错误/JSON；使用点/下标规范形式）。
    pub fn display(&self) -> String {
        if self.raw.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for (index, segment) in self.segments.iter().enumerate() {
            match segment {
                PathSegment::Key(key) => {
                    if index > 0 {
                        out.push('.');
                    }
                    for ch in key.chars() {
                        if matches!(ch, '.' | '\\' | '[' | ']') {
                            out.push('\\');
                        }
                        out.push(ch);
                    }
                }
                PathSegment::Index(value) => {
                    out.push('[');
                    out.push_str(&value.to_string());
                    out.push(']');
                }
            }
        }
        out
    }

    pub fn with_key(&self, key: &str) -> Self {
        let raw = if self.raw.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{}", self.raw, key)
        };
        let mut segments = self.segments.clone();
        segments.push(PathSegment::Key(key.to_owned()));
        Self { raw, segments }
    }

    pub fn with_index(&self, index: usize) -> Self {
        let raw = format!("{}[{index}]", self.raw);
        let mut segments = self.segments.clone();
        segments.push(PathSegment::Index(index));
        Self { raw, segments }
    }

    /// 路径是否位于/等于某前缀（结构化比较）。
    pub fn starts_with(&self, prefix: &ConfigPath) -> bool {
        self.segments.len() >= prefix.segments.len()
            && self.segments[..prefix.segments.len()] == prefix.segments[..]
    }

    /// 是否与另一路径相关（等于、祖先或后代）。
    pub fn related(&self, other: &ConfigPath) -> bool {
        self.starts_with(other) || other.starts_with(self)
    }
}

/// 授权路径模式匹配（`*` 任意字符、`?` 单字符；整串匹配；`"*"` 匹配根与所有路径）。
pub fn path_matches_pattern(pattern: &str, path: &ConfigPath) -> bool {
    if pattern == "*" || pattern == "**" {
        return true;
    }
    let text = path.display();
    glob_match(pattern, &text)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 按结构化路径读取值；Properties 等扁平配置使用 `ConfigPath::literal`。
pub fn get_value<'a>(root: &'a ConfigValue, path: &ConfigPath) -> Option<&'a ConfigValue> {
    let mut current = root;
    for segment in path.segments() {
        match (segment, current) {
            (PathSegment::Key(key), ConfigValue::Map(entries)) => {
                current = entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)?;
            }
            (PathSegment::Index(index), ConfigValue::List(items)) => {
                current = items.get(*index)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// 按结构化路径写入值；`create_missing` 时自动创建缺失的对象层。
pub fn set_value(
    root: &mut ConfigValue,
    path: &ConfigPath,
    value: ConfigValue,
    create_missing: bool,
) -> ConfigResult<()> {
    if path.is_root() {
        *root = value;
        return Ok(());
    }
    set_value_inner(root, path.segments(), value, create_missing)
}

fn set_value_inner(
    current: &mut ConfigValue,
    segments: &[PathSegment],
    value: ConfigValue,
    create_missing: bool,
) -> ConfigResult<()> {
    let (first, rest) = segments.split_first().expect("non-empty segments");
    match (first, current) {
        (PathSegment::Key(key), ConfigValue::Map(entries)) => {
            if rest.is_empty() {
                if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k == key) {
                    *existing = value;
                } else {
                    entries.push((key.clone(), value));
                }
                return Ok(());
            }
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k == key) {
                return set_value_inner(existing, rest, value, create_missing);
            }
            if !create_missing {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigPathForbidden,
                    format!("路径不存在：{key}"),
                ));
            }
            let mut child = ConfigValue::Map(Vec::new());
            set_value_inner(&mut child, rest, value, create_missing)?;
            entries.push((key.clone(), child));
            Ok(())
        }
        (PathSegment::Index(index), ConfigValue::List(items)) => {
            if *index > items.len() {
                return Err(ConfigError::invalid_argument(format!(
                    "数组下标越界：{index}（长度 {}）",
                    items.len()
                )));
            }
            if *index == items.len() {
                if !create_missing {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigPathForbidden,
                        format!("数组下标不存在：{index}"),
                    ));
                }
                if !rest.is_empty() {
                    return Err(ConfigError::invalid_argument(
                        "不能为数组追加元素同时继续下钻路径",
                    ));
                }
                items.push(value);
                return Ok(());
            }
            if rest.is_empty() {
                items[*index] = value;
                return Ok(());
            }
            set_value_inner(&mut items[*index], rest, value, create_missing)
        }
        _ => Err(ConfigError::invalid_argument(
            "路径穿过非容器值或类型不匹配",
        )),
    }
}

/// 删除路径；返回是否存在并删除。
pub fn delete_value(root: &mut ConfigValue, path: &ConfigPath) -> ConfigResult<bool> {
    if path.is_root() {
        return Err(ConfigError::invalid_argument(
            "不能删除根文档（请使用 apply）",
        ));
    }
    delete_value_inner(root, path.segments())
}

fn delete_value_inner(current: &mut ConfigValue, segments: &[PathSegment]) -> ConfigResult<bool> {
    let (first, rest) = segments.split_first().expect("non-empty segments");
    match (first, current) {
        (PathSegment::Key(key), ConfigValue::Map(entries)) => {
            if rest.is_empty() {
                let before = entries.len();
                entries.retain(|(k, _)| k != key);
                return Ok(entries.len() != before);
            }
            let Some((_, child)) = entries.iter_mut().find(|(k, _)| k == key) else {
                return Ok(false);
            };
            delete_value_inner(child, rest)
        }
        (PathSegment::Index(index), ConfigValue::List(items)) => {
            if *index >= items.len() {
                return Ok(false);
            }
            if rest.is_empty() {
                items.remove(*index);
                return Ok(true);
            }
            delete_value_inner(&mut items[*index], rest)
        }
        _ => Ok(false),
    }
}

pub fn value_depth(value: &ConfigValue) -> usize {
    match value {
        ConfigValue::Map(entries) => {
            1 + entries
                .iter()
                .map(|(_, v)| value_depth(v))
                .max()
                .unwrap_or(0)
        }
        ConfigValue::List(items) => 1 + items.iter().map(value_depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// 近似 JSON 字节长度（用于大小限制）。
pub fn value_size(value: &ConfigValue) -> usize {
    match value {
        ConfigValue::Null => 4,
        ConfigValue::Bool(true) => 4,
        ConfigValue::Bool(false) => 5,
        ConfigValue::Int(number) => number.to_string().len(),
        ConfigValue::Float(number) => number.to_string().len(),
        ConfigValue::Str(text) => text.len() + 2,
        ConfigValue::List(items) => 2 + items.iter().map(value_size).sum::<usize>() + items.len(),
        ConfigValue::Map(entries) => {
            2 + entries
                .iter()
                .map(|(k, v)| k.len() + 4 + value_size(v))
                .sum::<usize>()
                + entries.len()
        }
    }
}

/// 值差异（路径为点/下标形式；敏感字段的脱敏由调用方完成）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ValueDiff {
    pub added: Vec<(String, ConfigValue)>,
    pub removed: Vec<(String, ConfigValue)>,
    pub changed: Vec<(String, ConfigValue, ConfigValue)>,
}

impl ValueDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    pub fn changed_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .added
            .iter()
            .map(|(p, _)| p.clone())
            .chain(self.removed.iter().map(|(p, _)| p.clone()))
            .chain(self.changed.iter().map(|(p, _, _)| p.clone()))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }
}

pub fn diff_values(before: &ConfigValue, after: &ConfigValue) -> ValueDiff {
    let mut diff = ValueDiff::default();
    diff_inner(before, after, "", &mut diff);
    diff
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn diff_inner(before: &ConfigValue, after: &ConfigValue, prefix: &str, diff: &mut ValueDiff) {
    match (before, after) {
        (ConfigValue::Map(old), ConfigValue::Map(new)) => {
            for (key, old_value) in old {
                match new.iter().find(|(k, _)| k == key) {
                    Some((_, new_value)) => {
                        diff_inner(old_value, new_value, &join_path(prefix, key), diff)
                    }
                    None => diff
                        .removed
                        .push((join_path(prefix, key), old_value.clone())),
                }
            }
            for (key, new_value) in new {
                if !old.iter().any(|(k, _)| k == key) {
                    diff.added.push((join_path(prefix, key), new_value.clone()));
                }
            }
        }
        (ConfigValue::List(old), ConfigValue::List(new)) => {
            let max = old.len().max(new.len());
            for index in 0..max {
                let path = format!("{prefix}[{index}]");
                match (old.get(index), new.get(index)) {
                    (Some(a), Some(b)) => diff_inner(a, b, &path, diff),
                    (Some(a), None) => diff.removed.push((path, a.clone())),
                    (None, Some(b)) => diff.added.push((path, b.clone())),
                    (None, None) => {}
                }
            }
        }
        _ if before != after => {
            diff.changed
                .push((prefix.to_owned(), before.clone(), after.clone()));
        }
        _ => {}
    }
}

/// 读取/写入时把 Properties 的扁平键路径转为 literal 路径（其它格式保持结构化解析）。
pub fn normalize_path_for_format(
    raw: &str,
    format: crate::document::ConfigFormat,
) -> ConfigResult<ConfigPath> {
    if matches!(format, crate::document::ConfigFormat::Properties) {
        if raw.is_empty() {
            return Ok(ConfigPath::root());
        }
        Ok(ConfigPath::literal(raw))
    } else {
        ConfigPath::parse(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_parse_and_patterns() {
        let path = ConfigPath::parse("log_report.privacy_filter").unwrap();
        assert_eq!(path.segments().len(), 2);
        assert_eq!(path.display(), "log_report.privacy_filter");
        let path = ConfigPath::parse("items[2].name").unwrap();
        assert_eq!(
            path.segments(),
            &[
                PathSegment::Key("items".to_owned()),
                PathSegment::Index(2),
                PathSegment::Key("name".to_owned())
            ]
        );
        let escaped = ConfigPath::parse("a\\.b.c").unwrap();
        assert_eq!(escaped.segments()[0], PathSegment::Key("a.b".to_owned()));
        assert!(ConfigPath::parse("a..b").is_err());
        assert!(ConfigPath::parse("a[x]").is_err());
        assert!(path_matches_pattern("*", &path));
        assert!(path_matches_pattern(
            "items[*].name",
            &ConfigPath::parse("items[0].name").unwrap()
        ));
        assert!(!path_matches_pattern(
            "items[0].name",
            &ConfigPath::parse("items[1].name").unwrap()
        ));
        assert!(path_matches_pattern(
            "view-*",
            &ConfigPath::parse("view-distance").unwrap()
        ));
    }

    #[test]
    fn get_set_delete_and_diff() {
        let mut root = ConfigValue::Map(vec![(
            "a".to_owned(),
            ConfigValue::Map(vec![("b".to_owned(), ConfigValue::Int(1))]),
        )]);
        let path = ConfigPath::parse("a.b").unwrap();
        assert_eq!(get_value(&root, &path), Some(&ConfigValue::Int(1)));
        set_value(&mut root, &path, ConfigValue::Int(2), false).unwrap();
        assert_eq!(get_value(&root, &path), Some(&ConfigValue::Int(2)));
        let new_path = ConfigPath::parse("a.c.d").unwrap();
        set_value(&mut root, &new_path, ConfigValue::Str("x".to_owned()), true).unwrap();
        assert_eq!(
            get_value(&root, &new_path),
            Some(&ConfigValue::Str("x".to_owned()))
        );
        let before = root.clone();
        set_value(&mut root, &path, ConfigValue::Int(3), false).unwrap();
        let diff = diff_values(&before, &root);
        assert_eq!(diff.changed_paths(), vec!["a.b"]);
        assert!(!diff.is_empty());
        assert!(delete_value(&mut root, &new_path).unwrap());
        assert!(!delete_value(&mut root, &new_path).unwrap());
        assert_eq!(value_depth(&root), 3);
    }
}
