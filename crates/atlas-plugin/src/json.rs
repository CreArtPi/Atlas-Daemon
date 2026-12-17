//! 插件配置的 JSON 编解码（`atlas.config_get_json` / `config_set_json`）。
//!
//! 与 `atlas_core::config::ConfigValue` 互转；仅支持 JSON 子集（无注释/尾逗号），
//! 长度与嵌套深度由调用方/解析器限制（≤64 KiB、≤32 层）。

use atlas_core::config::ConfigValue;

const MAX_DEPTH: usize = 32;

/// 把配置值渲染为 JSON 文本（`Null`/`Bool`/`Int`/`Float`/`Str`/`List`/`Map`；
/// 非有限浮点数渲染为 `null`）。
pub fn to_json(value: &ConfigValue) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &ConfigValue, out: &mut String) {
    match value {
        ConfigValue::Null => out.push_str("null"),
        ConfigValue::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        ConfigValue::Int(number) => out.push_str(&number.to_string()),
        ConfigValue::Float(number) => {
            if number.is_finite() {
                out.push_str(&number.to_string());
            } else {
                out.push_str("null");
            }
        }
        ConfigValue::Str(text) => write_string(text, out),
        ConfigValue::List(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        ConfigValue::Map(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(item, out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// 解析 JSON 文本为配置值；非法 JSON 返回可读错误。
pub fn parse_json(text: &str) -> Result<ConfigValue, String> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("JSON 尾部有多余内容（位置 {}）", parser.pos));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("JSON 位置 {} 期望 `{}`", self.pos, byte as char))
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<ConfigValue, String> {
        if depth > MAX_DEPTH {
            return Err("JSON 嵌套过深（上限 32 层）".to_owned());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal("null", ConfigValue::Null),
            Some(b't') => self.parse_literal("true", ConfigValue::Bool(true)),
            Some(b'f') => self.parse_literal("false", ConfigValue::Bool(false)),
            Some(b'"') => self.parse_string().map(ConfigValue::Str),
            Some(b'[') => self.parse_array(depth),
            Some(b'{') => self.parse_object(depth),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(format!(
                "JSON 位置 {} 出现意外字符 `{}`",
                self.pos, other as char
            )),
            None => Err("JSON 意外结束".to_owned()),
        }
    }

    fn parse_literal(&mut self, literal: &str, value: ConfigValue) -> Result<ConfigValue, String> {
        if self.bytes[self.pos..].starts_with(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(format!("JSON 位置 {} 非法字面量", self.pos))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<ConfigValue, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(ConfigValue::List(items));
        }
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(ConfigValue::List(items));
                }
                _ => return Err(format!("JSON 位置 {} 数组缺少 `,` 或 `]`", self.pos)),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<ConfigValue, String> {
        self.expect(b'{')?;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(ConfigValue::Map(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            let value = self.parse_value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(ConfigValue::Map(entries));
                }
                _ => return Err(format!("JSON 位置 {} 对象缺少 `,` 或 `}}`", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err("JSON 字符串未闭合".to_owned());
            };
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(escape) = self.peek() else {
                        return Err("JSON 字符串转义不完整".to_owned());
                    };
                    self.pos += 1;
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
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // 代理对：需要后续 `\uXXXX` 低代理。
                                if self.peek() != Some(b'\\')
                                    || self.bytes.get(self.pos + 1) != Some(&b'u')
                                {
                                    return Err("JSON 代理对不完整".to_owned());
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err("JSON 低代理非法".to_owned());
                                }
                                let combined = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                let Some(ch) = char::from_u32(combined) else {
                                    return Err("JSON Unicode 转义非法".to_owned());
                                };
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err("JSON 低代理缺少高代理".to_owned());
                            } else {
                                let Some(ch) = char::from_u32(code) else {
                                    return Err("JSON Unicode 转义非法".to_owned());
                                };
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(format!("JSON 转义 `\\{}` 非法", other as char));
                        }
                    }
                }
                b if b < 0x20 => {
                    return Err(format!("JSON 字符串含未转义控制字符（位置 {}）", self.pos));
                }
                _ => {
                    // 按 UTF-8 解码单个字符（输入是 &str，边界安全）。
                    let start = self.pos - 1;
                    let width = utf8_width(byte);
                    let end = start + width;
                    if end > self.bytes.len() {
                        return Err("JSON 字符串 UTF-8 不完整".to_owned());
                    }
                    let Some(chunk) = std::str::from_utf8(&self.bytes[start..end]).ok() else {
                        return Err("JSON 字符串 UTF-8 非法".to_owned());
                    };
                    out.push_str(chunk);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("JSON Unicode 转义不完整".to_owned());
        }
        let mut value = 0u32;
        for offset in 0..4 {
            let byte = self.bytes[self.pos + offset];
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                _ => return Err("JSON Unicode 转义含非十六进制字符".to_owned()),
            };
            value = (value << 4) | digit;
        }
        self.pos += 4;
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<ConfigValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("JSON 位置 {start} 数字非法")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON 位置 {} 小数点后缺少数字", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON 位置 {} 指数缺少数字", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text =
            std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "JSON 数字非法")?;
        if is_float {
            let value: f64 = text
                .parse()
                .map_err(|_| format!("JSON 浮点数 `{text}` 非法"))?;
            if !value.is_finite() {
                return Err(format!("JSON 浮点数 `{text}` 溢出"));
            }
            Ok(ConfigValue::Float(value))
        } else {
            match text.parse::<i64>() {
                Ok(value) => Ok(ConfigValue::Int(value)),
                Err(_) => {
                    let value: f64 = text
                        .parse()
                        .map_err(|_| format!("JSON 整数 `{text}` 非法"))?;
                    if !value.is_finite() {
                        return Err(format!("JSON 数字 `{text}` 溢出"));
                    }
                    Ok(ConfigValue::Float(value))
                }
            }
        }
    }
}

fn utf8_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_values() {
        let value = ConfigValue::Map(vec![
            ("a".to_owned(), ConfigValue::Int(1)),
            (
                "b".to_owned(),
                ConfigValue::List(vec![ConfigValue::Bool(true), ConfigValue::Null]),
            ),
            ("c".to_owned(), ConfigValue::Str("x\"y\n".to_owned())),
            ("d".to_owned(), ConfigValue::Float(1.5)),
        ]);
        let text = to_json(&value);
        assert_eq!(text, r#"{"a":1,"b":[true,null],"c":"x\"y\n","d":1.5}"#);
        assert_eq!(parse_json(&text).unwrap(), value);
    }

    #[test]
    fn json_parse_errors_and_unicode() {
        assert_eq!(
            parse_json(r#""\u4f60\u597d""#).unwrap(),
            ConfigValue::Str("你好".to_owned())
        );
        assert_eq!(
            parse_json(r#""\ud83d\ude00""#).unwrap(),
            ConfigValue::Str("😀".to_owned())
        );
        assert!(parse_json("{").is_err());
        assert!(parse_json("[1,]").is_err());
        assert!(parse_json("1 2").is_err());
        assert!(parse_json("[1] trailing").is_err());
        assert!(parse_json("[".repeat(40).as_str()).is_err());
    }
}
