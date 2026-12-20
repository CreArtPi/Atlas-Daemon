//! JSON 值编解码（手写，无外部依赖；用于 CLI/事件/请求/配置 Provider）。
//!
//! 严格 JSON：支持对象/数组/字符串（含 `\uXXXX` 与代理对）/数字/布尔/null；
//! 不支持注释、尾逗号、NaN/Infinity（与配置 Provider 一致）。

use atlas_core::config::ConfigValue;

use crate::document::TextStyle;
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};

/// 紧凑 JSON。
pub fn to_json(value: &ConfigValue) -> String {
    let style = TextStyle {
        indent: "  ".to_owned(),
        newline: "\n".to_owned(),
        pretty: false,
    };
    render_json_value(value, &style, "")
}

/// 美化 JSON（2 空格缩进 + `\n`）。
pub fn to_json_pretty(value: &ConfigValue) -> String {
    let style = TextStyle {
        indent: "  ".to_owned(),
        newline: "\n".to_owned(),
        pretty: true,
    };
    render_json_value(value, &style, "")
}

/// 按给定风格渲染 JSON 值；`base_indent` 为当前值所在行的缩进前缀（多行值的闭合行使用）。
pub fn render_json_value(value: &ConfigValue, style: &TextStyle, base_indent: &str) -> String {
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
        ConfigValue::Str(text) => render_string(text),
        ConfigValue::List(items) => {
            if items.is_empty() {
                return "[]".to_owned();
            }
            if !style.pretty {
                return format!(
                    "[{}]",
                    items
                        .iter()
                        .map(|item| render_json_value(item, style, ""))
                        .collect::<Vec<_>>()
                        .join(",")
                );
            }
            let child_indent = format!("{base_indent}{}", style.indent);
            let body = items
                .iter()
                .map(|item| {
                    format!(
                        "{child_indent}{}",
                        render_json_value(item, style, &child_indent)
                    )
                })
                .collect::<Vec<_>>()
                .join(&format!(",{}", style.newline));
            format!("[{}{body}{}{base_indent}]", style.newline, style.newline)
        }
        ConfigValue::Map(entries) => {
            if entries.is_empty() {
                return "{}".to_owned();
            }
            if !style.pretty {
                return format!(
                    "{{{}}}",
                    entries
                        .iter()
                        .map(|(key, item)| format!(
                            "{}:{}",
                            render_string(key),
                            render_json_value(item, style, "")
                        ))
                        .collect::<Vec<_>>()
                        .join(",")
                );
            }
            let child_indent = format!("{base_indent}{}", style.indent);
            let body = entries
                .iter()
                .map(|(key, item)| {
                    format!(
                        "{child_indent}{}: {}",
                        render_string(key),
                        render_json_value(item, style, &child_indent)
                    )
                })
                .collect::<Vec<_>>()
                .join(&format!(",{}", style.newline));
            format!("{{{}{body}{}{base_indent}}}", style.newline, style.newline)
        }
    }
}

/// 渲染 JSON 字符串字面量（含转义）。
pub fn render_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// 解析 JSON 文本为 `ConfigValue`（限制：默认 2 MiB、深度 32、条目 100000）。
pub fn parse_value(text: &str) -> ConfigResult<ConfigValue> {
    let limits = crate::provider::Limits::default();
    let doc = crate::providers::json::parse_document(text, &limits)?;
    Ok(doc.value)
}

/// 解析 JSON 文本（带错误定位）。
pub fn parse_value_with_limits(
    text: &str,
    limits: &crate::provider::Limits,
) -> ConfigResult<ConfigValue> {
    let doc = crate::providers::json::parse_document(text, limits)?;
    Ok(doc.value)
}

/// 把 JSON 解析错误归类为 `CONFIG_PARSE_ERROR`（保留位置信息）。
pub fn parse_error(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigParseError, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_and_escapes() {
        let value = ConfigValue::Map(vec![
            ("s".to_owned(), ConfigValue::Str("a\"b\\c\n".to_owned())),
            ("n".to_owned(), ConfigValue::Int(-3)),
            ("f".to_owned(), ConfigValue::Float(1.5)),
            (
                "l".to_owned(),
                ConfigValue::List(vec![ConfigValue::Bool(true), ConfigValue::Null]),
            ),
        ]);
        let text = to_json(&value);
        assert_eq!(text, r#"{"s":"a\"b\\c\n","n":-3,"f":1.5,"l":[true,null]}"#);
        assert_eq!(parse_value(&text).unwrap(), value);
        let pretty = to_json_pretty(&value);
        assert!(pretty.contains("\n  \"s\""));
        assert_eq!(parse_value(&pretty).unwrap(), value);
    }

    #[test]
    fn json_rejects_invalid() {
        for bad in [
            "{",
            "{\"a\":1,}",
            "{\"a\":1} trailing",
            "// comment\n{}",
            "{\"a\":01}",
            "{\"a\":NaN}",
            "{\"a\":1,\"a\":2}",
            "\"\\ud800\"",
            "[1,2",
        ] {
            assert!(parse_value(bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn json_depth_limit() {
        let mut text = String::new();
        for _ in 0..40 {
            text.push('[');
        }
        text.push('1');
        for _ in 0..40 {
            text.push(']');
        }
        let err = parse_value(&text).unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigParseError, "{err}");
    }
}
