#![cfg(feature = "wasm-runtime")]
//! P11 批次测试：后台异步 HTTP（`http_request_async` → `atlas.http_response`）。

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use atlas_plugin::host::PluginHost;
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-p11-{tag}-{}", std::process::id()));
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

/// 生成 `!!go` 插件：后台 GET 指定 URL，并在事件回调记录事件名/载荷（前 64 字节）。
fn async_command_wat(url: &str) -> String {
    format!(
        r#"(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "http_request_async"
    (func $http (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "go")
  (data (i32.const 12) "go async")
  (data (i32.const 40) "GET")
  (data (i32.const 48) "{url}")
  (data (i32.const 512) "queued")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 2
    i32.const 12
    i32.const 8
    i32.const 0
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 40
    i32.const 3
    i32.const 48
    i32.const {url_len}
    i32.const 0
    i32.const 0
    i32.const 0
    i32.const 0
    call $http
    drop
    i32.const 512
    i32.const 6
    call $reply
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (local $len i32)
    i64.const 0
    i32.const 0
    i32.const 256
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 256
      local.get $len
      call $log
      drop
    end
    i64.const 1
    i32.const 0
    i32.const 320
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 320
      local.get $len
      call $log
      drop
    end
    i32.const 0))"#,
        url = url,
        url_len = url.len(),
    )
}

fn spawn_delayed_server(body: &'static str, delay_ms: u64) -> (String, thread::JoinHandle<()>) {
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
        thread::sleep(Duration::from_millis(delay_ms));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.flush().unwrap();
    });
    (format!("http://127.0.0.1:{}/async", address.port()), handle)
}

#[test]
fn p11_async_http_delivers_response_event() {
    let dir = temp_dir("async-ok");
    let (url, server) = spawn_delayed_server("async-ok", 150);
    write_plugin(
        &dir,
        "client",
        &["command.register", "http.request", "event.listen"],
        &wat::parse_str(async_command_wat(&url)).unwrap(),
    );
    let mut host = make_host(&dir, vec!["127.0.0.1".to_owned()]);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();

    let outcome = host
        .execute_command("!!go", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    // 任务刚入队：立即轮询不应有结果；等待后台线程完成后再次轮询即投递。
    assert!(host.service_background().is_empty());
    assert!(host.take_logs().is_empty());
    thread::sleep(Duration::from_millis(400));
    assert!(host.service_background().is_empty());
    let logs: Vec<String> = host
        .take_logs()
        .into_iter()
        .filter(|log| log.plugin_id == "client")
        .map(|log| log.message)
        .collect();
    assert!(
        logs.iter().any(|line| line == "atlas.http_response"),
        "{logs:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.starts_with(r#"text:{"id":1,"ok":true,"response":{"status":200"#)),
        "{logs:?}"
    );
    server.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p11_async_http_requires_permission() {
    let dir = temp_dir("async-noperm");
    write_plugin(
        &dir,
        "client",
        &["command.register", "event.listen"],
        &wat::parse_str(async_command_wat("http://127.0.0.1:9/async")).unwrap(),
    );
    let mut host = make_host(&dir, vec!["127.0.0.1".to_owned()]);
    assert!(host.reload_all().ok);
    let _ = host.take_logs();
    let outcome = host
        .execute_command("!!go", "", 4, "console")
        .expect("known");
    assert_eq!(outcome.messages, vec!["queued".to_owned()], "{outcome:?}");
    assert!(host.service_background().is_empty());
    assert!(host.take_logs().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("http.request")
                && failure.message.contains("http_request_async")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
