//! 插件宿主控制入口（FR-HOST-01：形态无关的宿主抽象）。
//!
//! 内置命令（`!!atlas plugin ...`、`reload plugin`、`status`、`!!help`）与控制循环经本 trait 驱动插件
//! 生命周期，不依赖具体实现；实现（注册表、生命周期、依赖顺序、执行器）在 `atlas-plugin`，
//! Python 兼容层后续在同一 trait 后面接入。`messages` 为面向用户的原始行（不含 `[MCDR] ` 前缀，
//! 由内置命令层统一加前缀）。

/// 一次插件控制操作的结果；`ok=false` 表示操作失败（错误信息在 `messages` 中）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginControlOutcome {
    pub ok: bool,
    pub messages: Vec<String>,
}

impl PluginControlOutcome {
    pub fn ok(messages: Vec<String>) -> Self {
        Self { ok: true, messages }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            messages: vec![message.into()],
        }
    }

    pub fn with_ok(ok: bool, messages: Vec<String>) -> Self {
        Self { ok, messages }
    }
}

/// 插件注册的命令信息（`atlas.register_command*`；供 `!!help` 列表、补全与分发）。
///
/// 插件命令不挂在 `!!atlas` 下：完整触发词 = `prefix + name`（如 `!!pb`、`@foo`、`@@bar`），
/// 命令表、重名检查、`set_command_args` 归属校验与分发均以完整触发词为准。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandInfo {
    /// 前缀（非空、无空白；如 `!!`、`@`、`@@`）。
    pub prefix: String,
    /// 命令名部分（小写 `[a-z][a-z0-9_]*`，1–32 字节）。
    pub name: String,
    /// 完整触发词 = `prefix + name`（如 `!!pb`、`@foo`、`@@bar`）。
    pub trigger: String,
    pub description: String,
    /// 所需权限等级（0–4）。
    pub level: u8,
    pub plugin_id: String,
    /// 参数用法（由 `atlas.set_command_args*` 声明；`None` = 未声明，如 `"<player> [count]"`）。
    pub usage: Option<String>,
}

/// 插件请求写入服务端控制台的一行（`atlas.server_write`；需 `server.write` 权限）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginServerWrite {
    pub plugin_id: String,
    pub line: String,
}

/// 插件请求修改的权限条目（`atlas.permission_set`；需 `permission.write` 权限）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPermissionUpdate {
    pub plugin_id: String,
    pub player: String,
    pub level: u8,
}

/// 插件通过 `atlas.emit_event` 排队的自定义事件（控制循环负责经事件总线派发）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEmittedEvent {
    pub plugin_id: String,
    pub name: String,
    pub payload: String,
    /// 结构化 CBOR 载荷（`emit_event_cbor`）；`Some` 时控制循环以 `EventPayload::Cbor` 派发。
    pub cbor: Option<Vec<u8>>,
}

/// 插件控制入口（`atlas-plugin::PluginHost` 实现；测试可用替身）。
pub trait PluginControl {
    /// `!!atlas plugin list`。
    fn plugin_list(&mut self) -> PluginControlOutcome;
    /// `!!atlas plugin info <plugin_id>`。
    fn plugin_info(&mut self, plugin_id: &str) -> PluginControlOutcome;
    /// `!!atlas plugin load <file_name>`。
    fn plugin_load(&mut self, file_name: &str) -> PluginControlOutcome;
    /// `!!atlas plugin enable <file_name>`。
    fn plugin_enable(&mut self, file_name: &str) -> PluginControlOutcome;
    /// `!!atlas plugin reload <plugin_id>`。
    fn plugin_reload(&mut self, plugin_id: &str) -> PluginControlOutcome;
    /// `!!atlas plugin unload <plugin_id>`。
    fn plugin_unload(&mut self, plugin_id: &str) -> PluginControlOutcome;
    /// `!!atlas plugin disable <plugin_id>`。
    fn plugin_disable(&mut self, plugin_id: &str) -> PluginControlOutcome;
    /// `!!atlas plugin reloadall`。
    fn plugin_reloadall(&mut self) -> PluginControlOutcome;
    /// `!!atlas reload plugin`：重载有变化/新增/移除的插件，未变化的保持已加载实例。
    fn plugin_reload_changed(&mut self) -> PluginControlOutcome;
    /// `!!help` 的插件命令帮助行。
    fn plugin_help(&mut self) -> Vec<String>;
    /// (已加载数量, 已安装数量)；用于 `status`。
    fn plugin_counts(&mut self) -> (usize, usize);
    /// 事件回调/自动禁用失败的可读行（供控制循环增量输出；加载类失败由命令消息呈现）。
    ///
    /// 默认空实现：没有事件执行器的宿主可忽略；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_event_failures(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// 取走宿主收集的插件日志 `(plugin_id, level, message)`（`atlas.log`；供控制台输出/日志上报）。
    ///
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_logs(&mut self) -> Vec<(String, i32, String)> {
        Vec::new()
    }

    /// 插件注册的命令列表（`!!help` 展示用）；默认空实现。
    fn plugin_commands(&mut self) -> Vec<PluginCommandInfo> {
        Vec::new()
    }

    /// 补全插件命令参数：`trigger` 为完整触发词（如 `!!pb`、`@foo`）；`args_prefix` 为触发词之后
    /// 的原始参数文本；返回当前输入位置的候选（不含触发词前缀）。默认空实现。
    fn plugin_suggest(&mut self, trigger: &str, args_prefix: &str) -> Vec<String> {
        let _ = (trigger, args_prefix);
        Vec::new()
    }

    /// 执行一条插件命令（完整触发词 `trigger`，如 `!!pb`、`@foo`、`@@bar`）；未知触发词返回 `None`。
    ///
    /// `args` 为触发词之后的原始参数文本；`source_level` 为调用者权限等级（0–4；控制台=4），
    /// `source` 为 `console` 或玩家名。权限检查、参数 spec 数量校验、执行器调用与失败记录由实现
    /// 负责；返回的消息为原始行（由内置命令层加 `[MCDR] `）。
    fn plugin_execute_command(
        &mut self,
        trigger: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        let _ = (trigger, args, source_level, source);
        None
    }

    /// 取走插件经 `atlas.server_write` 排队的服务端控制台命令（控制循环负责写入服务端 stdin）。
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        Vec::new()
    }

    /// 取走插件经 `atlas.permission_set` 排队的权限修改（控制循环负责落盘并同步权限快照）。
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        Vec::new()
    }

    /// 触发到期的插件定时任务（`atlas.schedule` / `atlas_on_timer`）；返回需回显的失败/提示行。
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_poll_timers(&mut self, now_ms: u64) -> Vec<String> {
        let _ = now_ms;
        Vec::new()
    }

    /// 阻塞型事件裁决（`atlas_on_gate`）：`Some(true)` 放行、`Some(false)` 拒绝、`None` 无插件裁决。
    /// 默认无裁决；`atlas-plugin::PluginHost` 提供实现（任一插件拒绝即拒绝）。
    fn plugin_gate_decide(&mut self, event: &str, context: &str) -> Option<bool> {
        let _ = (event, context);
        None
    }

    /// 取走被插件取消的后续事件分发记录 `(plugin_id, event_name)`（`atlas.event_cancel`）。
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_cancelled_events(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// 取走插件经 `atlas.emit_event` 排队的自定义事件（仅已注册事件；未注册者记 `event` 失败）。
    /// 控制循环负责经事件总线派发；默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_emitted_events(&mut self) -> Vec<PluginEmittedEvent> {
        Vec::new()
    }

    /// 取走待派发的权限变更事件载荷（`atlas.permission_changed` 的 JSON 文本；控制循环经总线派发）。
    /// 默认空实现；`atlas-plugin::PluginHost` 提供实现。
    fn plugin_take_permission_events(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// 处理插件间 RPC 调用队列（`atlas.call_plugin`）：调用目标插件 `atlas_on_rpc` 并把
    /// `atlas.rpc_reply` 事件直接投递给调用方；返回提示消息。默认空实现。
    fn plugin_service_rpc(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// 处理后台异步任务（`atlas.http_request_async`）：启动/轮询后台 HTTP，并把
    /// `atlas.http_response` 事件直接投递给发起方；返回提示消息。默认空实现。
    fn plugin_service_background(&mut self) -> Vec<String> {
        Vec::new()
    }
}
