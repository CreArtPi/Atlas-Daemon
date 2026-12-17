# Atlas 插件模板（Rust + SDK）

最小可运行原生插件工程：事件订阅、带参数规格/候选的命令、配置默认值、日志与回复。

## 构建

```powershell
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
# 产物：target/wasm32-unknown-unknown/release/atlas_plugin_template.wasm
New-Item -ItemType Directory -Force plugins\template_demo | Out-Null
Copy-Item manifest.yml plugins\template_demo\manifest.yml
Copy-Item target\wasm32-unknown-unknown\release\atlas_plugin_template.wasm plugins\template_demo\plugin.wasm
```

Linux/macOS 同理（`cp`）。构建机需要 Rust 与 `wasm32-unknown-unknown` target。

## 运行

在节点目录（`atlas-cli init` 生成，或 `examples/minimal-node`）中放入 `plugins/template_demo/` 后：

```powershell
cargo run -p atlas-cli -- run --dir <节点目录>
```

控制台输入 `!!hello`、`!!hello Alice`；`!!atlas help` 查看命令与补全入口。

## 常用 API（详见 `docs/PLUGIN_DEV.md` §6/§8）

- 事件：`atlas_on_event!`、`subscribe`、`event_field("info.message")`、`event_set_info_message`、`event_cancel`
- 命令：`atlas_on_command!`、`register_command_with_prefix_args`、`CommandArgsSpec`、`command.reply`
- 配置/KV/文件：`config_get/set/get_json/set_json`、`store_*`、`file_*`、`file_*_external`
- 定时/异步/RPC/HTTP：`schedule`/`schedule_every`、`http_request(_async)`、`rpc_export`/`call_plugin`、`atlas_on_rpc!`
- 玩家：`player_info`、`permission_level`、`player_kick`/`player_ban`/`player_unban`
- 导出宏：`atlas_on_load!` / `atlas_on_unload!` / `atlas_on_event!` / `atlas_on_command!` / `atlas_on_timer!` / `atlas_on_complete!` / `atlas_on_gate!` / `atlas_on_rpc!`

## 打包/签名

参见 `docs/PLUGIN_DEV.md` §10（`atlas-cli plugin pack/sign`）；开发期可直接使用 `plugins/<id>/manifest.yml + plugin.wasm` 目录形态。
