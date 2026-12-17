//! 节点协议错误码与错误帧（WP-A A-4、§5.2）。
//!
//! - 错误码命名空间：`NP.<域>.<原因>`；域取 `proto`、`auth`、`perm`、`limit`、`impl`、
//!   `node`、`console`、`file`、`log`、`bus`（`proto` 为节点协议层专属）；
//! - 到 §6.2 HTTP 契约的映射：`proto` → `bus`，同名域保持，未知域 → `ATLAS.impl.unknown`；
//!   原因段可由调用方传入已知原因表，未登记原因映射为 `ATLAS.<映射域>.unknown`；
//! - 错误帧类型固定为 `0xE0`，载荷为 CBOR 映射：`code`、`message`、`detail`、`retryable`
//!   四个必有键与可选 `ref`。

use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::frame::{types, Frame, FrameError};

/// 节点协议层允许的域（A-4）。
pub const NP_DOMAINS: [&str; 10] = [
    "proto", "auth", "perm", "limit", "impl", "node", "console", "file", "log", "bus",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorCodeError {
    MissingPrefix,
    MissingParts,
    InvalidDomain(String),
    InvalidReason(String),
}

impl fmt::Display for ErrorCodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorCodeError::MissingPrefix => write!(f, "error code must start with `NP.`"),
            ErrorCodeError::MissingParts => write!(f, "error code must be `NP.<domain>.<reason>`"),
            ErrorCodeError::InvalidDomain(d) => write!(f, "invalid NP domain: {d:?}"),
            ErrorCodeError::InvalidReason(r) => write!(f, "invalid NP reason: {r:?}"),
        }
    }
}

impl std::error::Error for ErrorCodeError {}

fn is_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// `NP.<域>.<原因>` 错误码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorCode {
    pub domain: String,
    pub reason: String,
}

impl ErrorCode {
    /// 由域与原因构造；只校验形状（小写 ASCII 标识），不限制域必须在 [`NP_DOMAINS`] 内，
    /// 以便表示对端发来的未知域并映射为 `ATLAS.impl.unknown`。
    pub fn new(domain: &str, reason: &str) -> Result<Self, ErrorCodeError> {
        if !is_ident(domain) {
            return Err(ErrorCodeError::InvalidDomain(domain.to_owned()));
        }
        if !is_ident(reason) {
            return Err(ErrorCodeError::InvalidReason(reason.to_owned()));
        }
        Ok(Self {
            domain: domain.to_owned(),
            reason: reason.to_owned(),
        })
    }

    pub fn proto(reason: &str) -> Result<Self, ErrorCodeError> {
        Self::new("proto", reason)
    }

    pub fn parse(code: &str) -> Result<Self, ErrorCodeError> {
        let rest = code
            .strip_prefix("NP.")
            .ok_or(ErrorCodeError::MissingPrefix)?;
        let (domain, reason) = rest.split_once('.').ok_or(ErrorCodeError::MissingParts)?;
        if reason.contains('.') {
            return Err(ErrorCodeError::InvalidReason(reason.to_owned()));
        }
        Self::new(domain, reason)
    }

    pub fn is_known_domain(&self) -> bool {
        NP_DOMAINS.contains(&self.domain.as_str())
    }

    fn mapped_domain(&self) -> Option<&'static str> {
        if self.domain == "proto" {
            Some("bus")
        } else {
            NP_DOMAINS.iter().find(|d| **d == self.domain).copied()
        }
    }

    /// 映射到 §6.2 的 HTTP 错误码：`proto`→`bus`，同名域保持原样，未知域→`ATLAS.impl.unknown`。
    pub fn http_code(&self) -> String {
        match self.mapped_domain() {
            Some(domain) => format!("ATLAS.{domain}.{}", self.reason),
            None => "ATLAS.impl.unknown".to_owned(),
        }
    }

    /// 带已知原因表的映射：域未知→`ATLAS.impl.unknown`；原因未登记→`ATLAS.<映射域>.unknown`。
    pub fn http_code_checked(&self, known_reasons: &[&str]) -> String {
        match self.mapped_domain() {
            None => "ATLAS.impl.unknown".to_owned(),
            Some(domain) => {
                if known_reasons.contains(&self.reason.as_str()) {
                    format!("ATLAS.{domain}.{}", self.reason)
                } else {
                    format!("ATLAS.{domain}.unknown")
                }
            }
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NP.{}.{}", self.domain, self.reason)
    }
}

/// 错误帧载荷。
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    /// 错误上下文映射，缺省为空映射。
    pub detail: Cbor,
    pub retryable: bool,
    /// 触发本条错误的消息中可用于关联的标识（CBOR 键 `ref`）。
    pub reference: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolErrorError {
    Cbor(CborError),
    Frame(FrameError),
    Code(ErrorCodeError),
    NotErrorFrame(u8),
    MissingField(&'static str),
    InvalidField(&'static str),
}

impl fmt::Display for ProtocolErrorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolErrorError::Cbor(e) => write!(f, "error frame CBOR error: {e}"),
            ProtocolErrorError::Frame(e) => write!(f, "error frame error: {e}"),
            ProtocolErrorError::Code(e) => write!(f, "invalid error code: {e}"),
            ProtocolErrorError::NotErrorFrame(kind) => {
                write!(f, "frame kind 0x{kind:02X} is not an error frame")
            }
            ProtocolErrorError::MissingField(field) => {
                write!(f, "error frame missing field `{field}`")
            }
            ProtocolErrorError::InvalidField(field) => {
                write!(f, "error frame field `{field}` has invalid type")
            }
        }
    }
}

impl std::error::Error for ProtocolErrorError {}

impl From<CborError> for ProtocolErrorError {
    fn from(value: CborError) -> Self {
        ProtocolErrorError::Cbor(value)
    }
}

impl From<FrameError> for ProtocolErrorError {
    fn from(value: FrameError) -> Self {
        ProtocolErrorError::Frame(value)
    }
}

impl From<ErrorCodeError> for ProtocolErrorError {
    fn from(value: ErrorCodeError) -> Self {
        ProtocolErrorError::Code(value)
    }
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Cbor::Map(Vec::new()),
            retryable,
            reference: None,
        }
    }

    pub fn with_detail(mut self, detail: Cbor) -> Self {
        self.detail = detail;
        self
    }

    pub fn with_reference(mut self, reference: impl Into<String>) -> Self {
        self.reference = Some(reference.into());
        self
    }

    /// 编码为错误帧载荷（CBOR 映射）。
    pub fn encode_payload(&self) -> Result<Vec<u8>, ProtocolErrorError> {
        if !matches!(self.detail, Cbor::Map(_)) {
            return Err(ProtocolErrorError::InvalidField("detail"));
        }
        let mut entries = vec![
            (Cbor::text("code"), Cbor::text(self.code.to_string())),
            (Cbor::text("message"), Cbor::text(self.message.clone())),
            (Cbor::text("detail"), self.detail.clone()),
            (Cbor::text("retryable"), Cbor::Bool(self.retryable)),
        ];
        if let Some(reference) = &self.reference {
            entries.push((Cbor::text("ref"), Cbor::text(reference.clone())));
        }
        Ok(Cbor::Map(entries).encode())
    }

    /// 从错误帧载荷解码。
    pub fn decode_payload(bytes: &[u8]) -> Result<Self, ProtocolErrorError> {
        let value = Cbor::decode(bytes)?;
        if !matches!(value, Cbor::Map(_)) {
            return Err(ProtocolErrorError::InvalidField("payload"));
        }
        let code_text = value
            .get("code")
            .and_then(Cbor::as_text)
            .ok_or(ProtocolErrorError::MissingField("code"))?;
        let code = ErrorCode::parse(code_text)?;
        let message = value
            .get("message")
            .and_then(Cbor::as_text)
            .ok_or(ProtocolErrorError::MissingField("message"))?
            .to_owned();
        let detail = value
            .get("detail")
            .cloned()
            .ok_or(ProtocolErrorError::MissingField("detail"))?;
        if !matches!(detail, Cbor::Map(_)) {
            return Err(ProtocolErrorError::InvalidField("detail"));
        }
        let retryable = value
            .get("retryable")
            .and_then(Cbor::as_bool)
            .ok_or(ProtocolErrorError::MissingField("retryable"))?;
        let reference = match value.get("ref") {
            None => None,
            Some(v) => Some(
                v.as_text()
                    .ok_or(ProtocolErrorError::InvalidField("ref"))?
                    .to_owned(),
            ),
        };
        Ok(Self {
            code,
            message,
            detail,
            retryable,
            reference,
        })
    }

    /// 编码为错误帧（类型 `0xE0`）。
    pub fn to_frame(&self) -> Result<Frame, ProtocolErrorError> {
        Ok(Frame::new(types::ERROR, self.encode_payload()?)?)
    }

    /// 从错误帧还原；帧类型不是 `0xE0` 时返回 [`ProtocolErrorError::NotErrorFrame`]。
    pub fn from_frame(frame: &Frame) -> Result<Self, ProtocolErrorError> {
        if frame.kind != types::ERROR {
            return Err(ProtocolErrorError::NotErrorFrame(frame.kind));
        }
        Self::decode_payload(&frame.payload)
    }
}
