#![cfg(feature = "wasm-runtime")]
//! P3 ABI 批次测试：自定义事件注册/派发（`register_event`/`emit_event`）。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{Event, EventPayload};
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
        .join(format!("atlas-p3-{tag}-{}", std::process::id()));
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
fn p3_custom_event_register_emit_and_dispatch() {
    let dir = temp_dir("events");
    write_plugin(
        &dir,
        "emitter",
        &["command.register", "event.listen"],
        &wasm(include_str!("fixtures/p3_events.wat")),
    );
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert!(host.failures().is_empty(), "{:?}", host.failures());

    // 命令：注册已成功（on_load）；emit 入队。
    let outcome = host
        .execute_command("!!go", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.messages, vec!["emitted".to_owned()]);
    let emitted = host.take_emitted_events();
    assert_eq!(emitted.len(), 1, "{emitted:?}");
    assert_eq!(emitted[0].plugin_id, "emitter");
    assert_eq!(emitted[0].name, "demo:hello");
    assert_eq!(emitted[0].payload, "hi");
    assert!(host.take_emitted_events().is_empty());
    assert!(host.failures().is_empty(), "{:?}", host.failures());

    // 事件送达观察者（宿主 dispatch；总线/打印由 CLI 集成验证）。
    host.dispatch_event(&Event::new(
        "demo:hello",
        EventPayload::Text("hi".to_owned()),
    ));
    let logs = host.take_logs();
    let observed: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect();
    assert!(observed.contains(&"demo:hello"), "{observed:?}");
    assert!(observed.contains(&"text:hi"), "{observed:?}");
    assert!(observed.contains(&"event-time-ok"), "{observed:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p3_custom_event_invalid_names_and_unregistered_emit_rejected() {
    let dir = temp_dir("events-bad");
    write_plugin(
        &dir,
        "bad",
        &["event.listen"],
        &wasm(include_str!("fixtures/p3_events_bad.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert!(host.take_emitted_events().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "event"
                && failure.message.contains("mcdr.general_info")
                && failure.message.contains("内置")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "event"
                && failure.message.contains("atlas.foo")
                && failure.message.contains("保留前缀")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "event"
                && failure.message.contains("demo:missing")
                && failure.message.contains("未注册")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p3_custom_event_missing_permission_denied() {
    let dir = temp_dir("events-noperm");
    write_plugin(
        &dir,
        "emitter",
        &["command.register"],
        &wasm(include_str!("fixtures/p3_events.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!go", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["emitted".to_owned()]);
    assert!(host.take_emitted_events().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("event.listen")
                && failure.message.contains("register_event")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("event.listen")
                && failure.message.contains("emit_event")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
