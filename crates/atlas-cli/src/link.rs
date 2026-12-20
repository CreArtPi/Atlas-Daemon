//! `atlas-cli run --link` 的链路线程与 `GateDecider` 桥接。
//!
//! - 后台线程按 5ms 节拍驱动 [`LinkClient::step`]，处理握手/会话恢复、心跳、outbox 与 gate；
//! - 节点侧阻塞型事件通过 [`LinkGate`]（实现 `atlas_core::node::GateDecider`）发到链路线程：
//!   链路线程调用 `begin_gate` → 等待模块裁决/超时/本地降级，再把结果回送主线程；
//! - 启动时先等链路线程给出首次连接结论（已建立会话，或首次连接失败），再提交裁决，避免
//!   模块可达时误用本地默认策略；等待有上限（默认 1200ms），不阻塞节点启动；
//! - 节点错误上报（FR-XS-26）：主线程把插件失败等节点错误经 [`ErrorReport`] 发给链路线程，
//!   链路线程映射为 `node.error@v1`（载荷含 `summary`、`error_code`（`NP.<域>.<原因>`）、可选
//!   `related_event_id` 与附加字段），进入 outbox 由 `LinkClient::send_event` 发送（跨重连/重启续传）；
//! - 节点报错与事件结果（原型）：主循环把模块下发 `console.command@v1` 的执行结果经
//!   [`ResultReport`] 交给链路线程，映射为 `node.result@v1`（载荷 `related_event_id`、`result`
//!   (`success`/`failed`)、`summary`，失败时 `failure_reason` + 可选 `error_code`）；P0 通知；
//! - 节点状态变更（原型，FR-MGR-04）：链路线程观察链路状态（上线/降级/离线）并在变化时发送
//!   `node.status@v1`（P0；载荷 `state`、`summary` 与状态字段快照：`node_pid`、`server_running`、
//!   `server_pid`、`players_online`、`plugins_loaded`、`plugins_installed`、`version`）；
//! - 心跳状态载荷（FR-MGR-02 原型）：每 10 秒心跳帧携带同一状态快照与日志累计计数
//!   （`log_sent`/`log_dropped`/`log_filtered`/`log_errors`；日志丢弃计数随心跳上报，不另设事件）；
//! - 节点日志条目（FR-XS-16 原型）：主循环采集服务端原始行/插件日志/节点输出，经 [`LogDraft`]
//!   通道交给链路线程入队（容量/溢出/隐私过滤/截断/限速），以 `log.entry@v1`（P1；载荷
//!   `raw_line`、`thread`、`log_format`、`truncated`）上报；同一轮次多条日志合并为一个 `BATCH`
//!   批次帧直发（`log_report.batch_size`，默认 16；发送失败回退单条 outbox 重试）；
//! - 模块下发的受控动作（原型）：`console.command@v1`（载荷 `command`，写入服务端 stdin）、
//!   `console.server@v1`（载荷 `action`：`start`/`stop`/`stop_exit`/`exit`/`restart`/`kill`）、
//!   `console.reload@v1`（载荷 `target`：`config`/`permission`/`plugins`/`all`）、
//!   `query.request@v1`（载荷 `kind`：`runtime`/`startup_config`/`plugins`/`plugin_config`/`players`，
//!   可选 `plugin_id`）、`player.observe@v1`（载荷 `action`：`list`/`uuid`/`name` + `player`/`uuid`）、
//!   `event.bridge@v1`（载荷 `message`：跨服消息 → 本地事件 `atlas.bridge_message`，供本地插件监听）；
//!   均经 [`InboundAction`] 交主循环执行，结果以 `node.result@v1`（动作）、`query.answer@v1`
//!   （查询/玩家观察）回报，`related_event_id` = 下行事件 ID；未知/非法动作也回报失败
//!   （`NP.console.unknown_action`/`unknown_reload_target`/`invalid_command`、
//!   `NP.bus.unknown_player_action` 等），不静默丢弃；
//! - 权限下发（架构 §10 原型）：`perm.apply@v1`（载荷 `version` + `owner`/`admin`/`helper`/`user`/`guest`
//!   五个列表）经 [`InboundAction::PermApply`] 交主循环原子写入派生 `permission.yml`（保留
//!   `default_level` 与未知字段，头部写来源/版本/写入时刻）；写入成功回报 `perm.written@v1`，
//!   落盘失败以 `node.error@v1`（`NP.node.write_failed`）上报；节点不自动重载，重启加载回报
//!   `perm.applied@v1`（`load_method=restart`），`reload permission`/`reload all` 成功回报
//!   `perm.applied@v1`（`load_method=reload_command`）、失败回报 `perm.load_failed@v1`。
//!
//! 节点身份：Ed25519（`atlas_link::identity`）。私钥文件 `.atlas/keys/node.key` 缺失时用系统
//! 随机源生成并保存，存在时复用；公钥随 Register 上报、签名覆盖 `signed_message` 原文。
//! 私钥静态加密与备份/轮换流程仍待 FR-XS-24 定稿（当前仅依赖文件权限）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_core::node::GateDecider;
use atlas_link::cbor::Cbor;
use atlas_link::client::{LinkClient, LinkConfig, ReconnectConfig};
use atlas_link::envelope::{EventEnvelope, EventSource};
use atlas_link::gate::{DecisionSource, GateConfig, GateVote};
use atlas_link::handshake::ProtocolVersion;
use atlas_link::heartbeat::{HeartbeatConfig, LinkStatus};
use atlas_link::identity::load_or_create_private_key;
use atlas_link::outbox::OutboxConfig;
use atlas_link::ulid::UlidGenerator;

use crate::log_report::{truncate_line, LogDraft, LogQueue, LogReportOptions, RateBudget};

const LINK_TICK_MS: u64 = 5;
const CONNECT_TIMEOUT_MS: u64 = 800;
const HANDSHAKE_TIMEOUT_MS: u64 = 5_000;
const REGISTER_RETRY_MS: u64 = 500;
const READY_WAIT_MS: u64 = 1_200;
const DEFAULT_GATE_TIMEOUT_MS: u64 = 5_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// 链路线程选项。
#[derive(Debug, Clone)]
pub struct LinkOptions {
    pub addr: String,
    pub node_id: String,
    pub host_id: Option<String>,
    /// 节点私钥文件（`.atlas/keys/node.key`）。
    pub key_path: PathBuf,
    pub outbox_path: Option<PathBuf>,
    pub default_allow: bool,
    pub gate_timeout_ms: u64,
    /// 日志上报配置（`log_report:` 段；`enabled` 同时决定 `log.report@1` 能力）。
    pub log_report: LogReportOptions,
    /// 文件接口能力增量（`file.read@1`/`file.write@1`/`file.upload@1`；仅 `file_interface` 启用且白名单非空时非空）。
    pub file_capabilities: Vec<String>,
    /// 节点状态快照（主循环每轮刷新；链路线程在状态变更时读取并写入 `node.status@v1` 载荷）。
    pub status_snapshot: Arc<Mutex<NodeStatusSnapshot>>,
    /// 心跳状态机配置（FR-XS-23：来自 `autonomy.heartbeat_*`；判降级/判离线阈值感知）。
    pub heartbeat: HeartbeatConfig,
}

/// 节点状态（上线/离线/降级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatusState {
    Online,
    Degraded,
    Offline,
}

impl NodeStatusState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Degraded => "degraded",
            Self::Offline => "offline",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Online => "在线",
            Self::Degraded => "降级",
            Self::Offline => "离线",
        }
    }
}

/// 节点状态字段快照（FR-MGR-02 字段集的当前取值；资源占用 P2 指标不在此列）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeStatusSnapshot {
    pub node_pid: u32,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub players_online: usize,
    pub plugins_loaded: usize,
    pub plugins_installed: usize,
    pub version: String,
}

impl NodeStatusSnapshot {
    /// `node.status@v1` 载荷。
    pub fn status_payload(&self, state: NodeStatusState) -> Cbor {
        let mut entries: Vec<(String, Cbor)> = vec![
            ("state".to_owned(), Cbor::text(state.as_str())),
            ("summary".to_owned(), Cbor::text(self.summary(state))),
            ("node_pid".to_owned(), Cbor::UInt(u64::from(self.node_pid))),
            ("server_running".to_owned(), Cbor::Bool(self.server_running)),
            (
                "players_online".to_owned(),
                Cbor::UInt(self.players_online as u64),
            ),
            (
                "plugins_loaded".to_owned(),
                Cbor::UInt(self.plugins_loaded as u64),
            ),
            (
                "plugins_installed".to_owned(),
                Cbor::UInt(self.plugins_installed as u64),
            ),
            ("version".to_owned(), Cbor::text(self.version.clone())),
        ];
        if let Some(pid) = self.server_pid {
            entries.push(("server_pid".to_owned(), Cbor::UInt(u64::from(pid))));
        }
        Cbor::map(entries)
    }

    /// 单行摘要。
    pub fn summary(&self, state: NodeStatusState) -> String {
        format!(
            "节点{}（服务端{}，在线玩家 {}，插件 {}/{}）",
            state.summary(),
            if self.server_running {
                "运行中"
            } else {
                "未运行"
            },
            self.players_online,
            self.plugins_loaded,
            self.plugins_installed
        )
    }
}

/// 模块下发的受控动作 / 查询（原型；均携带下行事件 ID，回填 `related_event_id`）。
/// 注：文件接口动作携带任意 CBOR 载荷（`Cbor` 不实现 `Eq`），因此仅派生 `PartialEq`。
#[derive(Debug, Clone, PartialEq)]
pub enum InboundAction {
    /// `console.command@v1`：原始控制台命令（写入服务端 stdin）。
    ConsoleCommand { event_id: String, command: String },
    /// `console.server@v1`：服务端生命周期控制（`start`/`stop`/`stop_exit`/`exit`/`restart`/`kill`）。
    ServerControl { event_id: String, action: String },
    /// `console.reload@v1`：热重载（`config`/`permission`/`plugins`/`all`）。
    Reload { event_id: String, target: String },
    /// `query.request@v1`：查询请求（`kind` + 可选 `plugin_id`）。
    Query {
        event_id: String,
        kind: String,
        plugin_id: Option<String>,
    },
    /// `perm.apply@v1`：权限内容下发（主循环原子写入派生 `permission.yml`；不自动重载）。
    PermApply {
        event_id: String,
        payload: PermissionPayload,
    },
    /// `player.observe@v1`：玩家观察（`action`：`list`/`uuid`/`name`；只读，不含处置）。
    PlayerObserve {
        event_id: String,
        action: String,
        player: Option<String>,
        uuid: Option<String>,
    },
    /// `event.bridge@v1`：跨服消息桥接（转为本地事件 `atlas.bridge_message` 供本地插件监听）；
    /// 可选 `trace_id`（模块侧链路追踪标识，写入节点日志与审计）。
    BridgeMessage {
        event_id: String,
        message: String,
        trace_id: Option<String>,
    },
    /// `file.read@v1`：受限目录列目录/读取（FR-XS-12 M1；响应 `query.answer@v1`，`component=file`）。
    FileRead { event_id: String, payload: Cbor },
    /// `file.write@v1`：受限目录原子写入（响应 `node.result@v1`，`component=file`）。
    FileWrite { event_id: String, payload: Cbor },
    /// `file.upload@v1`：受限目录分片上传（`begin`/`chunk`/`finish`/`abort`；响应 `node.result@v1`）。
    FileUpload { event_id: String, payload: Cbor },
}

/// 动作执行结果（主循环 → 链路线程 → `node.result@v1`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultReport {
    /// 产生结果的组件（写入 `source.component`，如 `console`）。
    pub component: String,
    /// 关联的下行事件 ID。
    pub related_event_id: String,
    pub ok: bool,
    pub summary: String,
    /// 失败原因（`ok=false` 时必填）。
    pub failure_reason: Option<String>,
    /// 可选节点协议错误码（`NP.<域>.<原因>`）。
    pub error_code: Option<String>,
}

/// 主线程发给链路线程的裁决请求。
pub struct GateAsk {
    pub event: String,
    pub context: String,
    pub reply: Sender<GateReply>,
}

/// 链路线程回给主线程的裁决结果。
pub struct GateReply {
    pub allow: bool,
    pub source: DecisionSource,
    pub deciders: Vec<GateVote>,
}

/// 主线程发往链路线程的节点错误上报（映射为 `node.error@v1`，P0 通知，FR-XS-26）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorReport {
    /// 出错组件（写入 `source.component`，如 `plugin:<id>`）。
    pub component: String,
    /// 节点协议错误码 `NP.<域>.<原因>`（如 `NP.node.plugin_event_failed`）。
    pub error_code: String,
    /// 单行可读摘要（写入载荷 `summary`）。
    pub summary: String,
    /// 关联的事件/指令 ID（可选，写入载荷 `related_event_id`）。
    pub related_event_id: Option<String>,
    /// 附加字段（写入载荷，如 `plugin_id`/`stage`/`detail`；不得与公共信封字段重名）。
    pub detail: Vec<(String, String)>,
}

impl ErrorReport {
    pub fn new(
        component: impl Into<String>,
        error_code: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            component: component.into(),
            error_code: error_code.into(),
            summary: summary.into(),
            related_event_id: None,
            detail: Vec::new(),
        }
    }

    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.detail.push((key.into(), value.into()));
        self
    }
}

/// 主循环发往链路线程的节点资源快照（映射为 `node.resources@v1`，P2 通知；FR-CAP-04 / FR-MGR-02 资源占用字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceReport {
    /// 采样时刻（Unix 秒；写入载荷 `sampled_at`）。
    pub sampled_at: u64,
    /// 进程 RSS（字节；平台不可采集时省略）。
    pub memory_rss_bytes: Option<u64>,
    /// 进程句柄/文件描述符数（平台不可采集时省略）。
    pub handle_count: Option<u64>,
    /// 节点自有目录（logs/data/.atlas）占用字节数。
    pub disk_used_bytes: Option<u64>,
    /// 日志上报队列深度。
    pub log_report_queue_depth: u64,
    /// 链路 outbox 深度。
    pub link_outbox_depth: u64,
    /// 超过阈值的资源字段名（与载荷/日志字段一致）。
    pub exceeded: Vec<String>,
    /// 单行摘要（写入载荷 `summary`）。
    pub summary: String,
}

/// 查询反馈（主循环 → 链路线程 → `query.answer@v1`；覆盖运行状态、启动配置、插件配置、插件列表与在线玩家）。
#[derive(Debug, Clone, PartialEq)]
pub struct QueryAnswer {
    /// 产生组件（写入 `source.component`，如 `query`）。
    pub component: String,
    /// 关联的下行查询事件 ID。
    pub related_event_id: String,
    /// 查询类型（`runtime`/`startup_config`/`plugins`/`plugin_config`/`players`）。
    pub kind: String,
    pub ok: bool,
    /// 反馈数据（`ok=true` 时写入载荷 `data`）。
    pub data: Vec<(String, Cbor)>,
    pub summary: String,
    /// 失败原因（`ok=false` 时必填）。
    pub failure_reason: Option<String>,
    /// 可选节点协议错误码（`NP.<域>.<原因>`，查询域为 `bus`）。
    pub error_code: Option<String>,
    /// 反馈生成时间（Unix 毫秒；写入载荷 `answered_at_ms`）。
    pub answered_at_ms: i64,
}

/// 模块下发的权限内容（`perm.apply@v1` 原型载荷：只覆盖五个等级列表，`default_level`/未知字段由节点保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionPayload {
    /// 模块下发的内容版本标识（原样写入派生文件并回传回报）。
    pub version: String,
    pub owner: Vec<String>,
    pub admin: Vec<String>,
    pub helper: Vec<String>,
    pub user: Vec<String>,
    pub guest: Vec<String>,
}

/// 解析并校验 `perm.apply@v1` 载荷（`version` 非空且 ≤128 字节；五个等级列表均须为字符串数组，
/// 名称非空且 ≤64 字节；未知字段忽略）。
pub fn parse_permission_payload(payload: &Cbor) -> Result<PermissionPayload, String> {
    let version = payload
        .get("version")
        .and_then(Cbor::as_text)
        .map(str::trim)
        .unwrap_or("");
    if version.is_empty() || version.len() > 128 {
        return Err("version 缺失/为空/超长".to_owned());
    }
    let list = |key: &str| -> Result<Vec<String>, String> {
        let Some(value) = payload.get(key) else {
            return Err(format!("缺少 `{key}` 列表"));
        };
        let Some(items) = value.as_array() else {
            return Err(format!("`{key}` 不是数组"));
        };
        let mut names = Vec::with_capacity(items.len());
        for item in items {
            let Some(name) = item.as_text() else {
                return Err(format!("`{key}` 含非字符串项"));
            };
            let name = name.trim();
            if name.is_empty() || name.len() > 64 {
                return Err(format!("`{key}` 含空/超长玩家名"));
            }
            names.push(name.to_owned());
        }
        Ok(names)
    };
    Ok(PermissionPayload {
        version: version.to_owned(),
        owner: list("owner")?,
        admin: list("admin")?,
        helper: list("helper")?,
        user: list("user")?,
        guest: list("guest")?,
    })
}

/// 权限回报（主循环 → 链路线程 → `perm.written@v1` / `perm.applied@v1` / `perm.load_failed@v1`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermReport {
    /// 原子写入派生 `permission.yml` 完成（立即回报；`write_time` = 写入完成时刻 Unix 秒）。
    Written {
        version: String,
        write_time: i64,
        summary: String,
        related_event_id: Option<String>,
    },
    /// 权限文件加载生效（`effective_time` = 实际加载时刻，`load_method` = restart/reload_command/other）。
    Applied {
        version: String,
        write_time: i64,
        effective_time: i64,
        load_method: String,
        summary: String,
    },
    /// 权限文件加载失败（`version`/`write_time` 取自派生文件头部；`failure_reason` 为可读原因）。
    LoadFailed {
        version: String,
        write_time: i64,
        load_method: String,
        failure_reason: String,
        summary: String,
    },
}

/// 构造 `node.error@v1` 事件信封（载荷：`summary`、`error_code`、可选 `related_event_id` 与附加字段）。
fn node_error_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    report: &ErrorReport,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    let idempotency_key = format!("node.error:{event_id}");
    let mut entries: Vec<(String, Cbor)> = vec![
        ("summary".to_owned(), Cbor::text(report.summary.clone())),
        (
            "error_code".to_owned(),
            Cbor::text(report.error_code.clone()),
        ),
    ];
    if let Some(related) = &report.related_event_id {
        entries.push(("related_event_id".to_owned(), Cbor::text(related.clone())));
    }
    for (key, value) in &report.detail {
        entries.push((key.clone(), Cbor::text(value.clone())));
    }
    EventEnvelope::new(
        event_id,
        idempotency_key,
        "node.error@v1",
        EventSource::node(
            options.node_id.clone(),
            options.host_id.clone(),
            report.component.clone(),
        ),
        (now_ms / 1000) as i64,
        "error",
        "P0",
        Cbor::map(entries),
    )
    .map_err(|error| error.to_string())
}

struct PendingAsk {
    ask: GateAsk,
    gate_id: Option<String>,
}

/// 实现 `atlas_core::node::GateDecider` 的桥接器。
pub struct LinkGate {
    tx: Sender<GateAsk>,
    reply_timeout: Duration,
    ready_timeout: Duration,
    default_allow: bool,
    ready: Arc<(Mutex<bool>, Condvar)>,
}

impl LinkGate {
    fn wait_ready(&self) {
        let (lock, cvar) = &*self.ready;
        let guard = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(guard, self.ready_timeout, |ready| !*ready);
    }
}

impl GateDecider for LinkGate {
    fn decide(&mut self, event: &str, context: &str, _now_ms: u64) -> bool {
        self.wait_ready();
        let fallback_allow = self.default_allow;
        let (reply_tx, reply_rx) = mpsc::channel();
        let sent = self.tx.send(GateAsk {
            event: event.to_owned(),
            context: context.to_owned(),
            reply: reply_tx,
        });
        if sent.is_err() {
            eprintln!(
                "[gate] {event} -> {} (source=local_default; link thread unavailable)",
                allow_text(fallback_allow)
            );
            return fallback_allow;
        }
        match reply_rx.recv_timeout(self.reply_timeout) {
            Ok(reply) => {
                let deciders: Vec<String> = reply
                    .deciders
                    .iter()
                    .map(|vote| format!("{}:{}", vote.decider, allow_text(vote.allow)))
                    .collect();
                eprintln!(
                    "[gate] {} -> {} (source={}; deciders=[{}])",
                    event,
                    allow_text(reply.allow),
                    reply.source.as_str(),
                    deciders.join(",")
                );
                reply.allow
            }
            Err(_) => {
                eprintln!(
                    "[gate] {event} -> {} (source=local_default; link reply timeout)",
                    allow_text(fallback_allow)
                );
                fallback_allow
            }
        }
    }
}

fn allow_text(allow: bool) -> &'static str {
    if allow {
        "allow"
    } else {
        "deny"
    }
}

/// 链路线程对外指标（FR-OPS-06 指标导出用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkMetrics {
    pub connected: bool,
    pub state: String,
    pub connect_attempts: u64,
    pub reconnect_attempts: u64,
    pub outbox_len: usize,
    pub log_sent: u64,
    pub log_dropped: u64,
    pub log_filtered: u64,
    pub log_errors: u64,
}

/// 链路线程句柄；`shutdown` 置停止位并等待线程退出。
pub struct LinkHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    error_tx: Sender<ErrorReport>,
    log_tx: Sender<LogDraft>,
    result_tx: Sender<ResultReport>,
    answer_tx: Sender<QueryAnswer>,
    perm_tx: Sender<PermReport>,
    resource_tx: Sender<ResourceReport>,
    action_rx: Receiver<InboundAction>,
    pending_actions: Arc<AtomicUsize>,
    metrics: Arc<Mutex<LinkMetrics>>,
}

impl LinkHandle {
    /// 上报一条节点错误（`node.error@v1`，P0 通知，FR-XS-26）；链路线程退出后静默忽略。
    pub fn report_error(&self, report: ErrorReport) {
        let _ = self.error_tx.send(report);
    }

    /// 提交一条待上报日志（`log.entry@v1`，P1；非阻塞入队，容量/限速/截断在链路线程处理）。
    pub fn report_log(&self, draft: LogDraft) {
        let _ = self.log_tx.send(draft);
    }

    /// 提交一次动作执行结果（`node.result@v1`，P0）。
    pub fn report_result(&self, report: ResultReport) {
        let _ = self.result_tx.send(report);
    }

    /// 提交一次查询反馈（`query.answer@v1`，P0）。
    pub fn report_query_answer(&self, answer: QueryAnswer) {
        let _ = self.answer_tx.send(answer);
    }

    /// 提交一次权限回报（`perm.written@v1`/`perm.applied@v1`/`perm.load_failed@v1`，P0）。
    pub fn report_perm(&self, report: PermReport) {
        let _ = self.perm_tx.send(report);
    }

    /// 上报一次节点资源快照（`node.resources@v1`，P2 通知，FR-CAP-04）；仅超阈值时由自监控调用。
    pub fn report_resources(&self, report: ResourceReport) {
        let _ = self.resource_tx.send(report);
    }

    /// 链路指标快照（连接状态、重连次数、outbox 深度、日志上报计数）。
    pub fn metrics(&self) -> LinkMetrics {
        self.metrics
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 取出一条模块下发的受控动作/查询，由主循环执行；无则 `None`。
    /// 取出时递减 `pending_actions`（队列中等待执行的动作数；不含已取出的当前动作）。
    pub fn try_recv_action(&self) -> Option<InboundAction> {
        let action = self.action_rx.try_recv().ok()?;
        let _ = self
            .pending_actions
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_sub(1))
            });
        Some(action)
    }

    /// 当前已入队、尚未被主循环取走的远程动作数（FR-XS-25 并发上限判定用）。
    pub fn pending_actions(&self) -> usize {
        self.pending_actions.load(Ordering::SeqCst)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for LinkHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 归一化链路追踪 ID（FR-OPS-08）：仅允许 `[A-Za-z0-9_.:-]`、1–64 字节；无效返回 `None`。
pub(crate) fn normalize_trace_id(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() || raw.len() > 64 {
        return None;
    }
    if !raw
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
    {
        return None;
    }
    Some(raw.to_owned())
}

/// 启动链路线程，返回裁决桥接器与句柄。
pub fn spawn_link(options: LinkOptions) -> (LinkGate, LinkHandle) {
    let (tx, rx) = mpsc::channel::<GateAsk>();
    let (error_tx, error_rx) = mpsc::channel::<ErrorReport>();
    let (log_tx, log_rx) = mpsc::channel::<LogDraft>();
    let (result_tx, result_rx) = mpsc::channel::<ResultReport>();
    let (answer_tx, answer_rx) = mpsc::channel::<QueryAnswer>();
    let (perm_tx, perm_rx) = mpsc::channel::<PermReport>();
    let (resource_tx, resource_rx) = mpsc::channel::<ResourceReport>();
    let (action_tx, action_rx) = mpsc::channel::<InboundAction>();
    let stop = Arc::new(AtomicBool::new(false));
    let pending_actions = Arc::new(AtomicUsize::new(0));
    let pending_actions_thread = Arc::clone(&pending_actions);
    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_thread = Arc::clone(&stop);
    let ready_thread = Arc::clone(&ready);
    let link_metrics = Arc::new(Mutex::new(LinkMetrics::default()));
    let metrics_thread = Arc::clone(&link_metrics);
    let default_allow = options.default_allow;
    let gate_timeout_ms = options.gate_timeout_ms;
    let join = thread::spawn(move || {
        run_link_thread(
            options,
            rx,
            error_rx,
            log_rx,
            result_rx,
            answer_rx,
            perm_rx,
            resource_rx,
            action_tx,
            pending_actions_thread,
            stop_thread,
            ready_thread,
            metrics_thread,
        )
    });
    let gate = LinkGate {
        tx,
        reply_timeout: Duration::from_millis(gate_timeout_ms + 2_000),
        ready_timeout: Duration::from_millis(READY_WAIT_MS),
        default_allow,
        ready,
    };
    (
        gate,
        LinkHandle {
            stop,
            join: Some(join),
            error_tx,
            log_tx,
            result_tx,
            answer_tx,
            perm_tx,
            resource_tx,
            action_rx,
            pending_actions,
            metrics: link_metrics,
        },
    )
}

/// 默认参数（供 `main` 使用）。
pub fn default_gate_timeout_ms() -> u64 {
    DEFAULT_GATE_TIMEOUT_MS
}

fn mark_ready(ready: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cvar) = &**ready;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
}

/// 构造 Hello 能力清单（AC-XS-14 / FR-XS-12 M1）：基础十项 + 可选 `log.report@1` + 文件接口三项。
fn node_capabilities(options: &LinkOptions) -> Vec<String> {
    let mut capabilities = vec![
        "console.command@1".to_owned(),
        "console.server@1".to_owned(),
        "console.reload@1".to_owned(),
        "event.report@1".to_owned(),
        "event.bridge@1".to_owned(),
        "player.observe@1".to_owned(),
        "gate.request@1".to_owned(),
        "query.answer@1".to_owned(),
    ];
    if options.log_report.enabled {
        capabilities.push("log.report@1".to_owned());
    }
    capabilities.extend(options.file_capabilities.iter().cloned());
    capabilities
}

fn run_link_thread(
    options: LinkOptions,
    rx: Receiver<GateAsk>,
    error_rx: Receiver<ErrorReport>,
    log_rx: Receiver<LogDraft>,
    result_rx: Receiver<ResultReport>,
    answer_rx: Receiver<QueryAnswer>,
    perm_rx: Receiver<PermReport>,
    resource_rx: Receiver<ResourceReport>,
    action_tx: Sender<InboundAction>,
    pending_actions: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    ready: Arc<(Mutex<bool>, Condvar)>,
    metrics: Arc<Mutex<LinkMetrics>>,
) {
    // 能力清单：仅上报节点实际具备且启用的能力（AC-XS-14）；`log.report@1` 随日志上报开关，
    // `file.read@1`/`file.write@1`/`file.upload@1` 随文件接口启用且白名单非空（FR-XS-12 M1）。
    let capabilities = node_capabilities(&options);
    let config = LinkConfig {
        addr: options.addr.clone(),
        node_id: options.node_id.clone(),
        host_id: options.host_id.clone(),
        protocol_version: ProtocolVersion::new(1, 0),
        capabilities,
        register: true,
        connect_timeout_ms: CONNECT_TIMEOUT_MS,
        handshake_timeout_ms: HANDSHAKE_TIMEOUT_MS,
        register_retry_ms: REGISTER_RETRY_MS,
        reconnect: ReconnectConfig::default(),
        heartbeat: options.heartbeat,
        gate: GateConfig {
            timeout_ms: options.gate_timeout_ms,
            default_allow: options.default_allow,
            ..GateConfig::default()
        },
        outbox: OutboxConfig::default(),
        inbox_window_ms: 600_000,
        outbox_path: options.outbox_path.clone(),
        max_batch: 16,
    };
    let (identity, created) = match load_or_create_private_key(&options.key_path) {
        Ok(value) => value,
        Err(e) => {
            eprintln!(
                "[link] node key error ({}): {e}",
                options.key_path.display()
            );
            mark_ready(&ready);
            return;
        }
    };
    if created {
        eprintln!("[link] generated node key: {}", options.key_path.display());
    } else {
        eprintln!("[link] node key: {}", options.key_path.display());
    }
    eprintln!("[link] node public key: {}", identity.public_key_hex());
    let mut client = match LinkClient::new(config, Box::new(identity), now_ms()) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("[link] failed to initialize: {e}");
            mark_ready(&ready);
            return;
        }
    };
    eprintln!(
        "[link] connecting to {} (node {})",
        options.addr, options.node_id
    );

    let mut pending: Vec<PendingAsk> = Vec::new();
    let mut was_established = false;
    let mut marked_ready = false;
    let mut ulid = UlidGenerator::new();
    let mut previous_status: Option<NodeStatusState> = None;
    let mut log_queue = LogQueue::default();
    let mut log_budget = RateBudget::new(options.log_report.rate_per_second);
    let mut log_sent: u64 = 0;
    let mut log_errors: u64 = 0;
    let mut last_tick = now_ms();

    while !stop.load(Ordering::SeqCst) {
        let now = now_ms();
        let elapsed_ms = now.saturating_sub(last_tick);
        last_tick = now;
        // 每轮刷新心跳状态载荷（10 秒心跳时随帧送达）：状态快照 + 日志累计发送/丢弃/过滤/错误计数。
        let heartbeat_snapshot = options
            .status_snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        client.set_heartbeat_payload(Some(heartbeat_status_payload(
            &heartbeat_snapshot,
            log_sent,
            log_queue.dropped(),
            log_queue.filtered(),
            log_errors,
        )));
        if let Err(e) = client.step(now) {
            eprintln!("[link] step error: {e}");
        }

        // 首次连接有结论（已建立或首次连接失败）后放行主线程的裁决请求。
        if !marked_ready {
            let established = client.is_established();
            let first_attempt_failed =
                client.stats().connect_attempts > 0 && !client.is_connected();
            if established || first_attempt_failed {
                marked_ready = true;
                mark_ready(&ready);
            }
        }

        let established = client.is_established();
        if established != was_established {
            was_established = established;
            if established {
                let session_id = client
                    .session()
                    .map(|session| session.session_id.clone())
                    .unwrap_or_default();
                eprintln!("[link] session established: {session_id}");
            } else {
                eprintln!(
                    "[link] link down: {}",
                    client.last_error().unwrap_or("unknown")
                );
            }
        }

        for envelope in client.drain_received() {
            let event_id = envelope.event_id.clone();
            let action = match envelope.event_type.as_str() {
                // 模块下发的受控动作/查询（原型）：解析载荷 → 主循环执行 → `node.result@v1`/`query.answer@v1`。
                // 动作名/目标的合法性由主循环校验并回报失败（不在此静默丢弃）。
                "console.command@v1" => {
                    let command = envelope
                        .payload
                        .get("command")
                        .and_then(Cbor::as_text)
                        .map(str::trim)
                        .unwrap_or("");
                    Some(InboundAction::ConsoleCommand {
                        event_id: event_id.clone(),
                        command: command.to_owned(),
                    })
                }
                "console.server@v1" => {
                    let action = envelope
                        .payload
                        .get("action")
                        .and_then(Cbor::as_text)
                        .map(str::trim)
                        .unwrap_or("");
                    Some(InboundAction::ServerControl {
                        event_id: event_id.clone(),
                        action: action.to_owned(),
                    })
                }
                "console.reload@v1" => {
                    let target = envelope
                        .payload
                        .get("target")
                        .and_then(Cbor::as_text)
                        .map(str::trim)
                        .unwrap_or("");
                    Some(InboundAction::Reload {
                        event_id: event_id.clone(),
                        target: target.to_owned(),
                    })
                }
                "query.request@v1" => {
                    let kind = envelope
                        .payload
                        .get("kind")
                        .and_then(Cbor::as_text)
                        .map(str::trim)
                        .unwrap_or("");
                    let plugin_id = envelope
                        .payload
                        .get("plugin_id")
                        .and_then(Cbor::as_text)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned);
                    Some(InboundAction::Query {
                        event_id: event_id.clone(),
                        kind: kind.to_owned(),
                        plugin_id,
                    })
                }
                "player.observe@v1" => {
                    let field = |key: &str| -> Option<String> {
                        envelope
                            .payload
                            .get(key)
                            .and_then(Cbor::as_text)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                    };
                    Some(InboundAction::PlayerObserve {
                        event_id: event_id.clone(),
                        action: field("action").unwrap_or_default(),
                        player: field("player"),
                        uuid: field("uuid"),
                    })
                }
                "event.bridge@v1" => {
                    let message = envelope
                        .payload
                        .get("message")
                        .and_then(Cbor::as_text)
                        .unwrap_or("");
                    if message.trim().is_empty() || message.len() > 8192 {
                        eprintln!(
                            "[link] event.bridge@v1 载荷无效（message 为空/纯空白/超过 8192 字节），已忽略（event {event_id}）"
                        );
                        None
                    } else {
                        let raw_trace = envelope
                            .payload
                            .get("trace_id")
                            .and_then(Cbor::as_text)
                            .map(str::trim)
                            .filter(|value| !value.is_empty());
                        let trace_id = match raw_trace {
                            Some(raw) => match normalize_trace_id(Some(raw)) {
                                Some(trace) => Some(trace),
                                None => {
                                    eprintln!(
                                        "[link] event.bridge@v1 trace_id 无效（仅允许 [A-Za-z0-9_.:-]、1–64 字节），已忽略 trace_id（event {event_id}）"
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        Some(InboundAction::BridgeMessage {
                            event_id: event_id.clone(),
                            message: message.to_owned(),
                            trace_id,
                        })
                    }
                }
                "file.read@v1" => Some(InboundAction::FileRead {
                    event_id: event_id.clone(),
                    payload: envelope.payload.clone(),
                }),
                "file.write@v1" => Some(InboundAction::FileWrite {
                    event_id: event_id.clone(),
                    payload: envelope.payload.clone(),
                }),
                "file.upload@v1" => Some(InboundAction::FileUpload {
                    event_id: event_id.clone(),
                    payload: envelope.payload.clone(),
                }),
                "perm.apply@v1" => match parse_permission_payload(&envelope.payload) {
                    Ok(payload) => Some(InboundAction::PermApply {
                        event_id: event_id.clone(),
                        payload,
                    }),
                    Err(reason) => {
                        eprintln!(
                            "[link] perm.apply@v1 载荷无效（{reason}），已忽略（event {event_id}）"
                        );
                        None
                    }
                },
                other => {
                    println!("[link] event {other}");
                    None
                }
            };
            if let Some(action) = action {
                // FR-XS-25：先计数再入队，主循环取出时递减；供并发上限判定使用。
                pending_actions.fetch_add(1, Ordering::SeqCst);
                if action_tx.send(action).is_err() {
                    pending_actions.fetch_sub(1, Ordering::SeqCst);
                    eprintln!("[link] 主循环已退出，丢弃下行动作（event {event_id}）");
                } else {
                    println!("[link] event {}", envelope.event_type);
                }
            }
        }

        // 节点错误上报（FR-XS-26）：主线程交来的错误 → `node.error@v1`（P0）→ outbox。
        while let Ok(report) = error_rx.try_recv() {
            match node_error_envelope(&mut ulid, &options, &report, now) {
                Ok(envelope) => {
                    let event_id = envelope.event_id.clone();
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] node.error enqueue failed (event {event_id}): {e}");
                    }
                }
                Err(e) => eprintln!("[link] node.error build failed: {e}"),
            }
        }

        // 动作执行结果（`node.result@v1`，P0）：`console.command@v1` 等动作的执行回报。
        while let Ok(report) = result_rx.try_recv() {
            match node_result_envelope(&mut ulid, &options, &report, now) {
                Ok(envelope) => {
                    let event_id = envelope.event_id.clone();
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] node.result enqueue failed (event {event_id}): {e}");
                    }
                }
                Err(e) => eprintln!("[link] node.result build failed: {e}"),
            }
        }

        // 查询反馈（`query.answer@v1`，P0）：运行状态/启动配置/插件配置/插件列表/在线玩家。
        while let Ok(answer) = answer_rx.try_recv() {
            match query_answer_envelope(&mut ulid, &options, &answer, now) {
                Ok(envelope) => {
                    let event_id = envelope.event_id.clone();
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] query.answer enqueue failed (event {event_id}): {e}");
                    }
                }
                Err(e) => eprintln!("[link] query.answer build failed: {e}"),
            }
        }

        // 权限回报（`perm.written@v1` / `perm.applied@v1` / `perm.load_failed@v1`，P0）。
        while let Ok(report) = perm_rx.try_recv() {
            match perm_envelope(&mut ulid, &options, &report, now) {
                Ok(envelope) => {
                    let event_id = envelope.event_id.clone();
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] perm report enqueue failed (event {event_id}): {e}");
                    }
                }
                Err(e) => eprintln!("[link] perm report build failed: {e}"),
            }
        }

        // 节点资源快照（`node.resources@v1`，P2；FR-CAP-04）：仅自监控超阈值时上报（可丢弃）。
        while let Ok(report) = resource_rx.try_recv() {
            match node_resources_envelope(&mut ulid, &options, &report, now) {
                Ok(envelope) => {
                    let event_id = envelope.event_id.clone();
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] node.resources enqueue failed (event {event_id}): {e}");
                    }
                }
                Err(e) => eprintln!("[link] node.resources build failed: {e}"),
            }
        }

        // 节点状态变更（`node.status@v1`，P0）：上线/降级/离线；字段取自主循环刷新的快照。
        let state = effective_link_state(&client);
        if let Ok(mut guard) = metrics.lock() {
            *guard = LinkMetrics {
                connected: client.is_connected(),
                state: state.as_str().to_owned(),
                connect_attempts: client.stats().connect_attempts,
                reconnect_attempts: client.stats().reconnect_attempts,
                outbox_len: client.outbox().len(),
                log_sent,
                log_dropped: log_queue.dropped(),
                log_filtered: log_queue.filtered(),
                log_errors,
            };
        }
        if let Some(changed) = status_transition(previous_status, state) {
            let snapshot = options
                .status_snapshot
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            match node_status_envelope(&mut ulid, &options, changed, &snapshot, now) {
                Ok(envelope) => {
                    if let Err(e) = client.send_event(envelope, now) {
                        eprintln!("[link] node.status enqueue failed: {e}");
                    } else {
                        eprintln!("[link] node status -> {}", changed.as_str());
                    }
                }
                Err(e) => eprintln!("[link] node.status build failed: {e}"),
            }
            previous_status = Some(state);
        } else if previous_status.is_none() {
            previous_status = Some(state);
        }

        // 日志条目上报（`log.entry@v1`，P1）：入队（容量/溢出/隐私过滤）→ 按令牌桶限速发送。
        if options.log_report.enabled {
            while let Ok(draft) = log_rx.try_recv() {
                log_queue.push(draft, &options.log_report);
            }
            log_budget.refill(elapsed_ms);
            // 按令牌桶取配额并成批：同一轮多条合并为一个 `BATCH` 帧直发；发送失败回退逐条
            // `send_event`（入 outbox，可跨重连续传）；单条仍走 outbox 以保留 ACK 追踪。
            while !log_queue.is_empty() {
                let mut batch: Vec<EventEnvelope> = Vec::new();
                while batch.len() < options.log_report.batch_size
                    && !log_queue.is_empty()
                    && log_budget.try_take()
                {
                    let Some(draft) = log_queue.pop_front() else {
                        break;
                    };
                    match log_entry_envelope(&mut ulid, &options, &draft, now) {
                        Ok(envelope) => batch.push(envelope),
                        Err(e) => {
                            log_errors += 1;
                            eprintln!("[link] log.entry build failed: {e}");
                        }
                    }
                }
                if batch.is_empty() {
                    break;
                }
                if batch.len() >= 2 {
                    match client.send_batch_events(&batch) {
                        Ok(count) => log_sent += count as u64,
                        Err(_) => {
                            for envelope in batch {
                                if client.send_event(envelope, now).is_ok() {
                                    log_sent += 1;
                                } else {
                                    log_errors += 1;
                                }
                            }
                        }
                    }
                } else if let Some(envelope) = batch.pop() {
                    if client.send_event(envelope, now).is_ok() {
                        log_sent += 1;
                    } else {
                        log_errors += 1;
                    }
                }
            }
        }

        while let Ok(ask) = rx.try_recv() {
            pending.push(PendingAsk { ask, gate_id: None });
        }

        let mut remaining = Vec::new();
        for mut item in pending.drain(..) {
            if item.gate_id.is_none() {
                let context = Cbor::map([("context", Cbor::text(item.ask.context.clone()))]);
                match client.begin_gate(&item.ask.event, context, now) {
                    Ok(gate_id) => item.gate_id = Some(gate_id),
                    Err(e) => {
                        eprintln!(
                            "[gate] {} -> {} (source=local_default; begin_gate failed: {e})",
                            item.ask.event,
                            allow_text(options.default_allow)
                        );
                        let _ = item.ask.reply.send(GateReply {
                            allow: options.default_allow,
                            source: DecisionSource::LocalFallback,
                            deciders: Vec::new(),
                        });
                        continue;
                    }
                }
            }
            let gate_id = item.gate_id.clone().expect("gate_id set above");
            match client.gate_outcome(&gate_id, now) {
                Ok(Some(view)) => {
                    let _ = item.ask.reply.send(GateReply {
                        allow: view.allow,
                        source: view.source,
                        deciders: view.deciders,
                    });
                }
                Ok(None) => remaining.push(item),
                Err(e) => {
                    eprintln!(
                        "[gate] {} -> {} (source=local_default; outcome error: {e})",
                        item.ask.event,
                        allow_text(options.default_allow)
                    );
                    let _ = item.ask.reply.send(GateReply {
                        allow: options.default_allow,
                        source: DecisionSource::LocalFallback,
                        deciders: Vec::new(),
                    });
                }
            }
        }
        pending = remaining;

        thread::sleep(Duration::from_millis(LINK_TICK_MS));
    }

    for item in pending {
        let _ = item.ask.reply.send(GateReply {
            allow: options.default_allow,
            source: DecisionSource::LocalFallback,
            deciders: Vec::new(),
        });
    }
    // 收尾：尽力上报退出前尚未取走的动作结果/查询反馈/日志条目（P1 允许丢；不影响退出）。
    while let Ok(report) = result_rx.try_recv() {
        if let Ok(envelope) = node_result_envelope(&mut ulid, &options, &report, now_ms()) {
            let _ = client.send_event(envelope, now_ms());
        }
    }
    while let Ok(answer) = answer_rx.try_recv() {
        if let Ok(envelope) = query_answer_envelope(&mut ulid, &options, &answer, now_ms()) {
            let _ = client.send_event(envelope, now_ms());
        }
    }
    while let Ok(report) = perm_rx.try_recv() {
        if let Ok(envelope) = perm_envelope(&mut ulid, &options, &report, now_ms()) {
            let _ = client.send_event(envelope, now_ms());
        }
    }
    while let Ok(report) = resource_rx.try_recv() {
        if let Ok(envelope) = node_resources_envelope(&mut ulid, &options, &report, now_ms()) {
            let _ = client.send_event(envelope, now_ms());
        }
    }
    if options.log_report.enabled {
        while let Ok(draft) = log_rx.try_recv() {
            log_queue.push(draft, &options.log_report);
        }
        for _ in 0..64 {
            let Some(draft) = log_queue.pop_front() else {
                break;
            };
            if let Ok(envelope) = log_entry_envelope(&mut ulid, &options, &draft, now_ms()) {
                if client.send_event(envelope, now_ms()).is_ok() {
                    log_sent += 1;
                }
            }
        }
        // 推进一拍，把刚入队的信封送往已建立的会话（失败则留在 outbox，随下次启动续传）。
        let _ = client.step(now_ms());
        eprintln!(
            "[log-report] sent={log_sent} dropped={} filtered={} errors={log_errors}",
            log_queue.dropped(),
            log_queue.filtered()
        );
    }
    let _ = client.step(now_ms());
    eprintln!("[link] stopped");
}

/// 构造心跳状态载荷（FR-MGR-02 状态字段快照 + 日志累计计数；每 10 秒心跳随帧送达）。
///
/// 与 `node.status@v1` 载荷共用状态字段，另带 `log_sent`/`log_dropped`/`log_filtered`/`log_errors`
/// 累计计数（丢弃计数上报，FR-CAP-02/AC-XS-26 原型；不单设事件）。
pub fn heartbeat_status_payload(
    snapshot: &NodeStatusSnapshot,
    log_sent: u64,
    log_dropped: u64,
    log_filtered: u64,
    log_errors: u64,
) -> Vec<u8> {
    let mut entries: Vec<(String, Cbor)> = vec![
        (
            "node_pid".to_owned(),
            Cbor::UInt(u64::from(snapshot.node_pid)),
        ),
        (
            "server_running".to_owned(),
            Cbor::Bool(snapshot.server_running),
        ),
        (
            "players_online".to_owned(),
            Cbor::UInt(snapshot.players_online as u64),
        ),
        (
            "plugins_loaded".to_owned(),
            Cbor::UInt(snapshot.plugins_loaded as u64),
        ),
        (
            "plugins_installed".to_owned(),
            Cbor::UInt(snapshot.plugins_installed as u64),
        ),
        ("version".to_owned(), Cbor::text(snapshot.version.clone())),
        ("log_sent".to_owned(), Cbor::UInt(log_sent)),
        ("log_dropped".to_owned(), Cbor::UInt(log_dropped)),
        ("log_filtered".to_owned(), Cbor::UInt(log_filtered)),
        ("log_errors".to_owned(), Cbor::UInt(log_errors)),
    ];
    if let Some(pid) = snapshot.server_pid {
        entries.push(("server_pid".to_owned(), Cbor::UInt(u64::from(pid))));
    }
    Cbor::map(entries).encode()
}

/// 当前链路状态 → 节点状态（未建立会话一律视为离线；心跳降级 → 降级；否则在线）。
fn effective_link_state(client: &LinkClient) -> NodeStatusState {
    if !client.is_established() {
        return NodeStatusState::Offline;
    }
    if client.status() == LinkStatus::Degraded {
        NodeStatusState::Degraded
    } else {
        NodeStatusState::Online
    }
}

/// 状态迁移：首次观察到 `Online` 时上报上线；此后每次变化上报新状态；初始 `Offline` 不上报
/// （避免节点尚未接入时先上报一条离线）；重复状态返回 `None`。
pub fn status_transition(
    previous: Option<NodeStatusState>,
    next: NodeStatusState,
) -> Option<NodeStatusState> {
    match previous {
        None => {
            if next == NodeStatusState::Online {
                Some(next)
            } else {
                None
            }
        }
        Some(previous_state) => {
            if previous_state == next {
                None
            } else {
                Some(next)
            }
        }
    }
}

/// `node.resources@v1` 信封（P2 通知/指标快照；`source.component = "node"`；`idempotency_key = node.resources:<event_id>`）。
/// 载荷沿用 FR-MGR-02 资源占用字段：`memory_rss_bytes`、`handle_count`、`disk_used_bytes`、
/// `log_report_queue_depth`、`link_outbox_depth`（另含 `sampled_at`、`exceeded`、`summary`、`node_pid`）。
fn node_resources_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    report: &ResourceReport,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    let mut entries: Vec<(String, Cbor)> = vec![
        ("summary".to_owned(), Cbor::text(report.summary.clone())),
        ("sampled_at".to_owned(), Cbor::UInt(report.sampled_at)),
        (
            "log_report_queue_depth".to_owned(),
            Cbor::UInt(report.log_report_queue_depth as u64),
        ),
        (
            "link_outbox_depth".to_owned(),
            Cbor::UInt(report.link_outbox_depth as u64),
        ),
        (
            "exceeded".to_owned(),
            Cbor::Array(
                report
                    .exceeded
                    .iter()
                    .map(|name| Cbor::text(name.clone()))
                    .collect(),
            ),
        ),
        (
            "node_pid".to_owned(),
            Cbor::UInt(u64::from(std::process::id())),
        ),
    ];
    if let Some(value) = report.memory_rss_bytes {
        entries.push(("memory_rss_bytes".to_owned(), Cbor::UInt(value)));
    }
    if let Some(value) = report.handle_count {
        entries.push(("handle_count".to_owned(), Cbor::UInt(value)));
    }
    if let Some(value) = report.disk_used_bytes {
        entries.push(("disk_used_bytes".to_owned(), Cbor::UInt(value)));
    }
    EventEnvelope::new(
        event_id.clone(),
        format!("node.resources:{event_id}"),
        "node.resources@v1",
        EventSource::node(options.node_id.clone(), options.host_id.clone(), "node"),
        (now_ms / 1000) as i64,
        "info",
        "P2",
        Cbor::map(entries),
    )
    .map_err(|error| error.to_string())
}

/// `node.status@v1` 信封（P0 通知；`source.component = "node"`；`idempotency_key = node.status:<event_id>`）。
fn node_status_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    state: NodeStatusState,
    snapshot: &NodeStatusSnapshot,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    EventEnvelope::new(
        event_id.clone(),
        format!("node.status:{event_id}"),
        "node.status@v1",
        EventSource::node(options.node_id.clone(), options.host_id.clone(), "node"),
        (now_ms / 1000) as i64,
        "info",
        "P0",
        snapshot.status_payload(state),
    )
    .map_err(|error| error.to_string())
}

/// `node.result@v1` 信封（P0 通知；载荷 `related_event_id`、`result`、`summary`，失败时
/// `failure_reason` + 可选 `error_code`；`idempotency_key = node.result:<event_id>`）。
fn node_result_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    report: &ResultReport,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    let mut entries: Vec<(String, Cbor)> = vec![
        (
            "related_event_id".to_owned(),
            Cbor::text(report.related_event_id.clone()),
        ),
        (
            "result".to_owned(),
            Cbor::text(if report.ok { "success" } else { "failed" }),
        ),
        ("summary".to_owned(), Cbor::text(report.summary.clone())),
    ];
    if !report.ok {
        entries.push((
            "failure_reason".to_owned(),
            Cbor::text(
                report
                    .failure_reason
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
            ),
        ));
        if let Some(code) = &report.error_code {
            entries.push(("error_code".to_owned(), Cbor::text(code.clone())));
        }
    }
    EventEnvelope::new(
        event_id.clone(),
        format!("node.result:{event_id}"),
        "node.result@v1",
        EventSource::node(
            options.node_id.clone(),
            options.host_id.clone(),
            report.component.clone(),
        ),
        (now_ms / 1000) as i64,
        "info",
        "P0",
        Cbor::map(entries),
    )
    .map_err(|error| error.to_string())
}

/// `log.entry@v1` 信封（P1 日志类事件；`raw_line` 超过 `max_line_bytes` 时截断并置 `truncated`；
/// `source.component` 区分 `server` / `node` / `plugin:<id>`；`idempotency_key = log.entry:<event_id>`）。
fn log_entry_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    draft: &LogDraft,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let (raw_line, truncated) = truncate_line(&draft.raw_line, options.log_report.max_line_bytes);
    let event_id = generator.generate(now_ms).encode();
    let payload = Cbor::map([
        ("raw_line", Cbor::text(raw_line)),
        ("thread", Cbor::text(draft.thread.clone())),
        ("log_format", Cbor::text(draft.log_format.clone())),
        ("truncated", Cbor::Bool(truncated)),
    ]);
    EventEnvelope::new(
        event_id.clone(),
        format!("log.entry:{event_id}"),
        "log.entry@v1",
        EventSource::node(
            options.node_id.clone(),
            options.host_id.clone(),
            draft.component.clone(),
        ),
        draft.ts_event,
        draft.severity.clone(),
        "P1",
        payload,
    )
    .map_err(|error| error.to_string())
}

/// 权限回报信封（`perm.written@v1` / `perm.applied@v1` / `perm.load_failed@v1`；P0；`source.component=perm`）。
///
/// 共同载荷 `summary`、`version`、`write_time`；`applied` 另带 `effective_time`、`load_method`；
/// `load_failed` 另带 `load_method`、`failure_reason`（`severity=error`）；`written` 可带
/// `related_event_id`（关联 `perm.apply@v1`）；`idempotency_key = <子类>:<event_id>`。
fn perm_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    report: &PermReport,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    let (event_type, idem_prefix, severity, summary, version, write_time, mut entries) =
        match report {
            PermReport::Written {
                version,
                write_time,
                summary,
                related_event_id,
            } => {
                let mut extra: Vec<(String, Cbor)> = Vec::new();
                if let Some(related) = related_event_id {
                    extra.push(("related_event_id".to_owned(), Cbor::text(related.clone())));
                }
                (
                    "perm.written@v1",
                    "perm.written",
                    "info",
                    summary.clone(),
                    version.clone(),
                    *write_time,
                    extra,
                )
            }
            PermReport::Applied {
                version,
                write_time,
                effective_time,
                load_method,
                summary,
            } => (
                "perm.applied@v1",
                "perm.applied",
                "info",
                summary.clone(),
                version.clone(),
                *write_time,
                vec![
                    (
                        "effective_time".to_owned(),
                        Cbor::UInt(effective_time.max(&0).to_owned() as u64),
                    ),
                    ("load_method".to_owned(), Cbor::text(load_method.clone())),
                ],
            ),
            PermReport::LoadFailed {
                version,
                write_time,
                load_method,
                failure_reason,
                summary,
            } => (
                "perm.load_failed@v1",
                "perm.load_failed",
                "error",
                summary.clone(),
                version.clone(),
                *write_time,
                vec![
                    ("load_method".to_owned(), Cbor::text(load_method.clone())),
                    (
                        "failure_reason".to_owned(),
                        Cbor::text(failure_reason.clone()),
                    ),
                ],
            ),
        };
    let mut payload: Vec<(String, Cbor)> = vec![
        ("summary".to_owned(), Cbor::text(summary)),
        ("version".to_owned(), Cbor::text(version)),
        (
            "write_time".to_owned(),
            Cbor::UInt(write_time.max(0) as u64),
        ),
    ];
    payload.append(&mut entries);
    EventEnvelope::new(
        event_id.clone(),
        format!("{idem_prefix}:{event_id}"),
        event_type,
        EventSource::node(options.node_id.clone(), options.host_id.clone(), "perm"),
        (now_ms / 1000) as i64,
        severity,
        "P0",
        Cbor::map(payload),
    )
    .map_err(|error| error.to_string())
}

/// `query.answer@v1` 信封（P0；载荷 `related_event_id`、`kind`、`ok`、`answered_at_ms`、`summary`；
/// 成功带 `data`，失败带 `failure_reason` + 可选 `error_code`；`idempotency_key = query.answer:<event_id>`）。
fn query_answer_envelope(
    generator: &mut UlidGenerator,
    options: &LinkOptions,
    answer: &QueryAnswer,
    now_ms: u64,
) -> Result<EventEnvelope, String> {
    let event_id = generator.generate(now_ms).encode();
    let mut entries: Vec<(String, Cbor)> = vec![
        (
            "related_event_id".to_owned(),
            Cbor::text(answer.related_event_id.clone()),
        ),
        ("kind".to_owned(), Cbor::text(answer.kind.clone())),
        ("ok".to_owned(), Cbor::Bool(answer.ok)),
        (
            "answered_at_ms".to_owned(),
            Cbor::UInt(answer.answered_at_ms.max(0) as u64),
        ),
        ("summary".to_owned(), Cbor::text(answer.summary.clone())),
    ];
    if answer.ok {
        entries.push(("data".to_owned(), Cbor::map(answer.data.clone())));
    } else {
        entries.push((
            "failure_reason".to_owned(),
            Cbor::text(
                answer
                    .failure_reason
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
            ),
        ));
        if let Some(code) = &answer.error_code {
            entries.push(("error_code".to_owned(), Cbor::text(code.clone())));
        }
    }
    EventEnvelope::new(
        event_id.clone(),
        format!("query.answer:{event_id}"),
        "query.answer@v1",
        EventSource::node(
            options.node_id.clone(),
            options.host_id.clone(),
            answer.component.clone(),
        ),
        (now_ms / 1000) as i64,
        "info",
        "P0",
        Cbor::map(entries),
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_options(log_report: LogReportOptions) -> LinkOptions {
        LinkOptions {
            addr: "127.0.0.1:1".to_owned(),
            node_id: "node-1".to_owned(),
            host_id: Some("host-a".to_owned()),
            key_path: PathBuf::from("node.key"),
            outbox_path: None,
            default_allow: true,
            gate_timeout_ms: 5_000,
            log_report,
            file_capabilities: Vec::new(),
            status_snapshot: Arc::new(Mutex::new(NodeStatusSnapshot::default())),
            heartbeat: HeartbeatConfig::default(),
        }
    }

    #[test]
    fn node_capabilities_include_file_interface_only_when_configured() {
        let mut options = test_options(LogReportOptions::default());
        let base = node_capabilities(&options);
        assert!(!base.iter().any(|cap| cap.starts_with("file.")), "{base:?}");
        assert!(base.contains(&"event.report@1".to_owned()));
        options.file_capabilities = vec![
            "file.read@1".to_owned(),
            "file.write@1".to_owned(),
            "file.upload@1".to_owned(),
        ];
        let with_files = node_capabilities(&options);
        for capability in ["file.read@1", "file.write@1", "file.upload@1"] {
            assert!(
                with_files.contains(&capability.to_owned()),
                "{capability} missing: {with_files:?}"
            );
        }
    }

    #[test]
    fn status_transition_reports_online_first_and_changes_after() {
        use NodeStatusState::*;
        assert_eq!(status_transition(None, Offline), None);
        assert_eq!(status_transition(None, Degraded), None);
        assert_eq!(status_transition(None, Online), Some(Online));
        assert_eq!(status_transition(Some(Online), Online), None);
        assert_eq!(status_transition(Some(Online), Degraded), Some(Degraded));
        assert_eq!(status_transition(Some(Degraded), Online), Some(Online));
        assert_eq!(status_transition(Some(Online), Offline), Some(Offline));
        assert_eq!(status_transition(Some(Offline), Offline), None);
        assert_eq!(status_transition(Some(Offline), Online), Some(Online));
    }

    #[test]
    fn envelope_builders_set_required_payload_fields() {
        let mut ulid = UlidGenerator::new();
        let options = test_options(LogReportOptions::default());

        // node.result@v1：成功。
        let ok = node_result_envelope(
            &mut ulid,
            &options,
            &ResultReport {
                component: "console".to_owned(),
                related_event_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                ok: true,
                summary: "已执行控制台命令：say hi".to_owned(),
                failure_reason: None,
                error_code: None,
            },
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(ok.event_type, "node.result@v1");
        assert_eq!(ok.droppability, "P0");
        assert_eq!(ok.source.component.as_deref(), Some("console"));
        assert_eq!(
            ok.payload.get("related_event_id").and_then(Cbor::as_text),
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert_eq!(
            ok.payload.get("result").and_then(Cbor::as_text),
            Some("success")
        );
        assert!(ok.payload.get("failure_reason").is_none());

        // node.result@v1：失败带 failure_reason / error_code。
        let failed = node_result_envelope(
            &mut ulid,
            &options,
            &ResultReport {
                component: "console".to_owned(),
                related_event_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                ok: false,
                summary: "控制台命令执行失败：服务端未运行".to_owned(),
                failure_reason: Some("服务端未运行".to_owned()),
                error_code: Some("NP.console.server_not_running".to_owned()),
            },
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(failed.droppability, "P0");
        assert_eq!(
            failed.payload.get("result").and_then(Cbor::as_text),
            Some("failed")
        );
        assert_eq!(
            failed.payload.get("failure_reason").and_then(Cbor::as_text),
            Some("服务端未运行")
        );
        assert_eq!(
            failed.payload.get("error_code").and_then(Cbor::as_text),
            Some("NP.console.server_not_running")
        );

        // node.status@v1：载荷中的状态字段快照。
        let snapshot = NodeStatusSnapshot {
            node_pid: 4321,
            server_running: true,
            server_pid: Some(999),
            players_online: 2,
            plugins_loaded: 1,
            plugins_installed: 3,
            version: "0.1.0".to_owned(),
        };
        let status = node_status_envelope(
            &mut ulid,
            &options,
            NodeStatusState::Online,
            &snapshot,
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(status.event_type, "node.status@v1");
        assert_eq!(status.droppability, "P0");
        assert_eq!(
            status.payload.get("state").and_then(Cbor::as_text),
            Some("online")
        );
        assert_eq!(
            status.payload.get("node_pid").and_then(Cbor::as_u64),
            Some(4321)
        );
        assert_eq!(
            status.payload.get("server_running").and_then(Cbor::as_bool),
            Some(true)
        );
        assert_eq!(
            status.payload.get("server_pid").and_then(Cbor::as_u64),
            Some(999)
        );
        assert_eq!(
            status.payload.get("players_online").and_then(Cbor::as_u64),
            Some(2)
        );
        assert_eq!(
            status.payload.get("plugins_loaded").and_then(Cbor::as_u64),
            Some(1)
        );
        assert_eq!(
            status
                .payload
                .get("plugins_installed")
                .and_then(Cbor::as_u64),
            Some(3)
        );
        assert_eq!(
            status.payload.get("version").and_then(Cbor::as_text),
            Some("0.1.0")
        );

        // log.entry@v1：字段 + 截断标记；P1。
        let mut log_options = test_options(LogReportOptions::default());
        log_options.log_report.max_line_bytes = 64;
        let draft = LogDraft {
            component: "server".to_owned(),
            severity: "warn".to_owned(),
            raw_line: format!("[12:00:00] [Server thread/WARN]: {}", "x".repeat(100)),
            thread: "Server thread".to_owned(),
            log_format: "vanilla".to_owned(),
            ts_event: 1_700_000_000,
            sensitive: false,
        };
        let entry = log_entry_envelope(&mut ulid, &log_options, &draft, 1_700_000_000_000).unwrap();
        assert_eq!(entry.event_type, "log.entry@v1");
        assert_eq!(entry.droppability, "P1");
        assert_eq!(entry.severity, "warn");
        assert_eq!(entry.source.component.as_deref(), Some("server"));
        assert_eq!(
            entry.payload.get("truncated").and_then(Cbor::as_bool),
            Some(true)
        );
        let raw = entry
            .payload
            .get("raw_line")
            .and_then(Cbor::as_text)
            .unwrap();
        assert_eq!(raw.len(), 64, "raw_line={raw}");
        assert_eq!(
            entry.payload.get("thread").and_then(Cbor::as_text),
            Some("Server thread")
        );
        assert_eq!(
            entry.payload.get("log_format").and_then(Cbor::as_text),
            Some("vanilla")
        );
    }

    #[test]
    fn query_answer_envelope_success_and_failure_fields() {
        let mut ulid = UlidGenerator::new();
        let options = test_options(LogReportOptions::default());
        let related = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let ok = query_answer_envelope(
            &mut ulid,
            &options,
            &QueryAnswer {
                component: "query".to_owned(),
                related_event_id: related.to_owned(),
                kind: "runtime".to_owned(),
                ok: true,
                data: vec![
                    ("server_running".to_owned(), Cbor::Bool(true)),
                    ("players_online".to_owned(), Cbor::UInt(2)),
                ],
                summary: "查询反馈：runtime".to_owned(),
                failure_reason: None,
                error_code: None,
                answered_at_ms: 1_700_000_000_123,
            },
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(ok.event_type, "query.answer@v1");
        assert_eq!(ok.droppability, "P0");
        assert_eq!(ok.source.component.as_deref(), Some("query"));
        assert_eq!(
            ok.payload.get("related_event_id").and_then(Cbor::as_text),
            Some(related)
        );
        assert_eq!(
            ok.payload.get("kind").and_then(Cbor::as_text),
            Some("runtime")
        );
        assert_eq!(ok.payload.get("ok").and_then(Cbor::as_bool), Some(true));
        assert_eq!(
            ok.payload.get("answered_at_ms").and_then(Cbor::as_u64),
            Some(1_700_000_000_123)
        );
        assert_eq!(
            ok.payload
                .get("data")
                .and_then(|data| data.get("players_online"))
                .and_then(Cbor::as_u64),
            Some(2)
        );
        assert!(ok.payload.get("failure_reason").is_none());

        let failed = query_answer_envelope(
            &mut ulid,
            &options,
            &QueryAnswer {
                component: "query".to_owned(),
                related_event_id: related.to_owned(),
                kind: "bogus".to_owned(),
                ok: false,
                data: Vec::new(),
                summary: "查询失败：未知查询类型".to_owned(),
                failure_reason: Some("未知查询类型 `bogus`".to_owned()),
                error_code: Some("NP.bus.unknown_query_kind".to_owned()),
                answered_at_ms: 1_700_000_000_123,
            },
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(
            failed.payload.get("ok").and_then(Cbor::as_bool),
            Some(false)
        );
        assert!(failed.payload.get("data").is_none());
        assert_eq!(
            failed.payload.get("failure_reason").and_then(Cbor::as_text),
            Some("未知查询类型 `bogus`")
        );
        assert_eq!(
            failed.payload.get("error_code").and_then(Cbor::as_text),
            Some("NP.bus.unknown_query_kind")
        );
    }

    #[test]
    fn permission_payload_parsing_and_reports() {
        let payload = Cbor::map([
            ("version", Cbor::text("v1")),
            ("owner", Cbor::Array(vec![Cbor::text("Alice")])),
            ("admin", Cbor::Array(Vec::new())),
            ("helper", Cbor::Array(Vec::new())),
            ("user", Cbor::Array(vec![Cbor::text("Bob")])),
            ("guest", Cbor::Array(Vec::new())),
        ]);
        let parsed = parse_permission_payload(&payload).unwrap();
        assert_eq!(parsed.version, "v1");
        assert_eq!(parsed.owner, vec!["Alice".to_owned()]);
        assert_eq!(parsed.user, vec!["Bob".to_owned()]);
        assert!(parsed.admin.is_empty());
        // 缺列表 / 版本为空 / 非字符串项 → 拒绝。
        assert!(parse_permission_payload(&Cbor::map([("version", Cbor::text("v1"))])).is_err());
        assert!(parse_permission_payload(&Cbor::map([
            ("version", Cbor::text("")),
            ("owner", Cbor::Array(Vec::new())),
            ("admin", Cbor::Array(Vec::new())),
            ("helper", Cbor::Array(Vec::new())),
            ("user", Cbor::Array(Vec::new())),
            ("guest", Cbor::Array(Vec::new())),
        ]))
        .is_err());
        let mut bad = payload.clone();
        if let Cbor::Map(entries) = &mut bad {
            for (key, value) in entries.iter_mut() {
                if key == &Cbor::text("owner") {
                    *value = Cbor::Array(vec![Cbor::UInt(1)]);
                }
            }
        }
        assert!(parse_permission_payload(&bad).is_err());

        let mut ulid = UlidGenerator::new();
        let options = test_options(LogReportOptions::default());
        let written = perm_envelope(
            &mut ulid,
            &options,
            &PermReport::Written {
                version: "v1".to_owned(),
                write_time: 1_700_000_000,
                summary: "权限内容已写入 permission.yml".to_owned(),
                related_event_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
            },
            1_700_000_000_000,
        )
        .unwrap();
        assert_eq!(written.event_type, "perm.written@v1");
        assert_eq!(written.droppability, "P0");
        assert_eq!(written.source.component.as_deref(), Some("perm"));
        assert_eq!(
            written.payload.get("version").and_then(Cbor::as_text),
            Some("v1")
        );
        assert_eq!(
            written.payload.get("write_time").and_then(Cbor::as_u64),
            Some(1_700_000_000)
        );
        assert_eq!(
            written
                .payload
                .get("related_event_id")
                .and_then(Cbor::as_text),
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert!(written.payload.get("effective_time").is_none());
        assert!(written.payload.get("load_method").is_none());
        assert!(written.payload.get("failure_reason").is_none());

        let applied = perm_envelope(
            &mut ulid,
            &options,
            &PermReport::Applied {
                version: "v1".to_owned(),
                write_time: 1_700_000_000,
                effective_time: 1_700_000_100,
                load_method: "reload_command".to_owned(),
                summary: "权限已生效".to_owned(),
            },
            1_700_000_100_000,
        )
        .unwrap();
        assert_eq!(applied.event_type, "perm.applied@v1");
        assert_eq!(applied.severity, "info");
        assert_eq!(
            applied.payload.get("version").and_then(Cbor::as_text),
            Some("v1")
        );
        assert_eq!(
            applied.payload.get("write_time").and_then(Cbor::as_u64),
            Some(1_700_000_000)
        );
        assert_eq!(
            applied.payload.get("effective_time").and_then(Cbor::as_u64),
            Some(1_700_000_100)
        );
        assert_eq!(
            applied.payload.get("load_method").and_then(Cbor::as_text),
            Some("reload_command")
        );
        assert!(applied.payload.get("failure_reason").is_none());

        let failed = perm_envelope(
            &mut ulid,
            &options,
            &PermReport::LoadFailed {
                version: "v2".to_owned(),
                write_time: 1_700_000_200,
                load_method: "reload_command".to_owned(),
                failure_reason: "权限等级非法".to_owned(),
                summary: "权限加载失败".to_owned(),
            },
            1_700_000_300_000,
        )
        .unwrap();
        assert_eq!(failed.event_type, "perm.load_failed@v1");
        assert_eq!(failed.severity, "error");
        assert_eq!(
            failed.payload.get("version").and_then(Cbor::as_text),
            Some("v2")
        );
        assert_eq!(
            failed.payload.get("load_method").and_then(Cbor::as_text),
            Some("reload_command")
        );
        assert_eq!(
            failed.payload.get("failure_reason").and_then(Cbor::as_text),
            Some("权限等级非法")
        );
        assert!(failed.payload.get("effective_time").is_none());
    }

    #[test]
    fn heartbeat_payload_carries_status_fields_and_log_counters() {
        let snapshot = NodeStatusSnapshot {
            node_pid: 4321,
            server_running: true,
            server_pid: Some(999),
            players_online: 2,
            plugins_loaded: 1,
            plugins_installed: 3,
            version: "0.1.0".to_owned(),
        };
        let bytes = heartbeat_status_payload(&snapshot, 120, 7, 2, 1);
        let payload = Cbor::decode(&bytes).unwrap();
        assert_eq!(payload.get("node_pid").and_then(Cbor::as_u64), Some(4321));
        assert_eq!(payload.get("server_pid").and_then(Cbor::as_u64), Some(999));
        assert_eq!(
            payload.get("server_running").and_then(Cbor::as_bool),
            Some(true)
        );
        assert_eq!(
            payload.get("players_online").and_then(Cbor::as_u64),
            Some(2)
        );
        assert_eq!(
            payload.get("plugins_loaded").and_then(Cbor::as_u64),
            Some(1)
        );
        assert_eq!(
            payload.get("plugins_installed").and_then(Cbor::as_u64),
            Some(3)
        );
        assert_eq!(
            payload.get("version").and_then(Cbor::as_text),
            Some("0.1.0")
        );
        // 丢弃/过滤/错误累计计数随心跳上报。
        assert_eq!(payload.get("log_sent").and_then(Cbor::as_u64), Some(120));
        assert_eq!(payload.get("log_dropped").and_then(Cbor::as_u64), Some(7));
        assert_eq!(payload.get("log_filtered").and_then(Cbor::as_u64), Some(2));
        assert_eq!(payload.get("log_errors").and_then(Cbor::as_u64), Some(1));
    }

    #[test]
    fn normalize_trace_id_accepts_safe_ids_only() {
        assert_eq!(
            normalize_trace_id(Some("  trace-abc_1:x.y  ")),
            Some("trace-abc_1:x.y".to_owned())
        );
        assert_eq!(normalize_trace_id(None), None);
        assert_eq!(normalize_trace_id(Some("  ")), None);
        assert_eq!(normalize_trace_id(Some("has space")), None);
        assert_eq!(normalize_trace_id(Some("bad;id")), None);
        assert_eq!(normalize_trace_id(Some(&"a".repeat(65))), None);
        assert_eq!(
            normalize_trace_id(Some(&"a".repeat(64))),
            Some("a".repeat(64))
        );
    }

    #[test]
    fn node_resources_envelope_is_p2_with_mgr02_fields() {
        let options = test_options(LogReportOptions::default());
        let mut generator = UlidGenerator::new();
        let report = ResourceReport {
            sampled_at: 1_700_000_000,
            memory_rss_bytes: Some(64 * 1024 * 1024),
            handle_count: Some(512),
            disk_used_bytes: Some(3 * 1024 * 1024),
            log_report_queue_depth: 900,
            link_outbox_depth: 850,
            exceeded: vec!["log_report_queue_depth".to_owned()],
            summary: "节点资源超阈值：log_report_queue_depth=900（阈值 800）".to_owned(),
        };
        let envelope =
            node_resources_envelope(&mut generator, &options, &report, 1_700_000_000_123)
                .expect("envelope");
        assert_eq!(envelope.event_type, "node.resources@v1");
        assert_eq!(envelope.droppability, "P2", "资源快照为 P2 指标，可丢弃");
        assert_eq!(
            envelope.idempotency_key,
            format!("node.resources:{}", envelope.event_id)
        );
        assert_eq!(envelope.source.component.as_deref(), Some("node"));
        assert_eq!(
            envelope.payload.get("node_pid").and_then(Cbor::as_u64),
            Some(u64::from(std::process::id()))
        );
        assert_eq!(
            envelope
                .payload
                .get("memory_rss_bytes")
                .and_then(Cbor::as_u64),
            Some(64 * 1024 * 1024)
        );
        assert_eq!(
            envelope.payload.get("handle_count").and_then(Cbor::as_u64),
            Some(512)
        );
        assert_eq!(
            envelope
                .payload
                .get("disk_used_bytes")
                .and_then(Cbor::as_u64),
            Some(3 * 1024 * 1024)
        );
        assert_eq!(
            envelope
                .payload
                .get("log_report_queue_depth")
                .and_then(Cbor::as_u64),
            Some(900)
        );
        assert_eq!(
            envelope
                .payload
                .get("link_outbox_depth")
                .and_then(Cbor::as_u64),
            Some(850)
        );
        assert_eq!(
            envelope.payload.get("sampled_at").and_then(Cbor::as_u64),
            Some(1_700_000_000)
        );
        assert_eq!(
            envelope
                .payload
                .get("exceeded")
                .and_then(Cbor::as_array)
                .map(|items| items.len()),
            Some(1)
        );
        assert!(envelope
            .payload
            .get("summary")
            .and_then(Cbor::as_text)
            .unwrap_or("")
            .contains("节点资源超阈值"));

        // 平台不可采集的字段（None）省略，不写 null；超出列表为空也可构造（如仅诊断场景）。
        let minimal = ResourceReport {
            memory_rss_bytes: None,
            handle_count: None,
            disk_used_bytes: None,
            exceeded: Vec::new(),
            ..report
        };
        let envelope =
            node_resources_envelope(&mut generator, &options, &minimal, 1_700_000_001_000)
                .expect("minimal envelope");
        assert!(envelope.payload.get("memory_rss_bytes").is_none());
        assert!(envelope.payload.get("handle_count").is_none());
        assert!(envelope.payload.get("disk_used_bytes").is_none());
        assert!(envelope.payload.get("log_report_queue_depth").is_some());
    }
}
