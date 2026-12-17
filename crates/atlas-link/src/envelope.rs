//! 事件信封（§6.4 公共信封 + 可丢性字段 + 来源/幂等键）。
//!
//! 字段：`event_id`（ULID，发起方生成）、`idempotency_key`（跨重连与重启稳定）、`seq`
//! （模块按流分配；节点外发时省略）、`type`（`域.事件名@vN`）、`source{host_id, node_id,
//! component}`、`ts_event`（源本地 UTC，Unix 秒）、`ts_received`（模块接收时填写，节点外发时
//! 省略）、`severity`、`droppability`（P0/P1/P2，按 §7.1 数据项表）、`payload`。
//!
//! 事件帧类型固定为 [`crate::frame::types::EVENT`]（`0x30`），载荷为 CBOR 映射。

use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::frame::{types, Frame, FrameError};
use crate::ulid::Ulid;

/// 事件来源：至少给出主机、节点、组件之一。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventSource {
    pub host_id: Option<String>,
    pub node_id: Option<String>,
    pub component: Option<String>,
}

impl EventSource {
    /// 节点自身产生的事件：`node_id` 必填，`host_id` 在未归属主机时省略，`component` 标出产生组件。
    pub fn node(
        node_id: impl Into<String>,
        host_id: Option<String>,
        component: impl Into<String>,
    ) -> Self {
        Self {
            host_id,
            node_id: Some(node_id.into()),
            component: Some(component.into()),
        }
    }

    pub fn is_present(&self) -> bool {
        [&self.host_id, &self.node_id, &self.component]
            .into_iter()
            .any(|v| v.as_deref().is_some_and(|s| !s.is_empty()))
    }
}

/// 一条事件的信封。
#[derive(Debug, Clone, PartialEq)]
pub struct EventEnvelope {
    pub event_id: String,
    pub idempotency_key: String,
    pub seq: Option<u64>,
    pub event_type: String,
    pub source: EventSource,
    pub ts_event: i64,
    pub ts_received: Option<i64>,
    pub severity: String,
    pub droppability: String,
    pub payload: Cbor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvelopeError {
    Cbor(CborError),
    Frame(FrameError),
    Invalid(String),
    NotEventFrame(u8),
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvelopeError::Cbor(e) => write!(f, "envelope CBOR error: {e}"),
            EnvelopeError::Frame(e) => write!(f, "envelope frame error: {e}"),
            EnvelopeError::Invalid(what) => write!(f, "invalid envelope: {what}"),
            EnvelopeError::NotEventFrame(kind) => {
                write!(f, "frame kind 0x{kind:02X} is not an event frame")
            }
        }
    }
}

impl std::error::Error for EnvelopeError {}

impl From<CborError> for EnvelopeError {
    fn from(value: CborError) -> Self {
        EnvelopeError::Cbor(value)
    }
}

impl From<FrameError> for EnvelopeError {
    fn from(value: FrameError) -> Self {
        EnvelopeError::Frame(value)
    }
}

fn valid_event_type(value: &str) -> bool {
    let Some((name, version)) = value.split_once('@') else {
        return false;
    };
    if name.is_empty() || !name.contains('.') || name.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = version.strip_prefix('v') else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn cbor_int(value: i64) -> Cbor {
    if value >= 0 {
        Cbor::UInt(value as u64)
    } else {
        Cbor::NInt(value)
    }
}

fn req_text(value: &Cbor, key: &str) -> Result<String, EnvelopeError> {
    value
        .get(key)
        .and_then(Cbor::as_text)
        .map(str::to_owned)
        .ok_or_else(|| EnvelopeError::Invalid(format!("missing or invalid `{key}`")))
}

fn opt_text(value: &Cbor, key: &str) -> Result<Option<String>, EnvelopeError> {
    match value.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_text()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| EnvelopeError::Invalid(format!("invalid `{key}`"))),
    }
}

impl EventEnvelope {
    /// 构造并校验信封；`seq` 与 `ts_received` 由模块侧填写，节点外发时为 `None`。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        event_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        event_type: impl Into<String>,
        source: EventSource,
        ts_event: i64,
        severity: impl Into<String>,
        droppability: impl Into<String>,
        payload: Cbor,
    ) -> Result<Self, EnvelopeError> {
        let envelope = Self {
            event_id: event_id.into(),
            idempotency_key: idempotency_key.into(),
            seq: None,
            event_type: event_type.into(),
            source,
            ts_event,
            ts_received: None,
            severity: severity.into(),
            droppability: droppability.into(),
            payload,
        };
        envelope.validate()?;
        Ok(envelope)
    }

    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if Ulid::parse(&self.event_id).is_none() {
            return Err(EnvelopeError::Invalid(
                "event_id must be a 26-char ULID".to_owned(),
            ));
        }
        if self.idempotency_key.trim().is_empty() {
            return Err(EnvelopeError::Invalid(
                "idempotency_key must not be empty".to_owned(),
            ));
        }
        if !valid_event_type(&self.event_type) {
            return Err(EnvelopeError::Invalid(format!(
                "event type must look like `domain.name@vN`, got `{}`",
                self.event_type
            )));
        }
        if !self.source.is_present() {
            return Err(EnvelopeError::Invalid(
                "source must identify at least one of host_id / node_id / component".to_owned(),
            ));
        }
        if self.severity.trim().is_empty() {
            return Err(EnvelopeError::Invalid(
                "severity must not be empty".to_owned(),
            ));
        }
        if !matches!(self.droppability.as_str(), "P0" | "P1" | "P2") {
            return Err(EnvelopeError::Invalid(format!(
                "droppability must be P0/P1/P2, got `{}`",
                self.droppability
            )));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, EnvelopeError> {
        self.validate()?;
        let mut source = Vec::new();
        if let Some(v) = &self.source.host_id {
            source.push((Cbor::text("host_id"), Cbor::text(v.clone())));
        }
        if let Some(v) = &self.source.node_id {
            source.push((Cbor::text("node_id"), Cbor::text(v.clone())));
        }
        if let Some(v) = &self.source.component {
            source.push((Cbor::text("component"), Cbor::text(v.clone())));
        }
        let mut entries = vec![
            (Cbor::text("event_id"), Cbor::text(self.event_id.clone())),
            (
                Cbor::text("idempotency_key"),
                Cbor::text(self.idempotency_key.clone()),
            ),
            (Cbor::text("type"), Cbor::text(self.event_type.clone())),
            (Cbor::text("source"), Cbor::Map(source)),
            (Cbor::text("ts_event"), cbor_int(self.ts_event)),
            (Cbor::text("severity"), Cbor::text(self.severity.clone())),
            (
                Cbor::text("droppability"),
                Cbor::text(self.droppability.clone()),
            ),
            (Cbor::text("payload"), self.payload.clone()),
        ];
        if let Some(seq) = self.seq {
            entries.push((Cbor::text("seq"), Cbor::UInt(seq)));
        }
        if let Some(ts) = self.ts_received {
            entries.push((Cbor::text("ts_received"), cbor_int(ts)));
        }
        Ok(Cbor::Map(entries).encode())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, EnvelopeError> {
        let value = Cbor::decode(bytes)?;
        if !matches!(value, Cbor::Map(_)) {
            return Err(EnvelopeError::Invalid("payload must be a map".to_owned()));
        }
        let event_id = req_text(&value, "event_id")?;
        let idempotency_key = req_text(&value, "idempotency_key")?;
        let event_type = req_text(&value, "type")?;
        let severity = req_text(&value, "severity")?;
        let droppability = req_text(&value, "droppability")?;
        let ts_event = value
            .get("ts_event")
            .and_then(Cbor::as_i64)
            .ok_or_else(|| EnvelopeError::Invalid("missing or invalid `ts_event`".to_owned()))?;
        let seq = match value.get("seq") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .ok_or_else(|| EnvelopeError::Invalid("invalid `seq`".to_owned()))?,
            ),
        };
        let ts_received = match value.get("ts_received") {
            None => None,
            Some(v) => Some(
                v.as_i64()
                    .ok_or_else(|| EnvelopeError::Invalid("invalid `ts_received`".to_owned()))?,
            ),
        };
        let source_value = value
            .get("source")
            .ok_or_else(|| EnvelopeError::Invalid("missing `source`".to_owned()))?;
        if !matches!(source_value, Cbor::Map(_)) {
            return Err(EnvelopeError::Invalid("`source` must be a map".to_owned()));
        }
        let source = EventSource {
            host_id: opt_text(source_value, "host_id")?,
            node_id: opt_text(source_value, "node_id")?,
            component: opt_text(source_value, "component")?,
        };
        let payload = value
            .get("payload")
            .cloned()
            .ok_or_else(|| EnvelopeError::Invalid("missing `payload`".to_owned()))?;
        let envelope = Self {
            event_id,
            idempotency_key,
            seq,
            event_type,
            source,
            ts_event,
            ts_received,
            severity,
            droppability,
            payload,
        };
        envelope.validate()?;
        Ok(envelope)
    }

    pub fn to_frame(&self) -> Result<Frame, EnvelopeError> {
        Ok(Frame::new(types::EVENT, self.encode()?)?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, EnvelopeError> {
        if frame.kind != types::EVENT {
            return Err(EnvelopeError::NotEventFrame(frame.kind));
        }
        Self::decode(&frame.payload)
    }
}
