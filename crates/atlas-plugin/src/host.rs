//! 插件宿主生命周期：发现、加载/卸载/重载/启用/禁用、依赖顺序、失败记录（FR-PLG-02/04/05/06/07/11/12 的宿主侧）。
//!
//! - 插件来源：`plugin_directories` 下的 `*.atlas`（启用）/`*.atlas.disabled`（禁用）单文件，以及
//!   含 `manifest.yml` 的开发形态目录（`<name>.disabled` 为禁用态）；其他文件/目录（如 Python 插件）忽略；
//! - 执行器由 [`PluginRuntime`] 注入：测试用替身，CLI 当前用 [`StubRuntime`]（只登记组件、不执行 WASM，
//!   真正的 wasmtime 宿主待 S0 第 3 条线）；宿主负责生命周期与依赖不变量；
//! - 不变量：任何已加载插件的依赖都必须已加载且版本满足。`unload`/`disable` 在存在已加载依赖者时拒绝；
//!   `reload` 会按依赖闭包先卸载再按顺序重载；`reloadall`/`reload`（`reload plugin`）对启用集合做对账；
//! - 失败（发现/manifest/依赖/执行器/事件回调）记入 [`PluginHost::failures`]（可查询），不静默吞掉；
//! - 事件分发 `dispatch_event` 逐个调用已加载插件，单个插件失败只记录并继续（FR-PLG-06/07 的宿主边界）；
//! - 禁用/启用通过文件重命名实现（`.atlas` ↔ `.atlas.disabled`，目录 `<name>` ↔ `<name>.disabled`）。

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use atlas_core::config::ConfigValue;
use atlas_core::event::{events, Event, EventPayload};
use atlas_core::permission::{PermissionFile, PermissionLevel};
use atlas_core::plugin::{
    PluginCommandInfo, PluginControl, PluginControlOutcome, PluginEmittedEvent,
    PluginPermissionUpdate, PluginServerWrite,
};

use crate::command_args::{self, ArgSpec};
use crate::manifest::{PluginError, PluginManifest, MANIFEST_FILE_NAME};
use crate::package::AtlasPackage;
use crate::resolve::resolve_load_order;
use crate::signature::{self, SignaturePolicy, TrustStore};

/// 插件执行器接口（WASM 宿主、Python 兼容层或测试替身；宿主不关心实现形态，FR-HOST-01）。
///
/// 执行器运行统计（FR-OPS-06 指标导出用；不含宿主内部细节）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeStats {
    pub loads: u64,
    pub unloads: u64,
    pub events_ok: u64,
    pub events_failed: u64,
    pub commands_ok: u64,
    pub commands_failed: u64,
    pub traps: u64,
    pub rebuilds: u64,
    /// 事件回调累计耗时（微秒）。
    pub event_time_us: u64,
    /// 命令回调累计耗时（微秒）。
    pub command_time_us: u64,
}

/// 要求 `Send`：宿主可经 `SharedPluginHost`（互斥锁）在控制循环与事件总线监听器之间共享。
pub trait PluginRuntime: Send {
    /// 运行统计快照（FR-OPS-06 指标导出用）；默认全零。
    fn runtime_stats(&self) -> RuntimeStats {
        RuntimeStats::default()
    }
    /// 加载一个插件实例（manifest + 组件字节）。
    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError>;
    /// 卸载一个插件实例。
    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError>;
    /// 向插件分发一条事件；返回错误表示该插件回调失败（由宿主记录并隔离）。
    fn on_event(&mut self, plugin_id: &str, event: &Event) -> Result<(), PluginError>;
    /// 取走执行器收集的插件日志（`atlas.log`）；默认空实现（无日志能力的执行器可忽略）。
    fn take_logs(&mut self) -> Vec<PluginLogLine> {
        Vec::new()
    }
    /// 取走执行器报告的插件命令注册（`atlas.register_command`）；默认空实现。
    fn take_command_registrations(&mut self) -> Vec<CommandRegistration> {
        Vec::new()
    }
    /// 取走执行器报告的事件订阅快照（`atlas.subscribe`）；默认空实现（不限制，接收全部事件）。
    fn take_subscriptions(&mut self) -> Vec<SubscriptionUpdate> {
        Vec::new()
    }
    /// 取走执行器报告的插件命令参数规格（`atlas.set_command_args`）；默认空实现。
    fn take_command_args(&mut self) -> Vec<CommandArgsUpdate> {
        Vec::new()
    }
    /// 设置插件配置存储根目录（宿主的 `config/`）；插件配置落 `<root>/<plugin_id>/config.yml`。
    /// 默认忽略（无配置能力的执行器可忽略）。
    fn set_config_dir(&mut self, dir: PathBuf) {
        let _ = dir;
    }
    /// 设置插件私有 KV 存储根目录（宿主的 `data/`）；存储落 `<root>/<plugin_id>/store.json`。
    /// 默认忽略（无数据存储能力的执行器可忽略）。
    fn set_data_dir(&mut self, dir: PathBuf) {
        let _ = dir;
    }
    /// 设置 HTTP 允许主机列表（`atlas.http_request`；小写，`*` 表示任意主机）；默认空（全部拒绝）。
    fn set_http_allowed_hosts(&mut self, hosts: Vec<String>) {
        let _ = hosts;
    }
    /// 设置沙箱外文件允许访问的根目录（`atlas.file_*_external`）；默认空（全部拒绝）。
    fn set_file_allowed_roots(&mut self, roots: Vec<PathBuf>) {
        let _ = roots;
    }
    /// 取走执行器收集的能力违规（插件调用了 manifest 未声明的能力；FR-PLG-11）；默认空实现。
    fn take_violations(&mut self) -> Vec<CapabilityViolation> {
        Vec::new()
    }
    /// 更新插件可见的权限快照（`atlas.permission_level` 查询用）；默认忽略。
    fn set_permissions(&mut self, permissions: &PermissionFile) {
        let _ = permissions;
    }
    /// 更新插件可见的节点运行时快照（`atlas.server_status` / `atlas.online_players` 查询用）；默认忽略。
    fn set_runtime_snapshot(&mut self, snapshot: &RuntimeSnapshot) {
        let _ = snapshot;
    }
    /// 执行一条插件命令（`atlas_on_command`）；默认表示执行器不支持插件命令。
    fn on_command(
        &mut self,
        plugin_id: &str,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Result<Vec<String>, PluginError> {
        let _ = (plugin_id, name, args, source_level, source);
        Err(PluginError::Io("执行器不支持插件命令".to_owned()))
    }
    /// 动态命令补全（可选导出 `atlas_on_complete(name, args_prefix) -> i32`，候选经 `reply` 返回）；
    /// 未导出时返回 `Ok(None)`（宿主回退静态 spec 候选）。
    fn on_complete(
        &mut self,
        plugin_id: &str,
        trigger: &str,
        args_prefix: &str,
    ) -> Result<Option<Vec<String>>, PluginError> {
        let _ = (plugin_id, trigger, args_prefix);
        Ok(None)
    }
    /// 定时任务回调（可选导出 `atlas_on_timer(task_id, payload) -> i32`）。
    fn on_timer(
        &mut self,
        plugin_id: &str,
        task_id: i32,
        payload: &str,
    ) -> Result<(), PluginError> {
        let _ = (plugin_id, task_id, payload);
        Err(PluginError::Io("执行器不支持定时任务".to_owned()))
    }
    /// 阻塞型事件裁决（可选导出 `atlas_on_gate(name, context) -> i32`：0=放行、1=拒绝、2=弃权）；
    /// 未导出时返回 `Ok(None)`。
    fn on_gate(
        &mut self,
        plugin_id: &str,
        event: &str,
        context: &str,
    ) -> Result<Option<i32>, PluginError> {
        let _ = (plugin_id, event, context);
        Ok(None)
    }
    /// 取走执行器排队的 `atlas.server_write` 命令；默认空实现。
    fn take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        Vec::new()
    }
    /// 取走执行器排队的 `atlas.permission_set` 修改；默认空实现。
    fn take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        Vec::new()
    }
    /// 取走执行器排队的 `atlas.schedule` 定时任务；默认空实现。
    fn take_scheduled_tasks(&mut self) -> Vec<ScheduledTask> {
        Vec::new()
    }
    /// 取走执行器排队的 `atlas.cancel` 定时任务取消；默认空实现。
    fn take_cancelled_tasks(&mut self) -> Vec<CancelledTask> {
        Vec::new()
    }
    /// 取走执行器记录的事件取消 `(plugin_id, event_name)`（`atlas.event_cancel`）；默认空实现。
    fn take_cancelled_events(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// 取走执行器排队的自定义事件注册（`atlas.register_event`）；默认空实现。
    fn take_custom_event_registrations(&mut self) -> Vec<CustomEventRegistration> {
        Vec::new()
    }
    /// 取走执行器排队的自定义事件派发（`atlas.emit_event`）；默认空实现。
    fn take_emitted_events(&mut self) -> Vec<EmittedEvent> {
        Vec::new()
    }
    /// 取走执行器排队的 CBOR 自定义事件 `(plugin_id, name, bytes)`（`atlas.emit_event_cbor`）；默认空实现。
    fn take_emitted_cbor_events(&mut self) -> Vec<(String, String, Vec<u8>)> {
        Vec::new()
    }
    /// 取走执行器排队的 RPC 方法导出 `(plugin_id, method)`（`atlas.rpc_export`）；默认空实现。
    fn take_rpc_exports(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// 取走执行器排队的 RPC 调用 `(caller_id, target, method, payload)`（`atlas.call_plugin`）；默认空实现。
    fn take_rpc_calls(&mut self) -> Vec<(String, String, String, String)> {
        Vec::new()
    }
    /// 调用目标插件的 `atlas_on_rpc` 并返回回复文本；默认不支持。
    fn on_rpc(
        &mut self,
        plugin_id: &str,
        method: &str,
        payload: &str,
    ) -> Result<String, PluginError> {
        let _ = (plugin_id, method, payload);
        Err(PluginError::Io("当前执行器不支持插件 RPC".to_owned()))
    }
    /// 取走排队的后台 HTTP 请求 `(plugin_id, method, url, headers, body)`；默认空实现。
    fn take_async_http_requests(&mut self) -> Vec<(String, String, String, String, Vec<u8>)> {
        Vec::new()
    }
    /// 启动/轮询后台任务，返回已完成的 `(caller_id, payload_json)`（`atlas.http_response`）；默认空实现。
    fn service_async(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// 执行器报告的插件命令注册（`atlas.register_command*`；由宿主校验 manifest 权限、前缀/名称与
/// 保留命名空间后按完整触发词登记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRegistration {
    pub plugin_id: String,
    /// 前缀（非空、无空白；如 `!!`、`@`、`@@`）。
    pub prefix: String,
    /// 命令名部分（小写 `[a-z][a-z0-9_]*`）。
    pub name: String,
    pub description: String,
    pub level: u8,
}

/// 执行器报告的事件订阅快照（`atlas.subscribe`；`patterns` 为空表示未限制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionUpdate {
    pub plugin_id: String,
    pub patterns: Vec<String>,
}

/// 执行器报告的插件命令参数规格（`atlas.set_command_args*`；宿主按完整触发词 `prefix + name`
/// 归属校验并解析后挂到命令上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandArgsUpdate {
    pub plugin_id: String,
    pub prefix: String,
    pub name: String,
    pub spec: String,
}

/// 执行器报告的能力违规：插件调用了 manifest 未声明的能力（FR-PLG-11）。
///
/// 执行器上报的自定义事件注册（`atlas.register_event`；宿主校验后登记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEventRegistration {
    pub plugin_id: String,
    pub name: String,
}

/// 执行器上报的自定义事件派发（`atlas.emit_event`；宿主校验已注册后交控制循环经事件总线派发）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedEvent {
    pub plugin_id: String,
    pub name: String,
    pub payload: String,
}

/// 执行器报告的定时任务（`atlas.schedule`；宿主按到达时间触发 `atlas_on_timer`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTask {
    pub plugin_id: String,
    pub task_id: i32,
    pub delay_ms: i64,
    pub payload: String,
    /// `true` = 周期任务（`atlas.schedule_every`；按 `delay_ms` 间隔重复）；`false` = 一次性。
    pub repeat: bool,
}

/// 插件可见的节点运行时快照（`atlas.server_status` / `atlas.online_players`；由控制循环每轮同步）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    pub server_running: bool,
    pub server_pid: Option<u32>,
    /// 在线玩家名（排序后输出；空表示无人在线/未知）。
    pub online_players: Vec<String>,
    /// 玩家名（小写）→ UUID（来自服务端 `usercache.json`；供 `atlas.player_info`）。
    pub player_uuids: BTreeMap<String, String>,
}

/// 执行器报告的定时任务取消（`atlas.cancel`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelledTask {
    pub plugin_id: String,
    pub task_id: i32,
}

/// 调用本身返回权限拒绝码，宿主记入 `failures`（`stage="permission"`）并可经
/// `node.error@v1`（`NP.node.plugin_permission_denied`）上报。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityViolation {
    pub plugin_id: String,
    /// manifest 权限名（如 `config.read`、`config.write`）。
    pub capability: &'static str,
    /// 被拒绝的 host API 名（如 `config_get`、`config_set`）。
    pub api: &'static str,
}

/// 保留命名空间（插件命令不得使用）：
/// - `!!atlas*`：内置命名空间（含 `!!atlas`、`!!atlasfoo` 等易混淆触发词；内置只认 `!!atlas <子命令>`）；
/// - 旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`、`!!mcdr*` 等）：已停用，不再有效，也不允许插件占用；
/// - 精确 `!!help`：内置帮助命令（不要求 admin）。
///
/// 其余内置顶层名（`status`、`reload`、`permission`、`plugin`、`server` 等）在 `!!` 前缀下**不再保留**：
/// 内置命令只认 `!!atlas <子命令>`，插件可用 `prefix="!!"` 注册 `!!status` 等而不与内置冲突
/// （最小破坏原则；见 docs/USAGE.md 迁移说明）。
const RESERVED_ATLAS_PREFIX: &str = "!!atlas";
/// 小写形式；与 `trigger.to_ascii_lowercase()` 比较（旧根 `!!MCDR` 不分大小写保留）。
const RESERVED_MCDR_PREFIX: &str = "!!mcdr";
const RESERVED_HELP_TRIGGER: &str = "!!help";
/// 前缀长度上限（字节；前缀至少 1 字节）。
const MAX_COMMAND_PREFIX_LEN: usize = 16;
/// 完整触发词长度上限（字节；`prefix + name`）。
const MAX_COMMAND_TRIGGER_LEN: usize = 64;

/// 订阅模式匹配：`*`、`prefix.*`、精确事件名。
fn subscription_matches(patterns: &[String], event_name: &str) -> bool {
    patterns.iter().any(|pattern| {
        if pattern == "*" {
            return true;
        }
        if let Some(prefix) = pattern.strip_suffix('*') {
            return event_name.starts_with(prefix);
        }
        pattern == event_name
    })
}

/// 校验命令名部分：1–32 字节、首字符小写字母、其余仅 `[a-z0-9_]`（不含保留字校验）。
fn validate_command_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err(format!("命令名 `{name}` 长度必须为 1–32"));
    }
    let mut bytes = name.bytes();
    let first = bytes.next().expect("non-empty");
    if !first.is_ascii_lowercase() {
        return Err(format!("命令名 `{name}` 必须以小写字母开头"));
    }
    if let Some(bad) = bytes.find(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_'))
    {
        return Err(format!(
            "命令名 `{name}` 含非法字符 `{}`（仅允许小写字母、数字与下划线）",
            bad as char
        ));
    }
    Ok(())
}

/// 校验前缀：1–16 字节、非空、无空白/控制字符（允许任意其它字符，如 `!!`、`@`、`@@`、`#`）。
fn validate_command_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() || prefix.len() > MAX_COMMAND_PREFIX_LEN {
        return Err(format!(
            "前缀 `{prefix}` 长度必须为 1–{MAX_COMMAND_PREFIX_LEN} 字节"
        ));
    }
    if let Some(bad) = prefix
        .chars()
        .find(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!(
            "前缀 `{prefix}` 不得含空白或控制字符（发现 `{bad:?}`）"
        ));
    }
    Ok(())
}

/// 校验 `prefix + name` 组成的完整触发词：前缀/名称合法、长度上限、保留命名空间。
fn validate_command_identity(prefix: &str, name: &str) -> Result<(), String> {
    validate_command_prefix(prefix)?;
    validate_command_name(name)?;
    let trigger = format!("{prefix}{name}");
    if trigger.len() > MAX_COMMAND_TRIGGER_LEN {
        return Err(format!(
            "完整触发词 `{trigger}` 过长（{} 字节，上限 {MAX_COMMAND_TRIGGER_LEN}）",
            trigger.len()
        ));
    }
    if trigger.starts_with(RESERVED_ATLAS_PREFIX) {
        return Err(format!(
            "完整触发词 `{trigger}` 属于内置 `{RESERVED_ATLAS_PREFIX}` 命名空间（插件命令不得挂在 `!!atlas` 下）"
        ));
    }
    if trigger
        .to_ascii_lowercase()
        .starts_with(RESERVED_MCDR_PREFIX)
    {
        return Err(format!(
            "完整触发词 `{trigger}` 属于已停用的旧根 `!!MCDR` 保留命名空间（不分大小写）"
        ));
    }
    if trigger == RESERVED_HELP_TRIGGER {
        return Err(format!(
            "`{RESERVED_HELP_TRIGGER}` 为内置保留命令（不要求 admin），插件命令不得使用"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PluginCommand {
    plugin_id: String,
    /// 前缀（`prefix + name` = 命令表键/完整触发词）。
    prefix: String,
    /// 命令名部分（完整触发词 = `prefix + name`）。
    name: String,
    description: String,
    level: u8,
    /// 参数规格（`atlas.set_command_args*`；`None` = 未声明，不校验参数数量/无补全）。
    spec: Option<Vec<ArgSpec>>,
}

/// 占位执行器：只记录已加载组件，不执行任何插件代码（wasmtime 宿主接入前使用）。
#[derive(Debug, Default)]
pub struct StubRuntime {
    components: BTreeMap<String, Vec<u8>>,
}

impl StubRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn loaded_ids(&self) -> Vec<&str> {
        self.components.keys().map(String::as_str).collect()
    }

    pub fn component(&self, plugin_id: &str) -> Option<&[u8]> {
        self.components.get(plugin_id).map(Vec::as_slice)
    }
}

impl PluginRuntime for StubRuntime {
    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError> {
        if component.is_empty() {
            return Err(PluginError::Package("插件组件载荷为空".to_owned()));
        }
        self.components
            .insert(manifest.id.clone(), component.to_vec());
        Ok(())
    }

    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        self.components.remove(plugin_id);
        Ok(())
    }

    fn on_event(&mut self, _plugin_id: &str, _event: &Event) -> Result<(), PluginError> {
        Ok(())
    }
}

/// 一条插件日志（`atlas.log` 导入函数产生；由宿主收集，供控制台输出与后续日志上报）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLogLine {
    pub plugin_id: String,
    /// 日志级别（原型 ABI v1：0=info，1=warn，2=error）。
    pub level: i32,
    pub message: String,
}

/// 插件失败策略（FR-PLG-15：超阈禁用插件；`max_consecutive_failures == 0` 表示不自动禁用）。
///
/// - `max_consecutive_failures`：事件回调失败/panic 连续达到该次数即自动禁用（成功回调/重新加载清零）；
/// - `window_ms`：时间窗（毫秒）；>0 时若距上次失败超过该窗口，连续失败计数先重置再计入本次
///   （默认 0 = 不启用时间窗，纯连续计数）；
/// - `backoff_ms`：自动禁用后的退避期（毫秒）；>0 时在退避期内拒绝重新加载该插件
///   （`load`/`reload`/`reloadall` 等），到期后自动解除（默认 0 = 不启用退避）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailurePolicy {
    pub max_consecutive_failures: usize,
    pub window_ms: u64,
    pub backoff_ms: u64,
}

impl Default for FailurePolicy {
    fn default() -> Self {
        Self {
            max_consecutive_failures: 3,
            window_ms: 0,
            backoff_ms: 0,
        }
    }
}

/// 一条插件失败记录（发现、依赖、执行器加载/卸载、事件回调、自动禁用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFailure {
    pub plugin_id: String,
    /// 失败阶段：`discover` / `resolve` / `load` / `unload` / `reload` / `enable` / `event`。
    pub stage: &'static str,
    pub message: String,
}

/// 结构化插件摘要（供查询反馈 `query.request@v1 kind=plugins` 与状态上报使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSummary {
    pub id: String,
    pub version: String,
    pub state: PluginState,
    pub file_name: String,
    pub enabled: bool,
    /// manifest 错误或加载异常时的可读说明。
    pub error: Option<String>,
}

/// 已安装插件的状态（供 `plugin list` / `info` 展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginState {
    Loaded,
    Disabled,
    NotLoaded,
    ManifestError,
}

impl PluginState {
    pub fn label(self) -> &'static str {
        match self {
            PluginState::Loaded => "已加载",
            PluginState::Disabled => "已禁用",
            PluginState::NotLoaded => "未加载",
            PluginState::ManifestError => "manifest 错误",
        }
    }
}

#[derive(Debug, Clone)]
struct InstalledEntry {
    file_name: String,
    path: PathBuf,
    enabled: bool,
    package: Option<AtlasPackage>,
    manifest_error: Option<String>,
    fingerprint: u64,
}

impl InstalledEntry {
    fn plugin_id(&self) -> Option<&str> {
        self.package.as_ref().map(|p| p.manifest.id.as_str())
    }
}

#[derive(Debug, Clone)]
struct LoadedPlugin {
    id: String,
    file_name: String,
    fingerprint: u64,
    manifest: PluginManifest,
    /// 本次加载后成功分发的事件数（供 `plugin info` 诊断；重载后清零）。
    events_delivered: usize,
    /// 连续事件失败次数（成功回调清零；达到 [`FailurePolicy::max_consecutive_failures`] 自动卸载）。
    consecutive_failures: usize,
    /// 最近一次事件失败时的宿主时钟（毫秒；用于 [`FailurePolicy::window_ms`] 时间窗）。
    last_failure_ms: Option<u64>,
    /// 签名策略 `warn` 下的加载告警（`plugin info`/加载消息可见）。
    signature_warning: Option<String>,
    /// 事件订阅模式（`atlas.subscribe`；`None` = 未限制，接收全部事件）。
    subscriptions: Option<Vec<String>>,
}

fn format_failure(failure: &PluginFailure) -> String {
    format!(
        "插件 `{}` [{}] {}",
        failure.plugin_id, failure.stage, failure.message
    )
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn fingerprint(package: &AtlasPackage) -> u64 {
    let mut bytes = package.manifest.to_yaml().into_bytes();
    bytes.extend_from_slice(&package.payload);
    fnv1a(&bytes)
}

fn scan(plugin_dirs: &[PathBuf]) -> Vec<InstalledEntry> {
    let mut entries = Vec::new();
    for dir in plugin_dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = read_dir
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let enabled = !name.ends_with(".disabled");
            if path.is_dir() {
                // 只有含 manifest 的目录或 `.disabled` 目录才算原生插件（Python 插件目录等忽略）。
                if !path.join(MANIFEST_FILE_NAME).is_file() && !name.ends_with(".disabled") {
                    continue;
                }
            } else if !(name.ends_with(".atlas") || name.ends_with(".atlas.disabled")) {
                continue;
            }
            let (package, manifest_error, fingerprint_value) = match AtlasPackage::load(&path) {
                Ok(package) => {
                    let fp = fingerprint(&package);
                    (Some(package), None, fp)
                }
                Err(error) => (None, Some(error.to_string()), 0),
            };
            entries.push(InstalledEntry {
                file_name: name.to_owned(),
                path,
                enabled,
                package,
                manifest_error,
                fingerprint: fingerprint_value,
            });
        }
    }
    entries
}

/// 失败记录持久化上限（保留最近 N 条；历史记录加载后计入 `historical_failure_count`）。
const MAX_PERSISTED_FAILURES: usize = 200;
/// 单插件待触发定时任务上限（`atlas.schedule`）。
const MAX_PENDING_TIMERS_PER_PLUGIN: usize = 64;
/// 自定义事件名上限（进程内，`atlas.register_event`）。
const MAX_CUSTOM_EVENTS: usize = 256;

/// 生成 `atlas.permission_changed` 载荷 JSON：
/// `{"default_level":"user","default_changed":false,"players":[{"name":"Alice","level":"admin"}]}`
/// （`players` 为生效等级发生变化的玩家，按名排序；`default_changed` 表示默认等级变化）。
fn permission_change_payload(old: &PermissionFile, new: &PermissionFile) -> String {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for level in PermissionLevel::ALL {
        names.extend(old.list(level).iter().cloned());
        names.extend(new.list(level).iter().cloned());
    }
    let players = names
        .into_iter()
        .filter_map(|name| {
            let before = old.effective_level(&name);
            let after = new.effective_level(&name);
            (before != after).then(|| {
                ConfigValue::Map(vec![
                    ("name".to_owned(), ConfigValue::Str(name)),
                    (
                        "level".to_owned(),
                        ConfigValue::Str(after.name().to_owned()),
                    ),
                ])
            })
        })
        .collect();
    let value = ConfigValue::Map(vec![
        (
            "default_level".to_owned(),
            ConfigValue::Str(new.default_level.name().to_owned()),
        ),
        (
            "default_changed".to_owned(),
            ConfigValue::Bool(old.default_level != new.default_level),
        ),
        ("players".to_owned(), ConfigValue::List(players)),
    ]);
    crate::json::to_json(&value)
}

/// 转义 JSON 字符串内容（不含首尾引号）。
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            other => out.push(other),
        }
    }
    out
}

/// RPC 方法名校验：1–64 字节 `[A-Za-z0-9_.:-]`。
fn validate_rpc_method_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
}

/// 校验自定义事件名（`atlas.register_event` / `emit_event`）：1–64 字节 `[A-Za-z0-9_.:-]`；
/// 不得为内置 `mcdr.*` 事件，也不得使用保留前缀 `mcdr.` / `atlas.`。
fn validate_custom_event_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("名称长度必须为 1–64 字节".to_owned());
    }
    if let Some(bad) = name
        .chars()
        .find(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':')))
    {
        return Err(format!(
            "含非法字符 `{bad}`（仅允许字母、数字与 `_ - . :`）"
        ));
    }
    if events::is_builtin(name) {
        return Err("不得与内置 `mcdr.*` 事件同名".to_owned());
    }
    if name.starts_with("mcdr.") || name.starts_with("atlas.") {
        return Err("不得使用保留前缀 `mcdr.` / `atlas.`".to_owned());
    }
    Ok(())
}

/// 当前 Unix 毫秒（`atlas.now_ms` 与定时任务时钟）。
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 宿主内的待触发定时任务（`atlas.schedule` → `atlas_on_timer`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginTimer {
    plugin_id: String,
    task_id: i32,
    due_ms: u64,
    payload: String,
    /// `Some(interval_ms)` = 周期任务（触发后按间隔重新排期）。
    repeat_ms: Option<u64>,
}

fn escape_failure_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_failure_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn failure_to_line(failure: &PluginFailure) -> String {
    format!(
        "{}\t{}\t{}",
        escape_failure_field(&failure.stage),
        escape_failure_field(&failure.plugin_id),
        escape_failure_field(&failure.message)
    )
}

fn failure_from_line(line: &str) -> Option<PluginFailure> {
    let mut parts = line.splitn(3, '\t');
    let stage = parts.next()?;
    let plugin_id = parts.next()?;
    let message = parts.next()?;
    Some(PluginFailure {
        plugin_id: unescape_failure_field(plugin_id),
        stage: Box::leak(unescape_failure_field(stage).into_boxed_str()),
        message: unescape_failure_field(message),
    })
}

/// 插件宿主（注册表 + 生命周期）。
pub struct PluginHost {
    plugin_dirs: Vec<PathBuf>,
    runtime: Box<dyn PluginRuntime>,
    installed: Vec<InstalledEntry>,
    loaded: Vec<LoadedPlugin>,
    failures: Vec<PluginFailure>,
    failure_policy: FailurePolicy,
    signature_policy: SignaturePolicy,
    trust_store: TrustStore,
    logs: Vec<PluginLogLine>,
    commands: BTreeMap<String, PluginCommand>,
    /// 失败记录持久化文件（`with_failure_store`；`None` = 仅内存）。
    failure_store: Option<PathBuf>,
    /// 启动时从持久化文件加载的历史失败条数（CLI 据此避免重启后重复上报历史失败）。
    historical_failures: usize,
    /// 累计产生的失败序号（历史加载也算已产生）。`failures` 是有界窗口，
    /// 调用方用该序号增量消费，避免窗口滚动后按长度去重而漏报或重复上报。
    failure_sequence: u64,
    /// 待触发定时任务（`atlas.schedule`）。
    timers: Vec<PluginTimer>,
    /// 已注册的自定义事件名（`atlas.register_event`；进程内有效）。
    custom_events: BTreeSet<String>,
    /// 当前已生效的权限文件快照（用于检测变更并生成 `atlas.permission_changed`）。
    permission_snapshot: Option<PermissionFile>,
    /// HTTP 允许主机列表（小写；`atlas.http_request`）。
    http_allowed_hosts: Vec<String>,
    /// 沙箱外文件允许访问的根目录（`atlas.file_*_external`；默认空=全部拒绝）。
    file_allowed_roots: Vec<PathBuf>,
    /// 已导出的 RPC 方法（插件 ID → 方法名集合；`atlas.rpc_export`）。
    rpc_methods: BTreeMap<String, BTreeSet<String>>,
    /// 下一个 RPC 请求 ID（`atlas.rpc_reply` 的 `id`）。
    next_rpc_id: u64,
    /// 待控制循环派发的权限变更事件载荷（JSON 文本）。
    pending_permission_events: Vec<String>,
    /// 自动禁用插件的退避截止时间（插件 ID → 截止宿主毫秒；[`FailurePolicy::backoff_ms`]）。
    auto_disabled_until: BTreeMap<String, u64>,
    /// 被插件取消的后续事件分发记录（`atlas.event_cancel`；待控制循环取走）。
    cancelled_events: Vec<(String, String)>,
    /// 最近一次已知时钟（毫秒；`poll_timers` 更新，用于计算 `atlas.schedule` 到期时间）。
    now_ms: u64,
}

impl PluginHost {
    pub fn new(plugin_dirs: Vec<PathBuf>, runtime: Box<dyn PluginRuntime>) -> Self {
        Self {
            plugin_dirs,
            runtime,
            installed: Vec::new(),
            loaded: Vec::new(),
            failures: Vec::new(),
            failure_policy: FailurePolicy::default(),
            signature_policy: SignaturePolicy::default(),
            trust_store: TrustStore::default(),
            logs: Vec::new(),
            commands: BTreeMap::new(),
            failure_store: None,
            historical_failures: 0,
            failure_sequence: 0,
            timers: Vec::new(),
            custom_events: BTreeSet::new(),
            permission_snapshot: None,
            http_allowed_hosts: Vec::new(),
            file_allowed_roots: Vec::new(),
            rpc_methods: BTreeMap::new(),
            next_rpc_id: 0,
            pending_permission_events: Vec::new(),
            auto_disabled_until: BTreeMap::new(),
            cancelled_events: Vec::new(),
            now_ms: unix_now_ms(),
        }
    }

    /// 设置签名校验策略与信任根/吊销列表（默认 `warn` + 空信任根；`off` 不校验）。
    pub fn with_signature_policy(
        mut self,
        policy: SignaturePolicy,
        trust_store: TrustStore,
    ) -> Self {
        self.signature_policy = policy;
        self.trust_store = trust_store;
        self
    }

    /// 设置插件配置存储根目录（宿主的 `config/`；插件配置落 `<root>/<plugin_id>/config.yml`）。
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime.set_config_dir(dir.into());
        self
    }

    /// 运行时更新插件配置存储根目录（已有实例同步更新路径）。
    pub fn set_config_dir(&mut self, dir: impl Into<PathBuf>) {
        self.runtime.set_config_dir(dir.into());
    }

    /// 设置插件私有 KV 存储根目录（宿主的 `data/`；存储落 `<root>/<plugin_id>/store.json`）。
    pub fn with_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime.set_data_dir(dir.into());
        self
    }

    /// 运行时更新插件私有 KV 存储根目录（已有实例同步更新路径）。
    pub fn set_data_dir(&mut self, dir: impl Into<PathBuf>) {
        self.runtime.set_data_dir(dir.into());
    }

    /// 设置 HTTP 允许主机列表（小写；`*` 表示任意主机；空 = 全部拒绝）。
    pub fn with_http_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.http_allowed_hosts = hosts.iter().map(|host| host.to_ascii_lowercase()).collect();
        self.runtime
            .set_http_allowed_hosts(self.http_allowed_hosts.clone());
        self
    }

    /// 运行时更新 HTTP 允许主机列表。
    pub fn set_http_allowed_hosts(&mut self, hosts: Vec<String>) {
        self.http_allowed_hosts = hosts.iter().map(|host| host.to_ascii_lowercase()).collect();
        self.runtime
            .set_http_allowed_hosts(self.http_allowed_hosts.clone());
    }

    /// 设置沙箱外文件允许访问的根目录（`atlas.file_*_external`；空 = 全部拒绝；路径按规范路径匹配）。
    pub fn with_file_allowed_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.file_allowed_roots = roots;
        self.runtime
            .set_file_allowed_roots(self.file_allowed_roots.clone());
        self
    }

    /// 运行时更新沙箱外文件允许访问的根目录。
    pub fn set_file_allowed_roots(&mut self, roots: Vec<PathBuf>) {
        self.file_allowed_roots = roots;
        self.runtime
            .set_file_allowed_roots(self.file_allowed_roots.clone());
    }

    /// 启用失败记录持久化（文件为每行 `stage\tplugin_id\tmessage` 的文本；启动时加载历史记录，
    /// 之后每次记录失败即原子写回，最多保留最近 200 条）。
    ///
    /// 历史记录计入 [`Self::failures`]（`!!help`/`plugin info` 可见），但可通过
    /// [`Self::historical_failure_count`] 区分，避免控制循环重启后把旧失败当作新失败重复上报。
    pub fn with_failure_store(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut loaded: Vec<PluginFailure> =
                text.lines().filter_map(failure_from_line).collect();
            let excess = loaded.len().saturating_sub(MAX_PERSISTED_FAILURES);
            if excess > 0 {
                loaded.drain(..excess);
            }
            self.historical_failures = loaded.len();
            self.failure_sequence = loaded.len() as u64;
            self.failures = loaded;
        }
        self.failure_store = Some(path);
        self
    }

    /// 启动时加载的历史失败条数（`with_failure_store` 之前记录的不含在内）。
    pub fn historical_failure_count(&self) -> usize {
        self.historical_failures
    }

    /// 当前累计已产生的失败序号。调用方保存该值并传给
    /// [`Self::event_failure_lines_since`] / [`Self::failures_since`] 做增量消费。
    pub fn failure_sequence(&self) -> u64 {
        self.failure_sequence
    }

    /// 最近窗口内、严格晚于 `cursor` 序号的失败记录（从旧到新）。
    pub fn failures_since(&self, cursor: u64) -> Vec<PluginFailure> {
        let oldest = self
            .failure_sequence
            .saturating_sub(self.failures.len() as u64);
        self.failures
            .iter()
            .skip(cursor.saturating_sub(oldest) as usize)
            .cloned()
            .collect()
    }

    /// 最近一次已知时钟（毫秒）；`atlas.schedule` 的相对延迟以此为基准，测试可据此推算轮询时间。
    pub fn clock_ms(&self) -> u64 {
        self.now_ms
    }

    fn save_failures(&self) {
        let Some(path) = &self.failure_store else {
            return;
        };
        let start = self.failures.len().saturating_sub(MAX_PERSISTED_FAILURES);
        let mut text = String::new();
        for failure in &self.failures[start..] {
            text.push_str(&failure_to_line(failure));
            text.push('\n');
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("log.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    fn push_failure(&mut self, failure: PluginFailure) {
        if self.failures.len() >= MAX_PERSISTED_FAILURES {
            let excess = self.failures.len() + 1 - MAX_PERSISTED_FAILURES;
            self.failures.drain(..excess);
        }
        self.failures.push(failure);
        self.failure_sequence = self.failure_sequence.saturating_add(1);
        self.save_failures();
    }

    /// 设置插件可见的权限快照（`atlas.permission_level` 查询用；CLI 在权限变化后同步）。
    /// 初始快照不产生 `atlas.permission_changed` 事件。
    pub fn with_permissions(mut self, permissions: PermissionFile) -> Self {
        self.prime_permissions(&permissions);
        self
    }

    /// 初始设置权限快照（不产生权限变更事件；启动/`with_permissions` 用）。
    pub fn prime_permissions(&mut self, permissions: &PermissionFile) {
        self.permission_snapshot = Some(permissions.clone());
        self.runtime.set_permissions(permissions);
    }

    /// 运行时更新插件可见的权限快照；生效内容变化时排队一条 `atlas.permission_changed` 事件
    /// （由控制循环经事件总线派发；`plugin_take_permission_events` 取走）。
    pub fn set_permissions(&mut self, permissions: &PermissionFile) {
        let old = self.permission_snapshot.clone();
        self.permission_snapshot = Some(permissions.clone());
        self.runtime.set_permissions(permissions);
        if let Some(old) = old {
            if &old != permissions {
                self.pending_permission_events
                    .push(permission_change_payload(&old, permissions));
            }
        }
    }

    /// 取走待派发的 `atlas.permission_changed` 事件载荷（JSON 文本）。
    pub fn take_permission_events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_permission_events)
    }

    /// 运行时更新插件可见的节点运行时快照（`atlas.server_status` / `atlas.online_players`；
    /// 值未变化时不通知执行器；已有实例同步更新）。控制循环每轮调用。
    pub fn set_runtime_snapshot(&mut self, snapshot: &RuntimeSnapshot) {
        self.runtime.set_runtime_snapshot(snapshot);
    }

    pub fn set_signature_policy(&mut self, policy: SignaturePolicy) {
        self.signature_policy = policy;
    }

    pub fn set_trust_store(&mut self, trust_store: TrustStore) {
        self.trust_store = trust_store;
    }

    pub fn signature_policy(&self) -> SignaturePolicy {
        self.signature_policy
    }

    pub fn trust_store(&self) -> &TrustStore {
        &self.trust_store
    }

    /// 使用占位执行器（只登记组件、不执行 WASM）构造。
    pub fn with_stub_runtime(plugin_dirs: Vec<PathBuf>) -> Self {
        Self::new(plugin_dirs, Box::new(StubRuntime::new()))
    }

    /// 设置失败策略（默认连续失败 3 次自动禁用；`max_consecutive_failures = 0` 关闭自动禁用）。
    pub fn with_failure_policy(mut self, policy: FailurePolicy) -> Self {
        self.failure_policy = policy;
        self
    }

    pub fn set_failure_policy(&mut self, policy: FailurePolicy) {
        self.failure_policy = policy;
    }

    pub fn failure_policy(&self) -> FailurePolicy {
        self.failure_policy
    }

    /// 重新扫描插件目录（只更新已安装清单，不改动当前已加载实例）。
    pub fn refresh(&mut self) {
        self.installed = scan(&self.plugin_dirs);
    }

    pub fn failures(&self) -> &[PluginFailure] {
        &self.failures
    }

    /// 全部失败记录的可读行（供诊断/`plugin info` 之外的查询）。
    pub fn failure_lines(&self) -> Vec<String> {
        self.failures.iter().map(format_failure).collect()
    }

    /// 取走宿主收集到的插件日志（按产生顺序；CLI 控制台输出用）。
    pub fn take_logs(&mut self) -> Vec<PluginLogLine> {
        std::mem::take(&mut self.logs)
    }

    /// 把执行器收集的日志与能力违规并入宿主（在每次执行器调用后调用）。
    ///
    /// 能力违规（调用未声明权限的 host API）记为 `stage="permission"` 失败；
    /// 不计入连续事件失败（不会仅因权限拒绝触发自动禁用）。
    fn drain_runtime_logs(&mut self) {
        self.logs.extend(self.runtime.take_logs());
        for violation in self.runtime.take_violations() {
            self.record_failure(
                &violation.plugin_id,
                "permission",
                format!(
                    "未声明 `{}` 权限，调用 `atlas.{}` 被拒绝",
                    violation.capability, violation.api
                ),
            );
        }
        self.sync_tasks();
        self.sync_custom_events();
        self.sync_rpc_exports();
    }

    /// 处理后台异步任务（`atlas.http_request_async`）：启动/轮询后台 HTTP，并把 `atlas.http_response`
    /// 事件直接投递给发起方（不经事件总线；受订阅过滤）。返回错误提示消息。
    pub fn service_background(&mut self) -> Vec<String> {
        let completed = self.runtime.service_async();
        let mut messages = Vec::new();
        for (caller_id, payload_json) in completed {
            if !self.loaded.iter().any(|plugin| plugin.id == caller_id) {
                continue;
            }
            let subscribed = self
                .loaded
                .iter()
                .find(|plugin| plugin.id == caller_id)
                .and_then(|plugin| plugin.subscriptions.clone());
            let deliver = match subscribed {
                None => true,
                Some(patterns) => subscription_matches(&patterns, events::HTTP_RESPONSE),
            };
            if !deliver {
                continue;
            }
            let event = Event::new(
                events::HTTP_RESPONSE,
                EventPayload::Text(payload_json.clone()),
            );
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                self.runtime.on_event(&caller_id, &event)
            }));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    self.record_failure(
                        &caller_id,
                        "event",
                        format!(
                            "后台 HTTP 回复事件 `{}` 回调失败：{error}",
                            events::HTTP_RESPONSE
                        ),
                    );
                    messages.push(format!(
                        "[MCDR] 后台 HTTP 回复事件投递失败（`{caller_id}`）：{error}"
                    ));
                }
                Err(_) => {
                    self.record_failure(
                        &caller_id,
                        "event",
                        format!(
                            "后台 HTTP 回复事件 `{}` 回调 panic（已隔离）",
                            events::HTTP_RESPONSE
                        ),
                    );
                }
            }
        }
        messages
    }

    /// 处理执行器上报的 RPC 方法导出（`atlas.rpc_export`）；每插件上限 64。
    fn sync_rpc_exports(&mut self) {
        for (plugin_id, method) in self.runtime.take_rpc_exports() {
            if !validate_rpc_method_name(&method) {
                self.record_failure(
                    &plugin_id,
                    "event",
                    format!(
                        "RPC 方法导出被拒绝（`{method}`）：名称须为 1–64 字节 `[A-Za-z0-9_.:-]`"
                    ),
                );
                continue;
            }
            let methods = self.rpc_methods.entry(plugin_id.clone()).or_default();
            if methods.len() >= 64 && !methods.contains(&method) {
                self.record_failure(
                    &plugin_id,
                    "event",
                    format!("RPC 方法数量已达上限 64，导出 `{method}` 被拒绝"),
                );
                continue;
            }
            methods.insert(method);
        }
    }

    /// 处理插件间 RPC 调用队列：调用目标 `atlas_on_rpc`，把 `atlas.rpc_reply` 事件直接投递给调用方。
    /// 单次最多处理 32 条调用；返回错误/截断提示消息（`[MCDR]` 前缀）。嵌套调用由后续循环/下一轮处理。
    pub fn service_rpc(&mut self) -> Vec<String> {
        self.sync_rpc_exports();
        let mut messages = Vec::new();
        let mut budget = 32usize;
        loop {
            let calls = self.runtime.take_rpc_calls();
            if calls.is_empty() {
                break;
            }
            let mut truncated = false;
            for (caller_id, target, method, payload) in calls {
                if budget == 0 {
                    truncated = true;
                    break;
                }
                budget -= 1;
                self.next_rpc_id += 1;
                let request_id = self.next_rpc_id;
                let result = if !self.loaded.iter().any(|plugin| plugin.id == caller_id) {
                    Err(format!("调用方插件 `{caller_id}` 未加载"))
                } else if !self.loaded.iter().any(|plugin| plugin.id == target) {
                    Err(format!("目标插件 `{target}` 未加载"))
                } else if !self
                    .rpc_methods
                    .get(&target)
                    .map(|methods| methods.contains(&method))
                    .unwrap_or(false)
                {
                    Err(format!("目标插件 `{target}` 未导出 RPC 方法 `{method}`"))
                } else {
                    self.runtime
                        .on_rpc(&target, &method, &payload)
                        .map_err(|error| error.to_string())
                };
                self.drain_runtime_logs();
                let reply_json = match &result {
                    Ok(reply) => format!(
                        "{{\"id\":{request_id},\"from\":\"{}\",\"ok\":true,\"payload\":\"{}\"}}",
                        json_escape(&target),
                        json_escape(reply)
                    ),
                    Err(error) => format!(
                        "{{\"id\":{request_id},\"from\":\"{}\",\"ok\":false,\"error\":\"{}\"}}",
                        json_escape(&target),
                        json_escape(&error.to_string())
                    ),
                };
                if let Err(error) = &result {
                    messages.push(format!(
                        "[MCDR] 插件 RPC 调用失败（`{caller_id}` → `{target}` `{method}`）：{error}"
                    ));
                }
                // 直接投递给调用方（不经事件总线；受订阅过滤：无订阅或匹配 `atlas.rpc_reply`）。
                let subscribed = self
                    .loaded
                    .iter()
                    .find(|plugin| plugin.id == caller_id)
                    .and_then(|plugin| plugin.subscriptions.clone());
                let deliver = match subscribed {
                    None => true,
                    Some(patterns) => subscription_matches(&patterns, events::RPC_REPLY),
                };
                if deliver {
                    let reply_event = Event::new(events::RPC_REPLY, EventPayload::Text(reply_json));
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        self.runtime.on_event(&caller_id, &reply_event)
                    }));
                    self.drain_runtime_logs();
                    self.drain_registrations();
                    self.drain_subscriptions();
                    self.drain_command_args();
                    match outcome {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => self.record_failure(
                            &caller_id,
                            "event",
                            format!("RPC 回复事件 `{}` 回调失败：{error}", events::RPC_REPLY),
                        ),
                        Err(_) => self.record_failure(
                            &caller_id,
                            "event",
                            format!("RPC 回复事件 `{}` 回调 panic（已隔离）", events::RPC_REPLY),
                        ),
                    }
                }
            }
            if truncated || budget == 0 {
                messages.push("[MCDR] 插件 RPC 调用超过单轮上限 32，其余已丢弃".to_owned());
                break;
            }
        }
        messages
    }

    /// 处理执行器上报的自定义事件注册（`atlas.register_event`），校验名称并登记（≤256 个）。
    fn sync_custom_events(&mut self) {
        for registration in self.runtime.take_custom_event_registrations() {
            match validate_custom_event_name(&registration.name) {
                Ok(()) => {
                    if self.custom_events.len() >= MAX_CUSTOM_EVENTS
                        && !self.custom_events.contains(&registration.name)
                    {
                        self.record_failure(
                            &registration.plugin_id,
                            "event",
                            format!(
                                "自定义事件数量已达上限 {MAX_CUSTOM_EVENTS}，注册 `{}` 被拒绝",
                                registration.name
                            ),
                        );
                    } else {
                        self.custom_events.insert(registration.name);
                    }
                }
                Err(reason) => self.record_failure(
                    &registration.plugin_id,
                    "event",
                    format!("自定义事件注册被拒绝（`{}`）：{reason}", registration.name),
                ),
            }
        }
    }

    /// 取走插件经 `atlas.emit_event` 排队的自定义事件（仅已注册事件；未注册/插件已卸载则丢弃并记失败）。
    pub fn take_emitted_events(&mut self) -> Vec<PluginEmittedEvent> {
        self.sync_custom_events();
        let events = self.runtime.take_emitted_events();
        let mut out = Vec::new();
        for event in events {
            if !self
                .loaded
                .iter()
                .any(|plugin| plugin.id == event.plugin_id)
            {
                continue;
            }
            if !self.custom_events.contains(&event.name) {
                self.record_failure(
                    &event.plugin_id,
                    "event",
                    format!(
                        "自定义事件 `{}` 未注册（先调用 `atlas.register_event`）",
                        event.name
                    ),
                );
                continue;
            }
            out.push(PluginEmittedEvent {
                plugin_id: event.plugin_id,
                name: event.name,
                payload: event.payload,
                cbor: None,
            });
        }
        // CBOR 自定义事件（`emit_event_cbor`）：同样校验插件已加载与事件名已注册。
        for (plugin_id, name, bytes) in self.runtime.take_emitted_cbor_events() {
            if !self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
                continue;
            }
            if !self.custom_events.contains(&name) {
                self.record_failure(
                    &plugin_id,
                    "event",
                    format!("自定义事件 `{name}` 未注册（先调用 `atlas.register_event`）"),
                );
                continue;
            }
            out.push(PluginEmittedEvent {
                plugin_id,
                name,
                payload: String::new(),
                cbor: Some(bytes),
            });
        }
        out
    }

    /// 把执行器上报的 `atlas.schedule` / `atlas.cancel` 并入宿主定时任务表。
    fn sync_tasks(&mut self) {
        for task in self.runtime.take_scheduled_tasks() {
            // 注意：`atlas_on_load` 期间排队的任务此时插件尚未加入 `loaded`（`try_load` 返回后才推入），
            // 因此这里不按 loaded 过滤；未成功加载插件的残留任务在 `poll_timers` 中清理。
            let pending = self
                .timers
                .iter()
                .filter(|timer| timer.plugin_id == task.plugin_id)
                .count();
            if pending >= MAX_PENDING_TIMERS_PER_PLUGIN {
                self.record_failure(
                    &task.plugin_id,
                    "task",
                    format!(
                        "待触发定时任务已达上限 {MAX_PENDING_TIMERS_PER_PLUGIN}，忽略任务 `{}`",
                        task.task_id
                    ),
                );
                continue;
            }
            let interval = task.delay_ms.max(0) as u64;
            let due_ms = self.now_ms.saturating_add(interval);
            self.timers.push(PluginTimer {
                plugin_id: task.plugin_id,
                task_id: task.task_id,
                due_ms,
                payload: task.payload,
                repeat_ms: if task.repeat {
                    Some(interval.max(1))
                } else {
                    None
                },
            });
        }
        for cancelled in self.runtime.take_cancelled_tasks() {
            self.timers.retain(|timer| {
                !(timer.plugin_id == cancelled.plugin_id && timer.task_id == cancelled.task_id)
            });
        }
    }

    /// 取走插件经 `atlas.server_write` 排队的服务端控制台命令。
    pub fn take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        self.runtime.take_server_writes()
    }

    /// 取走插件经 `atlas.permission_set` 排队的权限修改。
    pub fn take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        self.runtime.take_permission_updates()
    }

    /// 取走插件经 `atlas.event_cancel` 取消的后续事件分发记录 `(plugin_id, event_name)`。
    pub fn take_cancelled_events(&mut self) -> Vec<(String, String)> {
        let mut out = std::mem::take(&mut self.cancelled_events);
        out.extend(self.runtime.take_cancelled_events());
        out
    }

    /// 触发到期的定时任务（`atlas.schedule` → `atlas_on_timer`）；返回本次失败的可读行。
    ///
    /// `now_ms` 同时作为宿主时钟基准（供后续 `atlas.schedule` 计算到期时间）；未加载插件的残留
    /// 定时任务在轮询开始时清理。
    pub fn poll_timers(&mut self, now_ms: u64) -> Vec<String> {
        self.now_ms = now_ms;
        self.sync_tasks();
        self.timers.retain(|timer| {
            self.loaded
                .iter()
                .any(|plugin| plugin.id == timer.plugin_id)
        });
        let mut due: Vec<PluginTimer> = self
            .timers
            .iter()
            .filter(|timer| timer.due_ms <= now_ms)
            .cloned()
            .collect();
        due.sort_by_key(|timer| (timer.due_ms, timer.task_id));
        if due.is_empty() {
            return Vec::new();
        }
        let due_ids: Vec<(String, i32)> = due
            .iter()
            .map(|timer| (timer.plugin_id.clone(), timer.task_id))
            .collect();
        self.timers.retain(|timer| {
            !due_ids
                .iter()
                .any(|(id, task_id)| timer.plugin_id == *id && timer.task_id == *task_id)
        });
        let mut lines = Vec::new();
        for timer in due {
            if !self
                .loaded
                .iter()
                .any(|plugin| plugin.id == timer.plugin_id)
            {
                continue;
            }
            if let Some(interval) = timer.repeat_ms {
                self.timers.push(PluginTimer {
                    plugin_id: timer.plugin_id.clone(),
                    task_id: timer.task_id,
                    due_ms: now_ms.saturating_add(interval),
                    payload: timer.payload.clone(),
                    repeat_ms: Some(interval),
                });
            }
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.runtime
                    .on_timer(&timer.plugin_id, timer.task_id, &timer.payload)
            }));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    self.record_failure(
                        &timer.plugin_id,
                        "task",
                        format!("定时任务 `{}` 回调失败：{error}", timer.task_id),
                    );
                    if let Some(failure) = self.failures.last() {
                        lines.push(format_failure(failure));
                    }
                }
                Err(_) => {
                    self.record_failure(
                        &timer.plugin_id,
                        "task",
                        format!("定时任务 `{}` 回调 panic（已隔离）", timer.task_id),
                    );
                    if let Some(failure) = self.failures.last() {
                        lines.push(format_failure(failure));
                    }
                }
            }
        }
        lines
    }

    /// 阻塞型事件裁决（`atlas_on_gate`）：按加载顺序询问声明了 `gate.decide` 权限的插件；
    /// 任一插件拒绝（返回 `1`）即返回 `Some(false)`；有插件明确放行（`0`）则 `Some(true)`；
    /// 全部弃权/未导出/失败则 `None`（由控制循环沿用原 gate 结果）。失败记 `stage="gate"`。
    pub fn gate_decide(&mut self, event: &str, context: &str) -> Option<bool> {
        let ids: Vec<String> = self.loaded.iter().map(|plugin| plugin.id.clone()).collect();
        let mut decided: Option<bool> = None;
        for id in ids {
            let Some(plugin) = self.loaded.iter().find(|plugin| plugin.id == id) else {
                continue;
            };
            if !plugin.manifest.has_permission("gate.decide") {
                continue;
            }
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.runtime.on_gate(&id, event, context)
            }));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            match result {
                Ok(Ok(Some(0))) => {
                    if decided.is_none() {
                        decided = Some(true);
                    }
                }
                Ok(Ok(Some(1))) => return Some(false),
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    self.record_failure(
                        &id,
                        "gate",
                        format!("阻塞事件 `{event}` 裁决失败：{error}"),
                    );
                }
                Err(_) => {
                    self.record_failure(
                        &id,
                        "gate",
                        format!("阻塞事件 `{event}` 裁决 panic（已隔离）"),
                    );
                }
            }
        }
        decided
    }

    /// 把执行器报告的命令注册并入宿主命令表：校验插件已声明 `command.register` 权限、
    /// `prefix`/`name` 合法且完整触发词（`prefix + name`）不在保留命名空间、不与已有触发词冲突
    /// （未声明权限被拒绝并记录，FR-PLG-11）。
    ///
    /// 重名检查与命令表键都是完整触发词：`!!pb`、`@foo`、`@@bar` 互不冲突；`@foo` 与 `@@foo` 也不冲突。
    fn drain_registrations(&mut self) {
        let registrations = self.runtime.take_command_registrations();
        for registration in registrations {
            let Some(plugin) = self
                .loaded
                .iter()
                .find(|plugin| plugin.id == registration.plugin_id)
            else {
                continue; // 插件已卸载：忽略迟到的注册
            };
            let trigger = format!("{}{}", registration.prefix, registration.name);
            if !plugin.manifest.has_permission("command.register") {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!("未声明 `command.register` 权限，命令 `{trigger}` 注册被拒绝"),
                );
                continue;
            }
            if let Err(reason) = validate_command_identity(&registration.prefix, &registration.name)
            {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!("命令注册被拒绝（`{trigger}`）：{reason}"),
                );
                continue;
            }
            if let Some(existing) = self.commands.get(&trigger) {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!(
                        "命令 `{trigger}` 已被插件 `{}` 注册，忽略重复注册",
                        existing.plugin_id
                    ),
                );
                continue;
            }
            self.commands.insert(
                trigger,
                PluginCommand {
                    plugin_id: registration.plugin_id.clone(),
                    prefix: registration.prefix.clone(),
                    name: registration.name.clone(),
                    description: registration.description.clone(),
                    level: registration.level.min(4),
                    spec: None,
                },
            );
        }
    }

    /// 把执行器报告的事件订阅快照并入已加载插件（未限制 → 保持/恢复为全部事件）。
    fn drain_subscriptions(&mut self) {
        for update in self.runtime.take_subscriptions() {
            if let Some(loaded) = self
                .loaded
                .iter_mut()
                .find(|plugin| plugin.id == update.plugin_id)
            {
                loaded.subscriptions = if update.patterns.is_empty() {
                    None
                } else {
                    Some(update.patterns)
                };
            }
        }
    }

    /// 把执行器报告的命令参数规格并入命令表：按完整触发词 `prefix + name` 归属校验，
    /// 规格解析失败/命令未注册/不属于本插件时记入 `failures`（`stage="command"`）并忽略。
    fn drain_command_args(&mut self) {
        for update in self.runtime.take_command_args() {
            if self
                .loaded
                .iter()
                .all(|plugin| plugin.id != update.plugin_id)
            {
                continue; // 插件已卸载：忽略迟到的规格
            }
            let trigger = format!("{}{}", update.prefix, update.name);
            let Some(command) = self.commands.get(&trigger) else {
                self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!(
                        "参数规格设置失败：命令 `{trigger}` 未注册（先调用 `atlas.register_command*`）"
                    ),
                );
                continue;
            };
            if command.plugin_id != update.plugin_id {
                self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!(
                        "参数规格设置失败：命令 `{trigger}` 属于插件 `{}`，不能由 `{}` 设置",
                        command.plugin_id, update.plugin_id
                    ),
                );
                continue;
            }
            match command_args::parse_arg_spec(&update.spec) {
                Ok(spec) => {
                    if let Some(command) = self.commands.get_mut(&trigger) {
                        command.spec = Some(spec);
                    }
                }
                Err(reason) => self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!("命令 `{trigger}` 参数规格无效：{reason}"),
                ),
            }
        }
    }

    /// 移除某插件的全部已注册命令（卸载/禁用/重载/自动禁用时）。
    fn remove_commands_of(&mut self, plugin_id: &str) {
        self.commands
            .retain(|_, command| command.plugin_id != plugin_id);
    }

    /// 已注册的插件命令（按完整触发词排序；`!!help`、`plugin info` 与补全用）。
    pub fn registered_commands(&self) -> Vec<PluginCommandInfo> {
        self.commands
            .iter()
            .map(|(trigger, command)| PluginCommandInfo {
                prefix: command.prefix.clone(),
                name: command.name.clone(),
                trigger: trigger.clone(),
                description: command.description.clone(),
                level: command.level,
                plugin_id: command.plugin_id.clone(),
                usage: command.spec.as_deref().map(command_args::usage_of),
            })
            .collect()
    }

    /// 执行插件命令（完整触发词 `trigger`，如 `!!pb`、`@foo`、`@@bar`）：权限检查 → 参数数量校验 →
    /// 执行器 `atlas_on_command`（`name` 传完整触发词）→ 回复行；未知触发词返回 `None`。
    /// 失败记入 `failures`（`stage="command"`）；日志照常收集。
    pub fn execute_command(
        &mut self,
        trigger: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        let command = self.commands.get(trigger)?.clone();
        let plugin_id = command.plugin_id.clone();
        if source_level < command.level {
            let required =
                PermissionLevel::from_u8(command.level).unwrap_or(PermissionLevel::Owner);
            return Some(PluginControlOutcome::failed(format!(
                "权限不足：命令 `{trigger}` 需要 {} ({}) 权限",
                required.name(),
                required.as_u8()
            )));
        }
        if let Some(spec) = command.spec.as_ref() {
            if let Err(reason) = command_args::validate_arg_count(spec, args) {
                return Some(PluginControlOutcome::failed(format!(
                    "参数错误：{reason}；用法 `{trigger} {}`",
                    command_args::usage_of(spec)
                )));
            }
        }
        let result = self
            .runtime
            .on_command(&plugin_id, trigger, args, source_level, source);
        self.drain_runtime_logs();
        self.drain_registrations();
        self.drain_subscriptions();
        self.drain_command_args();
        match result {
            Ok(replies) => Some(PluginControlOutcome::ok(replies)),
            Err(error) => {
                self.record_failure(
                    &plugin_id,
                    "command",
                    format!("命令 `{trigger}` 执行失败：{error}"),
                );
                Some(PluginControlOutcome::failed(format!(
                    "插件 `{plugin_id}` 命令 `{trigger}` 执行失败：{error}"
                )))
            }
        }
    }

    /// 插件命令参数补全候选（当前输入位置；`trigger` 为完整触发词，`args_prefix` 为触发词之后的
    /// 原始参数文本；候选不含触发词本身）。
    pub fn suggest_args(&mut self, trigger: &str, args_prefix: &str) -> Vec<String> {
        let Some(command) = self.commands.get(trigger).cloned() else {
            return Vec::new();
        };
        // 动态补全：插件导出 `atlas_on_complete` 时优先使用其候选（可为空 = 明确无候选）；
        // 未导出（`None`）或调用失败时回退到静态 spec 候选。
        if self
            .loaded
            .iter()
            .any(|plugin| plugin.id == command.plugin_id)
        {
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.runtime
                    .on_complete(&command.plugin_id, trigger, args_prefix)
            }));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            match result {
                Ok(Ok(Some(candidates))) => return candidates,
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    self.record_failure(
                        &command.plugin_id,
                        "command",
                        format!("动态补全 `{trigger}` 失败：{error}"),
                    );
                }
                Err(_) => {
                    self.record_failure(
                        &command.plugin_id,
                        "command",
                        format!("动态补全 `{trigger}` panic（已隔离）"),
                    );
                }
            }
        }
        let Some(spec) = command.spec.as_ref() else {
            return Vec::new();
        };
        command_args::suggest_candidates(spec, args_prefix)
    }

    /// 事件回调/自动禁用失败的可读行（供控制循环增量输出；加载类失败由命令消息呈现）。
    pub fn event_failure_lines(&self) -> Vec<String> {
        let failures = self.failures_since(0);
        failures
            .iter()
            .filter(|failure| {
                failure.stage == "event"
                    || failure.stage == "disable"
                    || failure.stage == "permission"
                    || failure.stage == "task"
                    || failure.stage == "gate"
            })
            .map(format_failure)
            .collect()
    }

    /// 只格式化严格晚于 `cursor` 的新失败（增量日志输出用）。
    pub fn event_failure_lines_since(&self, cursor: u64) -> Vec<String> {
        let failures = self.failures_since(cursor);
        failures
            .iter()
            .filter(|failure| {
                failure.stage == "event"
                    || failure.stage == "disable"
                    || failure.stage == "permission"
                    || failure.stage == "task"
                    || failure.stage == "gate"
            })
            .map(format_failure)
            .collect()
    }

    pub fn loaded_ids(&self) -> Vec<&str> {
        self.loaded
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect()
    }

    pub fn plugin_dirs(&self) -> &[PathBuf] {
        &self.plugin_dirs
    }

    fn record_failure(&mut self, plugin_id: &str, stage: &'static str, message: String) {
        self.push_failure(PluginFailure {
            plugin_id: plugin_id.to_owned(),
            stage,
            message,
        });
    }

    fn load_outcome(messages: Vec<String>) -> PluginControlOutcome {
        PluginControlOutcome::ok(messages)
    }

    fn failed_outcome(message: String) -> PluginControlOutcome {
        PluginControlOutcome::failed(message)
    }

    /// 校验并加载一个已启用的已安装条目（不修改 `loaded`，由调用方推入）。
    fn try_load(&mut self, entry: &InstalledEntry) -> Result<LoadedPlugin, PluginError> {
        if !entry.enabled {
            return Err(PluginError::Manifest(format!(
                "插件文件 `{}` 处于禁用状态",
                entry.file_name
            )));
        }
        let Some(package) = &entry.package else {
            return Err(PluginError::Manifest(
                entry
                    .manifest_error
                    .clone()
                    .unwrap_or_else(|| "manifest 无效".to_owned()),
            ));
        };
        let manifest = package.manifest.clone();
        // FR-EVO-05：插件 API 版本兼容校验（主版本相同且次版本 ≤ 宿主；缺失按 1.0）。
        crate::manifest::check_plugin_api_version(&manifest)?;
        // 重新加载前清除旧 RPC 方法导出（on_load 重新导出）。
        self.rpc_methods.remove(&manifest.id);
        // 自动禁用退避期：未到期则拒绝重新加载（到期自动移除）。
        if let Some(until) = self.auto_disabled_until.get(&manifest.id).copied() {
            if self.now_ms < until {
                return Err(PluginError::Manifest(format!(
                    "插件 `{}` 处于自动禁用退避期（剩余 {} ms）",
                    manifest.id,
                    until - self.now_ms
                )));
            }
            self.auto_disabled_until.remove(&manifest.id);
        }
        if let Some(existing) = self.loaded.iter().find(|plugin| plugin.id == manifest.id) {
            return Err(PluginError::Manifest(format!(
                "插件 `{}` 已加载（文件：{}）",
                existing.id, existing.file_name
            )));
        }
        for dependency in &manifest.dependencies {
            let Some(loaded) = self.loaded.iter().find(|plugin| plugin.id == dependency.id) else {
                return Err(PluginError::Dependency(format!(
                    "依赖 `{}`（要求 {}）未加载",
                    dependency.id, dependency.requirement
                )));
            };
            if !dependency.requirement.matches(loaded.manifest.version) {
                return Err(PluginError::Dependency(format!(
                    "依赖 `{}` 要求 {}，已加载版本为 {}",
                    dependency.id, dependency.requirement, loaded.manifest.version
                )));
            }
        }
        // 签名策略（FR-PLG-16）：在实例化/执行插件前校验；`enforce` 未通过直接拒绝加载。
        let signature_warning = match self.signature_policy {
            SignaturePolicy::Off => None,
            policy => {
                let verdict = package.verify(signature::unix_now(), &self.trust_store);
                match signature::apply_policy(&verdict, policy) {
                    Ok(None) => None,
                    Ok(Some(detail)) => Some(format!(
                        "警告：插件 `{}` {detail}（策略 warn，仍加载）",
                        manifest.id
                    )),
                    Err(error) => return Err(error),
                }
            }
        };
        let load_result = self.runtime.load(&manifest, &package.payload);
        // `atlas_on_load` 期间产生的日志也要收集（即使 on_load 失败）。
        self.drain_runtime_logs();
        load_result.map_err(|error| PluginError::Io(format!("执行器加载失败：{error}")))?;
        self.auto_disabled_until.remove(&manifest.id);
        Ok(LoadedPlugin {
            id: manifest.id.clone(),
            file_name: entry.file_name.clone(),
            fingerprint: entry.fingerprint,
            manifest,
            events_delivered: 0,
            consecutive_failures: 0,
            last_failure_ms: None,
            signature_warning,
            subscriptions: None,
        })
    }

    /// `plugin list`：列出已安装插件与状态。
    pub fn list(&mut self) -> PluginControlOutcome {
        self.refresh();
        let mut lines = Vec::new();
        if self.installed.is_empty() {
            lines.push("没有已安装的插件".to_owned());
        }
        for entry in &self.installed {
            let (id, version) = match &entry.package {
                Some(package) => (
                    package.manifest.id.clone(),
                    package.manifest.version.to_string(),
                ),
                None => (entry.file_name.clone(), "?".to_owned()),
            };
            let state = if self.loaded.iter().any(|plugin| plugin.id == id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            let mut line = format!(
                "{id} ({version}) [{}] 文件：{}",
                state.label(),
                entry.file_name
            );
            if let Some(error) = &entry.manifest_error {
                line.push_str(&format!("；错误：{error}"));
            }
            lines.push(line);
        }
        for loaded in &self.loaded {
            if !self
                .installed
                .iter()
                .any(|entry| entry.plugin_id() == Some(loaded.id.as_str()))
            {
                lines.push(format!(
                    "{} ({}) [已加载，文件缺失]",
                    loaded.id, loaded.manifest.version
                ));
            }
        }
        lines.push(format!(
            "已加载 {} 个 / 已安装 {} 个",
            self.loaded.len(),
            self.installed.len()
        ));
        Self::load_outcome(lines)
    }

    /// 结构化插件列表摘要（按 `plugin list` 的同一顺序与状态判定）。
    pub fn plugin_summaries(&mut self) -> Vec<PluginSummary> {
        self.refresh();
        let mut summaries = Vec::new();
        for entry in &self.installed {
            let (id, version) = match &entry.package {
                Some(package) => (
                    package.manifest.id.clone(),
                    package.manifest.version.to_string(),
                ),
                None => (entry.file_name.clone(), String::new()),
            };
            let state = if self.loaded.iter().any(|plugin| plugin.id == id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            summaries.push(PluginSummary {
                id,
                version,
                state,
                file_name: entry.file_name.clone(),
                enabled: entry.enabled,
                error: entry.manifest_error.clone(),
            });
        }
        for loaded in &self.loaded {
            if !self
                .installed
                .iter()
                .any(|entry| entry.plugin_id() == Some(loaded.id.as_str()))
            {
                summaries.push(PluginSummary {
                    id: loaded.id.clone(),
                    version: loaded.manifest.version.to_string(),
                    state: PluginState::Loaded,
                    file_name: loaded.file_name.clone(),
                    enabled: true,
                    error: Some("文件缺失".to_owned()),
                });
            }
        }
        summaries
    }

    /// `plugin info <plugin_id>`：显示插件详情。
    pub fn info(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        let entry = self
            .installed
            .iter()
            .find(|entry| entry.plugin_id() == Some(plugin_id));
        let loaded = self.loaded.iter().find(|plugin| plugin.id == plugin_id);
        if entry.is_none() && loaded.is_none() {
            return Self::failed_outcome(format!("找不到插件 `{plugin_id}`"));
        }
        let manifest = entry
            .and_then(|entry| entry.package.as_ref().map(|package| &package.manifest))
            .or_else(|| loaded.map(|plugin| &plugin.manifest));
        let mut lines = Vec::new();
        if let Some(manifest) = manifest {
            lines.push(format!("插件 ID：{}", manifest.id));
            lines.push(format!("版本：{}", manifest.version));
            lines.push(format!("入口：{}", manifest.entry));
            lines.push(format!(
                "权限：{}",
                if manifest.permissions.is_empty() {
                    "（无）".to_owned()
                } else {
                    manifest.permissions.join(", ")
                }
            ));
            let dependencies: Vec<String> = manifest
                .dependencies
                .iter()
                .map(|dependency| dependency.describe())
                .collect();
            lines.push(format!(
                "依赖：{}",
                if dependencies.is_empty() {
                    "（无）".to_owned()
                } else {
                    dependencies.join(", ")
                }
            ));
        }
        if let Some(entry) = entry {
            let state = if self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            lines.push(format!("状态：{}", state.label()));
            lines.push(format!("文件：{}", entry.file_name));
            if let Some(until) = self.auto_disabled_until.get(plugin_id).copied() {
                if self.now_ms < until {
                    lines.push(format!("退避剩余：{} ms", until - self.now_ms));
                }
            }
            if let Some(package) = &entry.package {
                match &package.signature {
                    None => lines.push("签名：未签名".to_owned()),
                    Some(signature) => lines.push(format!(
                        "签名：Ed25519 公钥 {}（签发时间 {}，过期 {}）",
                        signature.public_key_hex(),
                        signature.signed_at,
                        if signature.expires_at == 0 {
                            "无".to_owned()
                        } else {
                            signature.expires_at.to_string()
                        }
                    )),
                }
            }
            if let Some(error) = &entry.manifest_error {
                lines.push(format!("错误：{error}"));
            }
        } else {
            lines.push("状态：已加载（文件缺失）".to_owned());
        }
        if let Some(loaded) = loaded {
            let subscription = match &loaded.subscriptions {
                None => "全部事件".to_owned(),
                Some(patterns) => patterns.join(", "),
            };
            lines.push(format!("订阅：{subscription}"));
            lines.push(format!("已分发事件：{}", loaded.events_delivered));
            lines.push(format!("连续失败：{}", loaded.consecutive_failures));
        }
        let owned_commands: Vec<String> = self
            .commands
            .iter()
            .filter(|(_, command)| command.plugin_id == plugin_id)
            .map(|(trigger, command)| match &command.spec {
                Some(spec) => format!("{trigger} {}", command_args::usage_of(spec)),
                None => trigger.clone(),
            })
            .collect();
        if !owned_commands.is_empty() {
            lines.push(format!("命令：{}", owned_commands.join(", ")));
        }
        let plugin_failures: Vec<&PluginFailure> = self
            .failures
            .iter()
            .filter(|failure| failure.plugin_id == plugin_id)
            .collect();
        if !plugin_failures.is_empty() {
            lines.push(format!("失败记录：{}", plugin_failures.len()));
            if let Some(last) = plugin_failures.last() {
                lines.push(format!("最近错误：[{}] {}", last.stage, last.message));
            }
        }
        Self::load_outcome(lines)
    }

    /// `plugin load <file_name>`：加载一个已启用但未加载的插件（依赖须已加载）。
    pub fn load(&mut self, file_name: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == file_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到插件文件 `{file_name}`"));
        };
        if !entry.enabled {
            return Self::failed_outcome(format!(
                "插件文件 `{file_name}` 处于禁用状态，请先 `!!atlas plugin enable {file_name}`"
            ));
        }
        let label = entry
            .plugin_id()
            .map(str::to_owned)
            .unwrap_or_else(|| entry.file_name.clone());
        match self.try_load(&entry) {
            Ok(loaded) => {
                let message = format!("已加载插件 `{}` ({})", loaded.id, loaded.manifest.version);
                let warning = loaded.signature_warning.clone();
                let plugin_id = loaded.id.clone();
                self.loaded.push(loaded);
                self.drain_registrations();
                self.drain_subscriptions();
                self.drain_command_args();
                self.emit_lifecycle(events::PLUGIN_LOADED, &plugin_id);
                let mut messages = vec![message];
                if let Some(warning) = warning {
                    messages.push(warning);
                }
                Self::load_outcome(messages)
            }
            Err(error) => {
                self.record_failure(&label, "load", error.to_string());
                Self::failed_outcome(format!("加载插件 `{file_name}` 失败：{error}"))
            }
        }
    }

    /// `plugin enable <file_name>`：把 `.disabled` 文件/目录改回启用并尝试加载。
    pub fn enable(&mut self, file_name: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == file_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到插件文件 `{file_name}`"));
        };
        if entry.enabled {
            return Self::failed_outcome(format!("插件文件 `{file_name}` 已是启用状态"));
        }
        let Some(target_name) = file_name.strip_suffix(".disabled") else {
            return Self::failed_outcome(format!(
                "插件文件 `{file_name}` 不以 `.disabled` 结尾，无法启用"
            ));
        };
        let target_path = entry.path.with_file_name(target_name);
        if target_path.exists() {
            return Self::failed_outcome(format!(
                "启用失败：目标路径已存在 {}",
                target_path.display()
            ));
        }
        if let Err(error) = std::fs::rename(&entry.path, &target_path) {
            return Self::failed_outcome(format!("启用失败（重命名）：{error}"));
        }
        self.refresh();
        let Some(new_entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == target_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("已重命名 `{file_name}`，但未能重新发现该插件"));
        };
        let label = new_entry
            .plugin_id()
            .map(str::to_owned)
            .unwrap_or_else(|| target_name.to_owned());
        match self.try_load(&new_entry) {
            Ok(loaded) => {
                let message = format!(
                    "已启用并加载插件 `{}` ({})",
                    loaded.id, loaded.manifest.version
                );
                let warning = loaded.signature_warning.clone();
                let plugin_id = loaded.id.clone();
                self.loaded.push(loaded);
                self.drain_registrations();
                self.drain_subscriptions();
                self.drain_command_args();
                self.emit_lifecycle(events::PLUGIN_LOADED, &plugin_id);
                let mut messages = vec![message];
                if let Some(warning) = warning {
                    messages.push(warning);
                }
                Self::load_outcome(messages)
            }
            Err(error) => {
                self.record_failure(&label, "enable", error.to_string());
                Self::failed_outcome(format!(
                    "已启用插件文件 `{target_name}`，但加载失败：{error}"
                ))
            }
        }
    }

    /// `plugin disable <plugin_id>`：卸载（如有依赖者则拒绝）并把文件改名为 `.disabled`。
    pub fn disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.enabled && entry.plugin_id() == Some(plugin_id))
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到已启用的插件 `{plugin_id}`"));
        };
        if self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
            let dependents: Vec<String> = self
                .loaded
                .iter()
                .filter(|plugin| {
                    plugin.id != plugin_id
                        && plugin
                            .manifest
                            .dependencies
                            .iter()
                            .any(|dependency| dependency.id == plugin_id)
                })
                .map(|plugin| plugin.id.clone())
                .collect();
            if !dependents.is_empty() {
                return Self::failed_outcome(format!(
                    "插件 `{plugin_id}` 被以下已加载插件依赖：{}；请先卸载或禁用它们",
                    dependents.join(", ")
                ));
            }
            if let Err(error) = self.runtime.unload(plugin_id) {
                self.record_failure(plugin_id, "disable", error.to_string());
                return Self::failed_outcome(format!("卸载插件 `{plugin_id}` 失败：{error}"));
            }
            self.loaded.retain(|plugin| plugin.id != plugin_id);
            self.remove_commands_of(plugin_id);
            self.emit_lifecycle(events::PLUGIN_UNLOADED, plugin_id);
        }
        let new_name = format!("{}.disabled", entry.file_name);
        let target_path = entry.path.with_file_name(&new_name);
        if target_path.exists() {
            return Self::failed_outcome(format!(
                "禁用失败：目标路径已存在 {}",
                target_path.display()
            ));
        }
        match std::fs::rename(&entry.path, &target_path) {
            Ok(()) => {
                self.refresh();
                Self::load_outcome(vec![format!(
                    "已禁用插件 `{plugin_id}`（文件重命名为 `{new_name}`）"
                )])
            }
            Err(error) => Self::failed_outcome(format!("禁用失败（重命名）：{error}")),
        }
    }

    /// `plugin unload <plugin_id>`：卸载已加载插件；存在已加载依赖者时拒绝。
    pub fn unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        let Some(position) = self.loaded.iter().position(|plugin| plugin.id == plugin_id) else {
            return Self::failed_outcome(format!("插件 `{plugin_id}` 未加载"));
        };
        let dependents: Vec<String> = self
            .loaded
            .iter()
            .filter(|plugin| {
                plugin.id != plugin_id
                    && plugin
                        .manifest
                        .dependencies
                        .iter()
                        .any(|dependency| dependency.id == plugin_id)
            })
            .map(|plugin| plugin.id.clone())
            .collect();
        if !dependents.is_empty() {
            return Self::failed_outcome(format!(
                "插件 `{plugin_id}` 被以下已加载插件依赖：{}；请先卸载它们",
                dependents.join(", ")
            ));
        }
        let unload_result = self.runtime.unload(plugin_id);
        self.drain_runtime_logs();
        self.timers.retain(|timer| timer.plugin_id != plugin_id);
        self.remove_commands_of(plugin_id);
        match unload_result {
            Ok(()) => {
                self.loaded.remove(position);
                self.emit_lifecycle(events::PLUGIN_UNLOADED, plugin_id);
                Self::load_outcome(vec![format!("已卸载插件 `{plugin_id}`")])
            }
            Err(error) => {
                self.record_failure(plugin_id, "unload", error.to_string());
                Self::failed_outcome(format!("卸载插件 `{plugin_id}` 失败：{error}"))
            }
        }
    }

    /// `plugin reload <plugin_id>`：按依赖闭包卸载并重新读取磁盘内容后重载。
    pub fn reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        if !self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
            return Self::failed_outcome(format!(
                "插件 `{plugin_id}` 未加载（只能重载已加载插件）"
            ));
        }
        // 依赖闭包：目标及其传递依赖者（已加载）。
        let mut closure = vec![plugin_id.to_owned()];
        loop {
            let mut added = false;
            for plugin in &self.loaded {
                if !closure.contains(&plugin.id)
                    && plugin
                        .manifest
                        .dependencies
                        .iter()
                        .any(|dependency| closure.contains(&dependency.id))
                {
                    closure.push(plugin.id.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let order: Vec<String> = self
            .loaded
            .iter()
            .map(|plugin| plugin.id.clone())
            .filter(|id| closure.contains(id))
            .collect();
        let mut messages = Vec::new();
        let mut failures = 0usize;
        for id in order.iter().rev() {
            if let Err(error) = self.runtime.unload(id) {
                self.record_failure(id, "reload", error.to_string());
                messages.push(format!("卸载插件 `{id}` 失败：{error}"));
            }
            self.loaded.retain(|plugin| &plugin.id != id);
            self.remove_commands_of(id);
            self.emit_lifecycle(events::PLUGIN_UNLOADED, id);
        }
        self.drain_runtime_logs();
        for id in &order {
            let entry = self
                .installed
                .iter()
                .find(|entry| entry.enabled && entry.plugin_id() == Some(id.as_str()))
                .cloned();
            let Some(entry) = entry else {
                failures += 1;
                self.record_failure(id, "reload", "插件文件不存在或已禁用".to_owned());
                messages.push(format!("重载插件 `{id}` 失败：插件文件不存在或已禁用"));
                continue;
            };
            match self.try_load(&entry) {
                Ok(loaded) => {
                    messages.push(format!(
                        "已重载插件 `{}` ({})",
                        loaded.id, loaded.manifest.version
                    ));
                    if let Some(warning) = loaded.signature_warning.clone() {
                        messages.push(warning);
                    }
                    let plugin_id = loaded.id.clone();
                    self.loaded.push(loaded);
                    self.drain_registrations();
                    self.drain_subscriptions();
                    self.drain_command_args();
                    self.emit_lifecycle(events::PLUGIN_LOADED, &plugin_id);
                }
                Err(error) => {
                    failures += 1;
                    self.record_failure(id, "reload", error.to_string());
                    messages.push(format!("重载插件 `{id}` 失败：{error}"));
                }
            }
        }
        PluginControlOutcome {
            ok: failures == 0,
            messages,
        }
    }

    /// `plugin reloadall`：重新加载所有未禁用插件（未变化的也重建实例）。
    pub fn reload_all(&mut self) -> PluginControlOutcome {
        self.reconcile(true)
    }

    /// `reload plugin`：把运行集合同步到启用集合——卸载已移除/禁用的、重载有变化的、加载新增的，
    /// 未变化的已加载插件保持不动。
    pub fn reload_changed(&mut self) -> PluginControlOutcome {
        self.reconcile(false)
    }

    fn reconcile(&mut self, force: bool) -> PluginControlOutcome {
        self.refresh();
        let enabled: Vec<InstalledEntry> = self
            .installed
            .iter()
            .filter(|entry| entry.enabled)
            .cloned()
            .collect();
        let enabled_ids: Vec<String> = enabled
            .iter()
            .filter_map(|entry| entry.plugin_id().map(str::to_owned))
            .collect();
        let mut messages = Vec::new();
        let mut failures = 0usize;

        // 1) 卸载已不再启用（或文件消失）的已加载插件（逆序）。
        let mut unloaded = 0usize;
        let mut index = self.loaded.len();
        while index > 0 {
            index -= 1;
            let id = self.loaded[index].id.clone();
            if !enabled_ids.contains(&id) {
                let _ = self.runtime.unload(&id);
                self.loaded.remove(index);
                self.remove_commands_of(&id);
                self.emit_lifecycle(events::PLUGIN_UNLOADED, &id);
                messages.push(format!("已卸载插件 `{id}`"));
                unloaded += 1;
            }
        }

        // 2) 清理依赖不再满足的已加载插件（逆序循环），保持不变量。
        loop {
            let mut removed_any = false;
            let mut index = self.loaded.len();
            while index > 0 {
                index -= 1;
                let unmet = self.loaded[index]
                    .manifest
                    .dependencies
                    .iter()
                    .any(|dependency| {
                        match self.loaded.iter().find(|plugin| plugin.id == dependency.id) {
                            Some(dep) => !dependency.requirement.matches(dep.manifest.version),
                            None => true,
                        }
                    });
                if unmet {
                    let id = self.loaded[index].id.clone();
                    let _ = self.runtime.unload(&id);
                    self.loaded.remove(index);
                    self.remove_commands_of(&id);
                    self.emit_lifecycle(events::PLUGIN_UNLOADED, &id);
                    messages.push(format!("已卸载插件 `{id}`（依赖不再满足）"));
                    unloaded += 1;
                    removed_any = true;
                }
            }
            if !removed_any {
                break;
            }
        }

        self.drain_runtime_logs();
        // 3) manifest 无效的启用条目记为失败；对有效 manifest 求解加载顺序。
        for entry in enabled.iter().filter(|entry| entry.package.is_none()) {
            failures += 1;
            let label = entry.file_name.clone();
            let error = entry
                .manifest_error
                .clone()
                .unwrap_or_else(|| "manifest 无效".to_owned());
            self.record_failure(&label, "discover", error.clone());
            messages.push(format!("插件 `{}` 无效：{error}", entry.file_name));
        }
        let manifests: Vec<PluginManifest> = enabled
            .iter()
            .filter_map(|entry| {
                entry
                    .package
                    .as_ref()
                    .map(|package| package.manifest.clone())
            })
            .collect();
        let order = match resolve_load_order(&manifests) {
            Ok(order) => order,
            Err(error) => {
                self.record_failure("(全部)", "resolve", error.to_string());
                messages.push(format!("插件依赖解析失败：{error}"));
                return PluginControlOutcome {
                    ok: false,
                    messages,
                };
            }
        };

        // 4) force：卸载所有剩余已加载插件（记录为待重载）。
        let mut previously_loaded: Vec<String> = Vec::new();
        if force {
            let mut index = self.loaded.len();
            while index > 0 {
                index -= 1;
                let id = self.loaded[index].id.clone();
                let _ = self.runtime.unload(&id);
                self.loaded.remove(index);
                self.remove_commands_of(&id);
                self.emit_lifecycle(events::PLUGIN_UNLOADED, &id);
                previously_loaded.push(id);
            }
            self.drain_runtime_logs();
        }

        // 5) 按依赖顺序加载/重载。
        let mut loaded_count = 0usize;
        let mut reloaded_count = 0usize;
        let mut skipped = 0usize;
        for id in &order {
            let Some(entry) = enabled
                .iter()
                .find(|entry| entry.plugin_id() == Some(id.as_str()))
                .cloned()
            else {
                continue;
            };
            if let Some(position) = self.loaded.iter().position(|plugin| &plugin.id == id) {
                if self.loaded[position].fingerprint == entry.fingerprint {
                    skipped += 1;
                    continue;
                }
                let _ = self.runtime.unload(id);
                self.loaded.remove(position);
                self.emit_lifecycle(events::PLUGIN_UNLOADED, id);
                previously_loaded.push(id.clone());
            }
            let was_loaded = previously_loaded.contains(id);
            match self.try_load(&entry) {
                Ok(loaded) => {
                    let version = loaded.manifest.version;
                    let warning = loaded.signature_warning.clone();
                    let plugin_id = loaded.id.clone();
                    self.loaded.push(loaded);
                    self.drain_registrations();
                    self.drain_subscriptions();
                    self.drain_command_args();
                    self.emit_lifecycle(events::PLUGIN_LOADED, &plugin_id);
                    if was_loaded {
                        reloaded_count += 1;
                        messages.push(format!("已重载插件 `{id}` ({version})"));
                    } else {
                        loaded_count += 1;
                        messages.push(format!("已加载插件 `{id}` ({version})"));
                    }
                    if let Some(warning) = warning {
                        messages.push(warning);
                    }
                }
                Err(error) => {
                    failures += 1;
                    self.record_failure(id, "load", error.to_string());
                    messages.push(format!("加载插件 `{id}` 失败：{error}"));
                }
            }
        }
        if loaded_count + reloaded_count + unloaded + failures + skipped > 0 {
            messages.push(format!(
                "插件同步完成：加载 {loaded_count} / 重载 {reloaded_count} / 卸载 {unloaded} / 未变化 {skipped} / 失败 {failures}"
            ));
        }
        PluginControlOutcome {
            ok: failures == 0,
            messages,
        }
    }

    /// 向所有已加载插件分发一条事件（顺序为加载顺序）；单插件失败或 panic 记录并继续（FR-PLG-06/07）。
    ///
    /// 返回本次新增的失败记录；成功分发的事件计入对应插件的 `已分发事件` 计数（`plugin info` 可见）。
    ///
    /// 事件修改/取消：插件经 `atlas.event_set_payload` / `atlas.event_set_info_message` 修改生效载荷，
    /// 经 `atlas.event_cancel` 触发全局取消（停止后续插件与事件总线后续监听器）。
    ///
    /// 失败策略（[`FailurePolicy`]）：事件失败/panic 使该插件连续失败计数 +1，成功回调清零；
    /// 达到 `max_consecutive_failures` 时自动卸载该插件（记录 `stage="disable"` 的失败），
    /// 其他插件继续分发；`reload`/`reloadall`/`reload plugin` 或 `plugin load` 可重新加载重试。
    pub fn dispatch_event(&mut self, event: &Event) -> Vec<PluginFailure> {
        let ids: Vec<String> = self.loaded.iter().map(|plugin| plugin.id.clone()).collect();
        let mut new_failures = Vec::new();
        for id in ids {
            // 事件订阅过滤：声明了订阅的插件只接收匹配的事件（未声明 → 接收全部）。
            let subscribed = self
                .loaded
                .iter()
                .find(|plugin| plugin.id == id)
                .and_then(|plugin| plugin.subscriptions.clone());
            if let Some(patterns) = subscribed {
                if !subscription_matches(&patterns, &event.name) {
                    continue;
                }
            }
            // 配置事件（`atlas.config.*`）仅投递给声明 `config.watch` 的插件（Phase 3 才开放该权限声明；
            // Phase 2 插件 manifest 不接受该权限，因此不会收到配置事件，避免越权观察配置变更）。
            if event.name.starts_with("atlas.config.") {
                let has_watch = self
                    .loaded
                    .iter()
                    .find(|plugin| plugin.id == id)
                    .map(|plugin| {
                        plugin
                            .manifest
                            .permissions
                            .iter()
                            .any(|perm| perm == "config.watch")
                    })
                    .unwrap_or(false);
                if !has_watch {
                    continue;
                }
            }
            let result = catch_unwind(AssertUnwindSafe(|| self.runtime.on_event(&id, event)));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            let cancelled_here = {
                let cancelled = self.runtime.take_cancelled_events();
                let any = !cancelled.is_empty();
                self.cancelled_events.extend(cancelled);
                if any {
                    // 全局取消：置位共享 Event 取消标记；事件总线在插件转发监听器（优先级 500）返回后
                    // 停止后续内置监听器（CLI 打印、日志采集等）。
                    event.cancel();
                }
                any
            };
            let failure = match result {
                Ok(Ok(())) => {
                    if let Some(loaded) = self.loaded.iter_mut().find(|plugin| plugin.id == id) {
                        loaded.events_delivered += 1;
                        loaded.consecutive_failures = 0;
                        loaded.last_failure_ms = None;
                    }
                    if cancelled_here {
                        break;
                    }
                    continue;
                }
                Ok(Err(error)) => PluginFailure {
                    plugin_id: id.clone(),
                    stage: "event",
                    message: format!("事件 `{}` 回调失败：{error}", event.name),
                },
                Err(_) => PluginFailure {
                    plugin_id: id.clone(),
                    stage: "event",
                    message: format!("事件 `{}` 回调 panic（已隔离）", event.name),
                },
            };
            self.push_failure(failure.clone());
            new_failures.push(failure);

            // 连续失败计数（可选时间窗：距上次失败超过窗口则先清零）；达到阈值则自动卸载（禁用），
            // 并记录 `disable` 失败与退避截止时间。
            let threshold = self.failure_policy.max_consecutive_failures;
            let window_ms = self.failure_policy.window_ms;
            let now = self.now_ms;
            let exceed = match self.loaded.iter_mut().find(|plugin| plugin.id == id) {
                Some(loaded) => {
                    if window_ms > 0 {
                        if let Some(last) = loaded.last_failure_ms {
                            if now.saturating_sub(last) > window_ms {
                                loaded.consecutive_failures = 0;
                            }
                        }
                    }
                    loaded.consecutive_failures += 1;
                    loaded.last_failure_ms = Some(now);
                    threshold > 0 && loaded.consecutive_failures >= threshold
                }
                None => false,
            };
            if exceed {
                let unload_error = self.runtime.unload(&id).err();
                self.loaded.retain(|plugin| plugin.id != id);
                self.remove_commands_of(&id);
                self.emit_lifecycle(events::PLUGIN_UNLOADED, &id);
                let backoff_ms = self.failure_policy.backoff_ms;
                if backoff_ms > 0 {
                    self.auto_disabled_until
                        .insert(id.clone(), now.saturating_add(backoff_ms));
                }
                let mut message = format!(
                    "连续事件失败达到阈值 {threshold}，已自动卸载（禁用）；可用 `plugin load` 或 `reload` 重试"
                );
                if backoff_ms > 0 {
                    message.push_str(&format!("（自动禁用退避 {backoff_ms} ms）"));
                }
                if let Some(error) = unload_error {
                    message.push_str(&format!("；卸载回调报错：{error}"));
                }
                let failure = PluginFailure {
                    plugin_id: id,
                    stage: "disable",
                    message,
                };
                self.push_failure(failure.clone());
                new_failures.push(failure);
                if cancelled_here {
                    break;
                }
            }
        }
        new_failures
    }

    /// 向已加载插件分发插件生命周期事件（`mcdr.plugin_loaded` / `mcdr.plugin_unloaded`）：
    /// payload 为 `EventPayload::Plugin { id }`；失败按事件失败处理（连续失败仍可能触发自动禁用）。
    fn emit_lifecycle(&mut self, event_name: &'static str, plugin_id: &str) {
        let event = Event::new(
            event_name,
            EventPayload::Plugin {
                id: plugin_id.to_owned(),
            },
        );
        let _ = self.dispatch_event(&event);
    }

    /// `!!help` 的插件命令帮助行（含 `atlas.register_command` 注册的命令）。
    pub fn help_lines(&mut self) -> Vec<String> {
        self.refresh();
        let mut lines = Vec::new();
        let commands = self.registered_commands();
        if commands.is_empty() {
            lines.push(
                "插件命令帮助：当前没有插件注册的命令（`atlas.register_command*`）。".to_owned(),
            );
        } else {
            lines.push(
                "插件命令帮助（完整触发词，如 `!!pb`、`@foo`、`@@bar`；参数在触发词后按空白分隔）："
                    .to_owned(),
            );
            for command in commands {
                let level_name = PermissionLevel::from_u8(command.level)
                    .map(|level| level.name())
                    .unwrap_or("owner");
                let description = if command.description.trim().is_empty() {
                    "（无描述）".to_owned()
                } else {
                    command.description.clone()
                };
                let signature = match &command.usage {
                    Some(usage) => format!("{} {usage}", command.trigger),
                    None => command.trigger.clone(),
                };
                lines.push(format!(
                    "{signature}：{description}（需要 {level_name} ({})；插件 `{}`）",
                    command.level, command.plugin_id
                ));
            }
            lines.push("（插件命令不按调用者权限过滤；低权限执行会被拒绝）".to_owned());
        }
        if !self.loaded.is_empty() {
            let ids: Vec<&str> = self
                .loaded
                .iter()
                .map(|plugin| plugin.id.as_str())
                .collect();
            lines.push(format!("已加载插件：{}", ids.join(", ")));
        }
        // 插件失败（含命令注册被拒/执行失败）也纳入 `!!help`：至少给出阶段与摘要，详情看 `plugin info`。
        let failures = self.failures();
        if !failures.is_empty() {
            let command_count = failures
                .iter()
                .filter(|failure| failure.stage == "command")
                .count();
            if command_count > 0 {
                let mut plugin_ids: Vec<&str> = failures
                    .iter()
                    .filter(|failure| failure.stage == "command")
                    .map(|failure| failure.plugin_id.as_str())
                    .collect();
                plugin_ids.sort_unstable();
                plugin_ids.dedup();
                lines.push(format!(
                    "插件命令注册/执行失败：{command_count} 条（阶段 `command`；涉及插件：{}；用 `!!atlas plugin info <id>` 查看最近错误）",
                    plugin_ids.join(", ")
                ));
                if let Some(last) = failures
                    .iter()
                    .rev()
                    .find(|failure| failure.stage == "command")
                {
                    let summary: String = last.message.chars().take(120).collect();
                    lines.push(format!(
                        "最近命令失败：插件 `{}` [{}] {summary}",
                        last.plugin_id, last.stage
                    ));
                }
            }
            let task_gate_count = failures
                .iter()
                .filter(|failure| failure.stage == "task" || failure.stage == "gate")
                .count();
            if task_gate_count > 0 {
                let mut plugin_ids: Vec<&str> = failures
                    .iter()
                    .filter(|failure| failure.stage == "task" || failure.stage == "gate")
                    .map(|failure| failure.plugin_id.as_str())
                    .collect();
                plugin_ids.sort_unstable();
                plugin_ids.dedup();
                lines.push(format!(
                    "插件任务/裁决失败：{task_gate_count} 条（阶段 task/gate；涉及插件：{}；用 `!!atlas plugin info <id>` 查看最近错误）",
                    plugin_ids.join(", ")
                ));
            }
            let other_count = failures.len() - command_count - task_gate_count;
            if other_count > 0 {
                lines.push(format!(
                    "其他插件失败：{other_count} 条（阶段 event/load/permission 等；用 `!!atlas plugin info <id>` 查看）"
                ));
            }
        }
        lines
    }

    /// 执行器运行统计快照（trap 次数、回调次数与累计耗时等；FR-OPS-06）。
    pub fn runtime_stats(&self) -> RuntimeStats {
        self.runtime.runtime_stats()
    }

    /// (已加载数量, 已安装数量)。
    pub fn counts(&mut self) -> (usize, usize) {
        self.refresh();
        (self.loaded.len(), self.installed.len())
    }
}

impl PluginControl for PluginHost {
    fn plugin_list(&mut self) -> PluginControlOutcome {
        self.list()
    }

    fn plugin_info(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.info(plugin_id)
    }

    fn plugin_load(&mut self, file_name: &str) -> PluginControlOutcome {
        self.load(file_name)
    }

    fn plugin_enable(&mut self, file_name: &str) -> PluginControlOutcome {
        self.enable(file_name)
    }

    fn plugin_reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.reload(plugin_id)
    }

    fn plugin_unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.unload(plugin_id)
    }

    fn plugin_disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.disable(plugin_id)
    }

    fn plugin_reloadall(&mut self) -> PluginControlOutcome {
        self.reload_all()
    }

    fn plugin_reload_changed(&mut self) -> PluginControlOutcome {
        self.reload_changed()
    }

    fn plugin_help(&mut self) -> Vec<String> {
        self.help_lines()
    }

    fn plugin_counts(&mut self) -> (usize, usize) {
        self.counts()
    }

    fn plugin_event_failures(&mut self) -> Vec<String> {
        self.event_failure_lines()
    }

    fn plugin_take_logs(&mut self) -> Vec<(String, i32, String)> {
        self.take_logs()
            .into_iter()
            .map(|line| (line.plugin_id, line.level, line.message))
            .collect()
    }

    fn plugin_commands(&mut self) -> Vec<PluginCommandInfo> {
        self.registered_commands()
    }

    fn plugin_execute_command(
        &mut self,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        self.execute_command(name, args, source_level, source)
    }

    fn plugin_suggest(&mut self, name: &str, args_prefix: &str) -> Vec<String> {
        self.suggest_args(name, args_prefix)
    }

    fn plugin_take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        self.take_server_writes()
    }

    fn plugin_take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        self.take_permission_updates()
    }

    fn plugin_poll_timers(&mut self, now_ms: u64) -> Vec<String> {
        self.poll_timers(now_ms)
    }

    fn plugin_gate_decide(&mut self, event: &str, context: &str) -> Option<bool> {
        self.gate_decide(event, context)
    }

    fn plugin_take_cancelled_events(&mut self) -> Vec<(String, String)> {
        self.take_cancelled_events()
    }

    fn plugin_take_emitted_events(&mut self) -> Vec<PluginEmittedEvent> {
        self.take_emitted_events()
    }

    fn plugin_take_permission_events(&mut self) -> Vec<String> {
        self.take_permission_events()
    }

    fn plugin_service_rpc(&mut self) -> Vec<String> {
        self.service_rpc()
    }

    fn plugin_service_background(&mut self) -> Vec<String> {
        self.service_background()
    }
}

#[cfg(test)]
mod failure_history_tests {
    use super::*;

    fn make_host(path: Option<&std::path::Path>) -> PluginHost {
        let host = PluginHost::new(Vec::new(), Box::new(StubRuntime::new()));
        match path {
            Some(path) => host.with_failure_store(path),
            None => host,
        }
    }

    #[test]
    fn failure_window_is_bounded_and_cursor_tracks_rolling_sequence() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!(
                "atlas-plugin-failure-window-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("failures.log");
        let mut host = make_host(Some(&store));
        let mut cursor = host.failure_sequence();
        for index in 0..(MAX_PERSISTED_FAILURES + 17) {
            host.push_failure(PluginFailure {
                plugin_id: "demo".to_owned(),
                stage: "event",
                message: format!("failure-{index}"),
            });
            let new_lines = host.event_failure_lines_since(cursor);
            assert_eq!(
                new_lines.len(),
                1,
                "每条新失败恰好增量消费一次 (index={index})"
            );
            assert!(
                new_lines[0].contains(&format!("failure-{index}")),
                "{new_lines:?}"
            );
            let next = host.failure_sequence();
            assert_eq!(next, cursor + 1);
            cursor = next;
        }
        assert_eq!(host.failures().len(), MAX_PERSISTED_FAILURES);
        assert_eq!(
            host.failure_sequence(),
            (MAX_PERSISTED_FAILURES + 17) as u64
        );
        // 最旧条目已被挤出，窗口保留的是最后 200 条；消费过的游标不会重复返回。
        let recent = host.failures_since(cursor - 3);
        assert_eq!(recent.len(), 3);
        assert!(recent[0].message.contains("failure-214"), "{recent:?}");
        assert!(host.event_failure_lines_since(cursor).is_empty());
        // 重新加载把持久化文件与历史起点对齐，且超过 200 行的旧文件也只保留最新窗口。
        drop(host);
        let loaded = make_host(Some(&store));
        assert_eq!(loaded.failures().len(), MAX_PERSISTED_FAILURES);
        assert_eq!(loaded.historical_failure_count(), MAX_PERSISTED_FAILURES);
        assert_eq!(loaded.failure_sequence(), MAX_PERSISTED_FAILURES as u64);
        assert_eq!(loaded.failures()[0].message, "failure-17");
        let mut oversized = std::fs::read_to_string(&store).unwrap();
        for index in 0..250 {
            oversized.push_str(&format!("event\tdemo\told-{index}\n"));
        }
        std::fs::write(&store, oversized).unwrap();
        let trimmed = make_host(Some(&store));
        assert_eq!(trimmed.historical_failure_count(), MAX_PERSISTED_FAILURES);
        assert_eq!(trimmed.failure_sequence(), MAX_PERSISTED_FAILURES as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
