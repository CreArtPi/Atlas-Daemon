//! 真正的 WASM 插件执行器（wasmtime；S0 第 3 条线结论的 M1 实现）。
//!
//! 阶段：**原型 ABI v1**（原生插件 API 的完整形态待 host API 增量；此处先让 `.wasm` 真正执行起来）。
//! 数据与配额策略来自 `spike/wasm-host/REPORT.md`：
//! - 1 个 `Store`+`Instance`/插件；`Store` 保留宿主状态（句柄表、日志），trap 后惰性重建实例；
//! - 大 payload 不走线性内存：事件名与事件载荷放进宿主句柄表，经导入函数按需读取；
//! - 配额：内存 `StoreLimits`、每次回调 fuel 预算 + epoch deadline（墙钟看门狗）、
//!   `max_wasm_stack`（调用深度/栈）、句柄数上限（`max_handles`，事件回调固定占 2 个句柄）；
//! - trap / 非零返回码 / 非法导出均映射为 `PluginError`（由 `PluginHost` 记录到 `failures`）。
//!
//! ## 原型 ABI v1 + 命令/配置扩展（草案，后续由原生插件 API/SDK 取代）
//!
//! 导入模块 `"atlas"`：
//! - `handle_len(handle: i64) -> i32`：句柄字节数；无效句柄返回 `-1`；
//! - `handle_read(handle: i64, offset: i32, dst: i32, len: i32) -> i32`：把句柄数据从 `offset` 起
//!   最多 `len` 字节复制到 guest 线性内存 `dst` 处，返回实际复制字节数；无效句柄 `-1`、参数/内存越界 `-2`；
//! - `log(level: i32, ptr: i32, len: i32) -> i32`：记录一条插件日志（UTF-8）；0=info、1=warn、2=error；
//! - `register_command_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, desc_ptr, desc_len, level) -> i32`：
//!   注册插件命令，完整触发词 = `prefix + name`（如 `prefix="!!"` + `name="pb"` → `!!pb`；`@` + `foo` → `@foo`；
//!   `@@` + `bar` → `@@bar`）；需 manifest 声明 `command.register`；`register_command` 返回 `0` 仅表示入队，
//!   权限/前缀与名称合法性/保留命名空间/重名由宿主在回调结束后的 drain 校验（失败记 `stage="command"`）；
//! - `register_command(name_ptr, name_len, desc_ptr, desc_len, level) -> i32`（旧 ABI 兼容）：等价于前缀 `!!`
//!   （**不再**挂到 `!!atlas` 下），例如 `register_command("pb", ...)` → 触发词 `!!pb`；
//! - `set_command_args_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, spec_ptr, spec_len) -> i32`：
//!   为已注册命令（按 `prefix + name` 归属校验）声明参数规格（`<player> [count:1|2|3]` 形式；宿主据此校验
//!   参数数量、生成用法并补全候选）；规格非法返回 `-2`；
//! - `set_command_args(name_ptr, name_len, spec_ptr, spec_len) -> i32`（旧 ABI 兼容）：等价于前缀 `!!`；
//! - `reply(ptr: i32, len: i32) -> i32`：在命令回调中追加一行回复（UTF-8）；
//! - `config_get(key_ptr, key_len, out_ptr, out_len) -> i32`：读本插件配置标量（`config/<plugin_id>/config.yml`；
//!   需 `config.read`）；返回值的 UTF-8 字节长度（`>=0`；`out_ptr != 0 && out_len >= len` 时写入），
//!   键不存在/非标量 `-1`、参数非法 `-2`、权限不足 `-3`（记录 `permission` 违规）、存储不可用 `-4`；
//! - `config_set(key_ptr, key_len, value_ptr, value_len) -> i32`：写本插件配置（字符串值；需 `config.write`；
//!   键为点分路径 `[A-Za-z0-9_-]+` 每段、最多 8 层；值 ≤64 KiB；原子写入）；成功 `0`，错误码同上；
//! - `permission_level(name_ptr, name_len) -> i32`：查询来源权限等级（需 `permission.read`）；
//!   `name` 为 `console`、`plugin:<id>`、`remote:<principal>` 或玩家名；返回 0–4；
//!   `-1` 参数非法、`-2` 权限不足（记录 `permission` 违规）、`-3` 尚无权限快照；
//! - `event_field(field_ptr, field_len, out_ptr, out_len) -> i32`：读取当前事件的结构化字段
//!   （在事件回调内有效；`out_ptr != 0 && out_len >= 长度` 时写入，否则只返回长度；字段不存在/不在
//!   事件回调中 `-1`、参数非法 `-2`）。字段：`kind`（`none`/`info`/`player`/`plugin`/`text`）、
//!   `info.raw`、`info.message`、`info.source`（`server`/`user`）、`info.player`、
//!   `player.name`、`plugin.id`、`text.value`；事件句柄 1 的文本载荷保留作兼容；
//! - `subscribe(pattern_ptr, pattern_len) -> i32`：声明只接收匹配的事件（需 `event.listen`）；
//!   `pattern` 为精确事件名、`*`（全部）或尾部通配（`mcdr.*`、`mcdr.player_*`）；可多次调用累加；未调用则接收全部事件；
//! - `config_get_int(key_ptr, key_len, out_ptr) -> i32`：读整数配置（`Int` 或可解析为 i64 的字符串）；
//!   把 8 字节小端 i64 写入 `out_ptr`；成功 `0`、缺失 `-1`、类型不符/参数非法 `-2`、权限 `-3`、存储 `-4`；
//! - `config_get_bool(key_ptr, key_len) -> i32`：读布尔配置（`Bool` 或 `"true"`/`"false"` 字符串）；
//!   返回 `1`/`0`；缺失 `-1`、类型不符/参数非法 `-2`、权限 `-3`、存储 `-4`；
//! - `config_set_int(key_ptr, key_len, value: i64) -> i32` / `config_set_bool(key_ptr, key_len, value: i32)`：
//!   写入带类型的配置值（`Int` / `Bool`）；成功 `0`、错误码同上（`-2` 含 value 非 0/1）。
//!   manifest 可声明 `config` 默认值映射；加载时合并进 `<config>/<plugin_id>/config.yml`（仅补缺失键）；
//! - P0 新增（详见 USAGE §5.3.2）：`now_ms() -> i64`；`schedule(delay_ms, payload) -> i32` / `cancel(task_id) -> i32`
//!   （需 `task.spawn`）；`server_write(ptr, len) -> i32`（需 `server.write`）；`permission_set(name, level) -> i32`
//!   （需 `permission.write`）；`config_get_json` / `config_set_json` / `config_remove`（对象/数组 JSON 与删除）；
//!   `event_cancel() -> i32`（需 `event.listen`，仅事件回调内，阻止后续插件收到该事件）；
//! - P19 新增（FR-CAP-03）：`WasmRuntime::with_data_quota_bytes` 为单插件数据目录设置总配额
//!   （`plugin_data_quota_mb`；`file_write`/`store_set_json` 写前检查，超限返回 `-5`；0/未设为禁用）；
//! - P16 新增（详见 USAGE §5.3.2/§11.20）：系统信息 `sysinfo(out_ptr, out_len) -> i32`（需 `system.read`；
//!   由宿主 `sysinfo` 0.31 采集：host/os/kernel/distribution、cpu（cores/global_usage_percent/brand，采样约 100ms）、
//!   memory/swap、uptime_seconds、load_average、processes、node（pid/os/arch/version）；返回 JSON（≤64 KiB）；
//!   阻塞约 100ms；CPU 占用为宿主节点进程所在机器的整体值，非游戏服务端进程单独统计）；
//! - P15 新增（详见 USAGE §5.3.2/§11.19）：CBOR 结构化载荷——`cbor_from_json(json, out, out_len)` /
//!   `cbor_to_json(cbor, out, out_len)`（JSON 子集 ↔ CBOR 结构；≤8192 字节；无权限；`-2` 非法、`-6` 缓冲不足）；
//!   `emit_event_cbor(name, cbor)`（需 `event.listen`；校验 CBOR 合法；事件以 `EventPayload::Cbor` 派发；
//!   订阅/事件字段：`kind=cbor`、`cbor.hex`、`cbor.byte_length`、payload 文本 `cbor:<hex>`；需先注册事件名）；
//!   `file_delete_external` / `file_list_external`（需 `files.external`；仅允许根目录 `file_allowed_roots` 内；
//!   绝对路径、禁 `..`、规范路径校验防符号链接逃逸；单文件 ≤1 MiB、列表 ≤256 项；`-1` 缺失、`-2` 路径非法/是目录、
//!   `-4` IO、`-5` 不在允许目录、`-6` 输出缓冲不足）；
//! - P11 新增（详见 USAGE §5.3.2/§11.14）：后台异步 HTTP `http_request_async(method, url, headers, body) -> i32`
//!   （需 `http.request`；入队即返回 `0`，≤4 请求/回调；后台线程执行；完成时向调用方直接投递 `atlas.http_response`
//!   事件（`EventPayload::Text` JSON `{"id","ok","response"|"error"}`））；HTTPS 经系统 `curl`（`https://` 且主机在
//!   允许列表；无 TLS 库依赖；无 curl/校验失败返回 `-4`）；
//! - P10 新增（详见 USAGE §5.3.2/§11.13）：插件间 RPC——`rpc_export(method) -> i32`（需 `rpc.export`；≤64 方法/回调）、
//!   `call_plugin(target, method, payload) -> i32`（需 `rpc.call`；目标插件 ID `[a-z][a-z0-9_]*`；≤16 调用/回调；
//!   payload ≤8192；`0` 入队）；目标插件导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`，用 `atlas.reply`
//!   返回结果；控制循环处理队列并把 `atlas.rpc_reply`（`EventPayload::Text` JSON）直接投递给调用方；
//! - P9 新增（详见 USAGE §5.3.2/§11.12）：`http_request(method, url, headers, body, out, out_len) -> i32`
//!   （需 `http.request`；仅明文 `http://`；主机须在允许列表 `http_allowed_hosts`；同步阻塞、超时 5s、
//!   请求体 ≤64 KiB、响应体 ≤256 KiB；返回 JSON `{"status","headers","body"}`；`-2` 参数/URL、`-3` 权限、
//!   `-4` 网络/解析、`-5` 不在允许列表、`-6` 输出缓冲不足）；
//! - P8 新增（详见 USAGE §5.3.2/§11.11）：事件修改与全局取消——`event_set_payload(ptr, len) -> i32`
//!   （事件回调内把生效载荷改为 `Text`；len=0 → `None`；≤8192 字节）、`event_set_info_message(ptr, len) -> i32`
//!   （当前生效载荷为 `Info` 时替换 `message`，保留 raw/source/player）；均需 `event.listen`；`-1` 不在事件回调/
//!   载荷非 `Info`、`-2` 超长、`-3` 权限。`event_cancel()` 现为**全局取消**：阻止后续插件与后续事件总线监听器
//!   （插件转发优先级 500，先于默认 1000 的 CLI 打印/日志采集等）；
//! - P5 新增（详见 USAGE §5.3.2/§11.8）：`player_info(name, out, out_len) -> i32`（玩家信息 JSON
//!   `{"name","uuid","online"}`；UUID 来自 usercache 快照；无权限要求；名称 1–32 字节无空白/控制字符）；
//! - P4 新增（详见 USAGE §5.3.2/§11.7）：沙箱文件 API `file_write(path, data)` / `file_read(path, out, out_len)` /
//!   `file_delete(path)` / `file_list(dir, out, out_len)`（根目录 `<data_dir>/<plugin_id>/files/`；需 `files.read`/`files.write`；
//!   相对路径 1–8 段 `[A-Za-z0-9_.-]`、单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB（`-5`）；错误码同 KV）；
//! - P3 新增（详见 USAGE §5.3.2/§11.6）：`register_event(name) -> i32`（注册自定义事件名，需 `event.listen`）、
//!   `emit_event(name, payload) -> i32`（派发自定义事件，需 `event.listen`；payload ≤8192 字节；单回调 ≤32 条）；
//!   事件名 1–64 字节 `[A-Za-z0-9_.:-]`，不得为内置 `mcdr.*` 或保留前缀 `mcdr.`/`atlas.`；未注册即派发记 `event` 失败；
//! - P2 新增（详见 USAGE §5.3.2/§11.5）：`store_get_json` / `store_set_json` / `store_delete` / `store_keys`
//!   （插件私有 KV 存储 `<data_dir>/<plugin_id>/store.json`；需 `storage.read`/`storage.write`；≤256 键、
//!   单值 ≤64 KiB、总量 ≤1 MiB；错误码 `-1` 缺失、`-2` 参数/JSON 非法、`-3` 权限、`-4` 存储不可用、`-5` 配额超限）；
//! - P1 新增（详见 USAGE §5.3.2/§11.4）：`schedule_every(interval_ms, payload) -> i32`（周期任务，需 `task.spawn`）、
//!   `event_time_ms() -> i64`（事件回调内宿主接收时间，外部 `-1`）、`server_status(out_ptr, out_len) -> i32`、
//!   `online_players(out_ptr, out_len) -> i32`（节点运行时快照 JSON）；另派发 `mcdr.plugin_loaded`/
//!   `mcdr.plugin_unloaded`（payload `plugin:<id>`）与 `mcdr.mcdr_start`（`run` 启动时）。
//!
//! 导出：
//! - `atlas_on_event(name_handle: i64, payload_handle: i64) -> i32`：事件回调；`payload_handle` 为载荷文本：
//!   `none` / `info:<message>` / `player:<name>` / `text:<text>` / `plugin:<id>`；
//! - `atlas_on_command(name_handle: i64, args_handle: i64, level: i32, source_handle: i64) -> i32`：
//!   命令回调（`name` 为**完整触发词**，如 `!!pb`、`@foo`、`@@bar`；`args` 为触发词之后的原始参数文本；
//!   `level` 为调用者权限等级（0–4），`source` 为 `console` 或玩家名）；
//! - `atlas_on_event` 与 `atlas_on_command` **至少导出其一**；`atlas_on_load`/`atlas_on_unload` 可选；
//!   返回 `0` 表示成功，非零为插件错误码；
//! - P0 可选导出：`atlas_on_complete(name_handle, args_handle) -> i32`（动态补全，候选经 `reply`）、
//!   `atlas_on_timer(task_id: i32, payload_handle: i64) -> i32`（定时任务）、
//!   `atlas_on_gate(name_handle, context_handle) -> i32`（阻塞型事件裁决：0=放行/1=拒绝/2=弃权，需 `gate.decide`）。
//!
//! 句柄在**单次回调内**有效（每次回调前清空）；事件回调占 2 个句柄（name、payload），命令回调占 3 个
//! （name、args、source）；配置 API 直接用线性内存指针/长度。

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_core::cbor::Cbor;
use atlas_core::command::{CommandSource, PermissionResolver};
use atlas_core::config::{Config as PluginConfig, ConfigValue};
use atlas_core::event::{Event, EventPayload, InfoSource};
use atlas_core::permission::PermissionFile;
use atlas_core::plugin::{PluginPermissionUpdate, PluginServerWrite};
use wasmtime::{
    AsContextMut, Caller, Config, Engine, Extern, Instance, Linker, Module, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc, WasmParams, WasmResults,
};

use crate::command_args;
use crate::host::{
    CancelledTask, CapabilityViolation, CommandArgsUpdate, CommandRegistration,
    CustomEventRegistration, EmittedEvent, PluginLogLine, PluginRuntime, RuntimeSnapshot,
    RuntimeStats, ScheduledTask, SubscriptionUpdate,
};
use crate::manifest::{PluginError, PluginLimits, PluginManifest, DEPRECATED_HOST_IMPORTS};

/// 插件日志级别（原型 ABI v1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info = 0,
    Warn = 1,
    Error = 2,
}

/// 一条插件日志（`atlas.log` 导入函数产生；与宿主 [`PluginLogLine`] 同型，供宿主收集/诊断）。
pub type PluginLog = PluginLogLine;

/// 执行器统计（供诊断/测试）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WasmRuntimeStats {
    pub loads: u64,
    pub unloads: u64,
    pub events_ok: u64,
    pub events_failed: u64,
    pub commands_ok: u64,
    pub commands_failed: u64,
    pub traps: u64,
    pub rebuilds: u64,
    /// 事件回调累计耗时（微秒；FR-OPS-06）。
    pub event_time_us: u64,
    /// 命令回调累计耗时（微秒；FR-OPS-06）。
    pub command_time_us: u64,
}

/// WASM 执行器配额配置（占位默认值，待 FR-PLG-15 定稿；均可在配置/插件 manifest 中收紧）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmRuntimeConfig {
    /// 单插件线性内存上限（字节）。
    pub memory_limit_bytes: usize,
    /// 表元素上限（间接调用表）。
    pub table_elements: usize,
    /// 单次回调 fuel 预算（确定性指令计数；S0 实测 5,000,000 ≈ 0.87 ms）。
    pub fuel_per_call: u64,
    /// epoch ticker 周期（毫秒）。
    pub epoch_tick_ms: u64,
    /// 单次回调的 epoch deadline（tick 数；墙钟看门狗）。
    pub epoch_deadline_ticks: u64,
    /// wasm 栈上限（字节；约束调用深度）。
    pub max_wasm_stack_bytes: usize,
    /// 单次回调可用句柄数上限（事件回调固定占 2 个）。
    pub max_handles: usize,
}

impl Default for WasmRuntimeConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 64 * 1024 * 1024,
            table_elements: 1024,
            fuel_per_call: 50_000_000,
            epoch_tick_ms: 5,
            epoch_deadline_ticks: 4,
            max_wasm_stack_bytes: 512 * 1024,
            max_handles: 64,
        }
    }
}

impl WasmRuntimeConfig {
    fn validate(&self) -> Result<(), PluginError> {
        if self.memory_limit_bytes == 0 {
            return Err(PluginError::Io("WASM 内存上限不能为 0".to_owned()));
        }
        if self.fuel_per_call == 0 {
            return Err(PluginError::Io("WASM fuel 预算不能为 0".to_owned()));
        }
        if self.epoch_tick_ms == 0 || self.epoch_deadline_ticks == 0 {
            return Err(PluginError::Io(
                "WASM epoch tick / deadline 不能为 0".to_owned(),
            ));
        }
        if self.max_wasm_stack_bytes < 32 * 1024 {
            return Err(PluginError::Io("WASM 栈上限不得小于 32 KiB".to_owned()));
        }
        if self.max_handles < 2 {
            return Err(PluginError::Io(
                "WASM 句柄上限至少为 2（事件名 + 载荷）".to_owned(),
            ));
        }
        Ok(())
    }
}

struct LogEntry {
    level: i32,
    message: String,
}

/// 每个插件 Store 的宿主状态：句柄表、待收集日志/命令注册/命令回复、配额限制器。
struct WasmState {
    handles: Vec<Vec<u8>>,
    logs: Vec<LogEntry>,
    /// `atlas.register_command(_with_prefix)` 暂存的命令注册 `(prefix, name, description, level)`。
    registrations: Vec<(String, String, String, u8)>,
    /// `atlas.reply` 在本次命令回调中产生的回复行。
    replies: Vec<String>,
    /// 插件 manifest 声明的权限（`config.read`/`config.write` 等）。
    permissions: Vec<String>,
    /// 本插件配置文件路径（`<config_dir>/<plugin_id>/config.yml`）；未启用配置存储时为 `None`。
    config_path: Option<PathBuf>,
    /// 本插件私有 KV 存储文件路径（`<data_dir>/<plugin_id>/store.json`）；未启用数据目录时为 `None`。
    data_path: Option<PathBuf>,
    /// 本插件沙箱文件根目录（`<data_dir>/<plugin_id>/files/`）；未启用数据目录时为 `None`。
    files_root: Option<PathBuf>,
    /// 单插件数据目录总配额（字节；FR-CAP-03）；`None` 表示不额外限制。
    data_quota_bytes: Option<u64>,
    /// 本次回调中因未声明权限被拒绝的 host API 调用 `(capability, api)`。
    violations: Vec<(&'static str, &'static str)>,
    /// 权限快照（`atlas.permission_level` 查询用；宿主在权限变化后同步）。
    permission_file: Option<PermissionFile>,
    /// 当前正在回调的事件载荷（`atlas.event_field` 用；仅事件回调期间为 `Some`）。
    event_payload: Option<EventPayload>,
    /// `atlas.subscribe` 注册的事件订阅模式（空 = 接收全部事件）。
    subscriptions: Vec<String>,
    /// `atlas.set_command_args(_with_prefix)` 暂存的命令参数规格 `(prefix, name, 规格文本)`。
    command_args: Vec<(String, String, String)>,
    /// `atlas.server_write` 暂存的服务端控制台命令（一次回调内累积）。
    server_writes: Vec<String>,
    /// `atlas.permission_set` 暂存的权限修改 `(玩家名, 等级)`。
    permission_updates: Vec<(String, u8)>,
    /// 定时任务自增 ID（`atlas.schedule` 返回）。
    next_task_id: i32,
    /// `atlas.schedule`/`schedule_every` 暂存的定时任务 `(task_id, delay_ms/interval_ms, payload, repeat)`。
    scheduled_tasks: Vec<(i32, i64, String, bool)>,
    /// `atlas.cancel` 暂存的任务取消 ID。
    cancelled_tasks: Vec<i32>,
    /// 当前事件回调中是否调用了 `atlas.event_cancel`。
    event_cancelled: bool,
    /// 当前事件回调中是否修改了事件载荷（`event_set_payload` / `event_set_info_message`）。
    event_payload_modified: bool,
    /// `event_set_payload` 暂存的新载荷（`None` 表示 `Some(None)` 以外的未设置；置 None 用 modified 标记）。
    event_pending_payload: Option<EventPayload>,
    /// `event_set_info_message` 暂存的新消息。
    event_pending_message: Option<String>,
    /// `atlas.register_event` 暂存的自定义事件名。
    custom_event_registrations: Vec<String>,
    /// `atlas.emit_event` 暂存的自定义事件 `(name, payload)`。
    emitted_events: Vec<(String, String)>,
    /// `atlas.emit_event_cbor` 暂存的 CBOR 自定义事件 `(name, bytes)`。
    emitted_cbor_events: Vec<(String, Vec<u8>)>,
    /// `atlas.rpc_export` 暂存的方法名。
    rpc_exports: Vec<String>,
    /// `atlas.call_plugin` 暂存的调用 `(target, method, payload)`。
    rpc_calls: Vec<(String, String, String)>,
    /// `atlas.http_request_async` 暂存的后台请求 `(method, url, headers, body)`。
    async_http_requests: Vec<(String, String, String, Vec<u8>)>,
    /// HTTP 允许主机列表（小写；`*` 任意；空 = 全部拒绝）。
    http_allowed_hosts: Vec<String>,
    /// 沙箱外文件允许访问的根目录（空 = 全部拒绝）。
    file_allowed_roots: Vec<PathBuf>,
    /// 当前事件回调的宿主接收时间（Unix 毫秒；`atlas.event_time_ms` 用；不在事件回调中为 0）。
    event_time_ms: i64,
    /// 节点运行时快照（`atlas.server_status` / `atlas.online_players`；由控制循环同步）。
    runtime_snapshot: RuntimeSnapshot,
    /// epoch deadline 增量（宿主内做阻塞 I/O 后据此重新布防，避免 I/O 耗时触发 Interrupt）。
    epoch_deadline_ticks: u64,
    limits: StoreLimits,
}

/// 插件的 wasmtime 实例（`Store` 保留宿主状态；trap 后由 `needs_rebuild` 标记惰性重建）。
struct WasmInstance {
    module: Module,
    store: Store<WasmState>,
    /// 该插件生效的配额（宿主上限经 manifest.limits 收紧后的结果；FR-PLG-15）。
    config: WasmRuntimeConfig,
    on_event: Option<TypedFunc<(i64, i64), i32>>,
    on_load: Option<TypedFunc<(), i32>>,
    on_unload: Option<TypedFunc<(), i32>>,
    on_command: Option<TypedFunc<(i64, i64, i32, i64), i32>>,
    on_complete: Option<TypedFunc<(i64, i64), i32>>,
    on_timer: Option<TypedFunc<(i32, i64), i32>>,
    on_gate: Option<TypedFunc<(i64, i64), i32>>,
    on_rpc: Option<TypedFunc<(i64, i64), i32>>,
    needs_rebuild: bool,
}

/// epoch ticker：按周期推进引擎 epoch；Drop 时停止并回收线程。
struct EpochTicker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EpochTicker {
    fn start(engine: Engine, tick_ms: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(tick_ms.max(1)));
                engine.increment_epoch();
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn config_engine(config: &WasmRuntimeConfig) -> Result<Engine, PluginError> {
    let mut wasm_config = Config::new();
    wasm_config.epoch_interruption(true);
    wasm_config.consume_fuel(true);
    wasm_config.max_wasm_stack(config.max_wasm_stack_bytes);
    Engine::new(&wasm_config).map_err(|error| wasm_error("创建引擎", error))
}

fn wasm_error(context: &str, error: wasmtime::Error) -> PluginError {
    let kind = error
        .downcast_ref::<Trap>()
        .map(|trap| format!("{trap:?}"))
        .unwrap_or_else(|| "Error".to_owned());
    PluginError::Io(format!("{context} 失败：{kind}: {error}"))
}

fn trap_kind(error: &wasmtime::Error) -> Option<String> {
    error.downcast_ref::<Trap>().map(|trap| format!("{trap:?}"))
}

/// 从 guest 线性内存读取 UTF-8 字符串。
fn read_guest_string(caller: &mut Caller<'_, WasmState>, ptr: i32, len: i32) -> Option<String> {
    if ptr < 0 || len < 0 {
        return None;
    }
    let memory = caller.get_export("memory").and_then(Extern::into_memory)?;
    let (ptr, len) = (ptr as usize, len as usize);
    let end = ptr.checked_add(len)?;
    let data = memory.data(&*caller);
    if end > data.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&data[ptr..end]).into_owned())
}

/// 从 guest 线性内存读取原始字节。
fn read_guest_bytes(caller: &mut Caller<'_, WasmState>, ptr: i32, len: i32) -> Option<Vec<u8>> {
    if ptr < 0 || len < 0 {
        return None;
    }
    let memory = caller.get_export("memory").and_then(Extern::into_memory)?;
    let (ptr, len) = (ptr as usize, len as usize);
    let end = ptr.checked_add(len)?;
    let data = memory.data(&*caller);
    if end > data.len() {
        return None;
    }
    Some(data[ptr..end].to_vec())
}

/// 把字节写入 guest 线性内存；越界或内存不存在返回 `false`。
fn write_guest_bytes(caller: &mut Caller<'_, WasmState>, ptr: i32, bytes: &[u8]) -> bool {
    if ptr < 0 {
        return false;
    }
    let Some(memory) = caller.get_export("memory").and_then(Extern::into_memory) else {
        return false;
    };
    let start = ptr as usize;
    let Some(end) = start.checked_add(bytes.len()) else {
        return false;
    };
    let data = memory.data_mut(&mut *caller);
    if end > data.len() {
        return false;
    }
    data[start..end].copy_from_slice(bytes);
    true
}

/// 校验插件配置键：点分路径，每段 `[A-Za-z0-9_-]+`，最多 8 层、总长 ≤128。
fn validate_config_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 128 {
        return Err("键长度必须为 1–128".to_owned());
    }
    let segments: Vec<&str> = key.split('.').collect();
    if segments.len() > 8 {
        return Err("键最多 8 层".to_owned());
    }
    for segment in segments {
        if segment.is_empty() || segment.len() > 64 {
            return Err("键段非法".to_owned());
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err("键段仅允许字母、数字、下划线、连字符".to_owned());
        }
    }
    Ok(())
}

/// 读取插件配置；文件不存在视为空配置。解析失败返回错误（调用方映射为 `-4`）。
fn load_plugin_config(path: &Path) -> Result<PluginConfig, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => PluginConfig::parse(&text).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PluginConfig::default()),
        Err(error) => Err(error.to_string()),
    }
}

/// 原子写插件配置（同目录临时文件 + rename，保留原文件直到写入完成）。
fn save_plugin_config(path: &Path, config: &PluginConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let tmp = path.with_extension("yml.tmp");
    std::fs::write(&tmp, config.to_yaml()).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, path).map_err(|error| error.to_string())?;
    Ok(())
}

/// 标量配置值转文本；Null/List/Map 不支持（`config_get` 返回 `-1`）。
fn config_value_text(value: &ConfigValue) -> Option<String> {
    match value {
        ConfigValue::Str(text) => Some(text.clone()),
        ConfigValue::Int(number) => Some(number.to_string()),
        ConfigValue::Float(number) => Some(number.to_string()),
        ConfigValue::Bool(flag) => Some(flag.to_string()),
        ConfigValue::Null | ConfigValue::List(_) | ConfigValue::Map(_) => None,
    }
}

/// 把 `atlas.permission_level` 的来源名解析为 `CommandSource`。
fn permission_source_from_name(name: &str) -> CommandSource {
    if name == "console" {
        return CommandSource::Console;
    }
    if let Some(id) = name.strip_prefix("plugin:") {
        return CommandSource::Plugin(id.to_owned());
    }
    if let Some(principal) = name.strip_prefix("remote:") {
        return CommandSource::Remote {
            principal: principal.to_owned(),
        };
    }
    CommandSource::Player(name.to_owned())
}

/// 结构化事件字段取值（`atlas.event_field`）；字段不存在或与载荷类型不匹配返回 `None`。
fn event_field_value(payload: &EventPayload, field: &str) -> Option<String> {
    match field {
        "kind" => Some(
            match payload {
                EventPayload::None => "none",
                EventPayload::Info(_) => "info",
                EventPayload::Player { .. } => "player",
                EventPayload::Plugin { .. } => "plugin",
                EventPayload::Text(_) => "text",
                EventPayload::Cbor(_) => "cbor",
            }
            .to_owned(),
        ),
        "info.raw" => match payload {
            EventPayload::Info(info) => Some(info.raw.clone()),
            _ => None,
        },
        "info.message" => match payload {
            EventPayload::Info(info) => Some(info.message.clone()),
            _ => None,
        },
        "info.source" => match payload {
            EventPayload::Info(info) => Some(
                match info.source {
                    InfoSource::Server => "server",
                    InfoSource::User => "user",
                }
                .to_owned(),
            ),
            _ => None,
        },
        "info.player" => match payload {
            EventPayload::Info(info) => info.player.clone(),
            _ => None,
        },
        "player.name" => match payload {
            EventPayload::Player { name } => Some(name.clone()),
            _ => None,
        },
        "plugin.id" => match payload {
            EventPayload::Plugin { id } => Some(id.clone()),
            _ => None,
        },
        "text.value" => match payload {
            EventPayload::Text(text) => Some(text.clone()),
            _ => None,
        },
        "cbor.hex" => match payload {
            EventPayload::Cbor(bytes) => Some(hex_encode(bytes)),
            _ => None,
        },
        "cbor.byte_length" => match payload {
            EventPayload::Cbor(bytes) => Some(bytes.len().to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// 校验事件订阅模式：`*`（全部）、`mcdr.*`/`mcdr.player_*` 尾部通配，或精确事件名（字母数字与 `_`/`-`/`.`）。
fn validate_subscription_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.len() > 128 {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        if prefix.is_empty() {
            return false;
        }
        return prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
    }
    if pattern.contains('*') {
        return false;
    }
    pattern
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

/// 订阅模式是否匹配事件名（`*`、`prefix.*`、精确名）。
pub fn subscription_matches(patterns: &[String], event_name: &str) -> bool {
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

/// 读取插件配置值（权限/键校验/存储/epoch 重布）；`Err(code)` 为错误返回码，`Ok(None)` 键缺失。
fn config_read_value(
    caller: &mut Caller<'_, WasmState>,
    key_ptr: i32,
    key_len: i32,
    capability: &'static str,
    api: &'static str,
) -> Result<Option<ConfigValue>, i32> {
    let Some(key) = read_guest_string(caller, key_ptr, key_len) else {
        return Err(-2);
    };
    if validate_config_key(&key).is_err() {
        return Err(-2);
    }
    let deadline_ticks = caller.data().epoch_deadline_ticks;
    let state = caller.data_mut();
    if !state.permissions.iter().any(|p| p == capability) {
        state.violations.push((capability, api));
        return Err(-3);
    }
    let Some(path) = state.config_path.clone() else {
        return Err(-4);
    };
    // 宿主的文件 I/O 可能跨越多个 epoch tick：读完后重新布防，避免误触发 Interrupt。
    let loaded = load_plugin_config(&path);
    caller.as_context_mut().set_epoch_deadline(deadline_ticks);
    let Ok(config) = loaded else {
        return Err(-4);
    };
    Ok(config.get(&key).cloned())
}

/// 写入插件配置值（权限/键校验/存储/epoch 重布）；`Err(code)` 为错误返回码。
fn config_write_value(
    caller: &mut Caller<'_, WasmState>,
    key_ptr: i32,
    key_len: i32,
    value: ConfigValue,
    capability: &'static str,
    api: &'static str,
) -> Result<(), i32> {
    let Some(key) = read_guest_string(caller, key_ptr, key_len) else {
        return Err(-2);
    };
    if validate_config_key(&key).is_err() {
        return Err(-2);
    }
    let deadline_ticks = caller.data().epoch_deadline_ticks;
    let state = caller.data_mut();
    if !state.permissions.iter().any(|p| p == capability) {
        state.violations.push((capability, api));
        return Err(-3);
    }
    let Some(path) = state.config_path.clone() else {
        return Err(-4);
    };
    // 宿主的文件 I/O 可能跨越多个 epoch tick：读完/写完后重新布防。
    let loaded = load_plugin_config(&path);
    caller.as_context_mut().set_epoch_deadline(deadline_ticks);
    let Ok(mut config) = loaded else {
        return Err(-4);
    };
    config.set(&key, value);
    let saved = save_plugin_config(&path, &config);
    caller.as_context_mut().set_epoch_deadline(deadline_ticks);
    if saved.is_err() {
        return Err(-4);
    }
    Ok(())
}

/// 删除插件配置键（权限/键校验/存储/epoch 重布）；`Err(code)` 为错误返回码，`Ok(false)` 键不存在。
fn config_remove_value(
    caller: &mut Caller<'_, WasmState>,
    key_ptr: i32,
    key_len: i32,
    capability: &'static str,
    api: &'static str,
) -> Result<bool, i32> {
    let Some(key) = read_guest_string(caller, key_ptr, key_len) else {
        return Err(-2);
    };
    if validate_config_key(&key).is_err() {
        return Err(-2);
    }
    let deadline_ticks = caller.data().epoch_deadline_ticks;
    let state = caller.data_mut();
    if !state.permissions.iter().any(|p| p == capability) {
        state.violations.push((capability, api));
        return Err(-3);
    }
    let Some(path) = state.config_path.clone() else {
        return Err(-4);
    };
    let loaded = load_plugin_config(&path);
    caller.as_context_mut().set_epoch_deadline(deadline_ticks);
    let Ok(mut config) = loaded else {
        return Err(-4);
    };
    if !config.remove(&key) {
        return Ok(false);
    }
    let saved = save_plugin_config(&path, &config);
    caller.as_context_mut().set_epoch_deadline(deadline_ticks);
    if saved.is_err() {
        return Err(-4);
    }
    Ok(true)
}

/// 一次回调期间累积在 [`WasmState`] 中的副作用（回调结束后取出并释放实例借用，再并入运行时队列）。
#[derive(Default)]
struct SideEffects {
    logs: Vec<LogEntry>,
    registrations: Vec<(String, String, String, u8)>,
    command_args: Vec<(String, String, String)>,
    violations: Vec<(&'static str, &'static str)>,
    subscriptions: Vec<String>,
    server_writes: Vec<String>,
    permission_updates: Vec<(String, u8)>,
    scheduled_tasks: Vec<(i32, i64, String, bool)>,
    cancelled_tasks: Vec<i32>,
    custom_event_registrations: Vec<String>,
    emitted_events: Vec<(String, String)>,
    emitted_cbor_events: Vec<(String, Vec<u8>)>,
    rpc_exports: Vec<String>,
    rpc_calls: Vec<(String, String, String)>,
    async_http_requests: Vec<(String, String, String, Vec<u8>)>,
}

fn collect_side_effects(store: &mut Store<WasmState>) -> SideEffects {
    let state = store.data_mut();
    SideEffects {
        logs: std::mem::take(&mut state.logs),
        registrations: std::mem::take(&mut state.registrations),
        command_args: std::mem::take(&mut state.command_args),
        violations: std::mem::take(&mut state.violations),
        subscriptions: state.subscriptions.clone(),
        server_writes: std::mem::take(&mut state.server_writes),
        permission_updates: std::mem::take(&mut state.permission_updates),
        scheduled_tasks: std::mem::take(&mut state.scheduled_tasks),
        cancelled_tasks: std::mem::take(&mut state.cancelled_tasks),
        custom_event_registrations: std::mem::take(&mut state.custom_event_registrations),
        emitted_events: std::mem::take(&mut state.emitted_events),
        emitted_cbor_events: std::mem::take(&mut state.emitted_cbor_events),
        rpc_exports: std::mem::take(&mut state.rpc_exports),
        rpc_calls: std::mem::take(&mut state.rpc_calls),
        async_http_requests: std::mem::take(&mut state.async_http_requests),
    }
}

/// 插件私有 KV 存储上限（单插件）。
const MAX_STORE_KEYS: usize = 256;
const MAX_STORE_VALUE_BYTES: usize = 64 * 1024;
const MAX_STORE_TOTAL_BYTES: usize = 1024 * 1024;

/// 校验 KV 键：1–64 字节，仅 `[A-Za-z0-9_.:-]`。
fn validate_store_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

/// 读取插件 KV 存储文件（不存在 → 空；格式错误/IO 失败 → `Err`）。
fn load_store(path: &Path) -> Result<Vec<(String, ConfigValue)>, ()> {
    match std::fs::read_to_string(path) {
        Ok(text) => match crate::json::parse_json(&text) {
            Ok(ConfigValue::Map(entries)) => Ok(entries),
            _ => Err(()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(()),
    }
}

/// 原子写回插件 KV 存储文件（临时文件 + rename）。
fn save_store(path: &Path, entries: &[(String, ConfigValue)]) -> Result<(), ()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| ())?;
    }
    let text = crate::json::to_json(&ConfigValue::Map(entries.to_vec()));
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|_| ())?;
    std::fs::rename(&tmp, path).map_err(|_| ())
}

/// 存储权限检查；未声明权限返回 `Err(-3)` 并记录违规。
fn check_store_permission(
    store: &mut WasmState,
    capability: &'static str,
    api: &'static str,
) -> Result<(), i32> {
    if !store.permissions.iter().any(|p| p == capability) {
        store.violations.push((capability, api));
        return Err(-3);
    }
    Ok(())
}

/// 插件沙箱文件限制。
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_FILES_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES_COUNT: usize = 512;
const MAX_FILE_PATH_LEN: usize = 128;

/// 校验沙箱相对路径：以 `/` 分隔的 1–8 段，每段 1–64 字节 `[A-Za-z0-9_.-]`，不得为 `.`/`..`。
/// 空路径仅 `allow_empty`（用于 `file_list` 根目录）时合法。
fn validate_sandbox_path(path: &str, allow_empty: bool) -> bool {
    if path.is_empty() {
        return allow_empty;
    }
    if path.len() > MAX_FILE_PATH_LEN || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    let mut components = 0usize;
    for component in path.split('/') {
        components += 1;
        if components > 8 {
            return false;
        }
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.len() > 64
            || !component
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return false;
        }
    }
    true
}

fn sandbox_path(root: &Path, relative: &str) -> Option<PathBuf> {
    if !validate_sandbox_path(relative, true) {
        return None;
    }
    if relative.is_empty() {
        return Some(root.to_path_buf());
    }
    Some(root.join(relative))
}

/// 递归统计沙箱文件数/总字节（用于写配额；忽略 IO 错误按 0 计）。
fn sandbox_usage(dir: &Path) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let (nested_files, nested_bytes) = sandbox_usage(&path);
            files += nested_files;
            bytes += nested_bytes;
        } else {
            files += 1;
            bytes += entry.metadata().map(|m| m.len() as usize).unwrap_or(0);
        }
    }
    (files, bytes)
}

/// 校验文件名（沙箱路径末段）用于列表/删除。
fn validate_sandbox_entry_path(path: &str) -> bool {
    !path.is_empty() && validate_sandbox_path(path, false)
}

/// HTTP 客户端限制（`atlas.http_request`；仅支持明文 `http://`，无 TLS/重定向/代理）。
const MAX_HTTP_REQUEST_BODY: usize = 64 * 1024;
const MAX_HTTP_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_HTTP_HEADERS: usize = 32;
const HTTP_TIMEOUT_SECONDS: u64 = 5;

/// 解析并校验 HTTP 方法（GET/POST/PUT/DELETE/PATCH/HEAD）。
fn validate_http_method(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD"
    )
}

/// 解析 `http(s)://host[:port]/path`：返回 `(scheme, authority_lowercase, host_lowercase, port, path)`。
/// 非 `http://`/`https://`、含 userinfo、缺主机或非法端口返回 `Err(())`。
fn parse_http_url(url: &str) -> Result<(String, String, String, u16, String), ()> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("http://") {
        ("http", rest)
    } else if let Some(rest) = url.strip_prefix("https://") {
        ("https", rest)
    } else {
        return Err(());
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(' ') {
        return Err(());
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if authority.starts_with('[') {
        // IPv6 字面量暂不支持（[::1]:port 也拒绝，避免解析歧义）。
        return Err(());
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let port: u16 = port.parse().map_err(|_| ())?;
        if host.is_empty() {
            return Err(());
        }
        (host.to_ascii_lowercase(), port)
    } else {
        (authority.to_ascii_lowercase(), default_port)
    };
    if host.is_empty()
        || host
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
    {
        return Err(());
    }
    Ok((
        scheme.to_owned(),
        authority.to_ascii_lowercase(),
        host,
        port,
        path.to_owned(),
    ))
}

/// 主机是否在允许列表（允许项可为 `*`、`host` 或 `host:port`，均小写匹配）。
fn http_host_allowed(allowed: &[String], authority: &str, host: &str) -> bool {
    allowed
        .iter()
        .any(|entry| entry == "*" || entry == authority || entry == host)
}

/// 从 HTTP 响应头中查找指定头（小写键）。
fn http_header_value(headers: &str, name: &str) -> Option<String> {
    for line in headers.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case(name) {
                return Some(value.trim().to_owned());
            }
        }
    }
    None
}

/// 解码 `Transfer-Encoding: chunked` 响应体（尽力而为；非法分块返回 `Err`）。
fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") else {
            return Err(());
        };
        let line = std::str::from_utf8(&rest[..line_end]).map_err(|_| ())?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| ())?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 {
            return Err(());
        }
        out.extend_from_slice(&rest[..size]);
        if &rest[size..size + 2] != b"\r\n" {
            return Err(());
        }
        rest = &rest[size + 2..];
    }
    Ok(out)
}

/// 执行一次 HTTP/1.1 请求，返回响应 JSON 文本（`status`/`headers`/`body`）或错误码：
/// `-2` 参数/URL/大小非法（含非 `http://`）、`-4` 网络/解析失败、`-5` 主机不在允许列表。
fn http_request_impl(
    method: &str,
    url: &str,
    headers_text: &str,
    body: &[u8],
    allowed: &[String],
) -> Result<String, i32> {
    let method = method.to_ascii_uppercase();
    if !validate_http_method(&method) {
        return Err(-2);
    }
    if body.len() > MAX_HTTP_REQUEST_BODY {
        return Err(-2);
    }
    let (scheme, authority, host, port, path) = parse_http_url(url).map_err(|_| -2)?;
    if !http_host_allowed(allowed, &authority, &host) {
        return Err(-5);
    }
    // 自定义头：`Name: Value` 行；拒绝 CR/LF 注入与保留头。
    let mut custom_headers = String::new();
    let mut header_count = 0usize;
    for line in headers_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(-2);
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.contains('\r')
            || value.contains('\n')
        {
            return Err(-2);
        }
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        header_count += 1;
        if header_count > MAX_HTTP_HEADERS || custom_headers.len() + line.len() > 8192 {
            return Err(-2);
        }
        custom_headers.push_str(name);
        custom_headers.push_str(": ");
        custom_headers.push_str(value);
        custom_headers.push_str("\r\n");
    }
    // HTTPS：委托系统 curl（TLS 校验/代理由 curl 负责；主机允许列表已在上方校验）。
    if scheme == "https" {
        return http_request_via_curl(method.trim(), url, &custom_headers, body);
    }
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
    request.push_str(&custom_headers);
    if !matches!(method.as_str(), "GET" | "HEAD") || !body.is_empty() {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    let mut request_bytes = request.into_bytes();
    request_bytes.extend_from_slice(body);

    let addresses: Vec<std::net::SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| -4)?
        .collect();
    if addresses.is_empty() {
        return Err(-4);
    }
    let timeout = std::time::Duration::from_secs(HTTP_TIMEOUT_SECONDS);
    let mut stream = None;
    for address in addresses {
        if let Ok(candidate) = std::net::TcpStream::connect_timeout(&address, timeout) {
            stream = Some(candidate);
            break;
        }
    }
    let mut stream = stream.ok_or(-4)?;
    stream.set_read_timeout(Some(timeout)).map_err(|_| -4)?;
    stream.set_write_timeout(Some(timeout)).map_err(|_| -4)?;
    stream.write_all(&request_bytes).map_err(|_| -4)?;
    let mut response = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = stream.read(&mut buffer).map_err(|_| -4)?;
        if read == 0 {
            break;
        }
        if response.len() + read > MAX_HTTP_RESPONSE_BYTES {
            return Err(-4);
        }
        response.extend_from_slice(&buffer[..read]);
    }
    parse_http_response(&response)
}

/// 解析原始 HTTP 响应（含头与体）为响应 JSON；支持 `Transfer-Encoding: chunked`。
fn parse_http_response(response: &[u8]) -> Result<String, i32> {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(-4)?;
    let head = std::str::from_utf8(&response[..split]).map_err(|_| -4)?;
    let raw_body = &response[split + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(-4)?;
    let mut status_parts = status_line.split_whitespace();
    let protocol = status_parts.next().ok_or(-4)?;
    if !protocol.starts_with("HTTP/1.") {
        return Err(-4);
    }
    let status: i64 = status_parts
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or(-4)?;
    let headers = lines.collect::<Vec<_>>().join("\r\n");
    let body_bytes = if http_header_value(&headers, "transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        // curl 通常已解块；若仍为分块格式则尝试解码，失败则按原文。
        decode_chunked(raw_body).unwrap_or_else(|_| raw_body.to_vec())
    } else {
        raw_body.to_vec()
    };
    if body_bytes.len() > MAX_HTTP_RESPONSE_BYTES {
        return Err(-4);
    }
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    let header_entries: Vec<(String, ConfigValue)> = headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((
                name.trim().to_ascii_lowercase(),
                ConfigValue::Str(value.trim().to_owned()),
            ))
        })
        .collect();
    let value = ConfigValue::Map(vec![
        ("status".to_owned(), ConfigValue::Int(status)),
        ("headers".to_owned(), ConfigValue::Map(header_entries)),
        ("body".to_owned(), ConfigValue::Str(body_text)),
    ]);
    Ok(crate::json::to_json(&value))
}

/// HTTPS：调用系统 `curl`（需 PATH 中有 curl；无 TLS 库依赖；超时 5s、响应上限 256 KiB）。
fn http_request_via_curl(
    method: &str,
    url: &str,
    custom_headers: &str,
    body: &[u8],
) -> Result<String, i32> {
    let mut command = std::process::Command::new("curl");
    command.args([
        "-sS",
        "-i",
        "--max-time",
        &HTTP_TIMEOUT_SECONDS.to_string(),
        "--max-filesize",
        &MAX_HTTP_RESPONSE_BYTES.to_string(),
        "-X",
        method,
    ]);
    for line in custom_headers.lines() {
        if !line.is_empty() {
            command.args(["-H", line]);
        }
    }
    command.arg(url);
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|_| -4)?;
    if !body.is_empty() {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(body).map_err(|_| -4)?;
        }
    }
    let output = child.wait_with_output().map_err(|_| -4)?;
    if !output.status.success() {
        return Err(-4);
    }
    if output.stdout.len() > MAX_HTTP_RESPONSE_BYTES + 32 * 1024 {
        return Err(-4);
    }
    parse_http_response(&output.stdout)
}

/// 解析沙箱外文件路径：必须为绝对路径、无 `..` 片段，且规范路径位于允许根目录之一内。
/// 返回 `(规范目标路径, 规范父目录)`；错误码：`-2` 路径非法、`-4` IO、`-5` 不在允许根目录、`-1` 缺失。
fn resolve_external_path(
    allowed_roots: &[PathBuf],
    raw: &str,
    must_exist: bool,
) -> Result<(PathBuf, PathBuf, bool), i32> {
    use std::path::Component;
    let path = Path::new(raw);
    if raw.is_empty()
        || !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(-2);
    }
    let canonical_roots: Vec<PathBuf> = allowed_roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    if canonical_roots.is_empty() {
        return Err(-5);
    }
    let within = |candidate: &Path| -> bool {
        canonical_roots
            .iter()
            .any(|root| candidate == root || candidate.starts_with(root))
    };
    if must_exist {
        let canonical = match std::fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(-1),
            Err(_) => return Err(-4),
        };
        if !within(&canonical) {
            return Err(-5);
        }
        let parent = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        return Ok((canonical, parent, false));
    }
    // 写：父目录必须存在且在允许根目录内；目标若已存在须位于根目录内（防符号链接逃逸）。
    let parent = path.parent().ok_or(-2)?;
    let file_name = path.file_name().ok_or(-2)?;
    let canonical_parent = match std::fs::canonicalize(parent) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("DBG parent not found {parent:?}");
            return Err(-1);
        }
        Err(error) => {
            eprintln!("DBG parent err {parent:?}: {error}");
            return Err(-4);
        }
    };
    if !within(&canonical_parent) {
        return Err(-5);
    }
    let target = canonical_parent.join(file_name);
    if target.exists() {
        let canonical_target = std::fs::canonicalize(&target).map_err(|_| -4)?;
        if !within(&canonical_target) {
            return Err(-5);
        }
        if canonical_target.is_dir() {
            return Err(-2);
        }
        return Ok((canonical_target, canonical_parent, true));
    }
    Ok((target, canonical_parent, true))
}

fn external_file_read(
    allowed_roots: &[PathBuf],
    path: &str,
    out_ptr: i32,
    out_len: i32,
) -> Result<Vec<u8>, i32> {
    if out_ptr < 0 || out_len < 0 {
        return Err(-2);
    }
    let (target, _, _) = resolve_external_path(allowed_roots, path, true)?;
    if target.is_dir() {
        return Err(-2);
    }
    let bytes = std::fs::read(&target).map_err(|_| -4)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(-4);
    }
    Ok(bytes)
}

fn external_file_list(allowed_roots: &[PathBuf], dir: &str) -> Result<String, i32> {
    let (target, _, _) = resolve_external_path(allowed_roots, dir, true)?;
    if !target.is_dir() {
        return Err(-2);
    }
    let entries = std::fs::read_dir(&target).map_err(|_| -4)?;
    let mut items: Vec<(String, bool, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        items.push((name, is_dir, size));
    }
    items.sort_by(|left, right| left.0.cmp(&right.0));
    items.truncate(256);
    let value = ConfigValue::List(
        items
            .into_iter()
            .map(|(name, is_dir, size)| {
                ConfigValue::Map(vec![
                    ("name".to_owned(), ConfigValue::Str(name)),
                    (
                        "type".to_owned(),
                        ConfigValue::Str(if is_dir { "dir" } else { "file" }.to_owned()),
                    ),
                    ("size".to_owned(), ConfigValue::Int(size as i64)),
                ])
            })
            .collect(),
    );
    Ok(crate::json::to_json(&value))
}

/// 采集宿主节点系统信息（`sysinfo` 0.31；`atlas.sysinfo`）：
/// 主机名/OS/内核/发行版、CPU 核数与全局占用（采样约 100ms）、内存/交换分区、
/// 运行时长、load average、进程数、节点进程信息。返回 `ConfigValue::Map`（输出为 JSON）。
fn sysinfo_value() -> ConfigValue {
    let mut system = sysinfo::System::new_all();
    // CPU 使用率需要两次采样；阻塞约 100ms（文档已说明；无异步版本）。
    std::thread::sleep(std::time::Duration::from_millis(100));
    system.refresh_cpu_usage();
    let load = sysinfo::System::load_average();
    let cpus = system.cpus();
    let cpu_brand = cpus
        .first()
        .map(|cpu| cpu.brand().to_owned())
        .unwrap_or_default();
    ConfigValue::Map(vec![
        (
            "host".to_owned(),
            ConfigValue::Map(vec![
                (
                    "hostname".to_owned(),
                    ConfigValue::Str(sysinfo::System::host_name().unwrap_or_default()),
                ),
                (
                    "os".to_owned(),
                    ConfigValue::Str(sysinfo::System::long_os_version().unwrap_or_default()),
                ),
                (
                    "os_version".to_owned(),
                    ConfigValue::Str(sysinfo::System::os_version().unwrap_or_default()),
                ),
                (
                    "kernel".to_owned(),
                    ConfigValue::Str(sysinfo::System::kernel_version().unwrap_or_default()),
                ),
                (
                    "distribution".to_owned(),
                    ConfigValue::Str(sysinfo::System::distribution_id()),
                ),
            ]),
        ),
        (
            "cpu".to_owned(),
            ConfigValue::Map(vec![
                ("cores".to_owned(), ConfigValue::Int(cpus.len() as i64)),
                (
                    "global_usage_percent".to_owned(),
                    ConfigValue::Float(f64::from(system.global_cpu_usage())),
                ),
                ("brand".to_owned(), ConfigValue::Str(cpu_brand)),
            ]),
        ),
        (
            "memory".to_owned(),
            ConfigValue::Map(vec![
                (
                    "total_bytes".to_owned(),
                    ConfigValue::Int(system.total_memory() as i64),
                ),
                (
                    "used_bytes".to_owned(),
                    ConfigValue::Int(system.used_memory() as i64),
                ),
                (
                    "available_bytes".to_owned(),
                    ConfigValue::Int(system.available_memory() as i64),
                ),
                (
                    "swap_total_bytes".to_owned(),
                    ConfigValue::Int(system.total_swap() as i64),
                ),
                (
                    "swap_used_bytes".to_owned(),
                    ConfigValue::Int(system.used_swap() as i64),
                ),
            ]),
        ),
        (
            "uptime_seconds".to_owned(),
            ConfigValue::Int(sysinfo::System::uptime() as i64),
        ),
        (
            "load_average".to_owned(),
            ConfigValue::Map(vec![
                ("one".to_owned(), ConfigValue::Float(load.one)),
                ("five".to_owned(), ConfigValue::Float(load.five)),
                ("fifteen".to_owned(), ConfigValue::Float(load.fifteen)),
            ]),
        ),
        (
            "processes".to_owned(),
            ConfigValue::Int(system.processes().len() as i64),
        ),
        (
            "node".to_owned(),
            ConfigValue::Map(vec![
                (
                    "pid".to_owned(),
                    ConfigValue::Int(i64::from(std::process::id())),
                ),
                (
                    "os".to_owned(),
                    ConfigValue::Str(std::env::consts::OS.to_owned()),
                ),
                (
                    "arch".to_owned(),
                    ConfigValue::Str(std::env::consts::ARCH.to_owned()),
                ),
                (
                    "version".to_owned(),
                    ConfigValue::Str(env!("CARGO_PKG_VERSION").to_owned()),
                ),
            ]),
        ),
    ])
}

/// 把配置值/JSON 写入 guest 输出缓冲（`server_status`/`online_players` 用；≤64 KiB）。
fn write_json_out(
    caller: &mut Caller<'_, WasmState>,
    value: &ConfigValue,
    out_ptr: i32,
    out_len: i32,
) -> i32 {
    let text = crate::json::to_json(value);
    let bytes = text.as_bytes();
    if bytes.len() > 64 * 1024 {
        return -4;
    }
    let len = bytes.len();
    if out_ptr != 0 && (out_len as usize) >= len && !write_guest_bytes(caller, out_ptr, bytes) {
        return -2;
    }
    len.min(i32::MAX as usize) as i32
}

/// 插件 ID 基础校验：`[a-z][a-z0-9_]*`，1–64 字节。
fn validate_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// 自定义事件名基础校验（1–64 字节 `[A-Za-z0-9_.:-]`；保留前缀/内置冲突由宿主校验并记 `event` 失败）。
fn validate_plugin_event_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
}

/// 玩家名基础校验（1–32 字节，无空白/控制字符；大小写不敏感匹配快照）。
fn validate_player_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn build_linker(engine: &Engine) -> Result<Linker<WasmState>, PluginError> {
    let mut linker: Linker<WasmState> = Linker::new(engine);
    linker
        .func_wrap(
            "atlas",
            "handle_len",
            |caller: Caller<'_, WasmState>, handle: i64| -> i32 {
                if handle < 0 {
                    return -1;
                }
                caller
                    .data()
                    .handles
                    .get(handle as usize)
                    .map(|bytes| bytes.len() as i32)
                    .unwrap_or(-1)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 handle_len", error))?;
    linker
        .func_wrap(
            "atlas",
            "handle_read",
            |mut caller: Caller<'_, WasmState>,
             handle: i64,
             offset: i32,
             dst: i32,
             len: i32|
             -> i32 {
                if handle < 0 || offset < 0 || dst < 0 || len < 0 {
                    return -1;
                }
                let Some(bytes) = caller.data().handles.get(handle as usize).cloned() else {
                    return -1;
                };
                let Some(memory) = caller.get_export("memory").and_then(Extern::into_memory) else {
                    return -2;
                };
                let (offset, dst, len) = (offset as usize, dst as usize, len as usize);
                if offset > bytes.len() {
                    return -1;
                }
                let available = (bytes.len() - offset).min(len);
                let Some(end) = dst.checked_add(available) else {
                    return -2;
                };
                let data = memory.data_mut(&mut caller);
                if end > data.len() {
                    return -2;
                }
                data[dst..end].copy_from_slice(&bytes[offset..offset + available]);
                available as i32
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 handle_read", error))?;
    linker
        .func_wrap(
            "atlas",
            "log",
            |mut caller: Caller<'_, WasmState>, level: i32, ptr: i32, len: i32| -> i32 {
                if ptr < 0 || len < 0 {
                    return -2;
                }
                let Some(memory) = caller.get_export("memory").and_then(Extern::into_memory) else {
                    return -2;
                };
                let (ptr, len) = (ptr as usize, len as usize);
                let Some(end) = ptr.checked_add(len) else {
                    return -2;
                };
                let data = memory.data(&caller);
                if end > data.len() {
                    return -2;
                }
                let message = String::from_utf8_lossy(&data[ptr..end]).into_owned();
                caller.data_mut().logs.push(LogEntry { level, message });
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 log", error))?;
    linker
        .func_wrap(
            "atlas",
            "register_command",
            |mut caller: Caller<'_, WasmState>,
             name_ptr: i32,
             name_len: i32,
             desc_ptr: i32,
             desc_len: i32,
             level: i32|
             -> i32 {
                // 旧 ABI 兼容：默认前缀 `!!`（例如 `pb` → `!!pb`）；不再挂在 `!!atlas` 下。
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                let Some(description) = read_guest_string(&mut caller, desc_ptr, desc_len) else {
                    return -2;
                };
                let level = level.clamp(0, 4) as u8;
                caller
                    .data_mut()
                    .registrations
                    .push(("!!".to_owned(), name, description, level));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 register_command", error))?;
    linker
        .func_wrap(
            "atlas",
            "register_command_with_prefix",
            |mut caller: Caller<'_, WasmState>,
             prefix_ptr: i32,
             prefix_len: i32,
             name_ptr: i32,
             name_len: i32,
             desc_ptr: i32,
             desc_len: i32,
             level: i32|
             -> i32 {
                let Some(prefix) = read_guest_string(&mut caller, prefix_ptr, prefix_len) else {
                    return -2;
                };
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                let Some(description) = read_guest_string(&mut caller, desc_ptr, desc_len) else {
                    return -2;
                };
                let level = level.clamp(0, 4) as u8;
                caller
                    .data_mut()
                    .registrations
                    .push((prefix, name, description, level));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 register_command_with_prefix", error))?;
    linker
        .func_wrap(
            "atlas",
            "reply",
            |mut caller: Caller<'_, WasmState>, ptr: i32, len: i32| -> i32 {
                let Some(text) = read_guest_string(&mut caller, ptr, len) else {
                    return -2;
                };
                caller.data_mut().replies.push(text);
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 reply", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_get",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                match config_read_value(&mut caller, key_ptr, key_len, "config.read", "config_get")
                {
                    Err(code) => code,
                    Ok(None) => -1,
                    Ok(Some(value)) => {
                        let Some(text) = config_value_text(&value) else {
                            return -1;
                        };
                        let bytes = text.as_bytes();
                        let len = bytes.len();
                        if out_ptr != 0
                            && (out_len as usize) >= len
                            && !write_guest_bytes(&mut caller, out_ptr, bytes)
                        {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_get", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_set",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             value_ptr: i32,
             value_len: i32|
             -> i32 {
                let Some(value) = read_guest_string(&mut caller, value_ptr, value_len) else {
                    return -2;
                };
                if value.len() > 64 * 1024 {
                    return -2;
                }
                match config_write_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    ConfigValue::Str(value),
                    "config.write",
                    "config_set",
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_set", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_get_int",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32, out_ptr: i32| -> i32 {
                if out_ptr < 0 {
                    return -2;
                }
                let value = match config_read_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    "config.read",
                    "config_get_int",
                ) {
                    Err(code) => return code,
                    Ok(None) => return -1,
                    Ok(Some(value)) => value,
                };
                let number = match value {
                    ConfigValue::Int(number) => number,
                    ConfigValue::Str(text) => match text.trim().parse::<i64>() {
                        Ok(number) => number,
                        Err(_) => return -2,
                    },
                    _ => return -2,
                };
                if !write_guest_bytes(&mut caller, out_ptr, &number.to_le_bytes()) {
                    return -2;
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_get_int", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_get_bool",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32| -> i32 {
                let value = match config_read_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    "config.read",
                    "config_get_bool",
                ) {
                    Err(code) => return code,
                    Ok(None) => return -1,
                    Ok(Some(value)) => value,
                };
                match value {
                    ConfigValue::Bool(flag) => i32::from(flag),
                    ConfigValue::Str(text) => match text.trim().to_ascii_lowercase().as_str() {
                        "true" => 1,
                        "false" => 0,
                        _ => -2,
                    },
                    _ => -2,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_get_bool", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_set_int",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32, value: i64| -> i32 {
                match config_write_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    ConfigValue::Int(value),
                    "config.write",
                    "config_set_int",
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_set_int", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_set_bool",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32, value: i32| -> i32 {
                let flag = match value {
                    0 => false,
                    1 => true,
                    _ => return -2,
                };
                match config_write_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    ConfigValue::Bool(flag),
                    "config.write",
                    "config_set_bool",
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_set_bool", error))?;
    linker
        .func_wrap(
            "atlas",
            "subscribe",
            |mut caller: Caller<'_, WasmState>, pattern_ptr: i32, pattern_len: i32| -> i32 {
                let Some(pattern) = read_guest_string(&mut caller, pattern_ptr, pattern_len) else {
                    return -2;
                };
                if !validate_subscription_pattern(&pattern) {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "subscribe"));
                    return -3;
                }
                if !state.subscriptions.contains(&pattern) {
                    if state.subscriptions.len() >= 64 {
                        return -2;
                    }
                    state.subscriptions.push(pattern);
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 subscribe", error))?;
    linker
        .func_wrap(
            "atlas",
            "permission_level",
            |mut caller: Caller<'_, WasmState>, name_ptr: i32, name_len: i32| -> i32 {
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -1;
                };
                if name.is_empty() {
                    return -1;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "permission.read") {
                    state
                        .violations
                        .push(("permission.read", "permission_level"));
                    return -2;
                }
                let Some(file) = state.permission_file.as_ref() else {
                    return -3;
                };
                let source = permission_source_from_name(&name);
                i32::from(file.level_of(&source).as_u8())
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 permission_level", error))?;
    linker
        .func_wrap(
            "atlas",
            "event_field",
            |mut caller: Caller<'_, WasmState>,
             field_ptr: i32,
             field_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                let Some(field) = read_guest_string(&mut caller, field_ptr, field_len) else {
                    return -2;
                };
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let value = {
                    let state = caller.data();
                    match state.event_payload.as_ref() {
                        Some(payload) => event_field_value(payload, &field),
                        None => None,
                    }
                };
                let Some(text) = value else {
                    return -1;
                };
                let bytes = text.as_bytes();
                let len = bytes.len();
                if out_ptr != 0
                    && (out_len as usize) >= len
                    && !write_guest_bytes(&mut caller, out_ptr, bytes)
                {
                    return -2;
                }
                len.min(i32::MAX as usize) as i32
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 subscribe", error))?;
    linker
        .func_wrap(
            "atlas",
            "set_command_args",
            |mut caller: Caller<'_, WasmState>,
             name_ptr: i32,
             name_len: i32,
             spec_ptr: i32,
             spec_len: i32|
             -> i32 {
                // 旧 ABI 兼容：默认前缀 `!!`（例如 `give` → `!!give`）。
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                let Some(spec) = read_guest_string(&mut caller, spec_ptr, spec_len) else {
                    return -2;
                };
                if name.is_empty()
                    || name.len() > 32
                    || command_args::parse_arg_spec(&spec).is_err()
                {
                    return -2;
                }
                let state = caller.data_mut();
                state.command_args.push(("!!".to_owned(), name, spec));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 set_command_args", error))?;
    linker
        .func_wrap(
            "atlas",
            "set_command_args_with_prefix",
            |mut caller: Caller<'_, WasmState>,
             prefix_ptr: i32,
             prefix_len: i32,
             name_ptr: i32,
             name_len: i32,
             spec_ptr: i32,
             spec_len: i32|
             -> i32 {
                let Some(prefix) = read_guest_string(&mut caller, prefix_ptr, prefix_len) else {
                    return -2;
                };
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                let Some(spec) = read_guest_string(&mut caller, spec_ptr, spec_len) else {
                    return -2;
                };
                if prefix.is_empty()
                    || prefix.len() > 16
                    || name.is_empty()
                    || name.len() > 32
                    || command_args::parse_arg_spec(&spec).is_err()
                {
                    return -2;
                }
                let state = caller.data_mut();
                state.command_args.push((prefix, name, spec));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 set_command_args_with_prefix", error))?;
    linker
        .func_wrap("atlas", "now_ms", |_caller: Caller<'_, WasmState>| -> i64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0)
        })
        .map_err(|error| wasm_error("注册宿主函数 now_ms", error))?;
    linker
        .func_wrap(
            "atlas",
            "schedule",
            |mut caller: Caller<'_, WasmState>,
             delay_ms: i64,
             payload_ptr: i32,
             payload_len: i32|
             -> i32 {
                let Some(payload) = read_guest_string(&mut caller, payload_ptr, payload_len) else {
                    return -2;
                };
                if !(0..=86_400_000).contains(&delay_ms) || payload.len() > 4096 {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "task.spawn") {
                    state.violations.push(("task.spawn", "schedule"));
                    return -3;
                }
                if state.scheduled_tasks.len() >= 32 {
                    return -2;
                }
                state.next_task_id = state.next_task_id.wrapping_add(1).max(1);
                let task_id = state.next_task_id;
                state
                    .scheduled_tasks
                    .push((task_id, delay_ms, payload, false));
                task_id
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 schedule", error))?;
    linker
        .func_wrap(
            "atlas",
            "cancel",
            |mut caller: Caller<'_, WasmState>, task_id: i32| -> i32 {
                if task_id <= 0 {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "task.spawn") {
                    state.violations.push(("task.spawn", "cancel"));
                    return -3;
                }
                state.cancelled_tasks.push(task_id);
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 cancel", error))?;
    linker
        .func_wrap(
            "atlas",
            "server_write",
            |mut caller: Caller<'_, WasmState>, ptr: i32, len: i32| -> i32 {
                let Some(line) = read_guest_string(&mut caller, ptr, len) else {
                    return -2;
                };
                let trimmed = line.trim();
                if trimmed.is_empty()
                    || line.len() > 1024
                    || line.contains('\n')
                    || line.contains('\r')
                {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "server.write") {
                    state.violations.push(("server.write", "server_write"));
                    return -3;
                }
                state.server_writes.push(trimmed.to_owned());
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 server_write", error))?;
    linker
        .func_wrap(
            "atlas",
            "sysinfo",
            |mut caller: Caller<'_, WasmState>, out_ptr: i32, out_len: i32| -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                {
                    let state = caller.data_mut();
                    if !state.permissions.iter().any(|p| p == "system.read") {
                        state.violations.push(("system.read", "sysinfo"));
                        return -3;
                    }
                }
                let value = sysinfo_value();
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 sysinfo", error))?;
    linker
        .func_wrap(
            "atlas",
            "permission_set",
            |mut caller: Caller<'_, WasmState>, name_ptr: i32, name_len: i32, level: i32| -> i32 {
                let Some(player) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                let valid_name = !player.is_empty()
                    && player.len() <= 64
                    && !player
                        .chars()
                        .any(|ch| ch.is_whitespace() || ch.is_control());
                if !valid_name || !(0..=4).contains(&level) {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "permission.write") {
                    state
                        .violations
                        .push(("permission.write", "permission_set"));
                    return -3;
                }
                state.permission_updates.push((player, level as u8));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 permission_set", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_get_json",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                match config_read_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    "config.read",
                    "config_get_json",
                ) {
                    Err(code) => code,
                    Ok(None) => -1,
                    Ok(Some(value)) => {
                        let text = crate::json::to_json(&value);
                        let bytes = text.as_bytes();
                        if bytes.len() > 64 * 1024 {
                            return -4;
                        }
                        let len = bytes.len();
                        if out_ptr != 0
                            && (out_len as usize) >= len
                            && !write_guest_bytes(&mut caller, out_ptr, bytes)
                        {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_get_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_set_json",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             value_ptr: i32,
             value_len: i32|
             -> i32 {
                let Some(value_text) = read_guest_string(&mut caller, value_ptr, value_len) else {
                    return -2;
                };
                if value_text.len() > 64 * 1024 {
                    return -2;
                }
                let Ok(value) = crate::json::parse_json(&value_text) else {
                    return -2;
                };
                match config_write_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    value,
                    "config.write",
                    "config_set_json",
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_set_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "config_remove",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32| -> i32 {
                match config_remove_value(
                    &mut caller,
                    key_ptr,
                    key_len,
                    "config.write",
                    "config_remove",
                ) {
                    Err(code) => code,
                    Ok(false) => -1,
                    Ok(true) => 0,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 config_remove", error))?;
    linker
        .func_wrap(
            "atlas",
            "event_cancel",
            |mut caller: Caller<'_, WasmState>| -> i32 {
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "event_cancel"));
                    return -3;
                }
                if state.event_payload.is_none() {
                    return -1;
                }
                state.event_cancelled = true;
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 event_cancel", error))?;
    linker
        .func_wrap(
            "atlas",
            "event_set_payload",
            |mut caller: Caller<'_, WasmState>, ptr: i32, len: i32| -> i32 {
                if len < 0 || len > 8192 {
                    return -2;
                }
                let Some(text) = read_guest_string(&mut caller, ptr, len) else {
                    return -2;
                };
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "event_set_payload"));
                    return -3;
                }
                if state.event_payload.is_none() {
                    return -1;
                }
                let payload = if text.is_empty() {
                    EventPayload::None
                } else {
                    EventPayload::Text(text)
                };
                state.event_payload = Some(payload.clone());
                state.event_pending_payload = Some(payload);
                state.event_pending_message = None;
                state.event_payload_modified = true;
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 event_set_payload", error))?;
    linker
        .func_wrap(
            "atlas",
            "event_set_info_message",
            |mut caller: Caller<'_, WasmState>, ptr: i32, len: i32| -> i32 {
                if len < 0 || len > 8192 {
                    return -2;
                }
                let Some(text) = read_guest_string(&mut caller, ptr, len) else {
                    return -2;
                };
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state
                        .violations
                        .push(("event.listen", "event_set_info_message"));
                    return -3;
                }
                let Some(EventPayload::Info(info)) = state.event_payload.as_ref() else {
                    return -1;
                };
                let mut updated = info.clone();
                updated.message = text.clone();
                let payload = EventPayload::Info(updated);
                state.event_payload = Some(payload);
                state.event_pending_message = Some(text);
                state.event_pending_payload = None;
                state.event_payload_modified = true;
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 event_set_info_message", error))?;
    linker
        .func_wrap(
            "atlas",
            "schedule_every",
            |mut caller: Caller<'_, WasmState>,
             interval_ms: i64,
             payload_ptr: i32,
             payload_len: i32|
             -> i32 {
                let Some(payload) = read_guest_string(&mut caller, payload_ptr, payload_len) else {
                    return -2;
                };
                if !(1..=86_400_000).contains(&interval_ms) || payload.len() > 4096 {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "task.spawn") {
                    state.violations.push(("task.spawn", "schedule_every"));
                    return -3;
                }
                if state.scheduled_tasks.len() >= 32 {
                    return -2;
                }
                state.next_task_id = state.next_task_id.wrapping_add(1).max(1);
                let task_id = state.next_task_id;
                state
                    .scheduled_tasks
                    .push((task_id, interval_ms, payload, true));
                task_id
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 schedule_every", error))?;
    linker
        .func_wrap(
            "atlas",
            "event_time_ms",
            |caller: Caller<'_, WasmState>| -> i64 {
                let state = caller.data();
                if state.event_payload.is_some() {
                    state.event_time_ms
                } else {
                    -1
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 event_time_ms", error))?;
    linker
        .func_wrap(
            "atlas",
            "server_status",
            |mut caller: Caller<'_, WasmState>, out_ptr: i32, out_len: i32| -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let snapshot = caller.data().runtime_snapshot.clone();
                let mut players: Vec<&str> =
                    snapshot.online_players.iter().map(String::as_str).collect();
                players.sort_unstable();
                let value = ConfigValue::Map(vec![
                    (
                        "running".to_owned(),
                        ConfigValue::Bool(snapshot.server_running),
                    ),
                    (
                        "pid".to_owned(),
                        match snapshot.server_pid {
                            Some(pid) => ConfigValue::Int(i64::from(pid)),
                            None => ConfigValue::Null,
                        },
                    ),
                    (
                        "players_online".to_owned(),
                        ConfigValue::Int(players.len() as i64),
                    ),
                    (
                        "online_players".to_owned(),
                        ConfigValue::List(
                            players
                                .iter()
                                .map(|name| ConfigValue::Str((*name).to_owned()))
                                .collect(),
                        ),
                    ),
                ]);
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 server_status", error))?;
    linker
        .func_wrap(
            "atlas",
            "online_players",
            |mut caller: Caller<'_, WasmState>, out_ptr: i32, out_len: i32| -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let mut players = caller.data().runtime_snapshot.online_players.clone();
                players.sort();
                let value = ConfigValue::List(players.into_iter().map(ConfigValue::Str).collect());
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 online_players", error))?;
    linker
        .func_wrap(
            "atlas",
            "store_get_json",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(key) = read_guest_string(&mut caller, key_ptr, key_len) else {
                    return -2;
                };
                if !validate_store_key(&key) {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "storage.read", "store_get_json")
                    {
                        return code;
                    }
                }
                let Some(path) = caller.data().data_path.clone() else {
                    return -4;
                };
                let loaded = load_store(&path);
                caller.as_context_mut().set_epoch_deadline(deadline);
                let Ok(entries) = loaded else {
                    return -4;
                };
                let Some(value) = entries
                    .iter()
                    .find(|(entry_key, _)| entry_key == &key)
                    .map(|(_, value)| value.clone())
                else {
                    return -1;
                };
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 store_get_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "store_set_json",
            |mut caller: Caller<'_, WasmState>,
             key_ptr: i32,
             key_len: i32,
             value_ptr: i32,
             value_len: i32|
             -> i32 {
                let Some(key) = read_guest_string(&mut caller, key_ptr, key_len) else {
                    return -2;
                };
                if !validate_store_key(&key) {
                    return -2;
                }
                let Some(value_text) = read_guest_string(&mut caller, value_ptr, value_len) else {
                    return -2;
                };
                if value_text.len() > MAX_STORE_VALUE_BYTES {
                    return -2;
                }
                let Ok(value) = crate::json::parse_json(&value_text) else {
                    return -2;
                };
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "storage.write", "store_set_json")
                    {
                        return code;
                    }
                }
                let Some(path) = caller.data().data_path.clone() else {
                    return -4;
                };
                let loaded = load_store(&path);
                caller.as_context_mut().set_epoch_deadline(deadline);
                let Ok(mut entries) = loaded else {
                    return -4;
                };
                let is_new = !entries.iter().any(|(entry_key, _)| entry_key == &key);
                if is_new && entries.len() >= MAX_STORE_KEYS {
                    return -5;
                }
                if let Some((_, existing)) =
                    entries.iter_mut().find(|(entry_key, _)| entry_key == &key)
                {
                    *existing = value;
                } else {
                    entries.push((key, value));
                }
                let total = crate::json::to_json(&ConfigValue::Map(entries.clone())).len();
                if total > MAX_STORE_TOTAL_BYTES {
                    return -5;
                }
                // FR-CAP-03：单插件数据目录总配额（store.json + files/ 合计）。
                if let Some(quota) = caller.data().data_quota_bytes {
                    let old_size = std::fs::metadata(&path)
                        .map(|meta| meta.len() as usize)
                        .unwrap_or(0);
                    let used = path
                        .parent()
                        .map(|dir| sandbox_usage(dir).1)
                        .unwrap_or(old_size);
                    let new_total = used.saturating_sub(old_size) + total;
                    if new_total as u64 > quota {
                        return -5;
                    }
                }
                let saved = save_store(&path, &entries);
                caller.as_context_mut().set_epoch_deadline(deadline);
                if saved.is_err() {
                    return -4;
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 store_set_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "store_delete",
            |mut caller: Caller<'_, WasmState>, key_ptr: i32, key_len: i32| -> i32 {
                let Some(key) = read_guest_string(&mut caller, key_ptr, key_len) else {
                    return -2;
                };
                if !validate_store_key(&key) {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "storage.write", "store_delete")
                    {
                        return code;
                    }
                }
                let Some(path) = caller.data().data_path.clone() else {
                    return -4;
                };
                let loaded = load_store(&path);
                caller.as_context_mut().set_epoch_deadline(deadline);
                let Ok(mut entries) = loaded else {
                    return -4;
                };
                let before = entries.len();
                entries.retain(|(entry_key, _)| entry_key != &key);
                if entries.len() == before {
                    return -1;
                }
                let saved = save_store(&path, &entries);
                caller.as_context_mut().set_epoch_deadline(deadline);
                if saved.is_err() {
                    return -4;
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 store_delete", error))?;
    linker
        .func_wrap(
            "atlas",
            "store_keys",
            |mut caller: Caller<'_, WasmState>, out_ptr: i32, out_len: i32| -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) = check_store_permission(state, "storage.read", "store_keys") {
                        return code;
                    }
                }
                let Some(path) = caller.data().data_path.clone() else {
                    return -4;
                };
                let loaded = load_store(&path);
                caller.as_context_mut().set_epoch_deadline(deadline);
                let Ok(mut entries) = loaded else {
                    return -4;
                };
                entries.sort_by(|left, right| left.0.cmp(&right.0));
                let value = ConfigValue::List(
                    entries
                        .into_iter()
                        .map(|(key, _)| ConfigValue::Str(key))
                        .collect(),
                );
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 store_keys", error))?;
    linker
        .func_wrap(
            "atlas",
            "register_event",
            |mut caller: Caller<'_, WasmState>, name_ptr: i32, name_len: i32| -> i32 {
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                if !validate_plugin_event_name(&name) {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "register_event"));
                    return -3;
                }
                if state.custom_event_registrations.len() >= 32 {
                    return -2;
                }
                state.custom_event_registrations.push(name);
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 register_event", error))?;
    linker
        .func_wrap(
            "atlas",
            "emit_event",
            |mut caller: Caller<'_, WasmState>,
             name_ptr: i32,
             name_len: i32,
             payload_ptr: i32,
             payload_len: i32|
             -> i32 {
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                if !validate_plugin_event_name(&name) {
                    return -2;
                }
                let Some(payload) = read_guest_string(&mut caller, payload_ptr, payload_len) else {
                    return -2;
                };
                if payload.len() > 8192 {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "emit_event"));
                    return -3;
                }
                if state.emitted_events.len() >= 32 {
                    return -2;
                }
                state.emitted_events.push((name, payload));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 emit_event", error))?;
    linker
        .func_wrap(
            "atlas",
            "cbor_from_json",
            |mut caller: Caller<'_, WasmState>,
             json_ptr: i32,
             json_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(json) = read_guest_string(&mut caller, json_ptr, json_len) else {
                    return -2;
                };
                let Ok(value) = crate::json::parse_json(&json) else {
                    return -2;
                };
                let Ok(cbor) = config_to_cbor(&value) else {
                    return -2;
                };
                let bytes = cbor.encode();
                if bytes.len() > 8192 {
                    return -2;
                }
                let len = bytes.len();
                if out_ptr != 0 && (out_len as usize) < len {
                    return -6;
                }
                if out_ptr != 0 && !write_guest_bytes(&mut caller, out_ptr, &bytes) {
                    return -2;
                }
                len.min(i32::MAX as usize) as i32
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 cbor_from_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "cbor_to_json",
            |mut caller: Caller<'_, WasmState>,
             cbor_ptr: i32,
             cbor_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 || cbor_len < 0 || cbor_len > 8192 {
                    return -2;
                }
                let Some(bytes) = read_guest_bytes(&mut caller, cbor_ptr, cbor_len) else {
                    return -2;
                };
                let Ok(cbor) = Cbor::decode(&bytes) else {
                    return -2;
                };
                let Ok(value) = cbor_to_config(&cbor) else {
                    return -2;
                };
                let text = crate::json::to_json(&value);
                let len = text.len();
                if out_ptr != 0 && (out_len as usize) < len {
                    return -6;
                }
                if out_ptr != 0 && !write_guest_bytes(&mut caller, out_ptr, text.as_bytes()) {
                    return -2;
                }
                len.min(i32::MAX as usize) as i32
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 cbor_to_json", error))?;
    linker
        .func_wrap(
            "atlas",
            "emit_event_cbor",
            |mut caller: Caller<'_, WasmState>,
             name_ptr: i32,
             name_len: i32,
             cbor_ptr: i32,
             cbor_len: i32|
             -> i32 {
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                if !validate_plugin_event_name(&name) || cbor_len < 0 || cbor_len > 8192 {
                    return -2;
                }
                let Some(bytes) = read_guest_bytes(&mut caller, cbor_ptr, cbor_len) else {
                    return -2;
                };
                if Cbor::decode(&bytes).is_err() {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "event.listen") {
                    state.violations.push(("event.listen", "emit_event_cbor"));
                    return -3;
                }
                if state.emitted_events.len() + state.emitted_cbor_events.len() >= 32 {
                    return -2;
                }
                state.emitted_cbor_events.push((name, bytes));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 emit_event_cbor", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_write",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             data_ptr: i32,
             data_len: i32|
             -> i32 {
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                if !validate_sandbox_entry_path(&path) {
                    return -2;
                }
                let Some(data) = read_guest_bytes(&mut caller, data_ptr, data_len) else {
                    return -2;
                };
                if data.len() > MAX_FILE_BYTES {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) = check_store_permission(state, "files.write", "file_write") {
                        return code;
                    }
                }
                let Some(root) = caller.data().files_root.clone() else {
                    return -4;
                };
                let Some(target) = sandbox_path(&root, &path) else {
                    return -2;
                };
                let existing_size = std::fs::metadata(&target)
                    .map(|meta| meta.len() as usize)
                    .unwrap_or(0);
                let (files, bytes) = sandbox_usage(&root);
                let new_file = !target.exists();
                if (files + usize::from(new_file)) > MAX_FILES_COUNT
                    || (bytes - existing_size.min(bytes) + data.len()) > MAX_FILES_TOTAL_BYTES
                {
                    return -5;
                }
                // FR-CAP-03：单插件数据目录总配额（store.json + files/ 合计）。
                if let Some(quota) = caller.data().data_quota_bytes {
                    let used = root
                        .parent()
                        .map(|dir| sandbox_usage(dir).1)
                        .unwrap_or(bytes);
                    let new_total = used.saturating_sub(existing_size) + data.len();
                    if new_total as u64 > quota {
                        return -5;
                    }
                }
                if let Some(parent) = target.parent() {
                    if std::fs::create_dir_all(parent).is_err() {
                        caller.as_context_mut().set_epoch_deadline(deadline);
                        return -4;
                    }
                }
                let tmp = target.with_extension("tmp");
                let saved =
                    std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, &target));
                caller.as_context_mut().set_epoch_deadline(deadline);
                if saved.is_err() {
                    return -4;
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_write", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_read",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                if !validate_sandbox_entry_path(&path) {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) = check_store_permission(state, "files.read", "file_read") {
                        return code;
                    }
                }
                let Some(root) = caller.data().files_root.clone() else {
                    return -4;
                };
                let Some(target) = sandbox_path(&root, &path) else {
                    return -2;
                };
                let result = std::fs::read(&target);
                caller.as_context_mut().set_epoch_deadline(deadline);
                match result {
                    Ok(bytes) => {
                        if bytes.len() > MAX_FILE_BYTES {
                            return -4;
                        }
                        let len = bytes.len();
                        if out_ptr != 0
                            && (out_len as usize) >= len
                            && !write_guest_bytes(&mut caller, out_ptr, &bytes)
                        {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => -1,
                    Err(_) => -4,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_read", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_delete",
            |mut caller: Caller<'_, WasmState>, path_ptr: i32, path_len: i32| -> i32 {
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                if !validate_sandbox_entry_path(&path) {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) = check_store_permission(state, "files.write", "file_delete") {
                        return code;
                    }
                }
                let Some(root) = caller.data().files_root.clone() else {
                    return -4;
                };
                let Some(target) = sandbox_path(&root, &path) else {
                    return -2;
                };
                let result = match std::fs::metadata(&target) {
                    Ok(meta) if meta.is_dir() => Err(-2),
                    Ok(_) => std::fs::remove_file(&target).map_err(|error| {
                        if error.kind() == std::io::ErrorKind::NotFound {
                            -1
                        } else {
                            -4
                        }
                    }),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(-1),
                    Err(_) => Err(-4),
                };
                caller.as_context_mut().set_epoch_deadline(deadline);
                match result {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_delete", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_list",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                if !validate_sandbox_path(&path, true) {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) = check_store_permission(state, "files.read", "file_list") {
                        return code;
                    }
                }
                let Some(root) = caller.data().files_root.clone() else {
                    return -4;
                };
                let Some(target) = sandbox_path(&root, &path) else {
                    return -2;
                };
                let read_dir = std::fs::read_dir(&target);
                caller.as_context_mut().set_epoch_deadline(deadline);
                let Ok(entries) = read_dir else {
                    return match std::fs::metadata(&target) {
                        Ok(_) => -4,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => -1,
                        Err(_) => -4,
                    };
                };
                let mut items: Vec<(String, bool, u64)> = Vec::new();
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let meta = entry.metadata();
                    let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                    let size = if is_dir {
                        0
                    } else {
                        meta.as_ref().map(|m| m.len()).unwrap_or(0)
                    };
                    items.push((name, is_dir, size));
                }
                items.sort_by(|left, right| left.0.cmp(&right.0));
                items.truncate(256);
                let value = ConfigValue::List(
                    items
                        .into_iter()
                        .map(|(name, is_dir, size)| {
                            ConfigValue::Map(vec![
                                ("name".to_owned(), ConfigValue::Str(name)),
                                (
                                    "type".to_owned(),
                                    ConfigValue::Str(
                                        if is_dir { "dir" } else { "file" }.to_owned(),
                                    ),
                                ),
                                ("size".to_owned(), ConfigValue::Int(size as i64)),
                            ])
                        })
                        .collect(),
                );
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_list", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_read_external",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "files.external", "file_read_external")
                    {
                        return code;
                    }
                }
                let roots = caller.data().file_allowed_roots.clone();
                let result = external_file_read(&roots, &path, out_ptr, out_len);
                caller.as_context_mut().set_epoch_deadline(deadline);
                match result {
                    Ok(bytes) => {
                        let len = bytes.len();
                        if out_ptr != 0
                            && (out_len as usize) >= len
                            && !write_guest_bytes(&mut caller, out_ptr, &bytes)
                        {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_read_external", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_write_external",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             data_ptr: i32,
             data_len: i32|
             -> i32 {
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                let Some(data) = read_guest_bytes(&mut caller, data_ptr, data_len) else {
                    return -2;
                };
                if data.len() > MAX_FILE_BYTES {
                    return -2;
                }
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "files.external", "file_write_external")
                    {
                        return code;
                    }
                }
                let roots = caller.data().file_allowed_roots.clone();
                let result = resolve_external_path(&roots, &path, false);
                match result {
                    Err(code) => {
                        caller.as_context_mut().set_epoch_deadline(deadline);
                        code
                    }
                    Ok((target, _, _)) => {
                        let tmp = target.with_extension("tmp");
                        let saved = std::fs::write(&tmp, &data)
                            .and_then(|_| std::fs::rename(&tmp, &target));
                        caller.as_context_mut().set_epoch_deadline(deadline);
                        if saved.is_err() {
                            -4
                        } else {
                            0
                        }
                    }
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_write_external", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_delete_external",
            |mut caller: Caller<'_, WasmState>, path_ptr: i32, path_len: i32| -> i32 {
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "files.external", "file_delete_external")
                    {
                        return code;
                    }
                }
                let roots = caller.data().file_allowed_roots.clone();
                let result = match resolve_external_path(&roots, &path, true) {
                    Ok((target, _, _)) if target.is_dir() => Err(-2),
                    Ok((target, _, _)) => std::fs::remove_file(&target).map_err(|error| {
                        if error.kind() == std::io::ErrorKind::NotFound {
                            -1
                        } else {
                            -4
                        }
                    }),
                    Err(code) => Err(code),
                };
                caller.as_context_mut().set_epoch_deadline(deadline);
                match result {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_delete_external", error))?;
    linker
        .func_wrap(
            "atlas",
            "file_list_external",
            |mut caller: Caller<'_, WasmState>,
             path_ptr: i32,
             path_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(path) = read_guest_string(&mut caller, path_ptr, path_len) else {
                    return -2;
                };
                let deadline = caller.data().epoch_deadline_ticks;
                {
                    let state = caller.data_mut();
                    if let Err(code) =
                        check_store_permission(state, "files.external", "file_list_external")
                    {
                        return code;
                    }
                }
                let roots = caller.data().file_allowed_roots.clone();
                let result = external_file_list(&roots, &path);
                caller.as_context_mut().set_epoch_deadline(deadline);
                match result {
                    Ok(text) => {
                        let bytes = text.as_bytes();
                        let len = bytes.len();
                        if out_ptr != 0 && (out_len as usize) < len {
                            return -6;
                        }
                        if out_ptr != 0 && !write_guest_bytes(&mut caller, out_ptr, bytes) {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 file_list_external", error))?;
    linker
        .func_wrap(
            "atlas",
            "player_info",
            |mut caller: Caller<'_, WasmState>,
             name_ptr: i32,
             name_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(name) = read_guest_string(&mut caller, name_ptr, name_len) else {
                    return -2;
                };
                if !validate_player_name(&name) {
                    return -2;
                }
                let snapshot = caller.data().runtime_snapshot.clone();
                let needle = name.to_ascii_lowercase();
                let online = snapshot
                    .online_players
                    .iter()
                    .any(|player| player.eq_ignore_ascii_case(&name));
                let uuid = snapshot.player_uuids.get(&needle).cloned();
                let value = ConfigValue::Map(vec![
                    ("name".to_owned(), ConfigValue::Str(name)),
                    (
                        "uuid".to_owned(),
                        uuid.map(ConfigValue::Str).unwrap_or(ConfigValue::Null),
                    ),
                    ("online".to_owned(), ConfigValue::Bool(online)),
                ]);
                write_json_out(&mut caller, &value, out_ptr, out_len)
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 player_info", error))?;
    linker
        .func_wrap(
            "atlas",
            "http_request",
            |mut caller: Caller<'_, WasmState>,
             method_ptr: i32,
             method_len: i32,
             url_ptr: i32,
             url_len: i32,
             headers_ptr: i32,
             headers_len: i32,
             body_ptr: i32,
             body_len: i32,
             out_ptr: i32,
             out_len: i32|
             -> i32 {
                if out_ptr < 0 || out_len < 0 {
                    return -2;
                }
                let Some(method) = read_guest_string(&mut caller, method_ptr, method_len) else {
                    return -2;
                };
                let Some(url) = read_guest_string(&mut caller, url_ptr, url_len) else {
                    return -2;
                };
                let Some(headers) = read_guest_string(&mut caller, headers_ptr, headers_len) else {
                    return -2;
                };
                let Some(body) = read_guest_bytes(&mut caller, body_ptr, body_len) else {
                    return -2;
                };
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "http.request") {
                    state.violations.push(("http.request", "http_request"));
                    return -3;
                }
                let allowed = state.http_allowed_hosts.clone();
                let result = http_request_impl(&method, &url, &headers, &body, &allowed);
                // 网络调用不占用 wasm fuel/epoch；返回前不修改 deadline。
                match result {
                    Ok(text) => {
                        let bytes = text.as_bytes();
                        let len = bytes.len();
                        if out_ptr != 0 && (out_len as usize) < len {
                            return -6;
                        }
                        if out_ptr != 0 && !write_guest_bytes(&mut caller, out_ptr, bytes) {
                            return -2;
                        }
                        len.min(i32::MAX as usize) as i32
                    }
                    Err(code) => code,
                }
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 http_request", error))?;
    linker
        .func_wrap(
            "atlas",
            "http_request_async",
            |mut caller: Caller<'_, WasmState>,
             method_ptr: i32,
             method_len: i32,
             url_ptr: i32,
             url_len: i32,
             headers_ptr: i32,
             headers_len: i32,
             body_ptr: i32,
             body_len: i32|
             -> i32 {
                let Some(method) = read_guest_string(&mut caller, method_ptr, method_len) else {
                    return -2;
                };
                let Some(url) = read_guest_string(&mut caller, url_ptr, url_len) else {
                    return -2;
                };
                let Some(headers) = read_guest_string(&mut caller, headers_ptr, headers_len) else {
                    return -2;
                };
                let Some(body) = read_guest_bytes(&mut caller, body_ptr, body_len) else {
                    return -2;
                };
                if body.len() > MAX_HTTP_REQUEST_BODY || headers.len() > 8192 {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "http.request") {
                    state
                        .violations
                        .push(("http.request", "http_request_async"));
                    return -3;
                }
                let allowed = state.http_allowed_hosts.clone();
                let (scheme, authority, host, _port, _path) = match parse_http_url(&url) {
                    Ok(parts) => parts,
                    Err(()) => return -2,
                };
                if !validate_http_method(&method) {
                    return -2;
                }
                if !http_host_allowed(&allowed, &authority, &host) {
                    return -5;
                }
                let _ = scheme;
                if state.async_http_requests.len() >= 4 {
                    return -2;
                }
                state
                    .async_http_requests
                    .push((method.to_ascii_uppercase(), url, headers, body));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 http_request_async", error))?;
    linker
        .func_wrap(
            "atlas",
            "rpc_export",
            |mut caller: Caller<'_, WasmState>, method_ptr: i32, method_len: i32| -> i32 {
                let Some(method) = read_guest_string(&mut caller, method_ptr, method_len) else {
                    return -2;
                };
                if !validate_plugin_event_name(&method) {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "rpc.export") {
                    state.violations.push(("rpc.export", "rpc_export"));
                    return -3;
                }
                if state.rpc_exports.len() >= 64 {
                    return -2;
                }
                if !state.rpc_exports.contains(&method) {
                    state.rpc_exports.push(method);
                }
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 rpc_export", error))?;
    linker
        .func_wrap(
            "atlas",
            "call_plugin",
            |mut caller: Caller<'_, WasmState>,
             target_ptr: i32,
             target_len: i32,
             method_ptr: i32,
             method_len: i32,
             payload_ptr: i32,
             payload_len: i32|
             -> i32 {
                let Some(target) = read_guest_string(&mut caller, target_ptr, target_len) else {
                    return -2;
                };
                let Some(method) = read_guest_string(&mut caller, method_ptr, method_len) else {
                    return -2;
                };
                let Some(payload) = read_guest_string(&mut caller, payload_ptr, payload_len) else {
                    return -2;
                };
                if !validate_plugin_id(&target)
                    || !validate_plugin_event_name(&method)
                    || payload.len() > 8192
                {
                    return -2;
                }
                let state = caller.data_mut();
                if !state.permissions.iter().any(|p| p == "rpc.call") {
                    state.violations.push(("rpc.call", "call_plugin"));
                    return -3;
                }
                if state.rpc_calls.len() >= 16 {
                    return -2;
                }
                state.rpc_calls.push((target, method, payload));
                0
            },
        )
        .map_err(|error| wasm_error("注册宿主函数 call_plugin", error))?;
    Ok(linker)
}

fn optional_export<Params, Results>(
    instance: &Instance,
    store: &mut Store<WasmState>,
    name: &str,
) -> Result<Option<TypedFunc<Params, Results>>, PluginError>
where
    Params: WasmParams,
    Results: WasmResults,
{
    if instance.get_export(&mut *store, name).is_none() {
        return Ok(None);
    }
    instance
        .get_typed_func::<Params, Results>(&mut *store, name)
        .map(Some)
        .map_err(|error| wasm_error(&format!("导出 `{name}` 签名不符"), error))
}

fn arm(store: &mut Store<WasmState>, config: &WasmRuntimeConfig) -> Result<(), PluginError> {
    store
        .set_fuel(config.fuel_per_call)
        .map_err(|error| wasm_error("设置 fuel", error))?;
    store.set_epoch_deadline(config.epoch_deadline_ticks);
    Ok(())
}

fn event_payload_text(event: &Event) -> String {
    match event.effective_payload() {
        EventPayload::None => "none".to_owned(),
        EventPayload::Info(info) => format!("info:{}", info.message),
        EventPayload::Player { name } => format!("player:{name}"),
        EventPayload::Text(text) => format!("text:{text}"),
        EventPayload::Plugin { id } => format!("plugin:{id}"),
        EventPayload::Cbor(bytes) => format!("cbor:{}", hex_encode(&bytes)),
    }
}

/// 字节转小写十六进制。
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `ConfigValue` → `Cbor`（JSON 子集 ↔ CBOR 结构；Bytes 仅在裸 CBOR 中使用）。
fn config_to_cbor(value: &ConfigValue) -> Result<Cbor, ()> {
    Ok(match value {
        ConfigValue::Null => Cbor::Null,
        ConfigValue::Bool(value) => Cbor::Bool(*value),
        ConfigValue::Int(value) => {
            if *value >= 0 {
                Cbor::UInt(*value as u64)
            } else {
                Cbor::NInt(*value)
            }
        }
        ConfigValue::Float(value) => Cbor::Float(*value),
        ConfigValue::Str(value) => Cbor::Text(value.clone()),
        ConfigValue::List(items) => Cbor::Array(
            items
                .iter()
                .map(config_to_cbor)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        ConfigValue::Map(entries) => Cbor::Map(
            entries
                .iter()
                .map(|(key, value)| Ok((Cbor::Text(key.clone()), config_to_cbor(value)?)))
                .collect::<Result<Vec<_>, ()>>()?,
        ),
    })
}

/// `Cbor` → `ConfigValue`（JSON 桥；字节串/非文本映射键/非有限浮点不支持 → `Err`）。
fn cbor_to_config(value: &Cbor) -> Result<ConfigValue, ()> {
    Ok(match value {
        Cbor::Null => ConfigValue::Null,
        Cbor::Bool(value) => ConfigValue::Bool(*value),
        Cbor::UInt(value) => ConfigValue::Int(i64::try_from(*value).map_err(|_| ())?),
        Cbor::NInt(value) => ConfigValue::Int(*value),
        Cbor::Float(value) => {
            if value.is_finite() {
                ConfigValue::Float(*value)
            } else {
                ConfigValue::Null
            }
        }
        Cbor::Text(value) => ConfigValue::Str(value.clone()),
        Cbor::Bytes(_) => return Err(()),
        Cbor::Array(items) => ConfigValue::List(
            items
                .iter()
                .map(cbor_to_config)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Cbor::Map(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                let Cbor::Text(key) = key else {
                    return Err(());
                };
                out.push((key.clone(), cbor_to_config(value)?));
            }
            ConfigValue::Map(out)
        }
    })
}

/// 后台 HTTP 结果（工作线程 → 主循环；由 `service_async` 轮询）。
struct AsyncHttpResult {
    caller_id: String,
    request_id: u64,
    result: Result<String, i32>,
}

/// 按 FR-PLG-15 计算插件生效配额：manifest 只能低于/等于宿主上限，超过即拒绝加载；
/// 未声明字段沿用宿主默认；`max_instances` 当前宿主上限为 1（单实例/插件）。
fn effective_config(
    host: &WasmRuntimeConfig,
    limits: &PluginLimits,
) -> Result<WasmRuntimeConfig, PluginError> {
    let mut config = host.clone();
    fn lower(name: &str, declared: Option<u64>, cap: u64) -> Result<Option<u64>, PluginError> {
        let Some(value) = declared else {
            return Ok(None);
        };
        if value == 0 {
            return Err(PluginError::Manifest(format!("limits.{name} 必须为正整数")));
        }
        if value > cap {
            return Err(PluginError::Manifest(format!(
                "limits.{name}={value} 超过宿主上限 {cap}"
            )));
        }
        Ok(Some(value))
    }
    if let Some(value) = lower(
        "memory_bytes",
        limits.memory_bytes,
        host.memory_limit_bytes as u64,
    )? {
        config.memory_limit_bytes = value as usize;
    }
    if let Some(value) = lower("fuel_per_call", limits.fuel_per_call, host.fuel_per_call)? {
        config.fuel_per_call = value;
    }
    if let Some(value) = lower(
        "epoch_deadline_ticks",
        limits.epoch_deadline_ticks,
        host.epoch_deadline_ticks,
    )? {
        config.epoch_deadline_ticks = value;
    }
    if let Some(value) = lower(
        "max_wasm_stack_bytes",
        limits.max_wasm_stack_bytes,
        host.max_wasm_stack_bytes as u64,
    )? {
        config.max_wasm_stack_bytes = value as usize;
    }
    if let Some(value) = lower("max_handles", limits.max_handles, host.max_handles as u64)? {
        config.max_handles = value as usize;
    }
    if let Some(value) = lower("max_instances", limits.max_instances, 1)? {
        if value != 1 {
            return Err(PluginError::Manifest(format!(
                "limits.max_instances={value} 超过宿主上限 1"
            )));
        }
    }
    config.validate()?;
    Ok(config)
}

/// wasmtime 执行器：实现 [`PluginRuntime`]，按原型 ABI v1 加载/执行 WASM 插件。
pub struct WasmRuntime {
    engine: Engine,
    linker: Linker<WasmState>,
    config: WasmRuntimeConfig,
    /// 各插件生效配额（由宿主上限 + manifest.limits 计算；FR-PLG-15）。
    effective_configs: BTreeMap<String, WasmRuntimeConfig>,
    instances: BTreeMap<String, WasmInstance>,
    logs: Vec<PluginLog>,
    pending_registrations: Vec<CommandRegistration>,
    pending_subscriptions: Vec<SubscriptionUpdate>,
    pending_command_args: Vec<CommandArgsUpdate>,
    pending_violations: Vec<CapabilityViolation>,
    pending_server_writes: Vec<PluginServerWrite>,
    pending_permission_updates: Vec<PluginPermissionUpdate>,
    pending_scheduled_tasks: Vec<ScheduledTask>,
    pending_cancelled_tasks: Vec<CancelledTask>,
    pending_cancelled_events: Vec<(String, String)>,
    pending_custom_event_registrations: Vec<CustomEventRegistration>,
    pending_emitted_events: Vec<EmittedEvent>,
    pending_emitted_cbor_events: Vec<(String, String, Vec<u8>)>,
    pending_rpc_exports: Vec<(String, String)>,
    pending_rpc_calls: Vec<(String, String, String, String)>,
    pending_async_http_requests: Vec<(String, String, String, String, Vec<u8>)>,
    async_sender: std::sync::mpsc::Sender<AsyncHttpResult>,
    async_receiver: std::sync::mpsc::Receiver<AsyncHttpResult>,
    next_async_id: u64,
    config_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    http_allowed_hosts: Vec<String>,
    file_allowed_roots: Vec<PathBuf>,
    /// 单插件数据目录总配额（FR-CAP-03；`None` = 不限制）。
    data_quota_bytes: Option<u64>,
    permission_file: Option<PermissionFile>,
    runtime_snapshot: RuntimeSnapshot,
    stats: WasmRuntimeStats,
    _ticker: EpochTicker,
}

impl fmt::Debug for WasmRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmRuntime")
            .field("config", &self.config)
            .field("loaded", &self.instances.keys().collect::<Vec<_>>())
            .field("stats", &self.stats)
            .finish()
    }
}

impl WasmRuntime {
    pub fn new(config: WasmRuntimeConfig) -> Result<Self, PluginError> {
        config.validate()?;
        let engine = config_engine(&config)?;
        let linker = build_linker(&engine)?;
        let ticker = EpochTicker::start(engine.clone(), config.epoch_tick_ms);
        let (async_sender, async_receiver) = std::sync::mpsc::channel();
        Ok(Self {
            engine,
            linker,
            config,
            effective_configs: BTreeMap::new(),
            instances: BTreeMap::new(),
            logs: Vec::new(),
            pending_registrations: Vec::new(),
            pending_subscriptions: Vec::new(),
            pending_command_args: Vec::new(),
            pending_violations: Vec::new(),
            pending_server_writes: Vec::new(),
            pending_permission_updates: Vec::new(),
            pending_scheduled_tasks: Vec::new(),
            pending_cancelled_tasks: Vec::new(),
            pending_cancelled_events: Vec::new(),
            pending_custom_event_registrations: Vec::new(),
            pending_emitted_events: Vec::new(),
            pending_emitted_cbor_events: Vec::new(),
            pending_rpc_exports: Vec::new(),
            pending_rpc_calls: Vec::new(),
            pending_async_http_requests: Vec::new(),
            async_sender: async_sender.clone(),
            async_receiver: async_receiver,
            next_async_id: 0,
            config_dir: None,
            data_dir: None,
            http_allowed_hosts: Vec::new(),
            file_allowed_roots: Vec::new(),
            data_quota_bytes: None,
            permission_file: None,
            runtime_snapshot: RuntimeSnapshot::default(),
            stats: WasmRuntimeStats::default(),
            _ticker: ticker,
        })
    }

    /// 设置单插件数据目录总配额（字节；FR-CAP-03；`None`/0 = 不限制）。
    pub fn with_data_quota_bytes(mut self, quota: Option<u64>) -> Self {
        self.data_quota_bytes = quota.filter(|value| *value > 0);
        self
    }

    /// 设置单插件数据目录总配额（对后续加载/重建实例生效）。
    pub fn set_data_quota_bytes(&mut self, quota: Option<u64>) {
        self.data_quota_bytes = quota.filter(|value| *value > 0);
        for instance in self.instances.values_mut() {
            instance.store.data_mut().data_quota_bytes = self.data_quota_bytes;
        }
    }

    /// 本插件的配置文件路径（`<config_dir>/<plugin_id>/config.yml`）。
    fn config_path_for(&self, plugin_id: &str) -> Option<PathBuf> {
        self.config_dir
            .as_ref()
            .map(|dir| dir.join(plugin_id).join("config.yml"))
    }

    /// 本插件的私有 KV 存储文件路径（`<data_dir>/<plugin_id>/store.json`）。
    fn data_path_for(&self, plugin_id: &str) -> Option<PathBuf> {
        self.data_dir
            .as_ref()
            .map(|dir| dir.join(plugin_id).join("store.json"))
    }

    /// 本插件的沙箱文件根目录（`<data_dir>/<plugin_id>/files/`）。
    fn files_root_for(&self, plugin_id: &str) -> Option<PathBuf> {
        self.data_dir
            .as_ref()
            .map(|dir| dir.join(plugin_id).join("files"))
    }

    /// 把本次回调收集到的副作用并入运行时队列（供宿主在回调后 drain）。
    fn apply_side_effects(&mut self, plugin_id: &str, effects: SideEffects) {
        for entry in effects.logs {
            self.logs.push(PluginLog {
                plugin_id: plugin_id.to_owned(),
                level: entry.level,
                message: entry.message,
            });
        }
        for (prefix, name, description, level) in effects.registrations {
            self.pending_registrations.push(CommandRegistration {
                plugin_id: plugin_id.to_owned(),
                prefix,
                name,
                description,
                level,
            });
        }
        for (prefix, name, spec) in effects.command_args {
            self.pending_command_args.push(CommandArgsUpdate {
                plugin_id: plugin_id.to_owned(),
                prefix,
                name,
                spec,
            });
        }
        for (capability, api) in effects.violations {
            self.pending_violations.push(CapabilityViolation {
                plugin_id: plugin_id.to_owned(),
                capability,
                api,
            });
        }
        if !effects.subscriptions.is_empty() {
            self.pending_subscriptions.push(SubscriptionUpdate {
                plugin_id: plugin_id.to_owned(),
                patterns: effects.subscriptions,
            });
        }
        for line in effects.server_writes {
            self.pending_server_writes.push(PluginServerWrite {
                plugin_id: plugin_id.to_owned(),
                line,
            });
        }
        for (player, level) in effects.permission_updates {
            self.pending_permission_updates
                .push(PluginPermissionUpdate {
                    plugin_id: plugin_id.to_owned(),
                    player,
                    level,
                });
        }
        for (task_id, delay_ms, payload, repeat) in effects.scheduled_tasks {
            self.pending_scheduled_tasks.push(ScheduledTask {
                plugin_id: plugin_id.to_owned(),
                task_id,
                delay_ms,
                payload,
                repeat,
            });
        }
        for task_id in effects.cancelled_tasks {
            self.pending_cancelled_tasks.push(CancelledTask {
                plugin_id: plugin_id.to_owned(),
                task_id,
            });
        }
        for name in effects.custom_event_registrations {
            self.pending_custom_event_registrations
                .push(CustomEventRegistration {
                    plugin_id: plugin_id.to_owned(),
                    name,
                });
        }
        for (name, payload) in effects.emitted_events {
            self.pending_emitted_events.push(EmittedEvent {
                plugin_id: plugin_id.to_owned(),
                name,
                payload,
            });
        }
        for (name, bytes) in effects.emitted_cbor_events {
            self.pending_emitted_cbor_events
                .push((plugin_id.to_owned(), name, bytes));
        }
        for method in effects.rpc_exports {
            self.pending_rpc_exports
                .push((plugin_id.to_owned(), method));
        }
        for (target, method, payload) in effects.rpc_calls {
            self.pending_rpc_calls
                .push((plugin_id.to_owned(), target, method, payload));
        }
        for (method, url, headers, body) in effects.async_http_requests {
            self.pending_async_http_requests.push((
                plugin_id.to_owned(),
                method,
                url,
                headers,
                body,
            ));
        }
    }

    /// 收集本次回调的全部副作用（日志/命令注册/参数规格/权限违规/订阅/服务端写入/权限修改/定时任务/
    /// 任务取消）并入运行时队列（供宿主在回调后 drain）。
    fn drain_side_effects(&mut self, plugin_id: &str, store: &mut Store<WasmState>) {
        let effects = collect_side_effects(store);
        self.apply_side_effects(plugin_id, effects);
    }

    pub fn config(&self) -> &WasmRuntimeConfig {
        &self.config
    }

    /// 指定插件当前生效的配额（宿主上限经 manifest.limits 收紧；未加载返回 `None`）。
    pub fn effective_config(&self, plugin_id: &str) -> Option<&WasmRuntimeConfig> {
        self.effective_configs.get(plugin_id)
    }

    pub fn stats(&self) -> &WasmRuntimeStats {
        &self.stats
    }

    pub fn logs(&self) -> &[PluginLog] {
        &self.logs
    }

    pub fn take_logs(&mut self) -> Vec<PluginLog> {
        std::mem::take(&mut self.logs)
    }

    pub fn loaded_ids(&self) -> Vec<&str> {
        self.instances.keys().map(String::as_str).collect()
    }

    fn instantiate(
        &self,
        module: &Module,
        plugin_id: &str,
        permissions: &[String],
    ) -> Result<WasmInstance, PluginError> {
        let config = self
            .effective_configs
            .get(plugin_id)
            .cloned()
            .unwrap_or_else(|| self.config.clone());
        let limits = StoreLimitsBuilder::new()
            .memory_size(config.memory_limit_bytes)
            .table_elements(config.table_elements)
            .build();
        let state = WasmState {
            handles: Vec::new(),
            logs: Vec::new(),
            registrations: Vec::new(),
            replies: Vec::new(),
            permissions: permissions.to_vec(),
            config_path: self.config_path_for(plugin_id),
            data_path: self.data_path_for(plugin_id),
            files_root: self.files_root_for(plugin_id),
            data_quota_bytes: self.data_quota_bytes,
            http_allowed_hosts: self.http_allowed_hosts.clone(),
            file_allowed_roots: self.file_allowed_roots.clone(),
            violations: Vec::new(),
            permission_file: self.permission_file.clone(),
            event_payload: None,
            subscriptions: Vec::new(),
            command_args: Vec::new(),
            server_writes: Vec::new(),
            permission_updates: Vec::new(),
            next_task_id: 0,
            scheduled_tasks: Vec::new(),
            cancelled_tasks: Vec::new(),
            event_cancelled: false,
            event_payload_modified: false,
            event_pending_payload: None,
            event_pending_message: None,
            custom_event_registrations: Vec::new(),
            emitted_events: Vec::new(),
            emitted_cbor_events: Vec::new(),
            rpc_exports: Vec::new(),
            rpc_calls: Vec::new(),
            async_http_requests: Vec::new(),
            event_time_ms: 0,
            runtime_snapshot: self.runtime_snapshot.clone(),
            epoch_deadline_ticks: config.epoch_deadline_ticks,
            limits,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        // 实例化阶段同样给配额预算：Rust cdylib 等模块可能在 start 函数/构造器里执行代码
        // （如 `__wasm_call_ctors`）；若 fuel 为 0 会在实例化时 `OutOfFuel` 而无法加载。
        store
            .set_fuel(config.fuel_per_call)
            .map_err(|error| wasm_error("设置 fuel", error))?;
        store.set_epoch_deadline(config.epoch_deadline_ticks);
        let instance = self
            .linker
            .instantiate(&mut store, module)
            .map_err(|error| wasm_error("实例化", error))?;
        let on_event = optional_export::<(i64, i64), i32>(&instance, &mut store, "atlas_on_event")?;
        let on_load = optional_export::<(), i32>(&instance, &mut store, "atlas_on_load")?;
        let on_unload = optional_export::<(), i32>(&instance, &mut store, "atlas_on_unload")?;
        let on_command = optional_export::<(i64, i64, i32, i64), i32>(
            &instance,
            &mut store,
            "atlas_on_command",
        )?;
        let on_complete =
            optional_export::<(i64, i64), i32>(&instance, &mut store, "atlas_on_complete")?;
        let on_timer = optional_export::<(i32, i64), i32>(&instance, &mut store, "atlas_on_timer")?;
        let on_gate = optional_export::<(i64, i64), i32>(&instance, &mut store, "atlas_on_gate")?;
        let on_rpc = optional_export::<(i64, i64), i32>(&instance, &mut store, "atlas_on_rpc")?;
        // 允许只处理命令/事件/RPC 的插件（含无事件/命令的库插件：仅导出 `atlas_on_rpc`）。
        if on_event.is_none() && on_command.is_none() && on_rpc.is_none() {
            return Err(PluginError::Io(
                "插件缺少导出：至少需要 `atlas_on_event`、`atlas_on_command` 或 `atlas_on_rpc(method: i64, payload: i64) -> i32` 之一"
                    .to_owned(),
            ));
        }
        let mut wasm_instance = WasmInstance {
            module: module.clone(),
            store,
            on_event,
            on_load,
            on_unload,
            on_command,
            on_complete,
            on_timer,
            on_gate,
            on_rpc,
            needs_rebuild: false,
            config: config.clone(),
        };
        if let Some(on_load) = wasm_instance.on_load.as_ref() {
            arm(&mut wasm_instance.store, &config)?;
            match on_load.call(&mut wasm_instance.store, ()) {
                Ok(0) => {}
                Ok(code) => {
                    return Err(PluginError::Io(format!(
                        "插件 `atlas_on_load` 返回错误码 {code}"
                    )))
                }
                Err(error) => return Err(wasm_error("atlas_on_load", error)),
            }
        }
        Ok(wasm_instance)
    }

    /// 应用 manifest `config` 默认值：合并进 `<config>/<plugin_id>/config.yml`（仅补缺失键）。
    /// 未启用配置存储时跳过；文件读写/解析失败使加载失败。
    fn apply_config_defaults(
        &self,
        plugin_id: &str,
        defaults: &PluginConfig,
    ) -> Result<(), PluginError> {
        let Some(path) = self.config_path_for(plugin_id) else {
            return Ok(());
        };
        let mut config = load_plugin_config(&path).map_err(|error| {
            PluginError::Io(format!("读取插件 `{plugin_id}` 配置失败：{error}"))
        })?;
        if config.fill_defaults(defaults) {
            save_plugin_config(&path, &config).map_err(|error| {
                PluginError::Io(format!("写入插件 `{plugin_id}` 配置默认值失败：{error}"))
            })?;
        }
        Ok(())
    }

    /// 确认插件实例存在；trap 后惰性重建实例（保留 Store 与宿主状态约定，重建后为新 Store/实例）。
    fn ensure_instance(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let Some(existing) = self.instances.get(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        if existing.needs_rebuild {
            let module = existing.module.clone();
            let permissions = existing.store.data().permissions.clone();
            let mut fresh = self.instantiate(&module, plugin_id, &permissions)?;
            self.drain_side_effects(plugin_id, &mut fresh.store);
            self.instances.insert(plugin_id.to_owned(), fresh);
            self.stats.rebuilds += 1;
        }
        Ok(())
    }
}

impl PluginRuntime for WasmRuntime {
    fn runtime_stats(&self) -> RuntimeStats {
        let stats = &self.stats;
        RuntimeStats {
            loads: stats.loads,
            unloads: stats.unloads,
            events_ok: stats.events_ok,
            events_failed: stats.events_failed,
            commands_ok: stats.commands_ok,
            commands_failed: stats.commands_failed,
            traps: stats.traps,
            rebuilds: stats.rebuilds,
            event_time_us: stats.event_time_us,
            command_time_us: stats.command_time_us,
        }
    }

    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError> {
        let plugin_id = manifest.id.clone();
        if self.instances.contains_key(&plugin_id) {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 已加载")));
        }
        let module = Module::new(&self.engine, component).map_err(|error| {
            wasm_error(
                &format!("插件 `{plugin_id}` 编译 WASM 组件（期望 .wasm 二进制）"),
                error,
            )
        })?;
        // FR-EVO-05：弃用告警（旧 ABI 仍可加载，但记录告警并提示迁移；计划在下一个主版本移除）。
        let deprecated: Vec<String> = module
            .imports()
            .filter(|import| import.module() == "atlas")
            .filter_map(|import| {
                DEPRECATED_HOST_IMPORTS
                    .iter()
                    .find(|(name, _, _)| *name == import.name())
                    .map(|(name, since, removal)| {
                        format!(
                            "使用已弃用的宿主 ABI `atlas.{name}`（自 API {since} 弃用，计划 API {removal} 移除；请迁移到新 ABI）"
                        )
                    })
            })
            .collect();
        for message in deprecated {
            self.logs.push(PluginLogLine {
                plugin_id: plugin_id.clone(),
                level: 1,
                message,
            });
        }
        let permissions = manifest.permissions.clone();
        if let Some(defaults) = manifest.config_defaults() {
            self.apply_config_defaults(&plugin_id, &defaults)?;
        }
        let effective = effective_config(&self.config, &manifest.limits)?;
        self.effective_configs.insert(plugin_id.clone(), effective);
        let mut instance = self.instantiate(&module, &plugin_id, &permissions)?;
        // `atlas_on_load` 期间写入 Store 内的日志/注册/违规/服务端写入等并入运行时队列（供宿主取走）。
        self.drain_side_effects(&plugin_id, &mut instance.store);
        self.instances.insert(plugin_id, instance);
        self.stats.loads += 1;
        Ok(())
    }

    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let Some(mut instance) = self.instances.remove(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        self.effective_configs.remove(plugin_id);
        self.stats.unloads += 1;
        let result = if let Some(on_unload) = instance.on_unload.as_ref() {
            let config = instance.config.clone();
            match arm(&mut instance.store, &config) {
                Ok(()) => on_unload
                    .call(&mut instance.store, ())
                    .map_err(|error| wasm_error("atlas_on_unload", error)),
                Err(error) => Err(error),
            }
        } else {
            Ok(0)
        };
        self.drain_side_effects(plugin_id, &mut instance.store);
        instance.store.data_mut().registrations.clear();
        instance.store.data_mut().replies.clear();
        match result {
            Ok(0) => Ok(()),
            Ok(code) => Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 的 `atlas_on_unload` 返回错误码 {code}"
            ))),
            Err(error) => Err(error),
        }
    }

    fn on_event(&mut self, plugin_id: &str, event: &Event) -> Result<(), PluginError> {
        self.ensure_instance(plugin_id)?;
        let max_handles = self
            .effective_configs
            .get(plugin_id)
            .map(|config| config.max_handles)
            .unwrap_or(self.config.max_handles);
        if max_handles < 2 {
            self.stats.events_failed += 1;
            return Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 句柄配额不足（事件回调需要 2 个句柄，上限 {}）",
                max_handles
            )));
        }
        let name = event.name.as_bytes().to_vec();
        let effective = event.effective_payload();
        let payload = event_payload_text(event).into_bytes();
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        // 仅处理命令的插件没有 `atlas_on_event`：事件分发为无操作（仍计入已分发事件）。
        let Some(on_event) = instance.on_event.as_ref() else {
            return Ok(());
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(name);
            state.handles.push(payload);
            state.event_payload = Some(effective);
            state.event_cancelled = false;
            state.event_payload_modified = false;
            state.event_pending_payload = None;
            state.event_pending_message = None;
            state.event_time_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0);
        }
        let config = instance.config.clone();
        let callback_started = std::time::Instant::now();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => match on_event.call(&mut instance.store, (0, 1)) {
                Ok(code) => Ok(code),
                Err(error) => {
                    let kind = trap_kind(&error);
                    Err((kind, error.to_string()))
                }
            },
            Err(error) => Err((None, error.to_string())),
        };
        self.stats.event_time_us += callback_started.elapsed().as_micros() as u64;
        // 收集本次回调产生的全部副作用（日志/注册/违规/服务端写入/定时任务/取消/事件修改等）。
        let cancelled = instance.store.data().event_cancelled;
        let modified = instance.store.data().event_payload_modified;
        let pending_payload = instance.store.data().event_pending_payload.clone();
        let pending_message = instance.store.data().event_pending_message.clone();
        let effects = collect_side_effects(&mut instance.store);
        {
            let state = instance.store.data_mut();
            state.replies.clear();
            state.event_payload = None;
            state.event_cancelled = false;
            state.event_payload_modified = false;
            state.event_pending_payload = None;
            state.event_pending_message = None;
            state.event_time_ms = 0;
        }
        // 事件修改：写回共享 Event 的覆盖载荷，后续插件/总线监听器读取生效载荷。
        if modified {
            if let Some(payload) = pending_payload {
                event.set_payload(payload);
            } else if let Some(message) = pending_message {
                if let EventPayload::Info(mut info) = event.effective_payload() {
                    info.message = message;
                    event.set_payload(EventPayload::Info(info));
                }
            }
        }
        self.apply_side_effects(plugin_id, effects);
        if cancelled {
            self.pending_cancelled_events
                .push((plugin_id.to_owned(), event.name.clone()));
        }
        match outcome {
            Ok(0) => {
                self.stats.events_ok += 1;
                Ok(())
            }
            Ok(code) => {
                self.stats.events_failed += 1;
                Err(PluginError::Io(format!(
                    "插件 `{plugin_id}` 事件 `{}` 返回错误码 {code}",
                    event.name
                )))
            }
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                self.stats.events_failed += 1;
                match kind {
                    Some(kind) => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 事件 `{}` trap：{kind}（{message}）",
                        event.name
                    ))),
                    None => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 事件 `{}` 执行失败：{message}",
                        event.name
                    ))),
                }
            }
        }
    }

    fn take_logs(&mut self) -> Vec<PluginLogLine> {
        std::mem::take(&mut self.logs)
    }

    fn take_command_registrations(&mut self) -> Vec<CommandRegistration> {
        std::mem::take(&mut self.pending_registrations)
    }

    fn take_subscriptions(&mut self) -> Vec<SubscriptionUpdate> {
        std::mem::take(&mut self.pending_subscriptions)
    }

    fn take_command_args(&mut self) -> Vec<CommandArgsUpdate> {
        std::mem::take(&mut self.pending_command_args)
    }

    fn set_runtime_snapshot(&mut self, snapshot: &RuntimeSnapshot) {
        if self.runtime_snapshot == *snapshot {
            return;
        }
        self.runtime_snapshot = snapshot.clone();
        for instance in self.instances.values_mut() {
            instance.store.data_mut().runtime_snapshot = snapshot.clone();
        }
    }

    fn set_config_dir(&mut self, dir: PathBuf) {
        self.config_dir = Some(dir.clone());
        for (plugin_id, instance) in self.instances.iter_mut() {
            instance.store.data_mut().config_path = Some(dir.join(plugin_id).join("config.yml"));
        }
    }

    fn set_data_dir(&mut self, dir: PathBuf) {
        self.data_dir = Some(dir.clone());
        for (plugin_id, instance) in self.instances.iter_mut() {
            instance.store.data_mut().data_path = Some(dir.join(plugin_id).join("store.json"));
            instance.store.data_mut().files_root = Some(dir.join(plugin_id).join("files"));
        }
    }

    fn set_http_allowed_hosts(&mut self, hosts: Vec<String>) {
        self.http_allowed_hosts = hosts.clone();
        for instance in self.instances.values_mut() {
            instance.store.data_mut().http_allowed_hosts = hosts.clone();
        }
    }

    fn set_file_allowed_roots(&mut self, roots: Vec<PathBuf>) {
        self.file_allowed_roots = roots.clone();
        for instance in self.instances.values_mut() {
            instance.store.data_mut().file_allowed_roots = roots.clone();
        }
    }

    fn set_permissions(&mut self, permissions: &PermissionFile) {
        if self.permission_file.as_ref() == Some(permissions) {
            return;
        }
        self.permission_file = Some(permissions.clone());
        for instance in self.instances.values_mut() {
            instance.store.data_mut().permission_file = Some(permissions.clone());
        }
    }

    fn take_violations(&mut self) -> Vec<CapabilityViolation> {
        std::mem::take(&mut self.pending_violations)
    }

    fn take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        std::mem::take(&mut self.pending_server_writes)
    }

    fn take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        std::mem::take(&mut self.pending_permission_updates)
    }

    fn take_scheduled_tasks(&mut self) -> Vec<ScheduledTask> {
        std::mem::take(&mut self.pending_scheduled_tasks)
    }

    fn take_cancelled_tasks(&mut self) -> Vec<CancelledTask> {
        std::mem::take(&mut self.pending_cancelled_tasks)
    }

    fn take_cancelled_events(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pending_cancelled_events)
    }

    fn take_custom_event_registrations(&mut self) -> Vec<CustomEventRegistration> {
        std::mem::take(&mut self.pending_custom_event_registrations)
    }

    fn take_emitted_events(&mut self) -> Vec<EmittedEvent> {
        std::mem::take(&mut self.pending_emitted_events)
    }

    fn take_emitted_cbor_events(&mut self) -> Vec<(String, String, Vec<u8>)> {
        std::mem::take(&mut self.pending_emitted_cbor_events)
    }

    fn take_rpc_exports(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pending_rpc_exports)
    }

    fn take_rpc_calls(&mut self) -> Vec<(String, String, String, String)> {
        std::mem::take(&mut self.pending_rpc_calls)
    }

    fn take_async_http_requests(&mut self) -> Vec<(String, String, String, String, Vec<u8>)> {
        std::mem::take(&mut self.pending_async_http_requests)
    }

    fn service_async(&mut self) -> Vec<(String, String)> {
        // 启动新排队的后台 HTTP 请求（每线程一次请求；主机允许列表已在入队时校验）。
        let pending = std::mem::take(&mut self.pending_async_http_requests);
        let allowed = self.http_allowed_hosts.clone();
        for (caller_id, method, url, headers, body) in pending {
            self.next_async_id += 1;
            let request_id = self.next_async_id;
            let sender = self.async_sender.clone();
            let allowed = allowed.clone();
            std::thread::spawn(move || {
                let result = http_request_impl(&method, &url, &headers, &body, &allowed);
                let _ = sender.send(AsyncHttpResult {
                    caller_id,
                    request_id,
                    result,
                });
            });
        }
        // 轮询已完成的后台请求，构造 `atlas.http_response` 载荷。
        let mut completed = Vec::new();
        while let Ok(done) = self.async_receiver.try_recv() {
            let payload = match done.result {
                Ok(response) => format!(
                    "{{\"id\":{},\"ok\":true,\"response\":{}}}",
                    done.request_id, response
                ),
                Err(code) => format!(
                    "{{\"id\":{},\"ok\":false,\"error\":\"HTTP 请求失败\",\"code\":{}}}",
                    done.request_id, code
                ),
            };
            completed.push((done.caller_id, payload));
        }
        completed
    }

    fn on_complete(
        &mut self,
        plugin_id: &str,
        trigger: &str,
        args_prefix: &str,
    ) -> Result<Option<Vec<String>>, PluginError> {
        self.ensure_instance(plugin_id)?;
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        let Some(on_complete) = instance.on_complete.as_ref() else {
            return Ok(None);
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(trigger.as_bytes().to_vec());
            state.handles.push(args_prefix.as_bytes().to_vec());
            state.replies.clear();
        }
        let config = instance.config.clone();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => match on_complete.call(&mut instance.store, (0, 1)) {
                Ok(code) => Ok(code),
                Err(error) => {
                    let kind = trap_kind(&error);
                    Err((kind, error.to_string()))
                }
            },
            Err(error) => Err((None, error.to_string())),
        };
        let replies = std::mem::take(&mut instance.store.data_mut().replies);
        let effects = collect_side_effects(&mut instance.store);
        self.apply_side_effects(plugin_id, effects);
        match outcome {
            Ok(0) => Ok(Some(replies)),
            Ok(code) => Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 动态补全 `{trigger}` 返回错误码 {code}"
            ))),
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                match kind {
                    Some(kind) => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 动态补全 `{trigger}` trap：{kind}（{message}）"
                    ))),
                    None => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 动态补全 `{trigger}` 执行失败：{message}"
                    ))),
                }
            }
        }
    }

    fn on_timer(
        &mut self,
        plugin_id: &str,
        task_id: i32,
        payload: &str,
    ) -> Result<(), PluginError> {
        self.ensure_instance(plugin_id)?;
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        let Some(on_timer) = instance.on_timer.as_ref() else {
            return Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 未导出 `atlas_on_timer(task_id: i32, payload: i64) -> i32`（无法执行定时任务 `{task_id}`）"
            )));
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(payload.as_bytes().to_vec());
            state.replies.clear();
        }
        let config = instance.config.clone();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => match on_timer.call(&mut instance.store, (task_id, 0)) {
                Ok(code) => Ok(code),
                Err(error) => {
                    let kind = trap_kind(&error);
                    Err((kind, error.to_string()))
                }
            },
            Err(error) => Err((None, error.to_string())),
        };
        let effects = collect_side_effects(&mut instance.store);
        instance.store.data_mut().replies.clear();
        self.apply_side_effects(plugin_id, effects);
        match outcome {
            Ok(0) => Ok(()),
            Ok(code) => Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 定时任务 `{task_id}` 返回错误码 {code}"
            ))),
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                match kind {
                    Some(kind) => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 定时任务 `{task_id}` trap：{kind}（{message}）"
                    ))),
                    None => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 定时任务 `{task_id}` 执行失败：{message}"
                    ))),
                }
            }
        }
    }

    fn on_gate(
        &mut self,
        plugin_id: &str,
        event: &str,
        context: &str,
    ) -> Result<Option<i32>, PluginError> {
        self.ensure_instance(plugin_id)?;
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        let Some(on_gate) = instance.on_gate.as_ref() else {
            return Ok(None);
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(event.as_bytes().to_vec());
            state.handles.push(context.as_bytes().to_vec());
            state.replies.clear();
        }
        let config = instance.config.clone();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => match on_gate.call(&mut instance.store, (0, 1)) {
                Ok(code) => Ok(code),
                Err(error) => {
                    let kind = trap_kind(&error);
                    Err((kind, error.to_string()))
                }
            },
            Err(error) => Err((None, error.to_string())),
        };
        let effects = collect_side_effects(&mut instance.store);
        instance.store.data_mut().replies.clear();
        self.apply_side_effects(plugin_id, effects);
        match outcome {
            Ok(code) if (0..=2).contains(&code) => Ok(Some(code)),
            Ok(code) => Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 裁决 `{event}` 返回非法码 {code}（期望 0=放行/1=拒绝/2=弃权）"
            ))),
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                match kind {
                    Some(kind) => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 裁决 `{event}` trap：{kind}（{message}）"
                    ))),
                    None => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 裁决 `{event}` 执行失败：{message}"
                    ))),
                }
            }
        }
    }

    fn on_rpc(
        &mut self,
        plugin_id: &str,
        method: &str,
        payload: &str,
    ) -> Result<String, PluginError> {
        self.ensure_instance(plugin_id)?;
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        let Some(on_rpc) = instance.on_rpc.as_ref() else {
            return Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 未导出 `atlas_on_rpc(method: i64, payload: i64) -> i32`"
            )));
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(method.as_bytes().to_vec());
            state.handles.push(payload.as_bytes().to_vec());
            state.replies.clear();
        }
        let config = instance.config.clone();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => match on_rpc.call(&mut instance.store, (0, 1)) {
                Ok(code) => Ok(code),
                Err(error) => {
                    let kind = trap_kind(&error);
                    Err((kind, error.to_string()))
                }
            },
            Err(error) => Err((None, error.to_string())),
        };
        let replies = std::mem::take(&mut instance.store.data_mut().replies);
        let effects = collect_side_effects(&mut instance.store);
        self.apply_side_effects(plugin_id, effects);
        match outcome {
            Ok(0) => Ok(replies.join("\n")),
            Ok(code) => Err(PluginError::Io(format!(
                "插件 `{plugin_id}` RPC 方法 `{method}` 返回错误码 {code}"
            ))),
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                Err(PluginError::Io(format!(
                    "插件 `{plugin_id}` RPC 方法 `{method}` 执行失败：{message}"
                )))
            }
        }
    }

    fn on_command(
        &mut self,
        plugin_id: &str,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Result<Vec<String>, PluginError> {
        self.ensure_instance(plugin_id)?;
        let max_handles = self
            .effective_configs
            .get(plugin_id)
            .map(|config| config.max_handles)
            .unwrap_or(self.config.max_handles);
        if max_handles < 3 {
            self.stats.commands_failed += 1;
            return Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 句柄配额不足（命令回调需要 3 个句柄，上限 {}）",
                max_handles
            )));
        }
        let Some(instance) = self.instances.get_mut(plugin_id) else {
            return Err(PluginError::Io(format!("插件 `{plugin_id}` 未加载")));
        };
        let Some(on_command) = instance.on_command.as_ref() else {
            self.stats.commands_failed += 1;
            return Err(PluginError::Io(format!(
                "插件 `{plugin_id}` 未导出 `atlas_on_command(name: i64, args: i64, level: i32, source: i64) -> i32`"
            )));
        };
        {
            let state = instance.store.data_mut();
            state.handles.clear();
            state.handles.push(name.as_bytes().to_vec());
            state.handles.push(args.as_bytes().to_vec());
            state.handles.push(source.as_bytes().to_vec());
            state.replies.clear();
        }
        let config = instance.config.clone();
        let callback_started = std::time::Instant::now();
        let armed = arm(&mut instance.store, &config);
        let outcome: Result<i32, (Option<String>, String)> = match armed {
            Ok(()) => {
                match on_command.call(&mut instance.store, (0, 1, i32::from(source_level), 2)) {
                    Ok(code) => Ok(code),
                    Err(error) => {
                        let kind = trap_kind(&error);
                        Err((kind, error.to_string()))
                    }
                }
            }
            Err(error) => Err((None, error.to_string())),
        };
        self.stats.command_time_us += callback_started.elapsed().as_micros() as u64;
        let replies = std::mem::take(&mut instance.store.data_mut().replies);
        let effects = collect_side_effects(&mut instance.store);
        self.apply_side_effects(plugin_id, effects);
        match outcome {
            Ok(0) => {
                self.stats.commands_ok += 1;
                Ok(replies)
            }
            Ok(code) => {
                self.stats.commands_failed += 1;
                Err(PluginError::Io(format!(
                    "插件 `{plugin_id}` 命令 `{name}` 返回错误码 {code}"
                )))
            }
            Err((kind, message)) => {
                if kind.is_some() {
                    self.stats.traps += 1;
                    if let Some(instance) = self.instances.get_mut(plugin_id) {
                        instance.needs_rebuild = true;
                    }
                }
                self.stats.commands_failed += 1;
                match kind {
                    Some(kind) => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 命令 `{name}` trap：{kind}（{message}）"
                    ))),
                    None => Err(PluginError::Io(format!(
                        "插件 `{plugin_id}` 命令 `{name}` 执行失败：{message}"
                    ))),
                }
            }
        }
    }
}
