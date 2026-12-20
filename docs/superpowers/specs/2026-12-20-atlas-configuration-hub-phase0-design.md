# Atlas Configuration Hub — Phase 0 架构分析与实施计划

> 状态：**Phase 0 方案草案（未实施）**。本文只做代码库审查、架构设计与分阶段计划，不包含功能代码改动；待确认 §10 的决策项后再进入 Phase 1。
>
> 基线：本地仓库 P37（`cargo test --workspace` 402 通过：core 98、link 67、plugin 104、plugin-sdk 2、cli 131 = 57 单元 + 74 集成）；分支 `sdd/atlas-contract-and-requirements-patch`。
> 说明：P36/P37 的本地提交因 GitHub 网络不可达尚未推送到 `target/push-sha256` 与远端 `main`；不影响本方案分析。

---

## 1. 结论摘要（先看这里）

1. **现状**：Atlas 已有成熟的配置“点状能力”（`Config`、`PermissionFile`、`Migration`、插件私有配置、`NodeRuntime` 默认值、`config.yml`/`permission.yml`/`.atlas/node.yml`），但**没有统一的配置注册、Schema、版本、历史、备份、发现、变更监听与统一写入通道**；配置写回分散在 6+ 处，原子性/审计/注释保留程度不一致。
2. **推荐落点**：新增独立 workspace crate **`crates/atlas-config`**（依赖 `atlas-core` 的 `ConfigValue`/事件类型、`sha2`、`sysinfo`，以及可选的 `toml_edit`），由 `atlas-cli`、`atlas-plugin`（Host API）共用；**不把 5k+ 行 Hub 代码塞进 `atlas-core`**，也不破坏 `atlas-core`/`atlas-link` 的既有依赖面与插件 ABI。
3. **同步优先**：Atlas 主循环、`PluginHost`、WASM 回调、远程动作处理全部是同步模型（无 tokio）。`ConfigService` 设计为**同步 Rust API**（内部细粒度锁 + 事务式单文件写入），调用方按需排队/超时；不引入异步运行时。WASM 写操作采用“**默认同步有界 + 可选异步请求/取消**”，远程在现有主循环动作机制中同步执行（见 §3.4、§3.13、§3.14）。
4. **必须保留的既有行为**：MCDR `config.yml`/`permission.yml` 格式与键名、`config/<plugin_id>/config.yml` 路径与 `config_get*`/`config_set*`/`config_remove` 旧 API、18 项旧权限、插件 ABI 1.0、12 个内置事件、现有远程动作/能力、`schema_version=1` 迁移、`.atlas/` 与 `server/` 布局、`!!atlas reload config|permission` 语义、审计哈希链格式。以上全部作为回归约束（§5）。
5. **关键发现（会影响实现）**：
   - P35 后 Minecraft 文件默认在 `<workdir>/server/`，而需求示例把它们画在 `<workdir>` 根；发现必须同时支持 **`<workdir>/server/`**、**`config.yml` 的 `working_directory` 解析结果**与**旧根布局**，并显式去重（§3.7）。
   - 现有 `Config` YAML 解析器是 MCDR 子集，**会丢弃注释**且不支持块标量/锚点/流式非空映射；它不能被直接当成通用 Provider。Hub Provider 需要新的“保留原文 + 最小编辑”文档层，旧 `Config` 仅作为旧配置/迁移兼容编解码保留（§3.5）。
   - 现有 `permission.yml` 写回有多条路径（`builtin.rs`、`main.rs` 即时写入、`perm.apply` 原子写、插件 `permission_set`），其中部分为**直接 `fs::write` 非原子**；Phase 2 需要把这些写路径统一收口到 ConfigService（通过 `PermissionFile` 适配器保留格式/语义），否则违背“统一 ConfigService”目标（§3.17）。
   - 远程侧当前**没有 Principal/Scope/入站幂等**：`actor=module`、`principal=atlas:module` 是占位，重试的 `event_id` 不会去重；FR-XS-25 仅有限流。Phase 4 的“远程配置权限”必须同时引入节点本地策略（硬边界）+ 请求 Scope + 幂等缓存，不能把模块当作无条件全权（§3.11、§3.14）。
   - 现有插件回调在**主循环内同步执行**，且 `PluginHost` 用 `Arc<Mutex<...>>` 串行化；ConfigService 不得反向调用 PluginHost（避免锁序死锁），配置事件必须像 `permission_set` 一样“回调内排队、主循环回调结束后派发”（§3.13）。
6. **分阶段**：Phase 1 Config Core（新 crate + Provider + Schema + Registry + Service + 单文件写入/历史/备份 + CLI 基础 + 审计）→ Phase 2 Minecraft/Atlas 集成（发现、server.properties/JSON/Paper/Spigot 适配、Watcher、Reload/Apply、权限/配置写路径收口、CLI 全量）→ Phase 3 插件 API/权限/事件/旧插件配置统一 → Phase 4 远程协议/Principal/Scope/幂等 → Phase 5 生态适配器/模板/同步。详见 §8。
7. **明确不做/仅接口**（避免“宣称已实现”）：第一阶段不做跨文件原子事务（提供变更计划 + 逐文件原子 + 逆序回滚 + 崩溃日志，不宣称 ACID）；运行时写（如 gamerules）仅定义 `RuntimeProvider` 接口与 `atlas.runtime` 只读视图，具体组件运行时写需 Mod/Plugin/RCON 适配器（Phase 5）；Fabric/Forge/NeoForge 的专用 Schema 需要对应组件适配器/Mod 元数据，文件可发现但默认无 Schema；Minecraft 版本默认值不会被硬编码猜测。详见 §9。

---

## 2. 代码库分析

### 2.1 仓库与测试基线

| Crate | 代码规模（约） | 与 Configuration Hub 的关系 |
|-|-|-|
| `atlas-core` | 12 个源文件、约 6.3k 行 | `config.rs`、`migration.rs`、`node.rs`、`permission.rs`、`builtin.rs`、`event.rs`、`controller.rs`、`plugin.rs`、`cbor.rs`、`command.rs` |
| `atlas-link` | 16 个源文件、约 5.5k 行 | 握手/会话/信封/outbox/分片/心跳；远程配置协议复用 |
| `atlas-plugin` | 9 个源文件、约 10k 行 | `manifest.rs` 权限与默认配置；`wasm.rs` 55 个 host 导入、插件配置/沙箱/权限；`host.rs`/`shared.rs` 生命周期与事件转发 |
| `atlas-plugin-sdk` | 1 个文件 | 旧配置 API 与新增 Hub API 的 SDK 包装 |
| `atlas-cli` | 18 个源文件、约 14k 行 | 主循环/远程动作/审计/迁移/升级/文件接口/CLI 入口 |
| `atlas-python-compat` | 骨架 | 本期不涉及（Python 运行时未实现） |

测试：`atlas-core/tests`、`atlas-plugin/tests`、`atlas-cli/tests/cli.rs`（约 7.9k 行）等；当前合计 **402**。

### 2.2 现有配置相关模块

| 文件 | 现有职责 | 可复用点 | 需要扩展/替换 |
|-|-|-|-|
| `crates/atlas-core/src/config.rs` | `ConfigValue`（Null/Bool/Int/Float/Str/List/Map）、`Config`（MCDR YAML 子集解析/路径 get/set/remove/`fill_defaults`/`to_yaml`） | `ConfigValue` 作为 Hub 统一值模型的基础；`get/set` 点分路径语义；旧配置兼容编解码 | `Config` 解析会丢注释、不支持通用 YAML/JSON/TOML/Properties；不能作为 Hub Provider；保留为旧配置/迁移编解码 |
| `crates/atlas-core/src/migration.rs` | `schema_version` 1；`config.yml`/`.atlas/node.yml` v0→v1 迁移；备份 + 临时文件 + rename；`migrate_node_files`/`inspect_node_files` | 迁移模型、备份路径、原子替换思路 | 迁移被硬编码为两个文件与版本 1；Hub 的 revision/历史/回滚独立于 schema 迁移；后续需协调 |
| `crates/atlas-core/src/permission.rs` | `PermissionLevel`、`PermissionFile`（default_level + 五级列表 + `PermissionMeta` 头部注释）、parse/to_yaml、来源等级解析 | 权限检查（CLI/console/玩家）、`permission.yml` 格式与头部元数据 | 目前被多条写路径直接调用；需要 `PermissionFile` 适配器把写入统一到 ConfigService，并扩展细粒度配置权限（§3.11） |
| `crates/atlas-core/src/node.rs` | `Layout` 路径（config.yml/permission.yml/plugins/config/logs/.atlas/{node.yml,keys,state,cache}/server）、`init_layout`、`DEFAULT_CONFIG_YAML`、`NodeRuntime::load`（迁移 → 补默认 → 写回）、`fill_config_defaults`、`server_process_config` | 路径与布局（单一路径来源）、默认配置/旧配置兼容逻辑、服务端子进程 cwd | `load` 中补默认值用直接 `fs::write`；Hub 接入后需改为原子写 + revision/审计；`Layout` 需补 `data/`、Minecraft 根发现辅助 |
| `crates/atlas-core/src/builtin.rs` | `!!atlas` 命令树；`reload config/permission/all`；`permission list/set/query/remove/setdefault`；全部权限写回（`fs::write` 非原子） | 命令解析/权限来源/结果消息；`!!atlas reload` 语义 | `reload config`（直接 `fs::write`）与 `permission` 写入需改走 ConfigService；不新增配置子命令到游戏内（CLI 承载） |
| `crates/atlas-core/src/event.rs` | 12 个内置事件 + `ATLAS_EVENTS`（`atlas.bridge_message`、`atlas.permission_changed`）；优先级/取消/修改/panic 隔离；P36 异步监听器；`EventBus`/`Event` | 配置事件可复用事件总线/插件转发/审计/指标延迟；异步监听器可用于未来的配置观察者 | 需新增 `atlas.config.*` 事件与（可能的）独立事件列表；需权限过滤（`config.watch`）；需脱敏 payload |
| `crates/atlas-core/src/plugin.rs` | `PluginControl` trait、权限更新/权限事件、服务器写入、RPC/定时等副作用队列 | 插件副作用“回调内排队、主循环消费”的模式可复用于配置请求 | 与 Hub 无直接接口；不把 ConfigService 放进 `PluginControl`（由 Host/WASM 直接注入更清晰） |
| `crates/atlas-plugin/src/manifest.rs` | `PluginManifest`：`KNOWN_PERMISSIONS`（18 项：含 `config.read`/`config.write`）、`config` 默认值、`limits`、`api_version`（`1.0`）、依赖；未知键拒绝 | 权限清单/默认值/版本校验的扩展点 | 新增权限名（§3.11）、`config_grants`（新可选字段）、`api_version` 1.1 规划；需保证旧 manifest 继续通过 |
| `crates/atlas-plugin/src/wasm.rs` | 55 个 host 导入（9 个私有配置 API、沙箱/外部文件、KV、HTTP 同步/异步、RPC、事件、权限、玩家、sysinfo、CBOR）；插件配置 `config/<id>/config.yml`；`load_plugin_config`/`save_plugin_config`；权限按字符串成员检查并记违规；epoch deadline 重布；文件沙箱/外部根校验；默认值合并 | 新 Hub host API 的 ABI 约定（缓冲/返回码/权限违规/epoch/限额）、旧配置 API 的兼容层、路径校验与输出约定 | 旧 `config_*` 保留但内部改走 ConfigService（`plugin.<id>.config`）；新增 `config_hub_call`（及取消/版本）；`KNOWN_HOST_IMPORTS` 迁移表同步 |
| `crates/atlas-plugin/src/host.rs` / `shared.rs` | `PluginHost` 生命周期/失败/签名/权限快照/事件转发；`SharedPluginHost::attach_to_bus` 将 12 个内置事件 + 2 个 Atlas 事件转发给插件 | 事件转发与插件失败记录；权限违规上报；副作用队列（`pending_permission_events` 等） | 配置事件转发需权限过滤（`config.watch`）；配置请求/响应需直投或总线投递；Host 需持有 `Arc<ConfigService>` |
| `crates/atlas-cli/src/main.rs` | 顶层命令 `init/run/cmd/plugin/storage/migrate/audit/upgrade`；`run --link` 主循环；远程动作循环；审计/权限/配置写路径；`cmd_builtin` | 命令分发风格、`--dir`、主循环 tick、远程动作处理、已有 e2e helper 与 mock | 新增 `config` 顶层命令（只调 ConfigService）；主循环接入 watcher tick；远程循环接入 `config.request`；权限/配置写路径收口 |
| `crates/atlas-cli/src/link.rs` | 链路线程；握手/会话/能力；下行解析为 `InboundAction`；`node.result@v1`/`query.answer@v1`/`perm.*`；`trace_id`；outbox | 复用信封/outbox/能力协商/`ResultReport`/`QueryAnswer`/trace | 新增 `config.request@v1` → `InboundAction::ConfigRequest`；新增 `config.response@v1` 出站；能力 `config.remote@1`；缺少 principal/scope/入站幂等 |
| `crates/atlas-cli/src/audit.rs` | 审计哈希链、轮转/锚点/校验/导出；`record_traced`；`describe_inbound` | 直接作为 Config Hub 审计落盘（实现 `ConfigAuditSink`） | 需新增配置动作命名/记录与脱敏约定；不改 `AuditEntry` 字段以保持哈希链兼容 |
| `crates/atlas-cli/src/remote_limits.rs` | 按来源令牌桶 + 并发上限（FR-XS-25） | 文件接口已复用；配置远程操作复用 | 可增加按操作/类别的细粒度限流（可选） |
| `crates/atlas-cli/src/file_interface.rs`（P37） | 受限目录文件接口；白名单规范化、敏感分级、原子写、分片上传；`resolve_path` | 路径安全（词法 + 符号链接 + 白名单）与原子写/临时文件/审计的成熟模式；可作为 Hub 路径守卫与写入器的参考/抽取来源 | Hub 不直接复用文件接口协议（配置只能是已注册 ID，不接受任意路径请求）；可抽取公共 `SafePath`/`AtomicWrite` 工具 |
| `crates/atlas-cli/src/migrate.rs` | Python 迁移预检；`KNOWN_HOST_IMPORTS`（55 项，含 55 个 Atlas host 导入） | 新增 host API 时必须同步；测试模式 | 新增 `config_hub_*` 后同步表与测试 |
| `crates/atlas-cli/src/upgrade.rs` | `upgrade check|plan|backup|rollback`；配置备份/恢复（部分原子写） | 备份/回滚与崩溃恢复的既有约定 | 与 Hub 历史/备份的边界要明确（升级回滚是版本级，Hub 回滚是配置 revision 级）；避免两套写路径互相踩 |
| `crates/atlas-cli/src/storage.rs` | 配额/累计、`config_u64`/`config_bool` 等辅助、孤立数据清理 | 配置读取辅助函数可复用/迁移 | 不涉及配置内容 |

### 2.3 已有 API / 协议清单

- **核心配置 API**：`Config::parse/from_entries/to_yaml/get*/set/remove/fill_defaults`；`ConfigValue`；`fill_config_defaults`；`migration::inspect_node_files/migrate_node_files/migrate_config_file`；`Layout` 路径。
- **权限**：`PermissionFile`（MCDR 兼容）与 `PermissionLevel`；`permission.yml` 由 `!!atlas permission`、插件 `permission_set`、远程 `perm.apply@v1`、`cmd` 兜底路径写入。
- **插件配置**：`config_get/config_set/config_get_int/config_get_bool/config_set_int/config_set_bool/config_get_json/config_set_json/config_remove`（9 个，权限 `config.read`/`config.write`，仅限本插件 `config/<id>/config.yml`，键点分 ≤8 层/≤128 字节，值 ≤64 KiB，原子写但无 fsync、固定 `.yml.tmp` 名）；manifest `config` 默认值在加载时合并。
- **事件**：12 个 `mcdr.*` 内置事件 + 2 个 `atlas.*` 总线事件；插件转发优先级 500；HTTP 完成/RPC 回复为“直投事件”（不走总线）；P36 异步监听器。
- **远程**：下行 `console.command@v1`、`console.server@v1`、`console.reload@v1`、`query.request@v1`、`player.observe@v1`、`event.bridge@v1`、`perm.apply@v1`、`file.read@v1`、`file.write@v1`、`file.upload@v1`；上行 `node.result@v1`、`query.answer@v1`、`perm.*`、`node.*`、`log.entry@v1`、`gate.*` 等；能力清单由 `node_capabilities()` 生成（8 基础 + `log.report@1` + `file.*@1`）。**没有** Principal/Scope、没有入站 `request_id` 幂等去重、没有配置域能力。
- **审计**：`AuditLog::record/record_traced`；`actor=module`/`principal=atlas:module` 占位；`describe_inbound` 生成动作名/目标；`audit verify|export|tail`；`AuditEntry` 字段固定（ts/source/actor/principal/action/target/result/event_id/trace_id/seq/prev_hash/hash）。
- **CLI**：`init/run/cmd/plugin/storage/migrate/audit/upgrade`；**没有** `config` 顶层命令（`migrate config` 是 schema 迁移的旧入口）。

### 2.4 可复用清单

| 需求 | 复用 | 说明 |
|-|-|-|
| 值模型/JSON 兼容 | `atlas_core::config::ConfigValue` | 新增 Hub 值/文档层以 `ConfigValue` 为载荷；避免再造一套值类型。JSON 编解码可参考 `atlas-plugin/src/json.rs`（或后续提取到共享位置） |
| 路径/布局 | `Layout`（config.yml/permission.yml/server/.atlas/...） | 配置注册路径一律由 Layout + `working_directory` 推导，不接受调用方传原始路径 |
| 迁移/备份/原子写模式 | `migration.rs`、`upgrade.rs`、`file_interface.rs` | 统一为 Hub 的 `AtomicWriter`（临时文件 + 写 + fsync + 重解析 + 原子替换 + Unix 目录同步 + 失败清理） |
| 路径安全 | `file_interface::resolve_path`、`wasm::resolve_external_path` | Hub 采用更严格策略：只写“注册表绑定的规范化路径”；写入前校验父目录/目标非符号链接、根内、文件身份未变；发现阶段跳过符号链接 |
| 事件 | `EventBus`、`ATLAS_EVENTS`、`SharedPluginHost` 转发 | 新增 `atlas.config.*`；事件 payload 脱敏；直投结果事件参考 `atlas.http_response` |
| 权限/违规记录 | 插件权限字符串检查、`CapabilityViolation`、`PermissionLevel` | Hub 统一 `ConfigPrincipal`/权限判定；WASM 侧仍按既有方式记录权限违规并上报 |
| 审计 | `AuditLog::record_traced` | 以 `ConfigAuditSink` 适配；保持 `AuditEntry` 结构与哈希链不变 |
| 远程 | `LinkClient`/outbox/`EventEnvelope`/`trace_id`/`PendingAction` 计数/`RemoteLimiter` | 新增请求/响应事件类型与能力；复用限流、outbox、trace、审计 |
| CLI/测试 | 顶层命令风格、`--dir`、`--output` 约定、`spawn_cli_mock`、`audit_result_counts`、WAT 插件测试脚手架 | 新 CLI 命令和 e2e 直接沿用 |

### 2.5 重复实现与风险点

| 问题 | 位置 | 影响 | Hub 处理 |
|-|-|-|-|
| YAML 编解码不统一 | `Config` vs `PermissionFile` vs `to_yaml` | 注释丢失、语义差异、无法统一校验 | Hub Provider 为权威；旧编解码保留为适配器/兼容层 |
| 配置写回分散且部分非原子 | `node.rs`（补默认 `fs::write`）、`builtin.rs`（permission/reload）、`main.rs`（`cmd` 权限写入；`apply_permission_push` 原子替代）、`wasm.rs` 插件配置（temp+rename 无 fsync）、`migration/upgrade`（temp+rename 无 fsync） | 崩溃/并发下可能丢更新、无 revision/历史/审计 | 统一 `ConfigService` 写入管线；Phase 2 逐个收口 |
| 路径安全实现多套 | `file_interface::resolve_path`、`wasm::resolve_external_path`/`validate_sandbox_path`、`Layout` | 行为不一致、易漏边界 | Hub 只接受注册 ID；内部 `SafePath` 统一根校验/符号链接/身份校验 |
| 权限检查多套 | `wasm.rs` 字符串、`PermissionLevel`、远程审批+`remote_limits` | 无法按配置/字段/机密分级 | `ConfigPrincipal` + 权限矩阵（§3.11） |
| 备份/回滚多套 | `migration` 备份、`upgrade backup/rollback` | 与配置历史边界不清 | Hub 历史/备份独立；升级回滚边界在 §3.17 说明 |
| 配置默认值/来源 | `DEFAULT_CONFIG_YAML`、`fill_config_defaults`、manifest `config` 默认值 | 无 Schema 默认值/组件默认值/当前值/推导值区分 | Schema 来源字段（§3.6） |
| JSON/TOML/Properties 缺失 | 仅插件 JSON 子集 | 无法覆盖 Minecraft 生态 | Phase 1 Provider 补齐（§3.5） |
| 远程无 Principal/Scope/幂等 | `link.rs`、`audit.rs` | 远程配置无法安全授权/重试安全 | §3.11、§3.14 |

### 2.6 必须保持兼容的接口（回归红线）

1. `config.yml`、`permission.yml` 的 MCDR 兼容键名/格式、`default_level` 与五级列表、`PermissionMeta` 头部注释；`config.yml` 未知键保留；`schema_version` 迁移行为。
2. `.atlas/node.yml` 的 `node_logs.*` 与 `schema_version`；`server/` 目录布局与 `working_directory` 解析（P35）。
3. 插件私有配置：`config/<plugin_id>/config.yml` 路径、旧 9 个配置 API 的返回码/键限制/原子写语义、`config.read`/`config.write` 仅限本插件配置的语义、manifest `config` 默认值合并。
4. 插件 manifest：18 项权限继续有效；旧插件 `api_version: "1.0"` 可加载；现有 55 个 host 导入名称/语义不变；`migrate scan` 既有判断不回归。
5. 事件：12 个 `mcdr.*` 事件、2 个既有 `atlas.*` 事件、`subscribe` 语义、插件优先级 500、`event_cancel`/`set_payload` 语义。
6. 远程：既有下行/上行消息、能力交集、握手/会话恢复/outbox/审批、`node.result`/`query.answer` 格式、`remote_limits` 与 FR-XS-25 拒绝行为、文件接口行为。
7. 审计：`AuditEntry` 字段与哈希链格式、`audit verify/export/tail`、旧日志可校验。
8. CLI：既有命令参数/退出码/输出（尤其 `init/run/cmd/audit/migrate/upgrade/storage/plugin`）、`walkthrough.py`。
9. 测试基线 402 全绿；不得以“新功能”为由修改旧断言（除非行为变更经用户确认）。

### 2.7 最适合的接入位置

```text
                    ┌─────────────────────────────────────────┐
                    │            atlas-config crate            │
                    │  Registry / Schema / Providers /         │
                    │  ConfigService / History / Backup /      │
                    │  Discovery / Watcher / Permission model  │
                    └───────────────▲─────────────▲───────────┘
                                    │             │
          ┌─────────────────────────┘             └─────────────────────────┐
          │                                                                   │
   atlas-cli (main loop)                                             atlas-plugin (host/WASM)
   ├─ CLI `config ...`  ── direct call                               ├─ ConfigHubHandle = Arc<ConfigService>
   ├─ `run` main loop tick: watcher.poll(now)                        ├─ config_hub_call（同步读/写；异步排队）
   ├─ remote action loop: config.request@v1                          ├─ 权限/grants 从 manifest 注入
   ├─ legacy 适配：permission.yml / config.yml / plugin config       └─ 事件 → EventBus / 直投结果事件
   ├─ AuditSink → audit::AuditLog
   └─ EventSink → EventBus（主循环统一派发）
```

- **不修改** `atlas-core` 的现有配置函数签名；Phase 2 起 `NodeRuntime::load`/`builtin::reload_config`/权限写路径逐步改为经 ConfigService（保留旧函数作为薄封装/兼容入口）。
- **`atlas-plugin`**：`WasmRuntimeConfig` 增加 `config_hub: Option<ConfigHubHandle>`（None = 旧行为/无 Hub 能力）；`PluginManifest` 增加可选 `config_grants`；`KNOWN_PERMISSIONS` 扩展；`SharedPluginHost` 持有服务句柄与待派发配置事件。
- **`atlas-cli`**：`cmd_run` 创建 `Arc<ConfigService>`（含 discovery/registry/watcher/audit sink）；`cmd_builtin`/`cmd_config` 直接使用；`--link` 链路线程只做协议解析，实际执行在主循环。
- **不新增网络端口**：远程只走既有 `--link` 会话/信封/outbox。

---

## 3. 目标架构设计

### 3.1 分层与依赖

```text
atlas-core (ConfigValue, EventBus/Event, PermissionLevel/PermissionFile, Layout, migration, CBOR)
    ▲
atlas-config (新 crate：Provider/文档、Schema、Registry、Service、History/Backup、Discovery/Watcher、权限判定、错误)
    ▲                                   ▲
atlas-plugin (Host API 适配)        atlas-cli (CLI / main loop / 远程 / 审计 sink / 旧配置适配)
    ▲                                   ▲
atlas-plugin-sdk                  atlas-link (既有协议)
```

- 新 crate 名：`atlas-config`（Cargo package `atlas-config`，库 `atlas_config`）。
- 依赖（建议）：
  - `atlas-core`（`ConfigValue`、`Event`/`EventBus` 类型、`Layout`/`schema_version` 常量等）；
  - `sha2`（文件内容哈希/外部变更检测；审计哈希链仍由 `atlas-cli::audit` 负责）；
  - `sysinfo`（写入前磁盘空间检查；workspace 已有版本 0.31.4）；
  - **可选** `toml_edit`（保留格式 TOML；实施前需验证离线/CI 可用性，见 §10-D2）；
  - 不引入 tokio/async-trait；不引入 serde 派生（沿用项目手写编解码风格），若确认需要可评估。
- `ConfigService` 不直接依赖 `atlas-cli`/`atlas-plugin`：审计通过 `ConfigAuditSink` trait、事件通过返回值（`Vec<ConfigEvent>`）或 `ConfigEventSink` trait，由 CLI/主循环派发；权限输入为 `ConfigPrincipal` + 已解析权限集。

### 3.2 模块结构（`crates/atlas-config/src/`）

建议目录（按现有 Rust 风格调整，不强行 1:1 对应需求目录）：

```text
lib.rs              // 公共导出、版本常量（CONFIG_HUB_API_VERSION = 1）
error.rs            // ConfigError / ConfigErrorCode / 结构化字段
value.rs            // ConfigPath、ConfigValue 扩展/JSON 转换、值比较/大小限制
document.rs         // ConfigDocument（值 + 原文 + span/格式元数据）、来源信息
provider.rs         // ConfigProvider trait + ProviderCapabilities + ProviderRegistry
providers/
  yaml.rs           // 保留原文的 YAML 子集解析 + 最小编辑（Phase 1 核心难点）
  json.rs           // JSON 解析 + 最小编辑（数组/对象；顺序保留）
  toml.rs           // toml_edit 封装（格式/注释保留）
  properties.rs     // Java Properties（注释/顺序/转义/编码）
  runtime.rs        // RuntimeProvider trait + 只读 atlas.runtime
  custom.rs         // 自定义 Provider 注册接口（Phase 1 接口；Phase 5 生态适配）
schema.rs           // ConfigSchema/FieldSchema/类型/约束/来源；解析与校验
registry.rs         // ConfigId、ConfigEntry、注册/注销/冲突/枚举/序列化
discovery.rs        // 根目录/规则/排除/组件检测/置信度/解析状态
service.rs          // ConfigService：list/describe/get/set/patch/delete/reset/validate/diff/apply/reload/history/backup/rollback/watch
mutation.rs         // 修改管线：预期 revision/hash、计划、dry-run、diff、原子提交
revision.rs         // ConfigRevision、内容哈希、文件指纹、Applied/Pending 状态
history.rs          // 历史记录（每 revision 文件）、脱敏 diff、来源/actor
backup.rs           // 备份/恢复、保留策略
watcher.rs          // 轮询检测、外部变更、自写抑制
lock.rs             // 进程内锁/跨进程锁文件/超时/陈旧锁
atomic.rs           // 原子写（临时文件+fsync+重命名+目录同步+失败清理）+ 磁盘空间检查
pathsafe.rs         // 根内路径校验/符号链接/目标身份校验（仅用于已注册路径 & 发现）
permissions.rs      // Principal/权限矩阵/保护 ID/敏感字段/grants 匹配
events.rs           // ConfigEvent 载荷定义 + 脱敏
audit.rs            // ConfigAuditSink trait + 审计动作常量
limits.rs           // 大小/深度/条目/限流/时间预算
builtin_schemas/    // 内置 Schema（YAML/JSON 常量；通过本 crate 的 Provider 自举解析）
```

`crates/atlas-cli/src/` 新增：
```text
config_cli.rs       // `atlas-cli config ...` 子命令（只调 ConfigService）
config_audit.rs     // AuditLog 实现 ConfigAuditSink
config_remote.rs    // `config.request@v1` 解析/授权/响应（或放 link.rs + main.rs，视内聚）
```
`crates/atlas-plugin/src/` 扩展：`host.rs`/`wasm.rs`/`manifest.rs`/`shared.rs`（不新增独立配置服务实现）。

### 3.3 核心数据结构

```rust
// 稳定 ID：`^[a-z][a-z0-9_]*(\.[a-z0-9_][a-z0-9_-]*)+$`；内置 ID 见 §3.7
pub struct ConfigId(String);

// 路径：对象字段用 `.` 分隔；数组下标用 `[n]`；键含 `.` 时用 `\.` 转义；
// Properties 是扁平键空间：path 视作字面键（不拆层），`\` 与 `.` 按字面匹配（文档明确）。
pub struct ConfigPath(Vec<PathSegment>);

pub enum ConfigFormat { Yaml, Json, Toml, Properties, Runtime, Custom(String) }
pub enum ConfigCategory { Minecraft, Mod, Plugin, Atlas, Discovered, Custom(String) }
pub enum ReloadStrategy { None, HotReload, PluginReload, ServerRestart, Custom(String) }
pub enum ConfigStatus { Ready, Unvalidated, ParseError, Stale, Unsupported, Disabled }

pub struct ConfigCapabilities {
    pub readable: bool,
    pub writable: bool,       // 基础可写（仍受权限/只读字段/保护 ID 约束）
    pub schema_validated: bool,
    pub discoverable: bool,
    pub reloadable: bool,     // 存在可用 reload 机制
    pub runtime_backed: bool,
}

pub struct ConfigPermissions {           // 注册信息里的“建议所需权限”（用于 describe/CLI/管理模块展示）
    pub read: Vec<String>,
    pub write: Vec<String>,
    pub secret_read: Vec<String>,
    pub secret_write: Vec<String>,
    pub reload: Vec<String>,
}

pub enum ConfigSource {
    File {
        root: SourceRoot,             // WorkdirRoot | ServerRoot | ExtraRoot(n)
        relative_path: String,        // 相对 root；序列化时不暴露绝对路径
        format: ConfigFormat,
        encoding: TextEncoding,       // Utf8 | Utf8Bom | Latin1 (Properties)
    },
    Runtime { provider: String, key: String },
    Virtual { provider: String },
}

pub struct ConfigEntry {
    pub id: ConfigId,
    pub name: String,
    pub description: Option<String>,
    pub category: ConfigCategory,
    pub format: ConfigFormat,
    pub source: ConfigSource,
    pub schema: Option<ConfigSchema>,      // 无 Schema => status=Unvalidated / schema_validated=false
    pub capabilities: ConfigCapabilities,
    pub permissions: ConfigPermissions,
    pub revision: ConfigRevision,
    pub applied_revision: Option<ConfigRevision>, // 运行时已应用到的 revision（不把写文件当生效）
    pub status: ConfigStatus,
    pub content_hash: String,              // 当前磁盘内容 SHA-256（hex）
    pub file_fingerprint: Option<FileFingerprint>, // size + mtime + file identity（inode/file id）
    pub registered_by: RegistrationOrigin, // Builtin | Discovered | Plugin | User
    pub last_error: Option<ConfigError>,
}

pub enum ConfigPrincipal {
    Console,                                   // 控制台/CLI 本地操作者（owner，等同本地管理员）
    Plugin { id: String, permissions: BTreeSet<String>,
             grants: Vec<ConfigGrant> },
    Remote { module_session: String, asserted: Option<String>,
             scopes: Option<BTreeSet<String>> },
    System,                                    // watcher/内部
}
```

**ConfigValue**：复用 `atlas_core::config::ConfigValue`，在 `atlas-config` 增加扩展函数（JSON 互转、路径取值/设值、大小估算、深拷贝/比较）。不修改 `atlas-core` 的枚举（避免影响旧代码），数组/对象深拷贝用 `ConfigValue::clone`。

**ConfigDocument**：

```rust
pub struct ConfigDocument {
    pub format: ConfigFormat,
    pub root: ConfigValue,            // 解析后的值（用于读取/校验/diff）
    pub original: String,             // 原始文本（保留注释/格式/顺序）
    pub spans: SpanMap,               // 叶子/节点/注释的字节范围（最小编辑用）
    pub encoding: TextEncoding,
    pub warnings: Vec<ConfigWarning>, // 如未知字段、注释丢失风险、兼容提示
}
```

- 读路径：`Provider::load(source) -> ConfigDocument`；写路径：`Provider::apply_edits(document, edits) -> Result<String>`（生成新文本）→ 重新 `load` 校验 → `ConfigService` 原子提交。修改永远基于“刚读到的原文 + revision 校验”，不基于缓存字符串。

**Provider Trait**（按同步模型调整，不照搬 async）：

```rust
pub trait ConfigProvider: Send + Sync {
    fn format(&self) -> ConfigFormat;                       // Custom 可返回 Custom(name)
    fn capabilities(&self) -> ProviderCapabilities;          // 注释保留/结构编辑/数组增删/编码/只读等
    fn load(&self, source: &ConfigSource, limits: &Limits) -> Result<ConfigDocument, ConfigError>;
    fn apply_edits(&self, doc: &ConfigDocument, edits: &[ConfigEdit])
        -> Result<EditOutcome, ConfigError>;                 // 最小编辑；不可保留时按策略报错/降级
    fn validate(&self, doc: &ConfigDocument, schema: Option<&ConfigSchema>)
        -> ValidationResult;                                 // 至少：可解析 + Schema 校验
    fn serialize(&self, doc: &ConfigDocument) -> Result<Vec<u8>, ConfigError>; // 新建/重写（Canonical 策略/自定义 Provider）
    fn fingerprint(&self, doc: &ConfigDocument) -> String;   // 规范化哈希（用于比对；也可由原始字节哈希）
}
```

`ConfigEdit`：`SetPath { path, value }`、`DeletePath { path }`、`SetDocument { value }`（整文档替换，如 `config.apply`）、`ArrayAppend/ArrayRemove/ArraySet`（阶段 1 可仅支持 set/delete/整文档；数组操作由路径寻址覆盖）。编辑结果必须**重新解析验证**（`apply_edits` 后 `load` 或内部验证）；解析失败不得返回可写文本。

### 3.4 ConfigService API

**同步 API + 共享句柄**（`Arc<ConfigService>`，`ConfigService: Send + Sync`）；不使用 `async fn`：

```rust
pub struct ConfigService { /* inner: Arc<Inner> */ }

impl ConfigService {
    // 生命周期
    pub fn open(workdir: &Path, options: ConfigHubOptions, audit: Arc<dyn ConfigAuditSink>) -> Result<Self, ConfigError>;
    pub fn refresh(&self) -> Result<(), ConfigError>;                 // 重新扫描/发现（不覆盖外部修改；更新状态）
    pub fn poll_watcher(&self, now_ms: u64) -> Vec<ConfigEvent>;      // 主循环周期调用（可配置间隔）
    pub fn drain_events(&self) -> Vec<ConfigEvent>;                   // 或由调用方直接使用返回值

    // 读/查询（由调用方做权限检查后调用，或传 principal 由服务内检查——推荐服务内统一检查）
    pub fn list(&self, ctx: &ConfigContext, filter: &ListFilter) -> Result<Vec<ConfigSummary>, ConfigError>;
    pub fn describe(&self, ctx: &ConfigContext, id: &ConfigId) -> Result<ConfigDescription, ConfigError>;
    pub fn get(&self, ctx: &ConfigContext, req: ConfigGetRequest) -> Result<ConfigGetResult, ConfigError>;
    pub fn validate(&self, ctx: &ConfigContext, req: ConfigValidateRequest) -> Result<ValidationResult, ConfigError>;
    pub fn diff(&self, ctx: &ConfigContext, req: ConfigDiffRequest) -> Result<ConfigDiff, ConfigError>;
    pub fn history(&self, ctx: &ConfigContext, req: ConfigHistoryRequest) -> Result<Vec<ConfigChangeRecord>, ConfigError>;

    // 修改（单文件事务；返回结构化结果）
    pub fn set(&self, ctx: &ConfigContext, req: ConfigSetRequest) -> Result<ConfigMutationResult, ConfigError>;
    pub fn patch(&self, ctx: &ConfigContext, req: ConfigPatchRequest) -> Result<ConfigMutationResult, ConfigError>;
    pub fn delete_field(&self, ctx: &ConfigContext, req: ConfigDeleteRequest) -> Result<ConfigMutationResult, ConfigError>;
    pub fn reset_field(&self, ctx: &ConfigContext, req: ConfigResetRequest) -> Result<ConfigMutationResult, ConfigError>;
    pub fn apply_document(&self, ctx: &ConfigContext, req: ConfigApplyRequest) -> Result<ConfigMutationResult, ConfigError>;

    // 应用/重载/历史恢复（可能由调用方执行组件动作后回写 applied 状态）
    pub fn plan_reload(&self, ctx: &ConfigContext, id: &ConfigId) -> Result<ReloadPlan, ConfigError>;
    pub fn mark_applied(&self, id: &ConfigId, revision: ConfigRevision) -> Result<(), ConfigError>;
    pub fn mark_pending(&self, id: &ConfigId, revision: ConfigRevision, pending: PendingApply) -> Result<(), ConfigError>;

    // 备份/回滚
    pub fn backup(&self, ctx: &ConfigContext, id: &ConfigId) -> Result<BackupRecord, ConfigError>;
    pub fn rollback(&self, ctx: &ConfigContext, req: ConfigRollbackRequest) -> Result<ConfigMutationResult, ConfigError>;

    // 注册（管理/自定义；Phase 1 以内置+发现为主）
    pub fn register(&self, ctx: &ConfigContext, entry: RegisterRequest) -> Result<ConfigEntry, ConfigError>;
    pub fn unregister(&self, ctx: &ConfigContext, id: &ConfigId) -> Result<(), ConfigError>;
    pub fn set_schema(&self, ctx: &ConfigContext, id: &ConfigId, schema: ConfigSchema) -> Result<(), ConfigError>;
}
```

**请求/结果结构（摘要）**：

```rust
pub struct ConfigContext { pub principal: ConfigPrincipal, pub request_id: String, pub trace_id: String, pub source: EventSourceTag }

pub struct ConfigSetRequest {
    pub config_id: ConfigId,
    pub path: ConfigPath,
    pub value: ConfigValue,
    pub expected_revision: Option<ConfigRevision>,
    pub dry_run: bool,
    pub rewrite_policy: RewritePolicy, // PreserveOnly（默认）| Canonical（显式）
    pub timeout_ms: Option<u64>,
}

pub struct ConfigMutationResult {
    pub config_id: ConfigId,
    pub ok: bool,
    pub persisted: bool,
    pub dry_run: bool,
    pub revision_before: Option<ConfigRevision>,
    pub revision: Option<ConfigRevision>, // 成功提交后的新 revision
    pub changed_paths: Vec<ConfigPath>,
    pub diff: Option<ConfigDiff>,
    pub validation: Option<ValidationResult>,
    pub warnings: Vec<ConfigWarning>,
    pub persisted_state: PersistState,   // Persisted | Unchanged | DryRun | Failed
    pub apply_state: ApplyState,         // NotApplied | PendingReload | PendingRestart | NotRequired | Applied
    pub reload_strategy: Option<ReloadStrategy>,
    pub restart_required: bool,
    pub backup: Option<BackupRecord>,
    pub error: Option<ConfigError>,
}
```

`set/patch/apply/delete/reset` 共用同一管线（§3.5 与用户第十一节流程）：

```text
1. 解析请求/大小/深度/路径/操作权限 → 2. 查注册表（存在/启用/可写）→ 3. 取 per-config 写锁（进程内 + 跨进程锁，带超时）
→ 4. 复核磁盘指纹/hash 与缓存 revision（外部改动 → CONFIG_EXTERNAL_MODIFICATION；expected_revision 不符 → CONFIG_REVISION_CONFLICT）
→ 5. Provider.load 原始文本 → 6. 应用编辑（最小编辑；不支持的编辑 → CONFIG_UNSUPPORTED_EDIT；Canonical 需显式）
→ 7. 重新解析 + Schema 校验 + 业务校验（警告保留）→ 8. 生成 Diff（secret 脱敏）→ 9. dry_run 返回（不写文件；记录审计 dry_run? 见下）
→ 10. 备份当前文件（若启用）→ 11. 写同目录临时文件 + fsync（检查磁盘空间）→ 12. 临时文件重新解析验证
→ 13. 再次确认目标身份/指纹（防替换攻击）→ 14. 原子 rename（+ Unix 目录 fsync）→ 15. 更新 revision/hash/fingerprint/applied 状态
→ 16. 写历史记录（脱敏 diff）→ 17. 审计（ok/error/denied；secret 不落明文）→ 18. 返回事件（由调用方发布）→ 19. 释放锁
```

- **dry-run**：完整跑步骤 1–9，返回 `persisted=false, dry_run=true, diff, validation`，不备份/不写/不改 revision；是否审计：记录一条 `result=dry_run` 的 `config.*` 审计（可配置；默认记录，便于追责），不发布 `changed` 事件。
- **expected_revision**：可选；提供时强校验；未提供时仍以“缓存 revision + 文件 hash/指纹”做冲突检测；外部改动未刷新 → 拒绝并提示 `CONFIG_EXTERNAL_MODIFICATION`。
- **并发**：单文件串行（锁 + revision），不同文件可并行；同进程内 `Mutex` 按 ID，跨进程用锁文件（§3.8）；锁等待超时 → `CONFIG_CONCURRENT_MODIFICATION`/`CONFIG_TIMEOUT`。
- **read 路径**：`get/describe/list/diff/history` 读取缓存；每次读前可做轻量指纹检查（可选，`fresh: true`）；发现外部变更时返回/触发 watcher 结果（不静默用旧缓存）。默认读走缓存，watcher 周期更新；CLI 显式读可 `--fresh`。
- **apply/reload 状态**：`set/patch/apply` 成功只代表 `persisted=true`；`apply_state` 由发生变化的字段的最高要求策略计算（`ServerRestart` > `PluginReload` > `HotReload` > `None`）；`applied_revision` 仅在显式 `config.reload`/`config.apply`（或确认的组件重载/重启）成功后推进；`None` 不代表运行时生效（`applied=false`，`effective: unknown`/file-only）。
- **字段级 applied**：Phase 1 以 Config 级 `applied_revision` 表示；字段级 `restart_required`/`reload_strategy` 由 Schema 决定变更计算；如需字段级 applied，Phase 2 按 `changed_paths` 记录 pending 集合（§3.10）。

### 3.5 Provider 与格式保留策略

| 格式 | 解析/编辑方案（建议） | 保留能力 | 不支持/降级 | 测试重点 |
|-|-|-|-|-|
| YAML | 自研**带 span 的 YAML 子集 CST**：块映射/序列、流式 `[a,b]`/`{a: b}`、引号/转义、注释、块标量 `|`/`>`（读+原样保留）、空值/标量类型；编辑基于 span 最小修改 | 注释、顺序、缩进、引号风格、未改区域逐字节保留 | 锚点/别名/合并键/多文档/自定义标签：可解析为只读或 `CONFIG_FORMAT_UNSUPPORTED`；不允许编辑时回退为整文件重写（除非调用方显式 `Canonical`）；深层/超大有限制 | 注释保留、未知键保留、嵌套/数组编辑、块标量不被破坏、非法 YAML、重复键、深嵌套/超大 |
| JSON | 自研/改造 span JSON 解析 + 最小编辑（对象键顺序、缩进/换行风格、数组增删改；空白保留）；无注释 | 键顺序、缩进、空白、未改区域保留 | JSONC/JSON5/尾逗号/注释 → `CONFIG_PARSE_ERROR`；无法最小编辑的形态 → `CONFIG_UNSUPPORTED_EDIT`（可显式 Canonical） | 顺序/缩进保留、数组项修改/追加、重复键策略、非法 JSON、数字精度、深嵌套 |
| TOML | 首选 `toml_edit`（格式/注释/顺序保留）；封装为 Provider；如离线依赖不可用则退回自研 TOML 子集（风险/降级 §10-D2） | 注释、顺序、空白、行内表/数组表尽量保留 | TOML 1.0 新特性按 `toml_edit` 能力；解析失败不写 | 表/数组表/嵌套点键/注释保留/非法语法/日期时间类型（值模型映射为字符串或扩展，需明确） |
| Properties | 自研 Java Properties 解析/序列化：`key=value`/`key: value`/空白分隔、续行、`\uXXXX` 转义、`#`/`!` 注释、顺序保留；UTF-8（含 BOM）优先，ISO-8859-1 回退并标记编码 | 注释/顺序/键值原样、未知键保留 | XML properties 不支持；Latin-1 文件按原编码写回（或转义） | 转义/续行/空白/注释/顺序/编码/非法行、键含 `:`/`=`/`.` |
| Runtime | `trait RuntimeProvider`：列出/读取/应用运行时值；Phase 1 仅 `atlas.runtime` 只读快照 | — | 游戏规则/组件运行时写需组件适配器（Phase 5）；不得伪造 | 只读视图、状态/未知字段 |
| Custom | `ConfigProvider` 注册接口 + `ProviderCapabilities` | 由适配器决定 | Phase 1 只留接口与测试用示例；Phase 5 生态适配器 | 注册/冲突/能力声明/错误 |

**统一策略**：
- `RewritePolicy::PreserveOnly`（默认）：不能保留注释/格式/结构时返回 `CONFIG_UNSUPPORTED_EDIT`（错误信息说明原因与可行操作），**绝不**静默整文件重写；`Canonical` 需调用方显式请求（CLI `--rewrite canonical`，远程/插件需权限 + 明确字段），并在结果中 `warnings` 标注注释可能丢失。
- 保留原文件中所有未知键（包括 schema 未声明的键）；删除仅针对显式 `delete`/`reset` 的路径。
- 大小/深度/条目限制：默认单文件 ≤ 2 MiB（可配 `config_hub.max_file_bytes`）、嵌套 ≤ 32（YAML/JSON，可配）、TOML/Properties 行数/条目上限；超限返回 `CONFIG_PARSE_ERROR`/`CONFIG_VALUE_TOO_LARGE`（扩展错误码）且不写。
- 编码：统一文本模型 UTF-8（BOM 记录）；Properties 保留 Latin-1 往返；非 UTF-8 其它格式 → `CONFIG_FORMAT_UNSUPPORTED`/解析错误（不写）。
- 解析后必须重新解析验证（§3.4 步骤 12），并做“未改区域一致性”检查（编辑前后针对未触及路径的值应相等）。

### 3.6 Schema 系统

```rust
pub struct ConfigSchema {
    pub schema_version: u32,          // 1
    pub root: SchemaNode,
}

pub struct SchemaNode {
    pub kind: SchemaType,             // String | Boolean | Integer | Float | Number | Array | Object | Enum(Vec<ConfigValue>) | Any
    pub nullable: bool,
    pub optional: bool,
    pub default: Option<ConfigValue>,
    pub default_source: DefaultSource, // Schema | Component | None（组件/版本默认值不臆造）
    pub description: Option<String>,
    pub deprecated: bool,
    pub read_only: bool,
    pub secret: bool,
    pub restart_required: bool,
    pub reload_strategy: Option<ReloadStrategy>,
    pub constraints: SchemaConstraints, // min/max/min_length/max_length/pattern(受限正则)/enum
    pub properties: Vec<(String, SchemaNode)>, // Object
    pub additional_properties: AdditionalProps, // Allow (默认) | Schema(Box<SchemaNode>) | Deny
    pub items: Option<Box<SchemaNode>>,          // Array
}
```

- **类型/约束**：String/Boolean/Integer/Float/Number/Array/Object/Enum/Nullable/Optional；约束 min/max（数值）、min_length/max_length（字符串/数组）、pattern（实现一个小而明确的正则子集：`^$`、`.`、`*`、`+`、`?`、字符类、转义；不支持反向引用/环视，文档写明）、enum、default、description、deprecated、read_only、secret、restart_required、reload_strategy。类型不匹配/越界 → `CONFIG_SCHEMA_ERROR`/`CONFIG_VALIDATION_ERROR`（区分：Schema 定义自身非法 vs 值不合法；分别文档化）。
- **默认值来源**：Schema `default`（Atlas 提供）、`Component` 默认值（需要组件版本/适配器知识，Phase 2/5；未知时不填）、`None`。**不硬编码 Minecraft 版本默认值**；`ConfigDescription` 明确返回 `schema_default`、`component_default: Option`、`current`、`applied`、`revision`、`status`、`reload_strategy`、`sources`，不把 Schema 示例值当成版本事实。
- **未知字段**：默认 `additional_properties = Allow`，校验产生 warning（“未经 Schema 描述”），**不删除**；`Deny` 只用于明确要求严格的 Schema（如某些 JSON 结构），拒绝写入并报错。
- **字段级属性**：`secret` → 读取/列表/历史/事件/审计脱敏（需 `config.secret.read/write`）；`read_only` → 写入拒绝（`CONFIG_FIELD_READ_ONLY`，扩展）；`restart_required`/`reload_strategy` → 变更后的 `apply_state`/`restart_required`；`deprecated` → warning；`optional` 缺失允许；`nullable` 允许 null。
- **Schema 存放**：
  - 内置：`atlas-config/src/builtin_schemas/`（`include_str!`；`minecraft.server.properties`、`minecraft.ops`、`minecraft.whitelist`、`minecraft.banned_players`、`minecraft.banned_ips`、`minecraft.bukkit`、`minecraft.spigot`、`minecraft.paper.global`、`minecraft.paper.world_defaults`、`atlas.node`、`atlas.node_settings`、`atlas.permission`、`atlas.runtime` 等）；
  - 节点自定义：`.atlas/config-hub/schemas/<config-id>.yml`（节点管理员维护；通过 `config_hub` 本地文件读取；不被发现为配置）；
  - 插件：manifest 可选 `config_schema`（YAML，Phase 3/5；用于插件自身配置；旧 manifest 无此字段则从 `config` 默认值推导宽松 Schema，标记为未完整校验）；
  - 运行时注册：`set_schema`（管理员/适配器；审计）；Phase 5 提供 CLI `config schema set` 或管理模块 API。
- 内置 Schema 的约束要**保守**：只描述确定的结构/类型/明显范围，不确定的用宽松类型；`default` 仅当确实与 Atlas 默认行为一致；`restart_required`/`reload_strategy` 以“Minecraft 行为通常需要重启/重载”的保守值（如 `server.properties` 的字段默认 `ServerRestart`），避免假装可热重载。

### 3.7 Registry 与 Discovery

**ID 规划（内置/生成）**：

| Config ID | 文件/来源 | 类别 | 说明 |
|-|-|-|-|
| `minecraft.server.properties` | `<server-root>/server.properties`（或旧根） | Minecraft | Properties；内置 Schema；默认 `ServerRestart` |
| `minecraft.ops` / `minecraft.whitelist` / `minecraft.banned_players` / `minecraft.banned_ips` | 同名 JSON | Minecraft | JSON（数组）；内置宽松 Schema；`None`/按需重载，不假设生效 |
| `minecraft.bukkit` / `minecraft.spigot` | `bukkit.yml` / `spigot.yml` | Minecraft | YAML；组件检测到 Bukkit/Spigot/Paper 时注册；无版本默认值 |
| `minecraft.paper.global` / `minecraft.paper.world_defaults` | `config/paper-global.yml` / `config/paper-world-defaults.yml` | Minecraft | YAML；检测 Paper 时注册 |
| `minecraft.config.<slug>` | `<server-root>/config/**/*.{yml,yaml,json,toml}` | Minecraft | 自动发现；通常无 Schema（`Unvalidated`）；Phase 5 Mod/Plugin 关联 |
| `minecraft.plugins.<slug>` | `<server-root>/plugins/**/...`（配置类文件） | Minecraft/Plugin? | 需求列在发现规则；Phase 2 以 `minecraft.plugins.<plugin>.<slug>` 登记，默认只读/未校验；插件配置优先由插件自身声明 Schema |
| `minecraft.mods.<slug>` | `<server-root>/mods/**/*.{toml,json,yml,yaml}` | Mod | 自动发现；默认 `Unvalidated`；Phase 5 Mod 适配器 |
| `atlas.node` | `<workdir>/config.yml` | Atlas | 旧 `Config` 语义 + Hub 保留格式 YAML；Phase 2 收口写入 |
| `atlas.node_settings` | `<workdir>/.atlas/node.yml` | Atlas | 同上；`node_logs.*` |
| `atlas.permission` | `<workdir>/permission.yml` | Atlas（保护） | PermissionFile 适配器；写需 `config.permissions.write`；保护 ID |
| `atlas.runtime` | Runtime Provider（只读） | Atlas | 节点/服务端运行状态快照；只读；不落盘 |
| `plugin.<id>.config` | `<workdir>/config/<id>/config.yml` | Plugin | 由插件加载/注册（Phase 3）；旧 `config.read/write` 只覆盖本 ID；默认值来自 manifest `config` |
| `discovered.<slug>` | 用户额外根/未归类文件（如 `extra_roots` 内） | Discovered | Phase 2/5；默认只读/未校验；可显式启用写入 |

- **ID 冲突**：注册时检测；内置优先；自动发现 ID 由“类别 + 规范化相对路径 slug”生成，冲突时加短哈希后缀（`--<hash6>`）并记录警告；已存在 ID 不允许静默替换（`CONFIG_ID_CONFLICT` → 扩展码/`CONFIG_INTERNAL_ERROR`）。配置文件重命名需重新发现；不自动迁移 ID/历史。
- **发现根**（关键兼容点）：
  1. **Minecraft 根**：优先 `config.yml` 的 `working_directory` 解析结果（`server` → `<workdir>/server`；绝对路径按绝对）；若不存在/无该文件，回退 `<workdir>/server`（P35 默认）；**同时**扫描 `<workdir>` 根（旧布局/用户示例：`server.properties`、`mods/`、`plugins/`、`config/` 直接位于根）——同一文件多处出现时按优先级（Minecraft 根 > workdir 根）去重并记录。
  2. 额外根：`config_hub.discovery.extra_roots`（绝对或相对 `<workdir>`，仅显式配置；仍要求白名单校验；默认只读、未校验）。
  3. 只读根校验：任何扫描根必须 canonicalize 后位于允许集合；发现结果不自动获得写权限。
- **扫描模式**：
  - `server.properties`、`ops.json`、`whitelist.json`、`banned-players.json`、`banned-ips.json`、`bukkit.yml`、`spigot.yml`、`config/paper-global.yml`、`config/paper-world-defaults.yml`；
  - `config/**/*.{yml,yaml,json,toml}`、`plugins/**/*.{yml,yaml,json,toml}`、`mods/**/*.{toml,json,yml,yaml}`（限定深度/数量/大小；按服务端根与 workdir 根分别扫描）；
  - 排除：`logs/**`、`cache/**`、`.atlas/**`（除显式注册的 node/permission 文件，不进入泛扫描）、`world*/**`、`data/**`、`plugins/**/data/**`、`plugins/**/cache/**`、`*.jar`/`*.zip`/`*.class`/`*.wasm`/`*.log`/`*.lock`/`*.tmp`、隐藏临时文件、密钥（`*.key`/`*.pem`/`.env*`/`id_rsa*` 等）、备份目录（`backup*`/`*.bak`）、`libraries/**`、`versions/**`、`crash-reports/**`；`usercache.json` 属玩家数据，不登记（现有玩家观察单独读取）。
  - 符号链接：默认跳过符号链接文件与目录；根路径 canonicalize 且拒绝逃逸；扫描中不跟随；文件身份（Unix inode/Windows file id，`Metadata` 可得的扩展属性/`file_index`；保守时用 `canonical path + size + mtime + content hash`）记录。
  - 不去解析无关文件内容：发现阶段只识别候选；解析状态 `ParseStatus` 可为 `NotParsed`/`Parsed`/`Unsupported`/`TooLarge`/`Error`；注册后才按需解析；`server.properties` 等已知文件在启动时解析并登记。
  - 组件检测：`paper`（存在 `config/paper-global.yml` 或 `paper*.jar` 标记）、`spigot`/`bukkit`（`spigot.yml`/`bukkit.yml`）、`fabric`（`fabric.mod.json`/`mods/*.jar` 且无 forge 标记）、`forge`/`neoforge`（`mods/*.jar` + `config/forge-*.toml`/`libraries/net/minecraftforge`/`neoforge` 标记）、`vanilla`；版本尽量从 `version_history.json`/版本 json/日志探测，探测不到 `None`；`confidence: High/Medium/Low`；不凭猜测应用版本默认值。`component_version` 仅用于展示/适配器选择。
  - 发现结果 `DiscoveredConfig { path, format, detected_component, component_version, confidence, parse_status, size }`；只用于注册与展示；**发现不授予写权限**。
- **自动注册策略**：
  - 已知内置 ID 文件 → 注册（带 Schema；是否可写按 `config_hub` 策略 + 权限；默认内置可写，除保护/只读字段）；
  - 泛发现文件 → 注册为 `Unvalidated`、`capabilities.writable = config_hub.unvalidated_write`（**默认 false**；可在 `config.yml` 显式开启，或管理员/CLI 显式标记）；只读读取仍受权限约束；
  - `unvalidated_write: true` 时仅允许“基础修改”（叶子值/已有键；不新增/删除结构？可配置；默认仅改已有路径，`apply_document`/结构编辑拒绝），并强制 `warnings` 标记未语义校验；
  - 不自动注册/不扫描 `.atlas/config-hub/` 自身状态、`.atlas/keys`、信任根。
- **注册表序列化**：`list/describe` 输出可序列化 JSON/CBOR（管理模块/插件用）；`ConfigSource` 对外只暴露 `root` 标识 + `relative_path`（不泄露绝对路径）；`ConfigDescription` 含 id/name/description/category/format/schema 摘要/constraints/permissions/revision/status/capabilities/source/schema_validated/reload_strategy；**不包含 secret 当前值**。本地状态（`state.json`）可含绝对路径/指纹，仅节点账户可读。

### 3.8 Revision、历史、备份与回滚

- **Revision**：每个 ConfigEntry 单调递增 `u64`，初始 1（首次成功加载/登记时确定内容 hash）；每次成功修改/rollback/external 有效变更 +1；`revision=0` 保留表示“未加载”？定义从 1 开始。`revision` 与内容 hash 绑定；`expected_revision` 冲突或 hash 不符 → 错误。
- **外部修改**：有效外部变更（解析成功）→ revision+1，source=`watcher`/`external`，记录 `external_change` 历史（`actor=external`）；解析失败 → 不推进有效 revision，状态 `ParseError` + `last_error`，发布 `external_changed`（带 `success:false`），不覆盖文件；恢复合法后 revision+1。
- **状态目录**（`.atlas/config-hub/`，节点账户所有，0700/0600；不进入发现/插件扫描/升级清理）：
```text
.atlas/config-hub/
├─ state.json                  # 注册信息覆盖/自定义 ID/Schema 路径/revision 元数据（原子写）
├─ history/<config-id>/rev-<revision>.json   # 每条变更：before/after、actor、changed_paths、脱敏 diff、request/trace、result、timestamp、source
├─ backups/<config-id>/rev-<revision>.<ext>  # 原始文件快照（含 secret 原文，仅节点账户可读；用于回滚）
├─ manual-backups/...          # config.backup 显式备份（含元数据）
├─ locks/<config-id>.lock      # 跨进程锁
├─ schemas/<config-id>.yml     # 节点自定义 Schema（可选）
└─ tx/<tx-id>.json             # 多文件变更日志（Phase 5；单文件不产生）
```
  - 历史记录**必须脱敏**：`secret` 字段值记为 `"[REDACTED]"`（保留是否变更/路径）；key/密码/token 不进入历史/审计/事件；备份为原始快照（说明并限制权限；备份不进入插件/远程读取 API，仅 rollback 使用；`config.backup` 返回元数据不含内容）。
  - 保留策略：`config_hub.history_keep`（默认 200 条/文件）、`config_hub.backup_keep`（默认 20 个 revision 快照）；清理最旧并保留可回滚范围；手动备份单独计数；清理失败不让主操作失败（告警/审计）。
  - 历史写：每个 revision 一个 JSON 文件（临时文件+rename）避免 JSONL 半行；索引由目录扫描 + revision 排序。
  - 回滚：`config.rollback(id, revision)` 读取 `backups/.../rev-N`（若被清理 → `CONFIG_ROLLBACK_FAILED`）；校验当前 revision/hash；将内容通过 Provider 校验（原始快照应可解析；若 schema 已变更/不兼容 → 校验警告/错误策略：默认拒绝并报告，除非 `force`）；原子写；生成新 revision N+1（source=`rollback`，`rollback_of=N`）；历史记录；审计；`rollback` 事件；写后 apply 状态按策略重新计算。回滚**不会**保留当前文件的注释之外的原文？回滚是恢复快照原文（含注释/格式）；新 revision 的 hash 与目标快照一致。
  - 崩溃恢复：临时文件/不完整备份在启动时清理（只清理 `.atlas-config-tmp-*`/`.atlas-*-tmp*` 且超过阈值）；若 `state.json` 与磁盘 hash 不一致：启动校验并修正（记录 warning/审计），不覆盖文件。
  - 单文件事务保证：写入前备份、临时文件+fsync+rename；失败时原文件不变；rename 后状态/history 写入失败 → 下次启动按 hash 修复状态并记录审计；不宣称跨文件原子性。

### 3.9 Watcher 与外部修改

- 触发：`run`/`--link` 主循环每 tick 检查 `config_hub.watch.interval_seconds`（默认 2s，0=禁用）；CLI 一次性命令在执行前做“fresh 检查”；`pending_apply` 状态由主循环/服务更新。
- 检测：per entry 保存 `file_fingerprint`（size+mtime+file identity）与 `content_hash`；先比指纹，不同再读文件算 hash；hash 相同（touch/重写同内容）不产生变更；hash 不同 → 解析/校验 → 更新/报错。
- 自写抑制：ConfigService 提交成功后立即记录新 hash/指纹（并在同一次写锁内更新）；watcher 在下一次 tick 看到 hash 相等 → 忽略；`mtime` 精度问题由 hash 兜底；不使用“忽略接下来 N 秒”的脆弱策略。
- 事件：成功 → revision+1、状态/历史（source=external）、`atlas.config.external_changed`（payload 脱敏；含 before/after revision、changed_paths、valid:true）；解析/Schema 失败 → 不更新有效文档、不覆盖、状态 `ParseError`、`atlas.config.external_changed`（valid:false + error）、`atlas.config.validation_failed`（可选）。
- 写入前冲突：`set/patch` 在锁内重新 stat/hash；若发现与缓存 revision 不一致 → `CONFIG_EXTERNAL_MODIFICATION`；不自动用缓存覆盖；调用方可 `refresh`/`reload` 后以新 revision 重试。
- 文件替换攻击：watcher 记录 file identity（Unix inode/dev；Windows 可用 file index 或退化为 canonical path + hash）；写入前检查目标非符号链接、父目录 canonical 在根内、file identity 未在“读-写”窗口被替换；替换检测失败 → 拒绝写入/告警；若发生替换，watcher 以新文件 hash 作为外部变更处理，不覆盖。
- 不产生 watcher 线程（避免异步复杂度）；全部在主循环或调用线程执行，文件数量/大小上限保证 tick 成本（只 stat；hash 仅指纹变化时计算）。`config_hub.watch.enabled` 默认 true（对已注册配置），`interval_seconds` 2；大量文件可调大。

### 3.10 Reload / Apply 管理

- `ReloadStrategy` 来源：字段级 Schema 覆盖 Config 级默认；`None`（仅文件写入，组件自行读取；不声称已生效）、`HotReload`（组件支持热重载：通过配置的组件命令/适配器）、`PluginReload`（插件重载：复用 `PluginHost` reload 机制）、`ServerRestart`（需要重启）、`Custom(String)`（组件适配器命令/名称）。
- 状态模型：
  - `persisted`：文件已原子写入（revision 更新）。
  - `applied`：运行时已应用；`applied_revision` 记录；`pending`：`{PendingReload { since_revision, strategies }}` / `{PendingRestart { since_revision }}` / `NotRequired`。
  - 仅当存在可用且成功的 apply 动作后才推进 `applied_revision`；`None` 策略不推进 applied（`effective: unknown`）；`config.get`/`describe` 返回 `persisted_revision`、`applied_revision`、`pending`、`restart_required`、`reload_strategy`。
- Phase 2 具体能力（保守）：
  - `config.reload(id)`：`ServerRestart` → 返回 `CONFIG_RESTART_REQUIRED`（提示用 apply --restart 或手动重启）；`HotReload` 且配置了组件 reload 命令（`config_hub.reload_commands`，如按 config_id/组件映射到控制台命令）→ 通过主循环 `send_server_command` 发送，成功后标记 applied（命令成功发送≠服务端确实生效；文档标明为“已请求重载”，仅在命令执行成功时标记；更严格的生效确认需组件/适配器，Phase 5）；`PluginReload` → 调用现有插件重载流程（重新加载插件），成功后标记；`None` → 成功但 `applied=false`（file-only）；无适配器 → `CONFIG_RELOAD_UNSUPPORTED`。
  - `config.apply(id, {restart?})`：默认等价 reload；`restart: true` 且策略含 `ServerRestart`：请求主循环经现有 `!!atlas server restart`/stop+start 控制器重启；响应先返回 `pending_restart/restart_requested`（异步），重启成功后由主循环调用 `mark_applied` 并发布 `reloaded`；CLI 离线模式无运行服务端 → 仅持久化并返回 pending；不自动重启，需显式标志（安全默认）。
  - 插件配置（`plugin.<id>.config`）：`PluginReload` 策略，经插件 reload 流程应用（Phase 3）。
  - 运行时 Provider（gamerules 等）：接口 + Phase 5 适配器；未实现前不注册 runtime 写项。
- 不把“写文件成功”当运行时生效；`restart_required` 由策略与变更字段计算；没有 Schema 的字段默认为 `None`/未知（不猜测）。

### 3.11 权限设计

**调用身份与 Principal**：

| 调用方 | Principal | 身份可信度 | 默认权限 |
|-|-|-|-|
| 控制台 / 本地 CLI | `Console`（本地 owner） | 本机操作者；等同管理权限 | 全部操作（含保护 ID/secret），仍强制只读字段/校验/审计；CLI 记录 `actor=cli`/`console`、`principal=atlas:owner` |
| WASM 插件 | `Plugin { id, permissions, grants }` | manifest 声明 + 宿主校验 | 最小权限；仅 manifest 权限与 grants 覆盖范围；旧 `config.read/write` 仅本插件配置 |
| 管理模块（远程） | `Remote { module_session, asserted, scopes }` | 会话经既有握手/审批认证；`asserted` 为模块侧用户声明，**节点不能独立验证** | 节点本地策略 ∩ 请求 scope；默认远程配置关闭；写/secret/保护 ID 需显式开启；审计同时记录模块会话与 asserted principal |
| 内部 watcher/系统 | `System` | 节点自身 | 仅内部状态维护，不开放外部调用 |

**权限清单（建议新增；全部为插件 manifest 可声明权限 + 远程 scope 名称）**：

```text
config.registry.read        # list/describe/discover（元数据）
config.minecraft.read       # minecraft 类别全部（不含 secret 字段；保护 ID 另需专用权限）
config.minecraft.write
config.server_properties.read / write   # 仅 minecraft.server.properties（窄权限；与 minecraft.* 二选一即可）
config.permissions.read / write         # atlas.permission（permission.yml）专用；普通 config.write 不可写
config.mod.read / write
config.plugin.read / write              # 插件配置类别（默认不含 secret；跨插件访问需显式授予）
config.atlas.read / write               # atlas.node / atlas.node_settings 等；不含 permission/keys/信任根
config.secret.read / write              # Schema secret 字段（叠加在类别/grants 之上）
config.reload                            # config.reload / reload 部分 apply
config.apply                             # apply（含 apply --restart / 标记 applied）
config.rollback                          # rollback（同时要求目标配置写权限）
config.history.read                      # history/diff 历史版本（脱敏）
config.watch                             # watch / 接收 atlas.config.* 事件（需 event.listen）
```

- **兼容映射**：旧 `config.read` / `config.write` 继续有效，**仅覆盖 `plugin.<自身 id>.config`**；不自动获得任何 Minecraft/Atlas/其它插件配置权限（满足“避免原有权限自动获得所有服务端配置管理权限”）。旧 API `config_get*` 行为不变。
- **ID 级/字段级授权**：manifest 新增可选 `config_grants`（Phase 3；API 1.1）：
  ```yaml
  config_grants:
    - config_id: minecraft.server.properties
      read: ["*"]                 # 路径模式；`*` 全部；`motd`/`view-*` 等
      write: ["motd", "view-distance"]
    - config_id: minecraft.whitelist
      read: ["*"]
  ```
  - grants 为**附加授权**：匹配的 (config_id, path, action) 允许；类别权限仍是广域默认；两者 OR；保护 ID（`atlas.permission`、`atlas.node`、`atlas.node_settings`、`atlas.runtime`）**不可**被 grants 覆盖（必须专用权限）；secret 字段还需 `config.secret.*`；`read_only` 字段始终拒绝写；`config_grants` 为空/缺失时仅按权限集；未知 config_id 的 grant 忽略并告警。
  - 字段路径匹配：`*` 全部；`foo.*` 前缀；精确；数组 `[n]` 按实际路径匹配；写操作要求所有 `changed_paths` 均被 write 覆盖；读操作要求请求路径被 read 覆盖；列表/整文档读取时，未授权字段脱敏/省略（`[REDACTED]`，不泄露值；未知/无权限 ID 不出现或按 `CONFIG_PERMISSION_DENIED`）。
- **保护 ID / 字段**：
  - `atlas.permission`：读需 `config.permissions.read`；写需 `config.permissions.write` + 非只读；`config.write`/`config.minecraft.write`/grants 无效；旧路径（`!!atlas permission`、插件 `permission_set`、`perm.apply`）保留既有权限语义（`permission.write`/gate 等），但 Phase 2 起统一经 ConfigService 写入；**普通 config.write 不允许写 permission.yml**。
  - `atlas.node` / `atlas.node_settings`：写需 `config.atlas.write`；不含 keys/信任根；`.atlas/keys/**`、`file_allowed_roots` 之外的信任文件、`.atlas/state` 等**不注册、不可经 Hub 访问**。
  - 密钥/凭据：`.atlas/keys/node.key`、trust roots、revocation file、outbox 等永不进入 Registry/发现/备份/历史；`config.yml` 中未来若出现 secret 字段按 `secret` 标记处理（当前无）；`secret` 字段读取默认脱敏（见 §3.16）。
  - 普通 `config.write`/`config.minecraft.write` 不能写 `permission.yml`、节点密钥、信任根与任何 `secret` 字段（需专用权限）。
- **远程授权（Phase 4）**：节点本地策略 `config_hub.remote.*`（默认关闭；见 §3.14）+ 请求 `scope`（权限名列表）∩ 类别/ID 规则；`principal` 仅审计/展示，不能提升权限；保护 ID 需 `remote.allow_protected: true` + 专用 scope；secret 需 `remote.allow_secret: true` + scope `config.secret.*`；写需 `remote.allow_write: true`；rollback/reload 需对应 scope；`allowed_categories`/`allowed_ids` 进一步限制可访问配置。**节点本地策略是硬边界**；模块侧的权限组/用户身份只作为 Scope 声明的来源，节点不信任其声明超出本地策略。
- **CLI/console**：本地操作者视为 owner；`atlas-cli config` 直接使用 `Console` principal；写操作写审计（`actor=cli`/`console`）；`--as-player` 不适用于 `config` 子命令（不新增游戏内配置命令；避免低权限玩家经游戏内改服务端配置）。
- **WASM 权限检查**：沿用 `state.permissions` + 违规记录机制；新 API 每次调用根据 op 计算所需权限/grants/secret；拒绝时记录 `CapabilityViolation`（`capability` 为对应权限名或 `config.*`、`api` 为 `config_hub_call`）、返回结构化 `CONFIG_PERMISSION_DENIED`（并按既有约定返回 `-3` 或 JSON 错误，见 §3.13），并进入失败/违规统计与 `node.error` 上报。

### 3.12 配置事件

- 事件名（`atlas.config.*`）：`registered`、`discovered`、`changed`、`external_changed`、`reload_requested`、`reloaded`、`validation_failed`、`conflict`、`backup_created`、`rollback`。
- 事件接入：加入 `atlas_core::event::ATLAS_EVENTS`（或独立 `CONFIG_EVENTS` 但一并注册到总线/插件转发）；`SharedPluginHost::attach_to_bus` 自动注册转发；`event::ALL` 保持 12 个内置不变（测试兼容）；插件经 `subscribe` 过滤 + `config.watch` 权限（宿主过滤：只有持有 `config.watch` 且对 config_id 有读权限/已 watch 的插件才收到配置事件；`event.listen` 仍必需）。
- Payload（`EventPayload::Text` JSON，脱敏）：
  ```json
  {
    "config_id": "minecraft.server.properties",
    "revision": 13,
    "revision_before": 12,
    "changed_paths": ["motd", "view-distance"],
    "source": "plugin:example",           // plugin:<id> | remote:<principal> | console | cli | watcher | system
    "timestamp": 1766...,
    "request_id": "req-...",
    "trace_id": "trace-...",
    "persisted": true,
    "applied": false,
    "pending": "restart",
    "valid": true,
    "error": null
  }
  ```
  - secret 字段：路径可出现在 `changed_paths`（或脱敏为 `secret` 标记），**值绝不出现在事件**；diff 摘要仅给非 secret；`external_changed` 的 `source="watcher"`、`valid:false` 时带 error code/message（不含文件内容）；`conflict` 事件含 expected/actual revision（不含 secret）。
  - 直投结果事件（WASM 异步请求，参考 `http_request_async`）：`atlas.config.result`（不进入总线/ATLAS_EVENTS；仅投递给请求插件）`{request_id, ok, result|error}`；与总线事件解耦，保证请求-响应关联。
  - 事件顺序：单次操作先持久化/历史/审计，再 `changed`；`reload_requested` → 调用方执行 → 成功 `reloaded`；冲突/校验失败发对应事件且不写文件。
  - 事件派发时机：主循环在释放配置/插件锁后派发；WASM 回调内不直接派发（排队到 `pending_config_events`，回调返回后主循环处理，避免重入/锁序问题）。

### 3.13 WASM Host API

**版本规划**：`PLUGIN_API_MINOR` 0→1（`PLUGIN_API_VERSION = "1.1"`，major 仍 1）；旧 `api_version: "1.0"` 插件继续加载；Hub API 属 1.1 增量；`config_hub_call` 请求带 `api_version: 1`，节点支持 1，未来不兼容变更提升 major/API version；`migrate scan` 的 `KNOWN_HOST_IMPORTS` 增加新导入名称。

**Host 导入（建议最小集合，通用 JSON 调用，便于后续操作扩展）**：
```text
config_hub_call(request_ptr, request_len, out_ptr, out_len) -> i32   // 所有操作；返回 JSON 长度或负错误码
config_hub_cancel(request_id_ptr, request_id_len) -> i32             // 取消排队中的异步请求
config_hub_api_version() -> i32                                      // 返回 1
```
- 映射表：`atlas.config.list` → `config_hub_call({"op":"list",...})`；`describe/get/set/patch/validate/diff/reload/history/watch/backup/rollback` 同理。`request` JSON 示例：
  ```json
  {"api_version":1,"op":"get","config_id":"minecraft.server.properties","path":"view-distance"}
  {"api_version":1,"op":"set","config_id":"minecraft.server.properties","path":"view-distance","value":12,"expected_revision":12,"dry_run":false,"mode":"sync"}
  {"api_version":1,"op":"patch","config_id":"minecraft.server.properties","patch":{"view-distance":12,"motd":"Atlas Minecraft Server"},"expected_revision":12}
  ```
- **返回约定**（新 API 不沿用旧负码语义，但保留缓冲/权限约定）：
  - 返回值 `>=0`：写入 `out` 的 UTF-8 JSON 长度（`out_ptr=0` 时只查长度）；JSON 信封 `{ "ok": true, "result": {...} }` 或 `{ "ok": false, "error": { "code":"CONFIG_...", "message":"...", "config_id":"...", "path":"...", "revision":..., "expected_revision":..., "details":... } }`；域错误（不存在/冲突/校验/只读/secret/不支持）用 JSON error 返回，`ok=false`；
  - `-2`：参数/指针/JSON/大小非法（ABI 级）；`-6`：输出缓冲不足（返回所需长度也可约定，与现有 API 一致用 `-6`）；`-4`：内部/存储不可用（非域错误）；`-3`：权限不足（同时记录 `CapabilityViolation`，JSON 不返回？为兼容既有违规路径，权限拒绝返回 `-3`；JSON 错误仅在 domain 错误时返回。**或**统一返回 JSON 且权限也在 JSON 里，violation 仍记录——需在实现时定稿；方案建议：`-3` 用于权限拒绝以保持宿主违规统计一致，其余域错误 JSON，文档明确）。*（见 §10-D3 一起确认）*
- **同步/异步模型（建议）**：
  - 读/查询（`list/describe/get/validate/diff/history`）：**同步**，从缓存读取（必要时按上限读盘）；单次预算 `plugin_limits.sync_timeout_ms`（默认 500ms）、响应 ≤64 KiB；超时/超限返回 `CONFIG_TIMEOUT`/`CONFIG_VALUE_TOO_LARGE`（扩展码）。
  - 写（`set/patch/delete/reset/apply/rollback/backup/reload`）：默认 **sync**（单文件，入队到主循环后在回调内同步调用 ConfigService；预算 500ms；返回完整 `persisted/applied/pending/revision`）；请求可带 `"mode":"async"`（或对 `apply --restart`、大批量自动转 async）→ 入队后立即返回 `{ok:true, queued:true, request_id}`，主循环在回调结束后执行，完成后投递 `atlas.config.result`（直投）+ 总线 `atlas.config.*`；`config_hub_cancel(request_id)` 取消尚未开始的请求；运行中的写不可中断（写是原子的；超时仅检查安全点，若已提交则报告成功，不静默回滚）。
  - 为避免主循环长时间阻塞：单回调配置写请求数/字节数限制（默认 ≤8 次/回调或 ≤256 KiB）、每插件读/写令牌桶（`config_hub.plugin_limits`）、单次写预算；大文件/批量/重启类强制 async。
  - 取消/超时语义诚实记录：排队期可取消；执行期不可抢占；超时后若已提交则返回成功/事件。
- **大小/限额**：请求 ≤64 KiB；响应 ≤64 KiB；单文件读取 ≤2 MiB（大文件需 `get` 指定路径/字段而非整文档）；每回调 ≤8 次 Hub 调用（可配）；每插件速率（读 100/s、burst 200；写 10/s、burst 20 作为默认，可配）；超限返回结构化错误/记录违规或审计（速率超限是否违规需区分：限流错误 `CONFIG_RATE_LIMITED`/`NP.limit.*`，不记权限违规）。
- **权限对应**：见 §3.11；`config.watch`：`op:"watch"` 注册对 config_id/pattern 的事件订阅（需 `event.listen` + `config.watch` + 读权限）；节点仅在事件派发时向已 watch 插件投递（或按订阅过滤）；`event_cancel` 对配置事件不提供（配置事件为事后通知，不可取消；如后续需要阻断型配置变更需另立 gate，不在本期）。
- **旧插件配置 API**：9 个 `config_*` 保留；Phase 3 内部映射到 `ConfigService` 的 `plugin.<id>.config`：
  - 旧 `config_get/set/...` 的返回码/键规则/64 KiB 限制保持不变；插件配置仍为 `config/<id>/config.yml`；默认值合并逻辑保持；新增：注释保留、revision/历史/审计、`atlas.config.changed` 事件（对 `plugin.<id>.config`；是否每个旧调用都发事件需评估噪声；建议发出，source=`plugin:<id>`，路径脱敏；可在 `config_hub.emit_legacy_events` 配置，默认 true）。
  - 旧 `config.read/write` 仅本配置；跨配置必须用 Hub API + 新权限/grants；权限边界明确。
- **SDK**：新增 `config_hub_call` 封装、请求/响应类型（JSON value 或 Rust 结构）、示例插件；版本常量。
- **迁移扫描**：`migrate scan` 识别新导入（`config_hub_call`/`config_hub_cancel`/`config_hub_api_version`）为已知；旧插件无影响；测试更新。

### 3.14 远程协议（管理模块）

- **能力**：新增 `config.remote@1`（仅当 `config_hub.remote.enabled=true` 且 Hub 启用时 Hello 上报；否则省略，模块隐藏入口）；不改变现有 8+ 能力与握手协议 1.0；消息类型新增不破坏旧模块（旧模块不会收到，因为能力未协商？能力是节点→模块；节点可发送 `config.response` 仅作为响应，不主动推送）。
- **下行事件**：`config.request@v1`（信封 `type=config.request@v1`，`event_id` 作关联 ID 兜底；`payload` 为 CBOR map，字段与需求示例对齐并保留 `protocol: "atlas.config/1"`）：
  ```json
  {
    "protocol": "atlas.config/1",
    "request_id": "req-...",          // 必填；1–64 [A-Za-z0-9_.:-]；幂等键
    "trace_id": "trace-...",          // 可选；缺省 event_id；写日志/审计
    "target_node": "node-01",         // 可选；若给则须等于本节点 node_id（不匹配 → CONFIG_TARGET_MISMATCH）
    "operation": "list|describe|get|set|patch|validate|diff|apply|reload|history|backup|rollback|cancel|watch",
    "config_id": "minecraft.server.properties",
    "path": "view-distance",          // 可选
    "expected_revision": 12,          // 可选；set/patch/rollback 推荐提供
    "payload": { },                   // op 专属：value / patch / document / revision / dry_run / restart / mode / timeout_ms ...
    "principal": "user:alice",        // 可选：模块侧用户/角色声明（仅审计/展示；不能提升权限）
    "scope": ["config.minecraft.read","config.minecraft.write"], // 可选；节点策略 ∩ scope
    "timeout_ms": 5000,               // 可选；100–30000；节点排队/锁等待/执行预算
    "dry_run": false
  }
  ```
- **上行响应**：`config.response@v1`（P0；`related_event_id` = 下行 event_id；outbox 续传；幂等重放同一 request_id 返回缓存响应）：
  ```json
  {
    "protocol": "atlas.config/1",
    "request_id": "req-...",
    "trace_id": "trace-...",
    "node_id": "node-01",
    "success": true,
    "result": { "persisted": true, "applied": false, "restart_required": true, "pending": "restart", "revision": 13, "changed_paths": ["view-distance"], "diff": { ... } },
    "error": null
  }
  ```
  失败：`success:false, result:null, error:{code,message,config_id?,path?,details?,retryable?}`；错误码见 §4（`CONFIG_*`）；限流拒绝复用 `NP.limit.*` 或 `CONFIG_RATE_LIMITED`（与现有 FR-XS-25 审计/拒绝一致；建议 `NP.limit.rate_limited`/`NP.limit.concurrency_exceeded` 保留现有语义，HTTP 错误码字段可同时带 `NP.limit.*`；文档明确映射）。
- **认证/授权/信任模型**：
  - 复用既有握手/审批/会话/Ed25519 节点身份；**不新增端口/绕过认证**；消息在会话内传输（现有传输无 TLS，依赖会话认证 + 模块侧审批；记录既有安全边界，不在本期新增传输加密；密钥/凭据不会通过配置接口下发/读取）。
  - 请求授权 = 节点本地策略（`config_hub.remote.*`）∩ 请求 `scope`（若提供）∩ 类别/ID/字段规则；`principal` 仅审计；节点不因模块是“管理模块”就默认全权。
  - 默认：`config_hub.remote.enabled: false`（能力不上报，收到请求拒绝 `CONFIG_PERMISSION_DENIED` 并审计）；开启后默认只读非保护/非 secret；写需 `allow_write: true`；secret 需 `allow_secret: true`；保护 ID 需 `allow_protected: true`；`allowed_categories`/`allowed_ids` 可选白名单（空=全部允许类别，受上述限制）；`config.apply`/`rollback`/`reload` 需相应 scope；管理模块不能无条件写 `permission.yml`（需 `allow_protected` + `config.permissions.write` scope）。
  - 审计：动作 `config.<op>`（或 `config.remote.<op>`？统一 `config.<op>` + actor 区分）；`actor=module`、`principal=atlas:module/<asserted>`（或 `atlas:module`），`target=config_id[:path]`，`result=ok|error|denied|dry_run`，`trace_id` 取请求 trace/event_id，`event_id=request_id`；拒绝（策略/scope/secret/protected）记 `denied`；审计不写 secret 值。
- **幂等**：`request_id` 必填；缓存 `(module_session? / node, request_id)` → 响应（含失败）TTL 默认 600s（`config_hub.remote.idempotency_ttl_seconds`，对齐 outbox 10 分钟窗口）；同 ID 重放直接返回缓存（不重新执行、不重复审计/事件）；同 ID 不同请求内容 hash → `CONFIG_IDEMPOTENCY_CONFLICT`（扩展码）/`CONFIG_REVISION_CONFLICT`；缓存落 `.atlas/config-hub/idempotency.json`（原子写、有界条数/大小；重启后可恢复，减少重试重复写）；`cancel` 幂等。**范围**：仅 `config.request@v1`；既有下行动作保持现状（不改变行为）。
- **超时/取消**：`timeout_ms` 仅用于 config 请求：入队等待 + 锁等待 + 执行预算；超时返回 `CONFIG_TIMEOUT`（若已提交则按实际结果返回，不误报失败）；`operation:"cancel"` + `request_id` 尝试取消尚未开始执行的请求（主循环在出队前检查；执行中不可抢占，返回 `cancelled:false`）；入站动作队列已有的 `pending_actions` 计数继续用于 FR-XS-25。
- **限流**：复用 `remote_limits`（来源 `module`；`RemoteLimiter::admit`）——文件接口已按此接入；超限不执行、审计 `denied`、返回 `node.result`? 对 config 请求返回 `config.response@v1` 失败（`success:false,error.code=NP.limit.*` 或 `CONFIG_RATE_LIMITED`；文档定一个映射并测试）+ 审计。建议响应错误 `code` 用 `NP.limit.rate_limited`/`NP.limit.concurrency_exceeded`（沿用现有），并附 `retryable:true`；审计动作 `config.<op>`? 现有 FR-XS-25 拒绝审计用 `describe_inbound` 动作名；config 限流拒绝审计动作 `config.remote`/`config.<op>` 与 `denied`。需在实现时统一并在文档写死。
- **多节点**：节点只处理本节点（`target_node` 校验）；管理模块通过既有会话对多节点分别发送/汇总；节点间不直连、不互相 push；`expected_revision` 保证并发安全；批量/同步由模块侧编排（可在 Phase 5 提供节点侧 batch 便利操作，但非事务、非跨节点原子）；文档给出管理模块多节点 fan-out 与冲突处理建议。
- **协议字段未定稿说明**：需求给的是示例；实现时在 `docs/CONFIG_HUB.md`（或 USAGE 新章节）固化 JSON/CBOR 字段表、错误表、幂等/超时/取消/限流/scope 语义与版本演进（`protocol: atlas.config/1`）。

### 3.15 CLI

新增顶层 `atlas-cli config ...`（`--dir` 全局；只调 ConfigService，不直接读写文件）。命令集（按阶段落地，最终形态）：

```text
atlas-cli config list [--category C] [--format json|text] [--dir D]
atlas-cli config describe <config_id> [--output json]
atlas-cli config get <config_id> [--path P] [--output json] [--fresh]
atlas-cli config set <config_id> <path> <value> [--json-value] [--dry-run] [--expected-revision N] [--rewrite preserve|canonical] [--output json]
atlas-cli config patch <config_id> --file patch.json [--dry-run] [--expected-revision N] [--output json]
atlas-cli config validate <config_id> [--file candidate.yml] [--output json]
atlas-cli config diff <config_id> [--from R1] [--to R2] [--output json]
atlas-cli config history <config_id> [--limit N] [--output json]
atlas-cli config backup <config_id> [--output json]
atlas-cli config rollback <config_id> --revision N [--dry-run] [--expected-revision M] [--output json]
atlas-cli config reload <config_id> [--output json]
atlas-cli config apply <config_id> [--restart] [--output json]
atlas-cli config discover [--root R] [--output json] [--register/--no-register]
```
- 值解析：`set` 的 `<value>` 默认按 JSON 解析（数字/布尔/null/数组/对象/字符串带引号），失败则按字符串（提供 `--raw`/`--json-value` 明确语义；文档示例）；Properties 扁平键作为 path 字面键；`patch --file` 为 JSON 对象（path→value），也支持数组形式的操作列表（可选）。
- 输出：默认人类可读；`--output json` 输出与远程响应/`ConfigMutationResult` 同构的 JSON（成功/失败均结构化；退出码：0 成功；1 业务/校验/权限/冲突错误；2 用法/IO？需与现有 CLI 退出码风格对齐：现有 `run` 1、`init` 1；文档定义 `config` 错误退出码 1、`--dry-run` 有差异不算失败? dry-run 成功退出 0）。
- `config discover` 默认只展示（不注册/不写）；`--register` 显式登记到 `state.json`（仍不自动获得写权限；写入开关需 `config_hub.unvalidated_write` 或显式 `config register --writable`，Phase 2/5）。
- CLI 权限：本地 owner；写操作全部走 ConfigService（备份/历史/审计/事件）；`--dry-run` 不写。
- 兼容：`migrate config` 保留；`!!atlas reload config` 保留；不新增游戏内配置命令（避免玩家权限面扩大）。`config` 命令不进 `--developer-mode` 隐藏范围（运维需要；写保护靠权限/保护 ID/默认只读策略）。
- 文档：新增 `docs/USAGE.md` 章节与 `docs/FEATURE_GUIDE.md`、`PLUGIN_DEV.md`、远程协议文档、`HANDOFF.md`。

### 3.16 审计与脱敏

- **动作命名**（`AuditLog::record_traced`，`AuditEntry` 字段不变）：`config.set`、`config.patch`、`config.apply`、`config.delete`、`config.reset`、`config.rollback`、`config.reload`（含 apply）、`config.backup`、`config.register`、`config.discover`（可选）、`config.secret_read`（显式读 secret 字段）、`config.denied`（权限/策略拒绝，或按动作+`result=denied`）；更倾向**动作=实际操作名**、`result=ok|error|denied|dry_run`，目标 `config_id` 或 `config_id#path`；`trace_id`/`event_id` 沿用。
- **actor/principal**：CLI/console → `actor=cli|console, principal=atlas:owner`；plugin → `actor=plugin:<id>, principal=atlas:plugin:<id>`；remote → `actor=module, principal=atlas:module/<asserted>`（无 asserted 则 `atlas:module`）；watcher → `actor=system, principal=atlas:watcher`；内部 → `system`。
- **记录范围**：所有成功的持久化修改/回滚/备份/重载/apply（含 `dry_run` 可选）、所有被拒绝的写尝试（策略/权限/冲突/校验失败？校验失败是否审计：建议写尝试失败记 `error`，便于追查；读取普通值不审计，显式 secret 读取审计 `config.secret_read`；远程所有 config 请求（成功/失败/拒绝）审计；本地 CLI 读取普通配置不审计（避免噪声），可配 `config_hub.audit_reads`）。
- **脱敏**：审计/历史/事件/log/stdout 不出现 secret 值；diff 中 secret 字段值 `"[REDACTED]"`；错误信息不回显 secret 值（如类型错误不回显原值）；`config backup` 备份文件是原始内容，权限 0600 且不进入审计/远程输出；日志上报隐私过滤维持；`ConfigError.details` 不携带 secret。
- **哈希链兼容**：不改 `AuditEntry` 字段与 canonical JSON；旧日志可继续 `audit verify`；新动作只是 `action` 字符串差异；`atlas-cli audit export` 可筛 `config.*`（现有按字段筛选能力需确认；列出）。
- **配置历史**（独立于审计）：`.atlas/config-hub/history/...` 存脱敏 diff + actor/principal/request/trace/source/timestamp/revision；`config.history` 需 `config.history.read`；CLI owner 可看脱敏历史；备份原文不通过 API 返回。

### 3.17 与现有 Atlas 配置/权限/插件配置/迁移/升级的集成

**接入原则**：ConfigService 是配置写读的唯一入口；旧模块/函数保留为兼容适配器；迁移/升级/备份等外围流程与之协调；**不允许两套写入长期并存**（Phase 1 作为过渡可暂时保留旧路径，但必须在 Phase 2 完成收口并记录在 HANDOFF）。

| 现有能力 | Phase 1 | Phase 2（收口） | 兼容策略 |
|-|-|-|-|
| `NodeRuntime::load`（迁移 + 补默认 + 写回） | 保持旧实现；ConfigService 可读 `atlas.node`/`atlas.node_settings` | 改为：迁移仍先执行（或作为 Hub 启动步骤）→ 通过 ConfigService `apply_document`/默认值补齐（原子写/历史/审计）→ `NodeRuntime` 读取 ConfigService 结果或继续 `Config::parse` | `Config` 值与键语义不变；旧配置（缺失新键）不强制迁移；写回从“直接覆盖丢注释”改为保留格式（改进，需测试确认） |
| `!!atlas reload config` / `reload permission` | 保持旧实现 | `reload config` 通过 ConfigService 重新加载（不写文件除非补默认）；`reload permission` 仍重读 `permission.yml`，若内置 `permission` 命令修改则通过 ConfigService | 命令输出/权限语义不变；`reload config` 不再隐式整文件重写丢注释 |
| `permission.yml` 写入：`!!atlas permission`、`permission_set`、`perm.apply@v1`、`cmd` 兜底 | 保持 | 统一走 ConfigService `atlas.permission`（`PermissionFile` 适配器，保留 MCDR 格式/头部元数据/PermissionMeta；原子写 + 历史 + 审计）；`perm.apply` 仍保留“写入失败待补写/最新覆盖/撤销优先”（P34）语义，由调用方处理 pending，ConfigService 只做原子写/校验/审计 | 旧权限 API/返回码/文件格式/`perm.*` 回报不变；`config.write` 不可写 `permission.yml`；`config.permissions.write`/旧路径（`permission.write`）各有定义 |
| 插件私有配置（`config/<id>/config.yml`、9 个 API、默认值合并） | 保持 | 注册为 `plugin.<id>.config`，旧 API 委托 ConfigService；默认值合并经 Provider（保留注释/未知键）；写事件（可选） | 返回码/键限制/64 KiB/路径不变；改进：注释保留/历史/审计；`config.read/write` 仅本配置 |
| `config.yml` 补默认值（`fill_config_defaults`） | 保持旧路径 | 通过 ConfigService 写回（保留注释）；新增 `config_hub` 段默认值；旧配置缺失新键按默认补齐（既有行为） | 旧配置兼容；不强制 `working_directory` 等旧行为改变（P35 结论保留） |
| 配置 schema 迁移（`migrate_node_files`） | 保持 | 仍在 Startup 前执行（或 Hub 调用）；Hub revision/历史不替代 schema 迁移；迁移后进入 Hub 时按当前内容建 revision 1 | `schema_version` 1 保持；新 `config_hub` 可选键默认值不要求 bump（见 §10-D11）；未来 schema_version 2 时在 Hub 保存前迁移/或只读 |
| `upgrade backup/rollback` | 保持 | 升级回滚是“版本级”文件恢复；不改写 Hub 历史；配置内容被升级回滚外部修改后，Hub watcher/下次启动以外部变更处理（revision+1）；可选：升级备份包含 `.atlas/config-hub/`（归档，不参与回滚文件恢复） | 不破坏现有升级流程；文档说明两种回滚边界；避免 Hub 缓存覆盖升级回滚后的文件 |
| `file_interface`（P37） | 独立 | 独立但复用路径/原子写/审计模式；配置接口不接受原始路径 | 无行为变更 |
| `migrate scan`/`plugin manifest` | 保持；新权限/导入需同步已知表 | 同步 `config_grants`/API 1.1 | 旧插件无影响；新导入识别 |
| `audit` | 保持；新动作名 | 同 | `AuditEntry` 格式不变 |
| `remote_limits`/`--link` | 保持 | config 请求接入 | 旧动作行为不变 |

**行为变化（需在文档/HANDOFF 明确，不隐瞒）**：
1. Phase 2 后 `config.yml`/`permission.yml`/插件配置写回改为保留注释与格式的最小编辑；原文件未知键/注释不再因默认值补齐/权限写入丢失；旧插件/测试若依赖 `to_yaml` 规范化文本需复核（现有测试大多按值断言）。
2. 旧配置新键（`config_hub` 段）在首次加载时补齐；`init` 默认配置新增该段（旧 `init` 测试/文档需更新）。
3. 写操作新增历史/备份/审计/事件；旧 CLI 输出（如 `!!atlas permission` 的成功消息）保持；额外文件在 `.atlas/config-hub/`（不进入发现/插件扫描/upgrade 清理）。
4. 插件 manifest 权限清单扩展、`api_version` 1.1；旧插件不变；`config_grants` 仅新插件使用。
5. 远程新能力默认关闭；启用需配置；旧模块/旧动作不变。
6. `upgrade rollback` 与 Hub 历史的关系（见上）；升级备份是否需要包含 Hub 状态待确认（§10）。
7. CLI `config set` 值解析规则/退出码为新约定（旧命令不变）。
8. `config.yml` 中 `config_hub` 的默认值会改变 `config.yml` 内容（已知测试需更新）；`schema_version` 建议保持 1（不强制迁移）。

**不建议的做法**：在 `permission.yml`/`config.yml` 上同时保留旧直写与新 Hub 写；把 `Config` 解析器替换为 Hub Provider 直接影响 MCDR 格式；在插件回调里同步执行恢复/重启；让远程模块直接调用文件接口写配置（必须走 config API 与权限）。

---

## 4. 错误码与结构化错误

用户列出的错误码全部纳入 `ConfigErrorCode`；按需要增加少量**明确标注的扩展码**（不得悄悄改语义）：

```rust
pub struct ConfigError {
    pub code: ConfigErrorCode,
    pub message: String,
    pub config_id: Option<String>,
    pub path: Option<String>,
    pub revision: Option<u64>,
    pub expected_revision: Option<u64>,
    pub details: Option<ConfigValue>, // 不含 secret 值
    pub retryable: bool,
}
```

| 用户错误码 | 触发场景 | 备注 |
|-|-|-|
| `CONFIG_NOT_FOUND` | get/set/describe 的 config_id 不存在（或文件已消失） | 与 `CONFIG_NOT_REGISTERED` 区分：注册表无此项用 `CONFIG_NOT_REGISTERED`；已注册但文件缺失/读取失败用 `CONFIG_NOT_FOUND` |
| `CONFIG_NOT_REGISTERED` | ID 未注册；路径未纳入管理 | 发现 ≠ 自动可写/可访问 |
| `CONFIG_FORMAT_UNSUPPORTED` | 未知扩展名/格式；编码/结构不支持（YAML 锚点等按策略）；`Custom` provider 未注册 | 不写 |
| `CONFIG_PARSE_ERROR` | 解析失败/超限/重复键策略/非法 UTF-8/TOML 语法 | 不覆盖原文件 |
| `CONFIG_SCHEMA_ERROR` | Schema 定义自身非法（注册/加载时） | 配置值不合法用 `CONFIG_VALIDATION_ERROR` |
| `CONFIG_VALIDATION_ERROR` | 值违反类型/约束/只读/必填/模式/业务校验 | 返回 path + 原因；细节不含 secret |
| `CONFIG_PERMISSION_DENIED` | 缺权限/跨插件/保护 ID/策略拒绝 | 审计 denied；WASM 侧记录违规 |
| `CONFIG_PATH_FORBIDDEN` | 路径被禁止（未授权路径/保护路径/非法路径语法/未 watch） | 与权限拒绝区分：结构性禁止 |
| `CONFIG_SECRET_REDACTED` | 请求显式读取 secret 字段但无 `config.secret.read`；或输出中字段被脱敏但仍继续 | 显式读取建议拒绝（`CONFIG_PERMISSION_DENIED` 或本码；文档统一：显式路径读 secret 无权限 → `CONFIG_SECRET_REDACTED`，列表/整文档返回 `"[REDACTED]"` + `redacted:true`） |
| `CONFIG_REVISION_CONFLICT` | `expected_revision` 不匹配 | 带 actual expected |
| `CONFIG_EXTERNAL_MODIFICATION` | 文件在缓存之外被改（hash/指纹不符）且未 expected/未刷新 | 不自动覆盖；提示 refresh/retry |
| `CONFIG_CONCURRENT_MODIFICATION` | 锁等待超时/并发写冲突 | retryable=true |
| `CONFIG_WRITE_FAILED` | 磁盘满/权限/rename 失败/临时文件失败（原文件保留） | 带 IO 摘要（不含敏感内容） |
| `CONFIG_BACKUP_FAILED` | 备份创建失败（按策略是否阻止写入：默认备份失败则中止写入，除非 `backup_required=false`） | 配置 `config_hub.require_backup` |
| `CONFIG_ROLLBACK_FAILED` | 快照缺失/不兼容/写入失败/回滚后校验失败 | 不破坏当前文件 |
| `CONFIG_RELOAD_UNSUPPORTED` | 策略 `None` 无法 apply；无适配器/命令；CLI 离线重启 | 不假装成功 |
| `CONFIG_RESTART_REQUIRED` | 策略为 `ServerRestart` 时调用 reload（未带 restart） | 返回 pending 信息；CLI/远程可据此提示 |
| `CONFIG_PROVIDER_ERROR` | Custom Provider 内部错误/不可用 | 不覆盖 |
| `CONFIG_TIMEOUT` | 请求/锁/执行超时 | 明确是否可能已提交（`details: {"possibly_committed": true}`） |
| `CONFIG_CANCELLED` | 异步/排队请求被取消或进程退出 | 不提交 |
| `CONFIG_INTERNAL_ERROR` | 内部状态/序列化/未知错误 | 记录日志，不泄露细节 |

**扩展码（新增，明确列出）**：`CONFIG_INVALID_ARGUMENT`（请求结构/路径语法/参数非法）、`CONFIG_VALUE_TOO_LARGE`（值/文件/请求超限）、`CONFIG_UNSUPPORTED_EDIT`（保留格式下无法执行该结构编辑）、`CONFIG_FIELD_READ_ONLY`、`CONFIG_ID_CONFLICT`、`CONFIG_IDEMPOTENCY_CONFLICT`、`CONFIG_TARGET_MISMATCH`、`CONFIG_DISABLED`、`CONFIG_RATE_LIMITED`（如不复用 `NP.limit.*`）、`CONFIG_NODE_MISMATCH`？尽量合并到已有码：`CONFIG_TARGET_MISMATCH` 归 `CONFIG_INVALID_ARGUMENT` details；`CONFIG_DISABLED` 归 `CONFIG_PERMISSION_DENIED`/`CONFIG_NOT_REGISTERED`；最终错误表在实现文档固化，避免调用方歧义。

**远程错误封装**：`error = {code, message, config_id?, path?, revision?, expected_revision?, details?, retryable?}`；限流错误沿用 `NP.limit.*`（与既有 FR-XS-25 一致）并在文档映射；WASM 返回 JSON error（§3.13）；CLI 打印 `code: message`（`--output json` 输出完整结构）；退出码：0 成功（含 dry-run 无错误）、1 域错误（权限/冲突/校验/不支持/写失败等）、2 用法/CLI 解析错误（与现有 CLI 用法错误约定对齐，若现有不区分可统一 1，实现前确认）。

---

## 5. 兼容性与迁移分析（红线与变更矩阵）

| 维度 | 旧行为 | 新行为（分阶段） | 兼容性结论/措施 |
|-|-|-|-|
| `config.yml` 文件格式/键 | MCDR 风格 YAML；`schema_version: 1`；缺失键补齐 | 新增可选 `config_hub` 段；写回保留注释；缺失键补齐仍发生 | 旧键语义不变；缺失新键默认值属 FR-CFG-05 既有模式；`schema_version` 保持 1（见 §10） |
| `permission.yml` | MCDR 兼容；`perm.apply` 派生头部元数据；`to_yaml` 写回 | 写入统一经 ConfigService（`PermissionFile` 适配器），保留格式/元数据；原子写/历史/审计 | 文件格式与权限语义不变；旧命令/插件/远程回报不变；需要专门适配器测试（不直接用通用 YAML 改 permission 结构） |
| 插件私有配置 | 路径 `config/<id>/config.yml`；9 API；`config.read/write` 仅本插件；默认值合并；`.yml.tmp` 临时文件 | 旧 API 保留，内部走 ConfigService；注释保留/历史/审计/事件 | 键规则/返回码/64KiB 限制保持；旧权限语义保持；插件不必改代码 |
| 插件 ABI/权限 | 55 host 导入；18 权限；API 1.0 | 新增 `config_hub_*`；权限清单扩展；API 1.1；`config_grants` 可选 | 旧插件二进制无需修改；新权限显式声明；`migrate scan` 更新；旧 API 不重命名 |
| 事件 | 12 内置 + 2 Atlas；`ALL.len()==12` 测试 | 新增 `atlas.config.*`（建议加入 `ATLAS_EVENTS` 或独立列表并注册总线）；`ALL` 保持 12 | 旧事件/订阅/优先级不变；配置事件需 `config.watch`；测试同步更新（不改变旧语义） |
| 远程 | 既有动作/能力/握手/审批/限流/审计 | 新增 `config.request@v1`/`config.response@v1`、能力 `config.remote@1`、本地策略/scope/幂等 | 旧动作/能力不变；新能力默认关闭；旧模块忽略未知/不协商；不新增端口 |
| 审计 | `AuditEntry` 字段/哈希链/verify/export | 新增 action 名/actor/principal 组合；不改字段 | 旧日志继续可校验/导出；新动作可筛选 |
| 迁移/升级 | `schema_version` 迁移；`upgrade backup/rollback` | 迁移保留；升级备份/回滚协调（Hub 外部变更处理）；可选择归档 `.atlas/config-hub/` | 旧流程不变；文档说明升级与 Hub 历史边界 |
| `.atlas/`/`server/` 布局 | P35 布局；`init` 产物 | 新增 `.atlas/config-hub/`；Minecraft 根发现兼容 `server/` 与旧根 | 不移动既有文件；`server/` 优先；旧根兼容；发现排除 `.atlas/config-hub` |
| CLI | 既有命令/输出/退出码 | 新增 `config` 顶层命令；既有不变 | 不改变旧命令；`config` 新约定文档化 |
| 测试 | 402 全绿；`walkthrough.py` | 新增测试；旧测试不改断言（除确认的行为变化） | 每阶段全量回归 + walkthrough；行为变化逐条确认 |

**迁移路径（兼容旧配置/旧节点）**：
1. 旧节点升级到含 Hub 的版本：`config.yml` 缺 `config_hub` → 使用默认（远程关闭、发现开启、未校验写关闭）；不会自动开放远程/写权限。
2. 旧 `permission.yml`/`config.yml`/插件配置原样可读；首次 Hub 写入时才产生备份/历史；revision 初始为 1（按初始内容 hash）。
3. 旧插件（API 1.0）不声明新权限 → 新 Hub API 调用被拒绝（`CONFIG_PERMISSION_DENIED`），旧配置 API 照常工作。
4. 旧管理模块不发送 `config.request` → 无影响；新能力需节点配置启用。
5. 升级/回滚：`upgrade rollback` 恢复旧文件后，若运行中 Hub 检测到外部变更（watcher）→ 以外部变更更新 revision，不覆盖；离线则下次启动按磁盘为准。
6. 回退到不含 Hub 的旧二进制：`.atlas/config-hub/` 被忽略；`config.yml` 多出 `config_hub` 段未知键保留（旧 `Config` 保留未知键）；`permission.yml` 格式不变；可安全回退（需测试）。

---

## 6. 安全威胁模型与缓解

| 威胁 | 场景 | 缓解 |
|-|-|-|
| 路径穿越/任意文件读写 | 请求 `../`、绝对路径、ID 之外的路径 | API 只接受 Config ID + 文档内 `ConfigPath`；路径由 Registry 绑定；不接受原始文件路径；`--file` 仅用于 patch/文档内容（不是目标路径）；发现根白名单校验 |
| 符号链接逃逸 | 配置路径/父目录/临时文件被替换为链接 | 发现跳过符号链接；写入前 canonicalize 父目录并确认在根内；目标不得为符号链接；临时文件同目录 `create_new`；rename 替换目标而非跟随；Unix 用 `symlink_metadata`/`lstat` 检查；拒绝跨越根 |
| 文件替换攻击（TOCTOU） | 读到写之间目标被替换 | 锁文件 + 两次指纹/身份校验；写入前检查身份/父目录；rename 前再次确认；watcher 记录身份；异常拒绝并告警 |
| 恶意配置内容 | 超大/超深/重复键/锚点爆炸/非法编码/控制字符/超长行 | 大小/深度/条目/行数限制；YAML 拒绝或严格限制 anchors/aliases（预算）；重复键策略明确（报错或后者覆盖+warning，推荐报错）；不执行任何配置内容；Provider 纯解析；UTF-8 验证/Panics 隔离（catch_unwind 记录） |
| 敏感信息泄露 | secret 字段进入日志/审计/事件/历史/远程响应 | Schema `secret` + 权限 `config.secret.*`；默认脱敏（`[REDACTED]`）；diff/history/events/audit 统一脱敏层；错误信息不回显值；备份 0600 且不经 API 返回；keys/信任根不注册 |
| 权限提升/越权 | 插件用旧 `config.write` 写 server.properties/permission.yml；远程模块全权；scope 绕过 | 旧权限仅本插件配置；新细粒度权限 + grants + 保护 ID 硬规则；远程本地策略硬边界 ∩ scope；默认最小权限/关闭远程；每操作权限检查；审计 denied |
| 插件阻塞主循环 | 大文件/慢盘/锁等待/批量 | 大小/深度/请求数/速率限制；sync 预算（默认 500ms）+ async 队列；锁超时；大文件/批量/重启走 async；超时返回结构化错误 |
| 远程滥用 | 高频请求/重放/超大补丁/并发写 | 复用 `remote_limits`（限流+并发）；入站幂等缓存；请求大小/键数/超时；`expected_revision`；审计；`config_hub.remote` 默认关闭 |
| 审计/历史被篡改 | 本地用户改 history/backups | 节点账户权限（.atlas 0700/0600）；审计哈希链 + `audit verify`；历史/备份一致性校验（hash）；不宣称防拥有节点账户的攻击者 |
| 崩溃/磁盘满 | 写一半/rename 后崩溃 | 备份 + 临时文件 + fsync + rename；写前磁盘空间检查；启动清理临时文件；状态与 hash 对账；备份失败默认阻止提交（可配）；回滚失败保留现场 |
| 配置被错误覆盖（外部编辑） | 管理员/其它工具直接改文件 | Watcher 检测 + 写前 hash/指纹校验；`CONFIG_EXTERNAL_MODIFICATION` 拒绝覆盖；不拿旧缓存覆盖新文件 |
| 多进程并发 | 两个 CLI/插件/外部编辑器同时写 | 进程内锁 + 跨进程锁文件；`expected_revision`/hash；锁超时/陈旧锁处理；写入后 reparse 校验 |
| YAML/TOML/Properties 解析差异 | 不同库语义差异导致值误判 | Phase 1 自研/固定版本库；Provider 边界测试；保留原文；不支持的结构拒绝而非猜测 |
| Provider 扩展风险 | 第三方 Provider 任意 IO/执行 | Custom Provider 仅编译期/管理员注册（非插件可注册）；接口限定为已注册 source；不执行外部命令（除非显式 component adapter 且审计）；Phase 5 详细威胁评审 |
| 远程身份信任 | `principal` 可伪造 | 明确模块为受信控制面：节点策略是硬边界，`principal` 仅审计；不因 principal/scope 声明提升本地策略；文档写明；后续如需强用户身份需模块侧签名/托管认证协议扩展（另行设计） |

---

## 7. 测试计划

**原则**：现有 402 测试保持全绿；每个 Provider/服务/权限/远程/安全点均有单测 + 至少一条端到端；失败路径（解析失败/校验失败/冲突/写失败/崩溃残留）必须覆盖；secret 脱敏用手工/扫描断言；Windows 为主测平台（路径/锁/rename/换行），Unix 分支至少 CI/本地测路径/权限/符号链接。

| 测试组 | 覆盖（对应需求第二十节） | 建议位置 | 阶段 |
|-|-|-|-|
| Provider：YAML | 读/写/嵌套/数组/点路径、注释/格式保留、未知键保留、块标量不被改坏、非法 YAML、重复键、深嵌套/超大、锚点拒绝策略 | `crates/atlas-config/src/providers/yaml.rs` 单测 + `crates/atlas-config/tests/providers.rs` | P1 |
| Provider：JSON | 读/写/数组/对象、键顺序/缩进/空白保留、未知字段、非法 JSON/注释/尾逗号、数字/转义、深嵌套/超大 | 同上 | P1 |
| Provider：TOML | 表/数组表/点键/注释/顺序保留、类型（日期时间映射）、非法 TOML、未知键 | 同上 | P1 |
| Provider：Properties | 注释/顺序/转义/续行/空白/`:`/`=`/键含 `.`、Latin-1/UTF-8、非法行、未知键 | 同上 | P1 |
| Provider：Runtime/Custom | 只读视图、Custom 注册/冲突/能力/错误、未知格式 | 同上 | P1/P5 |
| ConfigService | 注册/注销/查询/枚举/ID 冲突；单字段/批量/delete/reset/整文档；Schema 校验；dry-run；revision 冲突；外部修改；并发写；原子写与失败恢复；diff/history/backup/rollback；锁超时/陈旧锁；磁盘/临时文件清理 | `crates/atlas-config/tests/service.rs`（临时目录） | P1/P2 |
| Schema | 全类型/约束/可空/可选/未知字段/只读/secret/restart_required/deprecated/pattern 子集/错误定位/来源区分 | `crates/atlas-config/src/schema.rs` + tests | P1 |
| 发现 | 根/模式/排除/符号链接/大小/深度/文件数/组件检测/置信度/解析状态/旧根与 `server/` 去重；发现不授予写权限 | `crates/atlas-config/tests/discovery.rs` | P2 |
| Watcher | 外部修改检测/自写抑制/解析失败不覆盖/恢复/替换攻击/事件 | `crates/atlas-config/tests/watcher.rs` + CLI e2e | P2 |
| Reload/Apply | `None/HotReload/PluginReload/ServerRestart` 状态；不把写文件当生效；reload 命令/插件重载/重启请求；离线/不支持错误 | `crates/atlas-config/src/service.rs` + CLI e2e | P2 |
| 权限 | 无权限读/写、跨插件、grants（ID/路径）、secret 读写、只读字段、`permission.yml` 保护、保护 ID、远程 principal/scope/本地策略、CLI owner、违规记录/审计 | `crates/atlas-config/tests/permissions.rs` + `atlas-cli` e2e + 插件 e2e | P1–P4 |
| WASM | Host API 读/写/批量/validate/diff/history/watch；权限拒绝；sync 超时/锁失败；async 排队/取消/超时/结果事件；请求/响应超限；速率限制；旧配置 API 回归；API 1.0 旧插件兼容 | `crates/atlas-plugin/tests/*`（新增 WAT fixture 导入 `config_hub_call`）+ CLI e2e（`run --link` 或 `cmd` 插件） | P3 |
| 远程 | 合法 list/get/set/patch/validate/diff/history/reload/apply/rollback；非法身份/未授权节点/未启用/策略拒绝/scope 越权/保护 ID/secret；非法 Config ID/格式；超时/取消；幂等重放与冲突；Trace ID 传递；限流拒绝；审计/响应结构；旧动作回归 | `crates/atlas-cli/tests/cli.rs`（mock 扩展）+ `atlas-cli/src/config_remote.rs` 单测 | P4 |
| 安全 | 路径穿越/符号链接逃逸/替换攻击/恶意配置（大/深/重复键/锚点/非法编码）/secret 脱敏扫描（日志、审计、事件、历史、远程响应、错误）/非法 Provider/大文件 | `atlas-config/tests/security.rs` + e2e | P1–P4 |
| 集成/回归 | 旧 402 测试；`walkthrough.py`；CLI 新旧命令；升级/回滚与 Hub 交互；`migrate scan` 新导入；事件数/权限清单更新 | 全 workspace + `examples` | 每阶段 |
| 性能/资源 | 大配置读取/扫描上限；watcher tick 开销；锁竞争；主循环阻塞预算；内存/响应大小 | 基准/压力（轻量） | P2/P3 |

**测试数据/夹具**：`server.properties` 样例、`ops.json`/`whitelist.json`、`paper-global.yml`、TOML/Properties 注释样例、恶意 YAML/JSON、只读目录/磁盘满模拟（通过测试注入/权限实现）、WAT 插件 fixture（现有 `wat` 用法）。

**每阶段出口标准（DoD）**：`cargo fmt --all`；`cargo test --workspace --offline` 全绿（至少连续两轮）；`walkthrough.py` OK；文档同步（USAGE/FEATURE_GUIDE/PLUGIN_DEV/HANDOFF/README；新 `docs/CONFIG_HUB.md` 或等价章节）；本地 commit + 快照推送；HANDOFF 记录易错点与遗留；明确哪些是已实现/接口/未实现。

---

## 8. 分阶段实施计划（等待确认后实施）

> 估算为相对工作量（1 单位 ≈ 一个完整开发会话）；实际以测试与评审为准。每阶段独立提交、可回退；不一次性堆完。

### Phase 1 — Config Core（约 3–5 单位，最大风险在格式保留 YAML）

**交付**
1. 新 crate `atlas-config`：`ConfigError`、`ConfigValue` 扩展、`ConfigPath`、`ConfigDocument`/span、Provider trait、四个文件 Provider + Runtime/Custom 接口、Schema/校验、Registry（内置 Atlas 配置 + 内存注册）、ConfigService（list/describe/get/set/patch/delete/reset/validate/diff/apply_document/backup/rollback/history/plan_reload/mark_*）、单文件原子写/锁/备份/历史/脱敏/审计 sink、`atlas.runtime` 只读。
2. 内置 Schema：`atlas.node`（config.yml）、`atlas.node_settings`（.atlas/node.yml）等；`atlas.permission` 可暂缓到 Phase 2（PermissionFile 适配器）。
3. CLI 基础：`config list/describe/get/set/patch/validate/diff/backup/rollback/history`（针对已注册 Atlas 配置；`--dry-run`/`--expected-revision`/`--output json`）；`config` 命令只调 ConfigService。
4. 审计接入：`ConfigAuditSink` → `audit::AuditLog`（动作/actor/脱敏）；`atlas-cli` 创建服务（不改变现有 `run/cmd` 路径的旧行为，Phase 2 收口）。
5. 测试：Provider 四格式注释/顺序/未知键/非法/大/深；Schema；Service（revision/并发/外部修改/dry-run/备份/回滚/原子写失败）；权限判定；CLI e2e（临时 workdir）。
6. 文档：`docs/CONFIG_HUB.md` 初稿（架构/API/Provider/Schema/错误码）+ README/HANDOFF 索引。

**完成标志**：能通过 CLI 对 `config.yml`/`.atlas/node.yml`（及测试夹具中的 server.properties/TOML/Properties/JSON）安全读写，注释/未知键保留，冲突/校验/回滚/历史/审计可用；现有 402 测试 + walkthrough 不回归。

**不在 Phase 1**：Minecraft 自动发现/完整 server.properties 生态 Schema（可用夹具验证 Provider）；Watcher 主循环；插件/远程；多文件事务。

### Phase 2 — Minecraft Integration + 旧配置写路径收口（约 3–5 单位）

**交付**
1. Discovery（server root(s)/legacy root/extra roots/排除/组件检测/置信度）；注册内置 ID（server.properties、ops/whitelist/banned、bukkit/spigot、paper）；无 Schema 文件 `Unvalidated` 策略（默认只读；`unvalidated_write` 可配）；`.atlas/config-hub/` 状态/历史/备份/Schema。
2. 内置 Schema 集（保守约束；`ServerRestart`/`None` 策略；不臆造版本默认值）；`atlas.permission` 适配器 + 保护规则。
3. Watcher 接入 `run` 主循环；`reload`/`apply` 策略：`None`/`HotReload`（配置命令）/`PluginReload`（插件重载）/`ServerRestart`（apply --restart 经控制器，默认不自动重启）；pending/applied 状态；`atlas.runtime` 视图更新。
4. **收口旧写路径**：`NodeRuntime::load` 默认值补齐/迁移经 ConfigService（保留格式、原子写）；`builtin.rs` `reload config`/`permission` 写入；`permission_set`（插件）；`perm.apply@v1`（远程）→ ConfigService `atlas.permission`（保留 PermissionMeta/派生/待补写语义）；`cmd` 兜底权限写入；`fill_config_defaults` 保留旧函数但内部走 Hub；`upgrade` 交互说明。
5. CLI 全量：`config discover/list/describe/get/set/patch/validate/diff/history/backup/rollback/reload/apply` + `--dry-run/--expected-revision/--output json`；`config` 输出/JSON 规范；文档（USAGE 新章节、FEATURE_GUIDE、HANDOFF、示例/新 walkthrough 片段）。
6. 事件：`atlas.config.*` 注册/派发（CLI 打印/日志采集/审计/插件转发过滤）；按阶段接入 `EventBus`。
7. 测试：发现/watcher/reload/权限保护/旧路径回归（`walkthrough.py`、权限命令、插件配置/冲突、迁移、升级）；安全（路径/链接/替换/恶意配置）；文档示例全跑。

**完成标志**：`atlas-cli config discover` 能发现并注册 Minecraft/Atlas 配置；`config get/set/patch/validate/diff/history/backup/rollback/reload/apply` 对 `server.properties`/JSON/Paper 配置工作；改 `config.yml`/`permission.yml`/插件配置经 Hub 原子写且旧命令/旧测试行为不变；`atlas.config.*` 事件与审计可用。

**不在 Phase 2**：WASM Hub API、远程配置协议（Phase 3/4）；Mod 专用 Schema/运行时写；多文件事务。

### Phase 3 — Plugin Integration（约 2–3 单位）

**交付**
1. API 1.1：`PLUGIN_API_MINOR=1`、`config_grants`、新权限（§3.11）；manifest 校验/文档/`migrate scan` 表同步（+3 host 导入）；旧 `api_version 1.0` 兼容。
2. Host 导入：`config_hub_call`/`config_hub_cancel`/`config_hub_api_version`；请求/响应 JSON 编解码（复用/扩展 JSON 编解码并处理 64KiB 限额与缓冲返回码）；权限/violation；sync/async 队列（主循环消费）、直接结果事件 `atlas.config.result`、取消/超时/速率/请求大小限制；旧 9 API 委托 ConfigService（`plugin.<id>.config`）并保留返回码/行为/默认值合并/注释保留/事件（可配）。
3. 插件配置注册：`plugin.<id>.config`（加载时注册、默认值 Schema 推导、`PluginReload` 策略）；配置事件按 `config.watch`/读权限过滤投递；SDK 封装与示例（WAT fixture）。
4. 测试：WASM 读写/权限/grants/跨插件/secret/只读/超时/取消/超限/async 完成/旧 API 回归/API 1.0 旧插件；CLI e2e（`run --link` 或 `cmd` 插件）；测试基线增长。
5. 文档：PLUGIN_DEV（权限/grants/Host API/示例/边界）、USAGE、CONFIG_HUB、HANDOFF。

**完成标志**：一个 WASM 插件通过 `config_hub_call` 查询并修改其被授权的 `minecraft.server.properties` 等配置（真实 ConfigService），权限拒绝/超时/取消/超限/事件均测试；旧插件与旧 API 回归通过。

### Phase 4 — Remote Integration（约 2–3 单位）

**交付**
1. `config.request@v1`/`config.response@v1`、能力 `config.remote@1`、`InboundAction::ConfigRequest`、主循环处理、outbox 响应、trace/audit；协议文档（字段/错误/权限/幂等/超时/取消/限流）。
2. 节点本地策略 `config_hub.remote.*`（默认关闭/只读/写开关/secret/protected/allowlists/timeout/idempotency/limits）+ `RemoteLimiter` 复用 + 请求 `scope`/`principal` 处理；`target_node` 校验；幂等缓存（TTL、冲突、持久化/清理）；超时/取消（排队取消）；保护 ID/secret 规则；`config.discover`（可选）远程操作。
3. e2e mock 扩展：合法请求全链路；未启用/无能力/未授权节点/scope 越权/非法 ID/secret/保护 ID/限流/幂等重放/冲突/超时/取消/`trace_id`/审计；旧远程动作回归；多节点 fan-out 文档/测试（两个节点 mock，模块侧顺序/并发示意）。
4. 文档：远程协议（CONFIG_HUB/USAGE/HANDOFF）、权限矩阵、管理模块接入说明。

**完成标志**：管理模块经既有 `--link` 会话执行查询/修改/历史/回滚/重载，与插件共用 ConfigService/Schema/Provider/权限/审计；默认策略确保不无条件全权；幂等/超时/取消/trace/审计测试通过。

### Phase 5 — Ecosystem Integration（约 2–4 单位，可按需）

**交付**
1. 组件适配器：Paper/Spigot/Bukkit 细化（Schema 版本/组件默认值、reload 命令映射）；Fabric/Forge/NeoForge 配置发现与可选 Schema（读取 `fabric.mod.json`/`mods.toml`/`neoforge.mods.toml` 等元数据）；Mod/Plugin Provider 接口（第三方通过适配器注册；插件/模组提供 Schema/运行时设置）。
2. Custom Schema 注册（CLI/管理模块/本地 `.atlas/config-hub/schemas`）；配置模板（`config template`/初始化插件配置模板）；多节点同步（管理模块 fan-out + 模板/期望态；节点侧不直连；冲突/策略/幂等）。
3. 多文件变更计划/日志/回滚（`tx/`）；崩溃恢复；批量 patch API（可选）；`config register` 自定义源（严格权限/白名单）。
4. 运行时 Provider（gamerules 等，需要组件/Mod/Plugin/RCON 支持；文档明确哪些是接口、哪些已实现）。
5. 文档：支持矩阵、第三方适配器指南、未支持列表、威胁评审。

---

## 9. 当前不支持的格式/组件与“接口 vs 已实现”边界（初始声明）

> 实现完成后需按实际交付更新；以下为 Phase 0 的预期边界，避免过度承诺。

**格式**
- 支持（Phase 1）：YAML（自研保留原文子集；锚点/别名/合并键/多文档/自定义标签不支持或只读；块标量可读、可保留但内部编辑可能不支持）；JSON（标准 JSON，注释/尾逗号/JSON5 不支持）；TOML（`toml_edit` 能力范围；若采用自研子集则另声明）；Properties（Java properties 文本，不含 XML）；Runtime（接口 + `atlas.runtime` 只读）；Custom（接口；Phase 5 生态适配器）。
- 不支持/仅只读：JSONC/JSON5/带注释 JSON、YAML 复杂特性、XML properties、二进制/加密配置、`.jar` 内配置（不自动解包）、模组 jar 内自带默认配置（不自动解压覆盖）。
- 未知扩展名不解析、不注册（或标 `Unsupported` 只读发现记录），不覆盖。

**Minecraft 组件（按阶段）**
- Phase 2：原版 `server.properties`、`ops.json`、`whitelist.json`、`banned-players.json`、`banned-ips.json`；Paper `config/paper-global.yml`、`config/paper-world-defaults.yml`；Bukkit `bukkit.yml`、Spigot `spigot.yml`；`config/**` 通用配置（无 Schema 只读/未校验）；`plugins/**`/`mods/**` 配置文件发现（未校验，默认只读/需显式开启写）。
- Phase 5：Fabric/Forge/NeoForge 专用适配器/Schema（需 Mod 元数据/适配器）；插件配置 Schema（需插件声明 `config_schema` 或适配器）；运行时设置（gamerules/组件 API，需 Mod/Plugin/RCON 适配器）。
- **不做**：自动下载/安装/更新 Minecraft 服务端或 Mod/Plugin；玩家数据/世界存档/日志/密钥/凭据作为配置管理；玩家处置（踢出/封禁/OP/白名单等游戏内处置仍由服务端/插件执行，本 Hub 仅管理配置文件；`ops.json`/`whitelist.json` 作为配置读写不等同于执行玩家处置）；跨节点自动一致（由管理模块编排）；跨文件 ACID。

**运行时写**
- 只有 `atlas.runtime` 只读视图（Phase 1/2）。游戏规则/动态设置等 `RuntimeProvider` 写为接口；不提供 RCON/协议实现，除非 Phase 5 显式适配器且经审计/权限；在此之前 `config.get` 可显示 `runtime_backed=false`。

**远程/多节点**
- 节点只服务本节点；多节点由模块 fan-out；不提供节点间直连/共识/自动冲突合并；`expected_revision` 与幂等由调用方配合。

---

## 10. 待确认决策（请批准或调整）

| # | 决策 | 推荐 | 理由/影响 | 备选 |
|-|-|-|-|-|
| D1 | Hub 代码落点 | **新 crate `atlas-config`** + `atlas-cli`/`atlas-plugin` 集成 | 不膨胀 `atlas-core`/插件 ABI；可独立测试；`atlas-core` 保持轻依赖 | 放进 `atlas-core::config_hub`（跨 crate 直接可用，但核心膨胀/依赖增加） |
| D2 | 格式库依赖 | **仅 TOML 引入 `toml_edit`（需先验证离线/CI 可解析）；YAML/JSON/Properties 自研保留原文解析器**；不引入 YAML/serde_json 大库 | 保持项目手写风格与离线构建；YAML 注释保留必须自研/span；`toml_edit` 成熟且缓存可见 | 全部零新依赖（TOML 自研子集，风险/工作量↑）；或引入 `serde_json`/`yaml-rust` 等（格式保留/依赖风险） |
| D3 | WASM 写模型 | **单文件读/写默认同步（预算 500ms）+ `mode:"async"` 可选；apply/reload/restart/批量走异步队列 + `atlas.config.result` 直投 + 取消** | 匹配现有同步回调/示例返回；避免长时间阻塞；超时/取消可测；旧 API 不受影响 | 所有写都异步（更彻底不阻塞，但插件使用复杂、与示例返回不符）；所有写全同步（最简单，但大文件/慢盘会阻塞主循环，不满足要求） |
| D4 | 远程默认策略 | **`config_hub.remote.enabled: false` 默认关闭；开启后默认只读非保护/非 secret；写/secret/保护需显式开关 + scope；节点策略为硬边界** | 最小权限；满足“远程不能无条件全权”；验收时在配置中显式启用 | 默认开启只读（少配置，但默认暴露配置面）；默认全权（违反最小权限） |
| D5 | 权限/API 版本 | **新增 §3.11 权限（约 15 项）+ 可选 `config_grants`；`PLUGIN_API_MINOR` 0→1（API 1.1，旧 1.0 兼容）；旧 `config.read/write` 仅本插件配置** | 兼容旧插件；细粒度授权；版本可演进 | 不扩权限（无法安全授权）；直接把旧 `config.write` 映射为全配置写（违反需求） |
| D6 | 发现根 | **`<workdir>/server/`（P35 默认，按 `working_directory`）+ `<workdir>` 旧根 + 显式 extra_roots**；按优先级去重 | 兼容 P35 与用户示例；不移动文件 | 仅 `<workdir>/server/`（旧布局失效）；仅 `<workdir>`（P35 默认失效） |
| D7 | 未校验文件写策略 | **`Unvalidated` 文件默认只读；`config_hub.unvalidated_write: false` 可显式开启（仅基础叶子修改）** | “发现不授予写权限”；`config.minecraft.write` 可写已知 Schema 的 server.properties；无 Schema 安全 | 默认允许任意发现文件写（风险高） |
| D8 | Hub 设置位置 | **`config.yml` 新增 `config_hub:` 段（可选，默认值补齐；`schema_version` 保持 1）** | 与 `remote_limits`/`file_interface`/`autonomy` 一致；无需迁移；旧配置缺失可用默认 | 独立 `.atlas/config-hub/settings.yml`（少改 config.yml，但配置分散）；Bump schema_version 2（迁移成本） |
| D9 | 旧配置写路径收口时机 | **Phase 2 收口 `config.yml`/`permission.yml`/插件配置/`perm.apply`/`permission_set`；Phase 1 保持旧路径** | 控制风险；Phase 1 只落核心；Phase 2 有全量回归 | Phase 1 就全部收口（风险大、周期长） |
| D10 | 多文件事务 | **Phase 1–2 单文件；Phase 5 提供多文件变更计划/日志/逆序回滚；不宣称 ACID** | 需求允许第一阶段不要求真正跨文件原子；诚实边界 | Phase 2 就做多文件事务（范围大） |
| D11 | 测试/验收边界 | **Phase 3 后满足验收（插件 + ConfigService）；Phase 4 完成远程；Phase 2 只 CLI/Minecraft**；每阶段全量回归 | 与用户 Phase 1–5 一致；避免一次性交付 | 一次性完成全部（风险高、难评审） |
| D12 | Host API 形态 | **通用 `config_hub_call` + `config_hub_cancel` + `config_hub_api_version`（JSON 请求/响应），SDK 提供按操作包装** | ABI 小、可扩展、结构化错误；请求/响应大小可控；符合现有 JSON/Host ABI 风格 | 每个操作一个导入（导入数膨胀、后续操作再扩 ABI 成本高；可后期加包装导入） |
| D13 | 远程响应事件 | **新增 `config.response@v1`（P0，走 outbox）；错误码 `CONFIG_*`，限流沿用 `NP.limit.*`** | 统一响应结构；与 `node.result` 分离；P0 保可靠 | 复用 `node.result@v1`（字段不足/语义混用） |
| D14 | 观察者执行方式 | **主循环轮询（默认 2s），不新增 watcher 线程**；CLI 读写前 fresh 校验 | 确定性/无并发线程；与现有主循环一致 | 后台线程（更实时，但锁/顺序/退出复杂） |
| D15 | 升级备份与 Hub 状态 | **`upgrade backup` 默认不打包 `.atlas/config-hub/`（升级回滚只恢复版本文件）；文档说明；可选 `--with-config-history`** | 保持升级流程/体积；避免把历史误当版本回滚；`.atlas/config-hub` 升级不删除 | 默认包含（备份变大/敏感备份扩散） |

> 若上述推荐无异议，回复“批准/按方案实施”即可进入 Phase 1；如需调整（例如 D2 依赖、D3 写模型、D4 默认远程策略、D6/D7 发现/写策略），请指出编号与期望，我按新决策更新本文档后再实施。

---

## 11. 关键参考索引（现有实现）

| 主题 | 位置 |
|-|-|
| 旧配置解析/值模型 | `crates/atlas-core/src/config.rs`（`ConfigValue`、`Config`、`to_yaml`、`fill_defaults`） |
| 配置 schema 迁移 | `crates/atlas-core/src/migration.rs` |
| 权限文件/等级 | `crates/atlas-core/src/permission.rs` |
| 布局/默认配置/加载写回 | `crates/atlas-core/src/node.rs`（`Layout`、`DEFAULT_CONFIG_YAML`、`NodeRuntime::load`、`fill_config_defaults`） |
| `!!atlas` 命令/权限写入 | `crates/atlas-core/src/builtin.rs` |
| 事件总线/异步监听器 | `crates/atlas-core/src/event.rs` |
| 插件权限清单/默认配置/API 版本 | `crates/atlas-plugin/src/manifest.rs`（`KNOWN_PERMISSIONS`、`config_defaults`、`PLUGIN_API_*`） |
| 插件配置 API/路径/限额/权限违规/沙箱 | `crates/atlas-plugin/src/wasm.rs`（`config_*`、`validate_config_key`、`load_plugin_config`/`save_plugin_config`、`apply_config_defaults`、`resolve_external_path`） |
| 插件宿主/事件转发/失败/权限快照 | `crates/atlas-plugin/src/host.rs`、`shared.rs` |
| SDK | `crates/atlas-plugin-sdk/src/lib.rs` |
| 顶层 CLI/主循环/旧写入 | `crates/atlas-cli/src/main.rs`、`builtin.rs` 调用处 |
| 远程链路/动作/回执/能力 | `crates/atlas-cli/src/link.rs`、`crates/atlas-link/src/{handshake,envelope,outbox,client,session}.rs` |
| 审计/哈希链/导出 | `crates/atlas-cli/src/audit.rs` |
| 远程限流 | `crates/atlas-cli/src/remote_limits.rs` |
| 文件接口/路径安全/原子写模式 | `crates/atlas-cli/src/file_interface.rs` |
| 迁移预检/host 导入表 | `crates/atlas-cli/src/migrate.rs`（`KNOWN_HOST_IMPORTS`） |
| 升级备份/回滚 | `crates/atlas-cli/src/upgrade.rs` |
| 文档 | `docs/USAGE.md`、`docs/FEATURE_GUIDE.md`、`docs/PLUGIN_DEV.md`、`HANDOFF.md`、`README.md`、`docs/atlas/Atlas-MCDR-rust.md`、`docs/atlas/架构实现.md` |

---

*（Phase 0 完成：仅代码库审查与架构方案；未修改任何功能代码。等待确认后进入 Phase 1。）*
