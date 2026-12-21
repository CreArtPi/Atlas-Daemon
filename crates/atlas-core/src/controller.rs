//! 节点服务端控制循环（M0）：长驻接管服务端、控制台输入、`!!atlas server` 子命令与停止/退出前 gate。
//!
//! 单线程轮询模型：调用方反复 [`NodeController::tick`]，并把控制台输入交给
//! [`NodeController::poll_console`]（或按来源调用 [`NodeController::handle_input`]）。
//! `atlas-cli run` 把控制循环与 stdin 线程、链路线程组合；测试可直接驱动控制器。
//!
//! 语义（`!!atlas server` 子命令；对齐 MCDR 的 server 语义，根命令已更名）：
//! - `start`：`mcdr.server_start_pre` 放行后启动；已在运行时提示；
//! - `stop`：`mcdr.server_stop` 放行后发送 `server_stop_command` 并等待退出（默认超时 10 秒，
//!   占位值，文档未定义）；退出后节点继续运行；超时后服务端稍后退出按"已停止"处理；
//! - `stop_exit`：同 `stop`，退出后走 `mcdr.mcdr_stop` 并退出节点；
//! - `restart`：先 `stop`（含 gate），成功后再 `start`（含 gate）；
//! - `kill`：强制终止进程树（不经过 `mcdr.server_stop` gate），节点继续运行；
//! - `exit`：服务端未运行时走 `mcdr.mcdr_stop` 并退出；运行中提示先停止；
//! - 服务端**自然退出**（非上述命令造成）：走 `mcdr.mcdr_stop`；放行则节点退出且退出码取服务端
//!   退出码，被拒绝则节点继续运行（可再次 `server start` 或 `exit`）；
//! - 控制台非命令输入：运行中转发到服务端 stdin，否则提示；命令意图行（`!!`/`@`/已注册前缀/
//!   插件触发词）按命令匹配，未命中给未知命令提示，不转发给服务端；
//! - **游戏内命令**：`handler: vanilla` 时从服务端日志提取 `<player> message`，逐行按命令匹配
//!   （`!!help`、`!!atlas ...`、插件完整触发词如 `!!pb`/`@foo`/`@@bar`）；命中则回显控制台并经
//!   `tell <player> <text>` 发回玩家；普通聊天不处理（D31/D42）。
//! - **插件副作用**：`atlas.server_write`（写入服务端 stdin）、`atlas.permission_set`（落盘并同步
//!   权限快照）、`atlas.event_cancel`（记录取消）由 [`NodeController::drain_plugin_actions`] 统一处理；
//!   定时任务（`atlas.schedule`）由 [`NodeController::poll_plugin_timers`] 在 `tick` 中触发。

use std::process::ExitStatus;
use std::time::{Duration, Instant};

use crate::builtin::{BuiltinCommands, CommandOutcome, ServerCommand};
use crate::command::CommandSource;
use crate::event::events;
use crate::event::events::SERVER_START;
use crate::event::{Event, EventPayload};
use crate::node::{
    GateDecider, NodeError, NodeRuntime, BLOCKING_MCDR_STOP, BLOCKING_SERVER_START_PRE,
    BLOCKING_SERVER_STOP,
};
use crate::permission::PermissionLevel;
use crate::plugin::PluginControl;
use crate::process::ProcessSession;

/// `server stop` 等待服务端退出的默认超时（毫秒）；占位值，文档未定义。
pub const DEFAULT_STOP_TIMEOUT_MS: u64 = 10_000;
/// 轮询/等待的睡眠间隔（毫秒）。
const POLL_INTERVAL_MS: u64 = 5;

/// 服务端控制消息是否表示失败/拒绝/无法执行（用于 [`NodeController::run_builtin_command`] 折算 `ok`）。
fn messages_indicate_failure(messages: &[String]) -> bool {
    const MARKERS: [&str; 10] = [
        "失败",
        "被拒绝",
        "未运行",
        "无法",
        "未停止",
        "未知",
        "仍在运行",
        "未加载",
        "不存在",
        "未接入",
    ];
    messages
        .iter()
        .any(|message| MARKERS.iter().any(|marker| message.contains(marker)))
}

/// 节点退出原因（决定退出码与 `mcdr.mcdr_stop` 上下文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// 服务端自然退出，节点随之退出。
    ServerExited,
    /// `!!atlas server exit`。
    CommandExit,
    /// `!!atlas server stop_exit`。
    StopExit,
    /// 外部中断信号（Ctrl-C / SIGINT / SIGTERM）：经 `mcdr.server_stop` 停止服务端后走 `mcdr.mcdr_stop` 退出。
    Signal,
}

impl ExitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ExitReason::ServerExited => "server_exited",
            ExitReason::CommandExit => "command_exit",
            ExitReason::StopExit => "stop_exit",
            ExitReason::Signal => "signal",
        }
    }
}

/// 节点控制循环（拥有 [`NodeRuntime`] 与服务端进程句柄）。
pub struct NodeController {
    runtime: NodeRuntime,
    commands: BuiltinCommands,
    session: Option<ProcessSession>,
    /// 服务端退出是否由 `server stop/kill` 造成（用于区分自然退出）。
    expected_stop: bool,
    exit_requested: bool,
    exit_code: i32,
    exit_reason: Option<ExitReason>,
    stop_timeout_ms: u64,
    /// 插件宿主控制入口（`!!atlas plugin ...`、`reload plugin`、`status`、`!!help`）；缺省时提示尚未接入。
    plugins: Option<Box<dyn PluginControl>>,
}

impl NodeController {
    pub fn new(runtime: NodeRuntime) -> Self {
        Self {
            runtime,
            commands: BuiltinCommands::new(),
            session: None,
            expected_stop: false,
            exit_requested: false,
            exit_code: 0,
            exit_reason: None,
            stop_timeout_ms: DEFAULT_STOP_TIMEOUT_MS,
            plugins: None,
        }
    }

    /// 注入插件宿主控制入口（`atlas-plugin::PluginHost` 实现 [`PluginControl`]）。
    pub fn with_plugins(mut self, plugins: Box<dyn PluginControl>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// 覆盖 `server stop` 等待超时（毫秒）。
    pub fn with_stop_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.stop_timeout_ms = timeout_ms.max(1);
        self
    }

    pub fn runtime(&self) -> &NodeRuntime {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut NodeRuntime {
        &mut self.runtime
    }

    pub fn commands(&self) -> &BuiltinCommands {
        &self.commands
    }

    pub fn is_running(&self) -> bool {
        self.session.is_some()
    }

    pub fn server_pid(&self) -> Option<u32> {
        self.session.as_ref().map(ProcessSession::pid)
    }

    pub fn should_exit(&self) -> bool {
        self.exit_requested
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    pub fn exit_reason(&self) -> Option<ExitReason> {
        self.exit_reason
    }

    /// 派发服务端输出、处理游戏内 `!!` 命令并检查退出。返回需要回显的消息。
    pub fn tick(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        if self.exit_requested {
            return Vec::new();
        }
        self.drain_server_output();
        let mut messages = self.drain_player_chat(gate, now_ms);
        messages.extend(self.poll_plugin_timers(now_ms));
        messages.extend(self.drain_plugin_actions());
        match self.finish_server_if_exited() {
            None => messages,
            Some(status) => {
                // 退出前输出中可能还带聊天行；此时会话已移除，只回显命令输出、不再 `tell`。
                messages.extend(self.drain_player_chat(gate, now_ms));
                if self.expected_stop {
                    self.expected_stop = false;
                    messages.push(format!("[MCDR] 服务端已停止：{status}"));
                } else {
                    messages.extend(self.handle_natural_exit(status, gate, now_ms));
                }
                messages
            }
        }
    }

    /// 处理从服务端日志提取的玩家聊天：逐行经命令匹配（`!!help`、`!!atlas ...`、插件完整触发词
    /// 如 `!!pb`/`@foo`/`@@bar`）；命中则执行并回复玩家，非命令聊天（`NotBuiltin`）忽略（仅日志链路处理）。
    fn drain_player_chat(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        let chats = self.runtime.take_player_chat();
        let mut messages = Vec::new();
        for chat in chats {
            let command = chat.message.trim().to_owned();
            if command.is_empty() {
                continue;
            }
            let replies = self.handle_input(
                &command,
                CommandSource::Player(chat.player.clone()),
                gate,
                now_ms,
            );
            self.reply_to_player(&chat.player, &replies);
            messages.extend(replies);
        }
        messages
    }

    /// 把命令输出逐行经服务端控制台 `tell <player> <text>` 发回玩家（原型约定；MCDR 用 tellraw）。
    fn reply_to_player(&self, player: &str, messages: &[String]) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        for message in messages {
            let line = message.replace(['\r', '\n'], " ");
            let _ = session.send_line(format!("tell {player} {line}"));
        }
    }

    /// 控制台输入入口（来源固定为 [`CommandSource::Console`]）。
    pub fn poll_console(
        &mut self,
        line: &str,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Vec<String> {
        self.handle_input(line, CommandSource::Console, gate, now_ms)
    }

    /// 按来源处理一行输入（控制台/玩家等）：`!!` 命令交内置命令树；控制台普通输入转发服务端 stdin。
    pub fn handle_input(
        &mut self,
        line: &str,
        source: CommandSource,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Vec<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let is_console = matches!(source, CommandSource::Console);
        if is_console {
            let _ = self.runtime.dispatch_console_line(trimmed);
        }
        // 命令路径：`!!help` / `!!atlas ...`（仅内置）/ 插件命令（完整触发词）/ 命令意图行的未知提示。
        // 非命令行（NotBuiltin）：控制台输入转发服务端 stdin；玩家聊天忽略。
        match self.commands.execute_with_plugins(
            &mut self.runtime,
            trimmed,
            source,
            self.plugins.as_deref_mut(),
        ) {
            CommandOutcome::Handled {
                ok: _,
                messages,
                server,
            } => {
                let mut out = messages;
                if let Some(command) = server {
                    out.extend(self.execute_server_command(command, gate, now_ms));
                }
                out.extend(self.drain_plugin_actions());
                return out;
            }
            CommandOutcome::NotBuiltin => {}
        }
        let mut out = Vec::new();
        if is_console {
            match self.session.as_ref() {
                Some(session) => {
                    if !session.send_line(trimmed) {
                        out.push("[MCDR] 发送到服务端失败".to_owned());
                    }
                }
                None => out.push("[MCDR] 服务端未运行，控制台输入未转发".to_owned()),
            }
        }
        // 玩家普通聊天不在此转发（由日志事件链路处理）；仍取走插件副作用（如事件取消）。
        out.extend(self.drain_plugin_actions());
        out
    }

    /// 触发到期插件定时任务（`atlas.schedule` → `atlas_on_timer`）；返回失败/提示行。
    fn poll_plugin_timers(&mut self, now_ms: u64) -> Vec<String> {
        self.plugins
            .as_deref_mut()
            .map(|plugins| plugins.plugin_poll_timers(now_ms))
            .unwrap_or_default()
    }

    /// 处理插件侧异步副作用并返回需要回显的消息：
    /// - `atlas.server_write`：写入服务端 stdin（未运行/写入失败给出明确提示）；
    /// - `atlas.permission_set`：修改权限、写回 `permission.yml` 并同步插件权限快照（下一轮主循环同步）；
    /// - `atlas.event_cancel`：记录"取消后续插件分发"提示行。
    fn drain_plugin_actions(&mut self) -> Vec<String> {
        let mut messages = Vec::new();
        let writes = self
            .plugins
            .as_deref_mut()
            .map(|plugins| plugins.plugin_take_server_writes())
            .unwrap_or_default();
        for write in writes {
            match self.session.as_ref() {
                None => messages.push(format!(
                    "[MCDR] 插件 `{}` 请求写服务端失败：服务端未运行（`{}`）",
                    write.plugin_id, write.line
                )),
                Some(session) => {
                    if !session.send_line(&write.line) {
                        messages.push(format!(
                            "[MCDR] 插件 `{}` 请求写服务端失败：写入服务端 stdin 失败（`{}`）",
                            write.plugin_id, write.line
                        ));
                    }
                }
            }
        }
        let updates = self
            .plugins
            .as_deref_mut()
            .map(|plugins| plugins.plugin_take_permission_updates())
            .unwrap_or_default();
        for update in updates {
            let Some(level) = PermissionLevel::from_u8(update.level) else {
                continue;
            };
            self.runtime.permissions.set_level(&update.player, level);
            let text = self.runtime.permissions.to_yaml();
            let actor = format!("plugin:{}", update.plugin_id);
            let principal = format!("atlas:plugin:{}", update.plugin_id);
            let source = format!("plugin:{}", update.plugin_id);
            match self
                .runtime
                .persist_permission_text(&text, &actor, &principal, &source)
            {
                Ok(()) => messages.push(format!(
                    "[MCDR] 插件 `{}` 设置 {} 的权限等级为 {} ({})，并写入 permission.yml",
                    update.plugin_id,
                    update.player,
                    level.name(),
                    level.as_u8()
                )),
                Err(error) => messages.push(format!(
                    "[MCDR] 插件 `{}` 设置 {} 的权限等级失败（写入 permission.yml 失败：{error}）",
                    update.plugin_id, update.player
                )),
            }
        }
        let cancelled = self
            .plugins
            .as_deref_mut()
            .map(|plugins| plugins.plugin_take_cancelled_events())
            .unwrap_or_default();
        for (plugin_id, event) in cancelled {
            messages.push(format!(
                "[MCDR] 插件 `{plugin_id}` 取消了事件 `{event}` 的后续插件分发"
            ));
        }
        // 权限变更事件（`atlas.permission_changed`）：每次权限快照变化一条（由宿主 `set_permissions` 生成）。
        let permission_events = self
            .plugins
            .as_deref_mut()
            .map(|plugins| plugins.plugin_take_permission_events())
            .unwrap_or_default();
        // 队列已在上面一次取空，这里必须派发全部取出的快照；截断会让后续权限变更静默丢失。
        for payload in permission_events {
            let event = Event::new(events::PERMISSION_CHANGED, EventPayload::Text(payload));
            let report = self.runtime.bus.dispatch(&event);
            if report.failed > 0 {
                messages.push(format!(
                    "[MCDR] 事件 `{}` 有 {} 个监听器异常",
                    events::PERMISSION_CHANGED,
                    report.failed
                ));
            }
        }
        // 插件间 RPC（`atlas.call_plugin`）：目标 `atlas_on_rpc` + 回复事件直接投递调用方。
        messages.extend(
            self.plugins
                .as_deref_mut()
                .map(|plugins| plugins.plugin_service_rpc())
                .unwrap_or_default(),
        );
        // 后台异步任务（`atlas.http_request_async`）：轮询完成结果并直接投递 `atlas.http_response`。
        messages.extend(
            self.plugins
                .as_deref_mut()
                .map(|plugins| plugins.plugin_service_background())
                .unwrap_or_default(),
        );
        // 自定义事件（`atlas.emit_event`）：经事件总线派发（插件兜底转发 + CLI 打印 + 订阅过滤）；
        // 单轮最多派发 64 条，避免插件事件互相触发形成无限循环。
        let mut dispatched = 0usize;
        loop {
            let emitted = self
                .plugins
                .as_deref_mut()
                .map(|plugins| plugins.plugin_take_emitted_events())
                .unwrap_or_default();
            if emitted.is_empty() {
                break;
            }
            let mut truncated = false;
            for event in emitted {
                if dispatched >= 64 {
                    truncated = true;
                    break;
                }
                let bus_event = match event.cbor {
                    Some(bytes) => Event::new(event.name.clone(), EventPayload::Cbor(bytes)),
                    None => Event::new(event.name.clone(), EventPayload::Text(event.payload)),
                };
                let report = self.runtime.bus.dispatch(&bus_event);
                if report.failed > 0 {
                    messages.push(format!(
                        "[MCDR] 自定义事件 `{}` 有 {} 个监听器异常",
                        event.name, report.failed
                    ));
                }
                dispatched += 1;
            }
            if truncated || dispatched >= 64 {
                messages.push("[MCDR] 自定义事件派发超过单轮上限 64，其余已丢弃".to_owned());
                break;
            }
        }
        messages
    }

    /// 执行一条内置命令（控制台来源）并返回 `(ok, 消息)`，供模块下发动作使用
    /// （`console.server@v1` → `!!atlas server ...`、`console.reload@v1` → `!!atlas reload ...`；
    /// `!!atlas` 只走内置命令树，不进入插件命令表）。
    ///
    /// 与 [`Self::poll_console`] 的差别：返回结构化 `ok`；服务端控制消息中的失败/拒绝/未运行等
    /// 关键词也折算为失败（`CommandOutcome.ok` 不覆盖后续服务端命令执行结果）。
    pub fn run_builtin_command(
        &mut self,
        line: &str,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> (bool, Vec<String>) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return (false, vec!["[MCDR] 空命令".to_owned()]);
        }
        let _ = self.runtime.dispatch_console_line(trimmed);
        match self.commands.execute_with_plugins(
            &mut self.runtime,
            trimmed,
            CommandSource::Console,
            self.plugins.as_deref_mut(),
        ) {
            CommandOutcome::Handled {
                ok,
                messages,
                server,
            } => {
                let mut ok = ok;
                let mut out = messages;
                if let Some(command) = server {
                    let server_messages = self.execute_server_command(command, gate, now_ms);
                    if messages_indicate_failure(&server_messages) {
                        ok = false;
                    }
                    out.extend(server_messages);
                }
                out.extend(self.drain_plugin_actions());
                (ok, out)
            }
            CommandOutcome::NotBuiltin => (
                false,
                vec![format!(
                    "[MCDR] 未知命令：{trimmed}（输入 !!help 查看帮助）"
                )],
            ),
        }
    }

    /// 启动服务端（`mcdr.server_start_pre` 放行后）。
    ///
    /// `Err` 仅用于配置缺失或进程启动失败；gate 拒绝/已在运行以消息返回。
    pub fn start_server(
        &mut self,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Result<Vec<String>, NodeError> {
        if self.session.is_some() {
            return Ok(vec!["[MCDR] 服务端已在运行".to_owned()]);
        }
        let command = self
            .runtime
            .config
            .get_str("server_start_command")
            .unwrap_or("")
            .trim()
            .to_owned();
        if command.is_empty() {
            return Err(NodeError::MissingServerCommand);
        }
        let context = format!("server_start_command={command}");
        if !gate.decide(BLOCKING_SERVER_START_PRE, &context, now_ms) {
            return Ok(vec![
                "[MCDR] 启动被拒绝：mcdr.server_start_pre 未放行".to_owned()
            ]);
        }
        let config = self.runtime.server_process_config();
        let session = ProcessSession::spawn(&config).map_err(NodeError::Process)?;
        let pid = session.pid();
        self.session = Some(session);
        self.expected_stop = false;
        let _ = self
            .runtime
            .bus
            .dispatch(&Event::new(SERVER_START, EventPayload::None));
        Ok(vec![format!("[MCDR] 服务端已启动（pid {pid}）")])
    }

    /// 向运行中的服务端 stdin 发送一行原始控制台命令（模块下发的 `console.command@v1` 动作；
    /// 不经过内置命令解析，不产生 `mcdr.user_info`）。空命令/含换行/服务端未运行/写入失败返回 `Err`。
    pub fn send_server_command(&mut self, line: &str) -> Result<(), String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err("空命令".to_owned());
        }
        if trimmed.contains('\n') || trimmed.contains('\r') {
            return Err("命令不能包含换行".to_owned());
        }
        let Some(session) = self.session.as_ref() else {
            return Err("服务端未运行".to_owned());
        };
        if session.send_line(trimmed) {
            Ok(())
        } else {
            Err("写入服务端 stdin 失败".to_owned())
        }
    }

    /// 外部请求退出（如收到中断信号）：服务端未运行时走 `mcdr.mcdr_stop`；运行中提示先停止。
    pub fn request_exit(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        if self.session.is_some() {
            return vec![
                "[MCDR] 服务端仍在运行；请先 `!!atlas server stop` 或 `!!atlas server kill`"
                    .to_owned(),
            ];
        }
        let (messages, _) = self.exit_node(gate, now_ms, ExitReason::CommandExit, 0);
        messages
    }

    /// 外部中断信号（Ctrl-C / SIGINT / SIGTERM）触发的优雅退出：
    /// 服务端运行中先经 `mcdr.server_stop` gate 停止服务端（发送 `server_stop_command` 并等待退出），
    /// 服务端已停止（或刚停止）后经 `mcdr.mcdr_stop` gate 退出节点（`ExitReason::Signal`，退出码 0）。
    ///
    /// - 服务端停止被拒绝或超时：节点不退出（返回消息说明），可再次触发信号重试；
    /// - `mcdr.mcdr_stop` 被拒绝：节点不退出（服务端可能已停止），可再次触发重试；
    /// - 已请求退出（`should_exit()`）时幂等，返回空消息。
    pub fn request_signal_exit(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        if self.exit_requested {
            return Vec::new();
        }
        if self.session.is_some() {
            let (mut messages, stopped) = self.stop_server_inner(gate, now_ms);
            if stopped {
                let (mut exit_messages, _) = self.exit_node(gate, now_ms, ExitReason::Signal, 0);
                messages.append(&mut exit_messages);
            } else {
                messages.push(
                    "[MCDR] 收到中断信号，但服务端未停止；节点继续运行（可再次发送信号重试）"
                        .to_owned(),
                );
            }
            messages
        } else {
            let (messages, _) = self.exit_node(gate, now_ms, ExitReason::Signal, 0);
            messages
        }
    }

    fn execute_server_command(
        &mut self,
        command: ServerCommand,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Vec<String> {
        match command {
            ServerCommand::Start => match self.start_server(gate, now_ms) {
                Ok(messages) => messages,
                Err(error) => vec![format!("[MCDR] 启动服务端失败：{error}")],
            },
            ServerCommand::Stop => self.stop_server(gate, now_ms, false),
            ServerCommand::StopExit => self.stop_server(gate, now_ms, true),
            ServerCommand::Restart => {
                let mut messages = Vec::new();
                if self.session.is_some() {
                    let (mut stopped_messages, stopped) = self.stop_server_inner(gate, now_ms);
                    messages.append(&mut stopped_messages);
                    if !stopped {
                        return messages;
                    }
                }
                match self.start_server(gate, now_ms) {
                    Ok(mut started) => messages.append(&mut started),
                    Err(error) => messages.push(format!("[MCDR] 启动服务端失败：{error}")),
                }
                messages
            }
            ServerCommand::Kill => self.kill_server(gate, now_ms),
            ServerCommand::Exit => self.exit_command(gate, now_ms),
        }
    }

    fn stop_server(
        &mut self,
        gate: &mut dyn GateDecider,
        now_ms: u64,
        exit_after: bool,
    ) -> Vec<String> {
        let (mut messages, stopped) = self.stop_server_inner(gate, now_ms);
        if exit_after {
            if stopped {
                let (mut exit_messages, _) = self.exit_node(gate, now_ms, ExitReason::StopExit, 0);
                messages.append(&mut exit_messages);
            } else {
                messages.push("[MCDR] 服务端未停止，未退出节点".to_owned());
            }
        }
        messages
    }

    /// 返回 `(messages, stopped)`；`stopped=true` 表示服务端已不运行（含原本未运行）。
    fn stop_server_inner(
        &mut self,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> (Vec<String>, bool) {
        if self.session.is_none() {
            return (vec!["[MCDR] 服务端未运行".to_owned()], true);
        }
        let stop_command = self
            .runtime
            .config
            .get_str("server_stop_command")
            .unwrap_or("stop")
            .trim()
            .to_owned();
        let context = format!("server_stop_command={stop_command}");
        if !gate.decide(BLOCKING_SERVER_STOP, &context, now_ms) {
            return (
                vec!["[MCDR] 停止被拒绝：mcdr.server_stop 未放行，服务端继续运行".to_owned()],
                false,
            );
        }
        if stop_command.is_empty() {
            return (
                vec![
                    "[MCDR] `server_stop_command` 为空，无法发送停止命令；可用 `!!atlas server kill`"
                        .to_owned(),
                ],
                false,
            );
        }
        self.expected_stop = true;
        let sent = self
            .session
            .as_ref()
            .is_some_and(|session| session.send_line(stop_command));
        if !sent {
            self.expected_stop = false;
            return (vec!["[MCDR] 发送停止命令失败".to_owned()], false);
        }
        match self.wait_for_exit(self.stop_timeout_ms) {
            Some(status) => {
                self.expected_stop = false;
                (vec![format!("[MCDR] 服务端已停止：{status}")], true)
            }
            None => (
                vec![format!(
                    "[MCDR] 服务端在 {}ms 内未停止（继续等待；稍后退出按已停止处理）",
                    self.stop_timeout_ms
                )],
                false,
            ),
        }
    }

    fn kill_server(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        let _ = gate;
        let _ = now_ms;
        let Some(session) = self.session.as_mut() else {
            return vec!["[MCDR] 服务端未运行".to_owned()];
        };
        session.kill_tree();
        self.expected_stop = true;
        self.drain_server_output();
        match self.finish_server_if_exited() {
            Some(status) => {
                self.expected_stop = false;
                vec![format!("[MCDR] 服务端已被强制终止：{status}")]
            }
            None => vec!["[MCDR] 已发送强制终止信号，服务端仍在退出中".to_owned()],
        }
    }

    fn exit_command(&mut self, gate: &mut dyn GateDecider, now_ms: u64) -> Vec<String> {
        if self.session.is_some() {
            return vec![
                "[MCDR] 服务端仍在运行；请先 `!!atlas server stop` 或 `!!atlas server kill`"
                    .to_owned(),
            ];
        }
        let (messages, _) = self.exit_node(gate, now_ms, ExitReason::CommandExit, 0);
        messages
    }

    fn handle_natural_exit(
        &mut self,
        status: ExitStatus,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Vec<String> {
        let mut messages = vec![format!("[MCDR] 服务端已退出：{status}")];
        let code = status
            .code()
            .unwrap_or(if status.success() { 0 } else { 1 });
        let (mut exit_messages, _) = self.exit_node(gate, now_ms, ExitReason::ServerExited, code);
        messages.append(&mut exit_messages);
        messages
    }

    /// 走 `mcdr.mcdr_stop` gate；放行则标记退出并设置退出码。返回 `(messages, exited)`。
    fn exit_node(
        &mut self,
        gate: &mut dyn GateDecider,
        now_ms: u64,
        reason: ExitReason,
        code: i32,
    ) -> (Vec<String>, bool) {
        let context = format!("exit_reason={}", reason.as_str());
        if !gate.decide(BLOCKING_MCDR_STOP, &context, now_ms) {
            return (
                vec!["[MCDR] 退出被拒绝：mcdr.mcdr_stop 未放行，节点继续运行".to_owned()],
                false,
            );
        }
        self.exit_requested = true;
        self.exit_code = code;
        self.exit_reason = Some(reason);
        (Vec::new(), true)
    }

    fn drain_server_output(&mut self) {
        let mut lines = Vec::new();
        if let Some(session) = self.session.as_ref() {
            while let Some(pipe_line) = session.try_next_line() {
                lines.push(pipe_line.line);
            }
        }
        for line in lines {
            self.runtime.dispatch_server_line(&line);
        }
    }

    /// 若服务端已退出：收尾（等读取线程结束、派发剩余输出）、清除会话并返回退出状态。
    fn finish_server_if_exited(&mut self) -> Option<ExitStatus> {
        let exited = match self.session.as_mut() {
            Some(session) => session.try_wait().ok().flatten(),
            None => return None,
        };
        let status = exited?;
        let mut lines = Vec::new();
        if let Some(session) = self.session.as_mut() {
            session.join_readers();
            while let Some(pipe_line) = session.try_next_line() {
                lines.push(pipe_line.line);
            }
        }
        self.session = None;
        for line in lines {
            self.runtime.dispatch_server_line(&line);
        }
        Some(status)
    }

    fn wait_for_exit(&mut self, timeout_ms: u64) -> Option<ExitStatus> {
        let start = Instant::now();
        loop {
            self.drain_server_output();
            if let Some(status) = self.finish_server_if_exited() {
                return Some(status);
            }
            if start.elapsed() >= Duration::from_millis(timeout_ms) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        }
    }
}

#[cfg(test)]
mod plugin_side_effect_tests {
    use super::*;
    use crate::event::EventPayload;
    use crate::node::NodeRuntime;
    use crate::plugin::{PluginControl, PluginControlOutcome};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct StubPlugins {
        permission_events: Vec<String>,
        background_calls: Arc<AtomicUsize>,
    }

    impl PluginControl for StubPlugins {
        fn plugin_list(&mut self) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_info(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_load(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_enable(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_reload(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_unload(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_disable(&mut self, _: &str) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_reloadall(&mut self) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_reload_changed(&mut self) -> PluginControlOutcome {
            PluginControlOutcome::ok(Vec::new())
        }
        fn plugin_help(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn plugin_counts(&mut self) -> (usize, usize) {
            (0, 0)
        }
        fn plugin_take_permission_events(&mut self) -> Vec<String> {
            std::mem::take(&mut self.permission_events)
        }
        fn plugin_service_background(&mut self) -> Vec<String> {
            self.background_calls.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
    }

    #[test]
    fn drains_all_permission_events_once_and_services_background_once_per_tick() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!(
                "atlas-controller-side-effects-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime = NodeRuntime::load(&dir).expect("load runtime");
        let mut controller = NodeController::new(runtime);
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        controller
            .runtime
            .bus
            .register(
                crate::event::events::PERMISSION_CHANGED,
                None,
                None,
                Arc::new(move |event: &Event| {
                    if matches!(&event.payload, EventPayload::Text(text) if text.starts_with("snapshot-")) {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            )
            .expect("register listener");
        let background_calls = Arc::new(AtomicUsize::new(0));
        controller = controller.with_plugins(Box::new(StubPlugins {
            permission_events: (0..65).map(|i| format!("snapshot-{i}")).collect(),
            background_calls: Arc::clone(&background_calls),
        }));

        controller.drain_plugin_actions();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            65,
            "all permission events must be dispatched, not capped at 32"
        );
        assert_eq!(
            background_calls.load(Ordering::SeqCst),
            1,
            "background service must run once per drain"
        );
        controller.drain_plugin_actions();
        assert_eq!(background_calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
