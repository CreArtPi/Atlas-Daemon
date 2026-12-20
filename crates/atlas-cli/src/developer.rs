//! 开发者模式（P30）：隐藏并禁用“仅对开发有效”的功能。
//!
//! 关闭（默认）时：
//! - `plugin pack` / `plugin sign` / `plugin validate`（插件开发/发布工具）不可用；
//! - `migrate scan` / `migrate precheck`（迁移预检静态扫描）不可用；
//! - `debug_http_*` 节点调试口禁用（配置了 `debug_http_enabled: true` 时 `run` 启动报错）；
//! - `usage`/帮助不列出上述入口。
//!
//! 开启方式（任一即可）：
//! - CLI 全局参数 `--developer-mode`（任意位置，例如 `atlas-cli --developer-mode plugin pack <dir>`）；
//! - 环境变量 `ATLAS_DEVELOPER_MODE=1|true|yes|on`；
//! - `config.yml` 的 `developer_mode: true`（对 `run`/`cmd`/`migrate scan --dir` 生效）。
//!
//! 保留可用（非开发者模式）：`init`/`run`/`cmd`、`plugin load/reload/...`（游戏内/控制台命令）、
//! `storage`、`migrate config`、`audit`、`upgrade`、`metrics`、`health` 等运维/安全功能。
//!
//! **安全边界（重要）**：开发者模式**只控制上述开发工具/调试口是否可用**，不是权限来源：
//! - 不授予任何权限（admin/owner 等），不改变 `--as-player` 的权限判定；`!!atlas` 管理命令仍需 `admin`；
//! - 不降低安全等级：签名策略（`off/warn/enforce`）、调试口 token 鉴权与回环绑定限制、审计哈希链、
//!   插件沙箱/权限校验/配额等保持原样，不会因 `developer_mode: true` 或 `--developer-mode` 放宽；
//! - 不得在权限判定、签名校验、鉴权、审计等安全路径中读取本模块状态。

use std::sync::atomic::{AtomicBool, Ordering};

use atlas_core::config::Config;

use crate::storage::config_bool;

/// 环境变量名：开发者模式（`1`/`true`/`yes`/`on` 为开启）。
pub const ENV_NAME: &str = "ATLAS_DEVELOPER_MODE";

/// 统一的未启用提示（命令 stderr / 文档共用）。
pub const HINT: &str = "仅在开发者模式下可用（使用 --developer-mode、ATLAS_DEVELOPER_MODE=1 或 config.yml 的 developer_mode: true）";

static CLI_FLAG: AtomicBool = AtomicBool::new(false);

/// 记录本次进程是否带 `--developer-mode`（`main` 解析并移除该全局参数后调用）。
pub fn set_cli_flag(enabled: bool) {
    CLI_FLAG.store(enabled, Ordering::Relaxed);
}

/// 当前进程是否带 `--developer-mode`。
pub fn cli_flag() -> bool {
    CLI_FLAG.load(Ordering::Relaxed)
}

/// 解析环境变量值（`1`/`true`/`yes`/`on`，忽略大小写与空白）。
pub fn env_value_enabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// 当前环境变量是否开启开发者模式。
pub fn env_enabled() -> bool {
    env_value_enabled(std::env::var(ENV_NAME).ok().as_deref())
}

/// 配置 `developer_mode` 是否开启（缺失=false；非法值按 false 处理并告警）。
pub fn config_enabled(config: &Config) -> bool {
    match config_bool(config, "developer_mode", false) {
        Ok(enabled) => enabled,
        Err(error) => {
            eprintln!("atlas-cli: {error}（developer_mode 按 false 处理）");
            false
        }
    }
}

/// 纯函数组合（便于测试）：任一来源为 true 即开启。
pub fn resolve(flag: bool, env: bool, config: bool) -> bool {
    flag || env || config
}

/// 当前是否启用开发者模式；`config` 为 `None` 时仅看 CLI 参数/环境变量。
pub fn is_enabled(config: Option<&Config>) -> bool {
    resolve(
        cli_flag(),
        env_enabled(),
        config.map(config_enabled).unwrap_or(false),
    )
}

/// 读取指定目录的 `config.yml`（不存在/解析失败返回 None；不触发迁移）。
pub fn read_config(dir: &str) -> Option<Config> {
    let text = std::fs::read_to_string(std::path::Path::new(dir).join("config.yml")).ok()?;
    Config::parse(&text).ok()
}

/// 校验开发者专用功能是否可用；不可用时向 stderr 输出统一提示并返回 false。
pub fn require_dev_only(feature: &str, config: Option<&Config>) -> bool {
    if is_enabled(config) {
        return true;
    }
    eprintln!("atlas-cli: {feature} {HINT}");
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_and_env_value_truth_table() {
        assert!(!resolve(false, false, false));
        assert!(resolve(true, false, false));
        assert!(resolve(false, true, false));
        assert!(resolve(false, false, true));
        assert!(resolve(false, true, true));
        for raw in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(env_value_enabled(Some(raw)), "{raw}");
        }
        for raw in ["", "0", "false", "no", "off", "enabled", "2"] {
            assert!(!env_value_enabled(Some(raw)), "{raw}");
        }
        assert!(!env_value_enabled(None));
    }

    #[test]
    fn config_enabled_reads_bool_and_string_values() {
        for text in [
            "developer_mode: true\n",
            "developer_mode: \"true\"\n",
            "developer_mode: \"1\"\n",
            "developer_mode: on\n",
        ] {
            let config = Config::parse(text).unwrap();
            assert!(config_enabled(&config), "{text}");
        }
        for text in [
            "handler: vanilla\n",
            "developer_mode: false\n",
            "developer_mode: \"0\"\n",
            "developer_mode: off\n",
        ] {
            let config = Config::parse(text).unwrap();
            assert!(!config_enabled(&config), "{text}");
        }
        let invalid = Config::parse("developer_mode: maybe\n").unwrap();
        assert!(!config_enabled(&invalid));
    }
}
