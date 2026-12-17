//! 可共享的插件宿主：`Arc<Mutex<PluginHost>>` 包装，实现 [`PluginControl`] 并可挂到事件总线。
//!
//! 运行循环需要同时：
//! - 把插件宿主交给 `NodeController`（`!!atlas plugin ...`、`reload plugin`、`status`、`!!help`）；
//! - 在事件总线上注册转发监听器（每个内置事件一个；owner = [`PLUGIN_LISTENER_OWNER`]，
//!   优先级 [`PLUGIN_LISTENER_PRIORITY`] = 500，在内置默认 1000 之前，便于插件修改/全局取消事件），
//!   事件到达时按加载顺序
//!   分发给所有已加载插件（单插件失败/panic 记入宿主 failures，不影响主循环与其他监听器）。
//!
//! 当前自定义事件没有统一下发入口，暂只覆盖 [`events::ALL`] 的 12 个内置事件；
//! 事件到插件回调的映射（host API）待原生插件 API 落地。

use std::sync::{Arc, Mutex, MutexGuard};

use atlas_core::event::{events, Event, EventBus, EventError, Handler};
use atlas_core::plugin::{
    PluginControl, PluginControlOutcome, PluginEmittedEvent, PluginPermissionUpdate,
    PluginServerWrite,
};

use crate::host::{PluginFailure, PluginHost, RuntimeSnapshot};

/// 事件总线转发监听器的 owner（可用 `EventBus::unregister_owner` 整体注销）。
pub const PLUGIN_LISTENER_OWNER: &str = "atlas.plugins";
/// 事件总线转发监听器优先级：默认 1000 之前（插件先收到事件，可修改载荷/全局取消，
/// 之后的内置监听器——CLI 打印、日志采集等——看到生效载荷或被跳过）。
pub const PLUGIN_LISTENER_PRIORITY: i32 = 500;

/// 可在事件总线、控制循环与内置命令之间共享的插件宿主。
#[derive(Clone)]
pub struct SharedPluginHost {
    inner: Arc<Mutex<PluginHost>>,
}

impl SharedPluginHost {
    pub fn new(host: PluginHost) -> Self {
        Self {
            inner: Arc::new(Mutex::new(host)),
        }
    }

    pub fn from_arc(inner: Arc<Mutex<PluginHost>>) -> Self {
        Self { inner }
    }

    pub fn shared(&self) -> Arc<Mutex<PluginHost>> {
        Arc::clone(&self.inner)
    }

    /// 在锁内访问宿主（互斥锁被 panic 污染时恢复内部数据；事件回调 panic 已由 `dispatch_event` 隔离）。
    pub fn with_host<R>(&self, action: impl FnOnce(&mut PluginHost) -> R) -> R {
        let mut guard = self.lock();
        action(&mut guard)
    }

    fn lock(&self) -> MutexGuard<'_, PluginHost> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 在事件总线上为全部内置事件注册转发监听器；返回注册数量。
    pub fn attach_to_bus(&self, bus: &mut EventBus) -> Result<usize, EventError> {
        // 全部内置事件 + Atlas 自有事件（如跨服消息桥接 `atlas.bridge_message`）。
        let names: Vec<&'static str> = events::ALL
            .into_iter()
            .chain(events::ATLAS_EVENTS)
            .collect();
        for name in &names {
            let shared = self.clone();
            let handler: Handler = Arc::new(move |event: &Event| {
                shared.dispatch_to_plugins(event);
            });
            bus.register(
                name,
                Some(PLUGIN_LISTENER_PRIORITY),
                Some(PLUGIN_LISTENER_OWNER),
                handler,
            )?;
        }
        // 自定义事件兜底转发器：非内置/非 Atlas 自有事件（插件 `atlas.emit_event` 等）经此送达插件。
        let shared = self.clone();
        let fallback: Handler = Arc::new(move |event: &Event| {
            shared.dispatch_to_plugins(event);
        });
        bus.register_fallback(
            Some(PLUGIN_LISTENER_PRIORITY),
            Some(PLUGIN_LISTENER_OWNER),
            fallback,
        );
        Ok(names.len())
    }

    /// 把事件分发给已加载插件（等价于 `with_host(|host| host.dispatch_event(event))`）。
    pub fn dispatch_to_plugins(&self, event: &Event) -> Vec<PluginFailure> {
        self.lock().dispatch_event(event)
    }

    /// 更新插件可见的权限快照（`atlas.permission_level` 查询用；值未变化时不通知执行器）。
    pub fn set_permissions(&self, permissions: &atlas_core::permission::PermissionFile) {
        self.lock().set_permissions(permissions);
    }

    /// 更新插件可见的节点运行时快照（`atlas.server_status` / `atlas.online_players`）。
    pub fn set_runtime_snapshot(&self, snapshot: &RuntimeSnapshot) {
        self.lock().set_runtime_snapshot(snapshot);
    }
}

impl PluginControl for SharedPluginHost {
    fn plugin_list(&mut self) -> PluginControlOutcome {
        self.lock().list()
    }

    fn plugin_info(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.lock().info(plugin_id)
    }

    fn plugin_load(&mut self, file_name: &str) -> PluginControlOutcome {
        self.lock().load(file_name)
    }

    fn plugin_enable(&mut self, file_name: &str) -> PluginControlOutcome {
        self.lock().enable(file_name)
    }

    fn plugin_reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.lock().reload(plugin_id)
    }

    fn plugin_unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.lock().unload(plugin_id)
    }

    fn plugin_disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.lock().disable(plugin_id)
    }

    fn plugin_reloadall(&mut self) -> PluginControlOutcome {
        self.lock().reload_all()
    }

    fn plugin_reload_changed(&mut self) -> PluginControlOutcome {
        self.lock().reload_changed()
    }

    fn plugin_help(&mut self) -> Vec<String> {
        self.lock().help_lines()
    }

    fn plugin_counts(&mut self) -> (usize, usize) {
        self.lock().counts()
    }

    fn plugin_event_failures(&mut self) -> Vec<String> {
        self.lock().event_failure_lines()
    }

    fn plugin_take_logs(&mut self) -> Vec<(String, i32, String)> {
        self.lock()
            .take_logs()
            .into_iter()
            .map(|line| (line.plugin_id, line.level, line.message))
            .collect()
    }

    fn plugin_commands(&mut self) -> Vec<atlas_core::plugin::PluginCommandInfo> {
        self.lock().registered_commands()
    }

    fn plugin_execute_command(
        &mut self,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        self.lock()
            .execute_command(name, args, source_level, source)
    }

    fn plugin_take_server_writes(&mut self) -> Vec<PluginServerWrite> {
        self.lock().take_server_writes()
    }

    fn plugin_take_permission_updates(&mut self) -> Vec<PluginPermissionUpdate> {
        self.lock().take_permission_updates()
    }

    fn plugin_poll_timers(&mut self, now_ms: u64) -> Vec<String> {
        self.lock().poll_timers(now_ms)
    }

    fn plugin_gate_decide(&mut self, event: &str, context: &str) -> Option<bool> {
        self.lock().gate_decide(event, context)
    }

    fn plugin_take_cancelled_events(&mut self) -> Vec<(String, String)> {
        self.lock().take_cancelled_events()
    }

    fn plugin_take_emitted_events(&mut self) -> Vec<PluginEmittedEvent> {
        self.lock().take_emitted_events()
    }

    fn plugin_take_permission_events(&mut self) -> Vec<String> {
        self.lock().take_permission_events()
    }

    fn plugin_service_rpc(&mut self) -> Vec<String> {
        self.lock().service_rpc()
    }

    fn plugin_service_background(&mut self) -> Vec<String> {
        self.lock().service_background()
    }
}
