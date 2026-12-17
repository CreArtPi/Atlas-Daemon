//! CBOR 子集编解码（§5.2：节点协议载荷用 CBOR）。
//!
//! 支持：无符号/负整数、字节串、文本串、数组、映射、布尔、null、浮点（f32/f64）。
//! 不支持：不定长编码、标签、半精度浮点、简单值（除 false/true/null）。
//! 定长编码；解码拒绝尾随字节与超深嵌套，防止恶意载荷耗尽栈与内存。

use std::fmt;

/// CBOR 值。
#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    UInt(u64),
    /// 负整数（值为负数本身，如 -1 编码为 major 1 的 0）。
    NInt(i64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Bool(bool),
    Null,
    Float(f64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CborError {
    UnexpectedEof,
    TrailingBytes,
    InvalidUtf8,
    Unsupported(String),
    DepthLimit,
    Malformed(String),
}

impl fmt::Display for CborError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CborError::UnexpectedEof => write!(f, "unexpected end of CBOR input"),
            CborError::TrailingBytes => write!(f, "trailing bytes after CBOR value"),
            CborError::InvalidUtf8 => write!(f, "CBOR text string is not valid UTF-8"),
            CborError::Unsupported(what) => write!(f, "unsupported CBOR feature: {what}"),
            CborError::DepthLimit => write!(f, "CBOR nesting too deep"),
            CborError::Malformed(what) => write!(f, "malformed CBOR: {what}"),
        }
    }
}

impl std::error::Error for CborError {}

const MAX_DEPTH: usize = 64;
const MAX_ITEMS: usize = 1 << 20;

impl Cbor {
    pub fn text(value: impl Into<String>) -> Self {
        Cbor::Text(value.into())
    }

    /// 构造文本键映射。
    pub fn map(entries: impl IntoIterator<Item = (impl Into<String>, Cbor)>) -> Self {
        Cbor::Map(
            entries
                .into_iter()
                .map(|(k, v)| (Cbor::Text(k.into()), v))
                .collect(),
        )
    }

    pub fn get(&self, key: &str) -> Option<&Cbor> {
        let Cbor::Map(entries) = self else {
            return None;
        };
        entries.iter().find_map(|(k, v)| match k {
            Cbor::Text(text) if text == key => Some(v),
            _ => None,
        })
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Cbor::Text(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Cbor::Bytes(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Cbor::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Cbor::UInt(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Cbor::UInt(v) if *v <= i64::MAX as u64 => Some(*v as i64),
            Cbor::NInt(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Cbor]> {
        match self {
            Cbor::Array(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&[(Cbor, Cbor)]> {
        match self {
            Cbor::Map(v) => Some(v),
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Cbor::UInt(v) => write_head(out, 0, *v),
            Cbor::NInt(v) => {
                let n = (-1i128 - *v as i128) as u64;
                write_head(out, 1, n);
            }
            Cbor::Bytes(v) => {
                write_head(out, 2, v.len() as u64);
                out.extend_from_slice(v);
            }
            Cbor::Text(v) => {
                write_head(out, 3, v.len() as u64);
                out.extend_from_slice(v.as_bytes());
            }
            Cbor::Array(items) => {
                write_head(out, 4, items.len() as u64);
                for item in items {
                    item.encode_into(out);
                }
            }
            Cbor::Map(entries) => {
                write_head(out, 5, entries.len() as u64);
                for (k, v) in entries {
                    k.encode_into(out);
                    v.encode_into(out);
                }
            }
            Cbor::Bool(false) => out.push(0xF4),
            Cbor::Bool(true) => out.push(0xF5),
            Cbor::Null => out.push(0xF6),
            Cbor::Float(v) => {
                out.push(0xFB);
                out.extend_from_slice(&v.to_be_bytes());
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Cbor, CborError> {
        let mut reader = Reader { buf: bytes, pos: 0 };
        let value = reader.value(0)?;
        if reader.pos != bytes.len() {
            return Err(CborError::TrailingBytes);
        }
        Ok(value)
    }
}

fn write_head(out: &mut Vec<u8>, major: u8, value: u64) {
    let m = major << 5;
    if value < 24 {
        out.push(m | value as u8);
    } else if value <= u8::MAX as u64 {
        out.push(m | 24);
        out.push(value as u8);
    } else if value <= u16::MAX as u64 {
        out.push(m | 25);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= u32::MAX as u64 {
        out.push(m | 26);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, CborError> {
        let b = *self.buf.get(self.pos).ok_or(CborError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], CborError> {
        if len > self.buf.len() - self.pos {
            return Err(CborError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn argument(&mut self, ai: u8) -> Result<u64, CborError> {
        match ai {
            0..=23 => Ok(ai as u64),
            24 => Ok(self.byte()? as u64),
            25 => {
                let b = self.take(2)?;
                Ok(u16::from_be_bytes([b[0], b[1]]) as u64)
            }
            26 => {
                let b = self.take(4)?;
                Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64)
            }
            27 => {
                let b = self.take(8)?;
                Ok(u64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            28..=30 => Err(CborError::Malformed(format!(
                "reserved additional info {ai}"
            ))),
            _ => Err(CborError::Unsupported("indefinite length".to_owned())),
        }
    }

    fn value(&mut self, depth: usize) -> Result<Cbor, CborError> {
        if depth > MAX_DEPTH {
            return Err(CborError::DepthLimit);
        }
        let head = self.byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        match major {
            0 => Ok(Cbor::UInt(self.argument(ai)?)),
            1 => {
                let n = self.argument(ai)?;
                if n > i64::MAX as u64 {
                    return Err(CborError::Malformed(
                        "negative integer out of range".to_owned(),
                    ));
                }
                Ok(Cbor::NInt(-1 - n as i64))
            }
            2 => {
                let len = self.argument(ai)? as usize;
                Ok(Cbor::Bytes(self.take(len)?.to_vec()))
            }
            3 => {
                let len = self.argument(ai)? as usize;
                let bytes = self.take(len)?;
                String::from_utf8(bytes.to_vec())
                    .map(Cbor::Text)
                    .map_err(|_| CborError::InvalidUtf8)
            }
            4 => {
                let len = self.argument(ai)? as usize;
                if len > MAX_ITEMS || len > self.buf.len() - self.pos {
                    return Err(CborError::UnexpectedEof);
                }
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(self.value(depth + 1)?);
                }
                Ok(Cbor::Array(items))
            }
            5 => {
                let len = self.argument(ai)? as usize;
                if len > MAX_ITEMS || len > (self.buf.len() - self.pos) / 2 {
                    return Err(CborError::UnexpectedEof);
                }
                let mut entries = Vec::with_capacity(len);
                for _ in 0..len {
                    let k = self.value(depth + 1)?;
                    let v = self.value(depth + 1)?;
                    entries.push((k, v));
                }
                Ok(Cbor::Map(entries))
            }
            7 => match ai {
                20 => Ok(Cbor::Bool(false)),
                21 => Ok(Cbor::Bool(true)),
                22 => Ok(Cbor::Null),
                26 => {
                    let b = self.take(4)?;
                    Ok(Cbor::Float(
                        f32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64
                    ))
                }
                27 => {
                    let b = self.take(8)?;
                    Ok(Cbor::Float(f64::from_be_bytes([
                        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                    ])))
                }
                other => Err(CborError::Unsupported(format!("simple/float ai {other}"))),
            },
            _ => unreachable!("major is 3 bits"),
        }
    }
}
