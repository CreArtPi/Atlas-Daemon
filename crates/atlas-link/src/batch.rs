//! 批次帧（§5.2：一帧携带多条消息，减少小包开销）。
//!
//! 批次帧类型固定为 [`types::BATCH`]，载荷为 CBOR 数组；每个元素是三元数组
//! `[消息类型(1B 整数), 标志(2B 整数), 载荷(字节串)]`。单条消息的载荷不单独受 1 MB
//! 限制，但整帧载荷仍受帧层 1 MB 上限约束。

use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::frame::{types, Frame, FrameError};

/// 批次内的一条消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchMessage {
    pub kind: u8,
    pub flags: u16,
    pub payload: Vec<u8>,
}

/// 批次帧的语义载荷。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Batch {
    pub messages: Vec<BatchMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchError {
    Empty,
    NotBatch(u8),
    Malformed(String),
    Cbor(CborError),
    Frame(FrameError),
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BatchError::Empty => write!(f, "batch must contain at least one message"),
            BatchError::NotBatch(kind) => write!(f, "frame kind 0x{kind:02X} is not a batch frame"),
            BatchError::Malformed(what) => write!(f, "malformed batch payload: {what}"),
            BatchError::Cbor(e) => write!(f, "batch CBOR error: {e}"),
            BatchError::Frame(e) => write!(f, "batch frame error: {e}"),
        }
    }
}

impl std::error::Error for BatchError {}

impl From<CborError> for BatchError {
    fn from(value: CborError) -> Self {
        BatchError::Cbor(value)
    }
}

impl From<FrameError> for BatchError {
    fn from(value: FrameError) -> Self {
        BatchError::Frame(value)
    }
}

impl Batch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(mut self, kind: u8, payload: impl Into<Vec<u8>>) -> Self {
        self.messages.push(BatchMessage {
            kind,
            flags: 0,
            payload: payload.into(),
        });
        self
    }

    pub fn encode_payload(&self) -> Result<Vec<u8>, BatchError> {
        if self.messages.is_empty() {
            return Err(BatchError::Empty);
        }
        let items: Vec<Cbor> = self
            .messages
            .iter()
            .map(|m| {
                Cbor::Array(vec![
                    Cbor::UInt(m.kind as u64),
                    Cbor::UInt(m.flags as u64),
                    Cbor::Bytes(m.payload.clone()),
                ])
            })
            .collect();
        Ok(Cbor::Array(items).encode())
    }

    pub fn decode_payload(bytes: &[u8]) -> Result<Self, BatchError> {
        let value = Cbor::decode(bytes)?;
        let Cbor::Array(items) = value else {
            return Err(BatchError::Malformed("payload must be an array".to_owned()));
        };
        if items.is_empty() {
            return Err(BatchError::Empty);
        }
        let mut messages = Vec::with_capacity(items.len());
        for item in items {
            let Cbor::Array(fields) = item else {
                return Err(BatchError::Malformed("item must be an array".to_owned()));
            };
            if fields.len() != 3 {
                return Err(BatchError::Malformed("item must have 3 fields".to_owned()));
            }
            let kind = fields[0]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| BatchError::Malformed("bad message kind".to_owned()))?;
            let flags = fields[1]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| BatchError::Malformed("bad message flags".to_owned()))?;
            let payload = fields[2]
                .as_bytes()
                .ok_or_else(|| BatchError::Malformed("payload must be bytes".to_owned()))?
                .to_vec();
            messages.push(BatchMessage {
                kind,
                flags,
                payload,
            });
        }
        Ok(Self { messages })
    }

    /// 编码为批次帧（类型 `0x20`）。
    pub fn to_frame(&self) -> Result<Frame, BatchError> {
        Ok(Frame::new(types::BATCH, self.encode_payload()?)?)
    }

    /// 从批次帧还原；帧类型不是 `BATCH` 时返回 [`BatchError::NotBatch`]。
    pub fn from_frame(frame: &Frame) -> Result<Self, BatchError> {
        if frame.kind != types::BATCH {
            return Err(BatchError::NotBatch(frame.kind));
        }
        Self::decode_payload(&frame.payload)
    }
}
