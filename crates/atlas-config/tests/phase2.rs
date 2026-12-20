//! Phase 2（Minecraft Integration + 旧配置写路径收口）服务级测试。
//!
//! 覆盖：自动发现/注册、组件检测、内置 Minecraft/权限 Schema 经 Service 生效、secret 脱敏、
//! 权限/保护 ID/grants、reload/apply/mark_applied 语义、watcher 外部变更（含注释变更/非法外部修改/
//! 新文件发现）、unvalidated 写策略、runtime 只读视图、apply_text 旧路径适配。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use atlas_config::audit::RecordingAuditSink;
use atlas_config::document::ConfigStatus;
use atlas_config::permissions::{ConfigGrant, ConfigPrincipal};
use atlas_config::service::{ApplyMode, ConfigContext, ConfigHubOptions, ConfigService};
use atlas_config::value::{get_value, ConfigPath};
use atlas_config::ConfigErrorCode;
use atlas_core::config::ConfigValue;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-config-p2-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const CONFIG_YML: &str = "# p2 node config\nschema_version: 1\nhandler: vanilla\nworking_directory: server\n# keep comment\ncustom_key: keep-me\nwatchdog_threshold: 0\n";

const PERMISSION_YML: &str = "# manual permission header\ndefault_level: user\nowner: []\nadmin: []\nhelper: []\nuser: []\nguest: []\n# custom comment\ncustom_field: keep-me\n";

fn write_fixture(dir: &PathBuf) {
    fs::write(dir.join("config.yml"), CONFIG_YML).unwrap();
    fs::write(dir.join("permission.yml"), PERMISSION_YML).unwrap();
    fs::create_dir_all(dir.join(".atlas")).unwrap();
    fs::write(
        dir.join(".atlas").join("node.yml"),
        "schema_version: 1\nnode_logs:\n  enabled: true\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("server").join("config")).unwrap();
    fs::create_dir_all(dir.join("server").join("plugins").join("Demo")).unwrap();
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
    fs::write(dir.join("config").join("custom.yml"), "feature: true\n").unwrap();
}

fn open(dir: &PathBuf) -> (ConfigService, Arc<RecordingAuditSink>) {
    let audit = Arc::new(RecordingAuditSink::new());
    let service = ConfigService::open(
        dir,
        audit.clone() as Arc<dyn atlas_config::audit::ConfigAuditSink>,
    )
    .unwrap();
    (service, audit)
}

fn plugin(id: &str, perms: &[&str]) -> ConfigContext {
    ConfigContext::new(ConfigPrincipal::plugin(
        id,
        perms.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>(),
    ))
}

#[test]
fn discovery_registers_minecraft_permission_and_components() {
    let dir = temp_dir("discover");
    write_fixture(&dir);
    let (service, audit) = open(&dir);
    let ctx = ConfigContext::console();
    let ids: Vec<String> = service
        .list(&ctx, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.id.as_str().to_owned())
        .collect();
    for expected in [
        "atlas.node",
        "atlas.node_settings",
        "atlas.permission",
        "atlas.runtime",
        "minecraft.server.properties",
        "minecraft.ops",
        "minecraft.paper.global",
        "minecraft.config.custom",
        "minecraft.plugins.demo.config",
    ] {
        assert!(
            ids.iter().any(|id| id == expected),
            "missing {expected}: {ids:?}"
        );
    }
    // 发现报告：Paper High + 版本（version_history.json），候选含已知与泛发现。
    let discovery = service.discover(&ctx, false).unwrap();
    assert!(discovery.newly_registered.is_empty());
    let primary = discovery
        .report
        .primary_component()
        .expect("primary component");
    assert_eq!(
        primary.component,
        atlas_config::discovery::DetectedComponent::Paper
    );
    assert_eq!(primary.version.as_deref(), Some("1.21.1"));
    assert!(discovery
        .report
        .configs
        .iter()
        .any(|c| c.id.as_str() == "minecraft.server.properties"));
    assert!(discovery
        .report
        .configs
        .iter()
        .any(|c| c.id.as_str() == "minecraft.config.custom" && !c.known));
    // 泛发现默认只读/未校验；已知 Minecraft 可写。
    let custom = service.describe(&ctx, "minecraft.config.custom").unwrap();
    assert_eq!(custom.status, ConfigStatus::Unvalidated);
    assert!(!custom.capabilities.writable);
    let server = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(server.status, ConfigStatus::Ready);
    assert!(server.capabilities.writable);
    // 注释保留的只读读取。
    let got = service
        .get(
            &ctx,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("motd")),
        )
        .unwrap();
    assert_eq!(got.value, ConfigValue::Str("Hello".to_owned()));
    // Console 可见 secret 原文；仅 config.minecraft.read 的插件整文档读取脱敏；显式 secret 路径拒绝。
    let got = service
        .get(
            &ctx,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("rcon.password")),
        )
        .unwrap();
    assert_eq!(got.value, ConfigValue::Str("topsecret".to_owned()));
    assert!(!got.redacted);
    let mc_reader = plugin("demo", &["config.minecraft.read"]);
    let full = service
        .get(&mc_reader, "minecraft.server.properties", None)
        .unwrap();
    assert!(full.redacted);
    assert_eq!(
        get_value(&full.value, &ConfigPath::literal("rcon.password")),
        Some(&ConfigValue::Str("[REDACTED]".to_owned()))
    );
    let json = atlas_config::json::to_json(&full.value);
    assert!(!json.contains("topsecret"), "{json}");
    let err = service
        .get(
            &mc_reader,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("rcon.password")),
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let secret_reader = plugin("demo", &["config.minecraft.read", "config.secret.read"]);
    let raw = service
        .get(
            &secret_reader,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("rcon.password")),
        )
        .unwrap();
    assert_eq!(raw.value, ConfigValue::Str("topsecret".to_owned()));
    // 写 secret 字段需 config.secret.write。
    let writer = plugin("demo", &["config.minecraft.write"]);
    let err = service
        .set(
            &writer,
            "minecraft.server.properties",
            &ConfigPath::literal("rcon.password"),
            ConfigValue::Str("new-secret".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // 整文档写含 secret 字段的文档也需 config.secret.write。
    let err = service
        .apply_document(
            &writer,
            "minecraft.server.properties",
            ConfigValue::Map(vec![("motd".to_owned(), ConfigValue::Str("Hi".to_owned()))]),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let secret_writer = plugin("demo", &["config.minecraft.write", "config.secret.write"]);
    let ok = service
        .set(
            &secret_writer,
            "minecraft.server.properties",
            &ConfigPath::literal("rcon.password"),
            ConfigValue::Str("new-secret".to_owned()),
            None,
            false,
        )
        .unwrap();
    assert!(ok.persisted);
    let history = service
        .history(&ctx, "minecraft.server.properties", None)
        .unwrap();
    let history_json = atlas_config::json::to_json(&ConfigValue::List(history));
    assert!(!history_json.contains("new-secret"), "{history_json}");
    assert!(!history_json.contains("topsecret"), "{history_json}");
    assert!(history_json.contains("[REDACTED]"), "{history_json}");
    let audit_json = format!("{:?}", audit.records());
    assert!(!audit_json.contains("new-secret"), "{audit_json}");
    // 保护 ID：普通 config.minecraft.write 不能写 permission.yml；config.permissions.write 可以（最小编辑保留注释/未知键）。
    let err = service
        .set(
            &writer,
            "atlas.permission",
            &ConfigPath::parse("default_level").unwrap(),
            ConfigValue::Str("admin".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let perm_writer = plugin("demo", &["config.permissions.write"]);
    let ok = service
        .set(
            &perm_writer,
            "atlas.permission",
            &ConfigPath::parse("default_level").unwrap(),
            ConfigValue::Str("admin".to_owned()),
            None,
            false,
        )
        .unwrap();
    assert!(ok.persisted);
    let perm_text = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(
        perm_text.contains("# manual permission header"),
        "{perm_text}"
    );
    assert!(perm_text.contains("# custom comment"), "{perm_text}");
    assert!(perm_text.contains("custom_field: keep-me"), "{perm_text}");
    assert!(perm_text.contains("default_level: admin"), "{perm_text}");
    // 权限读取：permissions.read 可读；普通插件/仅 registry.read 不可读。
    let perm_reader = plugin("demo", &["config.permissions.read"]);
    assert!(service.get(&perm_reader, "atlas.permission", None).is_ok());
    let registry_only = plugin("demo", &["config.registry.read"]);
    // 元数据（describe）仅需 registry.read；读取内容仍需 config.permissions.read。
    assert!(service.describe(&registry_only, "atlas.permission").is_ok());
    let err = service
        .get(&registry_only, "atlas.permission", None)
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // grants：仅 motd 可读/可写。
    let granted = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        Vec::<String>::new(),
        vec![ConfigGrant::new(
            "minecraft.server.properties",
            vec!["motd".to_owned()],
            vec!["motd".to_owned()],
        )],
    ));
    assert!(service
        .get(
            &granted,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("motd"))
        )
        .is_ok());
    let err = service
        .get(
            &granted,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("difficulty")),
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    assert!(service
        .set(
            &granted,
            "minecraft.server.properties",
            &ConfigPath::literal("motd"),
            ConfigValue::Str("Atlas!".to_owned()),
            None,
            false,
        )
        .is_ok());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn minecraft_mutations_reload_apply_rollback_and_diff() {
    let dir = temp_dir("mutations");
    write_fixture(&dir);
    let (service, audit) = open(&dir);
    let ctx = ConfigContext::console();
    // 修改 server.properties：最小编辑保留注释；pending_restart；applied_revision 仍为 1。
    let result = service
        .set(
            &ctx,
            "minecraft.server.properties",
            &ConfigPath::literal("difficulty"),
            ConfigValue::Str("hard".to_owned()),
            Some(1),
            false,
        )
        .unwrap();
    assert_eq!(result.revision, Some(2));
    assert_eq!(result.pending.as_deref(), Some("restart"));
    assert!(result.restart_required);
    assert_eq!(result.changed_paths, vec!["difficulty".to_owned()]);
    let text = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    assert!(text.contains("# server comment"), "{text}");
    assert!(text.contains("difficulty=hard"), "{text}");
    assert!(text.contains("motd=Hello"), "{text}");
    let got = service
        .get(&ctx, "minecraft.server.properties", None)
        .unwrap();
    assert_eq!(got.applied_revision, Some(1));
    assert_eq!(got.pending.as_deref(), Some("restart"));
    // 非法枚举：校验失败且不写文件。
    let before = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    let err = service
        .set(
            &ctx,
            "minecraft.server.properties",
            &ConfigPath::literal("difficulty"),
            ConfigValue::Str("impossible".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigValidationError, "{err}");
    assert_eq!(
        fs::read_to_string(dir.join("server").join("server.properties")).unwrap(),
        before
    );
    // diff 1→2
    let diff = service
        .diff(&ctx, "minecraft.server.properties", Some(1), Some(2))
        .unwrap();
    assert_eq!(diff.changed_paths, vec!["difficulty".to_owned()]);
    // JSON 数组最小编辑（ops）：不改其它字段格式；无 pending。
    let ops_before = fs::read_to_string(dir.join("server").join("ops.json")).unwrap();
    let ops = service
        .set(
            &ctx,
            "minecraft.ops",
            &ConfigPath::parse("[0].level").unwrap(),
            ConfigValue::Int(3),
            None,
            false,
        )
        .unwrap();
    assert_eq!(ops.revision, Some(2));
    assert_eq!(ops.pending, None);
    assert_eq!(ops.changed_paths, vec!["[0].level".to_owned()]);
    let ops_after = fs::read_to_string(dir.join("server").join("ops.json")).unwrap();
    assert!(ops_after.contains("\"level\": 3"), "{ops_after}");
    assert!(ops_after.contains("\"name\": \"Alice\""), "{ops_after}");
    assert!(ops_after.contains("  {\n"), "缩进保留：{ops_after}");
    assert_ne!(ops_before, ops_after);
    // ops 无 reload 策略：reload 返回 file-only（不假装 applied）。
    let reload_ops = service.reload(&ctx, "minecraft.ops").unwrap();
    assert!(!reload_ops.applied);
    assert_eq!(reload_ops.apply_state, "file_only");
    // server.properties 待重启：reload 报 CONFIG_RESTART_REQUIRED（不重启）。
    let err = service
        .reload(&ctx, "minecraft.server.properties")
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigRestartRequired, "{err}");
    // apply --restart 离线仅请求重启：pending 保留、不推进 applied。
    let requested = service
        .apply(&ctx, "minecraft.server.properties", true)
        .unwrap();
    assert!(requested.restart_requested);
    assert!(!requested.applied);
    assert_eq!(requested.pending.as_deref(), Some("restart"));
    assert_eq!(requested.apply_state, "pending_restart");
    // 实际重启/应用完成后 mark_applied(Restart)：清 pending、推进 applied_revision。
    let applied = service
        .mark_applied(&ctx, "minecraft.server.properties", ApplyMode::Restart)
        .unwrap();
    assert!(applied.applied);
    assert_eq!(applied.applied_revision, Some(2));
    assert_eq!(applied.pending, None);
    assert_eq!(applied.apply_state, "applied");
    let got = service
        .get(&ctx, "minecraft.server.properties", None)
        .unwrap();
    assert_eq!(got.applied_revision, Some(2));
    assert_eq!(got.pending, None);
    let again = service.reload(&ctx, "minecraft.server.properties").unwrap();
    assert!(again.applied);
    assert!(again.already_applied);
    assert_eq!(again.apply_state, "applied");
    // 回滚到 revision 1：恢复原文（含注释），新 revision 3，pending restart，history rollback_of。
    let rollback = service
        .rollback(&ctx, "minecraft.server.properties", 1, Some(2), false)
        .unwrap();
    assert_eq!(rollback.revision, Some(3));
    assert_eq!(rollback.changed_paths, vec!["difficulty".to_owned()]);
    let text = fs::read_to_string(dir.join("server").join("server.properties")).unwrap();
    assert!(text.contains("# server comment"), "{text}");
    assert!(text.contains("difficulty=normal"), "{text}");
    assert_eq!(
        service
            .get(&ctx, "minecraft.server.properties", None)
            .unwrap()
            .pending
            .as_deref(),
        Some("restart")
    );
    let history = service
        .history(&ctx, "minecraft.server.properties", None)
        .unwrap();
    let last = history.last().unwrap();
    let last_json = atlas_config::json::to_json(last);
    assert!(last_json.contains("rollback_of"), "{last_json}");
    // 旧路径适配（apply_text）：保留 PermissionFile 渲染的头部元数据/extra 键，仍经 Schema/历史/审计。
    let new_permission = "# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）\n# atlas-derived: module\n# atlas-version: v9\n# atlas-write-time: 123\n# manual permission header\ndefault_level: helper\nowner: []\nadmin:\n  - Alice\nhelper: []\nuser: []\nguest: []\ncustom_field: keep-me\n";
    let applied_text = service
        .apply_text(&ctx, "atlas.permission", new_permission, None, false)
        .unwrap();
    assert_eq!(applied_text.revision, Some(2));
    let perm_text = fs::read_to_string(dir.join("permission.yml")).unwrap();
    assert!(perm_text.contains("# atlas-version: v9"), "{perm_text}");
    assert!(perm_text.contains("  - Alice"), "{perm_text}");
    assert!(perm_text.contains("custom_field: keep-me"), "{perm_text}");
    let permission_value = service.get(&ctx, "atlas.permission", None).unwrap().value;
    assert_eq!(
        get_value(
            &permission_value,
            &ConfigPath::parse("default_level").unwrap()
        ),
        Some(&ConfigValue::Str("helper".to_owned()))
    );
    // 非法整文档（default_level 非枚举）→ 校验失败、不写。
    let before = fs::read_to_string(dir.join("permission.yml")).unwrap();
    let err = service
        .apply_text(
            &ctx,
            "atlas.permission",
            "default_level: superuser\nowner: []\n",
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigValidationError, "{err}");
    assert_eq!(
        fs::read_to_string(dir.join("permission.yml")).unwrap(),
        before
    );
    // 审计含 config.apply（旧路径）且不含 secret 明文。
    let audit_json = format!("{:?}", audit.records());
    assert!(audit_json.contains("config.apply"), "{audit_json}");
    assert!(!audit_json.contains("new-secret"), "{audit_json}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watcher_external_changes_and_discovery_register() {
    let dir = temp_dir("watcher");
    write_fixture(&dir);
    let (service, _audit) = open(&dir);
    let ctx = ConfigContext::console();
    let watcher = ConfigContext::new(ConfigPrincipal::System);
    // 1) 纯注释外部修改：revision+1，但无字段变化 → 不置 pending，事件 valid + changed_paths 为空。
    let path = dir.join("server").join("server.properties");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("# just a comment\n");
    fs::write(&path, &text).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("external event");
    assert_eq!(external.valid, Some(true));
    assert!(
        external.changed_paths.is_empty(),
        "{:?}",
        external.changed_paths
    );
    assert_eq!(external.revision, Some(2));
    let got = service
        .get(&ctx, "minecraft.server.properties", None)
        .unwrap();
    assert_eq!(got.revision, 2);
    assert_eq!(got.pending, None);
    assert_eq!(got.applied_revision, Some(1));
    // 2) 字段外部修改：changed_paths 精确；pending restart；history/diff 脱敏。
    text = text.replace("difficulty=normal", "difficulty=hard");
    fs::write(&path, &text).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("external event");
    assert_eq!(external.valid, Some(true));
    assert!(external.changed_paths.contains(&"difficulty".to_owned()));
    assert_eq!(external.revision, Some(3));
    let got = service
        .get(&ctx, "minecraft.server.properties", None)
        .unwrap();
    assert_eq!(got.pending.as_deref(), Some("restart"));
    assert_eq!(got.revision, 3);
    // 3) 非法外部修改：保留磁盘内容；状态 ParseError + last_error；写被拒绝；事件 valid=false。
    fs::write(
        &path,
        text.replace("difficulty=hard", "difficulty=impossible"),
    )
    .unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("external event");
    assert_eq!(external.valid, Some(false));
    assert!(external.error.is_some());
    let entry = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(entry.status, ConfigStatus::ParseError);
    assert!(entry.last_error.is_some());
    let err = service
        .set(
            &ctx,
            "minecraft.server.properties",
            &ConfigPath::literal("motd"),
            ConfigValue::Str("X".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigValidationError, "{err}");
    assert!(fs::read_to_string(&path)
        .unwrap()
        .contains("difficulty=impossible"));
    // 4a) 外部内容恢复为最后有效 revision 原文：清除 ParseError 状态，不推进 revision。
    fs::write(&path, &text).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("recovery event");
    assert_eq!(external.valid, Some(true));
    let entry = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(entry.status, ConfigStatus::Ready);
    assert!(entry.last_error.is_none());
    assert_eq!(entry.revision, 3);
    // 4b) 之后有效外部变更（仅注释）：revision+1、changed_paths 为空、保留 pending restart、历史 external。
    fs::write(&path, format!("{text}# restored\n")).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("external event");
    assert_eq!(external.valid, Some(true));
    assert!(external.changed_paths.is_empty());
    let entry = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(entry.status, ConfigStatus::Ready);
    assert!(entry.last_error.is_none());
    assert_eq!(entry.revision, 4);
    assert_eq!(
        entry.pending_apply.as_ref().map(|p| p.as_str()),
        Some("restart")
    );
    // 4c) 外部删除：不把缓存当有效内容（NotFound/不可写、事件 valid=false、不推进 revision）；重建后可恢复。
    fs::remove_file(&path).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("deletion event");
    assert_eq!(external.valid, Some(false));
    let entry = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(entry.status, ConfigStatus::NotFound);
    assert!(entry.last_error.is_some());
    let err = service
        .set(
            &ctx,
            "minecraft.server.properties",
            &ConfigPath::literal("motd"),
            ConfigValue::Str("X".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigNotFound, "{err}");
    fs::write(&path, format!("{text}# recreated\n")).unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    let external = events
        .iter()
        .find(|event| event.kind == atlas_config::events::ConfigEventKind::ExternalChanged)
        .expect("recreated event");
    assert_eq!(external.valid, Some(true));
    let entry = service
        .describe(&ctx, "minecraft.server.properties")
        .unwrap();
    assert_eq!(entry.status, ConfigStatus::Ready);
    assert_eq!(entry.revision, 5);
    let history = service
        .history(&ctx, "minecraft.server.properties", None)
        .unwrap();
    assert!(
        atlas_config::json::to_json(&ConfigValue::List(history)).contains("external"),
        "history should include external change"
    );
    // 5) 新增文件：discover(register=true) 显式注册；watch_tick 自动注册并发出 discovered 事件。
    fs::write(dir.join("config").join("another.yml"), "a: 1\n").unwrap();
    let discovery = service.discover(&ctx, true).unwrap();
    assert!(
        discovery
            .newly_registered
            .iter()
            .any(|id| id == "minecraft.config.another"),
        "{:?}",
        discovery.newly_registered
    );
    let resumed = service.discover(&ctx, false).unwrap();
    assert!(resumed
        .already_registered
        .iter()
        .any(|id| id == "minecraft.config.another"));
    assert!(service.get(&ctx, "minecraft.config.another", None).is_ok());
    fs::write(dir.join("config").join("third.yml"), "b: 2\n").unwrap();
    let events = service.watch_tick(&watcher).unwrap();
    assert!(
        events.iter().any(
            |event| event.kind == atlas_config::events::ConfigEventKind::Discovered
                && event.config_id.as_deref() == Some("minecraft.config.third")
        ),
        "{events:?}"
    );
    assert!(service.get(&ctx, "minecraft.config.third", None).is_ok());
    // 6) discovery 权限：插件需 config.registry.read；远程默认关闭。
    let no_perm = plugin("demo", &[]);
    let err = service.discover(&no_perm, false).unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let registry_reader = plugin("demo", &["config.registry.read"]);
    assert!(service.discover(&registry_reader, false).is_ok());
    let remote = ConfigContext::new(ConfigPrincipal::remote(
        "s1",
        Some("user:alice".to_owned()),
        None,
    ));
    let err = service.discover(&remote, false).unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unvalidated_generic_policy_and_runtime_snapshot() {
    let dir = temp_dir("unvalidated");
    write_fixture(&dir);
    let (service, _audit) = open(&dir);
    let ctx = ConfigContext::console();
    // 默认只读；apply_document/set 均拒绝。
    let err = service
        .set(
            &ctx,
            "minecraft.config.custom",
            &ConfigPath::parse("feature").unwrap(),
            ConfigValue::Bool(false),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigUnverifiedWrite, "{err}");
    assert_eq!(
        fs::read_to_string(dir.join("config").join("custom.yml")).unwrap(),
        "feature: true\n"
    );
    // 显式开启 unvalidated_write：基础修改允许（保留注释/未知键）；整文档替换仍拒绝。
    drop(service);
    let audit = Arc::new(RecordingAuditSink::new());
    let mut options = ConfigHubOptions::default();
    options.unvalidated_write = true;
    let service = ConfigService::open_with_options(&dir, options, audit).unwrap();
    let custom = service.describe(&ctx, "minecraft.config.custom").unwrap();
    assert!(custom.capabilities.writable);
    let result = service
        .set(
            &ctx,
            "minecraft.config.custom",
            &ConfigPath::parse("feature").unwrap(),
            ConfigValue::Bool(false),
            None,
            false,
        )
        .unwrap();
    assert!(result.persisted);
    assert!(
        result.warnings.iter().any(|w| w.code == "unvalidated"),
        "{:?}",
        result.warnings
    );
    let err = service
        .apply_document(
            &ctx,
            "minecraft.config.custom",
            ConfigValue::Map(vec![("feature".to_owned(), ConfigValue::Bool(true))]),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigUnverifiedWrite, "{err}");
    // atlas.runtime：只读、由主循环刷新（revision 递增；无变化返回 false）。
    let runtime = service.get(&ctx, "atlas.runtime", None).unwrap();
    assert_eq!(runtime.revision, 1);
    assert_eq!(
        get_value(
            &runtime.value,
            &ConfigPath::parse("runtime_backed").unwrap()
        ),
        Some(&ConfigValue::Bool(false))
    );
    assert!(service
        .update_runtime_snapshot(true, Some(4242), 3)
        .unwrap());
    let runtime = service.get(&ctx, "atlas.runtime", None).unwrap();
    assert_eq!(runtime.revision, 2);
    assert_eq!(runtime.applied_revision, Some(2));
    assert_eq!(
        get_value(
            &runtime.value,
            &ConfigPath::parse("server_running").unwrap()
        ),
        Some(&ConfigValue::Bool(true))
    );
    assert_eq!(
        get_value(&runtime.value, &ConfigPath::parse("server_pid").unwrap()),
        Some(&ConfigValue::Int(4242))
    );
    assert_eq!(
        get_value(
            &runtime.value,
            &ConfigPath::parse("players_online").unwrap()
        ),
        Some(&ConfigValue::Int(3))
    );
    assert_eq!(
        get_value(
            &runtime.value,
            &ConfigPath::parse("runtime_backed").unwrap()
        ),
        Some(&ConfigValue::Bool(true))
    );
    assert!(!service
        .update_runtime_snapshot(true, Some(4242), 3)
        .unwrap());
    assert!(service
        .update_runtime_snapshot(true, Some(4242), 2)
        .unwrap());
    assert_eq!(
        service.get(&ctx, "atlas.runtime", None).unwrap().revision,
        3
    );
    // 运行时只读：写入/标记/重载均拒绝；插件 config.atlas.read 可读。
    let err = service
        .set(
            &ctx,
            "atlas.runtime",
            &ConfigPath::parse("server_running").unwrap(),
            ConfigValue::Bool(false),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigFieldReadOnly, "{err}");
    assert!(service.reload(&ctx, "atlas.runtime").is_err());
    let atlas_reader = plugin("demo", &["config.atlas.read"]);
    assert!(service.get(&atlas_reader, "atlas.runtime", None).is_ok());
    let err = service
        .set(
            &atlas_reader,
            "atlas.runtime",
            &ConfigPath::parse("server_running").unwrap(),
            ConfigValue::Bool(false),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let _ = fs::remove_dir_all(&dir);
}
