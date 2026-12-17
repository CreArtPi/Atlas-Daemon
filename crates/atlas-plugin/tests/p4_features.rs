#![cfg(feature = "wasm-runtime")]
//! P4 ABI 批次测试：插件沙箱文件 API（`file_write`/`file_read`/`file_list`/`file_delete`）。

use std::fs;
use std::path::PathBuf;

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
        .join(format!("atlas-p4-{tag}-{}", std::process::id()));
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
    .with_data_dir(dir.join("data"))
}

#[test]
fn p4_sandbox_files_write_read_list_delete() {
    let dir = temp_dir("files");
    write_plugin(
        &dir,
        "p4files",
        &["command.register", "files.read", "files.write"],
        &wasm(include_str!("fixtures/p4_files.wat")),
    );
    let root = dir.join("data").join("p4files").join("files");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("pre.txt"), "preseeded").unwrap();

    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert!(host.failures().is_empty(), "{:?}", host.failures());

    let outcome = host
        .execute_command("!!files", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            "write-ok".to_owned(),
            "hello file".to_owned(),
            r#"[{"name":"a.txt","type":"file","size":10}]"#.to_owned(),
            "deleted".to_owned(),
            r#"[{"name":"notes","type":"dir","size":0},{"name":"pre.txt","type":"file","size":9}]"#
                .to_owned(),
        ],
        "{outcome:?}"
    );
    // 文件确实落在沙箱根下：notes 目录保留、a.txt 已删除、pre.txt 不动。
    assert!(root.join("notes").is_dir());
    assert!(!root.join("notes").join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("pre.txt")).unwrap(),
        "preseeded"
    );
    // 数据目录之外没有误写文件。
    assert!(!dir.join("data").join("escape.txt").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p4_sandbox_files_paths_are_validated() {
    let dir = temp_dir("files-bad");
    write_plugin(
        &dir,
        "p4bad",
        &["command.register", "files.read", "files.write"],
        &wasm(include_str!("fixtures/p4_files_bad.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!bad", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            "traversal1".to_owned(),
            "traversal2".to_owned(),
            "absolute".to_owned(),
            "list-traversal".to_owned(),
            "empty-path".to_owned(),
        ],
        "{outcome:?}"
    );
    assert!(!dir.join("data").join("escape.txt").exists());
    assert!(!dir.join("data").join("p4bad").join("escape.txt").exists());
    assert!(!dir
        .join("data")
        .join("p4bad")
        .join("files")
        .join("abs.txt")
        .exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p4_sandbox_files_missing_permissions_denied() {
    let dir = temp_dir("files-noperm");
    write_plugin(
        &dir,
        "p4files",
        &["command.register"],
        &wasm(include_str!("fixtures/p4_files.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!files", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![
            "write-fail".to_owned(),
            "read-fail".to_owned(),
            "list-fail".to_owned(),
            "delete-fail".to_owned(),
        ],
        "{outcome:?}"
    );
    assert!(!dir.join("data").join("p4files").join("files").exists());
    let failures = host.failures().to_vec();
    for api in ["file_write", "file_read", "file_list", "file_delete"] {
        assert!(
            failures
                .iter()
                .any(|failure| failure.stage == "permission" && failure.message.contains(api)),
            "api={api} failures={failures:?}"
        );
    }
    assert!(failures.iter().any(|failure| {
        failure.stage == "permission" && failure.message.contains("files.read")
    }));
    assert!(failures.iter().any(|failure| {
        failure.stage == "permission" && failure.message.contains("files.write")
    }));
    let _ = fs::remove_dir_all(&dir);
}
