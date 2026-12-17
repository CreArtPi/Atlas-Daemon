//! 分片与重组（§5.2：超限载荷分片，接收端按 `payload_id` 重组）。
//!
//! 分片帧类型固定为 [`types::FRAGMENT`]，载荷为 CBOR 四元数组
//! `[payload_id(u32), index(u32), total(u32), data(字节串)]`；`total > 0` 且
//! `0 <= index < total`。接收端 [`Reassembler`] 按 `payload_id` 聚合，收齐后按 index
//! 顺序拼接；缺失、重叠、总数不一致与超限均明确报错（对应错误帧原因
//! `fragment_invalid`）。

use std::collections::HashMap;
use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::frame::{types, Frame, FrameError};

/// 重组后载荷上限：16 MB（防止恶意分片耗尽内存；具体上限可由实现调整）。
pub const MAX_REASSEMBLED: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub payload_id: u32,
    pub index: u32,
    pub total: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentError {
    Cbor(CborError),
    Frame(FrameError),
    NotFragment(u8),
    Malformed(String),
    ZeroTotal,
    EmptyPayload,
    IndexOutOfRange {
        index: u32,
        total: u32,
    },
    InconsistentTotal {
        payload_id: u32,
        expected: u32,
        got: u32,
    },
    DuplicateIndex {
        payload_id: u32,
        index: u32,
    },
    TooLarge {
        len: usize,
    },
}

impl fmt::Display for FragmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FragmentError::Cbor(e) => write!(f, "fragment CBOR error: {e}"),
            FragmentError::Frame(e) => write!(f, "fragment frame error: {e}"),
            FragmentError::NotFragment(kind) => {
                write!(f, "frame kind 0x{kind:02X} is not a fragment frame")
            }
            FragmentError::Malformed(what) => write!(f, "malformed fragment payload: {what}"),
            FragmentError::ZeroTotal => write!(f, "fragment total must be > 0"),
            FragmentError::EmptyPayload => write!(f, "cannot split an empty payload"),
            FragmentError::IndexOutOfRange { index, total } => {
                write!(f, "fragment index {index} out of range for total {total}")
            }
            FragmentError::InconsistentTotal {
                payload_id,
                expected,
                got,
            } => write!(
                f,
                "fragment payload_id {payload_id}: total {got} does not match expected {expected}"
            ),
            FragmentError::DuplicateIndex { payload_id, index } => {
                write!(
                    f,
                    "duplicate fragment index {index} for payload_id {payload_id}"
                )
            }
            FragmentError::TooLarge { len } => {
                write!(
                    f,
                    "reassembled payload too large: {len} bytes (limit {MAX_REASSEMBLED})"
                )
            }
        }
    }
}

impl std::error::Error for FragmentError {}

impl From<CborError> for FragmentError {
    fn from(value: CborError) -> Self {
        FragmentError::Cbor(value)
    }
}

impl From<FrameError> for FragmentError {
    fn from(value: FrameError) -> Self {
        FragmentError::Frame(value)
    }
}

impl Fragment {
    pub fn encode_payload(&self) -> Result<Vec<u8>, FragmentError> {
        if self.total == 0 {
            return Err(FragmentError::ZeroTotal);
        }
        if self.index >= self.total {
            return Err(FragmentError::IndexOutOfRange {
                index: self.index,
                total: self.total,
            });
        }
        Ok(Cbor::Array(vec![
            Cbor::UInt(self.payload_id as u64),
            Cbor::UInt(self.index as u64),
            Cbor::UInt(self.total as u64),
            Cbor::Bytes(self.data.clone()),
        ])
        .encode())
    }

    pub fn decode_payload(bytes: &[u8]) -> Result<Self, FragmentError> {
        let value = Cbor::decode(bytes)?;
        let Cbor::Array(fields) = value else {
            return Err(FragmentError::Malformed(
                "payload must be an array".to_owned(),
            ));
        };
        if fields.len() != 4 {
            return Err(FragmentError::Malformed(
                "fragment must have 4 fields".to_owned(),
            ));
        }
        let payload_id = fields[0]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| FragmentError::Malformed("bad payload_id".to_owned()))?;
        let index = fields[1]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| FragmentError::Malformed("bad index".to_owned()))?;
        let total = fields[2]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| FragmentError::Malformed("bad total".to_owned()))?;
        let data = fields[3]
            .as_bytes()
            .ok_or_else(|| FragmentError::Malformed("data must be bytes".to_owned()))?
            .to_vec();
        if total == 0 {
            return Err(FragmentError::ZeroTotal);
        }
        if index >= total {
            return Err(FragmentError::IndexOutOfRange { index, total });
        }
        Ok(Self {
            payload_id,
            index,
            total,
            data,
        })
    }

    pub fn to_frame(&self) -> Result<Frame, FragmentError> {
        Ok(Frame::new(types::FRAGMENT, self.encode_payload()?)?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, FragmentError> {
        if frame.kind != types::FRAGMENT {
            return Err(FragmentError::NotFragment(frame.kind));
        }
        Self::decode_payload(&frame.payload)
    }
}

/// 把载荷按 `chunk_size` 均分为若干分片；要求 `chunk_size > 0` 且载荷非空。
pub fn split_payload(
    payload_id: u32,
    payload: &[u8],
    chunk_size: usize,
) -> Result<Vec<Fragment>, FragmentError> {
    if chunk_size == 0 {
        return Err(FragmentError::Malformed(
            "chunk_size must be > 0".to_owned(),
        ));
    }
    if payload.is_empty() {
        return Err(FragmentError::EmptyPayload);
    }
    let count = payload.len().div_ceil(chunk_size);
    let total = u32::try_from(count).map_err(|_| FragmentError::TooLarge { len: payload.len() })?;
    let mut out = Vec::with_capacity(count);
    for (index, chunk) in payload.chunks(chunk_size).enumerate() {
        out.push(Fragment {
            payload_id,
            index: index as u32,
            total,
            data: chunk.to_vec(),
        });
    }
    Ok(out)
}

struct Partial {
    total: u32,
    bytes: usize,
    chunks: HashMap<u32, Vec<u8>>,
}

/// 按 `payload_id` 重组分片。
#[derive(Default)]
pub struct Reassembler {
    parts: HashMap<u32, Partial>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 正在重组、尚未收齐的 payload 数。
    pub fn in_progress(&self) -> usize {
        self.parts.len()
    }

    /// 送入一个分片；收齐后返回完整载荷并清理状态，否则返回 `Ok(None)`。
    pub fn push(&mut self, fragment: Fragment) -> Result<Option<Vec<u8>>, FragmentError> {
        let Fragment {
            payload_id,
            index,
            total,
            data,
        } = fragment;
        if total == 0 {
            return Err(FragmentError::ZeroTotal);
        }
        if index >= total {
            return Err(FragmentError::IndexOutOfRange { index, total });
        }
        let entry = self.parts.entry(payload_id).or_insert_with(|| Partial {
            total,
            bytes: 0,
            chunks: HashMap::new(),
        });
        if entry.total != total {
            let expected = entry.total;
            return Err(FragmentError::InconsistentTotal {
                payload_id,
                expected,
                got: total,
            });
        }
        if entry.chunks.contains_key(&index) {
            return Err(FragmentError::DuplicateIndex { payload_id, index });
        }
        let new_bytes = entry.bytes + data.len();
        if new_bytes > MAX_REASSEMBLED {
            self.parts.remove(&payload_id);
            return Err(FragmentError::TooLarge { len: new_bytes });
        }
        entry.bytes = new_bytes;
        entry.chunks.insert(index, data);
        if entry.chunks.len() != entry.total as usize {
            return Ok(None);
        }
        let entry = self.parts.remove(&payload_id).expect("entry exists");
        let mut out = Vec::with_capacity(entry.bytes);
        for i in 0..entry.total {
            out.extend_from_slice(
                entry
                    .chunks
                    .get(&i)
                    .expect("all indices present when chunk count equals total"),
            );
        }
        Ok(Some(out))
    }
}
