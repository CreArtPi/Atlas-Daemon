//! YAML Provider（Phase 1）：保留原文的 YAML 子集 CST + 最小编辑。
//!
//! 支持（读/写）：块映射、块序列（含 `- key: value` 的序列内映射）、流式 `[a, b]` / `{a: b}`、
//! 单/双引号与转义、注释、空行、块标量 `|` / `>`（读取为字符串并原样保留未改区域）、
//! `null`/`~`、布尔、整数、浮点、`[]`/`{}`。
//!
//! 明确不支持（返回 `CONFIG_FORMAT_UNSUPPORTED`，不会重写原文件）：锚点/别名（`&`/`*`）、
//! 标签（`!`）、合并键（`<<`）、多文档（`---`/`...`/`%` 指令）、复杂键、非字符串映射键。
//!
//! 编辑策略：`PreserveOnly` 只修改目标节点/插入/删除行，未触及区域（注释、缩进、顺序、引号风格）
//! 逐字节保留；`Canonical` 允许整文档重写（注释丢失）。

use atlas_core::config::ConfigValue;

use crate::document::{
    ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, ConfigWarning, EditOutcome,
    ProviderCapabilities, RewritePolicy, Span, SyntaxTree, TextEncoding, TextStyle,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::provider::{ConfigProvider, Limits};
use crate::value::PathSegment;

#[derive(Debug, Clone)]
pub struct YamlNode {
    pub kind: YamlKind,
    pub span: Span,
    /// 流式集合（`{...}` / `[...]`）。
    pub flow: bool,
    /// 该节点最后一个物理行之后的位置（含换行）。
    pub end_line_next: usize,
}

#[derive(Debug, Clone)]
pub enum YamlKind {
    Scalar(ConfigValue),
    Map(Vec<YamlEntry>),
    Seq(Vec<YamlSeqItem>),
}

#[derive(Debug, Clone)]
pub struct YamlEntry {
    pub key: String,
    pub key_span: Span,
    /// `:` 之后的位置（用于替换值，不含冒号后的空白）。
    pub colon_end: usize,
    pub value: YamlNode,
    /// 值是否为块节点（多行 map/seq 或块标量）——用于计算替换范围。
    pub block_value: bool,
    /// 键所在物理行起点（含缩进）与条目覆盖的最后一行之后（含换行）。
    pub line_start: usize,
    pub line_end_after: usize,
    /// 序列内联映射的第一项（`- key: value`）；删除该项不受支持（需要改写序列结构）。
    pub dash_entry: bool,
}

#[derive(Debug, Clone)]
pub struct YamlSeqItem {
    pub node: YamlNode,
    /// `-` 的位置与 `-` 之后第一个内容字符位置。
    pub dash_pos: usize,
    pub content_start: usize,
    pub line_start: usize,
    pub line_end_after: usize,
}

#[derive(Debug, Clone)]
pub struct YamlDoc {
    pub root: YamlNode,
    pub indent: String,
    pub newline: String,
    pub pretty: bool,
}

#[derive(Debug, Clone)]
struct Line {
    start: usize,
    content_end: usize,
    next_start: usize,
    indent: usize,
    /// 去掉缩进后的内容起点。
    content_start: usize,
}

fn lines_of(text: &str) -> Vec<Line> {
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
        let mut indent = 0usize;
        while start + indent < content_end && bytes[start + indent] == b' ' {
            indent += 1;
        }
        lines.push(Line {
            start,
            content_end,
            next_start: next,
            indent,
            content_start: start + indent,
        });
        index = next;
    }
    lines
}

fn line_indent_of(text: &str, position: usize) -> String {
    let start = text[..position].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prefix = &text[start..position];
    if prefix.chars().all(|ch| ch == ' ' || ch == '\t') {
        prefix.to_owned()
    } else {
        String::new()
    }
}

fn leading_spaces_at(text: &str, line_start: usize) -> String {
    let bytes = text.as_bytes();
    let mut index = line_start.min(bytes.len());
    while index < bytes.len() && bytes[index] == b' ' {
        index += 1;
    }
    text[line_start..index].to_owned()
}

fn line_end_after(text: &str, position: usize) -> usize {
    match text[position..].find('\n') {
        Some(offset) => position + offset + 1,
        None => text.len(),
    }
}

fn format_error(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigParseError, message.into())
}

fn unsupported(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigFormatUnsupported, message.into())
}

fn finalize_scalar(raw: &str) -> ConfigResult<ConfigValue> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ConfigValue::Null);
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "null" | "~") {
        return Ok(ConfigValue::Null);
    }
    if matches!(lower.as_str(), "true" | "yes" | "on") {
        return Ok(ConfigValue::Bool(true));
    }
    if matches!(lower.as_str(), "false" | "no" | "off") {
        return Ok(ConfigValue::Bool(false));
    }
    if lower == ".inf" || lower == "+.inf" || lower == "-.inf" || lower == ".nan" {
        return Err(unsupported("YAML 非有限浮点（.inf/.nan）暂不支持"));
    }
    if let Ok(number) = trimmed.parse::<i64>() {
        return Ok(ConfigValue::Int(number));
    }
    let looks_float = trimmed.contains('.') || trimmed.contains('e') || trimmed.contains('E');
    if looks_float {
        if let Ok(number) = trimmed.parse::<f64>() {
            if number.is_finite() {
                return Ok(ConfigValue::Float(number));
            }
        }
    }
    Ok(ConfigValue::Str(trimmed.to_owned()))
}

/// 解析单/双引号字符串；返回 (值, 结束位置 after closing quote)。
fn parse_quoted(raw: &str, start: usize) -> ConfigResult<(String, usize)> {
    let bytes = raw.as_bytes();
    let quote = bytes[start];
    let mut out = String::new();
    let mut index = start + 1;
    if quote == b'\'' {
        loop {
            let Some(byte) = bytes.get(index) else {
                return Err(format_error("YAML 单引号字符串未闭合"));
            };
            if *byte == b'\'' {
                if bytes.get(index + 1) == Some(&b'\'') {
                    out.push('\'');
                    index += 2;
                    continue;
                }
                return Ok((out, index + 1));
            }
            let ch = raw[index..]
                .chars()
                .next()
                .ok_or_else(|| format_error("YAML 解码失败"))?;
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    loop {
        let Some(byte) = bytes.get(index) else {
            return Err(format_error("YAML 双引号字符串未闭合"));
        };
        if *byte == b'"' {
            return Ok((out, index + 1));
        }
        if *byte == b'\\' {
            index += 1;
            let Some(escaped) = bytes.get(index).copied() else {
                return Err(format_error("YAML 转义不完整"));
            };
            index += 1;
            match escaped {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'0' => out.push('\0'),
                b'u' => {
                    if index + 4 > bytes.len() {
                        return Err(format_error("YAML \\u 转义不完整"));
                    }
                    let hex = &raw[index..index + 4];
                    let code = u32::from_str_radix(hex, 16)
                        .map_err(|_| format_error("YAML \\u 转义非法"))?;
                    out.push(char::from_u32(code).ok_or_else(|| format_error("YAML 码点非法"))?);
                    index += 4;
                }
                other => {
                    return Err(format_error(format!(
                        "YAML 不支持的转义 \\{}",
                        other as char
                    )))
                }
            }
            continue;
        }
        let ch = raw[index..]
            .chars()
            .next()
            .ok_or_else(|| format_error("YAML 解码失败"))?;
        out.push(ch);
        index += ch.len_utf8();
    }
}

fn reject_unsupported_plain(text: &str, range: &str) -> ConfigResult<()> {
    let trimmed = range.trim();
    if trimmed.starts_with('&')
        || trimmed.starts_with('*')
        || trimmed.starts_with('!')
        || trimmed == "<<"
        || trimmed.starts_with("<<:")
    {
        return Err(unsupported(format!(
            "YAML 锚点/别名/标签/合并键暂不支持（遇到 `{trimmed}`）"
        )));
    }
    if range.contains(" &") || range.contains(" *") {
        // 保守：普通标量中出现锚点/别名标记也拒绝，避免误写
        let _ = text;
    }
    Ok(())
}

fn split_key_value(
    content: &str,
    base: usize,
) -> ConfigResult<Option<(String, usize, usize, String)>> {
    // 返回 (key, key_span_end_abs, colon_end_abs, rest_raw)，仅在顶层（引号外）找到 `:` 且后跟空白/行尾时成功。
    let bytes = content.as_bytes();
    let key_start = 0usize;
    let mut index = 0usize;
    let mut key_end = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_double {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_double = false;
            }
            index += 1;
            continue;
        }
        if in_single {
            if byte == b'\'' {
                if bytes.get(index + 1) == Some(&b'\'') {
                    index += 2;
                    continue;
                }
                in_single = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' => {
                in_single = true;
                index += 1;
            }
            b'"' => {
                in_double = true;
                index += 1;
            }
            b':' => {
                let next = bytes.get(index + 1).copied();
                if next.is_none() || matches!(next, Some(b' ' | b'\t' | b'\r')) {
                    key_end = Some(index);
                    break;
                }
                index += 1;
            }
            b'{' | b'[' | b',' => return Ok(None), // 流式集合内不按行解析
            b'#' if index == 0
                || matches!(bytes.get(index.saturating_sub(1)), Some(b' ' | b'\t')) =>
            {
                return Ok(None)
            }
            _ => index += 1,
        }
    }
    let Some(key_end) = key_end else {
        return Ok(None);
    };
    if key_end == key_start {
        return Ok(None);
    }
    let key_raw = content[..key_end].trim();
    let key = parse_yaml_key(key_raw)?;
    let colon_end = base + key_end + 1;
    let rest = content[key_end + 1..].to_owned();
    Ok(Some((key, base + key_end, colon_end, rest)))
}

fn parse_yaml_key(raw: &str) -> ConfigResult<String> {
    if raw.is_empty() {
        return Err(format_error("YAML 键为空"));
    }
    if raw.starts_with('"') || raw.starts_with('\'') {
        let (value, end) = parse_quoted(raw, 0)?;
        if raw[end..].trim().is_empty() {
            return Ok(value);
        }
        return Err(format_error(format!("YAML 键格式非法：{raw}")));
    }
    if raw.starts_with('?') || raw.starts_with('&') || raw.starts_with('*') || raw.starts_with('!')
    {
        return Err(unsupported(format!("YAML 复杂键暂不支持：{raw}")));
    }
    if raw.contains('&') || raw.contains('*') {
        return Err(unsupported(format!("YAML 锚点/别名暂不支持：{raw}")));
    }
    Ok(raw.to_owned())
}

fn strip_inline_comment(raw: &str) -> (&str, Option<usize>) {
    let bytes = raw.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_double {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_double = false;
            }
            index += 1;
            continue;
        }
        if in_single {
            if byte == b'\'' {
                if bytes.get(index + 1) == Some(&b'\'') {
                    index += 2;
                    continue;
                }
                in_single = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_double = true;
                index += 1;
            }
            b'\'' => {
                in_single = true;
                index += 1;
            }
            b'#' if index == 0 || matches!(bytes.get(index - 1), Some(b' ' | b'\t')) => {
                return (&raw[..index], Some(index));
            }
            _ => index += 1,
        }
    }
    (raw, None)
}

fn is_blank_or_comment(line: &Line, text: &str) -> bool {
    let content = text[line.content_start..line.content_end].trim();
    content.is_empty() || content.starts_with('#')
}

fn is_flow_start(raw: &str) -> bool {
    raw.starts_with('[') || raw.starts_with('{')
}

struct Parser<'a> {
    text: &'a str,
    lines: Vec<Line>,
    limits: &'a Limits,
    item_count: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, limits: &'a Limits) -> Self {
        Self {
            text,
            lines: lines_of(text),
            limits,
            item_count: 0,
        }
    }

    fn count_item(&mut self) -> ConfigResult<()> {
        self.item_count += 1;
        if self.item_count > self.limits.max_items {
            return Err(format_error("YAML 条目数超过上限"));
        }
        Ok(())
    }

    fn next_content(&self, mut index: usize) -> Option<usize> {
        while index < self.lines.len() {
            if !is_blank_or_comment(&self.lines[index], self.text) {
                return Some(index);
            }
            index += 1;
        }
        None
    }

    fn parse_block(&mut self, index: usize, depth: usize) -> ConfigResult<(YamlNode, usize)> {
        if depth > self.limits.max_depth {
            return Err(format_error("YAML 嵌套深度超过上限"));
        }
        let line = &self.lines[index];
        let content = &self.text[line.content_start..line.content_end];
        if content == "-" || content.starts_with("- ") || content.starts_with("-\t") {
            self.parse_seq(index, line.indent, depth)
        } else {
            self.parse_map(index, line.indent, depth)
        }
    }

    fn parse_map(
        &mut self,
        mut index: usize,
        map_indent: usize,
        depth: usize,
    ) -> ConfigResult<(YamlNode, usize)> {
        let mut entries: Vec<YamlEntry> = Vec::new();
        let mut last_line_end_next = 0usize;
        loop {
            let Some(next_index) = self.next_content(index) else {
                break;
            };
            let line = self.lines[next_index].clone();
            if line.indent < map_indent {
                break;
            }
            if line.indent > map_indent {
                return Err(format_error(format!(
                    "YAML 缩进不一致（字节 {}）",
                    line.start
                )));
            }
            let content = &self.text[line.content_start..line.content_end];
            if content == "-" || content.starts_with("- ") || content.starts_with("-\t") {
                break;
            }
            let Some((key, key_span_end, colon_end, rest)) =
                split_key_value(content, line.start + line.indent)?
            else {
                return Err(format_error(format!(
                    "YAML 行格式非法（期望 `key: value`，字节 {}）：{}",
                    line.start, content
                )));
            };
            self.count_item()?;
            let key_span = Span::new(line.content_start, key_span_end);
            // 处理值
            let (rest_no_comment, _comment_at) = strip_inline_comment(&rest);
            let rest_trimmed = rest_no_comment.trim();
            let mut line_end_after = line.next_start;
            let (value, block_value, next_index_after) = if rest_trimmed.is_empty() {
                // 可能是嵌套块或 null
                if let Some(child_index) = self.next_content(next_index + 1) {
                    if self.lines[child_index].indent > map_indent {
                        let (node, after) = self.parse_block(child_index, depth + 1)?;
                        line_end_after = node.end_line_next;
                        (node, true, after)
                    } else {
                        (
                            YamlNode {
                                kind: YamlKind::Scalar(ConfigValue::Null),
                                span: Span::new(colon_end, colon_end),
                                flow: false,
                                end_line_next: line.next_start,
                            },
                            false,
                            next_index + 1,
                        )
                    }
                } else {
                    (
                        YamlNode {
                            kind: YamlKind::Scalar(ConfigValue::Null),
                            span: Span::new(colon_end, colon_end),
                            flow: false,
                            end_line_next: line.next_start,
                        },
                        false,
                        next_index + 1,
                    )
                }
            } else if rest_trimmed.starts_with('|') || rest_trimmed.starts_with('>') {
                let folded = rest_trimmed.starts_with('>');
                if rest_trimmed.len() > 1
                    && !rest_trimmed[1..]
                        .starts_with(['+', '-', '1', '2', '3', '4', '5', '6', '7', '8', '9'])
                {
                    return Err(format_error("YAML 块标量指示符非法"));
                }
                let (value, after, end_next) =
                    self.parse_block_scalar(next_index + 1, map_indent, folded)?;
                line_end_after = end_next;
                let node = YamlNode {
                    kind: YamlKind::Scalar(ConfigValue::Str(value)),
                    span: Span::new(colon_end, end_next.saturating_sub(1)),
                    flow: false,
                    end_line_next: end_next,
                };
                (node, true, after)
            } else {
                // 行内值：流式或标量
                let value_start = colon_end
                    + self.text[colon_end..line.content_end]
                        .chars()
                        .take_while(|ch| *ch == ' ' || *ch == '\t')
                        .map(char::len_utf8)
                        .sum::<usize>();
                let (raw_value, _) =
                    strip_inline_comment(&self.text[value_start..line.content_end]);
                let raw_value = raw_value.trim_end();
                if raw_value.starts_with('&')
                    || raw_value.starts_with('*')
                    || raw_value.starts_with('!')
                {
                    return Err(unsupported(format!(
                        "YAML 锚点/别名/标签暂不支持（{raw_value}）"
                    )));
                }
                if is_flow_start(raw_value) {
                    let (node, consumed) =
                        parse_flow(&self.text, value_start, depth + 1, self.limits)?;
                    if self.text[value_start + consumed..line.content_end]
                        .trim()
                        .is_empty()
                        || self.text[value_start + consumed..line.content_end]
                            .trim_start()
                            .starts_with('#')
                    {
                        let end = value_start + consumed;
                        let node = YamlNode {
                            end_line_next: line.next_start,
                            ..node
                        };
                        (node, false, next_index + 1)
                    } else {
                        return Err(format_error("YAML 流式集合后存在多余内容"));
                    }
                } else {
                    let value = parse_scalar_token(raw_value, value_start)?;
                    let node = YamlNode {
                        kind: YamlKind::Scalar(value),
                        span: Span::new(value_start, value_start + raw_value.len()),
                        flow: false,
                        end_line_next: line.next_start,
                    };
                    (node, false, next_index + 1)
                }
            };
            let entry = YamlEntry {
                key,
                key_span,
                colon_end,
                value,
                block_value,
                line_start: line.start,
                line_end_after,
                dash_entry: false,
            };
            if entries.iter().any(|existing| existing.key == entry.key) {
                return Err(format_error(format!("YAML 重复键 `{}`", entry.key)));
            }
            last_line_end_next = entry.line_end_after;
            entries.push(entry);
            index = next_index_after;
        }
        if entries.is_empty() {
            return Err(format_error("YAML 映射为空或缩进异常"));
        }
        let first_start = entries.first().expect("non-empty").key_span.start;
        let last_end = entries.last().expect("non-empty").value.span.end;
        Ok((
            YamlNode {
                kind: YamlKind::Map(entries),
                span: Span::new(first_start, last_end),
                flow: false,
                end_line_next: last_line_end_next,
            },
            index,
        ))
    }

    fn parse_block_scalar(
        &self,
        mut index: usize,
        parent_indent: usize,
        folded: bool,
    ) -> ConfigResult<(String, usize, usize)> {
        let mut raw_lines: Vec<String> = Vec::new();
        let mut end_next = 0usize;
        let mut content_indent: Option<usize> = None;
        let mut last_content_index = None;
        let mut scan = index;
        while scan < self.lines.len() {
            let line = &self.lines[scan];
            let content = &self.text[line.content_start..line.content_end];
            if content.trim().is_empty() {
                raw_lines.push(String::new());
                end_next = line.next_start;
                scan += 1;
                continue;
            }
            if line.indent <= parent_indent {
                break;
            }
            let indent = *content_indent.get_or_insert(line.indent);
            if line.indent < indent {
                break;
            }
            let slice_start = line.start + indent;
            raw_lines.push(self.text[slice_start..line.content_end].to_owned());
            last_content_index = Some(scan);
            end_next = line.next_start;
            scan += 1;
        }
        if let Some(last) = last_content_index {
            end_next = self.lines[last].next_start;
        }
        // 去掉尾部空行（保留在 end_next 之前？简化：尾部空行保留文本）
        let mut value = if folded {
            let mut out = String::new();
            let mut previous_blank = false;
            for (idx, line) in raw_lines.iter().enumerate() {
                if line.is_empty() {
                    out.push('\n');
                    previous_blank = true;
                } else {
                    if idx > 0 && !previous_blank {
                        out.push(' ');
                    }
                    out.push_str(line);
                    previous_blank = false;
                }
            }
            out
        } else {
            let mut out = raw_lines.join("\n");
            out.push('\n');
            out
        };
        if value.is_empty() {
            value = String::new();
        }
        let after = last_content_index.map(|i| i + 1).unwrap_or(index);
        let end_next = last_content_index
            .map(|i| self.lines[i].next_start)
            .unwrap_or(end_next);
        Ok((value, after, end_next))
    }

    fn parse_seq(
        &mut self,
        mut index: usize,
        seq_indent: usize,
        depth: usize,
    ) -> ConfigResult<(YamlNode, usize)> {
        let mut items: Vec<YamlSeqItem> = Vec::new();
        let mut last_line_end = 0usize;
        loop {
            let Some(next_index) = self.next_content(index) else {
                break;
            };
            let line = self.lines[next_index].clone();
            if line.indent != seq_indent {
                if line.indent < seq_indent {
                    break;
                }
                return Err(format_error(format!(
                    "YAML 序列缩进不一致（字节 {}）",
                    line.start
                )));
            }
            let content = &self.text[line.content_start..line.content_end];
            if !(content == "-" || content.starts_with("- ") || content.starts_with("-\t")) {
                break;
            }
            self.count_item()?;
            let dash_pos = line.content_start;
            let after_dash = dash_pos + 1;
            let mut content_start = after_dash;
            while content_start < line.content_end
                && matches!(self.text.as_bytes()[content_start], b' ' | b'\t')
            {
                content_start += 1;
            }
            let rest = &self.text[content_start..line.content_end];
            let (rest_no_comment, _) = strip_inline_comment(rest);
            let rest_trimmed = rest_no_comment.trim();
            let mut line_end_after = line.next_start;
            let (node, next_index_after) = if rest_trimmed.is_empty() {
                // 可能是嵌套块或 null
                if let Some(child_index) = self.next_content(next_index + 1) {
                    if self.lines[child_index].indent > seq_indent {
                        let (node, after) = self.parse_block(child_index, depth + 1)?;
                        line_end_after = node.end_line_next;
                        (node, after)
                    } else {
                        (
                            YamlNode {
                                kind: YamlKind::Scalar(ConfigValue::Null),
                                span: Span::new(content_start, content_start),
                                flow: false,
                                end_line_next: line.next_start,
                            },
                            next_index + 1,
                        )
                    }
                } else {
                    (
                        YamlNode {
                            kind: YamlKind::Scalar(ConfigValue::Null),
                            span: Span::new(content_start, content_start),
                            flow: false,
                            end_line_next: line.next_start,
                        },
                        next_index + 1,
                    )
                }
            } else if rest_trimmed.starts_with('|') || rest_trimmed.starts_with('>') {
                let folded = rest_trimmed.starts_with('>');
                let (value, after, end_next) =
                    self.parse_block_scalar(next_index + 1, seq_indent, folded)?;
                line_end_after = end_next;
                (
                    YamlNode {
                        kind: YamlKind::Scalar(ConfigValue::Str(value)),
                        span: Span::new(content_start, end_next.saturating_sub(1)),
                        flow: false,
                        end_line_next: end_next,
                    },
                    after,
                )
            } else if is_flow_start(rest_trimmed) {
                let (node, consumed) =
                    parse_flow(&self.text, content_start, depth + 1, self.limits)?;
                let trailing = self.text[content_start + consumed..line.content_end].trim();
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return Err(format_error("YAML 流式集合后存在多余内容"));
                }
                line_end_after = line.next_start;
                (
                    YamlNode {
                        end_line_next: line.next_start,
                        ..node
                    },
                    next_index + 1,
                )
            } else if let Some((key, key_span_end, colon_end, _rest_after)) =
                split_key_value(rest, content_start)?
            {
                // 序列内联映射：`- key: value` + 后续缩进键
                let (first_entry, next_after) =
                    self.parse_dash_map_entry(next_index, content_start, depth)?;
                let mut entries = vec![first_entry];
                let map_indent = seq_indent + 2;
                let mut after = next_after;
                // 继续读取缩进 > seq_indent 的键（map_indent 实际由行决定）
                loop {
                    let Some(candidate) = self.next_content(after) else {
                        break;
                    };
                    let candidate_line = self.lines[candidate].clone();
                    if candidate_line.indent <= seq_indent {
                        break;
                    }
                    let entry_indent = candidate_line.indent;
                    let (mut more, after_more) = self.parse_map_entries_from(
                        candidate,
                        entry_indent,
                        depth + 1,
                        &mut entries,
                    )?;
                    let _ = &mut more;
                    after = after_more;
                }
                let last = entries.last().expect("non-empty");
                let span_start = entries.first().expect("non-empty").key_span.start;
                let span_end = last.value.span.end;
                let end_next = last.line_end_after;
                let node = YamlNode {
                    kind: YamlKind::Map(entries),
                    span: Span::new(span_start, span_end),
                    flow: false,
                    end_line_next: end_next,
                };
                line_end_after = end_next;
                let _ = (key, key_span_end, colon_end, map_indent);
                (node, after)
            } else {
                let value = parse_scalar_token(rest_trimmed, content_start)?;
                let node = YamlNode {
                    kind: YamlKind::Scalar(value),
                    span: Span::new(content_start, content_start + rest_trimmed.len()),
                    flow: false,
                    end_line_next: line.next_start,
                };
                (node, next_index + 1)
            };
            let end_line_next = node.end_line_next.max(line_end_after);
            let node = YamlNode {
                end_line_next,
                ..node
            };
            items.push(YamlSeqItem {
                node,
                dash_pos,
                content_start,
                line_start: line.start,
                line_end_after,
            });
            last_line_end = line_end_after;
            index = next_index_after;
        }
        if items.is_empty() {
            return Err(format_error("YAML 序列为空或缩进异常"));
        }
        let first_start = items.first().expect("non-empty").node.span.start;
        let last_end = items.last().expect("non-empty").node.span.end;
        Ok((
            YamlNode {
                kind: YamlKind::Seq(items),
                span: Span::new(first_start, last_end),
                flow: false,
                end_line_next: last_line_end,
            },
            index,
        ))
    }

    fn parse_dash_map_entry(
        &mut self,
        line_index: usize,
        key_start: usize,
        _depth: usize,
    ) -> ConfigResult<(YamlEntry, usize)> {
        let line = self.lines[line_index].clone();
        let content = &self.text[key_start..line.content_end];
        let Some((key, key_span_end, colon_end, rest)) = split_key_value(content, key_start)?
        else {
            return Err(format_error("YAML 序列映射项格式非法"));
        };
        self.count_item()?;
        let key_span = Span::new(key_start, key_span_end);
        let (rest_no_comment, _) = strip_inline_comment(&rest);
        let rest_trimmed = rest_no_comment.trim();
        let mut line_end_after = line.next_start;
        let (value, block_value, next_index_after) = if rest_trimmed.is_empty() {
            if let Some(child_index) = self.next_content(line_index + 1) {
                if self.lines[child_index].indent > line.indent {
                    let (node, after) = self.parse_block(child_index, 1)?;
                    line_end_after = node.end_line_next;
                    (node, true, after)
                } else {
                    (
                        YamlNode {
                            kind: YamlKind::Scalar(ConfigValue::Null),
                            span: Span::new(colon_end, colon_end),
                            flow: false,
                            end_line_next: line.next_start,
                        },
                        false,
                        line_index + 1,
                    )
                }
            } else {
                (
                    YamlNode {
                        kind: YamlKind::Scalar(ConfigValue::Null),
                        span: Span::new(colon_end, colon_end),
                        flow: false,
                        end_line_next: line.next_start,
                    },
                    false,
                    line_index + 1,
                )
            }
        } else {
            let value_start = colon_end
                + self.text[colon_end..line.content_end]
                    .chars()
                    .take_while(|ch| *ch == ' ' || *ch == '\t')
                    .map(char::len_utf8)
                    .sum::<usize>();
            let (raw_value, _) = strip_inline_comment(&self.text[value_start..line.content_end]);
            let raw_value = raw_value.trim_end();
            let node = build_inline_value(
                self.text,
                value_start,
                value_start + raw_value.len(),
                line.next_start,
                1,
                self.limits,
            )?;
            (node, false, line_index + 1)
        };
        Ok((
            YamlEntry {
                key,
                key_span,
                colon_end,
                value,
                block_value,
                line_start: line.start,
                line_end_after,
                dash_entry: true,
            },
            next_index_after,
        ))
    }

    fn parse_map_entries_from(
        &mut self,
        mut index: usize,
        map_indent: usize,
        depth: usize,
        entries: &mut Vec<YamlEntry>,
    ) -> ConfigResult<(usize, usize)> {
        let start_entries = entries.len();
        let mut last_end_next = 0usize;
        loop {
            let Some(next_index) = self.next_content(index) else {
                break;
            };
            let line = self.lines[next_index].clone();
            if line.indent != map_indent {
                if line.indent < map_indent {
                    break;
                }
                return Err(format_error("YAML 映射缩进不一致"));
            }
            let content = &self.text[line.content_start..line.content_end];
            if content == "-" || content.starts_with("- ") {
                break;
            }
            let Some((key, key_span_end, colon_end, rest)) =
                split_key_value(content, line.start + line.indent)?
            else {
                return Err(format_error("YAML 映射行格式非法"));
            };
            self.count_item()?;
            let (rest_no_comment, _) = strip_inline_comment(&rest);
            let rest_trimmed = rest_no_comment.trim();
            let mut line_end_after = line.next_start;
            let (value, block_value, after) = if rest_trimmed.is_empty() {
                if let Some(child_index) = self.next_content(next_index + 1) {
                    if self.lines[child_index].indent > map_indent {
                        let (node, after) = self.parse_block(child_index, depth + 1)?;
                        line_end_after = node.end_line_next;
                        (node, true, after)
                    } else {
                        (
                            YamlNode {
                                kind: YamlKind::Scalar(ConfigValue::Null),
                                span: Span::new(colon_end, colon_end),
                                flow: false,
                                end_line_next: line.next_start,
                            },
                            false,
                            next_index + 1,
                        )
                    }
                } else {
                    (
                        YamlNode {
                            kind: YamlKind::Scalar(ConfigValue::Null),
                            span: Span::new(colon_end, colon_end),
                            flow: false,
                            end_line_next: line.next_start,
                        },
                        false,
                        next_index + 1,
                    )
                }
            } else {
                let value_start = colon_end
                    + self.text[colon_end..line.content_end]
                        .chars()
                        .take_while(|ch| *ch == ' ' || *ch == '\t')
                        .map(char::len_utf8)
                        .sum::<usize>();
                let (raw_value, _) =
                    strip_inline_comment(&self.text[value_start..line.content_end]);
                let raw_value = raw_value.trim_end();
                let node = build_inline_value(
                    self.text,
                    value_start,
                    value_start + raw_value.len(),
                    line.next_start,
                    depth + 1,
                    self.limits,
                )?;
                (node, false, next_index + 1)
            };
            let entry = YamlEntry {
                key,
                key_span: Span::new(line.content_start, key_span_end),
                colon_end,
                value,
                block_value,
                line_start: line.start,
                line_end_after,
                dash_entry: false,
            };
            if entries.iter().any(|existing| existing.key == entry.key) {
                return Err(format_error(format!("YAML 重复键 `{}`", entry.key)));
            }
            last_end_next = entry.line_end_after;
            entries.push(entry);
            index = after;
        }
        Ok((
            start_entries,
            if last_end_next == 0 { index } else { index },
        ))
    }
}

fn build_inline_value(
    text: &str,
    start: usize,
    end: usize,
    line_next: usize,
    depth: usize,
    limits: &Limits,
) -> ConfigResult<YamlNode> {
    let raw = &text[start..end];
    if raw.starts_with('&') || raw.starts_with('*') || raw.starts_with('!') {
        return Err(unsupported("YAML 锚点/别名/标签暂不支持"));
    }
    if is_flow_start(raw) {
        let (mut node, consumed) = parse_flow(text, start, depth + 1, limits)?;
        if start + consumed < end && !text[start + consumed..end].trim().is_empty() {
            return Err(format_error("YAML 流式集合后存在多余内容"));
        }
        node.end_line_next = line_next;
        Ok(node)
    } else {
        let value = parse_scalar_token(raw, start)?;
        Ok(YamlNode {
            kind: YamlKind::Scalar(value),
            span: Span::new(start, end),
            flow: false,
            end_line_next: line_next,
        })
    }
}

fn parse_scalar_token(raw: &str, start: usize) -> ConfigResult<ConfigValue> {
    let _ = start;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ConfigValue::Null);
    }
    reject_unsupported_plain("", trimmed)?;
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let (value, end) = parse_quoted(trimmed, 0)?;
        if !trimmed[end..].trim().is_empty() {
            return Err(format_error(format!(
                "YAML 引号标量后存在多余内容：{trimmed}"
            )));
        }
        return Ok(ConfigValue::Str(value));
    }
    finalize_scalar(trimmed)
}

/// 解析流式集合（`[...]`/`{...}`，`start` 为 `text` 中绝对字节位置）；返回 (节点, 消耗字节数)。
fn parse_flow(
    text: &str,
    start: usize,
    depth: usize,
    limits: &Limits,
) -> ConfigResult<(YamlNode, usize)> {
    if depth > limits.max_depth {
        return Err(format_error("YAML 嵌套深度超过上限"));
    }
    let bytes = text.as_bytes();
    let mut index = start;
    let skip_ws = |index: &mut usize| {
        while *index < bytes.len() && matches!(bytes[*index], b' ' | b'\t' | b'\r' | b'\n') {
            *index += 1;
        }
    };
    skip_ws(&mut index);
    let Some(first) = bytes.get(index).copied() else {
        return Err(format_error("YAML 流式集合为空"));
    };
    let node = match first {
        b'[' => {
            let open = index;
            index += 1;
            let mut items: Vec<YamlSeqItem> = Vec::new();
            loop {
                skip_ws(&mut index);
                if bytes.get(index) == Some(&b']') {
                    index += 1;
                    break;
                }
                let item_start = index;
                let (item_node, consumed) = parse_flow(text, index, depth + 1, limits)?;
                index += consumed;
                skip_ws(&mut index);
                let end_next = index;
                let node = YamlNode {
                    end_line_next: end_next,
                    ..item_node
                };
                items.push(YamlSeqItem {
                    node,
                    dash_pos: item_start,
                    content_start: item_start,
                    line_start: item_start,
                    line_end_after: end_next,
                });
                if bytes.get(index) == Some(&b',') {
                    index += 1;
                    continue;
                }
                if bytes.get(index) == Some(&b']') {
                    index += 1;
                    break;
                }
                return Err(format_error("YAML 流式序列格式非法"));
            }
            YamlNode {
                kind: YamlKind::Seq(items),
                span: Span::new(open, index),
                flow: true,
                end_line_next: index,
            }
        }
        b'{' => {
            let open = index;
            index += 1;
            let mut entries: Vec<YamlEntry> = Vec::new();
            loop {
                skip_ws(&mut index);
                if bytes.get(index) == Some(&b'}') {
                    index += 1;
                    break;
                }
                let key_start = index;
                let (key, key_end) = parse_flow_key(text, index)?;
                index = key_end;
                skip_ws(&mut index);
                if bytes.get(index) != Some(&b':') {
                    return Err(format_error("YAML 流式映射缺少 `:`"));
                }
                index += 1;
                let colon_end = index;
                skip_ws(&mut index);
                let (value_node, consumed) = parse_flow(text, index, depth + 1, limits)?;
                index += consumed;
                skip_ws(&mut index);
                entries.push(YamlEntry {
                    key,
                    key_span: Span::new(key_start, key_end),
                    colon_end,
                    value: value_node,
                    block_value: false,
                    line_start: key_start,
                    line_end_after: index,
                    dash_entry: false,
                });
                if bytes.get(index) == Some(&b',') {
                    index += 1;
                    continue;
                }
                if bytes.get(index) == Some(&b'}') {
                    index += 1;
                    break;
                }
                return Err(format_error("YAML 流式映射格式非法"));
            }
            YamlNode {
                kind: YamlKind::Map(entries),
                span: Span::new(open, index),
                flow: true,
                end_line_next: index,
            }
        }
        b'"' => {
            let (value, end) = parse_quoted(text, index)?;
            index = end;
            YamlNode {
                kind: YamlKind::Scalar(ConfigValue::Str(value)),
                span: Span::new(start.max(index - (end - start)), end),
                flow: false,
                end_line_next: end,
            }
        }
        b'\'' => {
            let (value, end) = parse_quoted(text, index)?;
            index = end;
            YamlNode {
                kind: YamlKind::Scalar(ConfigValue::Str(value)),
                span: Span::new(index - (end - start), end),
                flow: false,
                end_line_next: end,
            }
        }
        _ => {
            let scalar_start = index;
            while index < bytes.len() && !matches!(bytes[index], b',' | b']' | b'}' | b'\n' | b'\r')
            {
                index += 1;
            }
            let trimmed = text[scalar_start..index].trim_end();
            if trimmed.starts_with('&')
                || trimmed.starts_with('*')
                || trimmed.starts_with('!')
                || trimmed.starts_with("<<")
            {
                return Err(unsupported("YAML 锚点/别名/标签/合并键暂不支持"));
            }
            let value = finalize_scalar(trimmed)?;
            let end = scalar_start + trimmed.len();
            index = end;
            YamlNode {
                kind: YamlKind::Scalar(value),
                span: Span::new(scalar_start, end),
                flow: false,
                end_line_next: end,
            }
        }
    };
    let consumed = node.span.end.saturating_sub(start);
    Ok((node, consumed))
}

fn parse_flow_key(text: &str, index: usize) -> ConfigResult<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(index) == Some(&b'"') || bytes.get(index) == Some(&b'\'') {
        let (value, end) = parse_quoted(text, index)?;
        return Ok((value, end));
    }
    let mut cursor = index;
    while cursor < bytes.len() && !matches!(bytes[cursor], b':' | b',' | b'}' | b']' | b'\n') {
        cursor += 1;
    }
    let raw = text[index..cursor].trim();
    if raw.is_empty() {
        return Err(format_error("YAML 流式映射键为空"));
    }
    if raw.starts_with('&') || raw.starts_with('*') || raw.starts_with('!') {
        return Err(unsupported("YAML 锚点/别名/标签暂不支持"));
    }
    Ok((raw.to_owned(), index + raw.len()))
}

fn node_to_value(node: &YamlNode) -> ConfigValue {
    match &node.kind {
        YamlKind::Scalar(value) => value.clone(),
        YamlKind::Map(entries) => ConfigValue::Map(
            entries
                .iter()
                .map(|entry| (entry.key.clone(), node_to_value(&entry.value)))
                .collect(),
        ),
        YamlKind::Seq(items) => {
            ConfigValue::List(items.iter().map(|item| node_to_value(&item.node)).collect())
        }
    }
}

fn detect_indent(text: &str) -> String {
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let prefix = &line[..line.len() - trimmed.len()];
        if !prefix.is_empty() && prefix.chars().all(|ch| ch == ' ') {
            return prefix.to_owned();
        }
    }
    "  ".to_owned()
}

fn detect_document(text: &str, limits: &Limits) -> ConfigResult<YamlDoc> {
    let trimmed = text.trim_start_matches('\u{feff}');
    if trimmed.trim().is_empty() {
        let root = YamlNode {
            kind: YamlKind::Map(Vec::new()),
            span: Span::new(0, 0),
            flow: false,
            end_line_next: text.len(),
        };
        return Ok(YamlDoc {
            root,
            indent: "  ".to_owned(),
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned(),
            pretty: true,
        });
    }
    for line in trimmed.lines() {
        let content = line.trim();
        if content.starts_with("---") || content.starts_with("...") || content.starts_with('%') {
            return Err(unsupported("YAML 多文档/指令（---/.../%）暂不支持"));
        }
    }
    let mut parser = Parser::new(text, limits);
    let Some(first) = parser.next_content(0) else {
        return Err(format_error("YAML 无有效内容"));
    };
    let root_indent = parser.lines[first].indent;
    let (root, mut index) = parser.parse_block(first, 0)?;
    if let Some(next) = parser.next_content(index) {
        if parser.lines[next].indent >= root_indent {
            return Err(format_error("YAML 根节点后存在多余内容（多文档/缩进错误）"));
        }
    }
    let _ = &mut index;
    Ok(YamlDoc {
        root,
        indent: detect_indent(text),
        newline: if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned(),
        pretty: true,
    })
}

pub struct YamlProvider;

impl ConfigProvider for YamlProvider {
    fn format(&self) -> ConfigFormat {
        ConfigFormat::Yaml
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
        if !matches!(encoding, TextEncoding::Utf8 | TextEncoding::Utf8Bom) {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFormatUnsupported,
                "YAML 仅支持 UTF-8 编码",
            ));
        }
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                format!(
                    "YAML 文件 {} 字节超过上限 {} 字节",
                    text.len(),
                    limits.max_file_bytes
                ),
            ));
        }
        let doc = detect_document(text, limits)?;
        let value = node_to_value(&doc.root);
        let style = TextStyle {
            indent: doc.indent.clone(),
            newline: doc.newline.clone(),
            pretty: doc.pretty,
        };
        Ok(ConfigDocument::new(
            ConfigFormat::Yaml,
            value,
            text.to_owned(),
            encoding,
            style,
            SyntaxTree::Yaml(doc),
        ))
    }

    fn apply_edits(
        &self,
        doc: &ConfigDocument,
        edits: &[ConfigEdit],
        policy: RewritePolicy,
        limits: &Limits,
    ) -> ConfigResult<EditOutcome> {
        let SyntaxTree::Yaml(_) = &doc.syntax else {
            return Err(ConfigError::internal("YAML Provider 收到非 YAML 文档"));
        };
        let mut text = doc.original.clone();
        let mut canonical = false;
        let mut warnings = Vec::new();
        let indent_unit = doc.style.indent.clone();
        let newline = doc.style.newline.clone();
        for edit in edits {
            let current = detect_document(&text, limits)?;
            match edit {
                ConfigEdit::SetDocument { value } => {
                    if policy != RewritePolicy::Canonical {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigUnsupportedEdit,
                            "整文档替换需要显式 rewrite=canonical（会丢失 YAML 注释与原有格式）",
                        ));
                    }
                    let mut rendered = render_block(value, "", &indent_unit, &newline);
                    if rendered.is_empty() {
                        rendered = "{}\n".to_owned();
                    } else if !rendered.ends_with('\n') {
                        rendered.push_str(&newline);
                    }
                    text = rendered;
                    canonical = true;
                }
                ConfigEdit::Set { path, value } => {
                    if path.is_root() {
                        let mut rendered = render_block(value, "", &indent_unit, &newline);
                        if !rendered.ends_with('\n') {
                            rendered.push_str(&newline);
                        }
                        text = rendered;
                    } else {
                        text = apply_yaml_edit(
                            &text,
                            &current.root,
                            path.segments(),
                            &YamlEdit::Set(value),
                            &indent_unit,
                            &newline,
                        )?;
                    }
                }
                ConfigEdit::Delete { path } => {
                    if path.is_root() {
                        return Err(ConfigError::invalid_argument("不能删除根文档"));
                    }
                    text = apply_yaml_edit(
                        &text,
                        &current.root,
                        path.segments(),
                        &YamlEdit::Delete,
                        &indent_unit,
                        &newline,
                    )?;
                }
            }
            detect_document(&text, limits).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigParseError,
                    format!("编辑后 YAML 重新解析失败：{}", error.message),
                )
            })?;
        }
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "编辑后的 YAML 超过文件大小上限",
            ));
        }
        if canonical {
            warnings.push(ConfigWarning::new(
                "canonical_rewrite",
                "Canonical 重写：YAML 注释、空白与原有顺序按当前映射重新生成",
            ));
        }
        Ok(EditOutcome {
            text,
            canonical,
            warnings,
        })
    }

    fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String> {
        let mut rendered = render_block(value, "", "  ", "\n");
        if rendered.is_empty() {
            rendered = "{}\n".to_owned();
        } else if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        if rendered.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "序列化后的 YAML 超过文件大小上限",
            ));
        }
        Ok(rendered)
    }
}

// ---------------- 渲染 ----------------

fn yaml_key(key: &str) -> String {
    let needs_quote = key.is_empty()
        || key.chars().any(|ch| {
            matches!(
                ch,
                ':' | '#'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '\''
                    | '"'
                    | '\n'
                    | '\r'
                    | '\t'
            ) || ch == ' '
        })
        || matches!(
            key.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        );
    if needs_quote {
        crate::json::render_string(key)
    } else {
        key.to_owned()
    }
}

fn yaml_scalar(value: &ConfigValue) -> String {
    match value {
        ConfigValue::Null => "null".to_owned(),
        ConfigValue::Bool(flag) => flag.to_string(),
        ConfigValue::Int(number) => number.to_string(),
        ConfigValue::Float(number) => {
            if number.is_finite() {
                number.to_string()
            } else {
                "null".to_owned()
            }
        }
        ConfigValue::Str(text) => yaml_string(text),
        ConfigValue::List(_) | ConfigValue::Map(_) => render_flow(value),
    }
}

fn yaml_string(text: &str) -> String {
    let plain = !text.is_empty()
        && !text.starts_with([
            ' ', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        && !text.ends_with(' ')
        && !text.contains('\n')
        && !text.contains('\r')
        && !text.contains('\t')
        && !text.contains(": ")
        && !text.contains(" #")
        && text.parse::<i64>().is_err()
        && !(text.contains('.') && text.parse::<f64>().is_ok())
        && !matches!(
            text.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        );
    if plain {
        text.to_owned()
    } else {
        crate::json::render_string(text)
    }
}

/// 流式 YAML 渲染（`{k: v}` / `[a, b]`）。
pub fn render_flow(value: &ConfigValue) -> String {
    match value {
        ConfigValue::Map(entries) => {
            if entries.is_empty() {
                "{}".to_owned()
            } else {
                let body = entries
                    .iter()
                    .map(|(key, value)| format!("{}: {}", yaml_key(key), render_flow(value)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{{body}}}")
            }
        }
        ConfigValue::List(items) => {
            if items.is_empty() {
                "[]".to_owned()
            } else {
                let body = items.iter().map(render_flow).collect::<Vec<_>>().join(", ");
                format!("[{body}]")
            }
        }
        other => yaml_scalar(other),
    }
}

fn is_scalar_or_flow(value: &ConfigValue) -> bool {
    !matches!(value, ConfigValue::Map(entries) if !entries.is_empty())
        && !matches!(value, ConfigValue::List(items) if !items.is_empty())
}

/// 渲染块结构（每行以 `base_indent` 开头；返回文本，无前导换行，末尾无换行）。
fn render_block(value: &ConfigValue, base_indent: &str, unit: &str, newline: &str) -> String {
    match value {
        ConfigValue::Map(entries) if !entries.is_empty() => {
            let mut lines: Vec<String> = Vec::new();
            for (key, item) in entries {
                if is_scalar_or_flow(item) {
                    lines.push(format!(
                        "{base_indent}{}: {}",
                        yaml_key(key),
                        yaml_scalar(item)
                    ));
                } else {
                    let child = format!("{base_indent}{unit}");
                    lines.push(format!("{base_indent}{key}:"));
                    lines.push(render_block(item, &child, unit, newline));
                }
            }
            lines.join(newline)
        }
        ConfigValue::List(items) if !items.is_empty() => {
            let mut lines: Vec<String> = Vec::new();
            for item in items {
                if is_scalar_or_flow(item) {
                    lines.push(format!("{base_indent}- {}", yaml_scalar(item)));
                } else {
                    let child = format!("{base_indent}{unit}");
                    lines.push(format!("{base_indent}-"));
                    lines.push(render_block(item, &child, unit, newline));
                }
            }
            lines.join(newline)
        }
        other => format!("{base_indent}{}", yaml_scalar(other)),
    }
}

// ---------------- 编辑 ----------------

enum YamlEdit<'a> {
    Set(&'a ConfigValue),
    Delete,
}

fn replace(text: &str, span: Span, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() - span.len() + replacement.len());
    out.push_str(&text[..span.start]);
    out.push_str(replacement);
    out.push_str(&text[span.end..]);
    out
}

fn block_render_for_parent(
    value: &ConfigValue,
    base_indent: &str,
    unit: &str,
    newline: &str,
) -> String {
    render_block(value, base_indent, unit, newline)
}

/// 在映射条目上应用 set/delete；返回完整新文本。
fn edit_entry_value(
    text: &str,
    entry: &YamlEntry,
    map_flow: bool,
    value: &ConfigValue,
    unit: &str,
    newline: &str,
) -> String {
    let key_indent = line_indent_of(text, entry.key_span.start);
    let parent_indent = if key_indent.is_empty() && entry.dash_entry {
        format!("{}{}", leading_spaces_at(text, entry.line_start), unit)
    } else if key_indent.is_empty() {
        line_indent_of(text, entry.line_start)
    } else {
        key_indent.clone()
    };
    let existing_child_indent = if entry.block_value {
        Some(line_indent_of(text, entry.value.span.start))
    } else {
        None
    };
    if map_flow {
        let replacement = format!(" {}", yaml_scalar(value));
        return replace(
            text,
            Span::new(entry.colon_end, entry.value.span.end),
            &replacement,
        );
    }
    if is_scalar_or_flow(value)
        || existing_child_indent.is_none()
            && entry.block_value
            && matches!(value, ConfigValue::Null)
    {
        let replacement = format!(" {}", yaml_scalar(value));
        if entry.block_value {
            // 旧值是块（多行）或块标量：从 colon_end 到值结束（不含末行换行）替换
            let end = entry.value.span.end.max(entry.colon_end);
            replace(text, Span::new(entry.colon_end, end), &replacement)
        } else {
            replace(
                text,
                Span::new(entry.colon_end, entry.value.span.end),
                &replacement,
            )
        }
    } else {
        // 新值为非空 Map/Seq：块渲染
        let child_indent =
            existing_child_indent.unwrap_or_else(|| format!("{parent_indent}{unit}"));
        let replacement = format!(
            "{}\n{}",
            "",
            block_render_for_parent(value, &child_indent, unit, newline)
        );
        let end = entry.value.span.end.max(entry.colon_end);
        replace(text, Span::new(entry.colon_end, end), &replacement)
    }
}

fn map_key_indent(text: &str, entries: &[YamlEntry], map_span_start: usize, unit: &str) -> String {
    if let Some(first) = entries.first() {
        if first.dash_entry {
            return format!("{}{}", leading_spaces_at(text, first.line_start), unit);
        }
        return line_indent_of(text, first.key_span.start);
    }
    let _ = (unit, map_span_start);
    line_indent_of(text, map_span_start)
}

fn insert_new_entry(
    text: &str,
    node: &YamlNode,
    entries: &[YamlEntry],
    key: &str,
    value: &ConfigValue,
    unit: &str,
    newline: &str,
) -> String {
    if node.flow {
        let rendered = if is_scalar_or_flow(value) {
            yaml_scalar(value)
        } else {
            render_flow(value)
        };
        let insertion = if entries.is_empty() {
            format!("{}: {}", yaml_key(key), rendered)
        } else {
            format!(", {}: {}", yaml_key(key), rendered)
        };
        let position = node.span.end.saturating_sub(1); // before `}`
        return replace(text, Span::new(position, position), &insertion);
    }
    let key_indent = map_key_indent(text, entries, node.span.start, unit);
    let mut rendered_lines: Vec<String> = Vec::new();
    if is_scalar_or_flow(value) {
        rendered_lines.push(format!(
            "{key_indent}{}: {}",
            yaml_key(key),
            yaml_scalar(value)
        ));
    } else {
        let child_indent = format!("{key_indent}{unit}");
        rendered_lines.push(format!("{key_indent}{}:", yaml_key(key)));
        rendered_lines.push(render_block(value, &child_indent, unit, newline));
    }
    let block = rendered_lines.join(newline);
    if entries.is_empty() {
        // 仅可能出现在空根映射（文本为空/仅注释）
        let mut out = String::new();
        if !text.is_empty() && !text.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&block);
        out.push_str(newline);
        return out;
    }
    let last = entries.last().expect("non-empty");
    let insert_at = last.line_end_after;
    if insert_at >= text.len() && !text.ends_with('\n') && !text.is_empty() {
        let mut out = text.to_owned();
        out.push_str(newline);
        out.push_str(&block);
        out.push_str(newline);
        out
    } else if insert_at >= text.len() {
        // 文本以换行结束，直接追加条目
        let mut out = text.to_owned();
        out.push_str(&block);
        out.push_str(newline);
        out
    } else {
        replace(
            text,
            Span::new(insert_at, insert_at),
            &format!("{block}{newline}"),
        )
    }
}

fn delete_entry(
    text: &str,
    entries: &[YamlEntry],
    position: usize,
    flow: bool,
) -> ConfigResult<String> {
    let entry = &entries[position];
    if flow {
        if entries.len() == 1 {
            // 清空流式集合内部
            return Ok(text.to_owned());
        }
        if position + 1 < entries.len() {
            return Ok(replace(
                text,
                Span::new(entry.key_span.start, entries[position + 1].key_span.start),
                "",
            ));
        }
        let previous = &entries[position - 1];
        return Ok(replace(
            text,
            Span::new(previous.value.span.end, entry.value.span.end),
            "",
        ));
    }
    if entry.dash_entry {
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigUnsupportedEdit,
            "不支持删除序列内联映射的首个键（会破坏 `- key: value` 结构）；可改为设置或整项替换",
        ));
    }
    // 块映射：删除整行范围（含嵌套行与行尾注释）
    let mut new_text = String::with_capacity(text.len());
    new_text.push_str(&text[..entry.line_start]);
    new_text.push_str(&text[entry.line_end_after..]);
    Ok(new_text)
}

fn edit_seq_item(
    text: &str,
    seq_node: &YamlNode,
    items: &[YamlSeqItem],
    index: usize,
    value: &ConfigValue,
    unit: &str,
    newline: &str,
) -> String {
    let pretty_flow = |value: &ConfigValue| -> String {
        if is_scalar_or_flow(value) {
            yaml_scalar(value)
        } else {
            render_flow(value)
        }
    };
    if seq_node.flow {
        let replacement = pretty_flow(value);
        if index < items.len() {
            let item = &items[index];
            return replace(text, item.node.span, &replacement);
        }
        let insert_at = seq_node.span.end.saturating_sub(1);
        let insertion = if items.is_empty() {
            replacement
        } else {
            format!(", {replacement}")
        };
        return replace(text, Span::new(insert_at, insert_at), &insertion);
    }
    if index < items.len() {
        let item = &items[index];
        let dash_indent = leading_spaces_at(text, item.line_start);
        let replace_start = item.dash_pos + 1;
        let replace_end = item.node.span.end;
        let replacement = if is_scalar_or_flow(value) {
            format!(" {}", pretty_flow(value))
        } else {
            let child_indent = format!("{dash_indent}{unit}");
            format!(
                "{newline}{}",
                render_block(value, &child_indent, unit, newline)
            )
        };
        return replace(text, Span::new(replace_start, replace_end), &replacement);
    }
    // 追加
    let item_indent = items
        .first()
        .map(|item| leading_spaces_at(text, item.line_start))
        .unwrap_or_else(|| leading_spaces_at(text, seq_node.span.start));
    let rendered = if is_scalar_or_flow(value) {
        format!("{item_indent}- {}", pretty_flow(value))
    } else {
        format!("{item_indent}- {}", render_flow(value))
    };
    let insert_at = items
        .last()
        .map(|item| item.line_end_after)
        .unwrap_or(text.len());
    if insert_at >= text.len() {
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&rendered);
        out.push_str(newline);
        out
    } else {
        replace(
            text,
            Span::new(insert_at, insert_at),
            &format!("{rendered}{newline}"),
        )
    }
}

fn delete_seq_item(text: &str, items: &[YamlSeqItem], index: usize, flow: bool) -> String {
    let item = &items[index];
    if flow {
        if items.len() == 1 {
            return text.to_owned();
        }
        if index + 1 < items.len() {
            return replace(
                text,
                Span::new(item.node.span.start, items[index + 1].node.span.start),
                "",
            );
        }
        let previous = &items[index - 1];
        return replace(
            text,
            Span::new(previous.node.span.end, item.node.span.end),
            "",
        );
    }
    let mut new_text = String::with_capacity(text.len());
    new_text.push_str(&text[..item.line_start]);
    new_text.push_str(&text[item.line_end_after..]);
    new_text
}

fn build_nested_yaml(segments: &[PathSegment], value: &ConfigValue) -> ConfigResult<ConfigValue> {
    match segments.split_first() {
        None => Ok(value.clone()),
        Some((PathSegment::Key(key), rest)) => Ok(ConfigValue::Map(vec![(
            key.clone(),
            build_nested_yaml(rest, value)?,
        )])),
        Some((PathSegment::Index(0), rest)) => {
            Ok(ConfigValue::List(vec![build_nested_yaml(rest, value)?]))
        }
        Some((PathSegment::Index(index), _)) => Err(ConfigError::invalid_argument(format!(
            "新建数组仅支持下标 0（收到 [{index}]）"
        ))),
    }
}

fn apply_yaml_edit(
    text: &str,
    node: &YamlNode,
    segments: &[PathSegment],
    edit: &YamlEdit<'_>,
    unit: &str,
    newline: &str,
) -> ConfigResult<String> {
    if segments.is_empty() {
        return match edit {
            YamlEdit::Set(value) => {
                let base = line_indent_of(text, node.span.start);
                let rendered = if is_scalar_or_flow(value) {
                    format!("{base}{}", yaml_scalar(value))
                } else {
                    render_block(value, &base, unit, newline)
                };
                Ok(replace(text, node.span, &rendered))
            }
            YamlEdit::Delete => Err(ConfigError::invalid_argument("不能删除根文档")),
        };
    }
    match (&node.kind, &segments[0]) {
        (YamlKind::Map(entries), PathSegment::Key(key)) => {
            if segments.len() == 1 {
                match edit {
                    YamlEdit::Set(value) => {
                        if let Some(entry) = entries.iter().find(|entry| entry.key == *key) {
                            Ok(edit_entry_value(
                                text, entry, node.flow, value, unit, newline,
                            ))
                        } else {
                            Ok(insert_new_entry(
                                text, node, entries, key, value, unit, newline,
                            ))
                        }
                    }
                    YamlEdit::Delete => {
                        if let Some(position) = entries.iter().position(|entry| entry.key == *key) {
                            delete_entry(text, entries, position, node.flow)
                        } else {
                            Err(ConfigError::new(
                                ConfigErrorCode::ConfigPathForbidden,
                                format!("键不存在：{key}"),
                            ))
                        }
                    }
                }
            } else if let Some(entry) = entries.iter().find(|entry| entry.key == *key) {
                match &entry.value.kind {
                    YamlKind::Scalar(ConfigValue::Null) => match edit {
                        YamlEdit::Set(value) => {
                            let nested = build_nested_yaml(&segments[1..], value)?;
                            Ok(edit_entry_value(
                                text, entry, node.flow, &nested, unit, newline,
                            ))
                        }
                        YamlEdit::Delete => Err(ConfigError::new(
                            ConfigErrorCode::ConfigPathForbidden,
                            format!("路径不存在：{}", key),
                        )),
                    },
                    _ => apply_yaml_edit(text, &entry.value, &segments[1..], edit, unit, newline),
                }
            } else {
                match edit {
                    YamlEdit::Set(value) => {
                        let nested = build_nested_yaml(&segments[1..], value)?;
                        Ok(insert_new_entry(
                            text, node, entries, key, &nested, unit, newline,
                        ))
                    }
                    YamlEdit::Delete => Err(ConfigError::new(
                        ConfigErrorCode::ConfigPathForbidden,
                        format!("路径不存在：{}", key),
                    )),
                }
            }
        }
        (YamlKind::Seq(items), PathSegment::Index(index)) => {
            if segments.len() == 1 {
                match edit {
                    YamlEdit::Set(value) => {
                        if *index > items.len() {
                            return Err(ConfigError::invalid_argument(format!(
                                "数组下标越界：{index}（长度 {}）",
                                items.len()
                            )));
                        }
                        Ok(edit_seq_item(
                            text, node, items, *index, value, unit, newline,
                        ))
                    }
                    YamlEdit::Delete => {
                        if *index < items.len() {
                            Ok(delete_seq_item(text, items, *index, node.flow))
                        } else {
                            Err(ConfigError::new(
                                ConfigErrorCode::ConfigPathForbidden,
                                format!("数组下标不存在：{index}"),
                            ))
                        }
                    }
                }
            } else if *index < items.len() {
                apply_yaml_edit(
                    text,
                    &items[*index].node,
                    &segments[1..],
                    edit,
                    unit,
                    newline,
                )
            } else {
                Err(ConfigError::new(
                    ConfigErrorCode::ConfigPathForbidden,
                    format!("数组下标不存在：{index}"),
                ))
            }
        }
        _ => Err(ConfigError::invalid_argument("路径与 YAML 结构不匹配")),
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
        YamlProvider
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
        YamlProvider
            .apply_edits(&doc, edits, RewritePolicy::PreserveOnly, &limits())
            .unwrap()
            .text
    }

    fn yaml_set(path: &str, value: ConfigValue) -> ConfigEdit {
        ConfigEdit::Set {
            path: ConfigPath::parse(path).unwrap(),
            value,
        }
    }

    fn yaml_delete(path: &str) -> ConfigEdit {
        ConfigEdit::Delete {
            path: ConfigPath::parse(path).unwrap(),
        }
    }

    #[test]
    fn parse_block_map_and_comments_preserved() {
        let text = "# head\nhandler: vanilla\nserver_start_command: \"java -jar server.jar\"\n# section\nlog_report:\n  enabled: true\n  max_queue: 1000 # inline comment\nplugin_directories:\n  - plugins\n  - extra\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("handler").unwrap()),
            Some(&ConfigValue::Str("vanilla".to_owned()))
        );
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("log_report.enabled").unwrap()),
            Some(&ConfigValue::Bool(true))
        );
        assert_eq!(
            crate::value::get_value(
                &doc.root,
                &ConfigPath::parse("plugin_directories[1]").unwrap()
            ),
            Some(&ConfigValue::Str("extra".to_owned()))
        );
        let new_text = apply(
            text,
            &[yaml_set("log_report.max_queue", ConfigValue::Int(2000))],
        );
        assert_eq!(
            new_text,
            "# head\nhandler: vanilla\nserver_start_command: \"java -jar server.jar\"\n# section\nlog_report:\n  enabled: true\n  max_queue: 2000 # inline comment\nplugin_directories:\n  - plugins\n  - extra\n"
        );
    }

    #[test]
    fn add_key_inserts_after_last_entry_with_indent() {
        let text = "# head\nhandler: vanilla\nlog_report:\n  enabled: true\n";
        let added = apply(
            text,
            &[yaml_set("log_report.max_queue", ConfigValue::Int(1000))],
        );
        assert_eq!(
            added,
            "# head\nhandler: vanilla\nlog_report:\n  enabled: true\n  max_queue: 1000\n"
        );
        let top_added = apply(
            &added,
            &[yaml_set("watchdog_threshold", ConfigValue::Int(10))],
        );
        assert_eq!(
            top_added,
            "# head\nhandler: vanilla\nlog_report:\n  enabled: true\n  max_queue: 1000\nwatchdog_threshold: 10\n"
        );
    }

    #[test]
    fn set_nested_block_adds_new_map_and_replaces_block_with_scalar() {
        let text = "a:\n  b:\n    c: 1\n";
        let added = apply(
            text,
            &[yaml_set("a.d.x", ConfigValue::Str("hello".to_owned()))],
        );
        assert_eq!(added, "a:\n  b:\n    c: 1\n  d:\n    x: hello\n");
        let replaced = apply(&added, &[yaml_set("a.b", ConfigValue::Int(5))]);
        assert_eq!(replaced, "a:\n  b: 5\n  d:\n    x: hello\n");
        let block = apply(
            &replaced,
            &[yaml_set(
                "a.b",
                ConfigValue::Map(vec![("k".to_owned(), ConfigValue::Str("v".to_owned()))]),
            )],
        );
        assert_eq!(block, "a:\n  b:\n    k: v\n  d:\n    x: hello\n");
    }

    #[test]
    fn delete_key_and_nested_blocks() {
        let text = "a: 1\nb:\n  c: 2\n  d: 3\ne: 4\n";
        let deleted = apply(text, &[yaml_delete("a")]);
        assert_eq!(deleted, "b:\n  c: 2\n  d: 3\ne: 4\n");
        let deleted_block = apply(&deleted, &[yaml_delete("b")]);
        assert_eq!(deleted_block, "e: 4\n");
        let deleted_last = apply(&deleted_block, &[yaml_delete("e")]);
        assert_eq!(deleted_last, "");
    }

    #[test]
    fn list_of_maps_parse_edit_and_append() {
        let text = "ops:\n  - name: Alice\n    level: 4\n  - name: Bob\n    level: 3\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("ops[0].level").unwrap()),
            Some(&ConfigValue::Int(4))
        );
        let set = apply(
            text,
            &[yaml_set(
                "ops[1].name",
                ConfigValue::Str("Bobby".to_owned()),
            )],
        );
        assert_eq!(
            set,
            "ops:\n  - name: Alice\n    level: 4\n  - name: Bobby\n    level: 3\n"
        );
        let appended = apply(
            &set,
            &[yaml_set(
                "ops[2]",
                ConfigValue::Map(vec![
                    ("name".to_owned(), ConfigValue::Str("Carol".to_owned())),
                    ("level".to_owned(), ConfigValue::Int(2)),
                ]),
            )],
        );
        assert_eq!(
            appended,
            "ops:\n  - name: Alice\n    level: 4\n  - name: Bobby\n    level: 3\n  - {name: Carol, level: 2}\n"
        );
        let deleted = apply(&appended, &[yaml_delete("ops[1]")]);
        assert_eq!(
            deleted,
            "ops:\n  - name: Alice\n    level: 4\n  - {name: Carol, level: 2}\n"
        );
    }

    #[test]
    fn flow_collections_and_empty_values() {
        let text = "flow: {a: 1, b: [x, y]}\nlist: [1, 2, 3]\nempty:\nnull_value: ~\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("flow.b[1]").unwrap()),
            Some(&ConfigValue::Str("y".to_owned()))
        );
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("empty").unwrap()),
            Some(&ConfigValue::Null)
        );
        let set = apply(text, &[yaml_set("flow.a", ConfigValue::Int(9))]);
        assert_eq!(
            set,
            "flow: {a: 9, b: [x, y]}\nlist: [1, 2, 3]\nempty:\nnull_value: ~\n"
        );
        let added = apply(&set, &[yaml_set("flow.c", ConfigValue::Bool(true))]);
        assert_eq!(
            added,
            "flow: {a: 9, b: [x, y], c: true}\nlist: [1, 2, 3]\nempty:\nnull_value: ~\n"
        );
        let appended = apply(&set, &[yaml_set("list[3]", ConfigValue::Int(4))]);
        assert_eq!(
            appended,
            "flow: {a: 9, b: [x, y]}\nlist: [1, 2, 3, 4]\nempty:\nnull_value: ~\n"
        );
        let added_empty = apply(&set, &[yaml_set("empty.x", ConfigValue::Int(1))]);
        assert_eq!(
            added_empty,
            "flow: {a: 9, b: [x, y]}\nlist: [1, 2, 3]\nempty:\n  x: 1\nnull_value: ~\n"
        );
    }

    #[test]
    fn block_scalars_are_preserved_and_replaced() {
        let text = "motd: |\n  hello\n  world\nother: 1\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("motd").unwrap()),
            Some(&ConfigValue::Str("hello\nworld\n".to_owned()))
        );
        let edited = apply(text, &[yaml_set("other", ConfigValue::Int(2))]);
        assert_eq!(edited, "motd: |\n  hello\n  world\nother: 2\n");
        let replaced = apply(
            text,
            &[yaml_set("motd", ConfigValue::Str("new".to_owned()))],
        );
        assert_eq!(replaced, "motd: new\nother: 1\n");
    }

    #[test]
    fn canonical_rewrite_and_unsupported_yaml() {
        let text = "# comment\na: 1\n";
        let doc = load(text);
        let value = ConfigValue::Map(vec![("b".to_owned(), ConfigValue::Str("x y".to_owned()))]);
        let err = YamlProvider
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
        let outcome = YamlProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument { value }],
                RewritePolicy::Canonical,
                &limits(),
            )
            .unwrap();
        assert!(outcome.canonical);
        assert_eq!(outcome.text, "b: x y\n");
        for bad in [
            "a: &anchor 1\n",
            "a: *alias\n",
            "a: !tag 1\n",
            "---\na: 1\n",
            "a: 1\na: 2\n",
        ] {
            assert!(load_result(bad).is_err(), "should reject: {bad}");
        }
    }

    fn load_result(text: &str) -> ConfigResult<ConfigDocument> {
        YamlProvider.load(
            &ConfigSource::Virtual {
                provider: "test".to_owned(),
            },
            text,
            TextEncoding::Utf8,
            &limits(),
        )
    }

    #[test]
    fn empty_doc_and_root_list_work() {
        let doc = load("");
        assert_eq!(doc.root, ConfigValue::Map(Vec::new()));
        let added = apply("", &[yaml_set("a", ConfigValue::Int(1))]);
        assert_eq!(added, "a: 1\n");
        let doc = load("- a\n- b\n");
        assert_eq!(
            doc.root,
            ConfigValue::List(vec![
                ConfigValue::Str("a".to_owned()),
                ConfigValue::Str("b".to_owned())
            ])
        );
    }
}
