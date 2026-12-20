# Atlas 原生插件开发指南（原型 ABI v1）

> 面向插件开发者：从零写一个能跑、能测、能打包签名的 Atlas 原生插件。
> 当前仓库是**节点侧原型**（`atlas-cli` + `crates/atlas-*`）；文中的 ABI、权限与行为以宿主 `crates/atlas-plugin`、`crates/atlas-plugin-sdk`、`crates/atlas-cli` 的当前实现为准，随实现演进可能调整。
>
> 相关文档：
> - [`USAGE.md`](USAGE.md) §5：插件使用速查（安装、`!!atlas plugin ...`、签名策略、生命周期速查）；
> - [`README.md`](../README.md)：命名约定、当前状态与尚未实现项；
> - 可运行示例：`examples/minimal-node/plugins/demo/`（WAT 手写插件 + 假服务端 + `walkthrough.py` 自动走查）、`spike/rust-plugin/`（Rust + SDK 示例与 harness）；
> - 本文示例 `greet_demo` 已用当前 `atlas-cli` 实际构建（wasm 40,283 字节）并在 Windows 上跑通（加载、事件、命令、配置默认值、权限查询、`plugin info` 均验证，见 §3.4）。

## 目录

- [0. 先看结论（TL;DR）](#0-先看结论tldr)
- [1. 插件模型与能力边界](#1-插件模型与能力边界)
- [2. 五分钟上手：hello 插件](#2-五分钟上手hello-插件)
- [3. 完整示例：greet_demo（已实测）](#3-完整示例greet_demo已实测)
- [4. `manifest.yml` 参考](#4-manifestyml-参考)
- [5. 导出回调、生命周期与失败](#5-导出回调生命周期与失败)
- [6. Host API 参考](#6-host-api-参考)
- [7. 事件与订阅参考](#7-事件与订阅参考)
- [8. 配置、命令与权限](#8-配置命令与权限)
- [9. 沙箱、配额与失败策略](#9-沙箱配额与失败策略)
- [10. 打包、签名与分发](#10-打包签名与分发)
- [11. 调试与排错](#11-调试与排错)
- [12. 最佳实践](#12-最佳实践)
- [13. 当前限制（与实现一致）](#13-当前限制与实现一致)
- [附录 A：最小 WAT 插件](#附录-a最小-wat-插件)
- [附录 B：返回码/错误码速查](#附录-b返回码错误码速查)
- [附录 C：相关文件索引](#附录-c相关文件索引)
- [附录 D：迁移说明（`!!MCDR` → `!!atlas` 与自声明前缀）](#附录-d迁移说明mcdr--atlas-与自声明前缀)

---

## 0. 先看结论（TL;DR）

1. 一个 Atlas 原生插件 = **一个 `wasm32-unknown-unknown` 的 core WASM 模块（不需要 WASI）** + **`manifest.yml`**（+ 可选的内联配置默认值）。
2. 推荐用 **Rust + `atlas-plugin-sdk`** 写，SDK 生成 `atlas_on_*` 导出并把 `atlas.*` host API 包成普通 Rust 函数；也可以不用 SDK，直接按裸 ABI（Rust `extern "C"`、C 或 WAT）实现。
3. 内置命令根是 `!!atlas`（旧根 `!!MCDR` 已停用）；插件命令**不挂在 `!!atlas` 下**：注册时自声明前缀，完整触发词 = `prefix + name`（如 `!!pb`、`@foo`、`@@bar`；旧 ABI 默认前缀 `!!` → `!!<name>`）；`!!help` 列出全部插件命令的完整触发词；事件是内置的 `mcdr.*` 总线事件 + Atlas 自有桥接事件 `atlas.bridge_message`（模块 `event.bridge@v1` 转发）；插件配置在 `config/<plugin_id>/config.yml`；权限等级 0–4（guest/user/helper/admin/owner）。
4. 最小闭环：
   ```powershell
   # 1) 写 manifest.yml + Cargo.toml + src/lib.rs
   # 2) 构建（产物在 target/wasm32-unknown-unknown/release/<name>.wasm）
   cargo build --target wasm32-unknown-unknown --release
   # 3) 放进 plugins/<目录>/（目录名或 .atlas 文件名）并运行节点
   atlas-cli run --dir D:\mc-atlas
   # 4) 控制台执行你的完整触发词（如 !!hello / @foo / @@bar；!!help 查看全部）；!!atlas plugin info <id> 查看状态
   ```
5. 发布时用 `atlas-cli --developer-mode plugin validate` 校验、`plugin pack` 打成单文件 `.atlas`、`plugin sign` 签名；运行/校验策略默认 `warn`（未签名告警但仍加载），可切 `enforce`。

> **开发者模式（P30）**：`plugin pack`/`plugin sign`/`plugin validate` 与 `migrate scan` 默认隐藏（仅对开发有效），需加全局参数 `--developer-mode`、环境变量 `ATLAS_DEVELOPER_MODE=1` 或 `config.yml developer_mode: true`；`run` 的调试口（`debug_http_*`）同样需开发者模式。普通插件运行/加载不受影响。开发者模式**只控制开发工具/调试口可用性**，不授予任何权限，也不降低签名策略/鉴权/回环/审计等安全要求（`signature_policy: enforce` 等照常生效）。

---

## 1. 插件模型与能力边界

### 1.1 执行模型

- **沙箱执行**：宿主用 wasmtime 为每个插件创建独立 `Store` + `Instance`（1 个实例/插件），插件运行在独立线性内存中，无法直接访问宿主内存、文件系统、网络或进程（没有 WASI）。
- **事件驱动**：宿主把事件（`mcdr.general_info` 等）分发给已加载插件，调用导出的 `atlas_on_event`；命令调用 `atlas_on_command`；加载/卸载调用可选的 `atlas_on_load` / `atlas_on_unload`。
- **回调式数据传递**：事件名/载荷/命令参数/配置值等**不通过线性内存共享**，而是由宿主放进**句柄表**或经导入函数的 `(ptr, len)` 缓冲区读取；单次回调结束后句柄失效。
- **隔离**：插件返回非 0、内存/栈超限、fuel 耗尽、panic（编译为 `unreachable` trap）、死循环（epoch deadline）都只影响该插件：宿主记为一次失败、必要时自动卸载/禁用，节点主循环与其他插件不受影响。
- **状态**：没有跨回调的自动持久化；需要状态请用**配置**（`config_set*` / `config_get*`），或在同一模块内用 `static`（注意重载/重实例化后丢失，trap 会触发实例重建）。

### 1.2 当前能力一览

| 能力 | 状态 | 入口 |
|-|-|-|
| 监听内置事件 + 订阅过滤 | ✅ | `atlas_on_event` + `atlas.subscribe`（需 `event.listen`） |
| 事件修改/全局取消 / 阻塞型事件裁决 | ✅（P0/P8） | `atlas.event_set_payload`/`event_set_info_message`/`event_cancel`（全局取消）；`atlas_on_gate` + `gate.decide` |
| 时钟 | ✅（P0） | `atlas.now_ms`（无权限） |
| 写服务端控制台 / 修改权限 | ✅（P0） | `atlas.server_write`（`server.write`）/ `atlas.permission_set`（`permission.write`） |
| 一次性/周期定时任务 | ✅（P0/P1） | `atlas.schedule`/`atlas.schedule_every`/`atlas.cancel` + `atlas_on_timer`（`task.spawn`） |
| 节点运行时快照 / 事件时间 / 生命周期事件 | ✅（P1） | `atlas.server_status`、`atlas.online_players`、`atlas.event_time_ms`；`mcdr.plugin_loaded`/`mcdr.plugin_unloaded`/`mcdr.mcdr_start` 已派发 |
| 玩家信息（名称/UUID/在线） | ✅（P5） | `atlas.player_info(name)`（无权限；UUID 来自 usercache 快照） |
| 玩家权限查询 | ✅（P0） | `permission_level(player)`（`permission.read`）；按需求文档（FR-EVT-07/架构 §7.1）不提供玩家处置 |
| 权限变更事件 | ✅（P6） | `atlas.permission_changed`（`EventPayload::Text` JSON；`PermissionFile` 生效内容变化时由控制循环派发；无新导入/权限） |
| 注册自声明前缀的插件命令（完整触发词 `prefix + name`）、参数规格/校验/补全候选、动态补全、回复 | ✅ | `register_command(prefix, name, desc, level)` / `set_command_args(prefix, name, spec)` / `reply` / `atlas_on_complete`（需 `command.register`；旧 ABI `register_command(name, desc, level)` 默认前缀 `!!`） |
| 读写本插件配置（字符串 / Int / Bool / JSON 对象与数组 / 删除，manifest 默认值） | ✅ | `config_*`、`config_get_json`/`config_set_json`/`config_remove`（需 `config.read` / `config.write`） |
| 插件私有 KV 存储（JSON 值；独立于用户配置） | ✅（P2） | `store_get_json`/`store_set_json`/`store_delete`/`store_keys`（需 `storage.read` / `storage.write`） |
| 插件沙箱文件（`data/<id>/files/` 内读写/列/删） | ✅（P4） | `file_write`/`file_read`/`file_delete`/`file_list`（需 `files.read` / `files.write`） |
| HTTP 客户端（允许列表内明文 HTTP） | ✅（P9） | `http_request`（需 `http.request`；仅 `http://`；主机须在 `http_allowed_hosts`） |
| 插件间 RPC | ✅（P10） | `rpc_export`/`call_plugin` + `atlas_on_rpc` + `atlas.rpc_reply`（需 `rpc.export`/`rpc.call`） |
| 后台异步 HTTP / HTTPS | ✅（P11/P12） | `http_request_async` → `atlas.http_response` 直接投递；`https://` 经系统 `curl` |
| 沙箱外文件（允许根目录内） | ✅（P12） | `file_*_external`（需 `files.external`；`file_allowed_roots`） |
| CBOR 结构化事件载荷 | ✅（P15） | `EventPayload::Cbor`；`cbor_from_json`/`cbor_to_json`/`emit_event_cbor`（`event.listen`） |
| 系统信息（`sysinfo` 库） | ✅（P16） | `sysinfo`（需 `system.read`；宿主 `sysinfo` 0.31 采集；约 100ms 阻塞） |
| 库插件热加载（仅 RPC） | ✅（P13） | 仅需 `atlas_on_load` + `atlas_on_rpc`；`reload_changed`/`reload` 后重新导出 |
| 查询权限等级 | ✅ | `permission_level`（需 `permission.read`） |
| 结构化事件字段 | ✅ | `event_field`（事件回调内） |
| 插件签名 / 校验 / 打包 | ✅（原型） | `atlas-cli --developer-mode plugin pack/sign/validate` |
| 任意文件/网络/进程访问、WASI | ❌ | 沙箱不提供；仅沙箱文件（`data/<id>/files/`）与允许列表内明文 HTTP（`http_request`），无 WASI/进程/环境变量 |
| 跨服消息桥接事件 `atlas.bridge_message` | ✅ | 模块 `event.bridge@v1` → 本地事件；插件订阅 `atlas.bridge_message` / `atlas.*`；CLI 打印 `[event] atlas.bridge_message | <message>` |
| 通用自定义事件注册/派发（FR-EVT-05） | ✅（P3） | `register_event` / `emit_event`（`event.listen`）；`EventBus::register_fallback` 兜底转发 |
| `server.write` / `task.spawn` / `permission.write` / `gate.decide` 权限 | ✅ 生效（P0） | `server_write` / `schedule`+`cancel`+`atlas_on_timer` / `permission_set` / `atlas_on_gate` |
| Python 插件（MCDR 2.16.x 兼容） | ❌ | `atlas-python-compat` 为骨架；`plugins/` 中的 `.py` 被忽略 |

> 命名约定：Atlas 自有面一律 `atlas` 命名（ABI 导入模块 `"atlas"`、导出 `atlas_on_*`、manifest 权限、`.atlas` 包、`atlas-cli`）；仅 MCDR 2.16.x 兼容面保留 `mcdr`（内置事件 ID `mcdr.*`、`!!atlas` 前缀、`[MCDR]` 输出、`config.yml`/`permission.yml` 兼容键）。新代码不要引入 `mcdr` 前缀的 Atlas API。

---

## 2. 五分钟上手：hello 插件

前置：已安装 Rust 工具链与 `wasm32-unknown-unknown` 目标（`rustup target add wasm32-unknown-unknown`），并已构建 `atlas-cli`（`cargo build -p atlas-cli`，或使用已发布的二进制）。

### 2.1 创建目录

```
D:\plugins-dev\hello-demo\
├─ Cargo.toml
├─ src\lib.rs
└─ manifest.yml          # 与最终 plugin.wasm 放在同一插件目录内
```

### 2.2 `Cargo.toml`

```toml
[package]
name = "hello-demo"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
# 路径按你的仓库位置调整；SDK 无第三方依赖
atlas-plugin-sdk = { path = "D:/atlas-MCDR/crates/atlas-plugin-sdk" }
```

### 2.3 `manifest.yml`

```yaml
id: hello_demo
version: 1.0.0
entry: plugin.wasm
permissions:
  - event.listen
  - command.register
  - config.read
  - config.write
dependencies: []
api_version: "1.0"   # 可选：原生插件 API 版本（FR-EVO-05；当前 1.0；缺失按 1.0）
limits:              # 可选：沙箱配额（FR-PLG-15；只能低于/等于宿主上限）
  memory_bytes: 33554432
  fuel_per_call: 10000000
  max_handles: 32
```

### 2.4 `src/lib.rs`

```rust
#![cfg(target_arch = "wasm32")]

use atlas_plugin_sdk as atlas;

atlas::atlas_on_load!(|| {
    // 完整触发词 = prefix + name：`!!` + `hello` → `!!hello`（level 0 = guest 可用）。
    // 未声明 command.register / 前缀或名称非法 / 保留命名空间 / 重名会在回调结束后被宿主拒绝并记失败。
    let code = atlas::register_command("!!", "hello", "say hello", 0);
    if code != 0 {
        atlas::log_error(&format!("hello: register_command 失败（{code}）"));
    }
    atlas::log_info("hello: loaded");
});

atlas::atlas_on_event!(|event| {
    // 收到事件时写一条插件日志（控制台输出 `[plugin:hello_demo] ...`）。
    atlas::log_info(&format!("hello: event {} -> {}", event.name, event.payload.describe()));
});

atlas::atlas_on_command!(|command| {
    // 返回的每行自动经 `reply` 回复（控制台加 `[MCDR] ` 前缀；游戏内玩家用 tell 收到）。
    vec![format!("hello from {}! args={}", command.source, command.args)]
});
```

> 为什么 `#![cfg(target_arch = "wasm32")]`？**不是必须**，但推荐：它让 `cargo check`/`cargo test` 在宿主机上不编译 wasm 专用宏与 `extern "C"` 导入。若省略，宿主机 `cargo check` 会因 `atlas_on_*` 宏只在 wasm 目标生成导出而编译失败（spike 示例也采用同样写法）。
>
> **自定义前缀**：把 `register_command` 的第一个参数换成想要的前缀即可，例如 `register_command("@", "foo", "at foo", 0)` → `@foo`、`register_command("@@", "bar", "double at bar", 0)` → `@@bar`、`register_command("!!", "pb", "players bridge", 0)` → `!!pb`。前缀要求：1–16 字节、非空、无空白/控制字符（支持 `!!`、`@`、`@@` 等任意前缀）；名称仍为 `[a-z][a-z0-9_]*`、1–32；完整触发词 `prefix + name` 大小写敏感、整词精确（后接空白或行尾）。

### 2.5 构建

```powershell
cd D:\plugins-dev\hello-demo
cargo build --target wasm32-unknown-unknown --release
# 产物：target\wasm32-unknown-unknown\release\hello_demo.wasm
```

> - 产物文件名由 `[package] name` 决定（如 `hello-demo.wasm`），与 `manifest.yml` 的 `entry` 无关——把产物复制/改名为 `plugin.wasm` 即可。
> - 不要启用 WASI（不要加 `wasm32-wasip1` 目标/`wasi` 依赖）；插件是 core WASM，只导入 `"atlas"` 模块的函数。
> - Rust `panic!` 在 wasm32 上以 `unreachable` trap 结束，由宿主隔离（见 §9）。

### 2.6 组装插件目录

```powershell
# 开发形态：plugins\hello_demo\manifest.yml + plugins\hello_demo\plugin.wasm
New-Item -ItemType Directory -Force D:\mc-atlas\plugins\hello_demo | Out-Null
Copy-Item D:\plugins-dev\hello-demo\target\wasm32-unknown-unknown\release\hello_demo.wasm D:\mc-atlas\plugins\hello_demo\plugin.wasm
Copy-Item D:\plugins-dev\hello-demo\manifest.yml D:\mc-atlas\plugins\hello_demo\manifest.yml
```

先离线校验（可选但推荐）：

```powershell
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\hello_demo
```

### 2.7 运行与验证

```powershell
atlas-cli run --dir D:\mc-atlas
```

控制台应出现：

```text
[MCDR] 已加载插件 `hello_demo` (1.0.0)
[MCDR] 警告：插件 `hello_demo` 未签名（策略 warn，仍加载）
[plugin:hello_demo] hello: loaded
```

然后输入：

```text
!!hello world
```

应看到回复（`[MCDR] ` 前缀由内置命令层添加）与插件日志：

```text
[MCDR] hello from console! args=world
[plugin:hello_demo] hello: event mcdr.user_info | !!hello world
```

> 注意：`!!atlas hello world` **不会**执行插件 `!!hello` —— `!!atlas` 只走内置命令树（会提示 `未知子命令或参数：hello` 或根 admin 门权限提示）。插件命令必须用完整触发词；`!!help` 可查看已注册的完整触发词。旧根 `!!MCDR hello world` 也不再有效（`未知命令` 提示）。

查看插件状态、命令、订阅与失败记录：

```text
!!atlas plugin list
!!atlas plugin info hello_demo
```

### 2.8 打包/签名（发布时）

```powershell
# 打包为单文件 .atlas（默认输出 <源目录>.atlas）
atlas-cli --developer-mode plugin pack D:\mc-atlas\plugins\hello_demo --output D:\mc-atlas\plugins\hello_demo.atlas
# 签名（密钥格式同节点 key 文件：atlas-node-key-v1 + 64 位十六进制种子）
atlas-cli --developer-mode plugin sign D:\mc-atlas\plugins\hello_demo --key D:\mc-atlas\.atlas\keys\node.key --output D:\mc-atlas\plugins\hello_demo.signed.atlas --expires-at 0
# 校验
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\hello_demo.signed.atlas --trust D:\mc-atlas\trust.txt --policy enforce
```

详见 §10。

---

## 3. 完整示例：greet_demo（已实测）

这个示例覆盖：**事件订阅、结构化事件字段、命令 + 参数规格、配置默认值与类型化值、权限查询、命令回复**。下面的代码与 manifest 与实测时一致；实际构建产物 40,283 字节，并在临时节点目录中跑通（结果见 §3.4）。

### 3.1 `manifest.yml`

```yaml
id: greet_demo
version: 1.0.0
entry: plugin.wasm
permissions:
  - event.listen        # 事件回调 + subscribe
  - command.register    # register_command / set_command_args / reply
  - config.read         # config_get* / 权限查询在 config 里读 defaults
  - config.write        # config_set*
  - permission.read     # permission_level
dependencies: []
config:                 # 可选：加载时合并进 config/greet_demo/config.yml（仅补缺失键）
  prefix: 你好
  max_times: 2
  enabled: true
  loads: 0
```

### 3.2 `Cargo.toml`

```toml
[package]
name = "greet-demo"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
atlas-plugin-sdk = { path = "D:/atlas-MCDR/crates/atlas-plugin-sdk" }
```

### 3.3 `src/lib.rs`

```rust
#![cfg(target_arch = "wasm32")]
//! 文档示例插件 `greet_demo`：命令 + 参数规格 + 配置默认值/类型化值 + 事件订阅 +
//! 结构化事件字段 + 权限查询。完整说明见 docs/PLUGIN_DEV.md。

use atlas_plugin_sdk as atlas;

atlas::atlas_on_load!(|| {
    // 1) 订阅：只接收匹配的事件（未调用 subscribe 则接收全部事件）。
    let _ = atlas::subscribe("mcdr.player_*");
    let _ = atlas::subscribe("mcdr.server_startup");

    // 2) 注册命令与参数规格：完整触发词 = prefix + name → `!!` + `greet` = `!!greet`
    //    （<player> 必填，[times:1|2|3] 可选并给出补全候选）。
    let registered = atlas::register_command("!!", "greet", "向玩家打招呼（示例）", 1);
    if registered == 0 {
        let spec = atlas::set_command_args("!!", "greet", "<player> [times:1|2|3]");
        if spec != 0 {
            atlas::log_warn(&format!("greet: set_command_args 失败（{spec}）"));
        }
    } else {
        atlas::log_error(&format!(
            "greet: register_command 失败（{registered}），是否漏了 command.register 权限？"
        ));
    }

    // 3) 配置：manifest 的 config: 默认值已由宿主合并；读不到时兜底。
    let prefix = atlas::config_get("prefix").unwrap_or_else(|| "你好".to_owned());
    let max_times = atlas::config_get_int("max_times").unwrap_or(2);
    let loads = atlas::config_get_int("loads").unwrap_or(0) + 1;
    let written = atlas::config_set_int("loads", loads);
    atlas::log_info(&format!(
        "greet_demo: loaded (prefix={prefix}, max_times={max_times}, loads={loads}, written={written})"
    ));
});

atlas::atlas_on_event!(|event| {
    match &event.payload {
        atlas::EventPayload::Player { name } => {
            let action = if event.name == "mcdr.player_joined" { "加入" } else { "离开" };
            atlas::log_info(&format!("greet_demo: 玩家 {name} {action}（{}）", event.name));
        }
        atlas::EventPayload::Info(info) => {
            if !atlas::config_get_bool("enabled").unwrap_or(true) {
                return;
            }
            // 结构化字段优先；event_field 与 info.raw 等价，这里演示直接读取。
            let raw = atlas::event_field("info.raw").unwrap_or_else(|| info.raw.clone());
            atlas::log_info(&format!("greet_demo: 服务端启动完成：{raw}"));
        }
        _ => {}
    }
});

atlas::atlas_on_command!(|command| {
    // `command.name` 为完整触发词（`!!greet`）；`command.args` 为触发词之后的原始参数文本。
    // 宿主已按参数规格校验数量；这里仍做防御性读取。
    let Some(target) = command.arg(0) else {
        return vec!["用法：!!greet <player> [times:1|2|3]".to_owned()];
    };
    let asked: i64 = command.arg(1).and_then(|v| v.parse().ok()).unwrap_or(1);
    let max_times = atlas::config_get_int("max_times").unwrap_or(2).max(1);
    let times = asked.clamp(1, max_times);
    let prefix = atlas::config_get("prefix").unwrap_or_else(|| "你好".to_owned());

    // 权限查询（需 manifest 的 permission.read）：目标玩家等级 + 调用者等级。
    let target_level = atlas::permission_level(target);
    let caller = command.permission();
    let mut lines = vec![format!(
        "greet: {prefix}，{target} ×{times}（调用者 {} / {}，目标等级 {}）",
        command.source,
        caller.name(),
        target_level.map(|level| level.name()).unwrap_or("未知")
    )];
    if caller < atlas::PermissionLevel::Helper {
        lines.push("（提示：等级低于 helper）".to_owned());
    }
    atlas::log_info(&format!(
        "greet_demo: command {} target={target} times={times} caller={} level={}",
        command.name, command.source, command.source_level
    ));
    lines
});

atlas::atlas_on_unload!(|| {
    atlas::log_info("greet_demo: unloaded");
});
```

要点说明：

- **闭包不捕获外部变量**：`atlas_on_*!` 宏把闭包转成函数指针，不能捕获局部变量；需要状态用 `static`/`thread_local!` 或配置（配置可跨重载持久化，推荐）。
- **`command.name` / `command.args`**：`name` 为**完整触发词**（`!!greet`、`@foo`、`@@bar` 等）；`args` 是字段（触发词之后的原始参数文本，已去首尾空白），`args()` 是按空白切分的 `Vec<&str>`；`command.arg(i)` 取第 i 个。不支持引号/转义。
- **`command.permission()`** 返回 `PermissionLevel`（`command.source_level` 是 0–4）。
- **动态事件**：宿主已按 `subscribe` 过滤，`atlas_on_event` 只会收到 `mcdr.player_*` 与 `mcdr.server_startup`；`EventPayload::Info` 来自结构化字段，`Info.info.raw` 是原始行、`info.message` 是解析后的消息。
- **`atlas::set_command_args(prefix, name, spec)`** 放在 `register_command` 之后调用（按 `prefix + name` 归属校验）；返回非 0 时命令仍可用（只是没有参数校验/用法显示）。
- **自定义前缀**：`register_command("@@", "bar", ...)` 会得到触发词 `@@bar`；`@@bar`、`@foo`、`!!pb` 是不同的命令表项，互不冲突；`!!atlas*`、旧根 `!!MCDR*`/`!!mcdr*`、`!!help` 为保留命名空间（见 §8.2）。

### 3.4 实测输出（节选）

运行环境：Windows，`atlas-cli run --dir <临时节点>`（假服务端 + `log_report.enabled: false`），控制台输入依次为 `println Alice joined the game`、`!!greet Alice 2`、`!!greet Bob`、`!!atlas plugin info greet_demo`：

```text
[MCDR] 已加载插件 `greet_demo` (1.0.0)
[MCDR] 警告：插件 `greet_demo` 未签名（策略 warn，仍加载）
[MCDR] 插件同步完成：加载 1 / 重载 0 / 卸载 0 / 未变化 0 / 失败 0
[plugin:greet_demo] greet_demo: loaded (prefix=你好, max_times=2, loads=1, written=0)
[plugin:greet_demo] greet_demo: 服务端启动完成：[12:00:00] [Server thread/INFO]: Done (0.10s)! For help, type "help"
[plugin:greet_demo] greet_demo: 玩家 Alice 加入（mcdr.player_joined）
[MCDR] greet: 你好，Alice ×2（调用者 console / owner，目标等级 user）
[plugin:greet_demo] greet_demo: command !!greet target=Alice times=2 caller=console level=4
[MCDR] greet: 你好，Bob ×1（调用者 console / owner，目标等级 user）
...
[MCDR] 插件 ID：greet_demo
[MCDR] 版本：1.0.0
[MCDR] 权限：event.listen, command.register, config.read, config.write, permission.read
[MCDR] 状态：已加载
[MCDR] 签名：未签名
[MCDR] 订阅：mcdr.player_*, mcdr.server_startup
[MCDR] 已分发事件：2
[MCDR] 连续失败：0
[MCDR] 命令：!!greet <player> [times]
```

`config/greet_demo/config.yml`（默认值已合并 + `loads` 被 `config_set_int` 写回）：

```yaml
prefix: 你好
max_times: 2
enabled: true
loads: 1
```

> 说明：`!!atlas plugin info` 的命令用法只显示完整触发词与参数占位（`!!greet <player> [times]`），候选（`1|2|3`）不展示；`订阅` 行按注册顺序显示。`Alice` 未在 `permission.yml` 中出现，`permission_level("Alice")` 取 `default_level: user`，所以显示 `目标等级 user`。`!!help` 中对应行形如 `!!greet <player> [times]：向玩家打招呼（示例）（需要 user (1)；插件 `greet_demo`）`。

---

## 4. `manifest.yml` 参考

放在插件目录根（或 `.atlas` 包内根）。必须是 UTF-8（带 BOM 也可解析）。**未知顶层字段会被拒绝**（避免拼写错误被静默忽略）。

| 字段 | 必填 | 说明 |
|-|-|-|
| `id` | ✅ | 插件 ID：小写字母开头，仅 `[a-z0-9_]`，1–64 字符；全局唯一（同目录内按 ID 识别） |
| `version` | ✅ | `major.minor.patch`（三个非负整数，不允许前导零；不支持预发布/构建元数据） |
| `entry` | ✅ | 包内入口文件名（单个文件名，不得含 `/` `\`、不得以 `.` 开头、不得是 `manifest.yml`）；必须存在于包/目录内 |
| `permissions` | ❌ | 权限清单（见下表）；未知权限/重复声明会被拒绝 |
| `dependencies` | ❌ | 依赖列表：`"<id>@<版本约束>"` 或 `"<id>"`（等价 `*`）；自依赖、重复声明、循环依赖被拒绝 |
| `config` | ❌ | 配置默认值映射（标量或嵌套映射；**不允许 `null`**）；加载时合并进 `config/<id>/config.yml`（仅补缺失键） |

### 4.1 权限清单

| 权限 | 作用 | 状态 |
|-|-|-|
| `event.listen` | 接收事件回调 + `atlas.subscribe` + `atlas.event_cancel` + `event_set_payload`/`event_set_info_message` | ✅ 生效（未声明时事件不分发；相关 API 返回 `-3` 并记 `permission` 违规） |
| `command.register` | `register_command` / `set_command_args` / `reply` / `atlas_on_complete` | ✅ 生效（未声明时注册被拒并记 `command` 失败） |
| `config.read` | `config_get` / `config_get_int` / `config_get_bool` / `config_get_json` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `config.write` | `config_set` / `config_set_int` / `config_set_bool` / `config_set_json` / `config_remove` | ✅ 生效（同上） |
| `permission.read` | `permission_level` | ✅ 生效（未声明返回 `-2` 并记 `permission` 违规） |
| `permission.write` | `permission_set` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `server.write` | `server_write`（写服务端控制台） | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `task.spawn` | `schedule` / `cancel` + `atlas_on_timer` | ✅ 生效（一次性定时任务；未声明返回 `-3`） |
| `gate.decide` | `atlas_on_gate`（阻塞型事件裁决） | ✅ 生效（未声明时 `atlas_on_gate` 不会被调用） |
| `storage.read` | `store_get_json` / `store_keys` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `storage.write` | `store_set_json` / `store_delete` | ✅ 生效（同上；超配额 `-5`） |
| `files.read` | `file_read` / `file_list` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `files.write` | `file_write` / `file_delete` | ✅ 生效（同上；写配额 `-5`） |
| `files.external` | `file_*_external` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规；不在 `file_allowed_roots` 返回 `-5`） |
| `system.read` | `sysinfo` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `event.listen` | `emit_event_cbor`（另：`register_event`/`emit_event`/`event_cancel`/`event_set_*`） | ✅ 生效（缺权限 `-3` + `permission` 违规） |
| `http.request` | `http_request` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规；主机不在允许列表 `-5`） |
| `rpc.call` | `call_plugin` | ✅ 生效（未声明返回 `-3` 并记 `permission` 违规） |
| `rpc.export` | `rpc_export` | ✅ 生效（同上；导出方法供其他插件调用） |

> 权限违规只记录（`plugin info`/`[plugin]`/`node.error@v1` 的 `NP.node.plugin_permission_denied` 可见），**不自动禁用**插件。manifest 权限是"本插件可以使用哪些 host API"的声明，不替代命令执行时的调用者等级校验。`command.register` 允许注册**自声明前缀**的插件命令；前缀/名称规则、保留命名空间与重名规则见 §8.2。

### 4.2 依赖与版本约束

- 语法：`<id>` 或 `<id>@<约束>`；约束支持 `*`、`=`/`==`、`>=`、`<=`、`>`、`<`、`^`，以及裸版本（等价 `=`）。
- `^` 语义：`^1.2.3` → `>=1.2.3` 且同主版本；`^0.2.3` → `>=0.2.3` 且同 `0.2.x`；`^0.0.3` → 仅 `0.0.3`。
- 已加载插件依赖不变量：已加载插件的依赖必须已加载且版本满足；`unload`/`disable` 遇到已加载依赖者会被拒绝；缺失/版本不符/循环依赖明确报错（`plugin list`/`load` 消息、`node.error@v1` 的 `NP.node.plugin_dependency_error`）。
- 加载顺序按依赖拓扑；`reload <id>` 会重载目标 + 已加载的依赖闭包。

### 4.3 `limits` 沙箱配额（FR-PLG-15）

```yaml
limits:
  memory_bytes: 33554432        # 线性内存上限（宿主默认 64 MiB）
  fuel_per_call: 10000000       # 单次回调 fuel（宿主默认 50,000,000）
  epoch_deadline_ticks: 2       # 墙钟看门狗 tick 数（宿主默认 4；tick=5ms）
  max_wasm_stack_bytes: 262144  # 栈上限/调用深度（宿主默认 512 KiB；最小 32 KiB）
  max_handles: 32               # 单次回调句柄上限（宿主默认 64；事件需 ≥2、命令需 ≥3）
  max_instances: 1              # 并发实例数（当前宿主上限 1）
```

- 字段均可省略；只能 **≤ 宿主上限**，超过上限/为 0/未知字段 → 加载失败；未声明字段沿用宿主默认。
- 生效配额按插件保存；`StoreLimits`、fuel/epoch、句柄检查、栈上限均按生效值执行；`max_instances` 当前固定 1。
- 超限：内存增长失败/内存不足 trap；fuel/epoch 超限 trap 并记录（事件失败计入自动禁用计数）；句柄不足在回调前拒绝并记录失败。
- 宿主默认可在嵌入场景用 `WasmRuntimeConfig` 收紧；插件不能放宽宿主上限。

### 4.4 `config` 默认值

```yaml
config:
  greeting: hello
  count: 7
  enabled: true
  nested:
    host: example.com
```

- 只允许标量（字符串/整数/布尔）与嵌套映射；`null`/数组/对象值当前被拒绝（`config` 默认值校验在加载时进行，失败 → 加载失败）。
- 合并时机：加载插件时、`atlas_on_load` 之前；**只补缺失键**，已有键值保留并写回（因此用户改过的值不会被默认值覆盖）。
- 默认值写回失败、或现有 `config/<id>/config.yml` 无法解析 → 加载失败。
- 读取只返回标量；要读嵌套键用点分路径（如 `config_get("nested.host")`）。

---

## 5. 导出回调、生命周期与失败

### 5.1 导出（ABI 导出，`extern "C"`）

| 导出 | 签名 | 必需 | 说明 |
|-|-|-|-|
| `atlas_on_event` | `(name_handle: i64, payload_handle: i64) -> i32` | 至少与 `atlas_on_command` 之一 | 事件回调；返回 0 成功，非 0 为插件错误 |
| `atlas_on_command` | `(name_handle: i64, args_handle: i64, level: i32, source_handle: i64) -> i32` | 至少与 `atlas_on_event` 之一 | 命令回调；句柄 0=`name`=**完整触发词**（`!!pb`、`@foo`、`@@bar`），1=`args`=触发词之后的原始参数文本，2=`source`；`level`=调用者等级 0–4；返回 0 成功 |
| `atlas_on_load` | `() -> i32` | 可选 | 加载回调（注册命令/订阅/读配置的推荐位置） |
| `atlas_on_unload` | `() -> i32` | 可选 | 卸载回调（日志、清理） |
| `atlas_on_complete` | `(name_handle: i64, args_handle: i64) -> i32` | 可选 | 动态补全：`name`=完整触发词、`args`=参数前缀；候选经 `reply` 返回；优先于静态 spec |
| `atlas_on_timer` | `(task_id: i32, payload_handle: i64) -> i32` | 可选 | 定时任务回调（`schedule`）；`payload` 为注册文本；非 0/失败记 `task` |
| `atlas_on_gate` | `(name_handle: i64, context_handle: i64) -> i32` | 可选 | 阻塞型事件裁决（需 `gate.decide`）：0=放行、1=拒绝、2=弃权；其它值记 `gate` 失败 |

- `atlas_on_event` 与 `atlas_on_command` **都没有导出** → 加载失败（`invalid`）。
- SDK 宏会生成这些导出并固定返回 0；需要自定义错误码/裸 ABI 时直接写 `#[no_mangle] pub extern "C" fn ...`。
- **句柄**在单次回调内有效，每次回调前清空：事件回调有 2 个（0=事件名、1=载荷文本），命令回调有 3 个（0=完整触发词、1=原始参数文本、2=来源），动态补全 2 个（0=trigger、1=args_prefix），定时任务 1 个（0=payload），裁决 2 个（0=event、1=context）。SDK 会自动通过 `read_handle_string` 读取并解析；需要大载荷分块读取时可用 `read_handle`/`handle_len`/`handle_read`。

### 5.2 生命周期

```text
发现(manifest/依赖/签名校验) → 实例化 → atlas_on_load → [事件/命令回调...] → atlas_on_unload → 卸载
```

- **加载**：`run` 启动时自动 `reloadall`；`!!atlas plugin load <file>` 加载单个；`reloadall`/`reload plugin` 同步磁盘变化；`enable` 恢复 `.disabled` 并加载。
- **卸载/禁用**：`unload`/`disable`（有已加载依赖者时拒绝）；该插件注册的命令与订阅被清理。
- **重载**：`reload <id>`（重载目标 + 已加载依赖闭包）、`reload plugin`（只重载有变化的）、`reloadall`；重载后 `atlas_on_load` 重新执行、命令按新注册结果重建。
- **自动禁用**：事件回调连续失败达到阈值（默认 3）→ 自动卸载并记 `stage="disable"`；之后 `plugin load`/`reload` 可重试（若启用 `backoff_ms`，退避期内会被拒，`plugin info` 显示 `退避剩余`）。命令回调失败不计入该连续计数（见 §9）。
- **进程退出**：节点退出时对已加载插件执行卸载路径（`atlas_on_unload`）。
- **重实例化**：trap 后实例被标记失效，下一次回调前惰性重建（同一插件的 `Store` 重建，静态/内存状态丢失）；重载也会重新实例化。

### 5.3 回调失败如何呈现

| 失败阶段（`stage`） | 触发 | `node.error@v1` 错误码 | 自动禁用 |
|-|-|-|-|
| `event` | 事件回调 trap / 非 0 返回 | `NP.node.plugin_event_failed` | 连续 3 次 → `disable` |
| `disable` | 达到连续失败阈值后自动卸载 | `NP.node.plugin_disabled` | — |
| `command` | 命令回调 trap / 非 0 返回 | `NP.node.plugin_command_failed` | 否（仅记录） |
| `permission` | 调用未声明权限的 host API | `NP.node.plugin_permission_denied` | 否 |
| `load` / `reload` / `enable` / `unload` / `discover` / `resolve` | 加载/重载/启用/卸载/发现/依赖求解失败 | 分别 `NP.node.plugin_*`（如 `plugin_load_failed`/`plugin_dependency_error`/`plugin_invalid`） | — |

- 控制台实时可见：`[plugin] 插件 `<id>` [stage] ...`；`!!atlas plugin info <id>` 的 `失败记录`/`最近错误`/`连续失败`；`--link` 时同时上报 `node.error@v1`（P0）。
- `--link` 下 `plugin_permission_denied` 等 `node.error` 是 P0 通知，进入 outbox（断线/重启续传）。

---

## 6. Host API 参考

导入模块固定为 **`"atlas"`**。所有字符串参数/返回值都是 **UTF-8**；指针/长度用 `i32`（相对 guest 线性内存），句柄用 `i64`。SDK 封装与裸 ABI 一一对应，选一种即可。

### 6.1 总表（SDK ↔ 裸 ABI）

| 功能 | SDK（`atlas_plugin_sdk::*`） | 裸 ABI 导入（`"atlas"`） | 权限 | 返回/错误 |
|-|-|-|-|-|
| 写日志 | `log(level, msg)`、`log_info/warn/error` | `log(level, ptr, len) -> i32` | — | 0=info/1=warn/2=error；`0` 成功，负值为错误 |
| 句柄长度 | `read_handle` 内部使用 | `handle_len(handle) -> i32` | — | 字节数；无效句柄 `-1` |
| 读句柄 | `read_handle(handle)`、`read_handle_string(handle)` | `handle_read(handle, offset, dst, len) -> i32` | — | 实际复制字节数；无效句柄 `-1`、越界/参数非法 `-2` |
| 注册命令（新 ABI） | `register_command(prefix, name, desc, level)` | `register_command_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, desc_ptr, desc_len, level) -> i32` | `command.register` | `0` 仅表示入队；前缀/名称非法、保留命名空间、重复触发词、未声明权限等在回调后由宿主拒绝并记 `stage="command"`（详见 `[plugin]`/`plugin info`） |
| 注册命令（旧 ABI 兼容） | —（SDK 不暴露旧签名） | `register_command(name_ptr, name_len, desc_ptr, desc_len, level) -> i32` | `command.register` | 同上；**默认前缀 `!!`**（`pb` → `!!pb`），不再挂 `!!atlas` 下 |
| 声明参数规格（新 ABI） | `set_command_args(prefix, name, spec)` | `set_command_args_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, spec_ptr, spec_len) -> i32` | `command.register` | `0` 成功；`-2` 规格非法；存在性/归属按完整触发词由宿主异步校验（失败记 `command`） |
| 声明参数规格（旧 ABI 兼容） | — | `set_command_args(name_ptr, name_len, spec_ptr, spec_len) -> i32` | `command.register` | 同上；**默认前缀 `!!`** |
| 回复一行 | `reply(msg)` | `reply(ptr, len) -> i32` | `command.register` | 成功 `0`；命令回调外调用无效 |
| 读配置（字符串） | `config_get(key) -> Option<String>` | `config_get(key_ptr, key_len, out_ptr, out_len) -> i32` | `config.read` | 返回字节长度（`out_ptr=0` 时只查长度）；缺失/非标量 `-1`、参数/键非法 `-2`、权限 `-3`、存储 `-4` |
| 写配置（字符串） | `config_set(key, value) -> i32` | `config_set(key_ptr, key_len, value_ptr, value_len) -> i32` | `config.write` | `0` 成功；`-2` 参数/键非法、`-3` 权限、`-4` 存储或读写失败（写入不使用 `-1`） |
| 读整数 | `config_get_int(key) -> Option<i64>` | `config_get_int(key_ptr, key_len, out_ptr) -> i32` | `config.read` | `0` 成功并写 8 字节小端 i64；缺失 `-1`、类型不符/参数 `-2`、权限 `-3`、存储 `-4` |
| 读布尔 | `config_get_bool(key) -> Option<bool>` | `config_get_bool(key_ptr, key_len) -> i32` | `config.read` | `1`/`0`；错误码同上 |
| 写整数 | `config_set_int(key, value) -> i32` | `config_set_int(key_ptr, key_len, value: i64) -> i32` | `config.write` | `0` 成功；错误码同上 |
| 写布尔 | `config_set_bool(key, value) -> i32` | `config_set_bool(key_ptr, key_len, value: i32) -> i32` | `config.write` | `0` 成功；`value` 仅 0/1（其他 `-2`） |
| 读配置 JSON | `config_get_json(key) -> Option<String>` | `config_get_json(key_ptr, key_len, out_ptr, out_len) -> i32` | `config.read` | 任意值 JSON 文本（≤64 KiB）；缺失 `-1`、参数/键 `-2`、权限 `-3`、存储 `-4` |
| 写配置 JSON | `config_set_json(key, json) -> i32` | `config_set_json(key_ptr, key_len, value_ptr, value_len) -> i32` | `config.write` | JSON 子集（对象/数组/字符串/数字/布尔/null；≤64 KiB、≤32 层）；`0` 成功、`-2` JSON/键/参数、`-3`、`-4` |
| 删除配置键 | `config_remove(key) -> i32` | `config_remove(key_ptr, key_len) -> i32` | `config.write` | `0` 成功、`-1` 不存在、`-2` 键、`-3`、`-4` |
| 时钟 | `now_ms() -> i64` | `now_ms() -> i64` | — | Unix 毫秒 |
| 定时任务 | `schedule(delay_ms, payload) -> i32` / `cancel_task(task_id) -> i32` | `schedule(delay_ms, payload_ptr, payload_len) -> i32` / `cancel(task_id) -> i32` | `task.spawn` | 任务 ID>0 或 `-2`/`-3`；`cancel` `0`/`-2`/`-3` |
| 写服务端控制台 | `server_write(cmd) -> i32` | `server_write(ptr, len) -> i32` | `server.write` | `0` 入队；`-2` 空/超 1024 字节/换行；`-3` 权限 |
| 读 KV（JSON） | `store_get_json(key) -> Option<String>` | `store_get_json(key_ptr, key_len, out_ptr, out_len) -> i32` | `storage.read` | 任意 JSON 值文本（≤64 KiB）；缺失 `-1`、键/参数 `-2`、权限 `-3`、存储 `-4` |
| 写 KV（JSON） | `store_set_json(key, json) -> i32` | `store_set_json(key_ptr, key_len, value_ptr, value_len) -> i32` | `storage.write` | `0` 成功；`-2` 键/JSON/参数；`-3`；`-4`；`-5` 配额（>256 键或总量 >1 MiB） |
| 删 KV 键 | `store_delete(key) -> i32` | `store_delete(key_ptr, key_len) -> i32` | `storage.write` | `0` 成功、`-1` 不存在、`-2` 键、`-3`、`-4` |
| 列 KV 键 | `store_keys() -> Option<String>` | `store_keys(out_ptr, out_len) -> i32` | `storage.read` | JSON 数组（按名排序）；`-2`/`-3`/`-4` |
| 注册自定义事件 | `register_event(name) -> i32` | `register_event(name_ptr, name_len) -> i32` | `event.listen` | `0` 入队；`-2` 名称非法、`-3` 权限；宿主校验内置/保留前缀/数量（≤256）并记 `event` 失败 |
| 派发自定义事件 | `emit_event(name, payload) -> i32` | `emit_event(name_ptr, name_len, payload_ptr, payload_len) -> i32` | `event.listen` | `0` 入队；`-2` 参数/单回调 >32 条；`-3` 权限；须先注册，否则宿主记 `event` 失败并丢弃；payload ≤8192 字节 |
| 写沙箱文件 | `file_write(path, data) -> i32` | `file_write(path_ptr, path_len, data_ptr, data_len) -> i32` | `files.write` | 相对路径；内容 ≤1 MiB；原子写并建父目录；`0` 成功、`-2` 路径/参数、`-3`、`-4`、`-5` 配额（>512 文件或 >8 MiB） |
| 读沙箱文件 | `file_read(path) -> Option<Vec<u8>>` / `file_read_string(path)` | `file_read(path_ptr, path_len, out_ptr, out_len) -> i32` | `files.read` | 返回长度；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4`（含 >1 MiB） |
| 删沙箱文件 | `file_delete(path) -> i32` | `file_delete(path_ptr, path_len) -> i32` | `files.write` | 仅删文件；`0` 成功、`-1` 缺失、`-2` 路径/目录、`-3`、`-4` |
| 列沙箱目录 | `file_list(dir) -> Option<String>` | `file_list(path_ptr, path_len, out_ptr, out_len) -> i32` | `files.read` | 空路径=根；单层 ≤256 项；JSON `[{"name","type":"file"|"dir","size"}]` 按名排序；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4` |
| 系统信息 | `sysinfo() -> Option<String>` | `sysinfo(out_ptr, out_len) -> i32` | `system.read` | 宿主系统 JSON：`host`/`cpu`/`memory`/`uptime_seconds`/`load_average`/`processes`/`node`；约 100ms 阻塞；≤64 KiB；`-2`/`-3`/`-4` |
| 玩家信息 | `player_info(name) -> Option<String>` | `player_info(name_ptr, name_len, out_ptr, out_len) -> i32` | — | JSON `{"name","uuid","online"}`；无权限；名称 1–32 无空白/控制字符（否则 `-2`）；UUID/在线大小写不敏感；`cmd` 为默认快照 |
| RPC 导出方法 | `rpc_export(method) -> i32` | `rpc_export(method_ptr, method_len) -> i32` | `rpc.export` | 方法名 1–64 `[A-Za-z0-9_.:-]`；≤64 方法/回调；`0` 入队、`-2` 非法、`-3` 权限；配合 `atlas_on_rpc(method_handle, payload_handle) -> i32`（`atlas.reply` 返回结果） |
| RPC 调用 | `call_plugin(target, method, payload) -> i32` | `call_plugin(target_ptr, target_len, method_ptr, method_len, payload_ptr, payload_len) -> i32` | `rpc.call` | 目标 ID `[a-z][a-z0-9_]*`；payload ≤8192；≤16 调用/回调；`0` 入队、`-2` 非法、`-3` 权限；结果经 `atlas.rpc_reply` 事件直接投递 |
| CBOR 编解码 | `cbor_from_json(json) -> Option<Vec<u8>>` / `cbor_to_json(cbor) -> Option<String>` | `cbor_from_json(json, out, out_len)` / `cbor_to_json(cbor, out, out_len)` | — | JSON 子集 ↔ CBOR；≤8192；`-2` 非法、`-6` 缓冲不足 |
| CBOR 事件 | `emit_event_cbor(name, cbor) -> i32` | `emit_event_cbor(name_ptr, name_len, cbor_ptr, cbor_len) -> i32` | `event.listen` | 须先 `register_event`；CBOR 合法且 ≤8192；`0`/`-2`/`-3`；事件 `kind=cbor`/`cbor.hex`/`cbor.byte_length` |
| 异步 HTTP | `http_request_async(method, url, headers, body) -> i32` | `http_request_async(method_ptr, method_len, url_ptr, url_len, headers_ptr, headers_len, body_ptr, body_len) -> i32` | `http.request` | 入队即返回 `0`（≤4/回调）；后台线程执行；完成时 `atlas.http_response` 直接投递发起方；`-2`/`-3`/`-5` |
| 沙箱外文件 | `file_read_external`/`file_write_external`/`file_delete_external`/`file_list_external` | 同左（`(path, out, out_len)` 等） | `files.external` | 绝对路径且在 `file_allowed_roots` 内、禁 `..`、规范路径校验防符号链接；≤1 MiB；`-1`/`-2`/`-3`/`-4`/`-5`/`-6` |
| HTTP 请求 | `http_request(method, url, headers, body) -> Option<String>` / `http_get(url)` | `http_request(method_ptr, method_len, url_ptr, url_len, headers_ptr, headers_len, body_ptr, body_len, out_ptr, out_len) -> i32` | `http.request` | 仅明文 `http://`；主机须在 `http_allowed_hosts`；响应 JSON `{"status","headers","body"}`；`-2` 参数/URL、`-3` 权限、`-4` 网络/解析、`-5` 主机不允许、`-6` 缓冲不足；阻塞超时 5s；请求 ≤64 KiB、响应 ≤256 KiB |
| 修改权限 | `permission_set(player, level) -> i32` | `permission_set(name_ptr, name_len, level: i32) -> i32` | `permission.write` | `0` 入队；`-2` 名称非法/level 非 0–4；`-3` 权限 |
| 取消事件（全局） | `event_cancel() -> i32` | `event_cancel() -> i32` | `event.listen` | `0` 成功、`-1` 不在事件回调、`-3` 权限；停止后续插件与后续总线监听器（CLI 打印/日志采集被跳过） |
| 修改事件载荷（Text） | `event_set_payload(payload) -> i32` | `event_set_payload(ptr, len) -> i32` | `event.listen` | 事件回调内生效载荷改为 `Text`（空串→`None`；≤8192）；`0`/`-1`/`-2`/`-3` |
| 修改事件消息（Info） | `event_set_info_message(message) -> i32` | `event_set_info_message(ptr, len) -> i32` | `event.listen` | 事件回调内替换 `Info.message`（保留 raw/source/player；≤8192）；当前载荷非 `Info` → `-1` |
| 周期定时任务 | `schedule_every(interval_ms, payload) -> i32` | `schedule_every(interval_ms, payload_ptr, payload_len) -> i32` | `task.spawn` | `interval_ms` 1–86,400,000；任务 ID>0 或 `-2`/`-3`；每 interval 调 `atlas_on_timer`，`cancel_task` 取消 |
| 事件时间 | `event_time_ms() -> Option<i64>` | `event_time_ms() -> i64` | — | 事件回调内为宿主接收时间（Unix 毫秒）；不在事件回调 `-1` |
| 运行时状态 | `server_status() -> Option<String>` / `online_players() -> Option<String>` | `server_status(out_ptr, out_len) -> i32` / `online_players(out_ptr, out_len) -> i32` | — | JSON 文本（≤64 KiB）：`server_status` 含 `running`/`pid`/`players_online`/`online_players`；`online_players` 为名称数组（均按名排序）；`cmd` 中为默认快照 |
| 权限查询 | `permission_level(name) -> Option<PermissionLevel>` | `permission_level(name_ptr, name_len) -> i32` | `permission.read` | `0–4`；参数非法 `-1`、权限 `-2`、尚无权限快照 `-3` |
| 事件订阅 | `subscribe(pattern) -> i32` | `subscribe(pattern_ptr, pattern_len) -> i32` | `event.listen` | `0` 成功；`-2` 参数/模式非法；`-3` 权限 |
| 结构化事件字段 | `event_field(field) -> Option<String>` | `event_field(field_ptr, field_len, out_ptr, out_len) -> i32` | — | 返回值长度（`out_ptr=0` 查长度）；缺失/不在事件回调 `-1`、参数 `-2` |

> SDK 的 `Option` 把多个错误码折叠为 `None`（如 `config_get` 的 `-1`/`-2`/`-3`/`-4`）；需要区分权限不足/存储失败时用裸 ABI 或查看 `plugin info` 的失败记录/`[plugin]` 输出。

### 6.2 裸 ABI 约定

```rust
#[link(wasm_import_module = "atlas")]
extern "C" {
    fn handle_len(handle: i64) -> i32;
    fn handle_read(handle: i64, offset: i32, dst: i32, len: i32) -> i32;
    fn log(level: i32, ptr: i32, len: i32) -> i32;
    // 新 ABI：完整触发词 = prefix + name（如 !!pb、@foo、@@bar）
    fn register_command_with_prefix(prefix_ptr: i32, prefix_len: i32, name_ptr: i32, name_len: i32, desc_ptr: i32, desc_len: i32, level: i32) -> i32;
    fn set_command_args_with_prefix(prefix_ptr: i32, prefix_len: i32, name_ptr: i32, name_len: i32, spec_ptr: i32, spec_len: i32) -> i32;
    // 旧 ABI 兼容：默认前缀 `!!`（不再挂 `!!atlas` 下）
    fn register_command(name_ptr: i32, name_len: i32, desc_ptr: i32, desc_len: i32, level: i32) -> i32;
    fn set_command_args(name_ptr: i32, name_len: i32, spec_ptr: i32, spec_len: i32) -> i32;
    fn reply(ptr: i32, len: i32) -> i32;
    fn config_get(key_ptr: i32, key_len: i32, out_ptr: i32, out_len: i32) -> i32;
    fn config_set(key_ptr: i32, key_len: i32, value_ptr: i32, value_len: i32) -> i32;
    fn config_get_int(key_ptr: i32, key_len: i32, out_ptr: i32) -> i32;
    fn config_get_bool(key_ptr: i32, key_len: i32) -> i32;
    fn config_set_int(key_ptr: i32, key_len: i32, value: i64) -> i32;
    fn config_set_bool(key_ptr: i32, key_len: i32, value: i32) -> i32;
    fn permission_level(name_ptr: i32, name_len: i32) -> i32;
    fn event_field(field_ptr: i32, field_len: i32, out_ptr: i32, out_len: i32) -> i32;
    fn subscribe(pattern_ptr: i32, pattern_len: i32) -> i32;
    fn now_ms() -> i64;
    fn schedule(delay_ms: i64, payload_ptr: i32, payload_len: i32) -> i32;
    fn cancel(task_id: i32) -> i32;
    fn server_write(ptr: i32, len: i32) -> i32;
    fn permission_set(name_ptr: i32, name_len: i32, level: i32) -> i32;
    fn config_get_json(key_ptr: i32, key_len: i32, out_ptr: i32, out_len: i32) -> i32;
    fn config_set_json(key_ptr: i32, key_len: i32, value_ptr: i32, value_len: i32) -> i32;
    fn config_remove(key_ptr: i32, key_len: i32) -> i32;
    fn event_cancel() -> i32;
}
```

- 指针必须是**线性内存内**的有效区间（越界返回 `-2` 并记失败），长度非负；不要传负长度。
- 读取类接口（`config_get*`、`event_field`）支持**两段式**：先 `out_ptr=0, out_len=0` 查所需长度；缓冲不足时不写入、只返回长度；足够时写入并返回实际长度。SDK 已封装。
- `atlas_on_event` 的 `payload_handle` 文本是兼容格式（`none` / `info:<message>` / `player:<name>` / `text:<text>` / `plugin:<id>`）；**新插件请优先用 `event_field` 读结构化字段**（SDK 的 `Event` 已如此）。
- 导入函数本身出错不会 trap；检查返回码。trap 来自 guest（如 `unreachable`、越界内存、栈溢出、fuel/epoch 超限）。
- **命令触发词**：`prefix + name` 原样拼接（无分隔符）；`register_command_with_prefix` / `set_command_args_with_prefix` 的前缀必须 1–16 字节、非空、无空白/控制字符；旧导入（`register_command` / `set_command_args`）等价于前缀 `!!`。`atlas_on_command` 的 `name_handle` 文本是完整触发词。
- **保留命名空间**：`!!atlas*`、旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`/`!!mcdr*`）、精确 `!!help` 不得注册；`!!` 前缀下的 `status`/`reload`/`permission`/`plugin`/`server`/`preference` 等**不再保留**（内置只认 `!!atlas <子命令>`）。

### 6.3 SDK 补充

- 类型：`Event { name, payload }`、`EventPayload::{None, Info(Info), Player { name }, Plugin { id }, Text(String)}`、`Info { raw, message, source: Option<InfoSource>, player: Option<String> }`、`Command { name, args, source_level, source }`（`name` = **完整触发词**；`args` = 触发词之后的原始参数文本）、`PermissionLevel::{Guest..Owner}`（`name()` 返回小写名）、`LogLevel::{Info,Warn,Error}`。
- 新增函数/宏（P0）：`now_ms`、`schedule`/`cancel_task`、`server_write`、`permission_set`、`config_get_json`/`config_set_json`/`config_remove`、`event_cancel`；导出宏 `atlas_on_complete!`（`fn(&str, &str) -> Vec<String>`）、`atlas_on_timer!`（`fn(i32, &str)`）、`atlas_on_gate!`（`fn(&str, &str) -> i32`）。
- 辅助：`Event::is(name)`、`EventPayload::{kind, describe, parse_legacy}`、`Command::{args, arg, is_console, permission}`。
- 宏：`atlas_on_event!`、`atlas_on_command!`（闭包返回 `Vec<String>`，每行自动 `reply`）、`atlas_on_load!`、`atlas_on_unload!`。宏始终返回 `0`；要返回错误码请手写导出。
- `read_handle` 以 8 KiB 分块读取；`read_handle_string` 用 UTF-8 宽松解码。
- 事件字段（`event_field` 与 SDK 的 `Event` 解析共用）：

| 字段 | 类型 | 说明 |
|-|-|-|
| `kind` | `none`/`info`/`player`/`plugin`/`text` | 载荷类型 |
| `info.raw` | 文本 | `Info` 原始行 |
| `info.message` | 文本 | 解析后的消息（`general_info` 为去掉日志前缀后的内容；`user_info` 与输入相同） |
| `info.source` | `server`/`user` | 来源 |
| `info.player` | 文本 | `Info` 关联玩家（当前 `vanilla` 解析通常不填充，缺失 → `-1`） |
| `player.name` | 文本 | 玩家进出事件的玩家名 |
| `plugin.id` | 文本 | `plugin` 载荷的插件 ID（当前无事件派发此载荷） |
| `text.value` | 文本 | `text` 载荷内容（含跨服桥接事件 `atlas.bridge_message` 的消息） |

字段与当前载荷类型不匹配、或不在 `atlas_on_event` 回调内（如 `atlas_on_load`）→ `-1`。

---

## 7. 事件与订阅参考

### 7.1 当前派发情况（重要）

`atlas-core` 定义了 MCDR 2.16.x 的 12 个内置事件 ID（`events::ALL`），但**当前原型只有其中一部分真正进入事件总线**。写插件时请以下表为准：

| 事件 ID | 当前是否发给插件 | 触发时机 | 载荷 | 备注 |
|-|-|-|-|-|
| `mcdr.general_info` | ✅ | 服务端每输出一行 | `Info`（`raw`=原始行，`message`=解析后消息，source=server） | 先于该行派生的具体事件发出；非 `vanilla` handler 也只有它 |
| `mcdr.user_info` | ✅ | 控制台/命令输入每行（含 `!!atlas ...`） | `Info`（source=user；`raw`=`message`=输入行） | 控制台输入与命令自身都会触发 |
| `mcdr.server_start` | ✅ | 服务端进程启动成功后 | `none` | — |
| `mcdr.server_startup` | ✅ | `vanilla` 下 `Done (...)` 启动完成行 | `Info` | 该行还会先发一条 `mcdr.general_info`；非 `vanilla` 不派发 |
| `mcdr.player_joined` | ✅ | `vanilla` 解析 `<name> joined the game` | `player:<name>` | 先发 `mcdr.general_info`；非 `vanilla` 不派发 |
| `mcdr.player_left` | ✅ | `vanilla` 解析 `<name> left the game` | `player:<name>` | 同上 |
| `mcdr.server_start_pre` | ❌（gate） | 服务端启动前 | — | 走 `mcdr.server_start_pre` 同步裁决（`--link` 时由模块裁决，否则本地放行）；**不进事件总线，插件收不到** |
| `mcdr.server_stop` | ❌（gate） | 服务端停止前 | — | 同上（`mcdr.server_stop` gate） |
| `mcdr.mcdr_stop` | ❌（gate） | 节点退出前 | — | 同上（`mcdr.mcdr_stop` gate） |
| `atlas.bridge_message` | ✅ | 模块下发 `event.bridge@v1`（跨服消息桥接） | `text:<message>`（`Text`） | **Atlas 自有事件**（不在 `events::ALL`，登记在 `events::ATLAS_EVENTS`；插件转发与 CLI 打印均已注册）；订阅 `atlas.bridge_message` 或 `atlas.*`；CLI 打印 `[event] atlas.bridge_message | <message>`，本地日志写 `[bridge] <message>` |
| `mcdr.plugin_loaded` | ✅（P1 派发） | 事件名 | 载荷 | 插件加载成功后派发给全部已加载插件（含新插件），载荷 `plugin:<id>`（`EventPayload::Plugin`） |
| `mcdr.plugin_unloaded` | ✅（P1 派发） | 事件名 | 载荷 | 插件卸载/禁用/重载/自动禁用后派发给剩余已加载插件，载荷 `plugin:<id>`；自动禁用先记 `disable` 失败 |
| `mcdr.mcdr_start` | ✅（P1 派发） | 事件名 | 载荷 | `run` 启动、插件加载与事件转发就绪后、服务端启动前经事件总线派发（payload `none`） |
| 自定义事件（CBOR，`emit_event_cbor`） | ✅（P15 派发） | 事件名 | CBOR 字节 | 事件名须先 `register_event`；`EventPayload::Cbor`；`kind=cbor`、`cbor.hex`、`cbor.byte_length`；payload 文本 `cbor:<hex>`；`cbor_from_json`/`cbor_to_json` 做 JSON 桥；文本/CBOR 自定义事件合计 ≤32/回调、≤64/轮；`cmd` 不派发 |
| `atlas.http_response` | ✅（P11 直接投递） | 事件名 | JSON 文本 | 仅投递给发起方（不经事件总线、不打印 `[event]`）；`{"id","ok","response"|"error"}`；受订阅过滤；`cmd` 不处理 |
| `atlas.rpc_reply` | ✅（P10 直接投递） | 事件名 | JSON 文本 | 仅投递给调用方插件（不经事件总线、不打印 `[event]`）；`{"id","from","ok","payload"|"error"}`；受订阅过滤；`cmd` 不处理 RPC 队列 |
| 自定义事件（`register_event`） | ✅（P3 派发） | 事件名 | 载荷 | 名称 1–64 `[A-Za-z0-9_.:-]`，不得为内置/`mcdr.`/`atlas.`；`emit_event(name, payload)` → `EventPayload::Text`；总线兜底监听器转发（内置事件不走兜底；CLI 打印优先 1000、插件 2000）；`cmd` 不派发 |
| `atlas.permission_changed` | ✅（P6 派发） | 事件名 | JSON 文本 | `permission.yml` 生效内容变化时触发；`{"default_level","default_changed","players":[{"name","level"}]}`；`players` 仅列生效等级变化者；初始/重复同步不触发；`run` 派发、`cmd` 不派发 |

> 订阅这些未派发/不进入总线的事件不会报错，只是收不到；不要用它们做启停拦截或加载逻辑。启停拦截由 gate 负责（--link 时由模块裁决，否则本地放行），插件当前无拦截入口。

### 7.1.1 异步事件监听器（FR-EVT-06，事件层；原生插件仍同步）

- 原生 WASM 插件回调（`atlas_on_event`/`atlas_on_gate` 等）仍为**同步**；阻塞型事件在节点插件路径仍只走 `atlas_on_gate`（不进事件总线，见 §7.1）。
- 事件层 `atlas_core::event::EventBus` 提供 `register_async` / `register_fallback_async`（`Handler` 在独立工作线程执行）供映射层/嵌入方使用：
  - 阻塞型事件（`mcdr.server_start_pre`/`mcdr.server_stop`/`mcdr.mcdr_stop`）经 `dispatch` 或 `dispatch_blocking` 派发时，按优先级顺序**等待异步监听器完成**后再继续/返回；修改载荷/全局取消对后续监听器可见；
  - 非阻塞事件异步监听器 fire-and-forget（不阻塞派发，修改/取消不保证影响后续）；
  - panic 隔离并记录；`DispatchReport` 含 `async_started`/`async_awaited`/`async_pending`。
- Python `async def` 监听器映射（FR-EVT-06 完整语义）依赖 FR-HOST-02/FR-PLG-12 Python 运行时；当前 Python 插件不加载。

### 7.2 载荷类型与兼容文本格式

| 类型 | SDK | 兼容文本载荷 | 说明 |
|-|-|-|-|
| 无载荷 | `EventPayload::None` | `none` | 如 `mcdr.server_start` |
| Info | `EventPayload::Info(Info { raw, message, source, player })` | `info:<message>`（旧格式丢 raw/source） | 日志/控制台行 |
| 玩家 | `EventPayload::Player { name }` | `player:<name>` | 进出事件 |
| 插件 | `EventPayload::Plugin { id }` | `plugin:<id>` | 当前无派发 |
| 文本 | `EventPayload::Text(String)` | `text:<text>` | 自定义/其他 |

SDK 的 `Event` 优先用 `event_field` 还原结构化字段；旧格式仅作回退（例：`describe()` 总是输出兼容文本）。

### 7.3 订阅（`atlas.subscribe`）

- 在 `atlas_on_load`（或任意回调）中调用，可多次累加（最多 64 个模式）。
- 模式：**精确事件名**（`mcdr.player_joined`）、`*`（全部）、**尾部通配**（`mcdr.*`、`mcdr.player_*`）。通配只允许在末尾；非法模式返回 `-2`。
- **未调用 `subscribe` = 接收全部事件**（向后兼容）；一旦声明，宿主只把匹配的事件分发给该插件（不匹配不调用回调、不计入 `已分发事件`、不累计失败）。
- 需 `event.listen`，否则 `-3` 并记 `permission` 违规（订阅不生效，插件仍按"未声明订阅"接收全部事件——除非同时未声明 `event.listen`，那时事件不会分发）。
- `!!atlas plugin info <id>` 的 `订阅：...` 或 `订阅：全部事件` 可确认。
- 订阅过滤能显著降低不必要的事件回调（`mcdr.general_info` 每行都会触发，若只关心玩家进出，请只订阅 `mcdr.player_*`）。

---

## 8. 配置、命令与权限

### 8.1 配置

- 存储位置：`config/<plugin_id>/config.yml`（MCDR 兼容的插件数据目录；YAML 子集；宿主原子写；`atlas-cli` 自动注入配置根）。
- manifest `config:` 默认值：加载时、`atlas_on_load` 之前合并（仅补缺失键，已有值保留并写回）。
- 键：点分路径，每段 `[A-Za-z0-9_-]+`，最多 8 层，总长 ≤128（如 `nested.host`、`feature.enabled`）。非法键返回 `-2`。
- 值：字符串 ≤64 KiB；`config_set` 写字符串，`config_set_int` 写 YAML 整数，`config_set_bool` 写 YAML 布尔。写入即持久化。
- 读取：`config_get` 返回标量文本；对象/数组返回 `-1`；要读嵌套键用点分路径。`config_get_int` 接受 `Int` 或可解析为整数的字符串；`config_get_bool` 接受 `Bool` 或 `"true"`/`"false"`。类型不符返回 `-2`；写入带类型的值会替换原键值类型（如字符串 `"42"` 写成整数 `42`）。
- 权限：读需 `config.read`，写需 `config.write`；未声明返回 `-3` 并记 `permission` 违规（不自动禁用）。
- 未启用配置存储（例如某些裸宿主/测试环境）→ `-4`；CLI `run`/`cmd` 均启用。
- 示例（SDK）：

```rust
// on_load：读 + 兜底写回
let prefix = atlas::config_get("prefix").unwrap_or_else(|| "你好".to_owned());
let count = atlas::config_get_int("max_times").unwrap_or(2);
let enabled = atlas::config_get_bool("enabled").unwrap_or(true);
let next = atlas::config_get_int("loads").unwrap_or(0) + 1;
let _ = atlas::config_set_int("loads", next);
let _ = atlas::config_set("nested.host", "example.com");
```

### 8.2 命令（注册、匹配、帮助与补全）

**匹配模型**（`BuiltinCommands::execute_with_plugins`）：

1. `!!help` / `!!help ...` → 帮助总览 + 全部插件命令（**不要求 admin**；不按调用者权限过滤）。
2. 行首为 `!!atlas`（后接空白或行尾）→ **只走内置命令树**；`!!atlas` 之后的 token 永不进入插件命令表。裸 `!!atlas` 对低于 admin 的来源显示版本；其余内置命令至少需要 admin（根节点要求）；`!!atlas nosuch` 对非 admin 报 `权限不足：需要 admin (3) 权限`，对 admin/控制台报 `未知子命令或参数：nosuch`；**两种来源都不会 fallback 插件**。
3. 其他行：按首个空白切出完整触发词 `trigger`（`prefix + name`，大小写敏感、整词精确；后接空白或行尾）与原始参数 `args`（触发词之后整段文本，已去首尾空白），以 `trigger` 整词查插件命令表；命中 → 宿主执行（权限 → 参数数量 → `atlas_on_command`（`name`=trigger）→ 回复行加 `[MCDR] ` 前缀）。
4. 未命中：若为“命令意图行”（行首 `!!` 或 `@`、或匹配已注册的非字母数字前缀、或首个 token 与已注册触发词同名）→ 回 `[MCDR] 未知命令：<整行>（输入 !!help 查看帮助）`；否则返回 `NotBuiltin`（控制台输入转发服务端 stdin；玩家聊天忽略）。

**注册**（`atlas.register_command_with_prefix(prefix, name, desc, level)`；SDK `atlas::register_command(prefix, name, desc, level)`；旧 ABI `register_command(name, desc, level)` 默认前缀 `!!`）：

- 完整触发词 = `prefix + name`；`prefix` 1–16 字节、非空、无空白/控制字符（任意，如 `!!`、`@`、`@@`、`#`）；`name` `[a-z][a-z0-9_]*`、1–32；触发词 ≤64 字节。
- **保留命名空间**：`!!atlas*`（含 `!!atlas`、`!!atlasfoo`）、旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`/`!!mcdr*`）、精确 `!!help` → 注册被拒并记 `stage="command"` 失败。`!!` 前缀下的其它内置顶层名（`status`、`reload`、`permission`、`perm`、`plugin`、`plg`、`preference`、`pref`、`server` 等）**不再保留**：内置只认 `!!atlas <子命令>`，`!!status` 等可作为插件触发词（最小破坏原则）。
- **重名**按完整触发词：`@foo` 与 `@@foo`、`!!pb` 与 `@@bar`、`!!pb` 与 `!!atlas`（后者不可注册）互不冲突。
- 注册仍是 **ABI 暂存 + 宿主 drain 延迟校验**：`register_command*` 返回 `0` 只代表入队/字符串可读；权限（`command.register`）、前缀/名称、保留命名空间、重名在回调结束后的 `drain_registrations` 校验，失败记 `stage="command"`（`plugin info` 的 `失败记录`/`最近错误`、`[plugin]`、`--link` 的 `node.error@v1`）。
- 命令表以完整触发词为键；卸载/禁用/重载/自动禁用时清理所属命令，重载后由 `atlas_on_load` 重新注册。

**参数规格**（`set_command_args_with_prefix(prefix, name, spec)` / `set_command_args(name, spec)` 旧 ABI 默认 `!!`；注册后调用）：

- 语法：`<name>` 必填、`[name]` 可选、`name:a|b|c` 带补全候选；空白分隔，≤8 个参数、规格 ≤256 字节；参数名 ≤32、候选 ≤32；**不支持引号/转义**；候选仅作建议，不校验取值。
- 宿主按完整触发词校验归属/存在性；校验参数数量：过少/过多 → `参数错误：...；用法 `<trigger> <usage>``（不调用回调）。
- 非法规格：ABI 返回 `-2`（插件可处理）；语法合法但命令未注册或不属于本插件 → 宿主记 `stage="command"` 失败并忽略。

**帮助与信息**：

- `!!help`：`<trigger> [usage]：<desc>（需要 <level> (<n>)；插件 `<id>`）`，列出所有插件命令的完整触发词（如 `!!pb [args]`、`@foo`、`@@bar`），不得只列 `!!atlas <name>`；另附 `（插件命令不按调用者权限过滤；低权限执行会被拒绝）`。`!!help` / `!!help ...` 不要求 admin。
- **失败也纳入 `!!help`**：存在失败记录时追加 `插件命令注册/执行失败：N 条（阶段 `command`；涉及插件：...；用 `!!atlas plugin info <id>` 查看最近错误）`、`最近命令失败：插件 `<id>` [stage] <摘要（≤120 字符）>`；其他阶段失败归入 `其他插件失败：N 条（阶段 event/load/permission 等）`。这样注册被拒（保留命名空间/重名/权限/名称非法/参数规格失败）不会只在 `plugin info` 里可见。
- `!!atlas plugin info <id>`：`命令：` 列出完整触发词与用法（如 `!!here, !!pb, @@bar, @foo <who> [times]`）；`失败记录：N`/`最近错误` 可见被拒的注册（含保留命名空间尝试）。
- 补全 API（`BuiltinCommands::suggest_with_plugins`）：输入 `!!` → 内置 `!!atlas` + 以 `!!` 开头的插件触发词（`!!pb`、`!!here`…）；输入 `@` → `@foo`、`@@bar`；输入 `@@` → `@@bar`；输入 `!!atlas ` / `!!atlas p` → **只补内置子命令**，不出现插件子命令；触发词后接空白/参数 → `plugin_suggest(trigger, args_prefix)`：插件导出 `atlas_on_complete` 时优先用动态候选（回调返回空 = 明确无候选；失败记 `command` 并回退），否则用静态 spec 候选。

**权限与结果**：

- `level`：0–4；调用者等级 ≥ `level` 才执行。控制台恒为 `owner (4)`；玩家按 `permission.yml`（`..` 玩家名列表 + `default_level`）。权限不足时**不调用回调**，直接回复 `[MCDR] 权限不足：命令 `<trigger>` 需要 <level> (<n>) 权限`。插件命令不经过 `!!atlas` 根 admin 门（level 0–2 的插件命令低权限玩家可用）。
- 回复：在 `atlas_on_command` 中调用 `atlas::reply(line)` 或（SDK 宏）返回 `Vec<String>`；每行由内置命令层加 `[MCDR] ` 前缀输出；游戏内玩家调用时回复经服务端 `tell <player> <text>` 发出（原型约定；MCDR 用 `tellraw`）；非命令回调中调用 `reply` 无效。
- 命令失败：回调 trap/非 0 → 回复 `插件 `<id>` 命令 `<trigger>` 执行失败：...` 并记 `stage="command"` 失败；不会自动禁用。
- 示例：

```rust
// `!!greet`、`@foo`、`@@bar` 是三个不同触发词
let _ = atlas::register_command("!!", "greet", "向玩家打招呼", 1);
let _ = atlas::set_command_args("!!", "greet", "<player> [times:1|2|3]");
let _ = atlas::register_command("@", "foo", "at foo", 0);
let _ = atlas::register_command("@@", "bar", "double at bar", 0);
// 回调里：
let target = command.arg(0).unwrap_or("?");
let reply = format!("{}：你好，{target}", command.name);
```

> 完整可运行夹具见 `crates/atlas-plugin/tests/fixtures/prefix_commands.wat` 与集成测试 `prefixed_plugin_commands_end_to_end_help_info_and_suggestions`（覆盖 `!!pb`/`!!here`/`@foo`/`@@bar`、参数原文、触发词日志、保留命名空间拒绝、`!!help`/`plugin info`/补全、`!!atlas pb` 隔离、非 admin 根门）；P0 能力夹具见 `p0_ops.wat`/`gate_deny.wat`/`event_cancel.wat`/`event_observer.wat` 与 `crates/atlas-plugin/tests/p0_features.rs`、`prefixed_plugin_commands_end_to_end_help_info_and_suggestions` 同目录测试。

### 8.3 权限模型速查

| 校验点 | 依据 | 不通过时 |
|-|-|-|
| 能否调用 host API | manifest `permissions` | 返回负错误码 + 记录 `permission` 违规（仅 `event.listen` 缺失时事件不分发；`command.register` 缺失时注册被拒） |
| 能否执行插件命令 | 注册 `level` vs 调用者等级（`permission.yml`/控制台 owner）；与 `!!atlas` 根 admin 门无关 | 宿主直接回复权限不足，不调用回调 |
| 查询他人等级 | `permission.read` + `permission_level(name)` | `-2` + `permission` 违规；`-3` 尚无权限快照（CLI 主循环每轮同步，`cmd` 启动注入） |
| 写服务端 / 改权限 / 定时任务 / 事件取消 / 裁决 | manifest `server.write` / `permission.write` / `task.spawn` / `event.listen` / `gate.decide` | 返回 `-3`（或跳过裁决）+ 记 `permission` 违规；`gate.decide` 缺失时 `atlas_on_gate` 不被调用 |
| 模块/远程主体 | 模块侧权限键 `atlas.node.<节点ID>`、`atlas:<模块用户ID>` 等（见权限文档） | 当前节点侧仅实现查询（`remote:<principal>` 按映射主体查 `permission.yml`）；模块下发权限走 `perm.apply@v1`（见 USAGE §6） |

> `permission_level` 的名称：`console`（4）、`plugin:<id>`（4）、`remote:<principal>`（按映射主体）、玩家名（按 `permission.yml` 列表，未列出取 `default_level`）。

---

### 8.4 P0 原生能力（时钟/服务端写入/权限写入/定时任务/动态补全/事件取消与裁决/配置 JSON/失败持久化）

2026-12 新增；只新增导入/导出与权限，**不破坏旧插件**。错误码：`-1` 缺失/上下文不符、`-2` 参数/格式非法、`-3` 权限不足（记 `permission` 违规）、`-4` 存储/IO 不可用。

- **时钟** `atlas.now_ms()`：Unix 毫秒，无权限；无单调时钟/时区。
- **写服务端** `atlas.server_write(line)`（`server.write`）：`0` 入队；控制循环在命令/事件/定时任务后写入服务端 stdin；服务端未运行/写失败回显 `[MCDR] 插件 `<id>` 请求写服务端失败：...`；不产生 `mcdr.user_info`。`cmd` 中无服务端（`atlas-cli cmd: ... cmd 不运行服务端`）。
- **写权限** `atlas.permission_set(player, level)`（`permission.write`）：`0` 入队；控制循环写回 `permission.yml` 并回显 `[MCDR] 插件 `<id>` 设置 <player> 的权限等级为 <level> (<n>)，并写入 permission.yml`；`cmd` 直接落盘。下一轮主循环把新权限快照同步给插件 `permission_level`。
- **一次性定时任务**：`atlas.schedule(delay_ms, payload)`（`task.spawn`，`delay_ms` 0–86,400,000、payload ≤4096 字节、单次回调 ≤32、单插件待触发 ≤64）→ 任务 ID>0；`atlas.cancel(task_id)` 尽力取消；控制循环 `tick` 到期调用 `atlas_on_timer(task_id, payload)`。**仅一次性**；回调失败/panic/非法记 `stage="task"`（进入 `event_failure_lines`、`!!help` 的 `插件任务/裁决失败` 摘要、`[plugin]` 与 `node.error@v1`）；插件卸载/禁用/重载清理任务；`cmd` 不轮询定时任务。
- **动态补全**：导出 `atlas_on_complete(name_handle, args_handle) -> i32`，回调中用 `atlas.reply` 返回候选（`name`=完整触发词、`args`=参数前缀）；导出后优先于静态 spec（返回空 = 明确无候选）；回调失败记 `command` 并回退 spec。CLI 仍无交互式 Tab 补全（API 供前端/测试）。
- **事件修改与全局取消（P8）**：插件转发监听器优先级 **500**（先于默认 1000 的 CLI 打印、日志采集等内置监听器）；`atlas.event_cancel()`（`event.listen`，仅事件回调内；`-1` 不在事件回调）停止**后续插件**与**后续总线监听器**（控制循环回显 `[MCDR] 插件 `<id>` 取消了事件 `<event>` 的后续插件分发`；不计失败；`DispatchReport.cancelled=true`）；`atlas.event_set_payload(payload)` 把生效载荷改为 `Text`（空串→`None`；≤8192），`atlas.event_set_info_message(message)` 替换 `Info.message`（保留 raw/source/player；当前生效载荷非 `Info` → `-1`）；修改写回共享 `Event` 覆盖载荷，后续插件/内置监听器（CLI 打印/日志采集）看到修改后的生效载荷；`event_field` 读取生效载荷；模块上报/已执行监听器不回滚。
- **阻塞型事件裁决**：`atlas_on_gate(name_handle, context_handle) -> i32`（需 `gate.decide`）：`0` 放行、`1` 拒绝、`2` 弃权，其它值按失败。`run` 组合 gate 先问模块/默认 gate（拒绝即拒绝），放行后再按加载顺序问插件，任一拒绝即拒绝；插件不能绕过模块拒绝。非法码/失败/panic 记 `stage="gate"` 并沿用原 gate；未声明 `gate.decide` 的插件不调用。`context` 是 gate 原上下文（如 `server_start_command=...`）。
- **配置 JSON/删除**：`config_get_json`（任意值 JSON，≤64 KiB；缺失 `-1`/参数 `-2`/权限 `-3`/存储 `-4`）、`config_set_json`（JSON 子集：对象/数组/字符串/数字/布尔/null；≤64 KiB、≤32 层；非法 `-2`）、`config_remove`（`0` 删除、`-1` 不存在）。标量接口保持原语义（对象/数组返回 `-1`）；非有限浮点序列化为 `null`。
- **失败记录持久化**：`PluginHost::with_failure_store(path)`；CLI 固定 `.atlas/state/plugin-failures.log`。每行 `stage\tplugin_id\tmessage`（`\`/`\n`/`\r`/`\t` 转义），原子写回，最多保留最近 200 条；启动加载并计入 `historical_failure_count()`；`run` 不重复打印/上报历史（`[plugin]`/`node.error@v1` 仅新增），`plugin info`/`!!help` 可见历史；删除文件清空历史。`task`/`gate` 阶段纳入 `event_failure_lines`；`!!help` 增加 `插件任务/裁决失败：N 条` 摘要。
- 夹具与测试：`crates/atlas-plugin/tests/fixtures/{p0_ops,gate_deny,event_cancel,event_observer}.wat`；`crates/atlas-plugin/tests/p0_features.rs`（5 个）；CLI e2e `run_p0_plugin_ops_timers_writes_and_permission`、`run_gate_plugin_can_deny_server_start`、`cmd_applies_p0_plugin_side_effects_and_failure_store`。
- **周期任务（P1）**：`atlas.schedule_every(interval_ms, payload)`（`task.spawn`，`interval_ms` 1–86,400,000、payload ≤4096 字节、单次回调 ≤32、单插件待触发 ≤64）与一次性任务共用任务 ID 空间与 `atlas_on_timer`；触发后按 `interval_ms` 重新排期（`due = now + interval`），直到 `cancel` 或插件卸载/禁用/重载；回调失败/panic 记 `stage="task"` 但周期任务继续（回调内可 `cancel` 自行停止）；无异步/线程。
- **运行时快照（P1）**：`atlas.server_status(out, out_len)` / `atlas.online_players(out, out_len)`（无权限）读取宿主 `RuntimeSnapshot { server_running, server_pid, online_players }`；`run` 主循环每轮从 `NodeController` 当前状态同步（`set_runtime_snapshot`）；`cmd` 为默认快照（未运行/无 PID/无玩家）；快照最多滞后一轮主循环，在线玩家来自已解析的玩家进出（`handler: vanilla`）。
- **事件时间（P1）**：`atlas.event_time_ms()` 在 `atlas_on_event` 内返回宿主接收该事件的 Unix 毫秒（分发期间固定；不在事件回调返回 `-1`）；与 `now_ms()` 的区别是事件分发期间不随调用变化。
- **生命周期事件（P1）**：`mcdr.plugin_loaded` / `mcdr.plugin_unloaded`（payload `plugin:<id>`）在加载/卸载（含 reload/reconcile/disable/自动禁用）后派发给已加载插件；`mcdr.mcdr_start` 在 `run` 启动、插件加载与事件转发就绪后、服务端启动前经事件总线派发（payload `none`）；插件用 `atlas_on_event`/`subscribe` 接收（`atlas_on_load`/`atlas_on_unload` 仍为回调本身）。
- 夹具与测试（P1）：`crates/atlas-plugin/tests/fixtures/{p1_repeat,p1_info,event_logger,minimal_listener}.wat`；`crates/atlas-plugin/tests/p1_features.rs`（3 个：周期任务/取消、运行时快照+事件时间、生命周期事件）；CLI e2e `run_dispatches_mcdr_start_lifecycle_and_runtime_snapshot`。
- **插件私有 KV（P2）**：`store_get_json`/`store_set_json`/`store_delete`/`store_keys`（需 `storage.read`/`storage.write`），落盘 `<node>/data/<plugin_id>/store.json`（JSON 对象，原子写；`PluginHost::with_data_dir`，CLI `run`/`cmd` 注入 `<node>/data`）；键 `[A-Za-z0-9_.:-]{1,64}`；单值 ≤64 KiB；单插件 ≤256 键、总量 ≤1 MiB（超限 `-5`）；不存在视为空；文件损坏/IO 失败 `-4`；与 `config/<id>/config.yml` 独立（用户配置 vs 插件私有数据）；`cmd` 中同样可读写并持久化。不提供跨插件共享/HTTP/文件系统。
- 夹具与测试（P2）：`crates/atlas-plugin/tests/fixtures/p2_store.wat`；`crates/atlas-plugin/tests/p2_features.rs`（2 个：CRUD+持久化、缺权限拒绝）；CLI e2e `cmd_creates_plugin_kv_store_under_data_dir`。
- **自定义事件（P3）**：`register_event(name)`（`event.listen`；`[A-Za-z0-9_.:-]{1,64}`；不得为内置 `mcdr.*` 或保留前缀 `mcdr.`/`atlas.`；进程内最多 256 个；注册不随卸载回收）与 `emit_event(name, payload)`（`event.listen`；payload 文本 ≤8192 字节；单回调 ≤32 条）；未注册派发/非法名/内置/保留前缀/超上限记 `stage="event"` 失败并丢弃。`EventBus` 对自定义事件走**兜底监听器**（`register_fallback`；仅非内置/非 `atlas.*` 事件触发；CLI 打印与插件转发各一个）；`emit_event` 由控制循环在 `tick`/命令处理后经 `EventBus::dispatch` 派发（单轮 ≤64 条；插件事件互发在同一轮循环派发直至清空/上限）；事件以 `EventPayload::Text(payload)` 送达（`event_field(text.value)`、payload `text:<payload>`）；`event_cancel` 仅阻止后续插件；`cmd` 不派发（提示 `atlas-cli cmd: ... 自定义事件 ... 在 cmd 中不派发`）。
- 夹具与测试（P3）：`crates/atlas-plugin/tests/fixtures/{p3_events,p3_events_bad}.wat`；`crates/atlas-plugin/tests/p3_features.rs`（3 个：注册/派发/送达、非法名与未注册、缺权限）；CLI e2e `run_custom_events_dispatch_through_bus`；core `fallback_listeners_receive_only_custom_events`。
- **沙箱文件（P4）**：`file_write`/`file_read`/`file_delete`/`file_list`（`files.read`/`files.write`），根目录 `<node>/data/<plugin_id>/files/`（与 KV 同 `data/`；`PluginHost::with_data_dir`，CLI `run`/`cmd` 注入）；相对路径 1–8 段 `[A-Za-z0-9_.-]`（每段 ≤64、总长 ≤128），禁 `.`/`..`/绝对路径/反斜杠；单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB（写配额 `-5`）；`file_write` 原子写（`*.tmp` + rename）并建父目录；`file_delete` 仅删文件；`file_list` 单层 ≤256 项按名排序（目录 size=0）；错误码同 KV（`-1`/`-2`/`-3`/`-4`/`-5`）；不提供沙箱外访问/符号链接/递归删除。`cmd` 中同样可读写并持久化。
- 夹具与测试（P4）：`crates/atlas-plugin/tests/fixtures/{p4_files,p4_files_bad}.wat`；`crates/atlas-plugin/tests/p4_features.rs`（3 个：写读列删+预置文件、路径校验、缺权限）；CLI e2e `cmd_writes_plugin_sandbox_files`。
- **玩家信息（P5）**：`player_info(name)`（无权限）→ `{"name","uuid","online"}`；`RuntimeSnapshot.player_uuids`（名称小写键）由 CLI 主循环从服务端工作目录 `usercache.json` 读取（最多每 1s 刷新）；在线状态来自 `online_players` 快照（大小写不敏感；玩家加入/离开由 `handler: vanilla` 日志解析更新，最多滞后一轮主循环）；`cmd` 为默认快照（`uuid:null`、`online:false`）；名称 1–32 字节且无空白/控制字符（否则 `-2`）；不提供玩家权限查询/处置（kick/ban 用 `server_write`）。
- 夹具与测试（P5）：`crates/atlas-plugin/tests/fixtures/p5_player.wat`；`crates/atlas-plugin/tests/p5_features.rs`（1 个：默认快照/注入快照的 UUID 与在线状态）；CLI e2e `run_player_info_reads_usercache_and_online_list`。
- **权限变更事件（P6）**：`atlas.permission_changed`（`ATLAS_EVENTS` 成员；`EventPayload::Text` JSON `{"default_level","default_changed","players":[{"name","level"}]}`）；`PluginHost::set_permissions` 对比旧/新 `PermissionFile` 后排队，`pending_permission_events` 由控制循环 `drain_plugin_actions` 经事件总线派发（每次变化 1 条，最多 32 条；`run` 派发、`cmd` 不派发）；初始 `with_permissions`/`prime_permissions` 与相同权限重复同步不触发；`players` 为生效等级变化玩家（按名排序；默认等级变化时 `default_changed=true`，未在列表中的玩家不逐条列出）；`event_field("text.value")` 得完整 JSON；`event_cancel`/`event_time_ms` 适用。无新增导入/权限。
- 夹具与测试（P6）：`crates/atlas-plugin/tests/fixtures/p6_permission.wat`；`crates/atlas-plugin/tests/p6_features.rs`（1 个：权限变化载荷/观察者接收/重复同步不重复/默认等级变化）；CLI e2e `run_emits_permission_changed_event`。
- **失败策略增强（P7）**：`FailurePolicy { max_consecutive_failures, window_ms, backoff_ms }`（默认 `3/0/0`）；时间窗按宿主 `now_ms`（`poll_timers` 更新）判断；退避期记录在 `auto_disabled_until`，`try_load` 拒绝期内重新加载（`plugin info` 显示 `退避剩余：N ms`；自动禁用失败消息附退避提示），到期自动移除；`clean` 逻辑在成功加载时清除退避标记。无新增 ABI/权限。
- 测试（P7）：`crates/atlas-plugin/tests/host.rs` 新增 `failure_window_resets_count_outside_window`、`auto_disabled_plugin_respects_backoff_before_reload`（共 11 个 host 测试）。
- **事件修改/全局取消（P8）**：`event_set_payload`（`Text`/`None`；≤8192）、`event_set_info_message`（仅 `Info`；保留 raw/source/player；≤8192）、`event_cancel`（全局取消，停止后续插件与后续总线监听器）；插件转发/兜底优先级 500（先于默认 1000 的 CLI 打印/日志采集）；`Event` 保留原始 `payload`，新增 `effective_payload()`/`set_payload()`/`cancel()`/`is_cancelled()`；`DispatchReport.cancelled`；CLI 打印/日志采集/`event_field`/插件事件载荷读取生效载荷；无新增权限/导入（均需 `event.listen`）。
- 夹具与测试（P8）：`crates/atlas-plugin/tests/fixtures/{p8_modify,p8_payload,p8_cancel}.wat`；`crates/atlas-plugin/tests/p8_features.rs`（3 个：Info 消息修改、载荷替换、全局取消）；CLI e2e `run_event_modification_reaches_printer_and_observer`、`run_event_global_cancel_skips_printer_and_later_plugins`；core `cancelled_event_stops_later_listeners_and_modified_payload_is_visible`。
- **HTTP 客户端（P9）**：`http_request(method, url, headers, body, out, out_len)`（需 `http.request`；`KNOWN_PERMISSIONS` 14 项）；仅明文 `http://host[:port]/path`（HTTPS/重定向/代理/IPv6 字面量不支持）；主机允许列表来自 `config.yml` 的 `http_allowed_hosts`（逗号分隔；匹配 `host`/`host:port`/`*`；默认空=全拒；`run`/`cmd` 注入）；同步阻塞（连接/读/写超时 5s）；请求体 ≤64 KiB、响应体 ≤256 KiB；响应 JSON `{"status","headers","body"}`（`headers` 小写键；chunked 自动解码；`body` UTF-8 宽松解码）；错误码 `-2`/`-3`/`-4`/`-5`/`-6`；`on_load` 中调用会阻塞加载；无取消/流式/异步/cookie。
- 夹具与测试（P9）：`crates/atlas-plugin/tests/p9_features.rs`（2 个：本地一次性 HTTP 服务读取响应与请求头、缺权限与允许列表拒绝）；CLI e2e `cmd_http_allowed_hosts_from_config`。
- **插件间 RPC（P10）**：目标 `rpc_export(method)`（`rpc.export`；≤64/回调）并导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（`atlas.reply` 返回结果，多行 `\n` 连接；非 0/失败记错误）；调用方 `call_plugin(target, method, payload)`（`rpc.call`；≤16/回调；payload ≤8192；`0` 入队）；控制循环 `service_rpc` 单轮 ≤32 条：调用目标 `atlas_on_rpc`，构造 `atlas.rpc_reply` 事件（`EventPayload::Text` JSON `{"id","from","ok","payload"|"error"}`）**直接投递**调用方（不经事件总线；无订阅或匹配 `atlas.rpc_reply`/`atlas.*`/`*`）；目标未加载/方法未导出/失败 → `ok:false` + `[MCDR] 插件 RPC 调用失败...`；`rpc_methods` 在加载/重载时重置并在 `on_load` 重新导出；`cmd` 不处理 RPC。无并发/独立超时（受 fuel/epoch 约束）；跨节点消息仍用 `atlas.bridge_message`；无库插件 `.wasm` 热加载/组件模型。
- 夹具与测试（P10）：`crates/atlas-plugin/tests/fixtures/{p10_calc,p10_client}.wat`；`crates/atlas-plugin/tests/p10_features.rs`（3 个：调用/回复投递、目标缺失错误回复、权限与未导出方法）；CLI e2e `run_plugin_rpc_call_and_reply`。
- **异步 HTTP / HTTPS（P11/P12）**：`http_request_async`（`http.request`；≤4/回调；`0` 入队）→ 后台线程执行（超时 5s；请求 ≤64 KiB、响应 ≤256 KiB）→ 控制循环 `service_background` 轮询并向发起方直接投递 `atlas.http_response`（`EventPayload::Text` JSON `{"id","ok","response"|"error"}`；不经总线；受订阅过滤；`cmd` 不处理）；无取消；HTTPS 经系统 `curl`（TLS/代理由 curl 负责；不跟随重定向；无 curl/失败 `-4`；主机仍受 `http_allowed_hosts` 约束）。
- **沙箱外文件（P12）**：`file_*_external`（`files.external`；`KNOWN_PERMISSIONS` 17 项）；`file_allowed_roots`（`config.yml` 逗号分隔绝对路径；默认空=全拒）；绝对路径、禁 `..`、canonicalize 校验防符号链接；≤1 MiB、列表 ≤256；`-5` 不在允许目录；写要求父目录已存在。
- **库插件（P13）**：插件至少导出 `atlas_on_event`/`atlas_on_command`/`atlas_on_rpc` 之一；库插件可只导出 `atlas_on_load` + `atlas_on_rpc`；参与 `dependencies` 加载；`reload_changed`/`reload`/`reloadall` 后 RPC 方法重新导出；无组件模型/共享内存。
- **SDK 模板工程**：`examples/plugin-template/`（`Cargo.toml`、`manifest.yml`、`src/lib.rs`、`README.md`）；演示事件订阅、`!!hello` 命令、配置默认值与日志/回复；构建 `cargo build --release --target wasm32-unknown-unknown`；已用 `cargo check --manifest-path examples/plugin-template/Cargo.toml --target wasm32-unknown-unknown` 验证；修复 SDK `PermissionLevel::as_u8`。
- **系统信息（P16）**：`sysinfo`（`system.read`；`sysinfo` 0.31.4 `system` 特性）返回 JSON：`host`（hostname/os/os_version/kernel/distribution）、`cpu`（cores/global_usage_percent/brand）、`memory`（total/used/available/swap 字节）、`uptime_seconds`、`load_average`（one/five/fifteen）、`processes`、`node`（pid/os/arch/version）；每次调用重新采集，CPU 占用约 100ms 二次采样（同步阻塞）；为宿主机器整体值（非服务端进程单独统计）；Windows `load_average` 通常为 0；无缓存/异步/磁盘/网络/GPU/逐进程明细；`run`/`cmd` 可用。
- **manifest 配额（P17 / FR-PLG-15）**：`limits`（`memory_bytes`/`fuel_per_call`/`epoch_deadline_ticks`/`max_wasm_stack_bytes`/`max_handles`/`max_instances`）；只能收紧、不得超过宿主上限；生效配额按插件保存；超限 trap/记录/重建或禁用；`max_instances` 宿主上限 1。
- **CBOR 结构化载荷（P15）**：`EventPayload::Cbor`；`cbor_from_json`/`cbor_to_json`（JSON 子集 ↔ CBOR；≤8192；`-2`/`-6`；字节串/非文本映射键不能转 JSON）；`emit_event_cbor`（`event.listen`；须先 `register_event`；CBOR 合法；≤8192；与文本自定义事件合计 ≤32/回调、≤64/轮）；字段 `kind=cbor`/`cbor.hex`/`cbor.byte_length`、payload 文本 `cbor:<hex>`；CLI 打印 `[event] name | cbor:<hex>`；SDK 同步 `EventPayload::Cbor` 与包装；CBOR 模块位于 `atlas-core::cbor`（`atlas-link::cbor` re-export 兼容）。
- 夹具与测试（P11–P13）：`crates/atlas-plugin/tests/p11_features.rs`（2：异步回复事件、缺权限）；`p12_features.rs`（2：外部文件读写列删、越界与缺权限）；`p13_features.rs`（2：库插件依赖加载、热重载更新 RPC）；夹具 `p13_lib.wat`/`p13_lib_v2.wat`/`p13_client.wat`；CLI e2e `run_async_http_delivers_response_event`、`run_library_plugin_rpc_and_hot_reload`。

## 9. 沙箱、配额与失败策略

### 9.1 默认配额（`WasmRuntimeConfig::default()`；CLI 当前使用默认值）

| 项 | 默认值 | 说明 |
|-|-|-|
| 线性内存上限 | 64 MiB | wasmtime `StoreLimits`；超出时内存增长失败（alloc 失败/abort → trap） |
| fuel/次回调 | 50,000,000 | 每次回调独立预算；耗尽 → `OutOfFuel` trap |
| epoch deadline | tick 5 ms + 4 tick（≈20 ms 墙钟看门狗） | 死循环/长阻塞会被中断（`Interrupt` trap）；I/O 与 `sleep` 不计入 fuel，但会消耗墙钟 |
| WASM 栈 | 512 KiB | 深递归/大栈帧 → `StackOverflow` trap |
| 句柄数 | 64 | 事件回调固定占 2 个、命令回调占 3 个；超出返回错误/记失败 |
| 插件日志 | 常规 | 每条日志进入宿主日志缓冲，由主循环取出打印/上报/落本地日志 |

> 实例化阶段也消耗 same 配额（Rust `(start)` 构造器/全局初始化在实例化时执行）；大静态初始化请谨慎。

### 9.2 失败与自动禁用

- **事件回调**：trap / 非 0 返回 → 记录 `stage="event"`，`连续失败 += 1`（若 `window_ms>0` 且距上次失败超过窗口，先清零再计）；成功回调清零（含 `last_failure_ms`）。连续失败达到 `FailurePolicy::max_consecutive_failures`（默认 **3**）→ 自动卸载并记 `stage="disable"`；其他插件继续分发。`reload`/`reloadall`/`load` 可重新加载重试（计数清零）。若 `backoff_ms>0`，自动禁用时记录退避截止（宿主时钟），期内重新加载被拒（`plugin info` 显示 `退避剩余：N ms`），到期自动解除；自动禁用失败消息附 `（自动禁用退避 N ms）`。
- **命令回调**：失败记 `stage="command"` 并回复失败；**不**计入事件连续失败、不自动禁用（当前原型）。
- **权限违规**：记 `stage="permission"`，不自动禁用。
- **加载/重载/启用/卸载**：失败记录对应阶段，不影响其他插件。
- **关闭自动禁用**：`PluginHost::with_failure_policy(FailurePolicy { max_consecutive_failures: 0, ..FailurePolicy::default() })`（CLI 当前未暴露开关；嵌入宿主可用）。
- **时间窗与退避（P7）**：`FailurePolicy { max_consecutive_failures, window_ms, backoff_ms }`（默认 `3/0/0`）；`window_ms>0` 时距上次失败超过窗口先清零；`backoff_ms>0` 时自动禁用后进入退避期，期内 `load`/`reload`/`reloadall` 等被拒并记失败，`plugin info` 显示 `退避剩余：N ms`，到期自动解除；时间窗/退避基于宿主时钟 `now_ms`（`poll_timers` 更新，CLI 主循环推进）。

### 9.3 安全边界

- 插件只能通过 `"atlas"` host API 与宿主交互；无 WASI/进程/环境变量/任意网络；持久化用配置、KV（`store_*`）、沙箱文件（`file_*`）与允许根目录内沙箱外文件（`file_*_external`，`file_allowed_roots`，需 `files.external`）；HTTP 仅允许列表内（`http_allowed_hosts`，需 `http.request`）：`http://` 原生、`https://` 经系统 `curl`（TLS/代理由 curl，无内建 TLS）；无沙箱根目录外任意文件访问。
- `.atlas/`（尤其 `.atlas/keys/` 私钥）不在插件默认授权目录内；当前插件没有任何文件 API，无法读取节点目录。
- 插件日志、`plugin info`、`node.error` 会展示插件 ID/阶段/原因；不要把敏感信息写进日志。
- 签名校验在实例化/执行前进行（见 §10）；`enforce` 拒绝时记 `load` 失败。

---

## 10. 打包、签名与分发

### 10.1 发现与放置

`plugin_directories`（默认 `plugins/`）下扫描：

- `xxx.atlas`：单文件插件包（启用）；`xxx.atlas.disabled`：禁用；
- 目录（含 `manifest.yml`）：开发形态（启用）；`目录名.disabled`：禁用；
- 其他文件/目录（如 `.py`）忽略。

`run` 启动时自动 `reloadall`；运行中可用 `!!atlas plugin ...`（`list`/`info`/`load`/`unload`/`reload`/`reloadall`/`disable`/`enable`）。

### 10.2 打包与校验

```powershell
atlas-cli --developer-mode plugin validate <路径>... [--trust FILE] [--policy off|warn|enforce]
atlas-cli --developer-mode plugin pack <source-dir> [--output FILE]
atlas-cli --developer-mode plugin sign <source-dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]
```

- `pack` 把开发目录（`manifest.yml` + `entry` 指定的入口等包内文件）打成单文件 `.atlas`；默认输出 `<源目录>.atlas`。包格式标识：`ATLASP01`（未签名）/ `ATLASP02`（已签名）。
- `validate` 对目录/`.atlas` 做 manifest、入口、依赖、权限与签名校验；不带 `--trust/--policy` 时签名按默认策略（`warn`）处理，结果以输出为准。
- 开发目录与 `.atlas` 走同一套 manifest/权限校验。

### 10.3 签名

- 算法：Ed25519；签名覆盖 manifest（规范 YAML）+ 载荷；`expires_at=0` 表示永不过期；允许 300 s 时钟偏差。
- 密钥文件格式：`atlas-node-key-v1` + 64 位十六进制种子（可复用 `.atlas/keys/node.key` 或独立密钥文件；**私钥请妥善保管，不要提交进仓库**）。
- 信任根/吊销列表（纯文本，`#` 注释）：

```text
trusted <64位hex公钥>
revoked <64位hex被吊销公钥>
```

- 校验策略：`off`（不校验）、`warn`（默认；未签名/不受信任/无效时告警但加载）、`enforce`（必须签名有效且公钥在信任根中，否则拒绝加载并记加载失败）。可在 `config.yml` 配 `signature_policy` 或 `--signature-policy` 覆盖。
- 校验顺序：验签 → 吊销 → 过期 → 签发时间偏差 → 信任根；`expires_at` 过期、`signed_at` 超前（>300 s）分别记 `expired`/`not_yet_valid`。
- 信任根与吊销列表来源：本地文件或 `http(s)://` URL（`config.yml` 的 `trust_file`/`revocation_file`，或 `--trust`/`--revocation`）；URL 经 curl 拉取（超时 5s、≤256 KiB）并缓存在 `<节点>/.atlas/cache/{trust|revocation}-<哈希>.txt`（`*.meta` 记录拉取时间）；`trust_cache_ttl_seconds`（默认 3600）内命中缓存；拉取失败回退旧缓存并告警；无缓存则失败。
- 使用：

```powershell
atlas-cli run --dir D:\mc-atlas --signature-policy enforce --trust D:\mc-atlas\trust.txt
atlas-cli cmd --dir D:\mc-atlas --signature-policy enforce --trust D:\mc-atlas\trust.txt "!!atlas plugin reloadall"
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\hello_demo.atlas --trust D:\mc-atlas\trust.txt --policy enforce
# URL 来源与缓存目录（validate 默认不写缓存，可显式指定）
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\hello_demo.atlas --trust https://example.invalid/trust.txt --revocation https://example.invalid/revocation.txt --cache-dir .atlas\cache --policy enforce
```

- `warn` 告警形如 `[MCDR] 警告：插件 `demo` 未签名（策略 warn，仍加载）`；`plugin info` 显示 `签名：未签名` 或 `签名：Ed25519 公钥 ...（签发时间/过期）`。

### 10.4 发布清单（建议）

1. `manifest.yml`：`id`/`version` 规范、权限最小化（只声明用到的）、`config:` 提供合理默认值；
2. 构建产物复制为 `manifest.entry` 指定文件名（通常 `plugin.wasm`）；
3. `atlas-cli --developer-mode plugin validate` 通过；
4. 在测试节点 `run` 验证：加载日志、事件、命令（控制台 + 游戏内玩家权限）、配置读写、`plugin info`、卸载重载；
5. `plugin pack` → `.atlas`；用发布密钥 `plugin sign` → `*.signed.atlas`；离线 `validate --trust ... --policy enforce`；
6. 把 `.signed.atlas` 与信任根公钥交付给运维。

---

## 11. 调试与排错

### 11.1 常用命令与输出

| 目的 | 命令/位置 |
|-|-|
| 看加载/失败 | `run` 启动输出 `[MCDR] 已加载插件 ...`/`插件同步完成`；`[plugin] 插件 `<id>` [stage] ...`（stderr/stdout 实时） |
| 看插件详情 | `!!atlas plugin info <id>`：ID/版本/入口/权限/依赖/状态/文件/签名/订阅/已分发事件/连续失败/命令/失败记录/最近错误 |
| 看所有插件 | `!!atlas plugin list` |
| 看日志 | `[plugin:<id>] <msg>`、`[plugin:<id>:warn]`/`:error`（控制台）；`logs/MCDR.log` 中 `[plugin:<id>] ...`（本地运行日志） |
| 看事件 | `run` 控制台 `[event] <name> | <payload>`（内置事件都会打印） |
| 重载 | `!!atlas plugin reload <id>`、`reload plugin`（有变化者）、`reloadall` |
| 离线校验 | `atlas-cli --developer-mode plugin validate <路径>` |
| 无服务端自测 | `atlas-cli --developer-mode plugin validate` + 宿主 harness（`spike/rust-plugin` 的 `atlas-rust-plugin-harness`）或临时 `run` |

### 11.2 常见问题

| 现象 | 可能原因 | 处理 |
|-|-|-|
| 加载失败：`未导出 atlas_on_event 或 atlas_on_command` | 宏没生成导出（缺 `#![cfg(target_arch = "wasm32")]` 之外用错目标、或未使用宏/`#[no_mangle]`） | 确认用 `--target wasm32-unknown-unknown`；检查 `wasm` 导出（`wasm-objdump -x` 或 harness） |
| 注册命令失败/`[plugin] ... [command]` | manifest 缺 `command.register`；前缀/名称非法；完整触发词命中保留命名空间（`!!atlas*`、旧根 `!!MCDR*`/`!!mcdr*`、`!!help`）；与已有完整触发词重复 | 补权限；检查前缀（1–16 字节、非空、无空白/控制字符）与名称（`[a-z][a-z0-9_]*`）；`plugin info` 看 `失败记录`/`最近错误`；重名按完整触发词（`@foo` 与 `@@foo` 不冲突） |
| 命令没执行/提示未知命令 | 用错触发形式（`!!atlas <name>` 不执行插件命令；`!!MCDR <name>` 已停用）；触发词大小写/拼写不符；插件未加载（`cmd` 不加载插件，用 `run`）；`!!help` 看完整触发词 | 使用注册的完整触发词（如 `!!pb`、`@foo`、`@@bar`）；`!!atlas` 只给内置命令用；`plugin info` 看命令表与失败记录 |
| 命令没反应/提示参数错误 | 未调用 `set_command_args` 或规格与输入不符；参数含引号/转义（不支持） | `!!atlas plugin info <id>` 看用法；参数按空白分隔 |
| 收不到事件 | 没声明 `event.listen`；`subscribe` 模式写错/只订阅了别的事件；订阅的是 gate/未派发事件（§7.1） | 看 `plugin info` 的 `订阅` 与 `已分发事件`；只订阅确实会派发的事件 |
| `event_field` 返回空/`-1` | 在事件回调外调用；字段与载荷类型不匹配；`info.player` 当前通常为空 | 在 `atlas_on_event` 内用 `kind` 判断载荷类型再取对应字段 |
| `config_get*` 返回 `None`/`-3` | 缺 `config.read`；键不存在/类型不符；配置存储不可用（`-4`） | 补权限；manifest `config:` 提供默认值；`plugin info` 看违规/失败 |
| 配置默认值没写进去 | 已有 `config/<id>/config.yml` 同名键（只补缺失键）；manifest `config` 含 `null`/数组导致加载失败；写回失败 | 删掉冲突键或改 manifest；查看加载失败原因 |
| 事件回调失败后插件消失 | 连续 3 次事件失败触发自动禁用（`stage="disable"`） | `plugin info` 看失败记录；修 bug 后 `!!atlas plugin reload <id>` / `plugin load` 重试 |
| panic/卡死 | `panic!` → `unreachable` trap；死循环/长任务 → fuel/epoch trap | 看 `[plugin]` 失败信息；避免在回调中做重计算，拆分或缓存 |
| 签名告警/加载被拒 | 未签名（`warn` 告警）；`enforce` 下未受信任/被吊销/过期/时钟偏差 | 用信任根公钥签名并把公钥加入 `trust.txt`；检查 `--expires-at` 与系统时钟 |
| 游戏内玩家执行命令无回复 | 权限不足（插件命令按 `level`；`!!atlas ...` 内置需 admin）；回复经 `tell` 发出，需服务端在线；玩家名与 `permission.yml` 不一致 | `!!atlas permission query <player>` 看等级；控制台 `!!atlas` 对照；`!!help` 查看触发词与所需等级 |
| `server_write` 未送达/`permission_set` 未生效 | 未声明 `server.write`/`permission.write`（`plugin info` 有 permission 失败）；服务端未运行；参数非法（空/超长/换行/level 越界）；`cmd` 无服务端 | 补权限；看 `plugin info` 失败记录与 `[plugin]`/`node.error@v1`；`run` 中验证服务端运行；`permission.yml` 是否可写 |
| 定时任务不触发 | 未声明 `task.spawn`；`delay_ms`/payload/数量超限；未导出 `atlas_on_timer`；被 `cancel`；插件卸载/重载；`cmd` 不轮询 | 检查 `task` 失败记录；确保 `run` 控制循环运行；`plugin info` 查看失败摘要 |
| 动态补全没生效 | 未导出 `atlas_on_complete`（回退 spec）；回调失败（`command` 失败并回退）；返回空候选；非补全 API 调用 | 导出回调并用 `reply` 返回候选；`plugin info` 看失败；注意 CLI 无交互式 Tab |
| `event_cancel`/`atlas_on_gate` 无效 | `event_cancel` 全局取消后续插件与后续总线监听器（CLI 打印/日志采集在 1000，被跳过；更早监听器/模块上报不回滚）；`atlas_on_gate` 需 `gate.decide`；返回非 0/1/2 按失败；模块已拒绝时不可放行 |
| 事件修改看不到/返回 `-1` | `event_set_info_message` 只能在 `Info` 载荷事件上（`general_info`/`user_info`/`server_startup` 等）；不在事件回调返回 `-1`；超 8192 字节 `-2`；未声明 `event.listen` `-3`；插件需先于观察者/内置监听器加载（优先级 500 已保证先于内置，但插件间按加载顺序） | 对 `Info` 用 `event_set_info_message`，其他载荷用 `event_set_payload`；观察者用 `event_field("info.message")`/`text.value` 读生效载荷 | 查看 `gate`/`permission` 失败记录；确认插件加载顺序与权限；不要把 gate 当事件总线取消用 |
| 失败记录跨重启仍在/重复上报 | 预期：持久化 `.atlas/state/plugin-failures.log`（≤200 条）；`plugin info`/`!!help` 可见历史；`run` 不重复上报历史（`historical_failure_count`） | 需要清空历史删该文件；查看 `!!help` 的 `插件任务/裁决失败`/`其他插件失败` 摘要 |
| 周期任务不触发/停不下来 | 未声明 `task.spawn`；`interval_ms` 不在 1–86,400,000/payload 超 4096/数量超限；未导出 `atlas_on_timer`；未调用 `cancel`；`cmd` 不轮询 | 补权限；检查 `task` 失败记录；用 `cancel(task_id)`（ID 为 `schedule_every` 返回值）或卸载/重载插件 |
| `server_status`/`online_players` 返回旧值 | 快照每轮主循环同步（最多滞后一轮）；`cmd` 中为默认（未运行）；`start_server` 前/同轮事件中可能读到启动前快照 | 在 `run` 的命令/定时任务回调中读取；需要严格一致时结合 `event_time_ms`/`now_ms` 与事件判断 |
| 收不到 `mcdr.plugin_loaded`/`mcdr.plugin_unloaded`/`mcdr.mcdr_start` | `event.listen` 未声明/订阅过滤（`subscribe` 只订阅了别的事件）；`mcdr.mcdr_start` 只在 `run` 中派发（`cmd` 不派发）；自动禁用时观察者自身也可能被禁用 | 补 `event.listen` 或订阅 `mcdr.*`/`*`；`run` 中验证；看 `plugin info` 的 `已分发事件` 与失败记录 |
| `store_*` 返回 `-4`/`-5` | 未配置 data 目录（嵌入宿主未 `with_data_dir`）；存储文件损坏/IO 失败（`-4`）；键 >256 或总量 >1 MiB（`-5`）；未声明 `storage.read`/`storage.write`（`-3` + `permission` 违规） | 检查 `data/<id>/store.json` 与权限；清理不再需要的键；`run`/`cmd` 默认已注入 `<node>/data` |
| 自定义事件没送达/打印 | 未注册就 `emit_event`（`event` 失败）；事件名内置/保留前缀/非法；未声明 `event.listen`；`cmd` 不派发；订阅过滤（`subscribe` 只订了别的事件）；单轮超过 64 条 | 先 `register_event`；用 `mydomain:event` 形式；`run` 中验证；看 `plugin info` 的失败记录与 `[event]` 输出 |
| `file_*` 返回 `-2`/`-4`/`-5` | 路径含 `..`/绝对路径/空段/非法字符/超过 8 段；删除的是目录；内容 >1 MiB（读超限也 `-4`）；文件数 >512 或总量 >8 MiB（`-5`）；未声明 `files.read`/`files.write`（`-3`）；未配置 data 目录（`-4`） | 用 `notes/a.txt` 这类相对路径；删目录前先删其中文件（无递归删除）；检查权限与 `data/<id>/files/` 配额；`run`/`cmd` 默认已注入 `<node>/data` |
| `player_info` 的 UUID 为 null / online 不对 | `usercache.json` 不在服务端工作目录或未含该玩家（最多 1s 刷新）；`cmd` 为默认快照；玩家加入/离开需由 `handler: vanilla` 日志解析（假服务端需打印 `Alice joined the game`）；名称大小写不影响匹配 | 检查 `<server_cwd>/usercache.json` 与 `handler: vanilla`；`run` 中等待一轮主循环/刷新；用 `online_players`/`server_status` 交叉验证 |
| 收不到 `atlas.permission_changed` | 权限生效内容未变化（相同 `permission.yml` 重复同步不触发）；初始加载不触发；`cmd` 不派发；订阅过滤；`permission_set` 刚应用需等下一轮主循环同步 | 在 `run` 中改权限（插件 `permission_set`/`!!atlas permission ...`）并等一轮；订阅 `atlas.*`/`*`；看 `[event] atlas.permission_changed` 与失败记录 |

### 11.3 测试建议

- SDK 纯逻辑：`cargo test -p atlas-plugin-sdk`（宿主机可跑，不依赖 wasm）。
- ABI/宿主编排：`cargo test -p atlas-plugin`（WAT 插件测试，含事件/命令/配置/权限/订阅/参数规格/trap/配额）；`cargo test -p atlas-core`（事件/命令/权限/控制循环）。
- 自己的插件：① 在 `run` 中手工验证；② 用 `atlas-cli --developer-mode plugin validate` 校验 manifest/包；③ 参考 `spike/rust-plugin` harness 做无服务端测试；④ 参考 `examples/minimal-node/walkthrough.py` 做端到端自动走查（`run` + 假服务端 + 断言）。
- 测试多插件交互时注意依赖顺序与 `reloadall` 行为。

---

## 12. 最佳实践

1. **最小权限**：只声明实际用到的 manifest 权限；不需要事件就别声明 `event.listen`。
2. **先订阅再依赖事件**：`mcdr.general_info` 每行触发一次；只关心玩家进出就订阅 `mcdr.player_*`，降低回调次数与失败/配额风险。
3. **`atlas_on_load` 只做轻量初始化**：注册命令、声明参数规格、订阅、读取/补齐配置；不要在加载阶段做重计算（受 fuel/epoch 限制）。
4. **事件回调快进快出**：事件高频（`general_info` 可能每秒数百行）；只做必要处理与日志；重逻辑留给命令或后续版本。
5. **用配置保存跨重载状态**：`static` 在 trap 实例重建/重载后丢失；配置写入即持久化。
6. **命令回调保持幂等/防御性**：参数已由宿主按规格验数量，但内容仍需自行校验（候选不强制）；错误用 `log_warn` + 回复说明。
7. **不要把大对象一次拷进内存**：大载荷用 `handle_len`/`handle_read` 分块；事件优先用 `event_field` 只取所需字段。
8. **不要 panic 作为控制流**：`panic!` 在 wasm 上是 trap，会记为事件失败并累计（3 次自动禁用）；用 `Result`/日志/回复处理错误。
9. **日志简洁**：插件日志会进控制台、本地运行日志，并随 `log.entry@v1`（P1）上报模块；避免在 `general_info` 上逐行打印海量日志（受 `log_report` 队列/限速影响，可能触发丢弃计数）。
10. **命令触发词**：给插件选有辨识度的前缀（避免与服务器/其它插件常用命令冲突）；`!!atlas*`、`!!help`、旧根 `!!MCDR*` 不可用；`!!` 前缀下的其它内置顶层名（`status` 等）虽可注册但易与用户预期混淆，建议用 `!!<plugin>` 或 `@` 类前缀；用 `set_command_args` 声明用法与候选。
11. **版本与依赖**：修改 ABI 使用方式时提升插件 `version`；依赖约束用 `^` 锁定兼容范围；不要依赖未派发事件/未实现 host API。

---

## 13. 当前限制（与实现一致）

- **ABI 为原型 v1**：函数签名/错误码/字段可能随原生插件 API 演进调整；以宿主代码与本文档同步更新为准。
- **无 WASI / 任意文件 / 任意网络 / 进程 / 环境变量**：插件是纯计算 + `"atlas"` host API；持久化用配置、KV、沙箱文件、受控沙箱外文件与失败日志；HTTP 仅允许列表内（`http://` 原生、`https://` 经系统 curl；异步仅 `http_request_async` + `atlas.http_response`）；无重定向/代理配置/流式/取消；时钟仅 `now_ms`（无单调/时区）。
- **自定义事件**：`register_event`/`emit_event`/`emit_event_cbor`（`event.listen`）→ `EventPayload::Text` 或 `EventPayload::Cbor`；事件名 1–64 `[A-Za-z0-9_.:-]`，不得为内置/`mcdr.`/`atlas.`，进程内最多 256 个；单回调 ≤32、单轮 ≤64；`cmd` 不派发；事件修改/全局取消已支持（P8）；跨服桥接事件 `atlas.bridge_message` 仍单独存在。
- **无通用异步/后台回调线程**：插件回调同步执行，长任务会消耗 fuel/epoch 配额；后台 HTTP 由 `http_request_async` 在宿主线程执行；定时任务支持一次性与周期（`schedule`/`schedule_every`/`cancel` + `atlas_on_timer`，由控制循环 `tick` 驱动；`cmd` 不轮询）。
- **玩家观察/文件通道**：插件可查询**快照**（`online_players` 名称数组、`server_status` 的 running/pid/人数、`player_info` 的名称/UUID/在线；玩家权限查询用 `permission_level(player)`；按需求文档（FR-EVT-07/架构 §7.1）不提供玩家处置）；`player.observe@1` 仍是模块协议而非插件 host API；有插件私有 KV（`store_*`，`data/<id>/store.json`）与**沙箱文件**（`file_*`，`data/<id>/files/`）；无沙箱外任意文件系统/HTTP API，无跨插件共享存储（跨服消息由节点经 `atlas.bridge_message` 转发给插件）。
- **配置**：标量接口只读标量；对象/数组通过 `config_get_json`/`config_set_json`（JSON 子集，≤64 KiB、≤32 层）与 `config_remove`；manifest `config:` 仍只允许标量/嵌套映射、不允许 `null`；无浮点专用 typed API（JSON 可表达）。
- **`server.write` / `permission_set` 为异步队列**：由控制循环在下一次 tick/命令处理时落盘/写入；`cmd` 中无服务端（`server_write` 失败提示）、`permission_set` 直接落盘；不提供事务/回滚。
- **命令系统**：内置根为 `!!atlas`，旧根 `!!MCDR` 已停用（默认无兼容开关）；`!!atlas ...` 只走内置树、永不 fallback 插件；插件命令自声明前缀（`prefix + name`，前缀 1–16 字节、非空、无空白/控制字符；名称 `[a-z][a-z0-9_]*`）；保留命名空间 `!!atlas*`、旧根 `!!MCDR`（不分大小写）、`!!help`；`!!` 前缀下其它内置顶层名不再保留；`!!help` 不按调用者权限过滤，并附带失败摘要（`插件命令注册/执行失败：N 条`/`最近命令失败：...`，完整详情看 `plugin info`）；`!!atlas` 根帮助不动态列插件命令；`atlas-cli cmd` 不加载插件（插件命令需 `run`）；参数按空白分隔、不支持引号/转义；候选仅建议不强制；CLI 无交互式 Tab 补全；`@`/`!!` 之外的未知前缀仅当已注册非字母数字前缀或触发词命中时才给未知命令提示（其余控制台输入转发服务端）。
- **事件缺口**：生命周期事件、自定义事件（`register_event`/`emit_event`）、权限变更事件（`atlas.permission_changed`）、事件修改与全局取消已支持；仍缺插件生命周期 gate 之外的事件结构扩展、更早优先级监听器的取消（当前插件转发 500，更早监听器不受影响）；阻塞型事件走 gate（`atlas_on_gate` 仅 `run` 组合 gate 裁决，不进入 `atlas_on_event`）；`info.player` 当前通常为空；非 `vanilla` handler 下不解析玩家进出/启动完成；`atlas.event_cancel` 仅阻止后续插件，不撤销已执行监听器/模块上报。
- **失败策略**：连续事件失败计数（默认 3）自动禁用；时间窗/退避默认关闭（`window_ms`/`backoff_ms`=0）；无自动恢复；命令/任务/裁决失败不自动禁用；失败记录持久化已支持（≤200 条，无时间戳/查询 API，`historical_failure_count` 区分历史）。
- **签名**：信任根/吊销列表支持本地文件或 URL 拉取缓存（TTL、失效回退）；`signed_at`/`expires_at` 校验与策略 `off/warn/enforce` 生效；仍无证书链、独立时间戳服务、独立签名密钥库与轮换；默认策略 `warn` 待定稿；`.atlas` 包格式/签名字段为原型。
- **Python 插件**：不支持（`atlas-python-compat` 骨架）。
- **磁盘配额与清理（FR-CAP-03）**：单插件数据目录 `data/<id>/` 受 `config.yml` 的 `plugin_data_quota_mb`（默认 16）限制，`file_write`/`store_set_json` 超限返回 `-5`；不自动删除插件数据（孤目录需显式 `atlas-cli storage prune --data-orphans`）；`.atlas/cache/` 受 `cache_quota_mb`/`cache_max_age_seconds` 清理（先年龄、后 mtime 最旧优先）；`atlas-cli storage stats` 可查看占用与配额；`repo/` 预留仓库元数据缓存并纳入同一配额。
- **平台**：Windows 上完整验证；Linux/macOS 代码路径存在但未实测。
- **健康/就绪探针（FR-OPS-07）**：`run` 可选启用独立回环端口 `GET /healthz`（存活）与 `/readyz`（就绪，含服务端/插件状态）；默认关闭；无鉴权、无写操作。
- **链路追踪（FR-OPS-08）**：模块下发 `event.bridge@v1` 可带 `trace_id`；节点在 `logs/MCDR.log`（`[bridge] ... (trace_id=...)`）与审计 `trace_id` 中记录同一 ID；本地插件收到的 `atlas.bridge_message` 事件载荷仍为消息文本（暂不含 trace）。
- **受限目录文件接口（FR-XS-12 M1 / FR-XS-25，P37）**：模块侧 `file.read@v1`/`file.write@v1`/`file.upload@v1` 与插件 `atlas.file_*` 是两套独立通道：前者由节点侧 `file_interface.allowed_roots` 白名单与敏感分级约束、记 `remote.file.*` 审计并受 `remote_limits` 限流；插件文件 API 仍按插件权限（`files.read`/`files.write`/`files.external`）+ `file_allowed_roots` + 数据配额。原生插件回调不直接访问文件接口。
- **Configuration Hub（P38 Phase 1 + P39 Phase 2）**：`atlas-config` 核心、Minecraft 发现/内置 Schema、Watcher、Reload/Apply 与 `config.yml`/`permission.yml` 旧写路径收口已落地；插件 `permission_set` 现在经 Hub 写入（文件格式/消息/权限语义不变；产生 `.atlas/config-hub/history/atlas.permission/` 与 `config.apply` 审计，actor=`plugin:<id>`）。**仍待 Phase 3**：`config_hub_call`/`config_hub_cancel`/`config_hub_api_version`（API 1.1）、manifest 新权限（含 `config.watch`）与 `config_grants` 解析、插件私有配置 `plugin.<id>.config` 注册与**旧 9 个配置 API 委托 ConfigService**（当前仍为旧实现）、`atlas.config.*` 事件实际投递给插件（当前 host 侧按 `config.watch` 门控，但 manifest 尚不可声明 → 插件不会收到）。新权限名/Host API 设计见 `docs/CONFIG_HUB.md` 与 Phase 0 设计文档 §3.11/§3.13。
- **服务端目录（P35）**：Minecraft 服务端文件位于 `<workdir>/server/`（默认 `working_directory: server`）；插件配置/数据仍在根目录 `config/`、`data/`；`server/` 不是插件扫描目录，也不属于插件数据配额/清理范围。
- **自治模式（FR-XS-23 节点侧）**：模块不可达超阈值进入自治（日志+指标）；`autonomy.heartbeat_*` 配置心跳阈值；`perm.apply@v1` 写入失败延后补写（最新快照覆盖、撤销优先）；插件运行不受影响。
- **远程指令滥用防护（FR-XS-25）**：模块下行动作受 `remote_limits` 限流（来源维度；超限回 `node.result@v1` 失败 `NP.limit.*` 并写审计 `denied`）；文件接口请求（`file.read/write/upload@v1`，P37）复用同一限流器（读请求超限回 `query.answer` 失败），每条文件请求审计只记最终 `ok/error/denied`；插件 `atlas.file_*` 属沙箱权限/配额，不受该限流器管理。
- **节点自监控（FR-CAP-04）**：`self_monitor.*` 周期采样内存/句柄/磁盘/队列深度，超阈值写日志并上报 `node.resources@v1`（P2）；与插件无直接接口（插件可用 `atlas.sysinfo` 与自身配额/失败策略）。
- **开发者模式（P30/P31）**：`plugin pack/sign/validate`、`migrate scan` 与 `debug_http_*` 默认隐藏，需 `--developer-mode`/`ATLAS_DEVELOPER_MODE=1`/`config.yml developer_mode: true`；生产环境保持关闭。**只控制可用性**：不授予权限、不改变 `--as-player`、不降低 `signature_policy`/token/回环/审计等安全要求。
- **原生插件 API 版本化（FR-EVO-05）**：API 版本 `1.0`（`PLUGIN_API_MAJOR=1`/`PLUGIN_API_MINOR=0`；SDK `ATLAS_PLUGIN_API_VERSION`）；manifest `api_version: "1.0"`（缺失按 1.0）；兼容承诺：主版本 1 内只做向后兼容增量，宿主接受 minor ≤ 宿主 minor；主版本不同/minor 更高拒绝加载；`migrate scan` 报 high。弃用流程：`atlas.register_command`/`atlas.set_command_args` 自 1.0 弃用、计划 2.0 移除，仍可加载但记录 warn 弃用告警；新代码请用 `register_command_with_prefix`/`set_command_args_with_prefix`。
- **升级路径（FR-EVO-01）**：`atlas-cli upgrade check|plan|backup|rollback` 提供升级前自检（配置 schema/插件兼容性/协议版本）、可脚本化流程与失败回滚；不自动升级进程；发布新版本插件前可先用 `upgrade check` 与 `migrate scan` 验证兼容性。
- **审计日志（FR-SEC-01）**：节点在 `logs/audit.log` 记录控制台命令与模块下发远程动作（JSONL + SHA-256 哈希链；`atlas-cli audit verify|export|tail`）；插件权限违规/失败当前记入失败记录与指标，尚未写入审计。
- **指标导出（FR-OPS-06）**：`run` 可选启用 Prometheus `GET /metrics`（`metrics_enabled`/`metrics_bind`/`metrics_token`），包含插件回调耗时、trap/重建/失败计数；与日志上报独立；默认关闭。
- **迁移预检（FR-EVO-03）**：`atlas-cli --developer-mode migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]` 静态扫描插件目录（不加载插件/不启动服务端），报告未映射 host API、缺失依赖、旧 ABI、未签名与 Python 插件风险等级；发布前可作检查清单补充（不替代测试节点验证）。
- **剩余（按需求文档）：FR-EVT-06 Python async def 映射（事件层异步监听器已落地 P36；Python 运行时 FR-HOST-02/FR-PLG-12 未实现）；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作；FR-EVO-03 迁移预检；FR-XS-23 模块侧自治配合（节点侧自治模式已落地 P34；模块侧权限变更排队/跨服消息最终一致性不在本仓库）；`preference` 子命令与 Python 兼容；按需求文档（FR-EVT-07/架构 §7.1）不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。**

---

## 附录 A：最小 WAT 插件

不依赖 Rust/SDK 的最小插件（完整可运行版本见 `examples/minimal-node/plugins/demo/plugin.wat`，由 `atlas-cli` 仓库的 `wat2wasm` 示例生成 `.wasm`）。下面用**旧 ABI** `register_command`（5 参数，默认前缀 `!!`）：`name="hi"` → 完整触发词 `!!hi`；自定义前缀请改用 `register_command_with_prefix`（见 §6.2 与 `crates/atlas-plugin/tests/fixtures/prefix_commands.wat`）：

```wat
(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "register_command" (func $register_command (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "hi")       ;; 命令名（2 字节；旧 ABI 默认前缀 !! → 触发词 !!hi）
  (data (i32.const 8) "say hi")   ;; 描述（6 字节）
  (data (i32.const 32) "loaded")  ;; 日志（6 字节）

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 8
    i32.const 6
    i32.const 0
    call $register_command
    drop
    i32.const 0
    i32.const 32
    i32.const 6
    call $log
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 0))
```

要点：`memory` 必须导出（宿主通过它写/读数据）；所有字符串长度按 UTF-8 字节数；`(func (export "atlas_on_*") ...)` 签名需与 §5.1 一致；`atlas_on_event`/`atlas_on_command` 至少一个。旧 ABI 注册的 `hi` 触发词是 `!!hi`（不是 `!!atlas hi`）；`atlas_on_command` 的 name 句柄是完整触发词。

---

## 附录 B：返回码/错误码速查

| 返回码 | 常见含义（按 API） |
|-|-|
| `0` | 成功（`register_command*`/`set_command_args*`/`reply`/`config_set*`/`subscribe`/`log` 等）；`register_command*` 返回 `0` 仅表示入队（保留命名空间/重名/权限在宿主 drain 拒绝并记 `stage="command"`）；`config_get_bool` 的 `0` 表示 `false`、`1` 表示 `true` |
| `-1` | 缺失/不适用：`handle_len` 无效句柄；`config_get*` 键不存在或非标量；`event_field` 字段缺失/不在事件回调；`permission_level` 参数非法（`config_set*` 不使用 `-1`） |
| `-2` | 参数/类型/规格非法：`handle_read` 越界；`config_*` 参数或类型不符；`set_command_args*` 规格非法/前缀或名称空或超长（新 ABI 前缀 ≤16 字节、名称 ≤32）；`event_field` 参数非法；`subscribe` 模式非法；`permission_level` 权限不足（记 `permission` 违规） |
| `-3` | 权限不足：`config_get*`/`config_set*`（缺 `config.read`/`config.write`）、`subscribe`（缺 `event.listen`）、`permission_level` 尚无权限快照 |
| `-4` | 存储不可用/读写失败：`config_*`（配置文件读写/解析失败、未启用配置存储） |
| 非 0 回调返回 | `atlas_on_event`/`atlas_on_command` 的非 0 返回 → 记为对应阶段失败（trap 同） |
| `NP.<域>.<原因>` | 节点协议错误码（`node.error@v1`、`perm.*` 等）；插件失败相关：`NP.node.plugin_event_failed`/`plugin_command_failed`/`plugin_permission_denied`/`plugin_disabled`/`plugin_load_failed`/`plugin_reload_failed`/`plugin_enable_failed`/`plugin_unload_failed`/`plugin_invalid`/`plugin_dependency_error` |

> 返回值判断以裸 ABI 为准；SDK 把 `-1/-2/-3/-4` 折叠为 `None`/`false`。详细语义见 §6.1 与 `crates/atlas-plugin/src/wasm.rs` 顶部注释。

---

## 附录 C：相关文件索引

| 路径 | 内容 |
|-|-|
| `crates/atlas-plugin-sdk/src/lib.rs` | SDK 全部公开类型、函数、宏与 ABI 声明（写插件时最直接参考） |
| `crates/atlas-plugin/src/wasm.rs` | 宿主 WASM 执行器 + ABI 导入实现 + 配额/句柄/错误码（ABI 权威定义） |
| `crates/atlas-plugin/src/host.rs` | manifest 权限校验、命令注册/参数规格、失败策略、订阅过滤、`plugin info` 文本 |
| `crates/atlas-plugin/src/manifest.rs` | manifest 字段/校验、版本与依赖约束 |
| `crates/atlas-plugin/src/command_args.rs` | 参数规格解析/校验/补全候选 |
| `crates/atlas-plugin/src/signature.rs` | 签名/信任根/吊销/策略（`plugin sign`/`validate` 后端） |
| `crates/atlas-plugin/src/lib.rs` | `.atlas` 打包/解包/校验入口 |
| `crates/atlas-core/src/event.rs` | 内置事件列表、载荷类型、事件总线 |
| `crates/atlas-core/src/permission.rs` | `permission.yml` 等级与 `PermissionResolver` |
| `crates/atlas-cli/src/main.rs` | `run`/`cmd` 与 `!!atlas plugin ...`、`atlas-cli --developer-mode plugin pack/sign/validate` |
| `crates/atlas-plugin/tests/fixtures/prefix_commands.wat` | 前缀插件命令夹具（`!!pb`/`!!here`/`@foo`/`@@bar` + 保留命名空间尝试）；被 `atlas-plugin` 与 `atlas-cli` 集成测试共用 |
| `crates/atlas-plugin/tests/fixtures/{p0_ops,gate_deny,event_cancel,event_observer}.wat` | P0 能力夹具：时钟/配置 JSON/server_write/permission_set/定时任务/动态补全、gate 拒绝、事件取消与观察者；被 `p0_features.rs` 与 `atlas-cli` 测试共用 |
| `crates/atlas-plugin/tests/p0_features.rs` | P0 ABI 集成测试（5 个）：时钟/JSON/定时/写入/动态补全、缺权限拒绝、事件取消、gate 裁决、失败持久化 |
| `crates/atlas-plugin/tests/fixtures/{p1_repeat,p1_info,event_logger,minimal_listener}.wat` | P1 夹具：周期任务/取消、运行时快照+事件时间、事件日志（生命周期/`mcdr_start`）、最小监听者；被 `p1_features.rs` 与 `atlas-cli` 测试共用 |
| `crates/atlas-plugin/tests/p1_features.rs` | P1 ABI 集成测试（3 个）：周期任务与取消、运行时快照+事件时间、生命周期事件 |
| `crates/atlas-plugin/tests/fixtures/p2_store.wat` | P2 KV 存储夹具（`!!show`/`!!del`；on_load 缺失补齐；CRUD/删除/持久化） |
| `crates/atlas-plugin/tests/p2_features.rs` | P2 ABI 集成测试（2 个）：KV CRUD+持久化、缺权限拒绝 |
| `crates/atlas-plugin/tests/fixtures/{p3_events,p3_events_bad}.wat` | P3 自定义事件夹具（注册/派发；非法名/未注册/缺权限） |
| `crates/atlas-plugin/tests/p3_features.rs` | P3 ABI 集成测试（3 个）：注册/派发/送达、非法名与未注册、缺权限拒绝 |
| `crates/atlas-plugin/tests/fixtures/{p4_files,p4_files_bad}.wat` | P4 沙箱文件夹具（写读列删；非法路径/空路径/目录删除） |
| `crates/atlas-plugin/tests/p4_features.rs` | P4 ABI 集成测试（3 个）：写读列删+预置文件、路径校验、缺权限拒绝 |
| `crates/atlas-plugin/tests/fixtures/p5_player.wat` | P5 玩家信息夹具（`!!who` Alice / `!!ghost` Ghost；回复 `player_info` JSON） |
| `crates/atlas-plugin/tests/p5_features.rs` | P5 ABI 集成测试（1 个）：默认/注入快照的 UUID 与在线状态 |
| `crates/atlas-plugin/tests/fixtures/p6_permission.wat` | P6 权限夹具（on_load 调 `permission_set("Alice",2)` → 触发权限变更事件） |
| `crates/atlas-plugin/tests/p6_features.rs` | P6 权限变更事件测试（1 个）：变化载荷/观察者接收/重复不触发/默认等级变化 |
| `crates/atlas-plugin/tests/fixtures/{p8_modify,p8_payload,p8_cancel}.wat` | P8 夹具：Info 消息修改、载荷替换、全局取消（订阅 general_info） |
| `crates/atlas-plugin/tests/p8_features.rs` | P8 集成测试（3 个）：Info 消息修改、载荷替换、全局取消 |
| `crates/atlas-plugin/tests/p9_features.rs` | P9 HTTP 客户端测试（2 个）：本地 HTTP 响应/请求头、缺权限与允许列表拒绝 |
| `crates/atlas-plugin/tests/{p10_features,p11_features,p12_features,p13_features,p15_features}.rs` | P10–P15 集成测试：RPC、异步 HTTP、沙箱外文件、库插件热重载、CBOR 载荷 |
| `crates/atlas-plugin/tests/fixtures/{p15_cbor,p15_reader}.wat` | P15 夹具：CBOR 编解码+派发、CBOR 字段读取 |
| `crates/atlas-plugin/tests/fixtures/p16_sysinfo.wat` | P16 夹具：`!!sysinfo` 调用 `atlas.sysinfo` 回复 JSON |
| `crates/atlas-plugin/tests/p16_features.rs` | P16 集成测试（2 个）：系统信息 JSON 字段、缺权限拒绝 |
| `crates/atlas-plugin/tests/p17_features.rs` | P17 集成测试（3 个）：manifest 配额生效/往返、句柄与 fuel 超限记录、超上限与非法声明拒绝 |
| `crates/atlas-plugin/tests/fixtures/{p17_limits,p17_loop}.wat` | P17 夹具：命令插件、死循环事件插件 |
| `crates/atlas-plugin/tests/p19_features.rs` | P19 集成测试（1 个）：单插件数据目录配额（文件/KV 写入与删除释放） |
| `crates/atlas-plugin/tests/p28_features.rs` | P28 集成测试（2 个）：API 版本常量/manifest 往返/宿主兼容拒绝与接受；旧 ABI 弃用告警仍可加载 |
| `crates/atlas-cli/src/migrate.rs` + CLI e2e `migrate_scan_report_strict_and_output_file` | P20 迁移预检测试：WASM 导入表解析、Python API 识别与报告聚合；CLI 报告/`--strict`/`--output` |
| `examples/plugin-template/` | Rust SDK 最小插件模板（wasm32 构建；事件/命令/配置示例） |
| `crates/atlas-plugin/tests/fixtures/{p13_lib,p13_lib_v2,p13_client}.wat` | P13 库插件夹具（仅 RPC 的库、v2、调用方） |
| `examples/minimal-node/` | 最小可运行示例（WAT 插件 + 假服务端 + `walkthrough.py`；旧 ABI 插件命令为 `!!ping`/`!!adm`） |
| `spike/rust-plugin/` | Rust + SDK 示例插件与 harness（含 trap/重载/配置验证） |
| `docs/USAGE.md` §5 / §11 | 插件使用速查（安装、签名策略、生命周期表）/ 命令系统迁移说明 |
| `README.md` | 命名约定、当前状态、尚未实现项 |

---

## 附录 D：迁移说明（`!!MCDR` → `!!atlas` 与自声明前缀）

> 更名/改版不保留默认的 `!!MCDR` 兼容入口（未提供迁移开关；若后续实现将默认关闭并在变更说明注明）。完整用户侧迁移见 `docs/USAGE.md` §11。

### D.1 命令入口变化

| 场景 | 旧 | 新 |
|-|-|-|
| 内置命令根 | `!!MCDR <子命令>` | `!!atlas <子命令>`（旧 `!!MCDR`/`!!mcdr`/`!!MCDRfoo` 不再有效，按未知命令提示） |
| 模块下发的服务端控制/热重载 | `console.server@v1` → `!!MCDR server ...`；`console.reload@v1` → `!!MCDR reload ...` | → `!!atlas server ...` / `!!atlas reload ...`（仍只走内置树；`console.command@v1` 仍直接写服务端 stdin） |
| 旧 ABI 插件命令 | `!!MCDR <name>`（旧 `register_command(name, desc, level)`） | `!!<name>`（旧 ABI 默认前缀 `!!`；`hello` → `!!hello`、`ping` → `!!ping`） |
| 新 ABI / SDK 插件命令 | — | `prefix + name`（如 `!!pb`、`@foo`、`@@bar`）；`!!atlas` 下**不允许**注册/执行插件子命令（`!!atlas pb` 不会执行 `!!pb`） |
| `!!help` 插件行 | `!!MCDR <name>：<desc>（需要 <level>；插件 `<id>`）` | `<trigger> [usage]：<desc>（需要 <level> (<n>)；插件 `<id>`）`（不按调用者权限过滤；另附说明行；并附带失败摘要 `插件命令注册/执行失败：N 条`/`最近命令失败：...`） |
| `!!atlas plugin info <id>` 命令 | `命令：ping <player> ...` | `命令：!!ping <player> ...`（完整触发词 + 用法） |
| 补全 | `!!MCDR <name>` 前缀匹配 + 参数 | `!!`/`@`/`@@` 等前缀匹配完整触发词；`!!atlas ` 只补内置子命令；触发词后补参数 |
| 保留名 | 内置顶层名 10 个不可用 | 保留命名空间：`!!atlas*`、旧根 `!!MCDR`（不分大小写，`!!MCDR*`/`!!mcdr*`）、精确 `!!help`；`!!` 前缀下其它内置顶层名不再保留（`!!status` 等可为插件命令） |

### D.2 插件作者迁移步骤

1. **只想保持旧行为**：保留旧 ABI 注册调用（`register_command(name, desc, level)` / `set_command_args(name, spec)` 或 SDK 旧代码）时，触发词自动变为 `!!<name>`（不再挂 `!!atlas`）；把调用方/文档中的 `!!MCDR <name>` 改为 `!!<name>` 即可。`!!help` / `plugin info` 自动显示新触发词。
2. **要自定义前缀**（`@foo`、`@@bar`、`!!pb`、`!!here`…）：改用 `register_command_with_prefix(prefix, name, desc, level)` + `set_command_args_with_prefix(prefix, name, spec)`；SDK 为 `atlas::register_command(prefix, name, desc, level)` + `atlas::set_command_args(prefix, name, spec)`。完整触发词 = `prefix + name`；重名按完整触发词；`@foo` 与 `@@foo` 不冲突。
3. **回调签名不变**，但 `atlas_on_command` 的 `name` 句柄 / SDK `Command.name` 现在是**完整触发词**（`!!pb`、`@foo`、`@@bar`）；`args` 仍是触发词之后的原始参数文本。以 `command.name` 分支处理的插件需按新值适配（`hello` → `!!hello`）。
4. **保留命名空间**：不要把命令命名成 `!!atlas`/`!!atlasfoo`/`!!help`/`!!MCDR*`/`!!mcdr*`（会被拒并记 `stage="command"` 失败）；旧 `!!status`/`!!reload` 等现在可作为插件触发词，但建议用带插件辨识度的前缀。
5. **文档/调用方/测试**：把所有用户可见的 `!!MCDR` 改为 `!!atlas`（内置）或完整触发词（插件）；`atlas-cli cmd` 不加载插件，验证插件命令请用 `run`（或 SDK harness / 集成测试）；参考 `docs/USAGE.md` §11、`examples/minimal-node`（旧 ABI → `!!ping`/`!!adm`）、`spike/rust-plugin`（SDK → `!!hello`）、`crates/atlas-plugin/tests/fixtures/prefix_commands.wat`。
6. **历史文档**：`docs/atlas/`（需求/架构工作副本）与 `spike/rust-plugin/REPORT.md`（实验实录，已加历史说明）保留当时的 `!!MCDR` 字样；不属于当前命令入口。

### D.3 已知影响

- 旧脚本/文档里的 `!!MCDR ...` 需全部替换：内置 `!!MCDR status` → `!!atlas status`；旧 ABI 插件 `!!MCDR ping` → `!!ping`；新插件用其完整触发词。
- `atlas-cli cmd` 不自动加载插件：`!!pb` 在 `cmd` 中按未知命令提示；用 `run` 验证插件命令。
- `!!help` 不按调用者权限过滤（保留原行为，文档与测试已明确）；`!!atlas` 根帮助不动态列插件命令（仍用 `!!help`）。
- 非 admin 的 `!!atlas <任意>` 仍先命中根 admin 门（`权限不足：需要 admin (3) 权限`），不会 fallback 插件；admin/控制台才显示 `未知子命令或参数`。
