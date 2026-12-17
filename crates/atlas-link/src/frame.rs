//! 帧编解码（§5.2 帧结构、A-4 帧头类型分段）。
//!
//! 帧结构：`长度(4B) | 版本(1B) | 类型(1B) | 标志(2B) | 载荷`，载荷上限 1 MB。
//! 本实现约定：长度字段为载荷字节数（不含 8 字节帧头），多字节整数一律大端（网络字节序）；
//! 帧版本当前为 1。批次帧与分片帧的类型见 [`types`]，其载荷为 CBOR（见 [`crate::batch`]、
//! [`crate::fragment`]）。

use std::fmt;

/// 帧头长度（字节）。
pub const HEADER_LEN: usize = 8;
/// 当前帧版本。
pub const FRAME_VERSION: u8 = 1;
/// 载荷上限：1 MB。
pub const MAX_PAYLOAD: usize = 1024 * 1024;
/// 保留标志位：目前协议标志位未定义，发送时置 0。
pub const FLAG_NONE: u16 = 0;

/// 帧头类型字段取值（依据 WP-A A-4 的首次分段分配）。
pub mod types {
    // 0x01–0x0F：握手、认证与会话恢复
    pub const REGISTER: u8 = 0x01;
    pub const HELLO: u8 = 0x02;
    pub const CHALLENGE: u8 = 0x03;
    pub const SIGNED: u8 = 0x04;
    pub const SESSION_OK: u8 = 0x05;
    pub const SESSION_RESUME: u8 = 0x06;
    pub const HELLO_REJECT: u8 = 0x07;
    /// 握手限流「稍后重试」（§5.1；不以错误帧表达，A-4）。
    pub const RETRY_LATER: u8 = 0x08;
    // 0x10–0x1F：心跳与会话维护
    pub const HEARTBEAT: u8 = 0x10;
    // 0x20–0x2F：批量帧、分片与重组控制
    pub const BATCH: u8 = 0x20;
    pub const FRAGMENT: u8 = 0x21;
    // 0x30–0x3F：事件与通知
    pub const EVENT: u8 = 0x30;
    // 0x40–0x4F：查询与请求
    pub const QUERY: u8 = 0x40;
    pub const REQUEST: u8 = 0x41;
    /// 事件投递确认（实现约定，待模块侧对齐；AR-4 未定义专用类型）。
    pub const ACK: u8 = 0x42;
    // 0x50–0x5F：同步裁决通道
    pub const GATE_REQUEST: u8 = 0x50;
    pub const GATE_DECISION: u8 = 0x51;
    // 0x60–0x6F：控制台与文件通道
    pub const CONSOLE_COMMAND: u8 = 0x60;
    pub const FILE_OP: u8 = 0x61;
    // 0xE0–0xEF：错误帧
    pub const ERROR: u8 = 0xE0;

    pub const RANGE_HANDSHAKE: std::ops::RangeInclusive<u8> = 0x01..=0x0F;
    pub const RANGE_HEARTBEAT: std::ops::RangeInclusive<u8> = 0x10..=0x1F;
    pub const RANGE_BATCH_FRAGMENT: std::ops::RangeInclusive<u8> = 0x20..=0x2F;
    pub const RANGE_EVENT: std::ops::RangeInclusive<u8> = 0x30..=0x3F;
    pub const RANGE_QUERY_REQUEST: std::ops::RangeInclusive<u8> = 0x40..=0x4F;
    pub const RANGE_GATE: std::ops::RangeInclusive<u8> = 0x50..=0x5F;
    pub const RANGE_CONSOLE_FILE: std::ops::RangeInclusive<u8> = 0x60..=0x6F;
    pub const RANGE_ERROR: std::ops::RangeInclusive<u8> = 0xE0..=0xEF;

    pub fn is_error(kind: u8) -> bool {
        RANGE_ERROR.contains(&kind)
    }

    /// 类型字段所在区间名；保留区间返回 `reserved`（收到时按未知类型忽略并记警告，§5.2）。
    pub fn range_name(kind: u8) -> &'static str {
        if RANGE_HANDSHAKE.contains(&kind) {
            "handshake"
        } else if RANGE_HEARTBEAT.contains(&kind) {
            "heartbeat"
        } else if RANGE_BATCH_FRAGMENT.contains(&kind) {
            "batch_fragment"
        } else if RANGE_EVENT.contains(&kind) {
            "event"
        } else if RANGE_QUERY_REQUEST.contains(&kind) {
            "query_request"
        } else if RANGE_GATE.contains(&kind) {
            "gate"
        } else if RANGE_CONSOLE_FILE.contains(&kind) {
            "console_file"
        } else if RANGE_ERROR.contains(&kind) {
            "error"
        } else {
            "reserved"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    PayloadTooLarge { len: usize },
    UnsupportedVersion(u8),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::PayloadTooLarge { len } => {
                write!(f, "payload too large: {len} bytes (limit {MAX_PAYLOAD})")
            }
            FrameError::UnsupportedVersion(v) => write!(f, "unsupported frame version: {v}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// 一帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub version: u8,
    pub kind: u8,
    pub flags: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    /// 以当前帧版本与零标志构造帧，校验载荷上限。
    pub fn new(kind: u8, payload: impl Into<Vec<u8>>) -> Result<Self, FrameError> {
        let payload = payload.into();
        if payload.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge { len: payload.len() });
        }
        Ok(Self {
            version: FRAME_VERSION,
            kind,
            flags: FLAG_NONE,
            payload,
        })
    }

    pub fn with_flags(mut self, flags: u16) -> Self {
        self.flags = flags;
        self
    }

    /// 编码为完整帧字节：长度(4B，载荷字节数) + 版本 + 类型 + 标志 + 载荷，全大端。
    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        if self.payload.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge {
                len: self.payload.len(),
            });
        }
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.push(self.version);
        out.push(self.kind);
        out.extend_from_slice(&self.flags.to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// 从缓冲区尝试解一帧：数据不足返回 `Ok(None)`；返回 `(帧, 消耗字节数)`。
    pub fn decode_one(buf: &[u8]) -> Result<Option<(Frame, usize)>, FrameError> {
        if buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if len > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge { len });
        }
        let version = buf[4];
        if version != FRAME_VERSION {
            return Err(FrameError::UnsupportedVersion(version));
        }
        let total = HEADER_LEN + len;
        if buf.len() < total {
            return Ok(None);
        }
        let kind = buf[5];
        let flags = u16::from_be_bytes([buf[6], buf[7]]);
        let payload = buf[HEADER_LEN..total].to_vec();
        Ok(Some((
            Frame {
                version,
                kind,
                flags,
                payload,
            },
            total,
        )))
    }
}

/// 流式帧解码器：处理 TCP 拆包/粘包，按序产出完整帧。
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加字节并解出当前可用的全部帧。遇到非法帧头（超限/版本不符）返回错误并保留缓冲。
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, FrameError> {
        self.buf.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut consumed = 0usize;
        loop {
            match Frame::decode_one(&self.buf[consumed..])? {
                Some((frame, used)) => {
                    frames.push(frame);
                    consumed += used;
                }
                None => break,
            }
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        Ok(frames)
    }

    /// 缓冲区中尚未组成完整帧的字节数。
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}
