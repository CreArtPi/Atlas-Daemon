use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload};
use atlas_plugin::host::{FailurePolicy, PluginHost, PluginRuntime, PluginState, StubRuntime};
use atlas_plugin::manifest::{PluginError, PluginManifest, Version};
use atlas_plugin::package::AtlasPackage;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-plugin-host-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest_yaml(id: &str, version: &str, deps: &[&str]) -> String {
    let mut out = format!(
        "id: {id}\nversion: {version}\nentry: plugin.wasm\npermissions:\n  - event.listen\n"
    );
    if deps.is_empty() {
        out.push_str("dependencies: []\n");
    } else {
        out.push_str("dependencies:\n");
        for dep in deps {
            out.push_str(&format!("  - \"{dep}\"\n"));
        }
    }
    out
}

/// 写一个开发形态插件目录 `dir/<id>/`（manifest.yml + plugin.wasm）。
fn write_dev_plugin(dir: &Path, id: &str, version: &str, deps: &[&str], payload: &[u8]) -> PathBuf {
    let plugin_dir = dir.join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("manifest.yml"),
        manifest_yaml(id, version, deps),
    )
    .unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), payload).unwrap();
    plugin_dir
}

/// 写一个 `.atlas` 单文件插件（先写开发目录再打包，返回 `.atlas` 路径）。
fn write_atlas(dir: &Path, id: &str, version: &str, deps: &[&str], payload: &[u8]) -> PathBuf {
    let dev = write_dev_plugin(dir, id, version, deps, payload);
    let out = dir.join(format!("{id}.atlas"));
    AtlasPackage::pack_directory(&dev, &out).unwrap();
    fs::remove_dir_all(&dev).unwrap();
    out
}

#[derive(Debug, Default)]
struct MockState {
    fail_load: Vec<String>,
    fail_unload: Vec<String>,
    fail_event: Vec<String>,
    loaded: Vec<String>,
    calls: Vec<String>,
}

struct MockRuntime {
    state: Arc<Mutex<MockState>>,
}

impl MockRuntime {
    fn new(state: Arc<Mutex<MockState>>) -> Self {
        Self { state }
    }
}

impl PluginRuntime for MockRuntime {
    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("load:{}", manifest.id));
        if state.fail_load.contains(&manifest.id) {
            return Err(PluginError::Io(format!(
                "mock load failure for {}",
                manifest.id
            )));
        }
        if component.is_empty() {
            return Err(PluginError::Package("empty component".to_owned()));
        }
        state.loaded.push(manifest.id.clone());
        Ok(())
    }

    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("unload:{plugin_id}"));
        if state.fail_unload.contains(&plugin_id.to_owned()) {
            return Err(PluginError::Io(format!(
                "mock unload failure for {plugin_id}"
            )));
        }
        state.loaded.retain(|id| id != plugin_id);
        Ok(())
    }

    fn on_event(&mut self, plugin_id: &str, event: &Event) -> Result<(), PluginError> {
        let mut state = self.state.lock().unwrap();
        state
            .calls
            .push(format!("event:{plugin_id}:{}", event.name));
        if state.fail_event.contains(&plugin_id.to_owned()) {
            return Err(PluginError::Io(format!(
                "mock event failure for {plugin_id}"
            )));
        }
        Ok(())
    }
}

fn setup(tag: &str) -> (PathBuf, PathBuf, Arc<Mutex<MockState>>, PluginHost) {
    let dir = temp_dir(tag);
    let plugins = dir.join("plugins");
    fs::create_dir_all(&plugins).unwrap();
    let state = Arc::new(Mutex::new(MockState::default()));
    let host = PluginHost::new(
        vec![plugins.clone()],
        Box::new(MockRuntime::new(Arc::clone(&state))),
    );
    (dir, plugins, state, host)
}

fn has_line(outcome: &atlas_core::plugin::PluginControlOutcome, needle: &str) -> bool {
    outcome.messages.iter().any(|line| line.contains(needle))
}

fn calls(state: &Arc<Mutex<MockState>>) -> Vec<String> {
    state.lock().unwrap().calls.clone()
}

fn clear_calls(state: &Arc<Mutex<MockState>>) {
    state.lock().unwrap().calls.clear();
}

#[test]
fn discover_list_info_ignores_foreign_files_and_reports_manifest_errors() {
    let (dir, plugins, _state, mut host) = setup("discover");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base-component");
    write_atlas(&plugins, "app", "1.2.0", &["base@^1.0.0"], b"app-component");
    // 开发形态禁用目录与禁用 `.atlas` 文件。
    let disabled_dev = write_dev_plugin(&plugins, "disabled_dev", "1.0.0", &[], b"x");
    fs::rename(&disabled_dev, plugins.join("disabled_dev.disabled")).unwrap();
    let disabled_atlas = write_atlas(&plugins, "disabled_atlas", "1.0.0", &[], b"y");
    fs::rename(
        &disabled_atlas,
        plugins.join("disabled_atlas.atlas.disabled"),
    )
    .unwrap();
    // manifest 无效的目录。
    let broken = plugins.join("broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(
        broken.join("manifest.yml"),
        "id: Broken\nversion: 1.0.0\nentry: plugin.wasm\n",
    )
    .unwrap();
    fs::write(broken.join("plugin.wasm"), b"z").unwrap();
    // 非原生插件（没有 manifest 的目录、.py 文件）应被忽略。
    fs::create_dir_all(plugins.join("some_python_plugin")).unwrap();
    fs::write(plugins.join("some_python_plugin").join("__init__.py"), b"").unwrap();
    fs::write(plugins.join("legacy.py"), b"print('hi')").unwrap();

    let list = host.list();
    assert!(list.ok, "list={list:?}");
    let joined = list.messages.join("\n");
    assert!(joined.contains("base (1.0.0) [未加载]"), "{joined}");
    assert!(joined.contains("app (1.2.0) [未加载]"), "{joined}");
    assert!(joined.contains("disabled_dev (1.0.0) [已禁用]"), "{joined}");
    assert!(
        joined.contains("disabled_atlas (1.0.0) [已禁用]"),
        "{joined}"
    );
    assert!(
        joined.contains("broken") && joined.contains("[manifest 错误]"),
        "{joined}"
    );
    assert!(joined.contains("已加载 0 个 / 已安装 5 个"), "{joined}");
    assert!(!joined.contains("some_python_plugin"), "{joined}");
    assert!(!joined.contains("legacy.py"), "{joined}");

    let info = host.info("app");
    assert!(info.ok, "info={info:?}");
    let text = info.messages.join("\n");
    assert!(text.contains("插件 ID：app"), "{text}");
    assert!(text.contains("版本：1.2.0"), "{text}");
    assert!(text.contains("入口：plugin.wasm"), "{text}");
    assert!(text.contains("权限：event.listen"), "{text}");
    assert!(text.contains("依赖：base@^1.0.0"), "{text}");
    assert!(text.contains("状态：未加载"), "{text}");
    assert!(text.contains("文件：app.atlas"), "{text}");

    let missing = host.info("missing_plugin");
    assert!(!missing.ok);
    assert!(
        has_line(&missing, "找不到插件 `missing_plugin`"),
        "{missing:?}"
    );

    assert_eq!(host.counts(), (0, 5));
    assert_eq!(host.loaded_ids(), Vec::<&str>::new());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_unload_enforces_dependency_invariants() {
    let (dir, plugins, state, mut host) = setup("deps");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app");
    write_atlas(&plugins, "strict", "1.0.0", &["base@^2.0.0"], b"strict");
    write_atlas(&plugins, "orphan", "1.0.0", &["ghost"], b"orphan");

    // 依赖未加载 → 拒绝。
    let out = host.load("app.atlas");
    assert!(!out.ok);
    assert!(has_line(&out, "依赖 `base`"), "{out:?}");
    assert!(host.loaded_ids().is_empty());

    // 版本不满足 → 拒绝；缺少依赖 → 拒绝。
    let out = host.load("base.atlas");
    assert!(out.ok, "{out:?}");
    let out = host.load("strict.atlas");
    assert!(!out.ok);
    assert!(
        has_line(&out, "要求 ^2.0.0") && has_line(&out, "已加载版本为 1.0.0"),
        "{out:?}"
    );
    let out = host.load("orphan.atlas");
    assert!(!out.ok);
    assert!(has_line(&out, "依赖 `ghost`"), "{out:?}");

    // 依赖已加载 → 成功；重复加载 → 拒绝。
    let out = host.load("app.atlas");
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    assert_eq!(state.lock().unwrap().loaded, vec!["base", "app"]);
    let out = host.load("base.atlas");
    assert!(!out.ok);
    assert!(has_line(&out, "已加载"), "{out:?}");

    // 被依赖的插件不能先卸载。
    let out = host.unload("base");
    assert!(!out.ok);
    assert!(has_line(&out, "被以下已加载插件依赖：app"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    let out = host.unload("app");
    assert!(out.ok, "{out:?}");
    let out = host.unload("base");
    assert!(out.ok, "{out:?}");
    assert!(host.loaded_ids().is_empty());
    assert!(state.lock().unwrap().loaded.is_empty());
    let out = host.unload("base");
    assert!(!out.ok);
    assert!(has_line(&out, "未加载"), "{out:?}");

    // 不存在的文件。
    let out = host.load("nope.atlas");
    assert!(!out.ok);
    assert!(has_line(&out, "找不到插件文件 `nope.atlas`"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn enable_and_disable_rename_files_and_manage_loaded_state() {
    let (dir, plugins, state, mut host) = setup("toggle");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app");
    assert!(host.load("base.atlas").ok);
    assert!(host.load("app.atlas").ok);

    // 依赖者已加载时不能禁用被依赖者。
    let out = host.disable("base");
    assert!(!out.ok);
    assert!(has_line(&out, "被以下已加载插件依赖：app"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // 禁用 app：卸载并把文件改名为 `.disabled`。
    let out = host.disable("app");
    assert!(out.ok, "{out:?}");
    assert!(plugins.join("app.atlas.disabled").is_file());
    assert!(!plugins.join("app.atlas").exists());
    assert_eq!(host.loaded_ids(), vec!["base"]);
    assert!(state.lock().unwrap().loaded == vec!["base"]);
    let list = host.list();
    assert!(has_line(&list, "app (1.0.0) [已禁用]"), "{list:?}");

    // 对禁用文件执行 load → 明确提示先 enable。
    let out = host.load("app.atlas.disabled");
    assert!(!out.ok);
    assert!(
        has_line(&out, "禁用状态") && has_line(&out, "plugin enable"),
        "{out:?}"
    );

    // enable：改名回 `.atlas` 并加载（依赖 base 已加载）。
    let out = host.enable("app.atlas.disabled");
    assert!(out.ok, "{out:?}");
    assert!(plugins.join("app.atlas").is_file());
    assert!(!plugins.join("app.atlas.disabled").exists());
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    assert!(has_line(&out, "已启用并加载插件 `app`"), "{out:?}");

    // 已启用的文件不能再次 enable。
    let out = host.enable("app.atlas");
    assert!(!out.ok);
    assert!(has_line(&out, "已是启用状态"), "{out:?}");

    // 禁用并启用 base 也成立（先卸载 app）。
    assert!(host.disable("app").ok);
    assert!(host.disable("base").ok);
    assert_eq!(host.loaded_ids(), Vec::<&str>::new());
    let out = host.enable("base.atlas.disabled");
    assert!(out.ok, "{out:?}");
    let out = host.enable("app.atlas.disabled");
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // enable 时依赖未加载 → 启用成功但加载失败（ok=false，状态保留为已启用/未加载）。
    assert!(host.disable("app").ok);
    assert!(host.unload("base").ok);
    let out = host.enable("app.atlas.disabled");
    assert!(!out.ok, "{out:?}");
    assert!(
        has_line(&out, "已启用插件文件 `app.atlas`，但加载失败"),
        "{out:?}"
    );
    assert_eq!(host.loaded_ids(), Vec::<&str>::new());
    let list = host.list();
    assert!(has_line(&list, "app (1.0.0) [未加载]"), "{list:?}");
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.plugin_id == "app" && failure.stage == "enable"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reload_reloads_dependency_closure_and_records_failures() {
    let (dir, plugins, state, mut host) = setup("reload");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base-v1");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app-v1");
    assert!(host.load("base.atlas").ok);
    assert!(host.load("app.atlas").ok);

    // 重载 base：依赖闭包 = {base, app}；先逆序卸载，再按顺序重新读取磁盘并加载。
    write_atlas(&plugins, "base", "1.1.0", &[], b"base-v2");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app-v2");
    clear_calls(&state);
    let out = host.reload("base");
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:app",
            "event:base:mcdr.plugin_unloaded",
            "unload:base",
            "load:base",
            "event:base:mcdr.plugin_loaded",
            "load:app",
            "event:base:mcdr.plugin_loaded",
            "event:app:mcdr.plugin_loaded",
        ]
    );
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    assert!(has_line(&out, "已重载插件 `base` (1.1.0)"), "{out:?}");
    assert!(has_line(&out, "已重载插件 `app` (1.0.0)"), "{out:?}");

    // 重载 app：只涉及自身。
    clear_calls(&state);
    let out = host.reload("app");
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:app",
            "event:base:mcdr.plugin_unloaded",
            "load:app",
            "event:base:mcdr.plugin_loaded",
            "event:app:mcdr.plugin_loaded",
        ]
    );

    // 执行器加载失败：app 被卸载且不再加载，base 保留；失败被记录。
    clear_calls(&state);
    state.lock().unwrap().fail_load = vec!["app".to_owned()];
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app-v3");
    let out = host.reload("base");
    assert!(!out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:app",
            "event:base:mcdr.plugin_unloaded",
            "unload:base",
            "load:base",
            "event:base:mcdr.plugin_loaded",
            "load:app",
        ]
    );
    assert_eq!(host.loaded_ids(), vec!["base"]);
    assert!(has_line(&out, "重载插件 `app` 失败"), "{out:?}");
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.plugin_id == "app" && failure.stage == "reload"));

    // 未加载的插件不能重载。
    let out = host.reload("app");
    assert!(!out.ok);
    assert!(has_line(&out, "未加载"), "{out:?}");
    let out = host.reload("nope");
    assert!(!out.ok);
    assert!(has_line(&out, "未加载"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reload_changed_skips_unchanged_and_reload_all_forces_rebuild() {
    let (dir, plugins, state, mut host) = setup("reconcile");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base-v1");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app-v1");
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    assert!(has_line(&out, "已加载插件 `base`"), "{out:?}");
    assert!(has_line(&out, "已加载插件 `app`"), "{out:?}");

    // 无变化：`reload plugin` 不触碰任何已加载实例。
    clear_calls(&state);
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    assert!(calls(&state).is_empty(), "calls={:?}", calls(&state));
    assert!(has_line(&out, "未变化 2"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // 修改 app 内容：只重载 app。
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app-v2");
    clear_calls(&state);
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:app",
            "event:base:mcdr.plugin_unloaded",
            "load:app",
            "event:base:mcdr.plugin_loaded",
            "event:app:mcdr.plugin_loaded",
        ]
    );
    assert!(has_line(&out, "已重载插件 `app`"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // 新增插件：被加载（依赖在前）。
    write_atlas(&plugins, "extra", "1.0.0", &["base@^1.0.0"], b"extra");
    clear_calls(&state);
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "load:extra",
            "event:base:mcdr.plugin_loaded",
            "event:app:mcdr.plugin_loaded",
            "event:extra:mcdr.plugin_loaded",
        ]
    );
    assert!(has_line(&out, "已加载插件 `extra`"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app", "extra"]);

    // 删除插件文件：被卸载。
    fs::remove_file(plugins.join("extra.atlas")).unwrap();
    clear_calls(&state);
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:extra",
            "event:base:mcdr.plugin_unloaded",
            "event:app:mcdr.plugin_unloaded",
        ]
    );
    assert!(has_line(&out, "已卸载插件 `extra`"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // 文件被改为禁用：同步时卸载。
    fs::rename(
        plugins.join("app.atlas"),
        plugins.join("app.atlas.disabled"),
    )
    .unwrap();
    clear_calls(&state);
    let out = host.reload_changed();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec!["unload:app", "event:base:mcdr.plugin_unloaded"]
    );
    assert!(has_line(&out, "已卸载插件 `app`"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base"]);

    // reloadall：即使未变化也重建全部启用插件（逆序卸载、顺序加载）。
    fs::rename(
        plugins.join("app.atlas.disabled"),
        plugins.join("app.atlas"),
    )
    .unwrap();
    assert!(host.reload_changed().ok);
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    clear_calls(&state);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        calls(&state),
        vec![
            "unload:app",
            "event:base:mcdr.plugin_unloaded",
            "unload:base",
            "load:base",
            "event:base:mcdr.plugin_loaded",
            "load:app",
            "event:base:mcdr.plugin_loaded",
            "event:app:mcdr.plugin_loaded",
        ]
    );
    assert!(has_line(&out, "已重载插件 `base`"), "{out:?}");
    assert!(has_line(&out, "已重载插件 `app`"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);

    // reloadall 中依赖加载失败：依赖者随之失败，失败计数正确，不变量保持（都不加载）。
    clear_calls(&state);
    state.lock().unwrap().fail_load = vec!["base".to_owned()];
    let out = host.reload_all();
    assert!(!out.ok, "{out:?}");
    assert!(host.loaded_ids().is_empty());
    assert!(has_line(&out, "加载插件 `base` 失败"), "{out:?}");
    assert!(has_line(&out, "加载插件 `app` 失败"), "{out:?}");
    assert!(has_line(&out, "失败 2"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn consecutive_event_failures_auto_disable_and_can_recover() {
    let (dir, plugins, state, mut host) = setup("auto-disable");
    write_atlas(&plugins, "calm", "1.0.0", &[], b"calm");
    write_atlas(&plugins, "flaky", "1.0.0", &[], b"flaky");
    host.set_failure_policy(FailurePolicy {
        max_consecutive_failures: 2,
        ..FailurePolicy::default()
    });
    assert!(host.reload_all().ok);
    clear_calls(&state);
    state.lock().unwrap().fail_event = vec!["flaky".to_owned()];
    let event = Event::new(events::GENERAL_INFO, EventPayload::None);

    // 第一次失败：仍加载；连续失败计数 1；失败记录 1。
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 1, "failures={failures:?}");
    assert_eq!(failures[0].stage, "event");
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);
    let info = host.info("flaky");
    assert!(has_line(&info, "连续失败：1"), "{info:?}");
    assert!(has_line(&info, "失败记录：1"), "{info:?}");

    // 第二次连续失败：达到阈值 → 自动卸载 + `disable` 失败记录。
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 2, "failures={failures:?}");
    assert_eq!(failures[0].stage, "event");
    assert_eq!(failures[1].stage, "disable");
    assert!(
        failures[1].message.contains("阈值 2"),
        "{}",
        failures[1].message
    );
    assert_eq!(host.loaded_ids(), vec!["calm"]);
    assert!(
        calls(&state).contains(&"unload:flaky".to_owned()),
        "calls={:?}",
        calls(&state)
    );
    assert_eq!(state.lock().unwrap().loaded, vec!["calm"]);
    let info = host.info("flaky");
    assert!(has_line(&info, "状态：未加载"), "{info:?}");
    assert!(has_line(&info, "失败记录：3"), "{info:?}");
    assert!(has_line(&info, "最近错误：[disable]"), "{info:?}");
    assert_eq!(host.event_failure_lines().len(), 3);
    assert!(host
        .event_failure_lines()
        .iter()
        .all(|line| line.contains("[event]") || line.contains("[disable]")));

    // 被自动禁用后：事件不再调用该插件；其他插件照常。
    clear_calls(&state);
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(calls(&state), vec!["event:calm:mcdr.general_info"]);

    // 解除故障后重新加载（`plugin load`/`reloadall` 即重试）：连续失败清零，失败记录保留可查询。
    state.lock().unwrap().fail_event.clear();
    let out = host.load("flaky.atlas");
    assert!(out.ok, "{out:?}");
    let failures = host.dispatch_event(&event);
    assert!(failures.is_empty(), "{failures:?}");
    let info = host.info("flaky");
    assert!(has_line(&info, "状态：已加载"), "{info:?}");
    // 重新加载时自身收到 `mcdr.plugin_loaded`（1）+ 之后的 general_info（1）。
    assert!(has_line(&info, "已分发事件：2"), "{info:?}");
    assert!(has_line(&info, "连续失败：0"), "{info:?}");
    assert!(has_line(&info, "失败记录：3"), "{info:?}");

    // 成功回调清零连续失败：阈值 2 下 失败→成功→失败 不触发自动禁用。
    state.lock().unwrap().fail_event = vec!["flaky".to_owned()];
    assert_eq!(host.dispatch_event(&event).len(), 1);
    state.lock().unwrap().fail_event.clear();
    assert!(host.dispatch_event(&event).is_empty());
    state.lock().unwrap().fail_event = vec!["flaky".to_owned()];
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 1, "只应有一次 event 失败：{failures:?}");
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);

    // 阈值 0 = 关闭自动禁用：连续失败仍保持加载。
    host.set_failure_policy(FailurePolicy {
        max_consecutive_failures: 0,
        ..FailurePolicy::default()
    });
    for _ in 0..4 {
        let _ = host.dispatch_event(&event);
    }
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn invalid_manifest_and_cycle_are_reported_in_reconcile() {
    let (dir, plugins, _state, mut host) = setup("errors");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base");
    assert!(host.reload_all().ok);

    // 循环依赖：解析失败并记录，已有已加载插件保持不变。
    write_atlas(&plugins, "cyc_a", "1.0.0", &["cyc_b"], b"a");
    write_atlas(&plugins, "cyc_b", "1.0.0", &["cyc_a"], b"b");
    let out = host.reload_changed();
    assert!(!out.ok, "{out:?}");
    assert!(has_line(&out, "依赖解析失败"), "{out:?}");
    assert!(has_line(&out, "循环依赖"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base"]);
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.stage == "resolve"));

    // 移除循环插件后恢复正常。
    fs::remove_file(plugins.join("cyc_a.atlas")).unwrap();
    fs::remove_file(plugins.join("cyc_b.atlas")).unwrap();

    // manifest 错误的启用插件：列出并记为失败，其余插件照常加载。
    let broken = plugins.join("broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(
        broken.join("manifest.yml"),
        "id: Broken\nversion: 1.0.0\nentry: plugin.wasm\n",
    )
    .unwrap();
    fs::write(broken.join("plugin.wasm"), b"x").unwrap();
    let out = host.reload_changed();
    assert!(!out.ok, "{out:?}");
    assert!(has_line(&out, "无效"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["base"]);
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.stage == "discover"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dispatch_event_isolates_per_plugin_failures() {
    let (dir, plugins, state, mut host) = setup("events");
    write_atlas(&plugins, "base", "1.0.0", &[], b"base");
    write_atlas(&plugins, "app", "1.0.0", &["base@^1.0.0"], b"app");
    assert!(host.reload_all().ok);
    clear_calls(&state);

    let event = Event::new(events::GENERAL_INFO, EventPayload::None);
    assert!(host.dispatch_event(&event).is_empty());
    assert_eq!(
        calls(&state),
        vec![
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info"
        ]
    );

    // app 的回调失败：记录并继续，其他插件仍收到事件，已加载状态不变。
    state.lock().unwrap().fail_event = vec!["app".to_owned()];
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].plugin_id, "app");
    assert_eq!(failures[0].stage, "event");
    assert!(failures[0].message.contains("mcdr.general_info"));
    assert_eq!(
        calls(&state),
        vec![
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info",
            "event:base:mcdr.general_info",
            "event:app:mcdr.general_info"
        ]
    );
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.stage == "event"));
    assert_eq!(host.loaded_ids(), vec!["base", "app"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stub_runtime_records_components_without_executing() {
    let mut runtime = StubRuntime::new();
    let manifest =
        PluginManifest::new("demo", Version::new(1, 0, 0), "plugin.wasm", vec![], vec![]).unwrap();
    assert!(runtime.load(&manifest, b"\0asm-bytes").is_ok());
    assert_eq!(runtime.loaded_ids(), vec!["demo"]);
    assert_eq!(runtime.component("demo"), Some(&b"\0asm-bytes"[..]));
    assert!(runtime
        .on_event(
            "demo",
            &Event::new(events::GENERAL_INFO, EventPayload::None)
        )
        .is_ok());
    assert!(runtime.unload("demo").is_ok());
    assert!(runtime.loaded_ids().is_empty());
    assert!(runtime.component("demo").is_none());
    // 空组件被拒绝。
    assert!(runtime.load(&manifest, b"").is_err());

    // 宿主 + 占位执行器：生命周期照常工作（不执行 WASM）。
    let dir = temp_dir("stub");
    let plugins = dir.join("plugins");
    fs::create_dir_all(&plugins).unwrap();
    write_atlas(&plugins, "demo", "1.0.0", &[], b"component");
    let mut host = PluginHost::with_stub_runtime(vec![plugins]);
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["demo"]);
    let info = host.info("demo");
    assert!(info.ok, "{info:?}");
    assert!(has_line(&info, "状态：已加载"), "{info:?}");
    let help = host.help_lines();
    assert!(
        help.iter().any(|line| line.contains("已加载插件：demo")),
        "{help:?}"
    );
    let state = PluginState::Loaded;
    assert_eq!(state.label(), "已加载");
    assert_eq!(PluginState::Disabled.label(), "已禁用");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn failure_window_resets_count_outside_window() {
    let (dir, plugins, state, mut host) = setup("failure-window");
    write_atlas(&plugins, "calm", "1.0.0", &[], b"calm");
    write_atlas(&plugins, "flaky", "1.0.0", &[], b"flaky");
    host.set_failure_policy(FailurePolicy {
        max_consecutive_failures: 2,
        window_ms: 1000,
        backoff_ms: 0,
    });
    assert!(host.reload_all().ok);
    state.lock().unwrap().fail_event = vec!["flaky".to_owned()];
    let event = Event::new(events::GENERAL_INFO, EventPayload::None);

    // t=10_000：第一次失败；t=12_000 已超过 1000ms 窗口 → 计数先清零再计 1，不触发自动禁用。
    host.poll_timers(10_000);
    assert_eq!(host.dispatch_event(&event).len(), 1);
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);
    host.poll_timers(12_000);
    assert_eq!(host.dispatch_event(&event).len(), 1);
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);
    let info = host.info("flaky");
    assert!(has_line(&info, "连续失败：1"), "{info:?}");

    // 窗口内（t=12_500）再失败：连续计数达 2 → 自动禁用（event + disable 两条失败记录）。
    host.poll_timers(12_500);
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 2, "failures={failures:?}");
    assert_eq!(failures[0].stage, "event");
    assert_eq!(failures[1].stage, "disable");
    assert_eq!(host.loaded_ids(), vec!["calm"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auto_disabled_plugin_respects_backoff_before_reload() {
    let (dir, plugins, state, mut host) = setup("failure-backoff");
    write_atlas(&plugins, "calm", "1.0.0", &[], b"calm");
    write_atlas(&plugins, "flaky", "1.0.0", &[], b"flaky");
    host.set_failure_policy(FailurePolicy {
        max_consecutive_failures: 1,
        window_ms: 0,
        backoff_ms: 1000,
    });
    assert!(host.reload_all().ok);
    state.lock().unwrap().fail_event = vec!["flaky".to_owned()];
    let event = Event::new(events::GENERAL_INFO, EventPayload::None);

    // t=5_000 自动禁用 → 退避至 t=6_000。
    host.poll_timers(5_000);
    let failures = host.dispatch_event(&event);
    assert_eq!(failures.len(), 2, "failures={failures:?}");
    assert!(failures[1].message.contains("退避 1000 ms"), "{failures:?}");
    assert_eq!(host.loaded_ids(), vec!["calm"]);

    // 退避期内重新加载被拒（t=5_500；剩余 500 ms），且 info 显示退避剩余。
    host.poll_timers(5_500);
    let info = host.info("flaky");
    assert!(has_line(&info, "退避剩余：500 ms"), "{info:?}");
    state.lock().unwrap().fail_event.clear();
    let out = host.load("flaky.atlas");
    assert!(!out.ok, "{out:?}");
    assert!(has_line(&out, "退避期"), "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["calm"]);

    // 退避到期（t=6_000）后可正常重新加载。
    host.poll_timers(6_000);
    let out = host.load("flaky.atlas");
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids(), vec!["calm", "flaky"]);
    let info = host.info("flaky");
    assert!(has_line(&info, "状态：已加载"), "{info:?}");
    let _ = fs::remove_dir_all(&dir);
}
