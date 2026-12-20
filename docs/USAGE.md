# Atlas 节点使用指南（M0 原型）

本文面向**使用者/运维**，说明如何用当前仓库里的 `atlas-cli` 启停一个被托管服务端、使用内置命令与插件、打包签名插件、接入管理模块，以及常见问题排查。

> 范围：本仓库目前是 **节点侧原型**（`crates/atlas-*`），不是完整 M0 交付。哪些已可用、哪些还没做，见本文「已知限制」与 `README.md`「当前状态 / 下一步」。
> 命名：Atlas 自有 API/目录/插件包一律用 `atlas`（`.atlas/`、`.atlas` 包、`atlas-cli`、插件 ABI `atlas.*`/`atlas_on_*`）；`mcdr.*` 内置事件、`!!atlas`/`[MCDR]`、`config.yml`/`permission.yml` 兼容键属于 **MCDR 2.16.x 兼容面**，保留原名。

---

## 1. 构建

需要 Rust 工具链（当前在 rustc 1.98 验证；首次构建会编译 wasmtime，debug 约 45 s、release 约 1 分 46 秒）。

```powershell
# 在仓库根目录
cargo build -p atlas-cli                 # 调试版：target\debug\atlas-cli.exe
# 或
cargo build --release -p atlas-cli       # 发布版：target\release\atlas-cli.exe
```

下文用 `atlas-cli` 代指对应可执行文件（Windows 为 `target\debug\atlas-cli.exe`，Linux/macOS 为 `target/debug/atlas-cli`）。
查看版本：`atlas-cli --version`。

---

## 2. 快速开始（5 分钟）

### 2.1 初始化工作目录

```powershell
atlas-cli init --dir D:\mc-atlas
```

生成（不覆盖已有文件）：

```text
D:\mc-atlas\                   # Atlas 节点根目录（config.yml 所在）
├─ config.yml          # 节点/服务端配置（MCDR 兼容键名；默认 working_directory: server）
├─ permission.yml      # 权限文件（MCDR 兼容格式）
├─ plugins\            # 插件目录（.atlas 文件 / 开发形态目录 / .disabled）
├─ config\             # 插件配置目录（config/<plugin_id>/config.yml）
├─ data\               # 插件私有数据（data/<plugin_id>/；不计入 server/）
├─ logs\               # 日志目录：MCDR.log 本地运行日志（轮转 MCDR-<日期>.log 等）
├─ .atlas\             # 节点侧自有文件
│  ├─ node.yml         # 节点侧配置（schema_version、node_logs 等）
│  ├─ keys\            # node.key（--link 首次生成 Ed25519 私钥）
│  ├─ state\           # outbox.cbor 等持久状态
│  ├─ cache\           # 缓存
│  └─ config-hub\      # Configuration Hub 状态（P38）：state.json / backups / history / locks / manual-backups（节点账户可读；不参与配置发现）
└─ server\             # 新增：Minecraft 服务端工作目录（用户自行放入服务端文件）
   ├─ server.jar       # 用户自行放置（Atlas 不下载/不安装/不解压）
   ├─ eula.txt
   ├─ world\
   └─ ...
```

- `init` 幂等：已存在的 `config.yml`、`permission.yml`、`server/` 及其内文件一律不覆盖/不删除；`server` 已存在但不是目录时 `init` 报明确错误（`layout error: ... 已存在但不是目录`）且不做部分初始化；新建 `server/` 在 Unix 下尽量设为 0755。
- `init` 只创建 `server/` 目录：**不自动下载、不自动安装、不自动解压 Minecraft 服务端，也不修改 `eula.txt`**；重复 `init` 不会动 `server/server.jar`、`server/eula.txt`、`server/world/`。
- Atlas 的 `logs/`、`plugins/`、`config/`、`data/`、`.atlas/` 仍在根目录，**不随服务端移入 `server/`**；`server/` 不加入插件扫描目录、不按插件数据目录处理、`storage prune --data-orphans` 不会触碰它。

### 2.2 配置服务端启动命令

编辑 `config.yml`：

把 Minecraft 服务端文件放入 `<workdir>/server/`（`server.jar`、`eula.txt`、`world/` 等），再编辑 `config.yml`：

```yaml
handler: vanilla
server_start_command: java -Xmx2G -jar server.jar nogui
server_stop_command: stop
working_directory: server      # 默认值（新 init 自动写入）；相对 <workdir> → <workdir>/server
plugin_directories:
  - plugins
watchdog_threshold: 10
```

> `working_directory: server` 表示启动命令在 `<workdir>/server/` 下执行：上面的命令直接引用 `server.jar`，**不要写 `server/server.jar`**（否则会找 `server/server/server.jar`）。`init` 生成的默认 `config.yml` 已包含 `working_directory: server` 与示例启动命令注释。

- `server_start_command`：必填（留空时 `run` 会报错退出 1）；支持 shell 形式（整条命令串）与直接可执行文件形式；在 `working_directory` 下执行（默认 `<workdir>/server/`）。
- `server_stop_command`：停止服务端时写入服务端 stdin 的命令（默认 `stop`）；写 stdin 行为不变。
- `working_directory`：服务端进程的工作目录。解析规则：**相对路径基于 `<workdir>`**；**绝对路径按绝对路径**；**留空 `""` 或缺失该键 = 继承节点进程当前目录**（旧配置兼容行为；不会自动迁移为 `server`，`!!atlas reload config` 写回时也不会补入该键）。仅新 `init` 默认写 `server`。配置了它之后，`server_start_command` 里的相对脚本/路径按该目录解析。
- `handler`：日志处理器，**当前仅 `vanilla` 风格**（识别玩家进出、`Done (...)` 启动完成、`<player> message` 聊天）。
- `plugin_directories`：扫描原生插件的目录（相对工作目录或绝对路径）；改动后需重启 `run` 才生效。
- `watchdog_threshold`：占位键，当前未使用。
- 缺失键会在加载时按默认值补齐并写回；未知键保留。

> **最小可运行示例**：`examples/minimal-node/` 自带假服务端、WAT 示例插件、配置模板与自动走查脚本（`python examples/minimal-node/walkthrough.py`），可按本文流程完整跑一遍新用户路径。

### 2.3 启动节点

```powershell
atlas-cli run --dir D:\mc-atlas
```

`run` 会：加载配置/权限 → 安装 Ctrl-C 信号处理 → 加载 `plugin_directories` 中未禁用的插件（wasmtime 执行）→ 自动启动服务端 → 进入控制循环。

典型输出：

```text
[MCDR] 已加载插件 `demo` (0.1.0)
[MCDR] 警告：插件 `demo` 未签名（策略 warn，仍加载）
[MCDR] 服务端已启动（pid 12345）
[event] mcdr.server_start
[event] mcdr.general_info | Done (1.234s)! For help, type "help"
[plugin:demo] rust-plugin: event mcdr.general_info -> info:Done (1.234s)! ...
```

在**同一个控制台**里输入：

- `!!atlas ...` / `!!help`：内置命令（见 §4；`!!atlas` 是内置命名空间，后续 token 永不进入插件命令表）；
- 插件命令（完整触发词 = `prefix + name`，如 `!!ping`、`!!pb`、`@foo`、`@@bar`）：按完整触发词匹配执行（插件命令不挂在 `!!atlas` 下）；
- 其他文本（如 `say hello`、`list`、`help`）：原样转发到服务端 stdin（多行/高频输入按顺序写入）；以 `!!` 或 `@` 开头但未命中命令的输入会按未知命令提示，**不**转发；
- `Ctrl-C` / `Ctrl-Break`（Linux/macOS 为 SIGINT/SIGTERM）：优雅停止服务端并退出，见 §7。

游戏内玩家也可以使用命令（内置 `!!atlas ...`、`!!help` 与插件完整触发词，如 `!!ping`、`@foo`，见 §3.3）。

退出时打印 `[atlas-cli] exit code: N`，进程以该退出码结束。

### 2.4 不启动服务端、只执行一条命令

```powershell
atlas-cli cmd --dir D:\mc-atlas "!!atlas status"
atlas-cli cmd --dir D:\mc-atlas "!!atlas permission set Alice admin"
atlas-cli cmd --dir D:\mc-atlas --as-player Bob "!!atlas status"
atlas-cli cmd --dir D:\mc-atlas --as-player Alice "!!atlas status"
```

- 输出为 `[MCDR] ...` 消息；`ok=false`（如权限不足、未知子命令、未知命令）时退出码 1；不可执行的输入（既非 `!!atlas`/`!!help` 命令意图行、也未命中插件触发词）退出码 2。
- `--as-player NAME` 以玩家身份（按 `permission.yml` 的等级）执行；缺省为控制台（owner）。
- **`cmd` 不自动加载插件**（每次调用是独立进程内的临时宿主）：`plugin` 管理子命令可用（如 `plugin reloadall` 可验证加载），但**插件命令**（完整触发词，如 `!!ping`、`@foo`）需在 `run` 中执行（单条命令无法分两步加载并执行）。`plugin list` 在这种一次性进程里会显示 `[未加载]`，属正常；`!!pb` 等在 `cmd` 中按未知命令提示（退出码 1）。
- 旧根 `!!MCDR` 不再有效：`atlas-cli cmd ... "!!MCDR status"` → `[MCDR] 未知命令：!!MCDR status（输入 !!help 查看帮助）`（退出码 1）；`!!atlas` 只走内置树（`!!atlas pb` 不会执行插件 `!!pb`）。

---

## 3. 配置、权限与目录

### 3.1 `config.yml`

| 键 | 默认 | 说明 |
|-|-|-|
| `handler` | `vanilla` | 日志处理器；当前仅 `vanilla` 风格解析 |
| `working_directory` | 新 `init` 为 `server`；旧配置缺省 `""` | 服务端工作目录：相对路径基于 `<workdir>`，绝对路径按绝对；新 `init` 写 `server`（→ `<workdir>/server`）；**旧配置留空/缺失 = 继承节点进程当前目录（兼容，不自动迁移）** |
| `server_start_command` | `""` | 启动命令（必填才能 `run`）；在 `working_directory` 下执行（默认 `server/`）；示例 `java -Xmx2G -jar server.jar nogui`，不要写 `server/server.jar` |
| `server_stop_command` | `stop` | 优雅停止命令（写入服务端 stdin） |
| `plugin_directories` | `["plugins"]` | 原生插件扫描目录（改动需重启） |
| `log_report.enabled` | `true` | 是否上报节点日志条目（`log.entry@v1`，P1）；同时决定 Hello 是否上报 `log.report@1` |
| `log_report.max_line_bytes` | `8192` | 单条 `raw_line` 字节上限；超限按 UTF-8 边界截断并置 `truncated=true`（夹到 64–1048576） |
| `log_report.max_queue` | `1000` | 待上报队列容量；满时丢弃最旧条目并计数 |
| `log_report.rate_per_second` | `200` | 每秒最多上报条数（令牌桶，1 秒突发） |
| `log_report.privacy_filter` | `false` | `true` 时玩家聊天行（`<player> message`）不上报（仅作用于上报链路，本地输出不变） |
| `log_report.batch_size` | `16` | 单批最多条数（1–64）：同一轮多条日志合并为一个 `BATCH` 批次帧直发；发送失败回退逐条入 outbox；=1 时逐条发送 |
| `watchdog_threshold` | `10` | 占位键（未使用） |

`!!atlas reload config` 从磁盘重读 `config.yml` 并补齐缺失键（`plugin_directories` 的变更仍以重启为准）；**旧配置缺失 `working_directory` 时不会补入 `server`**（保持继承进程 cwd）。

**节点侧日志保留（`.atlas/node.yml`，CAP-02 原型）**：写入 `logs/MCDR.log`，按 UTC 日期切分；配置键为节点侧 `node_logs.*`，**不与模块侧 `log.*` 复用**，两侧保留互不影响：

| 键（`.atlas/node.yml`） | 默认 | 说明 |
|-|-|-|
| `node_logs.enabled` | `true` | 是否写本地运行日志（关闭不影响链路上报） |
| `node_logs.retention_days` | `7` | 轮转文件保留天数（1–3650；超期删除） |
| `node_logs.max_storage_mb` | `64` | `logs/` 目录总占用上限（硬约束；从最旧轮转文件开始删，其他日志类文件占用也计入） |
| `http_allowed_hosts` | 空（全部拒绝） | 插件 `atlas.http_request`/`http_request_async` 允许的目标主机（逗号分隔；匹配 `host`/`host:port`/`*`；支持 `http://` 与 `https://`（HTTPS 经系统 curl）） |
| `file_allowed_roots` | 空（全部拒绝） | 插件 `atlas.file_*_external` 允许访问的根目录（逗号分隔绝对路径；按规范路径匹配；默认空=全部拒绝） |
| `signature_policy` | `warn` | 插件签名校验策略：`off`/`warn`/`enforce`（CLI `--signature-policy` 优先；默认级别文档未定稿，本实现取 `warn`） |
| `trust_file` | 空 | 签名信任根来源：本地文件或 `http(s)://` URL（相对路径相对节点目录；URL 经 curl 拉取并缓存；CLI `--trust` 优先） |
| `revocation_file` | 空 | 吊销列表来源：本地文件或 `http(s)://` URL（与 `trust_file` 合并，吊销优先；CLI `--revocation` 优先） |
| `trust_cache_ttl_seconds` | `3600` | `trust_file`/`revocation_file` 为 URL 时的缓存 TTL（秒；0=每次重新拉取；CLI `--trust-cache-ttl` 优先） |
| `plugin_data_quota_mb` | `16` | 单插件数据目录 `data/<plugin_id>/`（KV + 沙箱文件）总配额（MiB；0=禁用）；`file_write`/`store_set_json` 写前检查，超限返回 `-5` |
| `cache_quota_mb` | `32` | `.atlas/cache/`（含 `repo/` 预留）总配额（MiB；0=禁用）；按 mtime 最旧优先清理 |
| `cache_max_age_seconds` | `604800` | 缓存最大年龄（秒；默认 7 天；0=不按时间清理） |
| `cache_cleanup_on_start` | `true` | `run`/`cmd` 启动时是否清理缓存（先年龄、后配额） |
| `developer_mode` | `false` | 开发者模式（P30）：`true` 时启用调试口（`debug_http_*`）与插件开发/迁移预检工具（`plugin pack|sign|validate`、`migrate scan`）；CLI `--developer-mode`/环境变量 `ATLAS_DEVELOPER_MODE=1` 可覆盖 |
| `debug_http_enabled` | `false` | 是否启用节点调试口（FR-XS-14；默认关闭；开启需同时配置 token；**P30 起需开发者模式**） |
| `debug_http_bind` | `127.0.0.1:18765` | 调试口监听地址；**必须是回环地址**（`127.0.0.0/8` 或 `::1`），非回环启动失败 |
| `debug_http_token` | 空 | 调试口 Bearer token（启用时必填，非空；也支持 `debug_http_token_file` 指向只读文件） |
| `metrics_enabled` | `false` | 是否启用 Prometheus 指标导出（FR-OPS-06；默认关闭；显式开启） |
| `metrics_bind` | `127.0.0.1:18766` | 指标端点监听地址（推荐回环；绑定非回环地址时必须配置 token） |
| `metrics_token` | 空 | 指标端点 Bearer token（配置后所有请求需 `Authorization: Bearer` 或 `X-Atlas-Token`；也支持 `metrics_token_file`） |
| `health_enabled` | `false` | 是否启用健康/就绪探针（FR-OPS-07；默认关闭；供容器编排使用） |
| `health_bind` | `127.0.0.1:18767` | 探针监听地址；**必须是回环地址**（独立端口，与调试口/指标分开） |
| `audit_retention_days` | `30` | 审计日志保留期（天；0=不清理；启动时清理过期轮转片段并写锚点） |
| `audit_max_file_bytes` | `8388608` | 单个审计活动文件上限（字节；0=不轮转；写前超限轮转为 `logs/audit-<首ts>-<末ts>.log`） |
| `self_monitor.enabled` | `true` | 节点自监控（FR-CAP-04）：周期采样内存/句柄/磁盘/队列深度，超阈值写日志并在 `--link` 时上报 `node.resources@v1`（P2） |
| `self_monitor.interval_seconds` | `10` | 自监控采样间隔（秒；1–3600，最小 1；首次采样在一个间隔后） |
| `self_monitor.memory_mb` | `512` | 进程 RSS 阈值（MiB；`memory_rss_bytes` 超过告警；0=关闭该项） |
| `self_monitor.handles` | `4096` | 进程句柄/文件描述符数阈值（`handle_count` 超过告警；0=关闭） |
| `self_monitor.disk_mb` | `2048` | 节点自有目录（`logs/`+`data/`+`.atlas/`）占用阈值（MiB；`disk_used_bytes` 超过告警；0=关闭） |
| `self_monitor.queue_depth` | `800` | 队列深度阈值：`log_report_queue_depth` 与 `link_outbox_depth` 各自超过即告警（0=关闭） |
| `remote_limits.enabled` | `true` | 远程指令滥用防护（FR-XS-25）：按来源的速率限制与并发上限；`false` 关闭全部限制 |
| `remote_limits.rate_per_second` | `20` | 每来源每秒令牌数（令牌桶；0=关闭速率限制） |
| `remote_limits.burst` | `40` | 每来源令牌桶容量（突发上限；0=关闭速率限制） |
| `remote_limits.max_concurrent` | `32` | 每来源并发上限：当前动作 + 队列中待执行动作数（0=关闭并发限制） |
| `file_interface.enabled` | `true` | 受限目录文件接口（FR-XS-12 M1 / FR-XS-25）：启用后仍需 `allowed_roots` 非空才会在 Hello 上报 `file.read@1`/`file.write@1`/`file.upload@1`；`false` 关闭（全部拒绝、不上报能力） |
| `file_interface.allowed_roots` | `[]` | 节点侧白名单根目录（绝对路径或相对 `<workdir>`；规范化后匹配；空=全部拒绝）；仅存在且为目录的根生效 |
| `file_interface.max_read_bytes` | `524288` | 单次读取上限（字节；夹取 1–512 KiB，适配 1 MB 帧） |
| `file_interface.max_write_bytes` | `524288` | 单次写入上限（字节；夹取 1–512 KiB） |
| `file_interface.chunk_size` | `262144` | 分片大小上限（字节；夹取 1–512 KiB） |
| `file_interface.max_upload_bytes` | `67108864` | 分片上传总大小上限（字节；默认 64 MiB） |
| `file_interface.max_concurrent` | `2` | 同时活跃分片上传会话上限（0=不限；超限 `NP.file.upload_limit`） |
| `file_interface.upload_idle_timeout_seconds` | `600` | 上传会话空闲超时（秒；主循环清理临时文件） |
| `config_hub.max_file_bytes` | `2097152` | Configuration Hub（P38）：单文件大小上限（字节；1024–16 MiB） |
| `config_hub.max_depth` | `32` | 解析/值嵌套深度上限（1–128） |
| `config_hub.history_keep` | `200` | 每配置历史记录保留条数 |
| `config_hub.backup_keep` | `20` | 每配置 revision 快照/手动备份保留数 |
| `config_hub.require_backup` | `true` | 新 revision 快照失败时是否阻止提交（false=警告并继续） |
| `config_hub.unvalidated_write` | `false` | 无 Schema 配置是否允许基础写入（默认只读；整文档替换始终不允许） |
| `config_hub.max_lock_wait_ms` | `2000` | 跨进程写锁等待超时（毫秒） |
| `config_hub.discovery.extra_roots` | `[]` | Phase 2：额外发现根（相对 workdir；越界/绝对在外 warning 跳过） |
| `config_hub.discovery.max_files` / `max_depth` | `300` / `6` | Phase 2：发现总配置数/目录深度上限 |
| `config_hub.watch.enabled` / `interval_seconds` | `true` / `2` | Phase 2：`run` 主循环 watcher 开关/轮询间隔（0=禁用；运行中修改需重启节点） |
| `config_hub.reload.auto_restart` / `auto_reload` | `false` | Phase 2：预留（不自动重启/重载；显式 `apply`/`!!atlas server restart`/远程/插件触发） |
| `config_hub.audit_dry_run` | `true` | dry-run 是否写审计（`result=dry_run`） |
| `config_hub.remote.enabled` / `allow_write` / `allow_secret` / `allow_protected` | `false` | 远程配置接口（Phase 4 接线；默认关闭；写/secret/保护 ID 需显式开启） |
| `config_hub.remote.allowed_categories` / `allowed_ids` | `[]` | 远程可访问类别/ID 白名单（空=不额外限制） |
| `autonomy.enabled` | `true` | 模块长期不可达时的自治模式（FR-XS-23）：心跳阈值感知 + 不可达超阈值进入自治；`false` 关闭本机制 |
| `autonomy.offline_downgrade_seconds` | `300` | 模块不可达累计达到该秒数后进入自治模式（0=不进入；≤86400） |
| `autonomy.heartbeat_interval_seconds` | `10` | 心跳间隔（秒；同时传给链路心跳状态机） |
| `autonomy.heartbeat_degraded_seconds` | `30` | 未收到心跳判降级阈值（秒；保证 ≥ interval） |
| `autonomy.heartbeat_offline_seconds` | `90` | 未收到心跳判离线阈值（秒；保证 ≥ degraded） |
| `schema_version` | `1` | 配置 schema 版本（顶层键；`config.yml` 与 `.atlas/node.yml`；缺失=0 旧配置；加载时自动迁移并备份；高于当前版本拒绝） |
| `node_logs.max_file_mb` | `16` | 单活动文件上限；超过即同日轮转（`MCDR-<日期>[-N].log`） |

容量清理后仍放不下、或写入失败（磁盘满/权限）：本行丢弃并**降级**——打印一次 `[node-log]` 告警、累计 `dropped_lines`/`write_errors`（退出时输出 `[node-log]` 统计），不阻塞主循环、不影响链路上报。当前只落运行日志；跨服追踪日志与审计日志尚未由节点产生。

### 3.2 `permission.yml`

MCDR 兼容格式：

```yaml
default_level: user      # 未列出的玩家默认权限：guest/user/helper/admin/owner 或 0–4
owner: [Steve]
admin: [Alice]
helper: []
user: [Bob]
guest: []
```

- 等级：0 `guest`、1 `user`、2 `helper`、3 `admin`、4 `owner`；控制台命令视为 `owner`。
- 修改方式：`!!atlas permission ...`（立即写回文件）或手工编辑后 `!!atlas reload permission` / `reload all`。
- 游戏内玩家执行 `!!` 命令时按此文件授权（例：默认 `user=1` 的 Bob 不能执行需 `admin (3)` 的内置管理命令或插件命令）。
- 模块下发权限（`perm.apply@v1`）落地后，节点原子写入的 `permission.yml` 变为**派生文件**：头部带 `# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）`、`# atlas-derived: module`、`# atlas-version: <version>`、`# atlas-write-time: <Unix 秒>`；下发只覆盖 `owner`/`admin`/`helper`/`user`/`guest` 五个列表，`default_level` 与未知字段保留。**节点不自动重载**：下发后需 `!!atlas reload permission` / `reload all` 或重启节点才生效；回报 `perm.written@v1`/`perm.applied@v1`/`perm.load_failed@v1`（见 §6）。未接入模块时仍可手工维护（不带头部元数据的文件不产生 `perm.*` 回报）。

### 3.3 游戏内命令（`!!` / `@` 等前缀）

服务端日志中出现 `<player> <命令>`（`handler: vanilla`）时，逐行按命令意图匹配：

- `<player> !!atlas ...` / `<player> !!help` → 内置命令（`!!atlas` 后续 token 不进入插件表）；
- `<player> !!ping`、`<player> @foo x`、`<player> @@bar` → 插件完整触发词（`prefix + name`，旧 ABI 默认前缀 `!!`）；
- `<player> !!atlas ...` 的内置命令仍受根 admin 门限制；插件命令按注册 `level` 与调用者等级判定（与 `!!atlas` 无关）；
- 按 `CommandSource::Player(player)` 执行内置命令/插件命令（权限按 `permission.yml`）；
- 输出既回显到控制台，又经 `tell <player> <文本>` 发回玩家（**原型约定**；MCDR 用 `tellraw`）；
- 普通聊天（`<player> hello` 等，既非命令意图行也未命中插件触发词）不处理、不回复。

输入形式：`<Alice> !!atlas status`、`<Alice> !!help`、`<Alice> !!ping`、`<Alice> @foo x`；`<Alice> !!atlas ping` 不会执行插件 `!!ping`（按内置未知子命令/权限提示处理）。

### 3.4 消息/输出约定

| 前缀 | 含义 |
|-|-|
| `[MCDR] ...` | 内置命令/插件命令/插件加载消息/告警（MCDR 兼容输出前缀） |
| `[event] <name> \| <内容>` | 节点派发的内置事件（`mcdr.general_info`、`mcdr.player_joined`、`mcdr.server_start` 等） |
| `[plugin:<id>] <消息>` / `[plugin:<id>:warn]` / `:error` | 插件 `atlas.log` 输出（warn/error 带级别后缀） |
| `[plugin] 插件 `id` [stage] ...` | 插件失败/自动禁用（`run` 实时输出；`stage`：`event`/`command`/`permission`/`disable` 等） |
| `[gate] <event> -> allow\|deny (source=...)` | `--link` 模式下阻塞型事件裁决结果（stderr） |
| `[link] ...` | 链路日志：连接/密钥/会话/降级/`node status -> <state>` 等在 stderr；`[link] event <type>` 为 stdout |
| `[log-report] sent=... dropped=... filtered=... errors=...` | 日志上报统计（`--link` 退出时 stderr） |
| `[MCDR] 已收到权限下发（version=...），已写入 permission.yml（待加载生效）` | 权限内容已原子落盘（未自动重载）；失败为 `[MCDR] 权限内容写入失败：...` |
| `[node-log] ...` | 本地运行日志告警/统计（容量上限降级、写失败、退出统计；stderr） |
| `[MCDR] 模块下发控制台命令：<命令>` | 模块下发 `console.command@v1` 的执行提示（失败时为 `[MCDR] 模块下发控制台命令失败：...`） |
| `[atlas-cli] exit code: N` | 节点退出码 |

---

## 4. 内置命令（`!!atlas` / `!!help`）

- 内置根命令为 `!!atlas`（**内置管理命令整体需 `admin` 权限**；控制台为 owner）；旧根 `!!MCDR` 已停用（`!!MCDR`/`!!mcdr`/`!!MCDRfoo` 均按未知命令提示，默认无兼容开关）。
- 裸 `!!atlas`：`user` 及以下显示版本与提示；`admin` 及以上显示帮助。
- `!!help`：列出全部可用命令 + 已加载插件注册的**全部插件命令完整触发词**（如 `!!pb`、`@foo`、`@@bar`；**不要求 admin**，任何来源可查；不按调用者权限过滤，低权限可见但执行会被拒）；插件失败（含命令注册被拒/执行失败）也纳入帮助：`插件命令注册/执行失败：N 条（阶段 `command`；涉及插件：...；用 `!!atlas plugin info <id>` 查看最近错误）`、`最近命令失败：插件 `<id>` [stage] ...`（摘要），其他阶段失败归入 `其他插件失败：N 条`。
- 输入 `!!atlas <子命令>`（不带参数）或 `!!atlas <子命令> ...` 可查看各子主题帮助；支持常见缩写。
- **`!!atlas` 是内置命名空间**：`!!atlas <子命令>` 只走内置命令树，**永不**进入插件命令表；插件命令由插件自声明前缀（完整触发词 = `prefix + name`），不挂在 `!!atlas` 下。`!!atlas pb` 不会执行插件 `!!pb`（按内置未知子命令/权限提示处理）。

| 命令 | 别名/子项 | 说明 |
|-|-|-|
| `!!atlas status` | — | 显示版本、handler、启动命令、权限摘要、服务端由控制循环管理、插件计数；owner 额外显示 config/permission 路径。不显示实时 PID（见 `run` 启动输出） |
| `!!atlas reload (r) <plugin\|config\|permission\|all>` | `r plg` / `r cfg` / `r perm` / `r all` | 重载插件（同步启用集合）/配置/权限/全部（`all` = 配置 + 权限 + 插件） |
| `!!atlas permission (perm) list [<level>]` | — | 列出各等级玩家（可按等级过滤） |
| `!!atlas permission set <player> <level>` | — | 设置玩家权限并立即写回 `permission.yml` |
| `!!atlas permission query (q) [<player>]` | — | 查询玩家权限等级（或自身） |
| `!!atlas permission remove <player>` | — | 从权限文件移除玩家 |
| `!!atlas permission setdefault (setd) <level>` | — | 设置默认等级 |
| `!!atlas plugin (plg) list` | — | 列出已安装插件与状态（`已加载`/`未加载`/`已禁用`/`manifest 错误`）+ `已加载 N 个 / 已安装 M 个` |
| `!!atlas plugin info <plugin_id>` | — | 插件详情：ID/版本/入口/权限/依赖/状态/文件/签名/已分发事件/连续失败/退避剩余（退避期内）/命令/失败记录/最近错误 |
| `!!atlas plugin load <file_name>` | — | 加载已启用但未加载的插件（如 `demo.atlas` 或开发目录名 `demo`） |
| `!!atlas plugin enable <file_name.disabled>` | — | 去掉 `.disabled` 后缀并加载 |
| `!!atlas plugin disable <plugin_id>` | — | 卸载（有已加载依赖者会拒绝）并把文件改名为 `.disabled` |
| `!!atlas plugin reload <plugin_id>` | — | 重载该插件及已加载的依赖闭包（重新读盘） |
| `!!atlas plugin unload <plugin_id>` | — | 卸载已加载插件（有已加载依赖者会拒绝） |
| `!!atlas plugin reloadall (ra)` | — | 加载/重载/卸载所有未禁用插件（强制重建实例） |
| `!!atlas server start` | — | 启动服务端（先走 `mcdr.server_start_pre` 裁决） |
| `!!atlas server stop` | — | 优雅停止服务端（`mcdr.server_stop` 裁决 → 发送 `server_stop_command` 并等待退出），节点继续运行 |
| `!!atlas server stop_exit` | — | 停止服务端并退出节点 |
| `!!atlas server exit` | — | 退出节点（服务端须已停止，走 `mcdr.mcdr_stop`） |
| `!!atlas server restart` | — | 停止（如运行中）再启动 |
| `!!atlas server kill` | — | 强制终止服务端进程树（不走 `server_stop` 裁决） |
| `!!atlas server` / `!!atlas` | — | 查看对应用法/帮助 |
| `!!atlas preference (pref) ...` | — | **尚未接入**（返回明确提示，不静默失败） |
| `!!<name>` / `@foo` / `@@bar` 等插件完整触发词 | — | 执行插件注册的命令（`prefix + name`，见 §5.3；参数为触发词之后整段原文）；未命中给未知命令提示；`!!atlas` 命名空间不参与插件匹配 |

说明：

- `server` 子命令由 `run` 的控制循环执行；在 `cmd` 中执行会提示"需要在运行中的控制循环内执行"并退出 1。
- `plugin` 子命令与 `reload plugin` 在 `run` 中真实执行；`cmd` 中也有临时插件宿主（但进程即退）。
- 权限不足/参数错误/未知命令均有中文提示（`[MCDR] 权限不足：需要 ...`、`[MCDR] 未知子命令或参数：...`、`[MCDR] 未知命令：...（输入 !!help 查看帮助）`）。
- 非 admin 玩家执行 `!!atlas nosuch`：保持原“根 admin 门”行为，提示 `权限不足：需要 admin (3) 权限`；不会 fallback 到插件命令。admin/控制台执行 `!!atlas nosuch` 提示 `未知子命令或参数：nosuch`。
- 旧根 `!!MCDR status`、`!!mcdr status`、`!!MCDRfoo` 均按 `未知命令：...（输入 !!help 查看帮助）` 处理，不执行内置/插件命令。

---

## 5. 原生插件（WASM）

> 面向插件开发者的完整独立指南见 [`PLUGIN_DEV.md`](PLUGIN_DEV.md)（环境准备、SDK/裸 ABI 参考、Host API 与事件表、配置/命令/权限、配额与失败策略、打包签名、调试排错、完整示例）。本节是使用与 ABI 速查。

### 5.1 放置与发现

`plugin_directories`（默认 `plugins/`）下会被扫描：

- `xxx.atlas`：单文件插件包（启用）；
- `xxx.atlas.disabled`：单文件插件包（禁用）；
- 目录（含 `manifest.yml`）：开发形态（启用）；`目录名.disabled`：禁用；
- 其他文件/目录（如 Python 插件目录）被忽略。

`run` 启动时自动 `reloadall` 加载所有未禁用插件；控制台/游戏内 `!!atlas plugin ...` 管理。

### 5.2 插件清单 `manifest.yml`

```yaml
id: demo_plugin              # 小写字母开头，[a-z0-9_]，≤64
version: 1.0.0               # major.minor.patch
entry: plugin.wasm           # 包内入口文件名（单文件名，不得含路径分隔符）
api_version: "1.0"           # 可选：原生插件 API 版本（FR-EVO-05；缺失按 1.0；须同主版本且 minor ≤ 宿主）
permissions:                 # 可声明权限清单（未知/重复会被拒绝）
  - event.listen             # 监听事件（事件回调/订阅）
  - command.register         # 注册插件命令（atlas.register_command_with_prefix / 旧 ABI register_command）
  - config.read              # 读配置（config_get/config_get_int/config_get_bool）
  - config.write             # 写配置（config_set/config_set_int/config_set_bool）
  - permission.read          # 查权限等级（permission_level）
dependencies:                # 可省略/空列表
  - "base@^1.0.0"            # 依赖插件 ID@版本约束（*、=、>=、<=、>、<、^）
config:                      # 可选：插件配置默认值（加载时合并，仅补缺失键）
  greeting: hello
  count: 7
  enabled: true
limits:                      # 可选：沙箱配额声明（FR-PLG-15；只能收紧，超过宿主上限拒绝加载）
  memory_bytes: 33554432
  fuel_per_call: 10000000
  epoch_deadline_ticks: 2
  max_wasm_stack_bytes: 262144
  max_handles: 32
  max_instances: 1
```

可声明权限（当前清单，原型草案，共 18 项）：`event.listen`、`command.register`、`config.read`、`config.write`、`storage.read`、`storage.write`、`files.read`、`files.write`、`files.external`、`http.request`、`rpc.call`、`rpc.export`、`system.read`、`permission.read`、`permission.write`、`server.write`、`task.spawn`、`gate.decide`。
- **已生效**：`event.listen`（事件回调/订阅/事件取消）、`command.register`（注册命令/参数规格/动态补全）、`config.read`/`config.write`（配置标量 + JSON 对象/数组 + 删除）、`storage.read`/`storage.write`（插件私有 KV）、`files.read`/`files.write`（沙箱文件）、`files.external`（允许根目录内沙箱外文件）、`http.request`（允许列表内 HTTP/HTTPS/异步）、`rpc.call`/`rpc.export`（插件间 RPC）、`system.read`（系统信息）、`rpc.call`/`rpc.export`（插件间 RPC）、`permission.read`（权限查询）、`permission.write`（权限写入）、`server.write`（写服务端控制台）、`task.spawn`（一次性/周期定时任务）、`gate.decide`（阻塞型事件裁决）。
- 事件回调需要 `event.listen`；注册命令需要 `command.register`（未声明时的注册会被拒绝并记录 `stage="command"` 失败）；配置 API 未声明对应权限时调用返回 `-3` 并记录 `stage="permission"` 违规（不自动禁用）。
- 依赖不变量：已加载插件的依赖必须已加载且版本满足；`unload`/`disable` 遇已加载依赖者拒绝；缺失/版本不符/循环依赖明确报错。
- `config`：可选的插件配置默认值映射（标量/嵌套映射；不能为 null）；加载插件时合并进 `config/<plugin_id>/config.yml`（只补缺失键，已有值保留并写回），随后 `atlas_on_load` 即可读到；未启用配置存储时跳过。
- `limits`：可选的沙箱配额声明（FR-PLG-15）；字段均可省略，只能 **≤ 宿主上限**（默认：内存 64 MiB、fuel 50,000,000/次、epoch deadline 4、栈 512 KiB、句柄 64、并发实例 1）；超过上限/为 0/未知字段拒绝加载；未声明字段沿用宿主默认。
- `api_version`：可选的原生插件 API 版本（`"major.minor"`，当前 1.0）；缺失按 1.0 兼容旧插件；宿主为 1.0 时接受主版本 1 且 minor ≤ 0 的插件，主版本不同或 minor 更高拒绝加载；`migrate scan` 会将不兼容版本报为 high。
- 文件须为 UTF-8（带 BOM 也可解析）。

### 5.3 写一个 WASM 插件（原型 ABI v1 + 命令扩展）

插件是 `wasm32-unknown-unknown` 的 core WASM 模块（**不需要 WASI**）；可用 Rust（推荐 `cdylib`、`#[no_mangle] pub extern "C"`）、C 或手写 WAT。完整示例见 `spike/rust-plugin/`（Rust）与 `crates/atlas-plugin/tests/wasm.rs`（WAT）。

**导入（模块 `"atlas"`）**

| 函数 | 说明 |
|-|-|
| `handle_len(handle: i64) -> i32` | 句柄字节数；无效句柄返回 `-1` |
| `handle_read(handle: i64, offset: i32, dst: i32, len: i32) -> i32` | 把句柄数据从 `offset` 起复制到线性内存 `dst` 处，返回复制字节数；无效句柄 `-1`、内存/参数越界 `-2` |
| `log(level: i32, ptr: i32, len: i32) -> i32` | 写一条插件日志（UTF-8；0=info、1=warn、2=error）→ CLI 输出 `[plugin:<id>] ...` |
| `register_command_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, desc_ptr, desc_len, level) -> i32` | 注册插件命令：完整触发词 = `prefix + name`（如 `!!`+`pb`=`!!pb`、`@`+`foo`=`@foo`、`@@`+`bar`=`@@bar`）；`prefix` 1–16 字节、非空、无空白/控制字符；`name` `[a-z][a-z0-9_]*`、1–32；`level` 0–4；返回 `0` 仅表示入队（保留命名空间/重名/权限由宿主 drain 校验并记 `stage="command"` 失败） |
| `register_command(name_ptr, name_len, desc_ptr, desc_len, level) -> i32` | **旧 ABI 兼容**：默认前缀 `!!`（`ping` → `!!ping`；不再挂 `!!atlas` 下）；其余同上 |
| `set_command_args_with_prefix(prefix_ptr, prefix_len, name_ptr, name_len, spec_ptr, spec_len) -> i32` | 为已注册命令（按 `prefix + name` 归属校验）声明参数规格（`<player> [count:1|2|3]`）；规格非法 `-2`；成功 0（宿主异步校验存在性/归属；失败记 `command`） |
| `set_command_args(name_ptr, name_len, spec_ptr, spec_len) -> i32` | **旧 ABI 兼容**：默认前缀 `!!`；其余同上 |
| `reply(ptr: i32, len: i32) -> i32` | 在命令回调中追加一行回复（UTF-8）；成功 0 |
| `config_get(key_ptr, key_len, out_ptr, out_len) -> i32` | 读本插件配置标量（需 `config.read`）；返回值的 UTF-8 字节长度（`>=0`）；`out_ptr != 0` 且 `out_len >= 长度` 时写入；键不存在/非标量 `-1`、参数/键非法 `-2`、权限不足 `-3`、存储不可用 `-4` |
| `config_set(key_ptr, key_len, value_ptr, value_len) -> i32` | 写本插件配置（字符串值；需 `config.write`）；成功 0、错误码同上（`-4` 含读写/解析失败） |
| `config_get_int(key_ptr, key_len, out_ptr) -> i32` | 读整数配置（`Int` 或可解析为 i64 的字符串）；把 8 字节小端 i64 写入 `out_ptr`；成功 0、缺失 `-1`、类型不符/参数非法 `-2`、权限 `-3`、存储 `-4` |
| `config_get_bool(key_ptr, key_len) -> i32` | 读布尔配置（`Bool` 或 `"true"`/`"false"` 字符串）；返回 `1`/`0`；错误码同上 |
| `config_set_int(key_ptr, key_len, value: i64) -> i32` | 写整数配置（存储为 YAML 整数）；成功 0、错误码同上 |
| `config_set_bool(key_ptr, key_len, value: i32) -> i32` | 写布尔配置（`0`/`1`，其他值 `-2`；存储为 YAML 布尔）；成功 0、错误码同上 |
| `subscribe(pattern_ptr, pattern_len) -> i32` | 声明只接收匹配的事件（需 `event.listen`）；`pattern` 为精确事件名、`*`（全部）或尾部通配（`mcdr.*`、`mcdr.player_*`）；可多次调用累加；返回 0/`-2`/`-3`（记 `permission` 违规） |
| `permission_level(name_ptr, name_len) -> i32` | 查询来源权限等级（需 `permission.read`）；`name`：`console`、`plugin:<id>`、`remote:<principal>` 或玩家名；返回 0–4；`-1` 参数非法、`-2` 权限不足（记 `permission` 违规）、`-3` 尚无权限快照 |
| `event_field(field_ptr, field_len, out_ptr, out_len) -> i32` | 读取当前事件的结构化字段（事件回调内有效）；返回值长度（`out_ptr != 0 && out_len >= 长度` 时写入）；字段缺失/不在事件回调中 `-1`、参数非法 `-2` |
| `now_ms() -> i64` | 当前 Unix 时间（毫秒）；无权限要求 |
| `schedule(delay_ms: i64, payload_ptr: i32, payload_len: i32) -> i32` | 注册一次性定时任务（需 `task.spawn`）；`delay_ms` `0..=86_400_000`、payload ≤4096 字节、每次回调最多 32 个；返回任务 ID（>0）或 `-2`/`-3`；到点调用 `atlas_on_timer` |
| `cancel(task_id: i32) -> i32` | 取消尚未触发的定时任务（需 `task.spawn`）；`0` 已受理、`-2` 参数非法、`-3` 权限不足（尽力而为：已触发则无效） |
| `server_write(ptr: i32, len: i32) -> i32` | 排队一行服务端控制台命令（需 `server.write`）；非空、≤1024 字节、不含换行；`0` 已入队、`-2` 参数非法、`-3` 权限不足；由控制循环写入服务端 stdin |
| `permission_set(name_ptr: i32, name_len: i32, level: i32) -> i32` | 排队修改玩家权限（需 `permission.write`）；名 1–64 字节、无空白/控制字符；`level` 0–4；`0` 已入队、`-2` 参数非法、`-3` 权限不足；由控制循环写回 `permission.yml` 并同步快照（`cmd` 中直接落盘） |
| `config_get_json(key_ptr, key_len, out_ptr, out_len) -> i32` | 读任意配置值（含对象/数组）并返回 JSON 文本（需 `config.read`）；≤64 KiB；缺失 `-1`、参数非法 `-2`、权限 `-3`、存储 `-4` |
| `config_set_json(key_ptr, key_len, value_ptr, value_len) -> i32` | 用 JSON 文本写配置值（对象/数组/字符串/数字/布尔/null；需 `config.write`）；≤64 KiB、嵌套 ≤32 层；`0` 成功、`-2` JSON/键/参数非法、`-3` 权限、`-4` 存储 |
| `config_remove(key_ptr, key_len) -> i32` | 删除配置键（需 `config.write`）；`0` 成功、`-1` 不存在、`-2` 键非法、`-3` 权限、`-4` 存储 |
| `event_cancel() -> i32` | **全局取消**当前事件：停止后续插件与后续事件总线监听器（含 CLI 打印/日志采集等；需 `event.listen`；仅事件回调内有效）；`0` 成功、`-1` 不在事件回调、`-3` 权限不足 |
| `event_set_payload(ptr, len) -> i32` | 事件回调内把**生效载荷**替换为 `Text`（`len=0` → `None`；≤8192 字节；需 `event.listen`）；后续插件/总线监听器通过 `effective_payload` 看到新载荷；`0` 成功、`-1` 不在事件回调、`-2` 超长、`-3` 权限不足 |
| `sysinfo(out_ptr, out_len) -> i32` | 宿主系统信息 JSON（需 `system.read`；`sysinfo` 0.31 采集；≤64 KiB；`out_ptr=0` 只查长度）；`host`（hostname/os/os_version/kernel/distribution）、`cpu`（cores/global_usage_percent/brand，采样约 100ms 阻塞）、`memory`（total/used/available/swap 字节）、`uptime_seconds`、`load_average`（one/five/fifteen）、`processes`、`node`（pid/os/arch/version）；`-2` 参数、`-3` 权限、`-4` 输出超限 |
| `cbor_from_json(json_ptr, json_len, out_ptr, out_len) -> i32` | JSON 子集 → CBOR 字节（无权限；≤8192 字节；`out_ptr=0` 只查长度）；返回长度；`-2` JSON 非法/超限、`-6` 输出缓冲不足 |
| `cbor_to_json(cbor_ptr, cbor_len, out_ptr, out_len) -> i32` | CBOR → JSON 文本（无权限；≤8192 字节；含字节串/非文本映射键 → `-2`）；返回长度；`-2` 非法、`-6` 缓冲不足 |
| `emit_event_cbor(name_ptr, name_len, cbor_ptr, cbor_len) -> i32` | 派发 CBOR 自定义事件（需 `event.listen`；事件名须先 `register_event`；CBOR 须合法且 ≤8192 字节；单回调与文本自定义事件合计 ≤32 条）；`0` 入队、`-2` 非法、`-3` 权限；未注册时宿主记 `event` 失败 |
| `file_read_external(path_ptr, path_len, out_ptr, out_len) -> i32` | 读沙箱外文件（需 `files.external`；绝对路径且在 `file_allowed_roots` 内；`..`/符号链接逃逸拒绝）；返回长度；缺失 `-1`、路径非法/是目录 `-2`、权限 `-3`、IO `-4`、不在允许目录 `-5` |
| `file_write_external(path_ptr, path_len, data_ptr, data_len) -> i32` | 写沙箱外文件（需 `files.external`；父目录须存在且在允许根目录内；≤1 MiB；原子写）；`0` 成功、`-1` 父目录缺失、`-2` 路径非法、`-3`、`-4`、`-5` |
| `file_delete_external(path_ptr, path_len) -> i32` | 删沙箱外文件（需 `files.external`；仅文件）；`0` 成功、`-1` 缺失、`-2` 路径非法/目录、`-3`、`-4`、`-5` |
| `file_list_external(path_ptr, path_len, out_ptr, out_len) -> i32` | 列沙箱外目录（需 `files.external`；单层 ≤256 项；JSON `[{"name","type","size"}]` 按名排序）；其余同 `file_read_external`，输出不足 `-6` |
| `http_request_async(method_ptr, method_len, url_ptr, url_len, headers_ptr, headers_len, body_ptr, body_len) -> i32` | 后台异步 HTTP（需 `http.request`；仅 http(s):// 且主机在允许列表；单回调 ≤4）；`0` 已入队、`-2` 参数非法、`-3` 权限、`-5` 主机不允许；完成时向发起方直接投递 `atlas.http_response` 事件 |
| `rpc_export(method_ptr, method_len) -> i32` | 导出 RPC 方法（需 `rpc.export`；方法名 1–64 字节 `[A-Za-z0-9_.:-]`、单回调 ≤64）；`0` 入队、`-2` 非法、`-3` 权限；配合导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（用 `atlas.reply` 返回结果） |
| `call_plugin(target_ptr, target_len, method_ptr, method_len, payload_ptr, payload_len) -> i32` | 调用目标插件 RPC 方法（需 `rpc.call`；目标 ID `[a-z][a-z0-9_]*`、payload ≤8192、单回调 ≤16）；`0` 入队、`-2` 非法、`-3` 权限；结果经 `atlas.rpc_reply` 事件投递调用方 |
| `rpc_export(method_ptr, method_len) -> i32` | 导出 RPC 方法（需 `rpc.export`；方法名 1–64 字节 `[A-Za-z0-9_.:-]`、单回调 ≤64）；`0` 入队、`-2` 非法、`-3` 权限；配合导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（用 `atlas.reply` 返回结果） |
| `call_plugin(target_ptr, target_len, method_ptr, method_len, payload_ptr, payload_len) -> i32` | 调用目标插件 RPC 方法（需 `rpc.call`；目标 ID `[a-z][a-z0-9_]*`、payload ≤8192、单回调 ≤16）；`0` 入队、`-2` 非法、`-3` 权限；结果经 `atlas.rpc_reply` 事件投递调用方 |
| `http_request(method_ptr, method_len, url_ptr, url_len, headers_ptr, headers_len, body_ptr, body_len, out_ptr, out_len) -> i32` | 同步 HTTP 请求（需 `http.request`）；仅 `http://`（无 TLS/重定向/代理）；`headers` 为 `Name: Value` 行文本；主机须在 `http_allowed_hosts`（`*` 任意；空=全拒）；请求体 ≤64 KiB、响应体 ≤256 KiB、超时 5s；返回 JSON `{"status","headers","body"}`（`body` 为 UTF-8 宽松解码；`out_ptr=0` 只查长度）；`-2` 参数/URL/非 http、`-3` 权限、`-4` 网络/解析、`-5` 主机不允许、`-6` 输出缓冲不足 |
| `event_set_info_message(ptr, len) -> i32` | 事件回调内替换当前 `Info` 载荷的 `message`（保留 raw/source/player；≤8192 字节；需 `event.listen`）；当前生效载荷非 `Info` 返回 `-1`；`-2` 超长、`-3` 权限不足 |
| `schedule_every(interval_ms: i64, payload_ptr: i32, payload_len: i32) -> i32` | 注册**周期**定时任务（需 `task.spawn`）；`interval_ms` `1..=86_400_000`、payload ≤4096 字节、单次回调 ≤32 个；返回任务 ID（>0）或 `-2`/`-3`；每 `interval_ms` 调用 `atlas_on_timer`，用 `cancel` 取消 |
| `event_time_ms() -> i64` | 当前事件回调的宿主接收时间（Unix 毫秒）；不在事件回调中返回 `-1`；无权限要求 |
| `server_status(out_ptr: i32, out_len: i32) -> i32` | 节点运行时状态 JSON：`{"running":bool,"pid":int|null,"players_online":int,"online_players":[name...]}`（按名排序）；写入 `out` 并返回长度（`out_ptr=0` 只查长度）；≤64 KiB、参数非法 `-2` |
| `online_players(out_ptr: i32, out_len: i32) -> i32` | 在线玩家名 JSON 数组（如 `["Alice","Bob"]`，按名排序）；其余同上 |
| `store_get_json(key_ptr, key_len, out_ptr, out_len) -> i32` | 读插件私有 KV（需 `storage.read`）；返回 JSON 文本（≤64 KiB）；缺失 `-1`、键/参数非法 `-2`、权限 `-3`、存储不可用 `-4` |
| `store_set_json(key_ptr, key_len, value_ptr, value_len) -> i32` | 写插件私有 KV（需 `storage.write`）；值任意 JSON（≤64 KiB）；`0` 成功、`-2` 键/JSON/参数非法、`-3` 权限、`-4` 存储不可用、`-5` 配额超限（>256 键或总量 >1 MiB） |
| `store_delete(key_ptr, key_len) -> i32` | 删插件私有 KV 键（需 `storage.write`）；`0` 成功、`-1` 不存在、`-2` 键非法、`-3` 权限、`-4` 存储不可用 |
| `store_keys(out_ptr, out_len) -> i32` | 列出插件私有 KV 键 JSON 数组（按名排序；需 `storage.read`）；其余同 `store_get_json` |
| `register_event(name_ptr, name_len) -> i32` | 注册自定义事件名（需 `event.listen`）；名称 1–64 字节 `[A-Za-z0-9_.:-]`，不得为内置 `mcdr.*` 或保留前缀 `mcdr.`/`atlas.`；`0` 入队、`-2` 名称非法、`-3` 权限不足；宿主校验失败记 `event` |
| `emit_event(name_ptr, name_len, payload_ptr, payload_len) -> i32` | 派发自定义事件（需 `event.listen`；须先注册；payload 文本 ≤8192 字节；单回调 ≤32 条）；`0` 入队、`-2` 参数/超限、`-3` 权限；未注册时宿主记 `event` 失败并丢弃 |
| `file_write(path_ptr, path_len, data_ptr, data_len) -> i32` | 写沙箱文件（需 `files.write`）；相对路径（≤128 字节、≤8 段 `[A-Za-z0-9_.-]`、禁 `.`/`..`/绝对路径）、内容 ≤1 MiB；自动建父目录；`0` 成功、`-2` 路径/参数、`-3` 权限、`-4` 存储、`-5` 配额（>512 文件或总量 >8 MiB） |
| `file_read(path_ptr, path_len, out_ptr, out_len) -> i32` | 读沙箱文件（需 `files.read`）；返回字节长度（`out_ptr=0` 只查长度）；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4`（含 >1 MiB） |
| `file_delete(path_ptr, path_len) -> i32` | 删沙箱文件（需 `files.write`）；`0` 成功、`-1` 缺失、`-2` 路径非法/目标是目录、`-3` 权限、`-4` 存储 |
| `file_list(path_ptr, path_len, out_ptr, out_len) -> i32` | 列沙箱目录（需 `files.read`；空路径 = 根目录；仅一层，最多 256 项）；返回 JSON 数组 `[{"name","type":"file"|"dir","size"}]`（按名排序；目录 size=0）；缺失 `-1`、路径/参数 `-2`、权限 `-3`、存储 `-4` |
| `player_info(name_ptr, name_len, out_ptr, out_len) -> i32` | 玩家信息 JSON `{"name":"Alice","uuid":"..."|null,"online":true|false}`；无权限要求；名称 1–32 字节且无空白/控制字符，否则 `-2`；UUID 来自 usercache 快照、在线来自在线玩家快照（均大小写不敏感）；写入 `out` 并返回长度 |

**导出**

| 导出 | 说明 |
|-|-|
| `atlas_on_event(name_handle: i64, payload_handle: i64) -> i32` | 事件回调；`name`=事件 ID（如 `mcdr.general_info`），`payload`=载荷文本。返回 0 成功、非 0 为插件错误码 |
| `atlas_on_command(name_handle: i64, args_handle: i64, level: i32, source_handle: i64) -> i32` | 命令回调；`name`=**完整触发词**（如 `!!pb`、`@foo`、`@@bar`），`args`=触发词之后的原始参数文本，`level`=调用者权限等级，`source`=`console` 或玩家名。返回 0/非 0 同上 |
| `atlas_on_load() -> i32`、`atlas_on_unload() -> i32` | 可选：加载/卸载回调 |
| `atlas_on_complete(name_handle: i64, args_handle: i64) -> i32` | 可选：动态命令补全；`name`=完整触发词、`args`=触发词之后的参数前缀；候选经 `reply` 返回；导出时优先于静态 spec 候选（返回空 = 明确无候选），未导出/失败回退 spec |
| `atlas_on_timer(task_id: i32, payload_handle: i64) -> i32` | 可选：定时任务回调（`atlas.schedule`）；`payload` 为注册时传入文本；返回 0 成功，非 0/失败记 `stage="task"` |
| `atlas_on_gate(name_handle: i64, context_handle: i64) -> i32` | 可选：阻塞型事件裁决（需 manifest `gate.decide`）；`0` 放行、`1` 拒绝、`2` 弃权，其它值按失败（`stage="gate"`）；仅在模块/默认 gate 放行后追加裁决，任一插件拒绝即拒绝 |

- `atlas_on_event` 与 `atlas_on_command` **至少导出其一**（纯事件或纯命令插件皆可）；都没有则加载失败。
- **句柄**在单次回调内有效（每次回调前清空）：事件回调占 2 个（0=name、1=payload），命令回调占 3 个（0=name=完整触发词、1=args、2=source），动态补全占 2 个（0=trigger、1=args_prefix），定时任务占 1 个（0=payload），裁决占 2 个（0=event、1=context）。大 payload 可经 `handle_read` 分块读取，不必一次拷入。
- 事件载荷文本（兼容原型）：`none`、`info:<message>`、`player:<name>`、`text:<text>`、`plugin:<id>`。**新插件请用 `atlas.event_field` 读取结构化字段**（见下），不必解析前缀。
- **完整触发词与命名空间**：触发词 = `prefix + name`；`prefix` 1–16 字节、非空、无空白/控制字符（允许任意其它字符，如 `!!`、`@`、`@@`、`#`）；`name` `[a-z][a-z0-9_]*`、1–32；触发词 ≤64 字节；**大小写敏感、整词精确**（触发词后须为空白或行尾）。保留命名空间：`!!atlas*`（含 `!!atlas`、`!!atlasfoo`）、旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`/`!!mcdr*`）、精确 `!!help`；`!!` 前缀下的其它内置顶层名（`status`/`reload`/`permission`/`plugin`/`server` 等）**不再保留**（内置只认 `!!atlas <子命令>`）。重名按完整触发词：`@foo` 与 `@@foo`、`!!pb` 与 `@@bar`、`!!pb` 与 `!!atlas` 互不冲突（后者不可注册）。
- **结构化事件字段**（`atlas.event_field`）：在 `atlas_on_event` 回调中读取当前事件载荷——`kind`（`none`/`info`/`player`/`plugin`/`text`）、`info.raw`、`info.message`、`info.source`（`server`/`user`）、`info.player`（Info 关联玩家，无则 `-1`）、`player.name`、`plugin.id`、`text.value`；与载荷类型不匹配的字段返回 `-1`；事件回调外（如 `atlas_on_load`）一律 `-1`。读取方式与 `config_get` 相同（可先 `out_ptr=0,out_len=0` 查长度；缓冲不足不写入仅返回长度）。
- **权限查询**（`atlas.permission_level`）：需 manifest 声明 `permission.read`；`name` 为 `console`（owner 4）、`plugin:<id>`（owner 4）、`remote:<principal>`（按映射主体查 `permission.yml`）或玩家名（按 `permission.yml`，未列出取 `default_level`）；返回 0–4。权限不足返回 `-2` 并记 `stage="permission"` 违规（不自动禁用）；尚未注入权限快照返回 `-3`。CLI `run` 主循环每轮把最新权限快照同步给插件（`!!atlas permission ...`/`reload permission` 后无需重载插件即可见）；`cmd` 启动时注入当前快照。
- **事件订阅**（`atlas.subscribe`）：在 `atlas_on_load`（或任意回调）中声明订阅模式——精确事件名（如 `mcdr.general_info`）、`*`（全部）或尾部通配（`mcdr.*`、`mcdr.player_*`）；多次调用累加（最多 64 个）。**未调用 `subscribe` 的插件接收全部事件**（向后兼容）；声明后，宿主只把匹配的事件分发给该插件（未匹配不计数、不调用回调）。`plugin info` 显示 `订阅：...` 或 `订阅：全部事件`。需 manifest 声明 `event.listen`，否则返回 `-3` 并记违规。
- **配置类型化值**：`config_get_int`/`config_get_bool`/`config_set_int`/`config_set_bool` 读写 YAML `Int`/`Bool`（`config_set` 仍写字符串）；`config_get_int` 也接受可解析为整数的字符串、`config_get_bool` 也接受 `"true"`/`"false"`；写入带类型的值会替换原键值类型（例如字符串 `"42"` 变为整数 `42`）。
- **配置默认值**：manifest 的 `config:` 映射在加载时合并进 `config/<plugin_id>/config.yml`（仅补缺失键、已有值保留并写回）；合并发生在 `atlas_on_load` 之前；读写/解析失败会使加载失败。
- **配置存储**：每插件配置在 `config/<plugin_id>/config.yml`（MCDR 原位插件数据目录；YAML 子集，原子写，由 `atlas-cli` 自动注入配置根）。键为点分路径（每段 `[A-Za-z0-9_-]+`、最多 8 层、总长 ≤128），值为 UTF-8 字符串（≤64 KiB，写入即持久化）；`config_get` 可先以 `out_ptr=0, out_len=0` 查询长度再二次读取（缓冲不足不写入）。`config.get("nested.host")` 这类嵌套键会被写成嵌套映射；`config_get`/`config_get_int`/`config_get_bool` 读取标量（对象/数组/`Null` 返回 `-1`）；对象/数组用 `config_get_json`/`config_set_json` 读写、`config_remove` 删除。未声明 `config.read`/`config.write` 的调用返回 `-3` 并记 `stage="permission"` 违规（`plugin info`/`[plugin]`/`node.error@v1` 的 `NP.node.plugin_permission_denied` 可见；不触发自动禁用）。
- 命令权限：调用者等级 ≥ 注册时声明的 `level` 才执行；**控制台=owner(4)**，游戏内玩家按 `permission.yml`（`level` 等级与内置命令一致：`guest`/`user`/`helper`/`admin`/`owner`）。权限不足时回复 `[MCDR] 权限不足：命令 `<trigger>` 需要 <level> (<n>) 权限`（`<trigger>` 为完整触发词，如 `@@bar`）。插件命令不经过 `!!atlas` 根 admin 门：level 0–2 的插件命令低权限玩家可用。
- **命令参数规格与补全**（`atlas.set_command_args_with_prefix(prefix, name, spec)`；旧 ABI `set_command_args(name, spec)` 默认前缀 `!!`）：在 `register_command*` 之后调用，声明形如 `<player> [count:1|2|3]` 的规格——`<name>` 必填、`[name]` 可选、`name:a|b|c` 为带补全候选（候选仅作建议，**不强制校验取值**；参数按空白分隔，不支持引号/转义）。宿主据此：按完整触发词校验归属/存在性；校验参数数量（过少/过多 → `参数错误：...；用法 `<trigger> <usage>``，不调用回调）；在 `!!help` 与 `plugin info` 显示完整触发词与用法（如 `@foo <who> [times]`、`!!give <player> [count]`）；`PluginControl::plugin_suggest(trigger, args_prefix)` 返回当前输入位置的候选；`BuiltinCommands::suggest_with_plugins`：输入 `!!` 补 `!!pb` 等完整触发词（含内置 `!!atlas`）、`@`/`@@` 补对应前缀触发词、`!!atlas ` 只补内置子命令不出现插件子命令、触发词后接空白/参数补参数候选；插件导出 `atlas_on_complete` 时优先用动态候选（为空/失败回退静态 spec；CLI 当前无交互式 Tab 补全，API 供宿主/前端/测试使用）。非法规格 ABI 返回 `-2`（插件侧可处理）；语法合法但命令未注册或不属于该插件时，宿主记录 `stage="command"` 失败并忽略该规格。
- 回复行由内置命令层加 `[MCDR] ` 前缀输出/回给玩家（游戏内经 `tell`）。
- 配额与故障：宿主默认（`WasmRuntimeConfig`；CLI 用默认值）内存 64 MiB、fuel 50,000,000/次、epoch tick 5 ms + deadline 4、栈 512 KiB、句柄 64、并发实例 1；插件可在 manifest `limits` 声明更低值（超过宿主上限拒绝加载；FR-PLG-15）；生效配额按插件保存；实例化阶段同额度。trap（`OutOfFuel`/`Interrupt`/`StackOverflow`/`UnreachableCodeReached` 等）或非零返回码 → 记录失败；**trap 后下一次回调前惰性重建实例**；**连续 3 次事件失败自动卸载（禁用）**（`FailurePolicy` 默认 3，`plugin load`/`reload` 可重试）。
- Rust 特别注意：`panic!` 在 wasm32 上以 `unreachable` trap 结束（`UnreachableCodeReached`，含 backtrace），由宿主隔离；不要依赖 unwind。`std`（`format!`/`Vec` 等）可用；Rust cdylib 的 `(start)` 构造器由宿主在实例化阶段执行（已有 fuel 预算）。

**最小 Rust 示例**（完整见 `spike/rust-plugin/plugin/src/lib.rs`）：

```rust
#[link(wasm_import_module = "atlas")]
extern "C" {
    fn log(level: i32, ptr: i32, len: i32) -> i32;
}

#[no_mangle]
pub extern "C" fn atlas_on_event(_name: i64, _payload: i64) -> i32 {
    let msg = b"hello from rust plugin";
    unsafe { log(0, msg.as_ptr() as i32, msg.len() as i32) };
    0
}
```

构建与自测（`spike/rust-plugin` 是独立 workspace）：

```powershell
cargo build --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin `
    --target wasm32-unknown-unknown --release
# 产物：spike/rust-plugin/target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm
cargo run --manifest-path spike/rust-plugin/Cargo.toml -p atlas-rust-plugin-harness -- `
    spike/rust-plugin/target/wasm32-unknown-unknown/release/atlas_rust_plugin.wasm
```

### 5.3.1 用 `atlas-plugin-sdk` 写 Rust 插件（薄封装，推荐起点）

`crates/atlas-plugin-sdk` 把 `atlas.*` host API 封装为 Rust 惯用接口；`spike/rust-plugin` 示例即基于 SDK（可对照裸 ABI 版）。在插件 `Cargo.toml` 加依赖（路径按实际位置调整）：

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
atlas-plugin-sdk = { path = "../../crates/atlas-plugin-sdk" }
```

```rust
use atlas_plugin_sdk as atlas;

atlas::atlas_on_load!(|| {
    // 完整触发词 = prefix + name：`!!` + `hello` → `!!hello`
    atlas::register_command("!!", "hello", "say hello", 0);
    atlas::log_info(&format!("greeting={:?}", atlas::config_get("greeting")));
});

atlas::atlas_on_event!(|event| {
    atlas::log_info(&format!("event {} -> {}", event.name, event.payload.describe()));
});

atlas::atlas_on_command!(|command| {
    vec![format!("hello {} (args={})", command.source, command.args)]
});
```

- 导出宏：`atlas_on_event!`/`atlas_on_command!`/`atlas_on_load!`/`atlas_on_unload!`/`atlas_on_complete!`/`atlas_on_timer!`/`atlas_on_gate!`（生成 `atlas_on_*` 导出；前五个返回 0，`atlas_on_gate!` 返回 0/1/2；闭包不捕获外部变量，需要状态用 `static`）。
- 类型：`Event`/`EventPayload`/`Info`/`InfoSource`/`Command`/`PermissionLevel`/`LogLevel`；`EventPayload::describe()` 输出兼容文本格式（`none`/`info:<msg>`/…）。
- 函数：`log`/`log_info`/`log_warn`/`log_error`、`register_command(prefix, name, description, level)`、`set_command_args(prefix, name, spec)`、`reply`、`config_get`/`config_set`/`config_get_int`/`config_get_bool`/`config_set_int`/`config_set_bool`/`config_get_json`/`config_set_json`/`config_remove`、`permission_level`/`permission_set`、`event_field`、`subscribe`/`event_cancel`、`now_ms`、`schedule`/`cancel_task`、`server_write`、`read_handle`/`read_handle_string`。`Command.name` 为**完整触发词**（如 `!!pb`、`@foo`），`Command.args` 为触发词之后的原始参数文本。
- 构建：`cargo build --target wasm32-unknown-unknown --release`（SDK 自身也可在宿主机 `cargo test -p atlas-plugin-sdk` 运行纯逻辑单元测试）。
- 仍可直接使用裸 ABI（`#[link(wasm_import_module = "atlas")]` + `#[no_mangle] extern "C"` 导出）；SDK 只是薄封装，不改变 ABI。

### 5.3.2 P0 原生能力（时钟/服务端写入/权限写入/定时任务/事件取消与裁决/配置 JSON/动态补全/失败持久化）

以下能力为 2026-12 新增（**只新增导入/导出与权限，旧插件不受影响**）；错误码约定：`-1` 缺失/不在上下文、`-2` 参数/格式非法、`-3` 权限不足（记录 `stage="permission"` 违规）、`-4` 存储/IO 不可用。

- **时钟**：`atlas.now_ms() -> i64`（Unix 毫秒，无权限）。无单调时钟/时区；测试可容忍范围断言。
- **服务端写入**：`atlas.server_write(line)`（需 `server.write`）。仅入队（`0`）；控制循环在命令/事件/定时任务后把队列写入服务端 stdin；服务端未运行/写入失败回显 `[MCDR] 插件 `<id>` 请求写服务端失败：...`；不产生 `mcdr.user_info`。
- **权限写入**：`atlas.permission_set(player, level)`（需 `permission.write`）。仅入队；控制循环更新权限并写回 `permission.yml`，回显 `[MCDR] 插件 `<id>` 设置 <player> 的权限等级为 <level> (<n>)，并写入 permission.yml`；`atlas-cli cmd` 中直接落盘并回显。写回与 `!!atlas permission set` 使用同一文件与格式（派生文件元数据行为一致）。
- **一次性定时任务**：`atlas.schedule(delay_ms, payload)`（需 `task.spawn`）→ 返回任务 ID；到期由控制循环 `tick` 调用 `atlas_on_timer(task_id, payload)`；`atlas.cancel(task_id)` 取消尚未触发的任务（尽力而为）。约束：`delay_ms` 0–86,400,000、payload ≤4096 字节、单次回调 ≤32 个、单插件待触发 ≤64；**一次性**（无周期/异步/线程）；回调失败/panic 记 `stage="task"`（计入 `event_failure_lines`、`!!help` 的 `插件任务/裁决失败` 摘要、`[plugin]` 与 `node.error@v1`）；插件卸载/禁用/重载时清理其任务。
- **动态命令补全**：插件导出 `atlas_on_complete(name_handle, args_handle) -> i32`，在回调中用 `atlas.reply` 返回候选。`suggest_with_plugins` 调用 `plugin_suggest` → 宿主优先使用动态候选（`Some(vec![])` = 明确无候选）；未导出时回退静态 spec 候选；回调失败记 `stage="command"` 并回退 spec。
- **事件修改（P8）**：`event_set_payload(text)`（空串→`None`；≤8192 字节）或 `event_set_info_message(text)`（仅 `Info` 载荷；保留 raw/source/player；≤8192 字节）；均需 `event.listen` 且仅事件回调内有效（不在事件回调 `-1`、超长 `-2`、缺权限 `-3` 记 `permission` 违规）。插件转发监听器优先级 **500**（先于默认 1000 的 CLI 打印、日志采集等内置监听器），因此修改对后续插件与内置监听器都可见；`Event.payload` 保留原始值，`Event.effective_payload()` 为生效值。
- **事件取消（全局）**：`atlas.event_cancel()`（需 `event.listen`，仅事件回调内有效）。停止当前事件对**后续插件**与**后续事件总线监听器**的分发（插件转发优先级 500，CLI 打印/日志采集等在 1000，故被跳过；优先级 <500 的监听器已执行、模块上报/副作用不回滚）；控制循环回显 `[MCDR] 插件 `<id>` 取消了事件 `<event>` 的后续插件分发`；`plugin info`/`!!help` 不把取消计为失败；`DispatchReport.cancelled` 标记取消。
- **阻塞型事件裁决**：插件导出 `atlas_on_gate(name_handle, context_handle) -> i32` 并声明 `gate.decide`；`0` 放行、`1` 拒绝、`2` 弃权。`run` 的组合 gate 先询问原 gate（模块 `LinkGate` 或默认 `AlwaysAllow`）：原 gate 拒绝 → 直接拒绝；原 gate 放行后按加载顺序询问插件，任一拒绝 → 拒绝；全部放行/弃权 → 放行。插件**不能绕过模块拒绝**。非法返回码/失败/panic 记 `stage="gate"` 并沿用原 gate 结果；未声明 `gate.decide` 的插件 `atlas_on_gate` 不会被调用。`context` 为 `server_start_command=...` 等原 gate 上下文。
- **配置 JSON/删除**：`config_get_json` 返回任意值为 JSON 文本（≤64 KiB）；`config_set_json` 接受 JSON 子集（对象/数组/字符串/数字/布尔/null；≤64 KiB、嵌套 ≤32 层）；`config_remove` 删路径键（`0` 成功、`-1` 不存在）。`config_get` 等标量接口保持原语义（对象/数组返回 `-1`）；JSON 非有限浮点序列化为 `null`。
- **周期任务（P1）**：`atlas.schedule_every(interval_ms, payload)`（需 `task.spawn`）；与一次性任务共用任务 ID 空间与 `atlas_on_timer`；触发后按 `interval_ms` 重新排期，直到 `cancel` 或插件卸载/禁用/重载；单插件待触发上限仍为 64（周期任务占 1 个名额）；回调失败/panic 记 `stage="task"` 但**不会**自动停掉周期任务（仍按间隔继续触发；插件可自行 `cancel` 或由自动禁用清理）。无异步/线程/后台执行。
- **运行时快照（P1）**：`atlas.server_status(out, out_len)` / `atlas.online_players(out, out_len)` 读取宿主快照（`RuntimeSnapshot { server_running, server_pid, online_players }`）；`run` 主循环每轮用 `NodeController` 当前状态同步（权限快照同理）；`cmd` 中快照为默认值（未运行/无 PID/无玩家）。无权限要求；快照最多滞后一轮主循环（在 `start_server` 前或同轮事件中读到旧值属正常）。在线玩家名来自节点已解析的玩家进出（`handler: vanilla`）。
- **事件时间（P1）**：`atlas.event_time_ms() -> i64` 在 `atlas_on_event` 内返回宿主接收该事件的 Unix 毫秒（`-1` 表示不在事件回调）；与 `now_ms()` 的区别是它在事件分发期间固定。
- **生命周期事件派发（P1）**：`mcdr.plugin_loaded` / `mcdr.plugin_unloaded` 在插件加载/卸载（含 reload、reconcile、disable、自动禁用）后派发给已加载插件，payload 为 `plugin:<id>`（`EventPayload::Plugin { id }`）；`mcdr.mcdr_start` 在 `run` 启动、插件加载与事件转发就绪后、服务端启动前经事件总线派发（payload `none`）。插件用 `atlas_on_event`/`subscribe` 接收；`atlas_on_load`/`atlas_on_unload` 仍是加载/卸载回调本身。自动禁用时先记录 `disable` 失败再派发 `mcdr.plugin_unloaded`（可能触发其他插件事件失败/自动禁用）。
- **插件私有 KV 存储（P2）**：`store_get_json`/`store_set_json`/`store_delete`/`store_keys`（权限 `storage.read`/`storage.write`）。落盘 `<node>/data/<plugin_id>/store.json`（JSON 对象；`PluginHost::with_data_dir`，CLI `run`/`cmd` 传 `<node>/data`）；键 `[A-Za-z0-9_.:-]{1,64}`；单值 ≤64 KiB；单插件 ≤256 键、总量 ≤1 MiB（超限 `-5`）；原子写（临时文件 + rename）；不存在视为空存储；文件损坏/IO 失败 `-4`。与 `config/<id>/config.yml` 独立（用户配置 vs 插件私有数据）；`cmd` 中同样可读写并持久化。**不提供**跨插件共享命名空间/文件访问/HTTP。
- **自定义事件（P3）**：`register_event(name)`（需 `event.listen`）注册事件名；`emit_event(name, payload)`（需 `event.listen`）排队派发；宿主在回调后校验 `event` 阶段（内置/保留前缀/非法名/超过 256 个/未注册）并交控制循环经事件总线派发（`EventPayload::Text(payload)`；`event_field(text.value)`；payload 文本 `text:<payload>`）。事件总线对自定义事件使用**兜底监听器**（`EventBus::register_fallback`）：内置/`atlas.*` 事件只走定向监听器，自定义事件同时走定向监听器与兜底监听器（CLI 打印优先 1000，插件转发 2000）。单次回调最多入队 32 条、单轮控制循环最多派发 64 条（超出提示并丢弃）；插件事件互相派发会在同一轮内循环派发直至清空/上限。`atlas.event_cancel` 在自定义事件中同样只阻止后续插件；`cmd` 中 `emit_event` 不派发（`atlas-cli cmd: ... 自定义事件 ... 在 cmd 中不派发`）。事件名注册在进程内有效（不随插件卸载回收；上限 256）。
- **沙箱文件（P4）**：`file_write`/`file_read`/`file_delete`/`file_list`（权限 `files.read`/`files.write`）；根目录 `<node>/data/<plugin_id>/files/`（与 KV 同 data 目录，`PluginHost::with_data_dir`，CLI `run`/`cmd` 注入 `<node>/data`）。路径为相对路径：以 `/` 分隔 1–8 段，每段 1–64 字节 `[A-Za-z0-9_.-]`，禁止 `.`/`..`/空段/绝对路径/反斜杠；`file_write` 原子写（`*.tmp` + rename）并自动建父目录；`file_delete` 仅删文件（目录返回 `-2`）；`file_list` 仅列一层、最多 256 项、按名排序，条目 `{"name","type":"file"|"dir","size"}`（目录 size=0）；单文件 ≤1 MiB、单插件 ≤512 文件、总量 ≤8 MiB（写配额 `-5`）；缺失/损坏/IO 分别 `-1`/`-4`；`cmd` 中同样可读写并持久化。**不提供**沙箱外文件系统访问、符号链接追踪或目录递归删除。
- **玩家信息（P5）**：`player_info(name)` 返回 `{"name","uuid","online"}`；`RuntimeSnapshot.player_uuids` 由 CLI 主循环从服务端工作目录的 `usercache.json` 读取（最多每 1 秒刷新一次；名称按小写建索引），在线状态来自快照 `online_players`（大小写不敏感匹配；玩家加入/离开由 `handler: vanilla` 日志解析更新，最多滞后一轮主循环）；`cmd` 中为默认快照（`uuid:null`、`online:false`）。Player 名称 1–32 字节且无空白/控制字符。**不提供**玩家权限查询或玩家处置（kick/ban/tell 等用 `server_write` 发服务端命令）。
- **权限变更事件（P6）**：`permission.yml` 生效内容变化时，宿主 `set_permissions` 比较旧/新快照并排队一条 `atlas.permission_changed`（`EventPayload::Text` JSON：`{"default_level":"user","default_changed":false,"players":[{"name":"Alice","level":"admin"}]}`；`players` 仅列生效等级变化者、按名排序；`default_changed` 表示默认等级变化）。`run` 主循环在权限同步后由控制循环经事件总线派发（CLI 打印 `[event] atlas.permission_changed | <json>`；插件按 `subscribe`/`on_event` 接收；`event_field("text.value")` 可得完整 JSON；`event_cancel`/`event_time_ms` 同样适用）。触发来源：插件 `permission_set`（应用后下一轮主循环）、`!!atlas permission ...`、`reload permission` 等导致权限快照变化的操作。初始快照（`with_permissions`/`prime_permissions`）不产生事件；相同权限重复同步不产生事件；`cmd` 不派发（无控制循环）；每次变化最多派发 32 条（正常一次变化一条）。事件进入 `events::ATLAS_EVENTS`，也可被自定义事件订阅匹配（`atlas.*`）。
- **HTTP 客户端（P9）**：`http_request(method, url, headers, body, out, out_len)`（需 `http.request`）；仅明文 `http://host[:port]/path`（HTTPS/重定向/代理不支持；IPv6 字面量不支持）；主机允许列表来自 `config.yml` 的 `http_allowed_hosts`（逗号分隔，小写匹配 `host`/`host:port`/`*`；默认空 = 全部拒绝；`run`/`cmd` 均注入）；同步阻塞（连接/读/写超时 5s；在事件/命令/`on_load`/定时任务回调中调用会阻塞该回调）；请求体 ≤64 KiB、响应体 ≤256 KiB、临时输出缓冲建议 ≥512 KiB（不足 `-6`）；响应 JSON `{"status","headers","body"}`（`headers` 为小写键对象；chunked 自动解码）；不改写/不保存 cookie；`on_load` 中调用会延迟加载（阻塞）；无取消/流式/异步。
- **异步/后台 HTTP（P11）**：`http_request_async(method, url, headers, body)`（需 `http.request`；仅 http(s):// 且主机在 `http_allowed_hosts`；每回调 ≤4）；`0` 入队后由后台线程执行（独立于主循环；超时 5s；请求 ≤64 KiB、响应 ≤256 KiB）；完成时由控制循环 `service_background` 向发起方**直接投递** `atlas.http_response` 事件（`EventPayload::Text` JSON `{"id":N,"ok":true,"response":{...}}` 或 `{"id":N,"ok":false,"error":"...","code":-4}`；不经事件总线、不打印 `[event]`；受订阅过滤：无订阅或匹配 `atlas.http_response`/`atlas.*`/`*`；`atlas_on_event` 接收；`event_field(text.value)` 得 JSON）；`cmd` 不处理；无取消/无并发硬上限（每回调 ≤4；主循环每轮轮询）。
- **HTTPS（P12）**：`http_request` / `http_request_async` 支持 `https://`；由系统 `curl` 执行（TLS 校验/代理交给 curl；不跟随重定向；无 curl 或网络/解析失败返回 `-4`；主机仍须在 `http_allowed_hosts`；仍为阻塞/后台线程语义）；无内建 TLS 实现（HTTPS 经系统 curl）；无自定义 CA 配置（沿用系统/curl 环境）。
- **沙箱外文件（P12）**：`file_read_external`/`file_write_external`/`file_delete_external`/`file_list_external`（权限 `files.external`；`KNOWN_PERMISSIONS` 17 项）；仅允许 `file_allowed_roots`（`config.yml` 逗号分隔绝对路径；`run`/`cmd` 注入）内；插件传入绝对路径且不得含 `..`；读取/列表/删除先 `canonicalize` 目标、写入 `canonicalize` 父目录并校验目标（防符号链接逃逸）；不在允许目录返回 `-5`；单文件 ≤1 MiB、列表 ≤256 项；无总配额；写要求父目录已存在（不自动建目录）；不提供递归删除/目录复制/glob。
- **库插件（P13）**：插件只需导出 `atlas_on_event`/`atlas_on_command`/`atlas_on_rpc` 之一；库插件可仅导出 `atlas_on_load`（`rpc_export`）+ `atlas_on_rpc`（无事件/命令），作为普通插件参与 `dependencies` 拓扑加载；`reload_changed`/`reload`/`reloadall` 热重载后 `rpc_methods` 重置并由 `on_load` 重新导出，调用方无需重启；库调用走 P10 RPC（无 `.wasm` 组件模型/共享内存/直接链接；无独立版本解析器，依赖约束复用插件依赖解析）。
- **插件间 RPC（P10）**：目标插件在 `atlas_on_load` 调 `rpc_export(method)`（需 `rpc.export`；≤64 方法/回调）并导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（`0` 成功；用 `atlas.reply` 返回结果，多行以 `\n` 连接；非 0/失败返回错误）；调用方调 `call_plugin(target, method, payload)`（需 `rpc.call`；payload ≤8192；≤16 调用/回调；`0` 入队）。控制循环处理队列（单轮 ≤32 条）调用目标 `atlas_on_rpc`，再把 `atlas.rpc_reply` 事件（`EventPayload::Text` JSON `{"id":N,"from":"target","ok":true,"payload":"..."}` 或 `{"id":N,"from":"target","ok":false,"error":"..."}`）**直接投递**给调用方插件（不经事件总线；不打印 `[event]`；受订阅过滤：无订阅或匹配 `atlas.rpc_reply`/`atlas.*`/`*`；`atlas_on_event` 接收；`event_field(text.value)` 得 JSON）。目标未加载/方法未导出/回调失败 → 错误回复 + `[MCDR] 插件 RPC 调用失败（...）`；`rpc_methods` 在加载/重载时重置（`on_load` 重新导出）；`cmd` 不处理 RPC 队列。RPC 为**同步分步**处理，非并发；嵌套调用在后续循环/下一轮处理；无超时（目标回调受 fuel/epoch 配额约束）。
- **插件间 RPC（P10）**：目标插件在 `atlas_on_load` 调 `rpc_export(method)`（需 `rpc.export`；≤64 方法/回调）并导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（`0` 成功；用 `atlas.reply` 返回结果，多行以 `\n` 连接；非 0/失败返回错误）；调用方调 `call_plugin(target, method, payload)`（需 `rpc.call`；payload ≤8192；≤16 调用/回调；`0` 入队）。控制循环处理队列（单轮 ≤32 条）调用目标 `atlas_on_rpc`，再把 `atlas.rpc_reply` 事件（`EventPayload::Text` JSON `{"id":N,"from":"target","ok":true,"payload":"..."}` 或 `{"id":N,"from":"target","ok":false,"error":"..."}`）**直接投递**给调用方插件（不经事件总线；不打印 `[event]`；受订阅过滤：无订阅或匹配 `atlas.rpc_reply`/`atlas.*`/`*`；`atlas_on_event` 接收；`event_field(text.value)` 得 JSON）。目标未加载/方法未导出/回调失败 → 错误回复 + `[MCDR] 插件 RPC 调用失败（...）`；`rpc_methods` 在加载/重载时重置（`on_load` 重新导出）；`cmd` 不处理 RPC 队列。RPC 为**同步分步**处理，非并发；嵌套调用在后续循环/下一轮处理；无超时（目标回调受 fuel/epoch 配额约束）。
- **SDK 模板工程**：`examples/plugin-template/`（Rust + `atlas-plugin-sdk`；`manifest.yml` + `src/lib.rs` + README）；构建：`rustup target add wasm32-unknown-unknown`、`cargo build --release --target wasm32-unknown-unknown`，产物复制为 `plugins/template_demo/plugin.wasm`；已用 `cargo check --manifest-path examples/plugin-template/Cargo.toml --target wasm32-unknown-unknown` 验证；同时修复 SDK `PermissionLevel::as_u8`（wasm32 构建失败）。
- **CBOR 结构化载荷（P15）**：`cbor_from_json`/`cbor_to_json`（无权限；JSON 子集 ↔ CBOR；≤8192 字节；字节串/非文本映射键在 `cbor_to_json` 返回 `-2`）；`emit_event_cbor(name, cbor)`（需 `event.listen`；事件名须先 `register_event`；校验 CBOR 合法；经自定义事件总线派发，`EventPayload::Cbor`）；订阅/事件字段：`kind=cbor`、`cbor.hex`（小写十六进制）、`cbor.byte_length`、payload 文本 `cbor:<hex>`（CLI 打印 `[event] name | cbor:<hex>`；`event_field` 在事件回调内可读）；文本与 CBOR 自定义事件共用单回调 ≤32 条与单轮 ≤64 条上限；`cmd` 不派发。CBOR 子集编解码在 `atlas-core::cbor`（`atlas-link::cbor` 保持 re-export）。SDK `EventPayload::Cbor` 与 `cbor_from_json`/`cbor_to_json`/`emit_event_cbor`。
- **系统信息（P16）**：`sysinfo(out, out_len)`（需 `system.read`；宿主 `sysinfo` 0.31 采集；返回 JSON，字段见上表）；CPU 全局占用为宿主节点机器整体值（非游戏服务端进程单独统计），需 ~100ms 二次采样（同步阻塞）；`load_average` 在 Windows 上通常为 0；`node.pid/version` 为 atlas-cli 宿主进程；`run`/`cmd` 均可用；每次调用重新采集（无缓存）；不含磁盘/网络/GPU/每进程明细（可按需扩展）。
- **失败记录持久化**：`PluginHost::with_failure_store(path)`（CLI 固定为 `.atlas/state/plugin-failures.log`）。每行 `stage\tplugin_id\tmessage`（`\`/`\n`/`\r`/`\t` 转义），原子写回，最多保留最近 200 条；启动时加载历史记录并计入 `historical_failure_count()`，`run` 不重复打印/上报历史失败，但 `plugin info`/`!!help` 可见；`cmd` 每次运行同样加载并追加。

### 5.4 安装/使用一个插件（开发形态 → `.atlas`）

```powershell
# 1) 开发形态：plugins\demo\manifest.yml + plugins\demo\plugin.wasm
#    直接 run 即可加载（见 §2.3）；先校验：
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\demo

# 2) 打包为单文件 .atlas（默认输出 <源目录>.atlas）
atlas-cli --developer-mode plugin pack D:\mc-atlas\plugins\demo --output D:\mc-atlas\plugins\demo.atlas
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\demo.atlas

# 3) 使用：把 .atlas 放 plugins\ 后 run（或 run 中 !!atlas plugin reloadall）
```

开发目录与 `.atlas` 走同一套 manifest/权限校验；`.atlas` 是单文件（`ATLASP01` 未签名 / `ATLASP02` 已签名）。

### 5.5 签名、信任根与校验策略（原型）

- 签名算法 Ed25519；签名覆盖 manifest（规范 YAML）+ 载荷；`expires_at=0` 表示永不过期；允许 300 s 时钟偏差。
- 签发：

```powershell
# 密钥文件格式：atlas-node-key-v1 + 64 位十六进制种子（可复用 .atlas\keys\node.key 或独立密钥文件）
atlas-cli --developer-mode plugin sign D:\mc-atlas\plugins\demo `
    --key D:\mc-atlas\.atlas\keys\node.key `
    --output D:\mc-atlas\plugins\demo.signed.atlas `
    --expires-at 0
# 输出：signed: ...、public_key: <64 hex>、trust entry: trusted <64 hex>
# 省略 --output 时默认：开发目录 → <源目录>.signed.atlas；xxx.atlas → xxx.signed.atlas
```

- 信任根/吊销列表（纯文本，`#` 注释；本地文件或 URL 内容相同）：

```text
# trust.txt
trusted <64位hex公钥>
revoked <64位hex被吊销公钥>
```

- 校验策略 `off | warn | enforce`（**默认 `warn`**；FR-PLG-16 默认级别待定稿）：`off` 不校验；`warn` 未签名/不受信任/无效时告警但加载；`enforce` 要求签名有效且公钥在信任根中，否则拒绝加载（记录加载失败）。可在 `config.yml` 配 `signature_policy`，或 CLI `--signature-policy` 覆盖。
- 校验顺序：验签 → 吊销 → 过期 → 签发时间偏差 → 信任根；`expires_at` 过期与 `signed_at` 超前（>300 s）均拒绝（`expired`/`not_yet_valid`）。
- **信任根配置**：`config.yml` 的 `trust_file` 与 `revocation_file`（本地文件或 `http(s)://` URL；相对路径相对节点目录）；CLI `--trust`/`--revocation` 覆盖配置。
- **拉取与缓存（FR-PLG-16）**：URL 来源经系统 `curl` 拉取（超时 5s、≤256 KiB），缓存到 `<节点>/.atlas/cache/{trust|revocation}-<哈希>.txt`，同目录 `*.meta` 记录拉取时间；`trust_cache_ttl_seconds`（默认 3600；0=总是重新拉取）内命中缓存不再请求；拉取失败时若已有缓存则回退旧缓存并告警（继续校验），无缓存则启动/校验失败；信任根与吊销列表合并，吊销优先。`plugin validate` 支持 `--revocation`、`--cache-dir`、`--trust-cache-ttl`。
- 使用：

```powershell
# 配置优先（config.yml），或 CLI 覆盖
atlas-cli run --dir D:\mc-atlas --signature-policy enforce --trust D:\mc-atlas\trust.txt
atlas-cli cmd --dir D:\mc-atlas --signature-policy enforce --trust https://example.invalid/trust.txt "!!atlas plugin reloadall"

# 离线校验（可带 URL 与缓存目录）
atlas-cli --developer-mode plugin validate D:\mc-atlas\plugins\demo.atlas --trust D:\mc-atlas\trust.txt --policy enforce
```

- `warn` 下的告警形如 `[MCDR] 警告：插件 `demo` 未签名（策略 warn，仍加载）`；`plugin info` 显示 `签名：未签名` 或 `签名：Ed25519 公钥 ...（签发时间/过期）`。
- 限制：URL 拉取依赖系统 `curl` 与网络；TTL 为固定值（无 ETag/条件请求）；无证书链/独立时间戳服务（`signed_at` 为签发时间字段）；独立签名密钥库与轮换未做。

### 5.6 插件生命周期与失败处理（速查）

| 操作 | 命令 | 行为 |
|-|-|-|
| 加载全部 | `!!atlas plugin reloadall`（`run` 启动时自动执行） | 按依赖顺序加载/重载/卸载启用插件；失败逐条报告并记入 `failures` |
| 同步变化 | `!!atlas reload plugin` | 卸载已移除/禁用者、重载有变化者、加载新增者；未变化保持实例；失败不阻止其他插件 |
| 加载单个 | `!!atlas plugin load <file>` | 依赖必须已加载；失败显示原因 |
| 卸载/禁用 | `!!atlas plugin unload/disable <id>` | 有已加载依赖者时拒绝；`disable` 还会改名为 `.disabled`；命令/监听器清理 |
| 重载单个 | `!!atlas plugin reload <id>` | 重载目标 + 已加载的依赖闭包（重新读盘） |
| 启用 | `!!atlas plugin enable <file.disabled>` | 原名恢复并加载（依赖未满足则启用成功但加载失败） |

- 查看失败：`!!atlas plugin info <id>` 的 `失败记录`/`最近错误`；`!!help` 末尾汇总 `插件命令注册/执行失败：N 条` 与 `最近命令失败：...` 摘要；`run` 控制台还会实时输出 `[plugin] 插件 `id` [stage] ...`（事件/命令/自动禁用；加载类失败随命令消息输出）。
- 连续失败：事件回调失败/panic 连续 3 次（默认）→ 自动卸载并记 `stage="disable"`；`!!atlas plugin load <file>` 或 `reload plugin` 可重试；成功后连续计数清零；`FailurePolicy { max_consecutive_failures, window_ms, backoff_ms }`（默认 `3/0/0`；通过 `PluginHost::with_failure_policy` 配置，CLI 暂未暴露开关）：`window_ms>0` 时距上次失败超过窗口先清零（时间窗），`backoff_ms>0` 时自动禁用后进入退避期，期内 `load`/`reload`/`reloadall` 等被拒（`plugin info` 显示 `退避剩余：N ms`），到期自动解除；`0` 表示关闭对应增强。
- 命令清理：卸载/禁用/重载/自动禁用时该插件的命令自动移除；重载后按 `atlas_on_load` 重新注册。
- 签名校验：在实例化/执行插件前进行；`enforce` 拒绝时记 `load` 失败。

---

## 6. 接入管理模块（`--link`）

```powershell
atlas-cli run --dir D:\mc-atlas --link 127.0.0.1:7000 --node-id node-1 --host-id host-a
```

- 节点身份：Ed25519 私钥 `.atlas\keys\node.key`（首次自动生成并打印 `[link] generated node key:`；存在则复用；损坏会报错不重生）；公钥打印 `[link] node public key: <hex>` 并随 Register 上报。**请备份 `.atlas\keys\`**（丢失需重新审批注册）。
- 连接/握手：Register → Hello → Challenge → Signed → SessionOk；重连按退避（指数 + 抖动，上限 60 s）；会话有效时 SessionResume，恢复被拒退回完整握手并重新注册。
- 心跳：10 s 间隔；首跳随会话建立立即发送；30 s 无心跳判降级、90 s 判离线并重连（`atlas-link` 默认值）。**心跳状态载荷（FR-MGR-02 原型）**：每跳携带状态快照（`node_pid`、`server_running`、`server_pid`、`players_online`、`plugins_loaded`、`plugins_installed`、`version`）与日志累计计数（`log_sent`/`log_dropped`/`log_filtered`/`log_errors`；丢弃计数上报随心跳，状态按 10 s 周期刷新；状态变更仍走 `node.status@v1` 推送）。
- 能力清单：Hello 上报 `console.command@1`、`console.server@1`、`console.reload@1`、`event.report@1`、`event.bridge@1`、`player.observe@1`、`gate.request@1`、`query.answer@1`（上述基础上 `log.report@1` 随 `log_report.enabled`；`file.read@1`/`file.write@1`/`file.upload@1` 随 `file_interface` 启用且白名单非空）、`log.report@1`（`log_report.enabled=true` 时）；当前 9/10，缺 `file.read@1`（`file.write@1`/`file.upload@1` 属 M1，不上报）。
- 阻塞型事件裁决：`mcdr.server_start_pre`、`mcdr.server_stop`、`mcdr.mcdr_stop` 走模块同步裁决（`--link` 时由 `LinkGate` 转发）；模块不可达/超时（默认 5000 ms）按本地默认策略**放行**，不阻塞启动；启动前最多等 1.2 s 首次连接结论；`gate.decided` 通知进入 outbox。
  - 输出：`[gate] mcdr.server_start_pre -> allow (source=module; deciders=[...])` 或 `source=local_default`（stderr）。
  - 裁决拒绝时：`server_start_pre` 拒绝 → 服务端不启动并退出 1；`server_stop` 拒绝 → 服务端继续运行；`mcdr_stop` 拒绝 → 节点继续运行。
- 外发事件/持久化：`gate.decided@v1`、`node.error@v1`、`node.result@v1`、`query.answer@v1`、`node.status@v1`、`node.resources@v1`（P2，FR-CAP-04）、`perm.written@v1`/`perm.applied@v1`/`perm.load_failed@v1`、`log.entry@v1` 经 outbox 发送、ACK 确认、断线重发、跨重启续传（`.atlas\state\outbox.cbor`）；P0 不丢弃，P1（日志条目）允许在队列/outbox 背压时丢弃。
- **节点错误上报（`node.error@v1`，P0）**：插件失败（事件回调/命令执行/自动禁用/加载/重载/启用/卸载/发现/依赖）映射为 `node.error@v1`：
  - 信封：`source.node_id`/`host_id`、`source.component=plugin:<id>`、`severity="error"`、`droppability="P0"`、ULID `event_id`、`idempotency_key=node.error:<event_id>`、`ts_event`=Unix 秒；
  - 载荷：`summary`（单行摘要）、`error_code`（`NP.node.plugin_event_failed`/`plugin_command_failed`/`plugin_disabled`/`plugin_load_failed`/`plugin_reload_failed`/`plugin_enable_failed`/`plugin_unload_failed`/`plugin_invalid`/`plugin_dependency_error`）、`plugin_id`、`stage`、`detail`；
  - 未建立会话时先入 outbox，恢复后补发；`--link` 之外不上报。
  - 注意：内置 `mcdr.*` 总线事件**不会**作为外发事件上报（M0 数据项限制；跨服/玩家事件由模块从日志条目提取，见下）。
- **节点状态变更（`node.status@v1`，P0，原型）**：链路线程在状态变化时上报（`[link] node status -> online|degraded|offline`，stderr）；`source.component=node`；`idempotency_key=node.status:<event_id>`；载荷：`state`、`summary`、`node_pid`、`server_running`、`server_pid`（运行中时）、`players_online`（来自 `vanilla` 日志 joined/left）、`plugins_loaded`、`plugins_installed`、`version`。首次观察到 `online` 才上报（启动时尚未连上的初始离线不报）；`online` 后失联/降级分别上报 `offline`/`degraded`；重连后再次 `online`。状态字段的周期刷新由 10 s 心跳帧携带的状态载荷承担（见上）；`offline` 通知在断线时入 outbox，重连后按序补发（可能先看到 `offline` 再看到 `online`）。
- **节点资源快照（`node.resources@v1`，P2，FR-CAP-04）**：仅在自监控超阈值时上报；`severity=info`、`droppability="P2"`、`source.component=node`、`idempotency_key=node.resources:<event_id>`；载荷：`summary`、`sampled_at`（Unix 秒）、`exceeded`（超阈值的资源字段名数组）、`node_pid`、`memory_rss_bytes`、`handle_count`、`disk_used_bytes`（平台不可采集时省略）、`log_report_queue_depth`、`link_outbox_depth`；字段沿用 FR-MGR-02 资源占用字段，不另立字段集；未建立会话时入 outbox 可续传（P2 可丢弃）。
- **自治模式（FR-XS-23 节点侧）**：模块不可达（非 `online`）累计达到 `autonomy.offline_downgrade_seconds`（默认 300s；0=不进入）后进入自治模式：输出 `[MCDR] 模块不可达已 X 秒（阈值 Y 秒），进入自治模式：...`（控制台 + `logs/MCDR.log`）并置指标 `atlas_autonomy_mode=1` 与 `atlas_autonomy_offline_seconds`；模块恢复 `online` 后退出自治并归 0。心跳阈值由 `autonomy.heartbeat_*` 配置并传给链路心跳状态机；状态变化输出 `[autonomy] 心跳降级/离线：...`。**权限变更延后应用**：`perm.apply@v1` 写入失败时进入待应用队列（只保留最新快照，旧待应用被覆盖并计数），约每 500ms 重试补写；补写成功输出 `[MCDR] 权限延后写入成功（version=...；按最新状态覆盖，撤销优先）` 并回报 `perm.written@v1`；整表覆盖保证最新快照中不存在的玩家被撤销，旧待应用不会回滚。远程指令积压/丢弃由 `remote_limits`（P33）承担；跨服消息缓冲/溢出沿用 outbox（P0/P1/P2）与日志队列，节点不另设第二套缓冲。
- **滥用防护（FR-XS-25）**：模块下行的全部远程动作在受理前经 `remote_limits` 判定（来源维度当前统一为 `module`）：先并发上限（当前动作 + 队列中待执行动作 > `max_concurrent` → `NP.limit.concurrency_exceeded`），再令牌桶速率限制（每来源 `burst` 容量、`rate_per_second` 补充；不足 1 令牌 → `NP.limit.rate_limited`）。超限**不执行**：审计 `result="denied"`、控制台/节点日志 `[MCDR] 远程指令被拒绝：<action>（速率超限|并发超限；source=module；error_code=NP.limit.*）`、回 `node.result@v1` 失败（`source.component=limit`、`related_event_id`=下行事件 ID、`error_code` 为上述之一）；未超限照常记 `accepted` 并执行。
- **模块下发的受控动作（原型）**：
  - `console.command@v1`（载荷 `{"command": "<服务端控制台命令>"}`；空/含换行/超 1024 字节被忽略并写 stderr 警告）→ 原样写入运行中服务端 stdin（不经过 `!!atlas` 解析、不产生 `mcdr.user_info`），打印 `[MCDR] 模块下发控制台命令：...`；
  - `console.server@v1`（载荷 `{"action": "start|stop|stop_exit|exit|restart|kill"}`）→ 执行 `!!atlas server <action>`（仍经 `mcdr.server_start_pre`/`server_stop`/`mcdr.mcdr_stop` gate 裁决）；
  - `console.reload@v1`（载荷 `{"target": "config|permission|plugins|all"}`）→ 执行 `!!atlas reload <target>`；
  - 结果统一以 `node.result@v1`（P0）回报：`source.component=console`、`idempotency_key=node.result:<event_id>`、载荷 `related_event_id`（= 下行事件的 `event_id`）、`result`（`success`/`failed`）、`summary`；失败带 `failure_reason`（消息摘要；控制台命令在服务端未运行时另带 `error_code=NP.console.server_not_running`）。**失败路径**：`console.command@v1` 为空/超 1024 字节/含换行 → `result=failed` + `error_code=NP.console.invalid_command`；`console.server@v1` 未知 action → `NP.console.unknown_action`；`console.reload@v1` 未知 target → `NP.console.unknown_reload_target`；控制台命令服务端未运行/写 stdin 失败 → `NP.console.server_not_running`/`NP.console.send_failed`；失败时同时打印 `[MCDR] 模块下发...失败：...`。
- **查询应答（`query.request@v1` → `query.answer@v1`，原型）**：模块下发 EVENT `query.request@v1`（载荷 `{"kind": "..."}`，`plugin_config` 另需 `"plugin_id"`）；节点回 `query.answer@v1`（P0；`source.component=query`；`idempotency_key=query.answer:<event_id>`；载荷 `related_event_id`、`kind`、`ok`、`answered_at_ms`（Unix 毫秒）、`summary`；成功带 `data`，失败带 `failure_reason` 与 `error_code`）。
  - `kind=runtime`：`data.server_running`、`server_pid`（运行中）、`players_online`、`online_players`、`plugins_loaded`、`plugins_installed`、`node_pid`、`version`；
  - `kind=startup_config`：`handler`、`server_start_command`、`server_stop_command`、`working_directory`、`plugin_directories`、`watchdog_threshold`、`log_report_*`（启用/上限/队列/速率/隐私过滤）；
  - `kind=plugins`：`plugins`（数组：`id`/`version`/`state`/`file_name`/`enabled`/可选 `error`）、`plugins_loaded`、`plugins_installed`；
  - `kind=plugin_config`：`plugin_id` 必填，`data` 含 `plugin_id` 与 `yaml`（`config/<id>/config.yml` 原文）；插件不存在 → `NP.bus.plugin_not_found`，无配置文件 → `NP.bus.plugin_config_missing`；
  - `kind=players`：`players_online`、`online_players`；未知 `kind` → `ok=false`、`error_code=NP.bus.unknown_query_kind`。
- **权限下发与生效回报（架构 §10 原型）**：
  - 下行 `perm.apply@v1`（EVENT；载荷 `version` + `owner`/`admin`/`helper`/`user`/`guest` 五列表；`version` 非空 ≤128 字节；名称非空 ≤64 字节；未知字段忽略；非法载荷忽略并写 stderr 警告）。节点**原子写入**派生 `permission.yml`（临时文件 + 重命名）：只覆盖五列表，保留现有 `default_level` 与未知字段，头部写 `# atlas-derived: module`、`# atlas-version`、`# atlas-write-time`；**不自动重载**；写入成功打印 `[MCDR] 已收到权限下发（version=...），已写入 permission.yml（待加载生效）` 并回 `perm.written@v1`（`summary`/`version`/`write_time`/`related_event_id`）；写入失败（如现有文件损坏/IO 错误）打印 `[MCDR] 权限内容写入失败：...`，不发 written，改报 `node.error@v1`（`error_code=NP.node.write_failed`）；
  - `perm.applied@v1`：`summary`/`version`/`write_time`/`effective_time`/`load_method`。启动加载派生文件 → `load_method=restart`（`effective_time` 取实际加载时刻；`write_time` 取文件头部落盘时刻，不用加载时刻代替）；`!!atlas reload permission`/`reload all` 成功 → `load_method=reload_command`；`other` 保留给插件调用权限重载接口（当前未提供）；同一版本每次加载生效各发一次。
  - `perm.load_failed@v1`（`severity=error`）：`summary`/`version`/`write_time`/`load_method`/`failure_reason`；不携带 `effective_time`；只发该回报、不另发 `node.error@v1`。`version`/`write_time` 从派生文件头部提取；手工维护文件（无头部元数据）不产生任何 `perm.*` 回报。
  - 三类回报均 `source.component=perm`、P0、`idempotency_key=perm.<子类>:<event_id>`；`perm.written` 的 `write_time` 与对应 `perm.applied` 的 `write_time` 一致，供模块配对与三态判定（已下发未生效/已生效）。
  - 限制：`perm.apply@v1` 事件类型/载荷与 `perm.written/applied/load_failed` 的字段为**原型**（文档定义了回报子类与字段，未定义下发承载格式）；节点启动时若派生 `permission.yml` 解析失败会直接启动失败（尚不能在该场景回报 `perm.load_failed@v1`）；原子写入未做 fsync/目录同步。
- **节点日志条目上报（FR-XS-16 原型，`log.entry@v1`，P1）**：
  - 来源与 `source.component`：托管服务端原始行 → `server`（由 `mcdr.general_info` 的 `Info::raw` 采集；`thread`/`severity` 从 `[thread/LEVEL]` 前缀解析，如 `Server thread`、`info`/`warn`/`error`）；插件日志 → `plugin:<id>`（`thread=plugin:<id>`）；节点自身 `[MCDR] ...` 输出 → `node`（`thread=main`）；`log_format` 取当前 `handler`（如 `vanilla`）。
  - 载荷：`raw_line`（原始行全文；仅超过 `log_report.max_line_bytes` 时按 UTF-8 字符边界截断并置 `truncated=true`）、`thread`、`log_format`、`truncated`；`severity` 为日志等级；`ts_event` 为发生时间（Unix 秒）；`idempotency_key=log.entry:<event_id>`。
  - 队列/流控：主循环把草稿交给链路线程；队列容量 `log_report.max_queue`，满时**丢弃最旧**并计数；按 `log_report.rate_per_second` 令牌桶取配额；`log_report.privacy_filter=true` 时玩家聊天行不上报并计数（本地输出不变）；退出时打印 `[log-report] sent=... dropped=... filtered=... errors=...`。
  - 批量与重试：同一轮次的多条日志（≥2）合并为一个 `BATCH` 批次帧（类型 `0x20`，内含多条 `EVENT` 信封）直接发送，模块逐条 ACK；批次直发不进 outbox、不占 P0 窗口；会话未建立或发送失败时回退逐条 `send_event` 入 outbox（跨重连续传）；单条仍走 outbox。
  - 丢弃计数：`log_sent`/`log_dropped`/`log_filtered`/`log_errors` 累计计数随心跳状态载荷上报（每 10 s 刷新；不另设事件）。
  - 限制：节点 `[link]`/`[gate]`/`[plugin]` 日志尚未纳入（仅 `[MCDR]` 输出）；本地运行日志见 §2.2（`logs/MCDR.log`，CAP-02 原型）；跨服追踪/审计日志未落盘。
- **玩家观察（`player.observe@v1` → `query.answer@v1`，原型；FR-EVT-07 / `player.observe@1`）**：只读观察，不含踢出/封禁/白名单/OP 处置。
  - 下行 EVENT `player.observe@v1`：`{"action": "list"}`、`{"action": "uuid", "player": "Alice"}`、`{"action": "name", "uuid": "..."}`；
  - 反馈 `query.answer@v1`（`source.component=player`；`related_event_id`=下行事件 ID；`answered_at_ms`）：`kind=player_list` → `data.players`（在线玩家数组，元素 `{name, uuid?}`）、`data.players_online`、`data.usercache_available`；`kind=player_uuid` → `data.player`/`data.uuid`/`data.online`；`kind=player_name` → `data.uuid`/`data.player`/`data.online`；
  - UUID 解析自**服务端工作目录**的 `usercache.json`（`working_directory` 配置；留空时按节点工作目录解析）；名称大小写不敏感、UUID 比较忽略大小写与连字符，返回 usercache 中的规范记录；不访问网络、不推导离线 UUID；
  - 失败：`NP.bus.invalid_player_observe`（缺 `player`/`uuid`）、`NP.bus.player_not_found`（usercache 中未找到）、`NP.bus.player_uuid_unavailable`（`usercache.json` 缺失/不可读）、`NP.bus.unknown_player_action`（未知 action，`kind=player_observe`）。
- **跨服消息桥接（`event.bridge@v1` → 本地事件 `atlas.bridge_message`，原型；FR-EVT-05 / `event.bridge@1`）**：模块下发 EVENT `event.bridge@v1`（载荷 `{"message": "..."}`；非空且 ≤8192 字节，否则忽略并写 stderr 警告）；节点经事件总线派发 Atlas 自有事件 `atlas.bridge_message`（载荷 `text:<message>`；不在 `mcdr.*` 内置集，登记在 `events::ATLAS_EVENTS`），本地插件可订阅 `atlas.bridge_message`/`atlas.*`；CLI 打印 `[event] atlas.bridge_message | <message>`，本地运行日志写 `[bridge] <message>`；该事件**不对外上报**。
- 模块下发文件接口（FR-XS-12 M1）：`file.read@v1`（列目录/读取 + 敏感分级）、`file.write@v1`（原子写）、`file.upload@v1`（分片上传）；白名单/敏感/限流/审计见 §11.38；未知下行事件打印 `[link] event <type>` 后忽略。
- 本地验证 `--link`：仓库测试 `crates/atlas-cli/tests/cli.rs` 内置基于真实 `ModuleHandshake` + Ed25519 验签的 mock 模块，可参考其协议交互；至少需实现 §5.1 六步握手与裁决应答。

---

## 7. 信号与退出

| 触发 | 行为 | 退出码 |
|-|-|-|
| 控制台 `Ctrl-C` / `Ctrl-Break`（Unix：SIGINT/SIGTERM） | 输出 `[MCDR] 收到中断信号（#N），请求停止服务端并退出（mcdr.server_stop → mcdr.mcdr_stop）`；服务端运行中先经 `mcdr.server_stop` 发送 `server_stop_command` 并等待退出（默认超时 10 s），再经 `mcdr.mcdr_stop` 退出 | `0` |
| 信号时 `server_stop` 被拒/超时 | 打印原因与"服务端未停止；节点继续运行"；**再次按 Ctrl-C 可重试**；卡死服务端可用 `!!atlas server kill` | 继续运行 |
| 信号时 `mcdr_stop` 被拒 | 服务端可能已停，节点继续运行；再次 Ctrl-C 重试 | 继续运行 |
| 服务端自然退出 | 节点随之退出，退出码 = 服务端退出码（经 `mcdr.mcdr_stop` 裁决；被拒则节点继续运行） | 服务端退出码 |
| `!!atlas server stop_exit` / `exit` | 停止并退出 / 服务端已停时退出 | `0` |
| 配置缺失、启动命令为空、服务端启动失败、`server_start_pre` 被拒 | 打印原因 | `1` |

- Windows 上被托管服务端在独立进程组中启动：控制台 `Ctrl-C`/`Ctrl-Break` 不会直接送达服务端，由节点通过 `server_stop_command` 优雅停止；节点退出时由 Job Object 兜底清理。
- 服务端不响应停止命令而超时：信号不会强杀服务端（可先 `!!atlas server kill` 再 `!!atlas server exit`）。信号退出码固定 0（非 130）。

---

## 8. 故障排查

| 现象 | 可能原因与处理 |
|-|-|
| 模块提示文件接口不可用/能力缺失 | `file_interface.enabled` 为 false，或 `allowed_roots` 为空/根目录不存在/不是目录 → 节点不上报 `file.read@1`/`file.write@1`/`file.upload@1`（看启动 stderr `[file-interface]` 告警与配置）；修好后重启 `run`（能力在 Hello 时上报） |
| 文件请求返回 `NP.file.outside_whitelist` | 路径（`..`/符号链接解析后）不在白名单根内；检查 `file_interface.allowed_roots` 与请求路径（相对路径基于 `<workdir>`） |
| 文件请求返回 `NP.file.sensitive_denied` | 命中 secret 分级（`.atlas/keys/`、`node.key`、`.env*`、`id_rsa*`/`id_ed25519*`、密钥扩展名或名称含 secret/credential/password/token）；不应经文件接口读写密钥 |
| 文件请求返回 `NP.file.disabled` | 文件接口未启用或白名单为空（默认配置 `allowed_roots: []`） |
| 文件请求返回 `NP.file.too_large` / `NP.file.invalid_chunk` / `NP.file.upload_limit` | 读/写/分片超过配置上限（读/写/分片夹取至 512 KiB）；分片 offset 未按已接收字节顺序；活跃上传会话达到 `max_concurrent`；或未 `begin`/`finish` 前已超时被清理 |
| 文件上传/写入残留 `.atlas-upload-*.part` / `.atlas-write-*` | 正常 `finish`/`abort`/超时清理会删除；节点崩溃等异常可能残留，可人工删除（隐藏临时文件不参与列目录） |
| `atlas-cli run` 立即退出 1 | `config.yml` 缺 `server_start_command` 或为空；服务端文件不在 `working_directory`（默认 `<workdir>/server/`）或命令误写 `server/server.jar`（应为 `java -Xmx2G -jar server.jar nogui`，文件放 `server/`）；旧配置 `working_directory: ""` 仍在节点进程 cwd 找文件（需显式改 `server` 或绝对路径）；命令无法启动；`--trust` 文件读取失败；`--signature-policy enforce` 下插件被拒（但插件被拒不会导致节点退出，仅加载失败）；`server_start_pre` 被模块拒绝 |
| 插件显示 `[未加载]` | 未加载（`!!atlas plugin load <file>` 或 `reloadall`）；被自动禁用（看 `plugin info` 的失败记录）；被禁用（`.disabled`）；manifest 错误 |
| 插件加载失败 | 看 `plugin info` 的 `最近错误`：manifest 校验（未知字段/权限/ID/entry）、依赖缺失/版本不符/循环、签名策略、缺少 `atlas_on_event` 与 `atlas_on_command`、WASM 编译/实例化失败（`OutOfFuel` 构造器、trap） |
| 插件命令不生效 / 当成未知命令 | 插件未加载（用 `run` 而非 `cmd`；或先 `reloadall`）；manifest 未声明 `command.register`；前缀/名称非法；完整触发词命中保留命名空间（`!!atlas*`、旧根 `!!MCDR*`/`!!mcdr*`、`!!help`）或与已有触发词重复；用错触发形式（`!!atlas <name>` 不会执行插件命令，需用完整触发词如 `!!ping`、`@foo`）；`!!help` 查看完整触发词；`plugin info` 看 `失败记录：N`/`最近错误` |
| `!!MCDR status` 报未知命令 | 旧根已停用：改 `!!atlas status`（`!!MCDR`/`!!mcdr`/`!!MCDRfoo` 均不再有效，默认无兼容开关）；`!!atlas` 只走内置树，插件命令不挂在它下面 |
| `!!atlas pb` 没有执行插件 `!!pb` | 预期行为：`!!atlas` 后续 token 永不进入插件命令表；请直接使用插件完整触发词 `!!pb` |
| 插件命令没出现在 `!!help` / 补全里 | 命令是否注册成功：`!!help` 末尾会显示 `插件命令注册/执行失败：N 条` 与 `最近命令失败：...` 摘要；`plugin info` 看 `失败记录`/`最近错误`（保留命名空间/重复/未声明 `command.register`/名称非法）；`!!help` 不按调用者权限过滤，低权限可见但执行会被拒 |
| `atlas.server_write` 没生效 | 未声明 `server.write`（`plugin info` 有 permission 失败）；命令为空/含换行/超 1024 字节（`-2`，无提示）；服务端未运行（`[MCDR] 插件 `<id>` 请求写服务端失败：服务端未运行`）；`cmd` 无服务端（`atlas-cli cmd: ... cmd 不运行服务端`） |
| `atlas.permission_set` 没落盘 | 未声明 `permission.write`；玩家名含空白/超 64 字节或 `level` 不在 0–4（`-2`）；`permission.yml` 写失败（提示"写入 permission.yml 失败"） |
| 定时任务不触发 | 未声明 `task.spawn`；`delay_ms` 超范围/payload 超 4096/单次 >32 或单插件待触发 >64（`-2` 或 `task` 失败）；未导出 `atlas_on_timer`（`task` 失败）；被 `cancel` 或插件已卸载/重载；`cmd` 无控制循环不轮询定时任务 |
| 动态补全没生效 | 未导出 `atlas_on_complete`（回退静态 spec）；回调 return 非 0/失败（`command` 失败并回退）；插件返回空候选（明确无候选）；补全只在 `suggest_with_plugins`/`plugin_suggest` 中触发（CLI 无交互式 Tab） |
| 插件裁决/事件取消无效 | `atlas_on_gate` 未声明 `gate.decide`（不会调用）；返回非 0/1/2 或失败（`gate` 失败，沿用原 gate）；模块已拒绝时插件无法放行；`atlas.event_cancel` 全局取消后续插件与后续总线监听器（CLI 打印/日志采集被跳过），但不撤销已执行监听器/模块上报；插件转发优先级 500 |
| 失败记录重启后还在/重复上报 | 预期：持久化在 `.atlas/state/plugin-failures.log`（最多 200 条）；`plugin info`/`!!help` 可见历史；`run` 不重复打印/上报历史记录（`historical_failure_count`），仅新失败进入 `[plugin]`/`node.error@v1`；删除该文件可清空历史 |
| 游戏内 `!!` 无回复 | `handler` 非 `vanilla`；玩家等级不足（看 `permission.yml` / `--as-player` 测试）；日志行不是 `<player> !!...`；服务端不支持 `tell` |
| 控制台输入没有转发给服务端 | 以 `!!`/`@` 开头、或首个 token 命中已注册插件触发词、或匹配已注册非字母数字前缀的行被视为命令意图（未命中给未知命令提示，不转发）；普通文本仅在服务端运行中转发 |
| 插件日志/事件看不到 | 插件需调用 `atlas.log`/`atlas_on_event`；日志在 `run` 控制台与 `cmd` 输出为 `[plugin:<id>] ...`；未落盘/未上报模块 |
| 模块连不上 | 看 stderr `[link] connecting...`/`link down: ...`；节点仍可运行（本地放行 gate）；外发事件/`node.error`/`node.result`/`node.status`/日志条目缓存在 outbox，恢复后续传（日志为 P1，背压时可能丢弃） |
| 模块下发控制台命令未执行 | 看 `[link] event console.command@v1` 与 `[MCDR] 模块下发控制台命令...`；服务端未运行时回报 `node.result@v1` `failed`（`NP.console.server_not_running`）；空/超 1024 字节/含换行 → `node.result@v1` `failed` + `NP.console.invalid_command`；`console.server`/`console.reload` 映射为 `!!atlas server ...`/`!!atlas reload ...`（`!!atlas` 只走内置树） |
| 插件签名告警 | 默认策略 `warn`：未签名/未受信任告警但仍加载；不想看告警用 `--signature-policy off`；要强制用 `--signature-policy enforce --trust trust.txt` |
| Windows 下中文/编码 | 配置文件请用 UTF-8（BOM 已兼容）；服务端输出经 GBK/UTF-8 混合解码；测试脚本里对中文回显的断言应尽量用 ASCII 前缀 |
| 模块拒绝 `server_start_pre` | 节点输出 `[MCDR] 启动被拒绝` 并退出 1；检查模块裁决规则 |

---

## 9. 已知限制（当前原型）

- **Configuration Hub Phase 2 限制（P39）**：离线 CLI 不执行组件热重载/插件重载/服务端重启（`apply --restart` 仅 `restart_requested` 并保留 `pending_restart`）；`reload/apply` 的 `pending=restart` 由运行中的节点/远程（Phase 4）/插件（Phase 3）执行后 `mark_applied`；`config_hub.watch.*` 运行中修改需重启 `run`；`atlas.runtime` 在独立 CLI 进程只显示静态基线（实时值在运行中的 `run` 内）；`permission.yml` 旧路径渲染不保留非语义注释（与旧行为一致；`PermissionMeta`/`extra` 保留）；`default_level` 接受名称与数字别名 0..4；`workdir/config/**` 泛发现可能与插件私有配置目录重叠（Phase 3 去重）；绝对/outside-workdir 发现根不支持；不自动重启/重载。


- **服务端目录**：`server/` 仅作为 `working_directory`（默认）与用户 Minecraft 服务端文件存放处；Atlas 不自动下载/安装/解压服务端、不修改 `eula.txt`；`server/` 不纳入插件扫描/插件数据配额/`storage prune --data-orphans`/升级清理；旧配置 `working_directory: ""`/缺失保持继承进程 cwd，不迁移到 `server/`。
- **Python 插件兼容**未实现（`atlas-python-compat` 为骨架）：暂不支持 `.py` 插件、MCDR 插件 API 与 `mcdr` 模块；`plugins/` 中的 `.py` 文件被忽略。
- **命令系统**：内置根为 `!!atlas`；旧根 `!!MCDR` 已停用且默认无兼容/迁移开关（`!!MCDR`/`!!mcdr`/`!!MCDRfoo` 均按未知命令，`!!MCDR*`/`!!mcdr*` 为保留命名空间）；`!!atlas ...` 只走内置树、永不 fallback 插件；插件命令自声明前缀（`prefix + name`，前缀 1–16 字节、任意非空白/非控制字符；名称 `[a-z][a-z0-9_]*`），支持 `!!`、`@`、`@@` 等；`!!` 前缀下只保留 `!!atlas*`/`!!help`/旧根（其余内置顶层名不再保留）；`!!help` 列出全部插件命令的完整触发词但不按调用者权限过滤；`!!atlas` 根帮助不动态列插件命令；`atlas-cli cmd` 不加载插件（插件命令需 `run`）；参数按空白分隔、不支持引号/转义；候选仅建议不强制；CLI 无交互式 Tab 补全；命令意图行判定：行首 `!!`/`@`、匹配已注册非字母数字前缀或首个 token 命中已注册触发词，其余控制台输入转发服务端（未知的非 `!!`/`@` 前缀不保证给未知命令提示）。
- **Configuration Hub（P38 Phase 1 + P39 Phase 2）**：`atlas-cli config discover/list/describe/get/set/patch/validate/diff/history/backup/rollback/reload/apply` 统一配置管理（只调 `ConfigService`；`--dry-run`/`--expected-revision`/`--output json`）；自动发现/注册 Minecraft 配置（server.properties/ops/whitelist/banned/bukkit/spigot/paper/泛发现）、10 个内置 Schema、组件检测/版本、Watcher（外部修改/删除/新文件/非法配置）、reload/apply/mark_applied 状态语义、旧写路径（`config.yml`/`permission.yml`/`permission_set`/`perm.apply`/`reload config`）经 Hub；详见 §11.39–§11.40 与 `docs/CONFIG_HUB.md`；插件/远程接口与旧 9 配置 API 委托属 Phase 3–4。
- **模块↔节点协议**：已实现握手/会话/心跳/裁决/outbox、`node.error@v1`、`node.result@v1`（`console.command`/`console.server`/`console.reload`/`file.write`/`file.upload`；未知动作/无效命令回失败）、`query.answer@v1`（runtime/startup_config/plugins/plugin_config/players；未知 kind 回失败）、`player.observe@v1`（在线列表/名称↔UUID；usercache；只读）、`event.bridge@v1`（→ 本地事件 `atlas.bridge_message`）、`node.status@v1`（上线/降级/离线）、`perm.written@v1`/`perm.applied@v1`/`perm.load_failed@v1`（权限下发 `perm.apply@v1` 原型；节点不自动重载）、`log.entry@v1` 原型（同轮多条走 `BATCH` 批次帧、失败回退 outbox；丢弃/过滤计数随心跳；节点 `[link]`/`[gate]` 日志未纳入）、心跳状态载荷与 10 s 状态刷新（状态快照+日志计数）、本地运行日志 `logs/MCDR.log`（CAP-02 原型：双阈值 + 硬容量降级；跨服追踪/审计日志未落盘、无后台清理）、能力清单 9/10；`file.read@1`、通用自定义事件、链路自身错误 `node.error` 与查询超时上报、心跳状态字段补资源占用未做。
- **日志处理器**仅 `vanilla` 风格；其余 MCDR 内置处理器（beta18/bukkit/forge/velocity/…）未实现。
- **偏好设置**（`preference`）未实现；**玩家观察**已实现只读原型（在线列表/名称↔UUID；UUID 依赖服务端 `usercache.json`，无文件时 UUID 查询失败、在线列表不含 uuid；不含任何玩家处置）；`watchdog_threshold` 为占位；`.atlas/node.yml` 当前仅 `node_logs:` 段生效。
- **异步事件监听器（FR-EVT-06，事件层）**：`EventBus::register_async`/`register_fallback_async` 注册；阻塞型事件（`mcdr.server_start_pre`/`mcdr.server_stop`/`mcdr.mcdr_stop`）会等待异步监听器完成后再放行/返回（经 `dispatch` 或 `dispatch_blocking`），非阻塞事件异步监听器 fire-and-forget；原生插件回调仍同步，阻塞型事件仍走 gate（插件收不到总线阻塞事件，见 PLUGIN_DEV §7.1）；Python `async def` 映射依赖 FR-HOST-02/FR-PLG-12 运行时（未实现）。
- **插件 host API**：事件回调/订阅/修改/全局取消（`event_set_payload`/`event_set_info_message`/`event_cancel`）、自定义事件注册/派发（`register_event`/`emit_event` + 总线兜底监听）、权限变更事件（`atlas.permission_changed`）、失败策略（时间窗/退避，宿主配置）、命令注册（自声明前缀/旧 ABI 默认 `!!`）/回复、命令参数规格/动态补全、配置读写（标量 + JSON 对象/数组 + 删除）、插件私有 KV（`store_*`）、沙箱文件（`file_*`）与沙箱外文件（`file_*_external`，允许根目录）、HTTP/HTTPS/异步 HTTP（`http_request`/`http_request_async`，允许列表；HTTPS 经 curl）、插件间 RPC（`rpc_export`/`call_plugin`/`atlas_on_rpc`/`atlas.rpc_reply`）、库插件热重载、权限查询/写入、`server.write`、一次性与周期定时任务（`schedule`/`schedule_every`/`cancel` + `atlas_on_timer`）、阻塞型事件裁决（`gate.decide`）、时钟（`now_ms`）、事件时间（`event_time_ms`）、运行时快照（`server_status`/`online_players`/`player_info`）、结构化事件字段（`event_field`）、生命周期事件派发、失败记录持久化、`atlas-plugin-sdk` 薄封装已可用；**未做**（按需求文档）：剩余（按需求文档）：FR-EVT-06 异步事件监听器；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作；FR-EVO-03 迁移预检；FR-XS-23 自治模式；FR-XS-25 滥用防护；`preference` 子命令与 Python 兼容；按需求文档（FR-EVT-07/架构 §7.1）不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。
- **失败策略**：`FailurePolicy` 的 `window_ms`/`backoff_ms` 默认 0（关闭）；CLI 当前不暴露配置入口（嵌入宿主可设）；自动禁用退避期内显式 `load`/`reload`/`reloadall` 会被拒，需等退避到期（或重启节点）；命令回调失败仍不计入连续失败。
- **事件载荷**为文本格式（`info:`/`player:` 等）原型；自定义事件载荷为 `EventPayload::Text`（`text:<payload>`）或 `EventPayload::Cbor`（`cbor:<hex>`，P15）；插件可修改生效载荷（`event_set_payload`/`event_set_info_message`）并全局取消（`event_cancel`）；插件转发优先级 500（先于默认 1000 内置监听器）；已执行监听器/模块上报不回滚；阻塞型事件裁决仅发生在 `run` 的组合 gate 中（模块拒绝不可被插件覆盖）；生命周期事件已派发（`plugin_loaded`/`plugin_unloaded`/`mcdr_start`），但插件不能自定义事件/修改事件；`!!help` 会列插件命令的完整触发词，但 `!!atlas` 根帮助不动态列插件命令；`!!atlas status` 不显示实时服务端 PID/状态（见 `run` 启动输出；插件可用 `server_status`）。
- **游戏内回复**用 `tell`（非 MCDR 的 `tellraw`）；普通聊天不处理；跨服广播由模块从 `log.entry@v1` 提取（节点不预提取）；日志条目已可上报原型（见 §6）。
- **签名**：本地静态信任根与吊销列表；无在线吊销拉取/缓存、证书链/时间戳、独立密钥库与轮换；默认策略 `warn` 待定稿。
- **日志/失败**：插件日志已输出控制台并写入本地运行日志（`logs/MCDR.log`，`[plugin:<id>] ...`）与上报 `log.entry@v1`；插件失败可查（`plugin info`/`[plugin]`/`!!help` 摘要）并持久化到 `.atlas/state/plugin-failures.log`（最多 200 条；无时间戳/时间窗）；节点 `[link]`/`[gate]` 日志未入本地日志与上报；CAP-02 仅运行日志（跨服追踪/审计日志未落盘、无后台清理、未 fsync）。
- **平台**：Windows 上完整验证；Linux/macOS 代码路径存在但未实测。
- 文档：`docs/atlas/` 为线上权威源的本地补丁稿，尚未同步飞书。

---

## 10. 验证与开发参考

```powershell
# 工作区测试（当前 493 个）
cargo test --workspace

# 仅某 crate / 某个集成测试
cargo test -p atlas-core
cargo test -p atlas-plugin --test wasm
cargo test -p atlas-cli --test cli
```

- 设计/需求：`docs/atlas/Atlas-MCDR-rust.md`、`docs/atlas/架构实现.md`；实现状态与逐项说明：`README.md`。
- S0 探针：`spike/proc-parse`（进程接管与解析基准）、`spike/wasm-host`（wasmtime 配额/trap/句柄成本，见其 `REPORT.md`）。
- 示例 Rust 插件与宿主验证：`spike/rust-plugin`（含 `REPORT.md`）；CLI 端到端步骤见 §5.3 与 README。
- 最小示例：`examples/minimal-node/`（手动步骤见其 `README.md`；自动走查 `python examples/minimal-node/walkthrough.py`，已在 Windows 实测 `WALKTHROUGH OK`）。
- 手动联调提示：`atlas-cli cmd --dir ... --as-player Alice "!!atlas status"` 可快速验证权限；`atlas-cli --developer-mode plugin validate` 可在启动前发现 manifest/签名问题；`run` 中 `!!atlas plugin info <id>` 查看失败与命令；插件配置在 `config/<plugin_id>/config.yml`，可手工编辑后重载插件生效。

---

## 11. 迁移说明：`!!MCDR` → `!!atlas` 与插件自声明前缀（2026-12）

本次更名/改版**不保留默认的 `!!MCDR` 兼容入口**（未提供迁移开关；如后续实现迁移开关，将默认关闭并在变更说明中注明）。当前实现：

### 11.1 内置命令与用户侧

- 所有内置命令根字面量由 `!!MCDR` 改为 `!!atlas`：`!!MCDR status` → `!!atlas status`、`!!MCDR server stop` → `!!atlas server stop`、`!!MCDR permission ...` → `!!atlas permission ...` 等；模块动作 `console.server@v1` / `console.reload@v1` 同步映射为 `!!atlas server ...` / `!!atlas reload ...`（`console.command@v1` 仍直接写服务端 stdin，不走命令匹配）。
- **不再接受 `!!MCDR`**：`!!MCDR status`、`!!mcdr status`、`!!MCDRfoo`、`!!mcdr` 均按未知命令处理；这些行以 `!!` 开头属于命令意图行，输出 `[MCDR] 未知命令：<整行>（输入 !!help 查看帮助）`，不执行内置/插件命令。
- 内置树、裸 `!!atlas`、`!!atlas <内置子命令>` 与权限行为保持原逻辑（仅换根字面量）：内置管理命令整体仍至少需要 admin（控制台/插件来源为 owner）；裸 `!!atlas` 对低于 admin 的来源显示版本；`!!atlas nosuch` 对非 admin 仍命中根 admin 门（`权限不足：需要 admin (3) 权限`），对 admin/控制台提示 `未知子命令或参数：nosuch`；两种来源都**不会** fallback 到插件命令。
- `!!help` 仍为内置特殊命令（不要求 admin；`!!help` / `!!help ...`）；现在列出全部插件命令的**完整触发词**（如 `!!pb [args]`、`@foo`、`@@bar`）；`!!help` 不按调用者权限过滤（低权限可见、执行会被拒）。
- 插件命令不再挂在 `!!atlas` 下：`!!atlas pb` 不会执行插件 `!!pb`；`!!atlas` 后续 token 永不进入插件命令表。
- 命令意图行判定（控制台/玩家聊天）：行首 `!!` 或 `@`、首个 token 命中已注册插件完整触发词、或行首匹配已注册的非字母数字前缀 → 进入命令匹配；未命中给 `未知命令：...（输入 !!help 查看帮助）`。其余控制台输入仍转发服务端 stdin，玩家聊天忽略。
- `atlas-cli cmd` **不自动加载插件**：`!!atlas ...` / `!!help` 可用；插件命令需在 `run` 中执行（`!!pb` 在 `cmd` 中按未知命令提示，退出码 1）。`cmd` 的不可执行输入（非命令意图）退出码 2。
- 输出前缀 `[MCDR]`、内置事件 ID `mcdr.*`、`config.yml`/`permission.yml` 兼容键保持 MCDR 兼容面不变。

### 11.2 插件作者（ABI / SDK）

| 项 | 旧 | 新 |
|-|-|-|
| 注册命令（新 ABI） | `register_command(name, desc, level)`（挂 `!!atlas <name>`） | `register_command_with_prefix(prefix, name, desc, level)` → 完整触发词 `prefix + name`（如 `!!`+`pb`=`!!pb`、`@`+`foo`=`@foo`、`@@`+`bar`=`@@bar`） |
| 注册命令（旧 ABI 兼容） | 同上 | `register_command(name, desc, level)` 保留为兼容：**默认前缀 `!!`**（`hello` → `!!hello`），不再挂 `!!atlas` 下 |
| 参数规格 | `set_command_args(name, spec)` | `set_command_args_with_prefix(prefix, name, spec)`（按完整触发词归属校验）；旧 `set_command_args(name, spec)` 兼容为默认前缀 `!!` |
| 命令回调 `name` 句柄 / SDK `Command.name` | 命令名（如 `hello`） | **完整触发词**（如 `!!hello`、`@foo`、`@@bar`）；`args` 仍为触发词之后的原始参数文本 |
| `!!help` 行 | `!!atlas <name>：<desc>（需要 <level> (<n>)；插件 `<id>`）` | `<trigger> [usage]：<desc>（需要 <level> (<n>)；插件 `<id>`）`（另附“不按调用者权限过滤”说明行） |
| `plugin info` 的 `命令：` | 命令名 + 用法 | 完整触发词 + 用法（如 `!!here, !!pb, @@bar, @foo <who> [times]`） |
| 补全 | `plugin_suggest(name, args_prefix)`；`suggest_with_plugins` 仅处理 `!!atlas ` 前缀 | `plugin_suggest(trigger, args_prefix)`；`suggest_with_plugins`：`!!`/`@`/`@@` 等补完整触发词（同时含内置 `!!atlas`）、`!!atlas ` 只补内置子命令、触发词后补参数候选 |
| 保留名 | 内置顶层名 `status`/`reload`/`permission`/`perm`/`plugin`/`plg`/`preference`/`pref`/`server`/`help` 不可用 | 保留命名空间改为 `!!atlas*`、旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`/`!!mcdr*`）、精确 `!!help`；`!!` 前缀下的其它内置顶层名**不再保留**（`!!status` 等可为插件命令） |
| SDK | `register_command(name, desc, level)` / `set_command_args(name, spec)` | `register_command(prefix, name, desc, level)` / `set_command_args(prefix, name, spec)`（均走新 ABI） |

- 注册仍为 **ABI 暂存 + 宿主 drain 延迟校验**：`register_command*` 返回 `0` 仅表示入队/字符串可读；权限、前缀/名称、保留命名空间、重名（按完整触发词）在回调结束后的 drain 校验，失败记 `stage="command"`（`plugin info` 的 `失败记录`/`最近错误`、`--link` 的 `node.error@v1`）。
- 重名按完整触发词：`@foo` 与 `@@foo`、`!!pb` 与 `@@bar`、`!!pb` 与 `!!atlas`（后者不可注册）互不冲突。
- 迁移步骤（旧 WASM 插件）：
  1. 若保持旧 ABI 注册调用：无需改 WAT/代码，但触发方式从 `!!MCDR <name>` 变为 `!!<name>`；`!!help`/`plugin info` 自动显示 `!!<name>`。
  2. 若要自定义前缀（`@foo`、`@@bar`、`!!pb` 等）：改用 `register_command_with_prefix` / `set_command_args_with_prefix`（SDK：`register_command(prefix, name, desc, level)` / `set_command_args(prefix, name, spec)`）。
  3. 更新调用方/文档中的 `!!MCDR ...`：内置命令改 `!!atlas ...`；插件命令改用完整触发词。
- 示例与文档：`examples/minimal-node`（旧 ABI 注册 `ping`/`adm` → 触发词 `!!ping`/`!!adm`；`walkthrough.py` 已更新并实测 `WALKTHROUGH OK`）、`spike/rust-plugin`（SDK 注册 `("!!", "hello", ...)` → `!!hello`；harness 已更新）已同步；`docs/atlas/`（需求/架构工作副本）与 `spike/rust-plugin/REPORT.md`（历史实验报告，已加历史说明）保留当时的 `!!MCDR` 字样，不属于用户可见的当前命令入口。

### 11.3 P0 原生能力新增 ABI（向后兼容）

2026-12 P0 批次只**新增**导入/导出函数与 manifest 权限，不改变既有 ABI 语义：

- 新增权限：`permission.write`、`gate.decide`（`server.write`/`task.spawn` 从预留转为生效）；旧 manifest 无需修改即可继续加载。
- 新增导入：`now_ms`、`schedule`、`cancel`、`server_write`、`permission_set`、`config_get_json`、`config_set_json`、`config_remove`、`event_cancel`；新增可选导出：`atlas_on_complete`、`atlas_on_timer`、`atlas_on_gate`。旧插件未导入/导出这些符号时行为不变。
- 新失败阶段：`task`（定时任务回调失败/panic/非法）、`gate`（裁决失败/非法码/panic）；`permission` 违规覆盖新 API；失败记录写入 `.atlas/state/plugin-failures.log`（重启可见，历史不计入本次 `[plugin]`/`node.error@v1` 增量）。
- `atlas.event_cancel` 的取消仅作用于**后续插件**分发；`atlas_on_gate` 仅在 `run` 组合 gate 且模块/默认 gate 放行后追加裁决。
- 旧 ABI（`register_command(name, desc, level)` 默认前缀 `!!`）与命令模型不变；`!!help` 新增 `插件任务/裁决失败：N 条` 摘要（存在对应失败时）。

### 11.4 P1 原生能力新增 ABI（向后兼容）

2026-12 P1 批次同样只新增导入与生命周期事件派发，旧插件/旧 ABI 不受影响：

- 新增导入：`schedule_every(interval_ms, payload)`（周期任务，需 `task.spawn`，复用 `atlas_on_timer`/`cancel`）、`event_time_ms()`（事件回调内宿主接收时间，Unix 毫秒；外部 `-1`）、`server_status(out, out_len)` / `online_players(out, out_len)`（节点运行时快照 JSON，无权限；`run` 主循环每轮同步，`cmd` 默认快照）。
- 生命周期事件：`mcdr.plugin_loaded` / `mcdr.plugin_unloaded`（payload `EventPayload::Plugin { id }`，加载/卸载/禁用/重载/自动禁用后派发给已加载插件）与 `mcdr.mcdr_start`（`run` 启动、服务端启动前经总线派发）已生效；`atlas_on_load`/`atlas_on_unload` 仍为回调本身。
- 周期任务失败记 `stage="task"` 且不会自动停止（可回调内 `cancel` 或卸载/重载）；单插件待触发上限 64 同时约束周期任务。
- 运行时快照最多滞后一轮主循环；在线玩家来自 `handler: vanilla` 的玩家进出解析；玩家 UUID/处置仍不可用。

### 11.5 P2 原生能力新增 ABI（向后兼容）

2026-12 P2 批次新增插件私有 KV 存储，旧插件/旧 ABI 不受影响：

- 新增权限：`storage.read`、`storage.write`（`KNOWN_PERMISSIONS` 共 11 项）；旧 manifest 无需改动。
- 新增导入：`store_get_json`、`store_set_json`、`store_delete`、`store_keys`；数据落 `<node>/data/<plugin_id>/store.json`（`run`/`cmd` 均注入 `data/`）。
- 错误码：`-1` 缺失、`-2` 键/JSON/参数非法、`-3` 权限不足（记 `permission` 违规）、`-4` 存储不可用（IO/文件损坏/未配置 data 目录）、`-5` 配额超限（键 >256 或总量 >1 MiB）。
- 与 `config/<id>/config.yml` 独立：配置是用户可编辑配置，KV 是插件私有数据；不提供跨插件共享、HTTP 或文件系统访问。

### 11.6 P3 原生能力新增 ABI（向后兼容）

2026-12 P3 批次新增自定义事件注册/派发与事件总线兜底监听，旧插件/旧 ABI 不受影响：

- 新增导入：`register_event(name)`、`emit_event(name, payload)`（均需 `event.listen`；无新增权限，`KNOWN_PERMISSIONS` 仍 11 项）。
- 事件总线：新增 `EventBus::register_fallback(priority, owner, handler)`——仅对**非内置、非 Atlas 自有事件**（自定义事件）生效，与定向监听器按优先级/注册顺序一起执行；内置/`atlas.*` 事件不触发兜底监听器（不重复分发）。`SharedPluginHost::attach_to_bus` 与 CLI 打印均注册兜底监听器；`unregister_owner("atlas.plugins")` 现在同时移除兜底转发器（数量 +1）。
- 事件语义：`atlas.emit_event(name, payload)` 以 `EventPayload::Text(payload)` 经 `EventBus::dispatch` 派发；订阅过滤、`event_time_ms`、`event_cancel`（仅后续插件）与 `event_field(text.value)` 均适用；单回调 ≤32 条、payload ≤8192 字节、单轮派发 ≤64 条；事件名注册在进程内有效（≤256 个）；`cmd` 不派发自定义事件。
- 失败阶段：事件名非法/内置/保留前缀/超上限/派发未注册事件 → `stage="event"` 失败记录。

### 11.7 P4 原生能力新增 ABI（向后兼容）

2026-12 P4 批次新增插件沙箱文件 API，旧插件/旧 ABI 不受影响：

- 新增权限：`files.read`、`files.write`（`KNOWN_PERMISSIONS` 共 13 项）；旧 manifest 无需改动。
- 新增导入：`file_write`、`file_read`、`file_delete`、`file_list`；根目录 `<node>/data/<plugin_id>/files/`（`run`/`cmd` 均注入 `<node>/data`）。
- 路径与配额：相对路径 1–8 段 `[A-Za-z0-9_.-]`（每段 ≤64、总长 ≤128），禁 `.`/`..`/绝对路径/反斜杠；单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB；`file_write` 原子写并建父目录；`file_delete` 仅删文件；`file_list` 单层 ≤256 项。
- 错误码：`-1` 缺失、`-2` 路径/参数（含目标是目录）、`-3` 权限（记 `permission` 违规）、`-4` 存储不可用/读超限、`-5` 写配额。
- 不提供沙箱外文件访问、符号链接处理或目录递归删除；HTTP 仍未支持。

### 11.8 P5 原生能力新增 ABI（向后兼容）

2026-12 P5 批次新增玩家信息查询，旧插件/旧 ABI 不受影响：

- 新增导入：`player_info(name, out, out_len)`（无新增权限，`KNOWN_PERMISSIONS` 仍 13 项）；返回 `{"name","uuid","online"}`。
- 快照：`RuntimeSnapshot` 新增 `player_uuids: BTreeMap<String, String>`；CLI 主循环从服务端工作目录 `usercache.json` 读取（名称小写键；最多每 1s 刷新），在线状态复用 `online_players` 快照；`cmd` 为默认快照。
- 语义：名称 1–32 字节且无空白/控制字符（否则 `-2`）；UUID/在线匹配大小写不敏感；不提供玩家权限查询或玩家处置（kick/ban 用 `server_write`）；HTTP/RPC 仍未支持。

### 11.9 P6 批次新增：权限变更事件（向后兼容）

2026-12 P6 批次新增 `atlas.permission_changed` 事件，旧插件/旧 ABI 不受影响：

- 无新增导入与权限（`KNOWN_PERMISSIONS` 仍 13 项）；事件加入 `events::ATLAS_EVENTS`（现 2 项：`atlas.bridge_message`、`atlas.permission_changed`），`SharedPluginHost::attach_to_bus` 注册的定向监听器数相应 +1（12 内置 + 2 自有），自定义事件兜底转发器不变。
- 触发：`PluginHost::set_permissions` 检测到 `permission.yml` 生效内容变化；初始 `with_permissions`/`prime_permissions` 与重复相同同步不触发；`run` 主循环派发（`cmd` 不派发）。
- 载荷：`EventPayload::Text` JSON `{"default_level","default_changed","players":[{"name","level"}]}`；`players` 仅列生效等级变化者。
- 派发：控制循环 `drain_plugin_actions` 经事件总线（每次变化 ≤32 条）；CLI 打印 `[event] atlas.permission_changed | <json>`；插件按订阅/`on_event` 接收；`event_cancel`/`event_time_ms`/`event_field("text.value")` 适用。

### 11.10 P7 批次新增：失败策略时间窗与退避（向后兼容）

2026-12 P7 批次增强宿主失败策略，无新增 ABI/权限/导入，旧行为默认不变：

- `FailurePolicy` 新增 `window_ms`（默认 0）与 `backoff_ms`（默认 0）。
- `window_ms > 0`：事件失败时若距上次失败超过窗口，连续失败计数先清零（只统计窗口内连续失败）。
- `backoff_ms > 0`：自动禁用时记录退避截止时间（宿主时钟 `now_ms`，由 `poll_timers`/主循环推进）；期内 `load`/`reload`/`reloadall` 等重新加载被拒并记失败（`plugin info` 显示 `退避剩余：N ms`；自动禁用失败消息附 `（自动禁用退避 N ms）`）；到期后自动解除，可正常重新加载。
- 时间窗使用宿主 `now_ms`（`poll_timers` 更新）；嵌入宿主测试可调用 `poll_timers(now)` 推进时钟；CLI 主循环每轮自动推进。

### 11.10 P7 批次新增：失败策略时间窗与退避（向后兼容）

2026-12 P7 批次增强宿主失败策略，无新增 ABI/权限/导入，旧行为默认不变：

- `FailurePolicy` 新增 `window_ms`（默认 0）与 `backoff_ms`（默认 0）。
- `window_ms > 0`：事件失败时若距上次失败超过窗口，连续失败计数先清零（只统计窗口内连续失败）。
- `backoff_ms > 0`：自动禁用时记录退避截止时间（宿主时钟 `now_ms`，由 `poll_timers`/主循环推进）；期内 `load`/`reload`/`reloadall` 等重新加载被拒并记失败（`plugin info` 显示 `退避剩余：N ms`；自动禁用失败消息附 `（自动禁用退避 N ms）`）；到期后自动解除，可正常重新加载。
- 时间窗使用宿主 `now_ms`（`poll_timers` 更新）；嵌入宿主测试可调用 `poll_timers(now)` 推进时钟；CLI 主循环每轮自动推进。

### 11.11 P8 批次新增：事件修改与全局取消（语义变更）

2026-12 P8 批次新增事件修改，并把 `event_cancel` 升级为全局取消；无新增权限/导入（均需 `event.listen`）：

- 插件转发优先级由 2000 调整为 **500**（`shared::PLUGIN_LISTENER_PRIORITY`；兜底转发器同）。插件先于默认 1000 的 CLI 打印、日志采集等内置监听器收到事件，因此修改/取消对后续内置监听器生效；自定义事件兜底监听器同样 500，CLI 打印兜底 1000。
- `Event`：保留原始 `payload` 字段；新增 `effective_payload()`/`set_payload()`/`cancel()`/`is_cancelled()`（覆盖载荷与取消标记用内部共享状态，`Event` 仍 `Clone`；`PartialEq` 比较 name+原始 payload）。内置监听器（CLI 打印、日志采集）与插件事件字段读取生效载荷。
- 新导入：`event_set_payload(ptr, len)`（替换生效载荷为 `Text`；`len=0`→`None`；≤8192 字节；`0`/`-1` 不在事件回调/`-2` 超长/`-3` 权限）与 `event_set_info_message(ptr, len)`（替换 `Info.message`，保留 raw/source/player；当前生效载荷非 `Info` 返回 `-1`）。
- `event_cancel()`：全局取消；`EventBus::dispatch` 在每个监听器后检查 `Event::is_cancelled()`，置位则停止后续监听器并令 `DispatchReport.cancelled = true`；插件内取消仍先停止后续插件。
- 事件修改写回共享 `Event` 覆盖载荷，后续插件与后续内置监听器可见；`event_field` 读取当前生效载荷（插件自身修改后立即生效）。

### 11.12 P9 批次新增：HTTP 客户端 ABI（向后兼容）

2026-12 P9 批次新增受控 HTTP 客户端，旧插件/旧 ABI 不受影响：

- 新增权限：`http.request`（`KNOWN_PERMISSIONS` 共 14 项；旧 manifest 无需改动）。
- 新增导入：`http_request(method, url, headers, body, out, out_len)`；仅明文 `http://`；主机须在 `http_allowed_hosts`（`config.yml`，逗号分隔；`*` 任意；默认空=全拒）；同步阻塞、超时 5s、请求体 ≤64 KiB、响应体 ≤256 KiB；返回 JSON `{"status","headers","body"}`。
- 错误码：`-2` 参数/URL/非 http/大小非法、`-3` 权限、`-4` 网络/解析失败、`-5` 主机不在允许列表、`-6` 输出缓冲不足。
- 不提供 HTTPS/TLS、重定向跟随、代理、IPv6 字面量、异步/流式、cookie 持久化；回调内调用会阻塞当前回调。

### 11.13 P10 批次新增：插件间 RPC（向后兼容）

2026-12 P10 批次新增插件间 RPC，旧插件/旧 ABI 不受影响：

- 新增权限：`rpc.call`、`rpc.export`（`KNOWN_PERMISSIONS` 共 16 项；旧 manifest 无需改动）。
- 新增导入：`rpc_export(method)`（目标导出方法；≤64/回调）、`call_plugin(target, method, payload)`（调用方；≤16/回调；payload ≤8192；返回 `0` 已入队）；新增可选导出 `atlas_on_rpc(method_handle, payload_handle) -> i32`（目标用 `atlas.reply` 返回结果）。
- 回复：控制循环单轮最多处理 32 条调用；结果为 `atlas.rpc_reply` 事件（`EventPayload::Text` JSON `{"id","from","ok","payload"|"error"}`），**直接投递**给调用方（不经事件总线；受订阅过滤）；`cmd` 不处理队列。
- 失败：目标未加载/方法未导出/回调失败/超时（无独立超时，受 fuel/epoch 约束）→ `ok:false` 错误回复 + `[MCDR] 插件 RPC 调用失败...`；错误恢复：重载后 `on_load` 重新 `rpc_export`；`atlas.rpc_reply` 不在 `ATLAS_EVENTS`/`ALL` 中（不注册总线监听器）。
- 不提供：并发/超时取消（跨服消息仍用 `event.bridge@v1`/`atlas.bridge_message`）。

### 11.14 P11 批次新增：后台异步 HTTP（向后兼容）

2026-12 P11 批次新增后台异步 HTTP，旧插件/旧 ABI 不受影响：

- 新增导入：`http_request_async(method, url, headers, body)`（需 `http.request`；无新增权限；每回调 ≤4）；`0` 入队、`-2` 参数非法、`-3` 权限、`-5` 主机不在 `http_allowed_hosts`。
- 执行：后台线程执行（复用同步 HTTP 实现；超时 5s；请求 ≤64 KiB、响应 ≤256 KiB）；不占用主循环；控制循环 `service_background` 每轮轮询完成结果。
- 回复：`atlas.http_response` 事件（`EventPayload::Text` JSON `{"id","ok","response"|"error"}`）**直接投递**发起方（不经事件总线；受订阅过滤；`cmd` 不处理）；`cmd` 中不服务异步任务。
- 边界：无取消、无并发硬上限（每回调 ≤4 控制入队）；HTTPS 见 §11.15；不提供通用插件后台回调线程（插件代码仍在主循环执行）。

### 11.15 P12 批次：HTTPS 与沙箱外文件（向后兼容）

- HTTPS：`http_request`/`http_request_async` 支持 `https://`，由系统 `curl` 执行（TLS 校验/代理由 curl 负责；不跟随重定向；无 curl/失败返回 `-4`；主机仍受 `http_allowed_hosts` 约束）；无内建 TLS、无自定义 CA/客户端证书配置。
- 沙箱外文件：新增权限 `files.external`（`KNOWN_PERMISSIONS` 17 项）；新增导入 `file_read_external`/`file_write_external`/`file_delete_external`/`file_list_external`；允许根目录来自 `config.yml` 的 `file_allowed_roots`（逗号分隔绝对路径；默认空=全部拒绝；`run`/`cmd` 注入）；绝对路径、禁 `..`、canonicalize 校验防符号链接逃逸；单文件 ≤1 MiB、列表 ≤256 项；错误码 `-1` 缺失、`-2` 路径非法/是目录、`-3` 权限、`-4` IO、`-5` 不在允许目录、`-6` 输出缓冲不足。

### 11.16 P13 批次：库插件热加载（向后兼容）

- 加载器放宽：插件至少导出 `atlas_on_event`/`atlas_on_command`/`atlas_on_rpc` 之一即可（此前要求事件或命令之一）；库插件可只导出 `atlas_on_load`（`rpc_export`）+ `atlas_on_rpc`。
- 依赖/热重载：库插件作为普通插件参与 `dependencies` 拓扑加载；`reload_changed`/`reload`/`reloadall` 后 `rpc_methods` 重置并重新导出，调用方无需重启即可调用新实现；库调用走 P10 RPC 协议。
- 边界：大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）；库方法通过 `atlas.call_plugin` 调用（payload/reply ≤8192 字节）；`cmd` 不处理 RPC。

### 11.17 P14 批次：玩家处置按文档不实现

需求文档（FR-EVT-07、架构 §7.1/§7.4）明确规定：节点只提供玩家观察与命令转发，**不实现玩家处置**（踢出、封禁、白名单、OP）；处置由游戏服务端与命令系统完成，复杂处置由插件扩展。
因此本实现**不提供** `player_action` / `player.manage` 等玩家处置 ABI；玩家权限查询沿用 `permission_level(player)`（`permission.read`），在线/UUID 查询沿用 `player_info`；需要处置时由插件经 `server_write` 发送服务端命令。

### 11.18 SDK 模板工程与 wasm32 构建修复

- 新增 `examples/plugin-template/`：最小 Rust 插件工程（事件订阅、`!!hello` 命令、配置默认值、日志/回复）+ manifest + README（wasm32 构建与安装步骤）。
- 修复 `atlas-plugin-sdk` 的 `PermissionLevel::as_u8` 缺失（此前在 wasm32 目标编译 `permission_set` 辅助函数时报错）；已用 wasm32 目标 `cargo check` 验证模板。
- 未实现项按需求文档范围说明（见 §9 已知限制）；本批次不含玩家处置。

### 11.19 P15 批次新增：CBOR 结构化载荷（向后兼容）

2026-12 P15 批次新增 CBOR 结构化事件载荷；无新增权限（`emit_event_cbor` 复用 `event.listen`，转换函数无权限）：

- `atlas_core::event::EventPayload` 新增 `Cbor(Vec<u8>)`；`kind=cbor`、`cbor.hex`（小写 hex）、`cbor.byte_length`、payload 文本 `cbor:<hex>`；CLI 打印 `[event] <name> | cbor:<hex>`；SDK 同步 `EventPayload::Cbor`。
- 新增导入：`cbor_from_json`/`cbor_to_json`（JSON 子集 ↔ CBOR；≤8192 字节；无权限；`-2`/`-6`）、`emit_event_cbor(name, cbor)`（需 `event.listen`；须先 `register_event`；校验 CBOR 合法；≤8192 字节；文本/CBOR 自定义事件合计单回调 ≤32 条）；`cmd` 不派发。
- CBOR 子集编解码从 `atlas-link` 迁至 `atlas-core::cbor`（`atlas-link` 增加 `atlas-core` 依赖并 re-export `cbor`，旧路径 `atlas_link::cbor` 兼容）。
- JSON 桥限制：`cbor_to_json` 拒绝字节串与非文本映射键（`-2`）；非有限浮点转 `null`；裸 CBOR 事件可含字节串（仅 `cbor.hex` 可读）。

### 11.20 P16 批次新增：系统信息 ABI（`sysinfo` 库）

2026-12 P16 批次在宿主引入 `sysinfo = 0.31.4`（`default-features = false, features = ["system"]`），并向插件暴露只读系统信息；旧插件/旧 ABI 不受影响：

- 新增权限：`system.read`（`KNOWN_PERMISSIONS` 共 18 项；旧 manifest 无需改动）。
- 新增导入：`sysinfo(out_ptr, out_len) -> i32`；返回 JSON：`host`（hostname/os/os_version/kernel/distribution）、`cpu`（cores/global_usage_percent/brand）、`memory`（total/used/available/swap 字节）、`uptime_seconds`、`load_average`（one/five/fifteen）、`processes`、`node`（pid/os/arch/version）。
- 语义/限制：每次调用重新采集（CPU 占用约 100ms 二次采样，同步阻塞）；CPU 占用/内存/进程数为宿主机器整体值（非游戏服务端进程单独统计）；Windows 上 `load_average` 通常为 0；输出 ≤64 KiB；无缓存/无异步；不含磁盘/网络/GPU/逐进程明细；`run`/`cmd` 均可用。

### 11.21 P17 批次新增：manifest 沙箱配额（FR-PLG-15，向后兼容）

- manifest 新增可选 `limits` 映射：`memory_bytes`、`fuel_per_call`、`epoch_deadline_ticks`、`max_wasm_stack_bytes`、`max_handles`、`max_instances`（均可省略；正整数）。
- 规则：只能低于或等于宿主上限（默认内存 64 MiB、fuel 50,000,000/次、epoch deadline 4、栈 512 KiB、句柄 64、并发实例 1）；超过宿主上限、为 0、未知字段 → 加载失败（`stage=load`/manifest 错误）；未声明字段沿用宿主默认。
- 生效：`WasmRuntime` 按插件保存生效配额（`WasmRuntime::effective_config(id)`）；`StoreLimits`、fuel/epoch、回调句柄上限与栈均按生效值执行；`max_instances` 当前宿主上限为 1（单实例/插件）。
- 超限：内存超限实例化失败/内存增长 trap；fuel/epoch 超限 trap 并记录（事件失败计入连续失败，达阈值自动禁用，重建/禁用按既有失败策略）；句柄不足在回调前拒绝并记录；命令失败不计入自动禁用连续计数。
- 测试：`p17_features.rs`（3：生效配额与 to_yaml 往返、句柄/fuel trap 记录、超上限与非法 limits 拒绝）；夹具 `p17_limits.wat`/`p17_loop.wat`。

### 11.22 P18 批次新增：签名信任根配置与吊销列表拉取/缓存（FR-PLG-16，向后兼容）

- `config.yml` 新增：`signature_policy`、`trust_file`、`revocation_file`、`trust_cache_ttl_seconds`；CLI 参数 `--signature-policy`/`--trust`/`--revocation`/`--trust-cache-ttl` 覆盖配置；相对路径相对节点目录。
- URL 来源（`http(s)://`）：经系统 `curl` 拉取（`--fail`、不限制重定向次数 `-L`、超时 5s、≤256 KiB）；缓存到 `<节点>/.atlas/cache/{trust|revocation}-<fnv64>.txt` + `.meta`（拉取时间）；TTL 内直接命中缓存；超过 TTL 重新拉取；拉取/解析失败且有缓存 → 回退旧缓存并告警；无缓存 → 加载失败。
- 合并：`trust_file` 与 `revocation_file` 合并为一个 `TrustStore`；校验时吊销优先于信任；来源报告含 `File`/`Fetched`/`Cached`/`StaleFallback` 与告警。
- 缺失项（按需求文档仍待续）：在线证书链、独立时间戳服务、密钥库与轮换（属 FR-XS-24/后续安全增强）。
- 测试：`signature.rs` 新增 3 个（URL 拉取/缓存/TTL/停服回退、吊销列表缓存回退与无缓存失败、信任+吊销合并）；CLI e2e `run_signature_config_policy_and_trust_file`（`config.yml` 的 `signature_policy`/`trust_file` 生效）。

### 11.24 P20 批次新增：迁移预检工具（FR-EVO-03，只读静态扫描）

- 命令：`atlas-cli --developer-mode migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]`（`precheck` 为别名；**P30 起默认隐藏，需开发者模式**：`--developer-mode`、`ATLAS_DEVELOPER_MODE=1` 或 `config.yml developer_mode: true`）；默认扫描 `<dir>/plugins`（`--plugins` 可覆盖）。
- **不加载插件、不执行插件代码、不启动被托管服务端**；只读取 manifest、`.atlas` 载荷、WASM 导入表与 Python 源码。
- 原生插件检查：缺失依赖/依赖版本不符（对照扫描到的插件 manifest）、WASM 导入中的未映射/未知 host API（`atlas.*` 对照 55 个已知导入（含 `now_ms`）；非 `atlas` 模块导入也报未映射）、旧 ABI（`register_command`/`set_command_args`）、未签名（按 `config.yml` 的 `signature_policy`，默认 `warn`）、`.disabled` 禁用态、manifest/载荷错误。
- Python 插件检查：`.py` 单文件/目录插件/`.mcdr`/`.pyz`；识别 `mcdreforged`/`mcdr` 导入与常用 MCDR API（`event_listener`/`command`/`tell`/`RText`/`SimpleCommandBuilder` 等）并标记为未映射（Python 兼容运行时未实现，FR-HOST-02/FR-PLG-12）；`requirements.txt` 记依赖未验证；`PLUGIN_METADATA` 记不可映射。
- 报告：逐插件列出 `[low]/[medium]/[high]` 与发现项，末尾汇总 high/medium/low 与总体风险；`--output FILE` 写报告；`--strict` 在存在 high 时退出 1（默认退出 0；未知子命令退出 2）。
- 范围：预检仅静态扫描；升级前配置 schema 与协议版本自检、失败回滚分别属 FR-EVO-01/02；不自动修改插件或配置。

### 11.23 P19 批次新增：磁盘配额与清理（FR-CAP-03，向后兼容）

- `config.yml` 新增：`plugin_data_quota_mb`（默认 16；0=禁用）、`cache_quota_mb`（默认 32；0=禁用）、`cache_max_age_seconds`（默认 604800；0=不按时间）、`cache_cleanup_on_start`（默认 true）。
- 插件数据目录：`<node>/data/<plugin_id>/`（KV `store.json` + 沙箱文件 `files/`）总配额；在 `store_set_json` 与 `file_write` 写前计算目录占用，超限返回 `-5`（不落盘）；`file_delete`/`store_delete` 可释放；不自动删除插件数据；无对应插件的 `data/<id>` 孤目录仅在显式 `storage prune --data-orphans` 时清除。
- 缓存目录：`<node>/.atlas/cache/`（签名信任根/吊销列表缓存 + `repo/` 预留仓库元数据缓存）按 `cache_quota_mb` 与 `cache_max_age_seconds` 清理：先删超过最大年龄的文件，再按 mtime 最旧优先删到不超配额；`run`/`cmd` 启动时（`cache_cleanup_on_start`）与 `storage prune` 触发；`plugin validate --cache-dir` 写入的缓存也受同一配额约束（由用户/后续清理）。
- 新 CLI：`atlas-cli storage stats [--dir PATH]`（打印各插件数据占用、总计、配额、缓存占用与配额）；`atlas-cli storage prune [--dir PATH] [--data-orphans]`（清理缓存；`--data-orphans` 删除孤数据目录并列出）。
- 测试：`p19_features.rs`（1：数据目录配额在文件/KV 写入与删除释放上的行为）；`storage.rs` 单元测试（2：缓存配额/年龄清理、数据孤目录与配置解析）；CLI e2e（2：`storage stats/prune` 与 `--data-orphans`；`run_plugin_data_quota_from_config`）。

### 11.25 P21 批次新增：节点调试口（FR-XS-14，默认关闭、仅回环、需鉴权）

- **P30 起需开发者模式**：`config.yml` 设 `developer_mode: true`，或 `run` 加 `--developer-mode`/`ATLAS_DEVELOPER_MODE=1`；未启用时若配置 `debug_http_enabled: true`，`run` 启动即报错退出 1（不静默忽略）。
- 默认关闭；显式配置 `debug_http_enabled: true` 且提供 `debug_http_token`（或 `debug_http_token_file`）后，`run` 才启动；`debug_http_bind` 默认 `127.0.0.1:18765`，**只允许回环地址**（非回环在启动前报错退出）。仅 `run` 启用（`cmd` 一次性执行不启动）。
- 鉴权：所有端点要求 `Authorization: Bearer <token>` 或 `X-Atlas-Token: <token>`；缺失/错误 → `401 {"error":"unauthorized"}`（带 `WWW-Authenticate: Bearer`）；token 比较为常量时间；启动日志不打印 token。
- 只读端点（`GET`）：
  - `/health`：`{"status":"ok","version","pid","uptime_seconds"}`
  - `/status`：`{"node":{pid,version,uptime_seconds},"server":{running,pid},"players":{online},"plugins":{loaded,installed},"failures":<n>}`（由主循环每轮刷新）
  - `/plugins`：`{"loaded":[id...],"loaded_count","installed_count"}`
  - `/failures`：`{"failures":[{plugin_id,stage,message}...]}`（最近 ≤20 条）
- 边界：非 `GET` → `405`；未知路径 → `404`；请求头 >16 KiB/超 64 行 → `431`；响应 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`、`Connection: close`；**无浏览器管理界面、无 CORS、无写操作/配置修改/插件操作**；每个请求逐条处理（2s 超时），不阻塞主循环。
- 测试：`debug_http.rs` 单元（2：配置校验/回环+token 文件、鉴权与各端点/405/404）；CLI e2e `run_debug_http_loopback_auth_and_status`（`run` 启动调试口后验证未鉴权/错误 token 401、`/status` 实时快照、`/plugins`、POST 405、未知 404、启动日志）。

### 11.26 P22 批次新增：指标导出（FR-OPS-06，默认关闭、Prometheus 文本、独立于日志上报）

- 配置：`metrics_enabled`（默认 false）、`metrics_bind`（默认 `127.0.0.1:18766`）、`metrics_token`/`metrics_token_file`（可选；**绑定非回环地址时必填**，否则启动失败）；仅 `run` 启用；启动打印 `[MCDR] 指标导出：http://<addr>/metrics（Prometheus 文本格式）`（不打印 token）。
- 端点：仅 `GET /metrics`（`Content-Type: text/plain; version=0.0.4`）；配置 token 后需 `Authorization: Bearer <token>` 或 `X-Atlas-Token`（缺失/错误 401）；非 GET 405；其他路径 404；无 CORS/HTML/写操作；`Cache-Control: no-store`、`X-Content-Type-Options: nosniff`。
- 指标清单（FR-OPS-06）：
  - 队列深度：`atlas_queue_depth{queue="log_report"}`、`atlas_queue_depth{queue="link_outbox"}`
  - 事件延迟分位：`atlas_event_dispatch_latency_seconds{quantile="0.5"|"0.9"|"0.99"}` + `_sum`/`_count`（`EventBus` 最近 ≤2048 次分发，微秒采样）
  - 插件耗时：`atlas_plugin_event_duration_seconds_sum/_count`、`atlas_plugin_command_duration_seconds_sum/_count`
  - trap/失败：`atlas_plugin_traps_total`、`atlas_plugin_rebuilds_total`、`atlas_plugin_events_failed_total`、`atlas_plugin_commands_failed_total`、`atlas_plugin_events_ok_total`、`atlas_plugin_commands_ok_total`
  - 日志解析吞吐：`atlas_log_lines_total`、`atlas_log_bytes_total`、`atlas_log_lines_per_second`、`atlas_log_bytes_per_second`（5s 窗口）
  - 跨服连接：`atlas_link_connected`、`atlas_link_state{state="online|degraded|offline"}`、`atlas_link_log_sent_total`/`dropped`/`filtered`/`errors`
  - 重连：`atlas_link_connect_attempts_total`、`atlas_link_reconnect_attempts_total`
  - 基础量：`atlas_uptime_seconds`、`atlas_node_pid`、`atlas_server_running`、`atlas_server_pid`、`atlas_players_online`、`atlas_plugins_loaded`、`atlas_plugins_installed`、`atlas_plugin_failures`
- 与 FR-XS-16 的边界：指标导出不写 `log.entry@v1`、不占用日志上报队列/限速；日志上报仍走原有链路。
- 抓取示例：`curl -H "Authorization: Bearer <token>" http://127.0.0.1:18766/metrics`。
- 测试：`metrics.rs` 单元（2：配置校验/非回环 token、Prometheus 渲染与端点鉴权/405/404）；`event.rs` 单元（1：分发延迟摘要）；`p22_features.rs`（1：插件回调耗时/trap 统计）；CLI e2e `run_metrics_prometheus_endpoint`（run 启动后抓取并校验指标行与鉴权）。

### 11.27 P23 批次新增：审计日志（FR-SEC-01，追加写 + 哈希链、可校验/导出）

- 存储：`<node>/logs/audit.log`（JSONL，一行一条）；轮转片段 `logs/audit-<首ts>-<末ts>.log`；锚点 `logs/audit.anchor`（`{"last_seq","last_hash"}`）。
- 条目字段：`seq`、`ts`（Unix 秒）、`source`（`console`/`remote`）、`actor`（原始操作者）、`principal`（映射后的权限主体）、`action`、`target`、`result`、`event_id`、`trace_id`（可选；仅非空写入以保持历史日志哈希兼容；FR-OPS-08）、`prev_hash`、`hash`。
- 防篡改：`hash = SHA-256(prev_hash + "\n" + canonical_fields_json)`；`prev_hash` 链式连接上一条（首条为 `0`×64 或锚点 `last_hash`）；`audit verify` 校验哈希、`prev_hash` 连续性、`seq` 连续性；任意字段篡改/删行/断链均报错并退出 1。
- 记录范围（当前原型）：
  - 控制台输入（`run` 主循环的每一行非空控制台命令，`cmd` 的一次性命令）：`action=console.command`、`actor=console`、`principal=console`、`result` 由输出启发式判断（含失败/错误/未知/权限不足/无法/拒绝/未找到 → `error`，否则 `ok`）；
  - 模块下发远程动作：`action=remote.console.command|remote.server.control|remote.reload|remote.query|remote.perm.apply|remote.player.observe|remote.bridge.message`、`source=remote`、`actor=module`、`principal=atlas:module`、`result=accepted`（受理即记；执行结果另经 `node.result@v1` 上报）；`event_id` 为下行事件 ID；
- 保留期与轮转：`audit_retention_days`（默认 30；启动时清理过期轮转片段并更新锚点；0=不清理）；`audit_max_file_bytes`（默认 8 MiB；写前超限轮转，链跨片段保持连续；0=不轮转）。当前 **不清理活动文件**（活动文件随轮转进入片段后再按保留期清理）。
- 写入失败：`try_append` 失败仅计数并告警（首次及每 100 次 stderr `[MCDR] 审计写入失败（累计 N 次，不阻塞主流程）`），不阻塞主循环。
- CLI：
  - `atlas-cli audit tail [--dir PATH] [--n N]`（最近 N 条摘要）；
  - `atlas-cli audit verify [--dir PATH]`（通过退出 0；失败退出 1 并列出错误）；
  - `atlas-cli audit export [--dir PATH] [--format jsonl|csv] [--output FILE] [--since UNIX] [--until UNIX]`（默认 JSONL 输出到 stdout；CSV 含表头）。
- 已知限制：远程动作载荷当前不含模块用户 ID，`actor=module`/`principal=atlas:module` 为占位（FR-PERM-03 的 `atlas:<模块用户ID>` 待模块鉴权身份接入）；远程动作审计记录受理结果，失败详情以 `node.result@v1`/`node.error@v1` 为准；仅控制台与远程动作已接入审计（插件 host API 拒绝/权限违规仍走失败记录/指标，尚未写入审计）；`audit.anchor` 仅用于保留期清理后的链校验。
- 测试：`audit.rs` 单元（3：链/篡改、轮转/锚点、导出与远程动作描述）；CLI e2e `run_audit_log_verify_export_and_tamper`（run 生成审计 → verify ok → tail/export CSV → 篡改后 verify 失败并报哈希不匹配）。

### 11.28 P24 批次新增：配置 schema 版本与迁移（FR-EVO-02，备份 + 原子替换）

- 版本键：`config.yml` 与 `.atlas/node.yml` 顶层 `schema_version`（当前支持 **1**；缺失视为 0 旧配置）。`init` 生成的默认模板与 `examples/minimal-node` 示例配置已含 `schema_version: 1`。
- 自动迁移：`NodeRuntime::load`（`run`/`cmd` 加载节点）时按版本链执行：
  - v0→v1：写入 `schema_version: 1`（MCDR 兼容键与其余内容保持不变）；
  - 迁移前把原文件复制为 `<file>.bak.<unix_ts>`；迁移结果写入同目录临时文件，再 `rename` 原子替换；
  - 应用/写入/替换任一失败：**原文件保持不变**，清理临时文件（应用失败时清理备份），返回错误并中止加载；
  - `schema_version` 高于当前支持版本：拒绝（不降级、不修改），错误提示升级程序；
  - 已是当前版本：不做任何写入/备份。
- CLI：`atlas-cli migrate config [--dir PATH] [--dry-run]`（默认应用迁移并打印备份路径；`--dry-run` 只报告 `schema_version X → 1` 计划与步骤，不写文件）；`atlas-cli migrate` 原有 `scan`/`precheck` 插件预检不变。
- 新增核心模块 `atlas_core::migration`（`CURRENT_CONFIG_SCHEMA`、`migrate_config_file`、`migrate_node_files`、`inspect_node_files`、可注入迁移链与失败步骤的 `migrate_config_file_with`）；后续新版本在 `default_migrations()` 追加 `from→to` 步骤即可。
- 备份不自动清理（保留用于回滚/审计）；`permission.yml` 不在本迁移范围（MCDR 兼容格式保持原位）。
- 测试：`migration.rs` 单元（3：旧配置迁移+备份+保留键+二次 no-op、未来版本拒绝且不改文件、失败迁移保留原文件并清理备份/临时文件）；CLI e2e `migrate_config_legacy_dry_run_apply_and_auto_on_run`（dry-run 不改文件 → 应用 + 备份 → 再次 dry-run 无需迁移 → 未来版本拒绝 → `run` 自动迁移旧配置）。

### 11.29 P25 批次新增：升级路径与升级前自检（FR-EVO-01，不自动升级进程）

- 原则：`atlas-cli` **不自动升级/替换自身进程**，也不自动重启节点；`upgrade` 只提供脚本化自检、备份、流程说明与回滚。
- `atlas-cli upgrade check [--dir PATH] [--target-protocol MAJOR.MINOR] [--strict]`：
  - `config_schema`：`config.yml`/`.atlas/node.yml` 待迁移 → `warn`（首次加载自动迁移并备份）；解析失败/未来版本 → `block`；
  - `plugins`：复用 FR-EVO-03 静态扫描；存在 high 风险 → `block`（列出插件）；仅 medium → `warn`；否则 `ok`；
  - `protocol`：当前节点协议 `1.0`（支持列表来自 `atlas-link::handshake::SUPPORTED_VERSIONS`）/ 帧版本 `v1`；`--target-protocol` 主版本不符或不在支持列表 → `block`，仅次版本差异 → `warn`；
  - `node_layout`：缺少 `config.yml` / `permission.yml` → `block`；
  - 退出码：存在 `block` → 1；`--strict` 时存在 `warn` 也 → 1；否则 0。
- `atlas-cli upgrade plan [--dir PATH]`：打印升级步骤（备份 → 自检 → 停节点 → 人工/脚本替换可执行文件 → 启动 → 升级后验证）、回滚步骤与**迁移期产生文件清理清单**（`config.yml.bak.*`/`node.yml.bak.*`、`plugins.before-rollback.*`、`.atlas/cache/*`、审计日志保留建议等）。
- `atlas-cli upgrade backup --dir PATH --output DIR [--with-plugins]`：备份 `config.yml`、`permission.yml`、`.atlas/node.yml`（存在才备份；可选 `plugins/`）并写 `backup.json`（`created_at`/`atlas_version`/`source_workdir`/`files`/`with_plugins`）；目标目录必须不存在或为空。
- `atlas-cli upgrade rollback --dir PATH --backup DIR [--with-plugins]`：按清单原子恢复配置（临时文件 + rename；恢复前校验备份文件齐全）；`--with-plugins` 时先把当前 `plugins/` 重命名为 `plugins.before-rollback.<ts>`（不删除），再复制备份的 `plugins/`；备份未含 plugins 时明确报错。
- 限制：`upgrade` 不下载/校验新版本二进制、不替换进程、不自动重启；`rollback` 仅恢复备份中的配置/插件，不处理 `.atlas/` 其他状态（outbox/keys 等不备份，避免误覆盖身份）；FR-EVO-04（回滚到 MCDR 2.16.x 的完整兼容清单）仍为独立项。
- 测试：`upgrade.rs` 单元（3：自检等级/未来版本与协议不兼容、备份回滚含插件与清单校验、计划步骤与清理清单）；CLI e2e `upgrade_check_backup_plan_and_rollback`。

### 11.30 P26 批次新增：链路追踪标识（FR-OPS-08，跨服消息 trace ID）

- **跨服消息携带 trace ID**：模块下发 `event.bridge@v1` 载荷可带可选 `trace_id`（字符串；仅 `[A-Za-z0-9_.:-]`、1–64 字节；空/非法 → 忽略并告警，不影响消息投递）；缺省时节点以该事件的下行 `event_id` 作为追踪 ID。
- **节点日志**：跨服消息写入 `logs/MCDR.log` 的行形如 `[bridge] <message> (trace_id=<id>)`（无 trace 时保持 `[bridge] <message>`）；控制台不打印该行（与既有行为一致）。
- **审计**：审计条目新增 `trace_id`（仅非空时写入规范字段，**与历史审计日志哈希兼容**；旧条目解析为 `""`）；远程动作 `trace_id`：跨服消息取载荷 `trace_id`（缺省 `event_id`），其余远程动作取 `event_id`（模块侧可用下行事件 ID 串到节点侧）；控制台命令 `trace_id` 为空；CSV 导出新增 `trace_id` 列；`audit verify` 校验范围包含 `trace_id`（篡改会使哈希不匹配）。
- **模块侧 → 节点侧串联**：模块按自己的 trace ID（或下行 `event_id`）下发 `event.bridge@v1`；节点日志与 `logs/audit.log` 中记录同一 `trace_id`，可用 `atlas-cli audit export --format csv`/`tail` 与节点日志对应排查；`node.result@v1` 仍按 `related_event_id` 回关联。
- 边界：`trace_id` 仅用于节点日志/审计；本地事件 `atlas.bridge_message` 的事件载荷仍为文本消息（插件暂不能通过 `event_field` 读取 trace；如需可在后续版本加入字段）；出站跨服事件（节点→模块）沿用 `event_id`/`related_event_id` 关联。
- 测试：`audit.rs` 单元（新增 trace 往返/旧格式无 `trace_id` 哈希兼容/桥接日志行/`describe_inbound` 4 元组）；`link.rs` 单元 `normalize_trace_id_accepts_safe_ids_only`；既有 `audit` CLI e2e 同步更新 CSV 表头断言。

### 11.31 P27 批次新增：健康与就绪探针（FR-OPS-07，默认关闭、仅回环、独立端口）

- 配置：`health_enabled`（默认 false；显式开启）、`health_bind`（默认 `127.0.0.1:18767`；**必须回环**，非回环启动失败）；仅 `run` 启用；启动打印 `[MCDR] 健康探针：http://127.0.0.1:<port>/healthz（就绪：/readyz；仅回环）`。
- 端口选择：独立端口（文档未规定同端口或独立端口；本实现选**独立端口**，默认 18767，避免与调试口 18765、指标 18766 混用，便于编排只暴露探针端口）。
- 端点（只读、无鉴权——仅回环本地探针；无 CORS/HTML/写操作；`Cache-Control: no-store`、`X-Content-Type-Options: nosniff`）：
  - `GET /healthz`（存活）：进程存活即 `200 {"status":"ok","pid":<pid>,"uptime_seconds":<n>}`，不依赖服务端/插件状态；
  - `GET /readyz`（就绪）：节点主循环已启动且未进入退出流程 → `200 {"status":"ready","server_running":<bool>,"server_pid":<pid|null>,"plugins_loaded":<n>,"plugins_installed":<n>}`；启动前/进入退出流程（`controller.should_exit()`）→ `503 {"status":"not_ready","ready":false,"shutdown":<bool>}`；
  - 其他路径 `404`；非 `GET` `405`；请求头 >8 KiB `431`。
- 就绪语义：就绪 = 节点主循环可服务（配置已加载、插件宿主已启动）；**不要求被托管服务端运行**（服务端状态在响应 `server_running` 字段中给出，编排侧可按需判定）；退出流程开始后立即 `503`，存活探测仍 `200`（进程尚在收尾）。
- 测试：`health.rs` 单元（2：配置默认值/回环校验、存活/就绪/退出/405/404）；CLI e2e `run_health_and_readiness_probes`（run 启动后验证 `/healthz` 200、`/readyz` 200 且含 server_running/plugins_loaded、POST 405、未知 404、启动日志）。

### 11.32 P28 批次新增：原生插件 API 版本化与弃用流程（FR-EVO-05，向后兼容）

- 版本定义：`atlas_core`/`atlas_plugin::manifest` 暴露 `PLUGIN_API_MAJOR=1`、`PLUGIN_API_MINOR=0`、`PLUGIN_API_VERSION="1.0"`；SDK 暴露 `ATLAS_PLUGIN_API_VERSION="1.0"`。
- manifest 新增可选 `api_version: "major.minor"`（当前 `"1.0"`；格式非法在 manifest 校验阶段拒绝）；缺失按 1.0 兼容旧插件；`init`/模板/示例清单已声明 `"1.0"`。
- 兼容承诺（当前主版本 1）：
  - 同主版本内只做向后兼容的增量（新增 `atlas.*` 导入、可选字段、可选导出；不删除/不改既有语义）；破坏性变更需提升主版本；
  - 宿主接受主版本相同且插件 minor ≤ 宿主 minor 的插件；主版本不同或 minor 更高 → 加载失败（`load` 失败，提示 `主版本不兼容` 或 `高于当前宿主`）；
  - 旧插件（未声明 `api_version`）按 1.0 处理；`migrate scan` 对不兼容 API 版本输出 high 风险项；`upgrade check` 的插件兼容性随之生效。
- 弃用流程：弃用项在文档与 `DEPRECATED_HOST_IMPORTS` 中登记（名称、弃用起始版本、计划移除主版本）；被弃用的导入**仍可加载并工作**，但插件加载时宿主记录 warn 级日志（如 `[plugin:<id>] 使用已弃用的宿主 ABI atlas.register_command（自 API 1.0 弃用，计划 API 2.0 移除；请迁移到新 ABI）`）；至少保留到下一个主版本再移除；当前弃用项：`atlas.register_command`、`atlas.set_command_args`（迁移到 `register_command_with_prefix`/`set_command_args_with_prefix`）。
- 测试：`p28_features.rs`（2：manifest/常量/宿主兼容拒绝与接受；旧 ABI 弃用告警但可加载并执行）；`migrate.rs` 单元（1：不兼容 `api_version: "2.0"` 报 high）；既有 `wasm_command_args_registration` 过滤弃用告警日志后断言业务日志。

### 11.33 P30 批次新增：开发者模式（默认关闭，隐藏仅对开发有效的功能）

- 开关：`config.yml` 顶层 `developer_mode`（默认 `false`）；也可用 CLI 全局参数 `--developer-mode`（可放在任意位置，如 `atlas-cli --developer-mode plugin pack <dir>`）或环境变量 `ATLAS_DEVELOPER_MODE=1|true|yes|on` 覆盖开启。`init` 默认配置包含 `developer_mode: false`。
- **关闭时（默认）隐藏并禁用**：
  - `debug_http_*` 节点调试口：若配置 `debug_http_enabled: true`，`run` 启动即报错退出 1（提示需开发者模式），不监听调试端口；
  - `plugin pack` / `plugin sign` / `plugin validate`：调用退出 2，提示 `仅在开发者模式下可用`；`usage` 与 `plugin` 子命令帮助不列出；
  - `migrate scan` / `migrate precheck`：调用退出 2，提示 `仅在开发者模式下可用`；`usage` 不列出（`upgrade check` 内部仍复用同一静态扫描，不受影响）；
  - `usage` 不列出上述入口；`--developer-mode` 时恢复列出。
- **保留可用（无需开发者模式）**：`init`、`run`、`cmd`、`plugin` 游戏内/控制台命令（load/reload/enable/disable/...）、`storage stats|prune`、`migrate config`、`audit tail|verify|export`、`upgrade check|plan|backup|rollback`、`metrics`、`health`、插件正常加载/执行（开发形态目录插件、签名策略等加载行为不变）。
- 生效范围：`--developer-mode`/环境变量对全部进程生效；`config.yml developer_mode: true` 对 `run`/`cmd`、`migrate scan --dir`、从工作目录运行的 `plugin ...` 生效（`plugin`/`migrate` 会读取 `--dir` 或当前目录的 `config.yml`）。`cmd` 不启动调试口，故仅 `run` 校验 `debug_http_enabled`。
- **权限与安全边界（P31 明确）**：开发者模式**只控制开发工具/调试口是否可用**，不是权限或安全旁路：
  - 不授予 admin/owner 等任何权限，不改变 `--as-player` 的权限判定；`!!atlas` 管理命令仍需 `admin`，玩家不能借开发者模式查询/修改管理信息或自提权；控制台仍为 owner（原有行为，与开发者模式无关）；
  - 不降低安全等级：`signature_policy`（含 `enforce`）照常生效，未签名/不受信任插件仍被拒绝；调试口仍要求非空 token 且**仅回环**（开发者模式下无/错 token 仍 401、缺 token 或非回环仍启动失败）；审计哈希链、插件权限校验/沙箱配额均不变；
  - 实现上权限/签名/鉴权/审计路径不读取开发者模式状态（仅 `usage`、`plugin`/`migrate` 开发子命令门禁与 `run` 调试口门禁使用）。
- 建议：生产环境保持 `developer_mode: false`；插件作者/调试节点在开发机开启，或临时用 `--developer-mode`/环境变量。
- 测试：`developer.rs` 单元（2：来源组合与环境值真值表、配置读取）；CLI e2e `developer_mode_hides_and_gates_dev_tools`（默认拒绝/usage 隐藏/运维命令可用/flag/env/config 开启）、`developer_mode_gates_debug_http_interface`（未启用拒绝调试口；启用后无/错 token 仍 401、缺 token/非回环仍拒绝启动）、`developer_mode_grants_no_privileges_and_keeps_signature_policy`（不授予权限、不能自提权、enforce 仍拒绝未签名插件）；既有 `plugin pack|sign|validate`/`migrate scan` 测试加 `--developer-mode`；`walkthrough.py` 同步。

### 11.33 P30 批次新增：开发者模式（默认关闭，隐藏仅对开发有效的功能）

- 开关：`config.yml` 顶层 `developer_mode`（默认 `false`）；也可用 CLI 全局参数 `--developer-mode`（可放在任意位置，如 `atlas-cli --developer-mode plugin pack <dir>`）或环境变量 `ATLAS_DEVELOPER_MODE=1|true|yes|on` 覆盖开启。`init` 默认配置包含 `developer_mode: false`。
- **关闭时（默认）隐藏并禁用**：
  - `debug_http_*` 节点调试口：若配置 `debug_http_enabled: true`，`run` 启动即报错退出 1（提示需开发者模式），不监听调试端口；
  - `plugin pack` / `plugin sign` / `plugin validate`：调用退出 2，提示 `仅在开发者模式下可用`；`usage` 与 `plugin` 子命令帮助不列出；
  - `migrate scan` / `migrate precheck`：调用退出 2，提示 `仅在开发者模式下可用`；`usage` 不列出（`upgrade check` 内部仍复用同一静态扫描，不受影响）；
  - `usage` 不列出上述入口；`--developer-mode` 时恢复列出。
- **保留可用（无需开发者模式）**：`init`、`run`、`cmd`、`plugin` 游戏内/控制台命令（load/reload/enable/disable/...）、`storage stats|prune`、`migrate config`、`audit tail|verify|export`、`upgrade check|plan|backup|rollback`、`metrics`、`health`、插件正常加载/执行（开发形态目录插件、签名策略等加载行为不变）。
- 生效范围：`--developer-mode`/环境变量对全部进程生效；`config.yml developer_mode: true` 对 `run`/`cmd`、`migrate scan --dir`、从工作目录运行的 `plugin ...` 生效（`plugin`/`migrate` 会读取 `--dir` 或当前目录的 `config.yml`）。`cmd` 不启动调试口，故仅 `run` 校验 `debug_http_enabled`。
- 建议：生产环境保持 `developer_mode: false`；插件作者/调试节点在开发机开启，或临时用 `--developer-mode`/环境变量。
- 测试：`developer.rs` 单元（2：来源组合与环境值真值表、配置读取）；CLI e2e `developer_mode_hides_and_gates_dev_tools`（默认拒绝/usage 隐藏/运维命令可用/flag/env/config 开启）、`developer_mode_gates_debug_http_interface`（未启用拒绝调试口；启用后调试口可用）；既有 `plugin pack|sign|validate`/`migrate scan` 测试加 `--developer-mode`；`walkthrough.py` 同步。

### 11.34 P32 批次新增：节点自监控（FR-CAP-04，字段沿用 FR-MGR-02）

- 采样资源与字段（**唯一字段集**，同时用于阈值判断、日志与 `node.resources@v1`）：
  - `memory_rss_bytes`：进程 RSS（字节；`sysinfo` 采集）；
  - `handle_count`：进程句柄/文件描述符数（Windows `GetProcessHandleCount`；Unix 统计 `/proc/self/fd` 或 `/dev/fd`；不可采集时省略）；
  - `disk_used_bytes`：节点自有目录 `logs/` + `data/` + `.atlas/` 占用（字节；不含 `plugins/`、`config/`）；
  - `log_report_queue_depth`：日志上报待发队列深度；`link_outbox_depth`：链路 outbox 深度。
- 配置（`config.yml` 的 `self_monitor.*`）：`enabled`（默认 `true`）、`interval_seconds`（默认 `10`，最小 1）、`memory_mb`（默认 `512`）、`handles`（默认 `4096`）、`disk_mb`（默认 `2048`）、`queue_depth`（默认 `800`）；阈值为 **0 表示关闭该项检查**；非法/缺失值回退默认；首次采样在启动后一个间隔（避免启动抖动）。
- 超阈值行为（每项独立判定，超过 `>` 阈值才告警；等于不告警；缺失采样跳过该项）：
  - 控制台输出 + 写入 `logs/MCDR.log`：`[self-monitor] 资源超阈值：memory_rss_bytes=<字节>（阈值 <字节> 字节）；handle_count=<n>（阈值 <n>）；...`；
  - `--link` 时上报 `node.resources@v1`（**P2** 通知/指标快照，可丢弃；`idempotency_key=node.resources:<event_id>`；`source.component=node`；载荷含资源字段 + `exceeded` + `summary` + `sampled_at` + `node_pid`）；未建会话时入 outbox；`--link` 之外只写日志。
- 边界：自监控不新增能力标识（`node.resources@v1` 属架构 §7.1「硬件与资源指标快照」P2 数据项）；不参与权限/安全判定；不写审计（仅日志 + 模块上报）；`plugins/`、`config/` 不计入 `disk_used_bytes`；资源采样失败只跳过对应项，不影响主循环。
- 测试：`self_monitor.rs` 单元（3：配置默认/覆盖/非法回退、各阈值与 0 关闭/等值不告警/缺失跳过、OS 采样与磁盘占用计算）；`link.rs` 单元 `node_resources_envelope_is_p2_with_mgr02_fields`（P2、字段与缺省省略）；CLI e2e `run_self_monitor_logs_and_reports_resources_when_exceeded`（interval=1s、低阈值触发：控制台/`logs/MCDR.log` + mock 模块收到 `node.resources@v1` P2 与字段）；既有链路测试的外发事件允许列表加入 `node.resources@v1`。

### 11.35 P33 批次新增：远程指令滥用防护（FR-XS-25，按来源限速 + 并发上限 + 拒绝审计）

- 背景：远程指令（模块下行 `console.command@v1`/`console.server@v1`/`console.reload@v1`/`query.request@v1`/`player.observe@v1`/`event.bridge@v1`/`perm.apply@v1`）此前无速率/并发上限；FR-XS-25 要求按来源维度限速与并发上限，超限拒绝并写审计。
- 配置（`config.yml` 的 `remote_limits.*`；`init` 默认模板含默认值）：
  - `enabled`（默认 `true`；`false` 关闭全部限制）；
  - `rate_per_second`（默认 `20`）、`burst`（默认 `40`）：每来源令牌桶（按毫秒差补令牌，cap=burst）；每条受理动作消耗 1 令牌；`rate_per_second=0` 或 `burst=0` 关闭速率限制；
  - `max_concurrent`（默认 `32`）：每来源并发上限 = 当前动作 + 队列中待执行动作；`0` 关闭并发限制；当前主循环同步执行动作，故该上限同时约束排队积压。
- 来源维度：限流器按 `source` 键独立计数（`BTreeMap<String, Bucket>`）；当前链路下行来源统一为 `module`（与审计 `actor=module`/`principal=atlas:module` 占位一致），模块用户身份接入后可传 `atlas:<模块用户ID>`；未来模块文件接口复用同一限流器。
- 判定顺序与超限行为（主循环受理前）：
  1. 并发检查（`current + queued > max_concurrent`）→ 拒绝 `NP.limit.concurrency_exceeded`；
  2. 速率检查（令牌不足 1）→ 拒绝 `NP.limit.rate_limited`；
  3. 拒绝（**不执行动作**）：不记 `accepted`，记审计 `result="denied"`（action/target/event_id/trace_id 同正常记录）；控制台与 `logs/MCDR.log` 输出 `[MCDR] 远程指令被拒绝：<action>（<速率超限|并发超限>；source=module；error_code=NP.limit.*）`；回 `node.result@v1` 失败（`source.component=limit`、`related_event_id`=下行事件 ID、`result=failed`、`failure_reason`、`error_code`）；
  4. 通过：消耗令牌、正常记 `accepted` 并执行；既有的参数校验/未知动作等失败路径不变。
- 边界与限制：节点当前未实现模块侧文件接口（`file.read@1`/`file.write@1`/`file.upload@1` 属 M1），故仅远程下行动作接入；插件 `atlas.file_*` 继续受 `files.*` 权限、`file_allowed_roots` 与 `plugin_data_quota_mb` 约束；限流状态在内存（重启清零）；不持久化；被拒绝的 query/player/perm/bridge 统一以 `node.result@v1` 失败回报（不再发 `query.answer@v1`/`perm.*`）。
- 测试：`remote_limits.rs` 单元（3：配置默认/覆盖/零值、令牌桶突发/补充/来源隔离、并发上限与关闭项）；CLI e2e `run_remote_rate_limit_rejects_and_audits`（burst=2 → 2 受理 + 2 `NP.limit.rate_limited`；审计 accepted×2/denied×2）、`run_remote_concurrency_limit_rejects_and_audits`（max_concurrent=2 → 2 受理 + 2 `NP.limit.concurrency_exceeded`；审计 accepted×2/denied×2）。

### 11.36 P34 批次新增：模块长期不可达时的自治模式（FR-XS-23 节点侧）

- 配置（`config.yml` 的 `autonomy.*`；`init` 默认模板含默认值）：
  - `enabled`（默认 `true`；`false` 关闭心跳感知/自治进入）；
  - `offline_downgrade_seconds`（默认 `300`；不可达累计达到该秒数后进入自治模式；`0`=不进入；上限 86400）；
  - `heartbeat_interval_seconds`（默认 `10`）、`heartbeat_degraded_seconds`（默认 `30`）、`heartbeat_offline_seconds`（默认 `90`）：传给链路 `HeartbeatConfig`（判降级/判离线阈值）；配置夹取保证 `interval ≤ degraded ≤ offline`。
- 心跳阈值感知：链路状态 `online`/`degraded`/`offline` 由心跳状态机判定；状态变化时节点输出并写 `logs/MCDR.log`：
  - `[autonomy] 心跳降级：模块不可达已 X 秒（判降级阈值 Y 秒）`
  - `[autonomy] 心跳离线：模块不可达已 X 秒（判离线阈值 Z 秒）`
- 离线时长超阈值后的降级动作：不可达（非 `online`）从首次观察到 `degraded`/`offline` 起累计；达到 `offline_downgrade_seconds` 后进入**自治模式**：
  - 控制台与 `logs/MCDR.log`：`[MCDR] 模块不可达已 X 秒（阈值 Y 秒），进入自治模式：本地事件/插件/服务端继续运行；远程指令不可用；跨服外发与日志按 outbox/日志队列策略缓冲；权限变更待恢复后按最新状态覆盖`；
  - 指标：`atlas_autonomy_mode 1`、`atlas_autonomy_offline_seconds <累计秒>`；
  - 恢复 `online`：输出 `[MCDR] 模块恢复连接，退出自治模式（累计不可达 X 秒）`，指标归 0；
  - 自治期间本地事件总线、插件、服务端、命令、`!!atlas` 控制照常；模块不可达时的阻塞型 gate 仍按本地默认策略（放行）处理（既有行为）。
- 远程指令积压上限与丢弃策略：由 P33 `remote_limits` 承担（`max_concurrent`=当前动作 + 队列待执行；超限拒绝并写审计 `denied`；模块离线时无下行指令、不额外缓存）。
- 跨服消息缓冲上限与溢出策略：由既有链路 outbox（P0 不丢、P2→P1 丢最旧、容量上限、断点续传）与日志上报队列（`log_report.max_queue` 满丢最旧）承担；入站 `event.bridge@v1` 在线时立即派发、离线时无入站，不另设自治缓冲。
- 权限变更延后应用（`PendingPermissions`）：
  - `perm.apply@v1` 到达时先入待应用队列（**只保留最新快照**；旧待应用被覆盖并计入 `superseded`，输出 `[MCDR] 权限待应用已更新为最新版本（version=...；旧待应用被覆盖，撤销优先）`），随后立即尝试写入；
  - 写入失败（如 `permission.yml` 暂不可解析/不可写）：保留待应用，按约 500ms 间隔重试补写；成功时输出 `[MCDR] 权限延后写入成功（version=...；按最新状态覆盖，撤销优先）` 并回报 `perm.written@v1`（`related_event_id` 为原下行事件 ID）；
  - **撤销优先/最新覆盖**：写入为五个等级列表整表覆盖，最新快照中不存在的玩家即被撤销；旧待应用已被新快照替换，不会回滚授权；
  - 加载生效仍沿用既有机制（`!!atlas reload permission` 或重启加载）；待应用队列在内存中（重启后由模块重发最新快照；模块侧离线期间的排队/最终一致性不在本仓库）。
- 指标清单新增：`atlas_autonomy_mode`（0/1）、`atlas_autonomy_offline_seconds`。
- 边界：`--link` 未启用时不产生自治事件；模块侧在节点离线期间的权限变更排队与跨服消息重发由模块负责；节点侧不新增第二套远程指令/跨服消息缓冲。
- 测试：`autonomy.rs` 单元（4：配置/心跳映射与夹取、心跳感知与进入/恢复退出/降级转离线、禁用与 0 阈值、权限待应用最新覆盖与撤销补写）；CLI e2e `run_autonomy_mode_enters_after_unreachable_threshold`（不可达 1 秒 → 心跳离线 + 进入自治日志）、`run_perm_apply_latest_snapshot_wins_and_revokes`（连续 v1/v2 → 最终 v2；Alice/Bob 被撤销、Carol 保留；两次 written 回报）；`metrics.rs` 渲染测试补充自治指标。

### 11.36 P34 批次新增：模块长期不可达时的自治模式（FR-XS-23 节点侧）

- 配置（`config.yml` 的 `autonomy.*`；`init` 默认模板含默认值）：
  - `enabled`（默认 `true`；`false` 关闭心跳感知/自治进入）；
  - `offline_downgrade_seconds`（默认 `300`；不可达累计达到该秒数后进入自治模式；`0`=不进入；上限 86400）；
  - `heartbeat_interval_seconds`（默认 `10`）、`heartbeat_degraded_seconds`（默认 `30`）、`heartbeat_offline_seconds`（默认 `90`）：传给链路 `HeartbeatConfig`（判降级/判离线阈值）；配置夹取保证 `interval ≤ degraded ≤ offline`。
- 心跳阈值感知：链路状态 `online`/`degraded`/`offline` 由心跳状态机判定；状态变化时节点输出并写 `logs/MCDR.log`：
  - `[autonomy] 心跳降级：模块不可达已 X 秒（判降级阈值 Y 秒）`
  - `[autonomy] 心跳离线：模块不可达已 X 秒（判离线阈值 Z 秒）`
- 离线时长超阈值后的降级动作：不可达（非 `online`）从首次观察到 `degraded`/`offline` 起累计；达到 `offline_downgrade_seconds` 后进入**自治模式**：
  - 控制台与 `logs/MCDR.log`：`[MCDR] 模块不可达已 X 秒（阈值 Y 秒），进入自治模式：本地事件/插件/服务端继续运行；远程指令不可用；跨服外发与日志按 outbox/日志队列策略缓冲；权限变更待恢复后按最新状态覆盖`；
  - 指标：`atlas_autonomy_mode 1`、`atlas_autonomy_offline_seconds <累计秒>`；
  - 恢复 `online`：输出 `[MCDR] 模块恢复连接，退出自治模式（累计不可达 X 秒）`，指标归 0；
  - 自治期间本地事件总线、插件、服务端、命令、`!!atlas` 控制照常；模块不可达时的阻塞型 gate 仍按本地默认策略（放行）处理（既有行为）。
- 远程指令积压上限与丢弃策略：由 P33 `remote_limits` 承担（`max_concurrent`=当前动作 + 队列待执行；超限拒绝并写审计 `denied`；模块离线时无下行指令、不额外缓存）。
- 跨服消息缓冲上限与溢出策略：由既有链路 outbox（P0 不丢、P2→P1 丢最旧、容量上限、断点续传）与日志上报队列（`log_report.max_queue` 满丢最旧）承担；入站 `event.bridge@v1` 在线时立即派发、离线时无入站，不另设自治缓冲。
- 权限变更延后应用（`PendingPermissions`）：
  - `perm.apply@v1` 到达时先入待应用队列（**只保留最新快照**；旧待应用被覆盖并计入 `superseded`，输出 `[MCDR] 权限待应用已更新为最新版本（version=...；旧待应用被覆盖，撤销优先）`），随后立即尝试写入；
  - 写入失败（如 `permission.yml` 暂不可解析/不可写）：保留待应用，按约 500ms 间隔重试补写；成功时输出 `[MCDR] 权限延后写入成功（version=...；按最新状态覆盖，撤销优先）` 并回报 `perm.written@v1`（`related_event_id` 为原下行事件 ID）；
  - **撤销优先/最新覆盖**：写入为五个等级列表整表覆盖，最新快照中不存在的玩家即被撤销；旧待应用已被新快照替换，不会回滚授权；
  - 加载生效仍沿用既有机制（`!!atlas reload permission` 或重启加载）；待应用队列在内存中（重启后由模块重发最新快照；模块侧离线期间的排队/最终一致性不在本仓库）。
- 指标清单新增：`atlas_autonomy_mode`（0/1）、`atlas_autonomy_offline_seconds`。
- 边界：`--link` 未启用时不产生自治事件；模块侧在节点离线期间的权限变更排队与跨服消息重发由模块负责；节点侧不新增第二套远程指令/跨服消息缓冲。
- 测试：`autonomy.rs` 单元（4：配置/心跳映射与夹取、心跳感知与进入/恢复退出/降级转离线、禁用与 0 阈值、权限待应用最新覆盖与撤销补写）；CLI e2e `run_autonomy_mode_enters_after_unreachable_threshold`（不可达 1 秒 → 心跳离线 + 进入自治日志）、`run_perm_apply_latest_snapshot_wins_and_revokes`（连续 v1/v2 → 最终 v2；Alice/Bob 被撤销、Carol 保留；两次 written 回报）；`metrics.rs` 渲染测试补充自治指标。

### 11.37 P36 批次新增：异步事件监听器（FR-EVT-06，事件层；阻塞型事件等待）

- 背景：FR-EVT-04/06 要求监听器按优先级升序执行，阻塞型事件等待全部回调（含异步监听器）完成，不因回调为异步而提前放行；FR-EVT-06 属映射层语义（Python `async def` 监听器），Python 运行时（FR-HOST-02/FR-PLG-12）当前未实现。本批次先落地**事件层原语**，供映射层/嵌入方接入。
- API（`atlas_core::event::EventBus`）：
  - `register_async(event, priority, owner, handler) -> Result<u64, EventError>`：注册异步监听器（`Handler` 在独立工作线程执行）；
  - `register_fallback_async(priority, owner, handler) -> u64`：异步自定义事件兜底监听器；
  - `async_listener_count(event) -> usize`：诊断/测试用；
  - 优先级（默认 1000）/注册顺序 / `owner` 批量注销与同步监听器一致；`unregister`/`unregister_owner` 不强制中止已启动的异步任务。
- 派发语义：
  - **阻塞型事件**（事件名属于 `mcdr.server_start_pre`/`mcdr.server_stop`/`mcdr.mcdr_stop`）：`dispatch` 自动等待；`dispatch_blocking` 强制等待（即使事件名非阻塞，用于映射层显式语义）。按 `(priority, id)` 升序执行；遇到异步监听器启动工作线程并 `join` 等待其完成后再执行后续监听器/返回；异步监听器对 `set_payload`/`cancel` 的修改对后续监听器可见；panic 被隔离并计入 `failed`；
  - **非阻塞事件**：同步监听器内联执行；异步监听器启动后**不等待**（fire-and-forget），`dispatch` 立即返回；其修改/取消不保证影响后续监听器；panic 仍被隔离并记录到后台错误列表；
  - `DispatchReport` 新增：`async_started`（启动数）、`async_awaited`（已等待数）、`async_pending`（未等待数）；`failed` 计同步 panic + 被等待的异步 panic/启动失败；非阻塞异步 panic 通过 `pending_errors()`/`take_errors()` 合并读取（`pending_errors` 现返回 `Vec<ListenerError>`）。
- 边界与兼容：
  - 原生 WASM 插件回调仍为同步（插件转发监听器仍同步注册，P8 事件修改/取消语义不变）；
  - 阻塞型事件在节点插件路径仍只走 gate（`atlas_on_gate`；不进总线，插件收不到，见 PLUGIN_DEV §7.1）；本能力不会把阻塞事件广播给插件；未来 Python 映射层可将 `async def` 监听器注册为异步监听器，并在阻塞型事件释放前经 `dispatch_blocking`/gate 流程等待完成；
  - 非阻塞事件的异步监听器不参与同步监听器的顺序保证（不等待）；如需顺序/修改可见请使用阻塞型事件或 `dispatch_blocking`；
  - **FR-XS-25 文件接口部分（已随 P37 落地）**：节点 M1 文件接口（`file.read@1`/`file.write@1`/`file.upload@1`）复用 `remote_limits` 按来源限流/并发，超限拒绝并写审计 `denied`；不得另立限流/字段集；详见 §11.38。
- 测试：`crates/atlas-core/tests/event.rs` 新增 5 个（阻塞型异步监听器被等待且修改载荷对后续可见、阻塞型异步取消后续监听器、非阻塞异步不等待、异步 panic 隔离/记录、异步兜底监听器与 owner 注销）；既有事件测试更新 `DispatchReport` 字段。

### 11.38 P37 批次新增：受限目录文件接口（FR-XS-12 M1 读写/分片上传 + FR-XS-25 文件限流）

- 背景：FR-XS-12 要求节点提供受限目录文件接口（模块在主机无 SSH/主机能力不足时的降级通道），节点侧白名单为硬边界；M0 只读 + 敏感分级，M1 补读写与分片上传；写入必须原子写（先临时文件再替换，不得半写）；FR-XS-25 要求文件接口也按来源限速/并发、超限拒绝并写审计。架构未定义下行字段，以下为**节点侧原型协议**（后续按架构定稿同步）。
- 配置（`config.yml` → `file_interface.*`）：
  - `enabled`（默认 true）、`allowed_roots`（默认 `[]`；绝对路径或相对 `<workdir>`；规范化后匹配；**空=全部拒绝**；不存在的根目录启动时告警忽略）；
  - `max_read_bytes`（默认 512 KiB）、`max_write_bytes`（默认 512 KiB）、`chunk_size`（默认 256 KiB）——配置值夹取到 1–512 KiB（单帧上限 1 MB 内留信封余量）；`max_upload_bytes`（默认 64 MiB）；`max_concurrent`（活跃上传会话上限，默认 2；0=不限）；`upload_idle_timeout_seconds`（默认 600）。
- 能力（AC-XS-14）：仅 `enabled && allowed_roots 非空（至少一个有效目录）` 时，Hello 上报 `file.read@1`、`file.write@1`、`file.upload@1`；否则省略（模块隐藏入口）。能力在启动握手时确定，改配置后需重启 `run`。
- 协议（下行 → 响应；回执均带 `related_event_id` 与 `source.component=file`）：
  - `file.read@v1`（需 `file.read@1`）：载荷 `{ "op": "list" | "read", "path": "...", "offset"?: u64, "length"?: u64 }` → `query.answer@v1`：
    - `list`：`kind=file_list`；`data = { path, entries: [{name, kind:"file"|"dir"|"other", size?, sensitivity}], truncated }`；按名排序；跳过 `.atlas-upload-*`/`.atlas-write-*`；最多 1000 项（超出 `truncated=true`）。
    - `read`：`kind=file_read`；`data = { path, offset, length, size, eof, sensitivity, data }`（`data` 为 CBOR bytes）；`length` 缺省 `min(max_read_bytes, size-offset)`，显式 `length` 超上限 → `NP.file.too_large`；`offset > size` → `NP.file.invalid_request`。
    - 失败：`ok=false`，带 `failure_reason` 与 `error_code`（`NP.file.*`）。
  - `file.write@v1`（需 `file.write@1`）：载荷 `{ "path": "...", "data": <bytes>, "create_dirs"?: bool（默认 true） }` → `node.result@v1`（`result=success|failed`）。原子写：同目录 `.atlas-write-*` 临时文件 → `write_all` + `sync_all` → `rename` 覆盖目标；失败清理临时文件；`data` 超 `max_write_bytes` → `NP.file.too_large`；目标为目录 → `NP.file.is_directory`。
  - `file.upload@v1`（需 `file.upload@1`）：载荷 `{ "op": "begin"|"chunk"|"finish"|"abort", "upload_id": "<[A-Za-z0-9_-]{1,64}>", ... }` → `node.result@v1`：
    - `begin`：`path` + `total_size`（≤ `max_upload_bytes`）；创建同目录 `.atlas-upload-<upload_id>.part`；活跃会话达 `max_concurrent` → `NP.file.upload_limit`；`upload_id` 已存在/非法 → `NP.file.invalid_request`；
    - `chunk`：`offset`（必须等于已接收字节数，顺序写）+ `data`（≤ `chunk_size`）；不匹配 → `NP.file.invalid_chunk`；越界 → `NP.file.too_large`；
    - `finish`：已接收必须等于 `total_size`（否则 `NP.file.invalid_chunk`）；`sync_all` + `rename` 原子替换；成功后清会话；
    - `abort`：删除临时文件与会话；未知 `upload_id` → `NP.file.upload_not_found`；
    - 超时会话由主循环按 `upload_idle_timeout_seconds` 清理。
- 白名单与路径规范化：相对路径基于 `<workdir>`，绝对路径按绝对；先词法规范化（处理 `.`/`..`，越根拒绝），再对最长已存在前缀 `canonicalize`（解析符号链接）并拼接不存在后缀；最终路径必须等于/位于某个规范化白名单根内，否则 `NP.file.outside_whitelist`。白名单是节点硬边界；模块侧权限组授权根目录与节点白名单的交集由模块侧 + 节点白名单共同保证（节点不感知模块用户/权限组）。
- 敏感分级（`sensitivity`）：`secret` = `.atlas/keys/` 下任意文件、`node.key`、`.env`/`.env.*`、`id_rsa*`/`id_ed25519*`、扩展名 `key/pem/p12/pfx/jks/keystore/secret` 或文件名含 `secret`/`credential`/`password`/`token` → 读/写/上传一律拒绝（`NP.file.sensitive_denied`，审计 `denied`）；`sensitive` = `yml/yaml/properties/json/toml/ini/conf/cfg/xml` → 允许读写，响应/列表标记 `sensitive`；其余 `normal`。`list` 会列出 secret 条目的名称与分级（不返回内容）。
- 滥用防护（FR-XS-25）：文件请求与其他远程动作共用 `remote_limits`（来源 `module` 的令牌桶 + 并发上限）；超限在受理前拒绝、审计 `denied`、读请求回 `query.answer` 失败 / 写与上传回 `node.result` 失败（`NP.limit.rate_limited` / `NP.limit.concurrency_exceeded`）；上传会话另有 `file_interface.max_concurrent` 上限。
- 审计（FR-XS-12 / AC-XS-07 / AC-XS-27）：文件请求每个只记一条最终审计，`action` 为 `remote.file.read`/`remote.file.write`/`remote.file.upload`，`target` 为 `op:path`（上传含 `upload_id`），`result` 为 `ok`/`error`/`denied`（越权、敏感、上传会话上限、限流拒绝均 `denied`），不记 `accepted`；`trace_id` 取 `event_id`；控制台/节点日志对拒绝输出 `[MCDR] 文件读取/写入/上传被拒绝：...（NP.file.*：...）`。
- 限制（当前原型）：不提供删除/重命名/移动/目录创建操作（操作集合仅列目录、读取、写入、分片上传；写/上传会原子覆盖已有文件）；写入/上传不保留旧文件版本；节点崩溃可能残留隐藏临时文件（正常 finish/abort/超时清理）；不自动创建白名单根目录；模块授权交集与用户身份在模块侧，节点只强制白名单/敏感/限额/审计。
- 测试：`file_interface` 单元 5 个（配置/能力/路径规范化 + 符号链接逃逸、读/列目录/限制/敏感、原子写/越权/敏感/大小、上传会话顺序/并发/超时/中止/敏感、审计目标格式）；`atlas-cli` e2e 3 个（读/列目录/写/分片上传/越权/敏感 + 审计 verify；文件限流复用 `remote_limits`；默认空白名单全部拒绝）；`atlas-link` 能力清单单测 1 个（仅配置后出现 file.*）。

### 11.39 P38 批次新增：Atlas Configuration Hub Phase 1（Config Core + CLI）

- 目标与范围：统一配置管理核心（Phase 1）。新增 `crates/atlas-config`（`ConfigService`、Provider、Schema、Registry、权限判定、历史/备份/回滚、原子写/锁/脱敏/审计 sink）；CLI 新增 `config` 顶层命令。完整设计/API/Provider/Schema/权限/限制见 `docs/CONFIG_HUB.md`；Phase 2–5（Minecraft 发现、WASM Host API、远程协议、生态适配器）见该文档路线图。
- 已实现 CLI（只调用 `ConfigService`，不直接读写文件）：
  ```powershell
  atlas-cli config list [--category atlas] [--output json]
  atlas-cli config describe atlas.node [--output json]
  atlas-cli config get atlas.node --path handler
  atlas-cli config set atlas.node log_report.max_queue 500 --expected-revision 1 --output json
  atlas-cli config set atlas.node handler paper --dry-run --expected-revision 2
  atlas-cli config patch atlas.node --file patch.json --expected-revision 2 --output json
  atlas-cli config validate atlas.node [--file candidate.yml] [--output json]
  atlas-cli config diff atlas.node [--from 1] [--to 3] [--output json]
  atlas-cli config history atlas.node [--limit 20] [--output json]
  atlas-cli config backup atlas.node [--output json]
  atlas-cli config rollback atlas.node --revision 1 --expected-revision 3 --output json
  ```
  - 值解析：默认先 JSON（数字/布尔/null/数组/对象/带引号字符串），失败按字符串；`--raw` 强制字符串、`--json-value` 要求合法 JSON。
  - `--output json`：成功 `{"ok":true,"result":...}`；错误 `{"ok":false,"error":{code,message,...}}`；`validate` 返回 `{"ok":<合法?>,"result":...}`；外部变更提示写 stderr。退出码 0/1（参数解析错误 2）。
  - 修改响应字段：`persisted`、`dry_run`、`revision_before/revision`、`changed_paths`、`diff`（脱敏）、`warnings`、`persisted_state`、`applied`（Phase 1 恒 false）、`apply_state`（`pending_restart`/`pending_reload`/`not_applied`）、`pending`、`reload_strategy`、`restart_required`、`backup`、`validation`。**写文件 ≠ 运行时生效**；`applied_revision` 仅在 Phase 2 的显式 reload/apply/重启成功后推进。
  - 默认配置 `config.yml` 新增 `config_hub` 段（见 §3.1 配置表）；`schema_version` 保持 1。`atlas.node` 的 Schema 保守将多数节点键标为 `server_restart`（变更后 `pending_restart`）。
- 已实现格式保留 Provider：
  - YAML：自研保留原文子集 CST + 最小编辑；支持块映射/序列、`- key: value` 序列映射、流式集合、引用/转义、块标量 `|`/`>`（读+保留）、注释/顺序/未知键；锚点/别名/标签/合并键/多文档/复杂键拒绝（`CONFIG_FORMAT_UNSUPPORTED`）。
  - JSON：严格 JSON + 键顺序/缩进/空白最小编辑；对象增删改、数组替换/追加/删除；注释/尾逗号/重复键拒绝。
  - TOML：`toml_edit`（注释/格式保留）；表/内联表/数组表按路径读写；无 null。
  - Properties：注释/顺序/续行/转义/空白保留；扁平键（`view-distance` 即键名）；UTF-8/Latin-1；重复键 last-wins。
  - Runtime：`atlas.runtime` 只读；Custom：接口/占位（Phase 5）。
  - 默认 `PreserveOnly`；无法保留结构 → `CONFIG_UNSUPPORTED_EDIT`；整文档替换需显式 Canonical（`apply_document`；产生 `canonical_rewrite` 警告、注释丢失）。
- 状态/安全：`.atlas/config-hub/`（state/backups/manual-backups/history/locks）；revision 跨 CLI 进程持久化；写锁（30s 陈旧锁清理、默认等待 2s）；写前 `expected_revision`+hash 冲突检测；外部修改拒绝覆盖（`refresh`/重开采纳并 revision+1；外部事件）；提交前 hash 复核；临时文件+fsync+rename+Unix 目录同步；写前磁盘空间检查；符号链接/父目录越界拒绝；`config_hub.require_backup` 控制快照失败是否阻止提交。
- 权限（Phase 1 已实现判定；插件/远程接线 Phase 3/4）：旧 `config.read/write` 仅本插件配置；细粒度类别/保护 ID/secret/`config_grants`/远程策略常量与判定已实现，测试覆盖；**当前插件 manifest 仍只接受旧 18 项权限**（Phase 3 扩展），CLI 以本地 owner 运行。完整矩阵见 `docs/CONFIG_HUB.md`。
- 脱敏：secret 字段在 `get`（无 `config.secret.read`）、history、diff、事件、审计中为 `"[REDACTED]"`；历史/审计不含 secret 明文；快照/手动备份为原始文件副本，位于 `.atlas/config-hub/`（仅节点账户，不经 API 返回内容）。
- 已知限制（Phase 1）：仅内置 `atlas.node`/`atlas.node_settings`/`atlas.runtime`；无 Minecraft 发现/`config discover`、无 `config reload/apply`、无 Watcher 主循环、无插件/远程接口；`NodeRuntime::load` 仍按旧方式补齐默认值（Phase 2 收口前避免与 `config` CLI 同时写 `config.yml`，见 `docs/CONFIG_HUB.md` §5）。
- 测试：`atlas-config` 44（Provider 26、Schema 4、Permissions 4、Service 集成 6、其它 4）；CLI e2e +2；全量 **448**；`walkthrough.py` OK。

### 11.40 P39 批次新增：Atlas Configuration Hub Phase 2（Minecraft Integration + 旧写路径收口）

- 范围：在 P38 Config Core 上接入 Minecraft/Atlas 配置发现、内置 Schema、权限文件、Watcher、Reload/Apply 与旧写路径收口；新增 `config discover/reload/apply`。完整语义/限制见 `docs/CONFIG_HUB.md` §2.12–§2.19。
- 自动发现与注册：
  - 根：`working_directory`（默认 `server`）+ legacy `workdir` 根 + `config_hub.discovery.extra_roots`（必须在 workdir 内；越界/绝对在外 warning 跳过）；同一文件 server > legacy > extra 去重；排除 `.atlas`/logs/cache/world*/data/backup*/libraries/versions/密钥/`usercache.json`/`version_history.json`/符号链接；上限 `max_files=300`/`max_depth=6`/`max_file_bytes=2MiB`。
  - 已知 ID：`minecraft.server.properties`、`minecraft.ops`、`minecraft.whitelist`、`minecraft.banned_players`、`minecraft.banned_ips`、`minecraft.bukkit`、`minecraft.spigot`、`minecraft.paper.global`、`minecraft.paper.world_defaults`；泛发现：`minecraft.config.<slug>`（`config/**`）、`minecraft.plugins.<plugin>.<slug>`（`plugins/**`）、`minecraft.mods.<slug>`（`mods/**`）、`discovered.<slug>`（extra 根）；泛发现默认 `Unvalidated`/只读。
  - 组件检测（优先级 Paper > Spigot > Bukkit > NeoForge > Forge > Fabric > Vanilla）+ 置信度 + 版本（`version_history.json`/`version.json`）；不读日志。
  - `ConfigService::open` 与 `run` watcher 自动注册；`atlas-cli config discover` 重新扫描并展示（`--register` 对未注册候选补登记；`--no-register` 仅展示）；发现不授予写权限。
- 内置 Schema（保守；不设版本默认值；未知键保留并 warning）：
  - `minecraft.server.properties`：Properties 扁平键全字符串；`difficulty`/`gamemode`/布尔字符串 enum；数字 pattern；`rcon.password`、`management-server-tls-keystore-password` 为 `secret`（history/diff/事件/审计脱敏）；`ServerRestart`。
  - `minecraft.ops`（数组；`level` 0..4）、`whitelist`、`banned_players`、`banned_ips`：`None`（不假设生效）。
  - `bukkit`/`spigot`/`paper.global`/`paper.world_defaults`：宽松对象 + 未知键 warning；`ServerRestart`（保守）。
  - `atlas.permission`：`default_level` enum `[owner, admin, helper, user, guest]`；五个等级字符串数组；未知顶层键允许；`None`；保护 ID（读需 `config.permissions.read`，写需 `config.permissions.write`；普通 `config.write`/`config.minecraft.write`/grants 无效）。
- Watcher（`run` 主循环，无独立线程）：
  - `config_hub.watch.interval_seconds`（默认 2s；0/禁用）；外部修改与上一快照 diff：有效 → revision+1、`changed_paths`、pending（纯注释变更不置 pending）、history `external`、`external_changed` 事件（总线上打印 `[event] atlas.config.external_changed | {...}`）；解析/Schema 失败 → `ParseError` + `valid=false`，不覆盖、不可写；恢复为最后有效原文 → 清错误不推进 revision；删除 → `NotFound`/`valid=false`；重建 → revision+1；新文件自动注册并 `discovered`。
  - 自写抑制靠 hash；`external` 事件的 `changed_paths`/`diff` 脱敏；`run` 中经 Hub 的旧路径写入不会触发外部变更（hash 已更新）。
- Reload / Apply：
  ```powershell
  atlas-cli config reload minecraft.ops --dir D:\mc-atlas            # 无 reload 策略 → applied=false / apply_state=file_only
  atlas-cli config reload minecraft.server.properties --dir D:\mc-atlas  # 待重启 → exit 1 / CONFIG_RESTART_REQUIRED
  atlas-cli config apply minecraft.server.properties --restart --dir D:\mc-atlas  # 离线仅请求重启（restart_requested=true；pending=restart；applied=false）
  ```
  - 离线 CLI 不执行组件热重载/插件重载/服务端重启；`apply --restart` 仅 `restart_requested` + 保留/置 `PendingRestart`；实际重启/重载完成后由运行中的主循环（Phase 3/4 插件/远程）调用 `mark_applied(Restart|Reload)`；启动装载用 `Startup`（服务端尚未启动）。
  - `CONFIG_RESTART_REQUIRED`（reload 遇到待重启）、`CONFIG_RELOAD_UNSUPPORTED`（离线遇到待热重载/插件重载）、`file_only`（`None` 策略不推进 `applied_revision`）。
  - `!!atlas reload config`：经 Hub 补齐默认键并重载 `NodeRuntime.config`；无 pending 标记 applied，待重启保留 pending；`!!atlas permission` 立即更新运行时权限（`atlas.permission` 为 `None` 策略，不推进 applied_revision）；`perm.apply@v1` 仍为“待加载生效”。
- 旧写路径收口（`run`/`cmd`）：
  - `config.yml`：启动/`reload config` 缺失默认键经 Hub 补齐（保留注释/未知键/已有值；一次 `patch`；历史/审计）；首次启动创建 `.atlas/config-hub/`。
  - `permission.yml`：`!!atlas permission set/remove/setdefault`、插件 `permission_set`、`perm.apply@v1` 经 `apply_text`（原子写/历史/审计/快照）；保留 `PermissionFile` 格式、`extra` 未识别键、`PermissionMeta` 头部；消息/权限语义不变；非语义注释不保留（与旧行为一致）；`audit` 动作 `config.apply`（actor=console/plugin:<id>/module/system）。
  - `atlas-cli config set/patch atlas.permission` 走 YAML 最小编辑（保留注释/未知键）。
  - 审计经 `QueueAuditSink` 按序刷入既有 `AuditLog`（哈希链可校验）；`audit verify` 通过。
- 事件/插件：`atlas.config.*`（10）加入 `ATLAS_EVENTS`（12）；`run` 总线打印/日志；插件投递需 `config.watch`（Phase 2 manifest 尚不接受 → 插件不会收到；Phase 3 开放声明与 `config_hub_call`）。
- 测试：当前 **493**（core 98、link 67、plugin 104、sdk 2、cli 136 = 57 单元 + 79 集成、atlas-config 86 = 38 单元 + 48 集成）；Phase 2 新增 45（discovery 22、minecraft_schema 16、phase2 4、CLI e2e 3）；`walkthrough.py` OK。
- 未实现/边界（Phase 3–5）：WASM Host API/API 1.1/新权限与 `config_grants`/`config.watch`/旧 9 配置 API 委托；远程 `config.request/response`/Principal/Scope/幂等/超时/取消/限流；Mod/Plugin Provider、组件专用适配器、自定义 Schema/模板、多节点/多文件事务/运行时写；绝对/outside-workdir 发现根；自动重启/重载。
