use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use atlas_config::audit::RecordingAuditSink;
use atlas_config::document::{ConfigCategory, ConfigSource, SourceRoot};
use atlas_config::permissions::{ConfigGrant, ConfigPrincipal};
use atlas_config::registry::{ConfigCapabilities, ConfigId, RegisterRequest, RegistrationOrigin};
use atlas_config::schema::ConfigSchema;
use atlas_config::service::{ConfigContext, ConfigHubOptions, ConfigService};
use atlas_config::value::ConfigPath;
use atlas_config::ConfigErrorCode;
use atlas_core::config::ConfigValue;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-config-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const CONFIG_YML: &str = "# node config comment\nschema_version: 1\nhandler: vanilla\nserver_start_command: echo fake\nserver_stop_command: stop\n# keep this comment\ncustom_unknown: keep-me\nlog_report:\n  enabled: true\n  max_queue: 1000\n";

fn write_node_files(dir: &PathBuf) {
    fs::write(dir.join("config.yml"), CONFIG_YML).unwrap();
    fs::create_dir_all(dir.join(".atlas")).unwrap();
    fs::write(
        dir.join(".atlas").join("node.yml"),
        "schema_version: 1\nnode_logs:\n  enabled: true\n  retention_days: 7\n",
    )
    .unwrap();
}

fn open_service(dir: &PathBuf) -> (ConfigService, Arc<RecordingAuditSink>) {
    let audit = Arc::new(RecordingAuditSink::new());
    let service = ConfigService::open(
        dir,
        audit.clone() as Arc<dyn atlas_config::audit::ConfigAuditSink>,
    )
    .unwrap();
    (service, audit)
}

#[test]
fn bootstrap_get_set_preserves_comments_and_persists_revision() {
    let dir = temp_dir("bootstrap");
    write_node_files(&dir);
    let (service, audit) = open_service(&dir);
    let ctx = ConfigContext::console();
    let entries = service.list(&ctx, Some("atlas")).unwrap();
    assert_eq!(entries.len(), 4, "{entries:?}");
    let node = service.describe(&ctx, "atlas.node").unwrap();
    assert_eq!(node.status, atlas_config::document::ConfigStatus::Ready);
    assert!(node.schema.is_some());
    let got = service
        .get(
            &ctx,
            "atlas.node",
            Some(&ConfigPath::parse("handler").unwrap()),
        )
        .unwrap();
    assert_eq!(got.value, ConfigValue::Str("vanilla".to_owned()));
    assert_eq!(got.revision, 1);
    assert_eq!(got.pending, None);
    // 运行时只读视图
    let runtime = service.get(&ctx, "atlas.runtime", None).unwrap();
    assert!(runtime.value != ConfigValue::Null);
    let err = service
        .set(
            &ctx,
            "atlas.runtime",
            &ConfigPath::parse("api_version").unwrap(),
            ConfigValue::Int(9),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigFieldReadOnly, "{err}");
    // 修改 log_report.max_queue；注释/未知键保留；revision=2；pending restart；未 applied
    let result = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("log_report.max_queue").unwrap(),
            ConfigValue::Int(500),
            Some(1),
            false,
        )
        .unwrap();
    assert!(result.persisted);
    assert!(!result.dry_run);
    assert_eq!(result.revision_before, Some(1));
    assert_eq!(result.revision, Some(2));
    assert_eq!(
        result.changed_paths,
        vec!["log_report.max_queue".to_owned()]
    );
    assert_eq!(result.pending.as_deref(), Some("restart"));
    assert!(result.restart_required);
    assert!(!result.applied);
    assert_eq!(result.apply_state, "pending_restart");
    assert_eq!(result.reload_strategy.as_deref(), Some("server_restart"));
    let text = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(text.contains("# node config comment"), "{text}");
    assert!(text.contains("# keep this comment"), "{text}");
    assert!(text.contains("custom_unknown: keep-me"), "{text}");
    assert!(text.contains("  max_queue: 500"), "{text}");
    assert!(text.contains("handler: vanilla"), "{text}");
    // 审计（ok + secret? 无）
    let records = audit.records();
    assert!(
        records
            .iter()
            .any(|r| r.action == "config.set" && r.result == "ok"),
        "{records:?}"
    );
    // 事件
    let events = service.drain_events();
    assert!(
        events
            .iter()
            .any(|e| e.kind == atlas_config::events::ConfigEventKind::Changed),
        "{events:?}"
    );
    // 历史
    let history = service.history(&ctx, "atlas.node", None).unwrap();
    assert_eq!(history.len(), 1, "{history:?}");
    // 重新打开：revision 持久化；内容一致
    drop(service);
    let (service2, _audit2) = open_service(&dir);
    let got2 = service2.get(&ctx, "atlas.node", None).unwrap();
    assert_eq!(got2.revision, 2);
    assert_eq!(
        atlas_config::value::get_value(
            &got2.value,
            &ConfigPath::parse("log_report.max_queue").unwrap()
        ),
        Some(&ConfigValue::Int(500))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dry_run_conflict_validation_and_external_modification() {
    let dir = temp_dir("conflict");
    write_node_files(&dir);
    let (service, audit) = open_service(&dir);
    let ctx = ConfigContext::console();
    let before = fs::read_to_string(dir.join("config.yml")).unwrap();
    // dry-run 不写文件、不改 revision
    let dry = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("handler").unwrap(),
            ConfigValue::Str("paper".to_owned()),
            Some(1),
            true,
        )
        .unwrap();
    assert!(dry.dry_run);
    assert!(!dry.persisted);
    assert_eq!(dry.revision, Some(1));
    assert_eq!(fs::read_to_string(dir.join("config.yml")).unwrap(), before);
    assert_eq!(service.describe(&ctx, "atlas.node").unwrap().revision, 1);
    assert!(audit
        .records()
        .iter()
        .any(|r| r.action == "config.set" && r.result == "dry_run"));
    // expected revision 冲突
    let err = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("handler").unwrap(),
            ConfigValue::Str("paper".to_owned()),
            Some(9),
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigRevisionConflict, "{err}");
    // Schema 校验失败：不写文件
    let err = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("log_report.enabled").unwrap(),
            ConfigValue::Str("not-a-bool".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigValidationError, "{err}");
    assert_eq!(fs::read_to_string(dir.join("config.yml")).unwrap(), before);
    assert!(audit
        .records()
        .iter()
        .any(|r| r.action == "config.set" && r.result == "error"));
    // 外部修改：未 refresh 前 set 被拒绝（外部修改不覆盖）
    fs::write(
        dir.join("config.yml"),
        before.replace("handler: vanilla", "handler: externally-edited"),
    )
    .unwrap();
    let err = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("log_report.max_queue").unwrap(),
            ConfigValue::Int(77),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err.code,
        ConfigErrorCode::ConfigExternalModification,
        "{err}"
    );
    assert!(fs::read_to_string(dir.join("config.yml"))
        .unwrap()
        .contains("handler: externally-edited"));
    // refresh 采纳外部修改：revision 2，external_changed 事件
    let events = service.refresh(&ctx).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == atlas_config::events::ConfigEventKind::ExternalChanged),
        "{events:?}"
    );
    let got = service.get(&ctx, "atlas.node", None).unwrap();
    assert_eq!(got.revision, 2);
    assert_eq!(
        atlas_config::value::get_value(&got.value, &ConfigPath::parse("handler").unwrap()),
        Some(&ConfigValue::Str("externally-edited".to_owned()))
    );
    assert!(
        events
            .iter()
            .any(|e| e.changed_paths.contains(&"handler".to_owned())),
        "{events:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backup_rollback_diff_and_history() {
    let dir = temp_dir("rollback");
    write_node_files(&dir);
    let (service, _audit) = open_service(&dir);
    let ctx = ConfigContext::console();
    let r1 = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("handler").unwrap(),
            ConfigValue::Str("paper".to_owned()),
            None,
            false,
        )
        .unwrap();
    assert_eq!(r1.revision, Some(2));
    let r2 = service
        .set(
            &ctx,
            "atlas.node",
            &ConfigPath::parse("handler").unwrap(),
            ConfigValue::Str("fabric".to_owned()),
            Some(2),
            false,
        )
        .unwrap();
    assert_eq!(r2.revision, Some(3));
    // diff rev2 → rev3
    let diff = service.diff(&ctx, "atlas.node", Some(2), Some(3)).unwrap();
    assert_eq!(diff.changed_paths, vec!["handler".to_owned()]);
    assert!(atlas_config::json::to_json(&diff.diff).contains("fabric"));
    // 显式备份
    let backup = service.backup(&ctx, "atlas.node").unwrap();
    assert_eq!(backup.revision, 3);
    assert!(dir
        .join(".atlas/config-hub")
        .join(&backup.relative_path)
        .is_file());
    // 回滚到 revision 1
    let rollback = service
        .rollback(&ctx, "atlas.node", 1, Some(3), false)
        .unwrap();
    assert_eq!(rollback.revision, Some(4));
    assert_eq!(rollback.changed_paths, vec!["handler".to_owned()]);
    let got = service.get(&ctx, "atlas.node", None).unwrap();
    assert_eq!(got.revision, 4);
    assert_eq!(
        atlas_config::value::get_value(&got.value, &ConfigPath::parse("handler").unwrap()),
        Some(&ConfigValue::Str("vanilla".to_owned()))
    );
    let text = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(text.contains("handler: vanilla"), "{text}");
    assert!(text.contains("# node config comment"), "{text}");
    // 历史包含 rollback_of 且 revision 4（初始 revision 1 不产生历史记录）
    let history = service.history(&ctx, "atlas.node", None).unwrap();
    assert!(history.len() >= 3, "{history:?}");
    let last = history.last().unwrap();
    let json = atlas_config::json::to_json(last);
    assert!(json.contains("rollback_of"), "{json}");
    assert!(
        json.contains("\"revision_after\":4") || json.contains("\"revision\":4"),
        "{json}"
    );
    // 不存在的快照 → CONFIG_ROLLBACK_FAILED
    let err = service
        .rollback(&ctx, "atlas.node", 999, None, false)
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigRollbackFailed, "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plugin_permissions_grants_and_secret_redaction() {
    let dir = temp_dir("permissions");
    write_node_files(&dir);
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("server").join("server.properties"),
        "# server props\nmotd=Hello\nview-distance=10\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("config").join("demo")).unwrap();
    fs::write(
        dir.join("config").join("demo").join("config.yml"),
        "greeting: hello\napi_token: top-secret\n",
    )
    .unwrap();
    let (service, audit) = open_service(&dir);
    let console = ConfigContext::console();
    // `minecraft.server.properties` 已由 Phase 2 自动发现注册（server/server.properties → 内置 Schema）。
    let discovered = service
        .describe(&console, "minecraft.server.properties")
        .unwrap();
    assert_eq!(discovered.category, ConfigCategory::Minecraft);
    assert!(discovered.schema.is_some());
    let plugin_schema = ConfigSchema::parse_yaml(
        "schema_version: 1\ntype: object\nadditional_properties: true\nproperties:\n  greeting: { type: string }\n  api_token: { type: string, secret: true }\n",
    )
    .unwrap();
    service
        .register(
            &console,
            RegisterRequest {
                id: ConfigId::parse("plugin.demo.config").unwrap(),
                name: "Demo config".to_owned(),
                description: None,
                category: ConfigCategory::Plugin,
                source: ConfigSource::File {
                    root: SourceRoot::Workdir,
                    relative_path: "config/demo/config.yml".to_owned(),
                    format: atlas_config::document::ConfigFormat::Yaml,
                },
                schema: Some(plugin_schema),
                capabilities: ConfigCapabilities::standard(true),
                registered_by: RegistrationOrigin::User,
            },
        )
        .unwrap();

    // 无权限插件读自己的配置：拒绝
    let no_perm = ConfigContext::new(ConfigPrincipal::plugin("other", Vec::<String>::new()));
    let err = service
        .get(&no_perm, "plugin.demo.config", None)
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // 旧 config.read 仅覆盖本插件配置
    let demo = ConfigContext::new(ConfigPrincipal::plugin(
        "demo",
        vec!["config.read".to_owned()],
    ));
    let got = service.get(&demo, "plugin.demo.config", None).unwrap();
    // secret 字段默认脱敏；显式读取 secret 无 secret.read → 拒绝
    assert!(got.redacted, "root 读取应脱敏 secret 子字段");
    let got_json = atlas_config::json::to_json(&got.value);
    assert!(got_json.contains("[REDACTED]"), "{got_json}");
    assert!(
        !got_json.contains("top-secret"),
        "不得返回 secret 明文：{got_json}"
    );
    let err = service
        .get(
            &demo,
            "plugin.demo.config",
            Some(&ConfigPath::parse("api_token").unwrap()),
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // 跨插件/跨类别：config.read 不能读 minecraft
    let err = service
        .get(&demo, "minecraft.server.properties", None)
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // minecraft.read + secret? 非 secret 字段
    let mc = ConfigContext::new(ConfigPrincipal::plugin(
        "demo",
        vec![
            "config.minecraft.read".to_owned(),
            "config.server_properties.read".to_owned(),
        ],
    ));
    let got = service
        .get(
            &mc,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("motd")),
        )
        .unwrap();
    assert_eq!(got.value, ConfigValue::Str("Hello".to_owned()));
    // grants：仅 motd 可读/可写
    let granted = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        Vec::<String>::new(),
        vec![ConfigGrant::new(
            "minecraft.server.properties",
            vec!["motd".to_owned()],
            vec!["motd".to_owned()],
        )],
    ));
    let got = service
        .get(
            &granted,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("motd")),
        )
        .unwrap();
    assert_eq!(got.value, ConfigValue::Str("Hello".to_owned()));
    let err = service
        .get(
            &granted,
            "minecraft.server.properties",
            Some(&ConfigPath::literal("view-distance")),
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let ok = service
        .set(
            &granted,
            "minecraft.server.properties",
            &ConfigPath::literal("motd"),
            ConfigValue::Str("Atlas!".to_owned()),
            None,
            false,
        )
        .unwrap();
    assert!(ok.persisted);
    assert!(
        fs::read_to_string(dir.join("server").join("server.properties"))
            .unwrap()
            .contains("motd=Atlas!")
    );
    let err = service
        .set(
            &granted,
            "minecraft.server.properties",
            &ConfigPath::literal("view-distance"),
            ConfigValue::Str("12".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    // secret 写需要 secret.write；history/diff 不泄露 secret 值
    let writer = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        Vec::<String>::new(),
        vec![ConfigGrant::new(
            "plugin.demo.config",
            vec!["*".to_owned()],
            vec!["*".to_owned()],
        )],
    ));
    let err = service
        .set(
            &writer,
            "plugin.demo.config",
            &ConfigPath::parse("api_token").unwrap(),
            ConfigValue::Str("new-secret".to_owned()),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    let secret_writer = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        vec!["config.secret.write".to_owned()],
        vec![ConfigGrant::new(
            "plugin.demo.config",
            vec!["*".to_owned()],
            vec!["*".to_owned()],
        )],
    ));
    let ok = service
        .set(
            &secret_writer,
            "plugin.demo.config",
            &ConfigPath::parse("api_token").unwrap(),
            ConfigValue::Str("new-secret".to_owned()),
            None,
            false,
        )
        .unwrap();
    assert!(ok.persisted);
    let history = service
        .history(&console, "plugin.demo.config", None)
        .unwrap();
    let history_json = atlas_config::json::to_json(&ConfigValue::List(history));
    assert!(
        !history_json.contains("new-secret"),
        "历史不得含 secret 明文：{history_json}"
    );
    assert!(history_json.contains("[REDACTED]"), "{history_json}");
    let audit_json = format!("{:?}", audit.records());
    assert!(
        !audit_json.contains("new-secret"),
        "审计不得含 secret 明文：{audit_json}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unvalidated_and_read_only_and_unsupported_edit() {
    let dir = temp_dir("unvalidated");
    write_node_files(&dir);
    fs::write(dir.join("extra.yml"), "a: 1\n").unwrap();
    let (service, _audit) = open_service(&dir);
    let console = ConfigContext::console();
    service
        .register(
            &console,
            RegisterRequest {
                id: ConfigId::parse("discovered.extra").unwrap(),
                name: "Extra".to_owned(),
                description: None,
                category: ConfigCategory::Discovered,
                source: ConfigSource::File {
                    root: SourceRoot::Workdir,
                    relative_path: "extra.yml".to_owned(),
                    format: atlas_config::document::ConfigFormat::Yaml,
                },
                schema: None,
                capabilities: ConfigCapabilities {
                    readable: true,
                    writable: true,
                    schema_validated: false,
                    reloadable: false,
                    runtime_backed: false,
                    unvalidated: true,
                },
                registered_by: RegistrationOrigin::Discovered,
            },
        )
        .unwrap();
    let entry = service.describe(&console, "discovered.extra").unwrap();
    assert_eq!(
        entry.status,
        atlas_config::document::ConfigStatus::Unvalidated
    );
    // 默认不允许写未校验配置
    let err = service
        .set(
            &console,
            "discovered.extra",
            &ConfigPath::parse("a").unwrap(),
            ConfigValue::Int(2),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigUnverifiedWrite, "{err}");
    assert_eq!(fs::read_to_string(dir.join("extra.yml")).unwrap(), "a: 1\n");
    // 显式允许后：基础 set 可写；整文档替换仍拒绝
    drop(service);
    let audit = Arc::new(RecordingAuditSink::new());
    let mut options = ConfigHubOptions::default();
    options.unvalidated_write = true;
    let service = ConfigService::open_with_options(&dir, options, audit).unwrap();
    service
        .register(
            &console,
            RegisterRequest {
                id: ConfigId::parse("discovered.extra").unwrap(),
                name: "Extra".to_owned(),
                description: None,
                category: ConfigCategory::Discovered,
                source: ConfigSource::File {
                    root: SourceRoot::Workdir,
                    relative_path: "extra.yml".to_owned(),
                    format: atlas_config::document::ConfigFormat::Yaml,
                },
                schema: None,
                capabilities: ConfigCapabilities {
                    readable: true,
                    writable: true,
                    schema_validated: false,
                    reloadable: false,
                    runtime_backed: false,
                    unvalidated: true,
                },
                registered_by: RegistrationOrigin::Discovered,
            },
        )
        .unwrap();
    let ok = service
        .set(
            &console,
            "discovered.extra",
            &ConfigPath::parse("a").unwrap(),
            ConfigValue::Int(2),
            None,
            false,
        )
        .unwrap();
    assert!(ok.persisted);
    assert_eq!(fs::read_to_string(dir.join("extra.yml")).unwrap(), "a: 2\n");
    let err = service
        .apply_document(
            &console,
            "discovered.extra",
            ConfigValue::Map(vec![("b".to_owned(), ConfigValue::Int(1))]),
            None,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigUnverifiedWrite, "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn apply_document_canonical_and_patch_multiple_keys() {
    let dir = temp_dir("apply");
    write_node_files(&dir);
    let (service, _audit) = open_service(&dir);
    let ctx = ConfigContext::console();
    let patch = vec![
        (
            ConfigPath::parse("handler").unwrap(),
            ConfigValue::Str("paper".to_owned()),
        ),
        (
            ConfigPath::parse("log_report.enabled").unwrap(),
            ConfigValue::Bool(false),
        ),
    ];
    let dry = service
        .patch(&ctx, "atlas.node", &patch, Some(1), true)
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.changed_paths.len(), 2, "{dry:?}");
    let applied = service
        .patch(&ctx, "atlas.node", &patch, Some(1), false)
        .unwrap();
    assert_eq!(applied.revision, Some(2));
    assert_eq!(applied.changed_paths.len(), 2);
    let text = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(text.contains("handler: paper"), "{text}");
    assert!(text.contains("  enabled: false"), "{text}");
    assert!(text.contains("# node config comment"), "{text}");
    // apply_document：canonical 重写（注释丢失并警告）
    let value = ConfigValue::Map(vec![
        ("schema_version".to_owned(), ConfigValue::Int(1)),
        ("handler".to_owned(), ConfigValue::Str("vanilla".to_owned())),
    ]);
    let result = service
        .apply_document(&ctx, "atlas.node", value.clone(), Some(2), false)
        .unwrap();
    assert_eq!(result.revision, Some(3));
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.code == "canonical_rewrite"),
        "{:?}",
        result.warnings
    );
    let text = fs::read_to_string(dir.join("config.yml")).unwrap();
    assert!(!text.contains("# node config comment"), "{text}");
    assert!(text.contains("handler: vanilla"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn apply_requires_write_grant_not_read_grant() {
    let dir = temp_dir("apply-grant");
    write_node_files(&dir);
    fs::create_dir_all(dir.join("config").join("demo")).unwrap();
    fs::write(
        dir.join("config").join("demo").join("config.yml"),
        "greeting: hello\n",
    )
    .unwrap();
    let (service, audit) = open_service(&dir);
    let console = ConfigContext::console();
    let schema = ConfigSchema::parse_yaml(
        "schema_version: 1\ntype: object\nadditional_properties: true\nproperties:\n  greeting: { type: string }\n",
    )
    .unwrap();
    service
        .register(
            &console,
            RegisterRequest {
                id: ConfigId::parse("plugin.demo.config").unwrap(),
                name: "Demo config".to_owned(),
                description: None,
                category: ConfigCategory::Plugin,
                source: ConfigSource::File {
                    root: SourceRoot::Workdir,
                    relative_path: "config/demo/config.yml".to_owned(),
                    format: atlas_config::document::ConfigFormat::Yaml,
                },
                schema: Some(schema),
                capabilities: ConfigCapabilities::standard(true),
                registered_by: RegistrationOrigin::User,
            },
        )
        .unwrap();

    // 读权限不能代替写权限：config.apply + 只读 grant 不能把待重启变更标记为已应用。
    let reader = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        vec!["config.apply".to_owned()],
        vec![ConfigGrant::new(
            "plugin.demo.config",
            vec!["*".to_owned()],
            vec!["greeting".to_owned()],
        )],
    ));
    let err = service
        .mark_applied(
            &reader,
            "plugin.demo.config",
            atlas_config::service::ApplyMode::Startup,
        )
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
    assert!(audit
        .records()
        .iter()
        .any(|r| r.action == "config.apply" && r.result == "denied"));

    let writer = ConfigContext::new(ConfigPrincipal::plugin_with_grants(
        "demo",
        vec!["config.apply".to_owned()],
        vec![ConfigGrant::new(
            "plugin.demo.config",
            vec!["*".to_owned()],
            vec!["*".to_owned()],
        )],
    ));
    let ok = service
        .mark_applied(
            &writer,
            "plugin.demo.config",
            atlas_config::service::ApplyMode::Startup,
        )
        .unwrap();
    assert!(ok.applied);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn validate_rejects_conflicting_inputs_and_unrepresentable_property_values() {
    let dir = temp_dir("validate-invalid-input");
    write_node_files(&dir);
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(dir.join("server").join("server.properties"), "motd=Hello\n").unwrap();
    let (service, _audit) = open_service(&dir);
    let ctx = ConfigContext::console();

    // 同时给整文档与 patch 会静默忽略其中一个，必须拒绝为参数错误。
    let patch = [(
        ConfigPath::parse("motd").unwrap(),
        ConfigValue::Str("Hi".to_owned()),
    )];
    let error = service
        .validate(
            &ctx,
            "minecraft.server.properties",
            Some("motd=Hi\n"),
            Some(&patch),
        )
        .unwrap_err();
    assert_eq!(
        error.code,
        ConfigErrorCode::ConfigInvalidArgument,
        "{error}"
    );
    assert!(
        error.message.contains("candidate") && error.message.contains("patch"),
        "{error}"
    );

    // Properties 只能表示标量：数组不可表示，不能退回原值后做“校验成功”的假象。
    let invalid_patch = [(
        ConfigPath::parse("motd").unwrap(),
        ConfigValue::List(vec![ConfigValue::Int(1)]),
    )];
    let error = service
        .validate(
            &ctx,
            "minecraft.server.properties",
            None,
            Some(&invalid_patch),
        )
        .unwrap_err();
    assert_eq!(
        error.code,
        ConfigErrorCode::ConfigInvalidArgument,
        "{error}"
    );
    let _ = fs::remove_dir_all(&dir);
}
