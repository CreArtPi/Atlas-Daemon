//! 日志：行切分、混合编码解码、行解析。
//!
//! 由 S0 第 1 条线探针（`spike/proc-parse`）验证后迁入主干；语义见
//! 《Atlas-MCDR-rust》FR-EVT-08 与 FR-XS-16。

pub mod encoding;
pub mod parser;

pub use encoding::{decode_line_bytes, decode_stream, DecodedLine, DetectedEncoding, LineSplitter};
pub use parser::{parse_decoded, parse_stream, LogLevel, LogLine};
