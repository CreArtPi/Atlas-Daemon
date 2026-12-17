# 示例 Rust 原生插件验证报告（原型 ABI v1）

> **历史记录**：本报告记录实验当时的结果；当时命令前缀为 `!!MCDR`（插件命令为 `!!MCDR <name>`）。
> 现已统一更名为根命令 `!!atlas`，插件命令改为自声明前缀（完整触发词 = `prefix + name`，旧 ABI 默认 `!!`，如 `!!hello`）。
> 下文命令输出中的 `!!MCDR` 为当时实录，保留不改；当前用法见 `docs/USAGE.md` / `docs/PLUGIN_DEV.md`。

- 日期：2026-12-16
- 环境：Windows、rustc 1.98.0、目标 `wasm32-unknown-unknown`（已安装）、atlas-plugin（wasmtime 51.0.1）、wasmtime 无 WASI
- 插件：`plugin/`（`atlas-rust-plugin`，`cdylib`，仅标准库）；宿主验证：`harness/`（`atlas-rust-plugin-harness`）

## 构建与运行结果

| 步骤 | 结果 |
|-|-|
| `cargo build -p atlas-rust-plugin --target wasm32-unknown-unknown --release` | 成功；产物 `atlas_rust_plugin.wasm` = **33,871 字节**（基于 `atlas-plugin-sdk` 薄封装；含命令注册/回复、配置读写与 SDK 导出宏/类型/封装） |
| `harness` 运行（加载 + 4 个成功事件 + 1 个 panic 事件 + 重建 + `hello` 命令 + 配置读写 + 卸载） | 成功；`stats = { loads: 1, unloads: 1, events_ok: 4, events_failed: 1, commands_ok: 1, commands_failed: 0, traps: 1, rebuilds: 1 }`；配置写入 `spike/rust-plugin/target/test-tmp/harness-config/rust_demo/config.yml`（`greeting: hello from config`），重建实例后读回 |
| CLI `plugin validate`（开发目录 / 打包后的 `.atlas`） | `valid`；未签名 → `signature: unsigned [policy=warn]` + 告警（默认策略） |
| CLI `cmd !!MCDR plugin reloadall` | `已加载插件 `rustdemo` (0.1.0)`（真实执行 `atlas_on_load` 与构造器）；`atlas.log` 以 `[plugin:rustdemo] rust-plugin: loaded (atlas_on_load)` 输出 |
| CLI `run` + 假服务端 + `!!MCDR hello world` + `plugin info rustdemo` | `状态：已加载`、`已分发事件：4`、无失败记录、退出码 0；`[MCDR] rust-plugin: command hello -> args=world (source=console, level=4)`；插件日志 `[plugin:rustdemo] ...` 随事件/命令实时输出；`config/rustdemo/config.yml` 写入 `greeting: hello from config` |

`harness` 观察到的插件日志（8 条，顺序；`atlas_on_load` 注册 `hello` 命令并读写配置 `greeting`）：

```text
[level=0] rust-plugin: loaded (atlas_on_load, hello command registered=0, greeting=hello from config)
[level=0] rust-plugin: event mcdr.server_start -> none
[level=0] rust-plugin: event mcdr.general_info -> info:hello from harness
[level=1] rust-plugin: event mcdr.player_joined -> player:Alice
[level=0] rust-plugin: loaded (atlas_on_load, hello command registered=0, greeting=hello from config)   # panic 后重建实例再次触发 on_load（读回已持久化的 greeting）
[level=0] rust-plugin: event mcdr.general_info -> info:after recover
[level=0] rust-plugin: command hello -> args=world (source=Alice, level=3)
[level=0] rust-plugin: unloaded (atlas_on_unload)
```

故意 panic（载荷 `text:panic`）时宿主记录：

```text
插件 `rust_demo` 事件 `mcdr.user_info` trap：UnreachableCodeReached（error while executing at wasm backtrace: ... atlas_on_event）
```

Rust 的 `panic!` 在 wasm32 上以 abort（`unreachable`）结束 → 宿主捕获为 `UnreachableCodeReached` trap；不污染宿主、不影响其他插件；下一次事件前惰性重建实例并恢复。

## 发现的问题与修复（已进入主工作区，含回归测试）

1. **实例化阶段 fuel 预算**：Rust cdylib 带 `(start)` 构造器（`__wasm_call_ctors`）；`WasmRuntime` 原先在实例化后才设置 fuel，构造器以 0 fuel 运行 → `OutOfFuel` 导致加载失败。修复：`WasmRuntime::instantiate` 在 `Linker::instantiate` 前设置 fuel/epoch 预算（与单次回调同额度；`on_load` 前再重置）。回归测试：`crates/atlas-plugin/tests/wasm.rs::start_function_runs_with_quota_budget`（WAT `(start $init)` 循环）。
2. **UTF-8 BOM**：Windows PowerShell 写出的 `manifest.yml` 带 BOM，导致 `未知的 manifest 字段 \u{feff}id` 加载失败。修复：`Config::parse` 与 `PermissionFile::parse` 剥离首 BOM；测试：`crates/atlas-core/tests/config.rs::utf8_bom_is_tolerated`、`tests/permission.rs::utf8_bom_is_tolerated`、`crates/atlas-plugin/tests/plugin.rs::manifest_with_utf8_bom_is_accepted`。
3. **Rust cdylib 默认导出 `memory`**：`atlas.handle_read`/`atlas.log` 取 guest `memory` 导出即可用，无需额外链接参数；`std`（`format!`/`Vec`/字符串）在 `wasm32-unknown-unknown` 正常工作（自带 dlmalloc），不需要 WASI。
4. **错误消息多行**：trap 的 wasm backtrace 含多行；已由 `atlas-cli` 的 `node.error@v1` 上报在 `summary` 中折叠为单行（`detail` 保留原始文本）。
5. **`atlas_on_load` 日志收集**：`WasmRuntime::load` 实例化后原先把 `on_load` 期间写入 Store 的日志留在实例内、未并入运行时日志；修复为加载成功后并入 `WasmRuntime.logs`，`PluginHost` 在每次执行器调用后 `drain_runtime_logs()`，`atlas-cli` 在 `run` 主循环与 `cmd` 结束后以 `[plugin:<id>] ...` 输出（warn/error 带后缀）。回归测试：`crates/atlas-plugin/tests/wasm.rs::wasm_plugin_logs_are_collected_by_host`、`crates/atlas-cli/tests/cli.rs::plugin_logs_are_printed_in_cmd_and_run`。

## 对 SDK 的输入

- 插件侧最小约定稳定可用：`#[no_mangle] pub extern "C" fn atlas_on_event/atlas_on_command/atlas_on_load/atlas_on_unload`（`atlas_on_event` 与 `atlas_on_command` 至少其一）；导入 `#[link(wasm_import_module = "atlas")] extern "C" { handle_len, handle_read, log, register_command, reply, config_get, config_set }`；线性内存指针以 `i32` 传入。
- 命令注册需在 manifest 声明 `command.register` 权限（否则注册被拒并记录 `command` 失败；实测验证过缺权限被拒、加权限后 `!!MCDR hello world` 正常回复）。
- 配置读写需在 manifest 声明 `config.read`/`config.write`；配置存于 `config/<plugin_id>/config.yml`（harness 用 `spike/rust-plugin/target/test-tmp/harness-config`；CLI 用工作目录 `config/`）；首次加载写入 `greeting`，trap 重建后读回同一值（实测）。
- **SDK 已落地**：`crates/atlas-plugin-sdk`（薄封装）提供 `atlas_on_event!/atlas_on_command!/atlas_on_load!/atlas_on_unload!` 导出宏、`Event`/`EventPayload`/`Info`/`Command`/`PermissionLevel` 类型与全部当前 ABI 的 Rust 封装；本示例插件 `spike/rust-plugin/plugin/src/lib.rs` 已改为基于 SDK 实现（行为/日志与裸 ABI 版一致，harness 与 CLI E2E 复验通过）；SDK 原生单元测试 2 个。后续可补：安全句柄读取的更高层封装、示例模板工程、配置对象/数组值、自定义事件扩展载荷/CBOR。
- 当前限制：插件日志已输出到 CLI 控制台（`[plugin:<id>] ...`），但尚未落节点日志文件或按 FR-XS-16 上报模块（节点日志条目 P1）；事件句柄 1 仍为文本原型（结构化字段经 `atlas.event_field` 读取；自定义事件扩展载荷/CBOR 未做）；命令参数支持 `atlas.set_command_args` 声明规格（数量校验、用法、补全候选；候选不强制；不支持引号/转义）；配置值为标量（字符串/整数/布尔；无对象/数组值）；`panic=abort` 不可 unwind；大 payload 需分块读（示例自限 16 KiB，ABI 支持 `offset` 分块）。
- 后续可选：`wasm-opt` 体积优化、`panic=abort` 下 `console` 无输出（panic 信息经 trap 由宿主呈现）、多实例/并发压测、Linux/macOS 上同一 `.wasm` 的复验（产物跨平台通用）。
