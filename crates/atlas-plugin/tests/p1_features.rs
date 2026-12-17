#![cfg(feature = "wasm-runtime")]
//! P1 ABI 批次测试：周期定时任务、节点运行时快照（server_status/online_players）、
//! 事件时间戳（event_time_ms）与生命周期事件（mcdr.plugin_loaded / mcdr.plugin_unloaded）。

use std::fs;
use std::path::PathBuf;

use atlas_core::event::{events, Event, EventPayload, Info};
use atlas_plugin::host::{PluginHost, RuntimeSnapshot};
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
        .join(format!("atlas-p1-{tag}-{}", std::process::id()));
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

#[test]
fn p1_repeating_timer_fires_until_cancelled() {
    let dir = temp_dir("repeat");
    write_plugin(
        &dir,
        "repeat",
        &["command.register", "task.spawn"],
        &wasm(include_str!("fixtures/p1_repeat.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    let base = host.clock_ms();

    // 9ms 未到；10ms 首次触发；19ms 未到；20ms 第二次；取消后不再触发。
    assert!(host.poll_timers(base + 9).is_empty());
    assert!(host.take_logs().iter().all(|log| log.message != "tick"));
    assert!(host.poll_timers(base + 10).is_empty());
    assert_eq!(
        host.take_logs()
            .iter()
            .filter(|log| log.message == "tick")
            .count(),
        1
    );
    assert!(host.poll_timers(base + 19).is_empty());
    assert!(host.take_logs().iter().all(|log| log.message != "tick"));
    assert!(host.poll_timers(base + 20).is_empty());
    assert_eq!(
        host.take_logs()
            .iter()
            .filter(|log| log.message == "tick")
            .count(),
        1
    );

    let outcome = host
        .execute_command("!!stop", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.messages, vec!["stopped".to_owned()]);
    assert!(host.poll_timers(base + 100).is_empty());
    assert!(host.take_logs().iter().all(|log| log.message != "tick"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_runtime_snapshot_and_event_time() {
    let dir = temp_dir("info");
    write_plugin(
        &dir,
        "info",
        &["command.register", "event.listen"],
        &wasm(include_str!("fixtures/p1_info.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);

    // 默认快照：未运行 / 无 PID / 无在线玩家。
    let outcome = host
        .execute_command("!!p1", "", 4, "console")
        .expect("known");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"running":false,"pid":null,"players_online":0,"online_players":[]}"#.to_owned(),
            "[]".to_owned(),
        ],
        "{outcome:?}"
    );

    // 注入快照（在线玩家按名称排序输出）。
    host.set_runtime_snapshot(&RuntimeSnapshot {
        server_running: true,
        server_pid: Some(4242),
        online_players: vec!["Bob".to_owned(), "Alice".to_owned()],
        player_uuids: Default::default(),
    });
    let outcome = host
        .execute_command("!!p1", "", 4, "console")
        .expect("known");
    assert_eq!(
        outcome.messages,
        vec![
            r#"{"running":true,"pid":4242,"players_online":2,"online_players":["Alice","Bob"]}"#
                .to_owned(),
            r#"["Alice","Bob"]"#.to_owned(),
        ],
        "{outcome:?}"
    );

    // 事件时间：事件回调内 `event_time_ms` > 0（日志 event-time-ok），且事件名/载荷文本可见。
    host.dispatch_event(&Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server("hi")),
    ));
    let logs = host.take_logs();
    let messages: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "info")
        .map(|log| log.message.as_str())
        .collect();
    assert!(messages.contains(&"mcdr.general_info"), "{messages:?}");
    assert!(messages.contains(&"info:hi"), "{messages:?}");
    assert!(messages.contains(&"event-time-ok"), "{messages:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_lifecycle_events_loaded_and_unloaded() {
    let dir = temp_dir("lifecycle");
    write_plugin(
        &dir,
        "obs",
        &["event.listen"],
        &wasm(include_str!("fixtures/event_logger.wat")),
    );
    write_plugin(
        &dir,
        "zz",
        &["event.listen"],
        &wasm(include_str!("fixtures/minimal_listener.wat")),
    );
    let mut host = make_host(&dir);
    assert!(host.reload_all().ok);
    assert_eq!(host.loaded_ids(), vec!["obs", "zz"]);

    // 加载阶段：obs 收到自身与 zz 的 `mcdr.plugin_loaded`（payload `plugin:<id>`）。
    let logs = host.take_logs();
    let obs_messages: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect();
    assert!(
        obs_messages.contains(&"mcdr.plugin_loaded"),
        "{obs_messages:?}"
    );
    assert!(obs_messages.contains(&"plugin:obs"), "{obs_messages:?}");
    assert!(obs_messages.contains(&"plugin:zz"), "{obs_messages:?}");
    assert!(obs_messages.contains(&"event-time-ok"), "{obs_messages:?}");

    // 卸载 zz：obs 收到 `mcdr.plugin_unloaded`（payload `plugin:zz`）。
    assert!(host.unload("zz").ok);
    let logs = host.take_logs();
    let obs_messages: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect();
    assert!(
        obs_messages.contains(&"mcdr.plugin_unloaded"),
        "{obs_messages:?}"
    );
    assert!(obs_messages.contains(&"plugin:zz"), "{obs_messages:?}");

    // 重新加载 zz：obs 再次收到 `mcdr.plugin_loaded`。
    assert!(host.load("zz").ok);
    let logs = host.take_logs();
    let obs_messages: Vec<&str> = logs
        .iter()
        .filter(|log| log.plugin_id == "obs")
        .map(|log| log.message.as_str())
        .collect();
    assert!(
        obs_messages.contains(&"mcdr.plugin_loaded"),
        "{obs_messages:?}"
    );
    assert!(obs_messages.contains(&"plugin:zz"), "{obs_messages:?}");
    let _ = fs::remove_dir_all(&dir);
}
