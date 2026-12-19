#![cfg(feature = "wasm-runtime")]
//! P22 批次测试：FR-OPS-06 指标导出的插件侧数据（回调耗时、trap 计数）。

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
        .join(format!("atlas-p22-{tag}-{}", std::process::id()));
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
fn p22_plugin_runtime_stats_include_callback_timing_and_counts() {
    let dir = temp_dir("stats");
    // 命令回调：50 万次循环后回复 ok；事件回调：1 万次循环；用于让累计耗时 > 0。
    let wat = r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ping")
  (data (i32.const 12) "ping")
  (data (i32.const 32) "ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 4
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (local $i i32)
    (loop $l
      local.get $i
      i32.const 1
      i32.add
      local.set $i
      local.get $i
      i32.const 10000
      i32.lt_s
      br_if $l)
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $i i32)
    (loop $l
      local.get $i
      i32.const 1
      i32.add
      local.set $i
      local.get $i
      i32.const 500000
      i32.lt_s
      br_if $l)
    i32.const 32
    i32.const 2
    call $reply
    drop
    i32.const 0))"#;
    write_plugin(
        &dir,
        "stats",
        &["command.register", "event.listen"],
        &wat::parse_str(wat).unwrap(),
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"));
    assert!(host.reload_all().ok, "{:?}", host.failures());
    let initial = host.runtime_stats();
    assert_eq!(initial.loads, 1);
    assert_eq!(initial.traps, 0);

    let outcome = host
        .execute_command("!!ping", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["ok".to_owned()], "{outcome:?}");
    let event =
        atlas_core::event::Event::new("mcdr.general_info", atlas_core::event::EventPayload::None);
    let _ = host.dispatch_event(&event);

    let stats = host.runtime_stats();
    assert_eq!(stats.commands_ok, 1, "{stats:?}");
    // 加载/重载阶段的生命周期事件也会进入事件回调，故只断言至少 1 次。
    assert!(stats.events_ok >= 1, "{stats:?}");
    assert!(stats.command_time_us > 0, "{stats:?}");
    assert!(stats.event_time_us > 0, "{stats:?}");
    assert_eq!(stats.traps, 0);
    let _ = fs::remove_dir_all(&dir);
}
