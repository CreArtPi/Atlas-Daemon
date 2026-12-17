use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use atlas_core::event::events;
use atlas_core::event::{Event, EventBus, EventPayload, Info};
use atlas_core::plugin::PluginControl;
use atlas_plugin::host::{PluginHost, PluginRuntime};
use atlas_plugin::manifest::{PluginError, PluginManifest};
use atlas_plugin::shared::{SharedPluginHost, PLUGIN_LISTENER_OWNER, PLUGIN_LISTENER_PRIORITY};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-plugin-shared-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_dev_plugin(dir: &PathBuf, id: &str, usages: &[&str], payload: &[u8]) -> PathBuf {
    let plugin_dir = dir.join("plugins").join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    let mut yaml =
        format!("id: {id}\nversion: 1.0.0\nentry: plugin.wasm\npermissions:\n  - event.listen\n");
    if usages.is_empty() {
        yaml.push_str("dependencies: []\n");
    } else {
        yaml.push_str("dependencies:\n");
        for dep in usages {
            yaml.push_str(&format!("  - \"{dep}\"\n"));
        }
    }
    fs::write(plugin_dir.join("manifest.yml"), yaml).unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), payload).unwrap();
    plugin_dir
}

#[derive(Debug, Default)]
struct MockState {
    calls: Vec<String>,
    loaded: Vec<String>,
    fail_event: Vec<String>,
    panic_event: Vec<String>,
}

struct MockRuntime {
    state: Arc<Mutex<MockState>>,
}

impl PluginRuntime for MockRuntime {
    fn load(&mut self, manifest: &PluginManifest, _component: &[u8]) -> Result<(), PluginError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("load:{}", manifest.id));
        state.loaded.push(manifest.id.clone());
        Ok(())
    }

    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("unload:{plugin_id}"));
        state.loaded.retain(|id| id != plugin_id);
        Ok(())
    }

    fn on_event(&mut self, plugin_id: &str, event: &Event) -> Result<(), PluginError> {
        // 先记录并释放测试状态锁，再触发 panic（避免污染测试自己的互斥锁）。
        let (should_panic, should_fail) = {
            let mut state = self.state.lock().unwrap();
            state
                .calls
                .push(format!("event:{plugin_id}:{}", event.name));
            (
                state.panic_event.contains(&plugin_id.to_owned()),
                state.fail_event.contains(&plugin_id.to_owned()),
            )
        };
        if should_panic {
            panic!("mock event panic for {plugin_id}");
        }
        if should_fail {
            return Err(PluginError::Io(format!(
                "mock event failure for {plugin_id}"
            )));
        }
        Ok(())
    }
}

fn setup(tag: &str, ids: &[(&str, &[&str])]) -> (PathBuf, Arc<Mutex<MockState>>, SharedPluginHost) {
    let dir = temp_dir(tag);
    let plugins = dir.join("plugins");
    fs::create_dir_all(&plugins).unwrap();
    for (id, deps) in ids {
        write_dev_plugin(&dir, id, deps, id.as_bytes());
    }
    let state = Arc::new(Mutex::new(MockState::default()));
    let mock_state = Arc::clone(&state);
    let runtime = MockRuntime { state: mock_state };
    let host = PluginHost::new(vec![plugins], Box::new(runtime));
    let shared = SharedPluginHost::new(host);
    (dir, state, shared)
}

fn general_info(message: &str) -> Event {
    Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server(message)),
    )
}

#[test]
fn shared_host_forwards_builtin_bus_events_before_builtin_listeners() {
    let (dir, state, mut shared) = setup("bus", &[("base", &[]), ("app", &["base@^1.0.0"])]);
    let startup = shared.plugin_reloadall();
    assert!(startup.ok, "{startup:?}");
    assert_eq!(shared.plugin_counts(), (2, 2));
    state.lock().unwrap().calls.clear();

    let mut bus = EventBus::new();
    // 普通监听器（默认优先级 1000）；与 mock 运行时共用同一 calls 日志以验证执行顺序。
    let normal_state = Arc::clone(&state);
    let listener: atlas_core::event::Handler = Arc::new(move |event: &Event| {
        normal_state
            .lock()
            .unwrap()
            .calls
            .push(format!("normal:{}", event.name));
    });
    bus.register(
        events::GENERAL_INFO,
        Some(1000),
        Some("test"),
        Arc::clone(&listener),
    )
    .unwrap();

    let registered = shared.attach_to_bus(&mut bus).unwrap();
    // 内置事件 + Atlas 自有事件（跨服消息桥接 `atlas.bridge_message`）都注册插件转发器。
    assert_eq!(registered, events::ALL.len() + events::ATLAS_EVENTS.len());
    for name in events::ALL.into_iter().chain(events::ATLAS_EVENTS) {
        let expected = if name == events::GENERAL_INFO { 2 } else { 1 };
        assert_eq!(bus.listener_count(name), expected, "event={name}");
    }
    assert_eq!(bus.listener_ids(events::GENERAL_INFO).len(), 2);

    // 插件转发器（500）先于内置监听器（1000）；插件按加载顺序（base → app）收到事件，
    // 之后普通监听器才执行（插件可修改/全局取消事件）。
    let report = bus.dispatch(&general_info("hello plugins"));
    assert_eq!(report.delivered, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(
        state.lock().unwrap().calls,
        vec![
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info",
            "normal:mcdr.general_info"
        ]
    );
    let info = shared.plugin_info("base");
    assert!(info.ok, "{info:?}");
    // 加载阶段：base 收到自身与 app 的 mcdr.plugin_loaded（2），再加本次 general_info（1）。
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：3"),
        "{info:?}"
    );
    let info = shared.plugin_info("app");
    // app 收到自身 mcdr.plugin_loaded（1）+ general_info（1）。
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：2"),
        "{info:?}"
    );

    // 自定义事件（非内置/非 Atlas 自有）经兜底转发器送达插件（与定向监听器一起按优先级执行）。
    state.lock().unwrap().calls.clear();
    let custom =
        Event::custom("my.custom.event", EventPayload::Text("payload".to_owned())).unwrap();
    let report = bus.dispatch(&custom);
    assert_eq!(report.delivered, 1);
    assert_eq!(
        state.lock().unwrap().calls,
        vec!["event:base:my.custom.event", "event:app:my.custom.event"]
    );

    // 按 owner 整体注销转发器（含自定义事件兜底转发器）：仅剩普通监听器。
    assert_eq!(
        bus.unregister_owner(PLUGIN_LISTENER_OWNER),
        events::ALL.len() + events::ATLAS_EVENTS.len() + 1
    );
    state.lock().unwrap().calls.clear();
    let report = bus.dispatch(&general_info("after detach"));
    assert_eq!(report.delivered, 1);
    assert_eq!(
        state.lock().unwrap().calls,
        vec!["normal:mcdr.general_info"]
    );
    // 注销后自定义事件不再触达插件（兜底转发器已移除）。
    state.lock().unwrap().calls.clear();
    let report = bus.dispatch(&custom);
    assert_eq!(report.delivered, 0);
    assert!(state.lock().unwrap().calls.is_empty());

    // 优先级常量与注册使用的一致（500 < 默认 1000：插件先于内置监听器）。
    assert_eq!(PLUGIN_LISTENER_PRIORITY, 500);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn event_failures_and_panics_are_isolated_and_recorded() {
    let (dir, state, mut shared) = setup("isolate", &[("base", &[]), ("app", &["base@^1.0.0"])]);
    assert!(shared.plugin_reloadall().ok);
    state.lock().unwrap().calls.clear();
    let mut bus = EventBus::new();
    shared.attach_to_bus(&mut bus).unwrap();

    // 普通错误：记录到宿主 failures，其他插件照常收到。
    state.lock().unwrap().fail_event = vec!["app".to_owned()];
    let report = bus.dispatch(&general_info("first"));
    assert_eq!(report.delivered, 1);
    assert_eq!(report.failed, 0, "宿主隔离错误，不向总线冒泡");
    let failures = shared.with_host(|host| host.failures().to_vec());
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].plugin_id, "app");
    assert_eq!(failures[0].stage, "event");
    assert!(failures[0].message.contains("mcdr.general_info"));
    assert_eq!(
        state.lock().unwrap().calls,
        vec![
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info"
        ]
    );

    // panic：在宿主内被 catch_unwind 隔离并记录，互斥锁不中毒、宿主仍可用、其他插件不受影响。
    state.lock().unwrap().fail_event.clear();
    state.lock().unwrap().panic_event = vec!["app".to_owned()];
    state.lock().unwrap().calls.clear();
    let report = bus.dispatch(&general_info("second"));
    assert_eq!(report.delivered, 1);
    assert_eq!(report.failed, 0);
    let failures = shared.with_host(|host| host.failures().to_vec());
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[1].plugin_id, "app");
    assert!(
        failures[1].message.contains("panic"),
        "{}",
        failures[1].message
    );
    assert_eq!(
        state.lock().unwrap().calls,
        vec![
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info"
        ]
    );
    assert_eq!(shared.plugin_counts(), (2, 2));
    let info = shared.plugin_info("base");
    assert!(info.ok, "{info:?}");
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：4"),
        "{info:?}"
    );
    // panic 插件未被计入已分发事件（仅加载阶段的 plugin_loaded=1），仍处于已加载状态。
    let info = shared.plugin_info("app");
    assert!(
        info.messages.iter().any(|line| line == "状态：已加载"),
        "{info:?}"
    );
    assert!(
        info.messages.iter().any(|line| line == "已分发事件：1"),
        "{info:?}"
    );
    // 恢复后继续正常分发（锁未中毒）。
    state.lock().unwrap().panic_event.clear();
    let report = bus.dispatch(&general_info("third"));
    assert_eq!(report.delivered, 1);
    assert_eq!(report.failed, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shared_host_works_as_plugin_control_trait_object() {
    let (dir, _state, shared) = setup("control", &[("base", &[]), ("app", &["base@^1.0.0"])]);
    let mut control: Box<dyn PluginControl> = Box::new(shared.clone());

    let list = control.plugin_list();
    assert!(list.ok, "{list:?}");
    let text = list.messages.join("\n");
    assert!(text.contains("base (1.0.0) [未加载]"), "{text}");
    assert!(text.contains("app (1.0.0) [未加载]"), "{text}");

    let out = control.plugin_load("app");
    assert!(!out.ok, "依赖未加载应失败：{out:?}");
    let out = control.plugin_reloadall();
    assert!(out.ok, "{out:?}");
    assert_eq!(control.plugin_counts(), (2, 2));

    // 禁用依赖者 → 启用（通过 trait 对象操作文件改名与加载）。
    let out = control.plugin_disable("app");
    assert!(out.ok, "{out:?}");
    assert!(dir.join("plugins").join("app.disabled").is_dir());
    let out = control.plugin_enable("app.disabled");
    assert!(out.ok, "{out:?}");
    assert_eq!(control.plugin_counts(), (2, 2));

    let out = control.plugin_reload("base");
    assert!(out.ok, "{out:?}");
    let out = control.plugin_unload("base");
    assert!(!out.ok, "存在已加载依赖者应拒绝：{out:?}");
    let out = control.plugin_reload_changed();
    assert!(out.ok, "{out:?}");
    let help = control.plugin_help();
    assert!(
        help.iter().any(|line| line.contains("已加载插件")),
        "{help:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
