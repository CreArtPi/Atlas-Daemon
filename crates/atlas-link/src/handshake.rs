//! 握手消息与协商（§5.1 握手六步、A-1/A-3/A-4）。
//!
//! - 消息：Register、Hello、Challenge、Signed、SessionOk，以及会话恢复 `SessionResume`、
//!   版本拒绝 `HelloReject`；均以 CBOR 映射承载，帧类型见 [`crate::frame::types`]。
//! - 版本协商：主版本不兼容则拒绝并给出支持列表；次版本差异按能力交集降级运行。
//! - 状态机在 [`crate::session`]（NodeHandshake / ModuleHandshake）。
//! - 密码学通过 [`Identity`] / [`SignatureVerifier`] 注入；本 crate 不内置具体算法
//!   （节点私钥与签名算法属 FR-XS-24，后续增量接入）。

use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::error::ProtocolError;
use crate::frame::{types, Frame, FrameError};

/// 协议版本：主版本 + 次版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (major, minor) = text.trim().split_once('.')?;
        Some(Self {
            major: major.parse().ok()?,
            minor: minor.parse().ok()?,
        })
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// 本实现当前支持的协议版本。
pub const SUPPORTED_VERSIONS: [ProtocolVersion; 1] = [ProtocolVersion::new(1, 0)];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRejected {
    pub supported: Vec<ProtocolVersion>,
}

/// 版本协商：优先选择与节点主版本相同、且次版本不高于节点次版本的最高版本；
/// 没有同主版本时拒绝并返回模块支持列表。
pub fn negotiate_version(
    node: ProtocolVersion,
    module_supported: &[ProtocolVersion],
) -> Result<ProtocolVersion, VersionRejected> {
    let mut candidates: Vec<ProtocolVersion> = module_supported
        .iter()
        .copied()
        .filter(|v| v.major == node.major && v.minor <= node.minor)
        .collect();
    candidates.sort();
    match candidates.last().copied() {
        Some(chosen) => Ok(chosen),
        None => Err(VersionRejected {
            supported: module_supported.to_vec(),
        }),
    }
}

fn cap_parts(capability: &str) -> Option<(&str, &str)> {
    let (name, major) = capability.split_once('@')?;
    if name.is_empty() || major.is_empty() {
        None
    } else {
        Some((name, major))
    }
}

/// 能力交集：节点能力 ∩ 模块能力，按「名称 + 主版本号」匹配，保持节点声明顺序；非法标识被忽略。
pub fn negotiate_capabilities(node: &[String], module_supported: &[String]) -> Vec<String> {
    node.iter()
        .filter(|capability| {
            let Some((name, node_major)) = cap_parts(capability) else {
                return false;
            };
            module_supported.iter().any(|module_cap| {
                matches!(cap_parts(module_cap), Some((m_name, m_major)) if m_name == name && m_major == node_major)
            })
        })
        .cloned()
        .collect()
}

/// 节点私钥签名能力（实现方提供具体算法）。
pub trait Identity {
    fn public_key(&self) -> Vec<u8>;
    fn sign(&self, message: &[u8]) -> Vec<u8>;
}

/// 模块侧验签能力。
pub trait SignatureVerifier {
    fn verify(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> bool;
}

/// Signed 消息的签名原文：域分隔前缀 + 长度前缀的 node_id 与 nonce + 大端 i64 ts。
pub fn signed_message(node_id: &str, nonce: &[u8], ts: i64) -> Vec<u8> {
    let mut out = b"atlas.node.signed.v1".to_vec();
    out.extend_from_slice(&(node_id.len() as u32).to_be_bytes());
    out.extend_from_slice(node_id.as_bytes());
    out.extend_from_slice(&(nonce.len() as u32).to_be_bytes());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ts.to_be_bytes());
    out
}

/// 会话恢复的签名原文：域分隔前缀 + 长度前缀的 session_id 与 nonce + 大端 i64 ts。
pub fn session_resume_message(session_id: &str, nonce: &[u8], ts: i64) -> Vec<u8> {
    let mut out = b"atlas.session.resume.v1".to_vec();
    out.extend_from_slice(&(session_id.len() as u32).to_be_bytes());
    out.extend_from_slice(session_id.as_bytes());
    out.extend_from_slice(&(nonce.len() as u32).to_be_bytes());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ts.to_be_bytes());
    out
}

/// 握手消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeMessage {
    Register(Register),
    Hello(Hello),
    Challenge(Challenge),
    Signed(Signed),
    SessionOk(SessionOk),
    SessionResume(SessionResume),
    HelloReject(HelloReject),
    RetryLater(RetryLater),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    pub node_id: String,
    pub host_id: Option<String>,
    pub public_key: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub node_id: String,
    pub host_id: Option<String>,
    pub protocol_version: ProtocolVersion,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub nonce: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub node_id: String,
    pub nonce: Vec<u8>,
    pub ts: i64,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOk {
    pub session_id: String,
    pub expires_at: i64,
    pub principal: String,
    pub host_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionResume {
    pub node_id: String,
    pub session_id: String,
    pub nonce: Vec<u8>,
    pub ts: i64,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloReject {
    pub supported: Vec<ProtocolVersion>,
}

/// 握手限流应答：建议退避 `retry_after_ms` 毫秒后再试（FR-XS-05）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryLater {
    pub retry_after_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HandshakeError {
    Cbor(CborError),
    Frame(FrameError),
    Malformed(String),
    UnexpectedFrame {
        expected: &'static str,
        kind: u8,
    },
    InvalidState(&'static str),
    VersionRejected {
        supported: Vec<ProtocolVersion>,
    },
    /// 模块限流：按建议时长退避后重试（FR-XS-05）。
    RetryLater {
        retry_after_ms: u64,
    },
    Protocol(ProtocolError),
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandshakeError::Cbor(e) => write!(f, "handshake CBOR error: {e}"),
            HandshakeError::Frame(e) => write!(f, "handshake frame error: {e}"),
            HandshakeError::Malformed(what) => write!(f, "malformed handshake message: {what}"),
            HandshakeError::UnexpectedFrame { expected, kind } => {
                write!(
                    f,
                    "unexpected frame kind 0x{kind:02X} (expected {expected})"
                )
            }
            HandshakeError::InvalidState(what) => write!(f, "invalid handshake state: {what}"),
            HandshakeError::VersionRejected { supported } => {
                let list: Vec<String> = supported.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "protocol major version rejected; supported: [{}]",
                    list.join(", ")
                )
            }
            HandshakeError::RetryLater { retry_after_ms } => {
                write!(
                    f,
                    "module asked to retry handshake after {retry_after_ms} ms"
                )
            }
            HandshakeError::Protocol(error) => {
                write!(f, "protocol error: {} ({})", error.message, error.code)
            }
        }
    }
}

impl std::error::Error for HandshakeError {}

impl From<CborError> for HandshakeError {
    fn from(value: CborError) -> Self {
        HandshakeError::Cbor(value)
    }
}

impl From<FrameError> for HandshakeError {
    fn from(value: FrameError) -> Self {
        HandshakeError::Frame(value)
    }
}

fn req_text(value: &Cbor, key: &str) -> Result<String, HandshakeError> {
    value
        .get(key)
        .and_then(Cbor::as_text)
        .map(str::to_owned)
        .ok_or_else(|| HandshakeError::Malformed(format!("missing or invalid `{key}`")))
}

fn opt_text(value: &Cbor, key: &str) -> Result<Option<String>, HandshakeError> {
    match value.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_text()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| HandshakeError::Malformed(format!("invalid `{key}`"))),
    }
}

fn req_bytes(value: &Cbor, key: &str) -> Result<Vec<u8>, HandshakeError> {
    value
        .get(key)
        .and_then(Cbor::as_bytes)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| HandshakeError::Malformed(format!("missing or invalid `{key}`")))
}

fn req_i64(value: &Cbor, key: &str) -> Result<i64, HandshakeError> {
    value
        .get(key)
        .and_then(Cbor::as_i64)
        .ok_or_else(|| HandshakeError::Malformed(format!("missing or invalid `{key}`")))
}

fn cbor_int(value: i64) -> Cbor {
    if value >= 0 {
        Cbor::UInt(value as u64)
    } else {
        Cbor::NInt(value)
    }
}

impl HandshakeMessage {
    pub fn kind(&self) -> u8 {
        match self {
            HandshakeMessage::Register(_) => types::REGISTER,
            HandshakeMessage::Hello(_) => types::HELLO,
            HandshakeMessage::Challenge(_) => types::CHALLENGE,
            HandshakeMessage::Signed(_) => types::SIGNED,
            HandshakeMessage::SessionOk(_) => types::SESSION_OK,
            HandshakeMessage::SessionResume(_) => types::SESSION_RESUME,
            HandshakeMessage::HelloReject(_) => types::HELLO_REJECT,
            HandshakeMessage::RetryLater(_) => types::RETRY_LATER,
        }
    }

    pub fn to_frame(&self) -> Result<Frame, HandshakeError> {
        let (kind, cbor) = match self {
            HandshakeMessage::Register(m) => {
                let mut entries = vec![
                    (Cbor::text("node_id"), Cbor::text(m.node_id.clone())),
                    (Cbor::text("public_key"), Cbor::Bytes(m.public_key.clone())),
                ];
                if let Some(host) = &m.host_id {
                    entries.push((Cbor::text("host_id"), Cbor::text(host.clone())));
                }
                (types::REGISTER, Cbor::Map(entries))
            }
            HandshakeMessage::Hello(m) => {
                let mut entries = vec![
                    (Cbor::text("node_id"), Cbor::text(m.node_id.clone())),
                    (
                        Cbor::text("protocol_version"),
                        Cbor::text(m.protocol_version.to_string()),
                    ),
                    (
                        Cbor::text("capabilities"),
                        Cbor::Array(
                            m.capabilities
                                .iter()
                                .map(|c| Cbor::text(c.clone()))
                                .collect(),
                        ),
                    ),
                ];
                if let Some(host) = &m.host_id {
                    entries.push((Cbor::text("host_id"), Cbor::text(host.clone())));
                }
                (types::HELLO, Cbor::Map(entries))
            }
            HandshakeMessage::Challenge(m) => (
                types::CHALLENGE,
                Cbor::map([("nonce", Cbor::Bytes(m.nonce.clone()))]),
            ),
            HandshakeMessage::Signed(m) => (
                types::SIGNED,
                Cbor::map([
                    ("node_id", Cbor::text(m.node_id.clone())),
                    ("nonce", Cbor::Bytes(m.nonce.clone())),
                    ("ts", cbor_int(m.ts)),
                    ("signature", Cbor::Bytes(m.signature.clone())),
                ]),
            ),
            HandshakeMessage::SessionOk(m) => {
                let mut entries = vec![
                    (Cbor::text("session_id"), Cbor::text(m.session_id.clone())),
                    (Cbor::text("expires_at"), cbor_int(m.expires_at)),
                    (Cbor::text("principal"), Cbor::text(m.principal.clone())),
                ];
                if let Some(host) = &m.host_id {
                    entries.push((Cbor::text("host_id"), Cbor::text(host.clone())));
                }
                (types::SESSION_OK, Cbor::Map(entries))
            }
            HandshakeMessage::SessionResume(m) => (
                types::SESSION_RESUME,
                Cbor::map([
                    ("node_id", Cbor::text(m.node_id.clone())),
                    ("session_id", Cbor::text(m.session_id.clone())),
                    ("nonce", Cbor::Bytes(m.nonce.clone())),
                    ("ts", cbor_int(m.ts)),
                    ("signature", Cbor::Bytes(m.signature.clone())),
                ]),
            ),
            HandshakeMessage::HelloReject(m) => {
                let supported: Vec<Cbor> = m
                    .supported
                    .iter()
                    .map(|v| Cbor::text(v.to_string()))
                    .collect();
                (
                    types::HELLO_REJECT,
                    Cbor::map([("supported_versions", Cbor::Array(supported))]),
                )
            }
            HandshakeMessage::RetryLater(m) => (
                types::RETRY_LATER,
                Cbor::map([("retry_after_ms", Cbor::UInt(m.retry_after_ms))]),
            ),
        };
        Ok(Frame::new(kind, cbor.encode())?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, HandshakeError> {
        let known = matches!(
            frame.kind,
            types::REGISTER
                | types::HELLO
                | types::CHALLENGE
                | types::SIGNED
                | types::SESSION_OK
                | types::SESSION_RESUME
                | types::HELLO_REJECT
                | types::RETRY_LATER
        );
        if !known {
            return Err(HandshakeError::UnexpectedFrame {
                expected: "handshake message",
                kind: frame.kind,
            });
        }
        let value = Cbor::decode(&frame.payload)?;
        match frame.kind {
            types::REGISTER => Ok(HandshakeMessage::Register(Register {
                node_id: req_text(&value, "node_id")?,
                host_id: opt_text(&value, "host_id")?,
                public_key: req_bytes(&value, "public_key")?,
            })),
            types::HELLO => {
                let version_text = req_text(&value, "protocol_version")?;
                let protocol_version = ProtocolVersion::parse(&version_text).ok_or_else(|| {
                    HandshakeError::Malformed(format!("invalid protocol_version `{version_text}`"))
                })?;
                let capabilities = match value.get("capabilities") {
                    Some(Cbor::Array(items)) => items
                        .iter()
                        .map(|item| {
                            item.as_text().map(str::to_owned).ok_or_else(|| {
                                HandshakeError::Malformed("invalid capability".to_owned())
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    _ => {
                        return Err(HandshakeError::Malformed(
                            "missing `capabilities`".to_owned(),
                        ))
                    }
                };
                Ok(HandshakeMessage::Hello(Hello {
                    node_id: req_text(&value, "node_id")?,
                    host_id: opt_text(&value, "host_id")?,
                    protocol_version,
                    capabilities,
                }))
            }
            types::CHALLENGE => Ok(HandshakeMessage::Challenge(Challenge {
                nonce: req_bytes(&value, "nonce")?,
            })),
            types::SIGNED => Ok(HandshakeMessage::Signed(Signed {
                node_id: req_text(&value, "node_id")?,
                nonce: req_bytes(&value, "nonce")?,
                ts: req_i64(&value, "ts")?,
                signature: req_bytes(&value, "signature")?,
            })),
            types::SESSION_OK => Ok(HandshakeMessage::SessionOk(SessionOk {
                session_id: req_text(&value, "session_id")?,
                expires_at: req_i64(&value, "expires_at")?,
                principal: req_text(&value, "principal")?,
                host_id: opt_text(&value, "host_id")?,
            })),
            types::SESSION_RESUME => Ok(HandshakeMessage::SessionResume(SessionResume {
                node_id: req_text(&value, "node_id")?,
                session_id: req_text(&value, "session_id")?,
                nonce: req_bytes(&value, "nonce")?,
                ts: req_i64(&value, "ts")?,
                signature: req_bytes(&value, "signature")?,
            })),
            types::HELLO_REJECT => {
                let items = value
                    .get("supported_versions")
                    .and_then(Cbor::as_array)
                    .ok_or_else(|| {
                        HandshakeError::Malformed("missing `supported_versions`".to_owned())
                    })?;
                let supported = items
                    .iter()
                    .map(|item| {
                        item.as_text()
                            .and_then(ProtocolVersion::parse)
                            .ok_or_else(|| {
                                HandshakeError::Malformed("invalid supported version".to_owned())
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(HandshakeMessage::HelloReject(HelloReject { supported }))
            }
            types::RETRY_LATER => Ok(HandshakeMessage::RetryLater(RetryLater {
                retry_after_ms: value
                    .get("retry_after_ms")
                    .and_then(Cbor::as_u64)
                    .ok_or_else(|| {
                        HandshakeError::Malformed("missing or invalid `retry_after_ms`".to_owned())
                    })?,
            })),
            other => Err(HandshakeError::UnexpectedFrame {
                expected: "handshake message",
                kind: other,
            }),
        }
    }
}
