//! 行切分与混合编码容错。

use encoding_rs::{GB18030, UTF_8};

/// 一行字节的解码结果分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedEncoding {
    /// 整行是合法 UTF-8。
    Utf8,
    /// 整行不是合法 UTF-8，但按 GB18030（GBK 超集）可无损解码。
    Gb18030,
    /// 两种编码都无法无损解码，已做有损替换。
    Lossy,
}

/// 一行解码后的文本与容错标记。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedLine {
    pub text: String,
    pub encoding: DetectedEncoding,
    pub had_errors: bool,
}

/// 解码单行字节：先 UTF-8，再 GB18030；都失败时按 UTF-8 有损解码并标记 `had_errors`。
///
/// 混合编码按行判定：同一流中 UTF-8 行与 GBK 行可共存；同一行内混用两种编码无法无损还原，
/// 按有损处理并保留替换字符。行首 UTF-8 BOM 会被去掉。
pub fn decode_line_bytes(bytes: &[u8]) -> DecodedLine {
    let mut b = bytes;
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        b = &b[3..];
    }
    if let Ok(s) = std::str::from_utf8(b) {
        return DecodedLine {
            text: s.to_owned(),
            encoding: DetectedEncoding::Utf8,
            had_errors: false,
        };
    }
    let (cow, _, had_errors) = GB18030.decode(b);
    if !had_errors {
        return DecodedLine {
            text: cow.into_owned(),
            encoding: DetectedEncoding::Gb18030,
            had_errors: false,
        };
    }
    let (cow, _, _) = UTF_8.decode(b);
    DecodedLine {
        text: cow.into_owned(),
        encoding: DetectedEncoding::Lossy,
        had_errors: true,
    }
}

/// 流式切行器：按 `\n` 切分，去掉行尾 `\r`（兼容 CRLF、LF 混用），不要求最后一行有换行。
#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一段字节，返回其中已经完整的行（不含行尾 `\n` / `\r`）。
    ///
    /// 线性扫描 + 一次 compact，避免逐行 `drain` 整段缓冲造成的 O(n²)。
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0usize;
        while let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let mut line = self.buf[start..end].to_vec();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            out.push(line);
            start = end + 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        out
    }

    /// 流结束时取出末尾没有换行的残行。
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            return None;
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }
}

/// 把整段字节流切行并逐行解码（测试与基准用）。
pub fn decode_stream(bytes: &[u8]) -> Vec<DecodedLine> {
    let mut splitter = LineSplitter::new();
    let mut raw_lines = splitter.push(bytes);
    if let Some(last) = splitter.finish() {
        raw_lines.push(last);
    }
    raw_lines.iter().map(|l| decode_line_bytes(l)).collect()
}
