#![cfg(feature = "wasm-runtime")]
//! P13 批次测试：库插件（仅 RPC 导出，无事件/命令）加载、依赖加载与热重载。

use std::fs;
use std::path::PathBuf;

use atlas_plugin::host::PluginHost;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p13-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_plugin(
    dir: &PathBuf,
    id: &str,
    permissions: &[&str],
    dependencies: &[&str],
    wasm_bytes: &[u8],
) {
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
    if dependencies.is_empty() {
        yaml.push_str("dependencies: []\n");
    } else {
        yaml.push_str("dependencies:\n");
        for dependency in dependencies {
            yaml.push_str(&format!("  - {dependency}\n"));
        }
    }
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

fn call_echo(host: &mut PluginHost) -> Vec<String> {
    let outcome = host
        .execute_command("!!rpc", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    let _ = host.service_rpc();
    host.take_logs()
        .into_iter()
        .filter(|log| log.plugin_id == "client")
        .map(|log| log.message)
        .collect()
}

#[test]
fn p13_library_plugin_loads_and_serves_rpc_with_dependency() {
    let dir = temp_dir("lib");
    write_plugin(
        &dir,
        "lib",
        &["rpc.export"],
        &[],
        &wat::parse_str(include_str!("fixtures/p13_lib.wat")).unwrap(),
    );
    write_plugin(
        &dir,
        "client",
        &["command.register", "rpc.call", "event.listen"],
        &["lib@^1.0.0"],
        &wat::parse_str(include_str!("fixtures/p13_client.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok, "{:?}", host.failures());
    assert_eq!(host.loaded_ids(), vec!["lib", "client"]);
    let logs = call_echo(&mut host);
    assert!(
        logs.iter()
            .any(|line| line
                .starts_with(r#"text:{"id":1,"from":"lib","ok":true,"payload":"lib-v1"}"#)),
        "{logs:?}"
    );
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p13_library_plugin_hot_reload_updates_rpc() {
    let dir = temp_dir("lib-hot");
    write_plugin(
        &dir,
        "lib",
        &["rpc.export"],
        &[],
        &wat::parse_str(include_str!("fixtures/p13_lib.wat")).unwrap(),
    );
    write_plugin(
        &dir,
        "client",
        &["command.register", "rpc.call", "event.listen"],
        &["lib@^1.0.0"],
        &wat::parse_str(include_str!("fixtures/p13_client.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let logs = call_echo(&mut host);
    assert!(
        logs.iter()
            .any(|line| line.contains("\"payload\":\"lib-v1\"")),
        "{logs:?}"
    );
    let _ = host.take_logs();

    // 更新库插件文件并热重载（仅变更文件被重载；RPC 方法重新导出）。
    fs::write(
        dir.join("plugins").join("lib").join("plugin.wasm"),
        wat::parse_str(include_str!("fixtures/p13_lib_v2.wat")).unwrap(),
    )
    .unwrap();
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    let loaded = host.loaded_ids();
    assert!(
        loaded.contains(&"lib") && loaded.contains(&"client"),
        "{loaded:?}"
    );
    let logs = call_echo(&mut host);
    assert!(
        logs.iter()
            .any(|line| line.contains("\"payload\":\"lib-v2\"")),
        "{logs:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
