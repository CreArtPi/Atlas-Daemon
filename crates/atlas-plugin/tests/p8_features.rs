#![cfg(feature = "wasm-runtime")]
//! P8 批次测试：事件修改（`event_set_payload` / `event_set_info_message`）与全局取消（`event_cancel`）。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{events, Event, EventPayload, Info};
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
        .join(format!("atlas-p8-{tag}-{}", std::process::id()));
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

fn observed(logs: &[atlas_plugin::host::PluginLogLine]) -> Vec<&str> {
    logs.iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect()
}

fn info_event(message: &str) -> Event {
    Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server(message)),
    )
}

#[test]
fn p8_event_set_info_message_is_visible_to_later_plugins() {
    let dir = temp_dir("modify-info");
    write_plugin(
        &dir,
        "a_patch",
        &["event.listen"],
        &wasm(include_str!("fixtures/p8_modify.wat")),
    );
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();

    let event = info_event("original");
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    // 等待：先执行 patch 修改 message，再执行 obs 看到修改后的 Info。
    let logs = host.take_logs();
    let seen = observed(&logs);
    assert!(seen.contains(&"info:patched-from-plugin"), "{seen:?}");
    // 共享 Event 的生效载荷已修改；原始载荷保留。
    match event.effective_payload() {
        EventPayload::Info(info) => {
            assert_eq!(info.message, "patched-from-plugin");
            assert_eq!(info.source, atlas_core::event::InfoSource::Server);
        }
        other => panic!("unexpected payload: {other:?}"),
    }
    assert_eq!(event.payload, EventPayload::Info(Info::server("original")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p8_event_set_payload_replaces_payload_for_later_plugins() {
    let dir = temp_dir("replace-payload");
    write_plugin(
        &dir,
        "a_rewrite",
        &["event.listen"],
        &wasm(include_str!("fixtures/p8_payload.wat")),
    );
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();

    let event = info_event("original");
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        event.effective_payload(),
        EventPayload::Text("rewritten".to_owned())
    );
    let logs = host.take_logs();
    let seen = observed(&logs);
    assert!(seen.contains(&"text:rewritten"), "{seen:?}");
    assert!(!seen.contains(&"info:original"), "{seen:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p8_event_cancel_is_global_and_skips_later_plugins() {
    let dir = temp_dir("global-cancel");
    write_plugin(
        &dir,
        "a_cancel",
        &["event.listen"],
        &wasm(include_str!("fixtures/p8_cancel.wat")),
    );
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();
    let _ = host.take_cancelled_events();

    // canceller 订阅 general_info 并全局取消 → obs 收不到该事件；事件被标记取消。
    let event = info_event("cancelled");
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(event.is_cancelled());
    let logs = host.take_logs();
    let seen = observed(&logs);
    assert!(!seen.contains(&"info:cancelled"), "{seen:?}");
    assert_eq!(
        host.take_cancelled_events(),
        vec![("a_cancel".to_owned(), "mcdr.general_info".to_owned())]
    );

    // 其他事件不受影响：obs 仍收到（canceller 只订阅了 general_info）。
    let other = Event::new(events::USER_INFO, EventPayload::Info(Info::user("!!atlas")));
    let failures = host.dispatch_event(&other);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(!other.is_cancelled());
    let logs = host.take_logs();
    assert!(
        observed(&logs).contains(&"info:!!atlas"),
        "{:?}",
        observed(&logs)
    );
    let _ = fs::remove_dir_all(&dir);
}
