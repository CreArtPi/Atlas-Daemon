#![cfg(feature = "wasm-runtime")]
//! P0 ABI 批次测试：时钟、配置 JSON/删除、server_write、permission_set、定时任务、动态补全、
//! 事件取消、gate 裁决、失败记录持久化。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{events, Event, EventPayload, Info};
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
        .join(format!("atlas-p0-{tag}-{}", std::process::id()));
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

const INVALID_REGISTRATION_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "atlas")
  (data (i32.const 8) "d")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 5
    i32.const 8
    i32.const 1
    i32.const 0
    call $register
    drop
    i32.const 0))"#;

fn gate_wat(code: i32) -> Vec<u8> {
    wasm(&format!(
        r#"(module
  (memory (export "memory") 1)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_gate") (param i64 i64) (result i32)
    i32.const {code}))"#
    ))
}

#[test]
fn p0_clock_config_json_timer_writes_and_dynamic_completion() {
    let dir = temp_dir("ops");
    write_plugin(
        &dir,
        "p0ops",
        &[
            "command.register",
            "config.read",
            "config.write",
            "permission.write",
            "server.write",
            "task.spawn",
        ],
        &wasm(include_str!("fixtures/p0_ops.wat")),
    );
    let mut host = make_host(&dir);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");

    // on_load：JSON 配置落盘（obj 为嵌套映射 + 列表）；permission_set 入队。
    let config_path = dir.join("config").join("p0ops").join("config.yml");
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(config_text.contains("obj:"), "{config_text}");
    assert!(config_text.contains("b: x"), "{config_text}");
    let updates = host.take_permission_updates();
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0].plugin_id, "p0ops");
    assert_eq!(updates[0].player, "Bob");
    assert_eq!(updates[0].level, 3);

    // 定时任务：0ms 任务触发一次写 `timer-ok`；1000ms 任务已被 on_load 取消（不会出现）。
    let base = host.clock_ms();
    assert!(base > 0);
    let timer_lines = host.poll_timers(base + 1);
    assert!(timer_lines.is_empty(), "{timer_lines:?}");
    let logs = host.take_logs();
    assert_eq!(
        logs.iter().filter(|log| log.message == "timer-ok").count(),
        1,
        "{logs:?}"
    );
    assert!(!logs.iter().any(|log| log.message == "never"), "{logs:?}");

    // 命令：now_ms 有效（clock-ok 日志）；config_get_json/config_remove；server_write；permission_set。
    let outcome = host
        .execute_command("!!ops", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"a":[1,2],"b":"x"}"#.to_owned(),
            "removed".to_owned(),
            "ops-done".to_owned(),
        ],
        "{outcome:?}"
    );
    let logs = host.take_logs();
    assert!(
        logs.iter().any(|log| log.message == "clock-ok"),
        "clock={logs:?}"
    );
    let writes = host.take_server_writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].plugin_id, "p0ops");
    assert_eq!(writes[0].line, "say hi");
    let updates = host.take_permission_updates();
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0].player, "Bob");
    assert_eq!(updates[0].level, 3);
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(!config_text.contains("obj:"), "{config_text}");

    // 动态补全（`atlas_on_complete` 优先于静态 spec；本插件无 spec，返回回调候选）。
    assert_eq!(
        host.suggest_args("!!dyn", "A"),
        vec!["Alice".to_owned(), "Bob".to_owned()]
    );
    assert_eq!(
        host.suggest_args("!!dyn", ""),
        vec!["Alice".to_owned(), "Bob".to_owned()]
    );
    // 未注册触发词 → 空。
    assert!(host.suggest_args("!!nope", "").is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_missing_permissions_are_denied_and_recorded() {
    let dir = temp_dir("noperm");
    write_plugin(
        &dir,
        "p0ops",
        &["command.register", "config.read", "config.write"],
        &wasm(include_str!("fixtures/p0_ops.wat")),
    );
    let mut host = make_host(&dir);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");

    // on_load：schedule/cancel 缺 `task.spawn`、permission_set 缺 `permission.write` → permission 失败。
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("task.spawn")
                && failure.message.contains("schedule")
        }),
        "{failures:?}"
    );
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission" && failure.message.contains("permission.write")
        }),
        "{failures:?}"
    );
    assert!(host.take_permission_updates().is_empty());

    // 0ms 任务因权限不足未入队：poll 不触发回调。
    let base = host.clock_ms();
    assert!(host.poll_timers(base + 1).is_empty());
    assert!(host.take_logs().iter().all(|log| log.message != "timer-ok"));

    // 命令：config JSON 仍可用；server_write/permission_set 被拒且入队为空。
    let outcome = host
        .execute_command("!!ops", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"a":[1,2],"b":"x"}"#.to_owned(),
            "removed".to_owned(),
            "ops-done".to_owned(),
        ]
    );
    assert!(host.take_server_writes().is_empty());
    assert!(host.take_permission_updates().is_empty());
    let failures = host.failures().to_vec();
    assert!(
        failures.iter().any(|failure| {
            failure.stage == "permission"
                && failure.message.contains("server.write")
                && failure.message.contains("server_write")
        }),
        "{failures:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_event_cancel_stops_later_plugins_for_that_event() {
    let dir = temp_dir("cancel");
    write_plugin(
        &dir,
        "cancel",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_cancel.wat")),
    );
    write_plugin(
        &dir,
        "observer",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_observer.wat")),
    );
    let mut host = make_host(&dir);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["cancel", "observer"]);
    // 加载期间 cancel 插件也会取消生命周期事件 mcdr.plugin_loaded 的后续分发（observer 收不到）；
    // 清空初始记录，再验证普通事件。
    let initial_cancelled = host.take_cancelled_events();
    assert!(
        initial_cancelled
            .iter()
            .any(|(id, event)| id == "cancel" && event == "mcdr.plugin_loaded"),
        "{initial_cancelled:?}"
    );
    let _ = host.take_logs();

    let event = Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server("hello")),
    );
    host.dispatch_event(&event);

    // observer 在 cancel 之后加载，不应收到被取消的事件。
    let logs = host.take_logs();
    assert!(
        !logs.iter().any(|log| log.plugin_id == "observer"),
        "logs={logs:?}"
    );
    assert_eq!(
        host.take_cancelled_events(),
        vec![("cancel".to_owned(), "mcdr.general_info".to_owned())]
    );

    // 未取消的事件（无插件处理该事件时仍会分发）再次验证取消记录取走后为空。
    host.dispatch_event(&event);
    assert_eq!(
        host.take_cancelled_events(),
        vec![("cancel".to_owned(), "mcdr.general_info".to_owned())]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_gate_plugin_decisions_and_invalid_code_failure() {
    // 拒绝。
    let dir = temp_dir("gate-deny");
    write_plugin(
        &dir,
        "gate",
        &["gate.decide"],
        &wasm(include_str!("fixtures/gate_deny.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert_eq!(
        host.gate_decide("mcdr.server_start_pre", "ctx"),
        Some(false)
    );
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    assert!(host
        .take_logs()
        .iter()
        .any(|log| log.plugin_id == "gate" && log.message == "gate-denied"));
    let _ = fs::remove_dir_all(&dir);

    // 放行 / 弃权。
    for (tag, code, expected) in [("gate-allow", 0, Some(true)), ("gate-abstain", 2, None)] {
        let dir = temp_dir(tag);
        write_plugin(&dir, "gate", &["gate.decide"], &gate_wat(code));
        let mut host = make_host(&dir);
        assert!(host.reload_all().ok);
        assert_eq!(host.gate_decide("mcdr.server_start_pre", "ctx"), expected);
        assert!(host.failures().is_empty(), "{:?}", host.failures());
        let _ = fs::remove_dir_all(&dir);
    }

    // 非法返回码（9）→ 记 `gate` 失败，结果 None（沿用原 gate）。
    let dir = temp_dir("gate-invalid");
    write_plugin(&dir, "gate", &["gate.decide"], &gate_wat(9));
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert_eq!(host.gate_decide("mcdr.server_start_pre", "ctx"), None);
    assert!(
        host.failures()
            .iter()
            .any(|failure| failure.stage == "gate" && failure.message.contains("非法码 9")),
        "{:?}",
        host.failures()
    );
    let _ = fs::remove_dir_all(&dir);

    // 未声明 `gate.decide` 的插件：其 `atlas_on_gate` 不被调用（无失败、无裁决）。
    let dir = temp_dir("gate-noperm");
    write_plugin(
        &dir,
        "gate",
        &[],
        &wasm(include_str!("fixtures/gate_deny.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert_eq!(host.gate_decide("mcdr.server_start_pre", "ctx"), None);
    assert!(host.failures().is_empty(), "{:?}", host.failures());
    assert!(!host
        .take_logs()
        .iter()
        .any(|log| log.message == "gate-denied"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_failure_records_persist_across_host_restart() {
    let dir = temp_dir("failure-store");
    write_plugin(
        &dir,
        "bad",
        &["command.register"],
        &wasm(INVALID_REGISTRATION_WAT),
    );
    let store = dir.join("state").join("plugin-failures.log");

    let mut first = make_host(&dir).with_failure_store(store.clone());
    assert!(first.reload_all().ok);
    let first_count = first.failures().len();
    assert!(first_count >= 1, "{:?}", first.failures());
    assert!(
        first
            .failures()
            .iter()
            .any(|failure| failure.stage == "command" && failure.message.contains("!!atlas")),
        "{:?}",
        first.failures()
    );
    let saved = fs::read_to_string(&store).unwrap();
    assert_eq!(saved.lines().count(), first_count, "{saved}");
    drop(first);

    // 重启：历史失败被加载，但 `historical_failure_count` 与新增失败可区分。
    let mut second = make_host(&dir).with_failure_store(store.clone());
    assert_eq!(second.historical_failure_count(), first_count);
    assert_eq!(second.failures().len(), first_count);
    assert!(
        second
            .failures()
            .iter()
            .any(|failure| failure.message.contains("!!atlas")),
        "{:?}",
        second.failures()
    );
    assert!(second.reload_all().ok);
    let second_count = second.failures().len();
    assert_eq!(second_count, first_count + 1, "{:?}", second.failures());
    assert!(second.historical_failure_count() < second_count);
    let saved = fs::read_to_string(&store).unwrap();
    assert_eq!(saved.lines().count(), second_count);
    drop(second);

    let third = make_host(&dir).with_failure_store(store);
    assert_eq!(third.historical_failure_count(), second_count);
    assert_eq!(third.failures().len(), second_count);
    let _ = fs::remove_dir_all(&dir);
}
