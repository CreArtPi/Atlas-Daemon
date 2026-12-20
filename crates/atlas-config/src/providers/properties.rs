//! Java Properties Provider：保留注释/顺序/空白的最小编辑。
//!
//! - 支持 `key=value`、`key: value`、`key value`、`\uXXXX` 转义、续行（行尾 `\`）、
//!   `#`/`!` 注释与空行；键值顺序与注释/未知键原样保留；
//! - 键值空间是扁平的（`ConfigPath::literal`；点号属于键名本身）；
//! - 写回仅修改目标值/新增行/删除行；整文档替换需 `Canonical`（注释丢失）；
//! - 编码：UTF-8（含 BOM 由 service 处理）或 ISO-8859-1（Latin-1；非 Latin-1 字符以 `\uXXXX` 转义）；
//! - 重复键按 Java Properties 语义 last-wins；设置更新最后一个键，删除移除全部同名键。

use atlas_core::config::ConfigValue;

use crate::document::{
    ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, EditOutcome, ProviderCapabilities,
    RewritePolicy, Span, SyntaxTree, TextEncoding, TextStyle,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::provider::{ConfigProvider, Limits};

#[derive(Debug, Clone)]
pub struct PropertiesEntry {
    pub key: String,
    /// 键原文范围（不含前导空白）。
    pub key_span: Span,
    /// 替换值时使用的范围（从分隔符之后/键之后到逻辑行末尾）。
    pub value_span: Span,
    pub has_separator: bool,
    /// 逻辑行覆盖的物理行范围（含行尾换行）。
    pub line_span: Span,
    pub raw_value: String,
}

#[derive(Debug, Clone)]
pub struct PropertiesDoc {
    pub entries: Vec<PropertiesEntry>,
    pub newline: String,
    pub trailing_newline: bool,
}

#[derive(Debug)]
pub struct PropertiesParsed {
    pub value: ConfigValue,
    pub doc: PropertiesDoc,
}

fn line_ranges(text: &str) -> Vec<(usize, usize, usize)> {
    // (content_start, content_end, next_start)
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let start = index;
        let mut end = index;
        while end < bytes.len() && bytes[end] != b'\n' {
            end += 1;
        }
        let next = if end < bytes.len() { end + 1 } else { end };
        let content_end = if end > start && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        lines.push((start, content_end, next));
        index = next;
    }
    lines
}

fn trailing_backslashes(text: &str) -> usize {
    text.chars().rev().take_while(|ch| *ch == '\\').count()
}

fn decode_escapes(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(next) = chars.next() else {
            out.push('\\');
            break;
        };
        match next {
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            'f' => out.push('\u{0c}'),
            'u' => {
                let mut hex = String::new();
                for _ in 0..4 {
                    if let Some(digit) = chars.next() {
                        hex.push(digit);
                    }
                }
                if hex.len() == 4 {
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                            continue;
                        }
                    }
                }
                out.push_str("\\u");
                out.push_str(&hex);
            }
            other => out.push(other),
        }
    }
    out
}

fn encode_key(key: &str, latin1: bool) -> String {
    let mut out = String::new();
    for (index, ch) in key.chars().enumerate() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ' ' | ':' | '=' | '#' | '!' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0c}' => out.push_str("\\f"),
            ch if latin1 && (ch as u32) > 0xFF => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
        let _ = index;
    }
    out
}

fn encode_value(value: &str, latin1: bool) -> String {
    let mut out = String::new();
    for (index, ch) in value.chars().enumerate() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0c}' => out.push_str("\\f"),
            ' ' if index == 0 => out.push_str("\\ "),
            ch if latin1 && (ch as u32) > 0xFF => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

fn find_key_end(line: &str) -> (usize, usize) {
    // 返回 (key_end, after_separator_value_start) 的相对字节下标；仅处理单行。
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | 0x0c) {
        index += 1;
    }
    let key_start = index;
    let mut key_end = bytes.len();
    let mut escaped = false;
    let mut pos = index;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if escaped {
            escaped = false;
            pos += 1;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            pos += 1;
            continue;
        }
        if matches!(byte, b'=' | b':') || matches!(byte, b' ' | b'\t' | 0x0c) {
            key_end = pos;
            break;
        }
        pos += 1;
    }
    (key_start, key_end)
}

fn key_and_value_after_separator(line: &str, key_end: usize) -> (bool, usize) {
    let bytes = line.as_bytes();
    let mut pos = key_end;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | 0x0c) {
        pos += 1;
    }
    let has_separator = matches!(bytes.get(pos), Some(b'=' | b':'));
    if has_separator {
        pos += 1;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | 0x0c) {
            pos += 1;
        }
    }
    (has_separator, pos)
}

/// 解析 Properties 文本（不读取文件）；`encoding` 仅用于写回转义策略（Latin-1 标记在 service 传入）。
pub fn parse_document(text: &str, _limits: &Limits) -> ConfigResult<PropertiesParsed> {
    let lines = line_ranges(text);
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned();
    let trailing_newline = text.ends_with('\n');
    let mut entries: Vec<PropertiesEntry> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let (start, content_end, _next) = lines[index];
        let content = &text[start..content_end];
        let trimmed = content.trim_start_matches([' ', '\t', '\u{0c}']);
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            index += 1;
            continue;
        }
        let (key_start, key_end) = find_key_end(content);
        if key_end == key_start {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigParseError,
                format!("Properties 行缺少键（字节 {start}）"),
            ));
        }
        let key_raw = &content[key_start..key_end];
        let key = decode_escapes(key_raw);
        let (has_separator, value_local_start) = key_and_value_after_separator(content, key_end);
        // 收集续行：值末尾（当前逻辑行）奇数个反斜杠则继续。
        let mut logical_end_line = index;
        let mut value_end = content_end;
        let mut segments: Vec<(usize, usize)> = Vec::new();
        // 无论是否有显式 `=`/`:`，键后的空白都是分隔符；值从空白之后开始。
        let first_value_start = start + value_local_start;
        // 当前行值部分（若没有分隔符，从 key_end 之后开始；保留前导空白由原样处理）
        let mut current_start = first_value_start;
        let mut current_end = content_end;
        loop {
            let raw_piece = &text[current_start..current_end];
            let continuation = trailing_backslashes(raw_piece) % 2 == 1;
            segments.push((current_start, current_end));
            if continuation && logical_end_line + 1 < lines.len() {
                let next_index = logical_end_line + 1;
                let (next_start, next_end, _) = lines[next_index];
                // 下一行跳过前导空白；若整行为空白仍作为续行内容
                let next_content = &text[next_start..next_end];
                let leading = next_content
                    .char_indices()
                    .find(|(_, ch)| !matches!(ch, ' ' | '\t' | '\u{0c}'))
                    .map(|(offset, _)| offset)
                    .unwrap_or(next_content.len());
                logical_end_line = next_index;
                current_start = next_start + leading;
                current_end = next_end;
                value_end = next_end;
                continue;
            }
            value_end = current_end;
            break;
        }
        // 组装逻辑值（去掉续行反斜杠/换行/下一行前导空白）。
        let mut raw_logical = String::new();
        for (segment_index, (seg_start, seg_end)) in segments.iter().enumerate() {
            let mut piece = &text[*seg_start..*seg_end];
            if segment_index + 1 < segments.len() {
                if piece.ends_with('\\') {
                    piece = &piece[..piece.len() - 1];
                }
            }
            raw_logical.push_str(piece);
        }
        let value = decode_escapes(&raw_logical);
        let last_line = lines[logical_end_line];
        let line_span = Span::new(start, last_line.2);
        entries.push(PropertiesEntry {
            key: key.clone(),
            key_span: Span::new(start + key_start, start + key_end),
            value_span: Span::new(
                if has_separator {
                    first_value_start
                } else {
                    start + key_end
                },
                value_end,
            ),
            has_separator,
            line_span,
            raw_value: value.clone(),
        });
        index = logical_end_line + 1;
    }
    // 构建扁平 Map（last-wins；位置按首次出现）。
    let mut map: Vec<(String, ConfigValue)> = Vec::new();
    for entry in &entries {
        let value = ConfigValue::Str(entry.raw_value.clone());
        if let Some((_, existing)) = map.iter_mut().find(|(key, _)| key == &entry.key) {
            *existing = value;
        } else {
            map.push((entry.key.clone(), value));
        }
    }
    Ok(PropertiesParsed {
        value: ConfigValue::Map(map),
        doc: PropertiesDoc {
            entries,
            newline,
            trailing_newline,
        },
    })
}

fn line_indent_of(text: &str, position: usize) -> String {
    let start = text[..position].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prefix = &text[start..position];
    prefix.to_owned()
}

pub struct PropertiesProvider;

impl ConfigProvider for PropertiesProvider {
    fn format(&self) -> ConfigFormat {
        ConfigFormat::Properties
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            preserve_comments: true,
            preserve_formatting: true,
            preserve_order: true,
            structural_edits: true,
            canonical_rewrite: true,
        }
    }

    fn load(
        &self,
        _source: &ConfigSource,
        text: &str,
        encoding: TextEncoding,
        limits: &Limits,
    ) -> ConfigResult<ConfigDocument> {
        let parsed = parse_document(text, limits)?;
        let style = TextStyle {
            indent: String::new(),
            newline: parsed.doc.newline.clone(),
            pretty: true,
        };
        Ok(ConfigDocument::new(
            ConfigFormat::Properties,
            parsed.value,
            text.to_owned(),
            encoding,
            style,
            SyntaxTree::Properties(parsed.doc),
        ))
    }

    fn apply_edits(
        &self,
        doc: &ConfigDocument,
        edits: &[ConfigEdit],
        policy: RewritePolicy,
        limits: &Limits,
    ) -> ConfigResult<EditOutcome> {
        let SyntaxTree::Properties(properties) = &doc.syntax else {
            return Err(ConfigError::internal(
                "Properties Provider 收到非 Properties 文档",
            ));
        };
        let latin1 = matches!(doc.encoding, TextEncoding::Latin1);
        let newline = properties.newline.clone();
        let mut text = doc.original.clone();
        let mut canonical = false;
        let mut warnings = Vec::new();
        for edit in edits {
            let parsed = parse_document(&text, limits)?;
            let doc_cur = &parsed.doc;
            match edit {
                ConfigEdit::SetDocument { value } => {
                    if policy != RewritePolicy::Canonical {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigUnsupportedEdit,
                            "整文档替换需要显式 rewrite=canonical（会丢失 Properties 注释与顺序）",
                        ));
                    }
                    let ConfigValue::Map(entries) = value else {
                        return Err(ConfigError::invalid_argument(
                            "Properties 根文档必须是键值映射",
                        ));
                    };
                    let mut rendered = String::new();
                    for (key, value) in entries {
                        let text_value = properties_scalar(value)?;
                        rendered.push_str(&encode_key(key, latin1));
                        rendered.push('=');
                        rendered.push_str(&encode_value(&text_value, latin1));
                        rendered.push_str(&newline);
                    }
                    text = rendered;
                    canonical = true;
                }
                ConfigEdit::Set { path, value } => {
                    let key = path.raw().to_owned();
                    if key.is_empty() {
                        return Err(ConfigError::invalid_argument(
                            "Properties 设置需要具体键（不支持根路径）",
                        ));
                    }
                    let text_value = properties_scalar(value)?;
                    let encoded = encode_value(&text_value, latin1);
                    let Some(entry) = doc_cur.entries.iter().rev().find(|entry| entry.key == key)
                    else {
                        // 追加新行
                        let encoded_key = encode_key(&key, latin1);
                        if text.is_empty() {
                            text = format!("{encoded_key}={encoded}{newline}");
                        } else {
                            if !text.ends_with('\n') && !text.ends_with('\r') {
                                text.push_str(&newline);
                            }
                            text.push_str(&format!("{encoded_key}={encoded}{newline}"));
                        }
                        continue;
                    };
                    let replacement = if entry.has_separator {
                        encoded.clone()
                    } else {
                        format!("={encoded}")
                    };
                    let mut new_text = String::with_capacity(text.len() + replacement.len());
                    new_text.push_str(&text[..entry.value_span.start]);
                    new_text.push_str(&replacement);
                    new_text.push_str(&text[entry.value_span.end..]);
                    text = new_text;
                }
                ConfigEdit::Delete { path } => {
                    let key = path.raw().to_owned();
                    if key.is_empty() {
                        return Err(ConfigError::invalid_argument(
                            "Properties 删除需要具体键（不支持根路径）",
                        ));
                    }
                    let mut ranges: Vec<Span> = doc_cur
                        .entries
                        .iter()
                        .filter(|entry| entry.key == key)
                        .map(|entry| entry.line_span)
                        .collect();
                    if ranges.is_empty() {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigPathForbidden,
                            format!("键不存在：{key}"),
                        ));
                    }
                    ranges.sort_by_key(|span| span.start);
                    let mut new_text = String::with_capacity(text.len());
                    let mut cursor = 0usize;
                    for range in ranges {
                        new_text.push_str(&text[cursor..range.start]);
                        cursor = range.end;
                    }
                    new_text.push_str(&text[cursor..]);
                    text = new_text;
                }
            }
            parse_document(&text, limits).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigParseError,
                    format!("编辑后 Properties 重新解析失败：{}", error.message),
                )
            })?;
        }
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "编辑后的 Properties 超过文件大小上限",
            ));
        }
        if canonical {
            warnings.push(crate::document::ConfigWarning::new(
                "canonical_rewrite",
                "Canonical 重写：Properties 注释与原有顺序按当前映射重新生成",
            ));
        }
        let _ = line_indent_of(&doc.original, 0);
        Ok(EditOutcome {
            text,
            canonical,
            warnings,
        })
    }

    fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String> {
        let ConfigValue::Map(entries) = value else {
            return Err(ConfigError::invalid_argument(
                "Properties 根文档必须是键值映射",
            ));
        };
        let mut rendered = String::new();
        for (key, value) in entries {
            rendered.push_str(&encode_key(key, false));
            rendered.push('=');
            rendered.push_str(&encode_value(&properties_scalar(value)?, false));
            rendered.push('\n');
        }
        if rendered.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "序列化后的 Properties 超过文件大小上限",
            ));
        }
        Ok(rendered)
    }
}

fn properties_scalar(value: &ConfigValue) -> ConfigResult<String> {
    match value {
        ConfigValue::Str(text) => Ok(text.clone()),
        ConfigValue::Int(number) => Ok(number.to_string()),
        ConfigValue::Float(number) if number.is_finite() => Ok(number.to_string()),
        ConfigValue::Bool(flag) => Ok(flag.to_string()),
        ConfigValue::Null => Ok(String::new()),
        ConfigValue::Float(_) => Err(ConfigError::invalid_argument(
            "Properties 不支持非有限浮点数",
        )),
        ConfigValue::List(_) | ConfigValue::Map(_) => Err(ConfigError::invalid_argument(
            "Properties 不支持对象/数组值（键值空间为扁平字符串）",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::ConfigPath;
    use std::sync::Arc;

    fn limits() -> Limits {
        Limits::default()
    }

    fn load(text: &str) -> ConfigDocument {
        PropertiesProvider
            .load(
                &ConfigSource::Virtual {
                    provider: "test".to_owned(),
                },
                text,
                TextEncoding::Utf8,
                &limits(),
            )
            .unwrap()
    }

    fn apply(text: &str, edits: &[ConfigEdit]) -> String {
        let doc = load(text);
        PropertiesProvider
            .apply_edits(&doc, edits, RewritePolicy::PreserveOnly, &limits())
            .unwrap()
            .text
    }

    #[test]
    fn parse_comments_order_escapes_and_continuations() {
        let text = "# comment\nmotd=Hello\\ World\nview-distance = 10\n! bang\nempty=\nmulti=line1\\\n  line2\ncolon:value\nspaced value\n";
        let parsed = parse_document(text, &limits()).unwrap();
        let ConfigValue::Map(entries) = parsed.value else {
            panic!("expected map");
        };
        let get = |key: &str| {
            entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            get("motd"),
            Some(ConfigValue::Str("Hello World".to_owned()))
        );
        assert_eq!(
            get("view-distance"),
            Some(ConfigValue::Str("10".to_owned()))
        );
        assert_eq!(
            get("multi"),
            Some(ConfigValue::Str("line1line2".to_owned()))
        );
        assert_eq!(get("colon"), Some(ConfigValue::Str("value".to_owned())));
        assert_eq!(get("spaced"), Some(ConfigValue::Str("value".to_owned())));
        assert_eq!(get("empty"), Some(ConfigValue::Str(String::new())));
        assert_eq!(parsed.doc.entries.len(), 6);
    }

    #[test]
    fn set_existing_and_add_preserve_comments_and_order() {
        let text = "# top\nmotd=Hello\nview-distance=10\n# tail\n";
        let set = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::literal("view-distance"),
                value: ConfigValue::Int(12),
            }],
        );
        assert_eq!(set, "# top\nmotd=Hello\nview-distance=12\n# tail\n");
        let added = apply(
            &set,
            &[ConfigEdit::Set {
                path: ConfigPath::literal("new-key"),
                value: ConfigValue::Str("new value".to_owned()),
            }],
        );
        assert_eq!(
            added,
            "# top\nmotd=Hello\nview-distance=12\n# tail\nnew-key=new value\n"
        );
        // 空格分隔（无分隔符）写成 = 形式
        let spaced = apply(
            "spaced value\n",
            &[ConfigEdit::Set {
                path: ConfigPath::literal("spaced"),
                value: ConfigValue::Str("other".to_owned()),
            }],
        );
        assert_eq!(spaced, "spaced=other\n");
    }

    #[test]
    fn delete_and_canonical_rewrite() {
        let text = "# c\na=1\nb=2\nc=3\n";
        let deleted = apply(
            text,
            &[ConfigEdit::Delete {
                path: ConfigPath::literal("b"),
            }],
        );
        assert_eq!(deleted, "# c\na=1\nc=3\n");
        let doc = load(text);
        let value = ConfigValue::Map(vec![
            ("x".to_owned(), ConfigValue::Str("1".to_owned())),
            ("y".to_owned(), ConfigValue::Str("two words".to_owned())),
        ]);
        let err = PropertiesProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument {
                    value: value.clone(),
                }],
                RewritePolicy::PreserveOnly,
                &limits(),
            )
            .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigUnsupportedEdit);
        let outcome = PropertiesProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument { value }],
                RewritePolicy::Canonical,
                &limits(),
            )
            .unwrap();
        assert!(outcome.canonical);
        assert_eq!(outcome.text, "x=1\ny=two words\n");
        assert!(outcome
            .warnings
            .iter()
            .any(|w| w.code == "canonical_rewrite"));
    }

    #[test]
    fn latin1_writes_escape_unicode() {
        let doc = ConfigDocument::new(
            ConfigFormat::Properties,
            ConfigValue::Map(vec![("a".to_owned(), ConfigValue::Str("中文".to_owned()))]),
            "a=1\n".to_owned(),
            TextEncoding::Latin1,
            TextStyle::default(),
            SyntaxTree::Properties(parse_document("a=1\n", &limits()).unwrap().doc),
        );
        let outcome = PropertiesProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::Set {
                    path: ConfigPath::literal("a"),
                    value: ConfigValue::Str("中文".to_owned()),
                }],
                RewritePolicy::PreserveOnly,
                &limits(),
            )
            .unwrap();
        assert_eq!(outcome.text, "a=\\u4e2d\\u6587\n");
    }

    #[test]
    fn duplicate_keys_last_wins_and_delete_removes_all() {
        let text = "a=1\nb=2\na=3\n";
        let parsed = parse_document(text, &limits()).unwrap();
        let ConfigValue::Map(entries) = &parsed.value else {
            panic!();
        };
        assert_eq!(
            entries
                .iter()
                .find(|(k, _)| k == "a")
                .map(|(_, v)| v.clone()),
            Some(ConfigValue::Str("3".to_owned()))
        );
        let set = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::literal("a"),
                value: ConfigValue::Str("9".to_owned()),
            }],
        );
        assert_eq!(set, "a=1\nb=2\na=9\n");
        let deleted = apply(
            text,
            &[ConfigEdit::Delete {
                path: ConfigPath::literal("a"),
            }],
        );
        assert_eq!(deleted, "b=2\n");
        let _ = Arc::new(1);
    }
}
