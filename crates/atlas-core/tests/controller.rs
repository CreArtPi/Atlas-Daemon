use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atlas_core::command::CommandSource;
use atlas_core::controller::{ExitReason, NodeController};
use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload};
use atlas_core::node::{GateDecider, NodeError, NodeRuntime};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-control-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 假服务端：启动后打印一行；读完每行 stdin 后回显；读到 `stop` 或 EOF 时退出。
/// 返回 `server_start_command` 的命令串。
///
/// Windows 上用 PowerShell 脚本文件（批处理 `set /p` 在管道 stdin 上不会阻塞；内联 `-Command`
/// 的双引号会被 `cmd /C` 的参数转义破坏）；其他平台用 `sh` 读循环。
#[cfg(windows)]
fn write_fake_server(dir: &Path) -> String {
    let path = dir.join("fake_server.ps1");
    let script = "Write-Output '[12:00:00] [Server thread/INFO]: Fake server started'\n\
while ($true) {\n\
    $line = [Console]::In.ReadLine()\n\
    if ($line -eq $null) { break }\n\
    if ($line -eq 'stop') { Write-Output '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0 }\n\
    Write-Output ('[12:00:00] [Server thread/INFO]: echo ' + $line)\n\
}\n";
    fs::write(&path, script).unwrap();
    format!(
        "powershell -NoProfile -ExecutionPolicy Bypass -File {}",
        path.display()
    )
}

#[cfg(not(windows))]
fn write_fake_server(dir: &Path) -> String {
    let path = dir.join("fake_server.sh");
    let script = "echo '[12:00:00] [Server thread/INFO]: Fake server started'\n\
while IFS= read -r line; do\n\
  if [ \"$line\" = \"stop\" ]; then echo '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0; fi\n\
  echo \"[12:00:00] [Server thread/INFO]: echo $line\"\n\
done\n\
exit 0\n";
    fs::write(&path, script).unwrap();
    format!("sh {}", path.display())
}

/// 让服务端自然退出且退出码为 3 的启动命令（用于验证退出码传播）。
#[cfg(windows)]
fn exit_code_3_command() -> String {
    "cmd /C exit 3".to_owned()
}

#[cfg(not(windows))]
fn exit_code_3_command() -> String {
    "sh -c \"exit 3\"".to_owned()
}

fn setup_with_command(tag: &str, command: &str) -> (PathBuf, NodeController) {
    let dir = temp_dir(tag);
    fs::write(
        dir.join("config.yml"),
        format!("handler: vanilla\nserver_start_command: {command}\nserver_stop_command: stop\n"),
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    let controller = NodeController::new(runtime).with_stop_timeout_ms(5_000);
    (dir, controller)
}

fn setup_raw(tag: &str) -> (PathBuf, NodeRuntime) {
    let dir = temp_dir(tag);
    let command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!("handler: vanilla\nserver_start_command: {command}\nserver_stop_command: stop\n"),
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    (dir, runtime)
}

fn setup(tag: &str) -> (PathBuf, NodeController) {
    let dir = temp_dir(tag);
    let command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!("handler: vanilla\nserver_start_command: {command}\nserver_stop_command: stop\n"),
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    let controller = NodeController::new(runtime).with_stop_timeout_ms(5_000);
    (dir, controller)
}

struct RecordingGate {
    allow_start: bool,
    allow_stop: bool,
    allow_mcdr: bool,
    calls: Vec<(String, String, u64)>,
}

impl RecordingGate {
    fn allow_all() -> Self {
        Self {
            allow_start: true,
            allow_stop: true,
            allow_mcdr: true,
            calls: Vec::new(),
        }
    }

    fn event_names(&self) -> Vec<&str> {
        self.calls
            .iter()
            .map(|(event, _, _)| event.as_str())
            .collect()
    }
}

impl GateDecider for RecordingGate {
    fn decide(&mut self, event: &str, context: &str, now_ms: u64) -> bool {
        self.calls
            .push((event.to_owned(), context.to_owned(), now_ms));
        match event {
            "mcdr.server_start_pre" => self.allow_start,
            "mcdr.server_stop" => self.allow_stop,
            "mcdr.mcdr_stop" => self.allow_mcdr,
            _ => true,
        }
    }
}

fn collect_general_info(controller: &mut NodeController) -> Arc<Mutex<Vec<String>>> {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    controller
        .runtime_mut()
        .bus
        .register(
            events::GENERAL_INFO,
            None,
            Some("test"),
            Arc::new(move |event: &Event| {
                if let EventPayload::Info(info) = &event.payload {
                    sink.lock().unwrap().push(info.message.clone());
                }
            }),
        )
        .unwrap();
    seen
}

fn tick_until(
    controller: &mut NodeController,
    gate: &mut dyn GateDecider,
    timeout_ms: u64,
    mut cond: impl FnMut(&NodeController) -> bool,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        let _ = controller.tick(gate, now_ms());
        if cond(controller) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn tick_until_message(
    controller: &mut NodeController,
    gate: &mut dyn GateDecider,
    timeout_ms: u64,
    marker: &str,
) -> Vec<String> {
    let start = Instant::now();
    let mut messages = Vec::new();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        let mut ticked = controller.tick(gate, now_ms());
        let found = ticked.iter().any(|m| m.contains(marker));
        messages.append(&mut ticked);
        if found {
            return messages;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("timeout waiting for message containing `{marker}`; got {messages:?}");
}

fn has_message(messages: &[String], marker: &str) -> bool {
    messages.iter().any(|m| m.contains(marker))
}

#[test]
fn start_stop_console_forward_kill_and_exit() {
    let (dir, mut controller) = setup("lifecycle");
    let seen = collect_general_info(&mut controller);
    let mut gate = RecordingGate::allow_all();

    // 未启动时控制台普通输入不转发，并给出提示。
    let messages = controller.poll_console("hello", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端未运行"), "{messages:?}");
    let messages = controller.poll_console("!!atlas server stop", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端未运行"), "{messages:?}");

    // 启动：gate 放行后拉起假服务端，事件照常派发。
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    assert!(controller.is_running());
    assert!(controller.server_pid().is_some());
    assert!(tick_until(&mut controller, &mut gate, 5_000, |_| {
        seen.lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("Fake server started"))
    }));

    // 已在运行再启动：提示，不重复拉起。
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "已在运行"), "{messages:?}");

    // 控制台普通输入转发服务端 stdin，回显经事件链路派发。
    let messages = controller.poll_console("say hello", &mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(tick_until(&mut controller, &mut gate, 5_000, |_| {
        seen.lock().unwrap().iter().any(|m| m == "echo say hello")
    }));

    // server stop：走 mcdr.server_stop gate，服务端停止但节点继续运行。
    let messages = controller.poll_console("!!atlas server stop", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(!controller.is_running());
    assert!(!controller.should_exit());
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_start_pre", "mcdr.server_stop"]
    );
    assert!(gate.calls[1].1.contains("server_stop_command=stop"));

    // 再次启动后 kill：强制终止，节点继续运行，且不经过 server_stop gate。
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(controller.is_running());
    let messages = controller.poll_console("!!atlas server kill", &mut gate, now_ms());
    assert!(has_message(&messages, "强制终止"), "{messages:?}");
    assert!(!controller.is_running());
    assert!(!controller.should_exit());
    assert_eq!(
        gate.event_names(),
        vec![
            "mcdr.server_start_pre",
            "mcdr.server_stop",
            "mcdr.server_start_pre"
        ]
    );

    // server exit：服务端已停止 → 走 mcdr.mcdr_stop gate 并退出节点。
    let messages = controller.poll_console("!!atlas server exit", &mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_code(), 0);
    assert_eq!(controller.exit_reason(), Some(ExitReason::CommandExit));
    assert_eq!(
        gate.event_names(),
        vec![
            "mcdr.server_start_pre",
            "mcdr.server_stop",
            "mcdr.server_start_pre",
            "mcdr.mcdr_stop"
        ]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn natural_exit_runs_mcdr_stop_gate_and_denial_keeps_node_alive() {
    let (dir, mut controller) = setup("natural");
    let seen = collect_general_info(&mut controller);
    let mut gate = RecordingGate::allow_all();

    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(controller.is_running());
    // 直接向服务端 stdin 发送 stop（非 `!!atlas server stop`）→ 服务端自然退出。
    let messages = controller.poll_console("stop", &mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    let messages = tick_until_message(&mut controller, &mut gate, 5_000, "服务端已退出");
    assert!(!has_message(&messages, "退出被拒绝"), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_code(), 0);
    assert_eq!(controller.exit_reason(), Some(ExitReason::ServerExited));
    assert!(!controller.is_running());
    // 退出前输出已派发；gate 序列为 start_pre + mcdr_stop（自然退出不经过 server_stop）。
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.contains("Stopping server")));
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_start_pre", "mcdr.mcdr_stop"]
    );
    assert!(gate.calls[1].1.contains("exit_reason=server_exited"));
    let _ = fs::remove_dir_all(&dir);

    // mcdr_stop 被拒绝：节点继续运行，可再次启动或再次请求退出。
    let (dir, mut controller) = setup("deny-mcdr-stop");
    let mut gate = RecordingGate {
        allow_mcdr: false,
        ..RecordingGate::allow_all()
    };
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    let _ = controller.poll_console("stop", &mut gate, now_ms());
    let messages = tick_until_message(&mut controller, &mut gate, 5_000, "服务端已退出");
    assert!(
        has_message(&messages, "mcdr.mcdr_stop 未放行"),
        "{messages:?}"
    );
    assert!(!controller.should_exit());
    assert!(!controller.is_running());
    // 服务端已停止，节点仍可退出；被拒绝时继续运行。
    let messages = controller.poll_console("!!atlas server exit", &mut gate, now_ms());
    assert!(has_message(&messages, "退出被拒绝"), "{messages:?}");
    assert!(!controller.should_exit());
    gate.allow_mcdr = true;
    let messages = controller.poll_console("!!atlas server exit", &mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_code(), 0);
    assert_eq!(controller.exit_reason(), Some(ExitReason::CommandExit));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn natural_exit_propagates_server_exit_code() {
    let (dir, mut controller) = setup_with_command("code3", &exit_code_3_command());
    let mut gate = RecordingGate::allow_all();
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    let messages = tick_until_message(&mut controller, &mut gate, 5_000, "服务端已退出");
    assert!(!has_message(&messages, "退出被拒绝"), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_code(), 3);
    assert_eq!(controller.exit_reason(), Some(ExitReason::ServerExited));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_restart_and_stop_exit_respect_gates() {
    let (dir, mut controller) = setup("gates");
    let mut gate = RecordingGate::allow_all();

    // server_stop 被拒绝：服务端继续运行。
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    gate.allow_stop = false;
    let messages = controller.poll_console("!!atlas server stop", &mut gate, now_ms());
    assert!(has_message(&messages, "停止被拒绝"), "{messages:?}");
    assert!(controller.is_running());
    assert!(!controller.should_exit());
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_start_pre", "mcdr.server_stop"]
    );

    // 放行后 restart：先 stop（含 gate）再 start（含 gate）。
    gate.allow_stop = true;
    let messages = controller.poll_console("!!atlas server restart", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    assert!(controller.is_running());
    assert_eq!(
        gate.event_names(),
        vec![
            "mcdr.server_start_pre",
            "mcdr.server_stop",
            "mcdr.server_stop",
            "mcdr.server_start_pre"
        ]
    );

    // stop_exit：停止后走 mcdr_stop 退出，退出码 0。
    let messages = controller.poll_console("!!atlas server stop_exit", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_code(), 0);
    assert_eq!(controller.exit_reason(), Some(ExitReason::StopExit));
    assert!(!controller.is_running());
    let _ = fs::remove_dir_all(&dir);

    // stop_exit 时 mcdr_stop 被拒绝：服务端已停，节点继续运行。
    let (dir, mut controller) = setup("stop-exit-denied");
    let mut gate = RecordingGate {
        allow_mcdr: false,
        ..RecordingGate::allow_all()
    };
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    let messages = controller.poll_console("!!atlas server stop_exit", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(has_message(&messages, "退出被拒绝"), "{messages:?}");
    assert!(!controller.should_exit());
    assert!(!controller.is_running());
    let _ = fs::remove_dir_all(&dir);

    // 运行中请求 exit：提示先停止，不退出。
    let (dir, mut controller) = setup("exit-while-running");
    let mut gate = RecordingGate::allow_all();
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    let messages = controller.poll_console("!!atlas server exit", &mut gate, now_ms());
    assert!(has_message(&messages, "仍在运行"), "{messages:?}");
    assert!(!controller.should_exit());
    assert!(controller.is_running());
    let _ = controller.poll_console("!!atlas server kill", &mut gate, now_ms());
    let messages = controller.poll_console("!!atlas server exit", &mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(controller.should_exit());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn input_routing_errors_and_missing_start_command() {
    let (dir, mut controller) = setup("routing");
    let seen = collect_general_info(&mut controller);
    let mut gate = RecordingGate::allow_all();

    // status 经控制循环可用。
    let messages = controller.poll_console("!!atlas status", &mut gate, now_ms());
    assert!(has_message(&messages, "Atlas-MCDR 版本"), "{messages:?}");
    assert!(has_message(&messages, "handler：vanilla"), "{messages:?}");
    assert!(
        has_message(&messages, "server_start_command：") && !has_message(&messages, "（未配置）"),
        "{messages:?}"
    );

    // 空行不产生输出。
    assert!(controller
        .poll_console("   ", &mut gate, now_ms())
        .is_empty());

    // 未知 !! 命令：明确提示，且不转发给服务端。
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    let messages = controller.poll_console("!!foo bar", &mut gate, now_ms());
    assert!(has_message(&messages, "未知命令"), "{messages:?}");
    let messages = controller.poll_console("!!atlas frobnicate", &mut gate, now_ms());
    assert!(
        has_message(&messages, "未知子命令或参数：frobnicate"),
        "{messages:?}"
    );
    let messages = controller.poll_console("!!atlas server start extra", &mut gate, now_ms());
    assert!(
        has_message(&messages, "未知子命令或参数：extra"),
        "{messages:?}"
    );
    // 等一小会儿确认没有回显（未被转发）。
    for _ in 0..20 {
        let _ = controller.tick(&mut gate, now_ms());
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!seen.lock().unwrap().iter().any(|m| m.contains("!!foo")));

    // 玩家来源：管理命令权限不足；非命令聊天不转发。
    let messages = controller.handle_input(
        "!!atlas status",
        CommandSource::Player("Bob".to_owned()),
        &mut gate,
        now_ms(),
    );
    assert!(has_message(&messages, "权限不足"), "{messages:?}");
    let messages = controller.handle_input(
        "hello everyone",
        CommandSource::Player("Bob".to_owned()),
        &mut gate,
        now_ms(),
    );
    assert!(messages.is_empty(), "{messages:?}");
    let _ = controller.poll_console("!!atlas server kill", &mut gate, now_ms());
    let _ = fs::remove_dir_all(&dir);

    // 缺少 server_start_command：启动返回明确错误，节点不崩溃。
    let dir = temp_dir("missing-start");
    fs::write(dir.join("config.yml"), "handler: vanilla\n").unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    let mut controller = NodeController::new(runtime);
    let mut gate = RecordingGate::allow_all();
    let err = controller.start_server(&mut gate, now_ms()).unwrap_err();
    assert!(
        matches!(err, NodeError::MissingServerCommand),
        "err={err:?}"
    );
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "启动服务端失败"), "{messages:?}");
    assert!(
        has_message(&messages, "server_start_command"),
        "{messages:?}"
    );
    assert!(!controller.is_running());
    // gate 未被询问（缺配置时不触发 start_pre）。
    assert!(gate.calls.is_empty(), "{:?}", gate.calls);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn game_chat_commands_are_routed_and_replied_via_tell() {
    use atlas_core::log::parse_stream;

    let (dir, mut controller) = setup("chat");
    let seen = collect_general_info(&mut controller);
    let mut gate = RecordingGate::allow_all();
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(tick_until(&mut controller, &mut gate, 5_000, |_| {
        seen.lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("Fake server started"))
    }));
    // Alice 提为 admin（供游戏内管理命令测试）；Bob/Carol 保持默认 user。
    let messages =
        controller.poll_console("!!atlas permission set Alice admin", &mut gate, now_ms());
    assert!(has_message(&messages, "admin (3)"), "{messages:?}");

    let lines = parse_stream(
        b"[12:00:00] [Server thread/INFO]: <Alice> !!atlas status\n\
          [12:00:01] [Server thread/INFO]: <Bob> !!atlas\n\
          [12:00:02] [Server thread/INFO]: <Carol> hello everyone\n\
          [12:00:03] [Server thread/INFO]: <Carol> !!foo bar\n",
    );
    for line in &lines {
        controller.runtime_mut().dispatch_server_line(line);
    }

    // tick 处理聊天命令并回复（tell），假服务端回显 tell 行；等待全部回显。
    let mut chat_outputs = Vec::new();
    let start = Instant::now();
    loop {
        chat_outputs.extend(controller.tick(&mut gate, now_ms()));
        let echoed = seen.lock().unwrap().join("\n");
        if echoed.contains("echo tell Alice")
            && echoed.contains("echo tell Bob")
            && echoed.contains("echo tell Carol")
        {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_millis(5_000),
            "timeout waiting for tell echoes; seen={echoed}; chat_outputs={chat_outputs:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let echoed = seen.lock().unwrap().join("\n");

    // Alice（admin）：完整状态回复；输出同时进入控制台消息。
    assert!(
        chat_outputs.iter().any(|m| m.contains("Atlas-MCDR 版本")),
        "chat_outputs={chat_outputs:?}"
    );
    assert!(
        echoed.contains("echo tell Alice [MCDR] Atlas-MCDR"),
        "seen={echoed}"
    );
    // Bob（user）：裸 !!atlas 显示版本（MCDR 行为）。
    assert!(
        chat_outputs.iter().any(|m| m.contains("至少需要 admin")),
        "chat_outputs={chat_outputs:?}"
    );
    assert!(echoed.contains("echo tell Bob [MCDR]"), "seen={echoed}");
    // Carol：普通聊天不回复；未知 `!!` 命令明确提示并回复。
    assert!(
        !echoed.contains("tell Carol hello"),
        "plain chat must not be replied to: {echoed}"
    );
    assert!(
        chat_outputs
            .iter()
            .any(|m| m.contains("未知命令：!!foo bar")),
        "chat_outputs={chat_outputs:?}"
    );
    assert!(echoed.contains("echo tell Carol [MCDR]"), "seen={echoed}");
    // 游戏内命令输出不应被转发为服务端命令（只发 tell）。
    assert!(!echoed.contains("echo !!atlas"), "seen={echoed}");
    let _ = controller.poll_console("!!atlas server kill", &mut gate, now_ms());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn signal_exit_stops_server_and_exits_through_gates() {
    assert_eq!(ExitReason::Signal.as_str(), "signal");

    // 服务端运行中：先 mcdr.server_stop（发送 stop 并等待退出），再 mcdr.mcdr_stop 退出。
    let (dir, mut controller) = setup("signal-exit");
    let mut gate = RecordingGate::allow_all();
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    gate.calls.clear();
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(controller.should_exit());
    assert!(!controller.is_running());
    assert_eq!(controller.exit_code(), 0);
    assert_eq!(controller.exit_reason(), Some(ExitReason::Signal));
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_stop", "mcdr.mcdr_stop"],
        "calls={:?}",
        gate.calls
    );
    // 已请求退出：幂等，不再触发 gate / 消息。
    gate.calls.clear();
    assert!(controller
        .request_signal_exit(&mut gate, now_ms())
        .is_empty());
    assert!(gate.calls.is_empty());
    let _ = fs::remove_dir_all(&dir);

    // mcdr.server_stop 被拒绝：服务端继续运行、节点不退出；再次信号重试可成功。
    let (dir, mut controller) = setup("signal-stop-denied");
    let mut gate = RecordingGate::allow_all();
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    gate.calls.clear();
    gate.allow_stop = false;
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(has_message(&messages, "停止被拒绝"), "{messages:?}");
    assert!(
        has_message(&messages, "收到中断信号，但服务端未停止"),
        "{messages:?}"
    );
    assert!(!controller.should_exit());
    assert!(controller.is_running());
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_stop"],
        "calls={:?}",
        gate.calls
    );
    gate.calls.clear();
    gate.allow_stop = true;
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_reason(), Some(ExitReason::Signal));
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_stop", "mcdr.mcdr_stop"],
        "calls={:?}",
        gate.calls
    );
    let _ = fs::remove_dir_all(&dir);

    // mcdr.mcdr_stop 被拒绝：服务端已停止但节点继续运行；再次信号重试退出。
    let (dir, mut controller) = setup("signal-mcdr-denied");
    let mut gate = RecordingGate {
        allow_mcdr: false,
        ..RecordingGate::allow_all()
    };
    let _ = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    gate.calls.clear();
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(has_message(&messages, "退出被拒绝"), "{messages:?}");
    assert!(!controller.should_exit());
    assert!(!controller.is_running());
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.server_stop", "mcdr.mcdr_stop"],
        "calls={:?}",
        gate.calls
    );
    gate.calls.clear();
    gate.allow_mcdr = true;
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(
        messages.is_empty(),
        "服务端已停，退出不再有消息：{messages:?}"
    );
    assert!(controller.should_exit());
    assert_eq!(controller.exit_reason(), Some(ExitReason::Signal));
    assert_eq!(
        gate.event_names(),
        vec!["mcdr.mcdr_stop"],
        "calls={:?}",
        gate.calls
    );
    let _ = fs::remove_dir_all(&dir);

    // 服务端未运行：直接走 mcdr.mcdr_stop 退出。
    let (dir, mut controller) = setup("signal-idle");
    let mut gate = RecordingGate::allow_all();
    let messages = controller.request_signal_exit(&mut gate, now_ms());
    assert!(messages.is_empty(), "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_reason(), Some(ExitReason::Signal));
    assert_eq!(gate.event_names(), vec!["mcdr.mcdr_stop"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn working_directory_resolves_relative_to_workdir() {
    // `working_directory: server`：服务端以 `<workdir>/server` 为 cwd 启动，相对脚本名可直接执行。
    let dir = temp_dir("working-dir");
    let server_dir = dir.join("server");
    fs::create_dir_all(&server_dir).unwrap();
    let _ = write_fake_server(&server_dir);
    #[cfg(windows)]
    let command = "powershell -NoProfile -ExecutionPolicy Bypass -File fake_server.ps1".to_owned();
    #[cfg(not(windows))]
    let command = "sh fake_server.sh".to_owned();
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nworking_directory: server\nserver_start_command: {command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert_eq!(
        runtime.server_process_config().cwd.as_deref(),
        Some(server_dir.as_path())
    );
    let mut controller = NodeController::new(runtime).with_stop_timeout_ms(5_000);
    let mut gate = RecordingGate::allow_all();
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    let messages = controller.poll_console("!!atlas server stop", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    assert!(!controller.is_running());
    let _ = fs::remove_dir_all(&dir);

    // 旧配置 `working_directory` 留空/缺失：不设置 cwd（继承节点进程当前目录，保持既有行为）。
    let dir = temp_dir("working-dir-empty");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nworking_directory: \"\"\nserver_start_command: echo ok\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert!(runtime.server_process_config().cwd.is_none());
    let _ = fs::remove_dir_all(&dir);

    let dir = temp_dir("working-dir-missing");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nserver_start_command: echo ok\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert!(
        runtime.server_process_config().cwd.is_none(),
        "旧配置缺失 working_directory 不得迁移为 server"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn send_server_command_requires_running_server_and_forwards_raw_line() {
    let (dir, mut runtime) = setup_raw("send-command");
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&seen);
        runtime
            .bus
            .register(
                events::GENERAL_INFO,
                None,
                Some("test"),
                Arc::new(move |event: &Event| {
                    if let EventPayload::Info(info) = &event.payload {
                        seen.lock().unwrap().push(info.message.clone());
                    }
                }),
            )
            .unwrap();
    }
    let mut controller = NodeController::new(runtime).with_stop_timeout_ms(5_000);
    let mut gate = RecordingGate::allow_all();
    // 未运行：明确报错。
    assert_eq!(
        controller.send_server_command("say hi"),
        Err("服务端未运行".to_owned())
    );
    let messages = controller.poll_console("!!atlas server start", &mut gate, now_ms());
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    // 空命令/含换行：拒绝。
    assert!(controller.send_server_command("   ").is_err());
    assert!(controller.send_server_command("say a\nsay b").is_err());
    // 正常命令：写入服务端 stdin（假服务端回显 `echo <行>`，经事件总线可见）。
    assert_eq!(controller.send_server_command("say hello"), Ok(()));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut echoed = false;
    while Instant::now() < deadline && !echoed {
        let _ = controller.tick(&mut gate, now_ms());
        echoed = seen
            .lock()
            .unwrap()
            .iter()
            .any(|message| message.contains("echo say hello"));
        thread::sleep(Duration::from_millis(10));
    }
    assert!(echoed, "未收到 echo say hello：{:?}", seen.lock().unwrap());
    let _ = controller.poll_console("!!atlas server stop", &mut gate, now_ms());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_builtin_command_returns_ok_for_server_control_and_reload() {
    let (dir, mut controller) = setup("run-builtin");
    let mut gate = RecordingGate::allow_all();
    // 服务端启动/停止：成功。
    let (ok, messages) =
        controller.run_builtin_command("!!atlas server start", &mut gate, now_ms());
    assert!(ok, "{messages:?}");
    assert!(has_message(&messages, "服务端已启动"), "{messages:?}");
    let (ok, messages) = controller.run_builtin_command("!!atlas server stop", &mut gate, now_ms());
    assert!(ok, "{messages:?}");
    assert!(has_message(&messages, "服务端已停止"), "{messages:?}");
    // 服务端未运行时的 stop / exit：失败并带原因。
    let (ok, messages) = controller.run_builtin_command("!!atlas server stop", &mut gate, now_ms());
    assert!(!ok, "未运行停止应失败：{messages:?}");
    // 运行中 exit：被拒绝（ok=false），节点不退出。
    let (ok, _) = controller.run_builtin_command("!!atlas server start", &mut gate, now_ms());
    assert!(ok);
    let (ok, messages) = controller.run_builtin_command("!!atlas server exit", &mut gate, now_ms());
    assert!(!ok, "{messages:?}");
    assert!(!controller.should_exit());
    // 热重载配置：成功；未知目标：失败；无插件宿主时 reload plugin：失败（提示未接入）。
    let (ok, messages) =
        controller.run_builtin_command("!!atlas reload config", &mut gate, now_ms());
    assert!(ok, "{messages:?}");
    let (ok, _) = controller.run_builtin_command("!!atlas reload nope", &mut gate, now_ms());
    assert!(!ok);
    let (ok, messages) =
        controller.run_builtin_command("!!atlas reload plugin", &mut gate, now_ms());
    assert!(!ok, "{messages:?}");
    // server stop_exit：成功且请求退出（退出原因 StopExit）。
    let (ok, messages) =
        controller.run_builtin_command("!!atlas server stop_exit", &mut gate, now_ms());
    assert!(ok, "{messages:?}");
    assert!(controller.should_exit());
    assert_eq!(controller.exit_reason(), Some(ExitReason::StopExit));
    let _ = fs::remove_dir_all(&dir);
}
