use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_link::batch::Batch;
use atlas_link::cbor::Cbor;
use atlas_link::client::EventAck;
use atlas_link::envelope::{EventEnvelope, EventSource};
use atlas_link::frame::{types, Frame, FrameDecoder};
use atlas_link::gate::{GateDecision, GateRequest, GateVote};
use atlas_link::handshake::{HandshakeMessage, ProtocolVersion};
use atlas_link::identity::Ed25519Verifier;
use atlas_link::session::{ModuleConfig, ModuleHandshake};
use atlas_link::ulid::UlidGenerator;

use atlas_core::config::ConfigValue;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_atlas-cli")
}

fn temp_dir(tag: &str) -> PathBuf {
    // 测试目录放在工作区 target/ 下，避免受系统临时目录权限/沙箱影响。
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-cli-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn init_creates_layout_and_default_files() {
    let dir = temp_dir("init");
    let out = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .expect("run atlas-cli init");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.join("config.yml").is_file());
    assert!(dir.join("permission.yml").is_file());
    assert!(dir.join(".atlas").join("node.yml").is_file());
    assert!(dir.join("plugins").is_dir());
    assert!(dir.join("logs").is_dir());
    // 新增：Minecraft 服务端目录 + 默认 working_directory: server；初始化输出包含 server/。
    assert!(dir.join("server").is_dir());
    let init_out = String::from_utf8_lossy(&out.stdout);
    assert!(
        init_out.contains("server:") && init_out.contains("server"),
        "stdout={init_out}"
    );
    let cfg = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(cfg.contains("handler: vanilla"));
    assert!(cfg.contains("working_directory: server"), "{cfg}");
    assert!(
        cfg.contains("java -Xmx2G -jar server.jar nogui"),
        "config 示例启动命令缺失：{cfg}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_starts_server_and_emits_events() {
    let dir = temp_dir("run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nserver_start_command: echo hello-atlas\n",
    )
    .unwrap();

    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .output()
        .expect("run atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("hello-atlas"), "stdout={stdout}");
    assert!(stdout.contains("mcdr.general_info"), "stdout={stdout}");
    assert!(stdout.contains("mcdr.server_start"), "stdout={stdout}");

    // 缺失的默认键在加载时补齐并写回。
    let cfg = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(cfg.contains("plugin_directories"), "cfg={cfg}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_without_server_start_command_fails_cleanly() {
    let dir = temp_dir("nostart");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .output()
        .expect("run atlas-cli run");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("server_start_command"), "stderr={stderr}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn version_flag_prints_version() {
    let out = Command::new(bin()).arg("--version").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("atlas-cli "), "stdout={stdout}");
}

// ---------------------------------------------------------------------------
// `run --link`：mock 模块（真实 ModuleHandshake + 帧编解码 + Ed25519 验签）与 node gate 桥接。
// CLI 使用 .atlas/keys/node.key 的 Ed25519 身份；mock 以真实 Ed25519Verifier 验签。
// ---------------------------------------------------------------------------

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[derive(Default)]
struct CliMockState {
    allow_gates: bool,
    gate_events: Vec<String>,
    event_types: Vec<String>,
    /// 收到的完整事件信封（`node.error@v1` 等载荷校验用）。
    envelopes: Vec<EventEnvelope>,
    registers: usize,
    sessions: usize,
    /// 会话建立后向节点下发的受控动作/查询（事件类型, 载荷）；只发一次。
    inject_events: Vec<(String, Cbor)>,
    /// 已下发的事件 `(类型, 事件 ID)`（供 `related_event_id` 断言）。
    injected: Vec<(String, String)>,
    /// 收到的批次帧数量（日志批量上报）。
    batches: usize,
    /// 收到的心跳帧状态载荷（解码后的 CBOR；空心跳不记录）。
    heartbeats: Vec<Cbor>,
}

struct CliMock {
    addr: String,
    state: Arc<Mutex<CliMockState>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl CliMock {
    fn finish(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn write_frame(stream: &mut TcpStream, frame: &Frame) {
    let _ = stream.write_all(&frame.encode().unwrap());
    let _ = stream.flush();
}

fn spawn_cli_mock(allow_gates: bool) -> CliMock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(true).unwrap();
    let state = Arc::new(Mutex::new(CliMockState {
        allow_gates,
        ..CliMockState::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let state_thread = Arc::clone(&state);
    let stop_thread = Arc::clone(&stop);
    let join = thread::spawn(move || {
        let config = ModuleConfig {
            supported_versions: vec![ProtocolVersion::new(1, 0)],
            supported_capabilities: vec![
                "console.command@1".to_owned(),
                "console.server@1".to_owned(),
                "console.reload@1".to_owned(),
                "event.report@1".to_owned(),
                "event.bridge@1".to_owned(),
                "player.observe@1".to_owned(),
                "gate.request@1".to_owned(),
                "query.answer@1".to_owned(),
                "log.report@1".to_owned(),
            ],
            known_hosts: vec!["host-a".to_owned()],
            session_ttl_secs: 86_400,
            ts_window_secs: 300,
        };
        let mut module = ModuleHandshake::new(config);
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    handle_cli_connection(stream, &mut module, &state_thread, &stop_thread)
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    CliMock {
        addr,
        state,
        stop,
        join: Some(join),
    }
}

fn handle_cli_connection(
    mut stream: TcpStream,
    module: &mut ModuleHandshake,
    state: &Arc<Mutex<CliMockState>>,
    stop: &Arc<AtomicBool>,
) {
    stream.set_nonblocking(false).unwrap();
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 8192];
    let mut inject_ulid = UlidGenerator::new();
    while !stop.load(Ordering::SeqCst) {
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let frames = match decoder.push(&buf[..n]) {
                    Ok(frames) => frames,
                    Err(_) => return,
                };
                for frame in frames {
                    match frame.kind {
                        types::REGISTER => {
                            if let Ok(HandshakeMessage::Register(register)) =
                                HandshakeMessage::from_frame(&frame)
                            {
                                let _ = module.handle_frame(frame, &Ed25519Verifier, now_secs());
                                module.approve(&register.node_id);
                                state.lock().unwrap().registers += 1;
                            }
                        }
                        types::HELLO | types::SIGNED | types::SESSION_RESUME => {
                            if let Ok(replies) =
                                module.handle_frame(frame, &Ed25519Verifier, now_secs())
                            {
                                let mut established_now = false;
                                for reply in &replies {
                                    if reply.kind == types::SESSION_OK {
                                        state.lock().unwrap().sessions += 1;
                                        established_now = true;
                                    }
                                    write_frame(&mut stream, reply);
                                }
                                // 仅在会话真正建立（收到 SESSION_OK）后按需下发受控动作/查询事件
                                // （模块 → 节点）。
                                let inject = if established_now {
                                    std::mem::take(&mut state.lock().unwrap().inject_events)
                                } else {
                                    Vec::new()
                                };
                                for (event_type, payload) in inject {
                                    let event_id =
                                        inject_ulid.generate((now_secs() * 1000) as u64).encode();
                                    let idempotency_key = format!("module:{event_type}:{event_id}");
                                    if let Ok(envelope) = EventEnvelope::new(
                                        event_id.clone(),
                                        idempotency_key,
                                        event_type.clone(),
                                        EventSource {
                                            host_id: Some("host-a".to_owned()),
                                            node_id: None,
                                            component: Some("module".to_owned()),
                                        },
                                        now_secs(),
                                        "info",
                                        "P0",
                                        payload,
                                    ) {
                                        if let Ok(frame) = envelope.to_frame() {
                                            write_frame(&mut stream, &frame);
                                            state
                                                .lock()
                                                .unwrap()
                                                .injected
                                                .push((event_type, event_id));
                                        }
                                    }
                                }
                            }
                        }
                        types::HEARTBEAT => {
                            if !frame.payload.is_empty() {
                                if let Ok(value) = Cbor::decode(&frame.payload) {
                                    state.lock().unwrap().heartbeats.push(value);
                                }
                            }
                            write_frame(
                                &mut stream,
                                &Frame::new(types::HEARTBEAT, Vec::new()).unwrap(),
                            );
                        }
                        types::BATCH => {
                            if let Ok(batch) = Batch::from_frame(&frame) {
                                state.lock().unwrap().batches += 1;
                                for message in batch.messages {
                                    if message.kind != types::EVENT {
                                        continue;
                                    }
                                    let Ok(inner) =
                                        Frame::new(types::EVENT, message.payload.clone())
                                    else {
                                        continue;
                                    };
                                    let Ok(envelope) = EventEnvelope::from_frame(&inner) else {
                                        continue;
                                    };
                                    {
                                        let mut s = state.lock().unwrap();
                                        s.event_types.push(envelope.event_type.clone());
                                        s.envelopes.push(envelope.clone());
                                    }
                                    if let Ok(ack) = (EventAck {
                                        event_id: envelope.event_id,
                                    })
                                    .to_frame()
                                    {
                                        write_frame(&mut stream, &ack);
                                    }
                                }
                            }
                        }
                        types::EVENT => {
                            if let Ok(envelope) = EventEnvelope::from_frame(&frame) {
                                {
                                    let mut s = state.lock().unwrap();
                                    s.event_types.push(envelope.event_type.clone());
                                    s.envelopes.push(envelope.clone());
                                }
                                if let Ok(ack) = (EventAck {
                                    event_id: envelope.event_id,
                                })
                                .to_frame()
                                {
                                    write_frame(&mut stream, &ack);
                                }
                            }
                        }
                        types::GATE_REQUEST => {
                            if let Ok(request) = GateRequest::from_frame(&frame) {
                                let allow = {
                                    let mut s = state.lock().unwrap();
                                    s.gate_events.push(request.event.clone());
                                    s.allow_gates
                                };
                                let decision = GateDecision::aggregate(
                                    request.gate_id,
                                    vec![GateVote {
                                        decider: "cli-mock-module".to_owned(),
                                        allow,
                                        reason: None,
                                    }],
                                )
                                .unwrap();
                                write_frame(&mut stream, &decision.to_frame().unwrap());
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue
            }
            Err(_) => return,
        }
    }
}

fn init_temp(tag: &str, config: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(dir.join("config.yml"), config).unwrap();
    dir
}

#[test]
fn run_with_link_uses_module_gate_decision() {
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let dir = init_temp(
        "link-allow",
        "handler: vanilla\nserver_start_command: echo linked-server-ok\n",
    );
    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .output()
        .expect("run atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();

    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("linked-server-ok"), "stdout={stdout}");
    assert!(stdout.contains("mcdr.server_start"), "stdout={stdout}");
    assert!(stdout.contains("服务端已启动"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("[link] generated node key"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("[link] node public key:"),
        "stderr={stderr}"
    );
    let key_path = dir.join(".atlas").join("keys").join("node.key");
    assert!(
        key_path.is_file(),
        "node key should be generated on first run"
    );
    let key_text = fs::read_to_string(&key_path).unwrap();
    assert!(
        key_text.contains("atlas-node-key-v1"),
        "key_text={key_text}"
    );
    assert!(
        stderr.contains("[gate] mcdr.server_start_pre -> allow (source=module"),
        "stderr={stderr}"
    );
    // 服务端自然退出后节点退出前还会询问 mcdr.mcdr_stop。
    assert!(
        stderr.contains("[gate] mcdr.mcdr_stop -> allow (source=module"),
        "stderr={stderr}"
    );
    let s = state.lock().unwrap();
    assert_eq!(
        s.gate_events,
        vec![
            "mcdr.server_start_pre".to_owned(),
            "mcdr.mcdr_stop".to_owned()
        ]
    );
    assert!(s.registers >= 1, "registers={}", s.registers);
    assert!(s.sessions >= 1, "sessions={}", s.sessions);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_denied_gate_blocks_server_start() {
    let mock = spawn_cli_mock(false);
    let state = Arc::clone(&mock.state);
    let dir = init_temp(
        "link-deny",
        "handler: vanilla\nserver_start_command: echo denied-server-should-not-run\n",
    );
    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .output()
        .expect("run atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();

    assert!(!out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        !stdout.contains("denied-server-should-not-run"),
        "server must not start; stdout={stdout}"
    );
    assert!(
        stderr.contains("[gate] mcdr.server_start_pre -> deny (source=module"),
        "stderr={stderr}"
    );
    // 控制循环输出启动被拒绝的明确提示；服务端未被拉起。
    assert!(stdout.contains("启动被拒绝"), "stdout={stdout}");
    assert!(stdout.contains("mcdr.server_start_pre"), "stdout={stdout}");
    let s = state.lock().unwrap();
    assert_eq!(s.gate_events, vec!["mcdr.server_start_pre".to_owned()]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_unreachable_module_falls_back_to_local_decision() {
    let dir = init_temp(
        "link-down",
        "handler: vanilla\nserver_start_command: echo offline-fallback-ok\n",
    );
    // 取一个当前空闲端口并立即释放，模拟模块不可达。
    let addr = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    };
    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args(["--link", &addr, "--node-id", "node-1"])
        .output()
        .expect("run atlas-cli run --link (unreachable)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("offline-fallback-ok"), "stdout={stdout}");
    assert!(
        stderr.contains("[gate] mcdr.server_start_pre -> allow (source=local_fallback"),
        "stderr={stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_reuses_existing_node_key() {
    let mock = spawn_cli_mock(true);
    let dir = init_temp(
        "link-key",
        "handler: vanilla\nserver_start_command: echo key-reuse-ok\n",
    );
    let run_once = || {
        Command::new(bin())
            .args(["run", "--dir"])
            .arg(&dir)
            .args([
                "--link",
                &mock.addr,
                "--node-id",
                "node-1",
                "--host-id",
                "host-a",
            ])
            .output()
            .expect("run atlas-cli run --link")
    };
    let first = run_once();
    assert!(
        first.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );
    let key_path = dir.join(".atlas").join("keys").join("node.key");
    let first_key = fs::read_to_string(&key_path).unwrap();
    assert!(first_key.contains("atlas-node-key-v1"));

    let second = run_once();
    let second_stderr = String::from_utf8_lossy(&second.stderr);
    let second_stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        second.status.success(),
        "stdout={second_stdout}\nstderr={second_stderr}"
    );
    assert_eq!(
        fs::read_to_string(&key_path).unwrap(),
        first_key,
        "existing node key must be reused, not regenerated"
    );
    assert!(
        second_stderr.contains("[link] node key:"),
        "stderr={second_stderr}"
    );
    assert!(
        !second_stderr.contains("generated node key"),
        "stderr={second_stderr}"
    );
    mock.finish();
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// `atlas-cli cmd`：执行 `!!atlas` / `!!help` 内置命令。
// ---------------------------------------------------------------------------

fn run_cmd(dir: &PathBuf, extra: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(["cmd", "--dir"])
        .arg(dir)
        .args(extra)
        .output()
        .expect("run atlas-cli cmd")
}

fn init_dir(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    dir
}

#[test]
fn cmd_status_help_and_reload() {
    let dir = init_dir("cmd-status");

    let out = run_cmd(&dir, &["!!atlas", "status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("Atlas-MCDR 版本"), "stdout={stdout}");
    assert!(stdout.contains("handler：vanilla"), "stdout={stdout}");
    assert!(stdout.contains("default_level=user"), "stdout={stdout}");
    assert!(stdout.contains("(owner) config："), "stdout={stdout}");

    let out = run_cmd(&dir, &["!!atlas"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("reload (r)"), "stdout={stdout}");

    let out = run_cmd(&dir, &["!!help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("可用命令"), "stdout={stdout}");

    // 改盘上配置后 reload config，再由 status 反映新 handler。
    fs::write(
        dir.join("config.yml"),
        "handler: paper\nserver_start_command: echo hi\n",
    )
    .unwrap();
    let out = run_cmd(&dir, &["!!atlas", "reload", "config"]);
    assert!(
        out.status.success(),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = run_cmd(&dir, &["!!atlas", "status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("handler：paper"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cmd_permission_changes_persist_across_runs() {
    let dir = init_dir("cmd-perm");

    let out = run_cmd(&dir, &["!!atlas", "permission", "set", "Steve", "admin"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("admin (3)"), "stdout={stdout}");
    let on_disk = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(on_disk.contains("- Steve"), "disk={on_disk}");

    // 权限变更跨进程生效。
    let out = run_cmd(&dir, &["!!atlas", "perm", "q", "Steve"]);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Steve 的权限等级为 admin (3)"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    // 普通玩家：管理命令被拒绝（ok=false → 退出码 1）；裸 !!atlas 显示版本。
    let out = run_cmd(&dir, &["--as-player", "Bob", "!!atlas", "status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("权限不足"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = run_cmd(&dir, &["--as-player", "Bob", "!!atlas"]);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("至少需要 admin"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    // 被授予 admin 的玩家可执行管理命令。
    let out = run_cmd(&dir, &["--as-player", "Steve", "!!atlas", "status"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(!stdout.contains("(owner)"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cmd_reports_unavailable_subcommands_and_rejects_non_builtin() {
    let dir = init_dir("cmd-misc");

    // 非内置命令 → 退出码 2。
    let out = run_cmd(&dir, &["say", "hi"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("不是可执行命令"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 空命令文本 → 退出码 2。
    let out = run_cmd(&dir, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("缺少命令文本"));

    // 插件命令已接入：空插件目录下 `plugin list` 正常返回（退出码 0）。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "list"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("没有已安装的插件"), "stdout={stdout}");
    assert!(
        stdout.contains("[MCDR] 已加载 0 个 / 已安装 0 个"),
        "stdout={stdout}"
    );

    // 尚未接入的子命令：退出码 1，但输出明确提示（不静默失败）。
    let out = run_cmd(&dir, &["!!atlas", "preference", "list"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("尚未接入"), "stdout={stdout}");

    // 服务端控制命令需要控制循环：`atlas-cli cmd` 说明原因并退出 1。
    let out = run_cmd(&dir, &["!!atlas", "server", "start"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("控制循环"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 未知子命令：退出码 1。
    let out = run_cmd(&dir, &["!!atlas", "frobnicate"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("未知子命令或参数"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    // 参数错误：无效等级。
    let out = run_cmd(
        &dir,
        &["!!atlas", "permission", "set", "Steve", "superuser"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("参数 `level` 无效"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// `atlas-cli run` 控制循环：stdin 控制台输入、转发服务端、`!!atlas server ...` 真正执行。
// ---------------------------------------------------------------------------

/// 假服务端：启动后打印一行；读完每行 stdin 后回显；读到 `stop` 或 EOF 时退出。
/// 返回 `server_start_command` 的命令串（Windows 用 PowerShell 脚本文件；Unix 用 sh 读循环）。
#[cfg(windows)]
fn write_fake_server(dir: &PathBuf) -> String {
    let path = dir.join("fake_server.ps1");
    let script = "$utf8 = New-Object -TypeName System.Text.UTF8Encoding -ArgumentList $false\n\
[Console]::InputEncoding = $utf8\n\
[Console]::OutputEncoding = $utf8\n\
Write-Output '[12:00:00] [Server thread/INFO]: Fake server started'\n\
while ($true) {\n\
    $line = [Console]::In.ReadLine()\n\
    if ($line -eq $null) { break }\n\
    if ($line -eq 'stop') { Write-Output '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0 }\n\
    if ($line.StartsWith('println ')) { Write-Output ('[12:00:00] [Server thread/INFO]: ' + $line.Substring(8)); continue }\n\
    Write-Output ('[12:00:00] [Server thread/INFO]: echo ' + $line)\n\
}\n";
    fs::write(&path, script).unwrap();
    format!(
        "powershell -NoProfile -ExecutionPolicy Bypass -File {}",
        path.display()
    )
}

#[cfg(not(windows))]
fn write_fake_server(dir: &PathBuf) -> String {
    let path = dir.join("fake_server.sh");
    let script = "echo '[12:00:00] [Server thread/INFO]: Fake server started'\n\
while IFS= read -r line; do\n\
  if [ \"$line\" = \"stop\" ]; then echo '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0; fi\n\
  if [ \"${line#println }\" != \"$line\" ]; then echo \"[12:00:00] [Server thread/INFO]: ${line#println }\"; continue; fi\n\
  echo \"[12:00:00] [Server thread/INFO]: echo $line\"\n\
done\n\
exit 0\n";
    fs::write(&path, script).unwrap();
    format!("sh {}", path.display())
}

/// 启动 `atlas-cli run --dir DIR`，把 `stdin_text` 写入其 stdin 后关闭，等待退出并收集输出。
fn spawn_run_with_stdin(dir: &PathBuf, stdin_text: &str) -> std::process::Output {
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    {
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin.write_all(stdin_text.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    child.wait_with_output().expect("wait atlas-cli run")
}

fn init_with_fake_server(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!("handler: vanilla\nserver_start_command: {command}\nserver_stop_command: stop\n"),
    )
    .unwrap();
    dir
}

#[test]
fn run_console_forwards_input_and_executes_server_control() {
    let dir = init_with_fake_server("console-control");
    let out = spawn_run_with_stdin(
        &dir,
        "hello world\n!!atlas server stop\n!!atlas server exit\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("服务端已启动"), "stdout={stdout}");
    // 控制台普通输入 → mcdr.user_info 事件；转发服务端后回显 → mcdr.general_info 事件。
    assert!(
        stdout.contains("mcdr.user_info | hello world"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("mcdr.general_info | echo hello world"),
        "stdout={stdout}"
    );
    // server stop 真正停止服务端（节点继续运行），随后 server exit 退出。
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    assert!(!stdout.contains("仍在运行"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_console_builtin_commands_and_unknown_command() {
    let dir = init_with_fake_server("console-builtin");
    let out = spawn_run_with_stdin(
        &dir,
        "!!help\n!!atlas status\n!!foo bar\n!!atlas server stop\n!!atlas server exit\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("可用命令"), "stdout={stdout}");
    assert!(stdout.contains("Atlas-MCDR 版本"), "stdout={stdout}");
    assert!(stdout.contains("(owner) config："), "stdout={stdout}");
    // 未知 `!!` 命令明确提示，且不转发给服务端（假服务端会回显 `echo !!foo bar`）。
    assert!(stdout.contains("未知命令：!!foo bar"), "stdout={stdout}");
    assert!(!stdout.contains("echo !!foo"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_game_chat_command_replies_via_tell() {
    let dir = init_with_fake_server("console-chat");
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    // 借控制台输入触发假服务端打印一条玩家聊天：`<Alice> !!atlas`。
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin.write_all(b"println <Alice> !!atlas\n").unwrap();
        stdin.flush().unwrap();
    }
    // 等服务端启动、聊天行被解析、游戏内命令执行并经 `tell` 回复（假服务端回显该行）。
    thread::sleep(Duration::from_millis(2_500));
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin
            .write_all(b"!!atlas server stop\n!!atlas server exit\n")
            .unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    // 玩家（默认 user）裸 !!atlas → 版本回复；经 tell 发回玩家，假服务端回显 tell 行。
    assert!(stdout.contains("echo tell Alice [MCDR]"), "stdout={stdout}");
    assert!(stdout.contains("至少需要 admin"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_natural_server_exit_propagates_nonzero_code_without_link() {
    let dir = temp_dir("run-code3");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let command = if cfg!(windows) {
        "cmd /C exit 3"
    } else {
        "sh -c \"exit 3\""
    };
    fs::write(
        dir.join("config.yml"),
        format!("handler: vanilla\nserver_start_command: {command}\n"),
    )
    .unwrap();
    let out = spawn_run_with_stdin(&dir, "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("服务端已退出"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 3"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// `atlas-cli plugin pack` / `plugin validate`：`.atlas` 单文件打包与校验。
// ---------------------------------------------------------------------------

#[test]
fn plugin_pack_and_validate_commands() {
    let dir = temp_dir("plugin-pack");
    let dev = dir.join("demo_plugin");
    fs::create_dir_all(&dev).unwrap();
    fs::write(
        dev.join("manifest.yml"),
        concat!(
            "id: demo_plugin\n",
            "version: 1.2.3\n",
            "entry: plugin.wasm\n",
            "permissions:\n",
            "  - event.listen\n",
            "  - command.register\n",
            "dependencies:\n",
            "  - \"base@^1.0.0\"\n",
        ),
    )
    .unwrap();
    fs::write(dev.join("plugin.wasm"), b"\0asm\x01\0\0\0fake-component").unwrap();

    // 默认输出：`<source-dir>.atlas`。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "pack"])
        .arg(&dev)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("packed:") && stdout.contains("demo_plugin"),
        "stdout={stdout}"
    );
    let default_atlas = dir.join("demo_plugin.atlas");
    assert!(default_atlas.is_file());
    let bytes = fs::read(&default_atlas).unwrap();
    assert_eq!(&bytes[..8], b"ATLASP01");

    // 显式 --output。
    let explicit = dir.join("out").join("demo.atlas");
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "pack"])
        .arg(&dev)
        .args(["--output"])
        .arg(&explicit)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(explicit.is_file());

    // 校验 `.atlas` 包：打印 manifest 摘要。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&explicit)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("valid:"), "stdout={stdout}");
    assert!(stdout.contains("demo_plugin"), "stdout={stdout}");
    assert!(stdout.contains("1.2.3"), "stdout={stdout}");
    assert!(stdout.contains("event.listen"), "stdout={stdout}");
    assert!(stdout.contains("base@^1.0.0"), "stdout={stdout}");

    // 校验开发形态目录：与 `.atlas` 同一套校验。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&dev)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("entry=plugin.wasm"), "stdout={stdout}");

    // 非法包 / 非法 manifest：退出码 1 且给出明确错误。
    let bad = dir.join("bad.atlas");
    fs::write(&bad, b"not an atlas package").unwrap();
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&bad)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("atlas-cli plugin validate"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bad_dev = dir.join("bad_dev");
    fs::create_dir_all(&bad_dev).unwrap();
    fs::write(
        bad_dev.join("manifest.yml"),
        "id: Bad\nversion: 1.0.0\nentry: plugin.wasm\n",
    )
    .unwrap();
    fs::write(bad_dev.join("plugin.wasm"), b"x").unwrap();
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&bad_dev)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("manifest"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 缺少参数：退出码 2。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "pack"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = Command::new(bin()).args(["plugin"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let _ = fs::remove_dir_all(&dir);
}

/// 最小可执行 WASM 插件：`atlas_on_event` 立即返回 0（原型 ABI v1）。
fn minimal_plugin_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module (func (export "atlas_on_event") (param i64 i64) (result i32) i32.const 0))"#,
    )
    .expect("valid WAT")
}

/// 写日志的 WASM 插件：`atlas_on_load` 写 info `boot-ok`；`atlas_on_event` 写 warn `evt-ok`。
fn logging_plugin_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot-ok")
  (data (i32.const 8) "evt-ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 0
    i32.const 7
    call $log
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 1
    i32.const 8
    i32.const 6
    call $log
    drop
    i32.const 0))"#,
    )
    .expect("valid WAT")
}

/// 在 `dir/plugins/<id>/` 写一个开发形态插件（wasmtime 执行器会真正实例化 `plugin.wasm`）。
fn write_dev_plugin(dir: &PathBuf, id: &str, version: &str, deps: &[&str], payload: &[u8]) {
    write_dev_plugin_with_permissions(
        dir,
        id,
        version,
        deps,
        &[
            "event.listen",
            "command.register",
            "config.read",
            "config.write",
            "permission.read",
        ],
        payload,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_dev_plugin_with_permissions(
    dir: &PathBuf,
    id: &str,
    version: &str,
    deps: &[&str],
    permissions: &[&str],
    payload: &[u8],
) {
    let plugin_dir = dir.join("plugins").join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    let mut yaml = format!("id: {id}\nversion: {version}\nentry: plugin.wasm\n");
    if permissions.is_empty() {
        yaml.push_str("permissions: []\n");
    } else {
        yaml.push_str("permissions:\n");
        for permission in permissions {
            yaml.push_str(&format!("  - {permission}\n"));
        }
    }
    if deps.is_empty() {
        yaml.push_str("dependencies: []\n");
    } else {
        yaml.push_str("dependencies:\n");
        for dep in deps {
            yaml.push_str(&format!("  - \"{dep}\"\n"));
        }
    }
    fs::write(plugin_dir.join("manifest.yml"), yaml).unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), payload).unwrap();
}

#[test]
fn plugin_lifecycle_commands_via_cmd_and_run() {
    let dir = init_dir("plugin-life");
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &minimal_plugin_wasm());

    // list：发现插件；每次 `cmd` 都是新进程，故为未加载状态。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "list"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("demo (1.0.0) [未加载]"), "stdout={stdout}");
    assert!(stdout.contains("文件：demo"), "stdout={stdout}");

    // info：manifest 详情。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "info", "demo"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("插件 ID：demo"), "stdout={stdout}");
    assert!(stdout.contains("版本：1.0.0"), "stdout={stdout}");
    assert!(stdout.contains("状态：未加载"), "stdout={stdout}");

    // reloadall：校验并登记全部未禁用插件（占位执行器不执行 WASM）。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("插件同步完成"), "stdout={stdout}");

    // disable：文件改名 `.disabled`；list 显示已禁用。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "disable", "demo"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("已禁用插件 `demo`"), "stdout={stdout}");
    assert!(dir.join("plugins").join("demo.disabled").is_dir());
    assert!(!dir.join("plugins").join("demo").exists());
    let out = run_cmd(&dir, &["!!atlas", "plugin", "list"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("demo (1.0.0) [已禁用]"), "stdout={stdout}");

    // enable：改名回启用并加载。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "enable", "demo.disabled"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(
        stdout.contains("已启用并加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(dir.join("plugins").join("demo").is_dir());
    let _ = fs::remove_dir_all(&dir);

    // `run`：启动时加载插件；控制台 `status`/`plugin list`/`plugin reload` 走插件宿主。
    let run_dir = temp_dir("plugin-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&run_dir, "demo", "1.0.0", &[], &minimal_plugin_wasm());
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let out = spawn_run_with_stdin(
        &run_dir,
        "!!atlas status\n!!atlas plugin list\n!!atlas plugin reload demo\n!!atlas server stop\n!!atlas server exit\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("已加载插件：1（已安装 1）"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("demo (1.0.0) [已加载]"), "stdout={stdout}");
    assert!(
        stdout.contains("已重载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn plugin_host_receives_bus_events_during_run() {
    let dir = init_dir("plugin-events");
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &minimal_plugin_wasm());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 等待假服务端启动并输出日志，让内置事件经总线转发给已加载插件。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all(
            "!!atlas plugin info demo\n!!atlas server stop\n!!atlas server exit\n".as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    // 事件经事件总线转发给插件：`mcdr.server_start` + 假服务端输出产生的 general_info 至少各一次。
    let delivered: usize = stdout
        .lines()
        .find_map(|line| line.split("已分发事件：").nth(1))
        .and_then(|rest| rest.trim().parse().ok())
        .unwrap_or_else(|| panic!("缺少已分发事件行：{stdout}"));
    assert!(delivered >= 2, "delivered={delivered}\nstdout={stdout}");
    assert!(stdout.contains("mcdr.server_start"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

/// 命令插件：`atlas_on_load` 注册 `ping`（level 0）与 `adm`（level 3）；`atlas_on_command` 回复 `cmd-ok`。
fn command_plugin_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "ping")
  (data (i32.const 8) "reply pong")
  (data (i32.const 24) "adm")
  (data (i32.const 32) "admin command")
  (data (i32.const 48) "cmd-ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 10
    i32.const 0
    call $register
    drop
    i32.const 24
    i32.const 3
    i32.const 32
    i32.const 13
    i32.const 3
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 48
    i32.const 6
    call $reply
    drop
    i32.const 0))"#,
    )
    .expect("valid WAT")
}

/// 配置插件：`atlas_on_load` 读写本插件配置（`config/cfg/config.yml`），以日志回显结果。
fn config_plugin_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_set" (func $config_set (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot")
  (data (i32.const 8) "yes")
  (data (i32.const 16) "nested.host")
  (data (i32.const 32) "example.org")
  (data (i32.const 48) "missing")
  (data (i32.const 60) "bad..key")
  (data (i32.const 72) "missing-ok")
  (data (i32.const 88) "short-ok")
  (data (i32.const 100) "badkey-ok")
  (data (i32.const 112) "set-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 3
    call $config_set
    i32.const 0
    i32.const 112
    i32.const 6
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 16
    call $config_get
    i32.const 3
    i32.const 128
    i32.const 3
    call $log_if_eq
    i32.const 16
    i32.const 11
    i32.const 32
    i32.const 11
    call $config_set
    drop
    i32.const 16
    i32.const 11
    i32.const 160
    i32.const 32
    call $config_get
    i32.const 11
    i32.const 160
    i32.const 11
    call $log_if_eq
    i32.const 48
    i32.const 7
    i32.const 128
    i32.const 16
    call $config_get
    i32.const -1
    i32.const 72
    i32.const 10
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 1
    call $config_get
    i32.const 3
    i32.const 88
    i32.const 8
    call $log_if_eq
    i32.const 60
    i32.const 8
    i32.const 8
    i32.const 3
    call $config_set
    i32.const -2
    i32.const 100
    i32.const 9
    call $log_if_eq
    i32.const 0))"#,
    )
    .expect("valid WAT")
}

/// 权限查询命令插件：`atlas_on_command` 查询 Alice 的等级：admin(3) 回复 `admin-yes`，否则 `guest-yes`。
fn permission_command_plugin_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
  (import "atlas" "permission_level" (func $permission_level (param i32 i32) (result i32)))
  (import "atlas" "register_command" (func $register_command (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "who")
  (data (i32.const 8) "whoami")
  (data (i32.const 16) "Alice")
  (data (i32.const 24) "admin-yes")
  (data (i32.const 36) "guest-yes")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 3
    i32.const 8
    i32.const 6
    i32.const 0
    call $register_command
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 16
    i32.const 5
    call $permission_level
    i32.const 3
    i32.eq
    if
      i32.const 24
      i32.const 9
      call $reply
      drop
    else
      i32.const 36
      i32.const 9
      call $reply
      drop
    end
    i32.const 0))"#,
    )
    .expect("valid WAT")
}

/// 载荷为 `none`（`mcdr.server_start` 等无载荷事件）时 trap 的插件。
fn trap_on_none_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (func (export "atlas_on_event") (param $name i64) (param $payload i64) (result i32)
    local.get $payload
    call $handle_len
    i32.const 4
    i32.eq
    if
      unreachable
    end
    i32.const 0))"#,
    )
    .expect("valid WAT")
}

#[test]
fn plugin_event_failure_is_reported_and_queryable_in_run() {
    let dir = init_dir("plugin-fail");
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &trap_on_none_wasm());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 启动事件 `mcdr.mcdr_start` 与 `mcdr.server_start`（载荷 none）会触发插件 trap（失败记录 2）；
    // 之后假服务端日志的 general_info 事件成功，使连续失败清零。等待这些事件完成后再查询与停止。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all(
            "!!atlas plugin info demo\n!!atlas server stop\n!!atlas server exit\n".as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 事件失败被主循环增量打印（`[plugin]`），含 trap 类型。
    assert!(
        stdout.contains("[plugin] 插件 `demo` [event] 事件 `mcdr.server_start`"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("trap"), "stdout={stdout}");
    assert!(stdout.contains("Unreachable"), "stdout={stdout}");
    // `plugin info` 可查询失败记录/最近错误/连续失败（成功回调后清零，插件保持已加载）。
    assert!(stdout.contains("状态：已加载"), "stdout={stdout}");
    // 生命周期 `mcdr.mcdr_start` + `mcdr.server_start` 各触发一次 trap → 失败记录 2。
    assert!(stdout.contains("失败记录：2"), "stdout={stdout}");
    assert!(stdout.contains("最近错误：[event]"), "stdout={stdout}");
    assert!(stdout.contains("连续失败：0"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plugin_sign_validate_and_signature_policy() {
    let dir = init_dir("plugin-sign");
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &minimal_plugin_wasm());
    let key_path = dir.join("signing.key");
    fs::write(
        &key_path,
        format!("atlas-node-key-v1\n{}\n", "33".repeat(32)),
    )
    .unwrap();
    let signed_atlas = dir.join("signed.atlas");

    // 签发：输出 public_key 与信任根条目；产物为 ATLASP02。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "sign"])
        .arg(dir.join("plugins").join("demo"))
        .args(["--key"])
        .arg(&key_path)
        .args(["--output"])
        .arg(&signed_atlas)
        .args(["--expires-at", "0"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("signed:"), "stdout={stdout}");
    let public_key = stdout
        .lines()
        .find_map(|line| line.strip_prefix("public_key: "))
        .expect("public_key line")
        .trim()
        .to_owned();
    assert_eq!(public_key.len(), 64, "public_key={public_key}");
    assert!(
        stdout.contains(&format!("trust entry: trusted {public_key}")),
        "stdout={stdout}"
    );
    assert_eq!(&fs::read(&signed_atlas).unwrap()[..8], b"ATLASP02");

    // 信任根文件。
    let trust_path = dir.join("trust.txt");
    fs::write(&trust_path, format!("# test trust\ntrusted {public_key}\n")).unwrap();

    // validate：受信任 + enforce → 通过。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&signed_atlas)
        .args(["--trust"])
        .arg(&trust_path)
        .args(["--policy", "enforce"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("valid:"), "stdout={stdout}");
    assert!(stdout.contains("signature: trusted"), "stdout={stdout}");
    assert!(stdout.contains("[policy=enforce]"), "stdout={stdout}");
    assert!(!stdout.contains("signature warning"), "stdout={stdout}");

    // enforce 但不受信任 → 失败。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&signed_atlas)
        .args(["--policy", "enforce"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("签名校验未通过") && stderr.contains("不受信任"),
        "stderr={stderr}"
    );

    // 未签名开发目录 + enforce → 失败（未签名）。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(dir.join("plugins").join("demo"))
        .args(["--trust"])
        .arg(&trust_path)
        .args(["--policy", "enforce"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("签名校验未通过") && stderr.contains("未签名"),
        "stderr={stderr}"
    );

    // 默认策略 warn：未签名目录通过但告警。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(dir.join("plugins").join("demo"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("signature: unsigned"), "stdout={stdout}");
    assert!(stdout.contains("signature warning:"), "stdout={stdout}");
    assert!(stdout.contains("未签名"), "stdout={stdout}");

    // off：不校验、无告警。
    let out = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&signed_atlas)
        .args(["--policy", "off"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(!stdout.contains("signature warning"), "stdout={stdout}");

    // cmd：受信任签名 + enforce → 加载成功且无告警。
    let signed_dir = temp_dir("plugin-sign-cmd");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&signed_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::copy(&signed_atlas, signed_dir.join("plugins").join("demo.atlas")).unwrap();
    let out = Command::new(bin())
        .args(["cmd", "--dir"])
        .arg(&signed_dir)
        .args(["--signature-policy", "enforce", "--trust"])
        .arg(&trust_path)
        .args(["!!atlas", "plugin", "reloadall"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("警告"), "stdout={stdout}");

    // cmd：未签名插件 + enforce → 退出 1，明确提示未签名。
    let unsigned_dir = temp_dir("plugin-sign-unsigned");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&unsigned_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(
        &unsigned_dir,
        "unsigned",
        "1.0.0",
        &[],
        &minimal_plugin_wasm(),
    );
    let out = Command::new(bin())
        .args(["cmd", "--dir"])
        .arg(&unsigned_dir)
        .args(["--signature-policy", "enforce", "--trust"])
        .arg(&trust_path)
        .args(["!!atlas", "plugin", "reloadall"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("签名校验未通过") && stdout.contains("未签名"),
        "stdout={stdout}"
    );

    // cmd 默认 warn：未签名插件可加载但输出告警。
    let out = Command::new(bin())
        .args(["cmd", "--dir"])
        .arg(&unsigned_dir)
        .args(["!!atlas", "plugin", "reloadall"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(
        stdout.contains("警告：插件 `unsigned` 未签名（策略 warn，仍加载）"),
        "stdout={stdout}"
    );

    // run：受信任签名 + enforce → 启动加载成功、无告警。
    let run_dir = temp_dir("plugin-sign-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::copy(&signed_atlas, run_dir.join("plugins").join("demo.atlas")).unwrap();
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    // 显式 enforce + 信任根运行（默认 warn 下未签名插件才会告警）。
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .args(["--signature-policy", "enforce", "--trust"])
        .arg(&trust_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    {
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin
            .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
            .unwrap();
        stdin.flush().unwrap();
    }
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("警告：插件"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&signed_dir);
    let _ = fs::remove_dir_all(&unsigned_dir);
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn run_with_link_reports_plugin_failures_as_node_error_events() {
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-node-error");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &trap_on_none_wasm());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 启动事件 `mcdr.server_start`（载荷 none）触发插件 trap → 宿主记录失败 → 主循环经链路
    // 上报 `node.error@v1`；等待会话建立、事件入 outbox 并送达模块后停止。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("[plugin] 插件 `demo` [event]"),
        "stdout={stdout}"
    );
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );

    let s = state.lock().unwrap();
    assert_eq!(
        s.gate_events,
        vec![
            "mcdr.server_start_pre".to_owned(),
            "mcdr.server_stop".to_owned(),
            "mcdr.mcdr_stop".to_owned()
        ]
    );
    // 外发数据项只允许已定义子类：`node.error@v1`、`node.status@v1`、`log.entry@v1`、`node.result@v1`
    // 与 `gate.decided@v1`；内置 `mcdr.*` 总线事件不得作为节点外发事件上报（FR-XS-08 / 架构 §7.1）。
    assert!(
        s.event_types.iter().any(|t| t == "node.error@v1"),
        "event_types={:?}",
        s.event_types
    );
    assert!(
        s.event_types.iter().all(|t| matches!(
            t.as_str(),
            "node.error@v1"
                | "node.status@v1"
                | "node.result@v1"
                | "log.entry@v1"
                | "gate.decided@v1"
                | "perm.written@v1"
                | "perm.applied@v1"
                | "perm.load_failed@v1"
                | "query.answer@v1"
                | "node.resources@v1"
        )),
        "event_types={:?}",
        s.event_types
    );
    assert!(
        !s.event_types.iter().any(|t| t.starts_with("mcdr.")),
        "内置事件不应外发：{:?}",
        s.event_types
    );
    let error_envelopes: Vec<_> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.error@v1")
        .collect();
    // 生命周期 `mcdr.mcdr_start` 与 `mcdr.server_start` 都会触发 trap → 各自一条 node.error@v1。
    assert!(
        error_envelopes.iter().any(|envelope| {
            envelope
                .payload
                .get("summary")
                .and_then(|value| value.as_text())
                .unwrap_or("")
                .contains("mcdr.mcdr_start")
        }),
        "应包含 mcdr.mcdr_start 的失败上报"
    );
    let envelope = error_envelopes
        .iter()
        .copied()
        .find(|envelope| {
            envelope
                .payload
                .get("summary")
                .and_then(|value| value.as_text())
                .unwrap_or("")
                .contains("mcdr.server_start")
        })
        .expect("应为 mcdr.server_start 的 node.error@v1 事件信封");
    assert_eq!(envelope.droppability, "P0");
    assert_eq!(envelope.severity, "error");
    assert_eq!(envelope.source.node_id.as_deref(), Some("node-1"));
    assert_eq!(envelope.source.host_id.as_deref(), Some("host-a"));
    assert_eq!(envelope.source.component.as_deref(), Some("plugin:demo"));
    assert_eq!(envelope.event_id.len(), 26);
    assert!(
        envelope.idempotency_key.contains(&envelope.event_id),
        "idempotency_key={}",
        envelope.idempotency_key
    );
    assert!(envelope.ts_event > 0);
    assert!(envelope.ts_received.is_none());
    assert!(envelope.seq.is_none());
    let payload = &envelope.payload;
    assert_eq!(
        payload.get("error_code").and_then(|value| value.as_text()),
        Some("NP.node.plugin_event_failed")
    );
    let summary = payload
        .get("summary")
        .and_then(|value| value.as_text())
        .unwrap_or("");
    assert!(
        summary.contains("插件 `demo`") && summary.contains("mcdr.server_start"),
        "summary={summary}"
    );
    assert_eq!(
        payload.get("plugin_id").and_then(|value| value.as_text()),
        Some("demo")
    );
    assert_eq!(
        payload.get("stage").and_then(|value| value.as_text()),
        Some("event")
    );
    let detail = payload
        .get("detail")
        .and_then(|value| value.as_text())
        .unwrap_or("");
    assert!(
        detail.contains("trap") || detail.contains("Unreachable"),
        "detail={detail}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plugin_logs_are_printed_in_cmd_and_run() {
    // cmd：加载插件时 `atlas_on_load` 写的日志经 `[plugin:<id>]` 输出。
    let dir = init_dir("plugin-logs-cmd");
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &logging_plugin_wasm());
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(
        stdout.contains("已加载插件 `demo` (1.0.0)"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("[plugin:demo] boot-ok"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);

    // run：启动加载日志 + 每个事件的日志（warn 级别带 `:warn` 后缀）。
    let run_dir = temp_dir("plugin-logs-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&run_dir, "demo", "1.0.0", &[], &logging_plugin_wasm());
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all(
            "!!atlas plugin info demo\n!!atlas server stop\n!!atlas server exit\n".as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[plugin:demo] boot-ok"), "stdout={stdout}");
    assert!(
        stdout.contains("[plugin:demo:warn] evt-ok"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("状态：已加载"), "stdout={stdout}");
    assert!(stdout.contains("已分发事件："), "stdout={stdout}");
    assert!(!stdout.contains("已分发事件：0"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn plugin_commands_dispatch_and_help_in_run() {
    let run_dir = temp_dir("plugin-cmd-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&run_dir, "demo", "1.0.0", &[], &command_plugin_wasm());
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 控制台命令（console=owner=4）与游戏内命令（Alice/Bob 默认 user=1）：
    // 插件命令 `!!ping` 需 guest(0) 两处均允许；`!!adm` 需 admin(3)，Bob 被拒；`!!help` 列出完整触发词；
    // `!!atlas ping` 不得执行插件 `!!ping`（按内置未知子命令处理）。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all(
            "!!ping\n!!adm\n!!help\n!!atlas ping\nprintln <Alice> !!ping\nprintln <Bob> !!adm\n"
                .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(2000));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 控制台 `!!ping` / `!!adm` → 插件回复行经内置命令层加 `[MCDR] ` 前缀。
    assert!(stdout.contains("[MCDR] cmd-ok"), "stdout={stdout}");
    // `!!atlas ping` 不执行插件 `!!ping`：按内置未知子命令提示。
    assert!(stdout.contains("未知子命令或参数：ping"), "stdout={stdout}");
    // 游戏内：Alice ping 允许，经 `tell` 回复。
    assert!(
        stdout.contains("echo tell Alice [MCDR] cmd-ok"),
        "stdout={stdout}"
    );
    // 游戏内：Bob adm 权限不足（user=1 < admin=3），经 `tell` 回复且不执行回调。
    assert!(stdout.contains("echo tell Bob [MCDR]"), "stdout={stdout}");
    assert!(stdout.contains("admin (3)"), "stdout={stdout}");
    assert!(
        !stdout.contains("echo tell Bob [MCDR] cmd-ok"),
        "Bob 不应拿到命令回复：stdout={stdout}"
    );
    // `!!help` 列出插件注册的命令：完整触发词、描述、所需等级与所属插件。
    assert!(stdout.contains("!!ping：reply pong"), "stdout={stdout}");
    assert!(stdout.contains("!!adm：admin command"), "stdout={stdout}");
    assert!(stdout.contains("需要 guest (0)"), "stdout={stdout}");
    assert!(stdout.contains("需要 admin (3)"), "stdout={stdout}");
    assert!(stdout.contains("插件 `demo`"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn plugin_config_api_persists_in_run() {
    let run_dir = temp_dir("plugin-config-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&run_dir, "cfg", "1.0.0", &[], &config_plugin_wasm());
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 插件日志回显：写入成功、读取成功、点分键、缺失键(-1)、短缓冲(返回长度而不写入)、非法键(-2)。
    for marker in [
        "[plugin:cfg] set-ok",
        "[plugin:cfg] yes",
        "[plugin:cfg] example.org",
        "[plugin:cfg] missing-ok",
        "[plugin:cfg] short-ok",
        "[plugin:cfg] badkey-ok",
    ] {
        assert!(stdout.contains(marker), "missing {marker}: stdout={stdout}");
    }
    // 配置落盘到 `config/cfg/config.yml`（MCDR 原位插件数据目录下的 `config.yml`）。
    let config_path = run_dir.join("config").join("cfg").join("config.yml");
    let text = fs::read_to_string(&config_path).expect("config file written");
    let config = atlas_core::config::Config::parse(&text).unwrap();
    assert_eq!(config.get_str("boot"), Some("yes"), "text={text}");
    assert_eq!(
        config.get_str("nested.host"),
        Some("example.org"),
        "text={text}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn plugin_permission_snapshot_syncs_in_run() {
    let run_dir = temp_dir("plugin-perm-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(
        run_dir.join("permission.yml"),
        "default_level: user\nowner: []\nadmin: [Alice]\nhelper: []\nuser: []\nguest: []\n",
    )
    .unwrap();
    write_dev_plugin(
        &run_dir,
        "who",
        "1.0.0",
        &[],
        &permission_command_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    // 初始 Alice=admin → 插件查询到 admin(3)。
    stdin.write_all(b"!!who\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    // 控制台修改权限 → 主循环把新快照同步给插件（无需重载插件）。
    stdin
        .write_all(b"!!atlas permission set Alice guest\n")
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    stdin.write_all(b"!!who\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    assert!(stdout.contains("[MCDR] admin-yes"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] guest-yes"), "stdout={stdout}");
    let admin_at = stdout.find("[MCDR] admin-yes").unwrap();
    let guest_at = stdout.find("[MCDR] guest-yes").unwrap();
    assert!(
        admin_at < guest_at,
        "先查 admin 再查 guest：stdout={stdout}"
    );
    assert!(
        stdout.contains("已设置 Alice 的权限等级为 guest (0)"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn run_with_link_reports_status_logs_and_console_command_result() {
    let mock = spawn_cli_mock(true);
    mock.state.lock().unwrap().inject_events = vec![(
        "console.command@v1".to_owned(),
        Cbor::map([("command", Cbor::text("say hi"))]),
    )];
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-reporting");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &logging_plugin_wasm());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nlog_report:\n  enabled: true\n  max_line_bytes: 4096\n  max_queue: 100\n  rate_per_second: 1000\n  privacy_filter: false\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 等待会话建立、模块下发 console.command@v1（`say hi`）、节点执行并上报、日志上报与状态变更送达。
    thread::sleep(Duration::from_millis(3200));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("[link] node status -> online"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("[log-report]"),
        "应输出日志上报统计：stderr={stderr}"
    );
    assert!(
        stdout.contains("[MCDR] 模块下发控制台命令：say hi"),
        "stdout={stdout}"
    );

    let s = state.lock().unwrap();
    // 外发类型仅限已定义子类，且不含内置 `mcdr.*` 总线事件。
    assert!(
        s.event_types.iter().all(|t| matches!(
            t.as_str(),
            "node.error@v1"
                | "node.status@v1"
                | "node.result@v1"
                | "log.entry@v1"
                | "gate.decided@v1"
                | "perm.written@v1"
                | "perm.applied@v1"
                | "perm.load_failed@v1"
                | "query.answer@v1"
                | "node.resources@v1"
        )),
        "event_types={:?}",
        s.event_types
    );
    assert!(!s.event_types.iter().any(|t| t.starts_with("mcdr.")));

    // node.status@v1：上线通知 + 状态字段快照。
    let status = s
        .envelopes
        .iter()
        .find(|envelope| {
            envelope.event_type == "node.status@v1"
                && envelope.payload.get("state").and_then(Cbor::as_text) == Some("online")
        })
        .expect("应收到 node.status@v1(online)");
    assert_eq!(status.droppability, "P0");
    assert_eq!(status.source.node_id.as_deref(), Some("node-1"));
    assert_eq!(status.source.host_id.as_deref(), Some("host-a"));
    assert_eq!(status.source.component.as_deref(), Some("node"));
    assert!(
        status
            .payload
            .get("node_pid")
            .and_then(Cbor::as_u64)
            .unwrap_or(0)
            > 0,
        "node_pid 应为正数"
    );
    assert!(status
        .payload
        .get("server_running")
        .and_then(Cbor::as_bool)
        .is_some());
    assert_eq!(
        status.payload.get("plugins_loaded").and_then(Cbor::as_u64),
        Some(1)
    );
    assert_eq!(
        status
            .payload
            .get("plugins_installed")
            .and_then(Cbor::as_u64),
        Some(1)
    );
    assert_eq!(
        status.payload.get("version").and_then(Cbor::as_text),
        Some("0.1.0")
    );
    assert!(
        status
            .payload
            .get("summary")
            .and_then(Cbor::as_text)
            .unwrap_or("")
            .contains("节点在线"),
        "summary={:?}",
        status.payload.get("summary")
    );

    // node.result@v1：模块下发控制台命令的执行结果（P0，related_event_id 关联下行事件）。
    let injected_id = s
        .injected
        .iter()
        .find(|(event_type, _)| event_type == "console.command@v1")
        .map(|(_, event_id)| event_id.clone())
        .expect("mock 已下发 console.command@v1");
    let result = s
        .envelopes
        .iter()
        .find(|envelope| envelope.event_type == "node.result@v1")
        .expect("应收到 node.result@v1");
    assert_eq!(result.droppability, "P0");
    assert_eq!(result.source.component.as_deref(), Some("console"));
    assert_eq!(
        result
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(injected_id.as_str())
    );
    assert_eq!(
        result.payload.get("result").and_then(Cbor::as_text),
        Some("success")
    );
    assert!(
        result
            .payload
            .get("summary")
            .and_then(Cbor::as_text)
            .unwrap_or("")
            .contains("say hi"),
        "summary={:?}",
        result.payload.get("summary")
    );
    assert!(result.payload.get("failure_reason").is_none());

    // log.entry@v1：服务端原始行 / 插件日志 / 节点输出；P1；字段齐备。
    let logs: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "log.entry@v1")
        .collect();
    assert!(!logs.is_empty(), "应收到 log.entry@v1");
    assert!(logs.iter().all(|entry| entry.droppability == "P1"));
    let server_logs: Vec<&&EventEnvelope> = logs
        .iter()
        .filter(|entry| entry.source.component.as_deref() == Some("server"))
        .collect();
    assert!(!server_logs.is_empty(), "应有服务端日志条目");
    let started = server_logs
        .iter()
        .find(|entry| {
            entry
                .payload
                .get("raw_line")
                .and_then(Cbor::as_text)
                .unwrap_or("")
                .contains("Fake server started")
        })
        .expect("应包含假服务端启动行");
    assert_eq!(
        started.payload.get("thread").and_then(Cbor::as_text),
        Some("Server thread")
    );
    assert_eq!(
        started.payload.get("log_format").and_then(Cbor::as_text),
        Some("vanilla")
    );
    assert_eq!(
        started.payload.get("truncated").and_then(Cbor::as_bool),
        Some(false)
    );
    assert!(
        server_logs.iter().any(|entry| {
            entry
                .payload
                .get("raw_line")
                .and_then(Cbor::as_text)
                .unwrap_or("")
                .contains("echo say hi")
        }),
        "模块下发命令应写入服务端 stdin 并在日志中出现 echo say hi"
    );

    let plugin_logs: Vec<&&EventEnvelope> = logs
        .iter()
        .filter(|entry| entry.source.component.as_deref() == Some("plugin:demo"))
        .collect();
    assert!(
        plugin_logs.iter().any(|entry| {
            entry.payload.get("raw_line").and_then(Cbor::as_text) == Some("boot-ok")
                && entry.severity == "info"
        }),
        "应有插件 on_load 日志 boot-ok"
    );
    assert!(
        plugin_logs.iter().any(|entry| {
            entry.payload.get("raw_line").and_then(Cbor::as_text) == Some("evt-ok")
                && entry.severity == "warn"
        }),
        "应有插件事件 warn 日志 evt-ok"
    );
    let node_logs: Vec<&&EventEnvelope> = logs
        .iter()
        .filter(|entry| entry.source.component.as_deref() == Some("node"))
        .collect();
    assert!(
        node_logs.iter().any(|entry| {
            entry
                .payload
                .get("raw_line")
                .and_then(Cbor::as_text)
                .unwrap_or("")
                .contains("[MCDR] 服务端已启动")
        }),
        "应有节点自身输出日志"
    );
    // 心跳状态载荷（FR-MGR-02 原型）：首跳随会话建立立即发送，携带状态快照与日志累计计数。
    let heartbeat = s.heartbeats.first().expect("应收到带状态载荷的心跳帧");
    assert!(
        heartbeat
            .get("node_pid")
            .and_then(Cbor::as_u64)
            .unwrap_or(0)
            > 0,
        "heartbeat={heartbeat:?}"
    );
    assert!(
        heartbeat
            .get("server_running")
            .and_then(Cbor::as_bool)
            .is_some(),
        "heartbeat={heartbeat:?}"
    );
    assert_eq!(
        heartbeat.get("plugins_loaded").and_then(Cbor::as_u64),
        Some(1)
    );
    assert_eq!(
        heartbeat.get("plugins_installed").and_then(Cbor::as_u64),
        Some(1)
    );
    assert_eq!(
        heartbeat.get("version").and_then(Cbor::as_text),
        Some("0.1.0")
    );
    // 日志累计计数（丢弃计数上报）：首跳时尚无发送/丢弃/过滤/错误。
    assert_eq!(heartbeat.get("log_dropped").and_then(Cbor::as_u64), Some(0));
    assert_eq!(
        heartbeat.get("log_filtered").and_then(Cbor::as_u64),
        Some(0)
    );
    assert_eq!(heartbeat.get("log_errors").and_then(Cbor::as_u64), Some(0));
    assert!(
        heartbeat.get("log_sent").and_then(Cbor::as_u64).is_some(),
        "heartbeat={heartbeat:?}"
    );

    // 日志批量帧：同一轮次多条日志合并为一个 BATCH 帧（仍按事件逐条 ACK、逐条记录）。
    assert!(
        s.batches >= 1,
        "应至少收到一个日志批量帧（batches={}）",
        s.batches
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_executes_server_control_reload_and_answers_queries() {
    let mock = spawn_cli_mock(true);
    mock.state.lock().unwrap().inject_events = vec![
        (
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("runtime"))]),
        ),
        (
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("startup_config"))]),
        ),
        (
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("plugins"))]),
        ),
        (
            "query.request@v1".to_owned(),
            Cbor::map([
                ("kind", Cbor::text("plugin_config")),
                ("plugin_id", Cbor::text("demo")),
            ]),
        ),
        (
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("players"))]),
        ),
        (
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("bogus"))]),
        ),
        (
            "console.reload@v1".to_owned(),
            Cbor::map([("target", Cbor::text("config"))]),
        ),
        (
            "console.server@v1".to_owned(),
            Cbor::map([("action", Cbor::text("stop"))]),
        ),
    ];
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-actions");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(&dir, "demo", "1.0.0", &[], &config_plugin_wasm());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nlog_report:\n  enabled: false\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 等待模块下发查询/动作并执行；然后由 stdin 触发节点退出（服务端已被模块 stop）。
    thread::sleep(Duration::from_millis(3200));
    stdin.write_all(b"!!atlas server exit\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(stdout.contains("配置文件已重新加载"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");

    let s = state.lock().unwrap();
    let injected_id = |event_type: &str| -> String {
        s.injected
            .iter()
            .find(|(kind, _)| kind == event_type)
            .map(|(_, id)| id.clone())
            .unwrap_or_else(|| panic!("未注入 {event_type}"))
    };

    // query.answer@v1：6 个查询（5 个成功 + 1 个未知类型失败）。
    let answers: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .collect();
    assert_eq!(answers.len(), 6, "answers={answers:?}");
    assert!(answers.iter().all(|answer| {
        answer.droppability == "P0"
            && answer.source.component.as_deref() == Some("query")
            && answer
                .payload
                .get("answered_at_ms")
                .and_then(Cbor::as_u64)
                .is_some()
    }));
    let answer_by_kind = |kind: &str| -> Vec<&&EventEnvelope> {
        answers
            .iter()
            .filter(|answer| answer.payload.get("kind").and_then(Cbor::as_text) == Some(kind))
            .collect()
    };
    // runtime：服务端运行中/插件计数/版本/进程号/在线玩家。
    let runtime = answer_by_kind("runtime");
    assert_eq!(runtime.len(), 1);
    assert_eq!(
        runtime[0].payload.get("ok").and_then(Cbor::as_bool),
        Some(true)
    );
    let data = runtime[0].payload.get("data").expect("data");
    assert_eq!(
        data.get("server_running").and_then(Cbor::as_bool),
        Some(true)
    );
    assert_eq!(data.get("plugins_loaded").and_then(Cbor::as_u64), Some(1));
    assert_eq!(data.get("players_online").and_then(Cbor::as_u64), Some(0));
    assert_eq!(data.get("version").and_then(Cbor::as_text), Some("0.1.0"));
    assert_eq!(
        runtime[0]
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(injected_id("query.request@v1").as_str()),
        "related_event_id 取首个 query.request 的 event_id（runtime 为第一条）"
    );
    // startup_config：启动命令/处理器/日志上报开关。
    let startup = answer_by_kind("startup_config");
    assert_eq!(startup.len(), 1);
    let data = startup[0].payload.get("data").expect("data");
    assert_eq!(data.get("handler").and_then(Cbor::as_text), Some("vanilla"));
    assert!(data
        .get("server_start_command")
        .and_then(Cbor::as_text)
        .unwrap_or("")
        .contains("fake_server"));
    assert_eq!(
        data.get("log_report_enabled").and_then(Cbor::as_bool),
        Some(false)
    );
    // plugins：列表含 demo（已加载）。
    let plugins = answer_by_kind("plugins");
    assert_eq!(plugins.len(), 1);
    let data = plugins[0].payload.get("data").expect("data");
    assert_eq!(data.get("plugins_loaded").and_then(Cbor::as_u64), Some(1));
    let list = data
        .get("plugins")
        .and_then(Cbor::as_array)
        .expect("plugins");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].get("id").and_then(Cbor::as_text), Some("demo"));
    assert_eq!(list[0].get("state").and_then(Cbor::as_text), Some("已加载"));
    // plugin_config：demo 的 config.yml（示例插件 on_load 写入 greeting）。
    let plugin_config = answer_by_kind("plugin_config");
    assert_eq!(plugin_config.len(), 1);
    let data = plugin_config[0].payload.get("data").expect("data");
    assert_eq!(data.get("plugin_id").and_then(Cbor::as_text), Some("demo"));
    assert!(data
        .get("yaml")
        .and_then(Cbor::as_text)
        .unwrap_or("")
        .contains("boot"));
    // players：空列表。
    let players = answer_by_kind("players");
    assert_eq!(players.len(), 1);
    let data = players[0].payload.get("data").expect("data");
    assert_eq!(data.get("players_online").and_then(Cbor::as_u64), Some(0));
    // 未知类型：ok=false + failure_reason + error_code。
    let unknown = answers
        .iter()
        .find(|answer| answer.payload.get("ok").and_then(Cbor::as_bool) == Some(false))
        .expect("应有失败反馈");
    assert_eq!(
        unknown.payload.get("kind").and_then(Cbor::as_text),
        Some("bogus")
    );
    assert!(
        unknown
            .payload
            .get("failure_reason")
            .and_then(Cbor::as_text)
            .unwrap_or("")
            .contains("未知查询类型"),
        "answer={unknown:?}"
    );
    assert_eq!(
        unknown.payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.bus.unknown_query_kind")
    );

    // node.result@v1：reload config 与 server stop 各一条，均成功且 related_event_id 对应下行事件。
    let results: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .collect();
    assert_eq!(results.len(), 2, "results={results:?}");
    assert!(results.iter().all(|result| {
        result.droppability == "P0"
            && result.payload.get("result").and_then(Cbor::as_text) == Some("success")
    }));
    assert!(results.iter().any(|result| {
        result
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text)
            == Some(injected_id("console.reload@v1").as_str())
            && result
                .payload
                .get("summary")
                .and_then(Cbor::as_text)
                .unwrap_or("")
                .contains("热重载：config")
    }));
    assert!(results.iter().any(|result| {
        result
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text)
            == Some(injected_id("console.server@v1").as_str())
            && result
                .payload
                .get("summary")
                .and_then(Cbor::as_text)
                .unwrap_or("")
                .contains("服务端控制：stop")
    }));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_applies_permissions_and_reports_perm_lifecycle() {
    let mock = spawn_cli_mock(true);
    mock.state.lock().unwrap().inject_events = vec![(
        "perm.apply@v1".to_owned(),
        Cbor::map([
            ("version", Cbor::text("v1")),
            ("owner", Cbor::Array(vec![Cbor::text("Alice")])),
            ("admin", Cbor::Array(Vec::new())),
            ("helper", Cbor::Array(Vec::new())),
            ("user", Cbor::Array(vec![Cbor::text("Bob")])),
            ("guest", Cbor::Array(Vec::new())),
        ]),
    )];
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-perm-apply");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 手工维护的初始权限文件：default_level 与未知字段必须在派生写入后保留。
    fs::write(
        dir.join("permission.yml"),
        "default_level: helper\n\
         owner: []\n\
         admin:\n\
         \x20 - Original\n\
         helper: []\n\
         user: []\n\
         guest: []\n\
         custom_field: keep-me\n\
         extra_list:\n\
         \x20 - x\n",
    )
    .unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nlog_report:\n  enabled: false\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 等待权限下发落盘（不自动重载）→ 重载前查询（仍为旧等级）→ reload permission（生效）→ 退出。
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all(b"!!atlas permission query Alice\n")
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin.write_all(b"!!atlas reload permission\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin
        .write_all(b"!!atlas permission query Alice\n")
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stdout.contains("已收到权限下发（version=v1），已写入 permission.yml（待加载生效）"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[MCDR] 权限文件已重新加载"),
        "stdout={stdout}"
    );
    // 下发后未自动重载：重载前查询仍为初始等级 helper；重载后为下发等级 owner。
    let before = stdout
        .find("[MCDR] Alice 的权限等级为 helper (2)")
        .unwrap_or_else(|| panic!("重载前查询应为旧等级：stdout={stdout}"));
    let after = stdout
        .find("[MCDR] Alice 的权限等级为 owner (4)")
        .unwrap_or_else(|| panic!("重载后查询应为新等级：stdout={stdout}"));
    assert!(before < after, "重载前后顺序不对：stdout={stdout}");

    // 派生文件：头部元数据 + 五列表 + 保留 default_level 与未知字段。
    let permission = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(
        permission.contains("# atlas-derived: module"),
        "{permission}"
    );
    assert!(permission.contains("# atlas-version: v1"), "{permission}");
    assert!(
        permission
            .lines()
            .any(|line| line.starts_with("# atlas-write-time: ")),
        "{permission}"
    );
    assert!(permission.contains("default_level: helper"), "{permission}");
    assert!(permission.contains("owner:\n  - Alice"), "{permission}");
    // 五个等级列表由下发内容覆盖（初始 admin 列表中的 Original 被替换为空）。
    assert!(permission.contains("admin: []"), "{permission}");
    assert!(!permission.contains("Original"), "{permission}");
    assert!(permission.contains("user:\n  - Bob"), "{permission}");
    assert!(permission.contains("custom_field: keep-me"), "{permission}");
    assert!(permission.contains("extra_list:\n  - x"), "{permission}");

    let s = state.lock().unwrap();
    let apply_id = s
        .injected
        .iter()
        .find(|(event_type, _)| event_type == "perm.apply@v1")
        .map(|(_, event_id)| event_id.clone())
        .expect("应注入 perm.apply@v1");
    // perm.written@v1：写入完成即回报（version/write_time/summary/related_event_id）。
    let written: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "perm.written@v1")
        .collect();
    assert_eq!(written.len(), 1, "written={written:?}");
    let written = written[0];
    assert_eq!(written.droppability, "P0");
    assert_eq!(written.source.component.as_deref(), Some("perm"));
    assert_eq!(
        written.payload.get("version").and_then(Cbor::as_text),
        Some("v1")
    );
    let write_time = written
        .payload
        .get("write_time")
        .and_then(Cbor::as_u64)
        .expect("write_time");
    assert!(write_time > 1_700_000_000, "write_time={write_time}");
    assert_eq!(
        written
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(apply_id.as_str())
    );
    assert!(written.payload.get("effective_time").is_none());
    assert!(written.payload.get("load_method").is_none());
    assert!(written.payload.get("failure_reason").is_none());
    assert!(written
        .payload
        .get("summary")
        .and_then(Cbor::as_text)
        .unwrap_or("")
        .contains("permission.yml"));

    // perm.applied@v1：reload 成功 → load_method=reload_command；write_time 与 written 一致。
    let applied: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "perm.applied@v1")
        .collect();
    assert_eq!(applied.len(), 1, "applied={applied:?}");
    let applied = applied[0];
    assert_eq!(applied.droppability, "P0");
    assert_eq!(applied.severity, "info");
    assert_eq!(applied.source.component.as_deref(), Some("perm"));
    assert_eq!(
        applied.payload.get("version").and_then(Cbor::as_text),
        Some("v1")
    );
    assert_eq!(
        applied.payload.get("write_time").and_then(Cbor::as_u64),
        Some(write_time)
    );
    assert_eq!(
        applied.payload.get("load_method").and_then(Cbor::as_text),
        Some("reload_command")
    );
    let effective_time = applied
        .payload
        .get("effective_time")
        .and_then(Cbor::as_u64)
        .expect("effective_time");
    assert!(
        effective_time >= write_time,
        "effective_time={effective_time} write_time={write_time}"
    );
    assert!(applied.payload.get("failure_reason").is_none());
    assert!(!s.event_types.iter().any(|t| t == "perm.load_failed@v1"));
    assert!(!s.event_types.iter().any(|t| t == "node.error@v1"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_reports_perm_applied_on_restart_and_load_failed() {
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-perm-restart");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 预置派生权限文件（模拟此前已下发版本 v7）：启动加载应回报 restart 生效。
    fs::write(
        dir.join("permission.yml"),
        "# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）\n\
         # atlas-derived: module\n\
         # atlas-version: v7\n\
         # atlas-write-time: 1700000000\n\
         default_level: user\n\
         owner:\n\
         \x20 - Alice\n\
         admin: []\n\
         helper: []\n\
         user: []\n\
         guest: []\n",
    )
    .unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nlog_report:\n  enabled: false\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2600));
    // 破坏派生文件（保留头部版本 v8，正文非法）→ reload permission 应失败并回报 perm.load_failed@v1。
    fs::write(
        dir.join("permission.yml"),
        "# atlas-derived: module\n\
         # atlas-version: v8\n\
         # atlas-write-time: 1700000100\n\
         default_level: not-a-level\n",
    )
    .unwrap();
    stdin.write_all(b"!!atlas reload permission\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[MCDR] 重载权限失败"), "stdout={stdout}");

    let s = state.lock().unwrap();
    // 启动加载派生文件 → perm.applied@v1(restart)；write_time 取文件头部落盘时刻，不用加载时刻代替。
    let applied: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "perm.applied@v1")
        .collect();
    assert_eq!(applied.len(), 1, "applied={applied:?}");
    let applied = applied[0];
    assert_eq!(
        applied.payload.get("version").and_then(Cbor::as_text),
        Some("v7")
    );
    assert_eq!(
        applied.payload.get("write_time").and_then(Cbor::as_u64),
        Some(1_700_000_000)
    );
    assert_eq!(
        applied.payload.get("load_method").and_then(Cbor::as_text),
        Some("restart")
    );
    let effective_time = applied
        .payload
        .get("effective_time")
        .and_then(Cbor::as_u64)
        .expect("effective_time");
    assert!(
        effective_time > 1_700_000_000,
        "effective_time={effective_time}"
    );
    assert!(!s.event_types.iter().any(|t| t == "perm.written@v1"));

    // 重载失败 → perm.load_failed@v1（error；version/write_time 取自头部；带 load_method 与 failure_reason）。
    let failed: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "perm.load_failed@v1")
        .collect();
    assert_eq!(failed.len(), 1, "failed={failed:?}");
    let failed = failed[0];
    assert_eq!(failed.droppability, "P0");
    assert_eq!(failed.severity, "error");
    assert_eq!(failed.source.component.as_deref(), Some("perm"));
    assert_eq!(
        failed.payload.get("version").and_then(Cbor::as_text),
        Some("v8")
    );
    assert_eq!(
        failed.payload.get("write_time").and_then(Cbor::as_u64),
        Some(1_700_000_100)
    );
    assert_eq!(
        failed.payload.get("load_method").and_then(Cbor::as_text),
        Some("reload_command")
    );
    let reason = failed
        .payload
        .get("failure_reason")
        .and_then(Cbor::as_text)
        .expect("failure_reason");
    assert!(!reason.is_empty(), "failure_reason 不应为空");
    assert!(failed.payload.get("effective_time").is_none());
    assert!(failed
        .payload
        .get("summary")
        .and_then(Cbor::as_text)
        .unwrap_or("")
        .contains("权限加载失败"));
    // 加载失败只报 perm.load_failed@v1，不另发 node.error@v1。
    assert!(!s.event_types.iter().any(|t| t == "node.error@v1"));
    // 未生效：无 v8 的 applied 回报。
    assert!(!s.envelopes.iter().any(|envelope| {
        envelope.event_type == "perm.applied@v1"
            && envelope.payload.get("version").and_then(Cbor::as_text) == Some("v8")
    }));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_writes_local_run_log_and_prunes_expired_files() {
    let dir = temp_dir("local-log");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // `.atlas/node.yml`：节点侧日志保留（CAP-02 原型；独立于模块侧 `log.*`）。
    fs::write(
        dir.join(".atlas").join("node.yml"),
        "node_logs:\n  enabled: true\n  retention_days: 7\n  max_storage_mb: 8\n  max_file_mb: 4\n",
    )
    .unwrap();
    // 预置超期轮转文件（2000-01-01）应被清理。
    fs::write(dir.join("logs").join("MCDR-2000-01-01.log"), "expired\n").unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2000));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 本地运行日志：节点输出 + 服务端原始行均落 logs/MCDR.log。
    let local =
        fs::read_to_string(dir.join("logs").join("MCDR.log")).expect("应生成 logs/MCDR.log");
    assert!(local.contains("[MCDR] 服务端已启动"), "local={local}");
    assert!(local.contains("Fake server started"), "local={local}");
    assert!(local.contains("[MCDR] 服务端已停止"), "local={local}");
    // 超期轮转文件被删除。
    assert!(!dir.join("logs").join("MCDR-2000-01-01.log").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_with_link_player_observe_event_bridge_and_failure_paths() {
    let mock = spawn_cli_mock(true);
    mock.state.lock().unwrap().inject_events = vec![
        (
            "event.bridge@v1".to_owned(),
            Cbor::map([("message", Cbor::text("hello from node-2"))]),
        ),
        (
            "player.observe@v1".to_owned(),
            Cbor::map([
                ("action", Cbor::text("uuid")),
                ("player", Cbor::text("Alice")),
            ]),
        ),
        (
            "player.observe@v1".to_owned(),
            Cbor::map([
                ("action", Cbor::text("name")),
                ("uuid", Cbor::text("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")),
            ]),
        ),
        (
            "player.observe@v1".to_owned(),
            Cbor::map([("action", Cbor::text("list"))]),
        ),
        (
            "player.observe@v1".to_owned(),
            Cbor::map([
                ("action", Cbor::text("uuid")),
                ("player", Cbor::text("Nobody")),
            ]),
        ),
        (
            "player.observe@v1".to_owned(),
            Cbor::map([("action", Cbor::text("bogus"))]),
        ),
        (
            "console.server@v1".to_owned(),
            Cbor::map([("action", Cbor::text("bogus"))]),
        ),
        (
            "console.reload@v1".to_owned(),
            Cbor::map([("target", Cbor::text("bogus"))]),
        ),
        (
            "console.command@v1".to_owned(),
            Cbor::map([("command", Cbor::text("   "))]),
        ),
    ];
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("link-observe-bridge");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 服务端 usercache.json（名称 ↔ UUID；服务端工作目录为节点目录）。
    fs::write(
        dir.join("usercache.json"),
        r#"[
  {"name": "Alice", "uuid": "11111111-2222-3333-4444-555555555555", "expiresOn": "2027-01-01 00:00:00 +0000"},
  {"name": "Bob", "uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "expiresOn": "2027-01-01 00:00:00 +0000"}
]"#,
    )
    .unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nworking_directory: .\nlog_report:\n  enabled: false\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(3000));
    stdin
        .write_all(b"!!atlas server stop\n!!atlas server exit\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );

    // 跨服消息桥接：event.bridge@v1 → 本地事件 atlas.bridge_message（经总线分发给插件与 CLI 打印）。
    assert!(
        stdout.contains("[event] atlas.bridge_message | hello from node-2"),
        "stdout={stdout}"
    );
    // 非法/未知动作的失败提示（不再静默丢弃）。
    assert!(
        stdout.contains("[MCDR] 模块下发服务端控制失败：未知的服务端控制动作 `bogus`"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[MCDR] 模块下发热重载失败：未知的热重载目标 `bogus`"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[MCDR] 模块下发控制台命令失败：控制台命令为空、超过 1024 字节或含换行"),
        "stdout={stdout}"
    );

    let s = state.lock().unwrap();
    let injected = |index: usize| -> (String, String) { s.injected[index].clone() };
    // 注入顺序：0 bridge、1 uuid、2 name、3 list、4 nobody、5 bogus、6 server、7 reload、8 command。
    assert_eq!(injected(0).0, "event.bridge@v1");

    // 玩家观察：5 条 query.answer@v1（3 成功 + 2 失败）。
    let answers: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .collect();
    assert_eq!(answers.len(), 5, "answers={answers:?}");
    assert!(answers.iter().all(|answer| {
        answer.droppability == "P0"
            && answer.source.component.as_deref() == Some("player")
            && answer
                .payload
                .get("answered_at_ms")
                .and_then(Cbor::as_u64)
                .is_some()
    }));
    let by_kind = |kind: &str| -> Vec<&&EventEnvelope> {
        answers
            .iter()
            .filter(|answer| answer.payload.get("kind").and_then(Cbor::as_text) == Some(kind))
            .collect()
    };
    // uuid 查询：Alice → UUID；online=false（玩家未上线）。
    let uuid_answers = by_kind("player_uuid");
    let uuid_ok = uuid_answers
        .iter()
        .find(|answer| answer.payload.get("ok").and_then(Cbor::as_bool) == Some(true))
        .expect("应有 player_uuid 成功反馈");
    assert_eq!(
        uuid_ok
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(injected(1).1.as_str())
    );
    let data = uuid_ok.payload.get("data").expect("data");
    assert_eq!(data.get("player").and_then(Cbor::as_text), Some("Alice"));
    assert_eq!(
        data.get("uuid").and_then(Cbor::as_text),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(data.get("online").and_then(Cbor::as_bool), Some(false));
    // UUID → 名称（Bob）：大小写/连字符不敏感，返回规范记录。
    let name_answers = by_kind("player_name");
    assert_eq!(name_answers.len(), 1, "name={name_answers:?}");
    let name_ok = name_answers[0];
    assert_eq!(
        name_ok.payload.get("ok").and_then(Cbor::as_bool),
        Some(true)
    );
    assert_eq!(
        name_ok
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(injected(2).1.as_str())
    );
    let data = name_ok.payload.get("data").expect("data");
    assert_eq!(data.get("player").and_then(Cbor::as_text), Some("Bob"));
    assert_eq!(
        data.get("uuid").and_then(Cbor::as_text),
        Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
    );
    // 在线列表：当前无玩家在线；usercache 可用。
    let list_answers = by_kind("player_list");
    assert_eq!(list_answers.len(), 1);
    assert_eq!(
        list_answers[0].payload.get("ok").and_then(Cbor::as_bool),
        Some(true)
    );
    let data = list_answers[0].payload.get("data").expect("data");
    assert_eq!(data.get("players_online").and_then(Cbor::as_u64), Some(0));
    assert_eq!(
        data.get("usercache_available").and_then(Cbor::as_bool),
        Some(true)
    );
    assert_eq!(
        data.get("players")
            .and_then(Cbor::as_array)
            .map(|items| items.len()),
        Some(0)
    );
    // 未知玩家 → player_not_found；未知动作 → unknown_player_action。
    let nobody = uuid_answers
        .iter()
        .find(|answer| answer.payload.get("ok").and_then(Cbor::as_bool) == Some(false))
        .expect("应有 player_uuid 失败反馈");
    assert_eq!(
        nobody.payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.bus.player_not_found")
    );
    assert!(
        nobody
            .payload
            .get("failure_reason")
            .and_then(Cbor::as_text)
            .unwrap_or("")
            .contains("Nobody"),
        "nobody={nobody:?}"
    );
    let bogus = by_kind("player_observe");
    assert_eq!(bogus.len(), 1, "bogus={bogus:?}");
    assert_eq!(
        bogus[0].payload.get("ok").and_then(Cbor::as_bool),
        Some(false)
    );
    assert_eq!(
        bogus[0].payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.bus.unknown_player_action")
    );
    assert_eq!(
        bogus[0]
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text),
        Some(injected(5).1.as_str())
    );

    // node.result@v1：未知 action / 未知 target / 无效命令 各一条失败回报。
    let results: Vec<&EventEnvelope> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .collect();
    assert_eq!(results.len(), 3, "results={results:?}");
    assert!(results.iter().all(|result| {
        result.droppability == "P0"
            && result.payload.get("result").and_then(Cbor::as_text) == Some("failed")
    }));
    let result_for = |event_type: &str| -> &EventEnvelope {
        let expected_id = s
            .injected
            .iter()
            .find(|(kind, _)| kind == event_type)
            .map(|(_, id)| id.as_str())
            .unwrap_or_else(|| panic!("未注入 {event_type}"));
        results
            .iter()
            .find(|result| {
                result
                    .payload
                    .get("related_event_id")
                    .and_then(Cbor::as_text)
                    == Some(expected_id)
            })
            .unwrap_or_else(|| panic!("未找到 {event_type} 的 node.result：{results:?}"))
    };
    let server_result = result_for("console.server@v1");
    assert_eq!(
        server_result
            .payload
            .get("error_code")
            .and_then(Cbor::as_text),
        Some("NP.console.unknown_action")
    );
    assert!(server_result
        .payload
        .get("failure_reason")
        .and_then(Cbor::as_text)
        .unwrap_or("")
        .contains("bogus"));
    let reload_result = result_for("console.reload@v1");
    assert_eq!(
        reload_result
            .payload
            .get("error_code")
            .and_then(Cbor::as_text),
        Some("NP.console.unknown_reload_target")
    );
    let command_result = result_for("console.command@v1");
    assert_eq!(
        command_result
            .payload
            .get("error_code")
            .and_then(Cbor::as_text),
        Some("NP.console.invalid_command")
    );
    assert!(!s.event_types.iter().any(|t| t.starts_with("mcdr.")));
    let _ = fs::remove_dir_all(&dir);
}

/// 前缀插件命令夹具（与 `crates/atlas-plugin/tests/fixtures/prefix_commands.wat` 共用）：
/// 注册 `!!pb`、`!!here`、`@foo`、`@@bar` 并尝试保留命名空间 `!!atlas`/`!!help`/`!!mcdr`/`!!MCDRx`。
fn prefix_command_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/prefix_commands.wat"
    ))
    .expect("valid prefix commands WAT")
}

#[test]
fn run_custom_prefix_plugin_commands_and_help_in_run() {
    let run_dir = temp_dir("prefix-cmd-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin(
        &run_dir,
        "prefixed",
        "1.0.0",
        &[],
        &prefix_command_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    // 控制台：自定义前缀命令 + 内置命名空间隔离 + 旧根失效 + 帮助 + 插件详情。
    stdin
        .write_all(
            "!!pb hello world\n!!here\n@foo Alice 2\n@@bar baz\n!!atlas pb\n!!MCDR pb\n!!help\n!!atlas plugin info prefixed\n"
                .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1200));
    // 游戏内（Bob 默认 user=1）：`@foo`(1) 与 `!!pb`(0) 允许；`@@bar`(2) 被拒；`!!atlas status` 命中根 admin 门（不触达插件）。
    stdin
        .write_all(
            "println <Bob> @foo x\nprintln <Bob> @@bar\nprintln <Bob> !!atlas status\nprintln <Bob> !!pb hi\n"
                .as_bytes(),
        )
        .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1200));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 1) 自定义前缀命令执行：参数原文回复 + 触发词传入回调（插件日志）。
    assert!(stdout.contains("[MCDR] hello world"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] ok"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] Alice 2"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] baz"), "stdout={stdout}");
    for trigger in ["!!pb", "!!here", "@foo", "@@bar"] {
        assert!(
            stdout.contains(&format!("[plugin:prefixed] {trigger}")),
            "缺插件日志 {trigger}: stdout={stdout}"
        );
    }
    // 控制台 `!!pb hello world` → 1 次；`!!atlas pb`、`!!MCDR pb` 不触达插件（`!!MCDR pb` 按未知命令提示）。
    assert!(stdout.contains("未知子命令或参数：pb"), "stdout={stdout}");
    assert!(
        stdout.contains("[MCDR] 未知命令：!!MCDR pb（输入 !!help 查看帮助）"),
        "stdout={stdout}"
    );
    // 2) `!!help` 列出完整触发词/用法/等级/插件 id，不得只列 `!!atlas <name>`。
    for expected in [
        "!!pb：players bridge（需要 guest (0)；插件 `prefixed`）",
        "!!here：here now（需要 guest (0)；插件 `prefixed`）",
        "@foo <who> [times]：at foo（需要 user (1)；插件 `prefixed`）",
        "@@bar：double at bar（需要 helper (2)；插件 `prefixed`）",
    ] {
        assert!(
            stdout.contains(expected),
            "缺帮助行 {expected}: stdout={stdout}"
        );
    }
    // `!!help` 中不得出现 `!!atlas <插件命令>` 形式的帮助行（`[event] mcdr.user_info` 回显输入不算）。
    assert!(!stdout.contains("!!atlas pb："), "stdout={stdout}");
    assert!(!stdout.contains("!!atlas @foo"), "stdout={stdout}");
    // 注册失败也纳入 `!!help`：阶段 + 涉及插件 + 最近失败摘要。
    assert!(
        stdout.contains("[MCDR] 插件命令注册/执行失败：4 条（阶段 `command`；涉及插件：prefixed；"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("最近命令失败：插件 `prefixed` [command]") && stdout.contains("旧根"),
        "stdout={stdout}"
    );
    // 3) `!!atlas plugin info <id>`：命令列表显示完整触发词与用法；失败记录 4 条保留命名空间尝试。
    assert!(
        stdout.contains("命令：!!here, !!pb, @@bar, @foo <who> [times]"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("失败记录：4"), "stdout={stdout}");
    assert!(
        stdout.contains("最近错误：[command]") && stdout.contains("旧根"),
        "stdout={stdout}"
    );

    // 4) 游戏内：`@foo`(1) 与 `!!pb`(0) 允许并经 tell 回复；`@@bar`(2) 与 `!!atlas status` 被宿主机拒绝。
    assert!(stdout.contains("echo tell Bob [MCDR] x"), "stdout={stdout}");
    assert!(
        stdout.contains("echo tell Bob [MCDR] hi"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("echo tell Bob [MCDR] 权限不足：命令 `@@bar` 需要 helper (2) 权限"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("echo tell Bob [MCDR] 权限不足：需要 admin (3) 权限"),
        "stdout={stdout}"
    );
    // `@@bar` 只执行控制台 1 次（Bob 被拒，不触达插件）；`!!pb` 执行 2 次（控制台 + Bob 聊天）。
    assert_eq!(
        stdout.matches("[plugin:prefixed] @@bar").count(),
        1,
        "stdout={stdout}"
    );
    assert_eq!(
        stdout.matches("[plugin:prefixed] !!pb").count(),
        2,
        "stdout={stdout}"
    );
    assert!(
        !stdout.contains("[plugin:prefixed] !!atlas"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn cmd_rejects_retired_root_and_plugin_commands_without_run_loop() {
    // `atlas-cli cmd` 不加载插件（一次性执行内置命令）；插件命令需在 `run` 中使用。
    let dir = init_dir("cmd-prefixed");
    write_dev_plugin(
        &dir,
        "prefixed",
        "1.0.0",
        &[],
        &prefix_command_plugin_wasm(),
    );

    // `!!atlas pb`：内置未知子命令（退出码 1），不执行插件 `!!pb`。
    let out = run_cmd(&dir, &["!!atlas", "pb"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("未知子命令或参数：pb"), "stdout={stdout}");
    assert!(!stdout.contains("[plugin:prefixed]"), "stdout={stdout}");

    // 旧根 `!!MCDR` / `!!mcdr` 不再有效：明确未知命令提示（退出码 1），不执行内置/插件。
    for line in [vec!["!!MCDR", "status"], vec!["!!mcdr", "status"]] {
        let out = run_cmd(&dir, &line);
        assert_eq!(out.status.code(), Some(1), "line={line:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("未知命令：") && stdout.contains("输入 !!help 查看帮助"),
            "line={line:?} stdout={stdout}"
        );
        assert!(
            !stdout.contains("服务端状态"),
            "line={line:?} stdout={stdout}"
        );
        assert!(
            !stdout.contains("[plugin:prefixed]"),
            "line={line:?} stdout={stdout}"
        );
    }

    // `!!atlasfoo` 不误匹配 `!!atlas`：按未知命令处理。
    let out = run_cmd(&dir, &["!!atlasfoo"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[MCDR] 未知命令：!!atlasfoo"),
        "stdout={stdout}"
    );

    // `cmd` 不自动加载插件：`!!pb` 在干净 `cmd` 进程中按未知命令提示（退出码 1），不触达插件。
    let out = run_cmd(&dir, &["!!pb"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[MCDR] 未知命令：!!pb（输入 !!help 查看帮助）"),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("[plugin:prefixed]"), "stdout={stdout}");

    // `!!help` 仍可用（列出内置总览；无已加载插件故无插件命令帮助）。
    let out = run_cmd(&dir, &["!!help"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("!!atlas ..."), "stdout={stdout}");
    assert!(stdout.contains("!!help"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// P0 ABI 批次：时钟 / 配置 JSON / server_write / permission_set / 定时任务 / 动态补全 /
// 事件取消 / gate 裁决 / 失败记录持久化（CLI 端到端部分）。
// ---------------------------------------------------------------------------

fn p0_ops_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!("../../atlas-plugin/tests/fixtures/p0_ops.wat"))
        .expect("valid p0_ops WAT")
}

fn gate_deny_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/gate_deny.wat"
    ))
    .expect("valid gate_deny WAT")
}

#[test]
fn run_p0_plugin_ops_timers_writes_and_permission() {
    let run_dir = temp_dir("p0-ops-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &run_dir,
        "p0ops",
        "1.0.0",
        &[],
        &[
            "command.register",
            "config.read",
            "config.write",
            "permission.write",
            "server.write",
            "task.spawn",
        ],
        &p0_ops_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!ops\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(2000));
    stdin.write_all(b"!!atlas permission query Bob\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(600));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 定时任务：on_load 的 0ms 任务触发（timer-ok）；被取消的 1000ms 任务（never）不触发。
    assert!(
        stdout.contains("[plugin:p0ops] timer-ok"),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("[plugin:p0ops] never"), "stdout={stdout}");
    // 时钟：命令回调里 now_ms>0 → clock-ok。
    assert!(
        stdout.contains("[plugin:p0ops] clock-ok"),
        "stdout={stdout}"
    );
    // 配置 JSON：命令读 obj 回复 JSON、删除 obj；落盘文件中 obj 已被移除。
    assert!(
        stdout.contains(r#"[MCDR] {"a":[1,2],"b":"x"}"#),
        "stdout={stdout}"
    );
    assert!(stdout.contains("[MCDR] removed"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] ops-done"), "stdout={stdout}");
    let config_text =
        fs::read_to_string(run_dir.join("config").join("p0ops").join("config.yml")).unwrap();
    assert!(!config_text.contains("obj:"), "config={config_text}");
    // server.write：命令写入 `say hi` → 假服务端回显 echo say hi。
    assert!(stdout.contains("echo say hi"), "stdout={stdout}");
    // permission_set：on_load 与命令各设置一次 Bob=admin（3），写入 permission.yml。
    assert!(
        stdout
            .contains("[MCDR] 插件 `p0ops` 设置 Bob 的权限等级为 admin (3)，并写入 permission.yml"),
        "stdout={stdout}"
    );
    let permission_text = fs::read_to_string(run_dir.join("permission.yml")).unwrap();
    assert!(permission_text.contains("- Bob"), "perm={permission_text}");
    assert!(
        stdout.contains("Bob 的权限等级为 admin (3)"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn run_gate_plugin_can_deny_server_start() {
    let run_dir = temp_dir("gate-deny-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &run_dir,
        "gate",
        "1.0.0",
        &[],
        &["gate.decide"],
        &gate_deny_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::null())
        .output()
        .expect("run atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("启动被拒绝：mcdr.server_start_pre 未放行"),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("服务端已启动"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn cmd_applies_p0_plugin_side_effects_and_failure_store() {
    let dir = init_dir("p0-cmd");
    write_dev_plugin_with_permissions(
        &dir,
        "p0ops",
        "1.0.0",
        &[],
        &[
            "command.register",
            "config.read",
            "config.write",
            "permission.write",
            "server.write",
            "task.spawn",
        ],
        &p0_ops_plugin_wasm(),
    );

    // `cmd` 中 `plugin reloadall` 触发 on_load：permission_set 直接落盘并回显；server_write 无服务端提示。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout
            .contains("[MCDR] 插件 `p0ops` 设置 Bob 的权限等级为 admin (3)，并写入 permission.yml"),
        "stdout={stdout}"
    );
    let permission_text = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(permission_text.contains("- Bob"), "perm={permission_text}");
    let _ = fs::remove_dir_all(&dir);

    // 失败记录持久化：缺权限插件在 `cmd` 中记录 permission 失败 → 写入 `.atlas/state/plugin-failures.log`；
    // 下一次 `cmd` 仍可见（`plugin info` 的 `失败记录`/`最近错误`）。
    let dir = init_dir("p0-cmd-failures");
    write_dev_plugin_with_permissions(
        &dir,
        "p0ops",
        "1.0.0",
        &[],
        &["command.register", "config.read", "config.write"],
        &p0_ops_plugin_wasm(),
    );
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    assert!(
        out.status.success(),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let store = dir.join(".atlas").join("state").join("plugin-failures.log");
    let saved = fs::read_to_string(&store).unwrap();
    assert!(saved.contains("permission"), "store={saved}");
    assert!(saved.contains("task.spawn"), "store={saved}");
    let out = run_cmd(&dir, &["!!atlas", "plugin", "info", "p0ops"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("失败记录："), "stdout={stdout}");
    assert!(stdout.contains("最近错误：[permission]"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

fn p1_info_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p1_info.wat"
    ))
    .expect("valid p1_info WAT")
}

#[test]
fn run_dispatches_mcdr_start_lifecycle_and_runtime_snapshot() {
    let run_dir = temp_dir("p1-info-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &run_dir,
        "obs",
        "1.0.0",
        &[],
        &["command.register", "event.listen"],
        &p1_info_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!p1\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1200));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 生命周期事件：加载时 `mcdr.plugin_loaded`，run 启动时 `mcdr.mcdr_start`，服务端启动 `mcdr.server_start`。
    assert!(
        stdout.contains("[plugin:obs] mcdr.plugin_loaded"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] mcdr.mcdr_start"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] mcdr.server_start"),
        "stdout={stdout}"
    );
    // 事件时间戳：事件回调内 event_time_ms > 0 → event-time-ok。
    assert!(
        stdout.contains("[plugin:obs] event-time-ok"),
        "stdout={stdout}"
    );
    // 运行时快照：服务端运行中、PID 存在、在线玩家为空（假服务端未模拟玩家加入）。
    assert!(
        stdout.contains(r#"[MCDR] {"running":true,"pid":"#)
            && stdout.contains(r#","players_online":0,"online_players":[]}"#),
        "stdout={stdout}"
    );
    assert!(stdout.contains("[MCDR] []"), "stdout={stdout}");
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

fn p2_store_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p2_store.wat"
    ))
    .expect("valid p2_store WAT")
}

#[test]
fn cmd_creates_plugin_kv_store_under_data_dir() {
    let dir = init_dir("p2-kv-cmd");
    write_dev_plugin_with_permissions(
        &dir,
        "p2store",
        "1.0.0",
        &[],
        &["command.register", "storage.read", "storage.write"],
        &p2_store_plugin_wasm(),
    );

    // `cmd` 一次：`plugin reloadall` 触发 on_load，KV 写入 `<node>/data/<id>/store.json`。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    let store = dir.join("data").join("p2store").join("store.json");
    let text = fs::read_to_string(&store).unwrap_or_default();
    assert!(text.contains(r#""obj":"#), "store={text}");
    assert!(text.contains(r#""s":"#), "store={text}");

    // 第二次 cmd：数据文件保留（on_load 仅在 obj 缺失时补齐，不覆盖已有值）。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    assert!(
        out.status.success(),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = fs::read_to_string(&store).unwrap();
    assert!(text.contains(r#""obj":"#), "store={text}");
    assert!(text.contains(r#""s":"hi""#), "store={text}");
    let _ = fs::remove_dir_all(&dir);
}

fn p3_events_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p3_events.wat"
    ))
    .expect("valid p3_events WAT")
}

fn event_logger_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/event_logger.wat"
    ))
    .expect("valid event_logger WAT")
}

#[test]
fn run_custom_events_dispatch_through_bus() {
    let run_dir = temp_dir("p3-events-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&run_dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &run_dir,
        "emitter",
        "1.0.0",
        &[],
        &["command.register", "event.listen"],
        &p3_events_plugin_wasm(),
    );
    write_dev_plugin_with_permissions(
        &run_dir,
        "obs",
        "1.0.0",
        &[],
        &["event.listen"],
        &event_logger_plugin_wasm(),
    );
    let server_command = write_fake_server(&run_dir);
    fs::write(
        run_dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!go\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1200));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 命令回复；自定义事件经总线兜底打印 `[event]` 并送达观察者插件（payload 文本 `text:hi`）。
    assert!(stdout.contains("[MCDR] emitted"), "stdout={stdout}");
    assert!(
        stdout.contains("[event] demo:hello | hi"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] demo:hello"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("[plugin:obs] text:hi"), "stdout={stdout}");
    assert!(
        stdout.contains("[plugin:obs] event-time-ok"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    assert!(stdout.contains("exit code: 0"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&run_dir);
}

fn p4_files_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p4_files.wat"
    ))
    .expect("valid p4_files WAT")
}

#[test]
fn cmd_writes_plugin_sandbox_files() {
    let dir = init_dir("p4-files-cmd");
    write_dev_plugin_with_permissions(
        &dir,
        "p4files",
        "1.0.0",
        &[],
        &["command.register", "files.read", "files.write"],
        &p4_files_plugin_wasm(),
    );

    // `cmd`：`plugin reloadall` 触发 on_load → 写 `<node>/data/p4files/files/notes/a.txt`。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    let path = dir
        .join("data")
        .join("p4files")
        .join("files")
        .join("notes")
        .join("a.txt");
    assert_eq!(fs::read_to_string(&path).unwrap_or_default(), "hello file");

    // 第二次 cmd：重跑保留（覆盖写入）。
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    assert!(
        out.status.success(),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "hello file");
    let _ = fs::remove_dir_all(&dir);
}

fn p5_player_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p5_player.wat"
    ))
    .expect("valid p5_player WAT")
}

#[test]
fn run_player_info_reads_usercache_and_online_list() {
    let dir = temp_dir("p5-player-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 服务端 usercache.json（名称 ↔ UUID；服务端工作目录默认是节点目录）。
    fs::write(
        dir.join("usercache.json"),
        r#"[{"name":"Alice","uuid":"11111111-2222-3333-4444-555555555555","expiresOn":"2030-01-01T00:00:00Z"}]"#,
    )
    .unwrap();
    write_dev_plugin_with_permissions(
        &dir,
        "p5player",
        "1.0.0",
        &[],
        &["command.register"],
        &p5_player_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    // 加入前：Alice 未在线，但 usercache 提供 UUID。
    stdin.write_all(b"!!who\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    // 假服务端输出玩家加入 → 节点解析 `mcdr.player_joined` 并更新在线列表。
    stdin.write_all(b"println Alice joined the game\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1800));
    stdin.write_all(b"!!who\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin.write_all(b"!!ghost\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(700));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    assert!(
        stdout.contains(
            r#"[MCDR] {"name":"Alice","uuid":"11111111-2222-3333-4444-555555555555","online":false}"#
        ),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains(
            r#"[MCDR] {"name":"Alice","uuid":"11111111-2222-3333-4444-555555555555","online":true}"#
        ),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains(r#"[MCDR] {"name":"Ghost","uuid":null,"online":false}"#),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn p6_permission_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p6_permission.wat"
    ))
    .expect("valid p6_permission WAT")
}

#[test]
fn run_emits_permission_changed_event() {
    let dir = temp_dir("p6-perm-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 插件加载时 permission_set("Alice", 2=helper) → 主循环应用后权限快照变化 → 派发事件。
    write_dev_plugin_with_permissions(
        &dir,
        "p6perm",
        "1.0.0",
        &[],
        &["permission.write"],
        &p6_permission_plugin_wasm(),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "obs",
        "1.0.0",
        &[],
        &["event.listen"],
        &event_logger_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 完整载荷经 CLI 打印机输出；观察者插件收到事件名与截断的载荷前缀。
    assert!(
        stdout.contains(
            "[event] atlas.permission_changed | {\"default_level\":\"user\",\"default_changed\":false,\"players\":[{\"name\":\"Alice\",\"level\":\"helper\"}]}"
        ),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] atlas.permission_changed"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] text:{\"default_level\":\"user\""),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] event-time-ok"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("服务端已停止"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

fn p8_fixture_wasm(file: &str) -> Vec<u8> {
    let path = format!("../../atlas-plugin/tests/fixtures/{file}");
    let source = match file {
        "p8_modify.wat" => include_str!("../../atlas-plugin/tests/fixtures/p8_modify.wat"),
        "p8_cancel.wat" => include_str!("../../atlas-plugin/tests/fixtures/p8_cancel.wat"),
        other => panic!("unknown fixture {other} ({path})"),
    };
    wat::parse_str(source).expect("valid p8 fixture WAT")
}

#[test]
fn run_event_modification_reaches_printer_and_observer() {
    let dir = temp_dir("p8-modify-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 插件按名字顺序加载：a_patch 先于 obs（obs 看到修改后的 Info.message；CLI 打印同样看到）。
    write_dev_plugin_with_permissions(
        &dir,
        "a_patch",
        "1.0.0",
        &[],
        &["event.listen"],
        &p8_fixture_wasm("p8_modify.wat"),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "obs",
        "1.0.0",
        &[],
        &["event.listen"],
        &event_logger_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 插件先于内置监听器（优先级 500 < 1000）：修改后的消息到达 CLI 打印与观察者。
    assert!(
        stdout.contains("[event] mcdr.general_info | patched-from-plugin"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] info:patched-from-plugin"),
        "stdout={stdout}"
    );
    assert!(
        !stdout.contains("[event] mcdr.general_info | Fake server started"),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_event_global_cancel_skips_printer_and_later_plugins() {
    let dir = temp_dir("p8-cancel-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "a_cancel",
        "1.0.0",
        &[],
        &["event.listen"],
        &p8_fixture_wasm("p8_cancel.wat"),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "obs",
        "1.0.0",
        &[],
        &["event.listen"],
        &event_logger_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 全局取消：general_info 在插件转发后停止——CLI 打印/日志采集/观察者都收不到。
    assert!(
        !stdout.contains("[event] mcdr.general_info"),
        "stdout={stdout}"
    );
    assert!(
        !stdout.contains("[plugin:obs] mcdr.general_info"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[MCDR] 插件 `a_cancel` 取消了事件 `mcdr.general_info` 的后续插件分发"),
        "stdout={stdout}"
    );
    // 其他事件不受影响：server_start 仍打印并送达观察者。
    assert!(
        stdout.contains("[event] mcdr.server_start"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[plugin:obs] mcdr.server_start"),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn p9_http_on_load_wat(url: &str) -> String {
    format!(
        r#"(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "http_request"
    (func $http (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "GET")
  (data (i32.const 8) "{url}")
  (func (export "atlas_on_load") (result i32)
    (local $len i32)
    i32.const 0
    i32.const 3
    i32.const 8
    i32.const {url_len}
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 1024
    i32.const 262144
    call $http
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 1024
      local.get $len
      call $log
      drop
    end
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))"#,
        url = url,
        url_len = url.len(),
    )
}

#[test]
fn cmd_http_allowed_hosts_from_config() {
    // 本地一次性 HTTP 服务：返回 cli-ok；插件 on_load 通过 http_request 获取并写日志。
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\ncli-ok",
            )
            .unwrap();
        stream.flush().unwrap();
    });
    let url = format!("http://127.0.0.1:{port}/hello");

    let dir = init_dir("p9-http-cmd");
    let config_path = dir.join("config.yml");
    let mut config = fs::read_to_string(&config_path).unwrap_or_default();
    config.push_str("\nhttp_allowed_hosts: 127.0.0.1\n");
    fs::write(&config_path, config).unwrap();
    write_dev_plugin_with_permissions(
        &dir,
        "p9http",
        "1.0.0",
        &[],
        &["http.request"],
        &wat::parse_str(p9_http_on_load_wat(&url)).unwrap(),
    );
    let out = run_cmd(&dir, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains(r#""status":200"#), "stdout={stdout}");
    assert!(stdout.contains(r#""body":"cli-ok""#), "stdout={stdout}");
    server.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

fn p10_fixture_wasm(file: &str) -> Vec<u8> {
    let source = match file {
        "p10_calc.wat" => include_str!("../../atlas-plugin/tests/fixtures/p10_calc.wat"),
        "p10_client.wat" => include_str!("../../atlas-plugin/tests/fixtures/p10_client.wat"),
        other => panic!("unknown p10 fixture {other}"),
    };
    wat::parse_str(source).expect("valid p10 fixture WAT")
}

#[test]
fn run_plugin_rpc_call_and_reply() {
    let dir = temp_dir("p10-rpc-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "calc",
        "1.0.0",
        &[],
        &["rpc.export"],
        &p10_fixture_wasm("p10_calc.wat"),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "client",
        "1.0.0",
        &[],
        &["command.register", "rpc.call", "event.listen"],
        &p10_fixture_wasm("p10_client.wat"),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!rpc\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1200));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    // 命令回复；控制循环处理 RPC 并把 `atlas.rpc_reply` 直接投递给调用方（client 记录事件名与载荷）。
    assert!(stdout.contains("[MCDR] queued"), "stdout={stdout}");
    assert!(
        stdout.contains("[plugin:client] atlas.rpc_reply"),
        "stdout={stdout}"
    );
    assert!(
        stdout
            .contains(r#"[plugin:client] text:{"id":1,"from":"calc","ok":true,"payload":"ping"}"#),
        "stdout={stdout}"
    );
    assert!(!stdout.contains("RPC 调用失败"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

fn p11_async_wat(url: &str) -> String {
    format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "http_request_async"
    (func $http (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "go")
  (data (i32.const 12) "go async")
  (data (i32.const 40) "GET")
  (data (i32.const 48) "{url}")
  (data (i32.const 512) "queued")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 2
    i32.const 12
    i32.const 8
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 40
    i32.const 3
    i32.const 48
    i32.const {url_len}
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 0
    call $http
    drop
    i32.const 512
    i32.const 6
    call $reply
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (local $len i32)
    i64.const 0
    i32.const 0
    i32.const 256
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 256
      local.get $len
      call $log
      drop
    end
    i64.const 1
    i32.const 0
    i32.const 320
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 320
      local.get $len
      call $log
      drop
    end
    i32.const 0))"#,
        url = url,
        url_len = url.len(),
    )
}

#[test]
fn run_async_http_delivers_response_event() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(250));
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\ncli-async",
            )
            .unwrap();
        stream.flush().unwrap();
    });
    let url = format!("http://127.0.0.1:{port}/async");
    let dir = temp_dir("p11-async-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let config_path = dir.join("config.yml");
    let mut config = fs::read_to_string(&config_path).unwrap_or_default();
    config.push_str("\nhttp_allowed_hosts: 127.0.0.1\n");
    fs::write(&config_path, config).unwrap();
    write_dev_plugin_with_permissions(
        &dir,
        "client",
        "1.0.0",
        &[],
        &["command.register", "http.request", "event.listen"],
        &wat::parse_str(p11_async_wat(&url)).unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nhttp_allowed_hosts: 127.0.0.1\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!go\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    assert!(stdout.contains("[MCDR] queued"), "stdout={stdout}");
    assert!(
        stdout.contains("[plugin:client] atlas.http_response"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains(r#"[plugin:client] text:{"id":1,"ok":true,"response":{"status":200"#),
        "stdout={stdout}"
    );
    server.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

fn p13_fixture_wasm(file: &str) -> Vec<u8> {
    let source = match file {
        "p13_lib.wat" => include_str!("../../atlas-plugin/tests/fixtures/p13_lib.wat"),
        "p13_lib_v2.wat" => include_str!("../../atlas-plugin/tests/fixtures/p13_lib_v2.wat"),
        "p13_client.wat" => include_str!("../../atlas-plugin/tests/fixtures/p13_client.wat"),
        other => panic!("unknown p13 fixture {other}"),
    };
    wat::parse_str(source).expect("valid p13 fixture WAT")
}

#[test]
fn run_library_plugin_rpc_and_hot_reload() {
    let dir = temp_dir("p13-lib-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "lib",
        "1.0.0",
        &[],
        &["rpc.export"],
        &p13_fixture_wasm("p13_lib.wat"),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "client",
        "1.0.0",
        &[],
        &["command.register", "rpc.call", "event.listen"],
        &p13_fixture_wasm("p13_client.wat"),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();

    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!rpc\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1000));
    // 热更新库插件文件并 reloadall；再次调用应得到新回复。
    fs::write(
        dir.join("plugins").join("lib").join("plugin.wasm"),
        p13_fixture_wasm("p13_lib_v2.wat"),
    )
    .unwrap();
    stdin.write_all(b"!!atlas plugin reloadall\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(2000));
    stdin.write_all(b"!!rpc\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(1000));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    assert!(
        stdout
            .contains(r#"[plugin:client] text:{"id":1,"from":"lib","ok":true,"payload":"lib-v1"}"#),
        "stdout={stdout}"
    );
    assert!(
        stdout
            .contains(r#"[plugin:client] text:{"id":2,"from":"lib","ok":true,"payload":"lib-v2"}"#),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn p15_cbor_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p15_cbor.wat"
    ))
    .expect("valid p15_cbor WAT")
}

#[test]
fn run_cbor_custom_event_payload() {
    let dir = temp_dir("p15-cbor-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "cbor_emit",
        "1.0.0",
        &[],
        &["command.register", "event.listen"],
        &p15_cbor_plugin_wasm(),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "obs",
        "1.0.0",
        &[],
        &["event.listen"],
        &event_logger_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!cbor\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[MCDR] cbor-ok"), "stdout={stdout}");
    assert!(
        stdout.contains("[event] demo:cbor | cbor:a1616101"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("[plugin:obs] demo:cbor"), "stdout={stdout}");
    assert!(
        stdout.contains("[plugin:obs] cbor:a1616101"),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn p16_sysinfo_plugin_wasm() -> Vec<u8> {
    wat::parse_str(include_str!(
        "../../atlas-plugin/tests/fixtures/p16_sysinfo.wat"
    ))
    .expect("valid p16_sysinfo WAT")
}

#[test]
fn run_sysinfo_host_api() {
    let dir = temp_dir("p16-sysinfo-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "p16",
        "1.0.0",
        &[],
        &["command.register", "system.read"],
        &p16_sysinfo_plugin_wasm(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!sysinfo\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[MCDR] {"), "stdout={stdout}");
    assert!(stdout.contains("\"hostname\":"), "stdout={stdout}");
    assert!(stdout.contains("\"uptime_seconds\":"), "stdout={stdout}");
    assert!(stdout.contains("\"node\":"), "stdout={stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_signature_config_policy_and_trust_file() {
    let dir = temp_dir("p18-sig-config");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "sig",
        "1.0.0",
        &[],
        &["command.register"],
        &wat::parse_str(
            r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ping")
  (data (i32.const 12) "ping")
  (data (i32.const 32) "pong")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 4
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 4
    call $reply
    drop
    i32.const 0))"#,
        )
        .unwrap(),
    );
    // 信任根通过 config.yml 配置（相对节点目录）；enforce 下未签名开发插件被拒绝加载。
    fs::write(
        dir.join("trust.txt"),
        format!("# test trust\ntrusted {}\n", "11".repeat(32)),
    )
    .unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nsignature_policy: enforce\ntrust_file: trust.txt\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("签名校验未通过") || stderr.contains("签名校验未通过"),
        "stdout={stdout}\nstderr={stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn storage_stats_and_prune_quota_and_orphans() {
    let dir = temp_dir("p19-storage");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 配置：缓存配额 1 MiB；数据配额 1 MiB；关闭启动清理以便断言 prune。
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nplugin_data_quota_mb: 1\ncache_quota_mb: 1\ncache_max_age_seconds: 604800\ncache_cleanup_on_start: false\n"
        ),
    )
    .unwrap();
    // 缓存 3×400 KiB + repo 100 KiB = 1.3 MiB > 1 MiB。
    let cache = dir.join(".atlas").join("cache");
    fs::create_dir_all(cache.join("repo")).unwrap();
    for name in ["a.bin", "b.bin", "c.bin"] {
        fs::write(cache.join(name), vec![0u8; 400 * 1024]).unwrap();
    }
    fs::write(cache.join("repo").join("meta.bin"), vec![0u8; 100 * 1024]).unwrap();
    // 数据目录：keep（有插件）+ orphan（无插件）。
    let data = dir.join("data");
    fs::create_dir_all(data.join("keep")).unwrap();
    fs::create_dir_all(data.join("orphan")).unwrap();
    fs::write(data.join("keep").join("store.json"), b"{}").unwrap();
    fs::write(data.join("orphan").join("big.bin"), vec![0u8; 2048]).unwrap();
    let plugin_dir = dir.join("plugins").join("keep");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("manifest.yml"),
        "id: keep\nversion: 1.0.0\nentry: plugin.wasm\npermissions: []\ndependencies: []\n",
    )
    .unwrap();

    // stats：报告目录/占用/配额。
    let stats = Command::new(bin())
        .args(["storage", "stats", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        stats.status.success(),
        "{}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats_out = String::from_utf8_lossy(&stats.stdout);
    assert!(stats_out.contains("data dir:"), "{stats_out}");
    assert!(stats_out.contains("keep: 1 files, 2 bytes"), "{stats_out}");
    assert!(
        stats_out.contains("orphan: 1 files, 2048 bytes"),
        "{stats_out}"
    );
    assert!(
        stats_out.contains("plugin_data_quota: 1048576 bytes/plugin"),
        "{stats_out}"
    );
    assert!(stats_out.contains("cache dir:"), "{stats_out}");
    assert!(
        stats_out.contains("cache_quota: 1048576 bytes"),
        "{stats_out}"
    );

    // prune（默认只清缓存）：删除最旧文件直到 ≤ 1 MiB；repo/meta 也可能被清。
    let prune = Command::new(bin())
        .args(["storage", "prune", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        prune.status.success(),
        "{}",
        String::from_utf8_lossy(&prune.stderr)
    );
    let prune_out = String::from_utf8_lossy(&prune.stdout);
    assert!(prune_out.contains("cache: removed"), "{prune_out}");
    let mut cache_bytes = 0u64;
    for entry in walk_files(&cache) {
        cache_bytes += fs::metadata(&entry).unwrap().len();
    }
    assert!(cache_bytes <= 1024 * 1024, "cache_bytes={cache_bytes}");
    assert!(
        data.join("orphan").exists(),
        "orphan must not be removed without flag"
    );

    // prune --data-orphans：删除 orphan、保留 keep。
    let prune2 = Command::new(bin())
        .args(["storage", "prune", "--dir"])
        .arg(&dir)
        .args(["--data-orphans"])
        .output()
        .unwrap();
    assert!(
        prune2.status.success(),
        "{}",
        String::from_utf8_lossy(&prune2.stderr)
    );
    let prune2_out = String::from_utf8_lossy(&prune2.stdout);
    assert!(prune2_out.contains("orphan"), "{prune2_out}");
    assert!(!data.join("orphan").exists());
    assert!(data.join("keep").exists());
    let _ = fs::remove_dir_all(&dir);
}

fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk_files(&path));
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    out
}

#[test]
fn run_plugin_data_quota_from_config() {
    let dir = temp_dir("p19-quota-run");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 600,000 字节数据写两次：单插件数据配额 1 MiB → 第二次 -5。
    let big = "x".repeat(600_000);
    let wat = format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write" (func $file_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 16)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "write")
  (data (i32.const 16) "write big")
  (data (i32.const 48) "a.bin")
  (data (i32.const 56) "b.bin")
  (data (i32.const 64) "w1-ok")
  (data (i32.const 72) "w1-fail")
  (data (i32.const 80) "w2-ok")
  (data (i32.const 88) "w2-fail")
  (data (i32.const 1024) "{big}")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 5
    i32.const 16
    i32.const 9
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 48
    i32.const 5
    i32.const 1024
    i32.const 600000
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 64
      i32.const 5
      call $reply
      drop
    else
      i32.const 72
      i32.const 7
      call $reply
      drop
    end
    i32.const 56
    i32.const 5
    i32.const 1024
    i32.const 600000
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 80
      i32.const 5
      call $reply
      drop
    else
      i32.const 88
      i32.const 7
      call $reply
      drop
    end
    i32.const 0))"#,
        big = big
    );
    write_dev_plugin_with_permissions(
        &dir,
        "quota",
        "1.0.0",
        &[],
        &["command.register", "files.write"],
        &wat::parse_str(wat).unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nplugin_data_quota_mb: 1\ncache_cleanup_on_start: false\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!write\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(900));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[MCDR] w1-ok"), "stdout={stdout}");
    assert!(stdout.contains("[MCDR] w2-fail"), "stdout={stdout}");
    let files = dir.join("data").join("quota").join("files");
    assert_eq!(fs::metadata(files.join("a.bin")).unwrap().len(), 600_000);
    assert!(!files.join("b.bin").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_scan_report_strict_and_output_file() {
    let dir = temp_dir("p20-migrate");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());

    let listener_wat = r#"(module
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32) i32.const 0))"#;
    let write_plugin = |name: &str, manifest: &str, wasm: &[u8]| {
        let plugin_dir = dir.join("plugins").join(name);
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(plugin_dir.join("manifest.yml"), manifest).unwrap();
        fs::write(plugin_dir.join("plugin.wasm"), wasm).unwrap();
    };
    write_plugin(
        "good",
        "id: good\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\n",
        &wat::parse_str(listener_wat).unwrap(),
    );
    write_plugin(
        "missing_dep",
        "id: missing_dep\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies:\n  - \"base@^1.0.0\"\n",
        &wat::parse_str(listener_wat).unwrap(),
    );
    let unmapped_wat = r#"(module
  (import "atlas" "future_api" (func $future (result i32)))
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32) i32.const 0))"#;
    write_plugin(
        "unmapped",
        "id: unmapped\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\n",
        &wat::parse_str(unmapped_wat).unwrap(),
    );
    let legacy_wat = r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "legacy")
  (data (i32.const 16) "legacy demo")
  (data (i32.const 32) "ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 6
    i32.const 16
    i32.const 11
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 2
    call $reply
    drop
    i32.const 0))"#;
    write_plugin(
        "legacy",
        "id: legacy\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [command.register]\ndependencies: []\n",
        &wat::parse_str(legacy_wat).unwrap(),
    );
    // Python 单文件插件：MCDR API 未映射。
    fs::write(
        dir.join("plugins").join("py_old.py"),
        "from mcdreforged.api.all import *\n\n@event_listener('mcdr.general_info')\ndef on_info(server, info):\n    server.tell(info.player, 'hi')\n\n@command('!!old')\ndef on_command(source, context):\n    source.reply('ok')\n",
    )
    .unwrap();

    let report_path = dir.join("migration-report.txt");
    let scan = Command::new(bin())
        .args(["--developer-mode", "migrate", "scan", "--dir"])
        .arg(&dir)
        .arg("--output")
        .arg(&report_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&scan.stdout);
    let stderr = String::from_utf8_lossy(&scan.stderr);
    assert_eq!(
        scan.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("Atlas 迁移预检报告（FR-EVO-03"), "{stdout}");
    assert!(
        stdout.contains("静态扫描，不加载插件、不启动服务端"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[high] missing_dep (native, v1.0.0)"),
        "{stdout}"
    );
    assert!(stdout.contains("缺失依赖：base@^1.0.0"), "{stdout}");
    assert!(
        stdout.contains("[high] unmapped (native, v1.0.0)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("未映射 API：`atlas.future_api`"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[medium] legacy (native, v1.0.0)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("旧 ABI `atlas.register_command`"),
        "{stdout}"
    );
    assert!(stdout.contains("[high] py_old (python)"), "{stdout}");
    assert!(stdout.contains("MCDR Python API 导入"), "{stdout}");
    assert!(stdout.contains("未映射 API：`event_listener`"), "{stdout}");
    // 开发目录未签名：warn 策略下记 medium（不是 high），无其他发现。
    assert!(
        stdout.contains("[medium] good (native, v1.0.0)"),
        "{stdout}"
    );
    assert!(!stdout.contains("[high] good "), "{stdout}");
    assert!(stdout.contains("总体风险：high"), "{stdout}");
    let written = fs::read_to_string(&report_path).expect("report written");
    assert!(
        written.contains("Atlas 迁移预检报告（FR-EVO-03"),
        "{written}"
    );
    assert!(written.contains("汇总：high="), "{written}");
    assert!(stdout.contains("report: "), "{stdout}");

    // --strict：存在 high → 退出 1。
    let strict = Command::new(bin())
        .args(["--developer-mode", "migrate", "scan", "--dir"])
        .arg(&dir)
        .args(["--strict"])
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(1));
    // 不支持子命令 → 2。
    let bad = Command::new(bin())
        .args(["migrate", "other", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_debug_http_loopback_auth_and_status() {
    // 选一个临时回环端口（先绑定再释放；仅测试用）。
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = temp_dir("p21-debug-http");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "good",
        "1.0.0",
        &[],
        &["event.listen"],
        &wat::parse_str(
            "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\ndeveloper_mode: true\ndebug_http_enabled: true\ndebug_http_bind: 127.0.0.1:{port}\ndebug_http_token: test-token\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));

    let addr = format!("127.0.0.1:{port}");
    // 无 token → 401；错误 token → 401。
    let (status, _body) = debug_http_request(&addr, "GET", "/status", None);
    assert_eq!(status, 401);
    let (status, _body) = debug_http_request(&addr, "GET", "/status", Some("wrong"));
    assert_eq!(status, 401);
    // 正确 token → /status 含实时快照（服务端运行 + 插件已加载）；/plugins 含插件 ID。
    let (status, body) = debug_http_request(&addr, "GET", "/status", Some("test-token"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"running\":true"), "{body}");
    assert!(body.contains("\"loaded\":1"), "{body}");
    assert!(body.contains("\"version\":"), "{body}");
    let (status, body) = debug_http_request(&addr, "GET", "/plugins", Some("test-token"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"good\""), "{body}");
    let (status, body) = debug_http_request(&addr, "GET", "/health", Some("test-token"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"status\":\"ok\""), "{body}");
    // 只读：POST → 405；未知路径 → 404。
    let (status, _) = debug_http_request(&addr, "POST", "/status", Some("test-token"));
    assert_eq!(status, 405);
    let (status, _) = debug_http_request(&addr, "GET", "/nope", Some("test-token"));
    assert_eq!(status, 404);

    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains(&format!("[MCDR] 调试口：http://127.0.0.1:{port}")),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn debug_http_request(addr: &str, method: &str, path: &str, token: Option<&str>) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).expect("connect debug http");
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request =
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn run_metrics_prometheus_endpoint() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = temp_dir("p22-metrics");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    // 简单命令插件：`!!ping` → `pong`，用于产生命令耗时与计数。
    write_dev_plugin_with_permissions(
        &dir,
        "metrics_plugin",
        "1.0.0",
        &[],
        &["command.register", "event.listen"],
        &wat::parse_str(
            r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ping")
  (data (i32.const 12) "ping")
  (data (i32.const 32) "pong")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 4
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32) i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 4
    call $reply
    drop
    i32.const 0))"#,
        )
        .unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nmetrics_enabled: true\nmetrics_bind: 127.0.0.1:{port}\nmetrics_token: metrics-secret\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!ping\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(600));

    let addr = format!("127.0.0.1:{port}");
    let (status, _) = debug_http_request(&addr, "GET", "/metrics", None);
    assert_eq!(status, 401);
    let (status, body) = debug_http_request(&addr, "GET", "/metrics", Some("metrics-secret"));
    assert_eq!(status, 200, "{body}");
    for needle in [
        "atlas_queue_depth{queue=\"log_report\"}",
        "atlas_queue_depth{queue=\"link_outbox\"}",
        "atlas_event_dispatch_latency_seconds{quantile=\"0.5\"}",
        "atlas_event_dispatch_latency_seconds{quantile=\"0.9\"}",
        "atlas_event_dispatch_latency_seconds{quantile=\"0.99\"}",
        "atlas_plugin_event_duration_seconds_sum",
        "atlas_plugin_command_duration_seconds_sum",
        "atlas_plugin_command_duration_seconds_count 1",
        "atlas_plugin_traps_total 0",
        "atlas_log_lines_total",
        "atlas_log_lines_per_second",
        "atlas_link_connected 0",
        "atlas_link_state{state=\"offline\"} 1",
        "atlas_link_reconnect_attempts_total",
        "atlas_plugins_loaded 1",
    ] {
        assert!(body.contains(needle), "missing {needle}\n{body}");
    }
    let (status, _) = debug_http_request(&addr, "POST", "/metrics", Some("metrics-secret"));
    assert_eq!(status, 405);
    let (status, _) = debug_http_request(&addr, "GET", "/nope", Some("metrics-secret"));
    assert_eq!(status, 404);

    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains(&format!(
            "[MCDR] 指标导出：http://127.0.0.1:{port}/metrics（Prometheus 文本格式）"
        )),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_audit_log_verify_export_and_tamper() {
    let dir = temp_dir("p23-audit");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "ping",
        "1.0.0",
        &[],
        &["command.register"],
        &wat::parse_str(
            r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ping")
  (data (i32.const 12) "ping")
  (data (i32.const 32) "pong")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 4
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 4
    call $reply
    drop
    i32.const 0))"#,
        )
        .unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\naudit_retention_days: 30\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin.write_all(b"!!atlas plugin list\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(500));
    stdin.write_all(b"!!ping\n").unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    // 审计日志存在且包含控制台命令记录。
    let audit_log = dir.join("logs").join("audit.log");
    let text = fs::read_to_string(&audit_log).expect("audit.log written");
    assert!(text.contains("\"action\":\"console.command\""), "{text}");
    assert!(text.contains("!!atlas plugin list"), "{text}");
    assert!(text.contains("\"source\":\"console\""), "{text}");
    assert!(text.contains("\"prev_hash\":\"0000000000000000"), "{text}");

    // verify：哈希链完整 → 退出 0。
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    let verify_out = String::from_utf8_lossy(&verify.stdout);
    let verify_err = String::from_utf8_lossy(&verify.stderr);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "out={verify_out}\nerr={verify_err}"
    );
    assert!(verify_out.contains("audit verify: ok"), "{verify_out}");

    // tail / export。
    let tail = Command::new(bin())
        .args(["audit", "tail", "--dir"])
        .arg(&dir)
        .args(["--n", "10"])
        .output()
        .unwrap();
    let tail_out = String::from_utf8_lossy(&tail.stdout);
    assert!(tail.status.success());
    assert!(tail_out.contains("action=console.command"), "{tail_out}");
    let csv_path = dir.join("audit.csv");
    let export = Command::new(bin())
        .args(["audit", "export", "--dir"])
        .arg(&dir)
        .args(["--format", "csv", "--output"])
        .arg(&csv_path)
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let csv = fs::read_to_string(&csv_path).unwrap();
    assert!(
        csv.starts_with(
            "seq,ts,source,actor,principal,action,target,result,event_id,trace_id,prev_hash,hash"
        ),
        "{csv}"
    );
    assert!(csv.contains("console.command"), "{csv}");

    // 篡改 → verify 失败并指出哈希不匹配。
    let tampered = text.replacen("!!atlas plugin list", "!!atlas plugin unload", 1);
    fs::write(&audit_log, tampered).unwrap();
    let verify2 = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(verify2.status.code(), Some(1));
    let verify2_err = String::from_utf8_lossy(&verify2.stderr);
    assert!(verify2_err.contains("哈希不匹配"), "{verify2_err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_config_legacy_dry_run_apply_and_auto_on_run() {
    let dir = temp_dir("p24-migrate-config");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    let legacy_config = format!(
        "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nplugin_directories:\n  - plugins\n"
    );
    fs::write(dir.join("config.yml"), &legacy_config).unwrap();
    // .atlas/node.yml 也去掉 schema_version，模拟旧配置。
    let node_yml = dir.join(".atlas").join("node.yml");
    if let Ok(text) = fs::read_to_string(&node_yml) {
        let legacy = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("schema_version:"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&node_yml, legacy + "\n").unwrap();
    }

    // dry-run：只报告计划，不改文件、不产生备份。
    let dry = Command::new(bin())
        .args(["migrate", "config", "--dir"])
        .arg(&dir)
        .args(["--dry-run"])
        .output()
        .unwrap();
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert_eq!(dry.status.code(), Some(0), "out={dry_out}\nerr={dry_err}");
    assert!(dry_out.contains("schema_version=0 → 1"), "{dry_out}");
    assert_eq!(
        fs::read_to_string(dir.join("config.yml")).unwrap(),
        legacy_config
    );
    assert!(!fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().contains(".bak.")));

    // 应用：备份 + 原子替换 + schema_version=1 + 保留原有键。
    let apply = Command::new(bin())
        .args(["migrate", "config", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    let apply_out = String::from_utf8_lossy(&apply.stdout);
    let apply_err = String::from_utf8_lossy(&apply.stderr);
    assert_eq!(
        apply.status.code(),
        Some(0),
        "out={apply_out}\nerr={apply_err}"
    );
    assert!(apply_out.contains("schema_version 0 → 1"), "{apply_out}");
    assert!(apply_out.contains("备份"), "{apply_out}");
    let migrated = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(migrated.contains("schema_version: 1"), "{migrated}");
    assert!(migrated.contains("plugin_directories:"), "{migrated}");
    let backups: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("config.yml.bak."))
        })
        .collect();
    assert!(!backups.is_empty(), "expected config backup");
    let backup_text = fs::read_to_string(&backups[0]).unwrap();
    assert!(!backup_text.contains("schema_version"), "{backup_text}");

    // 再次 dry-run：无需迁移。
    let dry2 = Command::new(bin())
        .args(["migrate", "config", "--dir"])
        .arg(&dir)
        .args(["--dry-run"])
        .output()
        .unwrap();
    let dry2_out = String::from_utf8_lossy(&dry2.stdout);
    assert!(dry2_out.contains("无需迁移"), "{dry2_out}");

    // 未来版本：拒绝且不修改文件。
    let future = "schema_version: 99\nhandler: vanilla\n";
    fs::write(dir.join("config.yml"), future).unwrap();
    let rejected = Command::new(bin())
        .args(["migrate", "config", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(1));
    let rejected_err = String::from_utf8_lossy(&rejected.stderr);
    assert!(rejected_err.contains("高于当前支持版本"), "{rejected_err}");
    assert_eq!(fs::read_to_string(dir.join("config.yml")).unwrap(), future);

    // run 自动迁移旧配置：启动成功并写回 schema_version。
    fs::write(dir.join("config.yml"), &legacy_config).unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    let after_run = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(after_run.contains("schema_version: 1"), "{after_run}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn upgrade_check_backup_plan_and_rollback() {
    let dir = temp_dir("p25-upgrade");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    let legacy_config = format!(
        "handler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nplugin_directories:\n  - plugins\n"
    );
    fs::write(dir.join("config.yml"), &legacy_config).unwrap();
    write_dev_plugin_with_permissions(
        &dir,
        "good",
        "1.0.0",
        &[],
        &["event.listen"],
        &wat::parse_str(
            "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap(),
    );

    // check：旧 schema 待迁移（warn）+ 未签名插件（warn）→ 无 block，默认退出 0；--strict 退出 1。
    let check = Command::new(bin())
        .args(["upgrade", "check", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    let check_out = String::from_utf8_lossy(&check.stdout);
    assert_eq!(
        check.status.code(),
        Some(0),
        "out={check_out}\nerr={}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(check_out.contains("Atlas 升级前自检报告"), "{check_out}");
    assert!(check_out.contains("[warn] config_schema"), "{check_out}");
    assert!(check_out.contains("[ok] protocol"), "{check_out}");
    let strict = Command::new(bin())
        .args(["upgrade", "check", "--dir"])
        .arg(&dir)
        .args(["--strict"])
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(1));
    // 目标协议不兼容 → block。
    let bad_proto = Command::new(bin())
        .args(["upgrade", "check", "--dir"])
        .arg(&dir)
        .args(["--target-protocol", "2.0"])
        .output()
        .unwrap();
    let bad_proto_out = String::from_utf8_lossy(&bad_proto.stdout);
    assert_eq!(bad_proto.status.code(), Some(1));
    assert!(
        bad_proto_out.contains("[block] protocol"),
        "{bad_proto_out}"
    );

    // plan：脚本化步骤 + 回滚 + 清理清单。
    let plan = Command::new(bin())
        .args(["upgrade", "plan", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    let plan_out = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success());
    for needle in [
        "upgrade backup",
        "upgrade check",
        "upgrade rollback",
        "迁移期产生文件清理清单",
    ] {
        assert!(plan_out.contains(needle), "missing {needle}\n{plan_out}");
    }

    // backup：配置备份 + backup.json。
    let backup_dir = temp_dir("p25-upgrade-backup");
    let backup = Command::new(bin())
        .args(["upgrade", "backup", "--dir"])
        .arg(&dir)
        .args(["--output"])
        .arg(&backup_dir)
        .output()
        .unwrap();
    let backup_out = String::from_utf8_lossy(&backup.stdout);
    assert!(
        backup.status.success(),
        "out={backup_out}\nerr={}",
        String::from_utf8_lossy(&backup.stderr)
    );
    assert!(backup_out.contains("backup:"), "{backup_out}");
    assert!(backup_dir.join("config.yml").is_file());
    assert!(backup_dir.join("permission.yml").is_file());
    assert!(backup_dir.join("backup.json").is_file());
    // 再次备份到非空目录 → 失败。
    let backup2 = Command::new(bin())
        .args(["upgrade", "backup", "--dir"])
        .arg(&dir)
        .args(["--output"])
        .arg(&backup_dir)
        .output()
        .unwrap();
    assert_eq!(backup2.status.code(), Some(1));

    // 修改现场 → rollback 恢复配置。
    fs::write(
        dir.join("config.yml"),
        "schema_version: 1\nhandler: vanilla\nserver_start_command: changed\n",
    )
    .unwrap();
    let rollback = Command::new(bin())
        .args(["upgrade", "rollback", "--dir"])
        .arg(&dir)
        .args(["--backup"])
        .arg(&backup_dir)
        .output()
        .unwrap();
    assert!(
        rollback.status.success(),
        "{}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    let rollback_out = String::from_utf8_lossy(&rollback.stdout);
    assert!(
        rollback_out.contains("rollback: 已恢复 config.yml"),
        "{rollback_out}"
    );
    let restored = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(restored.contains(&server_command), "{restored}");
    assert!(!restored.contains("changed"), "{restored}");

    // 高风险的未映射导入插件 → block。
    let bad_dir = dir.join("plugins").join("bad");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(
        bad_dir.join("manifest.yml"),
        "id: bad\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\n",
    )
    .unwrap();
    fs::write(
        bad_dir.join("plugin.wasm"),
        wat::parse_str(
            r#"(module
  (import "atlas" "future_api" (func $future (result i32)))
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32) i32.const 0))"#,
        )
        .unwrap(),
    )
    .unwrap();
    let blocked = Command::new(bin())
        .args(["upgrade", "check", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    let blocked_out = String::from_utf8_lossy(&blocked.stdout);
    assert_eq!(blocked.status.code(), Some(1));
    assert!(blocked_out.contains("[block] plugins"), "{blocked_out}");
    assert!(blocked_out.contains("bad"), "{blocked_out}");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&backup_dir);
}

#[test]
fn run_health_and_readiness_probes() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = temp_dir("p27-health");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "probe_plugin",
        "1.0.0",
        &[],
        &["event.listen"],
        &wat::parse_str(
            "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap(),
    );
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nhealth_enabled: true\nhealth_bind: 127.0.0.1:{port}\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));

    let addr = format!("127.0.0.1:{port}");
    // 存活探针：进程存活即可 200。
    let (status, body) = debug_http_request(&addr, "GET", "/healthz", None);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"status\":\"ok\""), "{body}");
    // 就绪探针：主循环已启动 → 200，并带服务端/插件状态。
    let (status, body) = debug_http_request(&addr, "GET", "/readyz", None);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"status\":\"ready\""), "{body}");
    assert!(body.contains("\"server_running\":true"), "{body}");
    assert!(body.contains("\"plugins_loaded\":1"), "{body}");
    // 只读：POST → 405；未知路径 → 404。
    let (status, _) = debug_http_request(&addr, "POST", "/healthz", None);
    assert_eq!(status, 405);
    let (status, _) = debug_http_request(&addr, "GET", "/nope", None);
    assert_eq!(status, 404);

    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains(&format!(
            "[MCDR] 健康探针：http://127.0.0.1:{port}/healthz（就绪：/readyz；仅回环）"
        )),
        "stdout={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn developer_mode_hides_and_gates_dev_tools() {
    let dir = temp_dir("p30-devmode-tools");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    write_dev_plugin_with_permissions(
        &dir,
        "devtool",
        "1.0.0",
        &[],
        &["event.listen"],
        &wat::parse_str(
            "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap(),
    );
    let dev_plugin = dir.join("plugins").join("devtool");
    let packed = dir.join("devtool.atlas");

    // 默认（未启用开发者模式）：开发工具隐藏且被拒绝（退出 2，统一提示）。
    let pack_denied = Command::new(bin())
        .args(["plugin", "pack"])
        .arg(&dev_plugin)
        .args(["--output"])
        .arg(&packed)
        .output()
        .unwrap();
    assert_eq!(pack_denied.status.code(), Some(2));
    let pack_err = String::from_utf8_lossy(&pack_denied.stderr);
    assert!(pack_err.contains("开发者模式"), "{pack_err}");
    assert!(!packed.exists());

    let validate_denied = Command::new(bin())
        .args(["plugin", "validate"])
        .arg(&dev_plugin)
        .output()
        .unwrap();
    assert_eq!(validate_denied.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&validate_denied.stderr).contains("开发者模式"));

    let scan_denied = Command::new(bin())
        .args(["migrate", "scan", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(scan_denied.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&scan_denied.stderr).contains("开发者模式"));

    // 运维/安全命令保持可用：migrate config（dry-run）与 audit tail。
    let migrate_config = Command::new(bin())
        .args(["migrate", "config", "--dir"])
        .arg(&dir)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(migrate_config.status.code(), Some(0));
    let audit_tail = Command::new(bin())
        .args(["audit", "tail", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(audit_tail.status.code(), Some(0));

    // usage：默认不列出开发者命令；--developer-mode 时列出。
    let plain_usage = Command::new(bin()).output().unwrap();
    assert_eq!(plain_usage.status.code(), Some(2));
    let plain_text = String::from_utf8_lossy(&plain_usage.stderr);
    assert!(!plain_text.contains("plugin pack"), "{plain_text}");
    assert!(!plain_text.contains("migrate scan"), "{plain_text}");
    assert!(plain_text.contains("migrate config"), "{plain_text}");
    assert!(
        plain_text.contains("upgrade check|plan|backup|rollback"),
        "{plain_text}"
    );
    let dev_usage = Command::new(bin())
        .arg("--developer-mode")
        .output()
        .unwrap();
    assert_eq!(dev_usage.status.code(), Some(2));
    let dev_text = String::from_utf8_lossy(&dev_usage.stderr);
    assert!(dev_text.contains("plugin pack"), "{dev_text}");
    assert!(dev_text.contains("migrate scan"), "{dev_text}");

    // --developer-mode：pack / validate / migrate scan 可用。
    let pack = Command::new(bin())
        .args(["--developer-mode", "plugin", "pack"])
        .arg(&dev_plugin)
        .args(["--output"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(
        pack.status.success(),
        "{}",
        String::from_utf8_lossy(&pack.stderr)
    );
    assert!(packed.is_file());
    let validate = Command::new(bin())
        .args(["--developer-mode", "plugin", "validate"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(
        validate.status.success(),
        "{}",
        String::from_utf8_lossy(&validate.stderr)
    );
    let validate_out = String::from_utf8_lossy(&validate.stdout);
    assert!(validate_out.contains("valid"), "{validate_out}");
    let scan = Command::new(bin())
        .args(["--developer-mode", "migrate", "scan", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let scan_out = String::from_utf8_lossy(&scan.stdout);
    assert!(scan_out.contains("devtool"), "{scan_out}");

    // 环境变量 ATLAS_DEVELOPER_MODE=1 同样开启。
    let env_validate = Command::new(bin())
        .env("ATLAS_DEVELOPER_MODE", "1")
        .args(["plugin", "validate"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(
        env_validate.status.success(),
        "{}",
        String::from_utf8_lossy(&env_validate.stderr)
    );

    // config.yml developer_mode: true 对 migrate scan --dir 生效（无需 CLI 参数）。
    let config_path = dir.join("config.yml");
    let config_text = fs::read_to_string(&config_path).unwrap();
    let toggled = config_text.replace("developer_mode: false", "developer_mode: true");
    assert_ne!(toggled, config_text, "默认配置应包含 developer_mode: false");
    fs::write(&config_path, toggled).unwrap();
    let scan_config = Command::new(bin())
        .args(["migrate", "scan", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        scan_config.status.success(),
        "{}",
        String::from_utf8_lossy(&scan_config.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn developer_mode_gates_debug_http_interface() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = temp_dir("p30-devmode-debug");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    let config = format!(
        "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\ndebug_http_enabled: true\ndebug_http_bind: 127.0.0.1:{port}\ndebug_http_token: dev-token\n"
    );
    fs::write(dir.join("config.yml"), &config).unwrap();

    // 未启用开发者模式：debug_http_enabled 被拒绝，run 退出 1 且不启动调试口。
    let denied = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(
        denied.status.code(),
        Some(1),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&denied.stdout),
        String::from_utf8_lossy(&denied.stderr)
    );
    let denied_err = String::from_utf8_lossy(&denied.stderr);
    assert!(
        denied_err.contains("debug_http_enabled 需要开发者模式"),
        "{denied_err}"
    );
    assert!(!String::from_utf8_lossy(&denied.stdout).contains("[MCDR] 调试口"));

    // 配置 developer_mode: true 后：调试口正常启动并可访问。
    fs::write(
        dir.join("config.yml"),
        format!("developer_mode: true\n{config}"),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    let addr = format!("127.0.0.1:{port}");
    let (status, body) = debug_http_request(&addr, "GET", "/health", Some("dev-token"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"status\":\"ok\""), "{body}");
    // 开发者模式不降低调试口鉴权：无 token / 错 token 仍 401。
    let (status, _) = debug_http_request(&addr, "GET", "/status", None);
    assert_eq!(status, 401, "开发者模式下无 token 仍应 401");
    let (status, _) = debug_http_request(&addr, "GET", "/status", Some("wrong-token"));
    assert_eq!(status, 401, "开发者模式下错 token 仍应 401");
    let (status, body) = debug_http_request(&addr, "GET", "/status", Some("dev-token"));
    assert_eq!(status, 200, "{body}");
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("[MCDR] 调试口："), "stdout={stdout}");

    // 开发者模式不降低其他安全要求：缺 token、非回环仍拒绝启动（退出 1）。
    let no_token = format!(
        "developer_mode: true\nschema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\ndebug_http_enabled: true\ndebug_http_bind: 127.0.0.1:{port}\n"
    );
    fs::write(dir.join("config.yml"), no_token).unwrap();
    let no_token_out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(no_token_out.status.code(), Some(1));
    let no_token_err = String::from_utf8_lossy(&no_token_out.stderr);
    assert!(
        no_token_err.contains("必须显式配置鉴权 token"),
        "开发者模式不应放宽调试口 token 要求：{no_token_err}"
    );
    let non_loopback = format!(
        "developer_mode: true\nschema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\ndebug_http_enabled: true\ndebug_http_bind: 0.0.0.0:{port}\ndebug_http_token: dev-token\n"
    );
    fs::write(dir.join("config.yml"), non_loopback).unwrap();
    let non_loopback_out = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(non_loopback_out.status.code(), Some(1));
    let non_loopback_err = String::from_utf8_lossy(&non_loopback_out.stderr);
    assert!(
        non_loopback_err.contains("必须绑定回环地址"),
        "开发者模式不应放开非回环绑定：{non_loopback_err}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn developer_mode_grants_no_privileges_and_keeps_signature_policy() {
    let dir = init_dir("p31-dev-boundary");
    // 开启开发者模式（配置文件 + CLI 参数两种方式都验证）。
    let config_path = dir.join("config.yml");
    let config_text = fs::read_to_string(&config_path).unwrap();
    let toggled = config_text.replace("developer_mode: false", "developer_mode: true");
    assert_ne!(toggled, config_text);
    fs::write(&config_path, toggled).unwrap();

    // 1) 不授予管理权限：普通玩家仍被拒绝管理命令。
    let out = run_cmd(&dir, &["--as-player", "Bob", "!!atlas", "status"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("权限不足"), "stdout={stdout}");
    let out = run_cmd(&dir, &["--as-player", "Bob", "!!atlas", "plugin", "list"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("权限不足"));
    // --developer-mode 参数同样不授予权限。
    let flagged = Command::new(bin())
        .args(["--developer-mode", "cmd", "--dir"])
        .arg(&dir)
        .args(["--as-player", "Bob", "!!atlas", "status"])
        .output()
        .unwrap();
    assert_eq!(flagged.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&flagged.stdout).contains("权限不足"));
    // 不能借开发者模式自提权。
    let out = run_cmd(
        &dir,
        &[
            "--as-player",
            "Bob",
            "!!atlas",
            "permission",
            "set",
            "Bob",
            "admin",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("权限不足"));
    // 玩家仍按普通用户（默认等级 user）处理：裸 `!!atlas` 提示需要 admin；权限查询（控制台）仍是 user (1)。
    let out = run_cmd(&dir, &["--as-player", "Bob", "!!atlas"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("至少需要 admin"));
    let out = run_cmd(&dir, &["!!atlas", "permission", "query", "Bob"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("user (1)"), "stdout={stdout}");
    // 权限文件未被开发者模式改动。
    let permission_text = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(!permission_text.contains("Bob"), "{permission_text}");
    // 控制台仍为 owner（原本行为，与开发者模式无关）。
    let out = run_cmd(&dir, &["!!atlas", "status"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("(owner)"));

    // 2) 不降低安全等级：开发者模式下 signature_policy=enforce 仍拒绝未签名插件。
    write_dev_plugin_with_permissions(
        &dir,
        "unsigned_demo",
        "1.0.0",
        &[],
        &["event.listen"],
        &wat::parse_str(
            "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap(),
    );
    let enforce = run_cmd(
        &dir,
        &[
            "--signature-policy",
            "enforce",
            "!!atlas",
            "plugin",
            "reloadall",
        ],
    );
    assert_eq!(enforce.status.code(), Some(1));
    let enforce_stdout = String::from_utf8_lossy(&enforce.stdout);
    assert!(
        enforce_stdout.contains("签名校验未通过") && enforce_stdout.contains("未签名"),
        "stdout={enforce_stdout}"
    );
    // 用 --developer-mode 参数同样不放宽 enforce。
    let enforce_flag = Command::new(bin())
        .args(["--developer-mode", "cmd", "--dir"])
        .arg(&dir)
        .args([
            "--signature-policy",
            "enforce",
            "!!atlas",
            "plugin",
            "reloadall",
        ])
        .output()
        .unwrap();
    assert_eq!(enforce_flag.status.code(), Some(1));
    let enforce_flag_stdout = String::from_utf8_lossy(&enforce_flag.stdout);
    assert!(
        enforce_flag_stdout.contains("签名校验未通过") && enforce_flag_stdout.contains("未签名"),
        "stdout={enforce_flag_stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_self_monitor_logs_and_reports_resources_when_exceeded() {
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("self-monitor");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nself_monitor:\n  enabled: true\n  interval_seconds: 1\n  memory_mb: 1\n  handles: 1\n  disk_mb: 0\n  queue_depth: 0\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // interval=1s；等待至少一次采样并送达模块。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    // 1) 本地日志：控制台 + logs/MCDR.log 均记录超阈值。
    assert!(
        stdout.contains("[self-monitor] 资源超阈值："),
        "stdout={stdout}"
    );
    assert!(stdout.contains("memory_rss_bytes="), "stdout={stdout}");
    let node_log = fs::read_to_string(dir.join("logs").join("MCDR.log")).unwrap();
    assert!(
        node_log.contains("[self-monitor] 资源超阈值："),
        "node_log={node_log}"
    );
    // 2) 上报模块：node.resources@v1（P2，可丢弃），字段沿用 FR-MGR-02 资源占用字段。
    let s = state.lock().unwrap();
    let envelope = s
        .envelopes
        .iter()
        .find(|envelope| envelope.event_type == "node.resources@v1")
        .expect("应收到 node.resources@v1");
    assert_eq!(envelope.droppability, "P2", "资源快照应为 P2（可丢弃）");
    assert_eq!(
        envelope
            .payload
            .get("memory_rss_bytes")
            .and_then(Cbor::as_u64)
            .unwrap_or(0)
            > 1024 * 1024,
        true,
        "payload={:?}",
        envelope.payload
    );
    assert!(envelope
        .payload
        .get("handle_count")
        .and_then(Cbor::as_u64)
        .is_some());
    assert!(envelope
        .payload
        .get("disk_used_bytes")
        .and_then(Cbor::as_u64)
        .is_some());
    assert!(envelope
        .payload
        .get("log_report_queue_depth")
        .and_then(Cbor::as_u64)
        .is_some());
    assert!(envelope
        .payload
        .get("link_outbox_depth")
        .and_then(Cbor::as_u64)
        .is_some());
    assert_eq!(
        envelope
            .payload
            .get("sampled_at")
            .and_then(Cbor::as_u64)
            .is_some(),
        true
    );
    let exceeded = envelope
        .payload
        .get("exceeded")
        .and_then(Cbor::as_array)
        .expect("exceeded 数组");
    assert!(
        exceeded
            .iter()
            .any(|item| item.as_text() == Some("memory_rss_bytes")),
        "exceeded={exceeded:?}"
    );
    let summary = envelope
        .payload
        .get("summary")
        .and_then(Cbor::as_text)
        .unwrap_or("");
    assert!(summary.contains("节点资源超阈值"), "summary={summary}");
    let _ = fs::remove_dir_all(&dir);
}

fn audit_result_counts(dir: &std::path::Path, action: &str, result: &str) -> usize {
    let text = fs::read_to_string(dir.join("logs").join("audit.log")).unwrap_or_default();
    let needle_action = format!("\"action\":\"{action}\"");
    let needle_result = format!("\"result\":\"{result}\"");
    text.lines()
        .filter(|line| line.contains(&needle_action) && line.contains(&needle_result))
        .count()
}

fn run_remote_limit_case(
    tag: &str,
    remote_limits: &str,
    injected: usize,
) -> (
    String,
    String,
    Vec<String>,
    Vec<EventEnvelope>,
    usize,
    usize,
) {
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let mut events = Vec::new();
    for _ in 0..injected {
        events.push((
            "query.request@v1".to_owned(),
            Cbor::map([("kind", Cbor::text("runtime"))]),
        ));
    }
    mock.state.lock().unwrap().inject_events = events;
    let dir = temp_dir(tag);
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n{remote_limits}"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    mock.finish();
    let envelopes = state.lock().unwrap().envelopes.clone();
    let accepted = audit_result_counts(&dir, "remote.query", "accepted");
    let denied = audit_result_counts(&dir, "remote.query", "denied");
    let _ = fs::remove_dir_all(&dir);
    (stdout, stderr, Vec::new(), envelopes, accepted, denied)
}

#[test]
fn run_remote_rate_limit_rejects_and_audits() {
    // burst=2、rate=1/s：4 条连续 query 中前 2 条受理、后 2 条速率超限被拒。
    let (stdout, stderr, _, envelopes, accepted, denied) = run_remote_limit_case(
        "remote-rate-limit",
        "remote_limits:\n  enabled: true\n  rate_per_second: 1\n  burst: 2\n  max_concurrent: 32\n",
        4,
    );
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stdout.contains("[MCDR] 远程指令被拒绝：remote.query（速率超限；source=module；error_code=NP.limit.rate_limited）"),
        "stdout={stdout}"
    );
    let answers = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .count();
    let rejected: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .filter(|envelope| {
            envelope.payload.get("error_code").and_then(Cbor::as_text)
                == Some("NP.limit.rate_limited")
        })
        .collect();
    assert_eq!(answers, 2, "仅 2 条 query 应被执行");
    assert_eq!(rejected.len(), 2, "2 条应被 node.result 拒绝回报");
    for envelope in rejected {
        assert_eq!(envelope.droppability, "P0", "失败回报为 P0 通知");
        assert_eq!(
            envelope.payload.get("result").and_then(Cbor::as_text),
            Some("failed")
        );
        assert_eq!(envelope.source.component.as_deref(), Some("limit"));
        assert!(envelope
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text)
            .is_some());
    }
    assert_eq!(accepted, 2, "审计应记录 2 条 accepted");
    assert_eq!(denied, 2, "审计应记录 2 条 denied");
}

#[test]
fn run_remote_concurrency_limit_rejects_and_audits() {
    // max_concurrent=2：4 条连续 query 中超出「当前动作 + 排队」上限的前 2 条被拒，后 2 条受理执行。
    let (stdout, stderr, _, envelopes, accepted, denied) = run_remote_limit_case(
        "remote-concurrency-limit",
        "remote_limits:\n  enabled: true\n  rate_per_second: 100\n  burst: 100\n  max_concurrent: 2\n",
        4,
    );
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stdout.contains("[MCDR] 远程指令被拒绝：remote.query（并发超限；source=module；error_code=NP.limit.concurrency_exceeded）"),
        "stdout={stdout}"
    );
    let answers = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .count();
    let rejected: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .filter(|envelope| {
            envelope.payload.get("error_code").and_then(Cbor::as_text)
                == Some("NP.limit.concurrency_exceeded")
        })
        .collect();
    assert_eq!(answers, 2, "仅 2 条 query 应被执行");
    assert_eq!(rejected.len(), 2, "2 条应被 node.result 拒绝回报");
    for envelope in rejected {
        assert_eq!(
            envelope.payload.get("result").and_then(Cbor::as_text),
            Some("failed")
        );
        assert_eq!(envelope.source.component.as_deref(), Some("limit"));
    }
    assert_eq!(accepted, 2, "审计应记录 2 条 accepted");
    assert_eq!(denied, 2, "审计应记录 2 条 denied");
}

#[test]
fn run_autonomy_mode_enters_after_unreachable_threshold() {
    // 保留一个未监听端口，模拟模块不可达。
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = temp_dir("autonomy-unreachable");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\nautonomy:\n  enabled: true\n  offline_downgrade_seconds: 1\n  heartbeat_interval_seconds: 1\n  heartbeat_degraded_seconds: 2\n  heartbeat_offline_seconds: 2\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &format!("127.0.0.1:{port}"),
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // 不可达阈值 1 秒：等待心跳离线感知 + 进入自治模式。
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("[autonomy] 心跳离线：模块不可达已"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("进入自治模式：本地事件/插件/服务端继续运行"),
        "stdout={stdout}"
    );
    let node_log = fs::read_to_string(dir.join("logs").join("MCDR.log")).unwrap();
    assert!(node_log.contains("进入自治模式"), "node_log={node_log}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_perm_apply_latest_snapshot_wins_and_revokes() {
    let mock = spawn_cli_mock(true);
    mock.state.lock().unwrap().inject_events = vec![
        (
            "perm.apply@v1".to_owned(),
            Cbor::map([
                ("version", Cbor::text("v1")),
                ("owner", Cbor::Array(Vec::new())),
                ("admin", Cbor::Array(vec![Cbor::text("Alice")])),
                ("helper", Cbor::Array(Vec::new())),
                ("user", Cbor::Array(vec![Cbor::text("Bob")])),
                ("guest", Cbor::Array(Vec::new())),
            ]),
        ),
        (
            "perm.apply@v1".to_owned(),
            Cbor::map([
                ("version", Cbor::text("v2")),
                ("owner", Cbor::Array(Vec::new())),
                ("admin", Cbor::Array(Vec::new())),
                ("helper", Cbor::Array(Vec::new())),
                ("user", Cbor::Array(vec![Cbor::text("Carol")])),
                ("guest", Cbor::Array(Vec::new())),
            ]),
        ),
    ];
    let state = Arc::clone(&mock.state);
    let dir = temp_dir("perm-latest-wins");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    mock.finish();
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );

    // 最新快照整体覆盖：v2 生效；旧 v1 的 Alice/Bob 被撤销（撤销优先）。
    let permission = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(permission.contains("# atlas-version: v2"), "{permission}");
    assert!(permission.contains("Carol"), "{permission}");
    assert!(
        !permission.contains("Alice"),
        "旧快照授权不得回滚：{permission}"
    );
    assert!(!permission.contains("Bob"), "撤销优先：{permission}");
    assert!(permission.contains("default_level: user"), "{permission}");
    // 两条下发均写入并回报：perm.written@v1 含 v1/v2。
    let s = state.lock().unwrap();
    let written: Vec<&str> = s
        .envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "perm.written@v1")
        .filter_map(|envelope| envelope.payload.get("version").and_then(Cbor::as_text))
        .collect();
    assert!(written.contains(&"v1"), "written={written:?}");
    assert!(written.contains(&"v2"), "written={written:?}");
    drop(s);
    // 审计：两条 remote.perm.apply 均受理。
    let audit = fs::read_to_string(dir.join("logs").join("audit.log")).unwrap_or_default();
    let accepted = audit
        .lines()
        .filter(|line| {
            line.contains("\"action\":\"remote.perm.apply\"")
                && line.contains("\"result\":\"accepted\"")
        })
        .count();
    assert_eq!(accepted, 2, "audit={audit}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_creates_server_dir_idempotently_and_prunes_without_touching_server() {
    let dir = init_dir("server-layout");
    let server = dir.join("server");
    assert!(server.is_dir(), "init 必须创建 server/");
    // 用户把 Minecraft 服务端文件放入 server/。
    fs::write(server.join("server.jar"), b"jar-content").unwrap();
    fs::write(server.join("eula.txt"), "eula=true\n").unwrap();
    fs::create_dir_all(server.join("world")).unwrap();
    fs::write(server.join("world").join("level.dat"), b"world-content").unwrap();
    // 根目录自定义配置/权限：重复 init 不得覆盖。
    let custom_config =
        "handler: paper\nworking_directory: \"\"\nserver_start_command: echo custom\n";
    let custom_permission = "default_level: helper\n";
    fs::write(dir.join("config.yml"), custom_config).unwrap();
    fs::write(dir.join("permission.yml"), custom_permission).unwrap();

    let again = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.join("config.yml")).unwrap(),
        custom_config
    );
    assert_eq!(
        fs::read_to_string(dir.join("permission.yml")).unwrap(),
        custom_permission
    );
    assert_eq!(fs::read(server.join("server.jar")).unwrap(), b"jar-content");
    assert_eq!(
        fs::read_to_string(server.join("eula.txt")).unwrap(),
        "eula=true\n"
    );
    assert_eq!(
        fs::read(server.join("world").join("level.dat")).unwrap(),
        b"world-content"
    );

    // storage prune --data-orphans 只处理 data/ 下的孤目录：不得删除/误判 server/。
    fs::create_dir_all(dir.join("data").join("orphan")).unwrap();
    fs::write(dir.join("data").join("orphan").join("x.json"), b"{}").unwrap();
    let prune = Command::new(bin())
        .args(["storage", "prune", "--dir"])
        .arg(&dir)
        .arg("--data-orphans")
        .output()
        .unwrap();
    assert!(
        prune.status.success(),
        "{}",
        String::from_utf8_lossy(&prune.stderr)
    );
    assert!(
        !dir.join("data").join("orphan").exists(),
        "孤数据目录应被清理"
    );
    assert!(
        server.join("server.jar").is_file(),
        "server/server.jar 不得被清理"
    );
    assert!(server.join("eula.txt").is_file());
    assert!(server.join("world").join("level.dat").is_file());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_rejects_server_path_that_is_not_directory() {
    let dir = temp_dir("init-server-conflict");
    fs::write(dir.join("server"), b"user-file-not-dir").unwrap();
    let out = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("不是目录"), "stderr={stderr}");
    assert!(stderr.contains("server"), "stderr={stderr}");
    assert_eq!(fs::read(dir.join("server")).unwrap(), b"user-file-not-dir");
    assert!(!dir.join("config.yml").exists(), "冲突时不得部分初始化");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_service_uses_server_working_directory() {
    let dir = init_dir("run-server-cwd");
    let server_dir = dir.join("server");
    assert!(server_dir.is_dir());
    // 在 server/ 内放置假服务端；启动命令用相对脚本名，只有 cwd 为 <workdir>/server 才能启动。
    #[cfg(windows)]
    let command = {
        let script = "$utf8 = New-Object -TypeName System.Text.UTF8Encoding -ArgumentList $false\n\
[Console]::InputEncoding = $utf8\n\
[Console]::OutputEncoding = $utf8\n\
Set-Content -Path cwd_marker.txt -Value 'server-cwd'\n\
Write-Output '[12:00:00] [Server thread/INFO]: Custom server started'\n\
while ($true) {\n\
    $line = [Console]::In.ReadLine()\n\
    if ($line -eq $null) { break }\n\
    if ($line -eq 'stop') { Write-Output '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0 }\n\
    Write-Output ('[12:00:00] [Server thread/INFO]: echo ' + $line)\n\
}\n";
        fs::write(server_dir.join("fake_server.ps1"), script).unwrap();
        "powershell -NoProfile -ExecutionPolicy Bypass -File fake_server.ps1".to_owned()
    };
    #[cfg(not(windows))]
    let command = {
        let script = "echo server-cwd > cwd_marker.txt\n\
echo '[12:00:00] [Server thread/INFO]: Custom server started'\n\
while IFS= read -r line; do\n\
  if [ \"$line\" = \"stop\" ]; then echo '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0; fi\n\
  echo \"[12:00:00] [Server thread/INFO]: echo $line\"\n\
done\n\
exit 0\n";
        fs::write(server_dir.join("fake_server.sh"), script).unwrap();
        "sh fake_server.sh".to_owned()
    };
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nworking_directory: server\nserver_start_command: {command}\nserver_stop_command: stop\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2500));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("服务端已启动"), "stdout={stdout}");
    // 子进程 cwd 必须是 <workdir>/server：相对脚本可执行，且标记文件写到 server/ 而非根目录。
    assert!(
        server_dir.join("cwd_marker.txt").is_file(),
        "工作目录未指向 server/：stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !dir.join("cwd_marker.txt").exists(),
        "服务端进程不应在节点根目录运行"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_file_interface_read_list_write_upload_and_audit() {
    // FR-XS-12 M1：白名单内列目录/读取/原子写/分片上传；越权与敏感文件拒绝并写审计。
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let read_req = |op: &str, path: &str| {
        (
            "file.read@v1".to_owned(),
            Cbor::map([
                ("op", Cbor::text(op.to_owned())),
                ("path", Cbor::text(path.to_owned())),
            ]),
        )
    };
    let write_req = |path: &str, data: &[u8]| {
        (
            "file.write@v1".to_owned(),
            Cbor::map([
                ("path", Cbor::text(path.to_owned())),
                ("data", Cbor::Bytes(data.to_vec())),
            ]),
        )
    };
    let upload_req = |fields: Vec<(&str, Cbor)>| ("file.upload@v1".to_owned(), Cbor::map(fields));
    let events = vec![
        write_req("server/hello.txt", b"hello"),
        read_req("read", "server/hello.txt"),
        read_req("list", "server"),
        upload_req(vec![
            ("op", Cbor::text("begin")),
            ("upload_id", Cbor::text("up1")),
            ("path", Cbor::text("server/world/level.dat")),
            ("total_size", Cbor::UInt(11)),
        ]),
        upload_req(vec![
            ("op", Cbor::text("chunk")),
            ("upload_id", Cbor::text("up1")),
            ("offset", Cbor::UInt(0)),
            ("data", Cbor::Bytes(b"hello ".to_vec())),
        ]),
        upload_req(vec![
            ("op", Cbor::text("chunk")),
            ("upload_id", Cbor::text("up1")),
            ("offset", Cbor::UInt(6)),
            ("data", Cbor::Bytes(b"world".to_vec())),
        ]),
        upload_req(vec![
            ("op", Cbor::text("finish")),
            ("upload_id", Cbor::text("up1")),
        ]),
        read_req("read", "server/../config.yml"),
        write_req("server/node.key", b"secret"),
    ];
    mock.state.lock().unwrap().inject_events = events;
    let dir = temp_dir("file-interface-ok");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n\
remote_limits:\n  enabled: true\n  rate_per_second: 100\n  burst: 100\n  max_concurrent: 32\n\
file_interface:\n  enabled: true\n  allowed_roots:\n    - server\n  chunk_size: 262144\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    mock.finish();
    let envelopes = state.lock().unwrap().envelopes.clone();
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    // 控制台可见越权/敏感拒绝日志（FR-XS-12 / AC-XS-07）。
    assert!(
        stdout.contains("[MCDR] 文件读取被拒绝：server/../config.yml（NP.file.outside_whitelist"),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains("[MCDR] 文件写入被拒绝：server/node.key（NP.file.sensitive_denied"),
        "stdout={stdout}"
    );
    // 磁盘结果：写入、分片上传原子落盘；无临时文件；敏感/越权未落盘。
    assert_eq!(
        fs::read(dir.join("server").join("hello.txt")).unwrap(),
        b"hello"
    );
    assert_eq!(
        fs::read(dir.join("server").join("world").join("level.dat")).unwrap(),
        b"hello world"
    );
    assert!(!dir.join("server").join("node.key").exists());
    let leftovers: Vec<String> = fs::read_dir(dir.join("server").join("world"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".atlas-"))
        .collect();
    assert!(leftovers.is_empty(), "临时文件未清理：{leftovers:?}");

    // 响应：读/列目录走 query.answer@v1（component=file），写/上传走 node.result@v1。
    let answers: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .collect();
    assert_eq!(answers.len(), 3, "读成功 + 列目录 + 越权失败：{answers:?}");
    let read_ok = answers
        .iter()
        .find(|envelope| {
            envelope.payload.get("kind").and_then(Cbor::as_text) == Some("file_read")
                && envelope.payload.get("ok").and_then(Cbor::as_bool) == Some(true)
        })
        .expect("file_read ok");
    let read_data = read_ok
        .payload
        .get("data")
        .and_then(Cbor::as_map)
        .expect("data map");
    let field = |map: &[(Cbor, Cbor)], key: &str| -> Option<Cbor> {
        map.iter()
            .find(|(k, _)| k.as_text() == Some(key))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        field(read_data, "data").and_then(|value| value.as_bytes().map(|bytes| bytes.to_vec())),
        Some(b"hello".to_vec())
    );
    assert_eq!(
        field(read_data, "sensitivity").and_then(|value| value.as_text().map(str::to_owned)),
        Some("normal".to_owned())
    );
    assert_eq!(read_ok.source.component.as_deref(), Some("file"));
    let list_ok = answers
        .iter()
        .find(|envelope| {
            envelope.payload.get("kind").and_then(Cbor::as_text) == Some("file_list")
                && envelope.payload.get("ok").and_then(Cbor::as_bool) == Some(true)
        })
        .expect("file_list ok");
    let list_data = list_ok
        .payload
        .get("data")
        .and_then(Cbor::as_map)
        .expect("list data");
    let entries = field(list_data, "entries")
        .and_then(|value| value.as_array().map(|items| items.to_vec()))
        .expect("entries");
    let entry_names: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.get("name").and_then(Cbor::as_text).map(str::to_owned))
        .collect();
    assert!(
        entry_names.contains(&"hello.txt".to_owned()),
        "list 在写入后、上传前执行：{entry_names:?}"
    );
    let denied_read = answers
        .iter()
        .find(|envelope| envelope.payload.get("ok").and_then(Cbor::as_bool) == Some(false))
        .expect("denied read answer");
    assert_eq!(
        denied_read
            .payload
            .get("error_code")
            .and_then(Cbor::as_text),
        Some("NP.file.outside_whitelist")
    );
    assert_eq!(denied_read.source.component.as_deref(), Some("file"));

    let results: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .collect();
    // 写成功 1 + begin 1 + chunk 2 + finish 1 + 敏感写失败 1 = 6。
    assert_eq!(results.len(), 6, "results={results:?}");
    let result_counts = |ok: bool| {
        results
            .iter()
            .filter(|envelope| {
                envelope.payload.get("result").and_then(Cbor::as_text)
                    == Some(if ok { "success" } else { "failed" })
            })
            .count()
    };
    assert_eq!(result_counts(true), 5);
    assert_eq!(result_counts(false), 1);
    for envelope in &results {
        assert_eq!(envelope.source.component.as_deref(), Some("file"));
        assert!(envelope
            .payload
            .get("related_event_id")
            .and_then(Cbor::as_text)
            .is_some());
    }
    let denied_write = results
        .iter()
        .find(|envelope| {
            envelope.payload.get("error_code").and_then(Cbor::as_text)
                == Some("NP.file.sensitive_denied")
        })
        .expect("sensitive write rejected");
    assert_eq!(
        denied_write.payload.get("result").and_then(Cbor::as_text),
        Some("failed")
    );

    // 审计：文件请求只记最终结果（ok/error/denied），不记 accepted；越权/敏感记 denied。
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "ok"), 2);
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "denied"), 1);
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "accepted"), 0);
    assert_eq!(audit_result_counts(&dir, "remote.file.write", "ok"), 1);
    assert_eq!(audit_result_counts(&dir, "remote.file.write", "denied"), 1);
    assert_eq!(
        audit_result_counts(&dir, "remote.file.write", "accepted"),
        0
    );
    assert_eq!(audit_result_counts(&dir, "remote.file.upload", "ok"), 4);
    assert_eq!(
        audit_result_counts(&dir, "remote.file.upload", "accepted"),
        0
    );
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "audit verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_file_interface_rate_limit_reuses_remote_limiter_and_audits() {
    // FR-XS-25：文件请求复用 remote_limits（按来源令牌桶）；超限拒绝、写审计、读请求回 query.answer 失败。
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    let read = |path: &str| {
        (
            "file.read@v1".to_owned(),
            Cbor::map([
                ("op", Cbor::text("read")),
                ("path", Cbor::text(path.to_owned())),
            ]),
        )
    };
    mock.state.lock().unwrap().inject_events = vec![
        read("server/a.txt"),
        read("server/a.txt"),
        read("server/a.txt"),
    ];
    let dir = temp_dir("file-interface-limit");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(dir.join("server").join("a.txt"), b"abc").unwrap();
    let server_command = write_fake_server(&dir);
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nserver_start_command: {server_command}\nserver_stop_command: stop\n\
remote_limits:\n  enabled: true\n  rate_per_second: 1\n  burst: 2\n  max_concurrent: 32\n\
file_interface:\n  enabled: true\n  allowed_roots:\n    - server\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    mock.finish();
    let envelopes = state.lock().unwrap().envelopes.clone();
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    assert!(
        stdout.contains("[MCDR] 远程指令被拒绝：remote.file.read（速率超限；source=module；error_code=NP.limit.rate_limited）"),
        "stdout={stdout}"
    );
    let answers: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .collect();
    assert_eq!(answers.len(), 3, "2 成功 + 1 限流失败：{answers:?}");
    assert_eq!(
        answers
            .iter()
            .filter(|envelope| envelope.payload.get("ok").and_then(Cbor::as_bool) == Some(true))
            .count(),
        2
    );
    let limited = answers
        .iter()
        .find(|envelope| envelope.payload.get("ok").and_then(Cbor::as_bool) == Some(false))
        .expect("rate-limited answer");
    assert_eq!(
        limited.payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.limit.rate_limited")
    );
    assert_eq!(
        limited.payload.get("kind").and_then(Cbor::as_text),
        Some("file_read")
    );
    assert_eq!(limited.source.component.as_deref(), Some("file"));
    // 文件请求只记最终审计：2 ok + 1 denied；被限流的请求没有 accepted。
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "ok"), 2);
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "denied"), 1);
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "accepted"), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_file_interface_disabled_by_default_with_empty_whitelist() {
    // 默认配置 allowed_roots 为空：全部拒绝（NP.file.disabled），不落盘、审计 denied。
    let mock = spawn_cli_mock(true);
    let state = Arc::clone(&mock.state);
    mock.state.lock().unwrap().inject_events = vec![
        (
            "file.read@v1".to_owned(),
            Cbor::map([
                ("op", Cbor::text("read")),
                ("path", Cbor::text("server/a.txt")),
            ]),
        ),
        (
            "file.write@v1".to_owned(),
            Cbor::map([
                ("path", Cbor::text("server/b.txt")),
                ("data", Cbor::Bytes(b"x".to_vec())),
            ]),
        ),
    ];
    let dir = temp_dir("file-interface-default");
    let init = Command::new(bin())
        .args(["init", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(dir.join("server").join("a.txt"), b"abc").unwrap();
    // 保留 init 默认配置（含 file_interface.allowed_roots: []），仅补启动命令。
    let default_config = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(
        default_config.contains("file_interface:"),
        "{default_config}"
    );
    assert!(
        default_config.contains("allowed_roots: []"),
        "{default_config}"
    );
    let server_command = write_fake_server(&dir);
    let updated = default_config.replacen(
        "server_start_command: \"\"",
        &format!("server_start_command: {server_command}"),
        1,
    );
    fs::write(dir.join("config.yml"), updated).unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .args([
            "--link",
            &mock.addr,
            "--node-id",
            "node-1",
            "--host-id",
            "host-a",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run --link");
    let mut stdin = child.stdin.take().expect("stdin piped");
    thread::sleep(Duration::from_millis(2800));
    stdin
        .write_all("!!atlas server stop\n!!atlas server exit\n".as_bytes())
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let out = child.wait_with_output().expect("wait atlas-cli run --link");
    let _stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    mock.finish();
    let envelopes = state.lock().unwrap().envelopes.clone();
    assert!(
        stderr.contains("[link] session established"),
        "stderr={stderr}"
    );
    let answers: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "query.answer@v1")
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(
        answers[0].payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.file.disabled")
    );
    let results: Vec<&EventEnvelope> = envelopes
        .iter()
        .filter(|envelope| envelope.event_type == "node.result@v1")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].payload.get("error_code").and_then(Cbor::as_text),
        Some("NP.file.disabled")
    );
    assert!(!dir.join("server").join("b.txt").exists());
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "denied"), 1);
    assert_eq!(audit_result_counts(&dir, "remote.file.write", "denied"), 1);
    assert_eq!(audit_result_counts(&dir, "remote.file.read", "ok"), 0);
    let _ = fs::remove_dir_all(&dir);
}

fn run_config(dir: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .arg("config")
        .args(args)
        .arg("--dir")
        .arg(dir)
        .output()
        .expect("run atlas-cli config")
}

fn json_of(text: &str) -> ConfigValue {
    atlas_config::json::parse_value(text.trim())
        .unwrap_or_else(|error| panic!("invalid JSON output: {error}\n{text}"))
}

fn json_field<'a>(value: &'a ConfigValue, key: &str) -> Option<&'a ConfigValue> {
    match value {
        ConfigValue::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

#[test]
fn config_cli_crud_validate_diff_history_backup_rollback() {
    // Phase 1 CLI：只调用 ConfigService；注释/未知键保留、dry-run、校验、patch、diff、历史、备份、回滚、审计。
    let dir = init_dir("config-hub-cli");
    let config_path = dir.join("config.yml");
    let mut original = fs::read_to_string(&config_path).unwrap();
    original.push_str("\n# user comment should survive\ncustom_key: keep-me\n");
    fs::write(&config_path, &original).unwrap();

    // list
    let out = run_config(&dir, &["list", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list = json_of(&String::from_utf8_lossy(&out.stdout));
    let result = json_field(&list, "result").expect("result");
    let ConfigValue::List(items) = result else {
        panic!("result should be list: {list:?}");
    };
    let ids: Vec<&str> = items
        .iter()
        .filter_map(|item| json_field(item, "id").and_then(ConfigValue::as_str))
        .collect();
    assert!(ids.contains(&"atlas.node"), "{ids:?}");
    assert!(ids.contains(&"atlas.node_settings"), "{ids:?}");
    assert!(ids.contains(&"atlas.runtime"), "{ids:?}");
    // category 过滤
    let out = run_config(&dir, &["list", "--category", "atlas", "--output", "json"]);
    assert!(out.status.success());

    // get
    let out = run_config(&dir, &["get", "atlas.node", "--path", "handler"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "vanilla");
    let out = run_config(&dir, &["get", "atlas.node", "--output", "json"]);
    let got = json_of(&String::from_utf8_lossy(&out.stdout));
    let got_result = json_field(&got, "result").unwrap();
    assert_eq!(
        json_field(got_result, "revision").and_then(ConfigValue::as_i64),
        Some(1)
    );

    // set（expected-revision=1；注释/未知键保留；pending restart；未 applied）
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.node",
            "log_report.max_queue",
            "500",
            "--expected-revision",
            "1",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let set = json_of(&String::from_utf8_lossy(&out.stdout));
    let set_result = json_field(&set, "result").unwrap();
    assert_eq!(
        json_field(set_result, "persisted").and_then(ConfigValue::as_bool),
        Some(true)
    );
    assert_eq!(
        json_field(set_result, "revision").and_then(ConfigValue::as_i64),
        Some(2)
    );
    assert_eq!(
        json_field(set_result, "applied").and_then(ConfigValue::as_bool),
        Some(false)
    );
    assert_eq!(
        json_field(set_result, "pending").and_then(ConfigValue::as_str),
        Some("restart")
    );
    assert_eq!(
        json_field(set_result, "restart_required").and_then(ConfigValue::as_bool),
        Some(true)
    );
    let text = fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("# user comment should survive"), "{text}");
    assert!(text.contains("custom_key: keep-me"), "{text}");
    assert!(text.contains("  max_queue: 500"), "{text}");
    assert!(text.contains("# Atlas 节点默认配置"), "{text}");

    // 校验失败：不写文件；错误码 CONFIG_VALIDATION_ERROR；exit 1
    let before_invalid = fs::read_to_string(&config_path).unwrap();
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.node",
            "log_report.enabled",
            "not-a-bool",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let invalid = json_of(&String::from_utf8_lossy(&out.stdout));
    let error = json_field(&invalid, "error").expect("error");
    assert_eq!(
        json_field(error, "code").and_then(ConfigValue::as_str),
        Some("CONFIG_VALIDATION_ERROR")
    );
    assert_eq!(fs::read_to_string(&config_path).unwrap(), before_invalid);

    // dry-run：不改文件/不改 revision
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.node",
            "handler",
            "paper",
            "--dry-run",
            "--expected-revision",
            "2",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dry = json_of(&String::from_utf8_lossy(&out.stdout));
    let dry_result = json_field(&dry, "result").unwrap();
    assert_eq!(
        json_field(dry_result, "dry_run").and_then(ConfigValue::as_bool),
        Some(true)
    );
    assert_eq!(
        json_field(dry_result, "persisted").and_then(ConfigValue::as_bool),
        Some(false)
    );
    assert_eq!(fs::read_to_string(&config_path).unwrap(), before_invalid);

    // patch（多键，单 revision）
    let patch_path = dir.join("patch.json");
    fs::write(
        &patch_path,
        "{\"handler\":\"paper\",\"log_report.enabled\":false}",
    )
    .unwrap();
    let out = run_config(
        &dir,
        &[
            "patch",
            "atlas.node",
            "--file",
            patch_path.to_str().unwrap(),
            "--expected-revision",
            "2",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let patched = json_of(&String::from_utf8_lossy(&out.stdout));
    let patch_result = json_field(&patched, "result").unwrap();
    assert_eq!(
        json_field(patch_result, "revision").and_then(ConfigValue::as_i64),
        Some(3)
    );
    let changed = json_field(patch_result, "changed_paths")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert_eq!(changed.len(), 2, "{changed:?}");
    let text = fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("handler: paper"), "{text}");
    assert!(text.contains("  enabled: false"), "{text}");
    assert!(text.contains("# user comment should survive"), "{text}");

    // history
    let out = run_config(&dir, &["history", "atlas.node", "--output", "json"]);
    assert!(out.status.success());
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let ConfigValue::List(records) = json_field(&history, "result").unwrap() else {
        panic!("history result should be list");
    };
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records
        .iter()
        .any(|record| json_field(record, "result").and_then(ConfigValue::as_str) == Some("set")));
    assert!(records
        .iter()
        .any(|record| json_field(record, "result").and_then(ConfigValue::as_str) == Some("patch")));

    // diff rev1 → rev3
    let out = run_config(
        &dir,
        &[
            "diff",
            "atlas.node",
            "--from",
            "1",
            "--to",
            "3",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let diff = json_of(&String::from_utf8_lossy(&out.stdout));
    let diff_result = json_field(&diff, "result").unwrap();
    let changed_paths: Vec<&str> = json_field(diff_result, "changed_paths")
        .and_then(ConfigValue::as_list)
        .unwrap()
        .iter()
        .filter_map(ConfigValue::as_str)
        .collect();
    for expected in ["handler", "log_report.enabled", "log_report.max_queue"] {
        assert!(changed_paths.contains(&expected), "{changed_paths:?}");
    }

    // backup
    let out = run_config(&dir, &["backup", "atlas.node", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let backup = json_of(&String::from_utf8_lossy(&out.stdout));
    let backup_result = json_field(&backup, "result").unwrap();
    let backup_id = json_field(backup_result, "backup_id")
        .and_then(ConfigValue::as_str)
        .unwrap();
    assert!(backup_id.starts_with("manual-"), "{backup_id}");
    let rel = json_field(backup_result, "relative_path")
        .and_then(ConfigValue::as_str)
        .unwrap();
    assert!(
        dir.join(".atlas").join("config-hub").join(rel).is_file(),
        "{rel}"
    );

    // rollback 到 revision 1（expected 3）
    let out = run_config(
        &dir,
        &[
            "rollback",
            "atlas.node",
            "--revision",
            "1",
            "--expected-revision",
            "3",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rollback = json_of(&String::from_utf8_lossy(&out.stdout));
    let rollback_result = json_field(&rollback, "result").unwrap();
    assert_eq!(
        json_field(rollback_result, "revision").and_then(ConfigValue::as_i64),
        Some(4)
    );
    let text = fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("handler: vanilla"), "{text}");
    assert!(text.contains("# user comment should survive"), "{text}");
    assert!(text.contains("custom_key: keep-me"), "{text}");

    // 重新打开（新进程）：revision 4 已持久化；审计链可校验且含 config.* 动作
    let out = run_config(&dir, &["get", "atlas.node", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&got, "result").unwrap(), "revision").and_then(ConfigValue::as_i64),
        Some(4)
    );
    let out = run_config(&dir, &["history", "atlas.node", "--output", "json"]);
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let ConfigValue::List(records) = json_field(&history, "result").unwrap() else {
        panic!();
    };
    assert_eq!(records.len(), 3, "set/patch/rollback：{records:?}");
    let last = records.last().unwrap();
    assert!(json_field(last, "rollback_of").is_some(), "{last:?}");
    let audit_text = fs::read_to_string(dir.join("logs").join("audit.log")).unwrap_or_default();
    assert!(
        audit_text.contains("\"action\":\"config.set\""),
        "{audit_text}"
    );
    assert!(
        audit_text.contains("\"action\":\"config.patch\""),
        "{audit_text}"
    );
    assert!(
        audit_text.contains("\"action\":\"config.rollback\""),
        "{audit_text}"
    );
    assert!(
        audit_text.contains("\"action\":\"config.backup\""),
        "{audit_text}"
    );
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "audit verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn config_cli_errors_and_external_modification() {
    let dir = init_dir("config-hub-cli-errors");
    // 未知配置 ID
    let out = run_config(&dir, &["get", "minecraft.unknown", "--output", "json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_NOT_REGISTERED")
    );
    // 不存在的路径
    let out = run_config(
        &dir,
        &[
            "get",
            "atlas.node",
            "--path",
            "no.such.key",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    // 运行时配置只读
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.runtime",
            "api_version",
            "9",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_FIELD_READ_ONLY")
    );
    // 不存在的 rollback revision
    let out = run_config(
        &dir,
        &[
            "rollback",
            "atlas.node",
            "--revision",
            "99",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_ROLLBACK_FAILED")
    );
    // 非法候选文件：validate exit 1
    let candidate = dir.join("invalid.yml");
    fs::write(&candidate, "a: [unclosed\n").unwrap();
    let out = run_config(
        &dir,
        &[
            "validate",
            "atlas.node",
            "--file",
            candidate.to_str().unwrap(),
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    // 外部修改：CLI 重新打开会采纳外部变更（revision+1），不覆盖外部内容
    let config_path = dir.join("config.yml");
    let original = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, format!("{original}# external edit\n")).unwrap();
    let out = run_config(&dir, &["get", "atlas.node", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = json_of(&String::from_utf8_lossy(&out.stdout));
    let got_result = json_field(&got, "result").unwrap();
    assert_eq!(
        json_field(got_result, "revision").and_then(ConfigValue::as_i64),
        Some(2)
    );
    assert_eq!(
        json_field(got_result, "applied_revision").and_then(ConfigValue::as_i64),
        Some(1)
    );
    // 仅追加注释：外部变更产生 revision+1，但无字段变化 → 不置 pending / 不需重启。
    assert_eq!(
        json_field(got_result, "pending").and_then(ConfigValue::as_str),
        None
    );
    assert!(fs::read_to_string(&config_path)
        .unwrap()
        .contains("# external edit"));
    // 用旧 revision 写入 → 冲突并拒绝
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.node",
            "handler",
            "paper",
            "--expected-revision",
            "1",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_REVISION_CONFLICT")
    );
    assert!(fs::read_to_string(&config_path)
        .unwrap()
        .contains("# external edit"));
    // patch 文件非法 / 参数用法错误
    let bad_patch = dir.join("bad-patch.json");
    fs::write(&bad_patch, "[]").unwrap();
    let out = run_config(
        &dir,
        &["patch", "atlas.node", "--file", bad_patch.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(1));
    let _ = fs::remove_dir_all(&dir);
}

/// 移除顶层 `config_hub:` 段（含缩进子行），用于模拟旧配置缺失新默认段。
fn strip_config_hub(text: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        if !skipping && line == "config_hub:" {
            skipping = true;
            continue;
        }
        if skipping {
            if line.starts_with(' ') || line.starts_with('\t') || line.is_empty() {
                continue;
            }
            skipping = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn seed_minecraft_fixture(dir: &PathBuf) {
    fs::create_dir_all(dir.join("server").join("config")).unwrap();
    fs::create_dir_all(dir.join("server").join("plugins").join("Demo")).unwrap();
    fs::create_dir_all(dir.join("server").join("logs")).unwrap();
    fs::create_dir_all(dir.join("server").join("world").join("region")).unwrap();
    fs::create_dir_all(dir.join("config")).unwrap();
    fs::write(
        dir.join("server").join("server.properties"),
        "# server comment\nmotd=Hello\nview-distance=10\ndifficulty=normal\nmax-players=20\nrcon.password=topsecret\n",
    )
    .unwrap();
    fs::write(
        dir.join("server").join("ops.json"),
        "[\n  {\n    \"uuid\": \"11111111-1111-1111-1111-111111111111\",\n    \"name\": \"Alice\",\n    \"level\": 4,\n    \"bypassesPlayerLimit\": false\n  }\n]\n",
    )
    .unwrap();
    fs::write(
        dir.join("server").join("config").join("paper-global.yml"),
        "proxies:\n  velocity:\n    enabled: false\n",
    )
    .unwrap();
    fs::write(
        dir.join("server")
            .join("plugins")
            .join("Demo")
            .join("config.yml"),
        "greeting: hi\n",
    )
    .unwrap();
    fs::write(
        dir.join("server").join("version_history.json"),
        "{\"currentVersion\":\"1.21.1\"}\n",
    )
    .unwrap();
    fs::write(
        dir.join("server").join("logs").join("latest.log"),
        "should be ignored\n",
    )
    .unwrap();
    fs::write(
        dir.join("server")
            .join("world")
            .join("region")
            .join("r.0.0.mca"),
        "not config",
    )
    .unwrap();
    fs::write(dir.join("config").join("custom.yml"), "feature: true\n").unwrap();
}

#[test]
fn config_cli_discover_minecraft_reload_apply_and_unvalidated() {
    // Phase 2 CLI：发现/注册、server.properties/ops/paper 最小编辑、校验、reload/apply、回滚、unvalidated 策略。
    let dir = init_dir("p2-config-minecraft");
    seed_minecraft_fixture(&dir);

    // discover（默认只展示；候选已随 open 自动注册）
    let out = run_config(&dir, &["discover", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let discover = json_of(&String::from_utf8_lossy(&out.stdout));
    let result = json_field(&discover, "result").unwrap();
    let configs = json_field(result, "configs")
        .and_then(ConfigValue::as_list)
        .unwrap();
    let ids: Vec<&str> = configs
        .iter()
        .filter_map(|item| json_field(item, "id").and_then(ConfigValue::as_str))
        .collect();
    for expected in [
        "minecraft.server.properties",
        "minecraft.ops",
        "minecraft.paper.global",
        "minecraft.config.custom",
        "minecraft.plugins.demo.config",
    ] {
        assert!(ids.contains(&expected), "missing {expected}: {ids:?}");
    }
    assert!(
        !ids.iter()
            .any(|id| id.contains("logs") || id.contains("world")),
        "{ids:?}"
    );
    let components = json_field(result, "components")
        .and_then(ConfigValue::as_list)
        .unwrap();
    let primary = components
        .iter()
        .find(|item| json_field(item, "component").and_then(ConfigValue::as_str) == Some("paper"))
        .expect("paper component");
    assert_eq!(
        json_field(primary, "version").and_then(ConfigValue::as_str),
        Some("1.21.1")
    );

    // list 包含自动注册的 Minecraft/权限配置
    let out = run_config(&dir, &["list", "--output", "json"]);
    let list = json_of(&String::from_utf8_lossy(&out.stdout));
    let list_ids: Vec<&str> = json_field(&list, "result")
        .and_then(ConfigValue::as_list)
        .unwrap()
        .iter()
        .filter_map(|item| json_field(item, "id").and_then(ConfigValue::as_str))
        .collect();
    assert!(
        list_ids.contains(&"minecraft.server.properties"),
        "{list_ids:?}"
    );
    assert!(list_ids.contains(&"atlas.permission"), "{list_ids:?}");

    // 读已知 Minecraft 配置（secret 对 Console 可见）
    let out = run_config(
        &dir,
        &["get", "minecraft.server.properties", "--path", "motd"],
    );
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Hello");

    // set server.properties：保留注释；pending_restart；applied_revision 仍为 1
    let out = run_config(
        &dir,
        &[
            "set",
            "minecraft.server.properties",
            "difficulty",
            "hard",
            "--expected-revision",
            "1",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let set = json_of(&String::from_utf8_lossy(&out.stdout));
    let set_result = json_field(&set, "result").unwrap();
    assert_eq!(
        json_field(set_result, "revision").and_then(ConfigValue::as_i64),
        Some(2)
    );
    assert_eq!(
        json_field(set_result, "pending").and_then(ConfigValue::as_str),
        Some("restart")
    );
    assert_eq!(
        json_field(set_result, "restart_required").and_then(ConfigValue::as_bool),
        Some(true)
    );
    let text = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    assert!(text.contains("# server comment"), "{text}");
    assert!(text.contains("difficulty=hard"), "{text}");
    assert!(text.contains("motd=Hello"), "{text}");

    // 非法 enum：CONFIG_VALIDATION_ERROR；不写文件
    let before_invalid = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    let out = run_config(
        &dir,
        &[
            "set",
            "minecraft.server.properties",
            "difficulty",
            "impossible",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let invalid = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&invalid, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_VALIDATION_ERROR")
    );
    assert_eq!(
        fs::read_to_string(dir.join("server").join("server.properties")).unwrap(),
        before_invalid
    );

    // diff 1→2
    let out = run_config(
        &dir,
        &[
            "diff",
            "minecraft.server.properties",
            "--from",
            "1",
            "--to",
            "2",
            "--output",
            "json",
        ],
    );
    assert!(out.status.success());
    let diff = json_of(&String::from_utf8_lossy(&out.stdout));
    let diff_result = json_field(&diff, "result").unwrap();
    let changed: Vec<&str> = json_field(diff_result, "changed_paths")
        .and_then(ConfigValue::as_list)
        .unwrap()
        .iter()
        .filter_map(ConfigValue::as_str)
        .collect();
    assert_eq!(changed, vec!["difficulty"]);

    // JSON 数组最小编辑：ops [0].level 4→3；缩进/其它字段保留；无 pending
    let out = run_config(
        &dir,
        &[
            "set",
            "minecraft.ops",
            "[0].level",
            "3",
            "--expected-revision",
            "1",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ops = json_of(&String::from_utf8_lossy(&out.stdout));
    let ops_result = json_field(&ops, "result").unwrap();
    assert_eq!(
        json_field(ops_result, "revision").and_then(ConfigValue::as_i64),
        Some(2)
    );
    assert_eq!(
        json_field(ops_result, "pending").and_then(ConfigValue::as_str),
        None
    );
    let ops_text = fs::read_to_string(dir.join("server").join("ops.json")).unwrap();
    assert!(ops_text.contains("\"level\": 3"), "{ops_text}");
    assert!(ops_text.contains("\"name\": \"Alice\""), "{ops_text}");
    assert!(ops_text.contains("  {\n"), "缩进应保留：{ops_text}");
    // ops 无 reload 策略 → reload 成功但 file-only（不假装 applied）
    let out = run_config(&dir, &["reload", "minecraft.ops", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reload = json_of(&String::from_utf8_lossy(&out.stdout));
    let reload_result = json_field(&reload, "result").unwrap();
    assert_eq!(
        json_field(reload_result, "apply_state").and_then(ConfigValue::as_str),
        Some("file_only")
    );
    assert_eq!(
        json_field(reload_result, "applied").and_then(ConfigValue::as_bool),
        Some(false)
    );

    // server.properties 待重启：reload 拒绝（不重启）；apply --restart 离线仅请求重启
    let out = run_config(
        &dir,
        &["reload", "minecraft.server.properties", "--output", "json"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_RESTART_REQUIRED")
    );
    let out = run_config(
        &dir,
        &[
            "apply",
            "minecraft.server.properties",
            "--restart",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let applied = json_of(&String::from_utf8_lossy(&out.stdout));
    let applied_result = json_field(&applied, "result").unwrap();
    assert_eq!(
        json_field(applied_result, "restart_requested").and_then(ConfigValue::as_bool),
        Some(true)
    );
    assert_eq!(
        json_field(applied_result, "pending").and_then(ConfigValue::as_str),
        Some("restart")
    );
    assert_eq!(
        json_field(applied_result, "applied").and_then(ConfigValue::as_bool),
        Some(false)
    );

    // 回滚 server.properties 到 revision 1：恢复注释与 difficulty=normal；新 revision 3；仍待重启
    let out = run_config(
        &dir,
        &[
            "rollback",
            "minecraft.server.properties",
            "--revision",
            "1",
            "--expected-revision",
            "2",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rollback = json_of(&String::from_utf8_lossy(&out.stdout));
    let rollback_result = json_field(&rollback, "result").unwrap();
    assert_eq!(
        json_field(rollback_result, "revision").and_then(ConfigValue::as_i64),
        Some(3)
    );
    let text = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    assert!(text.contains("# server comment"), "{text}");
    assert!(text.contains("difficulty=normal"), "{text}");

    // 无 Schema 泛发现：默认只读；显式开启 unvalidated_write 后基础修改可用
    let out = run_config(
        &dir,
        &[
            "set",
            "minecraft.config.custom",
            "feature",
            "false",
            "--output",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = json_of(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        json_field(json_field(&err, "error").unwrap(), "code").and_then(ConfigValue::as_str),
        Some("CONFIG_UNVERIFIED_WRITE")
    );
    let out = run_config(
        &dir,
        &[
            "set",
            "atlas.node",
            "config_hub.unvalidated_write",
            "true",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_config(
        &dir,
        &[
            "set",
            "minecraft.config.custom",
            "feature",
            "false",
            "--output",
            "json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let custom = json_of(&String::from_utf8_lossy(&out.stdout));
    let custom_result = json_field(&custom, "result").unwrap();
    assert_eq!(
        json_field(custom_result, "revision").and_then(ConfigValue::as_i64),
        Some(2)
    );
    let warnings = json_field(custom_result, "warnings")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert!(warnings.iter().any(|warning| json_field(warning, "code")
        .and_then(ConfigValue::as_str)
        == Some("unvalidated")));
    assert_eq!(
        fs::read_to_string(dir.join("config").join("custom.yml")).unwrap(),
        "feature: false\n"
    );

    // 审计链仍可校验，包含 Minecraft 配置动作
    let audit_text = fs::read_to_string(dir.join("logs").join("audit.log")).unwrap();
    assert!(
        audit_text.contains("\"action\":\"config.set\""),
        "{audit_text}"
    );
    assert!(
        audit_text.contains("\"target\":\"minecraft.server.properties#difficulty\""),
        "{audit_text}"
    );
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn config_cli_legacy_bridge_permission_reload_and_plugin_permission_set() {
    // Phase 2 旧写路径收口：`!!atlas permission`、`!!atlas reload config`、插件 permission_set 经 Hub（历史/审计/原子写）。
    let dir = init_dir("p2-config-bridge");
    let permission_path = dir.join("permission.yml");
    let mut permission = fs::read_to_string(&permission_path).unwrap();
    permission.push_str("\n# extra comment\ncustom_field: keep-me\n");
    fs::write(&permission_path, &permission).unwrap();
    let config_path = dir.join("config.yml");
    let mut config = strip_config_hub(&fs::read_to_string(&config_path).unwrap());
    config = config.replace("watchdog_threshold: 10", "watchdog_threshold: 123");
    config.push_str("\nuser_unknown_key: keep\n");
    fs::write(&config_path, &config).unwrap();

    // cmd 内置权限命令：启动先经 Hub 补齐 config.yml 默认键；permission 写入经 Hub（保留 extra 键/元数据）。
    let out = run_cmd(&dir, &["!!atlas", "permission", "set", "Alice", "admin"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("已设置 Alice 的权限等级为 admin (3)，并写入"),
        "{stdout}"
    );
    let perm_text = fs::read_to_string(&permission_path).unwrap();
    assert!(perm_text.contains("admin:\n  - Alice"), "{perm_text}");
    assert!(perm_text.contains("custom_field: keep-me"), "{perm_text}");
    // config.yml 默认键补齐：保留注释/未知键/已有值；config_hub 段恢复。
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(
        config_text.contains("# Atlas 节点默认配置"),
        "{config_text}"
    );
    assert!(
        config_text.contains("user_unknown_key: keep"),
        "{config_text}"
    );
    assert!(config_text.contains("config_hub:"), "{config_text}");
    assert!(config_text.contains("config_hub:"), "{config_text}");
    assert!(
        config_text.contains("watchdog_threshold: 123"),
        "{config_text}"
    );
    // 启动装载后 atlas.node applied_revision == revision。
    let out = run_config(&dir, &["get", "atlas.node", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = json_of(&String::from_utf8_lossy(&out.stdout));
    let got_result = json_field(&got, "result").unwrap();
    let node_revision = json_field(got_result, "revision")
        .and_then(ConfigValue::as_i64)
        .unwrap();
    assert_eq!(
        json_field(got_result, "applied_revision").and_then(ConfigValue::as_i64),
        Some(node_revision)
    );
    // 权限历史/审计：actor=console，result=apply（旧路径整文档写），不泄露 secret。
    let out = run_config(&dir, &["history", "atlas.permission", "--output", "json"]);
    assert!(out.status.success());
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let records = json_field(&history, "result")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        json_field(&records[0], "actor").and_then(ConfigValue::as_str),
        Some("console")
    );
    assert_eq!(
        json_field(&records[0], "result").and_then(ConfigValue::as_str),
        Some("apply")
    );
    let out = run_config(&dir, &["history", "atlas.node", "--output", "json"]);
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let node_records = json_field(&history, "result")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert_eq!(node_records.len(), 1, "{node_records:?}");
    assert_eq!(
        json_field(&node_records[0], "actor").and_then(ConfigValue::as_str),
        Some("system")
    );
    assert!(json_field(&node_records[0], "result").and_then(ConfigValue::as_str) == Some("patch"));
    let audit_text = fs::read_to_string(dir.join("logs").join("audit.log")).unwrap();
    assert!(
        audit_text.contains("\"action\":\"config.apply\""),
        "{audit_text}"
    );
    assert!(audit_text.contains("\"actor\":\"console\""), "{audit_text}");
    assert!(
        audit_text.contains("\"target\":\"atlas.permission\""),
        "{audit_text}"
    );
    assert!(
        audit_text.contains("\"target\":\"atlas.node\""),
        "{audit_text}"
    );

    // `!!atlas reload config`：再次缺失 config_hub 时经 Hub 补齐（comments/unknown 保留）；无待重启 → 标记 applied。
    let mut config = strip_config_hub(&fs::read_to_string(&config_path).unwrap());
    config.push_str("# reload comment\n");
    fs::write(&config_path, &config).unwrap();
    let out = run_cmd(&dir, &["!!atlas", "reload", "config"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("配置文件已重新加载"), "{stdout}");
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(config_text.contains("# reload comment"), "{config_text}");
    assert!(
        config_text.contains("user_unknown_key: keep"),
        "{config_text}"
    );
    assert!(config_text.contains("config_hub:"), "{config_text}");
    let out = run_config(&dir, &["get", "atlas.node", "--output", "json"]);
    let got = json_of(&String::from_utf8_lossy(&out.stdout));
    let got_result = json_field(&got, "result").unwrap();
    let node_revision = json_field(got_result, "revision")
        .and_then(ConfigValue::as_i64)
        .unwrap();
    assert_eq!(
        json_field(got_result, "applied_revision").and_then(ConfigValue::as_i64),
        Some(node_revision),
        "reload config 后节点侧配置应标记 applied"
    );
    // 权限列表仍可用（旧命令行为不变）
    let out = run_cmd(&dir, &["!!atlas", "permission", "list"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("admin (3): Alice") || stdout.contains("admin (3)"),
        "{stdout}"
    );

    // 插件 permission_set（`cmd` 的 `plugin reloadall` 路径）经 Hub：历史 actor=plugin:<id>、审计含插件 actor。
    let dir2 = init_dir("p2-config-plugin-perm");
    write_dev_plugin_with_permissions(
        &dir2,
        "p2perm",
        "1.0.0",
        &[],
        &["permission.write"],
        &p6_permission_plugin_wasm(),
    );
    let out = run_cmd(&dir2, &["!!atlas", "plugin", "reloadall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("权限等级为"), "{stdout}");
    let out = run_config(&dir2, &["history", "atlas.permission", "--output", "json"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let records = json_field(&history, "result")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert!(
        records.iter().any(
            |record| json_field(record, "actor").and_then(ConfigValue::as_str)
                == Some("plugin:p2perm")
        ),
        "{records:?}"
    );
    let audit_text = fs::read_to_string(dir2.join("logs").join("audit.log")).unwrap_or_default();
    assert!(
        audit_text.contains("\"actor\":\"plugin:p2perm\""),
        "{audit_text}"
    );
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir2)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );

    // 原目录审计链仍可校验（多次 Hub/旧路径写入在同一条链上）。
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn run_watcher_detects_external_config_change_and_dispatches_event() {
    // Phase 2：run 主循环 watcher 轮询发现外部修改，经 EventBus 派发 `atlas.config.external_changed`（脱敏 JSON）。
    let dir = init_dir("p2-run-watcher");
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("server").join("server.properties"),
        "motd=Before\n",
    )
    .unwrap();
    let server_cmd = if cfg!(windows) {
        "ping -n 8 127.0.0.1 > NUL"
    } else {
        "sleep 8"
    };
    fs::write(
        dir.join("config.yml"),
        format!(
            "schema_version: 1\nhandler: vanilla\nworking_directory: server\nserver_start_command: \"{server_cmd}\"\nconfig_hub:\n  watch:\n    interval_seconds: 1\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(bin())
        .args(["run", "--dir"])
        .arg(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atlas-cli run");
    thread::sleep(Duration::from_millis(1300));
    fs::write(dir.join("server").join("server.properties"), "motd=After\n").unwrap();
    thread::sleep(Duration::from_millis(3200));
    let _ = child.kill();
    let out = child.wait_with_output().expect("collect run output");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("[event] atlas.config.external_changed"),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("\"config_id\":\"minecraft.server.properties\""),
        "stdout={stdout}"
    );
    assert!(stdout.contains("\"valid\":true"), "stdout={stdout}");
    // watcher 采纳外部内容，不覆盖磁盘。
    assert_eq!(
        fs::read_to_string(dir.join("server").join("server.properties")).unwrap(),
        "motd=After\n"
    );
    assert!(
        stdout.contains("\"changed_paths\":[\"motd\"]"),
        "stdout={stdout}"
    );
    // Hub 历史/状态已采纳外部修改（revision 2）。
    let out = run_config(
        &dir,
        &["history", "minecraft.server.properties", "--output", "json"],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let history = json_of(&String::from_utf8_lossy(&out.stdout));
    let records = json_field(&history, "result")
        .and_then(ConfigValue::as_list)
        .unwrap();
    assert!(
        records.iter().any(
            |record| json_field(record, "result").and_then(ConfigValue::as_str)
                == Some("external_changed")
        ),
        "{records:?}"
    );
    let verify = Command::new(bin())
        .args(["audit", "verify", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}
