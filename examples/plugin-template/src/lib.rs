//! Atlas 原生插件模板（Rust + `atlas-plugin-sdk`）。
//!
//! 构建（见同目录 README）：
//! `cargo build --release --target wasm32-unknown-unknown`
//! 然后把产物复制为 `plugins/template_demo/plugin.wasm`（与同目录 `manifest.yml` 放一起）。
//!
//! 能力：注册 `!!hello` 命令、订阅 `mcdr.general_info`、读取/写入配置。
//! 更多 API 见 `docs/PLUGIN_DEV.md` 与 `crates/atlas-plugin-sdk/src/lib.rs`。

use atlas_plugin_sdk::*;

/// 插件加载：补配置默认值、订阅事件、注册命令。
fn on_load() {
    if config_get("greeting").is_none() {
        let _ = config_set("greeting", "hello from template");
    }
    let _ = subscribe("mcdr.general_info");
    let _ = register_command("!!", "hello", "say hello", 0);
}

/// 事件回调：只做轻量示例（`general_info` 高频，避免重逻辑与大量日志）。
fn on_event(event: &Event) {
    if event.name == "mcdr.general_info" {
        if let Some(message) = event_field("info.message") {
            if message.contains("joined the game") {
                log_info(&format!("template saw: {message}"));
            }
        }
    }
}

/// `!!hello [name]`：读取配置并回复（返回的每行由导出宏经 `reply` 回复）。
fn on_command(command: &Command) -> Vec<String> {
    if command.name != "!!hello" {
        return Vec::new();
    }
    let greeting = config_get("greeting").unwrap_or_else(|| "hello".to_owned());
    let target = command.arg(0).unwrap_or("world");
    vec![format!("{greeting}, {target}!")]
}

atlas_on_load!(on_load);
atlas_on_event!(on_event);
atlas_on_command!(on_command);
