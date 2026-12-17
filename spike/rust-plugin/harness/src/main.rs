//! 示例 Rust 插件宿主验证：用 `atlas-plugin` 的 `WasmRuntime`（原型 ABI v1）加载并驱动
//! `atlas_rust_plugin.wasm`，检查日志、事件载荷读取、命令执行、配置读写、panic/trap 隔离与
//! 实例重建、卸载回调。
//!
//! 用法：
//! ```text
//! cargo build --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin \
//!     --target wasm32-unknown-unknown --release
//! cargo run --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin-harness -- \
//!     spike/rust-plugin/target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm
//! ```

use std::path::PathBuf;

use atlas_core::event::events;
use atlas_core::event::{Event, EventPayload, Info};
use atlas_plugin::host::PluginRuntime;
use atlas_plugin::manifest::{PluginManifest, Version};
use atlas_plugin::wasm::{WasmRuntime, WasmRuntimeConfig};

fn info_event(message: &str) -> Event {
    Event::new(
        events::GENERAL_INFO,
        EventPayload::Info(Info::server(message)),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let wasm_path = std::env::args().nth(1).unwrap_or_else(|| {
        "spike/rust-plugin/target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm".to_owned()
    });
    let path = PathBuf::from(&wasm_path);
    let bytes = std::fs::read(&path).map_err(|error| {
        format!(
            "读取 {} 失败：{error}（先构建：cargo build --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin --target wasm32-unknown-unknown --release）",
            path.display()
        )
    })?;
    println!("wasm: {} ({} bytes)", path.display(), bytes.len());

    let mut runtime = WasmRuntime::new(WasmRuntimeConfig::default())?;
    // 配置存储根目录（`<root>/rust_demo/config.yml`）；放在 spike 的 target 下（已 gitignore）。
    let config_root = PathBuf::from("spike/rust-plugin/target/test-tmp/harness-config");
    let _ = std::fs::remove_dir_all(&config_root);
    runtime.set_config_dir(config_root.clone());
    let manifest = PluginManifest::new(
        "rust_demo",
        Version::new(0, 1, 0),
        "plugin.wasm",
        vec![
            "event.listen".to_owned(),
            "config.read".to_owned(),
            "config.write".to_owned(),
        ],
        vec![],
    )?;
    runtime.load(&manifest, &bytes)?;
    println!(
        "DEBUG logs after load: {:?}",
        runtime
            .logs()
            .iter()
            .map(|l| l.message.clone())
            .collect::<Vec<_>>()
    );

    runtime.on_event(
        "rust_demo",
        &Event::new(events::SERVER_START, EventPayload::None),
    )?;
    runtime.on_event("rust_demo", &info_event("hello from harness"))?;
    runtime.on_event(
        "rust_demo",
        &Event::new(
            events::PLAYER_JOINED,
            EventPayload::Player {
                name: "Alice".to_owned(),
            },
        ),
    )?;

    // 插件 panic：宿主应隔离为 trap 并记录，随后重建实例继续服务。
    let panic_event = Event::new(events::USER_INFO, EventPayload::Text("panic".to_owned()));
    match runtime.on_event("rust_demo", &panic_event) {
        Ok(()) => return Err("期望插件 panic 触发 trap，但调用成功".into()),
        Err(error) => println!("panic event -> {error}"),
    }
    assert_eq!(runtime.stats().traps, 1, "stats={:?}", runtime.stats());
    runtime.on_event("rust_demo", &info_event("after recover"))?;
    assert_eq!(runtime.stats().rebuilds, 1, "stats={:?}", runtime.stats());

    // 命令：`atlas.register_command("!!", "hello", ...)` 注册的 `!!hello` 经 `atlas_on_command` 执行、`atlas.reply` 回复。
    let replies = runtime.on_command("rust_demo", "!!hello", "world", 3, "Alice")?;
    assert_eq!(
        replies,
        vec!["rust-plugin: command !!hello -> args=world (source=Alice, level=3)".to_owned()],
        "replies={replies:?}"
    );
    assert_eq!(
        runtime.stats().commands_ok,
        1,
        "stats={:?}",
        runtime.stats()
    );

    runtime.unload("rust_demo")?;
    // 配置持久化：`<root>/rust_demo/config.yml` 写入 `greeting`；重建实例后 on_load 读回同一值。
    let config_file = config_root.join("rust_demo").join("config.yml");
    let config_text = std::fs::read_to_string(&config_file)
        .map_err(|error| format!("读取配置 {} 失败：{error}", config_file.display()))?;
    let config = atlas_core::config::Config::parse(&config_text)?;
    assert_eq!(
        config.get_str("greeting"),
        Some("hello from config"),
        "config={config_text}"
    );
    println!(
        "config: {} (greeting={:?})",
        config_file.display(),
        config.get_str("greeting")
    );
    let _ = std::fs::remove_dir_all(&config_root);
    let logs = runtime.take_logs();
    println!("--- plugin logs ({}) ---", logs.len());
    for log in &logs {
        println!("[level={}] {}", log.level, log.message);
    }
    println!("stats: {:?}", runtime.stats());

    let messages: Vec<&str> = logs.iter().map(|log| log.message.as_str()).collect();
    let expected = [
        "rust-plugin: loaded (atlas_on_load, hello command registered=0, greeting=hello from config)",
        "rust-plugin: event mcdr.server_start -> none",
        "rust-plugin: event mcdr.general_info -> info:hello from harness",
        "rust-plugin: event mcdr.player_joined -> player:Alice",
        "rust-plugin: event mcdr.general_info -> info:after recover",
        "rust-plugin: command !!hello -> args=world (source=Alice, level=3)",
        "rust-plugin: unloaded (atlas_on_unload)",
    ];
    for needle in expected {
        assert!(
            messages.iter().any(|message| *message == needle),
            "缺少日志 `{needle}`；实际：{messages:?}"
        );
    }
    // 重建实例会再次触发 `atlas_on_load`（至少 2 次）。
    let loaded_count = messages
        .iter()
        .filter(|message| message.starts_with("rust-plugin: loaded (atlas_on_load"))
        .count();
    assert!(loaded_count >= 2, "loaded_count={loaded_count}");
    let player_log = logs
        .iter()
        .find(|log| log.message.contains("mcdr.player_joined"))
        .expect("player log");
    assert_eq!(player_log.level, 1, "player_joined 应为 warn 级别");

    println!("OK: example Rust plugin executed through ABI v1 (logs/events/commands/config/panic isolation/unload)");
    Ok(())
}
