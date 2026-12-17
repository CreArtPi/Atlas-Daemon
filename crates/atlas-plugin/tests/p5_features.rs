#![cfg(feature = "wasm-runtime")]
//! P5 ABI 批次测试：玩家信息（`player_info`；UUID 来自快照/usercache）。

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use atlas_plugin::host::{PluginHost, RuntimeSnapshot};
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
        .join(format!("atlas-p5-{tag}-{}", std::process::id()));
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
}

#[test]
fn p5_player_info_uses_runtime_snapshot() {
    let dir = temp_dir("player");
    write_plugin(
        &dir,
        "p5player",
        &["command.register"],
        &wasm(include_str!("fixtures/p5_player.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert!(host.failures().is_empty(), "{:?}", host.failures());

    // 默认快照：无人在线、无 UUID。
    let outcome = host
        .execute_command("!!who", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![r#"{"name":"Alice","uuid":null,"online":false}"#.to_owned()],
        "{outcome:?}"
    );

    // 注入快照：在线列表（大小写不敏感）与 usercache UUID（小写键）。
    let mut player_uuids = BTreeMap::new();
    player_uuids.insert(
        "alice".to_owned(),
        "11111111-2222-3333-4444-555555555555".to_owned(),
    );
    host.set_runtime_snapshot(&RuntimeSnapshot {
        server_running: true,
        server_pid: Some(4242),
        online_players: vec!["alice".to_owned(), "Bob".to_owned()],
        player_uuids,
    });
    let outcome = host
        .execute_command("!!who", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"name":"Alice","uuid":"11111111-2222-3333-4444-555555555555","online":true}"#
                .to_owned()
        ],
        "{outcome:?}"
    );
    // Ghost：不在线、无 UUID。
    let outcome = host
        .execute_command("!!ghost", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![r#"{"name":"Ghost","uuid":null,"online":false}"#.to_owned()],
        "{outcome:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
