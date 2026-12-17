#![cfg(feature = "wasm-runtime")]
//! P16 批次测试：系统信息（`atlas.sysinfo`；`sysinfo` 0.31；`system.read`）。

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
        .join(format!("atlas-p16-{tag}-{}", std::process::id()));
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
fn p16_sysinfo_returns_host_system_json() {
    let dir = temp_dir("ok");
    write_plugin(
        &dir,
        "p16",
        &["command.register", "system.read"],
        &wat::parse_str(include_str!("fixtures/p16_sysinfo.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!sysinfo", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    let json = outcome.messages.first().cloned().unwrap_or_default();
    assert!(json.starts_with('{'), "{json}");
    for key in [
        "\"host\":",
        "\"hostname\":",
        "\"cpu\":",
        "\"cores\":",
        "\"global_usage_percent\":",
        "\"memory\":",
        "\"total_bytes\":",
        "\"available_bytes\":",
        "\"swap_total_bytes\":",
        "\"uptime_seconds\":",
        "\"load_average\":",
        "\"processes\":",
        "\"node\":",
        "\"pid\":",
        "\"arch\":",
    ] {
        assert!(json.contains(key), "missing {key}: {json}");
    }
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p16_sysinfo_requires_permission() {
    let dir = temp_dir("noperm");
    write_plugin(
        &dir,
        "p16",
        &["command.register"],
        &wat::parse_str(include_str!("fixtures/p16_sysinfo.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!sysinfo", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["err".to_owned()], "{outcome:?}");
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("system.read")
                && failure.message.contains("sysinfo")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
