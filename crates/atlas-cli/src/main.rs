//! atlas-cli：节点侧命令行入口（M0 骨架）。
//!
//! 已实现：
//! - `init [--dir PATH]`：按《Atlas-MCDR-rust》§3 与 WP-A A-2 裁决建立工作目录与默认文件；
//! - `run [--dir PATH]`：加载配置与权限、注册事件打印监听器、加载 `plugin_directories` 下的
//!   原生插件（wasmtime 执行器，见 `atlas_plugin::wasm`；原型 ABI v1）并把全部内置事件经事件总线
//!   转发给插件、经 `NodeController` 控制循环启动被托管服务端并派发事件；从 stdin 读取控制台输入
//!   （`!!atlas ...` 内置命令、`!!help`、插件完整触发词命令如 `!!pb`/`@foo`/`@@bar`；其余转发服务端
//!   stdin；服务端日志中玩家聊天按命令匹配执行并经 `tell` 回复）；`!!atlas server start|stop|stop_exit|exit|restart|kill`
//!   真正执行；停止前走 `mcdr.server_stop`、退出前（含服务端自然退出）走 `mcdr.mcdr_stop` gate；
//!   服务端自然退出时节点随之退出并传播服务端退出码；
//! - `run [--dir PATH] --link ADDR [--node-id ID] [--host-id ID]`：额外启动链路线程连接模块
//!   （`LinkClient`：握手/会话恢复、心跳、outbox、gate 裁决桥接）；阻塞型事件经 gate 由模块裁决，
//!   模块不可达/超时按本地默认策略放行（不阻塞启动）；
//! - `cmd [--dir PATH] [--as-player NAME] <command...>`：执行一条 `!!atlas` / `!!help` 内置命令
//!   （经 `atlas_core::builtin` 命令树与权限系统，输出 `[MCDR]` 消息；供脚本与运维直接调用；
//!   插件命令经进程内临时 wasmtime 宿主执行）；
//! - `plugin pack <source-dir> [--output FILE]`：把开发形态插件目录（`manifest.yml` + 入口文件）打包为
//!   `.atlas` 单文件；`plugin validate <path>...`：校验 `.atlas` 包或开发形态目录并打印 manifest 摘要；
//! - `--version`。
//!
//! 节点身份：`--link` 使用 Ed25519 身份（`atlas_link::identity`），私钥保存在
//! `.atlas/keys/node.key`（缺失时生成）；静态加密与轮换流程待 FR-XS-24。
//!
//! 外部中断（Ctrl-C / Ctrl-Break / SIGINT / SIGTERM）：由 `signal` 模块置位，主循环调用
//! `NodeController::request_signal_exit` 经 `mcdr.server_stop` → `mcdr.mcdr_stop` gate 优雅退出
//! （被拒绝/超时可再次触发重试）；退出码 0。
//!
//! `--link` 模式下另含：节点状态变更（`node.status@v1`，上线/降级/离线）、模块下发的受控动作与查询
//! （`console.command@v1` / `console.server@v1` / `console.reload@v1` → `node.result@v1`；
//! `query.request@v1` → `query.answer@v1`：运行状态/启动配置/插件配置/插件列表/在线玩家）、
//! 玩家观察（`player.observe@v1` → `query.answer@v1`：在线列表/玩家名↔UUID，uuid 来自服务端
//! `usercache.json`；只读不含处置）、跨服消息桥接（`event.bridge@v1` → 本地事件 `atlas.bridge_message`，
//! 供本地插件监听）、未知/非法动作的失败回报（`NP.console.*`/`NP.bus.*`）、
//! 日志条目上报（`log.entry@v1`，P1，FR-XS-16 原型：`log_report:` 配置、容量/溢出/隐私过滤/截断/限速）、
//! 权限下发（`perm.apply@v1` → 原子写入派生 `permission.yml` → `perm.written@v1`；加载生效/失败回报
//! `perm.applied@v1`/`perm.load_failed@v1`，节点不自动重载）、节点本地运行日志（`logs/MCDR.log`，
//! CAP-02 原型：按天/按大小轮转、`node_logs.retention_days` 与 `node_logs.max_storage_mb` 双阈值、
//! 容量硬约束与降级；跨服追踪/审计日志尚未产生故未落盘）。
//!
//! 待实现：`preference` 子命令、配置对象/数组值 host API、模块其他下发动作（server/reload/query 等）。

mod audit;
mod autonomy;
mod config_cli;
mod debug_http;
mod developer;
mod file_interface;
mod health;
mod hub_bridge;
mod link;
mod log_report;
mod metrics;
mod migrate;
mod node_log;
mod player_observe;
mod remote_limits;
mod self_monitor;
mod signal;
mod storage;
mod upgrade;

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_config::permissions::ConfigPrincipal;
use atlas_config::service::ConfigContext;
use atlas_core::builtin::{BuiltinCommands, CommandOutcome, ATLAS_VERSION};
use atlas_core::command::CommandSource;
use atlas_core::controller::NodeController;
use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload, Handler};
use atlas_core::node::{init_layout, AlwaysAllow, GateDecider, NodeRuntime};
#[cfg(test)]
use atlas_core::permission::PermissionFile;
use atlas_core::permission::{PermissionLevel, PermissionMeta};
use atlas_core::plugin::PluginControl;
use atlas_link::identity::load_private_key;
use atlas_plugin::host::{PluginFailure, PluginHost, RuntimeSnapshot};
use atlas_plugin::signature::{load_configured, unix_now, SignaturePolicy, TrustStore};
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};
use atlas_plugin::{AtlasPackage, SharedPluginHost};

use atlas_link::cbor::Cbor;

#[cfg(test)]
use crate::link::PermissionPayload;
use crate::link::{
    default_gate_timeout_ms, spawn_link, ErrorReport, InboundAction, LinkHandle, LinkOptions,
    NodeStatusSnapshot, PermReport, QueryAnswer, ResultReport,
};
use crate::log_report::{LogDraft, LogReportOptions};
use crate::node_log::{NodeLogOptions, NodeLogWriter};
use crate::player_observe::{find_by_name, find_by_uuid, read_usercache};

fn usage(developer: bool) -> ! {
    let mut text = String::from(
        "usage:\n  atlas-cli init [--dir PATH]\n  atlas-cli run [--dir PATH] [--link ADDR] [--node-id ID] [--host-id ID]\n  atlas-cli cmd [--dir PATH] [--as-player NAME] [--signature-policy off|warn|enforce] [--trust FILE] <command...>\n  atlas-cli storage stats|prune [--dir PATH] [--data-orphans]\n  atlas-cli config list|describe|get|set|patch|validate|diff|history|backup|rollback [--dir PATH] [--output json]\n  atlas-cli migrate config [--dir PATH] [--dry-run]\n  atlas-cli audit tail|verify|export [--dir PATH] [--n N] [--format jsonl|csv] [--output FILE] [--since UNIX] [--until UNIX]\n  atlas-cli upgrade check|plan|backup|rollback [--dir PATH] [--output DIR] [--backup DIR] [--with-plugins] [--target-protocol MAJOR.MINOR] [--strict]\n",
    );
    if developer {
        text.push_str("  atlas-cli plugin pack <source-dir> [--output FILE]\n  atlas-cli plugin sign <source-dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]\n  atlas-cli plugin validate <path>... [--trust FILE] [--policy off|warn|enforce]\n  atlas-cli migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]\n  （开发者模式已启用；调试口通过 config.yml 的 debug_http_* 配置）\n");
    }
    text.push_str("  atlas-cli --version");
    eprintln!("{text}");
    std::process::exit(2);
}

fn flag_arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn dir_arg(args: &[String]) -> String {
    flag_arg(args, "--dir").unwrap_or_else(|| ".".to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// 输出一条插件日志：`[plugin:<id>] ...`（warn/error 级别带后缀）。
fn print_plugin_log(plugin_id: &str, level: i32, message: &str) {
    let tag = match level {
        0 => format!("plugin:{plugin_id}"),
        1 => format!("plugin:{plugin_id}:warn"),
        2 => format!("plugin:{plugin_id}:error"),
        other => format!("plugin:{plugin_id}:level{other}"),
    };
    println!("[{tag}] {message}");
}

/// 把插件失败映射为 `node.error@v1`（FR-XS-26：节点错误与事件结果作为 P0 通知上报）。
///
/// 错误码取节点协议命名空间 `NP.<域>.<原因>`；当前按失败阶段追加 `NP.node.plugin_*` 原因段
/// （plugin 不在 NP 域列表内，节点侧插件执行失败按最近域 `node` 归类）；组件为 `plugin:<id>`。
fn plugin_failure_report(failure: &PluginFailure) -> ErrorReport {
    let error_code = match failure.stage {
        "event" => "NP.node.plugin_event_failed",
        "command" => "NP.node.plugin_command_failed",
        "permission" => "NP.node.plugin_permission_denied",
        "disable" => "NP.node.plugin_disabled",
        "load" => "NP.node.plugin_load_failed",
        "reload" => "NP.node.plugin_reload_failed",
        "enable" => "NP.node.plugin_enable_failed",
        "unload" => "NP.node.plugin_unload_failed",
        "discover" => "NP.node.plugin_invalid",
        "resolve" => "NP.node.plugin_dependency_error",
        _ => "NP.node.plugin_failed",
    };
    let summary = format!(
        "插件 `{}` [{}] {}",
        failure.plugin_id, failure.stage, failure.message
    )
    .replace(['\n', '\r'], " ");
    ErrorReport::new(format!("plugin:{}", failure.plugin_id), error_code, summary)
        .with_detail("plugin_id", failure.plugin_id.clone())
        .with_detail("stage", failure.stage.to_owned())
        .with_detail("detail", failure.message.clone())
}

/// 解析配置中的 `plugin_directories`（相对工作目录解析；为空时回退到 `plugins/`）。
fn plugin_dirs(runtime: &NodeRuntime) -> Vec<std::path::PathBuf> {
    let workdir = runtime.layout.workdir();
    let mut dirs = Vec::new();
    if let Some(list) = runtime.config.get_list("plugin_directories") {
        for item in list {
            if let Some(value) = item.as_str() {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let path = std::path::Path::new(trimmed);
                dirs.push(if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    workdir.join(path)
                });
            }
        }
    }
    if dirs.is_empty() {
        dirs.push(workdir.join("plugins"));
    }
    dirs
}

/// 解析 `http_allowed_hosts` 配置（逗号分隔；小写；空项忽略）。
fn parse_http_allowed_hosts(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .collect()
}

/// 解析逗号分隔的路径配置（保留原字符串，交给运行时规范化）。
fn parse_path_list(raw: &str) -> Vec<std::path::PathBuf> {
    raw.split(',')
        .map(|path| path.trim())
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .collect()
}

fn main() {
    // 开发者模式（P30）：全局参数 `--developer-mode` 可出现在任意位置，解析后移除，避免影响子命令位置参数。
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let developer_flag = args.iter().any(|arg| arg == "--developer-mode");
    args.retain(|arg| arg != "--developer-mode");
    developer::set_cli_flag(developer_flag);
    let code = match args.first().map(String::as_str) {
        Some("--version") | Some("version") => {
            println!("atlas-cli {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("init") => cmd_init(&dir_arg(&args)),
        Some("run") => cmd_run(&dir_arg(&args), &args),
        Some("cmd") => cmd_builtin(&args),
        Some("plugin") => cmd_plugin(&args),
        Some("storage") => cmd_storage(&args),
        Some("migrate") => cmd_migrate(&args),
        Some("audit") => cmd_audit(&args),
        Some("upgrade") => cmd_upgrade(&args),
        Some("config") => config_cli::cmd_config(&args),
        _ => usage(developer::is_enabled(
            developer::read_config(&dir_arg(&args)).as_ref(),
        )),
    };
    std::process::exit(code);
}

fn cmd_init(dir: &str) -> i32 {
    match init_layout(dir) {
        Ok(layout) => {
            println!("initialized: {}", layout.workdir().display());
            println!("  config: {}", layout.config_yml().display());
            println!("  permission: {}", layout.permission_yml().display());
            println!("  node config: {}", layout.node_yml().display());
            println!("  server: {}", layout.server_dir().display());
            0
        }
        Err(e) => {
            eprintln!("atlas-cli init: {e}");
            1
        }
    }
}

fn cmd_run(dir: &str, args: &[String]) -> i32 {
    // Phase 2：旧配置写路径（config.yml/permission.yml）经 Configuration Hub 桥接收口到 ConfigService。
    let (bridge, audit_queue) = match hub_bridge::open_hub_bridge(std::path::Path::new(dir)) {
        Ok(value) => value,
        Err(e) => {
            eprintln!("atlas-cli run: {e}");
            return 1;
        }
    };
    let mut runtime = match NodeRuntime::load_with_config_backend(dir, bridge.clone()) {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("atlas-cli run: {e}");
            return 1;
        }
    };
    // 本次启动加载权限文件（含派生文件）的时刻；用于 `perm.applied@v1` 的 `effective_time`（load_method=restart）。
    let permission_loaded_at = (now_ms() / 1000) as i64;
    // 节点本地运行日志（logs/MCDR.log；保留策略来自 `.atlas/node.yml` 的 `node_logs:` 段，CAP-02 原型）。
    let node_log_options = NodeLogOptions::from_node_config(
        &std::fs::read_to_string(runtime.layout.node_yml()).unwrap_or_default(),
    );
    let mut node_log = NodeLogWriter::new(
        runtime.layout.logs_dir(),
        node_log_options,
        (now_ms() / 1000) as i64,
    );

    let printer: Handler = Arc::new(|event: &Event| match event.effective_payload() {
        EventPayload::Info(info) => println!("[event] {} | {}", event.name, info.message),
        EventPayload::Player { name } => println!("[event] {} | {}", event.name, name),
        EventPayload::Text(text) => println!("[event] {} | {}", event.name, text),
        EventPayload::Plugin { id } => println!("[event] {} | {}", event.name, id),
        EventPayload::Cbor(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            println!("[event] {} | cbor:{}", event.name, hex);
        }
        EventPayload::None => println!("[event] {}", event.name),
    });
    for name in events::ALL.into_iter().chain(events::ATLAS_EVENTS) {
        if let Err(e) = runtime
            .bus
            .register(name, None, Some("atlas-cli"), Arc::clone(&printer))
        {
            eprintln!("atlas-cli run: register listener failed: {e}");
            return 1;
        }
    }
    // 自定义事件打印兜底（非内置/非 Atlas 自有事件，如插件 `atlas.emit_event` 派发的事件）。
    runtime
        .bus
        .register_fallback(None, Some("atlas-cli"), Arc::clone(&printer));

    // 插件宿主（wasmtime 执行器：真实执行 WASM 插件）；启动时加载所有未禁用插件，
    // 并把全部内置事件经事件总线转发给已加载插件（owner = atlas.plugins，优先级 2000）。
    let data_quota = match data_quota_from_config(&runtime.config) {
        Ok(quota) => quota,
        Err(error) => {
            eprintln!("atlas-cli run: {error}");
            return 1;
        }
    };
    let wasm_runtime = match WasmRuntime::new(WasmRuntimeConfig::default()) {
        Ok(runtime) => runtime.with_data_quota_bytes(data_quota),
        Err(error) => {
            eprintln!("atlas-cli run: 初始化 WASM 运行时失败：{error}");
            return 1;
        }
    };
    let signature_workdir = runtime.layout.workdir().to_path_buf();
    let (signature_policy, trust_store, signature_warnings) =
        match signature_options(args, &runtime.config, &signature_workdir) {
            Ok(options) => options,
            Err(error) => {
                eprintln!("atlas-cli run: {error}");
                return 1;
            }
        };
    for warning in &signature_warnings {
        eprintln!("atlas-cli run: 警告：{warning}");
    }
    if let Err(error) = cleanup_cache_on_start(&runtime.config, &signature_workdir, "run") {
        eprintln!("atlas-cli run: {error}");
        return 1;
    }
    let mut plugin_host = SharedPluginHost::new(
        PluginHost::new(plugin_dirs(&runtime), Box::new(wasm_runtime))
            .with_signature_policy(signature_policy, trust_store)
            .with_config_dir(runtime.layout.config_dir())
            .with_data_dir(runtime.layout.workdir().join("data"))
            .with_http_allowed_hosts(parse_http_allowed_hosts(
                runtime.config.get_str("http_allowed_hosts").unwrap_or(""),
            ))
            .with_file_allowed_roots(parse_path_list(
                runtime.config.get_str("file_allowed_roots").unwrap_or(""),
            ))
            .with_failure_store(runtime.layout.state_dir().join("plugin-failures.log"))
            .with_permissions(runtime.permissions.clone()),
    );
    let plugin_startup = plugin_host.plugin_reloadall();
    for message in &plugin_startup.messages {
        println!("[MCDR] {message}");
    }
    if let Err(error) = plugin_host.attach_to_bus(&mut runtime.bus) {
        eprintln!("atlas-cli run: 注册插件事件转发失败：{error}");
    }
    // `mcdr.mcdr_start`：插件已加载、事件转发已就绪后派发（阻塞型语义，同步等待全部监听器；失败由主循环输出）。
    let start_report = runtime
        .bus
        .dispatch(&Event::new(events::MCDR_START, EventPayload::None));
    if start_report.failed > 0 {
        eprintln!(
            "atlas-cli run: mcdr.mcdr_start 事件有 {} 个监听器异常",
            start_report.failed
        );
    }
    // 事件失败/插件日志的增量输出：共享宿主的 clone 保留给主循环（宿主本体移交给控制器）。
    let plugin_observer = plugin_host.clone();

    // 日志上报采集（FR-XS-16 原型）：监听 `mcdr.general_info` 收集服务端原始行（线程/等级从日志前缀
    // 解析；玩家聊天行标记为敏感，`privacy_filter` 启用时不上报）；主循环另采集插件日志与节点消息。
    let handler_name = runtime
        .config
        .get_str("handler")
        .unwrap_or("vanilla")
        .to_owned();
    let log_report_options = LogReportOptions::from_config(&runtime.config);
    // 受限目录文件接口（FR-XS-12 M1 / FR-XS-25）：配置白名单与读写/上传上限；能力随 Hello 上报。
    let file_interface_options = file_interface::FileInterfaceOptions::from_config(
        &runtime.config,
        runtime.layout.workdir(),
    );
    let log_collector: Arc<Mutex<Vec<LogDraft>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let collector = Arc::clone(&log_collector);
        let handler = handler_name.clone();
        let listener: Handler = Arc::new(move |event: &Event| {
            if let EventPayload::Info(info) = &event.effective_payload() {
                let ts_event = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_secs() as i64)
                    .unwrap_or(0);
                collector
                    .lock()
                    .unwrap()
                    .push(LogDraft::from_server_info(info, &handler, ts_event));
            }
        });
        if let Err(error) = runtime.bus.register(
            events::GENERAL_INFO,
            None,
            Some("atlas.log-report"),
            listener,
        ) {
            eprintln!("atlas-cli run: 注册日志采集监听失败：{error}");
        }
    }

    // 自治模式配置（FR-XS-23）：心跳阈值同时传给链路线程；不可达阈值供主循环监视。
    let autonomy_options = autonomy::AutonomyOptions::from_config(&runtime.config);
    // 链路线程（可选）：其 LinkGate 实现 GateDecider，阻塞型事件经模块裁决。
    let mut link_handle: Option<LinkHandle> = None;
    let mut gate: Box<dyn GateDecider> = Box::new(AlwaysAllow);
    let mut status_snapshot: Option<Arc<Mutex<NodeStatusSnapshot>>> = None;
    if let Some(addr) = flag_arg(args, "--link") {
        let node_id = flag_arg(args, "--node-id").unwrap_or_else(|| "node-1".to_owned());
        let host_id = flag_arg(args, "--host-id");
        let key_path = runtime.layout.keys_dir().join("node.key");
        let outbox_path = runtime.layout.state_dir().join("outbox.cbor");
        // 初始状态快照：链路线程可能在控制循环启动前就建立会话并发送 `node.status@v1`，
        // 因此先填入当前可得的字段（插件计数/版本/进程号；服务端状态由主循环每轮刷新）。
        let (plugins_loaded, plugins_installed) = plugin_host.with_host(|host| host.counts());
        let snapshot = Arc::new(Mutex::new(NodeStatusSnapshot {
            node_pid: std::process::id(),
            server_running: false,
            server_pid: None,
            players_online: 0,
            plugins_loaded,
            plugins_installed,
            version: ATLAS_VERSION.to_owned(),
        }));
        status_snapshot = Some(Arc::clone(&snapshot));
        let options = LinkOptions {
            addr,
            node_id,
            host_id,
            key_path,
            outbox_path: Some(outbox_path),
            default_allow: true,
            gate_timeout_ms: default_gate_timeout_ms(),
            log_report: log_report_options,
            file_capabilities: file_interface_options.capabilities(),
            status_snapshot: snapshot,
            heartbeat: autonomy_options.heartbeat_config(),
        };
        let (link_gate, handle) = spawn_link(options);
        gate = Box::new(link_gate);
        link_handle = Some(handle);
    }
    // 插件阻塞型事件裁决（`atlas_on_gate`）：模块/默认 gate 放行后仍可被插件拒绝；
    // 插件不能绕过模块的拒绝（先问 inner，再问插件）。
    gate = Box::new(PluginAwareGate {
        inner: gate,
        plugins: plugin_observer.clone(),
    });

    // 启动时加载的派生权限文件 → `perm.applied@v1`（load_method=restart；effective_time 取实际加载时刻，
    // write_time 取文件头部记录的落盘时刻，不使用加载时刻代替）。手工维护文件无派生元数据，不回报。
    if let Some(handle) = link_handle.as_ref() {
        if let Some(meta) = runtime.permissions.derived.clone() {
            handle.report_perm(PermReport::Applied {
                version: meta.version.clone(),
                write_time: meta.write_time,
                effective_time: permission_loaded_at,
                load_method: "restart".to_owned(),
                summary: format!(
                    "权限已生效（version={}，load_method=restart）",
                    meta.version
                ),
            });
        }
    }

    // 中断信号处理（Ctrl-C / SIGINT / SIGTERM）：置位后由主循环优雅停止服务端并退出。
    if let Err(error) = signal::install() {
        eprintln!("atlas-cli run: 安装中断信号处理器失败（Ctrl-C 将按系统默认处理）：{error}");
    }

    // 控制台 stdin 线程：EOF 只结束输入读取，不停止节点。
    let console = spawn_console_thread();
    let mut controller = NodeController::new(runtime).with_plugins(Box::new(plugin_host));

    // 自动启动服务端（mcdr.server_start_pre gate）；缺配置/进程启动失败 → 退出 1。
    match controller.start_server(gate.as_mut(), now_ms()) {
        Ok(messages) => {
            for message in &messages {
                println!("{message}");
                node_log.write_line((now_ms() / 1000) as i64, message);
                if let Some(handle) = link_handle.as_ref() {
                    handle.report_log(LogDraft::from_node_message(
                        message,
                        &handler_name,
                        (now_ms() / 1000) as i64,
                    ));
                }
            }
            if !controller.is_running() {
                // gate 拒绝启动：服务端未启动，节点不进入控制循环。
                if let Some(mut handle) = link_handle.take() {
                    handle.shutdown();
                }
                return 1;
            }
        }
        Err(e) => {
            eprintln!("atlas-cli run: {e}");
            if let Some(mut handle) = link_handle.take() {
                handle.shutdown();
            }
            return 1;
        }
    }

    let mut console_closed = false;
    // 持久化失败记录中启动时加载的历史条数：不重复打印/上报，只处理本次运行新增的失败。
    // 游标是失败序号而非当前长度：历史记录已占用 [0, historical)，其后启动阶段
    // 产生的失败仍应从 0 历史起点之后的序号开始上报。
    let mut printed_plugin_failures =
        plugin_observer.with_host(|host| host.historical_failure_count() as u64);
    let mut reported_plugin_failures = printed_plugin_failures;
    let mut handled_signals = 0u32;
    // 玩家名 → UUID 缓存（`usercache.json`；每 1s 最多刷新一次，避免每轮主循环读盘）。
    let mut cached_player_uuids: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut last_usercache_refresh: Option<std::time::Instant> = None;
    // 开发者模式（P30）：调试口仅对开发有效；未启用开发者模式时拒绝启动（不静默忽略）。
    let debug_requested =
        crate::storage::config_bool(&controller.runtime().config, "debug_http_enabled", false)
            .unwrap_or(false);
    if debug_requested && !developer::is_enabled(Some(&controller.runtime().config)) {
        eprintln!(
            "atlas-cli run: debug_http_enabled 需要开发者模式（使用 --developer-mode、ATLAS_DEVELOPER_MODE=1 或 config.yml 的 developer_mode: true）"
        );
        return 1;
    }
    // 调试口（FR-XS-14）：默认关闭；显式配置并鉴权后仅绑定回环地址。
    let debug_state = Arc::new(Mutex::new(debug_http::DebugState {
        started_at_unix: unix_now(),
        node_pid: std::process::id(),
        version: ATLAS_VERSION.to_owned(),
        ..debug_http::DebugState::default()
    }));
    let (debug_state, _debug_http) =
        match debug_http::start_from_config(&controller.runtime().config, Arc::clone(&debug_state))
        {
            Ok(Some(handle)) => {
                println!(
                    "[MCDR] 调试口：http://{}（仅回环；需 Authorization: Bearer token）",
                    handle.addr()
                );
                (Some(debug_state), Some(handle))
            }
            Ok(None) => (None, None),
            Err(error) => {
                eprintln!("atlas-cli run: {error}");
                return 1;
            }
        };
    // 指标导出（FR-OPS-06）：默认关闭；显式配置；Prometheus 文本；独立于日志上报。
    let metrics_state = Arc::new(Mutex::new(metrics::MetricsState {
        started_at_unix: unix_now(),
        node_pid: std::process::id(),
        version: ATLAS_VERSION.to_owned(),
        ..metrics::MetricsState::default()
    }));
    let (metrics_state, _metrics_handle) = match metrics::start_from_config(
        &controller.runtime().config,
        Arc::clone(&metrics_state),
    ) {
        Ok(Some(handle)) => {
            println!(
                "[MCDR] 指标导出：http://{}/metrics（Prometheus 文本格式）",
                handle.addr()
            );
            (Some(metrics_state), Some(handle))
        }
        Ok(None) => (None, None),
        Err(error) => {
            eprintln!("atlas-cli run: {error}");
            return 1;
        }
    };
    // 健康与就绪探针（FR-OPS-07）：默认关闭；显式配置；独立端口；仅回环；无鉴权（本地编排探针）。
    let health_state = Arc::new(Mutex::new(health::HealthState {
        started_at_unix: unix_now(),
        ..health::HealthState::default()
    }));
    let (health_state, _health_handle) =
        match health::start_from_config(&controller.runtime().config, Arc::clone(&health_state)) {
            Ok(Some(handle)) => {
                println!(
                    "[MCDR] 健康探针：http://{}/healthz（就绪：/readyz；仅回环）",
                    handle.addr()
                );
                (Some(health_state), Some(handle))
            }
            Ok(None) => (None, None),
            Err(error) => {
                eprintln!("atlas-cli run: {error}");
                return 1;
            }
        };
    let mut audit_log = audit::AuditLog::open(
        &controller.runtime().layout.workdir().to_path_buf(),
        &controller.runtime().config,
    );
    // 启动阶段经 Hub 产生的审计（默认键补齐/启动装载）先刷入现有审计链，保持单一写者顺序。
    audit_queue.flush_into(&mut audit_log);
    // Phase 2：Configuration Hub watcher 状态（主循环轮询；无独立线程）+ atlas.runtime 快照刷新。
    let mut last_watch: Option<std::time::Instant> = None;
    let watcher_ctx = ConfigContext::new(ConfigPrincipal::System);
    // 节点自监控（FR-CAP-04）：周期采样资源；首次采样在一个间隔之后（避免启动抖动影响首屏）。
    let self_monitor_options =
        self_monitor::SelfMonitorOptions::from_config(&controller.runtime().config);
    let mut self_monitor_last_sample: Option<std::time::Instant> = Some(std::time::Instant::now());
    // 远程指令滥用防护（FR-XS-25）：按来源（当前统一 `module`）的速率 + 并发上限；超限拒绝并写审计。
    let mut remote_limiter =
        remote_limits::RemoteLimiter::from_config(&controller.runtime().config);
    // 分片上传会话（FR-XS-12 M1）：内存会话 + 目标同目录临时文件；每轮清理超时会话。
    let mut file_uploads = file_interface::UploadManager::new(
        file_interface_options.clone(),
        controller.runtime().layout.workdir().to_path_buf(),
    );
    // 自治模式监视（FR-XS-23）与权限待应用队列（最新覆盖、恢复后补写、撤销优先）。
    let mut autonomy_monitor = autonomy::AutonomyMonitor::new(autonomy_options);
    let mut pending_permissions = autonomy::PendingPermissions::default();
    let mut last_perm_retry: Option<std::time::Instant> = None;
    let mut log_window: std::collections::VecDeque<(u64, u64, u64)> =
        std::collections::VecDeque::new();
    let mut log_lines_total = 0u64;
    let mut log_bytes_total = 0u64;
    let metrics_started_sec = unix_now();
    loop {
        let now = now_ms();
        file_uploads.cleanup_expired(now);
        if last_usercache_refresh
            .map(|last| last.elapsed() >= std::time::Duration::from_millis(1000))
            .unwrap_or(true)
        {
            let server_config = controller.runtime().server_process_config();
            let server_dir = server_config
                .cwd
                .unwrap_or_else(|| controller.runtime().layout.workdir().to_path_buf());
            let mut uuids = std::collections::BTreeMap::new();
            if let Some(entries) = read_usercache(&server_dir) {
                for entry in entries {
                    uuids.insert(entry.name.to_ascii_lowercase(), entry.uuid);
                }
            }
            cached_player_uuids = uuids;
            last_usercache_refresh = Some(std::time::Instant::now());
        }
        // 权限快照同步：让插件权限查询 API（`atlas.permission_level`）看到最新权限
        // （`!!atlas permission ...` / `reload permission` 后；未变化时执行器内部跳过）。
        plugin_observer.with_host(|host| host.set_permissions(&controller.runtime().permissions));
        // 运行时快照同步：`atlas.server_status` / `atlas.online_players`（服务端运行/PID、在线玩家）。
        plugin_observer.with_host(|host| {
            host.set_runtime_snapshot(&RuntimeSnapshot {
                server_running: controller.is_running(),
                server_pid: controller.server_pid(),
                online_players: controller.runtime().online_players(),
                player_uuids: cached_player_uuids.clone(),
            });
        });
        // 节点状态快照（`node.status@v1` 载荷）：服务端状态/PID、在线玩家、插件计数、版本。
        if let Some(snapshot) = &status_snapshot {
            let (plugins_loaded, plugins_installed) =
                plugin_observer.with_host(|host| host.counts());
            if let Ok(mut guard) = snapshot.lock() {
                guard.node_pid = std::process::id();
                guard.server_running = controller.is_running();
                guard.server_pid = controller.server_pid();
                guard.players_online = controller.runtime().online_player_count();
                guard.plugins_loaded = plugins_loaded;
                guard.plugins_installed = plugins_installed;
                guard.version = ATLAS_VERSION.to_owned();
            }
        }
        if let Some(shared) = &debug_state {
            let (loaded, installed) = plugin_observer.with_host(|host| host.counts());
            let loaded_ids = plugin_observer.with_host(|host| {
                host.loaded_ids()
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect::<Vec<String>>()
            });
            let failures = plugin_observer.with_host(|host| {
                host.failures()
                    .iter()
                    .rev()
                    .take(20)
                    .map(|failure| debug_http::DebugFailure {
                        plugin_id: failure.plugin_id.clone(),
                        stage: failure.stage.to_owned(),
                        message: failure.message.clone(),
                    })
                    .collect::<Vec<_>>()
            });
            if let Ok(mut guard) = shared.lock() {
                guard.node_pid = std::process::id();
                guard.server_running = controller.is_running();
                guard.server_pid = controller.server_pid();
                guard.players_online = controller.runtime().online_player_count();
                guard.plugins_loaded = loaded;
                guard.plugins_installed = installed;
                guard.loaded_plugins = loaded_ids;
                guard.failures = failures;
                guard.version = ATLAS_VERSION.to_owned();
                guard.last_tick_ms = now;
            }
        }
        if let Some(shared) = &health_state {
            let (loaded, installed) = plugin_observer.with_host(|host| host.counts());
            if let Ok(mut guard) = shared.lock() {
                guard.ready = true;
                guard.server_running = controller.is_running();
                guard.server_pid = controller.server_pid();
                guard.plugins_loaded = loaded;
                guard.plugins_installed = installed;
            }
        }
        let mut messages = controller.tick(gate.as_mut(), now);
        if !console_closed {
            loop {
                match console.try_recv() {
                    Ok(line) => {
                        let cmd_messages = controller.poll_console(&line, gate.as_mut(), now);
                        if !line.trim().is_empty() {
                            let result = audit::console_result(&cmd_messages);
                            let target: String = line.trim().chars().take(256).collect();
                            audit_log.record(
                                "console",
                                "console",
                                "console",
                                "console.command",
                                &target,
                                result,
                                "",
                            );
                        }
                        messages.extend(cmd_messages);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        console_closed = true;
                        break;
                    }
                }
            }
        }
        for message in &messages {
            println!("{message}");
            node_log.write_line((now / 1000) as i64, message);
            if let Some(handle) = link_handle.as_ref() {
                handle.report_log(LogDraft::from_node_message(
                    message,
                    &handler_name,
                    (now / 1000) as i64,
                ));
            }
        }
        // 权限重载结果（`!!atlas reload permission`/`reload all`）：加载生效/失败回报（不自动重载）。
        if let Some(handle) = link_handle.as_ref() {
            if messages
                .iter()
                .any(|message| message.contains("权限文件已重新加载"))
            {
                if let Some(meta) = controller.runtime().permissions.derived.clone() {
                    handle.report_perm(PermReport::Applied {
                        version: meta.version.clone(),
                        write_time: meta.write_time,
                        effective_time: (now / 1000) as i64,
                        load_method: "reload_command".to_owned(),
                        summary: format!(
                            "权限已生效（version={}，load_method=reload_command）",
                            meta.version
                        ),
                    });
                }
            } else if let Some(failure) = messages
                .iter()
                .find(|message| message.contains("重载权限失败"))
            {
                // 加载失败：从派生文件头部提取 version/write_time（手工文件无元数据 → 不回报）。
                let path = controller.runtime().layout.permission_yml();
                let meta = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| PermissionMeta::extract(&text));
                if let Some(meta) = meta {
                    let failure_reason = failure
                        .trim_start_matches("[MCDR] ")
                        .trim_start_matches("重载权限失败：")
                        .trim()
                        .to_owned();
                    let failure_reason = if failure_reason.is_empty() {
                        failure.clone()
                    } else {
                        failure_reason
                    };
                    handle.report_perm(PermReport::LoadFailed {
                        version: meta.version.clone(),
                        write_time: meta.write_time,
                        load_method: "reload_command".to_owned(),
                        summary: format!(
                            "权限加载失败（version={}，load_method=reload_command）",
                            meta.version
                        ),
                        failure_reason,
                    });
                }
            }
        }
        // 服务端原始行（`mcdr.general_info` 采集）→ 本地运行日志 + 链路线程日志队列（无链路时仅写本地）。
        let drafts: Vec<LogDraft> = {
            let mut guard = log_collector.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        let draft_lines = drafts.len() as u64;
        let draft_bytes: u64 = drafts.iter().map(|draft| draft.raw_line.len() as u64).sum();
        for draft in drafts {
            node_log.write_line((now / 1000) as i64, &draft.raw_line);
            if let Some(handle) = link_handle.as_ref() {
                handle.report_log(draft);
            }
        }
        log_lines_total = log_lines_total.saturating_add(draft_lines);
        log_bytes_total = log_bytes_total.saturating_add(draft_bytes);
        // 自治模式（FR-XS-23）：心跳阈值感知 + 不可达超阈值进入/退出自治模式（记录日志/指标）。
        let link_state = link_handle.as_ref().map(|handle| handle.metrics().state);
        for event in autonomy_monitor.observe(link_state.as_deref(), now) {
            let note = match event {
                autonomy::AutonomyEvent::HeartbeatDegraded {
                    unreachable_seconds,
                    threshold_seconds,
                } => format!(
                    "[autonomy] 心跳降级：模块不可达已 {unreachable_seconds} 秒（判降级阈值 {threshold_seconds} 秒）"
                ),
                autonomy::AutonomyEvent::HeartbeatOffline {
                    unreachable_seconds,
                    threshold_seconds,
                } => format!(
                    "[autonomy] 心跳离线：模块不可达已 {unreachable_seconds} 秒（判离线阈值 {threshold_seconds} 秒）"
                ),
                autonomy::AutonomyEvent::EnterAutonomy {
                    unreachable_seconds,
                    threshold_seconds,
                } => format!(
                    "[MCDR] 模块不可达已 {unreachable_seconds} 秒（阈值 {threshold_seconds} 秒），进入自治模式：本地事件/插件/服务端继续运行；远程指令不可用；跨服外发与日志按 outbox/日志队列策略缓冲；权限变更待恢复后按最新状态覆盖"
                ),
                autonomy::AutonomyEvent::ExitAutonomy {
                    unreachable_seconds,
                } => format!(
                    "[MCDR] 模块恢复连接，退出自治模式（累计不可达 {unreachable_seconds} 秒）"
                ),
            };
            println!("{note}");
            node_log.write_line((now / 1000) as i64, &note);
        }
        // 权限待应用（FR-XS-23）：写入失败/延后时约每 500ms 补写一次；只保留最新快照（整表覆盖 → 撤销优先）。
        if !pending_permissions.is_empty()
            && last_perm_retry
                .map(|last| last.elapsed() >= std::time::Duration::from_millis(500))
                .unwrap_or(true)
        {
            last_perm_retry = Some(std::time::Instant::now());
            let write_time = (now / 1000) as i64;
            let path = controller.runtime().layout.permission_yml();
            let _ = &path;
            let bridge_for_retry = bridge.clone();
            if let Some(result) = pending_permissions.retry_with(write_time, |payload, wt| {
                bridge_for_retry.apply_permission_push(
                    payload,
                    wt,
                    "module",
                    "atlas:module",
                    "remote",
                )
            }) {
                match result {
                    Ok(pending) => {
                        let note = format!(
                            "[MCDR] 权限延后写入成功（version={}；按最新状态覆盖，撤销优先）",
                            pending.payload.version
                        );
                        println!("{note}");
                        node_log.write_line((now / 1000) as i64, &note);
                        if let Some(handle) = link_handle.as_ref() {
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                (now / 1000) as i64,
                            ));
                            handle.report_perm(PermReport::Written {
                                version: pending.payload.version.clone(),
                                write_time,
                                summary: format!(
                                    "权限内容已延后写入 permission.yml（version={}）",
                                    pending.payload.version
                                ),
                                related_event_id: Some(pending.event_id.clone()),
                            });
                        }
                    }
                    Err((_error_code, _reason)) => {
                        // 仍不可写：保持待应用并静默重试（避免刷屏）；失败原因已在上次写入失败时回报。
                    }
                }
            }
        }
        if let Some(shared) = &metrics_state {
            let sec = now / 1000;
            if draft_lines > 0 || draft_bytes > 0 {
                match log_window.back_mut() {
                    Some(entry) if entry.0 == sec => {
                        entry.1 = entry.1.saturating_add(draft_lines);
                        entry.2 = entry.2.saturating_add(draft_bytes);
                    }
                    _ => log_window.push_back((sec, draft_lines, draft_bytes)),
                }
            }
            while let Some(front) = log_window.front() {
                if front.0 + 5 < sec {
                    log_window.pop_front();
                } else {
                    break;
                }
            }
            let window_lines: u64 = log_window.iter().map(|entry| entry.1).sum();
            let window_bytes: u64 = log_window.iter().map(|entry| entry.2).sum();
            let span = sec
                .saturating_sub(metrics_started_sec)
                .saturating_add(1)
                .clamp(1, 5) as f64;
            let (plugins_loaded, plugins_installed) =
                plugin_observer.with_host(|host| host.counts());
            let plugin_stats = plugin_observer.with_host(|host| host.runtime_stats());
            let plugin_failures = plugin_observer.with_host(|host| host.failures().len());
            let event_latency = controller.runtime().bus.dispatch_latency_summary();
            let queue_log_report = log_collector.lock().map(|guard| guard.len()).unwrap_or(0);
            let link = link_handle
                .as_ref()
                .map(|handle| handle.metrics())
                .unwrap_or_default();
            if let Ok(mut guard) = shared.lock() {
                guard.node_pid = std::process::id();
                guard.version = ATLAS_VERSION.to_owned();
                guard.server_running = controller.is_running();
                guard.server_pid = controller.server_pid();
                guard.players_online = controller.runtime().online_player_count();
                guard.plugins_loaded = plugins_loaded;
                guard.plugins_installed = plugins_installed;
                guard.plugin_failures = plugin_failures;
                guard.plugin_stats = plugin_stats;
                guard.event_latency = event_latency;
                guard.log_lines_total = log_lines_total;
                guard.log_bytes_total = log_bytes_total;
                guard.log_lines_per_second = window_lines as f64 / span;
                guard.log_bytes_per_second = window_bytes as f64 / span;
                guard.queue_log_report = queue_log_report;
                guard.link = link;
                guard.autonomy_mode = autonomy_monitor.in_autonomy();
                guard.autonomy_offline_seconds = autonomy_monitor.unreachable_seconds(now);
            }
        }
        // 节点自监控（FR-CAP-04）：周期采样内存/句柄/磁盘/队列深度；超阈值写日志并上报
        // `node.resources@v1`（P2 快照，字段沿用 FR-MGR-02 资源占用字段）。
        if self_monitor_options.enabled
            && self_monitor_last_sample
                .map(|last| {
                    last.elapsed()
                        >= std::time::Duration::from_secs(self_monitor_options.interval_seconds)
                })
                .unwrap_or(true)
        {
            self_monitor_last_sample = Some(std::time::Instant::now());
            let log_report_depth = log_collector.lock().map(|guard| guard.len()).unwrap_or(0);
            let link_metrics = link_handle
                .as_ref()
                .map(|handle| handle.metrics())
                .unwrap_or_default();
            let workdir = controller.runtime().layout.workdir();
            let sample = self_monitor::collect(
                workdir,
                log_report_depth as u64,
                link_metrics.outbox_len as u64,
            );
            if let Some(alert) = self_monitor::evaluate(&self_monitor_options, &sample) {
                let line = format!("[self-monitor] {}", alert.message);
                println!("{line}");
                node_log.write_line((now / 1000) as i64, &line);
                if let Some(handle) = link_handle.as_ref() {
                    handle.report_resources(sample.to_report(&alert));
                }
            }
        }
        // 插件事件回调失败/自动禁用：增量打印（加载类失败已随命令消息输出）。
        let (plugin_failures, next_printed) = plugin_observer.with_host(|host| {
            (
                host.event_failure_lines_since(printed_plugin_failures),
                host.failure_sequence(),
            )
        });
        for line in &plugin_failures {
            println!("[plugin] {line}");
        }
        printed_plugin_failures = next_printed;
        // FR-XS-26：全部插件失败（含加载/发现/依赖/事件/自动禁用）作为 `node.error@v1`（P0）上报模块
        // （仅 `--link` 模式；未建立会话时进入 outbox，跨重连/重启续传）。
        let (new_failures, next_reported) = plugin_observer.with_host(|host| {
            (
                host.failures_since(reported_plugin_failures),
                host.failure_sequence(),
            )
        });
        for failure in &new_failures {
            if let Some(handle) = link_handle.as_ref() {
                handle.report_error(plugin_failure_report(failure));
            }
        }
        reported_plugin_failures = next_reported;
        // 插件日志（`atlas.log`）：增量输出到控制台（warn/error 带级别后缀）。
        let plugin_logs = plugin_observer.with_host(|host| host.take_logs());
        for log in plugin_logs {
            print_plugin_log(&log.plugin_id, log.level, &log.message);
            node_log.write_line(
                (now / 1000) as i64,
                &format!("[plugin:{}] {}", log.plugin_id, log.message),
            );
            if let Some(handle) = link_handle.as_ref() {
                handle.report_log(LogDraft::from_plugin_log(
                    &log.plugin_id,
                    log.level,
                    &log.message,
                    &handler_name,
                    (now / 1000) as i64,
                ));
            }
        }
        // 模块下发的受控动作与查询：`console.command@v1` / `console.server@v1` / `console.reload@v1`
        // → `node.result@v1`；`query.request@v1` → `query.answer@v1`。
        if let Some(handle) = link_handle.as_ref() {
            while let Some(action) = handle.try_recv_action() {
                let ts_event = (now / 1000) as i64;
                let (audit_action, audit_target, audit_event_id, audit_trace_id) =
                    audit::describe_inbound(&action);
                // FR-XS-25：按来源维度做速率（令牌桶）与并发上限判定；超限拒绝、写审计、回 node.result 失败。
                let pending_including_current = (handle.pending_actions() as u64).saturating_add(1);
                if let Err(reason) = remote_limiter.admit("module", now, pending_including_current)
                {
                    let (error_code, label) = (reason.error_code(), reason.label());
                    let note = format!(
                        "[MCDR] 远程指令被拒绝：{audit_action}（{label}；source=module；error_code={error_code}）"
                    );
                    println!("{note}");
                    node_log.write_line(ts_event, &note);
                    handle.report_log(LogDraft::from_node_message(&note, &handler_name, ts_event));
                    audit_log.record_traced(
                        "remote",
                        "module",
                        "atlas:module",
                        audit_action,
                        &audit_target,
                        "denied",
                        &audit_event_id,
                        &audit_trace_id,
                    );
                    if matches!(action, InboundAction::FileRead { .. }) {
                        handle.report_query_answer(QueryAnswer {
                            component: "file".to_owned(),
                            related_event_id: audit_event_id.clone(),
                            kind: "file_read".to_owned(),
                            ok: false,
                            data: Vec::new(),
                            summary: format!("文件请求被拒绝：{label}"),
                            failure_reason: Some(format!("{label}（source=module；{error_code}）")),
                            error_code: Some(error_code.to_owned()),
                            answered_at_ms: ts_event,
                        });
                    } else {
                        handle.report_result(ResultReport {
                            component: "limit".to_owned(),
                            related_event_id: audit_event_id.clone(),
                            ok: false,
                            summary: format!("远程指令被拒绝：{label}"),
                            failure_reason: Some(format!("{label}（source=module；{error_code}）")),
                            error_code: Some(error_code.to_owned()),
                        });
                    }
                    continue;
                }
                // 文件接口动作只记最终结果（ok/error/denied）；其余远程动作仍在受理时记 accepted。
                let is_file_action = matches!(
                    action,
                    InboundAction::FileRead { .. }
                        | InboundAction::FileWrite { .. }
                        | InboundAction::FileUpload { .. }
                );
                if !is_file_action {
                    audit_log.record_traced(
                        "remote",
                        "module",
                        "atlas:module",
                        audit_action,
                        &audit_target,
                        "accepted",
                        &audit_event_id,
                        &audit_trace_id,
                    );
                }
                match action {
                    InboundAction::ConsoleCommand { event_id, command } => {
                        if command.is_empty()
                            || command.len() > 1024
                            || command.contains('\n')
                            || command.contains('\r')
                        {
                            let reason = "控制台命令为空、超过 1024 字节或含换行";
                            let note = format!("[MCDR] 模块下发控制台命令失败：{reason}");
                            println!("{note}");
                            node_log.write_line(ts_event, &note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                            handle.report_result(ResultReport {
                                component: "console".to_owned(),
                                related_event_id: event_id,
                                ok: false,
                                summary: format!("控制台命令执行失败：{reason}"),
                                failure_reason: Some(reason.to_owned()),
                                error_code: Some("NP.console.invalid_command".to_owned()),
                            });
                            continue;
                        }
                        let note = format!("[MCDR] 模块下发控制台命令：{command}");
                        println!("{note}");
                        node_log.write_line(ts_event, &note);
                        handle.report_log(LogDraft::from_node_message(
                            &note,
                            &handler_name,
                            ts_event,
                        ));
                        let report = match controller.send_server_command(&command) {
                            Ok(()) => ResultReport {
                                component: "console".to_owned(),
                                related_event_id: event_id,
                                ok: true,
                                summary: format!("已执行控制台命令：{command}"),
                                failure_reason: None,
                                error_code: None,
                            },
                            Err(reason) => {
                                let failure =
                                    format!("[MCDR] 模块下发控制台命令失败：{reason}（{command}）");
                                println!("{failure}");
                                node_log.write_line(ts_event, &failure);
                                handle.report_log(LogDraft::from_node_message(
                                    &failure,
                                    &handler_name,
                                    ts_event,
                                ));
                                ResultReport {
                                    component: "console".to_owned(),
                                    related_event_id: event_id,
                                    ok: false,
                                    summary: format!("控制台命令执行失败：{reason}"),
                                    failure_reason: Some(reason.clone()),
                                    error_code: match reason.as_str() {
                                        "服务端未运行" => {
                                            Some("NP.console.server_not_running".to_owned())
                                        }
                                        "写入服务端 stdin 失败" => {
                                            Some("NP.console.send_failed".to_owned())
                                        }
                                        _ => None,
                                    },
                                }
                            }
                        };
                        handle.report_result(report);
                    }
                    InboundAction::ServerControl { event_id, action } => {
                        if !matches!(
                            action.as_str(),
                            "start" | "stop" | "stop_exit" | "exit" | "restart" | "kill"
                        ) {
                            let reason = format!("未知的服务端控制动作 `{action}`");
                            let note = format!("[MCDR] 模块下发服务端控制失败：{reason}");
                            println!("{note}");
                            node_log.write_line(ts_event, &note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                            handle.report_result(ResultReport {
                                component: "console".to_owned(),
                                related_event_id: event_id,
                                ok: false,
                                summary: format!("服务端控制失败：{reason}"),
                                failure_reason: Some(reason),
                                error_code: Some("NP.console.unknown_action".to_owned()),
                            });
                            continue;
                        }
                        let line = format!("!!atlas server {action}");
                        let (ok, messages) =
                            controller.run_builtin_command(&line, gate.as_mut(), now);
                        for message in &messages {
                            println!("{message}");
                            node_log.write_line(ts_event, message);
                            handle.report_log(LogDraft::from_node_message(
                                message,
                                &handler_name,
                                ts_event,
                            ));
                        }
                        let failure_reason: String =
                            messages.join("; ").chars().take(512).collect();
                        handle.report_result(ResultReport {
                            component: "console".to_owned(),
                            related_event_id: event_id,
                            ok,
                            summary: if ok {
                                format!("已执行服务端控制：{action}")
                            } else {
                                format!("服务端控制失败：{action}")
                            },
                            failure_reason: if ok { None } else { Some(failure_reason) },
                            error_code: None,
                        });
                    }
                    InboundAction::Reload { event_id, target } => {
                        if !matches!(target.as_str(), "config" | "permission" | "plugins" | "all") {
                            let reason = format!("未知的热重载目标 `{target}`");
                            let note = format!("[MCDR] 模块下发热重载失败：{reason}");
                            println!("{note}");
                            node_log.write_line(ts_event, &note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                            handle.report_result(ResultReport {
                                component: "console".to_owned(),
                                related_event_id: event_id,
                                ok: false,
                                summary: format!("热重载失败：{reason}"),
                                failure_reason: Some(reason),
                                error_code: Some("NP.console.unknown_reload_target".to_owned()),
                            });
                            continue;
                        }
                        let line = format!("!!atlas reload {target}");
                        let (ok, messages) =
                            controller.run_builtin_command(&line, gate.as_mut(), now);
                        for message in &messages {
                            println!("{message}");
                            node_log.write_line(ts_event, message);
                            handle.report_log(LogDraft::from_node_message(
                                message,
                                &handler_name,
                                ts_event,
                            ));
                        }
                        let failure_reason: String =
                            messages.join("; ").chars().take(512).collect();
                        handle.report_result(ResultReport {
                            component: "console".to_owned(),
                            related_event_id: event_id,
                            ok,
                            summary: if ok {
                                format!("已执行热重载：{target}")
                            } else {
                                format!("热重载失败：{target}")
                            },
                            failure_reason: if ok { None } else { Some(failure_reason) },
                            error_code: None,
                        });
                    }
                    InboundAction::Query {
                        event_id,
                        kind,
                        plugin_id,
                    } => {
                        let answer = build_query_answer(
                            &controller,
                            &plugin_observer,
                            &kind,
                            plugin_id.as_deref(),
                            &event_id,
                            now,
                        );
                        handle.report_query_answer(answer);
                    }
                    InboundAction::PlayerObserve {
                        event_id,
                        action,
                        player,
                        uuid,
                    } => {
                        let answer = build_player_observe_answer(
                            &controller,
                            &event_id,
                            &action,
                            player.as_deref(),
                            uuid.as_deref(),
                            now,
                        );
                        handle.report_query_answer(answer);
                    }
                    InboundAction::BridgeMessage {
                        event_id,
                        message,
                        trace_id,
                    } => {
                        // 跨服消息 → 本地事件（`atlas.bridge_message`，载荷 `text:<message>`），
                        // 经事件总线分发给本地插件与 CLI 打印（FR-EVT-05 / event.bridge@1 原型）；
                        // FR-OPS-08：trace_id（缺省 event_id）写入节点日志与审计（审计已在受理处记录）。
                        let event =
                            Event::new(events::BRIDGE_MESSAGE, EventPayload::Text(message.clone()));
                        let _ = controller.runtime_mut().bus.dispatch(&event);
                        let trace = trace_id.as_deref().unwrap_or(event_id.as_str());
                        let line = audit::bridge_log_line(&message, Some(trace));
                        node_log.write_line(ts_event, &line);
                        let _ = event_id;
                    }
                    InboundAction::PermApply { event_id, payload } => {
                        let write_time = (now / 1000) as i64;
                        let path = controller.runtime().layout.permission_yml();
                        // FR-XS-23：待应用只保留最新载荷；写入失败时保留并在恢复后补写。
                        if pending_permissions.enqueue(payload.clone(), event_id.clone(), now) {
                            let note = format!(
                                "[MCDR] 权限待应用已更新为最新版本（version={}；旧待应用被覆盖，撤销优先）",
                                payload.version
                            );
                            println!("{note}");
                            node_log.write_line(ts_event, &note);
                        }
                        let _ = &path;
                        // Phase 2：经 Hub 桥写入（ConfigService 原子写/历史/审计；保留 PermissionMeta/未知字段）。
                        let push_result = bridge.apply_permission_push(
                            &payload,
                            write_time,
                            "module",
                            "atlas:module",
                            "remote",
                        );
                        match push_result {
                            Ok(()) => {
                                pending_permissions.clear();
                                let note = format!(
                                    "[MCDR] 已收到权限下发（version={}），已写入 permission.yml（待加载生效）",
                                    payload.version
                                );
                                println!("{note}");
                                node_log.write_line(ts_event, &note);
                                handle.report_log(LogDraft::from_node_message(
                                    &note,
                                    &handler_name,
                                    ts_event,
                                ));
                                handle.report_perm(PermReport::Written {
                                    version: payload.version.clone(),
                                    write_time,
                                    summary: format!(
                                        "权限内容已写入 permission.yml（version={}）",
                                        payload.version
                                    ),
                                    related_event_id: Some(event_id),
                                });
                            }
                            Err((error_code, reason)) => {
                                let note = format!("[MCDR] 权限内容写入失败：{reason}");
                                println!("{note}");
                                node_log.write_line(ts_event, &note);
                                handle.report_log(LogDraft::from_node_message(
                                    &note,
                                    &handler_name,
                                    ts_event,
                                ));
                                // 未能原子落盘：不发 perm.written@v1，按 node.error@v1（NP.node.write_failed）上报。
                                handle.report_error(ErrorReport::new(
                                    "perm",
                                    error_code,
                                    format!("权限文件落盘失败：{reason}"),
                                ));
                            }
                        }
                    }
                    InboundAction::FileRead { event_id, payload } => {
                        let workdir = controller.runtime().layout.workdir().to_path_buf();
                        let outcome = file_interface::execute_read(
                            &file_interface_options,
                            &workdir,
                            &payload,
                            &event_id,
                            now,
                        );
                        if let Some(note) = &outcome.note {
                            println!("{note}");
                            node_log.write_line(ts_event, note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                        }
                        audit_log.record_traced(
                            "remote",
                            "module",
                            "atlas:module",
                            audit_action,
                            &outcome.audit_target,
                            outcome.audit_result,
                            &event_id,
                            &event_id,
                        );
                        if let file_interface::FileReply::Answer(answer) = outcome.reply {
                            handle.report_query_answer(answer);
                        }
                    }
                    InboundAction::FileWrite { event_id, payload } => {
                        let workdir = controller.runtime().layout.workdir().to_path_buf();
                        let outcome = file_interface::execute_write(
                            &file_interface_options,
                            &workdir,
                            &payload,
                            &event_id,
                            now,
                        );
                        if let Some(note) = &outcome.note {
                            println!("{note}");
                            node_log.write_line(ts_event, note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                        }
                        audit_log.record_traced(
                            "remote",
                            "module",
                            "atlas:module",
                            audit_action,
                            &outcome.audit_target,
                            outcome.audit_result,
                            &event_id,
                            &event_id,
                        );
                        if let file_interface::FileReply::Result(report) = outcome.reply {
                            handle.report_result(report);
                        }
                    }
                    InboundAction::FileUpload { event_id, payload } => {
                        let workdir = controller.runtime().layout.workdir().to_path_buf();
                        // 用同一 workdir 构造/复用 manager；execute 接受 payload。
                        let _ = workdir;
                        let outcome = file_uploads.execute(&payload, &event_id, now);
                        if let Some(note) = &outcome.note {
                            println!("{note}");
                            node_log.write_line(ts_event, note);
                            handle.report_log(LogDraft::from_node_message(
                                &note,
                                &handler_name,
                                ts_event,
                            ));
                        }
                        audit_log.record_traced(
                            "remote",
                            "module",
                            "atlas:module",
                            audit_action,
                            &outcome.audit_target,
                            outcome.audit_result,
                            &event_id,
                            &event_id,
                        );
                        if let file_interface::FileReply::Result(report) = outcome.reply {
                            handle.report_result(report);
                        }
                    }
                }
            }
        }
        // 外部中断（Ctrl-C / SIGINT / SIGTERM）：按信号序号各处理一次；服务端运行中先走
        // mcdr.server_stop，再走 mcdr.mcdr_stop 退出；被拒绝/超时则节点继续运行，可再次触发重试。
        let signal_count = signal::count();
        if signal::received() && signal_count > handled_signals {
            handled_signals = signal_count;
            println!(
                "[MCDR] 收到中断信号（#{signal_count}），请求停止服务端并退出（mcdr.server_stop → mcdr.mcdr_stop）"
            );
            let messages = controller.request_signal_exit(gate.as_mut(), now);
            for message in messages {
                println!("{message}");
            }
        }
        if controller.should_exit() {
            if let Some(shared) = &health_state {
                if let Ok(mut guard) = shared.lock() {
                    guard.ready = false;
                    guard.shutdown = true;
                }
            }
            break;
        }
        // Phase 2：Configuration Hub watcher（主循环轮询，默认 2s；无独立线程）+ runtime 只读视图刷新。
        let _ = bridge.service().update_runtime_snapshot(
            controller.is_running(),
            controller.server_pid(),
            controller.runtime().online_player_count(),
        );
        let watch_options = bridge.service().options().clone();
        if watch_options.watch_enabled
            && watch_options.watch_interval_seconds > 0
            && last_watch
                .map(|last| {
                    last.elapsed() >= Duration::from_secs(watch_options.watch_interval_seconds)
                })
                .unwrap_or(true)
        {
            last_watch = Some(std::time::Instant::now());
            match bridge.service().watch_tick(&watcher_ctx) {
                Ok(events) => {
                    for event in events {
                        let event_name = event.kind.name();
                        let bus_event = Event::new(event_name, EventPayload::Text(event.to_json()));
                        let report = controller.runtime_mut().bus.dispatch(&bus_event);
                        if report.failed > 0 {
                            eprintln!(
                                "[config] 事件 `{event_name}` 有 {} 个监听器异常",
                                report.failed
                            );
                        }
                    }
                }
                Err(error) => eprintln!("[config] watcher 失败：{error}"),
            }
        }
        // 配置/旧路径写入产生的审计统一在本轮刷入（单一 AuditLog 写者，保持哈希链顺序）。
        audit_queue.flush_into(&mut audit_log);
        thread::sleep(Duration::from_millis(5));
    }

    audit_queue.flush_into(&mut audit_log);
    let code = controller.exit_code();
    if let Some(mut handle) = link_handle.take() {
        handle.shutdown();
    }
    if node_log.write_errors() > 0 || node_log.dropped_lines() > 0 {
        eprintln!(
            "[node-log] 本地日志统计：write_errors={} dropped_lines={} degraded={}",
            node_log.write_errors(),
            node_log.dropped_lines(),
            node_log.degraded()
        );
    }
    println!("[atlas-cli] exit code: {code}");
    code
}

/// 原子写入模块下发的权限内容到派生 `permission.yml`：只覆盖五个等级列表，保留现有
/// `default_level` 与未知字段，头部写来源/版本/写入时刻（先写临时文件再重命名替换）。
///
/// 返回 `Err((error_code, reason))`：现有文件无法解析或写入失败均报 `NP.node.write_failed`。
#[cfg(test)]
pub(crate) fn apply_permission_push(
    path: &std::path::Path,
    payload: &PermissionPayload,
    write_time: i64,
) -> Result<(), (&'static str, String)> {
    let mut file = match std::fs::read_to_string(path) {
        Ok(text) => PermissionFile::parse(&text).map_err(|error| {
            (
                "NP.node.write_failed",
                format!("现有 permission.yml 解析失败（无法保留现有配置）：{error}"),
            )
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PermissionFile::default(),
        Err(error) => {
            return Err((
                "NP.node.write_failed",
                format!("读取现有 permission.yml 失败：{error}"),
            ))
        }
    };
    for level in PermissionLevel::ALL {
        let names = match level {
            PermissionLevel::Owner => &payload.owner,
            PermissionLevel::Admin => &payload.admin,
            PermissionLevel::Helper => &payload.helper,
            PermissionLevel::User => &payload.user,
            PermissionLevel::Guest => &payload.guest,
        };
        *file.list_mut(level) = names.clone();
    }
    file.derived = Some(PermissionMeta {
        source: "module".to_owned(),
        version: payload.version.clone(),
        write_time,
    });
    let yaml = file.to_yaml();
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            return Err((
                "NP.node.write_failed",
                format!("创建权限文件目录失败：{error}"),
            ));
        }
    }
    let tmp = path.with_extension("yml.tmp");
    if let Err(error) = std::fs::write(&tmp, yaml.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err((
            "NP.node.write_failed",
            format!("写入临时权限文件失败：{error}"),
        ));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err((
            "NP.node.write_failed",
            format!("原子替换 permission.yml 失败：{error}"),
        ));
    }
    Ok(())
}

/// 构造玩家观察反馈（`player.observe@v1` → `query.answer@v1`，FR-EVT-07 原型）：在线列表、
/// 玩家名 → UUID、UUID → 玩家名（uuid 来自服务端 `usercache.json`；只读，不含任何处置）。
fn build_player_observe_answer(
    controller: &NodeController,
    event_id: &str,
    action: &str,
    player: Option<&str>,
    uuid: Option<&str>,
    now_ms: u64,
) -> QueryAnswer {
    let answered_at_ms = now_ms as i64;
    let kind = match action {
        "list" => "player_list",
        "uuid" => "player_uuid",
        "name" => "player_name",
        _ => "player_observe",
    };
    let fail = |reason: String, error_code: &'static str| QueryAnswer {
        component: "player".to_owned(),
        related_event_id: event_id.to_owned(),
        kind: kind.to_owned(),
        ok: false,
        data: Vec::new(),
        summary: format!("玩家观察失败：{reason}"),
        failure_reason: Some(reason),
        error_code: Some(error_code.to_owned()),
        answered_at_ms,
    };
    let ok = |data: Vec<(String, Cbor)>| QueryAnswer {
        component: "player".to_owned(),
        related_event_id: event_id.to_owned(),
        kind: kind.to_owned(),
        ok: true,
        data,
        summary: format!("玩家观察：{action}"),
        failure_reason: None,
        error_code: None,
        answered_at_ms,
    };
    let online = controller.runtime().online_players();
    let server_config = controller.runtime().server_process_config();
    let server_dir = server_config
        .cwd
        .unwrap_or_else(|| controller.runtime().layout.workdir().to_path_buf());
    let cache = read_usercache(&server_dir);
    let is_online = |name: &str| {
        online
            .iter()
            .any(|online_name| online_name.eq_ignore_ascii_case(name))
    };
    match action {
        "list" => {
            let players: Vec<Cbor> = online
                .iter()
                .map(|name| {
                    let mut entries: Vec<(String, Cbor)> =
                        vec![("name".to_owned(), Cbor::text(name.clone()))];
                    if let Some(entry) =
                        cache.as_deref().and_then(|items| find_by_name(items, name))
                    {
                        entries.push(("uuid".to_owned(), Cbor::text(entry.uuid.clone())));
                    }
                    Cbor::map(entries)
                })
                .collect();
            ok(vec![
                ("players".to_owned(), Cbor::Array(players)),
                ("players_online".to_owned(), Cbor::UInt(online.len() as u64)),
                (
                    "usercache_available".to_owned(),
                    Cbor::Bool(cache.is_some()),
                ),
            ])
        }
        "uuid" => {
            let Some(player) = player else {
                return fail(
                    "缺少 player 参数".to_owned(),
                    "NP.bus.invalid_player_observe",
                );
            };
            let Some(entries) = cache.as_deref() else {
                return fail(
                    format!("服务端 usercache.json 不存在或不可读，无法解析 `{player}` 的 UUID"),
                    "NP.bus.player_uuid_unavailable",
                );
            };
            let Some(entry) = find_by_name(entries, player) else {
                return fail(
                    format!("usercache.json 中未找到玩家 `{player}`"),
                    "NP.bus.player_not_found",
                );
            };
            ok(vec![
                ("player".to_owned(), Cbor::text(entry.name.clone())),
                ("uuid".to_owned(), Cbor::text(entry.uuid.clone())),
                ("online".to_owned(), Cbor::Bool(is_online(&entry.name))),
            ])
        }
        "name" => {
            let Some(uuid) = uuid else {
                return fail("缺少 uuid 参数".to_owned(), "NP.bus.invalid_player_observe");
            };
            let Some(entries) = cache.as_deref() else {
                return fail(
                    format!("服务端 usercache.json 不存在或不可读，无法解析 UUID `{uuid}`"),
                    "NP.bus.player_uuid_unavailable",
                );
            };
            let Some(entry) = find_by_uuid(entries, uuid) else {
                return fail(
                    format!("usercache.json 中未找到 UUID `{uuid}`"),
                    "NP.bus.player_not_found",
                );
            };
            ok(vec![
                ("uuid".to_owned(), Cbor::text(entry.uuid.clone())),
                ("player".to_owned(), Cbor::text(entry.name.clone())),
                ("online".to_owned(), Cbor::Bool(is_online(&entry.name))),
            ])
        }
        other => fail(
            format!("未知的玩家观察动作 `{other}`"),
            "NP.bus.unknown_player_action",
        ),
    }
}

/// 构造查询反馈（`query.request@v1` → `query.answer@v1`）：运行状态/启动配置/插件配置/插件列表/在线玩家。
fn build_query_answer(
    controller: &NodeController,
    plugins: &SharedPluginHost,
    kind: &str,
    plugin_id: Option<&str>,
    event_id: &str,
    now_ms: u64,
) -> QueryAnswer {
    let answered_at_ms = now_ms as i64;
    let fail = |reason: String, error_code: &'static str| -> QueryAnswer {
        QueryAnswer {
            component: "query".to_owned(),
            related_event_id: event_id.to_owned(),
            kind: kind.to_owned(),
            ok: false,
            data: Vec::new(),
            summary: format!("查询失败：{reason}"),
            failure_reason: Some(reason),
            error_code: Some(error_code.to_owned()),
            answered_at_ms,
        }
    };
    let ok = |data: Vec<(String, Cbor)>| -> QueryAnswer {
        QueryAnswer {
            component: "query".to_owned(),
            related_event_id: event_id.to_owned(),
            kind: kind.to_owned(),
            ok: true,
            data,
            summary: format!("查询反馈：{kind}"),
            failure_reason: None,
            error_code: None,
            answered_at_ms,
        }
    };
    let runtime = controller.runtime();
    let (plugins_loaded, plugins_installed) = plugins.with_host(|host| host.counts());
    match kind {
        "runtime" => {
            let players: Vec<Cbor> = runtime
                .online_players()
                .into_iter()
                .map(Cbor::text)
                .collect();
            let mut data: Vec<(String, Cbor)> = vec![
                (
                    "server_running".to_owned(),
                    Cbor::Bool(controller.is_running()),
                ),
                (
                    "players_online".to_owned(),
                    Cbor::UInt(players.len() as u64),
                ),
                ("online_players".to_owned(), Cbor::Array(players)),
                (
                    "plugins_loaded".to_owned(),
                    Cbor::UInt(plugins_loaded as u64),
                ),
                (
                    "plugins_installed".to_owned(),
                    Cbor::UInt(plugins_installed as u64),
                ),
                (
                    "node_pid".to_owned(),
                    Cbor::UInt(u64::from(std::process::id())),
                ),
                ("version".to_owned(), Cbor::text(ATLAS_VERSION)),
            ];
            if let Some(pid) = controller.server_pid() {
                data.push(("server_pid".to_owned(), Cbor::UInt(u64::from(pid))));
            }
            ok(data)
        }
        "startup_config" => {
            let config = &runtime.config;
            let list = |key: &str| -> Cbor {
                let items: Vec<Cbor> = config
                    .get_list(key)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.as_str().map(Cbor::text))
                            .collect()
                    })
                    .unwrap_or_default();
                Cbor::Array(items)
            };
            ok(vec![
                (
                    "handler".to_owned(),
                    Cbor::text(config.get_str("handler").unwrap_or("")),
                ),
                (
                    "server_start_command".to_owned(),
                    Cbor::text(config.get_str("server_start_command").unwrap_or("")),
                ),
                (
                    "server_stop_command".to_owned(),
                    Cbor::text(config.get_str("server_stop_command").unwrap_or("")),
                ),
                (
                    "working_directory".to_owned(),
                    Cbor::text(config.get_str("working_directory").unwrap_or("")),
                ),
                ("plugin_directories".to_owned(), list("plugin_directories")),
                (
                    "watchdog_threshold".to_owned(),
                    Cbor::UInt(config.get_i64("watchdog_threshold").unwrap_or(0).max(0) as u64),
                ),
                (
                    "log_report_enabled".to_owned(),
                    Cbor::Bool(config.get_bool("log_report.enabled").unwrap_or(false)),
                ),
                (
                    "log_report_max_line_bytes".to_owned(),
                    Cbor::UInt(
                        config
                            .get_i64("log_report.max_line_bytes")
                            .unwrap_or(0)
                            .max(0) as u64,
                    ),
                ),
                (
                    "log_report_max_queue".to_owned(),
                    Cbor::UInt(config.get_i64("log_report.max_queue").unwrap_or(0).max(0) as u64),
                ),
                (
                    "log_report_rate_per_second".to_owned(),
                    Cbor::UInt(
                        config
                            .get_i64("log_report.rate_per_second")
                            .unwrap_or(0)
                            .max(0) as u64,
                    ),
                ),
                (
                    "log_report_privacy_filter".to_owned(),
                    Cbor::Bool(
                        config
                            .get_bool("log_report.privacy_filter")
                            .unwrap_or(false),
                    ),
                ),
                (
                    "log_report_batch_size".to_owned(),
                    Cbor::UInt(config.get_i64("log_report.batch_size").unwrap_or(0).max(0) as u64),
                ),
            ])
        }
        "plugins" => {
            let summaries = plugins.with_host(|host| host.plugin_summaries());
            let items: Vec<Cbor> = summaries
                .iter()
                .map(|summary| {
                    let mut entries: Vec<(String, Cbor)> = vec![
                        ("id".to_owned(), Cbor::text(summary.id.clone())),
                        ("version".to_owned(), Cbor::text(summary.version.clone())),
                        ("state".to_owned(), Cbor::text(summary.state.label())),
                        (
                            "file_name".to_owned(),
                            Cbor::text(summary.file_name.clone()),
                        ),
                        ("enabled".to_owned(), Cbor::Bool(summary.enabled)),
                    ];
                    if let Some(error) = &summary.error {
                        entries.push(("error".to_owned(), Cbor::text(error.clone())));
                    }
                    Cbor::map(entries)
                })
                .collect();
            ok(vec![
                ("plugins".to_owned(), Cbor::Array(items)),
                (
                    "plugins_loaded".to_owned(),
                    Cbor::UInt(plugins_loaded as u64),
                ),
                (
                    "plugins_installed".to_owned(),
                    Cbor::UInt(plugins_installed as u64),
                ),
            ])
        }
        "plugin_config" => {
            let Some(plugin_id) = plugin_id else {
                return fail("缺少 plugin_id".to_owned(), "NP.bus.query_invalid");
            };
            let known = plugins.with_host(|host| {
                host.plugin_summaries()
                    .iter()
                    .any(|summary| summary.id == plugin_id)
            });
            if !known {
                return fail(
                    format!("插件 `{plugin_id}` 不存在"),
                    "NP.bus.plugin_not_found",
                );
            }
            let path = runtime
                .layout
                .config_dir()
                .join(plugin_id)
                .join("config.yml");
            match std::fs::read_to_string(&path) {
                Ok(yaml) => ok(vec![
                    ("plugin_id".to_owned(), Cbor::text(plugin_id)),
                    ("yaml".to_owned(), Cbor::text(yaml)),
                ]),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => fail(
                    format!("插件 `{plugin_id}` 尚无配置文件"),
                    "NP.bus.plugin_config_missing",
                ),
                Err(error) => fail(
                    format!("读取插件 `{plugin_id}` 配置失败：{error}"),
                    "NP.bus.plugin_config_missing",
                ),
            }
        }
        "players" => {
            let players: Vec<Cbor> = runtime
                .online_players()
                .into_iter()
                .map(Cbor::text)
                .collect();
            ok(vec![
                (
                    "players_online".to_owned(),
                    Cbor::UInt(players.len() as u64),
                ),
                ("online_players".to_owned(), Cbor::Array(players)),
            ])
        }
        other => fail(
            format!("未知查询类型 `{other}`"),
            "NP.bus.unknown_query_kind",
        ),
    }
}

/// 读取 stdin 行并送入控制循环；EOF 时线程结束（通道断开）。
fn spawn_console_thread() -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let text = line.trim_end_matches(['\r', '\n']).to_owned();
                    if tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

/// 执行一条 `!!atlas` / `!!help` 内置命令（非内置命令返回退出码 2）。
/// 组合 gate：先问原 gate（模块/默认），放行后再问插件裁决（`atlas_on_gate`）；
/// 插件只能追加拒绝，不能绕过模块拒绝。插件裁决失败按 `gate` 失败记录并沿用原结果。
struct PluginAwareGate {
    inner: Box<dyn GateDecider>,
    plugins: SharedPluginHost,
}

impl GateDecider for PluginAwareGate {
    fn decide(&mut self, event: &str, context: &str, now_ms: u64) -> bool {
        if !self.inner.decide(event, context, now_ms) {
            return false;
        }
        self.plugins
            .with_host(|host| host.gate_decide(event, context))
            .unwrap_or(true)
    }
}

fn cmd_builtin(args: &[String]) -> i32 {
    let dir = dir_arg(args);
    let player = flag_arg(args, "--as-player");
    let mut tokens = Vec::new();
    let mut iter = args.iter().skip(1);
    while let Some(token) = iter.next() {
        match token.as_str() {
            "--dir" | "--as-player" | "--signature-policy" | "--trust" | "--revocation"
            | "--trust-cache-ttl" => {
                let _ = iter.next();
            }
            other => tokens.push(other.to_owned()),
        }
    }
    let line = tokens.join(" ");
    if line.trim().is_empty() {
        eprintln!("atlas-cli cmd: 缺少命令文本，例如 `atlas-cli cmd --dir . !!atlas status`");
        return 2;
    }
    // Phase 2：`cmd` 同样经 Hub 桥（旧写路径收口；审计缓冲到命令末尾统一刷入）。
    let (_bridge, audit_queue) = match hub_bridge::open_hub_bridge(std::path::Path::new(&dir)) {
        Ok(value) => value,
        Err(e) => {
            eprintln!("atlas-cli cmd: {e}");
            return 1;
        }
    };
    let mut runtime = match NodeRuntime::load_with_config_backend(&dir, _bridge.clone()) {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("atlas-cli cmd: {e}");
            return 1;
        }
    };
    let source = match player {
        Some(name) => CommandSource::Player(name),
        None => CommandSource::Console,
    };
    let commands = BuiltinCommands::new();
    let data_quota = match data_quota_from_config(&runtime.config) {
        Ok(quota) => quota,
        Err(error) => {
            eprintln!("atlas-cli cmd: {error}");
            return 1;
        }
    };
    let wasm_runtime = match WasmRuntime::new(WasmRuntimeConfig::default()) {
        Ok(runtime) => runtime.with_data_quota_bytes(data_quota),
        Err(error) => {
            eprintln!("atlas-cli cmd: 初始化 WASM 运行时失败：{error}");
            return 1;
        }
    };
    let signature_workdir = runtime.layout.workdir().to_path_buf();
    let (signature_policy, trust_store, signature_warnings) =
        match signature_options(args, &runtime.config, &signature_workdir) {
            Ok(options) => options,
            Err(error) => {
                eprintln!("atlas-cli cmd: {error}");
                return 1;
            }
        };
    for warning in &signature_warnings {
        eprintln!("atlas-cli cmd: 警告：{warning}");
    }
    if let Err(error) = cleanup_cache_on_start(&runtime.config, &signature_workdir, "cmd") {
        eprintln!("atlas-cli cmd: {error}");
        return 1;
    }
    let mut plugin_host = PluginHost::new(plugin_dirs(&runtime), Box::new(wasm_runtime))
        .with_signature_policy(signature_policy, trust_store)
        .with_config_dir(runtime.layout.config_dir())
        .with_data_dir(runtime.layout.workdir().join("data"))
        .with_http_allowed_hosts(parse_http_allowed_hosts(
            runtime.config.get_str("http_allowed_hosts").unwrap_or(""),
        ))
        .with_file_allowed_roots(parse_path_list(
            runtime.config.get_str("file_allowed_roots").unwrap_or(""),
        ))
        .with_failure_store(runtime.layout.state_dir().join("plugin-failures.log"))
        .with_permissions(runtime.permissions.clone());
    let outcome =
        commands.execute_with_plugins(&mut runtime, &line, source, Some(&mut plugin_host));
    for log in plugin_host.take_logs() {
        print_plugin_log(&log.plugin_id, log.level, &log.message);
    }
    // 插件副作用（如 `plugin reloadall` 时 on_load 调用）：`cmd` 无控制循环/服务端，权限修改直接落盘，
    // 服务端写入给出明确失败提示；定时任务与事件裁决在 `cmd` 中不执行。
    for update in plugin_host.take_permission_updates() {
        if let Some(level) = PermissionLevel::from_u8(update.level) {
            runtime.permissions.set_level(&update.player, level);
            let text = runtime.permissions.to_yaml();
            let actor = format!("plugin:{}", update.plugin_id);
            let principal = format!("atlas:plugin:{}", update.plugin_id);
            let update_source = format!("plugin:{}", update.plugin_id);
            match runtime.persist_permission_text(&text, &actor, &principal, &update_source) {
                Ok(()) => println!(
                    "[MCDR] 插件 `{}` 设置 {} 的权限等级为 {} ({})，并写入 permission.yml",
                    update.plugin_id,
                    update.player,
                    level.name(),
                    level.as_u8()
                ),
                Err(error) => eprintln!(
                    "atlas-cli cmd: 插件 `{}` 设置 {} 权限失败：{error}",
                    update.plugin_id, update.player
                ),
            }
        }
    }
    for write in plugin_host.take_server_writes() {
        eprintln!(
            "atlas-cli cmd: 插件 `{}` 请求写服务端失败：`cmd` 不运行服务端（`{}`）",
            write.plugin_id, write.line
        );
    }
    for event in plugin_host.take_emitted_events() {
        eprintln!(
            "atlas-cli cmd: 插件 `{}` 派发自定义事件 `{}` 在 cmd 中不派发（仅 run；payload 长度 {}）",
            event.plugin_id,
            event.name,
            event.payload.len()
        );
    }
    {
        let audit_result = match &outcome {
            CommandOutcome::Handled { ok: true, .. } => "ok",
            CommandOutcome::Handled { ok: false, .. } => "error",
            CommandOutcome::NotBuiltin => "error",
        };
        let mut audit_log =
            audit::AuditLog::open(&runtime.layout.workdir().to_path_buf(), &runtime.config);
        audit_queue.flush_into(&mut audit_log);
        let target: String = line.trim().chars().take(256).collect();
        audit_log.record(
            "console",
            "console",
            "console",
            "console.command",
            &target,
            audit_result,
            "",
        );
    }
    match outcome {
        CommandOutcome::NotBuiltin => {
            eprintln!(
                "atlas-cli cmd: 不是可执行命令（支持 `!!atlas ...` 与 `!!help`；插件命令需在 `atlas-cli run` 中使用）：{line}"
            );
            2
        }
        CommandOutcome::Handled {
            ok,
            messages,
            server,
        } => {
            for message in messages {
                println!("{message}");
            }
            if let Some(command) = server {
                eprintln!(
                    "atlas-cli cmd: `!!atlas {}` 需要在运行中的控制循环内执行（`atlas-cli run`；`!!atlas server ...` 属于内置命令）",
                    command.name()
                );
                return 1;
            }
            if ok {
                0
            } else {
                1
            }
        }
    }
}

/// 插件包相关子命令：`plugin pack` / `plugin validate`。
fn cmd_plugin(args: &[String]) -> i32 {
    let sub = args.get(1).map(String::as_str);
    // 开发者模式（P30）：插件开发/发布工具（pack/sign/validate）默认隐藏并禁用。
    let plugin_dev_config = developer::read_config(&dir_arg(args));
    let plugin_dev_enabled = developer::is_enabled(plugin_dev_config.as_ref());
    if matches!(sub, Some("pack" | "sign" | "validate")) {
        let feature = format!("plugin {}", sub.unwrap_or(""));
        if !developer::require_dev_only(&feature, plugin_dev_config.as_ref()) {
            return 2;
        }
    }
    match sub {
        Some("pack") => cmd_plugin_pack(args),
        Some("sign") => cmd_plugin_sign(args),
        Some("validate") => cmd_plugin_validate(args),
        _ => {
            if plugin_dev_enabled {
                eprintln!(
                    "usage:\n  atlas-cli plugin pack <source-dir> [--output FILE]\n  atlas-cli plugin sign <source-dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]\n  atlas-cli plugin validate <path>... [--trust FILE] [--policy off|warn|enforce]"
                );
            } else {
                eprintln!(
                    "atlas-cli plugin: 可用子命令（pack/sign/validate）{}",
                    developer::HINT
                );
            }
            2
        }
    }
}

fn cmd_plugin_pack(args: &[String]) -> i32 {
    let Some(source) = args.get(2).filter(|token| !token.starts_with("--")) else {
        eprintln!(
            "atlas-cli plugin pack: 缺少源目录（用法：atlas-cli plugin pack <source-dir> [--output FILE]）"
        );
        return 2;
    };
    let output = flag_arg(args, "--output").unwrap_or_else(|| format!("{source}.atlas"));
    match AtlasPackage::pack_directory(std::path::Path::new(source), std::path::Path::new(&output))
    {
        Ok(package) => {
            println!(
                "packed: {} (id={}, version={}, payload={} bytes)",
                output,
                package.manifest.id,
                package.manifest.version,
                package.payload.len()
            );
            0
        }
        Err(error) => {
            eprintln!("atlas-cli plugin pack: {error}");
            1
        }
    }
}

/// 解析签名校验选项（FR-PLG-16）：
/// - `--signature-policy off|warn|enforce`（覆盖 `config.yml` 的 `signature_policy`；默认 `warn`）；
/// - 信任根：`--trust FILE|URL`（覆盖 `trust_file`）；吊销列表：`--revocation FILE|URL`（覆盖 `revocation_file`）；
/// - 拉取缓存 TTL：`--trust-cache-ttl 秒`（覆盖 `trust_cache_ttl_seconds`，默认 3600；0=总是重新拉取）；
/// - 相对路径相对节点工作目录；URL 经系统 curl 拉取并缓存到 `<workdir>/.atlas/cache/`。
fn signature_options(
    args: &[String],
    config: &atlas_core::config::Config,
    workdir: &std::path::Path,
) -> Result<(SignaturePolicy, TrustStore, Vec<String>), String> {
    let policy = match flag_arg(args, "--signature-policy") {
        Some(text) => SignaturePolicy::parse(&text).map_err(|error| error.to_string())?,
        None => match config.get_str("signature_policy") {
            Some(text) => SignaturePolicy::parse(text).map_err(|error| error.to_string())?,
            None => SignaturePolicy::default(),
        },
    };
    let resolve = |value: &str| -> String {
        if value.starts_with("http://") || value.starts_with("https://") {
            return value.to_owned();
        }
        let path = std::path::Path::new(value);
        if path.is_absolute() {
            value.to_owned()
        } else {
            workdir.join(path).to_string_lossy().into_owned()
        }
    };
    let trust = flag_arg(args, "--trust")
        .or_else(|| config.get_str("trust_file").map(str::to_owned))
        .map(|value| resolve(&value));
    let revocation = flag_arg(args, "--revocation")
        .or_else(|| config.get_str("revocation_file").map(str::to_owned))
        .map(|value| resolve(&value));
    let ttl = match flag_arg(args, "--trust-cache-ttl") {
        Some(text) => text
            .parse::<u64>()
            .map_err(|_| format!("无效的 --trust-cache-ttl `{text}`"))?,
        None => match config.get_str("trust_cache_ttl_seconds") {
            Some(text) => text
                .parse::<u64>()
                .map_err(|_| format!("无效的 trust_cache_ttl_seconds `{text}`"))?,
            None => atlas_plugin::signature::DEFAULT_TRUST_CACHE_TTL_SECONDS,
        },
    };
    let cache_dir = workdir.join(".atlas").join("cache");
    let (store, reports) = load_configured(
        trust.as_deref(),
        revocation.as_deref(),
        Some(&cache_dir),
        ttl,
        unix_now(),
    )
    .map_err(|error| error.to_string())?;
    let warnings = reports
        .into_iter()
        .filter_map(|report| report.warning)
        .collect();
    Ok((policy, store, warnings))
}

/// 读取配置中的单插件数据目录配额（`plugin_data_quota_mb`，默认 16；0=禁用）。
fn data_quota_from_config(config: &atlas_core::config::Config) -> Result<Option<u64>, String> {
    storage::config_quota_mb(config, "plugin_data_quota_mb", 16)
}

/// 启动时清理缓存（`cache_cleanup_on_start` 默认 true；`cache_quota_mb` 默认 32；`cache_max_age_seconds` 默认 7 天）。
fn cleanup_cache_on_start(
    config: &atlas_core::config::Config,
    workdir: &std::path::Path,
    label: &str,
) -> Result<(), String> {
    if !storage::config_bool(config, "cache_cleanup_on_start", true)? {
        return Ok(());
    }
    let quota = storage::config_quota_mb(config, "cache_quota_mb", 32)?;
    let max_age = storage::config_u64(config, "cache_max_age_seconds", 7 * 24 * 3600)?;
    let report = storage::prune_cache(
        &workdir.join(".atlas").join("cache"),
        quota,
        max_age,
        storage::unix_now(),
    );
    if report.removed_files > 0 {
        eprintln!(
            "atlas-cli {label}: 缓存清理：删除 {} 个文件（{} 字节），保留 {} 个文件（{} 字节）",
            report.removed_files, report.removed_bytes, report.kept_files, report.kept_bytes
        );
    }
    Ok(())
}

/// `atlas-cli storage stats|prune [--dir PATH] [--data-orphans]`（FR-CAP-03）。
fn cmd_storage(args: &[String]) -> i32 {
    let workdir = std::path::PathBuf::from(dir_arg(args));
    let config = std::fs::read_to_string(workdir.join("config.yml"))
        .ok()
        .and_then(|text| atlas_core::config::Config::parse(&text).ok())
        .unwrap_or_default();
    let sub = args.get(1).map(String::as_str).unwrap_or("stats");
    let data_root = workdir.join("data");
    let cache_dir = workdir.join(".atlas").join("cache");
    let data_quota = match data_quota_from_config(&config) {
        Ok(quota) => quota,
        Err(error) => {
            eprintln!("atlas-cli storage: {error}");
            return 2;
        }
    };
    let cache_quota = match storage::config_quota_mb(&config, "cache_quota_mb", 32) {
        Ok(quota) => quota,
        Err(error) => {
            eprintln!("atlas-cli storage: {error}");
            return 2;
        }
    };
    let cache_max_age = match storage::config_u64(&config, "cache_max_age_seconds", 7 * 24 * 3600) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("atlas-cli storage: {error}");
            return 2;
        }
    };
    match sub {
        "stats" => {
            let dirs = storage::data_dirs(&data_root);
            let total_files: u64 = dirs.iter().map(|(_, usage)| usage.files).sum();
            let total_bytes: u64 = dirs.iter().map(|(_, usage)| usage.bytes).sum();
            println!("data dir: {}", data_root.display());
            for (id, usage) in &dirs {
                println!("  {}: {} files, {} bytes", id, usage.files, usage.bytes);
            }
            println!(
                "  total: {} files, {} bytes (plugin_data_quota: {})",
                total_files,
                total_bytes,
                match data_quota {
                    Some(bytes) => format!("{} bytes/plugin", bytes),
                    None => "disabled".to_owned(),
                }
            );
            let cache_usage = storage::dir_usage(&cache_dir);
            println!("cache dir: {}", cache_dir.display());
            println!(
                "  {} files, {} bytes (cache_quota: {}, cache_max_age_seconds: {})",
                cache_usage.files,
                cache_usage.bytes,
                match cache_quota {
                    Some(bytes) => format!("{bytes} bytes"),
                    None => "disabled".to_owned(),
                },
                cache_max_age
            );
            0
        }
        "prune" => {
            let report =
                storage::prune_cache(&cache_dir, cache_quota, cache_max_age, storage::unix_now());
            println!(
                "cache: removed {} files ({} bytes), kept {} files ({} bytes)",
                report.removed_files, report.removed_bytes, report.kept_files, report.kept_bytes
            );
            if args.iter().any(|arg| arg == "--data-orphans") {
                let installed = storage::installed_plugin_ids(&workdir.join("plugins"));
                let removed = storage::prune_orphan_data(&data_root, &installed);
                let bytes: u64 = removed.iter().map(|(_, bytes)| *bytes).sum();
                for (id, bytes) in &removed {
                    println!("  removed orphan data: {id} ({bytes} bytes)");
                }
                println!(
                    "data orphans: removed {} dirs ({} bytes)",
                    removed.len(),
                    bytes
                );
            }
            0
        }
        other => {
            eprintln!("atlas-cli storage: 未知子命令 `{other}`（用法：storage stats|prune [--dir PATH] [--data-orphans]）");
            2
        }
    }
}

/// `atlas-cli migrate config [--dir PATH] [--dry-run]`（FR-EVO-02）：
/// 检查/应用 `config.yml` 与 `.atlas/node.yml` 的 schema_version 迁移；默认应用（备份 + 原子替换），
/// `--dry-run` 只报告计划、不改文件。
fn cmd_migrate_config(args: &[String]) -> i32 {
    let workdir = std::path::PathBuf::from(dir_arg(args));
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    if dry_run {
        match atlas_core::migration::inspect_node_files(&workdir) {
            Ok(items) => {
                for (path, from, steps) in items {
                    if steps.is_empty() {
                        println!("{}: schema_version={from}（无需迁移）", path.display());
                    } else {
                        println!(
                            "{}: schema_version={from} → {}（计划 {} 步；--dry-run 不修改）",
                            path.display(),
                            atlas_core::migration::CURRENT_CONFIG_SCHEMA,
                            steps.len()
                        );
                        for step in steps {
                            println!("  - {step}");
                        }
                    }
                }
                0
            }
            Err(error) => {
                eprintln!("atlas-cli migrate config: {error}");
                1
            }
        }
    } else {
        match atlas_core::migration::migrate_node_files(&workdir) {
            Ok(outcomes) => {
                for outcome in outcomes {
                    if outcome.migrated {
                        println!(
                            "{}: schema_version {} → {}（{} 步；备份 {}）",
                            outcome.path.display(),
                            outcome.from,
                            outcome.to,
                            outcome.applied.len(),
                            outcome
                                .backup
                                .as_ref()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "无".to_owned())
                        );
                        for step in &outcome.applied {
                            println!("  - {step}");
                        }
                    } else {
                        println!(
                            "{}: schema_version={}（无需迁移）",
                            outcome.path.display(),
                            outcome.from
                        );
                    }
                }
                0
            }
            Err(error) => {
                eprintln!("atlas-cli migrate config: {error}（原文件未修改）");
                1
            }
        }
    }
}

/// `atlas-cli migrate scan|precheck [--dir PATH] [--plugins PATH] [--output FILE] [--strict]`
/// （FR-EVO-03：静态迁移预检；不加载插件、不启动服务端）。
fn cmd_migrate(args: &[String]) -> i32 {
    let sub = args.get(1).map(String::as_str).unwrap_or("scan");
    if sub == "config" {
        return cmd_migrate_config(args);
    }
    if matches!(sub, "scan" | "precheck") {
        // 开发者模式（P30）：迁移预检静态扫描默认隐藏并禁用；可用 config.yml developer_mode: true 或 CLI/环境变量开启。
        let dev_config = developer::read_config(&dir_arg(args));
        if !developer::require_dev_only(&format!("migrate {sub}"), dev_config.as_ref()) {
            return 2;
        }
    }
    if !matches!(sub, "scan" | "precheck") {
        if developer::is_enabled(None) {
            eprintln!(
                "atlas-cli migrate: 未知子命令 `{sub}`（用法：migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]；migrate config [--dir PATH] [--dry-run]）"
            );
        } else {
            eprintln!(
                "atlas-cli migrate: 未知子命令 `{sub}`（用法：migrate config [--dir PATH] [--dry-run]）"
            );
        }
        return 2;
    }
    let workdir = std::path::PathBuf::from(dir_arg(args));
    let plugins_dir = flag_arg(args, "--plugins")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| workdir.join("plugins"));
    let config = std::fs::read_to_string(workdir.join("config.yml"))
        .ok()
        .and_then(|text| atlas_core::config::Config::parse(&text).ok())
        .unwrap_or_default();
    let policy = migrate::signature_policy_from_config(&config);
    let report = migrate::scan_plugins(&plugins_dir, policy);
    let text = migrate::render_report(&report);
    if let Some(output) = flag_arg(args, "--output") {
        let output_path = std::path::PathBuf::from(&output);
        if let Err(error) = std::fs::write(&output_path, &text) {
            eprintln!(
                "atlas-cli migrate: 写入报告 {} 失败：{error}",
                output_path.display()
            );
            return 2;
        }
        print!("{text}");
        println!("report: {}", output_path.display());
    } else {
        print!("{text}");
    }
    if args.iter().any(|arg| arg == "--strict") && migrate::strict_failed(&report) {
        eprintln!("atlas-cli migrate: --strict：存在 high 风险项，迁移预检未通过");
        return 1;
    }
    0
}

/// `atlas-cli audit tail|verify|export [--dir PATH] [--n N] [--format jsonl|csv] [--output FILE] [--since UNIX] [--until UNIX]`
/// （FR-SEC-01：哈希链审计日志的查看/校验/导出；只读，不修改日志）。

/// `atlas-cli upgrade check|plan|backup|rollback`（FR-EVO-01：升级前自检、可脚本化流程与失败回滚；
/// 不自动升级/替换 `atlas-cli` 进程）。
fn cmd_upgrade(args: &[String]) -> i32 {
    let sub = args.get(1).map(String::as_str).unwrap_or("check");
    let workdir = std::path::PathBuf::from(dir_arg(args));
    let config = std::fs::read_to_string(workdir.join("config.yml"))
        .ok()
        .and_then(|text| atlas_core::config::Config::parse(&text).ok())
        .unwrap_or_default();
    match sub {
        "check" => {
            let target = match flag_arg(args, "--target-protocol") {
                Some(text) => {
                    match atlas_link::handshake::ProtocolVersion::parse(&text) {
                        Some(version) => Some(version),
                        None => {
                            eprintln!("atlas-cli upgrade check: 无效的 --target-protocol `{text}`（例：1.0）");
                            return 2;
                        }
                    }
                }
                None => None,
            };
            let strict = args.iter().any(|arg| arg == "--strict");
            let report = upgrade::check(&workdir, &config, target);
            print!("{}", upgrade::render_check(&report));
            if report.passed(strict) {
                0
            } else {
                if report.blocks() == 0 {
                    eprintln!("atlas-cli upgrade check: --strict：存在 warn 项，自检未通过");
                } else {
                    eprintln!("atlas-cli upgrade check: 存在阻塞项，自检未通过");
                }
                1
            }
        }
        "plan" => {
            print!("{}", upgrade::plan(&workdir));
            0
        }
        "backup" => {
            let Some(output) = flag_arg(args, "--output") else {
                eprintln!("atlas-cli upgrade backup: 缺少 --output DIR");
                return 2;
            };
            let with_plugins = args.iter().any(|arg| arg == "--with-plugins");
            match upgrade::backup(
                &workdir,
                std::path::Path::new(&output),
                with_plugins,
                ATLAS_VERSION,
            ) {
                Ok(manifest) => {
                    println!(
                        "backup: {}（{} 项：{}；atlas {}{}）",
                        output,
                        manifest.files.len(),
                        manifest.files.join(", "),
                        manifest.atlas_version,
                        if manifest.with_plugins {
                            "；含 plugins"
                        } else {
                            ""
                        }
                    );
                    0
                }
                Err(error) => {
                    eprintln!("atlas-cli upgrade backup: {error}");
                    1
                }
            }
        }
        "rollback" => {
            let Some(backup) = flag_arg(args, "--backup") else {
                eprintln!("atlas-cli upgrade rollback: 缺少 --backup DIR");
                return 2;
            };
            let with_plugins = args.iter().any(|arg| arg == "--with-plugins");
            match upgrade::rollback(&workdir, std::path::Path::new(&backup), with_plugins) {
                Ok(restored) => {
                    println!("rollback: 已恢复 {}", restored.join(", "));
                    0
                }
                Err(error) => {
                    eprintln!("atlas-cli upgrade rollback: {error}");
                    1
                }
            }
        }
        other => {
            eprintln!(
                "atlas-cli upgrade: 未知子命令 `{other}`（用法：check|plan|backup|rollback）"
            );
            2
        }
    }
}

fn cmd_audit(args: &[String]) -> i32 {
    let sub = args.get(1).map(String::as_str).unwrap_or("tail");
    let workdir = std::path::PathBuf::from(dir_arg(args));
    match sub {
        "tail" => {
            let count = flag_arg(args, "--n")
                .and_then(|text| text.parse::<usize>().ok())
                .unwrap_or(20);
            let (entries, errors) = audit::read_entries(&workdir, None, None);
            for error in errors {
                eprintln!("atlas-cli audit: {error}");
            }
            let start = entries.len().saturating_sub(count);
            for entry in &entries[start..] {
                println!(
                    "seq={} ts={} source={} actor={} principal={} action={} target={} result={} event_id={} hash={}…",
                    entry.seq,
                    entry.ts,
                    entry.source,
                    entry.actor,
                    entry.principal,
                    entry.action,
                    entry.target,
                    entry.result,
                    entry.event_id,
                    &entry.hash[..16.min(entry.hash.len())]
                );
            }
            println!("entries={}", entries.len());
            0
        }
        "verify" => {
            let logs_dir = workdir.join("logs");
            let report = audit::verify(&logs_dir);
            if report.ok {
                println!(
                    "audit verify: ok（entries={}, segments={}）",
                    report.entries, report.segments
                );
                0
            } else {
                eprintln!(
                    "audit verify: FAILED（entries={}, segments={}）",
                    report.entries, report.segments
                );
                for error in &report.errors {
                    eprintln!("  - {error}");
                }
                1
            }
        }
        "export" => {
            let since = flag_arg(args, "--since").and_then(|text| text.parse::<u64>().ok());
            let until = flag_arg(args, "--until").and_then(|text| text.parse::<u64>().ok());
            let format = flag_arg(args, "--format").unwrap_or_else(|| "jsonl".to_owned());
            let (entries, errors) = audit::read_entries(&workdir, since, until);
            for error in errors {
                eprintln!("atlas-cli audit: {error}");
            }
            let rendered = match audit::render_export(&entries, &format) {
                Ok(text) => text,
                Err(error) => {
                    eprintln!("atlas-cli audit: {error}");
                    return 2;
                }
            };
            if let Some(output) = flag_arg(args, "--output") {
                let path = std::path::PathBuf::from(&output);
                if let Err(error) = std::fs::write(&path, &rendered) {
                    eprintln!("atlas-cli audit: 写入 {} 失败：{error}", path.display());
                    return 2;
                }
                println!("exported: {} entries -> {}", entries.len(), path.display());
            } else {
                print!("{rendered}");
            }
            0
        }
        other => {
            eprintln!(
                "atlas-cli audit: 未知子命令 `{other}`（用法：audit tail|verify|export [--dir PATH]）"
            );
            2
        }
    }
}

fn signature_label(verdict: &atlas_plugin::signature::SignatureVerdict) -> &'static str {
    use atlas_plugin::signature::SignatureVerdict as V;
    match verdict {
        V::Unsigned => "unsigned",
        V::Trusted { .. } => "trusted",
        V::Untrusted { .. } => "untrusted",
        V::Invalid(_) => "invalid",
        V::Revoked { .. } => "revoked",
        V::Expired { .. } => "expired",
        V::NotYetValid { .. } => "not_yet_valid",
    }
}

/// `plugin sign <source-dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]`
/// 用 Ed25519 私钥（`atlas-node-key-v1` 密钥文件格式）签发 `.atlas` v2 包。
fn cmd_plugin_sign(args: &[String]) -> i32 {
    let Some(source) = args.get(2).filter(|token| !token.starts_with("--")) else {
        eprintln!(
            "atlas-cli plugin sign: 缺少源（用法：atlas-cli plugin sign <source-dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]）"
        );
        return 2;
    };
    let Some(key_path) = flag_arg(args, "--key") else {
        eprintln!(
            "atlas-cli plugin sign: 缺少 --key FILE（Ed25519 私钥文件，格式同 `atlas-node-key-v1`；可由 `atlas-cli --link` 生成或自行创建）"
        );
        return 2;
    };
    let identity = match load_private_key(std::path::Path::new(&key_path)) {
        Ok(identity) => identity,
        Err(error) => {
            eprintln!("atlas-cli plugin sign: 读取签名密钥 {key_path} 失败：{error}");
            return 1;
        }
    };
    let package = match AtlasPackage::load(std::path::Path::new(source)) {
        Ok(package) => package,
        Err(error) => {
            eprintln!("atlas-cli plugin sign: {error}");
            return 1;
        }
    };
    let signed_at = match flag_arg(args, "--signed-at") {
        Some(value) => match value.parse::<u64>() {
            Ok(value) => value,
            Err(_) => {
                eprintln!("atlas-cli plugin sign: --signed-at 需要非负整数 Unix 秒");
                return 2;
            }
        },
        None => unix_now(),
    };
    let expires_at = match flag_arg(args, "--expires-at") {
        Some(value) => match value.parse::<u64>() {
            Ok(value) => value,
            Err(_) => {
                eprintln!(
                    "atlas-cli plugin sign: --expires-at 需要非负整数 Unix 秒（0 = 永不过期）"
                );
                return 2;
            }
        },
        None => 0,
    };
    let signed = match package.sign(&identity.seed(), signed_at, expires_at) {
        Ok(signed) => signed,
        Err(error) => {
            eprintln!("atlas-cli plugin sign: {error}");
            return 1;
        }
    };
    let default_output = match source.strip_suffix(".atlas") {
        Some(stem) => format!("{stem}.signed.atlas"),
        None => format!("{source}.signed.atlas"),
    };
    let output = flag_arg(args, "--output").unwrap_or(default_output);
    if let Err(error) = signed.save(std::path::Path::new(&output)) {
        eprintln!("atlas-cli plugin sign: {error}");
        return 1;
    }
    let public_key = identity.public_key_hex();
    println!(
        "signed: {output} (id={}, version={}, signed_at={signed_at}, expires_at={expires_at})",
        signed.manifest.id, signed.manifest.version
    );
    println!("public_key: {public_key}");
    println!("trust entry: trusted {public_key}");
    0
}

fn cmd_plugin_validate(args: &[String]) -> i32 {
    let mut paths: Vec<&String> = Vec::new();
    let mut skip_next = false;
    for token in args.iter().skip(2) {
        if skip_next {
            skip_next = false;
            continue;
        }
        match token.as_str() {
            "--trust" | "--policy" | "--revocation" | "--cache-dir" | "--trust-cache-ttl" => {
                skip_next = true
            }
            other if other.starts_with("--") => {}
            _ => paths.push(token),
        }
    }
    if paths.is_empty() {
        eprintln!("atlas-cli plugin validate: 缺少要校验的插件包或目录");
        return 2;
    }
    let policy = match flag_arg(args, "--policy") {
        Some(text) => match SignaturePolicy::parse(&text) {
            Ok(policy) => policy,
            Err(error) => {
                eprintln!("atlas-cli plugin validate: {error}");
                return 2;
            }
        },
        None => SignaturePolicy::default(),
    };
    let cache_dir = flag_arg(args, "--cache-dir").map(std::path::PathBuf::from);
    let ttl = match flag_arg(args, "--trust-cache-ttl") {
        Some(text) => match text.parse::<u64>() {
            Ok(value) => value,
            Err(_) => {
                eprintln!("atlas-cli plugin validate: 无效的 --trust-cache-ttl `{text}`");
                return 2;
            }
        },
        None => atlas_plugin::signature::DEFAULT_TRUST_CACHE_TTL_SECONDS,
    };
    let trust_store = match load_configured(
        flag_arg(args, "--trust").as_deref(),
        flag_arg(args, "--revocation").as_deref(),
        cache_dir.as_deref(),
        ttl,
        unix_now(),
    ) {
        Ok((store, reports)) => {
            for report in &reports {
                if let Some(warning) = &report.warning {
                    eprintln!("atlas-cli plugin validate: 警告：{warning}");
                }
            }
            store
        }
        Err(error) => {
            eprintln!("atlas-cli plugin validate: {error}");
            return 2;
        }
    };
    let mut failed = false;
    for path in paths {
        match AtlasPackage::load(std::path::Path::new(path)) {
            Ok(package) => {
                let verdict = package.verify(unix_now(), &trust_store);
                let warning = match atlas_plugin::signature::apply_policy(&verdict, policy) {
                    Ok(warning) => warning,
                    Err(error) => {
                        eprintln!("atlas-cli plugin validate: {path}: {error}");
                        failed = true;
                        continue;
                    }
                };
                let manifest = &package.manifest;
                println!(
                    "valid: {path} (id={}, version={}, entry={}, payload={} bytes)",
                    manifest.id,
                    manifest.version,
                    manifest.entry,
                    package.payload.len()
                );
                println!(
                    "  permissions: {}",
                    if manifest.permissions.is_empty() {
                        "（无）".to_owned()
                    } else {
                        manifest.permissions.join(", ")
                    }
                );
                let dependencies: Vec<String> = manifest
                    .dependencies
                    .iter()
                    .map(|dependency| dependency.describe())
                    .collect();
                println!(
                    "  dependencies: {}",
                    if dependencies.is_empty() {
                        "（无）".to_owned()
                    } else {
                        dependencies.join(", ")
                    }
                );
                println!(
                    "  signature: {} ({}) [policy={}]",
                    signature_label(&verdict),
                    verdict.detail(),
                    policy
                );
                if let Some(detail) = warning {
                    println!("  signature warning: {detail}");
                }
            }
            Err(error) => {
                eprintln!("atlas-cli plugin validate: {path}: {error}");
                failed = true;
            }
        }
    }
    if failed {
        1
    } else {
        0
    }
}
