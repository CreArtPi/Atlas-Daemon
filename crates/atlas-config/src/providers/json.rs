//! JSON Provider：严格 JSON 解析（带 span） + 保留顺序/缩进/空白的最小编辑。
//!
//! - 无注释（JSON 语法本身不支持）；保留对象键顺序、缩进风格、换行与未改区域；
//! - 支持对象键新增/替换/删除、数组元素替换/追加/删除、整文档 canonical 重写；
//! - 解析失败不产生可写结果；重复键/注释/尾逗号/NaN/深嵌套按 `CONFIG_PARSE_ERROR` 拒绝；
//! - `PreserveOnly` 下整文档替换返回 `CONFIG_UNSUPPORTED_EDIT`（需显式 `Canonical`）。

use atlas_core::config::ConfigValue;

use crate::document::{
    ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, EditOutcome, ProviderCapabilities,
    RewritePolicy, Span, SyntaxTree, TextEncoding, TextStyle,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::json::{render_json_value, render_string};
use crate::provider::{ConfigProvider, Limits};
use crate::value::PathSegment;

/// JSON 语法节点。
#[derive(Debug, Clone)]
pub struct JsonNode {
    pub kind: JsonKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum JsonKind {
    Scalar(ConfigValue),
    Object(Vec<JsonEntry>),
    Array(Vec<JsonNode>),
}

#[derive(Debug, Clone)]
pub struct JsonEntry {
    pub key: String,
    pub value: JsonNode,
    /// 从键起点到值终点（不含前后空白/逗号）。
    pub span: Span,
}

/// 解析后的 JSON 语法树 + 风格。
#[derive(Debug, Clone)]
pub struct JsonDoc {
    pub root: JsonNode,
    pub style: TextStyle,
}

#[derive(Debug)]
pub struct JsonParsed {
    pub value: ConfigValue,
    pub doc: JsonDoc,
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    items: usize,
    limits: &'a Limits,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, limits: &'a Limits) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
            depth: 0,
            items: 0,
            limits,
        }
    }

    fn err(&self, message: impl Into<String>) -> ConfigError {
        ConfigError::new(
            ConfigErrorCode::ConfigParseError,
            format!("JSON 解析错误（字节 {}）：{}", self.pos, message.into()),
        )
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) {
        self.pos += 1;
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.peek() {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn count_item(&mut self) -> ConfigResult<()> {
        self.items += 1;
        if self.items > self.limits.max_items {
            return Err(self.err("条目数超过上限"));
        }
        Ok(())
    }

    fn parse_value(&mut self) -> ConfigResult<JsonNode> {
        self.skip_ws();
        let start = self.pos;
        let Some(byte) = self.peek() else {
            return Err(self.err("意外结束"));
        };
        match byte {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                let text = self.parse_string()?;
                self.count_item()?;
                Ok(JsonNode {
                    kind: JsonKind::Scalar(ConfigValue::Str(text)),
                    span: Span::new(start, self.pos),
                })
            }
            b't' => {
                self.expect_literal("true")?;
                self.count_item()?;
                Ok(JsonNode {
                    kind: JsonKind::Scalar(ConfigValue::Bool(true)),
                    span: Span::new(start, self.pos),
                })
            }
            b'f' => {
                self.expect_literal("false")?;
                self.count_item()?;
                Ok(JsonNode {
                    kind: JsonKind::Scalar(ConfigValue::Bool(false)),
                    span: Span::new(start, self.pos),
                })
            }
            b'n' => {
                self.expect_literal("null")?;
                self.count_item()?;
                Ok(JsonNode {
                    kind: JsonKind::Scalar(ConfigValue::Null),
                    span: Span::new(start, self.pos),
                })
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(self.err(format!("非法字符 `{}`", other as char))),
        }
    }

    fn expect_literal(&mut self, literal: &str) -> ConfigResult<()> {
        if self.text[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.err(format!("期望 `{literal}`")))
        }
    }

    fn parse_string(&mut self) -> ConfigResult<String> {
        if self.peek() != Some(b'"') {
            return Err(self.err("期望字符串"));
        }
        self.bump();
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.err("字符串未闭合"));
            };
            match byte {
                b'"' => {
                    self.bump();
                    return Ok(out);
                }
                b'\\' => {
                    self.bump();
                    let Some(escape) = self.peek() else {
                        return Err(self.err("转义不完整"));
                    };
                    self.bump();
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&unit) {
                                // 高代理：必须跟低代理
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(self.err("孤立的高代理项"));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(self.err("非法低代理项"));
                                }
                                let code = 0x10000
                                    + (((unit as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                let ch = char::from_u32(code)
                                    .ok_or_else(|| self.err("非法 Unicode 码点"))?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&unit) {
                                return Err(self.err("孤立的低代理项"));
                            } else {
                                let ch = char::from_u32(unit as u32)
                                    .ok_or_else(|| self.err("非法 Unicode 码点"))?;
                                out.push(ch);
                            }
                        }
                        other => return Err(self.err(format!("非法转义 `\\{}`", other as char))),
                    }
                }
                0x00..=0x1F => return Err(self.err("字符串含未转义控制字符")),
                _ => {
                    let ch = self.text[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.err("字符串解码失败"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> ConfigResult<u16> {
        if self.pos + 4 > self.bytes.len() {
            return Err(self.err("\\u 转义不完整"));
        }
        let hex = &self.text[self.pos..self.pos + 4];
        let value = u16::from_str_radix(hex, 16).map_err(|_| self.err("\\u 转义非十六进制"))?;
        self.pos += 4;
        Ok(value)
    }

    fn parse_number(&mut self) -> ConfigResult<JsonNode> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.bump();
        }
        match self.peek() {
            Some(b'0') => {
                self.bump();
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("数字不允许前导零"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.bump();
                }
            }
            _ => return Err(self.err("非法数字")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.bump();
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("小数点后缺少数字"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("指数缺少数字"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        let raw = &self.text[start..self.pos];
        self.count_item()?;
        let value = if is_float {
            let number: f64 = raw.parse().map_err(|_| self.err("浮点数非法"))?;
            if !number.is_finite() {
                return Err(self.err("数字溢出"));
            }
            ConfigValue::Float(number)
        } else {
            match raw.parse::<i64>() {
                Ok(number) => ConfigValue::Int(number),
                Err(_) => {
                    let number: f64 = raw.parse().map_err(|_| self.err("整数溢出"))?;
                    ConfigValue::Float(number)
                }
            }
        };
        Ok(JsonNode {
            kind: JsonKind::Scalar(value),
            span: Span::new(start, self.pos),
        })
    }

    fn parse_object(&mut self) -> ConfigResult<JsonNode> {
        self.depth += 1;
        if self.depth > self.limits.max_depth {
            return Err(self.err("嵌套深度超过上限"));
        }
        let start = self.pos;
        self.bump(); // {
        self.skip_ws();
        let mut entries: Vec<JsonEntry> = Vec::new();
        if self.peek() == Some(b'}') {
            self.bump();
            self.depth -= 1;
            return Ok(JsonNode {
                kind: JsonKind::Object(entries),
                span: Span::new(start, self.pos),
            });
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("期望对象键字符串"));
            }
            let key_start = self.pos;
            let key = self.parse_string()?;
            if entries.iter().any(|entry| entry.key == key) {
                return Err(self.err(format!("重复键 `{key}`")));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("期望 `:`"));
            }
            self.bump();
            self.skip_ws();
            let value = self.parse_value()?;
            let entry_end = value.span.end;
            entries.push(JsonEntry {
                key,
                value,
                span: Span::new(key_start, entry_end),
            });
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err(self.err("不允许尾逗号"));
                    }
                }
                Some(b'}') => {
                    self.bump();
                    break;
                }
                _ => return Err(self.err("期望 `,` 或 `}`")),
            }
        }
        self.depth -= 1;
        Ok(JsonNode {
            kind: JsonKind::Object(entries),
            span: Span::new(start, self.pos),
        })
    }

    fn parse_array(&mut self) -> ConfigResult<JsonNode> {
        self.depth += 1;
        if self.depth > self.limits.max_depth {
            return Err(self.err("嵌套深度超过上限"));
        }
        let start = self.pos;
        self.bump(); // [
        self.skip_ws();
        let mut items: Vec<JsonNode> = Vec::new();
        if self.peek() == Some(b']') {
            self.bump();
            self.depth -= 1;
            return Ok(JsonNode {
                kind: JsonKind::Array(items),
                span: Span::new(start, self.pos),
            });
        }
        loop {
            self.skip_ws();
            let value = self.parse_value()?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        return Err(self.err("不允许尾逗号"));
                    }
                }
                Some(b']') => {
                    self.bump();
                    break;
                }
                _ => return Err(self.err("期望 `,` 或 `]`")),
            }
        }
        self.depth -= 1;
        Ok(JsonNode {
            kind: JsonKind::Array(items),
            span: Span::new(start, self.pos),
        })
    }
}

fn node_to_value(node: &JsonNode) -> ConfigValue {
    match &node.kind {
        JsonKind::Scalar(value) => value.clone(),
        JsonKind::Object(entries) => ConfigValue::Map(
            entries
                .iter()
                .map(|entry| (entry.key.clone(), node_to_value(&entry.value)))
                .collect(),
        ),
        JsonKind::Array(items) => ConfigValue::List(items.iter().map(node_to_value).collect()),
    }
}

fn detect_style(text: &str) -> TextStyle {
    let core = text.trim();
    let pretty = core.contains('\n');
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned();
    let mut indent = "  ".to_owned();
    if pretty {
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('}') || trimmed.starts_with(']') {
                continue;
            }
            let prefix = &line[..line.len() - trimmed.len()];
            if prefix.is_empty() {
                continue;
            }
            if prefix.chars().all(|ch| ch == ' ' || ch == '\t') {
                indent = prefix.to_owned();
                break;
            }
        }
    }
    TextStyle {
        indent,
        newline,
        pretty,
    }
}

/// 解析 JSON 文档（带 span/风格）；不读取文件。
pub fn parse_document(text: &str, limits: &Limits) -> ConfigResult<JsonParsed> {
    if text.len() > limits.max_file_bytes {
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigValueTooLarge,
            format!(
                "JSON 文件 {} 字节超过上限 {} 字节",
                text.len(),
                limits.max_file_bytes
            ),
        ));
    }
    let mut parser = Parser::new(text, limits);
    let root = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(parser.err("根值之后存在多余内容"));
    }
    let value = node_to_value(&root);
    let style = detect_style(text);
    Ok(JsonParsed {
        value,
        doc: JsonDoc { root, style },
    })
}

pub struct JsonProvider;

impl ConfigProvider for JsonProvider {
    fn format(&self) -> ConfigFormat {
        ConfigFormat::Json
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            preserve_comments: false,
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
        if !matches!(encoding, TextEncoding::Utf8 | TextEncoding::Utf8Bom) {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFormatUnsupported,
                "JSON 仅支持 UTF-8 编码",
            ));
        }
        let parsed = parse_document(text, limits)?;
        let style = parsed.doc.style.clone();
        let mut doc = ConfigDocument::new(
            ConfigFormat::Json,
            parsed.value,
            text.to_owned(),
            encoding,
            style,
            SyntaxTree::Json(parsed.doc),
        );
        doc.warnings.push(crate::document::ConfigWarning::new(
            "comments_not_supported",
            "JSON 格式不支持注释；仅保留键顺序、缩进与未改区域",
        ));
        Ok(doc)
    }

    fn apply_edits(
        &self,
        doc: &ConfigDocument,
        edits: &[ConfigEdit],
        policy: RewritePolicy,
        limits: &Limits,
    ) -> ConfigResult<EditOutcome> {
        if !matches!(doc.syntax, SyntaxTree::Json(_)) {
            return Err(ConfigError::internal("JSON Provider 收到非 JSON 文档"));
        }
        let mut text = doc.original.clone();
        let mut canonical = false;
        let mut warnings = Vec::new();
        for edit in edits {
            let current = parse_document(&text, limits)?;
            let (new_text, used_canonical) =
                apply_one(&text, &current.value, &current.doc, edit, policy)?;
            if new_text.len() > limits.max_file_bytes {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigValueTooLarge,
                    format!(
                        "编辑后 JSON {} 字节超过上限 {} 字节",
                        new_text.len(),
                        limits.max_file_bytes
                    ),
                ));
            }
            parse_document(&new_text, limits).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigParseError,
                    format!("编辑后 JSON 重新解析失败：{}", error.message),
                )
            })?;
            text = new_text;
            canonical |= used_canonical;
        }
        if canonical {
            warnings.push(crate::document::ConfigWarning::new(
                "canonical_rewrite",
                "Canonical 重写：JSON 键顺序保留，缩进/空白按当前风格重新生成",
            ));
        }
        Ok(EditOutcome {
            text,
            canonical,
            warnings,
        })
    }

    fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String> {
        let mut text = crate::json::to_json_pretty(value);
        text.push('\n');
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "序列化后的 JSON 超过文件大小上限",
            ));
        }
        Ok(text)
    }
}

fn line_indent(text: &str, pos: usize) -> String {
    let start = text[..pos].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let prefix = &text[start..pos];
    if prefix.chars().all(|ch| ch == ' ' || ch == '\t') {
        prefix.to_owned()
    } else {
        String::new()
    }
}

fn replace(text: &str, span: Span, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() - span.len() + replacement.len());
    out.push_str(&text[..span.start]);
    out.push_str(replacement);
    out.push_str(&text[span.end..]);
    out
}

fn path_error(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigPathForbidden, message)
}

fn apply_one(
    text: &str,
    value: &ConfigValue,
    doc: &JsonDoc,
    edit: &ConfigEdit,
    policy: RewritePolicy,
) -> ConfigResult<(String, bool)> {
    match edit {
        ConfigEdit::SetDocument { value: new_value } => {
            if policy != RewritePolicy::Canonical {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnsupportedEdit,
                    "整文档替换需要显式 rewrite=canonical（可能改变缩进/空白）",
                ));
            }
            let style = if doc.style.pretty {
                doc.style.clone()
            } else {
                TextStyle {
                    indent: doc.style.indent.clone(),
                    newline: doc.style.newline.clone(),
                    pretty: true,
                }
            };
            let mut rendered = render_json_value(new_value, &style, "");
            if text.ends_with('\n') || style.pretty {
                rendered.push_str(&style.newline);
            }
            Ok((rendered, true))
        }
        ConfigEdit::Set {
            path,
            value: new_value,
        } => {
            let new_text = apply_at(
                text,
                &doc.root,
                path.segments(),
                &EditOp::Set(new_value),
                &doc.style,
            )?;
            Ok((new_text, false))
        }
        ConfigEdit::Delete { path } => {
            let new_text = apply_at(
                text,
                &doc.root,
                path.segments(),
                &EditOp::Delete,
                &doc.style,
            )?;
            Ok((new_text, false))
        }
    }
}

enum EditOp<'a> {
    Set(&'a ConfigValue),
    Delete,
}

fn build_nested(segments: &[PathSegment], value: &ConfigValue) -> ConfigResult<ConfigValue> {
    match segments.split_first() {
        None => Ok(value.clone()),
        Some((PathSegment::Key(key), rest)) => Ok(ConfigValue::Map(vec![(
            key.clone(),
            build_nested(rest, value)?,
        )])),
        Some((PathSegment::Index(0), rest)) => {
            Ok(ConfigValue::List(vec![build_nested(rest, value)?]))
        }
        Some((PathSegment::Index(index), _)) => Err(ConfigError::invalid_argument(format!(
            "新建数组仅支持下标 0（收到 [{index}]）"
        ))),
    }
}

fn apply_at(
    text: &str,
    node: &JsonNode,
    segments: &[PathSegment],
    edit: &EditOp<'_>,
    style: &TextStyle,
) -> ConfigResult<String> {
    if segments.is_empty() {
        return match edit {
            EditOp::Set(value) => {
                let base = line_indent(text, node.span.start);
                Ok(replace(
                    text,
                    node.span,
                    &render_json_value(value, style, &base),
                ))
            }
            EditOp::Delete => Err(ConfigError::invalid_argument(
                "不能删除根文档（请使用 apply/SetDocument）",
            )),
        };
    }
    match (&node.kind, &segments[0]) {
        (JsonKind::Object(entries), PathSegment::Key(key)) => {
            if segments.len() == 1 {
                match edit {
                    EditOp::Set(value) => {
                        if let Some(entry) = entries.iter().find(|entry| entry.key == *key) {
                            let base = line_indent(text, entry.span.start);
                            Ok(replace(
                                text,
                                entry.value.span,
                                &render_json_value(value, style, &base),
                            ))
                        } else {
                            Ok(insert_object_entry(
                                text, node.span, entries, key, value, style,
                            ))
                        }
                    }
                    EditOp::Delete => {
                        if let Some(position) = entries.iter().position(|entry| entry.key == *key) {
                            Ok(delete_object_entry(text, node.span, entries, position))
                        } else {
                            Err(path_error(format!("键不存在：{key}")))
                        }
                    }
                }
            } else if let Some(entry) = entries.iter().find(|entry| entry.key == *key) {
                apply_at(text, &entry.value, &segments[1..], edit, style)
            } else {
                match edit {
                    EditOp::Set(value) => {
                        let nested = build_nested(&segments[1..], value)?;
                        Ok(insert_object_entry(
                            text, node.span, entries, key, &nested, style,
                        ))
                    }
                    EditOp::Delete => Err(path_error(format!("路径不存在：{key}"))),
                }
            }
        }
        (JsonKind::Array(items), PathSegment::Index(index)) => {
            if *index > items.len() {
                return Err(ConfigError::invalid_argument(format!(
                    "数组下标越界：{index}（长度 {}）",
                    items.len()
                )));
            }
            if segments.len() == 1 {
                match edit {
                    EditOp::Set(value) => {
                        if *index < items.len() {
                            let base = line_indent(text, items[*index].span.start);
                            Ok(replace(
                                text,
                                items[*index].span,
                                &render_json_value(value, style, &base),
                            ))
                        } else {
                            Ok(append_array_item(text, node.span, items, value, style))
                        }
                    }
                    EditOp::Delete => {
                        if *index < items.len() {
                            Ok(delete_array_item(text, node.span, items, *index))
                        } else {
                            Err(path_error(format!("数组下标不存在：{index}")))
                        }
                    }
                }
            } else if *index < items.len() {
                apply_at(text, &items[*index], &segments[1..], edit, style)
            } else {
                Err(path_error(format!("数组下标不存在：{index}")))
            }
        }
        _ => Err(ConfigError::invalid_argument("路径与 JSON 结构不匹配")),
    }
}

fn object_multiline(text: &str, span: Span) -> bool {
    text.get(span.start..span.end)
        .map(|slice| slice.contains('\n'))
        .unwrap_or(false)
}

fn insert_object_entry(
    text: &str,
    obj_span: Span,
    entries: &[JsonEntry],
    key: &str,
    value: &ConfigValue,
    style: &TextStyle,
) -> String {
    let obj_indent = line_indent(text, obj_span.start);
    let pretty = style.pretty && (entries.is_empty() || object_multiline(text, obj_span));
    let newline = &style.newline;
    if entries.is_empty() {
        if pretty {
            let key_indent = format!("{obj_indent}{}", style.indent);
            let rendered = render_json_value(value, style, &key_indent);
            let inner = format!(
                "{newline}{key_indent}{}: {rendered}{newline}{obj_indent}",
                render_string(key)
            );
            replace(
                text,
                Span::new(obj_span.start + 1, obj_span.end - 1),
                &inner,
            )
        } else {
            let inner = format!(
                "{}: {}",
                render_string(key),
                render_json_value(value, style, "")
            );
            replace(
                text,
                Span::new(obj_span.start + 1, obj_span.end - 1),
                &inner,
            )
        }
    } else {
        let last = entries.last().expect("non-empty");
        let insert_at = last.value.span.end;
        if pretty {
            let key_indent = line_indent(text, entries[0].span.start);
            let rendered = render_json_value(value, style, &key_indent);
            let insertion = format!(",{newline}{key_indent}{}: {rendered}", render_string(key));
            replace(text, Span::new(insert_at, insert_at), &insertion)
        } else {
            let insertion = format!(
                ",{}: {}",
                render_string(key),
                render_json_value(value, style, "")
            );
            replace(text, Span::new(insert_at, insert_at), &insertion)
        }
    }
}

fn delete_object_entry(
    text: &str,
    obj_span: Span,
    entries: &[JsonEntry],
    position: usize,
) -> String {
    if entries.len() == 1 {
        return replace(text, Span::new(obj_span.start + 1, obj_span.end - 1), "");
    }
    if position + 1 < entries.len() {
        replace(
            text,
            Span::new(
                entries[position].span.start,
                entries[position + 1].span.start,
            ),
            "",
        )
    } else {
        let previous = &entries[position - 1];
        replace(
            text,
            Span::new(previous.value.span.end, entries[position].span.end),
            "",
        )
    }
}

fn append_array_item(
    text: &str,
    arr_span: Span,
    items: &[JsonNode],
    value: &ConfigValue,
    style: &TextStyle,
) -> String {
    let arr_indent = line_indent(text, arr_span.start);
    let pretty = style.pretty && (items.is_empty() || object_multiline(text, arr_span));
    let newline = &style.newline;
    if items.is_empty() {
        if pretty {
            let item_indent = format!("{arr_indent}{}", style.indent);
            let rendered = render_json_value(value, style, &item_indent);
            let inner = format!("{newline}{item_indent}{rendered}{newline}{arr_indent}");
            replace(
                text,
                Span::new(arr_span.start + 1, arr_span.end - 1),
                &inner,
            )
        } else {
            let inner = render_json_value(value, style, "");
            replace(
                text,
                Span::new(arr_span.start + 1, arr_span.end - 1),
                &inner,
            )
        }
    } else {
        let last = items.last().expect("non-empty");
        let insert_at = last.span.end;
        if pretty {
            let item_indent = line_indent(text, items[0].span.start);
            let rendered = render_json_value(value, style, &item_indent);
            let insertion = format!(",{newline}{item_indent}{rendered}");
            replace(text, Span::new(insert_at, insert_at), &insertion)
        } else {
            let insertion = format!(",{}", render_json_value(value, style, ""));
            replace(text, Span::new(insert_at, insert_at), &insertion)
        }
    }
}

fn delete_array_item(text: &str, arr_span: Span, items: &[JsonNode], index: usize) -> String {
    if items.len() == 1 {
        return replace(text, Span::new(arr_span.start + 1, arr_span.end - 1), "");
    }
    if index + 1 < items.len() {
        replace(
            text,
            Span::new(items[index].span.start, items[index + 1].span.start),
            "",
        )
    } else {
        let previous = &items[index - 1];
        replace(
            text,
            Span::new(previous.span.end, items[index].span.end),
            "",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::ConfigPath;

    fn limits() -> Limits {
        Limits::default()
    }

    fn load(text: &str) -> ConfigDocument {
        JsonProvider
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
        JsonProvider
            .apply_edits(&doc, edits, RewritePolicy::PreserveOnly, &limits())
            .unwrap()
            .text
    }

    #[test]
    fn parse_and_preserve_format() {
        let text = "{\n  \"a\": 1,\n  \"b\": { \"c\": true }\n}\n";
        let doc = load(text);
        assert_eq!(doc.original, text);
        let mut root = doc.root.clone();
        crate::value::set_value(
            &mut root,
            &ConfigPath::parse("a").unwrap(),
            ConfigValue::Int(2),
            false,
        )
        .unwrap();
        assert_eq!(
            crate::value::get_value(&root, &ConfigPath::parse("b.c").unwrap()),
            Some(&ConfigValue::Bool(true))
        );
        let new_text = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("a").unwrap(),
                value: ConfigValue::Int(2),
            }],
        );
        assert_eq!(new_text, "{\n  \"a\": 2,\n  \"b\": { \"c\": true }\n}\n");
    }

    #[test]
    fn add_and_delete_object_keys_preserve_order_and_indent() {
        let text = "{\n  \"a\": 1,\n  \"b\": 2\n}\n";
        let added = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("c").unwrap(),
                value: ConfigValue::Map(vec![("x".to_owned(), ConfigValue::Int(9))]),
            }],
        );
        assert_eq!(
            added,
            "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": {\n    \"x\": 9\n  }\n}\n"
        );
        let deleted = apply(
            &added,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("b").unwrap(),
            }],
        );
        assert_eq!(
            deleted,
            "{\n  \"a\": 1,\n  \"c\": {\n    \"x\": 9\n  }\n}\n"
        );
        let deleted_last = apply(
            &deleted,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("c").unwrap(),
            }],
        );
        assert_eq!(deleted_last, "{\n  \"a\": 1\n}\n");
        let deleted_only = apply(
            &deleted_last,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("a").unwrap(),
            }],
        );
        assert_eq!(deleted_only, "{}\n");
    }

    #[test]
    fn array_edits_and_compact_json() {
        let text = "{\"items\":[1,2,3],\"name\":\"x\"}";
        let set = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("items[1]").unwrap(),
                value: ConfigValue::Int(20),
            }],
        );
        assert_eq!(set, "{\"items\":[1,20,3],\"name\":\"x\"}");
        let appended = apply(
            &set,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("items[3]").unwrap(),
                value: ConfigValue::Str("four".to_owned()),
            }],
        );
        assert_eq!(appended, "{\"items\":[1,20,3,\"four\"],\"name\":\"x\"}");
        let deleted = apply(
            &appended,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("items[1]").unwrap(),
            }],
        );
        assert_eq!(deleted, "{\"items\":[1,3,\"four\"],\"name\":\"x\"}");
        let deleted_last = apply(
            &deleted,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("items[2]").unwrap(),
            }],
        );
        assert_eq!(deleted_last, "{\"items\":[1,3],\"name\":\"x\"}");
    }

    #[test]
    fn pretty_array_append_keeps_indentation() {
        let text = "{\n  \"ops\": [\n    {\n      \"name\": \"Alice\"\n    }\n  ]\n}\n";
        let appended = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("ops[1]").unwrap(),
                value: ConfigValue::Map(vec![(
                    "name".to_owned(),
                    ConfigValue::Str("Bob".to_owned()),
                )]),
            }],
        );
        assert_eq!(
            appended,
            "{\n  \"ops\": [\n    {\n      \"name\": \"Alice\"\n    },\n    {\n      \"name\": \"Bob\"\n    }\n  ]\n}\n"
        );
    }

    #[test]
    fn set_document_requires_canonical_and_roundtrips() {
        let text = "{\"a\":1}\n";
        let doc = load(text);
        let value = ConfigValue::Map(vec![("b".to_owned(), ConfigValue::Int(2))]);
        let err = JsonProvider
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
        let outcome = JsonProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument { value }],
                RewritePolicy::Canonical,
                &limits(),
            )
            .unwrap();
        assert!(outcome.canonical);
        assert_eq!(outcome.text, "{\n  \"b\": 2\n}\n");
        let reparsed = parse_document(&outcome.text, &limits()).unwrap();
        assert_eq!(
            crate::value::get_value(&reparsed.value, &ConfigPath::parse("b").unwrap()),
            Some(&ConfigValue::Int(2))
        );
    }

    #[test]
    fn invalid_json_is_rejected() {
        for bad in [
            "{",
            "{\"a\":1,}",
            "{\"a\":1,\"a\":2}",
            "[1 2]",
            "{\"a\":\"\\ud800\"}",
            "abc",
        ] {
            let err = parse_document(bad, &limits()).unwrap_err();
            assert_eq!(err.code, ConfigErrorCode::ConfigParseError, "{bad}: {err}");
        }
    }
}
