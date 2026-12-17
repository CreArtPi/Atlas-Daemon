#![cfg(feature = "wasm-runtime")]
//! P9 批次测试：HTTP 客户端 API（`http_request`；仅明文 `http://`；主机允许列表）。

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

use atlas_plugin::host::PluginHost;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p9-{tag}-{}", std::process::id()));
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

fn make_host(dir: &PathBuf, allowed: Vec<String>) -> PluginHost {
    PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"))
    .with_http_allowed_hosts(allowed)
}

/// 生成 `!!get` 命令插件：GET 指定 URL，把响应 JSON 或 `err` 回复。
fn http_command_wat(url: &str) -> String {
    format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "http_request"
    (func $http (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "get")
  (data (i32.const 12) "get url")
  (data (i32.const 40) "GET")
  (data (i32.const 48) "{url}")
  (data (i32.const 512) "err")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 7
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    i32.const 40
    i32.const 3
    i32.const 48
    i32.const {url_len}
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 1024
    i32.const 262144
    call $http
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 1024
      local.get $len
      call $reply
      drop
    else
      i32.const 512
      i32.const 3
      call $reply
      drop
    end
    i32.const 0))"#,
        url = url,
        url_len = url.len(),
    )
}

/// 启动一次性本地 HTTP 服务端：返回 `(base_url, join_handle, captured_request)`。
fn spawn_one_shot_server(body: &'static str) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.flush().unwrap();
        String::from_utf8_lossy(&request).into_owned()
    });
    (format!("http://127.0.0.1:{}/hello", address.port()), handle)
}

#[test]
fn p9_http_get_returns_status_headers_and_body() {
    let dir = temp_dir("http-get");
    let (url, server) = spawn_one_shot_server("hello-http");
    write_plugin(
        &dir,
        "p9http",
        &["command.register", "http.request"],
        &wat::parse_str(http_command_wat(&url)).unwrap(),
    );
    let mut host = make_host(&dir, vec!["127.0.0.1".to_owned()]);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!get", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    let response = outcome.messages.first().cloned().unwrap_or_default();
    assert!(response.contains(r#""status":200"#), "{response}");
    assert!(
        response.contains(r#""content-type":"text/plain""#),
        "{response}"
    );
    assert!(response.contains(r#""body":"hello-http""#), "{response}");
    let request = server.join().unwrap();
    assert!(request.starts_with("GET /hello HTTP/1.1\r\n"), "{request}");
    assert!(request.contains("Host: 127.0.0.1:"), "{request}");
    assert!(request.contains("Connection: close"), "{request}");
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p9_http_requires_permission_and_allowlist() {
    let dir = temp_dir("http-deny");
    // 无 http.request 权限：调用返回 -3 并记 permission 违规。
    write_plugin(
        &dir,
        "p9http",
        &["command.register"],
        &wat::parse_str(http_command_wat("http://127.0.0.1:9/hello")).unwrap(),
    );
    let mut host = make_host(&dir, vec!["127.0.0.1".to_owned()]);
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!get", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["err".to_owned()], "{outcome:?}");
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("http.request")
                && failure.message.contains("http_request")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);

    // 有权限但允许列表为空：返回 -5（不连接），无额外失败记录。
    let dir = temp_dir("http-allowlist");
    write_plugin(
        &dir,
        "p9http",
        &["command.register", "http.request"],
        &wat::parse_str(http_command_wat("http://127.0.0.1:9/hello")).unwrap(),
    );
    let mut host = make_host(&dir, Vec::new());
    assert!(host.reload_all().ok);
    let outcome = host
        .execute_command("!!get", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["err".to_owned()], "{outcome:?}");
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    let _ = fs::remove_dir_all(&dir);
}
