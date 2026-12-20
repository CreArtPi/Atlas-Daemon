//! Atlas Configuration Hub（Phase 1 核心）。
//!
//! 统一配置注册、Schema 校验、格式保留 Provider、单文件安全写入、revision/历史/备份/回滚、
//! 权限判定与 CLI/未来插件/远程适配所需的服务层。详细设计见
//! `docs/superpowers/specs/2026-12-20-atlas-configuration-hub-phase0-design.md`。

pub mod audit;
pub mod builtins;
pub mod discovery;
pub mod document;
pub mod error;
pub mod events;
pub mod json;
pub mod minecraft;
pub mod permissions;
pub mod provider;
pub mod providers;
pub mod registry;
pub mod schema;
pub mod service;
pub mod value;

/// Configuration Hub API 版本（与插件 API 1.1 的 Hub 子版本对应）。
pub const CONFIG_HUB_API_VERSION: u32 = 1;

pub use document::{ConfigFormat, RewritePolicy};
pub use error::{ConfigError, ConfigErrorCode, ConfigResult};
pub use registry::{ConfigEntry, ConfigId};
pub use service::{ConfigContext, ConfigHubOptions, ConfigService};
