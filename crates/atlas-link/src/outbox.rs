//! 外发队列持久化与接收去重（FR-XS-22、FR-XS-07、§5.3、§5.4）。
//!
//! - [`Outbox`]：外发事件内存队列 + CBOR 文件持久化（原子替换写入）；`pump` 选出待发事件并
//!   记尝试次数；`ack` 确认后移除；超过重试窗口（默认 10 分钟，与模块幂等窗口对齐）仍未确认的
//!   事件不再重发，由 `pump` 作为 `expired` 返回（调用方上报无法补发通知或触发快照）；
//! - 溢出策略：默认按 §5.4 优先丢 P2、其次 P1，**P0 永不丢弃**；无法腾出空间时拒绝新事件；
//!   也可配置为 `RejectNew`；
//! - [`Inbox`]：按 `(node_id, event_id)` 的滑动窗口去重（模块侧 10 分钟窗口语义）。
//!
//! 队列容量默认值与重试节拍在文档中未定义；这里给出可配置的占位默认值，正式取值须在 M0 前定稿。

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

use crate::cbor::{Cbor, CborError};
use crate::envelope::{EnvelopeError, EventEnvelope};
use crate::frame::FrameError;

/// 队列容量占位默认值（64 MB）；文档未定义，可配置。
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 默认重试窗口：10 分钟，与模块侧幂等窗口对齐。
pub const DEFAULT_RETRY_WINDOW_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowPolicy {
    /// 按 §5.4 丢弃：先最旧的 P2，其次最旧的 P1，P0 永不丢弃；仍放不下则拒绝新事件。
    DropOldestLowest,
    /// 直接拒绝新事件。
    RejectNew,
}

#[derive(Debug, Clone)]
pub struct OutboxConfig {
    pub max_bytes: usize,
    pub retry_window_ms: u64,
    pub overflow: OverflowPolicy,
}

impl Default for OutboxConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            retry_window_ms: DEFAULT_RETRY_WINDOW_MS,
            overflow: OverflowPolicy::DropOldestLowest,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutboxEntry {
    pub envelope: EventEnvelope,
    pub created_at_ms: u64,
    pub attempts: u32,
    pub last_attempt_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxError {
    Cbor(CborError),
    Envelope(EnvelopeError),
    Frame(FrameError),
    Io(String),
    Full(String),
    Duplicate(String),
    Invalid(String),
}

impl fmt::Display for OutboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutboxError::Cbor(e) => write!(f, "outbox CBOR error: {e}"),
            OutboxError::Envelope(e) => write!(f, "outbox envelope error: {e}"),
            OutboxError::Frame(e) => write!(f, "outbox frame error: {e}"),
            OutboxError::Io(e) => write!(f, "outbox io error: {e}"),
            OutboxError::Full(what) => write!(f, "outbox full: {what}"),
            OutboxError::Duplicate(id) => write!(f, "event already pending in outbox: {id}"),
            OutboxError::Invalid(what) => write!(f, "invalid outbox data: {what}"),
        }
    }
}

impl std::error::Error for OutboxError {}

impl From<CborError> for OutboxError {
    fn from(value: CborError) -> Self {
        OutboxError::Cbor(value)
    }
}
impl From<EnvelopeError> for OutboxError {
    fn from(value: EnvelopeError) -> Self {
        OutboxError::Envelope(value)
    }
}
impl From<FrameError> for OutboxError {
    fn from(value: FrameError) -> Self {
        OutboxError::Frame(value)
    }
}

fn cbor_int(value: i64) -> Cbor {
    if value >= 0 {
        Cbor::UInt(value as u64)
    } else {
        Cbor::NInt(value)
    }
}

fn cbor_u64_to_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

/// 一次 `pump` 的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PumpResult {
    /// 本轮应发送（重试）的事件信封。
    pub due: Vec<EventEnvelope>,
    /// 超过重试窗口、不再重发的事件 ID（调用方应上报无法补发通知或触发快照）。
    pub expired: Vec<String>,
    /// 本轮因溢出被丢弃的事件 ID。
    pub dropped: Vec<String>,
}

/// 外发队列（内存 + 可选文件持久化）。
#[derive(Debug, Clone)]
pub struct Outbox {
    config: OutboxConfig,
    entries: Vec<OutboxEntry>,
    bytes: usize,
    dropped: u64,
}

fn droppability_rank(envelope: &EventEnvelope) -> u8 {
    match envelope.droppability.as_str() {
        "P2" => 0,
        "P1" => 1,
        _ => 2,
    }
}

impl Outbox {
    pub fn new(config: OutboxConfig) -> Self {
        Self {
            config,
            entries: Vec::new(),
            bytes: 0,
            dropped: 0,
        }
    }

    pub fn config(&self) -> &OutboxConfig {
        &self.config
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 因溢出被丢弃的事件总数。
    pub fn dropped_count(&self) -> u64 {
        self.dropped
    }

    pub fn entries(&self) -> &[OutboxEntry] {
        &self.entries
    }

    fn entry_size(envelope: &EventEnvelope) -> Result<usize, OutboxError> {
        Ok(envelope.encode()?.len())
    }

    /// 入队；同一 `event_id` 已在队列中时返回 `Duplicate`。溢出时按策略丢弃，
    /// `dropped` 记录被丢弃的事件 ID。
    pub fn push(
        &mut self,
        envelope: EventEnvelope,
        now_ms: u64,
        dropped: &mut Vec<String>,
    ) -> Result<(), OutboxError> {
        if self
            .entries
            .iter()
            .any(|e| e.envelope.event_id == envelope.event_id)
        {
            return Err(OutboxError::Duplicate(envelope.event_id));
        }
        let size = Self::entry_size(&envelope)?;
        if size > self.config.max_bytes {
            return Err(OutboxError::Full(format!(
                "event {} ({} bytes) exceeds outbox capacity {}",
                envelope.event_id, size, self.config.max_bytes
            )));
        }
        while self.bytes + size > self.config.max_bytes {
            match self.config.overflow {
                OverflowPolicy::RejectNew => {
                    return Err(OutboxError::Full(format!(
                        "outbox capacity {} bytes exceeded by event {}",
                        self.config.max_bytes, envelope.event_id
                    )));
                }
                OverflowPolicy::DropOldestLowest => {
                    // 先找最旧的 P2，再找最旧的 P1；P0 永不丢弃。
                    let victim = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| droppability_rank(&e.envelope) == 0)
                        .min_by_key(|(_, e)| e.created_at_ms)
                        .map(|(i, _)| i)
                        .or_else(|| {
                            self.entries
                                .iter()
                                .enumerate()
                                .filter(|(_, e)| droppability_rank(&e.envelope) == 1)
                                .min_by_key(|(_, e)| e.created_at_ms)
                                .map(|(i, _)| i)
                        });
                    let Some(index) = victim else {
                        return Err(OutboxError::Full(format!(
                            "outbox full of P0 events; rejecting {}",
                            envelope.event_id
                        )));
                    };
                    let removed = self.entries.remove(index);
                    let removed_size = Self::entry_size(&removed.envelope)?;
                    self.bytes = self.bytes.saturating_sub(removed_size);
                    self.dropped += 1;
                    dropped.push(removed.envelope.event_id);
                }
            }
        }
        self.bytes += size;
        self.entries.push(OutboxEntry {
            envelope,
            created_at_ms: now_ms,
            attempts: 0,
            last_attempt_ms: None,
        });
        Ok(())
    }

    /// 确认送达：移除对应事件。
    pub fn ack(&mut self, event_id: &str) -> bool {
        if let Some(index) = self
            .entries
            .iter()
            .position(|e| e.envelope.event_id == event_id)
        {
            let removed = self.entries.remove(index);
            if let Ok(size) = Self::entry_size(&removed.envelope) {
                self.bytes = self.bytes.saturating_sub(size);
            }
            true
        } else {
            false
        }
    }

    /// 选出本轮待发事件并记录尝试次数。
    ///
    /// 先清理超过重试窗口的未确认事件（返回在 `expired` 中，之后不再重发），再从剩余事件中
    /// 取前 `max_count` 条作为 `due`；调用方负责实际发送并在收到确认后 `ack`。
    pub fn pump(&mut self, now_ms: u64, max_count: usize) -> Result<PumpResult, OutboxError> {
        let mut result = PumpResult::default();
        let mut kept = Vec::with_capacity(self.entries.len());
        let mut expired = Vec::new();
        for entry in std::mem::take(&mut self.entries) {
            let age = now_ms.saturating_sub(entry.created_at_ms);
            if age >= self.config.retry_window_ms {
                expired.push(entry.envelope.event_id);
            } else {
                kept.push(entry);
            }
        }
        // 重新计算字节数，避免移除时累计误差。
        self.bytes = 0;
        for entry in &kept {
            self.bytes += Self::entry_size(&entry.envelope)?;
        }
        self.entries = kept;
        result.expired = expired;

        for entry in self.entries.iter_mut().take(max_count) {
            entry.attempts = entry.attempts.saturating_add(1);
            entry.last_attempt_ms = Some(now_ms);
            result.due.push(entry.envelope.clone());
        }
        Ok(result)
    }

    /// 原子保存到文件（先写临时文件再替换）。
    pub fn save(&self, path: &Path) -> Result<(), OutboxError> {
        let mut items = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let mut fields = vec![
                (
                    Cbor::text("envelope"),
                    Cbor::Bytes(entry.envelope.encode()?),
                ),
                (
                    Cbor::text("created_at_ms"),
                    cbor_int(cbor_u64_to_i64(entry.created_at_ms)),
                ),
                (Cbor::text("attempts"), Cbor::UInt(entry.attempts as u64)),
            ];
            if let Some(last) = entry.last_attempt_ms {
                fields.push((
                    Cbor::text("last_attempt_ms"),
                    cbor_int(cbor_u64_to_i64(last)),
                ));
            }
            items.push(Cbor::Map(fields));
        }
        let root = Cbor::map([("version", Cbor::UInt(1)), ("entries", Cbor::Array(items))]);
        let data = root.encode();
        let tmp = path.with_extension("tmp");
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| OutboxError::Io(e.to_string()))?;
            }
        }
        fs::write(&tmp, &data).map_err(|e| OutboxError::Io(e.to_string()))?;
        fs::rename(&tmp, path).map_err(|e| OutboxError::Io(e.to_string()))?;
        Ok(())
    }

    /// 从文件加载；文件不存在时返回空队列。
    pub fn load(path: &Path, config: OutboxConfig) -> Result<Self, OutboxError> {
        if !path.exists() {
            return Ok(Self::new(config));
        }
        let data = fs::read(path).map_err(|e| OutboxError::Io(e.to_string()))?;
        let root = Cbor::decode(&data)?;
        let version = root
            .get("version")
            .and_then(Cbor::as_u64)
            .ok_or_else(|| OutboxError::Invalid("missing `version`".to_owned()))?;
        if version != 1 {
            return Err(OutboxError::Invalid(format!(
                "unsupported outbox version {version}"
            )));
        }
        let items = root
            .get("entries")
            .and_then(Cbor::as_array)
            .ok_or_else(|| OutboxError::Invalid("missing `entries`".to_owned()))?;
        let mut outbox = Self::new(config);
        for item in items {
            let envelope_bytes = item
                .get("envelope")
                .and_then(Cbor::as_bytes)
                .ok_or_else(|| OutboxError::Invalid("entry missing `envelope`".to_owned()))?;
            let envelope = EventEnvelope::decode(envelope_bytes)?;
            let created_at_ms = item
                .get("created_at_ms")
                .and_then(Cbor::as_i64)
                .ok_or_else(|| OutboxError::Invalid("entry missing `created_at_ms`".to_owned()))?
                .max(0) as u64;
            let attempts = item
                .get("attempts")
                .and_then(Cbor::as_u64)
                .ok_or_else(|| OutboxError::Invalid("entry missing `attempts`".to_owned()))?
                as u32;
            let last_attempt_ms = match item.get("last_attempt_ms") {
                None => None,
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| {
                            OutboxError::Invalid("invalid `last_attempt_ms`".to_owned())
                        })?
                        .max(0) as u64,
                ),
            };
            let size = Self::entry_size(&envelope)?;
            outbox.entries.push(OutboxEntry {
                envelope,
                created_at_ms,
                attempts,
                last_attempt_ms,
            });
            outbox.bytes += size;
        }
        Ok(outbox)
    }
}

/// 接收侧去重窗口：按 `(node_id, event_id)` 在滑动窗口内拒绝重复事件（§5.3）。
pub struct Inbox {
    window_ms: u64,
    seen: HashMap<(String, String), u64>,
    /// 上次按时间清理的宿主时钟；没有实际到达时取 0 表示尚未清理。
    last_purge_ms: u64,
}

impl Inbox {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            seen: HashMap::new(),
            last_purge_ms: 0,
        }
    }

    pub fn window_ms(&self) -> u64 {
        self.window_ms
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// 清理由窗口过期（`now - first_seen >= window`）的条目，返回清理数量。
    pub fn purge(&mut self, now_ms: u64) -> usize {
        let before = self.seen.len();
        let window = self.window_ms;
        self.seen
            .retain(|_, first_seen| now_ms.saturating_sub(*first_seen) < window);
        before - self.seen.len()
    }

    /// 接收一条事件：窗口内首次出现返回 `Ok(true)`；重复返回 `Ok(false)`；
    /// 缺少 `source.node_id` 返回 `Invalid`（去重键需要节点 ID）。
    pub fn accept(&mut self, envelope: &EventEnvelope, now_ms: u64) -> Result<bool, OutboxError> {
        let Some(node_id) = &envelope.source.node_id else {
            return Err(OutboxError::Invalid(
                "inbox dedupe requires source.node_id".to_owned(),
            ));
        };
        // 生产接收路径不保证外部会调用 `purge`：至少每个去重窗口主动清理一次，
        // 否则不同 event_id 会永久累积。窗口内不逐条全表扫描，避免热路径退化。
        if now_ms.saturating_sub(self.last_purge_ms) >= self.window_ms.max(1) {
            self.purge(now_ms);
            self.last_purge_ms = now_ms;
        }
        let key = (node_id.clone(), envelope.event_id.clone());
        if let Some(first_seen) = self.seen.get(&key) {
            if now_ms.saturating_sub(*first_seen) < self.window_ms {
                return Ok(false);
            }
        }
        self.seen.insert(key, now_ms);
        Ok(true)
    }
}
