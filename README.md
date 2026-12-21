# Atlas 节点宿主（Atlas-Daemon）

Atlas-Daemon 是 Atlas 的节点侧实现（设计文档中的 **MCDR-rust**）。它运行在一台主机上，托管一个 Minecraft Java 服务端实例，向 Atlas 管理模块提供该实例的控制台、事件、查询、日志和受控操作，并在节点本地提供配置、权限、原生插件与运维工具。

**本仓库不包含管理模块、Web 前端和主机级文件管理通道。** 它也不是一个带网页界面的独立管理面板；节点由本地 CLI 启动，接入管理模块后作为被管理端工作。项目当前处于 `0.1.x` 开发阶段，接口和协议仍可能调整。

```text
Atlas 管理模块 ◀══ Atlas Link / TCP ══  Atlas-Daemon 节点宿主  ── 启动/停止 ── Minecraft 服务端
（另行部署，节点主动外连）                 ├─ 原生 Wasm 插件            （stdin/stdout 控制台）
                                       └─ 可选本地观测 HTTP（默认关闭）
本地运维终端 ── atlas-cli / 控制台命令 ──┘
```

## 快速开始：接管一个服务端

前置条件：Rust 工具链、Java，以及自行准备的 Minecraft Java 服务端 JAR。Atlas 不下载服务端，也不代用户接受 EULA。

```bash
cargo build --release -p atlas-cli

# 初始化节点目录：生成 config.yml、permission.yml、server/、plugins/、config/、logs/ 等
target/release/atlas-cli init --dir my-node
```

将服务端 JAR、`eula.txt` 等文件放入 `my-node/server/`，然后编辑 `my-node/config.yml`：

```yaml
server_start_command: "java -Xmx2G -jar server.jar nogui"
working_directory: server
```

启动节点：

```bash
target/release/atlas-cli run --dir my-node
```

节点托管服务端进程：普通控制台输入转发给服务端；`!!atlas server stop` 优雅停止服务端，`!!atlas server stop_exit` 停止服务端并退出节点；按 Ctrl-C 也会走优雅退出流程。`atlas-cli cmd --dir my-node "!!atlas status"` 可在不运行节点的情况下执行一条内置或插件命令。

## 接入管理模块

使用兼容 **Atlas Link v1** 的管理模块，并让管理模块能够接受节点的出站连接：

```bash
target/release/atlas-cli run --dir my-node \
  --link <管理模块地址:端口> \
  --node-id <节点 ID> \
  --host-id <主机 ID>
```

首次接入时，节点向管理模块登记节点 ID 与 Ed25519 公钥，由管理模块管理员审批后建立会话。节点私钥首次使用时生成在节点的 `.atlas/keys/node.key`，请备份并保护该文件；管理模块不保管私钥。未配置 `--link` 时节点完全可本地运行，只是不上报管理数据、不接收模块下发操作。

## 访问方式

| 入口 | 前提 | 用途 |
| --- | --- | --- |
| 本地 CLI | 节点工作目录；部分开发工具需 `--developer-mode` | `init`、`run`、`cmd`，以及 `config`、`audit`、`storage`、`upgrade`、`migrate` 等本地工具 |
| 节点控制台 / 游戏内命令 | 节点运行中；玩家命令按权限等级执行 | `!!help`、`!!atlas …`、插件注册的命令；`!!atlas` 的最低权限为 `admin`，控制台视为 `owner` |
| Atlas 管理模块 | `run --link …` 且节点已审批 | 下发控制台/服务端动作、查询、玩家只读观察、事件桥接、权限下发、受限文件访问；接收节点状态、日志、错误和操作结果 |
| 本地观测 HTTP | 显式开启，见下表 | 本地调试、Prometheus 指标、存活/就绪探针，不提供写操作或 Web 界面 |

权限分为 `guest`、`user`、`helper`、`admin`、`owner` 五级，配置在节点目录的 `permission.yml`。控制台输入可带 `!!` 命令前缀；游戏内玩家命令从服务端日志中识别，并按玩家权限执行和回复。插件使用自行声明的前缀，例如 `!!pb` 或 `@foo`。

### 可选本地观测接口

以下接口**默认全部关闭**，地址为默认值；修改 `config.yml` 后重启节点生效。

| 接口 | 开启配置 | 默认地址与端点 | 访问要求 |
| --- | --- | --- | --- |
| 调试 HTTP | `debug_http_enabled: true`，同时开启开发者模式 | `http://127.0.0.1:18765`；`GET /health`、`/status`、`/plugins`、`/failures` | 仅回环；必须配置 `debug_http_token` 或 `debug_http_token_file`，使用 `Authorization: Bearer <token>` 或 `X-Atlas-Token: <token>` |
| Prometheus 指标 | `metrics_enabled: true` | `http://127.0.0.1:18766/metrics` | 回环默认可无令牌；绑定非回环地址时必须配置令牌。可用 `metrics_bind`、`metrics_token` 或 `metrics_token_file` 调整 |
| 健康探针 | `health_enabled: true` | `http://127.0.0.1:18767/healthz`、`/readyz` | 仅回环，无鉴权；存活返回 200，就绪返回 200 或 503。可用 `health_bind` 调整 |

这些是节点本地的运维接口；集群管理应通过节点协议和管理模块完成。

## 通讯协议

### Atlas Link v1：节点与 Atlas 管理模块

- **传输**：节点主动发起 TCP 长连接，消息采用带版本的长度前缀二进制帧，载荷为 CBOR。帧包含长度、版本、类型、标志；支持批量帧和分片/重组。当前协议主版本为 `1.0`，帧版本为 `1`。
- **接入与鉴权**：首次登记公钥后走 `Hello → Challenge → Signed → SessionOk` 的质询—签名握手；会话在有效期内可凭签名恢复，恢复被拒则重新完整握手。模块可按能力标识协商可用功能。
- **保活与恢复**：节点定期发送心跳，并据未收帧时间判定降级或离线；断线后指数退避重连。待发事件先落盘，断线或重启后继续投递。
- **投递语义**：至少一次投递；通过事件 ID 和幂等键去重。队列有优先级，关键事件不会因普通事件积压而被丢弃，并可触发降级或自治行为。
- **消息形态**：控制面消息采用带主版本的能力/事件类型，例如下行的 `console.command@v1`、`console.reload@v1`、`query.request@v1`、`player.observe@v1`、`event.bridge@v1`、`perm.apply@v1`，以及上行的 `node.status@v1`、`node.result@v1`、`node.error@v1`、`log.entry@v1`、`query.answer@v1`、`perm.written@v1`、`perm.applied@v1`。支持模块控制台/服务端命令、重载、查询、只读玩家观察、跨服消息、权限下发，以及在白名单范围内的文件读写/分片上传。
- **启动与停止裁决**：服务端启动前、优雅停止前和节点退出前可向管理模块请求裁决；模块不可达时按本地默认策略处理，启动流程不会无限等待。玩家踢出、封禁等游戏内处置不属于该协议的核心控制面。

管理模块与节点的总体职责边界见上层项目的《架构实现》；本仓库实现节点端及协议库，不随附可部署的管理模块。

### 其他本地链路

- **Minecraft 服务端**：由节点按 `server_start_command` 启动；通过进程 stdin 下发命令、从 stdout/stderr 读取日志并解析事件，不依赖服务端模组。
- **原生插件**：Wasm 插件运行在节点内，通过 `atlas.*` 宿主 API 访问事件、命令、配置、存储、文件、网络、定时任务、权限和节点服务；Rust 开发使用 `atlas-plugin-sdk`。
- **本地观测 HTTP**：纯 HTTP/1.1 的只读本地接口，不属于 Atlas Link，也不与管理模块竞争控制面。

## 功能实现状态

| 领域 | 状态 | 说明 |
| --- | --- | --- |
| 服务端生命周期与控制台 | 已实现 | 启动、停止、重启、强制终止、退出流程、信号处理、控制台/游戏内命令、权限分级、日志采集与上报 |
| Atlas Link 节点端 | 已实现（开发阶段） | 握手与会话恢复、心跳重连、持久化待发队列、权限/日志/状态上报、查询、控制台与服务端动作、事件桥接、玩家只读观察、受限文件接口、启动/停止裁决 |
| 原生 Wasm 插件 | 已实现 | 包与目录两种形式、依赖/加载顺序、生命周期与重载、签名与信任策略、事件订阅/修改/取消、命令与补全、配置/KV/沙箱文件、HTTP(S)、定时任务、插件间 RPC；带 Rust 插件 SDK 与示例 |
| 配置中心 | 已实现（节点本地） | 通过 CLI 管理节点与 Minecraft 配置：发现、schema 校验、读取/修改/差异、历史与备份回滚、外部修改监视、重载/应用；敏感值脱敏 |
| 可观测与运维 | 已实现 | 本地日志轮转；带哈希链的审计日志（查看、校验、导出）；Prometheus 指标；健康探针；需开发者模式的调试 HTTP；存储统计/清理、配置迁移预检、升级前检查与备份回滚 |
| Python 插件兼容 | 未实现 | 当前仅有独立模块骨架，不能加载或运行 Python 插件；现有扩展方式为原生 Wasm 插件 |
| 自动升级 | 未实现 | 升级需人工停止节点、替换可执行文件并重启；CLI 提供检查、计划和回滚辅助 |

需要说明的边界：节点运行的玩家观察接口只读，玩家处置应通过 Minecraft 命令或插件完成；配置中心当前以本地 CLI 使用为主，没有向管理模块公开一套通用的 REST 配置 API；管理模块通过独立主机通道执行的 SSH/SFTP、主机文件与系统运维不属于节点协议，也不在本仓库内。

## 插件开发

原生插件位于节点目录的 `plugins/` 下，可以是包含 `manifest.yml` 和入口 Wasm 的开发目录，也可以是打包后的单个 `.atlas` 文件。权限必须在清单中声明，未声明的能力调用会被拒绝。可从 [Rust 插件模板](examples/plugin-template/README.md) 开始：

```bash
atlas-cli --developer-mode plugin validate plugins/<id>
atlas-cli --developer-mode plugin pack plugins/<id> --output plugins/<id>.atlas
```

`sign` 可签发插件包，运行或校验时可使用 `--signature-policy off|warn|enforce` 与 `--trust <文件>` 控制信任策略。完整 API、权限清单与构建方法见[插件开发指南](docs/PLUGIN_DEV.md)。

## 文档与示例

- [最小可运行节点](examples/minimal-node/README.md)：假服务端与示例插件，可快速体验节点启动、链接和插件流程。
- [Rust 插件模板](examples/plugin-template/README.md)：从零构建一个原生 Wasm 插件。
- [功能使用指南](docs/FEATURE_GUIDE.md)：各功能的用法、配置项和操作示例。
- [使用指南](docs/USAGE.md)：从初始化到插件、链接、排障的逐步说明。
- [插件开发指南](docs/PLUGIN_DEV.md)：插件清单、宿主 API、SDK 与签名格式。
- [Configuration Hub](docs/CONFIG_HUB.md)：本地配置中心的设计与使用说明。

许可证：[Apache License 2.0](LICENSE)。
