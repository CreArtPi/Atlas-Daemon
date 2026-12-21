#![cfg(feature = "wasm-runtime")]
//! P14 批次测试：玩家处置（`player_action` → 服务端命令入队；`player.manage`）。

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
        .join(format!("atlas-p14-{tag}-{}", std::process::id()));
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

const WAT: &str = r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (import "atlas" "player_action"
    (func $player_action (param i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "kick")
  (data (i32.const 12) "kick player")
  (data (i32.const 24) "bad")
  (data (i32.const 32) "bad action")
  (data (i32.const 40) "kick")
  (data (i32.const 48) "Alice")
  (data (i32.const 56) "too fast")
  (data (i32.const 68) "queued")
  (data (i32.const 76) "denied")
  (data (i32.const 84) "invalid")
  (data (i32.const 92) "Alice;op")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 11
    i32.const 0
    call $register
    drop
    i32.const 0
    i32.const 2
    i32.const 24
    i32.const 3
    i32.const 32
    i32.const 10
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i64.const 0
    call $handle_len
    i32.const 5
    i32.eq
    if
      ;; !!bad：非法玩家名 → -2
      i32.const 40
      i32.const 4
      i32.const 92
      i32.const 8
      i32.const 0
      i32.const 0
      call $player_action
      i32.const -2
      i32.eq
      if
        i32.const 84
        i32.const 7
        call $reply
        drop
      end
      i32.const 0
      return
    end
    i32.const 40
    i32.const 4
    i32.const 48
    i32.const 5
    i32.const 56
    i32.const 8
    call $player_action
    i32.const 0
    i32.eq
    if
      i32.const 68
      i32.const 6
      call $reply
      drop
    else
      i32.const 76
      i32.const 6
      call $reply
      drop
    end
    i32.const 0))"#;

#[test]
fn p14_player_action_queues_validated_server_command() {
    let dir = temp_dir("kick");
    write_plugin(
        &dir,
        "p14",
        &["command.register", "player.manage"],
        &wat::parse_str(WAT).unwrap(),
    );
    let mut host = make_host(&dir);
    let outcome = host.reload_all();
    assert!(
        outcome.ok,
        "outcome={outcome:?} failures={:?}",
        host.failures()
    );
    let outcome = host
        .execute_command("!!kick", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    let writes = host.take_server_writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].plugin_id, "p14");
    assert_eq!(writes[0].line, "/kick Alice too fast");
    // 非法玩家名（注入字符）：被拒绝，不产生写队列。
    let outcome = host
        .execute_command("!!bad", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["invalid".to_owned()], "{outcome:?}");
    assert!(host.take_server_writes().is_empty());
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p14_player_action_requires_permission() {
    let dir = temp_dir("noperm");
    write_plugin(
        &dir,
        "p14",
        &["command.register"],
        &wat::parse_str(WAT).unwrap(),
    );
    let mut host = make_host(&dir);
    let outcome = host.reload_all();
    assert!(
        outcome.ok,
        "outcome={outcome:?} failures={:?}",
        host.failures()
    );
    let outcome = host
        .execute_command("!!kick", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["denied".to_owned()], "{outcome:?}");
    assert!(host.take_server_writes().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("player.manage")
                && failure.message.contains("player_action")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
