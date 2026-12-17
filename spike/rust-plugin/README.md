# 示例 Rust 原生插件 + 宿主验证（`spike/rust-plugin`）

独立于主工作区的示例 workspace（`spike/` 在根 workspace `exclude` 中），验证 **Rust 原生插件编译到 `wasm32-unknown-unknown`** 后能通过 `atlas-plugin` 的 `WasmRuntime`（原型 ABI v1）真正执行，并作为后续 SDK 的 ABI 参考。

- `plugin/`：示例插件（`cdylib`，**已改用 `atlas-plugin-sdk` 薄封装**：`atlas_on_*` 导出宏 + `atlas::*` API；不需要 WASI / wasm-bindgen）：加载时注册 `!!hello` 命令（`register_command("!!", "hello", ...)`）、读写配置 `greeting`、加载/卸载/事件/命令写日志；`text:panic` 载荷时故意 panic 以验证 trap 隔离。日志/命令/配置行为与裸 ABI 版一致。
- `harness/`：宿主侧验证程序（依赖 `atlas-plugin` 的 `WasmRuntime`）：加载构建出的 `.wasm`，驱动事件、panic、重建与卸载，断言日志内容、级别与统计。
- 构建产物：`target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm`（约 **34 KB**，含 SDK 薄封装）。
- 结论与实测记录：见 [`REPORT.md`](REPORT.md)。

## 用法

```powershell
# 1) 构建示例插件（wasm32-unknown-unknown；目标已通过 rustup 安装）
cargo build --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin `
    --target wasm32-unknown-unknown --release

# 2) 宿主验证（日志/载荷/panic 隔离/重建/卸载）
cargo run --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin-harness -- `
    spike/rust-plugin/target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm
```

CLI 端到端（手动验证脚本：`.superpowers/sdd/.../scripts/verify_rust_plugin_cli.py`）：把 `.wasm` 与 `manifest.yml` 放进 `plugins/rustdemo/` → `atlas-cli plugin validate` / `plugin pack` / `cmd !!atlas plugin reloadall` / `run`（假服务端），确认 `plugin info` 显示 `状态：已加载`、`已分发事件：4`，`!!hello world` 回复 `[MCDR] rust-plugin: command !!hello -> args=world (source=console, level=4)`，插件日志 `[plugin:rustdemo] rust-plugin: ...` 输出到控制台，且 `config\rustdemo\config.yml` 写入 `greeting: hello from config`（manifest 需声明 `event.listen`、`command.register`、`config.read`、`config.write`）。

## 与主工作区测试的关系

需要 `wasm32-unknown-unknown` 目标与单独构建步骤，故本目录不进入 `cargo test --workspace`；由 `harness` 与手动 CLI 脚本验证。对应的宿主侧回归测试（实例化阶段 fuel 预算、WAT 构造器等）在 `crates/atlas-plugin/tests/wasm.rs`。
