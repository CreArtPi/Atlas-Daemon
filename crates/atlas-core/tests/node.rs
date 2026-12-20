use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload, InfoSource};
use atlas_core::log::parse_stream;
use atlas_core::node::{
    init_layout, parse_player_chat, AlwaysAllow, GateDecider, NodeError, NodeRuntime, PlayerChat,
    BLOCKING_MCDR_STOP, BLOCKING_SERVER_START_PRE, BLOCKING_SERVER_STOP,
};

fn temp_dir(tag: &str) -> PathBuf {
    // 测试目录放在工作区 target/ 下，避免受系统临时目录权限/沙箱影响。
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-node-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn init_layout_creates_mcdr_files_and_atlas_dirs() {
    let dir = temp_dir("init");
    let layout = init_layout(&dir).unwrap();
    assert_eq!(layout.workdir(), dir.as_path());
    // MCDR 原位文件与目录。
    assert!(dir.join("config.yml").is_file());
    assert!(dir.join("permission.yml").is_file());
    assert!(dir.join("plugins").is_dir());
    assert!(dir.join("config").is_dir());
    assert!(dir.join("logs").is_dir());
    // Minecraft 服务端目录 + 新默认配置（working_directory: server；示例启动命令在注释中）。
    assert!(dir.join("server").is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.join("server"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "新建 server/ 应尽量为 0755");
    }
    let cfg = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(cfg.contains("working_directory: server"), "{cfg}");
    assert!(cfg.contains("java -Xmx2G -jar server.jar nogui"), "{cfg}");
    // Atlas 节点侧配置根。
    assert!(dir.join(".atlas").join("node.yml").is_file());
    assert!(dir.join(".atlas").join("keys").is_dir());
    assert!(dir.join(".atlas").join("state").is_dir());
    assert!(dir.join(".atlas").join("cache").is_dir());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_fills_missing_defaults_and_writes_back() {
    let dir = temp_dir("defaults");
    fs::write(
        dir.join("config.yml"),
        "handler: paper\nserver_start_command: echo hi\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    // 既有键保持不变。
    assert_eq!(runtime.config.get_str("handler"), Some("paper"));
    // 缺失的默认键补齐。
    assert_eq!(runtime.config.get_str("server_stop_command"), Some("stop"));
    assert_eq!(runtime.config.get_i64("watchdog_threshold"), Some(10));
    assert!(runtime.config.get_list("plugin_directories").is_some());
    // 补齐结果写回文件。
    let written = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(written.contains("plugin_directories"));
    assert!(written.contains("handler: paper"));
    // permission.yml 首次加载时按默认值生成。
    let perm = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(perm.contains("default_level: user"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dispatch_server_lines_emit_general_info_and_specific_events() {
    let dir = temp_dir("events");
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    for name in [
        events::GENERAL_INFO,
        events::PLAYER_JOINED,
        events::PLAYER_LEFT,
        events::SERVER_STARTUP,
    ] {
        let seen = Arc::clone(&seen);
        runtime
            .bus
            .register(
                name,
                None,
                Some("test"),
                Arc::new(move |event: &Event| {
                    let detail = match &event.payload {
                        EventPayload::Info(info) => info.message.clone(),
                        EventPayload::Player { name } => name.clone(),
                        _ => String::new(),
                    };
                    seen.lock().unwrap().push((event.name.clone(), detail));
                }),
            )
            .unwrap();
    }

    let lines = parse_stream(
        b"[12:00:00] [Server thread/INFO]: Alice joined the game\n\
          [12:00:01] [Server thread/INFO]: Bob left the game\n\
          [12:00:02] [Server thread/INFO]: Done (1.2s)! For help, type \"help\"\n\
          [12:00:03] [Server thread/INFO]: plain line\n",
    );
    for line in &lines {
        runtime.dispatch_server_line(line);
    }

    let got = seen.lock().unwrap().clone();
    let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            events::GENERAL_INFO,
            events::PLAYER_JOINED,
            events::GENERAL_INFO,
            events::PLAYER_LEFT,
            events::GENERAL_INFO,
            events::SERVER_STARTUP,
            events::GENERAL_INFO,
        ]
    );
    assert_eq!(got[1].1, "Alice");
    assert_eq!(got[3].1, "Bob");
    assert!(got[5].1.starts_with("Done (1.2s)"));
    assert_eq!(got[6].1, "plain line");
    // 在线玩家跟踪：joined 加入、left 移除（大小写敏感、按名字排序）。
    assert_eq!(runtime.online_players(), vec!["Alice".to_owned()]);
    assert_eq!(runtime.online_player_count(), 1);
    let more = parse_stream(
        b"[12:00:04] [Server thread/INFO]: Alice left the game\n\
          [12:00:05] [Server thread/INFO]: Carol joined the game\n",
    );
    for line in &more {
        runtime.dispatch_server_line(line);
    }
    assert_eq!(runtime.online_players(), vec!["Carol".to_owned()]);
    assert_eq!(runtime.online_player_count(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn non_vanilla_handler_only_emits_general_info() {
    let dir = temp_dir("handler");
    fs::write(dir.join("config.yml"), "handler: paper\n").unwrap();
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    for name in [events::GENERAL_INFO, events::PLAYER_JOINED] {
        let seen = Arc::clone(&seen);
        runtime
            .bus
            .register(
                name,
                None,
                None,
                Arc::new(move |event: &Event| {
                    seen.lock().unwrap().push(event.name.clone());
                }),
            )
            .unwrap();
    }
    let lines = parse_stream(b"[12:00:00] [Server thread/INFO]: Alice joined the game\n");
    runtime.dispatch_server_line(&lines[0]);
    assert_eq!(*seen.lock().unwrap(), vec![events::GENERAL_INFO.to_owned()]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn console_line_emits_user_info_with_user_source() {
    let dir = temp_dir("console");
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let seen: Arc<Mutex<Vec<(String, InfoSource)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    runtime
        .bus
        .register(
            events::USER_INFO,
            None,
            Some("test"),
            Arc::new(move |event: &Event| {
                if let EventPayload::Info(info) = &event.payload {
                    seen2
                        .lock()
                        .unwrap()
                        .push((info.message.clone(), info.source));
                }
            }),
        )
        .unwrap();
    runtime.dispatch_console_line("list");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("list".to_owned(), InfoSource::User)]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn run_server_without_start_command_is_an_error() {
    let dir = temp_dir("nostart");
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let err = runtime.run_server().unwrap_err();
    assert!(
        matches!(err, NodeError::MissingServerCommand),
        "err={err:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn vanilla_chat_extraction_for_game_commands() {
    // 解析规则：`<player> message`；无消息时接受 `<player>`；其余不匹配。
    assert_eq!(
        parse_player_chat("<Alice> hello world"),
        Some(("Alice".to_owned(), "hello world".to_owned()))
    );
    assert_eq!(
        parse_player_chat("  <Alice> !!atlas status"),
        Some(("Alice".to_owned(), "!!atlas status".to_owned()))
    );
    assert_eq!(
        parse_player_chat("<Alice>"),
        Some(("Alice".to_owned(), String::new()))
    );
    assert_eq!(parse_player_chat("Alice joined the game"), None);
    assert_eq!(parse_player_chat("plain line"), None);
    assert_eq!(parse_player_chat("<> hi"), None);
    assert_eq!(parse_player_chat("<a<b> hi"), None);
    assert_eq!(parse_player_chat("prefix <Alice> hi"), None);

    let dir = temp_dir("chat");
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    assert!(runtime.take_player_chat().is_empty());
    let lines = parse_stream(
        b"[12:00:00] [Server thread/INFO]: <Alice> hello\n\
          [12:00:01] [Server thread/INFO]: <Bob> !!atlas status\n\
          [12:00:02] [Server thread/INFO]: Carol joined the game\n\
          [12:00:03] [Server thread/INFO]: plain line\n\
          [12:00:04] [Server thread/INFO]: <Alice>\n",
    );
    for line in &lines {
        runtime.dispatch_server_line(line);
    }
    assert_eq!(
        runtime.take_player_chat(),
        vec![
            PlayerChat {
                player: "Alice".to_owned(),
                message: "hello".to_owned()
            },
            PlayerChat {
                player: "Bob".to_owned(),
                message: "!!atlas status".to_owned()
            },
            PlayerChat {
                player: "Alice".to_owned(),
                message: String::new()
            },
        ]
    );
    assert!(runtime.take_player_chat().is_empty());

    // 非 vanilla handler 不提取聊天（由对应处理器负责）。
    fs::write(dir.join("config.yml"), "handler: paper\n").unwrap();
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    runtime.dispatch_server_line(&lines[0]);
    assert!(runtime.take_player_chat().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

type GateCalls = Arc<Mutex<Vec<(String, String, u64)>>>;

struct RecordingGate {
    allow: bool,
    calls: GateCalls,
}

impl GateDecider for RecordingGate {
    fn decide(&mut self, event: &str, context: &str, now_ms: u64) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push((event.to_owned(), context.to_owned(), now_ms));
        self.allow
    }
}

#[test]
fn server_start_pre_denial_blocks_spawn_and_default_gate_allows() {
    let dir = temp_dir("gate-start");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nserver_start_command: echo gate-start-ok\n",
    )
    .unwrap();
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let started = Arc::new(Mutex::new(0usize));
    let started_listener = Arc::clone(&started);
    runtime
        .bus
        .register(
            events::SERVER_START,
            None,
            Some("test"),
            Arc::new(move |_event: &Event| {
                *started_listener.lock().unwrap() += 1;
            }),
        )
        .unwrap();

    let calls: GateCalls = Arc::new(Mutex::new(Vec::new()));
    let mut denied = RecordingGate {
        allow: false,
        calls: Arc::clone(&calls),
    };
    let err = runtime
        .run_server_with_gate(&mut denied, 1_234)
        .unwrap_err();
    match err {
        NodeError::Blocked(event) => assert_eq!(event, BLOCKING_SERVER_START_PRE),
        other => panic!("unexpected error: {other:?}"),
    }
    // 被拒绝时服务端未启动，`mcdr.server_start` 未派发；裁决上下文包含启动命令。
    assert_eq!(*started.lock().unwrap(), 0);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(
            BLOCKING_SERVER_START_PRE.to_owned(),
            "server_start_command=echo gate-start-ok".to_owned(),
            1_234
        )]
    );
    assert!(format!(
        "{}",
        NodeError::Blocked(BLOCKING_SERVER_START_PRE.to_owned())
    )
    .contains("mcdr.server_start_pre"));

    // 放行（默认 AlwaysAllow 的 run_server）后正常启动并派发事件。
    let status = runtime.run_server().unwrap();
    assert!(status.success());
    assert_eq!(*started.lock().unwrap(), 1);
    let mut always = AlwaysAllow;
    assert!(always.decide(BLOCKING_SERVER_START_PRE, "ctx", 0));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_blocking_covers_stop_events_and_rejects_non_blocking_names() {
    let dir = temp_dir("gate-stop");
    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let calls: GateCalls = Arc::new(Mutex::new(Vec::new()));

    // server_stop 被拒绝 → Blocked，且裁决器收到事件、上下文与时钟。
    let mut deny = RecordingGate {
        allow: false,
        calls: Arc::clone(&calls),
    };
    let err = runtime
        .check_blocking(BLOCKING_SERVER_STOP, "user requested stop", &mut deny, 500)
        .unwrap_err();
    match err {
        NodeError::Blocked(event) => assert_eq!(event, BLOCKING_SERVER_STOP),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(
            BLOCKING_SERVER_STOP.to_owned(),
            "user requested stop".to_owned(),
            500
        )]
    );

    // mcdr_stop 放行 → Ok。
    let mut allow = RecordingGate {
        allow: true,
        calls: Arc::clone(&calls),
    };
    runtime
        .check_blocking(BLOCKING_MCDR_STOP, "node exit", &mut allow, 600)
        .unwrap();
    assert_eq!(
        calls.lock().unwrap().last(),
        Some(&(BLOCKING_MCDR_STOP.to_owned(), "node exit".to_owned(), 600))
    );

    // 非阻塞型事件名：直接拒绝，不询问裁决器。
    let before = calls.lock().unwrap().len();
    let err = runtime
        .check_blocking(events::GENERAL_INFO, "x", &mut allow, 700)
        .unwrap_err();
    match err {
        NodeError::UnknownBlockingEvent(event) => assert_eq!(event, events::GENERAL_INFO),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(calls.lock().unwrap().len(), before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_is_idempotent_and_preserves_server_files_and_config() {
    let dir = temp_dir("init-idempotent");
    let layout = init_layout(&dir).unwrap();
    // 用户自备的 Minecraft 服务端文件与根配置文件。
    let server = layout.server_dir();
    fs::write(server.join("server.jar"), b"jar-bytes").unwrap();
    fs::write(server.join("eula.txt"), "eula=true\n").unwrap();
    fs::create_dir_all(server.join("world")).unwrap();
    fs::write(server.join("world").join("level.dat"), b"world-bytes").unwrap();
    let custom_config =
        "handler: vanilla\nworking_directory: \"\"\nserver_start_command: echo custom\n";
    let custom_permission = "default_level: guest\n";
    fs::write(dir.join("config.yml"), custom_config).unwrap();
    fs::write(dir.join("permission.yml"), custom_permission).unwrap();

    // 重复 init：不覆盖 config.yml / permission.yml / server/ 内任何文件。
    let layout2 = init_layout(&dir).unwrap();
    assert_eq!(layout2.server_dir(), server);
    assert_eq!(
        fs::read_to_string(dir.join("config.yml")).unwrap(),
        custom_config
    );
    assert_eq!(
        fs::read_to_string(dir.join("permission.yml")).unwrap(),
        custom_permission
    );
    assert_eq!(fs::read(server.join("server.jar")).unwrap(), b"jar-bytes");
    assert_eq!(
        fs::read_to_string(server.join("eula.txt")).unwrap(),
        "eula=true\n"
    );
    assert_eq!(
        fs::read(server.join("world").join("level.dat")).unwrap(),
        b"world-bytes"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_rejects_server_path_that_is_not_directory() {
    let dir = temp_dir("init-server-conflict");
    fs::write(dir.join("server"), b"not-a-directory").unwrap();
    let error = init_layout(&dir)
        .expect_err("server 文件冲突必须明确报错")
        .to_string();
    assert!(error.contains("layout error"), "{error}");
    assert!(error.contains("server"), "{error}");
    assert!(error.contains("不是目录"), "{error}");
    // 不覆盖、不做部分初始化。
    assert_eq!(fs::read(dir.join("server")).unwrap(), b"not-a-directory");
    assert!(!dir.join("config.yml").exists());
    assert!(!dir.join("permission.yml").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn working_directory_defaults_relative_absolute_and_legacy_compat() {
    // 1) 新 init 默认：server/（相对 <workdir> 解析）。
    let dir = temp_dir("wd-default");
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert_eq!(
        runtime.server_process_config().cwd.as_deref(),
        Some(dir.join("server").as_path())
    );
    assert!(dir.join("server").is_dir());
    let _ = fs::remove_dir_all(&dir);

    // 2) 旧配置缺失 working_directory：不补入 server，保持继承进程 cwd；写回也不新增该键。
    let dir = temp_dir("wd-legacy-missing");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nserver_start_command: echo ok\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert!(
        runtime.server_process_config().cwd.is_none(),
        "旧配置缺失 working_directory 应保持继承进程 cwd"
    );
    let written = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(
        !written.contains("working_directory"),
        "不得把旧配置迁移为 server：{written}"
    );
    let _ = fs::remove_dir_all(&dir);

    // 3) 旧配置显式 working_directory: ""：保持继承进程 cwd。
    let dir = temp_dir("wd-legacy-empty");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nworking_directory: \"\"\nserver_start_command: echo ok\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert!(runtime.server_process_config().cwd.is_none());
    let _ = fs::remove_dir_all(&dir);

    // 4) 显式相对路径：基于 <workdir> 解析。
    let dir = temp_dir("wd-relative");
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nworking_directory: custom_server\nserver_start_command: echo ok\n",
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert_eq!(
        runtime.server_process_config().cwd.as_deref(),
        Some(dir.join("custom_server").as_path())
    );
    let _ = fs::remove_dir_all(&dir);

    // 5) 显式绝对路径：按绝对路径解析（不拼 workdir）。
    let dir = temp_dir("wd-absolute");
    let absolute = dir.join("somewhere").join("mc");
    fs::write(
        dir.join("config.yml"),
        format!(
            "handler: vanilla\nworking_directory: {}\nserver_start_command: echo ok\n",
            absolute.display()
        ),
    )
    .unwrap();
    let runtime = NodeRuntime::load(&dir).unwrap();
    assert_eq!(
        runtime.server_process_config().cwd.as_deref(),
        Some(absolute.as_path())
    );
    let _ = fs::remove_dir_all(&dir);
}
