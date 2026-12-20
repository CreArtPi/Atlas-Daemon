# Atlas 功能使用指南（当前全部可用功能）

> 适用范围：本仓库当前 `main`（2026-12-20，P0–P39 批次，`cargo test --workspace` **493 通过**，`walkthrough.py` 输出 `WALKTHROUGH OK`）。
> 本文是**按使用场景组织的总览手册**：从安装到日常运维、插件、链路接入、可观测与升级回滚。
> 逐项细节与完整 ABI/字段表仍以 [`USAGE.md`](USAGE.md) 与 [`PLUGIN_DEV.md`](PLUGIN_DEV.md) 为准；需求与验收见 [`atlas/Atlas-MCDR-rust.md`](atlas/Atlas-MCDR-rust.md)。

## 目录

1. [5 分钟上手](#1-5-分钟上手)
2. [工作目录与文件布局](#2-工作目录与文件布局)
3. [命令行参考](#3-命令行参考)
4. [配置参考](#4-配置参考)
5. [权限系统](#5-权限系统)
6. [控制台与游戏内命令](#6-控制台与游戏内命令)
7. [事件与裁决](#7-事件与裁决)
8. [原生插件：使用与开发](#8-原生插件使用与开发)
9. [接入管理模块（`--link`）](#9-接入管理模块--link)
10. [可观测性：日志、审计、指标、调试口、健康探针](#10-可观测性日志审计指标调试口健康探针)
11. [运维工具：存储清理、迁移预检、升级与回滚](#11-运维工具存储清理迁移预检升级与回滚)
12. [安全基线建议](#12-安全基线建议)
13. [故障排查](#13-故障排查)
14. [当前限制与未实现](#14-当前限制与未实现)
15. [验证与文档索引](#15-验证与文档索引)

---

## 1. 5 分钟上手

### 1.1 构建

```powershell
cargo build --workspace --offline
cargo test --workspace --offline     # 当前 493 通过
python examples\minimal-node\walkthrough.py   # 应输出 WALKTHROUGH OK
```

可执行文件：`target\debug\atlas-cli.exe`（下称 `atlas-cli`）。

### 1.2 初始化工作目录

```powershell
atlas-cli init --dir D:\mc-atlas
```

生成（不覆盖已有文件）：`config.yml`、`permission.yml`、`plugins/`、`config/`、`data/`、`logs/`、`.atlas/node.yml`、`.atlas/keys/`、`.atlas/state/`、`.atlas/cache/` 与 **`server/`**（Minecraft 服务端工作目录）。

- `server/` 只创建目录：**不下载/不安装/不解压 Minecraft 服务端，不修改 `eula.txt`**；重复 `init` 不覆盖 `config.yml`/`permission.yml` 与 `server/` 内任何文件；若 `server` 已存在但不是目录，`init` 明确报错且不做部分初始化（不覆盖）。
- `init` 输出新增 `server: <workdir>/server` 一行；新建 `server/` 在 Unix 下尽量 0755。

### 1.3 配置服务端启动命令

把 Minecraft 服务端文件（`server.jar`、`eula.txt`、`world/` 等）放入 `D:\mc-atlas\server\`，再编辑 `D:\mc-atlas\config.yml`：

```yaml
schema_version: 1
handler: vanilla
server_start_command: "java -Xmx2G -jar server.jar nogui"
server_stop_command: stop
working_directory: server      # 新 init 默认值：相对 <workdir> → <workdir>/server
plugin_directories:
  - plugins
```

- 启动命令在 `working_directory`（默认 `<workdir>/server/`）下执行：直接写 `server.jar`，**不要写 `server/server.jar`**。
- 新 `init` 生成的 `config.yml` 已含 `working_directory: server` 与示例启动命令（注释形式；`server_start_command` 实际值仍留空，需你填写后才启动服务端，不会自动启动/下载）。

### 1.4 启动节点

```powershell
atlas-cli run --dir D:\mc-atlas
```

- 启动后自动加载 `plugins/` 下全部启用插件，启动服务端；控制台输入 `!!atlas status`、`!!help` 等可查看状态与帮助。
- 停止：控制台输入 `!!atlas server stop_exit`，或 `Ctrl-C`（优雅退出：`mcdr.server_stop` → `mcdr.mcdr_stop`）。
- 退出码：`0` 正常，启动被裁决拒绝/插件错误等按具体路径返回非 0。

### 1.5 不启动服务端，只执行一条命令

```powershell
atlas-cli cmd --dir D:\mc-atlas "!!atlas status"
atlas-cli cmd --dir D:\mc-atlas --as-player Steve "!!atlas permission query"
```

`cmd` 会加载配置、权限与临时插件宿主执行一条命令后退出；`server` 子命令需要在 `run` 的控制循环中执行。

### 1.6 一条最小可用链路

```powershell
atlas-cli init --dir D:\mc-atlas
# 编辑 config.yml 的 server_start_command
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\demo --policy warn
atlas-cli run --dir D:\mc-atlas
# 控制台/游戏内：!!help、!!atlas status、!!atlas plugin list
```

---

## 2. 工作目录与文件布局

```text
<workdir>/                  # Atlas 节点根目录（config.yml 所在）
├─ config.yml               # 节点/服务端配置（MCDR 兼容键名；schema_version；默认 working_directory: server）
├─ permission.yml           # 权限文件（MCDR 兼容；default_level + 五等级列表）
├─ plugins/                 # 原生插件：*.atlas 包 / 含 manifest.yml 的开发目录 / *.disabled
├─ config/<plugin_id>/      # 插件配置（config.yml；由宿主原子写入）
├─ data/<plugin_id>/        # 插件私有数据：store.json（KV）+ files/（沙箱文件）
├─ logs/
│  ├─ MCDR.log              # 节点本地运行日志（按 UTC 日期；MCDR-<日期>[-N].log 轮转）
│  ├─ audit.log             # 审计日志（JSONL + 哈希链；audit-<首ts>-<末ts>.log 轮转）
│  └─ audit.anchor          # 审计锚点（保留期清理后链校验用）
├─ .atlas/
│  ├─ node.yml              # 节点侧配置（schema_version、node_logs.*）
│  ├─ keys/node.key         # Ed25519 节点私钥（--link 首次生成；请备份）
│  ├─ state/                # outbox.cbor 等持久状态
│  └─ cache/                # 信任根/吊销拉取缓存等（可清理重建）
└─ server/                  # Minecraft 服务端工作目录（用户自行放入服务端文件；init 仅创建目录）
   ├─ server.jar            # 用户自行放置（Atlas 不下载/不安装/不解压）
   ├─ eula.txt              # 用户自行准备（Atlas 不修改）
   ├─ world/
   └─ ...
```

说明：

- **Atlas 节点软件/配置在根目录，Minecraft 服务端在 `server/`**：`atlas-cli` 可执行文件可在根目录或 PATH；`config.yml`、`permission.yml`、`plugins/`、`config/`、`data/`、`logs/`、`.atlas/` 均保持根目录原位（不随服务端移入 `server/`）。
- 服务端启动命令在 `working_directory` 指定的目录下执行：新 `init` 默认 `server` → `<workdir>/server/`；因此命令直接写 `java -Xmx2G -jar server.jar nogui`，**不要写 `server/server.jar`**。
- 旧配置兼容：`working_directory` 留空 `""` 或缺失该键时保持旧行为（继承节点进程当前目录），不自动迁移到 `server/`；`!!atlas reload config` 也不会把缺失键补成 `server`。
- `init` 幂等且非破坏：已存在的 `config.yml`、`permission.yml`、`server/` 内文件（`server.jar`、`eula.txt`、`world/` 等）不会被覆盖/删除；`server` 存在但不是目录时明确报错、不覆盖、不做部分初始化。
- `server/` 不加入插件扫描目录（`plugin_directories` 仍默认 `plugins`），不作为插件数据目录；`storage prune --data-orphans` 只处理 `data/` 下孤目录，不会删除/误判 `server/`；升级备份/清理清单也不包含 `server/`（用户数据）。
- `logs/` 下三类日志：节点运行日志、审计日志、跨服追踪（当前跨服消息以 `[bridge] ...` 写入运行日志）；`.atlas/cache/` 可按配额/年龄清理。
- 首次运行会补齐缺失默认值；配置 schema 版本见 §4.5。

---

## 3. 命令行参考

| 命令 | 用途 |
|-|-|
| `atlas-cli --version` | 显示版本 |
| `atlas-cli init [--dir PATH]` | 初始化工作目录（不覆盖已有文件） |
| `atlas-cli run [--dir PATH] [--link ADDR] [--node-id ID] [--host-id ID]` | 长驻运行节点（含被托管服务端、控制循环、插件、日志） |
| `atlas-cli cmd [--dir PATH] [--as-player NAME] <command...>` | 加载节点并执行一条命令后退出 |
| `atlas-cli --developer-mode plugin pack <source-dir> [--output FILE]` | **[开发]** 把插件开发目录打包为 `.atlas`（`ATLASP01`）；需开发者模式 |
| `atlas-cli --developer-mode plugin sign <source-dir\|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]` | **[开发]** 对插件包/目录签名（`ATLASP02`，Ed25519）；需开发者模式 |
| `atlas-cli --developer-mode plugin validate <path>... [--trust FILE] [--policy off\|warn\|enforce]` | **[开发]** 校验插件包/目录（结构、签名、信任根）；需开发者模式 |
| `atlas-cli storage stats [--dir PATH]` | 查看各插件数据占用、配额与缓存占用 |
| `atlas-cli storage prune [--dir PATH] [--data-orphans]` | 清理缓存；`--data-orphans` 删除无对应插件的数据目录 |
| `atlas-cli --developer-mode migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]` | **[开发]** 迁移预检：静态扫描插件（不加载、不启动服务端）；`precheck` 为别名；需开发者模式 |
| `atlas-cli migrate config [--dir PATH] [--dry-run]` | 检查/应用配置 schema 迁移（默认应用并备份；`--dry-run` 只报告） |
| `atlas-cli audit tail [--dir PATH] [--n N]` | 查看最近 N 条审计摘要（默认 20） |
| `atlas-cli audit verify [--dir PATH]` | 校验审计哈希链（通过退出 0；失败退出 1） |
| `atlas-cli audit export [--dir PATH] [--format jsonl\|csv] [--output FILE] [--since UNIX] [--until UNIX]` | 导出审计（默认 JSONL 到 stdout；CSV 含表头） |
| `atlas-cli upgrade check [--dir PATH] [--target-protocol MAJOR.MINOR] [--strict]` | 升级前自检（配置 schema/插件兼容性/协议版本/布局） |
| `atlas-cli upgrade plan [--dir PATH]` | 打印脚本化升级步骤、回滚步骤与迁移期清理清单 |
| `atlas-cli upgrade backup [--dir PATH] --output DIR [--with-plugins]` | 备份配置（可选 `plugins/`）与 `backup.json` |
| `atlas-cli upgrade rollback [--dir PATH] --backup DIR [--with-plugins]` | 按备份恢复配置（可选恢复 `plugins/`） |

**开发者模式（P30/P31）**：`[开发]` 标记的命令（`plugin pack/sign/validate`、`migrate scan`）与 `debug_http_*` 调试口默认隐藏/禁用；启用方式：`config.yml` 的 `developer_mode: true`、全局参数 `--developer-mode` 或环境变量 `ATLAS_DEVELOPER_MODE=1`。运维/安全命令（`init/run/cmd`、`storage`、`migrate config`、`audit`、`upgrade`、`metrics`、`health`）不受影响。**边界**：开发者模式只控制开发工具/调试口是否可用，**不授予任何权限、不降低安全等级**——`!!atlas` 仍需 `admin`、玩家不能自提权、`signature_policy: enforce` 照常拒绝未签名插件、调试口仍需 token 且仅回环。

通用签名相关参数（`run`/`cmd`/`plugin validate`）：`--signature-policy off|warn|enforce`、`--trust FILE`、`--revocation FILE`、`--trust-cache-ttl SECONDS`；CLI 参数优先于 `config.yml`。

### 3.1 常用示例（开发专用命令带 `--developer-mode`）

```powershell
# 初始化 + 校验插件 + 运行
atlas-cli init --dir D:\mc-atlas
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\demo --policy warn
atlas-cli run --dir D:\mc-atlas --link 127.0.0.1:7000 --node-id node-1 --host-id host-a

# 打包、签名、强制校验策略运行
atlas-cli --developer-mode plugin pack D:\mc-atlas\plugins\demo --output D:\mc-atlas\plugins\demo.atlas
atlas-cli --developer-mode plugin sign D:\mc-atlas\plugins\demo.atlas --key D:\mc-atlas\.atlas\keys\node.key --output D:\mc-atlas\plugins\demo.signed.atlas
atlas-cli run --dir D:\mc-atlas --signature-policy enforce --trust D:\mc-atlas\trust.txt

# 只跑一条命令
atlas-cli cmd --dir D:\mc-atlas "!!atlas plugin reloadall"
atlas-cli cmd --dir D:\mc-atlas --as-player Steve "!!atlas permission query"

# 审计与升级
atlas-cli audit verify --dir D:\mc-atlas
atlas-cli audit export --dir D:\mc-atlas --format csv --output D:\mc-atlas\audit.csv
atlas-cli upgrade check --dir D:\mc-atlas --strict
atlas-cli upgrade backup --dir D:\mc-atlas --output D:\backups\before-upgrade --with-plugins
```

退出码约定：`init`/`cmd`/`run` 按执行结果返回；`migrate scan --strict` 存在 high → 1；`migrate config` 失败/未来版本 → 1；`audit verify` 失败 → 1；`upgrade check` 存在 block（`--strict` 下含 warn）→ 1；未知子命令/参数错误 → 2。

---

## 4. 配置参考

### 4.1 `config.yml`（按用途分组）

基础与路径：

| 键 | 默认 | 说明 |
|-|-|-|
| `schema_version` | `1` | 配置 schema 版本（缺失=0 旧配置，加载时自动迁移并备份，见 §4.5） |
| `handler` | `vanilla` | 日志解析处理器；当前仅 `vanilla` |
| `server_start_command` | `""` | 服务端启动命令（必填才能启动）；在 `working_directory` 下执行（默认 `server/`）；示例 `java -Xmx2G -jar server.jar nogui`，不要写 `server/server.jar` |
| `server_stop_command` | `stop` | 优雅停止命令（写入服务端 stdin） |
| `working_directory` | 新 `init` 为 `server`（旧配置缺省 `""`） | 服务端工作目录：相对路径基于 `<workdir>`（`server` → `<workdir>/server`），绝对路径按绝对；**旧配置空/缺失 = 继承进程 cwd（兼容，不自动迁移）** |
| `plugin_directories` | `["plugins"]` | 插件扫描目录（改动需重启） |
| `watchdog_threshold` | `10` | 占位键（未使用） |

日志上报（`log_report.*`，链路 `log.entry@v1`）：

| 键 | 默认 | 说明 |
|-|-|-|
| `log_report.enabled` | `true` | 是否上报节点日志（并决定 Hello 上报 `log.report@1`） |
| `log_report.max_line_bytes` | `8192` | 单条 `raw_line` 字节上限（UTF-8 边界截断，64–1048576） |
| `log_report.max_queue` | `1000` | 待上报队列容量（满丢最旧并计数） |
| `log_report.rate_per_second` | `200` | 每秒上报上限（令牌桶，1s 突发） |
| `log_report.privacy_filter` | `false` | `true` 时不上报玩家聊天行（仅上报链路） |
| `log_report.batch_size` | `16` | 单批最多条数（1–64；同轮合并批次帧） |

安全、配额与清理：

| 键 | 默认 | 说明 |
|-|-|-|
| `signature_policy` | `warn` | 插件签名策略：`off`/`warn`/`enforce`；CLI 优先 |
| `trust_file` | 空 | 信任根文件或 `http(s)://` URL；CLI `--trust` 优先 |
| `revocation_file` | 空 | 吊销列表文件或 URL（与信任根合并，吊销优先）；CLI `--revocation` 优先 |
| `trust_cache_ttl_seconds` | `3600` | URL 信任/吊销缓存 TTL（0=每次拉取） |
| `http_allowed_hosts` | 空（全部拒绝） | 插件 HTTP 允许主机（逗号分隔；`host`/`host:port`/`*`；支持 http/https） |
| `file_allowed_roots` | 空（全部拒绝） | 插件沙箱外文件允许根目录（逗号分隔绝对路径） |
| `plugin_data_quota_mb` | `16` | 单插件 `data/<id>/` 总配额（0=禁用；超限返回 `-5`） |
| `cache_quota_mb` | `32` | `.atlas/cache/` 总配额（0=禁用） |
| `cache_max_age_seconds` | `604800` | 缓存最大年龄（秒；0=不按年龄） |
| `cache_cleanup_on_start` | `true` | `run`/`cmd` 启动时清理缓存 |

可观测、审计与配置版本：

| 键 | 默认 | 说明 |
|-|-|-|
| `developer_mode` | `false` | 开发者模式（P30）：启用调试口与插件开发/迁移预检工具；`--developer-mode`/`ATLAS_DEVELOPER_MODE=1` 可覆盖 |
| `debug_http_enabled` | `false` | 节点调试口（FR-XS-14）；**需开发者模式**（P30） |
| `debug_http_bind` | `127.0.0.1:18765` | 调试口绑定；**仅回环** |
| `debug_http_token` / `debug_http_token_file` | 空 | 调试口 Bearer token（启用必填；优先用文件） |
| `metrics_enabled` | `false` | Prometheus 指标导出（FR-OPS-06） |
| `metrics_bind` | `127.0.0.1:18766` | 指标绑定；非回环**必须**配 token |
| `metrics_token` / `metrics_token_file` | 空 | 指标端点 token |
| `health_enabled` | `false` | 健康/就绪探针（FR-OPS-07） |
| `health_bind` | `127.0.0.1:18767` | 探针绑定；**仅回环**；独立端口 |
| `audit_retention_days` | `30` | 审计保留期（天；0=不清理；启动清理过期片段并写锚点） |
| `audit_max_file_bytes` | `8388608` | 审计活动文件上限（字节；0=不轮转；写前轮转） |
| `self_monitor.enabled` | `true` | 节点自监控（FR-CAP-04）：周期采样内存/句柄/磁盘/队列深度，超阈值写日志并上报 `node.resources@v1`（P2） |
| `self_monitor.interval_seconds` | `10` | 自监控采样间隔（秒；最小 1；首次采样在一个间隔后） |
| `self_monitor.memory_mb` | `512` | 进程 RSS 阈值（MiB；`memory_rss_bytes`；0=关闭） |
| `self_monitor.handles` | `4096` | 句柄/文件描述符数阈值（`handle_count`；0=关闭） |
| `self_monitor.disk_mb` | `2048` | 节点自有目录（`logs/`+`data/`+`.atlas/`）阈值（MiB；`disk_used_bytes`；0=关闭） |
| `self_monitor.queue_depth` | `800` | 队列深度阈值（`log_report_queue_depth`/`link_outbox_depth` 各自比较；0=关闭） |
| `remote_limits.enabled` | `true` | 远程指令滥用防护（FR-XS-25）：按来源限速与并发上限；`false` 关闭全部 |
| `remote_limits.rate_per_second` | `20` | 每来源每秒令牌数（0=关闭速率限制） |
| `remote_limits.burst` | `40` | 每来源令牌桶容量（0=关闭速率限制） |
| `remote_limits.max_concurrent` | `32` | 每来源并发上限（当前动作 + 排队待执行；0=关闭） |
| `file_interface.enabled` | `true` | 受限目录文件接口（FR-XS-12 M1 / FR-XS-25）：启用且白名单非空才上报 `file.*@1` 能力；`false` 关闭 |
| `file_interface.allowed_roots` | `[]` | 节点侧白名单根目录（绝对路径或相对 `<workdir>`；规范化后匹配；空=全部拒绝） |
| `file_interface.max_read_bytes` / `max_write_bytes` | `524288` / `524288` | 单次读取/写入上限（字节；夹取 1–512 KiB） |
| `file_interface.chunk_size` | `262144` | 分片大小上限（字节；夹取 1–512 KiB） |
| `file_interface.max_upload_bytes` | `67108864` | 分片上传总大小上限（字节） |
| `file_interface.max_concurrent` | `2` | 活跃上传会话上限（0=不限） |
| `file_interface.upload_idle_timeout_seconds` | `600` | 上传会话空闲超时（秒） |
| `config_hub.max_file_bytes` / `max_depth` | `2097152` / `32` | Configuration Hub（P38 Phase 1）：单文件大小/值嵌套深度上限 |
| `config_hub.discovery.extra_roots` / `max_files` / `max_depth` | `[]` / `300` / `6` | Configuration Hub（P39 Phase 2）：额外发现根（须在 workdir 内）/发现总数/目录深度上限 |
| `config_hub.watch.enabled` / `interval_seconds` | `true` / `2` | Configuration Hub（P39）：`run` 主循环 watcher 开关/轮询间隔（0=禁用；运行中修改需重启节点） |
| `config_hub.reload.auto_restart` / `auto_reload` | `false` | 预留（P39 不自动重启/重载；显式 `apply`/`!!atlas server restart`/远程/插件触发） |
| `config_hub.history_keep` / `backup_keep` | `200` / `20` | 每配置历史记录/revision 快照保留条数 |
| `config_hub.require_backup` | `true` | 快照失败是否阻止提交 |
| `config_hub.unvalidated_write` | `false` | 无 Schema 配置是否允许基础写入（默认只读） |
| `config_hub.max_lock_wait_ms` / `audit_dry_run` | `2000` / `true` | 写锁等待超时/dry-run 审计 |
| `config_hub.remote.enabled` / `allow_write` / `allow_secret` / `allow_protected` | `false` | 远程配置接口（Phase 4 接线；默认关闭）；`allowed_categories`/`allowed_ids` 可限制 |
| `autonomy.enabled` | `true` | 模块长期不可达时的自治模式（FR-XS-23）：心跳感知 + 超阈值进入自治；`false` 关闭 |
| `autonomy.offline_downgrade_seconds` | `300` | 不可达累计达该秒数后进入自治（0=不进入） |
| `autonomy.heartbeat_interval_seconds` | `10` | 心跳间隔（秒；传给链路心跳状态机） |
| `autonomy.heartbeat_degraded_seconds` | `30` | 判降级阈值（秒；≥ interval） |
| `autonomy.heartbeat_offline_seconds` | `90` | 判离线阈值（秒；≥ degraded） |

### 4.2 `.atlas/node.yml`

| 键 | 默认 | 说明 |
|-|-|-|
| `schema_version` | `1` | 节点侧配置 schema 版本 |
| `node_logs.enabled` | `true` | 是否写 `logs/MCDR.log` |
| `node_logs.retention_days` | `7` | 轮转文件保留天数（1–3650） |
| `node_logs.max_storage_mb` | `64` | `logs/` 总占用硬上限（超限从最旧轮转文件删） |
| `node_logs.max_file_mb` | `16` | 单活动文件上限（超过即同日轮转） |

### 4.3 默认端口

| 功能 | 默认绑定 | 鉴权 | 说明 |
|-|-|-|-|
| 调试口（FR-XS-14） | `127.0.0.1:18765` | Bearer / `X-Atlas-Token` | 仅回环；默认关闭 |
| 指标（FR-OPS-06） | `127.0.0.1:18766` | 可选 token（非回环必填） | 默认关闭 |
| 健康/就绪（FR-OPS-07） | `127.0.0.1:18767` | 无（仅回环） | 默认关闭；独立端口 |

### 4.4 配置生效与重载

- `!!atlas reload config` 从磁盘重读 `config.yml` 并补齐缺失键；`plugin_directories` 变更需重启。
- 调试口、指标、健康探针、审计等启动参数在 `run` 启动时确定，修改后需重启节点。

### 4.5 配置 schema 版本与迁移（FR-EVO-02）

- `config.yml` 与 `.atlas/node.yml` 顶层 `schema_version`（当前 **1**；缺失视为 0）。
- `NodeRuntime::load`（`run`/`cmd` 加载节点时）自动按版本链迁移：v0→v1 写入 `schema_version: 1`，其余键保持不变；迁移前备份 `<file>.bak.<unix_ts>`，临时文件 + `rename` 原子替换；失败保留原文件；高于当前版本拒绝加载。
- 手动检查/应用：`atlas-cli migrate config --dir <dir> [--dry-run]`。

---

## 5. 权限系统

### 5.1 等级

| 等级 | 名称 | 说明 |
|-|-|-|
| 0 | `guest` | 访客 |
| 1 | `user` | 普通玩家（默认） |
| 2 | `helper` | 协助者 |
| 3 | `admin` | 管理员（内置管理命令 `!!atlas` 最低要求） |
| 4 | `owner` | 所有者（控制台、`plugin:<id>`、`remote:<principal>` 视为 owner；`default_level` 可调） |

### 5.2 `permission.yml`

```yaml
default_level: user
guest: []
user:
  - Steve
helper: []
admin:
  - Alex
owner:
  - Admin
```

- 修改方式：`!!atlas permission set/remove/setdefault`、`cmd --as-player` 或模块下发 `perm.apply@v1`（原子写 `permission.yml`，待加载生效）。
- 查看：`!!atlas permission list [level]`、`!!atlas permission query [player]`。
- 变更会通知插件：`atlas.permission_changed` 事件。

### 5.3 插件权限声明（18 项）

manifest `permissions` 只能声明以下已知权限（未知权限导致 manifest 校验失败）：

| 权限 | 能力 |
|-|-|
| `event.listen` | 订阅/接收事件、事件修改/取消、自定义事件注册与派发 |
| `command.register` | 注册命令、参数规格、动态补全 |
| `config.read` / `config.write` | 读写插件配置（`config/<id>/config.yml`） |
| `storage.read` / `storage.write` | 插件私有 KV（`data/<id>/store.json`） |
| `files.read` / `files.write` | 插件沙箱文件（`data/<id>/files/`） |
| `files.external` | 沙箱外文件（受 `file_allowed_roots` 限制） |
| `http.request` | HTTP/HTTPS 请求（受 `http_allowed_hosts` 限制） |
| `rpc.call` / `rpc.export` | 插件间 RPC（调用/导出方法） |
| `system.read` | `atlas.sysinfo` 节点系统信息 |
| `permission.read` / `permission.write` | 查询权限 / 请求写入权限 |
| `server.write` | 向服务端 stdin 写入命令 |
| `task.spawn` | 定时任务（一次性/周期） |
| `gate.decide` | 阻塞型事件裁决（`atlas_on_gate`） |

---

## 6. 控制台与游戏内命令

### 6.1 内置命令（`!!atlas`，需 `admin`；控制台为 owner）

| 命令 | 说明 |
|-|-|
| `!!atlas status` | 版本、handler、启动命令、权限摘要、插件计数；owner 显示配置/权限路径 |
| `!!atlas reload (r) <plugin\|config\|permission\|all>` | 重载插件/配置/权限/全部；别名 `plg`/`cfg`/`perm`/`all` |
| `!!atlas permission (perm) list [level]` | 列出各等级玩家 |
| `!!atlas permission (perm) set <player> <level>` | 设置权限并写回 `permission.yml` |
| `!!atlas permission (perm) query (q) [player]` | 查询权限等级 |
| `!!atlas permission (perm) remove <player>` | 移除玩家 |
| `!!atlas permission (perm) setdefault (setd) <level>` | 设置默认等级 |
| `!!atlas plugin (plg) list` | 列出插件与状态 + 加载/安装计数 |
| `!!atlas plugin (plg) info <id>` | 插件详情（权限/依赖/签名/命令/失败记录/最近错误等） |
| `!!atlas plugin (plg) load <file_name>` | 加载已启用未加载插件 |
| `!!atlas plugin (plg) enable <file_name.disabled>` | 启用并加载 |
| `!!atlas plugin (plg) disable <id>` | 卸载并改名为 `.disabled` |
| `!!atlas plugin (plg) reload <id>` | 重载插件及已加载依赖闭包 |
| `!!atlas plugin (plg) unload <id>` | 卸载（有已加载依赖者拒绝） |
| `!!atlas plugin (plg) reloadall (ra)` | 加载/重载/卸载全部未禁用插件 |
| `!!atlas server start` | 启动服务端（先经 `mcdr.server_start_pre` 裁决；子进程 cwd 为解析后的 `working_directory`，默认 `<workdir>/server/`） |
| `!!atlas server stop` | 优雅停止服务端（`mcdr.server_stop` 裁决），节点继续运行 |
| `!!atlas server stop_exit` | 停止服务端并退出节点 |
| `!!atlas server exit` | 退出节点（服务端须已停止；`mcdr.mcdr_stop` 裁决） |
| `!!atlas server restart` | 停止（如运行中）再启动 |
| `!!atlas server kill` | 强制终止服务端进程树（不走 `server_stop` 裁决） |
| `!!atlas preference ...` | 未接入（返回明确提示） |

- `!!help`：列出全部可用命令与插件命令完整触发词（不要求 admin）。
- 插件命令：完整触发词 = `prefix + name`（如 `!!pb`、`@foo`、`@@bar`）；`!!atlas` 是保留命名空间，不会匹配插件命令。
- 输出前缀：`[MCDR] ...`（内置/命令/告警）、`[plugin:<id>] ...`（插件日志）、`[plugin] 插件 ...`（失败/禁用）、`[event] ...`、`[gate] ...`、`[link] ...`、`[log-report] ...`、`[node-log] ...`。
- `cmd` 中执行 `server` 子命令会提示需在运行中的控制循环内执行并退出 1。

---

## 7. 事件与裁决

### 7.1 内置事件

| 事件 | 载荷（`event_field` 可读） | 说明 |
|-|-|-|
| `mcdr.plugin_loaded` / `mcdr.plugin_unloaded` | 插件 ID | 插件加载/卸载后派发 |
| `mcdr.general_info` | `Info`（`raw`/`message`/`source`/`player`） | 服务端/聊天等原始信息 |
| `mcdr.user_info` | `Info` | 命令执行反馈 |
| `mcdr.server_start_pre` | 服务端启动上下文 | **阻塞型**：放行前裁决 |
| `mcdr.server_start` / `mcdr.server_startup` | 上下文 | 服务端启动/就绪 |
| `mcdr.server_stop` | 停止上下文 | **阻塞型**：停止前裁决 |
| `mcdr.mcdr_start` / `mcdr.mcdr_stop` | 上下文 | 节点启动/退出（`mcdr.mcdr_stop` **阻塞型**） |
| `mcdr.player_joined` / `mcdr.player_left` | 玩家名 | 玩家进出（vanilla handler） |
| `atlas.bridge_message` | 文本消息 | 模块下发跨服消息桥接（`event.bridge@v1`） |
| `atlas.http_response` | JSON 文本 | 异步 HTTP 完成回投 |
| `atlas.rpc_reply` | JSON 文本 | 插件间 RPC 回复 |
| `atlas.permission_changed` | JSON 文本（默认等级/玩家变更） | 权限文件变化 |

- 阻塞型事件：`mcdr.server_start_pre`、`mcdr.server_stop`、`mcdr.mcdr_stop`；`run` 中由模块裁决（`--link` 的 `LinkGate`）或本地默认（放行；超时默认 5000 ms，模块不可达也放行）；插件可通过 `gate.decide` + `atlas_on_gate` 追加裁决（任一拒绝即拒绝）。
- 插件订阅：`atlas.subscribe`；插件转发优先级 500（早于内置监听器 1000），可 `event_set_payload` / `event_set_info_message` 修改或 `event_cancel` 取消后续分发。
- 自定义事件：`atlas.register_event(name)` + `atlas.emit_event(name, payload)`（或 CBOR 版 `emit_event_cbor`），名称规则见 PLUGIN_DEV §7；不得使用 `mcdr.*` 或保留前缀。
- **异步事件监听器（FR-EVT-06，事件层已实现）**：`EventBus::register_async` / `register_fallback_async` 注册（`Handler` 在独立工作线程执行，优先级/注册顺序/owner 注销同同步监听器）。**阻塞型事件**（`mcdr.server_start_pre`/`mcdr.server_stop`/`mcdr.mcdr_stop`；经 `dispatch` 或显式 `dispatch_blocking`）会按优先级顺序**等待异步监听器完成**后再继续/返回（修改载荷与全局取消对后续监听器可见，不因异步而提前放行）；**非阻塞事件**异步监听器 fire-and-forget（不阻塞 `dispatch`，修改/取消不保证影响后续）。`DispatchReport` 新增 `async_started`/`async_awaited`/`async_pending`；异步 panic 隔离并记录（`pending_errors`/`take_errors`）。原生 WASM 插件回调仍同步，阻塞型事件仍只走 gate（插件收不到总线阻塞事件）；Python `async def` 映射依赖 FR-HOST-02/FR-PLG-12 运行时（未实现）。

---

## 8. 原生插件：使用与开发

### 8.1 插件形态与放置

- 开发形态目录：`plugins/<dir>/manifest.yml` + 入口 `.wasm`（加载行为不要求开发者模式；仅打包/签名/校验工具与调试口受开发者模式控制）；
- 发布包：`*.atlas`（`ATLASP01`；签名后 `ATLASP02`）；禁用态：`*.disabled`；
- 多个扫描目录由 `plugin_directories` 配置；Python 插件（`.py`/`.mcdr`/等）当前**不会加载**，仅可在 `migrate scan` 中做迁移预检。
- 依赖：`dependencies: ["lib:>=1.0.0"]`，按拓扑顺序加载（依赖在前），循环/缺失/版本不符报错。

### 8.2 `manifest.yml` 字段

```yaml
id: demo                  # [a-z][a-z0-9_]*，≤64
version: 1.0.0            # major.minor.patch
entry: plugin.wasm        # 包内单文件名（不含路径分隔符）
api_version: "1.0"        # 可选：原生插件 API 版本（缺失按 1.0；当前 1.0）
permissions:
  - event.listen
  - command.register
dependencies: []          # 可选：["dep:>=1.0.0"]
config:                   # 可选：插件配置默认值（仅补缺失键，不覆盖已有值）
  greeting: hello
limits:                   # 可选：沙箱配额（只能 ≤ 宿主上限；超过/为负拒绝加载）
  memory_bytes: 8388608
  fuel_per_call: 1000000
  epoch_deadline_ticks: 1000
  max_wasm_stack_bytes: 1048576
  max_handles: 256
  max_instances: 1
```

### 8.3 快速开始（Rust + SDK）

- 模板工程：`examples/plugin-template/`（Rust + `atlas-plugin-sdk`：事件/命令/配置/日志/回复）；完整示例见 `examples/minimal-node/plugins/demo` 与 `PLUGIN_DEV.md` §2–§3。
- SDK：`atlas-plugin-sdk` 提供导出宏（`atlas_on_event!`/`atlas_on_command!`/`atlas_on_load!`/`atlas_on_unload!` 等）与 `atlas::*` 薄封装；`ATLAS_PLUGIN_API_VERSION = "1.0"`。
- 构建：`cargo build --target wasm32-unknown-unknown --release`（模板内附说明），把 `.wasm` 与 `manifest.yml` 放入开发目录或 `plugin pack`。

### 8.4 导出回调（可选导出其一或多项）

| 导出 | 用途 |
|-|-|
| `atlas_on_load` | 加载时执行（可注册命令/订阅/配置等） |
| `atlas_on_unload` | 卸载时执行 |
| `atlas_on_event` | 事件回调 |
| `atlas_on_command` | 命令回调 |
| `atlas_on_complete` | 动态命令补全 |
| `atlas_on_gate` | 阻塞型事件裁决（需 `gate.decide`；0 放行/1 拒绝/2 弃权） |
| `atlas_on_timer` | 定时任务回调（`schedule`/`schedule_every`） |
| `atlas_on_rpc` | 插件间 RPC 处理（需 `rpc.export`；`atlas.reply` 返回） |

库插件可只导出 `atlas_on_load` + `atlas_on_rpc`（无事件/命令），可被其他插件依赖。

### 8.5 Host API 一览（55 个 `atlas.*` 导入）

权限类：`register_command`（旧 ABI）、`register_command_with_prefix`、`set_command_args`（旧 ABI）、`set_command_args_with_prefix`、`subscribe`、`log`、`reply`、`event_field`、`permission_level`。

时钟/服务端/权限/任务：`now_ms`、`event_time_ms`、`server_write`、`permission_set`、`schedule`、`schedule_every`、`cancel`、`server_status`、`online_players`。

配置：`config_get`、`config_set`、`config_get_int`、`config_set_int`、`config_get_bool`、`config_set_bool`、`config_get_json`、`config_set_json`、`config_remove`。

KV/文件：`store_get_json`、`store_set_json`、`store_delete`、`store_keys`、`file_write`、`file_read`、`file_delete`、`file_list`、`file_read_external`、`file_write_external`、`file_delete_external`、`file_list_external`。

网络/RPC/系统：`http_request`、`http_request_async`、`rpc_export`、`call_plugin`、`sysinfo`、`player_info`。

事件：`register_event`、`emit_event`、`emit_event_cbor`、`event_cancel`、`event_set_payload`、`event_set_info_message`、`cbor_from_json`、`cbor_to_json`。

句柄：`handle_len`、`handle_read`。

错误码约定：`0` 成功；`-1` 缺失/不在上下文；`-2` 参数/格式非法；`-3` 权限不足（记录权限违规）；`-4` 存储/IO/网络不可用；`-5` 配额/容量超限（数据目录配额/沙箱配额等）。完整签名与语义见 `PLUGIN_DEV.md` §6。

### 8.6 API 版本、兼容承诺与弃用（FR-EVO-05）

- 当前 API **1.0**；manifest `api_version`（缺失按 1.0）。
- 兼容承诺：主版本 1 内只做向后兼容增量；宿主接受同主版本且插件 minor ≤ 宿主 minor 的插件；主版本不同或 minor 更高 → 加载失败；`migrate scan` 对此报 high。
- 弃用流程：`atlas.register_command`、`atlas.set_command_args` 自 API 1.0 弃用、计划 API 2.0 移除，仍可加载但记录 warn 弃用告警；新代码用 `*_with_prefix` 版本。完整流程见 `PLUGIN_DEV.md` §13。

### 8.7 打包、签名与信任（FR-PLG-16 原型）

- 打包：`atlas-cli --developer-mode plugin pack <dir> [--output FILE]` → `.atlas`（`ATLASP01`）。
- 签名：`atlas-cli --developer-mode plugin sign <dir|unsigned.atlas> --key FILE [--output FILE] [--expires-at UNIX] [--signed-at UNIX]` → `ATLASP02`；密钥文件格式 `atlas-node-key-v1` + 64 位十六进制种子（可复用 `.atlas/keys/node.key`）；`expires_at=0` 永不过期；允许 300 s 时钟偏差。
- 信任根/吊销列表（纯文本，`#` 注释；本地文件或 URL）：

```text
trusted <64位hex公钥>
revoked <64位hex公钥>
```

- 策略 `off | warn | enforce`（默认 `warn`）：`warn` 未签名/不受信任/无效时告警但加载；`enforce` 要求签名有效且公钥在信任根中。校验顺序：验签 → 吊销 → 过期 → 签发时间偏差 → 信任根。
- URL 来源经系统 `curl` 拉取（超时 5s、≤256 KiB），缓存到 `.atlas/cache/{trust|revocation}-<哈希>.txt` + `.meta`；TTL 内命中缓存，过期拉取失败回退旧缓存（stale fallback）。
- CLI：`plugin validate <path>... [--trust FILE] [--policy ...] [--revocation FILE]`；`run`/`cmd` 用配置或 `--signature-policy/--trust/--revocation/--trust-cache-ttl` 覆盖。

### 8.8 生命周期、失败策略与配额

- 启动 `run` 自动 `reloadall`；`reload plugin` 同步增删改；单插件 `load`/`unload`/`reload`/`enable`/`disable` 见 §6。
- 失败策略（默认）：事件回调失败/panic 连续 3 次 → 自动卸载并记 `stage="disable"`；重新 `load`/`reload plugin` 可重试；成功后连续计数清零；`window_ms`/`backoff_ms` 为可选项（默认 0 关闭；SDK/宿主配置）。
- 失败记录：`!!atlas plugin info <id>`、`[plugin] 插件 ...` 实时输出、`/failures` 调试端点、`atlas_plugin_failures_total` 指标。
- 沙箱配额：宿主上限 + manifest `limits`（只能降低）；超限返回 `-5` 或 trap；数据目录配额 `plugin_data_quota_mb`（写前检查）；`file_write`/`store_set_json` 超限不落盘。
- 权限违规（未声明权限调用）：记 `stage="permission"` 失败，不执行操作。
- 插件日志：`atlas.log` → `[plugin:<id>] ...`（warn/error 带级别后缀）；写入 `logs/MCDR.log`，并进入日志上报链路（受 `log_report.*` 控制）。

---

## 9. 接入管理模块（`--link`）

```powershell
atlas-cli run --dir D:\mc-atlas --link 127.0.0.1:7000 --node-id node-1 --host-id host-a
```

- 节点身份：Ed25519 私钥 `.atlas/keys/node.key`（首次自动生成；请备份；损坏报错不重生）；公钥随 Register 上报。
- 握手：Register → Hello → Challenge → Signed → SessionOk；重连指数退避 + 抖动（上限 60 s）；会话有效时 SessionResume，被拒则重新完整握手。
- 协议版本：节点协议 `1.0`（`atlas-link::handshake::SUPPORTED_VERSIONS`）、帧版本 `v1`；能力协商取交集。
- 外发：事件信封（`event_id` ULID、`idempotency_key`、`seq`、`droppability` 等）；outbox 持久化（`.atlas/state/outbox.cbor`），断线续传；P0 不丢、P2→P1 溢出策略。外发数据项：`node.status@v1`、`node.error@v1`、`node.result@v1`、`node.resources@v1`（P2 资源快照，FR-CAP-04）、`query.answer@v1`、`perm.*`、`log.entry@v1`、`gate.decided@v1`。**自治模式（FR-XS-23）**：模块不可达超阈值进入自治并记日志/指标；`autonomy.heartbeat_*` 配置链路心跳阈值；`perm.apply@v1` 写入失败延后补写、最新快照覆盖、撤销优先；远程积压用 `remote_limits`，跨服/日志缓冲用 outbox/日志队列。**滥用防护（FR-XS-25）**：远程下行动作按来源（当前 `module`）经令牌桶速率（`remote_limits.rate_per_second`/`burst`）与并发上限（`max_concurrent` = 当前动作 + 队列待执行）判定；超限不执行，回 `node.result@v1` 失败（`NP.limit.rate_limited`/`NP.limit.concurrency_exceeded`，`source.component=limit`），记审计 `denied` 并输出 `[MCDR] 远程指令被拒绝：...`；模块文件接口属 M1 未实现。
- 阻塞型事件裁决：`mcdr.server_start_pre`、`mcdr.server_stop`、`mcdr.mcdr_stop` 经 `LinkGate` 同步裁决；模块不可达/超时（默认 5000 ms）按本地默认策略放行；结果输出 `[gate] <event> -> allow|deny (source=module|local_default)`。
- 模块下行动作：

| 下行事件 | 载荷 | 节点行为 |
|-|-|-|
| `console.command@v1` | `command`（≤1024 字节、无换行） | 原样写入服务端 stdin；`node.result@v1` 回执 |
| `console.server@v1` | `action`：`start/stop/stop_exit/exit/restart/kill` | 执行 `!!atlas server <action>`（仍经 gate） |
| `console.reload@v1` | `target`：`plugin/config/permission/all` | 执行 `!!atlas reload <target>` |
| `query.request@v1` | `kind`（`runtime`/`startup_config` 等）+ 可选 `plugin_id` | `query.answer@v1` |
| `player.observe@v1` | `action=list|uuid|online` 等、`player`/`uuid` | 只读观察（不处置玩家）→ `query.answer@v1` |
| `event.bridge@v1` | `message`（非空 ≤8192 字节）+ 可选 `trace_id` | 派发 `atlas.bridge_message`；`[bridge] ... (trace_id=...)` 写运行日志；审计记录 trace |
| `perm.apply@v1` | `version` + 五等级列表 | 原子写 `permission.yml`；`node.result@v1`/日志回报（待加载生效） |
| `file.read@v1` | `op=list|read`、`path`、可选 `offset`/`length` | 白名单内列目录/读取（敏感分级）→ `query.answer@v1`（`component=file`，`kind=file_list|file_read`）；越权/敏感/超限拒绝并审计 |
| `file.write@v1` | `path` + `data`（bytes）+ 可选 `create_dirs` | 白名单内原子写（临时文件 + `sync_all` + `rename`）→ `node.result@v1`；覆盖已有文件 |
| `file.upload@v1` | `op=begin|chunk|finish|abort`、`upload_id`（模块提供）、`path`/`total_size`/`offset`/`data` | 白名单内分片上传；顺序 offset 校验、并发会话上限、`finish` 原子替换 → `node.result@v1` |

- 文件接口（FR-XS-12 M1 / FR-XS-25 文件部分）：`file_interface.*` 配置白名单与上限；仅启用且白名单非空时 Hello 上报 `file.read@1`/`file.write@1`/`file.upload@1`；路径规范化（`..` + 符号链接）后必须落在白名单根内（`NP.file.outside_whitelist`）；敏感分级（`secret` 拒绝、`sensitive` 标记）；读/列目录回 `query.answer@v1`，写/上传回 `node.result@v1`；写入/上传 `finish` 原子替换；文件请求复用 `remote_limits`（来源 `module`；超限 `NP.limit.*` + 审计 `denied`）并有上传会话上限；每条文件请求只记一条最终审计（`remote.file.read|write|upload`，`ok|error|denied`）；不提供删除/重命名/移动；崩溃可能残留 `.atlas-upload-*.part`/`.atlas-write-*`；详见 USAGE §11.38。
- 节点上报：`log.entry@v1`（日志条目，受 `log_report.*` 控制）、`node.result@v1`、`query.answer@v1`、`node.error@v1`、`node.status@v1`、`gate.requested@v1`/`gate.decided@v1` 等；未识别动作/非法参数回报失败，不静默丢弃。
- 跨服追踪：`event.bridge@v1` 的 `trace_id`（缺省下行 `event_id`）同时写入节点日志与审计；远程动作审计 `trace_id`：跨服取载荷 trace，其余取 `event_id`；模块可据此从模块侧串到节点侧。
- 限制：模块侧身份/用户 ID 尚未接入（远程动作审计 `actor=module`、`principal=atlas:module` 为占位）；`log.report@1` 需在模块 Hello 中协商；详细消息格式见 `USAGE.md` §6 与 `docs/atlas/架构实现.md`。

---

## 10. 可观测性：日志、审计、指标、调试口、健康探针

### 10.1 本地运行日志（CAP-02）

- `logs/MCDR.log` 按 UTC 日期切分；`MCDR-<日期>[-N].log` 轮转。
- `.atlas/node.yml` 的 `node_logs.*` 控制：`enabled`、`retention_days`（默认 7）、`max_storage_mb`（默认 64，硬上限）、`max_file_mb`（默认 16）。
- 磁盘满/写失败降级：丢弃该行并累计 `dropped_lines`/`write_errors`，退出时输出 `[node-log]` 统计，不阻塞主循环。

### 10.2 审计日志（FR-SEC-01）

- 存储：`logs/audit.log`（JSONL，逐行 append）；轮转片段 `logs/audit-<首ts>-<末ts>.log`；锚点 `logs/audit.anchor`。
- 字段：`seq`、`ts`、`source`、`actor`、`principal`、`action`、`target`、`result`、`event_id`、可选 `trace_id`、`prev_hash`、`hash`；`hash = SHA-256(prev_hash + "\n" + 规范字段 JSON)`。
- 记录范围：`run` 控制台输入（`console.command`，结果按输出文本启发式 ok/error）、`cmd` 一次性命令、模块远程动作（`remote.*`，受理 `accepted`；执行结果另经 `node.result@v1`）、跨服消息（带 trace）。
- 保留与轮转：`audit_retention_days`（默认 30；启动清理过期片段并写锚点）、`audit_max_file_bytes`（默认 8 MiB；写前轮转，链跨片段连续）。
- 写入失败：仅计数并告警（首次及每 100 次 stderr `[MCDR] 审计写入失败（累计 N 次，不阻塞主流程）`），不阻塞主流程。
- 查看/校验/导出：

```powershell
atlas-cli audit tail --dir D:\mc-atlas --n 20
atlas-cli audit verify --dir D:\mc-atlas
atlas-cli audit export --dir D:\mc-atlas --format csv --output audit.csv --since 1700000000 --until 1800000000
```

- `audit verify` 校验哈希、`prev_hash` 与 `seq` 连续性；篡改/删行/断链 → 退出 1。
- 限制：远程动作无模块用户 ID（占位 `actor=module`/`principal=atlas:module`）；插件权限违规/失败尚未写入审计（走失败记录/指标）；`trace_id` 仅非空写入以兼容旧日志。

### 10.3 指标导出（FR-OPS-06，Prometheus 文本）

```yaml
metrics_enabled: true
metrics_bind: 127.0.0.1:18766
metrics_token: "change-me"      # 或 metrics_token_file
```

```powershell
curl -H "Authorization: Bearer change-me" http://127.0.0.1:18766/metrics
```

- 端点：仅 `GET /metrics`（`text/plain; version=0.0.4`）；非 GET 405、其他 404；非回环绑定**必须**配 token。
- 指标族：队列深度（`atlas_queue_depth{queue="log_report|link_outbox"}`）、事件分发延迟分位（`atlas_event_dispatch_latency_seconds{quantile="0.5|0.9|0.99"}` + `_sum`/`_count`）、插件耗时/成功/失败/trap/重建（`atlas_plugin_*`）、日志解析吞吐（`atlas_log_lines_total`/`atlas_log_lines_per_second` 等 5s 窗口）、链路状态/重连/日志上报计数（`atlas_link_*`）、基础量（`atlas_uptime_seconds`/`atlas_node_pid`/`atlas_server_running`/`atlas_players_online`/`atlas_plugins_*`/`atlas_plugin_failures_total` 等）。
- 与日志上报独立：指标导出不写 `log.entry@v1`、不占日志上报队列/限速。

### 10.4 节点调试口（FR-XS-14，默认关闭、仅回环、需鉴权）

```yaml
developer_mode: true
debug_http_enabled: true
debug_http_bind: 127.0.0.1:18765
debug_http_token: "change-me"   # 或 debug_http_token_file
```

```powershell
curl -H "Authorization: Bearer change-me" http://127.0.0.1:18765/status
```

- 所有请求需 `Authorization: Bearer <token>` 或 `X-Atlas-Token: <token>`；否则 401。
- 只读端点：`GET /health`（`status/version/pid/uptime_seconds`）、`GET /status`（node/server/players/plugins/failures 快照）、`GET /plugins`（已加载 ID/计数）、`GET /failures`（最近 ≤20 条失败）。
- 禁止写操作/配置修改/插件操作/浏览器界面/CORS；非 GET 405、未知 404、头部过大 431；`Cache-Control: no-store`。

### 10.5 健康与就绪探针（FR-OPS-07，默认关闭、仅回环、独立端口）

```yaml
health_enabled: true
health_bind: 127.0.0.1:18767
```

- `GET /healthz`：存活探针，进程存活即 200 `{"status":"ok","pid":...,"uptime_seconds":...}`。
- `GET /readyz`：就绪探针；主循环已启动且未进入退出流程 → 200 `{"status":"ready","server_running":...,"server_pid":...,"plugins_loaded":...,"plugins_installed":...}`；否则 503 `{"status":"not_ready",...}`。
- 就绪不要求被托管服务端运行（看 `server_running` 字段）；退出流程开始后立即 503，`/healthz` 仍 200。
- 无鉴权（仅回环）；非 GET 405、未知 404。Kubernetes 示例：`livenessProbe: httpGet /healthz`，`readinessProbe: httpGet /readyz`。

### 10.6 链路追踪（FR-OPS-08）

- 模块下发 `event.bridge@v1` 可带 `trace_id`（`[A-Za-z0-9_.:-]`、1–64 字节；缺省用下行 `event_id`）；节点日志行：`[bridge] <message> (trace_id=<id>)`；审计条目 `trace_id` 同值（CSV 导出含 `trace_id` 列）。
- 其余远程动作审计 `trace_id` = `event_id`；控制台命令为空。

---

### 10.7 节点自监控（FR-CAP-04）

- 配置 `config.yml` 的 `self_monitor.*`（默认启用）：`interval_seconds`（10）、`memory_mb`（512）、`handles`（4096）、`disk_mb`（2048）、`queue_depth`（800）；0=关闭该项检查；非法/缺失回退默认。
- 采样字段（沿用 FR-MGR-02 资源占用字段，不另立字段集）：`memory_rss_bytes`、`handle_count`、`disk_used_bytes`（`logs/`+`data/`+`.atlas/`）、`log_report_queue_depth`、`link_outbox_depth`。
- 超阈值（严格大于；等于不告警；平台不可采集的字段跳过）：控制台 + `logs/MCDR.log` 输出 `[self-monitor] 资源超阈值：...`；`--link` 时上报 `node.resources@v1`（P2 可丢弃；载荷含资源字段 + `exceeded` + `summary` + `sampled_at` + `node_pid`；未建会话入 outbox）。
- 排查：`grep "self-monitor" logs/MCDR.log`；指标可配合 `/metrics` 的 `atlas_queue_depth`、`atlas_node_pid`、`atlas_server_running` 等；自监控不写审计、不新增能力标识。

### 10.8 自治模式（FR-XS-23 节点侧）

- 配置 `autonomy.*`：`enabled`（true）、`offline_downgrade_seconds`（300；0=不进入）、心跳阈值 `heartbeat_interval_seconds` 10 / `heartbeat_degraded_seconds` 30 / `heartbeat_offline_seconds` 90（传给链路心跳状态机，保证 interval ≤ degraded ≤ offline）。
- 心跳感知日志：`[autonomy] 心跳降级/离线：模块不可达已 X 秒（判…阈值 Y 秒）`。
- 进入/退出自治：模块非 `online` 累计达阈值 → `[MCDR] 模块不可达已 X 秒（阈值 Y 秒），进入自治模式：…` + 指标 `atlas_autonomy_mode 1`、`atlas_autonomy_offline_seconds`；恢复 online → `[MCDR] 模块恢复连接，退出自治模式（累计不可达 X 秒）`。本地事件/插件/服务端/命令照常；远程指令不可用（无连接）；远程积压/丢弃由 P33 `remote_limits` 承担；跨服外发用 outbox（P0/P1/P2）与日志队列缓冲。
- 权限变更延后应用：`perm.apply@v1` 写入失败进入待应用（仅最新快照），约 500ms 重试补写；成功输出 `[MCDR] 权限延后写入成功（version=…；按最新状态覆盖，撤销优先）` 并回报 `perm.written@v1`；整表覆盖 → 最新快照中不存在的玩家被撤销，旧待应用不回滚；加载生效仍靠 `reload permission`/重启。
- 指标：`atlas_autonomy_mode`、`atlas_autonomy_offline_seconds`。

---

### 10.9 Configuration Hub（P38 Phase 1）

- 目标：统一发现/注册/读取/修改/校验/历史/备份/回滚 Minecraft 生态配置；**所有调用方经 `ConfigService`**；Phase 1 已落地 Config Core 与 CLI（详见 `docs/CONFIG_HUB.md`）。
- 已实现：`crates/atlas-config`（Provider：YAML/JSON/TOML/Properties + Runtime/Custom 接口；Schema；Registry；权限判定；单文件原子写/锁/revision/历史/备份/回滚/脱敏/审计）；`atlas-cli config list|describe|get|set|patch|validate|diff|history|backup|rollback`（`--dry-run`/`--expected-revision`/`--output json`）；内置 `atlas.node`/`atlas.node_settings`/`atlas.runtime`；`config.yml` 新增默认 `config_hub` 段；审计写 `logs/audit.log`。
- 语义：写文件成功只表示 `persisted`；`applied` 与 `pending_restart`/`pending_reload` 由 Schema 策略决定；secret 字段在历史/diff/事件/审计中脱敏；外部修改不覆盖（`refresh`/重开采纳并 revision+1）。
- CLI 示例：`atlas-cli config get atlas.node --path handler`；`atlas-cli config set atlas.node log_report.max_queue 500 --expected-revision 1 --output json`；`atlas-cli config rollback atlas.node --revision 1`。
- 尚未实施：Minecraft 发现与组件适配、Watcher、Reload/Apply、旧写路径收口（Phase 2）；WASM Host API/新权限/事件（Phase 3）；远程 `config.request/response`/Principal/Scope/幂等（Phase 4）；Mod/Plugin Provider/模板/多节点同步（Phase 5）。详见 `docs/CONFIG_HUB.md` §6/§8。
- 已知过渡限制：Phase 1 期间 `NodeRuntime::load` 仍按旧方式补齐默认值（非原子、丢注释），与 `config` CLI 同时写 `config.yml` 时可能互相覆盖；Phase 2 收口后消除。

### 10.10 Configuration Hub Phase 2（P39：Minecraft 发现 / Watcher / Reload-Apply / 旧写路径收口）

- 自动发现（`discovery.rs`）：server root（`working_directory` 默认 `server`）+ legacy workdir + `extra_roots`；排除密钥/日志/缓存/世界/玩家数据/备份/符号链接；上限；组件检测（Paper/Spigot/Bukkit/NeoForge/Forge/Fabric/Vanilla）+ 版本探测；已知 Minecraft 配置映射 + 泛发现（`config/**`、`plugins/**`、`mods/**`，默认只读未校验）；确定性 ID（冲突加稳定哈希）。`ConfigService::open`/`run` watcher 自动注册；`atlas-cli config discover` 展示/补登记。
- 内置 Schema（`minecraft.rs`）：server.properties（扁平键/枚举/数字 pattern/`rcon.password` 等 secret）、ops/whitelist/banned（数组、`None`）、bukkit/spigot/paper（宽松、`ServerRestart`）、`atlas.permission`（受保护、`config.permissions.*`、`Node` 策略）；未知字段保留并 warning；不设版本默认值。
- Watcher：`run` 主循环每 `watch.interval_seconds` 轮询；外部有效变更与上一快照 diff → revision+1/changed_paths/pending（纯注释不置 pending）；非法外部 → `ParseError` + `external_changed(valid:false)`，不覆盖；恢复/删除/重建/新文件处理；事件经 EventBus 打印 `[event] atlas.config.*`；插件投递按 `config.watch` 门控（Phase 3 才可声明）。
- Reload/Apply：`config reload` / `config apply [--restart]`；离线 CLI 不执行热重载/重启（`apply --restart` 仅请求重启并保留 pending）；`mark_applied(Reload|Restart|Startup)` 由真实执行者调用；`atlas.runtime` 实时刷新（运行中 `run` 内）；`CONFIG_RESTART_REQUIRED`/`CONFIG_RELOAD_UNSUPPORTED`/`file_only` 语义。
- 旧写路径收口：`run`/`cmd` 的 `config.yml` 默认键补齐（保留注释/未知键/历史/审计）、`!!atlas reload config`、`!!atlas permission`、插件 `permission_set`、`perm.apply@v1` 经 `ConfigHubBridge`→ConfigService；`permission.yml` 保留 `PermissionFile` 格式/`extra`/`PermissionMeta` 与旧消息/权限语义（非语义注释与旧行为一致不保留）；单 `AuditLog` 写者（`QueueAuditSink`），`audit verify` 通过。
- 已知限制：`workdir/config/**` 泛发现与插件私有配置目录重叠（Phase 3 去重）；插件 9 个旧配置 API 仍为旧实现；`atlas.runtime` 独立 CLI 为静态基线；`config_hub.watch.*` 修改需重启 `run`；`permission.yml` 旧路径渲染不保留非语义注释（数字级别别名 0..4 可校验，写回规范化为名称）；绝对/outside-workdir 发现根不支持；不自动重启/重载。详见 `docs/CONFIG_HUB.md` §2.12–§2.19 与 USAGE §11.40。
- 验证：`cargo test --workspace --offline` **493 通过**（Phase 2 新增 45）；`walkthrough.py` OK。

## 11. 运维工具：存储清理、迁移预检、升级与回滚

### 11.1 存储查看与清理（FR-CAP-03）

```powershell
atlas-cli storage stats --dir D:\mc-atlas
atlas-cli storage prune --dir D:\mc-atlas                 # 清理缓存（年龄→配额）
atlas-cli storage prune --dir D:\mc-atlas --data-orphans  # 另删无对应插件的数据目录（先列出）
```

- 插件数据：`data/<id>/`（KV + 沙箱文件）受 `plugin_data_quota_mb` 限制；不自动删除插件数据。`storage prune --data-orphans` 只扫描 `data/` 下无对应插件的目录，**不会触碰 `server/`**（Minecraft 服务端文件）。
- 缓存：`.atlas/cache/` 按 `cache_max_age_seconds` 与 `cache_quota_mb` 清理；启动时 `cache_cleanup_on_start` 自动执行。

### 11.2 迁移预检（FR-EVO-03，P20）

```powershell
atlas-cli --developer-mode migrate scan --dir D:\mc-atlas --output D:\mc-atlas\migration-report.txt --strict
```

- 静态扫描 `plugins/`（不加载插件、不运行插件代码、不启动服务端）：原生插件检查 manifest/依赖/未映射 `atlas.*` 导入/旧 ABI/未签名/API 版本不兼容；Python 插件识别 MCDR API 未映射项。
- 输出逐插件 `[low]/[medium]/[high]` 发现与汇总；`--strict` 存在 high → 退出 1。`--plugins PATH` 可覆盖扫描目录。
- 已知 host 导入表当前 55 项（含 `now_ms`）；导入表与宿主 ABI 同步维护，避免把合法导入误报为「未映射 API」。
- **开发者模式（P30）**：`migrate scan/precheck` 默认隐藏并禁用，需 `--developer-mode`、`ATLAS_DEVELOPER_MODE=1` 或 `config.yml developer_mode: true`；`migrate config` 与 `upgrade check` 不受影响。

### 11.3 升级前自检、备份与回滚（FR-EVO-01，P25）

> `atlas-cli` **不自动升级/替换自身进程**，也不自动重启；`upgrade` 只提供自检、计划、备份与回滚。

```powershell
atlas-cli upgrade check --dir D:\mc-atlas --strict
atlas-cli upgrade plan --dir D:\mc-atlas
atlas-cli upgrade backup --dir D:\mc-atlas --output D:\backups\pre-upgrade --with-plugins
# 停节点 → 人工/脚本替换 atlas-cli 可执行文件 → 启动新版本
atlas-cli upgrade rollback --dir D:\mc-atlas --backup D:\backups\pre-upgrade --with-plugins
```

- `check` 项：`config_schema`（待迁移 warn / 未来版本 block）、`plugins`（复用 `migrate scan`：high block / medium warn）、`protocol`（节点协议 1.0；`--target-protocol` 主版本不符 block、次版本差异 warn）、`node_layout`；block → 退出 1，`--strict` 下 warn 也 → 1。
- `plan`：输出升级步骤、回滚步骤与**迁移期文件清理清单**（`config.yml.bak.*`、`node.yml.bak.*`、`plugins.before-rollback.*`、`.atlas/cache/*`、审计日志保留建议等）。
- `backup`：目标目录不存在或为空；备份 `config.yml`、`permission.yml`、`.atlas/node.yml`（存在才备份；`--with-plugins` 另备 `plugins/`）并写 `backup.json`；**不备份/不清理 `server/`**（Minecraft 服务端文件由用户自行备份，且不属于迁移期产生文件）。
- `rollback`：按清单原子恢复配置（临时文件 + rename）；`--with-plugins` 时先将当前 `plugins/` 重命名为 `plugins.before-rollback.<ts>` 再恢复备份插件；备份未含 plugins 时报错。

### 11.4 配置迁移（FR-EVO-02）

见 §4.5；`atlas-cli migrate config --dir <dir> [--dry-run]` 可手动检查/应用。

---

## 12. 安全基线建议

1. **网络暴露最小化**：调试口/健康探针仅回环；指标优先回环，确需对外时绑定非回环并强制 token；不要在公网暴露调试口。
2. **签名策略**：生产建议 `signature_policy: enforce` + 受控 `trust_file`（本地或 HTTPS URL）+ `revocation_file`；保留 `revoked` 条目用于紧急吊销。
3. **插件权限最小化**：按需声明 18 项权限；`http_allowed_hosts` 与 `file_allowed_roots` 默认全拒，按白名单配置；`files.external` 谨慎授予。
4. **身份与密钥**：备份 `.atlas/keys/node.key`（缺失/损坏无法自动恢复）；限制节点目录权限；不要提交私钥。
5. **审计与日志**：定期 `audit verify` 并归档导出；保留期按合规要求配置；注意审计写入失败告警。
6. **可信插件来源**：`plugin validate`/`migrate scan` 在加载前检查；旧 ABI/未映射导入优先迁移。
7. **升级流程**：按 `upgrade plan` 执行：备份 → `upgrade check --strict` → 停节点 → 换二进制 → 启动验证 → 保留备份；失败用 `upgrade rollback`。
8. **权限管理**：内置管理命令需 `admin`；`default_level` 保持 `user` 或更低；`permission.yml` 修改可审计追踪。
9. **开发者模式**：生产环境保持 `developer_mode: false`（默认），开发工具（`plugin pack/sign/validate`、`migrate scan`）与调试口按需临时用 `--developer-mode`/环境变量开启，避免生产节点暴露调试接口。开发者模式**不是权限或安全旁路**：不会授予 admin/owner、不改变 `--as-player` 判定、不降低签名/鉴权/回环/审计要求。
10. **资源限制**：按机器配置 `plugin_data_quota_mb`、`cache_quota_mb`、`node_logs.max_storage_mb` 与 manifest `limits`，避免磁盘/内存被单插件耗尽。

---

## 13. 故障排查

| 现象 | 排查与处理 |
|-|-|
| `run` 立即退出并提示 `server_start_command` 为空 | 在 `config.yml` 填写 `server_start_command`（如 `java -Xmx2G -jar server.jar nogui`，在 `server/` 下执行） |
| 服务端启动失败：找不到 `server.jar`/脚本 | 确认 Minecraft 服务端文件放在 `<workdir>/server/`，且命令**不要写** `server/server.jar`（默认 `working_directory: server` 时直接写 `server.jar`）；旧配置若 `working_directory` 为空/缺失会继承节点进程 cwd（需显式改 `server` 或绝对路径） |
| 旧工作目录 `working_directory: ""` 仍按旧行为运行 | 预期兼容：空/缺失 = 继承节点进程当前目录，不自动迁移为 `server`；新布局请显式设 `working_directory: server` 并把服务端文件放入 `server/` |
| `init` 报 `server 已存在但不是目录` | 目标路径下已有名为 `server` 的普通文件/链接；先移走该文件或改用其他 `--dir`（`init` 不会覆盖它，也不会做部分初始化） |
| 重复 `init` 后 `server/` 文件不见了/被改 | 不应发生：`init` 幂等且不覆盖/不删除 `server/` 内任何文件；请检查是否用了不同 `--dir` 或人工清理 |
| `config migration error` / 未来版本 | 检查 `schema_version`；当前最高 1；不要用更高版本配置启动旧程序；`migrate config --dry-run` 查看计划 |
| 插件不加载：`manifest` 错误 | 检查 `id`/`version`/`entry`/`permissions`/`api_version`/`limits`；未知权限或非法 `api_version` 会拒绝；`atlas-cli --developer-mode plugin validate` |
| 插件加载失败：主版本不兼容 / 高于当前宿主 | manifest `api_version` 与宿主 1.0 不匹配；改用 `api_version: "1.0"` 或升级宿主 |
| 插件被签名策略拒绝 | 检查 `signature_policy`、`trust_file` 是否包含签发公钥、是否被 `revocation_file` 吊销、是否过期；`inspect` 可用 `plugin validate --policy enforce --trust ...` 复现 |
| 插件命令不出现 | 未声明 `command.register`、`atlas_on_load` 未注册、命令名/前缀冲突（保留 `!!atlas`、`!!MCDR` 命名空间）、加载失败看 `plugin info` |
| 事件回调失败/自动禁用 | `plugin info <id>` 看失败记录；连续 3 次失败自动禁用；修复后 `plugin load` 或 `reload`；trap 看指标 `atlas_plugin_traps_total` |
| 插件写文件/配置失败 `-5` | 数据目录配额 `plugin_data_quota_mb` 超限；`storage stats` 查看；删除数据或调大配额；`-3` 是未声明权限，`-4` 是 IO/网络失败 |
| 插件 HTTP 请求失败 | 检查 `http_allowed_hosts`（默认全拒）、URL 格式（http/https、无重定向）、系统 `curl` 是否可用（https）、权限 `http.request` |
| 审计 verify 失败 | 日志被篡改、删行、片段缺失或锚点不匹配；从备份恢复；不要手工编辑 `audit.log` |
| `/readyz` 返回 503 | 节点未就绪或正在退出；查看 `ready`/`shutdown` 字段与运行日志 |
| 指标/调试口/探针启动失败 | 端口被占用、`health_bind`/`debug_http_bind` 非回环、`debug_http_token` 未配、`metrics_bind` 非回环但无 token |
| `cmd` 中 `!!atlas server ...` 提示需要控制循环 | `cmd` 不运行控制循环；用 `run` 执行服务端控制命令 |
| 跨服消息没有 trace_id | 模块载荷未带 `trace_id` 时回退为下行 `event_id`；检查载荷字段与格式（`[A-Za-z0-9_.:-]`、≤64） |

更详细排错与示例输出见 `USAGE.md` §8。

---

## 14. 当前限制与未实现

按需求文档，以下功能**当前不可用**或仅为原型：

- **受限目录文件接口（P37）**：FR-XS-12 M1 读写/分片上传与敏感分级、FR-XS-25 文件限流已落地（`file.read/write/upload@v1`；白名单硬边界；原子写；`remote_limits` 复用；最终审计）；不提供删除/重命名/移动；模块侧权限组交集/用户身份仍在模块侧；节点崩溃可能残留隐藏临时文件；能力在 Hello 时确定（改配置需重启）。
- **Configuration Hub（P38 Phase 1 + P39 Phase 2）**：Config Core、Minecraft 发现/内置 Schema、Watcher、Reload/Apply 状态语义、`config.yml`/`permission.yml` 旧写路径收口与 `atlas.config.*` 事件（总打印/门控）已落地；**尚未实现**：WASM Host API/API 1.1/新权限与 grants/`config.watch` 插件投递/旧 9 配置 API 委托（Phase 3）、远程协议/Principal/Scope/幂等（Phase 4）、Mod/Plugin Provider/组件专用适配器/模板/多节点/多文件事务/运行时写（Phase 5）；Phase 2 限制见 §10.10（离线 CLI 不执行重启/热重载、`workdir/config/**` 重叠、`atlas.runtime` 进程内实时等）。
- **异步事件监听器（P36）**：事件层 `EventBus` 异步监听器已实现（注册/阻塞型等待/非阻塞 fire-and-forget/panic 隔离/`DispatchReport` 异步统计）；Python `async def` 映射依赖未实现的 Python 运行时；原生插件回调仍同步；阻塞型事件仍只走 gate。
- **FR-XS-25 文件接口限流（已随 P37 落地）**：远程指令限流 P33 + 文件接口复用 `remote_limits`（超限 `NP.limit.*` + 审计 `denied`，读回 `query.answer` 失败）；详见 §9 与 USAGE §11.38。
- **服务端目录（P35）**：`server/` 只是默认 `working_directory` 与用户 Minecraft 文件存放处；Atlas 不自动下载/安装/解压服务端、不修改 `eula.txt`；`server/` 不纳入插件扫描/数据配额/清理/升级备份；旧配置空/缺失 `working_directory` 不迁移。
- **未实现的功能项**：FR-EVT-06 Python async def 映射（事件层异步监听器已落地 P36；Python 运行时 FR-HOST-02/FR-PLG-12 未实现）；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作（`atlas-python-compat` 仍为骨架）；FR-XS-23 模块侧自治配合（节点侧自治模式已落地 P34；模块侧权限变更排队/跨服消息最终一致性不在本仓库）；FR-EVO-04 回滚到 MCDR 2.16.x 的完整兼容/清理清单；FR-CAP-04 自监控；`!!atlas preference` 子命令；Python 插件加载。
- **按需求文档不实现**：玩家处置（FR-EVT-07 / 架构 §7.1；`player.observe@v1` 仅只读观察；远程动作无 kick/ban/tellraw 等处置）。
- **原型/占位行为**：
  - 远程动作审计 `actor=module`、`principal=atlas:module`（模块用户 ID 未接入）；远程动作审计记 `accepted`，执行结果看 `node.result@v1`/`node.error@v1`；仅控制台/远程动作/`cmd` 已接入审计，插件权限违规/失败尚未写入审计。
  - `mcdr.server_stop` 等待超时为占位值（默认 10 秒）；`watchdog_threshold` 未使用；`preference` 未接入。
  - 旧 ABI `register_command`/`set_command_args` 已弃用（计划 2.0 移除）。
  - `atlas.bridge_message` 事件载荷仍为消息文本，插件暂不能通过 `event_field` 读取 `trace_id`。
  - 节点本地日志/审计的清理：审计只清理轮转片段，活动文件随轮转进入片段后按保留期清理；插件数据不自动删除。
  - 跨服追踪日志当前并入运行日志（`[bridge] ...`）；三类日志文件未完全拆分（见 HANDOFF/架构说明）。
  - 私钥静态加密/备份/轮换、凭据吊销与断链、模块侧握手限流等为后续项。
  - 大 payload 通过句柄传递；详细 ABI 限制见 `USAGE.md` §9。
- 完整遗留清单见 `HANDOFF.md` §6。

---

## 15. 验证与文档索引

- 全量验证：`cargo fmt --all`、`cargo test --workspace --offline`（**493 通过**：core 98、link 67、plugin 104、plugin-sdk 2、cli 136 = 57 单元 + 79 集成、atlas-config 86 = 38 单元 + 48 集成）、`python examples\minimal-node\walkthrough.py`（`WALKTHROUGH OK`）。
- 本文与以下文档配合使用：
  - [`docs/USAGE.md`](USAGE.md)：完整配置表、内置命令、ABI 历史批次（§11）、故障排查、已知限制。
  - [`docs/PLUGIN_DEV.md`](PLUGIN_DEV.md)：插件开发从零到发布、Host API 签名、事件/命令/配置/权限、配额与失败、打包签名、实测示例。
  - [`README.md`](../README.md)：仓库总览与批次摘要。
  - [`HANDOFF.md`](../HANDOFF.md)：当前状态、测试基线、遗留项与交接注意事项。
  - [`docs/atlas/Atlas-MCDR-rust.md`](atlas/Atlas-MCDR-rust.md)：需求与验收（FR/AC 编号）。
- 示例工程：`examples/minimal-node/`（含 `walkthrough.py`）、`examples/plugin-template/`。
