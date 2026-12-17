#![cfg(target_arch = "wasm32")]
//! 示例 Rust 原生插件（**基于 `atlas-plugin-sdk` 薄封装**；目标 `wasm32-unknown-unknown`，无 WASI）。
//!
//! 与原始 ABI 版行为一致（便于对照 SDK 与裸 ABI）：
//! - 加载：注册 `!!hello` 命令（prefix `!!` + name `hello`，level 0）；读取配置 `greeting`（缺失时写入默认值 `hello from config`）；写日志；
//! - 事件：写日志（`mcdr.player_joined` 用 warn 级别）；载荷 `text:panic` 时故意 panic（验证宿主 trap
//!   隔离与实例重建）；
//! - 命令：回复参数/来源/等级并写日志；
//! - 卸载：写日志。
//!
//! SDK 用法见 `crates/atlas-plugin-sdk/src/lib.rs`：`atlas::atlas_on_load!` / `atlas_on_event!` /
//! `atlas_on_command!` / `atlas_on_unload!` 导出回调；`atlas::register_command(prefix, name, desc, level)`（完整触发词 `prefix+name`）/ `config_*` / `log_*` /
//! `reply` 等为 `atlas.*` host API 的薄封装。

use atlas_plugin_sdk as atlas;

atlas::atlas_on_load!(|| {
    let registered = atlas::register_command("!!", "hello", "echo args (Rust example)", 0);
    let greeting = match atlas::config_get("greeting") {
        Some(value) => value,
        None => {
            let written = atlas::config_set("greeting", "hello from config");
            if written != 0 {
                atlas::log_warn(&format!(
                    "rust-plugin: config write greeting failed ({written})"
                ));
            }
            "hello from config".to_owned()
        }
    };
    atlas::log_info(&format!(
        "rust-plugin: loaded (atlas_on_load, hello command registered={registered}, greeting={greeting})"
    ));
});

atlas::atlas_on_event!(|event| {
    if let atlas::EventPayload::Text(text) = &event.payload {
        if text == "panic" {
            panic!("intentional panic from rust plugin for event {}", event.name);
        }
    }
    let level = if event.name == "mcdr.player_joined" {
        atlas::LogLevel::Warn
    } else {
        atlas::LogLevel::Info
    };
    atlas::log(
        level,
        &format!(
            "rust-plugin: event {} -> {}",
            event.name,
            event.payload.describe()
        ),
    );
});

atlas::atlas_on_command!(|command| {
    let line = format!(
        "rust-plugin: command {} -> args={} (source={}, level={})",
        command.name, command.args, command.source, command.source_level
    );
    atlas::log_info(&line);
    vec![line]
});

atlas::atlas_on_unload!(|| {
    atlas::log_info("rust-plugin: unloaded (atlas_on_unload)");
});
