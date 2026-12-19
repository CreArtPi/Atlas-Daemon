#![cfg(feature = "wasm-runtime")]
//! P19 批次测试：单插件数据目录磁盘配额（FR-CAP-03；`WasmRuntime::with_data_quota_bytes`）。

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
        .join(format!("atlas-p19-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn quota_wat() -> String {
    let big = "a".repeat(600);
    // WAT 字符串内的 JSON 引号需写成 \"（编码后字节数 = 502）。
    let value = format!("\\\"{}\\\"", "b".repeat(500));
    format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write" (func $file_write (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_delete" (func $file_delete (param i32 i32) (result i32)))
  (import "atlas" "store_set_json" (func $store_set_json (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "quota")
  (data (i32.const 16) "quota demo")
  (data (i32.const 32) "a.bin")
  (data (i32.const 40) "b.bin")
  (data (i32.const 48) "k")
  (data (i32.const 56) "w1-ok")
  (data (i32.const 64) "w1-fail")
  (data (i32.const 72) "w2-ok")
  (data (i32.const 80) "w2-fail")
  (data (i32.const 88) "b2-ok")
  (data (i32.const 96) "b2-fail")
  (data (i32.const 104) "store-fail")
  (data (i32.const 116) "store-ok")
  (data (i32.const 1024) "{big}")
  (data (i32.const 2048) "{value}")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 5
    i32.const 16
    i32.const 10
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    ;; 1) 写 a.bin 600 字节 → 成功
    i32.const 32
    i32.const 5
    i32.const 1024
    i32.const 600
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 56
      i32.const 5
      call $reply
      drop
    else
      i32.const 64
      i32.const 7
      call $reply
      drop
    end
    ;; 2) 写 b.bin 600 字节 → 总 1200 > 1024 → -5
    i32.const 40
    i32.const 5
    i32.const 1024
    i32.const 600
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 72
      i32.const 5
      call $reply
      drop
    else
      i32.const 80
      i32.const 7
      call $reply
      drop
    end
    ;; 3) 删除 a.bin → 释放；再写 b.bin 600 字节 → 成功
    i32.const 32
    i32.const 5
    call $file_delete
    drop
    i32.const 40
    i32.const 5
    i32.const 1024
    i32.const 600
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 88
      i32.const 5
      call $reply
      drop
    else
      i32.const 96
      i32.const 7
      call $reply
      drop
    end
    ;; 4) 写 KV 500 字节 → 600 + ~500 > 1024 → -5
    i32.const 48
    i32.const 1
    i32.const 2048
    i32.const 502
    call $store_set_json
    i32.const 0
    i32.eq
    if
      i32.const 116
      i32.const 8
      call $reply
      drop
    else
      i32.const 104
      i32.const 10
      call $reply
      drop
    end
    i32.const 0))"#,
        big = big,
        value = value
    )
}

#[test]
fn p19_data_dir_quota_enforced_on_file_and_store_writes() {
    let dir = temp_dir("quota");
    let plugin_dir = dir.join("plugins").join("p19");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("manifest.yml"),
        "id: p19\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [command.register, files.write, storage.write]\ndependencies: []\n",
    )
    .unwrap();
    fs::write(
        plugin_dir.join("plugin.wasm"),
        wat::parse_str(quota_wat()).unwrap(),
    )
    .unwrap();
    let runtime = WasmRuntime::new(WasmRuntimeConfig::default())
        .unwrap()
        .with_data_quota_bytes(Some(1024));
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(runtime))
        .with_data_dir(dir.join("data"))
        .with_config_dir(dir.join("config"));
    assert!(host.reload_all().ok, "{:?}", host.failures());
    let outcome = host
        .execute_command("!!quota", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec!["w1-ok", "w2-fail", "b2-ok", "store-fail"],
        "{outcome:?}"
    );
    // 实际落盘：仅 b.bin（600 字节），store.json 未写入。
    let data_dir = dir.join("data").join("p19");
    assert_eq!(
        fs::metadata(data_dir.join("files").join("b.bin"))
            .unwrap()
            .len(),
        600
    );
    assert!(!data_dir.join("files").join("a.bin").exists());
    assert!(!data_dir.join("store.json").exists());
    let _ = fs::remove_dir_all(&dir);
}
