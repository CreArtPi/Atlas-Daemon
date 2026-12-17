#![cfg(feature = "wasm-runtime")]
//! P12 批次测试：沙箱外文件（`file_*_external`；`files.external`；`file_allowed_roots`）。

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
        .join(format!("atlas-p12-{tag}-{}", std::process::id()));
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

fn make_host(dir: &PathBuf, roots: Vec<PathBuf>) -> PluginHost {
    PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"))
    .with_file_allowed_roots(roots)
}

fn slash(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// 生成 `!!ext`：写/读/列/删 根目录下 `written.txt`。
fn external_command_wat(root: &str) -> String {
    let written = format!("{root}/written.txt");
    format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write_external" (func $write (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_read_external" (func $read (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_list_external" (func $list (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_delete_external" (func $delete (param i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ext")
  (data (i32.const 12) "ext demo")
  (data (i32.const 100) "{written}")
  (data (i32.const 400) "hello-ext")
  (data (i32.const 500) "{root}")
  (data (i32.const 800) "write-ok")
  (data (i32.const 820) "write-fail")
  (data (i32.const 840) "read-fail")
  (data (i32.const 860) "list-fail")
  (data (i32.const 880) "deleted")
  (data (i32.const 900) "delete-fail")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 8
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    i32.const 100
    i32.const {written_len}
    i32.const 400
    i32.const 9
    call $write
    i32.const 0
    i32.eq
    if
      i32.const 800
      i32.const 8
      call $reply
      drop
    else
      i32.const 820
      i32.const 10
      call $reply
      drop
    end
    i32.const 100
    i32.const {written_len}
    i32.const 4096
    i32.const 256
    call $read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 4096
      local.get $len
      call $reply
      drop
    else
      i32.const 840
      i32.const 9
      call $reply
      drop
    end
    i32.const 500
    i32.const {root_len}
    i32.const 8192
    i32.const 512
    call $list
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 8192
      local.get $len
      call $reply
      drop
    else
      i32.const 860
      i32.const 9
      call $reply
      drop
    end
    i32.const 100
    i32.const {written_len}
    call $delete
    i32.const 0
    i32.eq
    if
      i32.const 880
      i32.const 7
      call $reply
      drop
    else
      i32.const 900
      i32.const 11
      call $reply
      drop
    end
    i32.const 0))"#,
        written = written,
        written_len = written.len(),
        root = root,
        root_len = root.len(),
    )
}

#[test]
fn p12_external_files_read_write_list_delete() {
    let dir = temp_dir("external");
    let root = dir.join("allowed");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("pre.txt"), "pre").unwrap();
    let root_display = slash(&fs::canonicalize(&root).unwrap());
    write_plugin(
        &dir,
        "p12ext",
        &["command.register", "files.external"],
        &wat::parse_str(external_command_wat(&root_display)).unwrap(),
    );
    let mut host = make_host(&dir, vec![root.clone()]);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!ext", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    let messages = &outcome.messages;
    assert_eq!(messages[0], "write-ok", "{messages:?}");
    assert_eq!(messages[1], "hello-ext", "{messages:?}");
    assert!(
        messages[2].contains(r#""name":"pre.txt""#)
            && messages[2].contains(r#""name":"written.txt""#),
        "{messages:?}"
    );
    assert_eq!(messages[3], "deleted", "{messages:?}");
    assert!(!root.join("written.txt").exists());
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p12_external_files_enforce_roots_and_permission() {
    // 有权限但路径逃逸/越界 → -2 / -5；未授权路径不会被写。
    let dir = temp_dir("external-deny");
    let root = dir.join("allowed");
    let outside = dir.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "secret").unwrap();
    let escape = slash(&fs::canonicalize(&root).unwrap()) + "/../outside/escape.txt";
    let outside_file = slash(&fs::canonicalize(&outside).unwrap().join("secret.txt"));
    let wat = format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write_external" (func $write (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_read_external" (func $read (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "bad")
  (data (i32.const 12) "bad demo")
  (data (i32.const 40) "{escape}")
  (data (i32.const 160) "x")
  (data (i32.const 200) "{outside}")
  (data (i32.const 400) "escape-ok")
  (data (i32.const 420) "outside-denied")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 9
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 40
    i32.const {escape_len}
    i32.const 160
    i32.const 1
    call $write
    i32.const -2
    i32.eq
    if
      i32.const 400
      i32.const 9
      call $reply
      drop
    end
    i32.const 200
    i32.const {outside_len}
    i32.const 1024
    i32.const 64
    call $read
    i32.const -5
    i32.eq
    if
      i32.const 420
      i32.const 14
      call $reply
      drop
    end
    i32.const 0))"#,
        escape = escape,
        escape_len = escape.len(),
        outside = outside_file,
        outside_len = outside_file.len(),
    );
    write_plugin(
        &dir,
        "p12bad",
        &["command.register", "files.external"],
        &wat::parse_str(&wat).unwrap(),
    );
    let mut host = make_host(&dir, vec![root.clone()]);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!bad", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec!["escape-ok".to_owned(), "outside-denied".to_owned()],
        "{outcome:?}"
    );
    assert!(!outside.join("escape.txt").exists());
    let _ = fs::remove_dir_all(&dir);

    // 缺 files.external：调用 -3 并记 permission 违规。
    let dir = temp_dir("external-noperm");
    let root = dir.join("allowed");
    fs::create_dir_all(&root).unwrap();
    let root_display = slash(&fs::canonicalize(&root).unwrap());
    write_plugin(
        &dir,
        "p12ext",
        &["command.register"],
        &wat::parse_str(external_command_wat(&root_display)).unwrap(),
    );
    let mut host = make_host(&dir, vec![root.clone()]);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!ext", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages[0], "write-fail", "{outcome:?}");
    assert!(!root.join("written.txt").exists());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("files.external")
                && failure.message.contains("file_write_external")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
