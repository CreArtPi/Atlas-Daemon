//! atlas-plugin：原生插件宿主（M0）。
//!
//! 职责见《Atlas-MCDR-rust》§3.7：WASM 宿主、manifest、host API。
//!
//! 当前已落地（均含测试）：
//! - [`manifest`]：插件 manifest（YAML）解析/校验/渲染、语义化版本与依赖约束、可声明权限清单（原型草案）；
//! - [`package`]：`.atlas` 单文件容器（`ATLASP01` 魔数 + manifest + 组件载荷）编解码、开发形态目录加载、
//!   目录打包为 `.atlas`；
//! - [`resolve`]：依赖存在性/版本约束检查与加载顺序求解（拓扑排序、循环检测、确定性顺序）；
//! - [`host`]：插件宿主生命周期——目录发现（`.atlas`/`.atlas.disabled`/开发目录）、加载/卸载/重载/
//!   启用/禁用、依赖顺序与不变量、`reloadall`/`reload plugin` 对账、失败记录、事件分发；
//!   执行器由 [`host::PluginRuntime`] 注入（CLI 当前用 [`host::StubRuntime`] 占位），实现
//!   `atlas_core::plugin::PluginControl` 供内置命令与控制循环调用；
//! - [`shared`]：`SharedPluginHost`（`Arc<Mutex<PluginHost>>`）——同时供控制循环/内置命令使用，
//!   并把全部内置事件经事件总线转发给已加载插件（owner = `atlas.plugins`，优先级 2000）。
//!
//! - [`wasm`]（默认开启的 `wasm-runtime` feature）：wasmtime 执行器 [`wasm::WasmRuntime`]——原型 ABI v1
//!   （`atlas_on_event` / `atlas_on_load` / `atlas_on_unload` 导出 + `atlas.handle_len`/`handle_read`/`log`
//!   导入），句柄表传事件数据，fuel + epoch + `StoreLimits` + `max_wasm_stack` + 句柄数配额，
//!   trap 后惰性重建实例。S0 第 3 条线结论见 `spike/wasm-host/REPORT.md`。
//!
//! - 插件日志：`atlas.log` 收集为 [`host::PluginLogLine`]（`PluginHost::take_logs`；
//!   `atlas-cli` 以 `[plugin:<id>] ...` 输出到控制台；`on_load`/`on_event`/`on_unload` 均覆盖）。
//!
//! 待实现：完整 host API（事件订阅/命令注册/配置读写/权限查询的插件侧接口与 SDK）、
//! 插件注册命令与 `!!help` 帮助（FR-CMD-04 插件部分）、签名增强（在线吊销/密钥库）、
//! 失败策略时间窗/退避、插件日志上报（FR-XS-16 节点日志条目 P1）。

mod command_args;
pub mod host;
pub mod json;
pub mod manifest;
pub mod package;
pub mod resolve;
pub mod shared;
pub mod signature;
#[cfg(feature = "wasm-runtime")]
pub mod wasm;

pub use host::{
    CapabilityViolation, CommandRegistration, FailurePolicy, PluginFailure, PluginHost,
    PluginLogLine, PluginRuntime, PluginState, PluginSummary, StubRuntime, SubscriptionUpdate,
};
pub use manifest::{
    PluginDependency, PluginError, PluginManifest, Version, VersionRequirement, KNOWN_PERMISSIONS,
    MANIFEST_FILE_NAME,
};
pub use package::{AtlasPackage, PACKAGE_MAGIC, SIGNED_PACKAGE_MAGIC};
pub use resolve::resolve_load_order;
pub use shared::{SharedPluginHost, PLUGIN_LISTENER_OWNER, PLUGIN_LISTENER_PRIORITY};
pub use signature::{SignaturePolicy, SignatureVerdict, TrustStore};
#[cfg(feature = "wasm-runtime")]
pub use wasm::{PluginLog, WasmRuntime, WasmRuntimeConfig, WasmRuntimeStats};
