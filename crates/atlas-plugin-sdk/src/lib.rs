//! Atlas 原生插件 SDK（**薄封装**，原型 ABI v1 + 命令/配置/权限/事件字段/订阅扩展）。
//!
//! 目标：把 `atlas.*` host API 的原始 WASM 导入/导出封装成 Rust 惯用的小 API，让原生插件只写业务逻辑；
//! 不引入运行时依赖、不依赖 WASI；插件以 `wasm32-unknown-unknown` 编译为 `cdylib`。
//!
//! ## 最小示例
//!
//! ```ignore
//! use atlas_plugin_sdk as atlas;
//!
//! atlas::atlas_on_load!(|| {
//!     // 完整触发词 = prefix + name：`!!` + `hello` → `!!hello`
//!     atlas::register_command("!!", "hello", "say hello", 0);
//!     atlas::log_info("plugin loaded");
//! });
//!
//! atlas::atlas_on_event!(|event| {
//!     atlas::log_info(&format!("event {} -> {}", event.name, event.payload.describe()));
//! });
//!
//! atlas::atlas_on_command!(|command| {
//!     vec![format!("hello {} (args={})", command.source, command.args)]
//! });
//! ```
//!
//! ## 提供的能力
//!
//! - 事件：`Event` / `EventPayload` / `Info`（优先经 `atlas.event_field` 读结构化字段，回退解析旧文本载荷）；
//! - 命令：`Command`（`name` 为完整触发词、参数切片、来源、权限等级）+ `register_command(prefix, name, desc, level)` / `set_command_args(prefix, name, spec)` / `reply` / `atlas_on_complete!`（动态补全）；
//! - 能力：`now_ms`、`schedule`/`schedule_every`/`cancel_task` + `atlas_on_timer!`（`task.spawn`）、`server_write`（`server.write`）、`permission_set`（`permission.write`）、`config_get_json/set_json/remove`、`store_get_json`/`store_set_json`/`store_delete`/`store_keys`（插件私有 KV；`storage.read`/`storage.write`）、`event_cancel`（全局取消）+ `event_set_payload`/`event_set_info_message`（事件修改）+ `register_event`/`emit_event`/`emit_event_cbor` + `cbor_from_json`/`cbor_to_json` + `atlas_on_gate!`（`gate.decide`）、`http_request`/`http_get`、`http_request_async`（HTTP/HTTPS（curl）；`http.request`）、`rpc_export`/`call_plugin` + `atlas_on_rpc!`（插件间 RPC；`rpc.export`/`rpc.call`）、`event_time_ms`、`server_status`/`online_players`（运行时快照）、`file_write`/`file_read`/`file_read_string`/`file_delete`/`file_list`（沙箱文件；`files.read`/`files.write`）、`file_*_external`（沙箱外；`files.external`）、`player_info`（玩家名/UUID/在线；无权限）、`player_action`/`player_kick`/`player_ban`/`player_unban`（需 `player.manage`）、`sysinfo`（系统信息；`system.read`）；生命周期事件 `mcdr.plugin_loaded`/`mcdr.plugin_unloaded`/`mcdr.mcdr_start` 由宿主派发；
//! - 配置：`config_get` / `config_set` / `config_get_int` / `config_get_bool` / `config_set_int` /
//!   `config_set_bool`（`manifest` 的 `config` 默认值由宿主在加载时合并）；
//! - 权限查询：`permission_level`（需 manifest `permission.read`）；
//! - 事件订阅：`subscribe`（精确名 / `*` / 尾部通配 `mcdr.*`、`mcdr.player_*`）；
//! - 日志：`log` / `log_info` / `log_warn` / `log_error`（输出 `[plugin:<id>] ...`）；
//! - 句柄：`read_handle` / `read_handle_string`（事件/命令的大 payload 分块读取）。
//!
//! ## 约定
//!
//! - 导出宏在 wasm 目标上生成 `atlas_on_event` / `atlas_on_command` / `atlas_on_load` / `atlas_on_unload`
//!   以及 P0 的 `atlas_on_complete` / `atlas_on_timer` / `atlas_on_gate`（`extern "C"`）；
//!   `atlas_on_event` 与 `atlas_on_command` 至少生成其一。除 `atlas_on_gate` 返回裁决码外，其余宏固定返回 0；
//!   需要返回错误码或自定义 ABI 的插件可绕过宏直接写 `#[no_mangle] extern "C"` 导出。
//! - 导出宏的回调闭包必须不捕获外部变量（转换为函数指针）；需要共享状态时用 `static`/`thread_local!`。
//! - 本 SDK 只覆盖 `atlas-plugin` 当前的原型 ABI；ABI 变更以宿主为准。

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code, unused_imports))]

/// 日志级别（对应 `atlas.log` 的 `level`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info = 0,
    Warn = 1,
    Error = 2,
}

/// Info 来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoSource {
    Server,
    User,
}

/// 事件载荷中的 Info 对象（`mcdr.general_info` / `mcdr.user_info` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Info {
    /// 原始行全文。
    pub raw: String,
    /// 解析后的消息文本（无解析时为原始行）。
    pub message: String,
    /// 来源（`server`/`user`）；宿主未提供字段时为 `None`（旧文本载荷回退）。
    pub source: Option<InfoSource>,
    /// Info 关联的玩家（如有）。
    pub player: Option<String>,
}

impl Info {
    pub fn is_user(&self) -> bool {
        self.source == Some(InfoSource::User)
    }
}

/// 事件载荷（与宿主 `atlas_core::event::EventPayload` 对应）。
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
    /// 结构化 CBOR 载荷（`kind=cbor`；十六进制见 `cbor.hex`）。
    Cbor(Vec<u8>),
}

impl EventPayload {
    /// 载荷类型名：`none` / `info` / `player` / `plugin` / `text`。
    pub fn kind(&self) -> &'static str {
        match self {
            EventPayload::None => "none",
            EventPayload::Info(_) => "info",
            EventPayload::Player { .. } => "player",
            EventPayload::Plugin { .. } => "plugin",
            EventPayload::Text(_) => "text",
            EventPayload::Cbor(_) => "cbor",
        }
    }

    /// 兼容文本载荷格式（`none` / `info:<message>` / `player:<name>` / `text:<text>` / `plugin:<id>`）。
    pub fn describe(&self) -> String {
        match self {
            EventPayload::None => "none".to_owned(),
            EventPayload::Info(info) => format!("info:{}", info.message),
            EventPayload::Player { name } => format!("player:{name}"),
            EventPayload::Plugin { id } => format!("plugin:{id}"),
            EventPayload::Text(text) => format!("text:{text}"),
            EventPayload::Cbor(bytes) => {
                let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("cbor:{hex}")
            }
        }
    }

    /// 解析旧文本载荷（用于宿主未提供 `event_field` 时的回退）。
    pub fn parse_legacy(text: &str) -> Self {
        if text == "none" {
            return EventPayload::None;
        }
        if let Some(rest) = text.strip_prefix("info:") {
            return EventPayload::Info(Info {
                raw: rest.to_owned(),
                message: rest.to_owned(),
                source: None,
                player: None,
            });
        }
        if let Some(rest) = text.strip_prefix("player:") {
            return EventPayload::Player {
                name: rest.to_owned(),
            };
        }
        if let Some(rest) = text.strip_prefix("plugin:") {
            return EventPayload::Plugin {
                id: rest.to_owned(),
            };
        }
        if let Some(rest) = text.strip_prefix("text:") {
            return EventPayload::Text(rest.to_owned());
        }
        if let Some(rest) = text.strip_prefix("cbor:") {
            if let Some(bytes) = hex_decode(rest) {
                return EventPayload::Cbor(bytes);
            }
        }
        EventPayload::Text(text.to_owned())
    }
}

/// 一条事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// 事件 ID（如 `mcdr.general_info`）。
    pub name: String,
    pub payload: EventPayload,
}

impl Event {
    /// 事件名是否等于给定值。
    pub fn is(&self, name: &str) -> bool {
        self.name == name
    }
}

/// 权限等级（与 `permission.yml` 的 0–4 对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PermissionLevel {
    Guest = 0,
    User = 1,
    Helper = 2,
    Admin = 3,
    Owner = 4,
}

impl PermissionLevel {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Guest),
            1 => Some(Self::User),
            2 => Some(Self::Helper),
            3 => Some(Self::Admin),
            4 => Some(Self::Owner),
            _ => None,
        }
    }

    /// 数值（0–4，对应 `permission.yml` 等级）。
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 小写名称（`guest`/`user`/`helper`/`admin`/`owner`）。
    pub fn name(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::User => "user",
            Self::Helper => "helper",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }
}

/// 一次插件命令调用（任意前缀的完整触发词，如 `!!pb`、`@foo`、`@@bar`，后接 ` [args...]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// 完整触发词 = 注册时的 `prefix + name`（如 `!!pb`、`@foo`、`@@bar`）。
    pub name: String,
    /// 完整触发词之后的原始参数文本（已去掉首尾空白；按空白分隔，不支持引号/转义）。
    pub args: String,
    /// 调用者权限等级（0–4；控制台=4）。
    pub source_level: u8,
    /// 调用者来源：`console` 或玩家名。
    pub source: String,
}

impl Command {
    /// 按空白切分后的参数列表。
    pub fn args(&self) -> Vec<&str> {
        self.args.split_whitespace().collect()
    }

    /// 第 `index` 个参数（0 起）。
    pub fn arg(&self, index: usize) -> Option<&str> {
        self.args().get(index).copied()
    }

    pub fn is_console(&self) -> bool {
        self.source == "console"
    }

    /// 调用者权限等级（越界值按 `guest` 处理）。
    pub fn permission(&self) -> PermissionLevel {
        PermissionLevel::from_u8(self.source_level).unwrap_or(PermissionLevel::Guest)
    }
}

#[cfg(target_arch = "wasm32")]
mod abi {
    #[link(wasm_import_module = "atlas")]
    extern "C" {
        pub fn handle_len(handle: i64) -> i32;
        pub fn handle_read(handle: i64, offset: i32, dst: i32, len: i32) -> i32;
        pub fn log(level: i32, ptr: i32, len: i32) -> i32;
        /// 旧 ABI 兼容：默认前缀 `!!`（`pb` → `!!pb`；不再挂到 `!!atlas` 下）。
        pub fn register_command(
            name_ptr: i32,
            name_len: i32,
            desc_ptr: i32,
            desc_len: i32,
            level: i32,
        ) -> i32;
        /// 新 ABI：`prefix + name` = 完整触发词（如 `!!pb`、`@foo`、`@@bar`）。
        pub fn register_command_with_prefix(
            prefix_ptr: i32,
            prefix_len: i32,
            name_ptr: i32,
            name_len: i32,
            desc_ptr: i32,
            desc_len: i32,
            level: i32,
        ) -> i32;
        /// 旧 ABI 兼容：默认前缀 `!!`。
        pub fn set_command_args(name_ptr: i32, name_len: i32, spec_ptr: i32, spec_len: i32) -> i32;
        /// 新 ABI：按 `prefix + name` 定位命令并声明参数规格。
        pub fn set_command_args_with_prefix(
            prefix_ptr: i32,
            prefix_len: i32,
            name_ptr: i32,
            name_len: i32,
            spec_ptr: i32,
            spec_len: i32,
        ) -> i32;
        pub fn reply(ptr: i32, len: i32) -> i32;
        pub fn config_get(key_ptr: i32, key_len: i32, out_ptr: i32, out_len: i32) -> i32;
        pub fn config_set(key_ptr: i32, key_len: i32, value_ptr: i32, value_len: i32) -> i32;
        pub fn config_get_int(key_ptr: i32, key_len: i32, out_ptr: i32) -> i32;
        pub fn config_get_bool(key_ptr: i32, key_len: i32) -> i32;
        pub fn config_set_int(key_ptr: i32, key_len: i32, value: i64) -> i32;
        pub fn config_set_bool(key_ptr: i32, key_len: i32, value: i32) -> i32;
        pub fn permission_level(name_ptr: i32, name_len: i32) -> i32;
        pub fn event_field(field_ptr: i32, field_len: i32, out_ptr: i32, out_len: i32) -> i32;
        pub fn subscribe(pattern_ptr: i32, pattern_len: i32) -> i32;
        /// 当前 Unix 时间（毫秒）；无权限要求。
        pub fn now_ms() -> i64;
        /// 注册一次性定时任务（需 `task.spawn`）：`delay_ms` 后调用 `atlas_on_timer(task_id, payload)`；
        /// 返回任务 ID（>0）或负错误码（`-2` 参数非法/上限、`-3` 权限不足）。
        pub fn schedule(delay_ms: i64, payload_ptr: i32, payload_len: i32) -> i32;
        /// 取消尚未触发的定时任务（需 `task.spawn`）；`0` 已受理、`-2` 参数非法、`-3` 权限不足。
        pub fn cancel(task_id: i32) -> i32;
        /// 向服务端控制台写入一行（需 `server.write`）；`0` 已入队、`-2` 空/超 1024 字节/含换行、
        /// `-3` 权限不足。
        pub fn server_write(ptr: i32, len: i32) -> i32;
        /// 修改玩家权限（需 `permission.write`）；`level` 0–4；`0` 已入队、`-2` 参数非法、
        /// `-3` 权限不足。
        pub fn permission_set(name_ptr: i32, name_len: i32, level: i32) -> i32;
        /// 读任意配置值并返回 JSON 文本（需 `config.read`）；错误码同 `config_get`。
        pub fn config_get_json(key_ptr: i32, key_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 用 JSON 文本写配置值（对象/数组/字符串/数字/布尔/null；需 `config.write`）；
        /// `0` 成功、`-2` JSON/键非法、`-3` 权限不足、`-4` 存储不可用。
        pub fn config_set_json(key_ptr: i32, key_len: i32, value_ptr: i32, value_len: i32) -> i32;
        /// 删除配置键（需 `config.write`）；`0` 成功、`-1` 键不存在、`-2` 键非法、`-3` 权限不足、
        /// `-4` 存储不可用。
        pub fn config_remove(key_ptr: i32, key_len: i32) -> i32;
        /// 取消当前事件的后续插件分发（需 `event.listen`；仅在事件回调内有效）；
        /// `0` 成功、`-1` 不在事件回调、`-3` 权限不足。
        pub fn event_cancel() -> i32;
        /// 注册周期性定时任务（需 `task.spawn`）：每 `interval_ms` 调用一次 `atlas_on_timer(task_id, payload)`；
        /// 返回任务 ID（>0）或负错误码（`-2` 参数非法/上限、`-3` 权限不足）。
        pub fn schedule_every(interval_ms: i64, payload_ptr: i32, payload_len: i32) -> i32;
        /// 当前事件回调的宿主接收时间（Unix 毫秒；不在事件回调中返回 `-1`）。
        pub fn event_time_ms() -> i64;
        /// 节点运行时状态 JSON（`running`/`pid`/`players_online`/`online_players`）；写入 `out` 并返回长度。
        pub fn server_status(out_ptr: i32, out_len: i32) -> i32;
        /// 在线玩家名 JSON 数组；写入 `out` 并返回长度。
        pub fn online_players(out_ptr: i32, out_len: i32) -> i32;
        /// 读插件私有 KV（需 `storage.read`）；返回 JSON 文本长度或负错误码。
        pub fn store_get_json(key_ptr: i32, key_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 写插件私有 KV（需 `storage.write`）；值为任意 JSON；`0` 成功、`-2`/`-3`/`-4`/`-5`（配额）。
        pub fn store_set_json(key_ptr: i32, key_len: i32, value_ptr: i32, value_len: i32) -> i32;
        /// 删除插件私有 KV 键（需 `storage.write`）；`0` 成功、`-1` 不存在。
        pub fn store_delete(key_ptr: i32, key_len: i32) -> i32;
        /// 列出插件私有 KV 键（JSON 数组，按名排序；需 `storage.read`）；写入 `out` 并返回长度。
        pub fn store_keys(out_ptr: i32, out_len: i32) -> i32;
        /// 注册自定义事件名（需 `event.listen`）；`0` 已入队、`-2` 名称非法、`-3` 权限不足。
        pub fn register_event(name_ptr: i32, name_len: i32) -> i32;
        /// 派发自定义事件（需 `event.listen`；须先注册；payload 文本 ≤8192 字节）；
        /// `0` 已入队、`-2` 参数/数量超限、`-3` 权限不足。
        pub fn emit_event(name_ptr: i32, name_len: i32, payload_ptr: i32, payload_len: i32) -> i32;
        /// 写沙箱文件（需 `files.write`；相对路径；内容 ≤1 MiB）；`0` 成功、`-2` 路径/参数、`-3` 权限、`-4` 存储、`-5` 配额。
        pub fn file_write(path_ptr: i32, path_len: i32, data_ptr: i32, data_len: i32) -> i32;
        /// 读沙箱文件（需 `files.read`）；返回长度；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4`。
        pub fn file_read(path_ptr: i32, path_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 删除沙箱文件（需 `files.write`）；`0` 成功、`-1` 缺失、`-2` 路径/是目录、`-3` 权限、`-4` 存储。
        pub fn file_delete(path_ptr: i32, path_len: i32) -> i32;
        /// 列沙箱目录（需 `files.read`；`""` = 根目录）；返回 JSON 数组长度；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4`。
        pub fn file_list(path_ptr: i32, path_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 玩家信息 JSON（`{"name","uuid","online"}`；无权限；名称 1–32 字节无空白/控制字符）；写入 `out` 并返回长度。
        pub fn player_info(name_ptr: i32, name_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 事件回调内修改生效载荷为 `Text`（len=0 → `None`；≤8192 字节；需 `event.listen`）；
        /// `0` 成功、`-1` 不在事件回调、`-2` 超长、`-3` 权限。
        pub fn event_set_payload(ptr: i32, len: i32) -> i32;
        /// 事件回调内修改 `Info.message`（当前生效载荷须为 `Info`；≤8192 字节；需 `event.listen`）；
        /// `0` 成功、`-1` 不在事件回调/载荷非 Info、`-2` 超长、`-3` 权限。
        pub fn event_set_info_message(ptr: i32, len: i32) -> i32;
        /// 同步 HTTP 请求（需 `http.request`；仅 `http://`；主机须在允许列表；响应 JSON 写入 `out` 并返回长度）。
        pub fn http_request(
            method_ptr: i32,
            method_len: i32,
            url_ptr: i32,
            url_len: i32,
            headers_ptr: i32,
            headers_len: i32,
            body_ptr: i32,
            body_len: i32,
            out_ptr: i32,
            out_len: i32,
        ) -> i32;
        /// 沙箱外文件读/写/删/列（需 `files.external`；路径须在 `file_allowed_roots` 内；错误码同沙箱文件，另 `-5` 不在允许目录）。
        pub fn file_read_external(path_ptr: i32, path_len: i32, out_ptr: i32, out_len: i32) -> i32;
        pub fn file_write_external(
            path_ptr: i32,
            path_len: i32,
            data_ptr: i32,
            data_len: i32,
        ) -> i32;
        pub fn file_delete_external(path_ptr: i32, path_len: i32) -> i32;
        pub fn file_list_external(path_ptr: i32, path_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 后台异步 HTTP（需 `http.request`；仅 http(s):// 且在允许列表；`0` 入队、`-2` 参数/非 http(s)、`-3` 权限、`-5` 主机不允许）。
        pub fn http_request_async(
            method_ptr: i32,
            method_len: i32,
            url_ptr: i32,
            url_len: i32,
            headers_ptr: i32,
            headers_len: i32,
            body_ptr: i32,
            body_len: i32,
        ) -> i32;
        /// 宿主系统信息 JSON（需 `system.read`；阻塞约 100ms 采样 CPU；写入 `out` 并返回长度）。
        pub fn sysinfo(out_ptr: i32, out_len: i32) -> i32;
        /// JSON 子集 → CBOR（≤8192 字节；无权限；返回长度；`-2` 非法、`-6` 缓冲不足）。
        pub fn cbor_from_json(json_ptr: i32, json_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// CBOR → JSON 文本（≤8192 字节；无权限；返回长度；`-2` 非法/含 bytes、`-6` 缓冲不足）。
        pub fn cbor_to_json(cbor_ptr: i32, cbor_len: i32, out_ptr: i32, out_len: i32) -> i32;
        /// 派发 CBOR 自定义事件（需 `event.listen`；事件须已注册；`0` 入队、`-2` 非法、`-3` 权限）。
        pub fn emit_event_cbor(name_ptr: i32, name_len: i32, cbor_ptr: i32, cbor_len: i32) -> i32;
        /// 玩家处置（需 `player.manage`；`action` 为 `kick`/`ban`/`unban`；`0` 入队、`-2` 参数非法、`-3` 权限）。
        pub fn player_action(
            action_ptr: i32,
            action_len: i32,
            player_ptr: i32,
            player_len: i32,
            reason_ptr: i32,
            reason_len: i32,
        ) -> i32;
        /// 导出 RPC 方法（需 `rpc.export`；`0` 入队、`-2` 方法名非法、`-3` 权限不足）。
        pub fn rpc_export(method_ptr: i32, method_len: i32) -> i32;
        /// 调用目标插件的 RPC 方法（需 `rpc.call`；`0` 入队、`-2` 参数非法、`-3` 权限不足）。
        pub fn call_plugin(
            target_ptr: i32,
            target_len: i32,
            method_ptr: i32,
            method_len: i32,
            payload_ptr: i32,
            payload_len: i32,
        ) -> i32;
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_api {
    use super::{abi, Command, Event, EventPayload, Info, InfoSource, LogLevel, PermissionLevel};

    fn read_field(
        field_ptr: i32,
        field_len: i32,
        call: impl Fn(i32, i32, i32, i32) -> i32,
    ) -> Option<String> {
        let needed = call(field_ptr, field_len, 0, 0);
        if needed < 0 {
            return None;
        }
        if needed == 0 {
            return Some(String::new());
        }
        let mut buffer = vec![0u8; needed as usize];
        let copied = call(
            field_ptr,
            field_len,
            buffer.as_mut_ptr() as i32,
            buffer.len() as i32,
        );
        if copied < 0 {
            return None;
        }
        buffer.truncate(copied as usize);
        Some(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// 读取事件字段（`atlas.event_field`；在事件回调内有效）。
    pub fn event_field(field: &str) -> Option<String> {
        read_field(
            field.as_ptr() as i32,
            field.len() as i32,
            |field_ptr, field_len, out_ptr, out_len| unsafe {
                abi::event_field(field_ptr, field_len, out_ptr, out_len)
            },
        )
    }

    /// 读取句柄字节（`atlas.handle_len`/`handle_read`；分块读取）。
    pub fn read_handle(handle: i64) -> Option<Vec<u8>> {
        let len = unsafe { abi::handle_len(handle) };
        if len < 0 {
            return None;
        }
        let len = len as usize;
        let mut buffer = vec![0u8; len];
        const CHUNK: usize = 8 * 1024;
        let mut offset = 0usize;
        while offset < len {
            let chunk = (len - offset).min(CHUNK);
            let copied = unsafe {
                abi::handle_read(
                    handle,
                    offset as i32,
                    buffer[offset..].as_mut_ptr() as i32,
                    chunk as i32,
                )
            };
            if copied < 0 {
                return None;
            }
            if copied == 0 {
                break;
            }
            offset += copied as usize;
        }
        buffer.truncate(offset);
        Some(buffer)
    }

    /// 读取句柄文本（UTF-8 宽松解码）。
    pub fn read_handle_string(handle: i64) -> Option<String> {
        read_handle(handle).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 写一条日志；返回 `0` 成功或负错误码。
    pub fn log(level: LogLevel, message: &str) -> i32 {
        let bytes = message.as_bytes();
        let len = bytes.len().min(i32::MAX as usize) as i32;
        if len == 0 {
            return 0;
        }
        unsafe { abi::log(level as i32, bytes.as_ptr() as i32, len) }
    }

    pub fn log_info(message: &str) -> i32 {
        log(LogLevel::Info, message)
    }

    pub fn log_warn(message: &str) -> i32 {
        log(LogLevel::Warn, message)
    }

    pub fn log_error(message: &str) -> i32 {
        log(LogLevel::Error, message)
    }

    /// 注册插件命令：完整触发词 = `prefix + name`（如 `("!!", "pb")` → `!!pb`；`("@", "foo")` →
    /// `@foo`；`("@@", "bar")` → `@@bar`）。需 manifest `command.register`；返回 `0` 或负错误码。
    ///
    /// 返回 `0` 仅表示已入队：前缀/名称合法性、保留命名空间（`!!atlas*`、旧根 `!!MCDR*`/`!!mcdr*`、
    /// 精确 `!!help`）与重名（按完整触发词）由宿主在回调结束后的 drain 校验，失败记 `stage="command"` 失败。
    /// 旧 ABI（raw 导入 `atlas.register_command`，5 参数）默认前缀 `!!`，**不再**挂到 `!!atlas` 下。
    pub fn register_command(prefix: &str, name: &str, description: &str, level: u8) -> i32 {
        unsafe {
            abi::register_command_with_prefix(
                prefix.as_ptr() as i32,
                prefix.len() as i32,
                name.as_ptr() as i32,
                name.len() as i32,
                description.as_ptr() as i32,
                description.len() as i32,
                i32::from(level.min(4)),
            )
        }
    }

    /// 为已注册命令声明参数规格（如 `"<player> [count:1|2|3]"`）；按 `prefix + name` 定位并归属校验；
    /// 规格非法返回 `-2`；返回 `0` 成功或负错误码。旧 ABI（raw 导入 `atlas.set_command_args`，4 参数）
    /// 默认前缀 `!!`。
    pub fn set_command_args(prefix: &str, name: &str, spec: &str) -> i32 {
        unsafe {
            abi::set_command_args_with_prefix(
                prefix.as_ptr() as i32,
                prefix.len() as i32,
                name.as_ptr() as i32,
                name.len() as i32,
                spec.as_ptr() as i32,
                spec.len() as i32,
            )
        }
    }

    /// 在命令回调中追加一行回复；返回 `0` 或负错误码。
    pub fn reply(message: &str) -> i32 {
        let bytes = message.as_bytes();
        let len = bytes.len().min(i32::MAX as usize) as i32;
        if len == 0 {
            return 0;
        }
        unsafe { abi::reply(bytes.as_ptr() as i32, len) }
    }

    /// 读本插件配置标量文本（需 `config.read`）；缺失/权限不足/存储不可用时 `None`。
    pub fn config_get(key: &str) -> Option<String> {
        read_field(
            key.as_ptr() as i32,
            key.len() as i32,
            |key_ptr, key_len, out_ptr, out_len| unsafe {
                abi::config_get(key_ptr, key_len, out_ptr, out_len)
            },
        )
    }

    /// 写本插件配置字符串（需 `config.write`）；返回 `0` 或负错误码。
    pub fn config_set(key: &str, value: &str) -> i32 {
        unsafe {
            abi::config_set(
                key.as_ptr() as i32,
                key.len() as i32,
                value.as_ptr() as i32,
                value.len() as i32,
            )
        }
    }

    /// 读整数配置；缺失/类型不符/权限不足时 `None`。
    pub fn config_get_int(key: &str) -> Option<i64> {
        let mut buffer = [0u8; 8];
        let code = unsafe {
            abi::config_get_int(
                key.as_ptr() as i32,
                key.len() as i32,
                buffer.as_mut_ptr() as i32,
            )
        };
        if code != 0 {
            return None;
        }
        Some(i64::from_le_bytes(buffer))
    }

    /// 读布尔配置；缺失/类型不符/权限不足时 `None`。
    pub fn config_get_bool(key: &str) -> Option<bool> {
        match unsafe { abi::config_get_bool(key.as_ptr() as i32, key.len() as i32) } {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        }
    }

    /// 写整数配置；返回 `0` 或负错误码。
    pub fn config_set_int(key: &str, value: i64) -> i32 {
        unsafe { abi::config_set_int(key.as_ptr() as i32, key.len() as i32, value) }
    }

    /// 写布尔配置；返回 `0` 或负错误码。
    pub fn config_set_bool(key: &str, value: bool) -> i32 {
        unsafe { abi::config_set_bool(key.as_ptr() as i32, key.len() as i32, i32::from(value)) }
    }

    /// 查询来源权限等级（`console`/`plugin:<id>`/`remote:<principal>`/玩家名；需 `permission.read`）。
    pub fn permission_level(name: &str) -> Option<PermissionLevel> {
        let value = unsafe { abi::permission_level(name.as_ptr() as i32, name.len() as i32) };
        u8::try_from(value).ok().and_then(PermissionLevel::from_u8)
    }

    /// 声明事件订阅（精确名 / `*` / 尾部通配如 `mcdr.*`、`mcdr.player_*`）；返回 `0` 或负错误码。
    pub fn subscribe(pattern: &str) -> i32 {
        unsafe { abi::subscribe(pattern.as_ptr() as i32, pattern.len() as i32) }
    }

    /// 当前 Unix 时间（毫秒）。
    pub fn now_ms() -> i64 {
        unsafe { abi::now_ms() }
    }

    /// 注册一次性定时任务（需 `task.spawn`）；`delay_ms` 后调用 `atlas_on_timer(task_id, payload)`；
    /// 返回任务 ID（>0）或负错误码。
    pub fn schedule(delay_ms: i64, payload: &str) -> i32 {
        unsafe {
            abi::schedule(
                delay_ms,
                payload.as_ptr() as i32,
                payload.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 取消尚未触发的定时任务（需 `task.spawn`）；`0` 已受理。
    pub fn cancel_task(task_id: i32) -> i32 {
        unsafe { abi::cancel(task_id) }
    }

    /// 注册周期性定时任务（需 `task.spawn`）；每 `interval_ms` 调用一次 `atlas_on_timer`；
    /// 返回任务 ID（>0）或负错误码。用 `cancel_task` 取消。
    pub fn schedule_every(interval_ms: i64, payload: &str) -> i32 {
        unsafe {
            abi::schedule_every(
                interval_ms,
                payload.as_ptr() as i32,
                payload.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 当前事件回调的宿主接收时间（Unix 毫秒；不在事件回调中返回 `None`）。
    pub fn event_time_ms() -> Option<i64> {
        let value = unsafe { abi::event_time_ms() };
        (value >= 0).then_some(value)
    }

    /// 读节点运行时状态 JSON（`running`/`pid`/`players_online`/`online_players`）。
    pub fn server_status() -> Option<String> {
        read_field(0, 0, |_, _, out_ptr, out_len| unsafe {
            abi::server_status(out_ptr, out_len)
        })
    }

    /// 读在线玩家名 JSON 数组（如 `["Alice","Bob"]`）。
    pub fn online_players() -> Option<String> {
        read_field(0, 0, |_, _, out_ptr, out_len| unsafe {
            abi::online_players(out_ptr, out_len)
        })
    }

    /// 读插件私有 KV（需 `storage.read`）并返回 JSON 文本；缺失/权限不足/存储不可用时 `None`。
    pub fn store_get_json(key: &str) -> Option<String> {
        read_field(
            key.as_ptr() as i32,
            key.len() as i32,
            |key_ptr, key_len, out_ptr, out_len| unsafe {
                abi::store_get_json(key_ptr, key_len, out_ptr, out_len)
            },
        )
    }

    /// 写插件私有 KV（需 `storage.write`；值为任意 JSON）；返回 `0` 或负错误码（`-5` 配额超限）。
    pub fn store_set_json(key: &str, value_json: &str) -> i32 {
        unsafe {
            abi::store_set_json(
                key.as_ptr() as i32,
                key.len() as i32,
                value_json.as_ptr() as i32,
                value_json.len() as i32,
            )
        }
    }

    /// 删除插件私有 KV 键（需 `storage.write`）；`0` 成功、`-1` 不存在。
    pub fn store_delete(key: &str) -> i32 {
        unsafe { abi::store_delete(key.as_ptr() as i32, key.len() as i32) }
    }

    /// 列出插件私有 KV 键（JSON 数组，按名排序；需 `storage.read`）。
    pub fn store_keys() -> Option<String> {
        read_field(0, 0, |_, _, out_ptr, out_len| unsafe {
            abi::store_keys(out_ptr, out_len)
        })
    }

    /// 注册自定义事件名（需 `event.listen`；名称 1–64 字节 `[A-Za-z0-9_.:-]`，不得为内置/`mcdr.*`/`atlas.*`）。
    /// 返回 `0` 已入队；`-2` 名称非法；`-3` 权限不足。
    pub fn register_event(name: &str) -> i32 {
        unsafe { abi::register_event(name.as_ptr() as i32, name.len() as i32) }
    }

    /// 派发自定义事件（需 `event.listen`；须已注册；payload 文本 ≤8192 字节）。
    /// 返回 `0` 已入队；`-2` 参数非法/单回调数量超限；`-3` 权限不足。
    pub fn emit_event(name: &str, payload: &str) -> i32 {
        unsafe {
            abi::emit_event(
                name.as_ptr() as i32,
                name.len() as i32,
                payload.as_ptr() as i32,
                payload.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 写沙箱文件（需 `files.write`；相对路径如 `"notes/a.txt"`；内容 ≤1 MiB）。
    pub fn file_write(path: &str, data: &[u8]) -> i32 {
        unsafe {
            abi::file_write(
                path.as_ptr() as i32,
                path.len() as i32,
                data.as_ptr() as i32,
                data.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 读沙箱文件（需 `files.read`）；返回内容；缺失/权限不足/存储不可用时 `None`。
    pub fn file_read(path: &str) -> Option<Vec<u8>> {
        let path_ptr = path.as_ptr() as i32;
        let path_len = path.len() as i32;
        let needed = unsafe { abi::file_read(path_ptr, path_len, 0, 0) };
        if needed < 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let copied = unsafe {
            abi::file_read(
                path_ptr,
                path_len,
                buffer.as_mut_ptr() as i32,
                buffer.len() as i32,
            )
        };
        if copied < 0 {
            return None;
        }
        buffer.truncate(copied as usize);
        Some(buffer)
    }

    /// 读沙箱文本文件（UTF-8 宽松解码）。
    pub fn file_read_string(path: &str) -> Option<String> {
        file_read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 删除沙箱文件（需 `files.write`）；`0` 成功、`-1` 缺失。
    pub fn file_delete(path: &str) -> i32 {
        unsafe { abi::file_delete(path.as_ptr() as i32, path.len() as i32) }
    }

    /// 列沙箱目录（需 `files.read`；`""` = 根目录），返回 JSON 数组文本（`[{"name","type","size"}]` 按名排序）。
    pub fn file_list(dir: &str) -> Option<String> {
        read_field(
            dir.as_ptr() as i32,
            dir.len() as i32,
            |path_ptr, path_len, out_ptr, out_len| unsafe {
                abi::file_list(path_ptr, path_len, out_ptr, out_len)
            },
        )
    }

    /// 玩家信息 JSON：`{"name":"Alice","uuid":"...|null","online":true|false}`（无权限；UUID 来自快照/usercache）。
    pub fn player_info(name: &str) -> Option<String> {
        read_field(
            name.as_ptr() as i32,
            name.len() as i32,
            |name_ptr, name_len, out_ptr, out_len| unsafe {
                abi::player_info(name_ptr, name_len, out_ptr, out_len)
            },
        )
    }

    /// 事件回调内把生效载荷改为 `Text`（空串 → `None`）；返回 `0` 成功、`-1` 不在事件回调、`-2` 超长、`-3` 权限。
    pub fn event_set_payload(payload: &str) -> i32 {
        unsafe { abi::event_set_payload(payload.as_ptr() as i32, payload.len() as i32) }
    }

    /// 事件回调内替换 `Info.message`（保留 raw/source/player；当前载荷须为 `Info`）。
    /// 返回 `0` 成功、`-1` 不在事件回调/载荷非 `Info`、`-2` 超长、`-3` 权限。
    pub fn event_set_info_message(message: &str) -> i32 {
        unsafe { abi::event_set_info_message(message.as_ptr() as i32, message.len() as i32) }
    }

    /// 同步 HTTP 请求（需 `http.request`；仅 `http://`，无 TLS/重定向/代理；主机须在 `http_allowed_hosts`）。
    /// `headers` 为 `Name: Value` 行文本；返回响应 JSON `{"status","headers","body"}`；失败返回 `None`。
    /// 阻塞调用：超时 5s；请求体 ≤64 KiB、响应体 ≤256 KiB。
    pub fn http_request(method: &str, url: &str, headers: &str, body: &str) -> Option<String> {
        let mut buffer = vec![0u8; 512 * 1024];
        let code = unsafe {
            abi::http_request(
                method.as_ptr() as i32,
                method.len() as i32,
                url.as_ptr() as i32,
                url.len() as i32,
                headers.as_ptr() as i32,
                headers.len() as i32,
                body.as_ptr() as i32,
                body.len() as i32,
                buffer.as_mut_ptr() as i32,
                buffer.len() as i32,
            )
        };
        if code < 0 {
            return None;
        }
        buffer.truncate(code as usize);
        Some(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// 便捷 GET：无自定义头/请求体。
    pub fn http_get(url: &str) -> Option<String> {
        http_request("GET", url, "", "")
    }

    /// 沙箱外文件读（需 `files.external`；绝对路径且位于 `file_allowed_roots` 内）。
    pub fn file_read_external(path: &str) -> Option<Vec<u8>> {
        let path_ptr = path.as_ptr() as i32;
        let path_len = path.len() as i32;
        let needed = unsafe { abi::file_read_external(path_ptr, path_len, 0, 0) };
        if needed < 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let copied = unsafe {
            abi::file_read_external(
                path_ptr,
                path_len,
                buffer.as_mut_ptr() as i32,
                buffer.len() as i32,
            )
        };
        if copied < 0 {
            return None;
        }
        buffer.truncate(copied as usize);
        Some(buffer)
    }

    /// 沙箱外文件写（需 `files.external`；父目录须存在且在 `file_allowed_roots` 内；≤1 MiB）。
    pub fn file_write_external(path: &str, data: &[u8]) -> i32 {
        unsafe {
            abi::file_write_external(
                path.as_ptr() as i32,
                path.len() as i32,
                data.as_ptr() as i32,
                data.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 沙箱外文件删（需 `files.external`；仅文件）。
    pub fn file_delete_external(path: &str) -> i32 {
        unsafe { abi::file_delete_external(path.as_ptr() as i32, path.len() as i32) }
    }

    /// 沙箱外目录列（需 `files.external`；单层 ≤256 项；JSON `[{name,type,size}]` 按名排序）。
    pub fn file_list_external(dir: &str) -> Option<String> {
        read_field(
            dir.as_ptr() as i32,
            dir.len() as i32,
            |path_ptr, path_len, out_ptr, out_len| unsafe {
                abi::file_list_external(path_ptr, path_len, out_ptr, out_len)
            },
        )
    }

    /// 后台异步 HTTP（需 `http.request`；仅 http(s):// 且在允许列表；`0` 已入队，≤4 请求/回调）。
    /// 完成后 `atlas.http_response` 事件（`EventPayload::Text` JSON `{"id","ok","response"|"error"}`）直接投递调用方。
    pub fn http_request_async(method: &str, url: &str, headers: &str, body: &str) -> i32 {
        unsafe {
            abi::http_request_async(
                method.as_ptr() as i32,
                method.len() as i32,
                url.as_ptr() as i32,
                url.len() as i32,
                headers.as_ptr() as i32,
                headers.len() as i32,
                body.as_ptr() as i32,
                body.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 宿主机系统信息 JSON（需 `system.read`；阻塞约 100ms 采样 CPU）：
    /// `host`（hostname/os/os_version/kernel/distribution）、`cpu`（cores/global_usage_percent/brand）、
    /// `memory`（total/used/available/swap 字节）、`uptime_seconds`、`load_average`、`processes`、`node`（pid/os/arch/version）。
    pub fn sysinfo() -> Option<String> {
        read_field(0, 0, |_, _, out_ptr, out_len| unsafe {
            abi::sysinfo(out_ptr, out_len)
        })
    }

    /// JSON 文本 → CBOR 字节（≤8192 字节；无权限；失败返回 `None`）。
    pub fn cbor_from_json(json: &str) -> Option<Vec<u8>> {
        let needed = unsafe { abi::cbor_from_json(json.as_ptr() as i32, json.len() as i32, 0, 0) };
        if needed < 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let written = unsafe {
            abi::cbor_from_json(
                json.as_ptr() as i32,
                json.len() as i32,
                buffer.as_mut_ptr() as i32,
                buffer.len() as i32,
            )
        };
        if written < 0 {
            return None;
        }
        buffer.truncate(written as usize);
        Some(buffer)
    }

    /// CBOR 字节 → JSON 文本（≤8192 字节；无权限；失败返回 `None`）。
    pub fn cbor_to_json(cbor: &[u8]) -> Option<String> {
        let needed = unsafe { abi::cbor_to_json(cbor.as_ptr() as i32, cbor.len() as i32, 0, 0) };
        if needed < 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let written = unsafe {
            abi::cbor_to_json(
                cbor.as_ptr() as i32,
                cbor.len() as i32,
                buffer.as_mut_ptr() as i32,
                buffer.len() as i32,
            )
        };
        if written < 0 {
            return None;
        }
        buffer.truncate(written as usize);
        Some(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// 派发 CBOR 自定义事件（需 `event.listen`；事件名须先 `register_event`；CBOR 须合法且 ≤8192 字节）。
    pub fn emit_event_cbor(name: &str, cbor: &[u8]) -> i32 {
        unsafe {
            abi::emit_event_cbor(
                name.as_ptr() as i32,
                name.len() as i32,
                cbor.as_ptr() as i32,
                cbor.len() as i32,
            )
        }
    }

    /// 玩家处置：`action` 为 `kick`/`ban`/`unban`（需 `player.manage`；原因可空、≤128 字节无控制字符）。
    /// 校验后转成 `/kick`/`/ban`/`/pardon` 服务端命令入队；服务端未运行时由控制循环回显失败。
    pub fn player_action(action: &str, player: &str, reason: &str) -> i32 {
        unsafe {
            abi::player_action(
                action.as_ptr() as i32,
                action.len() as i32,
                player.as_ptr() as i32,
                player.len() as i32,
                reason.as_ptr() as i32,
                reason.len() as i32,
            )
        }
    }

    /// 踢出玩家（`/kick`；需 `player.manage`，等价 `player_action("kick", ...)`）。
    pub fn player_kick(player: &str, reason: &str) -> i32 {
        player_action("kick", player, reason)
    }

    /// 封禁玩家（`/ban`；需 `player.manage`）。
    pub fn player_ban(player: &str, reason: &str) -> i32 {
        player_action("ban", player, reason)
    }

    /// 解除封禁（`/pardon`；需 `player.manage`）。
    pub fn player_unban(player: &str) -> i32 {
        player_action("unban", player, "")
    }

    /// 导出 RPC 方法（需 `rpc.export`；方法名 1–64 字节 `[A-Za-z0-9_.:-]`）；`0` 入队。
    pub fn rpc_export(method: &str) -> i32 {
        unsafe { abi::rpc_export(method.as_ptr() as i32, method.len() as i32) }
    }

    /// 调用目标插件的 RPC 方法（需 `rpc.call`；目标插件 ID `[a-z][a-z0-9_]*`；payload ≤8192 字节）；
    /// `0` 入队；结果通过 `atlas.rpc_reply` 事件（`EventPayload::Text` JSON）投递给调用方。
    pub fn call_plugin(target: &str, method: &str, payload: &str) -> i32 {
        unsafe {
            abi::call_plugin(
                target.as_ptr() as i32,
                target.len() as i32,
                method.as_ptr() as i32,
                method.len() as i32,
                payload.as_ptr() as i32,
                payload.len().min(i32::MAX as usize) as i32,
            )
        }
    }

    /// 从 RPC 请求句柄构造 `(method, payload)`。
    pub fn rpc_request_from_handles(method_handle: i64, payload_handle: i64) -> (String, String) {
        (
            read_handle_string(method_handle).unwrap_or_default(),
            read_handle_string(payload_handle).unwrap_or_default(),
        )
    }

    /// 向服务端控制台写入一行（需 `server.write`）；`0` 已入队。
    pub fn server_write(command: &str) -> i32 {
        unsafe { abi::server_write(command.as_ptr() as i32, command.len() as i32) }
    }

    /// 修改玩家权限（需 `permission.write`）；`0` 已入队。
    pub fn permission_set(player: &str, level: PermissionLevel) -> i32 {
        unsafe {
            abi::permission_set(
                player.as_ptr() as i32,
                player.len() as i32,
                i32::from(level.as_u8()),
            )
        }
    }

    /// 读任意配置值并返回 JSON 文本（需 `config.read`）。
    pub fn config_get_json(key: &str) -> Option<String> {
        read_field(
            key.as_ptr() as i32,
            key.len() as i32,
            |key_ptr, key_len, out_ptr, out_len| unsafe {
                abi::config_get_json(key_ptr, key_len, out_ptr, out_len)
            },
        )
    }

    /// 用 JSON 文本写配置值（对象/数组/字符串/数字/布尔/null；需 `config.write`）。
    pub fn config_set_json(key: &str, value_json: &str) -> i32 {
        unsafe {
            abi::config_set_json(
                key.as_ptr() as i32,
                key.len() as i32,
                value_json.as_ptr() as i32,
                value_json.len() as i32,
            )
        }
    }

    /// 删除配置键（需 `config.write`）；`0` 成功、`-1` 不存在。
    pub fn config_remove(key: &str) -> i32 {
        unsafe { abi::config_remove(key.as_ptr() as i32, key.len() as i32) }
    }

    /// 取消当前事件的后续插件分发（需 `event.listen`；仅在事件回调内有效）。
    pub fn event_cancel() -> i32 {
        unsafe { abi::event_cancel() }
    }

    /// 从事件句柄构造 `Event`（优先结构化字段；回退旧文本载荷）。
    pub fn event_from_handles(name_handle: i64, payload_handle: i64) -> Event {
        let name = read_handle_string(name_handle).unwrap_or_default();
        let payload = match event_field("kind").as_deref() {
            Some("info") => {
                let raw = event_field("info.raw").unwrap_or_default();
                let message = event_field("info.message").unwrap_or_else(|| raw.clone());
                let source = match event_field("info.source").as_deref() {
                    Some("server") => Some(InfoSource::Server),
                    Some("user") => Some(InfoSource::User),
                    _ => None,
                };
                EventPayload::Info(Info {
                    raw,
                    message,
                    source,
                    player: event_field("info.player"),
                })
            }
            Some("player") => EventPayload::Player {
                name: event_field("player.name").unwrap_or_default(),
            },
            Some("plugin") => EventPayload::Plugin {
                id: event_field("plugin.id").unwrap_or_default(),
            },
            Some("text") => EventPayload::Text(event_field("text.value").unwrap_or_default()),
            Some("cbor") => EventPayload::Cbor(
                event_field("cbor.hex")
                    .and_then(|hex| hex_decode(&hex))
                    .unwrap_or_default(),
            ),
            Some("none") => EventPayload::None,
            _ => {
                EventPayload::parse_legacy(&read_handle_string(payload_handle).unwrap_or_default())
            }
        };
        Event { name, payload }
    }

    /// 从命令句柄构造 `Command`。
    pub fn command_from_handles(
        name_handle: i64,
        args_handle: i64,
        source_level: i32,
        source_handle: i64,
    ) -> Command {
        Command {
            name: read_handle_string(name_handle).unwrap_or_default(),
            args: read_handle_string(args_handle).unwrap_or_default(),
            source_level: u8::try_from(source_level).unwrap_or(0).min(4),
            source: read_handle_string(source_handle).unwrap_or_default(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use wasm_api::*;

#[cfg(target_arch = "wasm32")]
impl Event {
    /// 从宿主句柄构造事件（供导出宏使用）。
    pub fn from_handles(name_handle: i64, payload_handle: i64) -> Self {
        wasm_api::event_from_handles(name_handle, payload_handle)
    }
}

#[cfg(target_arch = "wasm32")]
impl Command {
    /// 从宿主句柄构造命令（供导出宏使用）。
    pub fn from_handles(
        name_handle: i64,
        args_handle: i64,
        source_level: i32,
        source_handle: i64,
    ) -> Self {
        wasm_api::command_from_handles(name_handle, args_handle, source_level, source_handle)
    }
}

/// 生成 `atlas_on_rpc` 导出：处理 `(method, payload)` 并返回 i32（0 成功）；闭包不捕获外部变量。
#[macro_export]
macro_rules! atlas_on_rpc {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_rpc(method_handle: i64, payload_handle: i64) -> i32 {
            let (method, payload) = $crate::rpc_request_from_handles(method_handle, payload_handle);
            let handler: fn(&str, &str) -> i32 = $handler;
            handler(&method, &payload)
        }
    };
}

/// 生成 `atlas_on_event` 导出：处理事件并返回 0；闭包不捕获外部变量。
#[macro_export]
macro_rules! atlas_on_event {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_event(name_handle: i64, payload_handle: i64) -> i32 {
            let event = $crate::Event::from_handles(name_handle, payload_handle);
            let handler: fn(&$crate::Event) = $handler;
            handler(&event);
            0
        }
    };
}

/// 生成 `atlas_on_command` 导出：执行命令，把返回的每行经 `reply` 回复，返回 0。
#[macro_export]
macro_rules! atlas_on_command {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_command(
            name_handle: i64,
            args_handle: i64,
            source_level: i32,
            source_handle: i64,
        ) -> i32 {
            let command = $crate::Command::from_handles(
                name_handle,
                args_handle,
                source_level,
                source_handle,
            );
            let handler: fn(&$crate::Command) -> Vec<String> = $handler;
            for line in handler(&command) {
                $crate::reply(&line);
            }
            0
        }
    };
}

/// 生成 `atlas_on_load` 导出；闭包不捕获外部变量。
#[macro_export]
macro_rules! atlas_on_load {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_load() -> i32 {
            let handler: fn() = $handler;
            handler();
            0
        }
    };
}

/// 生成 `atlas_on_unload` 导出；闭包不捕获外部变量。
#[macro_export]
macro_rules! atlas_on_unload {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_unload() -> i32 {
            let handler: fn() = $handler;
            handler();
            0
        }
    };
}

/// 生成 `atlas_on_complete` 导出（动态命令补全）：`(name, args_prefix) -> Vec<String>`；
/// 每行经 `reply` 返回候选；覆盖该命令的静态参数候选。
#[macro_export]
macro_rules! atlas_on_complete {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_complete(name_handle: i64, args_handle: i64) -> i32 {
            let name = $crate::read_handle_string(name_handle).unwrap_or_default();
            let args_prefix = $crate::read_handle_string(args_handle).unwrap_or_default();
            let handler: fn(&str, &str) -> Vec<String> = $handler;
            for line in handler(&name, &args_prefix) {
                $crate::reply(&line);
            }
            0
        }
    };
}

/// 生成 `atlas_on_timer` 导出（一次性定时任务回调）：`(task_id, payload)`；
/// 返回 0 成功，非 0 记为 `task` 失败。
#[macro_export]
macro_rules! atlas_on_timer {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_timer(task_id: i32, payload_handle: i64) -> i32 {
            let payload = $crate::read_handle_string(payload_handle).unwrap_or_default();
            let handler: fn(i32, &str) = $handler;
            handler(task_id, &payload);
            0
        }
    };
}

/// 生成 `atlas_on_gate` 导出（阻塞型事件裁决）：`(event_name, context) -> i32`
/// （0=放行、1=拒绝、2=弃权/无意见；其它值按失败处理）；需 manifest 声明 `gate.decide`。
#[macro_export]
macro_rules! atlas_on_gate {
    ($handler:expr) => {
        #[no_mangle]
        pub extern "C" fn atlas_on_gate(name_handle: i64, context_handle: i64) -> i32 {
            let name = $crate::read_handle_string(name_handle).unwrap_or_default();
            let context = $crate::read_handle_string(context_handle).unwrap_or_default();
            let handler: fn(&str, &str) -> i32 = $handler;
            handler(&name, &context)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_payload_roundtrip_and_kinds() {
        let cases = [
            ("none", EventPayload::None, "none"),
            (
                "info:hello",
                EventPayload::Info(Info {
                    raw: "hello".to_owned(),
                    message: "hello".to_owned(),
                    source: None,
                    player: None,
                }),
                "info",
            ),
            (
                "player:Alice",
                EventPayload::Player {
                    name: "Alice".to_owned(),
                },
                "player",
            ),
            (
                "plugin:demo",
                EventPayload::Plugin {
                    id: "demo".to_owned(),
                },
                "plugin",
            ),
            (
                "text:raw line",
                EventPayload::Text("raw line".to_owned()),
                "text",
            ),
            (
                "plain fallback",
                EventPayload::Text("plain fallback".to_owned()),
                "text",
            ),
        ];
        for (legacy, payload, kind) in cases {
            assert_eq!(
                EventPayload::parse_legacy(legacy),
                payload,
                "legacy={legacy}"
            );
            assert_eq!(payload.kind(), kind, "legacy={legacy}");
            // describe 与旧文本格式一致（`plain fallback` 这类无前缀文本按 `text:` 输出）。
            if legacy == "none" || legacy.contains(':') {
                assert_eq!(payload.describe(), legacy, "legacy={legacy}");
            }
        }
        assert_eq!(
            EventPayload::parse_legacy("plain fallback").describe(),
            "text:plain fallback"
        );
    }

    #[test]
    fn command_args_source_and_permission() {
        let command = Command {
            name: "give".to_owned(),
            args: "  Alice  2 ".to_owned(),
            source_level: 3,
            source: "Bob".to_owned(),
        };
        assert_eq!(command.args(), vec!["Alice", "2"]);
        assert_eq!(command.arg(0), Some("Alice"));
        assert_eq!(command.arg(1), Some("2"));
        assert_eq!(command.arg(2), None);
        assert!(!command.is_console());
        assert_eq!(command.permission(), PermissionLevel::Admin);
        assert_eq!(command.permission().name(), "admin");
        assert_eq!(PermissionLevel::from_u8(9), None);
        let console = Command {
            name: "x".to_owned(),
            args: String::new(),
            source_level: 4,
            source: "console".to_owned(),
        };
        assert!(console.is_console());
        assert_eq!(console.permission(), PermissionLevel::Owner);
    }
}

/// 十六进制解码（CBOR 载荷文本辅助；非法字符返回 `None`）。
fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
}
