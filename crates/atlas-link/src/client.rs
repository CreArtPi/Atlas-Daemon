//! 节点侧链路客户端状态机（`LinkClient`）：把 TCP 传输、握手/会话恢复、心跳/退避、
//! outbox/inbox 与 gate 裁决串成一个可单步驱动的客户端（sans-IO 循环体）。
//!
//! 循环由调用方反复调用 [`LinkClient::step`] 驱动；测试与 `atlas-cli` 均按此使用。
//! 行为要点：
//! - 首次接入先 Register（可配），再 Hello → Challenge → Signed → SessionOk；管理员审批未完成时
//!   收到 `NP.auth.not_approved` 后重新提交 Register 并延迟重试 Hello；
//! - 断线后先按退避重连，会话未过期则用 SessionResume 恢复；恢复被拒则在同一连接上退回完整握手
//!   （模块重启导致注册丢失时重新 Register）；`RetryLater` 按建议时长退避；
//! - 每 10 秒心跳（配置可调）；30 秒未收到判降级、90 秒判离线（默认）；离线触发断线重连；
//!   心跳帧可携带状态载荷（[`LinkClient::set_heartbeat_payload`]，由调用方每轮刷新）；
//! - 日志类可丢事件支持批次帧直发（[`LinkClient::send_batch_events`]；不进 outbox，失败由调用方回退
//!   单条 `send_event` 入 outbox 重试）；
//! - 外发事件进 [`Outbox`]（可持久化），按 `ACK`（帧类型 `0x42`，实现约定）确认后移除；
//!   未确认事件在重连后继续发送，超窗由 outbox 报告 `expired`；
//! - 收到的 `gate.decided` 走 outbox（P0，复用同一 event_id，确认后通知 `GateClient`）；
//!   裁决请求在已建立会话时发 `GateRequest`，超时/断线/会话恢复期本地降级；
//! - 收到的事件经 [`Inbox`] 去重后进入 `drain_received` 队列；模块来源（无 `node_id`）以
//!   `"module"` 作为去重键的来源部分。

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::batch::Batch;
use crate::cbor::{Cbor, CborError};
use crate::envelope::{EnvelopeError, EventEnvelope};
use crate::frame::{types, Frame, FrameError};
use crate::gate::{DecisionSource, GateClient, GateConfig, GateError, GateVote};
use crate::handshake::{HandshakeError, Identity, ProtocolVersion};
use crate::heartbeat::{Backoff, Heartbeat, HeartbeatConfig, LinkStatus};
use crate::outbox::{Inbox, Outbox, OutboxConfig, OutboxError};
use crate::session::{Established, NodeHandshake};
use crate::transport::{TcpTransport, TransportError};
use crate::ulid::UlidGenerator;

pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_HANDSHAKE_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_REGISTER_RETRY_MS: u64 = 1_000;
pub const DEFAULT_INBOX_WINDOW_MS: u64 = 10 * 60 * 1000;
pub const DEFAULT_MAX_BATCH: usize = 32;

/// 重连退避参数（默认值按 FR-XS-05）。
#[derive(Debug, Clone)]
pub struct ReconnectConfig {
    pub base_ms: u64,
    pub max_ms: u64,
    pub first_extra_ms: u64,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            base_ms: 1_000,
            max_ms: 60_000,
            first_extra_ms: 5_000,
        }
    }
}

/// 链路客户端配置。
#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub addr: String,
    pub node_id: String,
    pub host_id: Option<String>,
    pub protocol_version: ProtocolVersion,
    pub capabilities: Vec<String>,
    /// 首次接入是否发送 Register（默认 `true`）。
    pub register: bool,
    pub connect_timeout_ms: u64,
    pub handshake_timeout_ms: u64,
    /// 收到 `NP.auth.not_approved` 后重发 Register 并重试 Hello 的间隔。
    pub register_retry_ms: u64,
    pub reconnect: ReconnectConfig,
    pub heartbeat: HeartbeatConfig,
    pub gate: GateConfig,
    pub outbox: OutboxConfig,
    pub inbox_window_ms: u64,
    /// 指定则外发队列持久化到该文件（断点续传）。
    pub outbox_path: Option<PathBuf>,
    pub max_batch: usize,
}

impl LinkConfig {
    pub fn new(addr: impl Into<String>, node_id: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            node_id: node_id.into(),
            host_id: None,
            protocol_version: ProtocolVersion::new(1, 0),
            capabilities: Vec::new(),
            register: true,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            handshake_timeout_ms: DEFAULT_HANDSHAKE_TIMEOUT_MS,
            register_retry_ms: DEFAULT_REGISTER_RETRY_MS,
            reconnect: ReconnectConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            gate: GateConfig::default(),
            outbox: OutboxConfig::default(),
            inbox_window_ms: DEFAULT_INBOX_WINDOW_MS,
            outbox_path: None,
            max_batch: DEFAULT_MAX_BATCH,
        }
    }
}

#[derive(Debug)]
pub enum LinkError {
    Transport(TransportError),
    Handshake(HandshakeError),
    Outbox(OutboxError),
    Gate(GateError),
    Envelope(EnvelopeError),
    Frame(FrameError),
    Cbor(CborError),
    Invalid(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Transport(e) => write!(f, "link transport error: {e}"),
            LinkError::Handshake(e) => write!(f, "link handshake error: {e}"),
            LinkError::Outbox(e) => write!(f, "link outbox error: {e}"),
            LinkError::Gate(e) => write!(f, "link gate error: {e}"),
            LinkError::Envelope(e) => write!(f, "link envelope error: {e}"),
            LinkError::Frame(e) => write!(f, "link frame error: {e}"),
            LinkError::Cbor(e) => write!(f, "link CBOR error: {e}"),
            LinkError::Invalid(what) => write!(f, "link invalid data: {what}"),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<TransportError> for LinkError {
    fn from(value: TransportError) -> Self {
        LinkError::Transport(value)
    }
}
impl From<HandshakeError> for LinkError {
    fn from(value: HandshakeError) -> Self {
        LinkError::Handshake(value)
    }
}
impl From<OutboxError> for LinkError {
    fn from(value: OutboxError) -> Self {
        LinkError::Outbox(value)
    }
}
impl From<GateError> for LinkError {
    fn from(value: GateError) -> Self {
        LinkError::Gate(value)
    }
}
impl From<EnvelopeError> for LinkError {
    fn from(value: EnvelopeError) -> Self {
        LinkError::Envelope(value)
    }
}
impl From<FrameError> for LinkError {
    fn from(value: FrameError) -> Self {
        LinkError::Frame(value)
    }
}
impl From<CborError> for LinkError {
    fn from(value: CborError) -> Self {
        LinkError::Cbor(value)
    }
}

/// 事件投递确认（实现约定：帧类型 `0x42`，载荷 CBOR 映射 `{event_id}`；待模块侧对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventAck {
    pub event_id: String,
}

impl EventAck {
    pub fn to_frame(&self) -> Result<Frame, LinkError> {
        if self.event_id.is_empty() {
            return Err(LinkError::Invalid(
                "ack event_id must not be empty".to_owned(),
            ));
        }
        let payload = Cbor::map([("event_id", Cbor::text(self.event_id.clone()))]);
        Ok(Frame::new(types::ACK, payload.encode())?)
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, LinkError> {
        if frame.kind != types::ACK {
            return Err(LinkError::Invalid(format!(
                "frame kind 0x{:02X} is not an ack",
                frame.kind
            )));
        }
        let value = Cbor::decode(&frame.payload)?;
        let event_id = value
            .get("event_id")
            .and_then(Cbor::as_text)
            .ok_or_else(|| LinkError::Invalid("ack missing `event_id`".to_owned()))?
            .to_owned();
        if event_id.is_empty() {
            return Err(LinkError::Invalid(
                "ack event_id must not be empty".to_owned(),
            ));
        }
        Ok(Self { event_id })
    }
}

/// 客户端运行统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub connect_attempts: u64,
    pub reconnect_attempts: u64,
    pub full_handshakes: u64,
    pub session_resumes: u64,
    pub events_sent: u64,
    pub events_acked: u64,
    pub events_expired: u64,
    /// 因 outbox 满且采用 `DropOldestLowest` 策略而被淘汰的事件数量。
    pub events_dropped_overflow: u64,
    pub events_received: u64,
    pub events_deduplicated: u64,
    pub gate_requests: u64,
    pub gate_local_decisions: u64,
}

/// 一次阻塞型事件的裁决结果（供 `GateDecider` 桥接）。
#[derive(Debug, Clone, PartialEq)]
pub struct GateDecisionView {
    pub gate_id: String,
    pub event: String,
    pub allow: bool,
    pub source: DecisionSource,
    pub deciders: Vec<GateVote>,
}

/// 链路客户端。
pub struct LinkClient {
    config: LinkConfig,
    identity: Box<dyn Identity>,
    backoff: Backoff,
    ulids: UlidGenerator,
    transport: Option<TcpTransport>,
    handshake: Option<NodeHandshake>,
    resuming: bool,
    handshake_deadline_ms: Option<u64>,
    hello_retry_at_ms: Option<u64>,
    registered: bool,
    host_id: Option<String>,
    session: Option<Established>,
    heartbeat: Heartbeat,
    last_now_ms: u64,
    outbox: Outbox,
    outbox_dirty: bool,
    inbox: Inbox,
    gate: GateClient,
    gate_notification_ids: HashMap<String, String>,
    received: Vec<EventEnvelope>,
    expired: Vec<String>,
    next_connect_at_ms: u64,
    stats: LinkStats,
    last_error: Option<String>,
    heartbeat_payload: Option<Vec<u8>>,
}

impl LinkClient {
    pub fn new(
        config: LinkConfig,
        identity: Box<dyn Identity>,
        now_ms: u64,
    ) -> Result<Self, LinkError> {
        let seed = now_ms ^ ((std::process::id() as u64) << 32) ^ 0x5DEECE66D;
        let backoff = Backoff::with_seed(
            config.reconnect.base_ms,
            config.reconnect.max_ms,
            config.reconnect.first_extra_ms,
            seed,
        );
        let outbox = match &config.outbox_path {
            Some(path) => Outbox::load(path, config.outbox.clone()).map_err(LinkError::Outbox)?,
            None => Outbox::new(config.outbox.clone()),
        };
        let host_id = config.host_id.clone();
        let heartbeat = Heartbeat::new(config.heartbeat, now_ms);
        let gate = GateClient::new(config.node_id.clone(), config.gate.clone());
        Ok(Self {
            backoff,
            ulids: UlidGenerator::new(),
            transport: None,
            handshake: None,
            resuming: false,
            handshake_deadline_ms: None,
            hello_retry_at_ms: None,
            registered: false,
            host_id,
            session: None,
            heartbeat,
            last_now_ms: now_ms,
            outbox,
            outbox_dirty: false,
            inbox: Inbox::new(config.inbox_window_ms),
            gate,
            gate_notification_ids: HashMap::new(),
            received: Vec::new(),
            expired: Vec::new(),
            next_connect_at_ms: 0,
            stats: LinkStats::default(),
            last_error: None,
            heartbeat_payload: None,
            config,
            identity,
        })
    }

    pub fn config(&self) -> &LinkConfig {
        &self.config
    }

    pub fn stats(&self) -> &LinkStats {
        &self.stats
    }

    pub fn session(&self) -> Option<&Established> {
        self.session.as_ref()
    }

    pub fn host_id(&self) -> Option<&str> {
        self.host_id.as_deref()
    }

    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    pub fn gate_client(&self) -> &GateClient {
        &self.gate
    }

    /// 最近一次内部错误（断线原因等），便于诊断。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 当前连接状态：未连接为 `Offline`，否则按心跳静默时长判定。
    pub fn status(&self) -> LinkStatus {
        if self.transport.is_none() {
            LinkStatus::Offline
        } else {
            self.heartbeat.status(self.last_now_ms)
        }
    }

    pub fn is_connected(&self) -> bool {
        self.transport.is_some()
    }

    /// 已完成握手/会话恢复且没有待重试的注册。
    pub fn is_established(&self) -> bool {
        self.transport.is_some() && self.handshake.is_none() && self.hello_retry_at_ms.is_none()
    }

    /// 取走已接收并去重的事件。
    pub fn drain_received(&mut self) -> Vec<EventEnvelope> {
        std::mem::take(&mut self.received)
    }

    /// 设置下一次心跳帧携带的原始载荷（CBOR 字节；`None` 为空心跳）。调用方可在每轮 `step` 前刷新，
    /// 用于按心跳周期上报状态快照与日志丢弃计数（FR-MGR-02、FR-CAP-02 原型）。
    pub fn set_heartbeat_payload(&mut self, payload: Option<Vec<u8>>) {
        self.heartbeat_payload = payload;
    }

    /// 把多条事件信封合并为一个批量帧（`BATCH`，类型 `0x20`）直接发送，不经 outbox、不等待 ACK。
    ///
    /// 用于 P1 日志条目的批量上报：会话未建立或发送失败返回 `Err`，调用方应回退
    /// [`LinkClient::send_event`]（入 outbox，可跨重连续传）；成功返回发送条数并累加
    /// `events_sent`。
    pub fn send_batch_events(&mut self, envelopes: &[EventEnvelope]) -> Result<usize, LinkError> {
        if envelopes.is_empty() {
            return Ok(0);
        }
        if !self.is_established() {
            return Err(LinkError::Invalid(
                "cannot send batch: session not established".to_owned(),
            ));
        }
        let mut batch = Batch::new();
        for envelope in envelopes {
            let frame = envelope.to_frame()?;
            batch = batch.push(types::EVENT, frame.payload);
        }
        let frame = batch
            .to_frame()
            .map_err(|error| LinkError::Invalid(format!("build batch: {error}")))?;
        if !self.send(&frame) {
            return Err(LinkError::Invalid("send batch failed".to_owned()));
        }
        self.stats.events_sent += envelopes.len() as u64;
        Ok(envelopes.len())
    }

    /// 超出 10 分钟窗口、不再重发的事件 ID。
    pub fn expired_events(&self) -> &[String] {
        &self.expired
    }

    /// 外发一条事件：进入 outbox，由 `step` 在会话建立后发送；确认前可跨重连/重启续传。
    pub fn send_event(&mut self, envelope: EventEnvelope, now_ms: u64) -> Result<(), LinkError> {
        let mut dropped = Vec::new();
        self.outbox
            .push(envelope, now_ms, &mut dropped)
            .map_err(LinkError::Outbox)?;
        self.stats.events_dropped_overflow += dropped.len() as u64;
        self.outbox_dirty = true;
        // 离线时 `step` 会在连接阶段提前返回；入队本身必须立即持久化，
        // 否则进程在下次成功联网前退出会丢失刚入队的事件。
        self.persist_outbox()?;
        Ok(())
    }

    /// 发起一次阻塞型事件裁决：返回 `gate_id`，由调用方随后轮询 [`LinkClient::gate_outcome`]。
    ///
    /// 会话未建立（断线或恢复期）时立即本地降级裁决并排队 `gate.decided`。
    pub fn begin_gate(
        &mut self,
        event: &str,
        context: Cbor,
        now_ms: u64,
    ) -> Result<String, LinkError> {
        let (request, frame) = self.gate.begin_gate(event, context, now_ms)?;
        let gate_id = request.gate_id.clone();
        self.stats.gate_requests += 1;
        if self.is_established() {
            // 发送失败会触发断线处理，其中把在途 gate 本地降级。
            let _ = self.send(&frame);
        } else {
            let decided = self.gate.local_fallback(
                &gate_id,
                "module unreachable or session resuming",
                now_ms,
            )?;
            self.stats.gate_local_decisions += 1;
            self.enqueue_gate_decided(&decided.gate_id, now_ms)?;
        }
        Ok(gate_id)
    }

    /// 查询裁决结果：`None` 表示仍在等待模块答复（未超时）。
    pub fn gate_outcome(
        &mut self,
        gate_id: &str,
        now_ms: u64,
    ) -> Result<Option<GateDecisionView>, LinkError> {
        if let Some(decided) = self.gate.decided(gate_id) {
            return Ok(Some(Self::view(decided)));
        }
        if !self.gate.pending_ids().contains(&gate_id) {
            return Err(LinkError::Gate(GateError::UnknownGate(gate_id.to_owned())));
        }
        if !self.is_established() {
            let decided = self.gate.local_fallback(
                gate_id,
                "module unreachable or session resuming",
                now_ms,
            )?;
            self.stats.gate_local_decisions += 1;
            self.enqueue_gate_decided(&decided.gate_id, now_ms)?;
            return Ok(Some(Self::view(&decided)));
        }
        if let Some(decided) = self.gate.on_timeout(gate_id, now_ms)? {
            self.stats.gate_local_decisions += 1;
            self.enqueue_gate_decided(&decided.gate_id, now_ms)?;
            return Ok(Some(Self::view(&decided)));
        }
        Ok(None)
    }

    fn view(decided: &crate::gate::DecidedGate) -> GateDecisionView {
        GateDecisionView {
            gate_id: decided.gate_id.clone(),
            event: decided.event.clone(),
            allow: decided.allow,
            source: decided.source,
            deciders: decided.votes.clone(),
        }
    }

    /// 驱动客户端一步：连接/重连、读帧、握手推进、心跳、裁决超时与 outbox 发送。
    pub fn step(&mut self, now_ms: u64) -> Result<(), LinkError> {
        self.last_now_ms = now_ms;
        if self.transport.is_none() {
            if now_ms >= self.next_connect_at_ms {
                self.try_connect(now_ms)?;
            }
            return Ok(());
        }

        let frames = match self.transport.as_mut() {
            Some(transport) => match transport.try_read() {
                Ok(frames) => frames,
                Err(TransportError::Disconnected) => {
                    self.handle_disconnect(now_ms, "connection closed");
                    return Ok(());
                }
                Err(TransportError::Io(_)) => {
                    self.handle_disconnect(now_ms, "transport io error");
                    return Ok(());
                }
                Err(TransportError::Frame(_)) => {
                    self.handle_disconnect(now_ms, "frame error");
                    return Ok(());
                }
                Err(TransportError::InvalidAddress(_)) => {
                    self.handle_disconnect(now_ms, "invalid address");
                    return Ok(());
                }
            },
            None => return Ok(()),
        };

        for frame in frames {
            self.heartbeat.on_frame_received(now_ms);
            self.handle_frame(frame, now_ms)?;
            if self.transport.is_none() {
                return Ok(());
            }
        }

        // 握手进行中：检查超时；会话恢复期间在途裁决本地降级。
        if self.handshake.is_some() {
            if let Some(deadline) = self.handshake_deadline_ms {
                if now_ms >= deadline {
                    self.handle_disconnect(now_ms, "handshake timeout");
                    return Ok(());
                }
            }
            self.fallback_pending_gates(now_ms, "session recovery");
            return Ok(());
        }

        // 注册后重试 Hello。
        if let Some(at) = self.hello_retry_at_ms {
            if now_ms >= at {
                self.hello_retry_at_ms = None;
                if !self.start_full_handshake(now_ms)? {
                    return Ok(());
                }
            }
        }
        // 会话尚未建立（等待注册审批后重试 Hello）：暂不发心跳与外发队列。
        if !self.is_established() {
            return Ok(());
        }

        // 心跳发送（可携带状态载荷；见 `set_heartbeat_payload`）。
        if self.heartbeat.tick(now_ms) {
            let payload = self.heartbeat_payload.clone().unwrap_or_default();
            let frame = Frame::new(types::HEARTBEAT, payload)?;
            if !self.send(&frame) {
                return Ok(());
            }
        }

        // 长时间未收到任何帧 → 离线，断开重连。
        if self.heartbeat.status(now_ms) == LinkStatus::Offline {
            self.handle_disconnect(now_ms, "heartbeat offline");
            return Ok(());
        }

        // 在途裁决超时。
        let pending: Vec<String> = self
            .gate
            .pending_ids()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for gate_id in pending {
            if let Some(decided) = self.gate.on_timeout(&gate_id, now_ms)? {
                self.stats.gate_local_decisions += 1;
                self.enqueue_gate_decided(&decided.gate_id, now_ms)?;
            }
        }

        // 外发队列。
        let pump = self.outbox.pump(now_ms, self.config.max_batch)?;
        for event_id in &pump.expired {
            self.expired.push(event_id.clone());
            self.stats.events_expired += 1;
        }
        if !pump.expired.is_empty() {
            self.outbox_dirty = true;
        }
        for envelope in pump.due {
            let frame = envelope.to_frame()?;
            if !self.send(&frame) {
                return Ok(());
            }
            self.stats.events_sent += 1;
        }

        self.persist_outbox()?;
        Ok(())
    }

    fn persist_outbox(&mut self) -> Result<(), LinkError> {
        if !self.outbox_dirty {
            return Ok(());
        }
        if let Some(path) = self.config.outbox_path.clone() {
            self.outbox.save(&path).map_err(LinkError::Outbox)?;
        }
        self.outbox_dirty = false;
        Ok(())
    }

    fn new_handshake(&self) -> NodeHandshake {
        NodeHandshake::new(
            self.config.node_id.clone(),
            self.host_id.clone(),
            self.config.protocol_version,
            self.config.capabilities.clone(),
        )
    }

    fn send(&mut self, frame: &Frame) -> bool {
        let ok = match self.transport.as_mut() {
            Some(transport) => transport.send(frame).is_ok(),
            None => false,
        };
        if !ok {
            self.handle_disconnect(self.last_now_ms, "send failed");
        }
        ok
    }

    fn try_connect(&mut self, now_ms: u64) -> Result<(), LinkError> {
        self.stats.connect_attempts += 1;
        if self.stats.connect_attempts > 1 {
            self.stats.reconnect_attempts += 1;
        }
        let transport = match TcpTransport::connect(
            &self.config.addr,
            Duration::from_millis(self.config.connect_timeout_ms),
            None,
        ) {
            Ok(transport) => transport,
            Err(_) => {
                self.last_error = Some("connect failed".to_owned());
                self.schedule_reconnect(now_ms);
                return Ok(());
            }
        };
        self.transport = Some(transport);
        self.heartbeat = Heartbeat::new(self.config.heartbeat, now_ms);
        self.hello_retry_at_ms = None;
        self.last_error = None;

        let now_secs = (now_ms / 1000) as i64;
        let can_resume = self
            .session
            .as_ref()
            .is_some_and(|session| now_secs < session.expires_at);
        if can_resume {
            if !self.start_resume(now_ms)? {
                return Ok(());
            }
        } else {
            self.session = None;
            if !self.start_full_handshake(now_ms)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn start_resume(&mut self, now_ms: u64) -> Result<bool, LinkError> {
        let Some(session) = self.session.clone() else {
            return Ok(false);
        };
        let mut handshake = self.new_handshake();
        let nonce = self.ulids.generate(now_ms).to_string().into_bytes();
        let frame = handshake.resume_frame(
            self.identity.as_ref(),
            &session.session_id,
            &nonce,
            (now_ms / 1000) as i64,
        )?;
        if !self.send(&frame) {
            return Ok(false);
        }
        self.handshake = Some(handshake);
        self.resuming = true;
        self.handshake_deadline_ms = Some(now_ms + self.config.handshake_timeout_ms);
        Ok(true)
    }

    fn start_full_handshake(&mut self, now_ms: u64) -> Result<bool, LinkError> {
        let mut handshake = self.new_handshake();
        if self.config.register && !self.registered {
            let frame = handshake.register_frame(self.identity.as_ref())?;
            if !self.send(&frame) {
                return Ok(false);
            }
            self.registered = true;
        }
        let frame = handshake.hello_frame()?;
        if !self.send(&frame) {
            return Ok(false);
        }
        self.handshake = Some(handshake);
        self.resuming = false;
        self.handshake_deadline_ms = Some(now_ms + self.config.handshake_timeout_ms);
        Ok(true)
    }

    fn handle_frame(&mut self, frame: Frame, now_ms: u64) -> Result<(), LinkError> {
        if self.handshake.is_some() {
            // 握手未完成时收到的心跳（例如对端对旧心跳的应答）只刷新活性，不进入握手状态机。
            if frame.kind == types::HEARTBEAT {
                return Ok(());
            }
            let mut handshake = self.handshake.take().expect("checked above");
            let now_secs = (now_ms / 1000) as i64;
            match handshake.on_frame(frame, self.identity.as_ref(), now_secs) {
                Ok(Some(reply)) => {
                    self.handshake = Some(handshake);
                    let _ = self.send(&reply);
                }
                Ok(None) => {
                    let established = handshake.established().cloned().ok_or_else(|| {
                        LinkError::Invalid("handshake finished without session".to_owned())
                    })?;
                    if self.resuming {
                        self.stats.session_resumes += 1;
                    } else {
                        self.stats.full_handshakes += 1;
                    }
                    if let Some(host) = &established.host_id {
                        self.host_id = Some(host.clone());
                    }
                    self.session = Some(established);
                    self.handshake = None;
                    self.resuming = false;
                    self.handshake_deadline_ms = None;
                    self.hello_retry_at_ms = None;
                    self.backoff.reset();
                    self.heartbeat = Heartbeat::new(self.config.heartbeat, now_ms);
                }
                Err(HandshakeError::Protocol(error)) => {
                    if self.resuming {
                        // 会话恢复被拒（会话失效/过期/重放/验签失败等）→ 退回完整握手。
                        self.session = None;
                        self.resuming = false;
                        self.handshake = None;
                        if !self.start_full_handshake(now_ms)? {
                            return Ok(());
                        }
                    } else if error.code.to_string() == "NP.auth.not_approved"
                        && self.config.register
                    {
                        // 管理员审批未完成：重新提交 Register，稍后重试 Hello。
                        self.handshake = None;
                        self.registered = true;
                        let register_handshake = self.new_handshake();
                        let frame = register_handshake.register_frame(self.identity.as_ref())?;
                        self.hello_retry_at_ms = Some(now_ms + self.config.register_retry_ms);
                        let _ = self.send(&frame);
                    } else {
                        self.handshake = None;
                        self.session = None;
                        self.handle_disconnect(now_ms, "handshake rejected");
                    }
                }
                Err(HandshakeError::RetryLater { retry_after_ms }) => {
                    self.handshake = None;
                    self.handshake_deadline_ms = None;
                    if let Some(mut transport) = self.transport.take() {
                        transport.shutdown();
                    }
                    let delay = self.backoff.next_retry_after(retry_after_ms);
                    self.next_connect_at_ms = now_ms.saturating_add(delay);
                    self.last_error = Some("module asked to retry later".to_owned());
                }
                Err(HandshakeError::VersionRejected { .. }) => {
                    self.handshake = None;
                    self.session = None;
                    self.handle_disconnect(now_ms, "protocol version rejected");
                }
                Err(_) => {
                    self.handshake = None;
                    if self.resuming {
                        self.session = None;
                    }
                    self.handle_disconnect(now_ms, "handshake error");
                }
            }
            return Ok(());
        }

        match frame.kind {
            types::EVENT => {
                if let Ok(envelope) = EventEnvelope::from_frame(&frame) {
                    self.receive_envelope(envelope, now_ms);
                }
            }
            types::GATE_DECISION => {
                if let Ok(decided) = self.gate.on_decision(frame, now_ms) {
                    self.enqueue_gate_decided(&decided.gate_id, now_ms)?;
                }
            }
            types::ACK => {
                if let Ok(ack) = EventAck::from_frame(&frame) {
                    if self.outbox.ack(&ack.event_id) {
                        self.stats.events_acked += 1;
                        self.outbox_dirty = true;
                    }
                    if let Some(gate_id) = self.gate_notification_ids.remove(&ack.event_id) {
                        self.gate.confirm_decided(&gate_id);
                    }
                }
            }
            // 心跳已在收到帧时刷新；错误帧与未知类型忽略（§5.2）。
            _ => {}
        }
        Ok(())
    }

    fn receive_envelope(&mut self, envelope: EventEnvelope, now_ms: u64) {
        let mut keyed = envelope.clone();
        if keyed.source.node_id.is_none() {
            keyed.source.node_id = Some("module".to_owned());
        }
        match self.inbox.accept(&keyed, now_ms) {
            Ok(true) => {
                self.stats.events_received += 1;
                self.received.push(envelope);
            }
            Ok(false) => self.stats.events_deduplicated += 1,
            Err(_) => {}
        }
    }

    fn enqueue_gate_decided(&mut self, gate_id: &str, now_ms: u64) -> Result<(), LinkError> {
        let envelope = self.gate.decision_envelope(gate_id)?;
        self.gate_notification_ids
            .insert(envelope.event_id.clone(), gate_id.to_owned());
        let mut dropped = Vec::new();
        match self.outbox.push(envelope, now_ms, &mut dropped) {
            Ok(()) => self.outbox_dirty = true,
            Err(OutboxError::Duplicate(_)) => {}
            Err(error) => return Err(LinkError::Outbox(error)),
        }
        Ok(())
    }

    fn fallback_pending_gates(&mut self, now_ms: u64, reason: &str) {
        let pending: Vec<String> = self
            .gate
            .pending_ids()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for gate_id in pending {
            if let Ok(decided) = self.gate.local_fallback(&gate_id, reason, now_ms) {
                self.stats.gate_local_decisions += 1;
                let _ = self.enqueue_gate_decided(&decided.gate_id, now_ms);
            }
        }
    }

    fn handle_disconnect(&mut self, now_ms: u64, reason: &str) {
        if let Some(mut transport) = self.transport.take() {
            transport.shutdown();
        }
        self.handshake = None;
        self.resuming = false;
        self.handshake_deadline_ms = None;
        self.hello_retry_at_ms = None;
        self.last_error = Some(reason.to_owned());
        self.fallback_pending_gates(now_ms, "module unreachable");
        self.schedule_reconnect(now_ms);
    }

    fn schedule_reconnect(&mut self, now_ms: u64) {
        let delay = self.backoff.next_delay();
        self.next_connect_at_ms = now_ms.saturating_add(delay);
    }
}
