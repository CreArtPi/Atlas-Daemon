#![cfg(feature = "wasm-runtime")]
//! P10 批次测试：插件间 RPC（`rpc_export`/`call_plugin`/`atlas_on_rpc`/`atlas.rpc_reply`）。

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
        .join(format!("atlas-p10-{tag}-{}", std::process::id()));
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

fn client_logs(host: &mut PluginHost) -> Vec<String> {
    host.take_logs()
        .into_iter()
        .filter(|log| log.plugin_id == "client")
        .map(|log| log.message)
        .collect()
}

fn write_calc_and_client(dir: &PathBuf, calc_permissions: &[&str], client_permissions: &[&str]) {
    write_plugin(
        dir,
        "calc",
        calc_permissions,
        &wasm(include_str!("fixtures/p10_calc.wat")),
    );
    write_plugin(
        dir,
        "client",
        client_permissions,
        &wasm(include_str!("fixtures/p10_client.wat")),
    );
}

#[test]
fn p10_rpc_call_reply_and_delivery() {
    let dir = temp_dir("rpc-ok");
    write_calc_and_client(
        &dir,
        &["rpc.export"],
        &["command.register", "rpc.call", "event.listen"],
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();

    let outcome = host
        .execute_command("!!rpc", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    let messages = host.service_rpc();
    assert!(messages.is_empty(), "{messages:?}");
    let logs = client_logs(&mut host);
    assert!(
        logs.iter().any(|line| line == "atlas.rpc_reply"),
        "{logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line
                .starts_with(r#"text:{"id":1,"from":"calc","ok":true,"payload":"ping"}"#)),
        "{logs:?}"
    );
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p10_rpc_missing_target_returns_error_reply() {
    let dir = temp_dir("rpc-missing");
    write_calc_and_client(
        &dir,
        &["rpc.export"],
        &["command.register", "rpc.call", "event.listen"],
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert!(host.unload("calc").ok);
    let _ = host.take_logs();

    let outcome = host
        .execute_command("!!rpc", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    let messages = host.service_rpc();
    assert!(
        messages
            .iter()
            .any(|line| line.contains("RPC 调用失败") && line.contains("calc")),
        "{messages:?}"
    );
    let logs = client_logs(&mut host);
    assert!(
        logs.iter()
            .any(|line| line.starts_with(r#"text:{"id":1,"from":"calc","ok":false,"error""#)),
        "{logs:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p10_rpc_requires_permissions() {
    // 调用方缺 rpc.call：不被调用；记 permission 违规。
    let dir = temp_dir("rpc-noperm");
    write_calc_and_client(&dir, &["rpc.export"], &["command.register", "event.listen"]);
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();
    let outcome = host
        .execute_command("!!rpc", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    assert!(host.service_rpc().is_empty());
    assert!(client_logs(&mut host).is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("rpc.call")
                && failure.message.contains("call_plugin")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);

    // 目标缺 rpc.export：导出被拒（permission 违规），调用得到错误回复。
    let dir = temp_dir("rpc-noexport");
    write_calc_and_client(&dir, &[], &["command.register", "rpc.call", "event.listen"]);
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();
    let outcome = host
        .execute_command("!!rpc", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    let messages = host.service_rpc();
    assert!(
        messages.iter().any(|line| line.contains("未导出 RPC 方法")),
        "{messages:?}"
    );
    let logs = client_logs(&mut host);
    assert!(
        logs.iter()
            .any(|line| line.starts_with(r#"text:{"id":1,"from":"calc","ok":false,"error""#)),
        "{logs:?}"
    );
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("rpc.export")
                && failure.message.contains("rpc_export")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
