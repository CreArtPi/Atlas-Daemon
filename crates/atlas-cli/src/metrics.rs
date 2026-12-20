//! FR-OPS-06：指标导出（Prometheus 文本格式；默认关闭；显式配置；可绑定回环）。
//!
//! 覆盖清单：队列深度、事件分发延迟分位、插件回调耗时、日志解析吞吐、跨服连接状态、重连次数与
//! trap 次数；另含节点/服务端/插件/日志基础量。指标只读，独立于 FR-XS-16 的日志上报
//! （不经 `log.entry@v1`、不写日志上报队列）。
//!
//! 安全：默认关闭；`metrics_bind` 默认 `127.0.0.1:18766`；非回环绑定必须配置 `metrics_token`
//! （否则启动失败）；配置 token 后所有请求需 `Authorization: Bearer <token>` 或 `X-Atlas-Token`；
//! 无 CORS/HTML/写操作；仅 `GET /metrics`。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use atlas_core::config::Config;
use atlas_core::event::EventLatencySummary;
use atlas_plugin::host::RuntimeStats;

use crate::link::LinkMetrics;
use crate::storage::{config_bool, unix_now};

/// 指标导出配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricsOptions {
    pub bind: SocketAddr,
    pub token: Option<String>,
}

/// 指标快照（主循环更新；不含 token/凭据）。
#[derive(Debug, Clone, Default)]
pub struct MetricsState {
    pub started_at_unix: u64,
    pub node_pid: u32,
    pub version: String,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub players_online: usize,
    pub plugins_loaded: usize,
    pub plugins_installed: usize,
    pub plugin_failures: usize,
    pub plugin_stats: RuntimeStats,
    pub event_latency: EventLatencySummary,
    pub log_lines_total: u64,
    pub log_bytes_total: u64,
    pub log_lines_per_second: f64,
    pub log_bytes_per_second: f64,
    pub queue_log_report: usize,
    pub link: LinkMetrics,
    /// 自治模式（FR-XS-23）：模块不可达超过阈值后为 true。
    pub autonomy_mode: bool,
    /// 模块不可达累计秒数（online/无链路为 0）。
    pub autonomy_offline_seconds: u64,
}

pub type SharedMetricsState = Arc<Mutex<MetricsState>>;

/// 解析配置：`metrics_enabled`（默认 false）、`metrics_bind`（默认 `127.0.0.1:18766`）、
/// `metrics_token` / `metrics_token_file`（可选；非回环绑定时必填）。
pub fn options_from_config(config: &Config) -> Result<Option<MetricsOptions>, String> {
    if !config_bool(config, "metrics_enabled", false)? {
        return Ok(None);
    }
    let bind_text = config
        .get("metrics_bind")
        .and_then(|value| match value {
            atlas_core::config::ConfigValue::Str(text) => Some(text.trim().to_owned()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "127.0.0.1:18766".to_owned());
    let bind: SocketAddr = bind_text
        .parse()
        .map_err(|_| format!("metrics_bind 无效：`{bind_text}`（例：127.0.0.1:18766）"))?;
    let mut token = match config.get("metrics_token") {
        Some(atlas_core::config::ConfigValue::Str(text)) if !text.trim().is_empty() => {
            Some(text.trim().to_owned())
        }
        _ => None,
    };
    if token.is_none() {
        if let Some(atlas_core::config::ConfigValue::Str(path)) = config.get("metrics_token_file") {
            let path = path.trim();
            if !path.is_empty() {
                token = Some(
                    std::fs::read_to_string(path)
                        .map_err(|error| format!("读取 metrics_token_file `{path}` 失败：{error}"))?
                        .trim()
                        .to_owned(),
                );
                if token.as_deref() == Some("") {
                    token = None;
                }
            }
        }
    }
    if !bind.ip().is_loopback() && token.is_none() {
        return Err(format!(
            "指标导出绑定非回环地址 {} 时必须配置 metrics_token/metrics_token_file（避免裸奔）",
            bind.ip()
        ));
    }
    Ok(Some(MetricsOptions { bind, token }))
}

/// 指标服务句柄（Drop 时停止线程）。
pub struct MetricsHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MetricsHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for MetricsHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 启动指标导出；返回 `None` 表示未启用。
pub fn start_from_config(
    config: &Config,
    state: SharedMetricsState,
) -> Result<Option<MetricsHandle>, String> {
    match options_from_config(config)? {
        None => Ok(None),
        Some(options) => start(&options, state).map(Some),
    }
}

/// 启动指标 HTTP 服务线程。
pub fn start(options: &MetricsOptions, state: SharedMetricsState) -> Result<MetricsHandle, String> {
    if !options.bind.ip().is_loopback() && options.token.is_none() {
        return Err("指标导出绑定非回环地址时必须配置 token".to_owned());
    }
    let listener = TcpListener::bind(options.bind)
        .map_err(|error| format!("绑定指标导出 {} 失败：{error}", options.bind))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("设置指标导出非阻塞失败：{error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("读取指标导出地址失败：{error}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let token = options.token.clone();
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let token = token.clone();
                    let state = Arc::clone(&state);
                    let _ = handle_connection(stream, peer, token.as_deref(), &state);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(MetricsHandle {
        addr,
        stop,
        join: Some(join),
    })
}

fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    token: Option<&str>,
    state: &SharedMetricsState,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if !peer.ip().is_loopback() && token.is_none() {
        return write_text(&mut stream, 403, "Forbidden", "forbidden\n");
    }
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
        return write_text(
            &mut stream,
            431,
            "Request Header Fields Too Large",
            "headers too large\n",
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
        return write_text(&mut stream, 400, "Bad Request", "bad request\n");
    }
    if let Some(expected) = token {
        let mut authorized = false;
        for line in lines {
            if line.is_empty() {
                break;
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
                    if constant_time_eq(bearer.trim().as_bytes(), expected.as_bytes()) {
                        authorized = true;
                    }
                }
            } else if name == "x-atlas-token"
                && constant_time_eq(value.as_bytes(), expected.as_bytes())
            {
                authorized = true;
            }
        }
        if !authorized {
            return write_text(&mut stream, 401, "Unauthorized", "unauthorized\n");
        }
    }
    if method != "GET" {
        return write_text(
            &mut stream,
            405,
            "Method Not Allowed",
            "method not allowed\n",
        );
    }
    if path != "/metrics" {
        return write_text(&mut stream, 404, "Not Found", "not found\n");
    }
    let snapshot = state.lock().map(|guard| guard.clone()).unwrap_or_default();
    let body = render_prometheus(&snapshot);
    write_text(&mut stream, 200, "OK", &body)
}

fn write_text(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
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

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// 渲染 Prometheus 文本格式（FR-OPS-06 指标清单）。
pub fn render_prometheus(state: &MetricsState) -> String {
    let mut out = String::new();
    let uptime = unix_now().saturating_sub(state.started_at_unix);
    let mut metric = |name: &str, help: &str, kind: &str, value: String| {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{value}\n"
        ));
    };
    metric(
        "atlas_uptime_seconds",
        "Node uptime in seconds.",
        "gauge",
        format!("atlas_uptime_seconds {uptime}"),
    );
    metric(
        "atlas_node_pid",
        "Node process pid.",
        "gauge",
        format!("atlas_node_pid {}", state.node_pid),
    );
    metric(
        "atlas_server_running",
        "Whether the managed server is running (0/1).",
        "gauge",
        format!("atlas_server_running {}", u8::from(state.server_running)),
    );
    metric(
        "atlas_server_pid",
        "Managed server pid (0 when not running).",
        "gauge",
        format!("atlas_server_pid {}", state.server_pid.unwrap_or(0)),
    );
    metric(
        "atlas_players_online",
        "Online player count.",
        "gauge",
        format!("atlas_players_online {}", state.players_online),
    );
    metric(
        "atlas_plugins_loaded",
        "Loaded plugin count.",
        "gauge",
        format!("atlas_plugins_loaded {}", state.plugins_loaded),
    );
    metric(
        "atlas_plugins_installed",
        "Installed plugin count.",
        "gauge",
        format!("atlas_plugins_installed {}", state.plugins_installed),
    );
    metric(
        "atlas_plugin_failures",
        "Recorded plugin failures (current host list).",
        "gauge",
        format!("atlas_plugin_failures {}", state.plugin_failures),
    );
    // 队列深度。
    let queue = format!(
        "atlas_queue_depth{{queue=\"log_report\"}} {}\natlas_queue_depth{{queue=\"link_outbox\"}} {}",
        state.queue_log_report, state.link.outbox_len
    );
    metric(
        "atlas_queue_depth",
        "Queue depth by queue name (log_report drafts, link outbox).",
        "gauge",
        queue,
    );
    // 事件延迟分位。
    let p50 = state.event_latency.p50_us as f64 / 1_000_000.0;
    let p90 = state.event_latency.p90_us as f64 / 1_000_000.0;
    let p99 = state.event_latency.p99_us as f64 / 1_000_000.0;
    let sum = state.event_latency.sum_us as f64 / 1_000_000.0;
    metric(
        "atlas_event_dispatch_latency_seconds",
        "Event dispatch latency quantiles (seconds; last <=2048 dispatches).",
        "summary",
        format!(
            "atlas_event_dispatch_latency_seconds{{quantile=\"0.5\"}} {p50:.6}\natlas_event_dispatch_latency_seconds{{quantile=\"0.9\"}} {p90:.6}\natlas_event_dispatch_latency_seconds{{quantile=\"0.99\"}} {p99:.6}\natlas_event_dispatch_latency_seconds_sum {sum:.6}\natlas_event_dispatch_latency_seconds_count {}",
            state.event_latency.count
        ),
    );
    // 插件耗时与 trap 次数。
    let event_sum = state.plugin_stats.event_time_us as f64 / 1_000_000.0;
    let command_sum = state.plugin_stats.command_time_us as f64 / 1_000_000.0;
    metric(
        "atlas_plugin_event_duration_seconds_sum",
        "Total time spent in plugin event callbacks (seconds).",
        "counter",
        format!("atlas_plugin_event_duration_seconds_sum {event_sum:.6}"),
    );
    metric(
        "atlas_plugin_event_duration_seconds_count",
        "Number of plugin event callback invocations.",
        "counter",
        format!(
            "atlas_plugin_event_duration_seconds_count {}",
            state.plugin_stats.events_ok + state.plugin_stats.events_failed
        ),
    );
    metric(
        "atlas_plugin_command_duration_seconds_sum",
        "Total time spent in plugin command callbacks (seconds).",
        "counter",
        format!("atlas_plugin_command_duration_seconds_sum {command_sum:.6}"),
    );
    metric(
        "atlas_plugin_command_duration_seconds_count",
        "Number of plugin command callback invocations.",
        "counter",
        format!(
            "atlas_plugin_command_duration_seconds_count {}",
            state.plugin_stats.commands_ok + state.plugin_stats.commands_failed
        ),
    );
    let plugin_counters = format!(
        "atlas_plugin_traps_total {}\natlas_plugin_rebuilds_total {}\natlas_plugin_events_failed_total {}\natlas_plugin_commands_failed_total {}\natlas_plugin_events_ok_total {}\natlas_plugin_commands_ok_total {}",
        state.plugin_stats.traps,
        state.plugin_stats.rebuilds,
        state.plugin_stats.events_failed,
        state.plugin_stats.commands_failed,
        state.plugin_stats.events_ok,
        state.plugin_stats.commands_ok
    );
    metric(
        "atlas_plugin_traps_total",
        "Plugin callback traps (fuel/epoch/stack/panic).",
        "counter",
        plugin_counters,
    );
    // 日志解析吞吐（节点主循环处理的日志行）。
    metric(
        "atlas_log_lines_total",
        "Total log lines processed by the node loop.",
        "counter",
        format!("atlas_log_lines_total {}", state.log_lines_total),
    );
    metric(
        "atlas_log_bytes_total",
        "Total log bytes processed by the node loop.",
        "counter",
        format!("atlas_log_bytes_total {}", state.log_bytes_total),
    );
    metric(
        "atlas_log_lines_per_second",
        "Recent log line processing rate (lines/second; 5s window).",
        "gauge",
        format!(
            "atlas_log_lines_per_second {:.3}",
            state.log_lines_per_second
        ),
    );
    metric(
        "atlas_log_bytes_per_second",
        "Recent log byte processing rate (bytes/second; 5s window).",
        "gauge",
        format!(
            "atlas_log_bytes_per_second {:.3}",
            state.log_bytes_per_second
        ),
    );
    // 跨服连接状态、重连次数。
    let link_state = if state.link.state.is_empty() {
        "offline"
    } else {
        state.link.state.as_str()
    };
    metric(
        "atlas_link_connected",
        "Whether the module link is connected (0/1).",
        "gauge",
        format!("atlas_link_connected {}", u8::from(state.link.connected)),
    );
    metric(
        "atlas_link_state",
        "Module link state (online/degraded/offline).",
        "gauge",
        format!(
            "atlas_link_state{{state=\"{}\"}} 1",
            escape_label(link_state)
        ),
    );
    metric(
        "atlas_autonomy_mode",
        "Whether the node is in autonomy mode after long module unreachability (0/1).",
        "gauge",
        format!("atlas_autonomy_mode {}", u8::from(state.autonomy_mode)),
    );
    metric(
        "atlas_autonomy_offline_seconds",
        "Seconds the module link has been unreachable (0 when online or link disabled).",
        "gauge",
        format!(
            "atlas_autonomy_offline_seconds {}",
            state.autonomy_offline_seconds
        ),
    );
    metric(
        "atlas_link_connect_attempts_total",
        "Link connection attempts.",
        "counter",
        format!(
            "atlas_link_connect_attempts_total {}",
            state.link.connect_attempts
        ),
    );
    metric(
        "atlas_link_reconnect_attempts_total",
        "Link reconnect attempts.",
        "counter",
        format!(
            "atlas_link_reconnect_attempts_total {}",
            state.link.reconnect_attempts
        ),
    );
    let link_logs = format!(
        "atlas_link_log_sent_total {}\natlas_link_log_dropped_total {}\natlas_link_log_filtered_total {}\natlas_link_log_errors_total {}",
        state.link.log_sent,
        state.link.log_dropped,
        state.link.log_filtered,
        state.link.log_errors
    );
    metric(
        "atlas_link_log_sent_total",
        "Log entries sent (or enqueued) to the module.",
        "counter",
        link_logs,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn options_defaults_and_validation() {
        let disabled = Config::parse("handler: vanilla\n").unwrap();
        assert_eq!(options_from_config(&disabled).unwrap(), None);
        let enabled = Config::parse("metrics_enabled: true\n").unwrap();
        let options = options_from_config(&enabled).unwrap().expect("enabled");
        assert!(options.bind.ip().is_loopback());
        assert_eq!(options.bind.port(), 18766);
        assert!(options.token.is_none());
        // 非回环且无 token → 拒绝。
        let exposed =
            Config::parse("metrics_enabled: true\nmetrics_bind: 0.0.0.0:18766\n").unwrap();
        assert!(options_from_config(&exposed)
            .unwrap_err()
            .contains("metrics_token"));
        // 非回环 + token → 允许。
        let guarded = Config::parse(
            "metrics_enabled: true\nmetrics_bind: 0.0.0.0:18766\nmetrics_token: s3cret\n",
        )
        .unwrap();
        let options = options_from_config(&guarded).unwrap().unwrap();
        assert_eq!(options.token.as_deref(), Some("s3cret"));
    }

    #[test]
    fn prometheus_render_and_server_auth() {
        let state: SharedMetricsState = Arc::new(Mutex::new(MetricsState {
            started_at_unix: unix_now(),
            node_pid: 77,
            version: "0.1.0".to_owned(),
            server_running: true,
            server_pid: Some(88),
            players_online: 1,
            plugins_loaded: 1,
            plugins_installed: 2,
            plugin_failures: 1,
            plugin_stats: RuntimeStats {
                events_ok: 5,
                commands_ok: 2,
                traps: 1,
                rebuilds: 1,
                event_time_us: 1_500,
                command_time_us: 500,
                ..RuntimeStats::default()
            },
            event_latency: EventLatencySummary {
                count: 7,
                sum_us: 700,
                p50_us: 50,
                p90_us: 200,
                p99_us: 300,
            },
            log_lines_total: 10,
            log_bytes_total: 1000,
            log_lines_per_second: 2.0,
            log_bytes_per_second: 200.0,
            queue_log_report: 3,
            link: LinkMetrics {
                connected: true,
                state: "online".to_owned(),
                connect_attempts: 2,
                reconnect_attempts: 1,
                outbox_len: 4,
                log_sent: 9,
                log_dropped: 1,
                log_filtered: 2,
                log_errors: 0,
            },
            autonomy_mode: true,
            autonomy_offline_seconds: 301,
        }));
        let rendered = render_prometheus(&state.lock().unwrap());
        for needle in [
            "atlas_queue_depth{queue=\"log_report\"} 3",
            "atlas_queue_depth{queue=\"link_outbox\"} 4",
            "atlas_event_dispatch_latency_seconds{quantile=\"0.5\"} 0.000050",
            "atlas_event_dispatch_latency_seconds_count 7",
            "atlas_plugin_event_duration_seconds_sum 0.001500",
            "atlas_plugin_command_duration_seconds_sum 0.000500",
            "atlas_plugin_traps_total 1",
            "atlas_log_lines_total 10",
            "atlas_log_lines_per_second 2.000",
            "atlas_link_connected 1",
            "atlas_link_state{state=\"online\"} 1",
            "atlas_link_reconnect_attempts_total 1",
            "atlas_link_log_dropped_total 1",
            "atlas_autonomy_mode 1",
            "atlas_autonomy_offline_seconds 301",
        ] {
            assert!(rendered.contains(needle), "missing {needle}\n{rendered}");
        }
        // HTTP 服务：无 token 时直接 200；有 token 时需鉴权。
        let options = MetricsOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            token: Some("s3cret".to_owned()),
        };
        let handle = start(&options, state).expect("start");
        let addr = handle.addr();
        let request = |path: &str, token: Option<&str>, method: &str| -> (u16, String) {
            let mut stream = TcpStream::connect(addr).unwrap();
            let auth = token
                .map(|token| format!("Authorization: Bearer {token}\r\n"))
                .unwrap_or_default();
            let text = format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
            );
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
        };
        let (status, _) = request("/metrics", None, "GET");
        assert_eq!(status, 401);
        let (status, body) = request("/metrics", Some("s3cret"), "GET");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("atlas_plugin_traps_total 1"), "{body}");
        let (status, _) = request("/metrics", Some("s3cret"), "POST");
        assert_eq!(status, 405);
        let (status, _) = request("/other", Some("s3cret"), "GET");
        assert_eq!(status, 404);
        drop(handle);
    }
}
