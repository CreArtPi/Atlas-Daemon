//! 同步裁决（§7.2、A-6）：请求/裁决消息、节点侧裁决状态、本地超时与降级、
//! 已裁决 `gate_id` 去重、`gate.decided` 补发窗口与令牌桶限流。
//!
//! - `gate_id` 由节点生成，取单调 ULID（[`crate::ulid::UlidGenerator`]）；
//! - 超时默认 5000 毫秒；默认策略放行且可配默认拒绝；模块不可达时降级本地裁决；
//! - 已裁决来源：模块答复、超时本地默认、模块不可达本地降级；已裁决的 `gate_id` 不再
//!   请求，只允许补发 `gate.decided`；
//! - 补发受 10 分钟幂等窗口约束（[`RESEND_WINDOW_MS`]）；速率/突发参数可配置，未配置
//!   （`None`）时不得无上限补发；默认值文档未定义，须在 M0 前补定；
//! - `gate.decided` 通知走事件信封：`type = gate.decided@v1`、可丢性 P0，同一裁决复用同一
//!   `event_id` 与幂等键，便于模块在 10 分钟窗口内去重。

use std::collections::HashMap;
use std::fmt;

use crate::cbor::{Cbor, CborError};
use crate::envelope::{EnvelopeError, EventEnvelope, EventSource};
use crate::frame::{types, Frame, FrameError};
use crate::ulid::{Ulid, UlidGenerator};

/// 三个阻塞型事件（§7.2）。
pub const BLOCKING_EVENTS: [&str; 3] = [
    "mcdr.server_start_pre",
    "mcdr.server_stop",
    "mcdr.mcdr_stop",
];
/// 默认超时（毫秒）。
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// 补发窗口与模块侧 10 分钟幂等窗口对齐（毫秒）。
pub const RESEND_WINDOW_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    Cbor(CborError),
    Frame(FrameError),
    Envelope(EnvelopeError),
    Invalid(String),
    NotBlockingEvent(String),
    UnknownGate(String),
    AlreadyDecided(String),
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GateError::Cbor(e) => write!(f, "gate CBOR error: {e}"),
            GateError::Frame(e) => write!(f, "gate frame error: {e}"),
            GateError::Envelope(e) => write!(f, "gate envelope error: {e}"),
            GateError::Invalid(what) => write!(f, "invalid gate message: {what}"),
            GateError::NotBlockingEvent(name) => {
                write!(f, "`{name}` is not a blocking event")
            }
            GateError::UnknownGate(id) => write!(f, "unknown or undecided gate: {id}"),
            GateError::AlreadyDecided(id) => write!(f, "gate already decided: {id}"),
        }
    }
}

impl std::error::Error for GateError {}

impl From<CborError> for GateError {
    fn from(value: CborError) -> Self {
        GateError::Cbor(value)
    }
}
impl From<FrameError> for GateError {
    fn from(value: FrameError) -> Self {
        GateError::Frame(value)
    }
}
impl From<EnvelopeError> for GateError {
    fn from(value: EnvelopeError) -> Self {
        GateError::Envelope(value)
    }
}

fn cbor_int(value: i64) -> Cbor {
    if value >= 0 {
        Cbor::UInt(value as u64)
    } else {
        Cbor::NInt(value)
    }
}

fn req_text(value: &Cbor, key: &str) -> Result<String, GateError> {
    value
        .get(key)
        .and_then(Cbor::as_text)
        .map(str::to_owned)
        .ok_or_else(|| GateError::Invalid(format!("missing or invalid `{key}`")))
}

fn opt_text(value: &Cbor, key: &str) -> Result<Option<String>, GateError> {
    match value.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_text()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| GateError::Invalid(format!("invalid `{key}`"))),
    }
}

fn validate_gate_id(gate_id: &str) -> Result<(), GateError> {
    if Ulid::parse(gate_id).is_none() {
        return Err(GateError::Invalid(
            "gate_id must be a 26-char ULID".to_owned(),
        ));
    }
    Ok(())
}

/// 裁决请求（`gate.requested` 的同步通道版本）：`gate_id`、事件名与上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct GateRequest {
    pub gate_id: String,
    pub event: String,
    pub context: Cbor,
}

impl GateRequest {
    pub fn new(
        gate_id: impl Into<String>,
        event: impl Into<String>,
        context: Cbor,
    ) -> Result<Self, GateError> {
        let gate_id = gate_id.into();
        let event = event.into();
        validate_gate_id(&gate_id)?;
        if !BLOCKING_EVENTS.contains(&event.as_str()) {
            return Err(GateError::NotBlockingEvent(event));
        }
        if !matches!(context, Cbor::Map(_)) {
            return Err(GateError::Invalid(
                "request context must be a CBOR map".to_owned(),
            ));
        }
        Ok(Self {
            gate_id,
            event,
            context,
        })
    }

    pub fn to_frame(&self) -> Result<Frame, GateError> {
        let payload = Cbor::map([
            ("gate_id", Cbor::text(self.gate_id.clone())),
            ("event", Cbor::text(self.event.clone())),
            ("context", self.context.clone()),
        ]);
        Ok(Frame::new(types::GATE_REQUEST, payload.encode())?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, GateError> {
        if frame.kind != types::GATE_REQUEST {
            return Err(GateError::Invalid(format!(
                "frame kind 0x{:02X} is not a gate request",
                frame.kind
            )));
        }
        let value = Cbor::decode(&frame.payload)?;
        let gate_id = req_text(&value, "gate_id")?;
        let event = req_text(&value, "event")?;
        let context = value
            .get("context")
            .cloned()
            .ok_or_else(|| GateError::Invalid("missing `context`".to_owned()))?;
        Self::new(gate_id, event, context)
    }
}

/// 单个裁决者的意见。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateVote {
    pub decider: String,
    pub allow: bool,
    pub reason: Option<String>,
}

/// 裁决结果：任一裁决者拒绝即拒绝，并保留全部裁决者与理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateDecision {
    pub gate_id: String,
    pub allow: bool,
    pub votes: Vec<GateVote>,
}

impl GateDecision {
    /// 汇总多个裁决者：全部允许才允许；至少需要一个裁决者。
    pub fn aggregate(gate_id: impl Into<String>, votes: Vec<GateVote>) -> Result<Self, GateError> {
        let gate_id = gate_id.into();
        validate_gate_id(&gate_id)?;
        if votes.is_empty() {
            return Err(GateError::Invalid(
                "a decision needs at least one vote".to_owned(),
            ));
        }
        let allow = votes.iter().all(|vote| vote.allow);
        Ok(Self {
            gate_id,
            allow,
            votes,
        })
    }

    pub fn to_frame(&self) -> Result<Frame, GateError> {
        let votes: Vec<Cbor> = self
            .votes
            .iter()
            .map(|vote| {
                let mut entries = vec![
                    (Cbor::text("decider"), Cbor::text(vote.decider.clone())),
                    (Cbor::text("allow"), Cbor::Bool(vote.allow)),
                ];
                if let Some(reason) = &vote.reason {
                    entries.push((Cbor::text("reason"), Cbor::text(reason.clone())));
                }
                Cbor::Map(entries)
            })
            .collect();
        let payload = Cbor::map([
            ("gate_id", Cbor::text(self.gate_id.clone())),
            ("allow", Cbor::Bool(self.allow)),
            ("votes", Cbor::Array(votes)),
        ]);
        Ok(Frame::new(types::GATE_DECISION, payload.encode())?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, GateError> {
        if frame.kind != types::GATE_DECISION {
            return Err(GateError::Invalid(format!(
                "frame kind 0x{:02X} is not a gate decision",
                frame.kind
            )));
        }
        let value = Cbor::decode(&frame.payload)?;
        let gate_id = req_text(&value, "gate_id")?;
        let allow = value
            .get("allow")
            .and_then(Cbor::as_bool)
            .ok_or_else(|| GateError::Invalid("missing or invalid `allow`".to_owned()))?;
        let items = value
            .get("votes")
            .and_then(Cbor::as_array)
            .ok_or_else(|| GateError::Invalid("missing `votes`".to_owned()))?;
        let mut votes = Vec::with_capacity(items.len());
        for item in items {
            let decider = req_text(item, "decider")?;
            let vote_allow = item
                .get("allow")
                .and_then(Cbor::as_bool)
                .ok_or_else(|| GateError::Invalid("vote missing `allow`".to_owned()))?;
            let reason = opt_text(item, "reason")?;
            votes.push(GateVote {
                decider,
                allow: vote_allow,
                reason,
            });
        }
        let decision = Self::aggregate(gate_id, votes)?;
        if decision.allow != allow {
            return Err(GateError::Invalid(
                "`allow` is inconsistent with votes (any deny must deny)".to_owned(),
            ));
        }
        Ok(decision)
    }
}

/// 裁决来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionSource {
    /// 模块答复的结果。
    Module,
    /// 超时后按本地默认策略给出的结果。
    TimeoutDefault,
    /// 模块不可达（或会话恢复期）时降级本地裁决的结果。
    LocalFallback,
}

impl DecisionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionSource::Module => "module",
            DecisionSource::TimeoutDefault => "timeout_default",
            DecisionSource::LocalFallback => "local_fallback",
        }
    }
}

/// 已裁决记录。
#[derive(Debug, Clone, PartialEq)]
pub struct DecidedGate {
    pub gate_id: String,
    pub event: String,
    pub allow: bool,
    pub source: DecisionSource,
    pub votes: Vec<GateVote>,
    pub decided_at_ms: u64,
    pub resend_until_ms: u64,
    /// `gate.decided` 通知使用的 `event_id`（ULID），补发复用同一个。
    pub notification_event_id: String,
    pub confirmed: bool,
}

/// 裁决客户端配置。
#[derive(Debug, Clone)]
pub struct GateConfig {
    /// 等待模块答复的超时（毫秒），默认 5000。
    pub timeout_ms: u64,
    /// 默认策略：true 放行（默认），false 默认拒绝。
    pub default_allow: bool,
    /// 补发速率（条/秒）；`None` 表示文档未定稿/未配置，不得补发。
    pub resend_rate_per_sec: Option<f64>,
    /// 补发突发容量（条）；`None` 表示不得补发。
    pub resend_burst: Option<f64>,
    /// 补发窗口（毫秒），默认 10 分钟，与模块幂等窗口对齐。
    pub resend_window_ms: u64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            default_allow: true,
            resend_rate_per_sec: None,
            resend_burst: None,
            resend_window_ms: RESEND_WINDOW_MS,
        }
    }
}

struct PendingGate {
    event: String,
    sent_at_ms: u64,
}

/// 节点侧同步裁决客户端（sans-IO）。
pub struct GateClient {
    node_id: String,
    config: GateConfig,
    generator: UlidGenerator,
    pending: HashMap<String, PendingGate>,
    decided: HashMap<String, DecidedGate>,
    unconfirmed: Vec<String>,
    tokens: f64,
    last_refill_ms: u64,
}

impl GateClient {
    pub fn new(node_id: impl Into<String>, config: GateConfig) -> Self {
        let tokens = config.resend_burst.unwrap_or(0.0);
        Self {
            node_id: node_id.into(),
            config,
            generator: UlidGenerator::new(),
            pending: HashMap::new(),
            decided: HashMap::new(),
            unconfirmed: Vec::new(),
            tokens,
            last_refill_ms: 0,
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn config(&self) -> &GateConfig {
        &self.config
    }

    /// 为一次阻塞型事件生成 `gate_id` 并构造裁决请求帧（`gate.requested` 走总线，不在本方法内）。
    pub fn begin_gate(
        &mut self,
        event: &str,
        context: Cbor,
        now_ms: u64,
    ) -> Result<(GateRequest, Frame), GateError> {
        let gate_id = self.generator.generate(now_ms).to_string();
        let request = GateRequest::new(gate_id.clone(), event, context)?;
        let frame = request.to_frame()?;
        self.pending.insert(
            gate_id.clone(),
            PendingGate {
                event: event.to_owned(),
                sent_at_ms: now_ms,
            },
        );
        Ok((request, frame))
    }

    /// 处理模块裁决帧；同一 `gate_id` 已裁决时返回 `AlreadyDecided`（不重复裁决）。
    pub fn on_decision(&mut self, frame: Frame, now_ms: u64) -> Result<DecidedGate, GateError> {
        let decision = GateDecision::from_frame(&frame)?;
        if self.decided.contains_key(&decision.gate_id) {
            return Err(GateError::AlreadyDecided(decision.gate_id));
        }
        let Some(pending) = self.pending.remove(&decision.gate_id) else {
            return Err(GateError::UnknownGate(decision.gate_id));
        };
        Ok(self.record_decision(
            &decision.gate_id,
            &pending.event,
            decision.allow,
            DecisionSource::Module,
            decision.votes,
            now_ms,
        ))
    }

    /// 超时检查：未超时返回 `Ok(None)`；超时按默认策略裁决（放行/默认拒绝）。
    pub fn on_timeout(
        &mut self,
        gate_id: &str,
        now_ms: u64,
    ) -> Result<Option<DecidedGate>, GateError> {
        if self.decided.contains_key(gate_id) {
            return Ok(None);
        }
        let Some(pending) = self.pending.get(gate_id) else {
            return Err(GateError::UnknownGate(gate_id.to_owned()));
        };
        if now_ms.saturating_sub(pending.sent_at_ms) < self.config.timeout_ms {
            return Ok(None);
        }
        let event = pending.event.clone();
        self.pending.remove(gate_id);
        let allow = self.config.default_allow;
        let votes = vec![GateVote {
            decider: "local_default_policy".to_owned(),
            allow,
            reason: Some("timeout waiting for module decision".to_owned()),
        }];
        Ok(Some(self.record_decision(
            gate_id,
            &event,
            allow,
            DecisionSource::TimeoutDefault,
            votes,
            now_ms,
        )))
    }

    /// 模块不可达（或会话恢复期）时降级本地裁决；不阻塞启动。
    pub fn local_fallback(
        &mut self,
        gate_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<DecidedGate, GateError> {
        if self.decided.contains_key(gate_id) {
            return Err(GateError::AlreadyDecided(gate_id.to_owned()));
        }
        let Some(pending) = self.pending.remove(gate_id) else {
            return Err(GateError::UnknownGate(gate_id.to_owned()));
        };
        let allow = self.config.default_allow;
        let votes = vec![GateVote {
            decider: "local_fallback".to_owned(),
            allow,
            reason: Some(reason.to_owned()),
        }];
        Ok(self.record_decision(
            gate_id,
            &pending.event,
            allow,
            DecisionSource::LocalFallback,
            votes,
            now_ms,
        ))
    }

    pub fn is_decided(&self, gate_id: &str) -> bool {
        self.decided.contains_key(gate_id)
    }

    pub fn decided(&self, gate_id: &str) -> Option<&DecidedGate> {
        self.decided.get(gate_id)
    }

    pub fn pending_ids(&self) -> Vec<&str> {
        self.pending.keys().map(String::as_str).collect()
    }

    /// 构造 `gate.decided@v1` 通知信封（P0，可丢性永不丢弃）；同一裁决复用同一 event_id。
    pub fn decision_envelope(&self, gate_id: &str) -> Result<EventEnvelope, GateError> {
        let Some(decided) = self.decided.get(gate_id) else {
            return Err(GateError::UnknownGate(gate_id.to_owned()));
        };
        let votes: Vec<Cbor> = decided
            .votes
            .iter()
            .map(|vote| {
                let mut entries = vec![
                    (Cbor::text("decider"), Cbor::text(vote.decider.clone())),
                    (Cbor::text("allow"), Cbor::Bool(vote.allow)),
                ];
                if let Some(reason) = &vote.reason {
                    entries.push((Cbor::text("reason"), Cbor::text(reason.clone())));
                }
                Cbor::Map(entries)
            })
            .collect();
        let payload = Cbor::map([
            ("gate_id", Cbor::text(decided.gate_id.clone())),
            ("event", Cbor::text(decided.event.clone())),
            ("allow", Cbor::Bool(decided.allow)),
            ("source", Cbor::text(decided.source.as_str())),
            ("deciders", Cbor::Array(votes)),
            ("decided_at_ms", cbor_int(decided.decided_at_ms as i64)),
        ]);
        EventEnvelope::new(
            decided.notification_event_id.clone(),
            format!("gate.decided:{}", decided.gate_id),
            "gate.decided@v1",
            EventSource::node(self.node_id.clone(), None, "node"),
            (decided.decided_at_ms / 1000) as i64,
            "INFO",
            "P0",
            payload,
        )
        .map_err(GateError::Envelope)
    }

    /// 模块确认 `gate.decided` 落盘：停止补发；返回是否由未确认转为已确认。
    pub fn confirm_decided(&mut self, gate_id: &str) -> bool {
        if let Some(decided) = self.decided.get_mut(gate_id) {
            if !decided.confirmed {
                decided.confirmed = true;
                self.unconfirmed.retain(|id| id != gate_id);
                return true;
            }
        }
        false
    }

    /// 补发节拍：返回本轮应补发的 `gate.decided` 信封。
    ///
    /// 未配置速率/突发（`None`）时不补发；超出 10 分钟窗口的未确认项停止补发（已裁决标记保留，
    /// 不再重复请求）；窗口内按独立令牌桶限流。
    pub fn tick_resend(&mut self, now_ms: u64) -> Vec<EventEnvelope> {
        let (Some(rate), Some(burst)) = (self.config.resend_rate_per_sec, self.config.resend_burst)
        else {
            return Vec::new();
        };
        if rate <= 0.0 || burst <= 0.0 {
            return Vec::new();
        }
        // 清理已确认或超窗的未确认项。
        let decided = &self.decided;
        self.unconfirmed.retain(|id| {
            decided
                .get(id)
                .is_some_and(|d| !d.confirmed && now_ms < d.resend_until_ms)
        });
        if self.unconfirmed.is_empty() {
            return Vec::new();
        }
        // 令牌桶补充（容量 = burst）。
        if now_ms > self.last_refill_ms {
            let elapsed = (now_ms - self.last_refill_ms) as f64 / 1000.0;
            self.tokens = (self.tokens + elapsed * rate).min(burst);
            self.last_refill_ms = now_ms;
        }
        let ids = self.unconfirmed.clone();
        let mut out = Vec::new();
        for gate_id in ids {
            if self.tokens < 1.0 {
                break;
            }
            if let Ok(envelope) = self.decision_envelope(&gate_id) {
                out.push(envelope);
                self.tokens -= 1.0;
                // 轮转：已补发的移到队尾，避免多个未确认项时前面的项长期占用令牌。
                self.unconfirmed.retain(|id| id != &gate_id);
                self.unconfirmed.push(gate_id);
            }
        }
        out
    }

    fn record_decision(
        &mut self,
        gate_id: &str,
        event: &str,
        allow: bool,
        source: DecisionSource,
        votes: Vec<GateVote>,
        now_ms: u64,
    ) -> DecidedGate {
        let notification_event_id = self.generator.generate(now_ms).to_string();
        let decided = DecidedGate {
            gate_id: gate_id.to_owned(),
            event: event.to_owned(),
            allow,
            source,
            votes,
            decided_at_ms: now_ms,
            resend_until_ms: now_ms.saturating_add(self.config.resend_window_ms),
            notification_event_id,
            confirmed: false,
        };
        self.decided.insert(gate_id.to_owned(), decided.clone());
        self.unconfirmed.push(gate_id.to_owned());
        decided
    }
}
