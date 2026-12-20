#![cfg(feature = "wasm-runtime")]
//! WASM 执行器（`WasmRuntime`）测试：原型 ABI v1、日志/句柄、配额、trap 重建与宿主集成。

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload, Info};
use atlas_plugin::host::{PluginHost, PluginRuntime};
use atlas_plugin::manifest::{PluginManifest, Version};
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn wasm(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("valid WAT")
}

fn manifest(id: &str) -> PluginManifest {
    PluginManifest::new(
        id,
        Version::new(1, 0, 0),
        "plugin.wasm",
        vec!["event.listen".to_owned()],
        vec![],
    )
    .unwrap()
}

fn info_event(message: &str) -> Event {
    Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server(message)),
    )
}

fn default_runtime() -> WasmRuntime {
    WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()
}

const MINIMAL_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))"#;

/// 记录事件：把载荷与事件名复制到线性内存并 `atlas.log`（level 0 / 1）。
const RECORD_WAT: &str = r#"(module
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param $name i64) (param $payload i64) (result i32)
    (local $len i32)
    local.get $payload
    call $handle_len
    local.set $len
    local.get $len
    i32.const 0
    i32.lt_s
    if
      i32.const -10
      return
    end
    local.get $payload
    i32.const 0
    i32.const 0
    local.get $len
    call $handle_read
    drop
    i32.const 0
    i32.const 0
    local.get $len
    call $log
    drop
    local.get $name
    call $handle_len
    local.set $len
    local.get $name
    i32.const 0
    i32.const 4096
    local.get $len
    call $handle_read
    drop
    i32.const 1
    i32.const 4096
    local.get $len
    call $log
    drop
    i32.const 0))"#;

/// 载荷是 `none`（长度 4）时触发 `unreachable` trap；否则记录载荷并成功返回。
const TRAP_ON_NONE_WAT: &str = r#"(module
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param $name i64) (param $payload i64) (result i32)
    (local $len i32)
    local.get $payload
    call $handle_len
    local.set $len
    local.get $len
    i32.const 4
    i32.eq
    if
      unreachable
    end
    local.get $payload
    i32.const 0
    i32.const 0
    local.get $len
    call $handle_read
    drop
    i32.const 0
    i32.const 0
    local.get $len
    call $log
    drop
    i32.const 0))"#;

/// 无界循环（用于 fuel / epoch 配额）。
const SPIN_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (loop $l
      br $l)
    i32.const 0))"#;

/// 尝试 `memory.grow(100)`：若被配额拒绝（返回 -1）则返回 0，否则返回 1。
const GROW_WAT: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (i32.eqz
      (i32.eq
        (memory.grow (i32.const 100))
        (i32.const -1)))))"#;

/// 无效句柄应返回 -1（`handle_len(99)`）；否则返回 1。
const BAD_HANDLE_WAT: &str = r#"(module
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (i32.eqz
      (i32.eq
        (call $handle_len (i64.const 99))
        (i32.const -1)))))"#;

const RETURN_CODE_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 7))"#;

const ON_LOAD_FAIL_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 5))"#;

const ON_LOAD_UNLOAD_OK_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0)
  (func (export "atlas_on_unload") (result i32)
    i32.const 0))"#;

const ON_UNLOAD_FAIL_WAT: &str = r#"(module
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_unload") (result i32)
    i32.const 5))"#;

const NO_EVENT_EXPORT_WAT: &str = r#"(module
  (func (export "something_else") (result i32)
    i32.const 0))"#;

/// 带 `start` 函数的模块：实例化时执行一段循环（Rust cdylib 的构造器类比）。
/// 实例化阶段必须已设置 fuel 预算，否则会以 `OutOfFuel` 失败。
const START_FUNCTION_WAT: &str = r#"(module
  (func $init
    (local $i i32)
    (loop $l
      local.get $i
      i32.const 1
      i32.add
      local.set $i
      local.get $i
      i32.const 1000
      i32.lt_s
      br_if $l))
  (start $init)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))"#;

#[test]
fn executes_wasm_and_records_payload_text_and_logs() {
    let mut runtime = default_runtime();
    runtime
        .load(&manifest("minimal"), &wasm(MINIMAL_WAT))
        .unwrap();
    runtime.on_event("minimal", &info_event("hi")).unwrap();
    assert_eq!(runtime.stats().loads, 1);
    assert_eq!(runtime.stats().events_ok, 1);
    assert_eq!(runtime.stats().events_failed, 0);

    // 记录型插件：事件名与载荷文本经句柄读取后写日志。
    runtime
        .load(&manifest("recorder"), &wasm(RECORD_WAT))
        .unwrap();
    runtime.on_event("recorder", &info_event("hello")).unwrap();
    let logs = runtime.take_logs();
    // minimal 不写日志；recorder 写两条（载荷 + 事件名）。
    assert_eq!(logs.len(), 2, "logs={logs:?}");
    assert_eq!(logs[0].plugin_id, "recorder");
    assert_eq!(logs[0].level, 0);
    assert_eq!(logs[0].message, "info:hello");
    assert_eq!(logs[1].level, 1);
    assert_eq!(logs[1].message, "mcdr.general_info");

    // 各类事件载荷文本（原型 ABI v1）。
    let cases: [(&str, Event, &str); 4] = [
        (
            "player",
            Event::new(
                events::PLAYER_JOINED,
                EventPayload::Player {
                    name: "Alice".to_owned(),
                },
            ),
            "player:Alice",
        ),
        (
            "text",
            Event::new(events::USER_INFO, EventPayload::Text("raw text".to_owned())),
            "text:raw text",
        ),
        (
            "plugin",
            Event::new(
                events::PLUGIN_LOADED,
                EventPayload::Plugin {
                    id: "demo".to_owned(),
                },
            ),
            "plugin:demo",
        ),
        (
            "none",
            Event::new(events::SERVER_START, EventPayload::None),
            "none",
        ),
    ];
    for (_, event, expected) in &cases {
        runtime.on_event("recorder", event).unwrap();
        let logs = runtime.take_logs();
        assert_eq!(logs[0].message, *expected, "event={}", event.name);
    }
    assert_eq!(runtime.stats().events_ok, 1 + 1 + cases.len() as u64);
    assert!(runtime.logs().is_empty(), "take_logs 应清空");

    // 卸载后不再有实例与日志。
    runtime.unload("recorder").unwrap();
    assert_eq!(runtime.stats().unloads, 1);
    assert_eq!(runtime.loaded_ids(), vec!["minimal"]);
    assert!(runtime.on_event("recorder", &info_event("x")).is_err());
    let _ = default_runtime();
}

#[test]
fn start_function_runs_with_quota_budget() {
    // start 函数在实例化阶段执行：fuel/epoch 预算必须已就位（Rust cdylib 的构造器依赖这一点）。
    let mut runtime = default_runtime();
    runtime
        .load(&manifest("ctor"), &wasm(START_FUNCTION_WAT))
        .unwrap();
    assert_eq!(runtime.loaded_ids(), vec!["ctor"]);
    runtime.on_event("ctor", &info_event("x")).unwrap();
    assert_eq!(runtime.stats().loads, 1);
    assert_eq!(runtime.stats().events_ok, 1);
    assert_eq!(runtime.stats().traps, 0);
}

#[test]
fn load_errors_missing_exports_invalid_bytes_and_duplicates() {
    let mut runtime = default_runtime();

    // 非法 wasm 字节。
    let error = runtime
        .load(&manifest("bad"), b"not a wasm module")
        .unwrap_err();
    assert!(
        error.to_string().contains("WASM") || error.to_string().contains("编译"),
        "error={error}"
    );
    assert_eq!(runtime.stats().loads, 0);

    // 缺少必需导出。
    let error = runtime
        .load(&manifest("no_export"), &wasm(NO_EVENT_EXPORT_WAT))
        .unwrap_err();
    assert!(
        error.to_string().contains("atlas_on_event"),
        "error={error}"
    );

    // 正常加载 + 重复加载。
    runtime
        .load(&manifest("minimal"), &wasm(MINIMAL_WAT))
        .unwrap();
    let error = runtime
        .load(&manifest("minimal"), &wasm(MINIMAL_WAT))
        .unwrap_err();
    assert!(error.to_string().contains("已加载"), "error={error}");

    // 未知插件的事件/卸载。
    let error = runtime.on_event("ghost", &info_event("x")).unwrap_err();
    assert!(error.to_string().contains("未加载"), "error={error}");
    let error = runtime.unload("ghost").unwrap_err();
    assert!(error.to_string().contains("未加载"), "error={error}");
    assert_eq!(runtime.loaded_ids(), vec!["minimal"]);
}

#[test]
fn error_codes_on_load_and_on_unload() {
    let mut runtime = default_runtime();

    // on_load 返回非零：加载失败，实例不保留。
    let error = runtime
        .load(&manifest("bad_load"), &wasm(ON_LOAD_FAIL_WAT))
        .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("atlas_on_load") && message.contains("错误码 5"),
        "error={error}"
    );
    assert!(runtime.loaded_ids().is_empty());
    assert_eq!(runtime.stats().loads, 0);

    // on_event 返回非零：错误码透传；不计为 trap、不重建。
    runtime
        .load(&manifest("code"), &wasm(RETURN_CODE_WAT))
        .unwrap();
    let error = runtime.on_event("code", &info_event("x")).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("错误码 7"), "error={error}");
    assert_eq!(runtime.stats().events_failed, 1);
    assert_eq!(runtime.stats().traps, 0);
    assert_eq!(runtime.stats().rebuilds, 0);

    // on_load / on_unload 均成功。
    runtime
        .load(&manifest("lifecycle"), &wasm(ON_LOAD_UNLOAD_OK_WAT))
        .unwrap();
    runtime.on_event("lifecycle", &info_event("x")).unwrap();
    runtime.unload("lifecycle").unwrap();

    // on_unload 返回非零：卸载报错，但实例已移除（避免残留半卸载状态）。
    runtime
        .load(&manifest("bad_unload"), &wasm(ON_UNLOAD_FAIL_WAT))
        .unwrap();
    let error = runtime.unload("bad_unload").unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("atlas_on_unload") && message.contains("错误码 5"),
        "error={error}"
    );
    assert!(!runtime.loaded_ids().contains(&"bad_unload"));
    let error = runtime
        .on_event("bad_unload", &info_event("x"))
        .unwrap_err();
    assert!(error.to_string().contains("未加载"), "error={error}");
}

#[test]
fn trap_is_isolated_and_instance_rebuilds_lazily() {
    let mut runtime = default_runtime();
    runtime
        .load(&manifest("trap"), &wasm(TRAP_ON_NONE_WAT))
        .unwrap();
    runtime.load(&manifest("calm"), &wasm(MINIMAL_WAT)).unwrap();

    // `none` 载荷触发 trap：错误带 trap 类型；计数正确。
    let none_event = Event::new(events::SERVER_START, EventPayload::None);
    let error = runtime.on_event("trap", &none_event).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("trap") && message.contains("Unreachable"),
        "error={error}"
    );
    assert_eq!(runtime.stats().traps, 1);
    assert_eq!(runtime.stats().events_failed, 1);
    assert_eq!(runtime.stats().rebuilds, 0, "重建应惰性发生在下一次调用");

    // 同一次事件分发中，另一插件不受影响。
    runtime.on_event("calm", &none_event).unwrap();

    // 下一次调用：先重建实例（状态重置），再成功执行；记录日志。
    runtime.on_event("trap", &info_event("recovered")).unwrap();
    assert_eq!(runtime.stats().rebuilds, 1);
    assert_eq!(runtime.stats().events_ok, 2);
    let logs = runtime.take_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].message, "info:recovered");

    // trap 计数随时间累积；宿主仍可继续使用。
    let error = runtime.on_event("trap", &none_event).unwrap_err();
    assert!(error.to_string().contains("trap"), "error={error}");
    assert_eq!(runtime.stats().traps, 2);
    runtime.on_event("trap", &info_event("again")).unwrap();
    assert_eq!(runtime.stats().rebuilds, 2);
}

#[test]
fn fuel_and_epoch_quotas_stop_unbounded_loops() {
    // fuel：预算 50,000,000 应很快耗尽（S0 实测 5,000,000 ≈ 0.87 ms）。
    // 把 epoch deadline 调得足够大，避免高负载下墙钟看门狗先于 fuel 触发（两种配额都有效，
    // 但本段要断言的是 fuel 路径）。
    let mut runtime = WasmRuntime::new(WasmRuntimeConfig {
        epoch_deadline_ticks: 100_000,
        ..WasmRuntimeConfig::default()
    })
    .unwrap();
    runtime.load(&manifest("spin"), &wasm(SPIN_WAT)).unwrap();
    let started = Instant::now();
    let error = runtime.on_event("spin", &info_event("x")).unwrap_err();
    let elapsed = started.elapsed();
    let message = error.to_string();
    assert!(
        message.contains("trap") && message.contains("OutOfFuel"),
        "error={error}"
    );
    assert!(elapsed < Duration::from_secs(5), "elapsed={elapsed:?}");
    assert_eq!(runtime.stats().traps, 1);

    // 下一次调用先重建实例；仍会耗尽 fuel（配额持续生效）。
    let error = runtime.on_event("spin", &info_event("x")).unwrap_err();
    assert!(error.to_string().contains("OutOfFuel"), "error={error}");
    assert_eq!(runtime.stats().rebuilds, 1);
    assert_eq!(runtime.stats().traps, 2);

    // epoch：把 fuel 预算调大，让墙钟看门狗（tick=5ms、deadline=2）先触发。
    let mut runtime = WasmRuntime::new(WasmRuntimeConfig {
        fuel_per_call: 1_000_000_000_000,
        epoch_tick_ms: 5,
        epoch_deadline_ticks: 2,
        ..WasmRuntimeConfig::default()
    })
    .unwrap();
    runtime.load(&manifest("spin"), &wasm(SPIN_WAT)).unwrap();
    let started = Instant::now();
    let error = runtime.on_event("spin", &info_event("x")).unwrap_err();
    let elapsed = started.elapsed();
    let message = error.to_string();
    assert!(
        message.contains("trap") && message.contains("Interrupt"),
        "error={error}"
    );
    assert!(
        elapsed >= Duration::from_millis(1) && elapsed < Duration::from_secs(2),
        "elapsed={elapsed:?}"
    );
    assert_eq!(runtime.stats().traps, 1);
}

#[test]
fn memory_limit_and_handle_quota_are_enforced() {
    // 内存上限 2 页：插件 memory.grow(100) 被拒绝（返回 -1），插件据此返回 0（成功）。
    let mut tight = WasmRuntime::new(WasmRuntimeConfig {
        memory_limit_bytes: 2 * 65536,
        ..WasmRuntimeConfig::default()
    })
    .unwrap();
    tight.load(&manifest("grow"), &wasm(GROW_WAT)).unwrap();
    tight.on_event("grow", &info_event("x")).unwrap();
    assert_eq!(tight.stats().events_ok, 1);

    // 内存上限 128 页：grow 成功，插件返回 1 → 作为错误码上报。
    let mut loose = WasmRuntime::new(WasmRuntimeConfig {
        memory_limit_bytes: 128 * 65536,
        ..WasmRuntimeConfig::default()
    })
    .unwrap();
    loose.load(&manifest("grow"), &wasm(GROW_WAT)).unwrap();
    let error = loose.on_event("grow", &info_event("x")).unwrap_err();
    assert!(error.to_string().contains("错误码 1"), "error={error}");

    // 句柄配额：事件回调固定需要 2 个句柄；上限 1 时拒绝并计入失败。
    let handles = WasmRuntime::new(WasmRuntimeConfig {
        max_handles: 1,
        ..WasmRuntimeConfig::default()
    })
    .unwrap_err();
    assert!(handles.to_string().contains("句柄"), "error={handles}");
    // max_handles = 2 可用；无效句柄按 ABI 返回 -1，插件据此成功返回 0。
    let mut handles = WasmRuntime::new(WasmRuntimeConfig {
        max_handles: 2,
        ..WasmRuntimeConfig::default()
    })
    .unwrap();
    handles
        .load(&manifest("bad_handle"), &wasm(BAD_HANDLE_WAT))
        .unwrap();
    handles.on_event("bad_handle", &info_event("x")).unwrap();
    assert_eq!(handles.stats().events_ok, 1);
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-plugin-wasm-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_dev_plugin_with_permissions(
    dir: &PathBuf,
    id: &str,
    dependencies: &[&str],
    permissions: &[&str],
    wasm_bytes: &[u8],
) {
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
    if dependencies.is_empty() {
        yaml.push_str("dependencies: []\n");
    } else {
        yaml.push_str("dependencies:\n");
        for dep in dependencies {
            yaml.push_str(&format!("  - \"{dep}\"\n"));
        }
    }
    fs::write(plugin_dir.join("manifest.yml"), yaml).unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), wasm_bytes).unwrap();
}

fn write_dev_plugin(dir: &PathBuf, id: &str, dependencies: &[&str], wasm_bytes: &[u8]) {
    write_dev_plugin_with_permissions(dir, id, dependencies, &["event.listen"], wasm_bytes);
}

/// 命令插件：`atlas_on_load` 注册 `ping`（level 0）与 `adm`（level 3）；`atlas_on_command` 回复 `cmd-ok`。
const COMMAND_PLUGIN_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "ping")
  (data (i32.const 8) "reply pong")
  (data (i32.const 24) "adm")
  (data (i32.const 32) "admin command")
  (data (i32.const 48) "cmd-ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 10
    i32.const 0
    call $register
    drop
    i32.const 24
    i32.const 3
    i32.const 32
    i32.const 13
    i32.const 3
    call $register
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 48
    i32.const 6
    call $reply
    drop
    i32.const 0))"#;

/// 旧 ABI（默认前缀 `!!`）注册：`!!atlas`（内置命名空间）、`!!help`（内置保留）、`Bad`（大写非法）
/// 均被拒绝；`ok` 合法但未导出 `atlas_on_command`。
const INVALID_COMMANDS_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "atlas")
  (data (i32.const 8) "d")
  (data (i32.const 12) "Bad")
  (data (i32.const 16) "d")
  (data (i32.const 20) "help")
  (data (i32.const 28) "ok")
  (data (i32.const 32) "d")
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
    i32.const 12
    i32.const 3
    i32.const 16
    i32.const 1
    i32.const 0
    call $register
    drop
    i32.const 20
    i32.const 4
    i32.const 24
    i32.const 1
    i32.const 0
    call $register
    drop
    i32.const 28
    i32.const 2
    i32.const 32
    i32.const 1
    i32.const 0
    call $register
    drop
    i32.const 0))"#;

/// `atlas_on_load` 写 info `boot-ok`；`atlas_on_event` 写 warn `evt-ok`。
const LOG_ON_LOAD_AND_EVENT_WAT: &str = r#"(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot-ok")
  (data (i32.const 8) "evt-ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 0
    i32.const 7
    call $log
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 1
    i32.const 8
    i32.const 6
    call $log
    drop
    i32.const 0))"#;

#[test]
fn wasm_plugin_logs_are_collected_by_host() {
    let dir = temp_dir("host-logs");
    write_dev_plugin(&dir, "logger", &[], &wasm(LOG_ON_LOAD_AND_EVENT_WAT));
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );

    // 加载（`atlas_on_load`）产生的日志进入宿主。
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    let logs = host.take_logs();
    // on_load 写 boot-ok；加载后派发的 `mcdr.plugin_loaded` 事件再写一条 warn evt-ok。
    assert_eq!(logs.len(), 2, "logs={logs:?}");
    assert_eq!(logs[0].plugin_id, "logger");
    assert_eq!(logs[0].level, 0);
    assert_eq!(logs[0].message, "boot-ok");
    assert_eq!(logs[1].plugin_id, "logger");
    assert_eq!(logs[1].level, 1);
    assert_eq!(logs[1].message, "evt-ok");
    assert!(host.take_logs().is_empty(), "take_logs 应清空");

    // 事件回调产生的日志进入宿主（warn 级别）。
    let failures = host.dispatch_event(&info_event("x"));
    assert!(failures.is_empty(), "failures={failures:?}");
    let logs = host.take_logs();
    assert_eq!(logs.len(), 1, "logs={logs:?}");
    assert_eq!(logs[0].plugin_id, "logger");
    assert_eq!(logs[0].level, 1);
    assert_eq!(logs[0].message, "evt-ok");
    assert!(host.take_logs().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wasm_command_registration_and_dispatch() {
    let mut runtime = default_runtime();
    runtime
        .load(
            &PluginManifest::new(
                "cmd",
                Version::new(1, 0, 0),
                "plugin.wasm",
                vec!["command.register".to_owned()],
                vec![],
            )
            .unwrap(),
            &wasm(COMMAND_PLUGIN_WAT),
        )
        .unwrap();
    let registrations = runtime.take_command_registrations();
    assert_eq!(
        registrations,
        vec![
            atlas_plugin::host::CommandRegistration {
                plugin_id: "cmd".to_owned(),
                prefix: "!!".to_owned(),
                name: "ping".to_owned(),
                description: "reply pong".to_owned(),
                level: 0,
            },
            atlas_plugin::host::CommandRegistration {
                plugin_id: "cmd".to_owned(),
                prefix: "!!".to_owned(),
                name: "adm".to_owned(),
                description: "admin command".to_owned(),
                level: 3,
            },
        ]
    );
    assert!(runtime.take_command_registrations().is_empty());

    // 命令回调：句柄 0=name、1=args、2=source；回复行来自 `atlas.reply`。
    let replies = runtime
        .on_command("cmd", "ping", "hello world", 1, "Alice")
        .unwrap();
    assert_eq!(replies, vec!["cmd-ok".to_owned()]);
    assert_eq!(runtime.stats().commands_ok, 1);
    assert_eq!(runtime.stats().commands_failed, 0);

    // 未加载插件的命令。
    let error = runtime
        .on_command("ghost", "ping", "", 0, "console")
        .unwrap_err();
    assert!(error.to_string().contains("未加载"), "error={error}");

    // 未导出 `atlas_on_command` 的插件：注册可用但执行报错。
    runtime
        .load(
            &PluginManifest::new(
                "nohandler",
                Version::new(1, 0, 0),
                "plugin.wasm",
                vec!["command.register".to_owned()],
                vec![],
            )
            .unwrap(),
            &wasm(INVALID_COMMANDS_WAT),
        )
        .unwrap();
    let error = runtime
        .on_command("nohandler", "ok", "", 0, "console")
        .unwrap_err();
    assert!(
        error.to_string().contains("atlas_on_command"),
        "error={error}"
    );
    assert_eq!(runtime.stats().commands_failed, 1);
}

#[test]
fn host_registers_validates_dispatches_and_cleans_up_commands() {
    let dir = temp_dir("host-commands");
    write_dev_plugin_with_permissions(
        &dir,
        "cmd",
        &[],
        &["event.listen", "command.register"],
        &wasm(COMMAND_PLUGIN_WAT),
    );
    // 未声明 command.register：注册被拒绝并记录失败（FR-PLG-11）。
    write_dev_plugin_with_permissions(
        &dir,
        "noperm",
        &[],
        &["event.listen"],
        &wasm(COMMAND_PLUGIN_WAT),
    );
    // 保留名/非法名被拒；合法 `ok` 注册成功但缺少 atlas_on_command。
    write_dev_plugin_with_permissions(
        &dir,
        "invalid",
        &[],
        &["command.register"],
        &wasm(INVALID_COMMANDS_WAT),
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );
    let out = host.reload_all();
    assert!(out.ok, "注册失败不应使加载失败：{out:?}");
    assert_eq!(host.loaded_ids(), vec!["cmd", "invalid", "noperm"]);

    // 命令表（按完整触发词）：cmd 的 !!ping/!!adm + invalid 的 !!ok；noperm 的命令被拒。
    let commands = host.registered_commands();
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command.trigger.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["!!adm", "!!ok", "!!ping"],
        "commands={commands:?}"
    );
    let adm = commands.iter().find(|c| c.trigger == "!!adm").unwrap();
    assert_eq!(adm.prefix, "!!");
    assert_eq!(adm.name, "adm");
    assert_eq!(adm.level, 3);
    assert_eq!(adm.plugin_id, "cmd");
    assert_eq!(adm.description, "admin command");
    assert!(host.failures().iter().any(|failure| {
        failure.plugin_id == "noperm"
            && failure.stage == "command"
            && failure.message.contains("command.register")
    }));
    // 保留命名空间：`!!atlas`（内置命名空间）与 `!!help`（内置保留命令）注册被拒并记录失败。
    assert!(host.failures().iter().any(|failure| {
        failure.plugin_id == "invalid"
            && failure.stage == "command"
            && failure.message.contains("!!atlas")
            && failure.message.contains("内置")
    }));
    assert!(host.failures().iter().any(|failure| {
        failure.plugin_id == "invalid"
            && failure.stage == "command"
            && failure.message.contains("!!help")
            && failure.message.contains("保留")
    }));
    assert!(host.failures().iter().any(|failure| {
        failure.plugin_id == "invalid"
            && failure.stage == "command"
            && failure.message.contains("小写字母开头")
    }));

    // 权限不足（level 1 调用 level 3 命令）：拒绝，不调用执行器。
    let denied = host
        .execute_command("!!adm", "", 1, "Bob")
        .expect("known command");
    assert!(!denied.ok, "{denied:?}");
    let message = denied.messages.join(
        "
",
    );
    assert!(
        message.contains("权限不足") && message.contains("admin (3)"),
        "message={message}"
    );

    // 权限满足：执行并返回回复行。
    let ok = host
        .execute_command("!!ping", "a b", 1, "Alice")
        .expect("known command");
    assert!(ok.ok, "{ok:?}");
    assert_eq!(ok.messages, vec!["cmd-ok".to_owned()]);
    let ok = host
        .execute_command("!!adm", "", 4, "console")
        .expect("known command");
    assert!(ok.ok, "{ok:?}");
    assert_eq!(ok.messages, vec!["cmd-ok".to_owned()]);

    // 未知命令返回 None；注册但未导出 atlas_on_command 的命令执行报错并记录失败。
    assert!(host.execute_command("!!nope", "", 4, "console").is_none());
    let failed = host
        .execute_command("!!ok", "", 4, "console")
        .expect("known command");
    assert!(!failed.ok, "{failed:?}");
    assert!(
        failed
            .messages
            .join(
                "
"
            )
            .contains("atlas_on_command"),
        "{failed:?}"
    );
    assert!(host
        .failures()
        .iter()
        .any(|failure| { failure.plugin_id == "invalid" && failure.stage == "command" }));

    // `plugin info` 列出命令；`!!help` 行含命令名/描述/所需等级/插件。
    let info = host.info("cmd");
    assert!(
        info.messages
            .iter()
            .any(|line| line == "命令：!!adm, !!ping"),
        "{info:?}"
    );
    let help = host.help_lines();
    assert!(
        help.iter()
            .any(|line| line == "!!ping：reply pong（需要 guest (0)；插件 `cmd`）"),
        "help={help:?}"
    );
    assert!(
        help.iter()
            .any(|line| line == "!!adm：admin command（需要 admin (3)；插件 `cmd`）"),
        "help={help:?}"
    );
    // `!!help` 明确不按调用者权限过滤。
    assert!(
        help.iter().any(|line| line.contains("不按调用者权限过滤")),
        "help={help:?}"
    );

    // 卸载插件后其命令被移除；重载后重新注册。
    assert!(host.unload("cmd").ok);
    let names: Vec<String> = host
        .registered_commands()
        .into_iter()
        .map(|c| c.trigger)
        .collect();
    assert_eq!(names, vec!["!!ok".to_owned()]);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    let names: Vec<String> = host
        .registered_commands()
        .into_iter()
        .map(|c| c.trigger)
        .collect();
    assert_eq!(names, vec!["!!adm", "!!ok", "!!ping"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plugin_host_with_wasm_runtime_executes_and_isolates_failures() {
    let dir = temp_dir("host");
    write_dev_plugin(&dir, "calm", &[], &wasm(MINIMAL_WAT));
    write_dev_plugin(&dir, "trap", &[], &wasm(TRAP_ON_NONE_WAT));
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );

    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["calm", "trap"]);

    // 普通事件：两个真实 WASM 插件都执行成功。
    let events = host.dispatch_event(&info_event("live"));
    assert!(events.is_empty(), "failures={events:?}");
    let info = host.info("calm");
    // 加载阶段 calm 收到自身与 trap 的 `mcdr.plugin_loaded`（2）+ 本次 info 事件（1）。
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：3"),
        "{info:?}"
    );

    // `none` 载荷：trap 插件 trap 被宿主记录并隔离；calm 仍成功；两者都已分发计数 +1。
    let none_event = Event::new(events::SERVER_START, EventPayload::None);
    let failures = host.dispatch_event(&none_event);
    assert_eq!(failures.len(), 1, "failures={failures:?}");
    assert_eq!(failures[0].plugin_id, "trap");
    assert_eq!(failures[0].stage, "event");
    let message = &failures[0].message;
    assert!(
        message.contains("Unreachable") || message.contains("trap"),
        "message={message}"
    );
    let info = host.info("calm");
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：4"),
        "{info:?}"
    );
    let info = host.info("trap");
    assert!(
        info.messages.iter().any(|line| line == "状态：已加载"),
        "{info:?}"
    );
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：2"),
        "trap 插件本次失败不计入已分发事件（plugin_loaded+info=2）：{info:?}"
    );

    // 下一次事件：trap 插件实例被惰性重建后恢复成功；失败记录保留可查询。
    let failures = host.dispatch_event(&info_event("recovered"));
    assert!(failures.is_empty(), "failures={failures:?}");
    assert_eq!(host.failures().len(), 1);
    let info = host.info("trap");
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：3"),
        "{info:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// 配置插件：`atlas_on_load` 读写配置（点分键、边界与错误码），以日志回显结果。
const CONFIG_PLUGIN_WAT: &str = r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_set" (func $config_set (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot")
  (data (i32.const 8) "yes")
  (data (i32.const 16) "nested.host")
  (data (i32.const 32) "example.org")
  (data (i32.const 48) "missing")
  (data (i32.const 60) "bad..key")
  (data (i32.const 72) "missing-ok")
  (data (i32.const 88) "short-ok")
  (data (i32.const 100) "badkey-ok")
  (data (i32.const 112) "set-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 3
    call $config_set
    i32.const 0
    i32.const 112
    i32.const 6
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 16
    call $config_get
    i32.const 3
    i32.const 128
    i32.const 3
    call $log_if_eq
    i32.const 16
    i32.const 11
    i32.const 32
    i32.const 11
    call $config_set
    drop
    i32.const 16
    i32.const 11
    i32.const 160
    i32.const 32
    call $config_get
    i32.const 11
    i32.const 160
    i32.const 11
    call $log_if_eq
    i32.const 48
    i32.const 7
    i32.const 128
    i32.const 16
    call $config_get
    i32.const -1
    i32.const 72
    i32.const 10
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 1
    call $config_get
    i32.const 3
    i32.const 88
    i32.const 8
    call $log_if_eq
    i32.const 60
    i32.const 8
    i32.const 8
    i32.const 3
    call $config_set
    i32.const -2
    i32.const 100
    i32.const 9
    call $log_if_eq
    i32.const 0))"#;

/// 未声明 `config.read`/`config.write`：两次调用都应返回 `-3`。
const CONFIG_DENIED_WAT: &str = r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_set" (func $config_set (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_get_int" (func $config_get_int (param i32 i32 i32) (result i32)))
  (import "atlas" "config_set_int" (func $config_set_int (param i32 i32 i64) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot")
  (data (i32.const 8) "yes")
  (data (i32.const 16) "set-denied")
  (data (i32.const 32) "get-denied")
  (data (i32.const 48) "setint-denied")
  (data (i32.const 64) "getint-denied")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 3
    call $config_set
    i32.const -3
    i32.const 16
    i32.const 10
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 16
    call $config_get
    i32.const -3
    i32.const 32
    i32.const 10
    call $log_if_eq
    i32.const 0
    i32.const 4
    i64.const 1
    call $config_set_int
    i32.const -3
    i32.const 48
    i32.const 13
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    call $config_get_int
    i32.const -3
    i32.const 64
    i32.const 13
    call $log_if_eq
    i32.const 0))"#;

/// 未配置配置存储根目录：两次调用都应返回 `-4`。
const CONFIG_NOSTORE_WAT: &str = r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_set" (func $config_set (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "boot")
  (data (i32.const 8) "yes")
  (data (i32.const 16) "nostore-set-ok")
  (data (i32.const 32) "nostore-get-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 3
    call $config_set
    i32.const -4
    i32.const 16
    i32.const 14
    call $log_if_eq
    i32.const 0
    i32.const 4
    i32.const 128
    i32.const 16
    call $config_get
    i32.const -4
    i32.const 32
    i32.const 14
    call $log_if_eq
    i32.const 0))"#;

fn config_manifest(id: &str, permissions: &[&str]) -> PluginManifest {
    PluginManifest::new(
        id,
        Version::new(1, 0, 0),
        "plugin.wasm",
        permissions.iter().map(|p| (*p).to_owned()).collect(),
        vec![],
    )
    .unwrap()
}

#[test]
fn wasm_config_api_codes_and_violations() {
    let dir = temp_dir("wasm-config");

    // 未配置配置存储：config_set/config_get 返回 -4。
    let mut runtime = default_runtime();
    runtime
        .load(
            &config_manifest("nostore", &["event.listen", "config.read", "config.write"]),
            &wasm(CONFIG_NOSTORE_WAT),
        )
        .unwrap();
    let logs: Vec<String> = runtime
        .take_logs()
        .into_iter()
        .map(|line| line.message)
        .collect();
    assert_eq!(
        logs,
        vec!["nostore-set-ok".to_owned(), "nostore-get-ok".to_owned()],
        "logs={logs:?}"
    );
    assert!(runtime.take_violations().is_empty());

    // 配置根目录：写/读/点分键/边界/落盘。
    runtime.set_config_dir(dir.join("config"));
    runtime
        .load(
            &config_manifest("cfg", &["event.listen", "config.read", "config.write"]),
            &wasm(CONFIG_PLUGIN_WAT),
        )
        .unwrap();
    let logs: Vec<String> = runtime
        .take_logs()
        .into_iter()
        .map(|line| line.message)
        .collect();
    assert_eq!(
        logs,
        vec![
            "set-ok".to_owned(),
            "yes".to_owned(),
            "example.org".to_owned(),
            "missing-ok".to_owned(),
            "short-ok".to_owned(),
            "badkey-ok".to_owned(),
        ],
        "logs={logs:?}"
    );
    assert!(runtime.take_violations().is_empty());
    let text = fs::read_to_string(dir.join("config").join("cfg").join("config.yml"))
        .expect("config file written");
    let config = atlas_core::config::Config::parse(&text).unwrap();
    assert_eq!(config.get_str("boot"), Some("yes"), "text={text}");
    assert_eq!(
        config.get_str("nested.host"),
        Some("example.org"),
        "text={text}"
    );

    // 未声明 config.read/config.write：调用被拒绝（-3）并上报违规（FR-PLG-11），不落盘。
    runtime
        .load(
            &config_manifest("noperm", &["event.listen"]),
            &wasm(CONFIG_DENIED_WAT),
        )
        .unwrap();
    let logs: Vec<String> = runtime
        .take_logs()
        .into_iter()
        .map(|line| line.message)
        .collect();
    assert_eq!(
        logs,
        vec![
            "set-denied".to_owned(),
            "get-denied".to_owned(),
            "setint-denied".to_owned(),
            "getint-denied".to_owned(),
        ],
        "logs={logs:?}"
    );
    assert_eq!(
        runtime.take_violations(),
        vec![
            atlas_plugin::host::CapabilityViolation {
                plugin_id: "noperm".to_owned(),
                capability: "config.write",
                api: "config_set",
            },
            atlas_plugin::host::CapabilityViolation {
                plugin_id: "noperm".to_owned(),
                capability: "config.read",
                api: "config_get",
            },
            atlas_plugin::host::CapabilityViolation {
                plugin_id: "noperm".to_owned(),
                capability: "config.write",
                api: "config_set_int",
            },
            atlas_plugin::host::CapabilityViolation {
                plugin_id: "noperm".to_owned(),
                capability: "config.read",
                api: "config_get_int",
            },
        ]
    );
    assert!(!dir.join("config").join("noperm").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_config_api_wiring_persistence_and_permission_failures() {
    let dir = temp_dir("host-config");
    write_dev_plugin_with_permissions(
        &dir,
        "cfg",
        &[],
        &["event.listen", "config.read", "config.write"],
        &wasm(CONFIG_PLUGIN_WAT),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "noperm",
        &[],
        &["event.listen"],
        &wasm(CONFIG_DENIED_WAT),
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"));
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["cfg", "noperm"]);

    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    let messages_of = |id: &str| -> Vec<String> {
        logs.iter()
            .filter(|(plugin, _)| plugin == id)
            .map(|(_, message)| message.clone())
            .collect()
    };
    assert_eq!(
        messages_of("cfg"),
        vec![
            "set-ok".to_owned(),
            "yes".to_owned(),
            "example.org".to_owned(),
            "missing-ok".to_owned(),
            "short-ok".to_owned(),
            "badkey-ok".to_owned(),
        ]
    );
    assert_eq!(
        messages_of("noperm"),
        vec![
            "set-denied".to_owned(),
            "get-denied".to_owned(),
            "setint-denied".to_owned(),
            "getint-denied".to_owned(),
        ]
    );

    // cfg 配置落盘到 `config/cfg/config.yml`。
    let text = fs::read_to_string(dir.join("config").join("cfg").join("config.yml"))
        .expect("config file written");
    let config = atlas_core::config::Config::parse(&text).unwrap();
    assert_eq!(config.get_str("boot"), Some("yes"), "text={text}");
    assert_eq!(
        config.get_str("nested.host"),
        Some("example.org"),
        "text={text}"
    );

    // noperm：违规记为 `permission` 失败（可查询/可上报），不落盘，不触发自动禁用。
    let permission_failures: Vec<_> = host
        .failures()
        .iter()
        .filter(|failure| failure.plugin_id == "noperm" && failure.stage == "permission")
        .collect();
    assert_eq!(
        permission_failures.len(),
        4,
        "failures={:?}",
        host.failures()
    );
    assert!(permission_failures
        .iter()
        .any(|f| f.message.contains("config.write") && f.message.contains("atlas.config_set")));
    assert!(permission_failures
        .iter()
        .any(|f| f.message.contains("config.read") && f.message.contains("atlas.config_get")));
    assert!(permission_failures
        .iter()
        .any(|f| f.message.contains("config.write") && f.message.contains("atlas.config_set_int")));
    assert!(permission_failures
        .iter()
        .any(|f| f.message.contains("config.read") && f.message.contains("atlas.config_get_int")));
    let lines = host.event_failure_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("noperm") && line.contains("permission")),
        "lines={lines:?}"
    );
    let info = host.info("noperm");
    assert!(
        info.messages
            .iter()
            .any(|line| line.contains("未声明") && line.contains("config.read")),
        "{info:?}"
    );
    assert!(!dir.join("config").join("noperm").exists());
    assert!(
        host.loaded_ids().contains(&"noperm"),
        "权限违规不应触发自动禁用"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// 权限查询插件：`atlas_on_load` 查询各来源等级并以日志回显比对结果。
const PERMISSION_WAT: &str = r#"(module
  (import "atlas" "permission_level" (func $permission_level (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "Alice")
  (data (i32.const 8) "console")
  (data (i32.const 16) "Bob")
  (data (i32.const 24) "ghost")
  (data (i32.const 32) "alice-ok")
  (data (i32.const 40) "console-ok")
  (data (i32.const 56) "bob-ok")
  (data (i32.const 64) "default-ok")
  (data (i32.const 80) "invalid-ok")
  (data (i32.const 96) "plugin:p")
  (data (i32.const 104) "remote:Alice")
  (data (i32.const 120) "plugin-ok")
  (data (i32.const 136) "remote-ok")
  (func $expect (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 5
    call $permission_level
    i32.const 3
    i32.const 32
    i32.const 8
    call $expect
    i32.const 8
    i32.const 7
    call $permission_level
    i32.const 4
    i32.const 40
    i32.const 10
    call $expect
    i32.const 16
    i32.const 3
    call $permission_level
    i32.const 1
    i32.const 56
    i32.const 6
    call $expect
    i32.const 24
    i32.const 5
    call $permission_level
    i32.const 1
    i32.const 64
    i32.const 10
    call $expect
    i32.const 0
    i32.const 0
    call $permission_level
    i32.const -1
    i32.const 80
    i32.const 10
    call $expect
    i32.const 96
    i32.const 8
    call $permission_level
    i32.const 4
    i32.const 120
    i32.const 9
    call $expect
    i32.const 104
    i32.const 12
    call $permission_level
    i32.const 3
    i32.const 136
    i32.const 9
    call $expect
    i32.const 0))"#;

/// 未声明 `permission.read`：查询返回 `-2`。
const PERMISSION_DENIED_WAT: &str = r#"(module
  (import "atlas" "permission_level" (func $permission_level (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "Alice")
  (data (i32.const 8) "denied-ok")
  (func $expect (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 5
    call $permission_level
    i32.const -2
    i32.const 8
    i32.const 9
    call $expect
    i32.const 0))"#;

/// 无权限快照：查询返回 `-3`。
const PERMISSION_NOSNAP_WAT: &str = r#"(module
  (import "atlas" "permission_level" (func $permission_level (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "Alice")
  (data (i32.const 8) "nosnap-ok")
  (func $expect (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 5
    call $permission_level
    i32.const -3
    i32.const 8
    i32.const 9
    call $expect
    i32.const 0))"#;

/// 事件回调中查询 Alice 是否为 guest（用于验证权限快照更新对已有实例生效）。
const PERMISSION_UPDATE_WAT: &str = r#"(module
  (import "atlas" "permission_level" (func $permission_level (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "Alice")
  (data (i32.const 8) "alice-guest-ok")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 5
    call $permission_level
    i32.const 0
    i32.eq
    if
      i32.const 0
      i32.const 8
      i32.const 14
      call $log
      drop
    end
    i32.const 0))"#;

/// 结构化事件字段插件：事件回调读取各字段并写日志；加载回调验证"不在事件回调中"返回 `-1`。
const EVENT_FIELDS_WAT: &str = r#"(module
  (import "atlas" "event_field" (func $event_field (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "kind")
  (data (i32.const 8) "info.raw")
  (data (i32.const 16) "info.message")
  (data (i32.const 32) "info.source")
  (data (i32.const 48) "info.player")
  (data (i32.const 64) "player.name")
  (data (i32.const 80) "plugin.id")
  (data (i32.const 96) "text.value")
  (data (i32.const 112) "bogus")
  (data (i32.const 120) "absent-ok")
  (data (i32.const 136) "noevent-ok")
  (func $log_field (param $field_ptr i32) (param $field_len i32) (param $buf i32)
    (local $len i32)
    local.get $field_ptr
    local.get $field_len
    local.get $buf
    i32.const 64
    call $event_field
    local.set $len
    local.get $len
    i32.const 0
    i32.ge_s
    if
      i32.const 0
      local.get $buf
      local.get $len
      call $log
      drop
    end)
  (func $expect_absent (param $field_ptr i32) (param $field_len i32) (param $msg_ptr i32) (param $msg_len i32)
    local.get $field_ptr
    local.get $field_len
    i32.const 224
    i32.const 64
    call $event_field
    i32.const -1
    i32.eq
    if
      i32.const 0
      local.get $msg_ptr
      local.get $msg_len
      call $log
      drop
    end)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 136
    i32.const 10
    call $expect_absent
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 4
    i32.const 160
    call $log_field
    i32.const 8
    i32.const 8
    i32.const 160
    call $log_field
    i32.const 16
    i32.const 12
    i32.const 160
    call $log_field
    i32.const 32
    i32.const 11
    i32.const 160
    call $log_field
    i32.const 48
    i32.const 11
    i32.const 160
    call $log_field
    i32.const 64
    i32.const 11
    i32.const 160
    call $log_field
    i32.const 80
    i32.const 9
    i32.const 160
    call $log_field
    i32.const 96
    i32.const 10
    i32.const 160
    call $log_field
    i32.const 112
    i32.const 5
    i32.const 120
    i32.const 9
    call $expect_absent
    i32.const 0))"#;

fn permission_file(yaml: &str) -> atlas_core::permission::PermissionFile {
    atlas_core::permission::PermissionFile::parse(yaml).expect("valid permission yaml")
}

fn messages(logs: Vec<atlas_plugin::host::PluginLogLine>) -> Vec<String> {
    logs.into_iter().map(|line| line.message).collect()
}

#[test]
fn wasm_permission_query_codes_and_snapshot_updates() {
    let snapshot_a = permission_file(
        "default_level: user\nowner: []\nadmin: [Alice]\nhelper: []\nuser: [Bob]\nguest: []\n",
    );
    let snapshot_b = permission_file(
        "default_level: guest\nowner: []\nadmin: []\nhelper: []\nuser: []\nguest: []\n",
    );

    let mut runtime = default_runtime();
    // 无权限快照：permission_level 返回 -3。
    runtime
        .load(
            &config_manifest("nosnap", &["event.listen", "permission.read"]),
            &wasm(PERMISSION_NOSNAP_WAT),
        )
        .unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["nosnap-ok"]);
    assert!(runtime.take_violations().is_empty());

    // 快照 A：Alice=admin(3)、console=owner(4)、Bob=user(1)、ghost=default user(1)、
    // plugin:<id>=owner(4)、remote:Alice 按 Alice(3)、空名 -1。
    runtime.set_permissions(&snapshot_a);
    runtime
        .load(
            &config_manifest("perm", &["event.listen", "permission.read"]),
            &wasm(PERMISSION_WAT),
        )
        .unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec![
            "alice-ok",
            "console-ok",
            "bob-ok",
            "default-ok",
            "invalid-ok",
            "plugin-ok",
            "remote-ok"
        ]
    );
    assert!(runtime.take_violations().is_empty());

    // 未声明 permission.read：返回 -2 并记录违规（FR-PLG-11）。
    runtime
        .load(
            &config_manifest("denied", &["event.listen"]),
            &wasm(PERMISSION_DENIED_WAT),
        )
        .unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["denied-ok"]);
    assert_eq!(
        runtime.take_violations(),
        vec![atlas_plugin::host::CapabilityViolation {
            plugin_id: "denied".to_owned(),
            capability: "permission.read",
            api: "permission_level",
        }]
    );

    // 已有实例在快照更新后看到新值：Alice 在 A 中为 admin，在 B 中为 guest。
    runtime
        .load(
            &config_manifest("update", &["event.listen", "permission.read"]),
            &wasm(PERMISSION_UPDATE_WAT),
        )
        .unwrap();
    let event = info_event("ping");
    runtime.on_event("update", &event).unwrap();
    assert!(
        messages(runtime.take_logs()).is_empty(),
        "A 中 Alice 不是 guest"
    );
    runtime.set_permissions(&snapshot_b);
    runtime.on_event("update", &event).unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["alice-guest-ok"]);
    // 相同快照重复设置无副作用。
    runtime.set_permissions(&snapshot_b);
    runtime.on_event("update", &event).unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["alice-guest-ok"]);
}

#[test]
fn host_permission_query_wiring_violations_and_updates() {
    let dir = temp_dir("host-perm");
    write_dev_plugin_with_permissions(
        &dir,
        "perm",
        &[],
        &["event.listen", "permission.read"],
        &wasm(PERMISSION_WAT),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "denied",
        &[],
        &["event.listen"],
        &wasm(PERMISSION_DENIED_WAT),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "update",
        &[],
        &["event.listen", "permission.read"],
        &wasm(PERMISSION_UPDATE_WAT),
    );
    let snapshot_a = permission_file(
        "default_level: user\nowner: []\nadmin: [Alice]\nhelper: []\nuser: [Bob]\nguest: []\n",
    );
    let snapshot_b = permission_file(
        "default_level: guest\nowner: []\nadmin: []\nhelper: []\nuser: []\nguest: []\n",
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_permissions(snapshot_a);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["denied", "perm", "update"]);

    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    let messages_of = |id: &str| -> Vec<String> {
        logs.iter()
            .filter(|(plugin, _)| plugin == id)
            .map(|(_, message)| message.clone())
            .collect()
    };
    assert_eq!(
        messages_of("perm"),
        vec![
            "alice-ok",
            "console-ok",
            "bob-ok",
            "default-ok",
            "invalid-ok",
            "plugin-ok",
            "remote-ok"
        ]
    );
    assert_eq!(messages_of("denied"), vec!["denied-ok"]);
    assert!(
        messages_of("update").is_empty(),
        "快照 A 中 Alice 不是 guest"
    );

    // 未声明 permission.read：记为 permission 失败，可查询/可上报，不自动禁用。
    let permission_failures: Vec<_> = host
        .failures()
        .iter()
        .filter(|failure| failure.plugin_id == "denied" && failure.stage == "permission")
        .collect();
    assert_eq!(
        permission_failures.len(),
        1,
        "failures={:?}",
        host.failures()
    );
    assert!(permission_failures[0].message.contains("permission.read"));
    assert!(permission_failures[0]
        .message
        .contains("atlas.permission_level"));
    let lines = host.event_failure_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("denied") && line.contains("permission")),
        "lines={lines:?}"
    );
    let info = host.info("denied");
    assert!(
        info.messages
            .iter()
            .any(|line| line.contains("未声明") && line.contains("permission.read")),
        "{info:?}"
    );
    assert!(
        host.loaded_ids().contains(&"denied"),
        "权限违规不应自动禁用"
    );

    // 快照更新：已有实例（update）在 A 下不输出；set_permissions(B) 后同一事件输出 alice-guest-ok。
    let event = info_event("ping");
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(host.take_logs().is_empty());
    host.set_permissions(&snapshot_b);
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        messages(host.take_logs()),
        vec!["alice-guest-ok".to_owned()]
    );
    let _ = fs::remove_dir_all(&dir);
}

fn expected_info_fields(raw: &str) -> Vec<String> {
    vec![
        "info".to_owned(),
        raw.to_owned(),
        raw.to_owned(),
        "server".to_owned(),
        "Alice".to_owned(),
        "absent-ok".to_owned(),
    ]
}

#[test]
fn wasm_event_fields_structured_access() {
    let mut runtime = default_runtime();
    runtime
        .load(
            &config_manifest("events", &["event.listen"]),
            &wasm(EVENT_FIELDS_WAT),
        )
        .unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["noevent-ok"]);

    // Info（server，带 player）：kind/info.raw/info.message/info.source/info.player；其他字段缺失。
    let raw = "[12:00:00] [Server thread/INFO]: hello";
    let server_event = Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server(raw).with_player("Alice")),
    );
    runtime.on_event("events", &server_event).unwrap();
    assert_eq!(messages(runtime.take_logs()), expected_info_fields(raw));

    // Info（user）：info.source=user。
    let user_event = Event::new(
        events::USER_INFO,
        EventPayload::Info(Info::user("!!atlas status")),
    );
    runtime.on_event("events", &user_event).unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec![
            "info".to_owned(),
            "!!atlas status".to_owned(),
            "!!atlas status".to_owned(),
            "user".to_owned(),
            "absent-ok".to_owned(),
        ]
    );

    // Player：kind=player、player.name=Bob；info.* 缺失。
    let player_event = Event::new(
        events::PLAYER_JOINED,
        EventPayload::Player {
            name: "Bob".to_owned(),
        },
    );
    runtime.on_event("events", &player_event).unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec![
            "player".to_owned(),
            "Bob".to_owned(),
            "absent-ok".to_owned()
        ]
    );

    // Plugin：kind=plugin、plugin.id=demo。
    let plugin_event = Event::new(
        events::PLUGIN_LOADED,
        EventPayload::Plugin {
            id: "demo".to_owned(),
        },
    );
    runtime.on_event("events", &plugin_event).unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec![
            "plugin".to_owned(),
            "demo".to_owned(),
            "absent-ok".to_owned()
        ]
    );

    // Text：kind=text、text.value。
    let text_event = Event::new(events::USER_INFO, EventPayload::Text("hi".to_owned()));
    runtime.on_event("events", &text_event).unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec!["text".to_owned(), "hi".to_owned(), "absent-ok".to_owned()]
    );

    // None：kind=none。
    let none_event = Event::new(events::SERVER_START, EventPayload::None);
    runtime.on_event("events", &none_event).unwrap();
    assert_eq!(
        messages(runtime.take_logs()),
        vec!["none".to_owned(), "absent-ok".to_owned()]
    );
}

/// 订阅插件：只订阅 `mcdr.general_info` 与 `player.*`；事件回调写 `sub-ok`。
const SUBSCRIBE_WAT: &str = r#"(module
  (import "atlas" "subscribe" (func $subscribe (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "mcdr.general_info")
  (data (i32.const 24) "mcdr.player_*")
  (data (i32.const 40) "sub-ok")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 17
    call $subscribe
    drop
    i32.const 24
    i32.const 13
    call $subscribe
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 40
    i32.const 6
    call $log
    drop
    i32.const 0))"#;

/// 未声明 `event.listen` 却调用 `subscribe`：返回 `-3`。
const SUBSCRIBE_DENIED_WAT: &str = r#"(module
  (import "atlas" "subscribe" (func $subscribe (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "mcdr.general_info")
  (data (i32.const 24) "denied-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 17
    call $subscribe
    i32.const -3
    i32.const 24
    i32.const 9
    call $log_if_eq
    i32.const 0))"#;

/// 不订阅的插件：接收全部事件，写 `all-ok`。
const ALL_EVENTS_WAT: &str = r#"(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "all-ok")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 0
    i32.const 6
    call $log
    drop
    i32.const 0))"#;

/// 类型化配置插件：读取 manifest 默认值（`greeting: hello`、`count: 7`、`enabled: true`）、
/// 校验错误码并写入带类型的值。
const CONFIG_TYPED_WAT: &str = r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_get_int" (func $config_get_int (param i32 i32 i32) (result i32)))
  (import "atlas" "config_get_bool" (func $config_get_bool (param i32 i32) (result i32)))
  (import "atlas" "config_set_int" (func $config_set_int (param i32 i32 i64) (result i32)))
  (import "atlas" "config_set_bool" (func $config_set_bool (param i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "count")
  (data (i32.const 8) "enabled")
  (data (i32.const 16) "greeting")
  (data (i32.const 24) "hello")
  (data (i32.const 32) "int-ok")
  (data (i32.const 40) "bool-ok")
  (data (i32.const 48) "setint-ok")
  (data (i32.const 60) "setbool-ok")
  (data (i32.const 72) "notint-ok")
  (data (i32.const 88) "notbool-ok")
  (data (i32.const 104) "value-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func $log_if_i64 (param $actual i64) (param $expected i64) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i64.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    ;; greeting → "hello"
    i32.const 16
    i32.const 8
    i32.const 160
    i32.const 16
    call $config_get
    i32.const 5
    i32.const 160
    i32.const 5
    call $log_if_eq
    ;; count == 7（Int）
    i32.const 0
    i32.const 5
    i32.const 160
    call $config_get_int
    drop
    i32.const 160
    i64.load
    i64.const 7
    i32.const 32
    i32.const 6
    call $log_if_i64
    ;; enabled == true
    i32.const 8
    i32.const 7
    call $config_get_bool
    i32.const 1
    i32.const 40
    i32.const 7
    call $log_if_eq
    ;; get_int("greeting") → -2；get_bool("count") → -2
    i32.const 16
    i32.const 8
    i32.const 160
    call $config_get_int
    i32.const -2
    i32.const 72
    i32.const 9
    call $log_if_eq
    i32.const 0
    i32.const 5
    call $config_get_bool
    i32.const -2
    i32.const 88
    i32.const 10
    call $log_if_eq
    ;; 写入带类型的值：count=42、enabled=false
    i32.const 0
    i32.const 5
    i64.const 42
    call $config_set_int
    i32.const 0
    i32.const 48
    i32.const 9
    call $log_if_eq
    i32.const 8
    i32.const 7
    i32.const 0
    call $config_set_bool
    i32.const 0
    i32.const 60
    i32.const 10
    call $log_if_eq
    ;; 读回 count == 42
    i32.const 0
    i32.const 5
    i32.const 160
    call $config_get_int
    drop
    i32.const 160
    i64.load
    i64.const 42
    i32.const 104
    i32.const 8
    call $log_if_i64
    i32.const 0))"#;

/// 覆盖默认值插件：预置配置 `count: 9`、`greeting: custom`，默认值只补缺失键。
const CONFIG_OVERRIDE_WAT: &str = r#"(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_get_int" (func $config_get_int (param i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "count")
  (data (i32.const 8) "greeting")
  (data (i32.const 24) "override-count-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    ;; count 应为已有值 9
    i32.const 0
    i32.const 5
    i32.const 160
    call $config_get_int
    drop
    i32.const 160
    i64.load
    i64.const 9
    i64.eq
    if
      i32.const 0
      i32.const 24
      i32.const 17
      call $log
      drop
    end
    ;; greeting 应为已有值 "custom"（6 字节）
    i32.const 8
    i32.const 8
    i32.const 160
    i32.const 16
    call $config_get
    i32.const 6
    i32.const 160
    i32.const 6
    call $log_if_eq
    i32.const 0))"#;

#[test]
fn wasm_subscription_patterns_and_violations() {
    use atlas_plugin::wasm::subscription_matches;
    assert!(subscription_matches(&["*".to_owned()], "mcdr.general_info"));
    assert!(subscription_matches(
        &["mcdr.general_info".to_owned()],
        "mcdr.general_info"
    ));
    assert!(!subscription_matches(
        &["mcdr.general_info".to_owned()],
        "mcdr.server_start"
    ));
    assert!(subscription_matches(
        &["mcdr.player_*".to_owned()],
        "mcdr.player_joined"
    ));
    assert!(subscription_matches(
        &["mcdr.player_*".to_owned()],
        "mcdr.player_left"
    ));
    assert!(!subscription_matches(
        &["mcdr.player_*".to_owned()],
        "mcdr.general_info"
    ));

    let mut runtime = default_runtime();
    runtime
        .load(
            &config_manifest("sub", &["event.listen"]),
            &wasm(SUBSCRIBE_WAT),
        )
        .unwrap();
    assert_eq!(
        runtime.take_subscriptions(),
        vec![atlas_plugin::host::SubscriptionUpdate {
            plugin_id: "sub".to_owned(),
            patterns: vec!["mcdr.general_info".to_owned(), "mcdr.player_*".to_owned()],
        }]
    );
    assert!(messages(runtime.take_logs()).is_empty());

    // 未声明 event.listen 却订阅：返回 -3 并记录违规。
    runtime
        .load(&config_manifest("denied", &[]), &wasm(SUBSCRIBE_DENIED_WAT))
        .unwrap();
    assert_eq!(messages(runtime.take_logs()), vec!["denied-ok"]);
    assert_eq!(
        runtime.take_violations(),
        vec![atlas_plugin::host::CapabilityViolation {
            plugin_id: "denied".to_owned(),
            capability: "event.listen",
            api: "subscribe",
        }]
    );
}

#[test]
fn host_event_subscription_filters_dispatch() {
    let dir = temp_dir("host-sub");
    write_dev_plugin_with_permissions(&dir, "sub", &[], &["event.listen"], &wasm(SUBSCRIBE_WAT));
    write_dev_plugin_with_permissions(&dir, "all", &[], &["event.listen"], &wasm(ALL_EVENTS_WAT));
    write_dev_plugin_with_permissions(&dir, "denied", &[], &[], &wasm(SUBSCRIBE_DENIED_WAT));
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["all", "denied", "sub"]);
    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    assert_eq!(
        logs.iter()
            .filter(|(plugin, _)| plugin == "denied")
            .map(|(_, message)| message.as_str())
            .collect::<Vec<_>>(),
        vec!["denied-ok"]
    );
    // sub 已声明订阅，加载后尚未收到事件；all 无订阅。
    let info = host.info("sub");
    assert!(
        info.messages
            .iter()
            .any(|line| line == "订阅：mcdr.general_info, mcdr.player_*"),
        "{info:?}"
    );
    let info = host.info("all");
    assert!(
        info.messages.iter().any(|line| line == "订阅：全部事件"),
        "{info:?}"
    );
    let denied_failures: Vec<_> = host
        .failures()
        .iter()
        .filter(|failure| failure.plugin_id == "denied" && failure.stage == "permission")
        .collect();
    assert_eq!(denied_failures.len(), 1, "failures={:?}", host.failures());
    assert!(denied_failures[0].message.contains("event.listen"));
    assert!(denied_failures[0].message.contains("atlas.subscribe"));
    assert!(host.loaded_ids().contains(&"denied"));

    // mcdr.general_info：sub（精确匹配）+ all 都收到。
    host.dispatch_event(&info_event("hello"));
    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    assert_eq!(
        logs,
        vec![
            ("all".to_owned(), "all-ok".to_owned()),
            ("sub".to_owned(), "sub-ok".to_owned())
        ]
    );
    // mcdr.server_start：只有 all 收到。
    host.dispatch_event(&Event::new(events::SERVER_START, EventPayload::None));
    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    assert_eq!(logs, vec![("all".to_owned(), "all-ok".to_owned())]);
    // mcdr.player_joined：sub 的 mcdr.player_* 匹配，二者都收到。
    host.dispatch_event(&Event::new(
        events::PLAYER_JOINED,
        EventPayload::Player {
            name: "Alice".to_owned(),
        },
    ));
    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    assert_eq!(
        logs,
        vec![
            ("all".to_owned(), "all-ok".to_owned()),
            ("sub".to_owned(), "sub-ok".to_owned())
        ]
    );
    // 订阅过滤不影响成功计数：sub 只收到 2 个匹配事件。
    let info = host.info("sub");
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：2"),
        "{info:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn write_manifest_plugin(
    dir: &PathBuf,
    id: &str,
    permissions: &[&str],
    config_block: &str,
    wat: &str,
) {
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
    if !config_block.is_empty() {
        yaml.push_str("config:\n");
        for line in config_block.lines() {
            yaml.push_str(&format!("  {line}\n"));
        }
    }
    fs::write(plugin_dir.join("manifest.yml"), yaml).unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), wasm(wat)).unwrap();
}

#[test]
fn host_config_defaults_and_typed_values() {
    let dir = temp_dir("host-config-defaults");
    let defaults = "greeting: hello\ncount: 7\nenabled: true";
    write_manifest_plugin(
        &dir,
        "typed",
        &["event.listen", "config.read", "config.write"],
        defaults,
        CONFIG_TYPED_WAT,
    );
    // override：已有配置保留，默认值仅补缺失键（enabled 被补为 true）。
    write_manifest_plugin(
        &dir,
        "override",
        &["event.listen", "config.read", "config.write"],
        defaults,
        CONFIG_OVERRIDE_WAT,
    );
    fs::create_dir_all(dir.join("config").join("override")).unwrap();
    fs::write(
        dir.join("config").join("override").join("config.yml"),
        "count: 9\ngreeting: custom\n",
    )
    .unwrap();

    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    )
    .with_config_dir(dir.join("config"));
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["override", "typed"]);
    let logs: Vec<(String, String)> = host
        .take_logs()
        .into_iter()
        .map(|line| (line.plugin_id, line.message))
        .collect();
    let messages_of = |id: &str| -> Vec<String> {
        logs.iter()
            .filter(|(plugin, _)| plugin == id)
            .map(|(_, message)| message.clone())
            .collect()
    };
    assert_eq!(
        messages_of("typed"),
        vec![
            "hello",
            "int-ok",
            "bool-ok",
            "notint-ok",
            "notbool-ok",
            "setint-ok",
            "setbool-ok",
            "value-ok"
        ]
    );
    assert_eq!(
        messages_of("override"),
        vec!["override-count-ok".to_owned(), "custom".to_owned()]
    );
    assert!(host.failures().is_empty(), "failures={:?}", host.failures());

    // typed：默认值已合并并写回；带类型写入持久化（Int/Bool 类型非字符串）。
    let text = fs::read_to_string(dir.join("config").join("typed").join("config.yml")).unwrap();
    let config = atlas_core::config::Config::parse(&text).unwrap();
    assert_eq!(config.get_str("greeting"), Some("hello"), "text={text}");
    assert_eq!(config.get_i64("count"), Some(42), "text={text}");
    assert_eq!(config.get_bool("enabled"), Some(false), "text={text}");
    assert!(
        text.contains("count: 42") && text.contains("enabled: false"),
        "typed values persisted: {text}"
    );

    // override：已有值保留，缺失的 enabled 默认值补齐。
    let text = fs::read_to_string(dir.join("config").join("override").join("config.yml")).unwrap();
    let config = atlas_core::config::Config::parse(&text).unwrap();
    assert_eq!(config.get_i64("count"), Some(9), "text={text}");
    assert_eq!(config.get_str("greeting"), Some("custom"), "text={text}");
    assert_eq!(config.get_bool("enabled"), Some(true), "text={text}");
    let _ = fs::remove_dir_all(&dir);
}

/// 带参数规格的命令插件：注册 `give`，规格 `<player> [count:1|2|3]`。
const COMMAND_ARGS_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register_command (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "set_command_args" (func $set_command_args (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "give")
  (data (i32.const 8) "give item")
  (data (i32.const 24) "<player> [count:1|2|3]")
  (data (i32.const 48) "cmd-ok")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 9
    i32.const 0
    call $register_command
    drop
    i32.const 0
    i32.const 4
    i32.const 24
    i32.const 22
    call $set_command_args
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 48
    i32.const 6
    call $reply
    drop
    i32.const 0))"#;

/// 参数规格非法的命令插件：`bad` 的规格缺 `>`（返回 -2）；为不存在的 `ghost` 设置规格（宿主记录失败）。
const BAD_ARGS_WAT: &str = r#"(module
  (import "atlas" "register_command" (func $register_command (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "set_command_args" (func $set_command_args (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "bad")
  (data (i32.const 8) "bad args")
  (data (i32.const 32) "<player")
  (data (i32.const 40) "badspec-ok")
  (data (i32.const 56) "ghost")
  (data (i32.const 64) "<x>")
  (data (i32.const 72) "bad-ok")
  (func $log_if_eq (param $actual i32) (param $expected i32) (param $ptr i32) (param $len i32)
    local.get $actual
    local.get $expected
    i32.eq
    if
      i32.const 0
      local.get $ptr
      local.get $len
      call $log
      drop
    end)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 3
    i32.const 8
    i32.const 8
    i32.const 0
    call $register_command
    drop
    ;; 非法规格：缺 `>` → -2
    i32.const 0
    i32.const 3
    i32.const 32
    i32.const 7
    call $set_command_args
    i32.const -2
    i32.const 40
    i32.const 10
    call $log_if_eq
    ;; 未注册命令的规格：语法合法（宿主记录 command 失败）
    i32.const 56
    i32.const 5
    i32.const 64
    i32.const 3
    call $set_command_args
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 72
    i32.const 6
    call $reply
    drop
    i32.const 0))"#;

#[test]
fn wasm_command_args_registration() {
    let mut runtime = default_runtime();
    runtime
        .load(
            &config_manifest("args", &["event.listen", "command.register"]),
            &wasm(COMMAND_ARGS_WAT),
        )
        .unwrap();
    assert_eq!(
        runtime.take_command_args(),
        vec![atlas_plugin::host::CommandArgsUpdate {
            plugin_id: "args".to_owned(),
            prefix: "!!".to_owned(),
            name: "give".to_owned(),
            spec: "<player> [count:1|2|3]".to_owned(),
        }]
    );
    assert_eq!(runtime.take_command_registrations().len(), 1);

    runtime
        .load(
            &config_manifest("bad", &["event.listen", "command.register"]),
            &wasm(BAD_ARGS_WAT),
        )
        .unwrap();
    // 旧 ABI（register_command/set_command_args）会额外产生 FR-EVO-05 弃用告警日志，过滤后断言业务日志。
    let logs: Vec<String> = messages(runtime.take_logs())
        .into_iter()
        .filter(|message| !message.contains("已弃用"))
        .collect();
    assert_eq!(logs, vec!["badspec-ok"]);
    // 非法规格不入队；合法语法的 ghost 规格入队（由宿主校验归属/存在性）。
    assert_eq!(
        runtime.take_command_args(),
        vec![atlas_plugin::host::CommandArgsUpdate {
            plugin_id: "bad".to_owned(),
            prefix: "!!".to_owned(),
            name: "ghost".to_owned(),
            spec: "<x>".to_owned(),
        }]
    );
}

#[test]
fn host_command_args_validation_usage_and_suggestions() {
    let dir = temp_dir("host-args");
    write_dev_plugin_with_permissions(
        &dir,
        "args",
        &[],
        &["event.listen", "command.register"],
        &wasm(COMMAND_ARGS_WAT),
    );
    write_dev_plugin_with_permissions(
        &dir,
        "bad",
        &[],
        &["event.listen", "command.register"],
        &wasm(BAD_ARGS_WAT),
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["args", "bad"]);

    // 命令表带 usage；`plugin info` 与 `!!help` 展示用法。
    let commands = host.registered_commands();
    let give = commands.iter().find(|c| c.trigger == "!!give").unwrap();
    assert_eq!(give.usage.as_deref(), Some("<player> [count]"));
    assert!(
        host.info("args")
            .messages
            .iter()
            .any(|line| line == "命令：!!give <player> [count]"),
        "{:?}",
        host.info("args")
    );
    let help = host.help_lines();
    assert!(
        help.iter()
            .any(|line| line
                == "!!give <player> [count]：give item（需要 guest (0)；插件 `args`）"),
        "help={help:?}"
    );

    // 参数数量校验：过少/过多 → 明确用法提示，不调用回调。
    let failed = host
        .execute_command("!!give", "", 4, "console")
        .expect("known command");
    assert!(!failed.ok, "{failed:?}");
    let text = failed.messages.join("\n");
    assert!(
        text.contains("参数错误") && text.contains("用法 `!!give <player> [count]`"),
        "text={text}"
    );
    let failed = host
        .execute_command("!!give", "Alice 1 2", 4, "console")
        .expect("known command");
    assert!(!failed.ok, "{failed:?}");
    assert!(failed.messages.join("\n").contains("参数错误"));
    // 合法参数数量（候选不强制校验取值：Alice 9 允许；Alice / Alice 2 允许）。
    for args in ["Alice", "Alice 2", "Alice 9"] {
        let ok = host
            .execute_command("!!give", args, 4, "console")
            .expect("known command");
        assert!(ok.ok, "args={args} outcome={ok:?}");
        assert_eq!(ok.messages, vec!["cmd-ok".to_owned()]);
    }

    // 参数补全：按位置与已输入前缀过滤。
    assert!(host.suggest_args("!!give", "").is_empty());
    assert!(host.suggest_args("!!give", "A").is_empty());
    assert_eq!(host.suggest_args("!!give", "Alice "), vec!["1", "2", "3"]);
    assert_eq!(host.suggest_args("!!give", "Alice 2"), vec!["2"]);
    assert!(host.suggest_args("!!give", "Alice 1 2").is_empty());
    assert!(host.suggest_args("!!nope", "x").is_empty());

    // bad：非法规格返回 -2（插件侧日志 badspec-ok）；ghost 规格由宿主记录 command 失败；命令本身仍可用。
    assert!(host
        .take_logs()
        .iter()
        .any(|line| { line.plugin_id == "bad" && line.message == "badspec-ok" }));
    let failures: Vec<_> = host
        .failures()
        .iter()
        .filter(|failure| failure.plugin_id == "bad" && failure.stage == "command")
        .collect();
    assert_eq!(failures.len(), 1, "failures={:?}", host.failures());
    assert!(
        failures[0].message.contains("ghost") && failures[0].message.contains("未注册"),
        "message={}",
        failures[0].message
    );
    let help = host.help_lines();
    assert!(
        help.iter()
            .any(|line| line == "!!bad：bad args（需要 guest (0)；插件 `bad`）"),
        "help={help:?}"
    );
    let ok = host
        .execute_command("!!bad", "anything goes here", 4, "console")
        .expect("known command");
    assert!(ok.ok, "{ok:?}");
    assert!(
        host.loaded_ids().contains(&"bad"),
        "参数规格失败不应自动禁用"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prefixed_plugin_commands_end_to_end_help_info_and_suggestions() {
    use atlas_core::builtin::{BuiltinCommands, CommandOutcome};
    use atlas_core::command::CommandSource;
    use atlas_core::node::NodeRuntime;

    let dir = temp_dir("prefix-flow");
    write_dev_plugin_with_permissions(
        &dir,
        "prefixed",
        &[],
        &["command.register"],
        &wasm(include_str!("fixtures/prefix_commands.wat")),
    );
    let mut host = PluginHost::new(
        vec![dir.join("plugins")],
        Box::new(WasmRuntime::new(WasmRuntimeConfig::default()).unwrap()),
    );
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");

    // 注册成功（按完整触发词排序）：`!!here`、`!!pb`、`@@bar`、`@foo`。
    let commands = host.registered_commands();
    let triggers: Vec<&str> = commands.iter().map(|c| c.trigger.as_str()).collect();
    assert_eq!(
        triggers,
        vec!["!!here", "!!pb", "@@bar", "@foo"],
        "{commands:?}"
    );
    let foo = commands.iter().find(|c| c.trigger == "@foo").unwrap();
    assert_eq!(foo.prefix, "@");
    assert_eq!(foo.name, "foo");
    assert_eq!(foo.level, 1);
    assert_eq!(foo.plugin_id, "prefixed");
    assert_eq!(foo.usage.as_deref(), Some("<who> [times]"));

    // 保留命名空间尝试（`!!atlas`、`!!help`、`!!mcdr`、`!!MCDRx`）全部被拒并记 `stage="command"`。
    let failures: Vec<_> = host
        .failures()
        .iter()
        .filter(|failure| failure.plugin_id == "prefixed" && failure.stage == "command")
        .collect();
    assert_eq!(failures.len(), 4, "{:?}", host.failures());
    let joined = failures
        .iter()
        .map(|failure| failure.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("!!atlas") && joined.contains("内置"),
        "{joined}"
    );
    assert!(
        joined.contains("!!help") && joined.contains("保留"),
        "{joined}"
    );
    assert!(
        joined.contains("!!mcdr") && joined.contains("旧根"),
        "{joined}"
    );
    assert!(
        joined.contains("!!MCDRx") && joined.contains("旧根"),
        "{joined}"
    );

    let mut runtime = NodeRuntime::load(&dir).unwrap();
    let commands = BuiltinCommands::new();

    fn run(
        commands: &BuiltinCommands,
        runtime: &mut NodeRuntime,
        host: &mut PluginHost,
        line: &str,
        source: CommandSource,
    ) -> (bool, String) {
        match commands.execute_with_plugins(runtime, line, source, Some(host)) {
            CommandOutcome::Handled { ok, messages, .. } => (ok, messages.join("\n")),
            CommandOutcome::NotBuiltin => panic!("expected handled: {line}"),
        }
    }

    let console = || CommandSource::Console;
    let bob = || CommandSource::Player("Bob".to_owned());

    // 1) 自定义前缀命令执行：完整触发词匹配 + 参数原文传入 + 触发词传入回调（WAT 日志）。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        &mut host,
        "!!pb hello world",
        console(),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] hello world"), "text={text}");
    let logs = host.take_logs();
    assert!(
        logs.iter()
            .any(|line| line.plugin_id == "prefixed" && line.message == "!!pb"),
        "logs={logs:?}"
    );
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!here", console());
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] ok"), "text={text}");
    let logs = host.take_logs();
    assert!(
        logs.iter()
            .any(|line| line.plugin_id == "prefixed" && line.message == "!!here"),
        "logs={logs:?}"
    );
    let (ok, text) = run(
        &commands,
        &mut runtime,
        &mut host,
        "@foo Alice 2",
        console(),
    );
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] Alice 2"), "text={text}");
    let logs = host.take_logs();
    assert!(
        logs.iter()
            .any(|line| line.plugin_id == "prefixed" && line.message == "@foo"),
        "logs={logs:?}"
    );
    let (ok, text) = run(&commands, &mut runtime, &mut host, "@@bar baz", console());
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] baz"), "text={text}");
    let logs = host.take_logs();
    assert!(
        logs.iter()
            .any(|line| line.plugin_id == "prefixed" && line.message == "@@bar"),
        "logs={logs:?}"
    );

    // 2) `!!atlas pb` 不执行插件 `!!pb`：按内置未知子命令处理，不触达插件。
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!atlas pb", console());
    assert!(!ok, "text={text}");
    assert!(text.contains("未知子命令或参数：pb"), "text={text}");
    assert!(host.take_logs().is_empty(), "不应触达插件");

    // 3) 旧根 `!!MCDR` 不再有效；不执行内置/插件。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        &mut host,
        "!!MCDR status",
        console(),
    );
    assert!(!ok, "text={text}");
    assert!(
        text.contains("[MCDR] 未知命令：!!MCDR status（输入 !!help 查看帮助）"),
        "text={text}"
    );
    assert!(!text.contains("服务端状态"), "text={text}");
    assert!(host.take_logs().is_empty(), "不应触达插件");

    // 4) 参数规格语义保持：参数过少在宿主层被拒（不调用回调）；玩家等级检查由宿主执行。
    let (ok, text) = run(&commands, &mut runtime, &mut host, "@foo", console());
    assert!(!ok, "text={text}");
    assert!(
        text.contains("参数错误") && text.contains("用法 `@foo <who> [times]`"),
        "text={text}"
    );
    assert!(host.take_logs().is_empty(), "不应触达插件");
    let (ok, text) = run(&commands, &mut runtime, &mut host, "@@bar", bob());
    assert!(!ok, "text={text}");
    assert!(
        text.contains("权限不足：命令 `@@bar` 需要 helper (2) 权限"),
        "text={text}"
    );
    assert!(host.take_logs().is_empty(), "不应触达插件");
    // 玩家 Bob（user=1）可用 `@foo`（level 1）与 `!!pb`（level 0）；参数原文与来源正确传入。
    let (ok, text) = run(&commands, &mut runtime, &mut host, "@foo Bob 3", bob());
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] Bob 3"), "text={text}");
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!pb chat args", bob());
    assert!(ok, "text={text}");
    assert!(text.contains("[MCDR] chat args"), "text={text}");
    let _ = host.take_logs();

    // 5) `!!help`（不要求 admin）列出全部插件命令的完整触发词/用法/等级/插件 id；
    //    不得只列 `!!atlas <name>`，也不得漏掉非 `!!` 前缀命令。
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!help", bob());
    assert!(ok, "text={text}");
    for expected in [
        "!!pb：players bridge（需要 guest (0)；插件 `prefixed`）",
        "!!here：here now（需要 guest (0)；插件 `prefixed`）",
        "@foo <who> [times]：at foo（需要 user (1)；插件 `prefixed`）",
        "@@bar：double at bar（需要 helper (2)；插件 `prefixed`）",
    ] {
        assert!(text.contains(expected), "missing {expected}: text={text}");
    }
    assert!(!text.contains("!!atlas pb"), "text={text}");
    assert!(!text.contains("!!atlas @foo"), "text={text}");
    // 注册失败也纳入 `!!help`：给出阶段、涉及插件与最近失败摘要（详情见 `plugin info`）。
    assert!(
        text.contains("插件命令注册/执行失败：4 条（阶段 `command`；涉及插件：prefixed；"),
        "text={text}"
    );
    assert!(
        text.contains("最近命令失败：插件 `prefixed` [command]") && text.contains("旧根"),
        "text={text}"
    );
    // `!!help ...` 同样按帮助处理。
    let (ok, _text) = run(&commands, &mut runtime, &mut host, "!!help x", bob());
    assert!(ok);

    // 6) `!!atlas plugin info <id>`：命令列表显示完整触发词与用法；失败记录含保留命名空间尝试。
    let (ok, text) = run(
        &commands,
        &mut runtime,
        &mut host,
        "!!atlas plugin info prefixed",
        console(),
    );
    assert!(ok, "text={text}");
    assert!(
        text.contains("命令：!!here, !!pb, @@bar, @foo <who> [times]"),
        "text={text}"
    );
    assert!(text.contains("失败记录：4"), "text={text}");
    assert!(
        text.contains("最近错误：[command]") && text.contains("旧根"),
        "text={text}"
    );

    // 7) `!!atlas` 命名空间与权限行为：裸 `!!atlas` 非 admin 显示版本、admin 显示根帮助；
    //    `!!atlas nosuch` 永不 fallback 插件；非 admin 命中根 admin 门。
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!atlas", bob());
    assert!(ok, "text={text}");
    assert!(
        text.contains("使用 !!atlas 命令至少需要 admin 权限"),
        "text={text}"
    );
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!atlas", console());
    assert!(ok, "text={text}");
    assert!(text.contains("!!atlas status"), "text={text}");
    let (ok, text) = run(&commands, &mut runtime, &mut host, "!!atlas nosuch", bob());
    assert!(!ok, "text={text}");
    assert!(
        text.contains("权限不足：需要 admin (3) 权限"),
        "text={text}"
    );
    let (ok, text) = run(
        &commands,
        &mut runtime,
        &mut host,
        "!!atlas nosuch",
        console(),
    );
    assert!(!ok, "text={text}");
    assert!(text.contains("未知子命令或参数：nosuch"), "text={text}");
    assert!(host.take_logs().is_empty(), "`!!atlas` 行不得触达插件");

    // 8) 补全 API：`!!`/`@`/`@@` 补完整触发词；`!!atlas ` 只补内置子命令。
    let suggestions = commands.suggest_with_plugins("!!", Some(&mut host));
    for expected in ["!!atlas", "!!pb", "!!here"] {
        assert!(
            suggestions.contains(&expected.to_owned()),
            "expected {expected}: {suggestions:?}"
        );
    }
    assert!(!suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    assert!(
        !suggestions.contains(&"@@bar".to_owned()),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!p", Some(&mut host));
    assert!(suggestions.contains(&"!!pb".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest_with_plugins("@", Some(&mut host));
    assert!(suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    assert!(suggestions.contains(&"@@bar".to_owned()), "{suggestions:?}");
    assert!(!suggestions.contains(&"!!pb".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest_with_plugins("@@", Some(&mut host));
    assert!(suggestions.contains(&"@@bar".to_owned()), "{suggestions:?}");
    assert!(!suggestions.contains(&"@foo".to_owned()), "{suggestions:?}");
    let suggestions = commands.suggest_with_plugins("!!atlas ", Some(&mut host));
    assert!(
        suggestions.contains(&"status".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        suggestions.contains(&"plugin".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        !suggestions.iter().any(|item| item.starts_with("!!pb")
            || item.starts_with("!!here")
            || item.starts_with('@')),
        "`!!atlas ` 不应出现插件子命令：{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!atlas p", Some(&mut host));
    assert!(
        suggestions.contains(&"plugin".to_owned()),
        "{suggestions:?}"
    );
    assert!(
        !suggestions.iter().any(|item| item == "!!pb"),
        "{suggestions:?}"
    );
    let suggestions = commands.suggest_with_plugins("!!atlas", Some(&mut host));
    assert!(
        !suggestions.iter().any(|item| item == "!!pb"),
        "{suggestions:?}"
    );
    // 参数补全：自定义前缀命令的 spec 候选。
    let suggestions = commands.suggest_with_plugins("@foo ", Some(&mut host));
    assert_eq!(suggestions, vec!["Alice".to_owned(), "Bob".to_owned()]);
    let suggestions = commands.suggest_with_plugins("@foo A", Some(&mut host));
    assert_eq!(suggestions, vec!["Alice".to_owned()]);
    let suggestions = commands.suggest_with_plugins("@foo Alice ", Some(&mut host));
    assert_eq!(
        suggestions,
        vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]
    );
    let suggestions = commands.suggest_with_plugins("@foo Alice 2", Some(&mut host));
    assert_eq!(suggestions, vec!["2".to_owned()]);
    assert!(commands
        .suggest_with_plugins("!!here ", Some(&mut host))
        .is_empty());

    let _ = fs::remove_dir_all(&dir);
}
