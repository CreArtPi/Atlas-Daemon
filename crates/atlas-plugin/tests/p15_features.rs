#![cfg(feature = "wasm-runtime")]
//! P15 批次测试：CBOR 结构化自定义事件（`cbor_from_json`/`cbor_to_json`/`emit_event_cbor`/`EventPayload::Cbor`）。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{Event, EventPayload};
use atlas_plugin::host::PluginHost;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p15-{tag}-{}", std::process::id()));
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
fn p15_cbor_custom_event_roundtrip_and_fields() {
    let dir = temp_dir("cbor");
    write_plugin(
        &dir,
        "cbor_emit",
        &["command.register", "event.listen"],
        &wat::parse_str(include_str!("fixtures/p15_cbor.wat")).unwrap(),
    );
    write_plugin(
        &dir,
        "reader",
        &["event.listen"],
        &wat::parse_str(include_str!("fixtures/p15_reader.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();

    let outcome = host
        .execute_command("!!cbor", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["cbor-ok".to_owned()], "{outcome:?}");
    let emitted = host.take_emitted_events();
    assert_eq!(emitted.len(), 1, "{emitted:?}");
    assert_eq!(emitted[0].name, "demo:cbor");
    // `{"a":1}` 的规范 CBOR：a1 61 61 01。
    assert_eq!(emitted[0].cbor, Some(vec![0xa1, 0x61, 0x61, 0x01]));

    let event = Event::new(
        "demo:cbor",
        EventPayload::Cbor(vec![0xa1, 0x61, 0x61, 0x01]),
    );
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    let logs: Vec<String> = host
        .take_logs()
        .into_iter()
        .filter(|log| log.plugin_id == "reader")
        .map(|log| log.message)
        .collect();
    assert!(logs.contains(&"cbor".to_owned()), "{logs:?}");
    assert!(logs.contains(&"a1616101".to_owned()), "{logs:?}");
    assert!(logs.contains(&"4".to_owned()), "{logs:?}");
    assert!(logs.contains(&"event-time-ok".to_owned()), "{logs:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p15_emit_event_cbor_requires_permission() {
    let dir = temp_dir("cbor-noperm");
    write_plugin(
        &dir,
        "cbor_emit",
        &["command.register"],
        &wat::parse_str(include_str!("fixtures/p15_cbor.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!cbor", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec!["emit-fail".to_owned()],
        "{outcome:?}"
    );
    assert!(host.take_emitted_events().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("event.listen")
                && failure.message.contains("emit_event_cbor")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
