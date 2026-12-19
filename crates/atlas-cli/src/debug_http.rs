//! FR-XS-14：节点调试口（仅回环地址的本地 HTTP 接口；默认关闭；显式配置 + Bearer token 鉴权）。
//!
//! 边界（与需求一致）：
//! - 默认关闭；启用需 `debug_http_enabled: true` 且配置非空 `debug_http_token`；
//! - 只允许绑定回环地址（`127.0.0.0/8` 或 `::1`）；非回环绑定在启动前拒绝；
//! - 每个请求都要求 `Authorization: Bearer <token>` 或 `X-Atlas-Token: <token>`；
//! - 仅提供只读排障端点：`GET /health`、`GET /status`、`GET /plugins`、`GET /failures`；
//!   不提供任何浏览器管理界面（无 HTML、无 CORS），不提供写操作；
//! - 连接超时 2s、请求头上限 16 KiB；响应 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use atlas_core::config::Config;

use crate::storage::{config_bool, unix_now};

/// 调试口配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugHttpOptions {
    pub bind: SocketAddr,
    pub token: String,
}

/// 调试口可见的节点快照（由主循环更新；不含 token/凭据）。
#[derive(Debug, Clone, Default)]
pub struct DebugState {
    pub started_at_unix: u64,
    pub node_pid: u32,
    pub version: String,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub players_online: usize,
    pub plugins_loaded: usize,
    pub plugins_installed: usize,
    pub loaded_plugins: Vec<String>,
    pub failures: Vec<DebugFailure>,
    pub last_tick_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugFailure {
    pub plugin_id: String,
    pub stage: String,
    pub message: String,
}

pub type SharedDebugState = Arc<Mutex<DebugState>>;

/// 从节点配置解析调试口选项：
/// - `debug_http_enabled`（默认 false）；
/// - `debug_http_bind`（默认 `127.0.0.1:18765`；必须是回环地址）；
/// - `debug_http_token`（启用时必填，非空；也可用 `debug_http_token_file` 指向只读 token 文件）。
pub fn options_from_config(config: &Config) -> Result<Option<DebugHttpOptions>, String> {
    if !config_bool(config, "debug_http_enabled", false)? {
        return Ok(None);
    }
    let bind_text = config
        .get("debug_http_bind")
        .and_then(|value| match value {
            atlas_core::config::ConfigValue::Str(text) => Some(text.trim().to_owned()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "127.0.0.1:18765".to_owned());
    let bind: SocketAddr = bind_text
        .parse()
        .map_err(|_| format!("debug_http_bind 无效：`{bind_text}`（例：127.0.0.1:18765）"))?;
    if !bind.ip().is_loopback() {
        return Err(format!(
            "调试口必须绑定回环地址（收到 {}；不允许对外监听）",
            bind.ip()
        ));
    }
    let token = match config.get("debug_http_token") {
        Some(atlas_core::config::ConfigValue::Str(text)) if !text.trim().is_empty() => {
            text.trim().to_owned()
        }
        _ => {
            let token_file = match config.get("debug_http_token_file") {
                Some(atlas_core::config::ConfigValue::Str(text)) if !text.trim().is_empty() => {
                    Some(text.trim().to_owned())
                }
                _ => None,
            };
            match token_file {
                Some(path) => std::fs::read_to_string(&path)
                    .map_err(|error| format!("读取 debug_http_token_file `{path}` 失败：{error}"))?
                    .trim()
                    .to_owned(),
                None => String::new(),
            }
        }
    };
    if token.is_empty() {
        return Err(
            "启用调试口必须显式配置鉴权 token（debug_http_token 或 debug_http_token_file）"
                .to_owned(),
        );
    }
    Ok(Some(DebugHttpOptions { bind, token }))
}

/// 调试口服务句柄（Drop 时停止线程）。
pub struct DebugHttpHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl DebugHttpHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for DebugHttpHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 启动调试口；返回 `None` 表示未启用。
pub fn start_from_config(
    config: &Config,
    state: SharedDebugState,
) -> Result<Option<DebugHttpHandle>, String> {
    match options_from_config(config)? {
        None => Ok(None),
        Some(options) => start(&options, state).map(Some),
    }
}

/// 启动调试口服务线程（仅回环）。
pub fn start(
    options: &DebugHttpOptions,
    state: SharedDebugState,
) -> Result<DebugHttpHandle, String> {
    if !options.bind.ip().is_loopback() {
        return Err(format!(
            "调试口必须绑定回环地址（收到 {}）",
            options.bind.ip()
        ));
    }
    let listener = TcpListener::bind(options.bind)
        .map_err(|error| format!("绑定调试口 {} 失败：{error}", options.bind))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("设置调试口非阻塞失败：{error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("读取调试口地址失败：{error}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let token = options.token.clone();
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let token = token.clone();
                    let state = Arc::clone(&state);
                    // 单连接短处理；避免慢客户端阻塞主循环（调试口独立线程，顺序处理已足够）。
                    let _ = handle_connection(stream, peer, &token, &state);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(DebugHttpHandle {
        addr,
        stop,
        join: Some(join),
    })
}

fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    token: &str,
    state: &SharedDebugState,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if !peer.ip().is_loopback() {
        return write_response(&mut stream, 403, "Forbidden", r#"{"error":"forbidden"}"#);
    }
    // 读取请求头（上限 16 KiB；只读，不读 body）。
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 16 * 1024 {
            break;
        }
    }
    if buffer.len() > 16 * 1024 {
        return write_response(
            &mut stream,
            431,
            "Request Header Fields Too Large",
            r#"{"error":"headers_too_large"}"#,
        );
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return write_response(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad_request"}"#,
        );
    }
    // 鉴权：Authorization: Bearer <token> 或 X-Atlas-Token: <token>。
    let mut authorized = false;
    let mut header_count = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > 64 {
            return write_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                r#"{"error":"too_many_headers"}"#,
            );
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "authorization" {
            if let Some(bearer) = value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
            {
                if constant_time_eq(bearer.trim().as_bytes(), token.as_bytes()) {
                    authorized = true;
                }
            }
        } else if name == "x-atlas-token" && constant_time_eq(value.as_bytes(), token.as_bytes()) {
            authorized = true;
        }
    }
    if !authorized {
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            r#"{"error":"unauthorized"}"#.len(),
            r#"{"error":"unauthorized"}"#
        );
        stream.write_all(response.as_bytes())?;
        let _ = stream.flush();
        return Ok(());
    }
    if method != "GET" {
        return write_response(
            &mut stream,
            405,
            "Method Not Allowed",
            r#"{"error":"method_not_allowed"}"#,
        );
    }
    let snapshot = state.lock().map(|guard| guard.clone()).unwrap_or_default();
    match path {
        "/health" => {
            let uptime = unix_now().saturating_sub(snapshot.started_at_unix);
            let body = format!(
                r#"{{"status":"ok","version":{},"pid":{},"uptime_seconds":{uptime}}}"#,
                json_string(&snapshot.version),
                snapshot.node_pid
            );
            write_response(&mut stream, 200, "OK", &body)
        }
        "/status" => {
            let uptime = unix_now().saturating_sub(snapshot.started_at_unix);
            let server_pid = snapshot
                .server_pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "null".to_owned());
            let body = format!(
                r#"{{"node":{{"pid":{},"version":{},"uptime_seconds":{uptime}}},"server":{{"running":{},"pid":{}}},"players":{{"online":{}}},"plugins":{{"loaded":{},"installed":{}}},"failures":{}}}"#,
                snapshot.node_pid,
                json_string(&snapshot.version),
                snapshot.server_running,
                server_pid,
                snapshot.players_online,
                snapshot.plugins_loaded,
                snapshot.plugins_installed,
                snapshot.failures.len()
            );
            write_response(&mut stream, 200, "OK", &body)
        }
        "/plugins" => {
            let loaded: Vec<String> = snapshot
                .loaded_plugins
                .iter()
                .map(|id| json_string(id))
                .collect();
            let body = format!(
                r#"{{"loaded":[{}],"loaded_count":{},"installed_count":{}}}"#,
                loaded.join(","),
                snapshot.plugins_loaded,
                snapshot.plugins_installed
            );
            write_response(&mut stream, 200, "OK", &body)
        }
        "/failures" => {
            let failures: Vec<String> = snapshot
                .failures
                .iter()
                .map(|failure| {
                    format!(
                        r#"{{"plugin_id":{},"stage":{},"message":{}}}"#,
                        json_string(&failure.plugin_id),
                        json_string(&failure.stage),
                        json_string(&failure.message)
                    )
                })
                .collect();
            let body = format!(r#"{{"failures":[{}]}}"#, failures.join(","));
            write_response(&mut stream, 200, "OK", &body)
        }
        _ => write_response(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#),
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    let _ = stream.flush();
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::PathBuf;

    fn request(addr: SocketAddr, method: &str, path: &str, token: Option<&str>) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request =
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    #[test]
    fn options_require_loopback_explicit_enable_and_token() {
        let disabled = Config::parse("handler: vanilla\n").unwrap();
        assert_eq!(options_from_config(&disabled).unwrap(), None);
        // 启用但缺 token → 错误。
        let no_token = Config::parse("debug_http_enabled: true\n").unwrap();
        assert!(options_from_config(&no_token)
            .unwrap_err()
            .contains("token"));
        // 非回环绑定 → 错误。
        let non_loopback = Config::parse(
            "debug_http_enabled: true\ndebug_http_token: secret\ndebug_http_bind: 0.0.0.0:18765\n",
        )
        .unwrap();
        assert!(options_from_config(&non_loopback)
            .unwrap_err()
            .contains("回环"));
        // 合法配置（回环 + token）→ 选项。
        let valid = Config::parse(
            "debug_http_enabled: true\ndebug_http_token: secret\ndebug_http_bind: 127.0.0.1:0\n",
        )
        .unwrap();
        let options = options_from_config(&valid).unwrap().expect("enabled");
        assert!(options.bind.ip().is_loopback());
        assert_eq!(options.token, "secret");
        // token 文件形式。
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-debug-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("token.txt");
        std::fs::write(&token_file, "file-token\n").unwrap();
        let from_file = Config::parse(&format!(
            "debug_http_enabled: true\ndebug_http_token_file: {}\n",
            token_file.display()
        ))
        .unwrap();
        assert_eq!(
            options_from_config(&from_file).unwrap().unwrap().token,
            "file-token"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_requires_auth_and_serves_read_only_endpoints() {
        use std::sync::Mutex as StdMutex;
        let state: SharedDebugState = Arc::new(StdMutex::new(DebugState {
            started_at_unix: unix_now(),
            node_pid: 4242,
            version: "0.1.0-alpha.1".to_owned(),
            server_running: true,
            server_pid: Some(9001),
            players_online: 2,
            plugins_loaded: 1,
            plugins_installed: 2,
            loaded_plugins: vec!["demo".to_owned()],
            failures: vec![DebugFailure {
                plugin_id: "bad".to_owned(),
                stage: "load".to_owned(),
                message: "boom".to_owned(),
            }],
            last_tick_ms: 1,
        }));
        let options = DebugHttpOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            token: "s3cret".to_owned(),
        };
        let handle = start(&options, state).expect("start");
        let addr = handle.addr();
        assert!(addr.ip().is_loopback());

        // 无 token → 401；错误 token → 401。
        let (status, body) = request(addr, "GET", "/health", None);
        assert_eq!(status, 401, "{body}");
        assert!(body.contains("unauthorized"), "{body}");
        let (status, _) = request(addr, "GET", "/health", Some("wrong"));
        assert_eq!(status, 401);

        // 正确 token → 200 与 JSON 字段。
        let (status, body) = request(addr, "GET", "/health", Some("s3cret"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"status\":\"ok\""), "{body}");
        assert!(body.contains("\"pid\":4242"), "{body}");
        let (status, body) = request(addr, "GET", "/status", Some("s3cret"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"running\":true"), "{body}");
        assert!(body.contains("\"pid\":9001"), "{body}");
        assert!(body.contains("\"online\":2"), "{body}");
        assert!(body.contains("\"loaded\":1"), "{body}");
        let (status, body) = request(addr, "GET", "/plugins", Some("s3cret"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"demo\""), "{body}");
        let (status, body) = request(addr, "GET", "/failures", Some("s3cret"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"plugin_id\":\"bad\""), "{body}");
        assert!(body.contains("\"stage\":\"load\""), "{body}");
        // 未知路径 → 404；非 GET → 405；X-Atlas-Token 也可鉴权。
        let (status, _) = request(addr, "GET", "/nope", Some("s3cret"));
        assert_eq!(status, 404);
        let (status, _) = request(addr, "POST", "/status", Some("s3cret"));
        assert_eq!(status, 405);
        // 直接 TcpStream 发 X-Atlas-Token。
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nX-Atlas-Token: s3cret\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        drop(handle);
    }
}
