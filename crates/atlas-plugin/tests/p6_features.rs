#![cfg(feature = "wasm-runtime")]
//! P6 批次测试：权限变更事件（`atlas.permission_changed`）。
//! 宿主在权限快照变化时排队载荷（含变更玩家与默认等级标记），控制循环经事件总线派发。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{events, Event, EventPayload};
use atlas_core::permission::{PermissionFile, PermissionLevel};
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
        .join(format!("atlas-p6-{tag}-{}", std::process::id()));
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

#[test]
fn p6_permission_change_queues_event_and_observer_receives_it() {
    let dir = temp_dir("perm-event");
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    let initial = PermissionFile::default();
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"))
    .with_permissions(initial.clone());
    assert!(host.reload_all().ok);
    // 初始快照不产生权限变更事件。
    assert!(host.take_permission_events().is_empty());
    let _ = host.take_logs();

    // 变更：Alice → admin、Bob → helper；按变更玩家生成一条事件载荷。
    let mut changed = initial.clone();
    changed.set_level("Alice", PermissionLevel::Admin);
    changed.set_level("Bob", PermissionLevel::Helper);
    host.set_permissions(&changed);
    let payloads = host.take_permission_events();
    assert_eq!(payloads.len(), 1, "{payloads:?}");
    assert_eq!(
        payloads[0],
        r#"{"default_level":"user","default_changed":false,"players":[{"name":"Alice","level":"admin"},{"name":"Bob","level":"helper"}]}"#
    );
    assert!(host.take_permission_events().is_empty());

    // 相同权限再次同步：不产生新事件。
    host.set_permissions(&changed);
    assert!(host.take_permission_events().is_empty());

    // 事件经总线（此处直接 dispatch）送达观察者；`text:<payload>` 字段可用。
    host.dispatch_event(&Event::new(
        events::PERMISSION_CHANGED,
        EventPayload::Text(payloads[0].clone()),
    ));
    let logs = host.take_logs();
    let observed: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect();
    assert!(
        observed.contains(&"atlas.permission_changed"),
        "{observed:?}"
    );
    // event_logger 的载荷缓冲为 64 字节，长 JSON 会被截断；校验前缀即可（完整载荷由 `[event]` 打印）。
    assert!(
        observed.iter().any(|message| message.starts_with("text:{")
            && message.contains("\"default_level\":\"user\"")
            && message.contains("\"players\"")),
        "{observed:?}"
    );
    assert!(observed.contains(&"event-time-ok"), "{observed:?}");

    // 默认等级变化：default_changed=true，players 只列生效等级变化的玩家（此处为空）。
    let mut default_changed = changed.clone();
    default_changed.default_level = PermissionLevel::Admin;
    host.set_permissions(&default_changed);
    let payloads = host.take_permission_events();
    assert_eq!(
        payloads,
        vec![r#"{"default_level":"admin","default_changed":true,"players":[]}"#.to_owned()]
    );
    let _ = fs::remove_dir_all(&dir);
}
