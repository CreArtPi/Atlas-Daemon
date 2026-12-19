//! 事件总线（M0）：内置事件、监听器优先级、阻塞型事件与异常隔离。
//!
//! 语义对应《Atlas-MCDR-rust》FR-EVT-03 至 FR-EVT-09：
//! - 监听器按优先级升序执行，默认优先级 1000；
//! - 阻塞型事件（服务端启动前、服务端终止、MCDR 终止）等待全部回调执行完成；
//! - 单个监听器 panic 不得影响其他监听器与主循环（`catch_unwind` 隔离并记录）；
//! - 自定义事件不得使用内置事件 ID（[`events::validate_custom_name`]）；
//! - 支持按 owner 批量注销，为 FR-HOST-03 的注册表清空时序预留；
//! - 事件可被监听器修改载荷（`Event::set_payload`/`effective_payload`）或全局取消（`Event::cancel`，
//!   触发该监听器后停止后续监听器）；插件转发监听器优先级 500，先于默认 1000 监听器执行，
//!   因此插件可修改/取消 CLI 打印与日志采集等内置监听器所见的事件。
//!
//! 当前 `dispatch` 为同步执行，因此阻塞型事件天然等待全部回调；异步监听器（FR-EVT-06，P1）
//! 尚未实现，后续增量再补。

use std::collections::HashMap;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 内置事件 ID 与判定函数。
pub mod events {
    pub const PLUGIN_LOADED: &str = "mcdr.plugin_loaded";
    pub const PLUGIN_UNLOADED: &str = "mcdr.plugin_unloaded";
    pub const GENERAL_INFO: &str = "mcdr.general_info";
    pub const USER_INFO: &str = "mcdr.user_info";
    pub const SERVER_START_PRE: &str = "mcdr.server_start_pre";
    pub const SERVER_START: &str = "mcdr.server_start";
    pub const SERVER_STARTUP: &str = "mcdr.server_startup";
    pub const SERVER_STOP: &str = "mcdr.server_stop";
    pub const MCDR_START: &str = "mcdr.mcdr_start";
    pub const MCDR_STOP: &str = "mcdr.mcdr_stop";
    pub const PLAYER_JOINED: &str = "mcdr.player_joined";
    pub const PLAYER_LEFT: &str = "mcdr.player_left";

    /// MCDR 2.16.x 全部内置事件 ID。
    pub const ALL: [&str; 12] = [
        PLUGIN_LOADED,
        PLUGIN_UNLOADED,
        GENERAL_INFO,
        USER_INFO,
        SERVER_START_PRE,
        SERVER_START,
        SERVER_STARTUP,
        SERVER_STOP,
        MCDR_START,
        MCDR_STOP,
        PLAYER_JOINED,
        PLAYER_LEFT,
    ];

    /// 三个阻塞型事件：服务端启动前、服务端终止、MCDR 终止（FR-EVT-03、FR-EVT-09）。
    pub const BLOCKING: [&str; 3] = [SERVER_START_PRE, SERVER_STOP, MCDR_STOP];

    /// Atlas 自有事件：跨服消息桥接（模块下发 `event.bridge@v1` → 本地事件，供本地插件监听；
    /// FR-EVT-05 自定义事件的最小实现，payload 为 `text:<message>`）。不进入 [`ALL`]（内置事件集）。
    pub const BRIDGE_MESSAGE: &str = "atlas.bridge_message";

    /// 后台 HTTP 完成事件（`atlas.http_response`；由宿主直接投递给发起方，不经事件总线；
    /// payload 为 JSON 文本 `{"id","ok","response"|"error"}`；不进入 [`ALL`] 与 [`ATLAS_EVENTS`]）。
    pub const HTTP_RESPONSE: &str = "atlas.http_response";

    /// 插件间 RPC 回复事件（`atlas.rpc_reply`；由宿主直接投递给调用方，不经事件总线；
    /// payload 为 JSON 文本 `{"id","from","ok","payload"|"error"}`；不进入 [`ALL`] 与 [`ATLAS_EVENTS`]）。
    pub const RPC_REPLY: &str = "atlas.rpc_reply";

    /// Atlas 自有事件：权限文件变更（`permission.yml` 生效内容变化；payload 为 JSON 文本
    /// `{"default_level","default_changed","players":[{"name","level"}]}`，由控制循环派发）。
    pub const PERMISSION_CHANGED: &str = "atlas.permission_changed";

    /// Atlas 自有事件 ID 列表（统一登记到事件总线：插件转发 + CLI 打印）。
    pub const ATLAS_EVENTS: [&str; 2] = [BRIDGE_MESSAGE, PERMISSION_CHANGED];

    pub fn is_builtin(name: &str) -> bool {
        ALL.contains(&name)
    }

    pub fn is_blocking(name: &str) -> bool {
        BLOCKING.contains(&name)
    }

    /// 校验自定义事件名：非空、无空白、不得与内置事件 ID 相同（FR-EVT-05）。
    pub fn validate_custom_name(name: &str) -> Result<(), super::EventError> {
        if name.trim().is_empty() || name.chars().any(char::is_whitespace) {
            return Err(super::EventError::InvalidName(name.to_owned()));
        }
        if is_builtin(name) {
            return Err(super::EventError::BuiltinConflict(name.to_owned()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    InvalidName(String),
    BuiltinConflict(String),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EventError::InvalidName(n) => write!(f, "invalid event name: {n:?}"),
            EventError::BuiltinConflict(n) => {
                write!(f, "custom event cannot reuse builtin id: {n}")
            }
        }
    }
}

impl std::error::Error for EventError {}

/// Info 来源（对应 MCDR `Info` 的 `is_user`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoSource {
    Server,
    User,
}

/// Info 对象的最小字段集；`raw` 始终保留原始行（FR-EVT-08）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub raw: String,
    pub source: InfoSource,
    pub player: Option<String>,
    pub message: String,
}

impl Info {
    pub fn server(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let message = raw.clone();
        Self {
            raw,
            source: InfoSource::Server,
            player: None,
            message,
        }
    }

    pub fn user(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let message = raw.clone();
        Self {
            raw,
            source: InfoSource::User,
            player: None,
            message,
        }
    }

    pub fn with_player(mut self, player: impl Into<String>) -> Self {
        self.player = Some(player.into());
        self
    }
}

/// 事件载荷；不同事件可携带不同类型，监听器按需匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventPayload {
    None,
    Info(Info),
    Player {
        name: String,
    },
    Plugin {
        id: String,
    },
    Text(String),
    /// 结构化 CBOR 载荷（自定义事件 emit_event_cbor；event_field(kind) == "cbor"；
    /// event_field("cbor.hex") 得十六进制、event_field("cbor.byte_length") 得字节数）。
    Cbor(Vec<u8>),
}

/// 一条事件。
///
/// `payload` 为构造时的原始载荷；插件可通过 `atlas.event_set_payload` /
/// `atlas.event_set_info_message` 写入**覆盖载荷**（[`Event::effective_payload`]），
/// 后续监听器与插件读取生效载荷即可看到修改。`event_cancel` 置位取消标记
/// （[`Event::is_cancelled`]），事件总线的后续监听器将不再执行（全局取消）。
#[derive(Debug, Clone)]
pub struct Event {
    pub name: String,
    pub payload: EventPayload,
    override_payload: Arc<Mutex<Option<EventPayload>>>,
    cancelled: Arc<AtomicBool>,
}

impl PartialEq for Event {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.payload == other.payload
    }
}

impl Eq for Event {}

impl Event {
    pub fn new(name: impl Into<String>, payload: EventPayload) -> Self {
        Self {
            name: name.into(),
            payload,
            override_payload: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 构造自定义事件：校验名称不是内置事件 ID（FR-EVT-05）。
    pub fn custom(name: impl Into<String>, payload: EventPayload) -> Result<Self, EventError> {
        let name = name.into();
        events::validate_custom_name(&name)?;
        Ok(Self::new(name, payload))
    }

    /// 当前生效载荷：有覆盖载荷时返回覆盖值，否则返回原始 `payload`。
    pub fn effective_payload(&self) -> EventPayload {
        self.override_payload
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| self.payload.clone())
    }

    /// 写入覆盖载荷（插件事件修改；后续监听器/插件读取生效载荷时可见）。
    pub fn set_payload(&self, payload: EventPayload) {
        if let Ok(mut guard) = self.override_payload.lock() {
            *guard = Some(payload);
        }
    }

    /// 全局取消当前事件：事件总线在触发该监听器后停止调用后续监听器。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// 当前事件是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn is_blocking(&self) -> bool {
        events::is_blocking(&self.name)
    }
}

/// 监听器：接收事件引用；返回 `()`。错误由 panic 隔离机制记录。
pub type Handler = Arc<dyn Fn(&Event) + Send + Sync + 'static>;

struct ListenerEntry {
    id: u64,
    priority: i32,
    owner: Option<String>,
    handler: Handler,
}

/// 一次 dispatch 的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// 触达的监听器数（含 panic 的）。
    pub delivered: usize,
    /// 执行 panic 的监听器数。
    pub failed: usize,
    /// 事件被监听器全局取消（`Event::cancel`），后续监听器未执行。
    pub cancelled: bool,
}

/// 被隔离的监听器异常。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerError {
    pub event: String,
    pub listener_id: u64,
    pub owner: Option<String>,
    pub message: String,
}

/// 事件总线。
///
/// - `listeners`：按事件名的定向监听器（内置事件、Atlas 自有事件与显式注册的自定义事件）；
/// - `fallback_listeners`：**自定义事件兜底监听器**——仅对非内置、非 Atlas 自有的事件（即自定义事件）
///   生效，与同事件的定向监听器一起按优先级/注册顺序执行；内置事件不会触发兜底监听器（避免重复分发）。
#[derive(Default)]
pub struct EventBus {
    listeners: HashMap<String, Vec<ListenerEntry>>,
    fallback_listeners: Vec<ListenerEntry>,
    next_id: u64,
    errors: Vec<ListenerError>,
    dispatch_count: u64,
    dispatch_sum_us: u64,
    dispatch_latency_us: Vec<u64>,
}

/// 事件分发延迟摘要（FR-OPS-06 指标导出用；微秒）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventLatencySummary {
    pub count: u64,
    pub sum_us: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
}

/// 是否为自定义事件（非内置事件、非 Atlas 自有事件）。
fn is_custom_event(name: &str) -> bool {
    !events::is_builtin(name) && !events::ATLAS_EVENTS.contains(&name)
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册监听器。`priority` 缺省为 1000；`owner` 为所属插件 ID（用于按插件注销）。
    pub fn register(
        &mut self,
        event: &str,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> Result<u64, EventError> {
        if event.trim().is_empty() || event.chars().any(char::is_whitespace) {
            return Err(EventError::InvalidName(event.to_owned()));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.listeners
            .entry(event.to_owned())
            .or_default()
            .push(ListenerEntry {
                id,
                priority: priority.unwrap_or(1000),
                owner: owner.map(str::to_owned),
                handler,
            });
        Ok(id)
    }

    /// 注册自定义事件兜底监听器（仅对非内置/非 Atlas 自有事件生效；如插件的自定义事件转发器）。
    /// `priority` 缺省 1000；`owner` 用于按 owner 批量注销。返回监听器 ID。
    pub fn register_fallback(
        &mut self,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.fallback_listeners.push(ListenerEntry {
            id,
            priority: priority.unwrap_or(1000),
            owner: owner.map(str::to_owned),
            handler,
        });
        id
    }

    /// 注销单个监听器（含兜底监听器）。
    pub fn unregister(&mut self, listener_id: u64) -> bool {
        let mut removed = false;
        for entries in self.listeners.values_mut() {
            let before = entries.len();
            entries.retain(|e| e.id != listener_id);
            if entries.len() != before {
                removed = true;
            }
        }
        let before = self.fallback_listeners.len();
        self.fallback_listeners.retain(|e| e.id != listener_id);
        if self.fallback_listeners.len() != before {
            removed = true;
        }
        removed
    }

    /// 注销某个 owner（插件）的全部监听器（含兜底监听器），返回注销数量（FR-HOST-03 预留）。
    pub fn unregister_owner(&mut self, owner: &str) -> usize {
        let mut removed = 0;
        for entries in self.listeners.values_mut() {
            let before = entries.len();
            entries.retain(|e| e.owner.as_deref() != Some(owner));
            removed += before - entries.len();
        }
        let before = self.fallback_listeners.len();
        self.fallback_listeners
            .retain(|e| e.owner.as_deref() != Some(owner));
        removed += before - self.fallback_listeners.len();
        removed
    }

    /// 某事件的监听器数（自定义事件含兜底监听器）。
    pub fn listener_count(&self, event: &str) -> usize {
        let named = self.listeners.get(event).map_or(0, Vec::len);
        if is_custom_event(event) {
            named + self.fallback_listeners.len()
        } else {
            named
        }
    }

    /// 某事件监听器的执行顺序（按优先级升序、同优先级按注册先后；自定义事件含兜底监听器）。
    pub fn listener_ids(&self, event: &str) -> Vec<u64> {
        let mut entries: Vec<&ListenerEntry> = self
            .listeners
            .get(event)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        if is_custom_event(event) {
            entries.extend(self.fallback_listeners.iter());
        }
        entries.sort_by_key(|e| (e.priority, e.id));
        entries.iter().map(|e| e.id).collect()
    }

    /// 同步派发事件：按优先级升序调用全部监听器；返回触达数与失败数。
    ///
    /// 阻塞型事件与非阻塞型事件共用本入口：同步实现下阻塞型事件天然等待全部回调完成。
    /// 监听器 panic 会被隔离、记录到错误列表，不中断后续监听器。
    pub fn dispatch(&mut self, event: &Event) -> DispatchReport {
        let started = std::time::Instant::now();
        let mut report = DispatchReport::default();
        let mut local_errors = Vec::new();
        {
            let named = self
                .listeners
                .get(&event.name)
                .map(|entries| entries.as_slice())
                .unwrap_or(&[]);
            let fallbacks: &[ListenerEntry] = if is_custom_event(&event.name) {
                &self.fallback_listeners
            } else {
                &[]
            };
            if named.is_empty() && fallbacks.is_empty() {
                let elapsed = started.elapsed().as_micros() as u64;
                self.record_dispatch_latency(elapsed);
                return report;
            }
            let mut ordered: Vec<&ListenerEntry> = named.iter().chain(fallbacks.iter()).collect();
            ordered.sort_by_key(|e| (e.priority, e.id));
            for entry in ordered {
                report.delivered += 1;
                let result = catch_unwind(AssertUnwindSafe(|| (entry.handler)(event)));
                if result.is_err() {
                    report.failed += 1;
                    local_errors.push(ListenerError {
                        event: event.name.clone(),
                        listener_id: entry.id,
                        owner: entry.owner.clone(),
                        message: "listener panicked".to_owned(),
                    });
                }
                // 全局取消：监听器可置位 `event.cancel()`，后续监听器（含内置/兜底）不再执行。
                if event.is_cancelled() {
                    report.cancelled = true;
                    break;
                }
            }
        }
        self.errors.extend(local_errors);
        let elapsed = started.elapsed().as_micros() as u64;
        self.record_dispatch_latency(elapsed);
        report
    }

    fn record_dispatch_latency(&mut self, micros: u64) {
        self.dispatch_count += 1;
        self.dispatch_sum_us += micros;
        const MAX_SAMPLES: usize = 2048;
        if self.dispatch_latency_us.len() >= MAX_SAMPLES {
            self.dispatch_latency_us.remove(0);
        }
        self.dispatch_latency_us.push(micros);
    }

    /// 事件分发延迟摘要（最近 ≤2048 个样本的 p50/p90/p99 + 累计计数/总和；FR-OPS-06）。
    pub fn dispatch_latency_summary(&self) -> EventLatencySummary {
        let mut samples = self.dispatch_latency_us.clone();
        samples.sort_unstable();
        let quantile = |q: f64| -> u64 {
            if samples.is_empty() {
                return 0;
            }
            let index = ((samples.len() - 1) as f64 * q).round() as usize;
            samples[index.min(samples.len() - 1)]
        };
        EventLatencySummary {
            count: self.dispatch_count,
            sum_us: self.dispatch_sum_us,
            p50_us: quantile(0.50),
            p90_us: quantile(0.90),
            p99_us: quantile(0.99),
        }
    }

    /// 阻塞型事件派发入口（语义与 `dispatch` 相同，显式标注用途）。
    pub fn dispatch_blocking(&mut self, event: &Event) -> DispatchReport {
        self.dispatch(event)
    }

    pub fn pending_errors(&self) -> &[ListenerError] {
        &self.errors
    }

    pub fn take_errors(&mut self) -> Vec<ListenerError> {
        std::mem::take(&mut self.errors)
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    #[test]
    fn dispatch_latency_summary_counts_and_quantiles() {
        let mut bus = EventBus::new();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        bus.register(
            "mcdr.general_info",
            None,
            Some("test"),
            std::sync::Arc::new(move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
        )
        .expect("register");
        let event = Event::new("mcdr.general_info", EventPayload::None);
        bus.dispatch(&event);
        bus.dispatch(&event);
        // 无监听器的事件也计入分发次数（延迟极小）。
        bus.dispatch(&Event::new("mcdr.server_started", EventPayload::None));
        let summary = bus.dispatch_latency_summary();
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(summary.count, 3, "{summary:?}");
        assert!(summary.p50_us <= summary.p90_us, "{summary:?}");
        assert!(summary.p90_us <= summary.p99_us, "{summary:?}");
        assert!(summary.sum_us >= summary.p99_us, "{summary:?}");
    }
}
