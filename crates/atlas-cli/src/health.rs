//! FR-OPS-07：健康与就绪探针（供容器编排使用；独立端口、默认关闭、仅回环绑定）。
//!
//! - `GET /healthz`：存活探针（进程存活即可，200；不依赖服务端/插件状态）；
//! - `GET /readyz`：就绪探针（节点主循环已启动且未进入退出流程 → 200；否则 503）；
//!   200 响应含 `server_running`/`server_pid`/`plugins_loaded`/`plugins_installed` 便于编排侧判断；
//! - 独立端口（默认 `127.0.0.1:18767`；与调试口 FR-XS-14、指标 FR-OPS-06 分开），**只允许回环地址**；
//! - 无鉴权（回环本地探针；不暴露敏感数据）；无 CORS/HTML/写操作；`Cache-Control: no-store`；
//!   仅 `GET`；其他路径 404；非 GET 405。
//!
//! 配置：`health_enabled`（默认 false；显式开启）、`health_bind`（默认 `127.0.0.1:18767`，必须回环）。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use atlas_core::config::Config;

use crate::storage::{config_bool, unix_now};

/// 探针配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthOptions {
    pub bind: SocketAddr,
}

/// 探针可见状态（主循环维护；不卸载/不依赖服务端）。
#[derive(Debug, Clone, Default)]
pub struct HealthState {
    pub started_at_unix: u64,
    pub ready: bool,
    pub shutdown: bool,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub plugins_loaded: usize,
    pub plugins_installed: usize,
}

pub type SharedHealthState = Arc<Mutex<HealthState>>;

/// 解析配置：`health_enabled`（默认 false）、`health_bind`（默认 `127.0.0.1:18767`，必须回环）。
pub fn options_from_config(config: &Config) -> Result<Option<HealthOptions>, String> {
    if !config_bool(config, "health_enabled", false)? {
        return Ok(None);
    }
    let bind_text = config
        .get("health_bind")
        .and_then(|value| match value {
            atlas_core::config::ConfigValue::Str(text) => Some(text.trim().to_owned()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "127.0.0.1:18767".to_owned());
    let bind: SocketAddr = bind_text
        .parse()
        .map_err(|_| format!("health_bind 无效：`{bind_text}`（例：127.0.0.1:18767）"))?;
    if !bind.ip().is_loopback() {
        return Err(format!(
            "健康探针必须绑定回环地址（收到 {}；不允许对外监听）",
            bind.ip()
        ));
    }
    Ok(Some(HealthOptions { bind }))
}

/// 探针服务句柄（Drop 时停止线程）。
pub struct HealthHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl HealthHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for HealthHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 启动探针；返回 `None` 表示未启用。
pub fn start_from_config(
    config: &Config,
    state: SharedHealthState,
) -> Result<Option<HealthHandle>, String> {
    match options_from_config(config)? {
        None => Ok(None),
        Some(options) => start(&options, state).map(Some),
    }
}

/// 启动健康/就绪探针 HTTP 线程（仅回环）。
pub fn start(options: &HealthOptions, state: SharedHealthState) -> Result<HealthHandle, String> {
    if !options.bind.ip().is_loopback() {
        return Err(format!(
            "健康探针必须绑定回环地址（收到 {}）",
            options.bind.ip()
        ));
    }
    let listener = TcpListener::bind(options.bind)
        .map_err(|error| format!("绑定健康探针 {} 失败：{error}", options.bind))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("设置健康探针非阻塞失败：{error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("读取健康探针地址失败：{error}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let state = Arc::clone(&state);
                    let _ = handle_connection(stream, peer, &state);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(HealthHandle {
        addr,
        stop,
        join: Some(join),
    })
}

fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: &SharedHealthState,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if !peer.ip().is_loopback() {
        return write_json(&mut stream, 403, "Forbidden", r#"{"error":"forbidden"}"#);
    }
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 8 * 1024 {
            break;
        }
    }
    if buffer.len() > 8 * 1024 {
        return write_json(
            &mut stream,
            431,
            "Request Header Fields Too Large",
            r#"{"error":"headers_too_large"}"#,
        );
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut parts = text.split("\r\n").next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return write_json(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad_request"}"#,
        );
    }
    if method != "GET" {
        return write_json(
            &mut stream,
            405,
            "Method Not Allowed",
            r#"{"error":"method_not_allowed"}"#,
        );
    }
    let snapshot = state.lock().map(|guard| guard.clone()).unwrap_or_default();
    let uptime = unix_now().saturating_sub(snapshot.started_at_unix);
    match path {
        "/healthz" => {
            let body = format!(
                r#"{{"status":"ok","pid":{},"uptime_seconds":{uptime}}}"#,
                std::process::id()
            );
            write_json(&mut stream, 200, "OK", &body)
        }
        "/readyz" => {
            if snapshot.ready && !snapshot.shutdown {
                let server_pid = snapshot
                    .server_pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "null".to_owned());
                let body = format!(
                    r#"{{"status":"ready","server_running":{},"server_pid":{},"plugins_loaded":{},"plugins_installed":{}}}"#,
                    snapshot.server_running,
                    server_pid,
                    snapshot.plugins_loaded,
                    snapshot.plugins_installed
                );
                write_json(&mut stream, 200, "OK", &body)
            } else {
                let body = format!(
                    r#"{{"status":"not_ready","ready":{},"shutdown":{}}}"#,
                    snapshot.ready, snapshot.shutdown
                );
                write_json(&mut stream, 503, "Service Unavailable", &body)
            }
        }
        _ => write_json(&mut stream, 404, "Not Found", r#"{"error":"not_found"}"#),
    }
}

fn write_json(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn request(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        let text = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(text.as_bytes()).unwrap();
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
    fn options_defaults_and_loopback_enforced() {
        let disabled = Config::parse("handler: vanilla\n").unwrap();
        assert_eq!(options_from_config(&disabled).unwrap(), None);
        let enabled = Config::parse("health_enabled: true\n").unwrap();
        let options = options_from_config(&enabled).unwrap().expect("enabled");
        assert!(options.bind.ip().is_loopback());
        assert_eq!(options.bind.port(), 18767);
        let exposed = Config::parse("health_enabled: true\nhealth_bind: 0.0.0.0:18767\n").unwrap();
        assert!(options_from_config(&exposed).unwrap_err().contains("回环"));
    }

    #[test]
    fn liveness_readiness_and_method_handling() {
        let state: SharedHealthState = Arc::new(Mutex::new(HealthState {
            started_at_unix: unix_now(),
            ready: false,
            shutdown: false,
            server_running: false,
            server_pid: None,
            plugins_loaded: 0,
            plugins_installed: 0,
        }));
        let handle = start(
            &HealthOptions {
                bind: "127.0.0.1:0".parse().unwrap(),
            },
            Arc::clone(&state),
        )
        .expect("start");
        let addr = handle.addr();
        assert!(addr.ip().is_loopback());

        // 未就绪：/healthz 仍 200；/readyz 503。
        let (status, body) = request(addr, "GET", "/healthz");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"status\":\"ok\""), "{body}");
        let (status, body) = request(addr, "GET", "/readyz");
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("\"status\":\"not_ready\""), "{body}");

        // 就绪：/readyz 200 且包含服务端/插件状态。
        {
            let mut guard = state.lock().unwrap();
            guard.ready = true;
            guard.server_running = true;
            guard.server_pid = Some(4242);
            guard.plugins_loaded = 2;
            guard.plugins_installed = 3;
        }
        let (status, body) = request(addr, "GET", "/readyz");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"status\":\"ready\""), "{body}");
        assert!(body.contains("\"server_running\":true"), "{body}");
        assert!(body.contains("\"server_pid\":4242"), "{body}");
        assert!(body.contains("\"plugins_loaded\":2"), "{body}");

        // 退出流程：/readyz 503；/healthz 仍 200（进程存活）。
        state.lock().unwrap().shutdown = true;
        let (status, _) = request(addr, "GET", "/readyz");
        assert_eq!(status, 503);
        let (status, _) = request(addr, "GET", "/healthz");
        assert_eq!(status, 200);

        // 非 GET → 405；未知路径 → 404。
        let (status, _) = request(addr, "POST", "/healthz");
        assert_eq!(status, 405);
        let (status, _) = request(addr, "GET", "/nope");
        assert_eq!(status, 404);
        drop(handle);
    }
}
