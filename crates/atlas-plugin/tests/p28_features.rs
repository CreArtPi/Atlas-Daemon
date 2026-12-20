#![cfg(feature = "wasm-runtime")]
//! P28 批次测试：原生插件 API 版本化与弃用流程（FR-EVO-05）。

use std::fs;
use std::path::PathBuf;

use atlas_plugin::host::PluginHost;
use atlas_plugin::manifest::{
    check_plugin_api_version, PluginManifest, PLUGIN_API_MAJOR, PLUGIN_API_MINOR,
    PLUGIN_API_VERSION,
};
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p28-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_plugin(dir: &PathBuf, id: &str, api_version: Option<&str>, wasm_bytes: &[u8]) {
    let plugin_dir = dir.join("plugins").join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    let mut yaml = format!(
        "id: {id}\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [command.register]\ndependencies: []\n"
    );
    if let Some(version) = api_version {
        yaml.push_str(&format!("api_version: \"{version}\"\n"));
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

const LEGACY_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "legacy")
  (data (i32.const 16) "legacy demo")
  (data (i32.const 32) "ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 6
    i32.const 16
    i32.const 11
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 2
    call $reply
    drop
    i32.const 0))"#;

#[test]
fn p28_api_version_manifest_and_host_compatibility() {
    // 常量与 manifest 往返。
    assert_eq!(
        PLUGIN_API_VERSION,
        format!("{PLUGIN_API_MAJOR}.{PLUGIN_API_MINOR}")
    );
    let parsed = PluginManifest::from_yaml(
        "id: api_ok\nversion: 1.0.0\nentry: plugin.wasm\npermissions: []\ndependencies: []\napi_version: \"1.0\"\n",
    )
    .expect("manifest");
    assert_eq!(parsed.api_version.as_deref(), Some("1.0"));
    assert!(check_plugin_api_version(&parsed).is_ok());
    let roundtrip = PluginManifest::from_yaml(&parsed.to_yaml()).expect("roundtrip");
    assert_eq!(roundtrip, parsed);
    // 缺失 api_version：按 1.0 兼容（旧插件无需改 manifest）。
    let legacy = PluginManifest::from_yaml(
        "id: legacy\nversion: 1.0.0\nentry: plugin.wasm\npermissions: []\ndependencies: []\n",
    )
    .expect("legacy manifest");
    assert_eq!(legacy.api_version, None);
    assert!(check_plugin_api_version(&legacy).is_ok());
    // 非法格式在 manifest 校验阶段拒绝。
    assert!(PluginManifest::from_yaml(
        "id: bad\nversion: 1.0.0\nentry: plugin.wasm\napi_version: \"1\"\n"
    )
    .is_err());
    assert!(PluginManifest::from_yaml(
        "id: bad\nversion: 1.0.0\nentry: plugin.wasm\napi_version: \"x.y\"\n"
    )
    .is_err());

    // 未来主版本/次版本 → 宿主拒绝加载并记录 load 失败。
    let dir = temp_dir("compat");
    let wat = wat::parse_str(LEGACY_WAT).unwrap();
    write_plugin(&dir, "future_major", Some("2.0"), &wat);
    write_plugin(&dir, "future_minor", Some("1.1"), &wat);
    write_plugin(&dir, "ok_plugin", Some("1.0"), &wat);
    let mut host = make_host(&dir);
    let outcome = host.reload_all();
    assert!(!outcome.ok, "{outcome:?}");
    let failures = host.failures().to_vec();
    assert!(
        failures
            .iter()
            .any(|failure| failure.plugin_id == "future_major"
                && failure.message.contains("主版本不兼容")),
        "{failures:?}"
    );
    assert!(
        failures
            .iter()
            .any(|failure| failure.plugin_id == "future_minor"
                && failure.message.contains("高于当前宿主")),
        "{failures:?}"
    );
    assert!(
        host.loaded_ids().contains(&"ok_plugin"),
        "{:?}",
        host.loaded_ids()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p28_deprecated_abi_warns_but_still_loads() {
    let dir = temp_dir("deprecated");
    write_plugin(&dir, "legacy", None, &wat::parse_str(LEGACY_WAT).unwrap());
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok, "{:?}", host.failures());
    // 旧 ABI 仍可加载并正常工作。
    assert!(host.loaded_ids().contains(&"legacy"));
    let outcome = host
        .execute_command("!!legacy", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["ok".to_owned()], "{outcome:?}");
    // 但会记录弃用告警（日志级别 warn）。
    let logs = host.take_logs();
    let warning = logs
        .iter()
        .find(|log| log.plugin_id == "legacy" && log.message.contains("已弃用"))
        .expect("deprecation warning");
    assert_eq!(warning.level, 1, "{warning:?}");
    assert!(
        warning.message.contains("atlas.register_command"),
        "{warning:?}"
    );
    assert!(warning.message.contains("2.0"), "{warning:?}");
    let _ = fs::remove_dir_all(&dir);
}
