#![cfg(feature = "wasm-runtime")]
//! P17 批次测试：manifest 沙箱配额声明（FR-PLG-15：只收紧、不得超过宿主上限；超限 trap 并记录）。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{Event, EventPayload};
use atlas_plugin::host::{PluginHost, PluginRuntime};
use atlas_plugin::manifest::PluginManifest;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p17-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_plugin(dir: &PathBuf, id: &str, permissions: &[&str], limits: &str, wasm_bytes: &[u8]) {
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
    if !limits.is_empty() {
        yaml.push_str("limits:\n");
        yaml.push_str(limits);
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

#[test]
fn p17_manifest_limits_lower_than_host_apply() {
    let yaml = r#"
id: limited
version: 1.0.0
entry: plugin.wasm
permissions: [command.register]
dependencies: []
limits:
  memory_bytes: 2097152
  fuel_per_call: 1000000
  epoch_deadline_ticks: 2
  max_wasm_stack_bytes: 131072
  max_handles: 8
  max_instances: 1
"#;
    let manifest = PluginManifest::from_yaml(yaml).expect("manifest");
    assert_eq!(manifest.limits.memory_bytes, Some(2 * 1024 * 1024));
    assert_eq!(manifest.limits.fuel_per_call, Some(1_000_000));
    assert_eq!(manifest.limits.epoch_deadline_ticks, Some(2));
    assert_eq!(manifest.limits.max_wasm_stack_bytes, Some(128 * 1024));
    assert_eq!(manifest.limits.max_handles, Some(8));
    assert_eq!(manifest.limits.max_instances, Some(1));
    // to_yaml 可被还原（含 limits）。
    let roundtrip = PluginManifest::from_yaml(&manifest.to_yaml()).expect("roundtrip");
    assert_eq!(roundtrip, manifest);

    let host = WasmRuntimeConfig::default();
    let mut runtime = WasmRuntime::new(host.clone()).unwrap();
    let bytes = wat::parse_str(include_str!("fixtures/p17_limits.wat")).unwrap();
    runtime
        .load(&manifest, &bytes)
        .expect("load with lower limits");
    let effective = runtime
        .effective_config("limited")
        .expect("effective config");
    assert_eq!(effective.memory_limit_bytes, 2 * 1024 * 1024);
    assert_eq!(effective.fuel_per_call, 1_000_000);
    assert_eq!(effective.epoch_deadline_ticks, 2);
    assert_eq!(effective.max_wasm_stack_bytes, 128 * 1024);
    assert_eq!(effective.max_handles, 8);
    // 宿主上限本身不变。
    assert_eq!(runtime.config(), &host);

    runtime.unload("limited").expect("unload");
    assert!(runtime.effective_config("limited").is_none());
}

#[test]
fn p17_manifest_limits_trap_and_record() {
    // 句柄配额：manifest 声明 max_handles=2，命令回调需要 3 个 → 拒绝并记录失败。
    let dir = temp_dir("handles");
    write_plugin(
        &dir,
        "limited",
        &["command.register"],
        "  max_handles: 2\n",
        &wat::parse_str(include_str!("fixtures/p17_limits.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok, "{:?}", host.failures());
    let outcome = host
        .execute_command("!!ping", "", 4, "console")
        .expect("known");
    assert!(!outcome.ok, "{outcome:?}");
    let failures = host.failures().to_vec();
    assert!(
        failures
            .iter()
            .any(|failure| failure.message.contains("句柄配额不足")),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);

    // CPU/fuel 配额：死循环事件回调在 fuel 降低后被 trap 并记录（事件失败）。
    let dir = temp_dir("fuel");
    write_plugin(
        &dir,
        "looper",
        &["event.listen"],
        "  fuel_per_call: 200000\n",
        &wat::parse_str(include_str!("fixtures/p17_loop.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok, "{:?}", host.failures());
    let event = Event::new("mcdr.general_info", EventPayload::None);
    let dispatch_failures = host.dispatch_event(&event);
    assert!(
        !dispatch_failures.is_empty(),
        "loop should trap under low fuel"
    );
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| failure.stage == "event"),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p17_manifest_limits_exceeding_host_or_invalid_rejected() {
    // 超过宿主上限：拒绝加载并记录 manifest 失败。
    let dir = temp_dir("exceed");
    write_plugin(
        &dir,
        "too_big",
        &["command.register"],
        "  memory_bytes: 67108865\n",
        &wat::parse_str(include_str!("fixtures/p17_limits.wat")).unwrap(),
    );
    write_plugin(
        &dir,
        "too_many",
        &["command.register"],
        "  max_instances: 2\n",
        &wat::parse_str(include_str!("fixtures/p17_limits.wat")).unwrap(),
    );
    let mut host = make_host(&dir);
    let outcome = host.reload_all();
    assert!(!outcome.ok, "{outcome:?}");
    let failures = host.failures().to_vec();
    assert!(
        failures
            .iter()
            .any(|failure| failure.message.contains("超过宿主上限")),
        "{failures:?}"
    );
    assert!(host.loaded_ids().is_empty());
    let _ = fs::remove_dir_all(&dir);

    // manifest 校验：未知 limits 字段 / 0 / 非整数。
    let base = "id: bad\nversion: 1.0.0\nentry: plugin.wasm\n";
    let unknown = format!("{base}limits:\n  cpu_seconds: 1\n");
    let error = PluginManifest::from_yaml(&unknown).unwrap_err().to_string();
    assert!(error.contains("未知的 limits 字段"), "{error}");
    let zero = format!("{base}limits:\n  fuel_per_call: 0\n");
    let error = PluginManifest::from_yaml(&zero).unwrap_err().to_string();
    assert!(error.contains("正整数"), "{error}");
    let text = format!("{base}limits:\n  max_handles: abc\n");
    let error = PluginManifest::from_yaml(&text).unwrap_err().to_string();
    assert!(error.contains("正整数"), "{error}");
}
