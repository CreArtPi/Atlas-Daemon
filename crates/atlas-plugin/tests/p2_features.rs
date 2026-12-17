#![cfg(feature = "wasm-runtime")]
//! P2 ABI 批次测试：插件私有 KV 存储（store_get_json/store_set_json/store_delete/store_keys）。

use std::fs;
use std::path::PathBuf;

use atlas_plugin::host::PluginHost;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn wasm(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("valid WAT")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p2-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_plugin(dir: &PathBuf, id: &str, permissions: &[&str], wasm_bytes: &[u8]) {
    let plugin_dir = dir.join("plugins").join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    let mut yaml = format!("id: {id}\nversion: 1.0.0\nentry: plugin.wasm\n");
    if permissions.is_empty() {
        yaml.push_str("permissions: []\n");
    } else {
        yaml.push_str("permissions:\n");
        for permission in permissions {
            yaml.push_str(&format!("  - {permission}\n"));
        }
    }
    yaml.push_str("dependencies: []\n");
    fs::write(plugin_dir.join("manifest.yml"), yaml).unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), wasm_bytes).unwrap();
}

fn make_host(dir: &PathBuf) -> PluginHost {
    PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"))
    .with_data_dir(dir.join("data"))
}

#[test]
fn p2_kv_store_crud_and_persistence() {
    let dir = temp_dir("store");
    write_plugin(
        &dir,
        "p2store",
        &["command.register", "storage.read", "storage.write"],
        &wasm(include_str!("fixtures/p2_store.wat")),
    );
    let store = dir.join("data").join("p2store").join("store.json");
    // 预置一个持久化键，验证重启后保留。
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    fs::write(&store, r#"{"persisted":123}"#).unwrap();

    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let text = fs::read_to_string(&store).unwrap();
    assert!(text.contains(r#""obj":"#), "{text}");
    assert!(text.contains(r#""s":"#), "{text}");
    assert!(text.contains(r#""persisted":123"#), "{text}");

    // `!!show`：回复 obj JSON、s JSON、keys（按名排序）。
    let outcome = host
        .execute_command("!!show", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"a":[1,2]}"#.to_owned(),
            r#""hi""#.to_owned(),
            r#"["obj","persisted","s"]"#.to_owned(),
        ],
        "{outcome:?}"
    );

    // `!!del`：删除 obj 并写回文件。
    let outcome = host
        .execute_command("!!del", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.messages, vec!["deleted".to_owned()]);
    let text = fs::read_to_string(&store).unwrap();
    assert!(!text.contains(r#""obj""#), "{text}");
    assert!(text.contains(r#""persisted":123"#), "{text}");
    assert!(text.contains(r#""s":"hi""#), "{text}");

    // 重载后：persisted/s 保留；obj 因 on_load 补齐逻辑重新写入（数据缺失时补齐）。
    let mut second = make_host(&dir);
    assert!(second.reload_all().ok);
    let outcome = second
        .execute_command("!!show", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"a":[1,2]}"#.to_owned(),
            r#""hi""#.to_owned(),
            r#"["obj","persisted","s"]"#.to_owned(),
        ],
        "{outcome:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p2_kv_store_missing_permissions_denied_and_recorded() {
    let dir = temp_dir("store-noperm");
    write_plugin(
        &dir,
        "p2store",
        &["command.register"],
        &wasm(include_str!("fixtures/p2_store.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let store = dir.join("data").join("p2store").join("store.json");
    assert!(!store.exists(), "缺权限不应创建存储文件");

    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("storage.read")
                && failure.message.contains("store_get_json")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("storage.write")
                && failure.message.contains("store_set_json")
        }),
        "{failures:?}"
    );

    // 命令：get/keys 返回 -3 → reply missing；del 返回 -3 → reply "store missing"。
    let outcome = host
        .execute_command("!!show", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["missing".to_owned()], "{outcome:?}");
    let outcome = host
        .execute_command("!!del", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec!["store missing".to_owned()],
        "{outcome:?}"
    );
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("storage.write")
                && failure.message.contains("store_delete")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("storage.read")
                && failure.message.contains("store_keys")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
