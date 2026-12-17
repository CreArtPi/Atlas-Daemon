use std::fs;
use std::path::PathBuf;

use atlas_core::builtin::{BuiltinCommands, CommandOutcome, ATLAS_VERSION};
use atlas_core::command::CommandSource;
use atlas_core::config::ConfigValue;
use atlas_core::node::NodeRuntime;
use atlas_core::permission::{PermissionFile, PermissionLevel};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-builtin-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(tag: &str) -> (PathBuf, NodeRuntime) {
    let dir = temp_dir(tag);
    let runtime = NodeRuntime::load(&dir).unwrap();
    (dir, runtime)
}

fn run(
    commands: &BuiltinCommands,
    runtime: &mut NodeRuntime,
    line: &str,
    source: CommandSource,
) -> (bool, String) {
    match commands.execute(runtime, line, source) {
        CommandOutcome::Handled { ok, messages, .. } => (ok, messages.join("\n")),
        CommandOutcome::NotBuiltin => panic!("expected builtin command: {line}"),
    }
}

fn run_outcome(
    commands: &BuiltinCommands,
    runtime: &mut NodeRuntime,
    line: &str,
    source: CommandSource,
) -> CommandOutcome {
    commands.execute(runtime, line, source)
}

fn console() -> CommandSource {
    CommandSource::Console
}

#[test]
fn help_aliases_and_suggestions() {
    let commands = BuiltinCommands::new();

    // 非内置命令：不接管。
    assert_eq!(
        commands.execute(&mut setup("notbuiltin").1, "say hi", console()),
        CommandOutcome::NotBuiltin
    );
    // `!!atlasfoo bar` 不匹配内置根：按命令意图行给出明确未知命令提示（不回落内置解析错误）。
    match commands.execute(&mut setup("notbuiltin2").1, "!!atlasfoo bar", console()) {
        CommandOutcome::Handled { ok, messages, .. } => {
            assert!(!ok);
            assert!(
                messages.join("\n").contains("未知命令：!!atlasfoo bar"),
                "{messages:?}"
            );
        }
        CommandOutcome::NotBuiltin => panic!("应给未知命令提示"),
    }

    let (_dir, mut runtime) = setup("help");
    let (ok, text) = run(&commands, &mut runtime, "!!help", console());
    assert!(ok);
    assert!(text.contains("可用命令"), "text={text}");
    assert!(text.contains("!!atlas"), "text={text}");

    let (ok, text) = run(&commands, &mut runtime, "!!atlas", console());
    assert!(ok);
    assert!(text.contains(ATLAS_VERSION), "text={text}");
    assert!(text.contains("!!atlas status"), "text={text}");
    assert!(text.contains("reload (r)"), "text={text}");
    assert!(text.contains("permission (perm)"), "text={text}");

    // 子命令帮助与缩写。
    let (ok, text) = run(&commands, &mut runtime, "!!atlas reload", console());
    assert!(ok, "text={text}");
    assert!(text.contains("热重载用法"), "text={text}");
    let (_, text) = run(&commands, &mut runtime, "!!atlas r", console());
    assert!(text.contains("热重载用法"), "text={text}");
    let (_, text) = run(&commands, &mut runtime, "!!atlas perm", console());
    assert!(text.contains("权限管理用法"), "text={text}");
    let (_, text) = run(&commands, &mut runtime, "!!atlas plg", console());
    assert!(text.contains("插件管理用法"), "text={text}");
    let (_, text) = run(&commands, &mut runtime, "!!atlas pref", console());
    assert!(text.contains("偏好设置用法"), "text={text}");
    let (_, text) = run(&commands, &mut runtime, "!!atlas server", console());
    assert!(text.contains("服务端控制用法"), "text={text}");

    // 补全：字面量、别名与枚举值。
    let suggestions = commands.suggest("!!atlas rel");
    assert!(
        suggestions.contains(&"reload".to_owned()),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest("!!atlas permission set Steve adm");
    assert_eq!(suggestions, vec!["admin".to_owned()]);
    let suggestions = commands.suggest("!!atlas reload ");
    assert!(
        suggestions.contains(&"config".to_owned()),
        "{suggestions:?}"
    );
    assert!(suggestions.contains(&"all".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest("!!atlas status ");
    assert!(suggestions.is_empty(), "{suggestions:?}");

    let _ = fs::remove_dir_all(&_dir);
}

#[test]
fn permission_commands_modify_list_query_remove_and_persist() {
    let commands = BuiltinCommands::new();
    let (dir, mut runtime) = setup("perm");
    let perm_path = dir.join("permission.yml");

    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Steve admin",
        console(),
    );
    assert!(ok, "text={text}");
    assert!(
        text.contains("Steve") && text.contains("admin (3)"),
        "text={text}"
    );
    assert_eq!(
        runtime.permissions.effective_level("Steve"),
        PermissionLevel::Admin
    );
    let on_disk = fs::read_to_string(&perm_path).unwrap();
    assert!(on_disk.contains("admin:"), "disk={on_disk}");
    assert!(on_disk.contains("- Steve"), "disk={on_disk}");

    let (ok, text) = run(&commands, &mut runtime, "!!atlas perm q Steve", console());
    assert!(ok);
    assert!(text.contains("Steve 的权限等级为 admin (3)"), "text={text}");

    let (ok, _) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Carol owner",
        console(),
    );
    assert!(ok);
    let (ok, _) = run(
        &commands,
        &mut runtime,
        "!!atlas perm set Bob helper",
        console(),
    );
    assert!(ok);
    // 权限提升到更高等级时从原等级列表移除（生效等级取最高）。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Bob admin",
        console(),
    );
    assert!(ok, "text={text}");
    assert_eq!(
        runtime.permissions.effective_level("Bob"),
        PermissionLevel::Admin
    );
    assert!(!runtime.permissions.helper.contains(&"Bob".to_owned()));

    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission list",
        console(),
    );
    assert!(ok);
    assert!(text.contains("owner (4): Carol"), "text={text}");
    assert!(text.contains("admin (3): Steve, Bob"), "text={text}");
    assert!(text.contains("helper (2): （空）"), "text={text}");
    assert!(text.contains("default_level：user (1)"), "text={text}");

    let (ok, text) = run(&commands, &mut runtime, "!!atlas perm list 3", console());
    assert!(ok);
    assert!(text.contains("admin (3): Steve, Bob"), "text={text}");
    assert!(!text.contains("Carol"), "text={text}");

    // setdefault 立即生效并落盘。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas perm setd helper",
        console(),
    );
    assert!(ok, "text={text}");
    assert_eq!(runtime.permissions.default_level, PermissionLevel::Helper);
    let on_disk = PermissionFile::parse(&fs::read_to_string(&perm_path).unwrap()).unwrap();
    assert_eq!(on_disk.default_level, PermissionLevel::Helper);
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission query Dave",
        console(),
    );
    assert!(ok);
    assert!(text.contains("Dave 的权限等级为 helper (2)"), "text={text}");

    // 查询命令发送者自身。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission query",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok);
    assert!(text.contains("Bob 的权限等级为 admin (3)"), "text={text}");
    let (ok, text) = run(&commands, &mut runtime, "!!atlas perm q", console());
    assert!(ok);
    assert!(
        text.contains("控制台 的权限等级为 owner (4)"),
        "text={text}"
    );

    // 移除玩家；再次移除给出明确提示。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission remove Steve",
        console(),
    );
    assert!(ok);
    assert!(text.contains("已从权限文件移除 Steve"), "text={text}");
    assert!(!fs::read_to_string(&perm_path).unwrap().contains("Steve"));
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas perm remove Steve",
        console(),
    );
    assert!(ok);
    assert!(text.contains("不在权限文件中"), "text={text}");

    // 参数错误：无效等级 / 缺参 / 未知子命令 / 未知参数。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Steve superuser",
        console(),
    );
    assert!(!ok, "text={text}");
    assert!(text.contains("参数 `level` 无效"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Steve",
        console(),
    );
    assert!(!ok);
    assert!(text.contains("缺少参数"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission frobnicate",
        console(),
    );
    assert!(!ok);
    assert!(text.contains("未知子命令或参数"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission list 9",
        console(),
    );
    assert!(!ok);
    assert!(text.contains("参数 `level` 无效"), "text={text}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reload_config_permission_and_all_from_disk() {
    let commands = BuiltinCommands::new();
    let (dir, mut runtime) = setup("reload");

    // 直接改盘上的 permission.yml 与 config.yml，再用命令重载。
    fs::write(
        dir.join("permission.yml"),
        "default_level: user\nowner:\n  - Alice\nadmin: []\nhelper: []\nuser: []\nguest: []\n",
    )
    .unwrap();
    fs::write(
        dir.join("config.yml"),
        "handler: paper\nserver_start_command: echo reloaded\n",
    )
    .unwrap();

    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas reload permission",
        console(),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("权限文件已重新加载"), "text={text}");
    assert_eq!(
        runtime.permissions.effective_level("Alice"),
        PermissionLevel::Owner
    );

    let (ok, text) = run(&commands, &mut runtime, "!!atlas reload config", console());
    assert!(ok, "text={text}");
    assert!(text.contains("配置文件已重新加载"), "text={text}");
    assert_eq!(runtime.config.get_str("handler"), Some("paper"));
    // 缺失的默认键在重载时补齐并写回。
    assert_eq!(runtime.config.get_i64("watchdog_threshold"), Some(10));
    let cfg_text = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(cfg_text.contains("plugin_directories"), "cfg={cfg_text}");
    assert!(cfg_text.contains("handler: paper"), "cfg={cfg_text}");

    // 缩写 `!!atlas r cfg` 同样生效。
    fs::write(
        dir.join("config.yml"),
        "handler: vanilla\nserver_start_command: echo reloaded\n",
    )
    .unwrap();
    let (ok, text) = run(&commands, &mut runtime, "!!atlas r cfg", console());
    assert!(ok, "text={text}");
    assert_eq!(runtime.config.get_str("handler"), Some("vanilla"));

    // reload all 同时重载配置、权限，并说明插件未重载。
    fs::write(
        dir.join("permission.yml"),
        "default_level: guest\nowner: []\nadmin: []\nhelper: []\nuser: []\nguest: []\n",
    )
    .unwrap();
    let (ok, text) = run(&commands, &mut runtime, "!!atlas r all", console());
    assert!(ok, "text={text}");
    assert_eq!(runtime.permissions.default_level, PermissionLevel::Guest);
    assert!(text.contains("配置文件已重新加载"), "text={text}");
    assert!(text.contains("权限文件已重新加载"), "text={text}");
    assert!(text.contains("插件未重载"), "text={text}");

    // reload plugin：明确提示尚未接入。
    let (ok, text) = run(&commands, &mut runtime, "!!atlas reload plugin", console());
    assert!(!ok, "text={text}");
    assert!(text.contains("插件系统尚未接入"), "text={text}");
    let (ok, text) = run(&commands, &mut runtime, "!!atlas r plg", console());
    assert!(!ok);
    assert!(text.contains("插件系统尚未接入"), "text={text}");

    // 损坏的权限文件 → 明确报错，不破坏内存中的旧权限。
    fs::write(dir.join("permission.yml"), "default_level: nope\n").unwrap();
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas reload permission",
        console(),
    );
    assert!(!ok, "text={text}");
    assert!(text.contains("重载权限失败"), "text={text}");
    assert_eq!(runtime.permissions.default_level, PermissionLevel::Guest);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn status_role_based_behavior_and_unimplemented_subcommands() {
    let commands = BuiltinCommands::new();
    let (dir, mut runtime) = setup("status");

    // 控制台（owner）：完整状态与 owner 专属信息。
    let (ok, text) = run(&commands, &mut runtime, "!!atlas status", console());
    assert!(ok, "text={text}");
    assert!(text.contains(ATLAS_VERSION), "text={text}");
    assert!(text.contains("handler：vanilla"), "text={text}");
    assert!(
        text.contains("server_start_command：（未配置）"),
        "text={text}"
    );
    assert!(
        text.contains("default_level=user，共 0 名玩家"),
        "text={text}"
    );
    assert!(text.contains("(owner) config："), "text={text}");
    assert!(text.contains("(owner) permission："), "text={text}");
    assert!(text.contains("插件系统尚未接入"), "text={text}");

    // 配置了启动命令后 status 显示命令。
    runtime.config.set(
        "server_start_command",
        ConfigValue::Str("echo server".to_owned()),
    );
    let (ok, text) = run(&commands, &mut runtime, "!!atlas status", console());
    assert!(ok);
    assert!(
        text.contains("server_start_command：echo server"),
        "text={text}"
    );

    // 普通玩家（默认 user）：裸 !!atlas 显示版本；其余命令权限不足。
    let bob = CommandSource::Player("Bob".to_owned());
    let (ok, text) = run(&commands, &mut runtime, "!!atlas", bob.clone());
    assert!(ok, "text={text}");
    assert!(text.contains(ATLAS_VERSION), "text={text}");
    assert!(text.contains("至少需要 admin"), "text={text}");
    let (ok, text) = run(&commands, &mut runtime, "!!atlas status", bob.clone());
    assert!(!ok, "text={text}");
    assert!(text.contains("权限不足"), "text={text}");
    assert!(text.contains("admin"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Carol owner",
        bob.clone(),
    );
    assert!(!ok);
    assert!(text.contains("权限不足"), "text={text}");
    assert_eq!(
        runtime.permissions.effective_level("Carol"),
        PermissionLevel::User
    );

    // 提为 admin 后可用管理命令，但看不到 owner 专属信息。
    let (ok, _) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Bob admin",
        console(),
    );
    assert!(ok);
    let (ok, text) = run(&commands, &mut runtime, "!!atlas status", bob.clone());
    assert!(ok, "text={text}");
    assert!(!text.contains("(owner)"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Carol helper",
        bob.clone(),
    );
    assert!(ok, "text={text}");
    assert_eq!(
        runtime.permissions.effective_level("Carol"),
        PermissionLevel::Helper
    );

    // 提为 owner 后可见 owner 专属信息；插件来源视为 owner。
    let (ok, _) = run(
        &commands,
        &mut runtime,
        "!!atlas permission set Bob owner",
        console(),
    );
    assert!(ok);
    let (ok, text) = run(&commands, &mut runtime, "!!atlas status", bob);
    assert!(ok, "text={text}");
    assert!(text.contains("(owner) config："), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas status",
        CommandSource::Plugin("test-plugin".to_owned()),
    );
    assert!(ok);
    assert!(text.contains("(owner) config："), "text={text}");

    // 尚未接入的子命令：解析通过但给出明确提示，不静默失败。
    for (line, marker) in [
        ("!!atlas plugin list", "plugin list"),
        ("!!atlas plg info my_plugin", "plugin info"),
        ("!!atlas plugin load another_plugin.py", "plugin load"),
        ("!!atlas plugin reloadall", "plugin reloadall"),
        ("!!atlas preference list", "preference list"),
        ("!!atlas pref language", "preference"),
        ("!!atlas preference language set zh_cn", "preference set"),
        ("!!atlas pref language reset", "preference reset"),
    ] {
        let (ok, text) = run(&commands, &mut runtime, line, console());
        assert!(!ok, "line={line} text={text}");
        assert!(text.contains("尚未接入"), "line={line} text={text}");
        assert!(text.contains(marker), "line={line} text={text}");
    }

    // 未知子命令与多余参数。
    let (ok, text) = run(&commands, &mut runtime, "!!atlas frobnicate", console());
    assert!(!ok);
    assert!(text.contains("未知子命令或参数：frobnicate"), "text={text}");
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas server start extra",
        console(),
    );
    assert!(!ok);
    assert!(text.contains("未知子命令或参数：extra"), "text={text}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn server_commands_are_parsed_into_controller_actions() {
    use atlas_core::builtin::ServerCommand;

    let commands = BuiltinCommands::new();
    let (dir, mut runtime) = setup("server-actions");

    for (line, expected) in [
        ("!!atlas server start", ServerCommand::Start),
        ("!!atlas server stop", ServerCommand::Stop),
        ("!!atlas server stop_exit", ServerCommand::StopExit),
        ("!!atlas server restart", ServerCommand::Restart),
        ("!!atlas server kill", ServerCommand::Kill),
        ("!!atlas server exit", ServerCommand::Exit),
    ] {
        match run_outcome(&commands, &mut runtime, line, console()) {
            CommandOutcome::Handled {
                ok,
                messages,
                server,
            } => {
                assert!(ok, "line={line} messages={messages:?}");
                assert!(messages.is_empty(), "line={line} messages={messages:?}");
                assert_eq!(server, Some(expected), "line={line}");
            }
            other => panic!("line={line} outcome={other:?}"),
        }
    }

    // 服务端帮助不再包含"尚未接入"字样。
    let (ok, text) = run(&commands, &mut runtime, "!!atlas server", console());
    assert!(ok, "text={text}");
    assert!(
        text.contains("服务端控制用法（由节点控制循环执行）"),
        "text={text}"
    );
    assert!(!text.contains("尚未接入"), "text={text}");
    assert!(text.contains("server stop_exit"), "text={text}");

    // 普通玩家不能执行服务端控制命令（根命令需 admin）。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        "!!atlas server kill",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(!ok, "text={text}");
    assert!(text.contains("权限不足"), "text={text}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plugin_commands_route_to_plugin_control() {
    use atlas_core::plugin::{PluginCommandInfo, PluginControl, PluginControlOutcome};

    struct FakePlugins {
        calls: Vec<String>,
        command_calls: Vec<(String, String, u8, String)>,
    }

    impl FakePlugins {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                command_calls: Vec::new(),
            }
        }

        fn record(&mut self, call: &str) -> PluginControlOutcome {
            self.calls.push(call.to_owned());
            PluginControlOutcome::ok(vec![format!("ok:{call}")])
        }

        fn infos() -> Vec<PluginCommandInfo> {
            let command =
                |prefix: &str, name: &str, description: &str, level: u8, usage: Option<&str>| {
                    PluginCommandInfo {
                        prefix: prefix.to_owned(),
                        name: name.to_owned(),
                        trigger: format!("{prefix}{name}"),
                        description: description.to_owned(),
                        level,
                        plugin_id: "demo".to_owned(),
                        usage: usage.map(str::to_owned),
                    }
                };
            vec![
                command("!!", "hello", "say hello", 1, Some("<who> [times:1|2|3]")),
                command("!!", "admin", "admin only", 3, None),
                command("!!", "pb", "players bridge", 0, None),
                command("!!", "here", "here", 0, None),
                command("@", "foo", "at foo", 0, None),
                command("@@", "bar", "double at bar", 0, None),
            ]
        }
    }

    impl PluginControl for FakePlugins {
        fn plugin_list(&mut self) -> PluginControlOutcome {
            self.record("list")
        }
        fn plugin_info(&mut self, plugin_id: &str) -> PluginControlOutcome {
            if plugin_id == "missing" {
                self.calls.push(format!("info:{plugin_id}"));
                return PluginControlOutcome::failed(format!("找不到插件 `{plugin_id}`"));
            }
            self.record(&format!("info:{plugin_id}"))
        }
        fn plugin_load(&mut self, file_name: &str) -> PluginControlOutcome {
            self.record(&format!("load:{file_name}"))
        }
        fn plugin_enable(&mut self, file_name: &str) -> PluginControlOutcome {
            self.record(&format!("enable:{file_name}"))
        }
        fn plugin_reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
            self.record(&format!("reload:{plugin_id}"))
        }
        fn plugin_unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
            self.record(&format!("unload:{plugin_id}"))
        }
        fn plugin_disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
            self.record(&format!("disable:{plugin_id}"))
        }
        fn plugin_reloadall(&mut self) -> PluginControlOutcome {
            self.record("reloadall")
        }
        fn plugin_reload_changed(&mut self) -> PluginControlOutcome {
            self.record("reload_changed")
        }
        fn plugin_help(&mut self) -> Vec<String> {
            self.calls.push("help".to_owned());
            vec![
                "插件命令帮助（完整触发词）：".to_owned(),
                "!!pb：players bridge（需要 guest (0)；插件 `demo`）".to_owned(),
                "@foo：at foo（需要 guest (0)；插件 `demo`）".to_owned(),
                "@@bar：double at bar（需要 guest (0)；插件 `demo`）".to_owned(),
            ]
        }
        fn plugin_counts(&mut self) -> (usize, usize) {
            self.calls.push("counts".to_owned());
            (1, 2)
        }
        fn plugin_commands(&mut self) -> Vec<PluginCommandInfo> {
            Self::infos()
        }
        fn plugin_suggest(&mut self, trigger: &str, args_prefix: &str) -> Vec<String> {
            if trigger != "!!hello" {
                return Vec::new();
            }
            let trailing = args_prefix.is_empty() || args_prefix.ends_with(' ');
            let tokens: Vec<&str> = args_prefix.split_whitespace().collect();
            let position = if trailing {
                tokens.len()
            } else {
                tokens.len().saturating_sub(1)
            };
            let current = if trailing {
                ""
            } else {
                tokens.last().copied().unwrap_or("")
            };
            let candidates: &[&str] = match position {
                0 => &["Alice", "Bob"],
                1 => &["1", "2", "3"],
                _ => return Vec::new(),
            };
            candidates
                .iter()
                .filter(|candidate| candidate.starts_with(current))
                .map(|candidate| (*candidate).to_owned())
                .collect()
        }
        fn plugin_execute_command(
            &mut self,
            trigger: &str,
            args: &str,
            source_level: u8,
            source: &str,
        ) -> Option<PluginControlOutcome> {
            self.command_calls.push((
                trigger.to_owned(),
                args.to_owned(),
                source_level,
                source.to_owned(),
            ));
            match trigger {
                "!!hello" => Some(PluginControlOutcome::ok(vec![format!(
                    "hello from plugin (source={source} level={source_level} args={args})"
                )])),
                "!!admin" => Some(PluginControlOutcome::failed(
                    "权限不足：需要 admin (3) 权限",
                )),
                "!!pb" => Some(PluginControlOutcome::ok(vec![format!(
                    "pong from !!pb (args={args})"
                )])),
                "!!here" => Some(PluginControlOutcome::ok(vec![format!(
                    "here (args={args})"
                )])),
                "@foo" => Some(PluginControlOutcome::ok(vec![format!("foo (args={args})")])),
                "@@bar" => Some(PluginControlOutcome::ok(vec![format!("bar (args={args})")])),
                _ => None,
            }
        }
    }

    let commands = BuiltinCommands::new();
    let (dir, mut runtime) = setup("plugin-control");
    let mut plugins = FakePlugins::new();

    fn run_with(
        commands: &BuiltinCommands,
        runtime: &mut NodeRuntime,
        plugins: &mut FakePlugins,
        line: &str,
    ) -> (bool, String) {
        match commands.execute_with_plugins(runtime, line, console(), Some(plugins)) {
            CommandOutcome::Handled { ok, messages, .. } => (ok, messages.join("\n")),
            CommandOutcome::NotBuiltin => panic!("expected handled: {line}"),
        }
    }

    fn run_as(
        commands: &BuiltinCommands,
        runtime: &mut NodeRuntime,
        plugins: &mut FakePlugins,
        line: &str,
        source: CommandSource,
    ) -> (bool, String) {
        match commands.execute_with_plugins(runtime, line, source, Some(plugins)) {
            CommandOutcome::Handled { ok, messages, .. } => (ok, messages.join("\n")),
            CommandOutcome::NotBuiltin => panic!("expected handled: {line}"),
        }
    }

    // 内置 `!!atlas` 插件子命令路由到 PluginControl，输出统一加 `[MCDR] ` 前缀。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas plugin list");
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] ok:list"), "text={text}");
    let (ok, text) = run_with(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas plugin info demo",
    );
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] ok:info:demo"), "text={text}");
    // 失败结果：ok=false 且消息带前缀。
    let (ok, text) = run_with(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas plg info missing",
    );
    assert!(!ok, "text={text}");
    assert!(text.contains("[MCDR] 找不到插件 `missing`"), "text={text}");
    for (line, marker) in [
        ("!!atlas plugin load demo.atlas", "ok:load:demo.atlas"),
        (
            "!!atlas plugin enable demo.atlas.disabled",
            "ok:enable:demo.atlas.disabled",
        ),
        ("!!atlas plugin reload demo", "ok:reload:demo"),
        ("!!atlas plugin unload demo", "ok:unload:demo"),
        ("!!atlas plugin disable demo", "ok:disable:demo"),
        ("!!atlas plugin reloadall", "ok:reloadall"),
    ] {
        let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, line);
        assert!(ok, "line={line} text={text}");
        assert!(text.contains(marker), "line={line} text={text}");
    }
    let (ok, text) = run_with(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas reload plugin",
    );
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] ok:reload_changed"), "text={text}");

    // status 显示宿主提供的插件计数；!!help 追加插件命令帮助（完整触发词）。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas status");
    assert!(ok, "text={text}");
    assert!(text.contains("已加载插件：1（已安装 2）"), "text={text}");
    assert!(!text.contains("插件系统尚未接入"), "text={text}");
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!help");
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] 插件命令帮助（完整触发词）："),
        "text={text}"
    );
    assert!(text.contains("!!pb：players bridge"), "text={text}");
    assert!(text.contains("@foo：at foo"), "text={text}");
    assert!(text.contains("@@bar：double at bar"), "text={text}");
    assert!(!text.contains("!!atlas pb"), "text={text}");

    assert_eq!(
        plugins.calls,
        vec![
            "list",
            "info:demo",
            "info:missing",
            "load:demo.atlas",
            "enable:demo.atlas.disabled",
            "reload:demo",
            "unload:demo",
            "disable:demo",
            "reloadall",
            "reload_changed",
            "counts",
            "help",
        ]
    );

    // ===== 新命令模型：`!!atlas` 只走内置；插件命令按完整触发词匹配 =====
    plugins.command_calls.clear();

    // `!!atlas <插件命令名>` 不进入插件命令表（`!!atlas pb`/`!!atlas hello` 都不执行插件命令）。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas pb");
    assert!(!ok, "text={text}");
    assert!(text.contains("未知子命令或参数：pb"), "text={text}");
    assert!(
        plugins.command_calls.is_empty(),
        "{:?}",
        plugins.command_calls
    );
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas hello world");
    assert!(!ok, "text={text}");
    assert!(text.contains("未知子命令或参数：hello"), "text={text}");
    assert!(
        plugins.command_calls.is_empty(),
        "{:?}",
        plugins.command_calls
    );

    // 旧根 `!!MCDR` 不再有效（含 `!!mcdr`、`!!MCDRfoo`、`!!MCDR status`）：明确未知命令提示，不执行内置/插件。
    for line in ["!!MCDR status", "!!mcdr status", "!!MCDRfoo", "!!mcdr"] {
        let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, line);
        assert!(!ok, "line={line} text={text}");
        assert!(
            text.contains(&format!("[MCDR] 未知命令：{line}（输入 !!help 查看帮助）")),
            "line={line} text={text}"
        );
        assert!(!text.contains("服务端状态"), "line={line} text={text}");
    }
    // `!!atlasfoo` 不误匹配 `!!atlas`（按未知命令处理；插件表无此触发词，不会执行任何插件命令）。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlasfoo");
    assert!(!ok, "text={text}");
    assert!(text.contains("[MCDR] 未知命令：!!atlasfoo"), "text={text}");
    // `!!atlas` 前缀在 `!!atlas` 之外的写法（带不同分隔）也不会被误当内置根。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlasstatus");
    assert!(!ok, "text={text}");
    assert!(
        text.contains("[MCDR] 未知命令：!!atlasstatus"),
        "text={text}"
    );
    plugins.command_calls.clear();

    // 自定义前缀插件命令：`!!pb`、`!!here`、`@foo`、`@@bar` 均可执行，参数原样传递。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!pb");
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] pong from !!pb (args=)"),
        "text={text}"
    );
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some(("!!pb".to_owned(), String::new(), 4, "console".to_owned()))
    );
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!pb a b");
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] pong from !!pb (args=a b)"),
        "text={text}"
    );
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some(("!!pb".to_owned(), "a b".to_owned(), 4, "console".to_owned()))
    );
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!here");
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] here (args=)"), "text={text}");
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "@foo x y");
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] foo (args=x y)"), "text={text}");
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some(("@foo".to_owned(), "x y".to_owned(), 4, "console".to_owned()))
    );
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "@@bar");
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] bar (args=)"), "text={text}");
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some(("@@bar".to_owned(), String::new(), 4, "console".to_owned()))
    );

    // 大小写敏感、整词精确：`@FOO`/`@@foo`/`!!PB` 不匹配已注册触发词，给明确未知命令提示。
    for line in ["@FOO", "@@foo", "!!PB"] {
        let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, line);
        assert!(!ok, "line={line} text={text}");
        assert!(
            text.contains(&format!("[MCDR] 未知命令：{line}（输入 !!help 查看帮助）")),
            "line={line} text={text}"
        );
    }

    // 插件命令（`!!hello`）与玩家来源：传入调用者权限等级（Bob 为 user=1）与玩家名；多参数原样。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!hello world");
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] hello from plugin (source=console level=4 args=world)"),
        "text={text}"
    );
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some((
            "!!hello".to_owned(),
            "world".to_owned(),
            4,
            "console".to_owned()
        ))
    );
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!hello a b",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] hello from plugin (source=Bob level=1 args=a b)"),
        "text={text}"
    );
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some(("!!hello".to_owned(), "a b".to_owned(), 1, "Bob".to_owned()))
    );
    // 低权限玩家也能使用自定义前缀的插件命令（不经过 `!!atlas` 根 admin 门）。
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "@foo hi",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] foo (args=hi)"), "text={text}");
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!pb",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(
        text.contains("[MCDR] pong from !!pb (args=)"),
        "text={text}"
    );

    // 插件返回的失败结果：ok=false 且消息加 `[MCDR] ` 前缀（权限不足由宿主/插件决定）。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!admin");
    assert!(!ok, "text={text}");
    assert!(
        text.contains("[MCDR] 权限不足：需要 admin (3) 权限"),
        "text={text}"
    );

    // 未知插件触发词：明确“未知命令”提示，不回落到 `!!atlas` 内置解析错误；参数原样传入。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!nope arg1");
    assert!(!ok, "text={text}");
    assert!(
        text.contains("[MCDR] 未知命令：!!nope arg1（输入 !!help 查看帮助）"),
        "text={text}"
    );
    assert_eq!(
        plugins.command_calls.last().cloned(),
        Some((
            "!!nope".to_owned(),
            "arg1".to_owned(),
            4,
            "console".to_owned()
        ))
    );
    for line in ["@nope", "@@nope"] {
        let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, line);
        assert!(!ok, "line={line} text={text}");
        assert!(
            text.contains(&format!("[MCDR] 未知命令：{line}（输入 !!help 查看帮助）")),
            "line={line} text={text}"
        );
    }

    // 非命令意图行（不以 `!!`/`@`/已注册非字母数字前缀开头、也不匹配触发词）→ NotBuiltin（控制台转发/聊天忽略）。
    for line in ["say hello", "hello world", "pb"] {
        let outcome =
            commands.execute_with_plugins(&mut runtime, line, console(), Some(&mut plugins));
        assert!(
            matches!(outcome, CommandOutcome::NotBuiltin),
            "line={line} 应为 NotBuiltin"
        );
    }

    // 权限行为：非 admin 的 `!!atlas ...` 命中根 admin 门（保持原行为）；`!!atlas nosuch` 不 fallback 插件。
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas status",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(!ok, "text={text}");
    assert!(
        text.contains("权限不足：需要 admin (3) 权限"),
        "text={text}"
    );
    plugins.command_calls.clear();
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas nosuch",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(!ok, "text={text}");
    assert!(
        text.contains("权限不足：需要 admin (3) 权限"),
        "text={text}"
    );
    assert!(plugins.command_calls.is_empty());
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas nosuch");
    assert!(!ok, "text={text}");
    assert!(text.contains("未知子命令或参数：nosuch"), "text={text}");
    assert!(plugins.command_calls.is_empty());

    // 裸 `!!atlas`：非 admin 显示版本提示；admin/控制台走根帮助。
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!atlas",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(
        text.contains("使用 !!atlas 命令至少需要 admin 权限"),
        "text={text}"
    );
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas");
    assert!(ok, "text={text}");
    assert!(text.contains("!!atlas status"), "text={text}");

    // `!!help` 不要求 admin（玩家可用），列出内置总览与插件帮助（完整触发词）。
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!help",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("可用命令："), "text={text}");
    assert!(text.contains("插件命令帮助（完整触发词）："), "text={text}");
    assert!(text.contains("!!pb：players bridge"), "text={text}");
    // `!!help ...` 同样按帮助处理（不进入插件命令表）。
    plugins.command_calls.clear();
    let (ok, text) = run_as(
        &commands,
        &mut runtime,
        &mut plugins,
        "!!help anything",
        CommandSource::Player("Bob".to_owned()),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("可用命令："), "text={text}");
    assert!(plugins.command_calls.is_empty());

    // ===== 补全：`!!`/`@`/`@@` 补完整触发词；`!!atlas ` 只补内置子命令 =====
    let suggestions = commands.suggest_with_plugins("!!", Some(&mut plugins));
    for expected in ["!!atlas", "!!hello", "!!pb", "!!here", "!!admin"] {
        assert!(
            suggestions.contains(&expected.to_owned()),
            "expected {expected}: {suggestions:?}"
        );
    }
    assert!(!suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    assert!(
        !suggestions.contains(&"@@bar".to_owned()),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!p", Some(&mut plugins));
    assert!(suggestions.contains(&"!!pb".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest_with_plugins("@", Some(&mut plugins));
    assert!(suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    assert!(suggestions.contains(&"@@bar".to_owned()), "{suggestions:?}");
    assert!(!suggestions.contains(&"!!pb".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest_with_plugins("@@", Some(&mut plugins));
    assert!(suggestions.contains(&"@@bar".to_owned()), "{suggestions:?}");
    assert!(!suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    // `!!atlas ` 只补内置子命令，不出现插件触发词。
    let suggestions = commands.suggest_with_plugins("!!atlas ", Some(&mut plugins));
    assert!(
        suggestions.contains(&"status".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        suggestions.contains(&"reload".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        !suggestions.iter().any(|item| item.starts_with("!!pb")
            || item.starts_with("!!hello")
            || item.starts_with('@')),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!atlas p", Some(&mut plugins));
    assert!(
        suggestions.contains(&"plugin".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        !suggestions
            .iter()
            .any(|item| item == "!!pb" || item == "!!hello"),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!atlas", Some(&mut plugins));
    assert!(
        !suggestions.contains(&"!!hello".to_owned()),
        "{suggestions:?}"
    );
    assert!(!suggestions.contains(&"!!pb".to_owned()), "{suggestions:?}");
    // 内置候选 + 触发词候选合并；无宿主时仅内置候选。
    let suggestions = commands.suggest_with_plugins("!!atlas rel", Some(&mut plugins));
    assert!(
        suggestions.contains(&"reload".to_owned()),
        "{suggestions:?}"
    );
    // 无插件宿主时仅内置候选：`!!`/`!!a` 都只补内置根 `!!atlas`，不出现插件触发词。
    assert_eq!(
        commands.suggest_with_plugins("!!", None),
        vec!["!!atlas".to_owned()]
    );
    assert_eq!(
        commands.suggest_with_plugins("!!a", None),
        vec!["!!atlas".to_owned()]
    );
    assert!(commands.suggest_with_plugins("@", None).is_empty());
    // 触发词后的参数补全：`!!hello ` / `!!hello Al` / 多参数位置 / 无候选。
    let suggestions = commands.suggest_with_plugins("!!hello ", Some(&mut plugins));
    assert_eq!(suggestions, vec!["Alice".to_owned(), "Bob".to_owned()]);
    let suggestions = commands.suggest_with_plugins("!!hello Al", Some(&mut plugins));
    assert_eq!(suggestions, vec!["Alice".to_owned()]);
    let suggestions = commands.suggest_with_plugins("!!hello Alice ", Some(&mut plugins));
    assert_eq!(
        suggestions,
        vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]
    );
    let suggestions = commands.suggest_with_plugins("!!hello Alice 2", Some(&mut plugins));
    assert_eq!(suggestions, vec!["2".to_owned()]);
    assert!(commands
        .suggest_with_plugins("!!hello Alice 1 2", Some(&mut plugins))
        .is_empty());
    assert!(commands
        .suggest_with_plugins("!!nope ", Some(&mut plugins))
        .is_empty());
    assert!(commands
        .suggest_with_plugins("@foo ", Some(&mut plugins))
        .is_empty());

    // `reload all`：配置 + 权限 + 插件（有宿主时）一并重载。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas reload all");
    assert!(ok, "text={text}");
    assert!(text.contains("配置文件已重新加载"), "text={text}");
    assert!(text.contains("权限文件已重新加载"), "text={text}");
    assert!(text.contains("[MCDR] ok:reload_changed"), "text={text}");
    assert!(!text.contains("插件未重载"), "text={text}");
    // status 文案不再声称"未托管/无长驻进程"（服务端由控制循环管理）。
    let (ok, text) = run_with(&commands, &mut runtime, &mut plugins, "!!atlas status");
    assert!(ok, "text={text}");
    assert!(text.contains("由控制循环管理"), "text={text}");
    assert!(!text.contains("未托管"), "text={text}");
    let _ = fs::remove_dir_all(&dir);
}
