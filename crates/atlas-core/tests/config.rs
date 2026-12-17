use atlas_core::config::{Config, ConfigError, ConfigValue};

const SAMPLE: &str = r#"
# MCDR 风格配置样例（结构测试用）
handler: vanilla
server_start_command: java -jar server.jar nogui
plugin_directories:
  - plugins
  - extra_plugins
watchdog_threshold: 10
nested:
  enabled: true
  timeout: 1.5
  name: "test # not comment"
  empty_list: []
  empty_map: {}
  ratio: -0.25
  nothing: null
custom_info_reactors:
  - match: "^Done"
    action: "server_startup"
  - match: '^Stopping'
    action: server_stop
inline_mix: [1, 2.5, "three", true, null]
"#;

fn map_get<'a>(value: &'a ConfigValue, key: &str) -> Option<&'a ConfigValue> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

#[test]
fn parses_scalars_nested_maps_lists_and_list_of_maps() {
    let cfg = Config::parse(SAMPLE).expect("parse sample");
    assert_eq!(cfg.get_str("handler"), Some("vanilla"));
    assert_eq!(
        cfg.get_str("server_start_command"),
        Some("java -jar server.jar nogui")
    );
    assert_eq!(cfg.get_i64("watchdog_threshold"), Some(10));

    let dirs = cfg.get_list("plugin_directories").expect("list");
    assert_eq!(
        dirs,
        &[
            ConfigValue::Str("plugins".to_owned()),
            ConfigValue::Str("extra_plugins".to_owned())
        ]
    );

    assert_eq!(cfg.get_bool("nested.enabled"), Some(true));
    assert_eq!(cfg.get_f64("nested.timeout"), Some(1.5));
    assert_eq!(cfg.get_str("nested.name"), Some("test # not comment"));
    assert_eq!(
        cfg.get("nested.empty_list"),
        Some(&ConfigValue::List(vec![]))
    );
    assert_eq!(cfg.get("nested.empty_map"), Some(&ConfigValue::Map(vec![])));
    assert_eq!(cfg.get("nested.ratio"), Some(&ConfigValue::Float(-0.25)));
    assert_eq!(cfg.get("nested.nothing"), Some(&ConfigValue::Null));

    let reactors = cfg.get_list("custom_info_reactors").expect("reactors");
    assert_eq!(reactors.len(), 2);
    assert_eq!(
        map_get(&reactors[0], "match"),
        Some(&ConfigValue::Str("^Done".to_owned()))
    );
    assert_eq!(
        map_get(&reactors[0], "action"),
        Some(&ConfigValue::Str("server_startup".to_owned()))
    );
    assert_eq!(
        map_get(&reactors[1], "match"),
        Some(&ConfigValue::Str("^Stopping".to_owned()))
    );
    assert_eq!(
        map_get(&reactors[1], "action"),
        Some(&ConfigValue::Str("server_stop".to_owned()))
    );

    assert_eq!(
        cfg.get("inline_mix"),
        Some(&ConfigValue::List(vec![
            ConfigValue::Int(1),
            ConfigValue::Float(2.5),
            ConfigValue::Str("three".to_owned()),
            ConfigValue::Bool(true),
            ConfigValue::Null,
        ]))
    );
}

#[test]
fn yaml_round_trip_is_stable() {
    let cfg = Config::parse(SAMPLE).unwrap();
    let rendered = cfg.to_yaml();
    let again = Config::parse(&rendered).expect("reparse rendered");
    assert_eq!(cfg, again);
    // 再渲染一次应完全一致。
    assert_eq!(rendered, again.to_yaml());
}

#[test]
fn fill_defaults_adds_missing_without_overwriting() {
    let mut cfg = Config::parse(SAMPLE).unwrap();
    let defaults = Config::parse(
        r#"
handler: paper
new_key: 5
plugin_directories:
  - plugins
nested:
  enabled: false
  extra: "x"
"#,
    )
    .unwrap();

    assert!(cfg.fill_defaults(&defaults));
    // 既有键保持原值。
    assert_eq!(cfg.get_str("handler"), Some("vanilla"));
    assert_eq!(cfg.get_bool("nested.enabled"), Some(true));
    assert_eq!(cfg.get_list("plugin_directories").unwrap().len(), 2);
    // 缺失键按默认值补齐（含嵌套）。
    assert_eq!(cfg.get_i64("new_key"), Some(5));
    assert_eq!(cfg.get_str("nested.extra"), Some("x"));
    // 再补一次没有变化。
    assert!(!cfg.fill_defaults(&defaults));
}

#[test]
fn set_creates_intermediate_maps_and_overwrites() {
    let mut cfg = Config::default();
    cfg.set("a.b.c", ConfigValue::Int(42));
    assert_eq!(cfg.get_i64("a.b.c"), Some(42));
    cfg.set("a.b.c", ConfigValue::Str("x".to_owned()));
    assert_eq!(cfg.get_str("a.b.c"), Some("x"));
    cfg.set("a.flag", ConfigValue::Bool(true));
    assert_eq!(cfg.get_bool("a.flag"), Some(true));
    assert_eq!(cfg.get("a.missing"), None);

    let reparsed = Config::parse(&cfg.to_yaml()).unwrap();
    assert_eq!(cfg, reparsed);
}

#[test]
fn quoted_and_unquoted_scalars_keep_types() {
    let cfg = Config::parse(
        "a: \"true\"\nb: true\nc: \"2.16\"\nd: 2.16\ne: 'it''s'\nf: \"a: b # c\"\ng: 007\nh: ~\n",
    )
    .unwrap();
    assert_eq!(cfg.get("a"), Some(&ConfigValue::Str("true".to_owned())));
    assert_eq!(cfg.get("b"), Some(&ConfigValue::Bool(true)));
    assert_eq!(cfg.get("c"), Some(&ConfigValue::Str("2.16".to_owned())));
    assert_eq!(cfg.get("d"), Some(&ConfigValue::Float(2.16)));
    assert_eq!(cfg.get("e"), Some(&ConfigValue::Str("it's".to_owned())));
    assert_eq!(cfg.get("f"), Some(&ConfigValue::Str("a: b # c".to_owned())));
    assert_eq!(cfg.get("g"), Some(&ConfigValue::Int(7)));
    assert_eq!(cfg.get("h"), Some(&ConfigValue::Null));
}

#[test]
fn block_sequence_items_with_nested_maps_parse() {
    let cfg = Config::parse("items:\n  -\n    k: v\n    n: 2\n  -\n    k: w\n").unwrap();
    let items = cfg.get_list("items").unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        map_get(&items[0], "k"),
        Some(&ConfigValue::Str("v".to_owned()))
    );
    assert_eq!(map_get(&items[0], "n"), Some(&ConfigValue::Int(2)));
    assert_eq!(
        map_get(&items[1], "k"),
        Some(&ConfigValue::Str("w".to_owned()))
    );
}

#[test]
fn comments_only_and_empty_text_are_empty_configs() {
    let cfg = Config::parse("# just a comment\n\n").unwrap();
    assert_eq!(cfg, Config::default());
    assert_eq!(cfg.to_yaml(), "");
}

#[test]
fn duplicate_keys_last_wins() {
    let cfg = Config::parse("a: 1\na: 2\n").unwrap();
    assert_eq!(cfg.get_i64("a"), Some(2));
}

#[test]
fn malformed_inputs_are_rejected() {
    assert_eq!(
        Config::parse("just a scalar\n").unwrap_err(),
        ConfigError::MalformedLine(1)
    );
    assert_eq!(
        Config::parse("  a: 1\n").unwrap_err(),
        ConfigError::BadIndent(1)
    );
    assert_eq!(
        Config::parse("- a\n- b\n").unwrap_err(),
        ConfigError::InvalidRoot
    );
    assert!(matches!(
        Config::parse("a: [1, 2\n"),
        Err(ConfigError::UnterminatedList(1))
    ));
    assert!(matches!(
        Config::parse("a:\n    b: 1\n  c: 2\n"),
        Err(ConfigError::BadIndent(_))
    ));
}

#[test]
fn utf8_bom_is_tolerated() {
    // Windows 工具常写入 UTF-8 BOM；解析时应剥离，避免首键变成 `\u{feff}id`。
    let config = Config::parse("\u{feff}id: demo\nversion: 1.0.0\n").unwrap();
    assert_eq!(config.get_str("id"), Some("demo"));
    assert_eq!(config.keys(), vec!["id", "version"]);
    // 无 BOM 行为不变。
    let plain = Config::parse("id: demo\n").unwrap();
    assert_eq!(plain.get_str("id"), Some("demo"));
}

#[test]
fn remove_deletes_nested_keys_and_reports_missing() {
    let mut config = Config::parse("a:\n  b: 1\n  c:\n    - x\n    - y\nd: 2\n").unwrap();
    assert!(config.get("a.b").is_some());
    assert!(config.remove("a.b"));
    assert!(config.get("a.b").is_none());
    assert!(config.get("a.c").is_some());
    assert!(config.remove("a.c"));
    assert!(config.get("a.c").is_none());
    // 删除缺失键/父路径非映射 → false，且不影响其它键。
    assert!(!config.remove("a.b"));
    assert!(!config.remove("a.c.0"));
    assert!(!config.remove("d.x"));
    assert!(config.get("d").is_some());
    // 渲染可往返。
    let text = config.to_yaml();
    let reparsed = Config::parse(&text).unwrap();
    assert_eq!(reparsed.get_i64("d"), Some(2));
}
