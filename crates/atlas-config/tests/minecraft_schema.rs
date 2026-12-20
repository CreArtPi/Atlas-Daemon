//! Minecraft / atlas.permission 内置 Schema 测试：
//! 解析、合法/非法样例校验、secret、reload 策略与相对路径映射。

use atlas_config::document::{
    ConfigSource, IssueSeverity, ReloadStrategy, TextEncoding, ValidationIssue, ValidationResult,
};
use atlas_config::json;
use atlas_config::minecraft;
use atlas_config::provider::{ConfigProvider, Limits};
use atlas_config::providers::yaml::YamlProvider;
use atlas_config::schema::ConfigSchema;
use atlas_config::value::ConfigPath;
use atlas_core::config::ConfigValue;

// ---------------- 夹具辅助 ----------------

fn parse_yaml(text: &str) -> ConfigValue {
    YamlProvider
        .load(
            &ConfigSource::Virtual {
                provider: "test".to_owned(),
            },
            text,
            TextEncoding::Utf8,
            &Limits::default(),
        )
        .unwrap_or_else(|error| panic!("YAML 夹具解析失败：{error}"))
        .root
}

fn parse_json(text: &str) -> ConfigValue {
    json::parse_value(text).unwrap_or_else(|error| panic!("JSON 夹具解析失败：{error}"))
}

fn schema(id: &str) -> ConfigSchema {
    minecraft::schema_for(id).unwrap_or_else(|| panic!("缺少内置 Schema：{id}"))
}

fn validate(id: &str, value: &ConfigValue) -> ValidationResult {
    schema(id).validate(value)
}

fn assert_ok(id: &str, value: &ConfigValue) -> ValidationResult {
    let result = validate(id, value);
    assert!(result.ok, "{id} 应通过校验，issues: {:?}", result.issues);
    assert_eq!(
        result.errors().count(),
        0,
        "{id} 不应有 error：{:?}",
        result.issues
    );
    result
}

fn assert_error(id: &str, value: &ConfigValue, code: &str) -> ValidationResult {
    let result = validate(id, value);
    assert!(!result.ok, "{id} 应校验失败，issues: {:?}", result.issues);
    assert!(
        result.errors().any(|issue| issue.code == code),
        "{id} 缺少错误码 `{code}`：{:?}",
        result.issues
    );
    result
}

fn error_at<'a>(result: &'a ValidationResult, code: &str, path: &str) -> &'a ValidationIssue {
    result
        .errors()
        .find(|issue| issue.code == code && issue.path == path)
        .unwrap_or_else(|| panic!("未找到错误 code={code} path={path}：{:?}", result.issues))
}

fn warning_paths(result: &ValidationResult) -> Vec<&str> {
    result.warnings().map(|issue| issue.path.as_str()).collect()
}

// ---------------- Schema 常量与查询 API ----------------

#[test]
fn all_schema_constants_parse_and_registry_is_consistent() {
    let expected_ids: &[&str] = &[
        "minecraft.server.properties",
        "minecraft.ops",
        "minecraft.whitelist",
        "minecraft.banned_players",
        "minecraft.banned_ips",
        "minecraft.bukkit",
        "minecraft.spigot",
        "minecraft.paper.global",
        "minecraft.paper.world_defaults",
    ];
    assert_eq!(minecraft::known_minecraft_ids(), expected_ids);

    let constants: &[(&str, &str)] = &[
        (
            "minecraft.server.properties",
            minecraft::MINECRAFT_SERVER_PROPERTIES_SCHEMA,
        ),
        ("minecraft.ops", minecraft::MINECRAFT_OPS_SCHEMA),
        ("minecraft.whitelist", minecraft::MINECRAFT_WHITELIST_SCHEMA),
        (
            "minecraft.banned_players",
            minecraft::MINECRAFT_BANNED_PLAYERS_SCHEMA,
        ),
        (
            "minecraft.banned_ips",
            minecraft::MINECRAFT_BANNED_IPS_SCHEMA,
        ),
        ("minecraft.bukkit", minecraft::MINECRAFT_BUKKIT_SCHEMA),
        ("minecraft.spigot", minecraft::MINECRAFT_SPIGOT_SCHEMA),
        (
            "minecraft.paper.global",
            minecraft::MINECRAFT_PAPER_GLOBAL_SCHEMA,
        ),
        (
            "minecraft.paper.world_defaults",
            minecraft::MINECRAFT_PAPER_WORLD_DEFAULTS_SCHEMA,
        ),
        ("atlas.permission", minecraft::ATLAS_PERMISSION_SCHEMA),
    ];

    for (id, text) in constants {
        let direct = ConfigSchema::parse_yaml(text)
            .unwrap_or_else(|error| panic!("Schema 常量 `{id}` 解析失败：{error}"));
        assert_eq!(direct.schema_version, 1, "{id} 应为 schema_version 1");
        assert_eq!(
            minecraft::schema_text(id),
            Some(*text),
            "{id} schema_text 不一致"
        );
        let via_registry =
            minecraft::schema_for(id).unwrap_or_else(|| panic!("schema_for(`{id}`) 应返回 Some"));
        assert_eq!(via_registry, direct, "{id} schema_for 与直接解析应一致");
    }

    // 根类型
    use atlas_config::schema::SchemaType;
    let object_ids = [
        "minecraft.server.properties",
        "minecraft.bukkit",
        "minecraft.spigot",
        "minecraft.paper.global",
        "minecraft.paper.world_defaults",
        "atlas.permission",
    ];
    for id in object_ids {
        let parsed = schema(id);
        assert!(
            matches!(parsed.root.kind, SchemaType::Object),
            "{id} 根应为 object"
        );
    }
    // 根级 reload 策略：server.properties / bukkit / spigot / paper = server_restart；
    // atlas.permission = none。
    for id in [
        "minecraft.server.properties",
        "minecraft.bukkit",
        "minecraft.spigot",
        "minecraft.paper.global",
        "minecraft.paper.world_defaults",
    ] {
        assert_eq!(
            schema(id).root.reload_strategy,
            Some(ReloadStrategy::ServerRestart),
            "{id} 根应为 server_restart"
        );
    }
    assert_eq!(
        schema("atlas.permission").root.reload_strategy,
        Some(ReloadStrategy::None)
    );
    let array_ids = [
        "minecraft.ops",
        "minecraft.whitelist",
        "minecraft.banned_players",
        "minecraft.banned_ips",
    ];
    for id in array_ids {
        let parsed = schema(id);
        assert!(
            matches!(parsed.root.kind, SchemaType::Array),
            "{id} 根应为 array"
        );
        assert_eq!(
            parsed.root.reload_strategy,
            Some(ReloadStrategy::None),
            "{id} 根应为 none"
        );
    }

    // known 列表仅含 Minecraft；atlas.permission 额外由 schema_text/schema_for 支持；
    // atlas.node 等仍由 builtins 处理。
    assert!(!minecraft::known_minecraft_ids().contains(&"atlas.permission"));
    assert!(minecraft::schema_text("atlas.permission").is_some());
    assert!(minecraft::schema_for("atlas.permission").is_some());
    assert_eq!(minecraft::schema_text("atlas.node"), None);
    assert_eq!(minecraft::schema_text("atlas.node_settings"), None);
    assert_eq!(minecraft::schema_text("atlas.runtime"), None);
    assert_eq!(minecraft::schema_text("minecraft.unknown"), None);
    assert!(minecraft::schema_for("minecraft.unknown").is_none());
    assert!(minecraft::schema_for("atlas.runtime").is_none());

    for id in expected_ids {
        assert!(
            minecraft::schema_text(id).is_some(),
            "{id} 应有 Schema 文本"
        );
        assert!(minecraft::schema_for(id).is_some(), "{id} 应可解析");
    }

    // 不设置 default：不臆造版本/组件默认值。
    for id in expected_ids.iter().chain(["atlas.permission"].iter()) {
        let parsed = schema(id);
        assert!(parsed.root.default.is_none(), "{id} 根不应设置 default");
    }
}

// ---------------- server.properties ----------------

const SERVER_PROPERTIES_SAMPLE: &str = r#"
difficulty: hard
gamemode: survival
level-type: "minecraft:normal"
motd: "Hello"
server-ip: ""
server-port: "25565"
max-players: "20"
online-mode: "true"
white-list: "false"
enforce-whitelist: "false"
pvp: "true"
hardcore: "false"
allow-flight: "false"
allow-nether: "true"
enable-command-block: "false"
enable-query: "false"
query.port: "25565"
enable-rcon: "true"
rcon.port: "25575"
rcon.password: "s3cr3t"
enable-status: "true"
force-gamemode: "false"
generate-structures: "true"
hide-online-players: "false"
prevent-proxy-connections: "false"
require-resource-pack: "false"
resource-pack: ""
resource-pack-sha1: ""
resource-pack-prompt: ""
spawn-animals: "true"
spawn-monsters: "true"
spawn-npcs: "true"
spawn-protection: "16"
broadcast-console-to-ops: "true"
broadcast-rcon-to-ops: "true"
enable-jmx-monitoring: "false"
sync-chunk-writes: "true"
use-native-transport: "true"
enforce-secure-profile: "true"
enable-code-of-conduct: "false"
allow-cheats: "false"
debug: "false"
op-permission-level: "4"
function-permission-level: "2"
view-distance: "10"
simulation-distance: "10"
entity-broadcast-range-percentage: "100"
max-world-size: "29999984"
max-build-height: "320"
max-tick-time: "-1"
player-idle-timeout: "0"
network-compression-threshold: "-1"
rate-limit: "0"
max-chained-neighbor-updates: "-1"
level-name: world
level-seed: ""
generator-settings: "{}"
initial-enabled-packs: "vanilla"
initial-disabled-packs: ""
text-filtering-config: ""
pause-when-empty-seconds: "-1"
region-file-compression: "deflate"
management-server-enabled: "false"
management-server-host: "127.0.0.1"
management-server-port: "25585"
management-server-tls-enabled: "true"
management-server-tls-keystore: "keystore.p12"
management-server-tls-keystore-password: "changeit"
future-key: "keep-me"
"#;

#[test]
fn server_properties_accepts_valid_config_and_only_warns_unknown() {
    let value = parse_yaml(SERVER_PROPERTIES_SAMPLE);
    let result = assert_ok("minecraft.server.properties", &value);
    assert_eq!(
        warning_paths(&result),
        vec!["future-key"],
        "仅未知键告警：{:?}",
        result.issues
    );
    let warning = &result.warnings().next().unwrap();
    assert_eq!(warning.code, "unknown_field");
    assert_eq!(warning.severity, IssueSeverity::Warning);

    // 空对象（Properties 文件允许为空）通过。
    assert_ok("minecraft.server.properties", &ConfigValue::Map(Vec::new()));

    // 常见布尔/数字字符串写法均通过。
    let minimal = parse_yaml(
        "online-mode: \"true\"\nwhite-list: \"false\"\ndifficulty: normal\nmax-players: \"0\"\n",
    );
    assert_ok("minecraft.server.properties", &minimal);
}

#[test]
fn server_properties_rejects_invalid_enum_pattern_and_types() {
    // 非法 enum
    let bad_difficulty = parse_yaml("difficulty: impossible\n");
    let result = assert_error("minecraft.server.properties", &bad_difficulty, "enum");
    error_at(&result, "enum", "difficulty");

    let bad_gamemode = parse_yaml("gamemode: spectator2\n");
    let result = assert_error("minecraft.server.properties", &bad_gamemode, "enum");
    error_at(&result, "enum", "gamemode");

    // 布尔字符串只接受 "true"/"false"
    let bad_online_mode = parse_yaml("online-mode: \"yes\"\n");
    let result = assert_error("minecraft.server.properties", &bad_online_mode, "enum");
    error_at(&result, "enum", "online-mode");

    // 数字字符串 pattern
    let bad_max_players = parse_yaml("max-players: abc\n");
    let result = assert_error("minecraft.server.properties", &bad_max_players, "pattern");
    error_at(&result, "pattern", "max-players");

    let bad_view_distance = parse_yaml("view-distance: \"-5\"\n");
    let result = assert_error("minecraft.server.properties", &bad_view_distance, "pattern");
    error_at(&result, "pattern", "view-distance");

    // 允许负值的键：-1 合法（见合法样例），非整数仍报错。
    let bad_tick_time = parse_yaml("max-tick-time: soon\n");
    let result = assert_error("minecraft.server.properties", &bad_tick_time, "pattern");
    error_at(&result, "pattern", "max-tick-time");

    let bad_compression = parse_yaml("network-compression-threshold: \"-1.5\"\n");
    let result = assert_error("minecraft.server.properties", &bad_compression, "pattern");
    error_at(&result, "pattern", "network-compression-threshold");

    // Properties 值必须是字符串：YAML 整数/布尔不是字符串。
    let int_value = parse_yaml("max-players: 20\n");
    let result = assert_error("minecraft.server.properties", &int_value, "type_mismatch");
    error_at(&result, "type_mismatch", "max-players");

    let bool_value = parse_yaml("online-mode: true\n");
    let result = assert_error("minecraft.server.properties", &bool_value, "type_mismatch");
    error_at(&result, "type_mismatch", "online-mode");

    // 含点扁平键按真实键名校验；错误路径为 literal 路径的转义显示形式。
    let bad_query_port = parse_yaml("query.port: not-a-port\n");
    let result = assert_error("minecraft.server.properties", &bad_query_port, "pattern");
    error_at(
        &result,
        "pattern",
        &ConfigPath::literal("query.port").display(),
    );

    let bad_rcon_port = parse_yaml("rcon.port: \"-1\"\n");
    let result = assert_error("minecraft.server.properties", &bad_rcon_port, "pattern");
    error_at(
        &result,
        "pattern",
        &ConfigPath::literal("rcon.port").display(),
    );
}

#[test]
fn server_properties_flat_keys_secret_and_reload() {
    let schema = schema("minecraft.server.properties");

    // 扁平键路径：ConfigPath::parse 会按 `.` 拆分；Properties 路径应使用 literal。
    let parsed_rcon = ConfigPath::parse("rcon.password").unwrap();
    let literal_rcon = ConfigPath::literal("rcon.password");
    assert_eq!(parsed_rcon.segments().len(), 2);
    assert_eq!(literal_rcon.segments().len(), 1);

    // 含点键按字面量匹配：literal 为 secret；parse 拆段后不命中扁平键（服务层对 Properties
    // 使用 normalize_path_for_format -> literal，故实际读写走 literal 路径）。
    assert!(schema.read_requires_secret(&literal_rcon));
    assert!(schema.write_requires_secret(&literal_rcon));
    assert!(!schema.read_requires_secret(&parsed_rcon));
    assert!(!schema.write_requires_secret(&parsed_rcon));

    // 管理协议 keystore 密码同样 secret。
    let literal_keystore = ConfigPath::literal("management-server-tls-keystore-password");
    assert!(schema.read_requires_secret(&literal_keystore));
    assert!(schema.write_requires_secret(&literal_keystore));

    // secret 路径清单（literal 形式）。
    let secret_paths = schema.secret_paths();
    assert_eq!(
        secret_paths,
        vec![
            ConfigPath::literal("rcon.password"),
            literal_keystore.clone()
        ]
    );

    // 写整个文档（根）会触及 secret 子字段。
    assert!(schema.write_requires_secret(&ConfigPath::root()));
    // 普通字段不是 secret。
    assert!(!schema.read_requires_secret(&ConfigPath::parse("motd").unwrap()));
    assert!(!schema.write_requires_secret(&ConfigPath::parse("motd").unwrap()));

    // node_at_path 按 segment 匹配：含点键需 literal。
    let node = schema
        .node_at_path(&literal_rcon)
        .expect("literal(\"rcon.password\") 应命中扁平键");
    assert!(node.secret);
    assert!(schema.node_at_path(&parsed_rcon).is_none());
    let query_node = schema
        .node_at_path(&ConfigPath::literal("query.port"))
        .expect("literal(\"query.port\") 应命中扁平键");
    assert!(!query_node.secret);
    assert!(schema
        .node_at_path(&ConfigPath::parse("query.port").unwrap())
        .is_none());

    // secret 字段校验失败时不回显值。
    let secret_type_error = parse_yaml("rcon.password: 123456789\n");
    let result = validate("minecraft.server.properties", &secret_type_error);
    assert!(!result.ok);
    let issue = error_at(
        &result,
        "type_mismatch",
        &ConfigPath::literal("rcon.password").display(),
    );
    assert!(!issue.message.contains("123456789"));
    assert!(
        !format!("{:?}", result.issues).contains("123456789"),
        "错误信息不应回显 secret 值：{:?}",
        result.issues
    );

    // reload：根级 server_restart 覆盖所有路径（含未知键与含点扁平键）。
    let expected = Some(ReloadStrategy::ServerRestart);
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("motd").unwrap(),
        ConfigPath::parse("online-mode").unwrap(),
        ConfigPath::parse("rcon.password").unwrap(),
        ConfigPath::literal("rcon.password"),
        ConfigPath::literal("query.port"),
        ConfigPath::parse("unknown.future-key").unwrap(),
        ConfigPath::parse("management-server-tls-keystore-password").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            expected,
            "路径 `{}` 应为 server_restart",
            path.display()
        );
    }
}

// ---------------- ops / whitelist / banned ----------------

#[test]
fn ops_schema_validates_entries() {
    let valid = parse_json(
        r#"[
            {"uuid":"11111111-1111-1111-1111-111111111111","name":"Alice","level":4,"bypassesPlayerLimit":false},
            {"uuid":"22222222-2222-2222-2222-222222222222","name":"Bob","level":0,"bypassesPlayerLimit":true}
        ]"#,
    );
    let result = assert_ok("minecraft.ops", &valid);
    assert_eq!(result.issues, Vec::new(), "已知字段不应有问题");

    // 数组可为空。
    assert_ok("minecraft.ops", &parse_json("[]"));

    // 未知字段：保留并仅 warning。
    let unknown = parse_json(r#"[{"uuid":"u","name":"Alice","level":2,"futureField":123}]"#);
    let result = assert_ok("minecraft.ops", &unknown);
    assert_eq!(warning_paths(&result), vec!["[0].futureField"]);
    assert_eq!(result.warnings().next().unwrap().code, "unknown_field");

    // level 越界（0-4）。
    let too_high = parse_json(r#"[{"uuid":"u","name":"Alice","level":5}]"#);
    let result = assert_error("minecraft.ops", &too_high, "maximum");
    error_at(&result, "maximum", "[0].level");

    let too_low = parse_json(r#"[{"uuid":"u","name":"Alice","level":-1}]"#);
    let result = assert_error("minecraft.ops", &too_low, "minimum");
    error_at(&result, "minimum", "[0].level");

    // 类型错误。
    let non_array = parse_json(r#"{"uuid":"u","name":"Alice","level":4}"#);
    let result = assert_error("minecraft.ops", &non_array, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    let level_as_string = parse_json(r#"[{"uuid":"u","name":"Alice","level":"4"}]"#);
    let result = assert_error("minecraft.ops", &level_as_string, "type_mismatch");
    error_at(&result, "type_mismatch", "[0].level");

    let limit_as_string =
        parse_json(r#"[{"uuid":"u","name":"Alice","level":4,"bypassesPlayerLimit":"false"}]"#);
    let result = assert_error("minecraft.ops", &limit_as_string, "type_mismatch");
    error_at(&result, "type_mismatch", "[0].bypassesPlayerLimit");

    // 数组元素不可为 null。
    let null_item = parse_json("[null]");
    let result = assert_error("minecraft.ops", &null_item, "type_null");
    error_at(&result, "type_null", "[0]");

    // reload：none（含数组路径与未知键）。
    let schema = schema("minecraft.ops");
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("[0].level").unwrap(),
        ConfigPath::parse("[0].unknown").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::None),
            "路径 `{}` 应为 none",
            path.display()
        );
    }
}

#[test]
fn whitelist_schema_validates_entries() {
    let valid = parse_json(
        r#"[{"uuid":"11111111-1111-1111-1111-111111111111","name":"Alice"},{"uuid":"22222222-2222-2222-2222-222222222222","name":"Bob"}]"#,
    );
    let result = assert_ok("minecraft.whitelist", &valid);
    assert_eq!(result.issues, Vec::new());

    assert_ok("minecraft.whitelist", &parse_json("[]"));

    // 未知字段仅 warning。
    let unknown = parse_json(r#"[{"uuid":"u","name":"Alice","futureField":true}]"#);
    let result = assert_ok("minecraft.whitelist", &unknown);
    assert_eq!(warning_paths(&result), vec!["[0].futureField"]);

    // 类型错误。
    let non_array = parse_json(r#"{"uuid":"u","name":"Alice"}"#);
    let result = assert_error("minecraft.whitelist", &non_array, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    let name_type = parse_json(r#"[{"uuid":"u","name":42}]"#);
    let result = assert_error("minecraft.whitelist", &name_type, "type_mismatch");
    error_at(&result, "type_mismatch", "[0].name");

    let schema = schema("minecraft.whitelist");
    assert_eq!(
        schema.reload_strategy_for(&ConfigPath::parse("[0].name").unwrap()),
        Some(ReloadStrategy::None)
    );
}

#[test]
fn banned_players_schema_is_lenient_but_typed() {
    let valid = parse_json(
        r#"[
            {"uuid":"u1","name":"Bob","created":"2026-01-01 00:00:00 +0000","source":"Server","expires":"forever","reason":"griefing"},
            {"uuid":"u2","name":"Eve","created":"2026-01-02 00:00:00 +0000","source":"Alice","expires":"2026-02-01 00:00:00 +0000","reason":""}
        ]"#,
    );
    let result = assert_ok("minecraft.banned_players", &valid);
    assert_eq!(result.issues, Vec::new());

    assert_ok("minecraft.banned_players", &parse_json("[]"));

    // 未知字段仅 warning（宽 Schema：新版本可能新增字段）。
    let unknown = parse_json(
        r#"[{"uuid":"u","name":"Bob","created":"2026-01-01 00:00:00 +0000","source":"Server","expires":"forever","reason":"x","futureField":{"a":1}}]"#,
    );
    let result = assert_ok("minecraft.banned_players", &unknown);
    assert_eq!(warning_paths(&result), vec!["[0].futureField"]);

    // 类型错误。
    let non_array = parse_json(r#"{"uuid":"u","name":"Bob"}"#);
    let result = assert_error("minecraft.banned_players", &non_array, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    let created_type = parse_json(
        r#"[{"uuid":"u","name":"Bob","created":1700000000,"source":"Server","expires":"forever","reason":"x"}]"#,
    );
    let result = assert_error("minecraft.banned_players", &created_type, "type_mismatch");
    error_at(&result, "type_mismatch", "[0].created");

    let schema = schema("minecraft.banned_players");
    assert_eq!(
        schema.reload_strategy_for(&ConfigPath::parse("[0].expires").unwrap()),
        Some(ReloadStrategy::None)
    );
}

#[test]
fn banned_ips_schema_is_lenient_but_typed() {
    let valid = parse_json(
        r#"[{"ip":"203.0.113.7","created":"2026-01-01 00:00:00 +0000","source":"Server","expires":"forever","reason":"x"}]"#,
    );
    let result = assert_ok("minecraft.banned_ips", &valid);
    assert_eq!(result.issues, Vec::new());

    assert_ok("minecraft.banned_ips", &parse_json("[]"));

    let unknown = parse_json(
        r#"[{"ip":"203.0.113.7","created":"2026-01-01 00:00:00 +0000","source":"Server","expires":"forever","reason":"x","futureField":1}]"#,
    );
    let result = assert_ok("minecraft.banned_ips", &unknown);
    assert_eq!(warning_paths(&result), vec!["[0].futureField"]);

    let non_array = parse_json(r#"{"ip":"203.0.113.7"}"#);
    let result = assert_error("minecraft.banned_ips", &non_array, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    let ip_type = parse_json(
        r#"[{"ip":12345,"created":"2026-01-01 00:00:00 +0000","source":"Server","expires":"forever","reason":"x"}]"#,
    );
    let result = assert_error("minecraft.banned_ips", &ip_type, "type_mismatch");
    error_at(&result, "type_mismatch", "[0].ip");

    let schema = schema("minecraft.banned_ips");
    assert_eq!(
        schema.reload_strategy_for(&ConfigPath::root()),
        Some(ReloadStrategy::None)
    );
}

// ---------------- bukkit / spigot / paper ----------------

#[test]
fn bukkit_schema_is_lenient_with_known_objects() {
    let sample = parse_yaml(
        r#"
settings:
  allow-end: true
  warn-on-overload: true
  future-setting: 1
spawn-limits:
  monsters: 70
  animals: 10
  future-mob: 3
chunk-gc:
  period-in-ticks: 600
ticks-per:
  animal-spawns: 400
  autosave: 6000
auto-save-interval: 6000
messages:
  shutdown: "bye"
aliases: now-in-commands.yml
worlds:
  world:
    future-world: true
future-top-level:
  nested: true
"#,
    );
    let result = assert_ok("minecraft.bukkit", &sample);
    // 已知顶层段内部按 any 宽松处理（不产生嵌套未知键告警）；仅未知顶层键告警。
    let warnings = warning_paths(&result);
    assert_eq!(
        warnings,
        vec!["future-top-level"],
        "未知键仅 warning：{:?}",
        result.issues
    );
    assert!(result
        .warnings()
        .all(|issue| issue.code == "unknown_field" && issue.severity == IssueSeverity::Warning));

    // 已知顶层段要求为对象：类型错误报错。
    let bad_settings = parse_yaml("settings: \"x\"\n");
    let result = assert_error("minecraft.bukkit", &bad_settings, "type_mismatch");
    error_at(&result, "type_mismatch", "settings");

    let bad_spawn_limits = parse_yaml("spawn-limits: 70\n");
    let result = assert_error("minecraft.bukkit", &bad_spawn_limits, "type_mismatch");
    error_at(&result, "type_mismatch", "spawn-limits");

    // 宽松键（any）：字符串/映射均可，不报错也不告警。
    let any_ok =
        parse_yaml("auto-save-interval: \"6000\"\naliases: now-in-commands.yml\nworlds: 1\n");
    let result = assert_ok("minecraft.bukkit", &any_ok);
    assert_eq!(result.issues, Vec::new());

    // 非对象根。
    let non_object = parse_yaml("- a\n- b\n");
    let result = assert_error("minecraft.bukkit", &non_object, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    // reload：server_restart（含嵌套与未知键）。
    let schema = schema("minecraft.bukkit");
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("settings.allow-end").unwrap(),
        ConfigPath::parse("future-top-level.nested").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::ServerRestart),
            "路径 `{}` 应为 server_restart",
            path.display()
        );
    }
}

#[test]
fn spigot_schema_is_lenient_with_known_objects() {
    let sample = parse_yaml(
        r#"
settings:
  debug: false
  bungeecord: false
  attribute:
    maxHealth:
      max: 2048.0
messages:
  whitelist: "not whitelisted"
commands:
  spam-exclusions:
    - /skill
  log: true
advanced:
  build-height: 256
world-settings:
  default:
    view-distance: 10
    future-world-key: 1
  world_nether:
    view-distance: 8
players:
  disable-saving: false
stats:
  disable-saving: false
watchdog:
  low-on-memory: 0
future-spigot-key: 1
"#,
    );
    let result = assert_ok("minecraft.spigot", &sample);
    // 已知顶层段内部按 any 宽松处理（不产生嵌套未知键告警）；仅未知顶层键告警。
    let warnings = warning_paths(&result);
    assert_eq!(
        warnings,
        vec!["future-spigot-key"],
        "未知键仅 warning：{:?}",
        result.issues
    );

    // 已知顶层段类型错误。
    let bad_world_settings = parse_yaml("world-settings: \"x\"\n");
    let result = assert_error("minecraft.spigot", &bad_world_settings, "type_mismatch");
    error_at(&result, "type_mismatch", "world-settings");

    let bad_watchdog = parse_yaml("watchdog: 1\n");
    let result = assert_error("minecraft.spigot", &bad_watchdog, "type_mismatch");
    error_at(&result, "type_mismatch", "watchdog");

    let non_object = parse_yaml("- a\n");
    let result = assert_error("minecraft.spigot", &non_object, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    // reload：server_restart（含深层世界设置与未知键）。
    let schema = schema("minecraft.spigot");
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("world-settings.default.view-distance").unwrap(),
        ConfigPath::parse("future-spigot-key").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::ServerRestart),
            "路径 `{}` 应为 server_restart",
            path.display()
        );
    }
}

#[test]
fn paper_global_schema_is_lenient() {
    let sample = parse_yaml(
        r#"
_version: 28
verbose: false
messages:
  kick:
    authentication-servers-down: "auth servers down"
proxies:
  velocity:
    enabled: true
    online-mode: false
    secret: "s3cr3t"
anticheat:
  anti-xray:
    engine-mode: 2
future-paper-key:
  anything: [1, 2, 3]
"#,
    );
    let result = assert_ok("minecraft.paper.global", &sample);
    assert_eq!(warning_paths(&result), vec!["future-paper-key"]);

    // _version 为 any：整数或字符串均可；未知顶层/嵌套字段仅 warning。
    let version_string = parse_yaml("_version: \"28\"\nfuture: 1\n");
    let result = assert_ok("minecraft.paper.global", &version_string);
    assert_eq!(warning_paths(&result), vec!["future"]);

    // 非对象根。
    let non_object = parse_yaml("- a\n");
    let result = assert_error("minecraft.paper.global", &non_object, "type_mismatch");
    error_at(&result, "type_mismatch", "");

    // reload：server_restart。
    let schema = schema("minecraft.paper.global");
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("_version").unwrap(),
        ConfigPath::parse("proxies.velocity.enabled").unwrap(),
        ConfigPath::parse("future-paper-key.anything").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::ServerRestart),
            "路径 `{}` 应为 server_restart",
            path.display()
        );
    }
}

#[test]
fn paper_world_defaults_schema_is_lenient() {
    let sample = parse_yaml(
        r#"
_version: 28
chunks:
  auto-save-interval: -1
  future-chunk-key: true
entities:
  spawning:
    per-player-mob-spawns: true
tick-rates:
  container-update: 1
unknown-world-key:
  x: 1
"#,
    );
    let result = assert_ok("minecraft.paper.world_defaults", &sample);
    // 已知顶层键（chunks/entities/tick-rates 等）按 any 宽松处理，嵌套未知键不告警；
    // 仅未知顶层键告警。
    assert_eq!(warning_paths(&result), vec!["unknown-world-key"]);

    let non_object = parse_json("[]");
    let result = assert_error(
        "minecraft.paper.world_defaults",
        &non_object,
        "type_mismatch",
    );
    error_at(&result, "type_mismatch", "");

    let schema = schema("minecraft.paper.world_defaults");
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("_version").unwrap(),
        ConfigPath::parse("chunks.auto-save-interval").unwrap(),
        ConfigPath::parse("unknown-world-key.x").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::ServerRestart),
            "路径 `{}` 应为 server_restart",
            path.display()
        );
    }
}

// ---------------- atlas.permission ----------------

#[test]
fn atlas_permission_schema_accepts_valid_and_unknown_keys() {
    // 含注释与 atlas-derived 头部（YAML Provider 支持注释）。
    let sample = parse_yaml(
        r#"
# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）
# atlas-derived: module
# atlas-version: v1
# atlas-write-time: 1700000000
default_level: user
owner:
  - Alice
admin: []
helper:
  - Bob
user: [Carol]
guest: []
extra_key:
  - preserved
"#,
    );
    let result = assert_ok("atlas.permission", &sample);
    assert_eq!(warning_paths(&result), vec!["extra_key"]);
    assert_eq!(result.warnings().next().unwrap().code, "unknown_field");

    // 精简合法样例（无未知键）。
    let minimal = parse_yaml(
        "default_level: owner\nowner: [Alice]\nadmin: []\nhelper: []\nuser: []\nguest: []\n",
    );
    let result = assert_ok("atlas.permission", &minimal);
    assert_eq!(result.issues, Vec::new());

    // 空对象：全部可选，允许。
    assert_ok("atlas.permission", &ConfigValue::Map(Vec::new()));

    // 不设置 default（避免影响 reset 语义）。
    let schema = schema("atlas.permission");
    assert!(schema.root.default.is_none());
    assert!(schema
        .node_at_path(&ConfigPath::parse("default_level").unwrap())
        .unwrap()
        .default
        .is_none());

    // reload：none（默认等级/列表/未知键）。
    for path in [
        ConfigPath::root(),
        ConfigPath::parse("default_level").unwrap(),
        ConfigPath::parse("owner").unwrap(),
        ConfigPath::parse("owner[0]").unwrap(),
        ConfigPath::parse("extra_key").unwrap(),
    ] {
        assert_eq!(
            schema.reload_strategy_for(&path),
            Some(ReloadStrategy::None),
            "路径 `{}` 应为 none",
            path.display()
        );
    }
}

#[test]
fn atlas_permission_schema_rejects_invalid_levels_and_lists() {
    // default_level 枚举。
    let bad_level = parse_yaml("default_level: superuser\n");
    let result = assert_error("atlas.permission", &bad_level, "enum");
    error_at(&result, "enum", "default_level");

    // PermissionFile 兼容数字别名（字符串 "0".."4"）：Schema 接受；写回由 PermissionFile 规范化为名称。
    let numeric_level = parse_yaml("default_level: \"4\"\n");
    let result = assert_ok("atlas.permission", &numeric_level);
    assert_eq!(result.issues, Vec::new());
    // 未加引号的 YAML 整数 4 由旧 PermissionFile 按 "4" 接受；Schema enum 同时接受整数 0..4。
    let numeric_int = parse_yaml("default_level: 4\n");
    let result = assert_ok("atlas.permission", &numeric_int);
    assert_eq!(result.issues, Vec::new());

    // owner 必须为数组，不接受单字符串。
    let owner_scalar = parse_yaml("owner: Alice\n");
    let result = assert_error("atlas.permission", &owner_scalar, "type_mismatch");
    error_at(&result, "type_mismatch", "owner");

    // 列表元素必须为字符串。
    let owner_int_item = parse_yaml("owner: [1]\n");
    let result = assert_error("atlas.permission", &owner_int_item, "type_mismatch");
    error_at(&result, "type_mismatch", "owner[0]");

    // 列表元素不可为 null。
    let owner_null_item = parse_yaml("owner: [null]\n");
    let result = assert_error("atlas.permission", &owner_null_item, "type_null");
    error_at(&result, "type_null", "owner[0]");

    // 非对象根。
    let non_object = parse_yaml("- Alice\n");
    let result = assert_error("atlas.permission", &non_object, "type_mismatch");
    error_at(&result, "type_mismatch", "");
}

// ---------------- 相对路径映射 ----------------

#[test]
fn relative_path_maps_to_builtin_ids() {
    use minecraft::schema_id_for_relative_path;
    let cases: &[(&str, Option<&str>)] = &[
        // server.properties（末段匹配，允许前缀）
        ("server.properties", Some("minecraft.server.properties")),
        (
            "server/server.properties",
            Some("minecraft.server.properties"),
        ),
        (
            "server\\server.properties",
            Some("minecraft.server.properties"),
        ),
        (
            "./server/server.properties",
            Some("minecraft.server.properties"),
        ),
        // ops / whitelist / banned（JSON 数组）
        ("ops.json", Some("minecraft.ops")),
        ("server/ops.json", Some("minecraft.ops")),
        ("whitelist.json", Some("minecraft.whitelist")),
        ("server/whitelist.json", Some("minecraft.whitelist")),
        ("banned-players.json", Some("minecraft.banned_players")),
        (
            "server/banned-players.json",
            Some("minecraft.banned_players"),
        ),
        ("banned-ips.json", Some("minecraft.banned_ips")),
        ("server/banned-ips.json", Some("minecraft.banned_ips")),
        // bukkit / spigot
        ("bukkit.yml", Some("minecraft.bukkit")),
        ("server/bukkit.yml", Some("minecraft.bukkit")),
        ("spigot.yml", Some("minecraft.spigot")),
        ("server/spigot.yml", Some("minecraft.spigot")),
        // Paper：必须匹配尾部 config/paper-*.yml
        ("config/paper-global.yml", Some("minecraft.paper.global")),
        (
            "server/config/paper-global.yml",
            Some("minecraft.paper.global"),
        ),
        (
            "server\\config\\paper-global.yml",
            Some("minecraft.paper.global"),
        ),
        (
            "config/paper-world-defaults.yml",
            Some("minecraft.paper.world_defaults"),
        ),
        (
            "server/config/paper-world-defaults.yml",
            Some("minecraft.paper.world_defaults"),
        ),
        // 未映射 / 不应映射
        ("", None),
        ("config.yml", None),
        ("permission.yml", None),
        ("server/permission.yml", None),
        ("paper-global.yml", None),
        ("paper-world-defaults.yml", None),
        ("config/paper.yml", None),
        ("server/config/paper.yml", None),
        ("myconfig/paper-global.yml", None),
        ("server/config/paper-global.yml.bak", None),
        ("server/config/paper-world-defaults.yml.bak", None),
        ("plugins/Foo/config/paper-global.yml", None),
        ("server/plugins/Foo/config/paper-world-defaults.yml", None),
        ("plugins/Foo/server.properties", None),
        ("server/unknown.yml", None),
        ("server/other.json", None),
    ];
    for (path, expected) in cases {
        assert_eq!(
            schema_id_for_relative_path(path),
            *expected,
            "路径 `{path}` 映射不符"
        );
    }
}

#[test]
fn relative_path_result_ids_resolve_to_schemas() {
    // 映射结果必须是 schema_text/schema_for 可解析的内置 ID。
    for path in [
        "server/server.properties",
        "server/ops.json",
        "server/whitelist.json",
        "server/banned-players.json",
        "server/banned-ips.json",
        "server/bukkit.yml",
        "server/spigot.yml",
        "server/config/paper-global.yml",
        "server/config/paper-world-defaults.yml",
    ] {
        let id = minecraft::schema_id_for_relative_path(path)
            .unwrap_or_else(|| panic!("`{path}` 应映射到内置 ID"));
        assert!(
            minecraft::known_minecraft_ids().contains(&id),
            "`{id}` 应在 known 列表"
        );
        assert!(
            minecraft::schema_for(id).is_some(),
            "映射结果 `{id}` 应可解析"
        );
    }
}
