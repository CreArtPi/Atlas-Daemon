//! 日志行解析：保留原始行，按常见服务端输出提取时间、线程、等级与消息。

use crate::log::encoding::{decode_line_bytes, DetectedEncoding, LineSplitter};

/// 日志等级；无法识别时为 `Unknown`，不丢弃原文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
    Unknown,
}

/// 一条日志（对应 MCDR `Info` 的最小字段集，原文始终保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// 原始行（已解码，去掉行尾换行与 `\r`）。
    pub raw: String,
    /// 形如 `12:34:56` 的时间；仅当行首为 `[..]` 时填写。
    pub timestamp: Option<String>,
    /// 线程名（`[Server thread/INFO]` 中的 `Server thread`）；格式为 `[INFO]` 时为 `None`。
    pub thread: Option<String>,
    /// 等级；解析不出来时为 `Unknown`。
    pub level: LogLevel,
    /// 去掉时间、线程与等级前缀后的消息；无法识别格式时取整行去首尾空白。
    pub message: String,
    /// 该行字节的解码方式。
    pub encoding: DetectedEncoding,
    /// 有损解码标记。
    pub had_errors: bool,
}

fn parse_level(s: &str) -> LogLevel {
    match s.trim().to_ascii_uppercase().as_str() {
        "TRACE" | "FINEST" | "FINER" => LogLevel::Trace,
        "DEBUG" | "FINE" => LogLevel::Debug,
        "INFO" => LogLevel::Info,
        "WARN" | "WARNING" => LogLevel::Warn,
        "ERROR" | "SEVERE" => LogLevel::Error,
        "FATAL" => LogLevel::Fatal,
        _ => LogLevel::Unknown,
    }
}

/// 取出行首的 `[inner]`，成功时返回 inner 并把 `rest` 推进到 `]` 之后。
fn take_bracket<'a>(rest: &mut &'a str) -> Option<&'a str> {
    if !rest.starts_with('[') {
        return None;
    }
    let end = rest.find(']')?;
    let inner = &rest[1..end];
    *rest = &rest[end + 1..];
    Some(inner)
}

/// 解析一行已解码文本。
///
/// 识别两种常见前缀：
/// - `[HH:MM:SS] [Thread/LEVEL]: message`
/// - `[HH:MM:SS] [LEVEL]: message`
///
/// 其余形态按原始行保留：`message` 取整行去首尾空白，等级为 `Unknown`。
pub fn parse_decoded(raw: &str, encoding: DetectedEncoding, had_errors: bool) -> LogLine {
    let raw_line = raw.trim_end_matches(['\r', '\n']);
    let trimmed = raw_line.trim();
    let base = |message: String,
                timestamp: Option<String>,
                thread: Option<String>,
                level: LogLevel| LogLine {
        raw: raw_line.to_owned(),
        timestamp,
        thread,
        level,
        message,
        encoding,
        had_errors,
    };

    let mut rest = trimmed;
    let Some(ts) = take_bracket(&mut rest) else {
        return base(trimmed.to_owned(), None, None, LogLevel::Unknown);
    };
    // 时间候选只接受形如 HH:MM:SS 的值，避免把普通 `[foo]` 误当时间。
    if ts.len() != 8 || ts.as_bytes().get(2) != Some(&b':') || ts.as_bytes().get(5) != Some(&b':') {
        return base(trimmed.to_owned(), None, None, LogLevel::Unknown);
    }

    let timestamp = Some(ts.to_owned());
    let mut thread = None;
    let mut level = LogLevel::Unknown;

    let after_ws = rest.trim_start();
    if after_ws.starts_with('[') {
        let mut r2 = after_ws;
        if let Some(inner) = take_bracket(&mut r2) {
            match inner.rsplit_once('/') {
                Some((th, lv)) => {
                    thread = Some(th.to_owned());
                    level = parse_level(lv);
                }
                None => level = parse_level(inner),
            }
            rest = r2;
        } else {
            rest = after_ws;
        }
    } else {
        rest = after_ws;
    }

    let message = rest.trim_start_matches([':', ' ']).trim().to_owned();
    let message = if message.is_empty() {
        trimmed.to_owned()
    } else {
        message
    };
    base(message, timestamp, thread, level)
}

/// 把整段字节流切行、解码并解析（测试与基准用）。
pub fn parse_stream(bytes: &[u8]) -> Vec<LogLine> {
    let mut splitter = LineSplitter::new();
    let mut raw_lines = splitter.push(bytes);
    if let Some(last) = splitter.finish() {
        raw_lines.push(last);
    }
    raw_lines
        .iter()
        .map(|raw| {
            let d = decode_line_bytes(raw);
            parse_decoded(&d.text, d.encoding, d.had_errors)
        })
        .collect()
}
