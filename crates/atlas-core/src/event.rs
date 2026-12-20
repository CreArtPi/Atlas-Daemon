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
//! **异步事件监听器（FR-EVT-06，P1）**：
//! - `EventBus::register_async` / `register_fallback_async` 注册异步监听器（`Handler` 在独立工作线程执行，
//!   与同步监听器共用优先级/注册顺序排序，默认优先级仍为 1000）；
//! - **阻塞型事件（`mcdr.server_start_pre` / `mcdr.server_stop` / `mcdr.mcdr_stop`）**
//!   （无论经 `dispatch` 还是显式 `dispatch_blocking`）：按优先级顺序执行，遇到异步监听器会
//!   **等待其完成**再继续后续监听器/返回；因此异步监听器对载荷的修改与取消对后续监听器可见，
//!   **不会因回调为异步而提前放行**（FR-EVT-04/06）。异步监听器的 panic 被隔离并记录；
//! - **非阻塞型事件**：同步监听器按优先级内联执行；异步监听器被启动后**不等待**（fire-and-forget），
//!   因此 `dispatch` 不因异步回调阻塞；非阻塞事件上异步监听器的修改/取消不保证影响后续监听器，
//!   其 panic 仍被隔离并记录到异步错误列表（`pending_errors`/`take_errors` 可见）；
//! - 异步监听器可在派发过程中被注销（`unregister`/`unregister_owner`），已启动的异步任务不强制中止；
//! - 说明：原生 WASM 插件回调仍为同步（其转发监听器仍同步注册）；本能力是事件层/映射层原语，
//!   供 `atlas-python-compat`（MCDR `async def` 监听器）等异步扩展接入。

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

    /// Configuration Hub 事件（Phase 2；payload 为脱敏 JSON 文本；由配置服务/主循环 watcher 派发）。
    /// 插件投递需 `config.watch` 权限（Phase 3 开放声明）；Phase 2 仅 CLI 打印/日志采集使用。
    pub const CONFIG_EVENTS: [&str; 10] = [
        "atlas.config.registered",
        "atlas.config.discovered",
        "atlas.config.changed",
        "atlas.config.external_changed",
        "atlas.config.reload_requested",
        "atlas.config.reloaded",
        "atlas.config.validation_failed",
        "atlas.config.conflict",
        "atlas.config.backup_created",
        "atlas.config.rollback",
    ];

    /// Atlas 自有事件 ID 列表（统一登记到事件总线：插件转发 + CLI 打印）。
    pub const ATLAS_EVENTS: [&str; 12] = [
        BRIDGE_MESSAGE,
        PERMISSION_CHANGED,
        "atlas.config.registered",
        "atlas.config.discovered",
        "atlas.config.changed",
        "atlas.config.external_changed",
        "atlas.config.reload_requested",
        "atlas.config.reloaded",
        "atlas.config.validation_failed",
        "atlas.config.conflict",
        "atlas.config.backup_created",
        "atlas.config.rollback",
    ];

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

#[derive(Clone)]
struct ListenerEntry {
    id: u64,
    priority: i32,
    owner: Option<String>,
    handler: Handler,
    /// 异步监听器（FR-EVT-06）：在独立工作线程执行；阻塞型事件派发时被等待完成。
    is_async: bool,
}

/// 一次 dispatch 的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// 触达的监听器数（含 panic 的；异步监听器按“已启动”计入）。
    pub delivered: usize,
    /// 执行 panic / 无法启动的监听器数（同步监听器 + 被等待的异步监听器；
    /// 非阻塞事件的 fire-and-forget 异步监听器失败不在此计，见 `async_pending` 与错误列表）。
    pub failed: usize,
    /// 事件被监听器全局取消（`Event::cancel`），后续监听器未执行。
    pub cancelled: bool,
    /// 本次派发启动的异步监听器数（FR-EVT-06）。
    pub async_started: usize,
    /// 本次派发已等待完成的异步监听器数（阻塞型事件/`dispatch_blocking` 下等于已启动数）。
    pub async_awaited: usize,
    /// 本次派发启动但未等待的异步监听器数（非阻塞事件 fire-and-forget）。
    pub async_pending: usize,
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
    /// fire-and-forget 异步监听器 panic 记录（后台线程写入；`pending_errors`/`take_errors` 合并读取）。
    async_errors: Arc<Mutex<Vec<ListenerError>>>,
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

    /// 校验事件名（注册监听器/兜底监听器共用）：非空且不含空白。
    fn validate_event_name(event: &str) -> Result<(), EventError> {
        if event.trim().is_empty() || event.chars().any(char::is_whitespace) {
            return Err(EventError::InvalidName(event.to_owned()));
        }
        Ok(())
    }

    fn push_listener(
        &mut self,
        event: &str,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
        is_async: bool,
    ) -> Result<u64, EventError> {
        Self::validate_event_name(event)?;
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
                is_async,
            });
        Ok(id)
    }

    /// 注册同步监听器。`priority` 缺省为 1000；`owner` 为所属插件 ID（用于按插件注销）。
    pub fn register(
        &mut self,
        event: &str,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> Result<u64, EventError> {
        self.push_listener(event, priority, owner, handler, false)
    }

    /// 注册**异步**监听器（FR-EVT-06）：`handler` 在独立工作线程执行。
    ///
    /// - 阻塞型事件（或 `dispatch_blocking`）：按优先级顺序等待该监听器完成后才继续/返回；
    /// - 非阻塞型事件：启动后不等待（fire-and-forget）；
    /// - 优先级/注册顺序/owner 注销语义与同步监听器一致。
    pub fn register_async(
        &mut self,
        event: &str,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> Result<u64, EventError> {
        self.push_listener(event, priority, owner, handler, true)
    }

    fn push_fallback(
        &mut self,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
        is_async: bool,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.fallback_listeners.push(ListenerEntry {
            id,
            priority: priority.unwrap_or(1000),
            owner: owner.map(str::to_owned),
            handler,
            is_async,
        });
        id
    }

    /// 注册同步的自定义事件兜底监听器（仅对非内置/非 Atlas 自有事件生效；如插件的自定义事件转发器）。
    /// `priority` 缺省 1000；`owner` 用于按 owner 批量注销。返回监听器 ID。
    pub fn register_fallback(
        &mut self,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> u64 {
        self.push_fallback(priority, owner, handler, false)
    }

    /// 注册**异步**的自定义事件兜底监听器（FR-EVT-06；语义同 [`EventBus::register_async`]）。
    pub fn register_fallback_async(
        &mut self,
        priority: Option<i32>,
        owner: Option<&str>,
        handler: Handler,
    ) -> u64 {
        self.push_fallback(priority, owner, handler, true)
    }

    /// 某事件的异步监听器数量（诊断/测试用；自定义事件含异步兜底监听器）。
    pub fn async_listener_count(&self, event: &str) -> usize {
        let named = self
            .listeners
            .get(event)
            .map(|entries| entries.iter().filter(|e| e.is_async).count())
            .unwrap_or(0);
        if is_custom_event(event) {
            named
                + self
                    .fallback_listeners
                    .iter()
                    .filter(|e| e.is_async)
                    .count()
        } else {
            named
        }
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

    fn listener_error(event: &str, entry: &ListenerEntry, message: &str) -> ListenerError {
        ListenerError {
            event: event.to_owned(),
            listener_id: entry.id,
            owner: entry.owner.clone(),
            message: message.to_owned(),
        }
    }

    /// 派发事件：按优先级升序执行监听器；返回触达/失败/取消与异步统计。
    ///
    /// - 阻塞型事件（`event.is_blocking()`）：等待全部同步与异步监听器完成后再返回
    ///   （FR-EVT-04/06；异步监听器按优先级顺序逐一等待，修改/取消对后续监听器可见）；
    /// - 非阻塞型事件：同步监听器内联执行；异步监听器启动后不等待（fire-and-forget）。
    /// - 监听器 panic 被隔离并记录；不中断后续监听器。
    pub fn dispatch(&mut self, event: &Event) -> DispatchReport {
        let wait_async = event.is_blocking();
        self.dispatch_with_mode(event, wait_async)
    }

    /// 阻塞型事件派发入口：即使事件名不在阻塞清单中也强制等待全部异步监听器（显式语义）。
    /// 供映射层/嵌入方在阻塞型事件释放前调用，确保“不因回调为异步而提前放行”。
    pub fn dispatch_blocking(&mut self, event: &Event) -> DispatchReport {
        self.dispatch_with_mode(event, true)
    }

    fn dispatch_with_mode(&mut self, event: &Event, wait_async: bool) -> DispatchReport {
        let started = std::time::Instant::now();
        let mut report = DispatchReport::default();
        let mut local_errors = Vec::new();
        // 已注册条目按 (priority, id) 排序；克隆条目（handler 为 Arc，开销小）避免与 &mut self 借用冲突。
        let ordered: Vec<ListenerEntry> = {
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
            let mut ordered: Vec<ListenerEntry> =
                named.iter().chain(fallbacks.iter()).cloned().collect();
            ordered.sort_by_key(|e| (e.priority, e.id));
            ordered
        };
        if ordered.is_empty() {
            let elapsed = started.elapsed().as_micros() as u64;
            self.record_dispatch_latency(elapsed);
            return report;
        }
        for entry in ordered {
            if entry.is_async {
                report.delivered += 1;
                report.async_started += 1;
                let handler = Arc::clone(&entry.handler);
                let event_clone = event.clone();
                let event_name = event.name.clone();
                let owner = entry.owner.clone();
                let listener_id = entry.id;
                let async_errors = Arc::clone(&self.async_errors);
                let spawn_result = std::thread::Builder::new()
                    .name("atlas-async-listener".to_owned())
                    .spawn(move || -> bool {
                        // 返回 true 表示 panic（错误已记入共享异步错误列表）。
                        let result = catch_unwind(AssertUnwindSafe(|| (handler)(&event_clone)));
                        if result.is_err() {
                            if let Ok(mut errors) = async_errors.lock() {
                                errors.push(ListenerError {
                                    event: event_name,
                                    listener_id,
                                    owner,
                                    message: "async listener panicked".to_owned(),
                                });
                            } else {
                                // 锁中毒（仅测试极端场景）：仍报告 panic。
                            }
                            return true;
                        }
                        false
                    });
                match spawn_result {
                    Ok(handle) => {
                        if wait_async {
                            match handle.join() {
                                Ok(panicked) => {
                                    if panicked {
                                        report.failed += 1;
                                    }
                                }
                                Err(_) => {
                                    report.failed += 1;
                                    local_errors.push(ListenerError {
                                        event: event.name.clone(),
                                        listener_id: entry.id,
                                        owner: entry.owner.clone(),
                                        message: "async listener thread panicked".to_owned(),
                                    });
                                }
                            }
                            report.async_awaited += 1;
                        } else {
                            // 非阻塞：不等待；panic 由线程内 catch_unwind 写入 async_errors。
                            report.async_pending += 1;
                            continue;
                        }
                    }
                    Err(error) => {
                        report.failed += 1;
                        local_errors.push(ListenerError {
                            event: event.name.clone(),
                            listener_id: entry.id,
                            owner: entry.owner.clone(),
                            message: format!("async listener spawn failed: {error}"),
                        });
                        report.async_awaited += usize::from(wait_async);
                    }
                }
                // 阻塞型：异步监听器已完成；其修改/取消对后续监听器生效。
                if event.is_cancelled() {
                    report.cancelled = true;
                    break;
                }
                continue;
            }
            report.delivered += 1;
            let result = catch_unwind(AssertUnwindSafe(|| (entry.handler)(event)));
            if result.is_err() {
                report.failed += 1;
                local_errors.push(Self::listener_error(
                    &event.name,
                    &entry,
                    "listener panicked",
                ));
            }
            // 全局取消：监听器可置位 `event.cancel()`，后续监听器（含内置/兜底）不再执行。
            if event.is_cancelled() {
                report.cancelled = true;
                break;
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

    /// 当前全部监听器错误（同步错误 + 已完成/已记录的后台异步监听器错误；不清空）。
    pub fn pending_errors(&self) -> Vec<ListenerError> {
        let mut all = self.errors.clone();
        if let Ok(async_errors) = self.async_errors.lock() {
            all.extend(async_errors.iter().cloned());
        }
        all
    }

    /// 取走全部监听器错误（同步 + 异步；清空）。
    pub fn take_errors(&mut self) -> Vec<ListenerError> {
        let mut all = std::mem::take(&mut self.errors);
        if let Ok(mut async_errors) = self.async_errors.lock() {
            all.extend(std::mem::take(&mut *async_errors));
        }
        all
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
