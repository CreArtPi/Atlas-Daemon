# Atlas Configuration Hub

> 状态：**Phase 1（Config Core）+ Phase 2（Minecraft Integration + 旧配置写路径收口）已实现**；
> Phase 3（WASM Host API/插件权限/事件）、Phase 4（远程协议/Principal/Scope/幂等）、
> Phase 5（Mod/Plugin Provider/适配器/模板/多节点同步）**尚未实施**，详见 §8 路线图。
> Phase 2 已实现内容见 §2.12–§2.19。
>
> 设计依据：`docs/superpowers/specs/2026-12-20-atlas-configuration-hub-phase0-design.md`（已批准，D1–D15）。
> 本文档描述**当前已实现行为**与明确的未实现边界；实现与文档不一致时以代码与测试为准，并应更新本文。

---

## 1. 概述与模块结构

`atlas-config` 是独立 workspace crate（`crates/atlas-config`），被 `atlas-cli` 使用；后续 Phase 3/4
由 `atlas-plugin`（WASM Host API）与远程动作循环复用同一 `ConfigService`。**所有调用方经统一 ConfigService
读写配置，不各自实现文件读写逻辑。**

```text
crates/atlas-config/src/
├─ lib.rs            # 导出与 CONFIG_HUB_API_VERSION = 1
├─ error.rs          # ConfigError / ConfigErrorCode（结构化错误）
├─ value.rs          # ConfigPath、取值/设值/删除、ValueDiff、大小/深度
├─ document.rs       # ConfigFormat/Source/Status/ReloadStrategy、文档、编辑指令、校验结果
├─ json.rs           # 手写 JSON 编解码（CLI/事件/错误/Provider 共用）
├─ provider.rs       # ConfigProvider trait、ProviderRegistry、Limits、CustomProvider 占位
├─ providers/
│  ├─ yaml.rs        # 保留原文的 YAML 子集 CST + 最小编辑
│  ├─ json.rs        # 严格 JSON + span 最小编辑（顺序/缩进/空白保留）
│  ├─ toml.rs        # toml_edit 封装（注释/格式保留）
│  └─ properties.rs  # Java Properties（注释/顺序/转义/续行/Latin-1）
├─ schema.rs         # Schema 解析/校验/secret/read_only/reload/受限正则
├─ builtins.rs       # atlas.node / atlas.node_settings / atlas.runtime 内置 Schema 与只读视图（+ minecraft 委托）
├─ minecraft.rs      # Phase 2：Minecraft/权限内置 Schema（10 个）与相对路径→内置 ID 映射
├─ discovery.rs      # Phase 2：发现（根/排除/ID/组件检测/版本探测；只读、确定性）
├─ registry.rs       # ConfigId、ConfigEntry、能力/权限描述、文件指纹、摘要/描述序列化
├─ permissions.rs    # Principal、权限常量、ConfigGrant、RemoteConfigPolicy、authorize
├─ events.rs         # atlas.config.* 事件结构与 JSON
├─ audit.rs          # ConfigAuditSink、actor/principal 映射
└─ service.rs        # ConfigService：查询/修改/历史/备份/回滚/刷新/注册/锁/原子写/脱敏
```

`atlas-cli` 新增：
- `crates/atlas-cli/src/config_cli.rs`：`atlas-cli config ...`（只调用 `ConfigService`）。
- `crates/atlas-cli/src/hub_bridge.rs`（Phase 2）：`ConfigHubBridge` 实现 + 缓冲审计 `QueueAuditSink`；`run`/`cmd` 旧写路径经此走 ConfigService。

`atlas-core` 新增 `src/hub.rs`（Phase 2）：`ConfigHubBridge` trait + 旧路径 actor 映射（核心不依赖 `atlas-config`，避免依赖环）。
- `crates/atlas-cli/src/main.rs`：新增 `config` 顶层命令与 usage 文案；`config_hub` 默认配置段由
  `atlas-core::node::DEFAULT_CONFIG_YAML` 提供。

**同步模型**：Atlas 主循环、WASM 回调、远程动作循环均为同步；`ConfigService` 为同步 API（内部锁 +
原子写），不引入异步运行时。写互斥用跨进程锁文件（同进程多线程也经 `create_new` 串行化）。

---

## 2. 当前已实现（Phase 1 + Phase 2）

### 2.1 配置注册（Registry）

- `ConfigId`：`^[a-z][a-z0-9_]*(\.[a-z0-9_][a-z0-9_-]*)+$`（1–128 字节）；`ConfigEntry` 含 id/name/
  description/category/format/source/schema/capabilities/permissions/revision/applied_revision/
  pending_apply/status/content_hash/file_fingerprint/registered_by/last_error。
- `ConfigService::open` 自动注册内置配置：
  - `atlas.node` → `<workdir>/config.yml`（YAML，内置 Schema，可写，`ServerRestart` 语义）
  - `atlas.node_settings` → `<workdir>/.atlas/node.yml`（YAML，内置 Schema，可写）
  - `atlas.permission` → `<workdir>/permission.yml`（YAML，Phase 2 注册；内置 Schema；保护 ID，写需 `config.permissions.write`）
  - `atlas.runtime` → 只读运行时视图（Runtime Provider；Phase 2 由主循环刷新 `server_running`/`server_pid`/`players_online`/`runtime_backed`）
  - Phase 2 自动发现并注册已知 Minecraft 配置与泛发现配置（见 §2.12）；`state.json` 持久化全部已注册文件条目。
- 未初始化的 workdir：内置文件缺失时注册为 `status=not_found`、可读/可写=false；`get` 返回
  `CONFIG_NOT_FOUND`（提示先 `atlas-cli init`）。`permission.yml` 缺失时同样 `not_found`（`init` 会创建）。
- 注册/注销/更新 Schema：`ConfigService::register/unregister/set_schema`（本地 Console/System；
  插件与远程不允许，见 §5）。ID 冲突返回 `CONFIG_ID_CONFLICT`。
- 序列化：`ConfigEntry::summary_value()` / `description_value()`；`ConfigSource` 对外只暴露
  root 标识 + 相对路径，不暴露绝对路径与 secret 值。
- 无 Schema 的文件：以 `Unvalidated` 标记（`schema_validated=false`）；**默认只读**
  （见 §2.6；Phase 2 泛发现默认此策略）。
- `state.json` 持久化 revision/内容 hash/applied/pending；**重新打开服务不会把 revision 重置为 1**。

### 2.2 Provider 与格式保留

| 格式 | 实现 | 保留能力 | 限制/不支持 |
|-|-|-|-|
| YAML | 自研带 span 子集 CST + 最小编辑 | 注释、顺序、缩进、引号/未改区域逐字节保留；支持块映射/序列、`- key: value` 序列映射、流式 `[a, b]`/`{a: b}`、引号转义、块标量 `|`/`>`（读+保留）、`null`/`~`、布尔/整数/浮点、`[]`/`{}` | 锚点/别名（`&`/`*`）、标签（`!`）、合并键（`<<`）、多文档/指令（`---`/`...`/`%`）、复杂键 → `CONFIG_FORMAT_UNSUPPORTED`；重复键 → `CONFIG_PARSE_ERROR`；不支持“块标量内部编辑”（替换整个标量可以）；非 UTF-8 拒绝 |
| JSON | 自研严格 JSON 解析（span）+ 最小编辑 | 键顺序、缩进风格、换行/空白保留；对象增/改/删、数组替换/追加/删除；`Canonical` 整文档重写 | 注释/尾逗号/JSON5/NaN/重复键拒绝；非 UTF-8 拒绝 |
| TOML | `toml_edit` 0.22（格式/注释保留） | 注释/顺序/排版保留；表、内联表、数组表、数组的按路径设置/删除；`Canonical` 重写 | TOML 无 null（写入 `null` → `CONFIG_VALIDATION_ERROR`）；根必须为表；替换整个数组表元素不支持（按子路径设置可以） |
| Properties | 自研 Java Properties 解析/最小编辑 | 注释、顺序、未改行保留；`key=value`/`key: value`/`key value`、续行、`\uXXXX`、转义；重复键 last-wins；UTF-8（含 BOM）/ISO-8859-1 读；Latin-1 写时将非 Latin-1 字符转义为 `\uXXXX` | XML properties 不支持；键值空间扁平（`ConfigPath` 原文即键名，`.` 属于键名）；不支持对象/数组值 |
| Runtime | `atlas.runtime` 只读视图 | — | Phase 1 仅静态视图；游戏规则/组件运行时写属 Phase 5 适配器；不伪造运行时生效 |
| Custom | `CustomProvider` 占位 + `ConfigProvider` trait | — | Phase 1 仅接口/测试；Provider 注入与生态适配器在 Phase 5 |

统一约定：
- **`RewritePolicy::PreserveOnly`（默认）**：不能保留原文结构的编辑返回 `CONFIG_UNSUPPORTED_EDIT`，
  不静默整文件重写；`Canonical` 需显式（`apply_document` 自动用 Canonical，并在 `warnings` 标
  `canonical_rewrite`）。
- 编辑后**重新解析**验证；解析失败/超限不返回可写结果；未知键保留不删除。
- 解析/编辑限制：`config_hub.max_file_bytes`（默认 2 MiB）、`config_hub.max_depth`（默认 32）、
  条目数上限；Properties 允许 ISO-8859-1，其余仅 UTF-8。
- Provider 接口（`provider.rs`）：
  ```rust
  pub trait ConfigProvider: Send + Sync {
      fn format(&self) -> ConfigFormat;
      fn capabilities(&self) -> ProviderCapabilities;
      fn load(&self, source: &ConfigSource, text: &str, encoding: TextEncoding, limits: &Limits) -> ConfigResult<ConfigDocument>;
      fn apply_edits(&self, doc: &ConfigDocument, edits: &[ConfigEdit], policy: RewritePolicy, limits: &Limits) -> ConfigResult<EditOutcome>;
      fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String>;
  }
  ```
  `ConfigEdit::{Set, Delete, SetDocument}`；`ProviderCapabilities::{preserve_comments, preserve_formatting,
  preserve_order, structural_edits, canonical_rewrite}`。

### 2.3 Schema 系统

- 支持类型：`any`/`string`/`boolean`/`integer`/`float`/`number`/`array`/`object`/`enum`；`nullable`、
  `optional`（默认 true；`optional: false` 且无 default → 缺失报错）。
- 约束：`minimum`/`maximum`（也接受 `min`/`max`）、`min_length`/`max_length`（字符串/数组）、
  `pattern`（受限正则子集：字面量、`.`、`*`、`+`、`?`、字符类 `[a-z]`/`[^...]`、`\d`/`\w`/`\s`、转义、
  `^`/`$`；不支持分组/反向引用/环视）、`enum`、`default`、`description`、`deprecated`、`read_only`、
  `secret`、`restart_required`、`reload_strategy`、`default_source`（`schema`/`component`/`none`）。
- 对象：`properties`、`additional_properties`（`true` 默认=保留未知字段并产生 `unknown_field` 警告；
  `false`=错误；或嵌套 Schema）；数组：`items`。
- **不臆造组件/版本默认值**：`default_source` 明确区分；`ConfigSchema::to_value()` 供 describe 输出；
  未知字段不删除。
- 校验结果 `ValidationResult { ok, issues[{severity,code,path,message}], checked_paths, schema_validated }`；
  `schema_validated=false` 表示无 Schema（不能声称语义安全）。
- 内置 Schema（`builtins.rs`）：`atlas.node`、`atlas.node_settings`、`atlas.runtime`（只读）。
  `atlas.node` 覆盖当前 `config.yml` 全部已知键（含 `config_hub.*`、`file_interface.*`、`autonomy.*` 等）；
  `reload_strategy` 保守设为 `server_restart`。其它既有宽松键（`http_allowed_hosts` 等）也列出，避免误告警。
- 写入前 Schema 校验失败 → `CONFIG_VALIDATION_ERROR`（带 issues details；不回显 secret 值）、
  不写文件、不产生新 revision；`atlas.config.validation_failed` 事件（CLI 暂只显示错误）。
- `read_only` 字段：写该字段或回滚变更它 → `CONFIG_FIELD_READ_ONLY`。
- 自定义 Schema：`ConfigService::set_schema`（本地 Console/System；Phase 1）；`.atlas/config-hub/schemas/`
  与插件 manifest `config_schema` 属 Phase 2/3。

### 2.4 ConfigService API（Rust，同步）

```rust
pub fn open(workdir, audit: Arc<dyn ConfigAuditSink>) -> ConfigResult<ConfigService>; // 读 config.yml config_hub.*
pub fn open_with_options(workdir, options: ConfigHubOptions, audit) -> ConfigResult<ConfigService>;

// 查询
list(&self, ctx, category: Option<&str>) -> ConfigResult<Vec<ConfigEntry>>;
describe(&self, ctx, id: &str) -> ConfigResult<ConfigEntry>;
get(&self, ctx, id: &str, path: Option<&ConfigPath>) -> ConfigResult<ConfigGetResult>;
validate(&self, ctx, id, candidate: Option<&str>, patch: Option<&[(ConfigPath, ConfigValue)]>) -> ConfigResult<ValidationResult>;
diff(&self, ctx, id, from: Option<u64>, to: Option<u64>) -> ConfigResult<ConfigDiffResult>;
history(&self, ctx, id, limit: Option<usize>) -> ConfigResult<Vec<ConfigValue>>;

// 修改（单文件事务；返回 ConfigMutationResult）
set(&self, ctx, id, path, value, expected_revision: Option<u64>, dry_run: bool);
patch(&self, ctx, id, items: &[(ConfigPath, ConfigValue)], expected_revision, dry_run);
delete_field(&self, ctx, id, path, expected_revision, dry_run);
reset_field(&self, ctx, id, path, expected_revision, dry_run); // 有 Schema 默认值→写默认；否则删除
apply_document(&self, ctx, id, value, expected_revision, dry_run); // Canonical 重写（警告）

// 备份/回滚/刷新/注册
backup(&self, ctx, id) -> ConfigResult<BackupRecord>;
rollback(&self, ctx, id, target_revision: u64, expected_revision: Option<u64>, dry_run: bool);
refresh(&self, ctx) -> ConfigResult<Vec<ConfigEvent>>; // 采纳外部修改（不覆盖）
register(&self, ctx, request: RegisterRequest) -> ConfigResult<ConfigEntry>;
unregister(&self, ctx, id) -> ConfigResult<()>;
set_schema(&self, ctx, id, schema: Option<ConfigSchema>) -> ConfigResult<ConfigEntry>;
drain_events(&self) -> Vec<ConfigEvent>;

// Phase 2 新增
apply_text(&self, ctx, id, text: &str, expected_revision, dry_run); // 旧路径整文档文本（仍校验/原子写/历史/审计）
discover(&self, ctx, register: bool) -> ConfigResult<ConfigDiscoveryResult>;
watch_tick(&self, ctx) -> ConfigResult<Vec<ConfigEvent>>; // 主循环 watcher：发现新文件 + 刷新外部变更
reload(&self, ctx, id) -> ConfigResult<ConfigApplyResult>; // 离线/进程内 reload 语义
apply(&self, ctx, id, restart: bool) -> ConfigResult<ConfigApplyResult>;
mark_applied(&self, ctx, id, mode: ApplyMode) -> ConfigResult<ConfigApplyResult>; // Reload | Restart | Startup
update_runtime_snapshot(&self, server_running, server_pid, players_online) -> ConfigResult<bool>;
```

`ConfigContext { principal, request_id, trace_id }`；`ConfigContext::console()` 生成本地 CLI 标识。
响应示例（`ConfigMutationResult`）：`persisted`、`dry_run`、`revision_before`、`revision`、
`changed_paths`、`diff`（脱敏）、`warnings`、`persisted_state`（`persisted`/`dry_run`/`unchanged`）、
`applied`（写操作恒 false；应用状态由 `reload`/`apply`/`mark_applied` 管理）、`apply_state`（`pending_restart`/`pending_reload`/
`not_applied`）、`pending`、`reload_strategy`、`restart_required`、`backup`、`validation`。Phase 2 的 `ConfigApplyResult`
另含 `applied_revision`、`restart_requested`、`already_applied`、`message`（详见 §2.15）。

**修改管线**（`ConfigService::mutate`）：解析/权限（含 secret/保护 ID）→ 只读/可写性检查 →
获取锁文件 → 读取磁盘并校验 `expected_revision` 与内容 hash（外部修改拒绝覆盖）→ Provider 解析 →
最小编辑 → 重新解析 + Schema 校验 → Diff（脱敏）→ dry-run 返回 → 新 revision 快照 → 提交前 hash
复核 → 原子写（临时文件 + fsync + rename + Unix 目录 fsync；写前磁盘空间检查）→ 更新 revision/
状态/history/state → 裁剪保留 → 审计 → 事件。失败路径审计 `error`/`denied` 并按需发冲突/校验失败事件。

**明确的语义**：
- 写文件成功 ≠ 运行时生效：`set/patch/apply_document/apply_text/rollback` 只置 `persisted=true`，
  `applied=false`；`pending` 由变更字段的 Schema `reload_strategy` 决定；`applied_revision` 仅在
  `reload`/`apply`/`mark_applied`（真实重启/重载完成）或节点启动装载后推进（Phase 2 语义见 §2.15）。
- `dry-run` 不备份/不写/不改 revision；审计 `result=dry_run`（`config_hub.audit_dry_run=false` 可关闭）。
- `expected_revision` 可选；提供则强校验；未提供仍以缓存 hash 检测外部修改。外部变更未被采纳时写请求
  返回 `CONFIG_EXTERNAL_MODIFICATION`；`refresh` 采纳后 revision+1 并记录外部变更。
- 无变化：不写文件、不产生 revision（`persisted_state=unchanged`）。
- 只支持单文件原子；**不提供跨文件 ACID 事务**（多文件变更计划/日志/逆序回滚在 Phase 5）。

### 2.5 Revision、历史、备份、回滚

- 初始有效 revision=1，初始 `applied_revision=1`（当前磁盘内容视为节点基线）；每次成功修改/回滚/外部有效变更 +1；revision 与内容 SHA-256 绑定。
- 状态目录 `<workdir>/.atlas/config-hub/`（节点账户可写；不参与配置发现/插件扫描）：
  ```text
  state.json                               # 每配置 revision/content_hash/applied_revision/pending
  backups/<config-id>/rev-<n>.<ext>        # revision 快照（回滚/diff 源；按 backup_keep 保留）
  manual-backups/<config-id>/<id>.<ext>    # config backup 显式备份（按 backup_keep 保留）
  history/<config-id>/rev-<n>.json         # 每次变更记录（脱敏 diff；按 history_keep 保留）
  locks/<config-id>.lock                   # 跨进程写锁（30s 陈旧锁清理；等待超时 2s 可配）
  ```
- 历史记录字段：`config_id, revision_before, revision_after, revision, actor, principal, source,
  changed_paths, diff{added,removed,changed}, timestamp, result, request_id, trace_id, rollback_of?`。
- **脱敏**：Schema `secret` 字段在 diff/history/审计/事件中一律 `"[REDACTED]"`（`secret.read` 权限仅
  影响 `get` 是否返回原值；历史/事件/审计永不写明文）。快照/手动备份是原始文件副本（含 secret 原文，
  仅节点账户可读；不通过 API 返回内容）。
- 回滚：读取目标 revision 快照 → 重新解析 + 当前 Schema 校验 → 防外部修改/期望 revision → 只读字段
  检查 → 原子写 → 生成新 revision（内容为目标快照；`history.rollback_of=目标 revision`）；快照缺失或
  校验失败 → `CONFIG_ROLLBACK_FAILED`；不破坏当前文件。
- 重开服务/CLI 重新进程：从 `state.json` 读取 revision；若磁盘 hash 与 state 不一致则按外部修改处理
  （有效文件 revision+1、与上一快照 diff 计算 `changed_paths`/pending；仅注释变化不置 pending；解析失败则不推进有效 revision，状态 `ParseError`）。
- Phase 2：`refresh`/`watch_tick` 外部删除 → 状态 `NotFound`、不可写、事件 `valid=false`（不推进 revision）；重建后恢复；外部内容恢复为最后有效快照 → 清除 `ParseError` 不推进 revision。
- `history` 的 `actor/principal`：CLI/Console=`cli`/`atlas:owner`（`config` CLI）或 `console`/`atlas:owner`（旧路径桥）；插件=`plugin:<id>`/`atlas:plugin:<id>`；远程=`module`/`atlas:module[/asserted]`；外部=`external`/`watcher`；旧路径桥按原来源记录（`system`、`console`、`plugin:<id>`、`module`）。

### 2.6 权限（Phase 1/2 已实现判定；插件/远程接线在 Phase 3/4）

- `ConfigPrincipal`：`Console`（本地 CLI/控制台 owner，全部操作）、`Plugin { id, permissions, grants }`、
  `Remote { module_session, asserted, scopes }`、`System`（内部）。
- 权限常量与模型见 `permissions.rs` / Phase 0 §3.11：
  - 旧 `config.read`/`config.write`：**仅** `plugin.<自身 id>.config`（不自动获得其它配置权限）。
  - 新增：`config.registry.read`、`config.minecraft.read/write`、`config.server_properties.read/write`、
    `config.permissions.read/write`、`config.mod.read/write`、`config.plugin.read/write`、
    `config.atlas.read/write`、`config.secret.read/write`、`config.reload`、`config.apply`、
    `config.rollback`、`config.history.read`、`config.watch`。
  - `ConfigGrant { config_id, read: [路径模式], write: [路径模式] }`（`*`、`?` 通配；`*` 覆盖全部路径）；
    附加授权；保护 ID 不可被 grants 覆盖；secret 字段仍需 `config.secret.*`。
  - 保护 ID：`atlas.permission`（需 `config.permissions.*`）、`atlas.node`/`atlas.node_settings`（需
    `config.atlas.*`）、`atlas.runtime`（只读）。普通 `config.write`/`config.minecraft.write` 不能写
    `permission.yml`、`config.yml` 或 secret 字段。`describe/list` 元数据需 `config.registry.read`（保护 ID 亦同）；读内容需类别专用权限。
  - 配置发现：插件需 `config.registry.read`；远程需启用且 scope 含 `config.registry.read`（`authorize_discovery`）；发现不授予写权限。
  - 无 Schema 的配置：默认只读（`CONFIG_UNVERIFIED_WRITE`）；`config_hub.unvalidated_write=true` 时
    允许已有字段的基础 set/delete/patch，仍不支持整文档替换（`CONFIG_UNVERIFIED_WRITE`）。
  - 远程（`RemoteConfigPolicy`，`config_hub.remote.*`）：默认 `enabled=false`（全部拒绝）；启用后默认
    只读非保护/非 secret；写需 `allow_write`；secret 需 `allow_secret`；保护 ID 需 `allow_protected`；
    `allowed_categories`/`allowed_ids` 可进一步限制；请求 `scope`（权限名列表）只能收紧不能放宽；
    `asserted` principal 仅审计/展示。
- **当前接入边界（Phase 2）**：WASM 插件 manifest 的权限清单仍为旧 18 项；新权限常量（含 `config.watch`）已实现但尚未加入
  `KNOWN_PERMISSIONS`（Phase 3）；插件/远程调用路径尚未接入（Phase 3/4）。CLI 以 `Console` 运行；旧写路径（`!!atlas permission`、`permission_set`、`perm.apply`、`reload config`）以 `System` 身份经 Hub 写入并保留原 actor/principal 审计（权限语义仍由旧路径检查）。

### 2.7 审计

- `ConfigService` 通过 `ConfigAuditSink` 记录：`ConfigAuditRecord { source, actor, principal, action,
  target, result, event_id, trace_id }`；CLI 实现为 `AuditLog::record_traced`（哈希链/轮转/导出不变）。
- action：`config.set`/`config.patch`/`config.delete`/`config.apply`/`config.reset`/`config.rollback`/
  `config.backup`/`config.reload`/`config.discover`/`config.register`/`config.unregister`/`config.set_schema`/
  `config.external_changed`/`config.get`（拒绝）/`config.secret_read`（显式读 secret 成功）；`result=ok|error|denied|dry_run`。
  Phase 2 旧路径整文档写（`!!atlas permission`/`permission_set`/`perm.apply`）审计为 `config.apply`，actor/principal/source 为原来源（`console`/`plugin:<id>`/`module`/`system`）。
- target：`<config_id>` 或 `<config_id>#<path>`（回滚 `#@revN`，备份 `#manual-...`）。
- 不记录 secret 值；错误信息不回显 secret 值；Properties 扁平键（如 `rcon.password`）同样脱敏（diff/history/事件）。
- 失败审计：权限/只读/未校验 = `denied`；校验/冲突/写入失败 = `error`；dry-run 可配。
- `run`/`cmd` 的 Hub 审计经 `QueueAuditSink` 缓冲、单一 `AuditLog` 写者按序刷入（启动/主循环/命令末尾），保持哈希链可校验。

### 2.8 事件（Phase 1 队列 + Phase 2 接入 EventBus）

- 结构：`ConfigEvent`（`events.rs`），`atlas.config.{registered,discovered,changed,external_changed,
  reload_requested,reloaded,validation_failed,conflict,backup_created,rollback}`；`to_value()/to_json()`
  为脱敏 JSON（`config_id, revision, revision_before, changed_paths, source, timestamp, request_id,
  trace_id, persisted, applied, pending, valid, error`, extra）。
- 已发出：`changed`（修改/回滚/外部）、`external_changed`（重开/refresh/watcher；含 `valid`/`error`）、`conflict`、
  `validation_failed`、`backup_created`、`registered`、`discovered`（新发现文件）、`reload_requested`、`reloaded`、`rollback`。事件由 `drain_events()` 取出。
- **Phase 2 总线接入**：`events::CONFIG_EVENTS` 10 个名称加入 `events::ATLAS_EVENTS`（12 项）；`run` 主循环把 watcher 事件（`external_changed`/`discovered`）以 `EventPayload::Text(JSON)` 派发到 `EventBus`，CLI 打印 `[event] atlas.config.* | {...}`；插件转发经 `attach_to_bus`（`config.watch` 过滤：`host::dispatch_event` 对 `atlas.config.*` 要求插件 manifest 含 `config.watch`；Phase 2 manifest 尚不接受该权限，故插件实际不会收到配置事件；Phase 3 开放声明与订阅）。`config` CLI 单次进程的事件（changed/rolled/reloaded 等）仍仅在服务内队列/外部提示，不接总线（无长驻总线）。
- `source`：`cli`/`plugin:<id>`/`remote:<principal>`/`watcher`。

### 2.9 配置项（`config.yml` → `config_hub.*`）

`init` 默认配置已包含（旧配置缺失时按默认值；`schema_version` 仍为 1，无强制迁移）：

| 键 | 默认 | 说明 |
|-|-|-|
| `config_hub.max_file_bytes` | `2097152` | 单文件大小上限（2 MiB；1024–16 MiB） |
| `config_hub.max_depth` | `32` | 解析/值嵌套深度上限（1–128） |
| `config_hub.history_keep` | `200` | 每配置历史记录保留条数 |
| `config_hub.backup_keep` | `20` | 每配置 revision 快照 / 手动备份保留数 |
| `config_hub.require_backup` | `true` | 新 revision 快照失败时是否阻止提交（false → 警告并继续） |
| `config_hub.unvalidated_write` | `false` | 是否允许无 Schema 配置的基础写入（默认只读） |
| `config_hub.max_lock_wait_ms` | `2000` | 跨进程锁等待超时（毫秒） |
| `config_hub.audit_dry_run` | `true` | dry-run 是否写审计（result=dry_run） |
| `config_hub.remote.enabled` | `false` | 远程配置接口开关（Phase 4 生效；Phase 1/2 仅策略判定与测试） |
| `config_hub.remote.allow_write` / `allow_secret` / `allow_protected` | `false` | 远程写 / secret / 保护 ID 显式开关 |
| `config_hub.remote.allowed_categories` / `allowed_ids` | `[]` | 远程可访问类别/ID 白名单（空=不额外限制） |
| `config_hub.discovery.extra_roots` | `[]` | 额外发现根（相对 `workdir`；必须在 workdir 内；越界/绝对在外 → warning 跳过） |
| `config_hub.discovery.max_files` | `300` | 发现总配置数上限（已知文件计入；超出截断 + warning） |
| `config_hub.discovery.max_depth` | `6` | 泛发现目录深度上限 |
| `config_hub.watch.enabled` | `true` | `run` 主循环 watcher 开关（无独立线程） |
| `config_hub.watch.interval_seconds` | `2` | watcher 轮询间隔（0=禁用；运行中修改需重启节点生效） |
| `config_hub.reload.auto_restart` / `auto_reload` | `false` | 预留（Phase 2 不自动重启/重载；仅显式 `apply`/`!!atlas server restart`/远程/插件触发） |

### 2.10 CLI

```powershell
atlas-cli config discover [--register] [--output json]
atlas-cli config list [--category CATEGORY] [--output json]
atlas-cli config describe <config_id> [--output json]
atlas-cli config get <config_id> [--path PATH] [--output json]
atlas-cli config set <config_id> <path> <value> [--json-value|--raw] [--dry-run] [--expected-revision N] [--output json]
atlas-cli config patch <config_id> --file patch.json [--dry-run] [--expected-revision N] [--output json]
atlas-cli config validate <config_id> [--file candidate] [--output json]
atlas-cli config diff <config_id> [--from N] [--to N] [--output json]
atlas-cli config history <config_id> [--limit N] [--output json]
atlas-cli config backup <config_id> [--output json]
atlas-cli config rollback <config_id> --revision N [--dry-run] [--expected-revision N] [--output json]
atlas-cli config reload <config_id> [--output json]
atlas-cli config apply <config_id> [--restart] [--output json]
```

- 值解析：默认先按 JSON 解析（数字/布尔/null/数组/对象/带引号字符串），失败则按字符串；`--raw`
  强制字符串；`--json-value` 要求合法 JSON。Properties 键为字面键（`--path` 即键名）。
- `--output json`：成功 `{"ok":true,"result":...}`；域错误/权限/冲突 `{"ok":false,"error":{code,message,
  config_id?,path?,revision?,expected_revision?,details?,retryable?}}`；`validate` 返回 `{"ok":<合法?>,
  "result":{...}}`。外部变更提示在 JSON 模式下写 stderr，避免污染 stdout JSON。
- 退出码：0 成功（dry-run 成功、validate 合法）；1 域错误/校验失败/权限/冲突/IO/用法错误（除参数解析
  失败返回 2）；`--help` 0；缺少子命令 2。
- `config diff` 默认比较当前 revision 与上一 revision；`--from/--to` 可指定快照 revision；快照被保留
  策略清理时返回 `CONFIG_NOT_FOUND`（提示快照不存在）。
- CLI 只调用 `ConfigService`；不直接写配置文件；审计接入 `logs/audit.log`（`audit verify` 通过）。
- 可操作对象（Phase 2）：内置 `atlas.node`/`atlas.node_settings`/`atlas.permission`/`atlas.runtime`（只读）、自动发现的已知 Minecraft 配置（`server.properties`/ops/whitelist/banned/bukkit/spigot/paper）与泛发现配置（默认只读/未校验）。
- `discover`：默认重新扫描并展示（候选已随服务打开自动注册；`--register` 对尚未注册候选补登记，幂等；`--no-register` 仅展示）；`reload`/`apply` 离线语义见 §2.15。

### 2.11 错误码

完整列表见 `error.rs`；需求 §19 全部包含：`CONFIG_NOT_FOUND`、`CONFIG_NOT_REGISTERED`、
`CONFIG_FORMAT_UNSUPPORTED`、`CONFIG_PARSE_ERROR`、`CONFIG_SCHEMA_ERROR`、`CONFIG_VALIDATION_ERROR`、
`CONFIG_PERMISSION_DENIED`、`CONFIG_PATH_FORBIDDEN`、`CONFIG_SECRET_REDACTED`、
`CONFIG_REVISION_CONFLICT`、`CONFIG_EXTERNAL_MODIFICATION`、`CONFIG_CONCURRENT_MODIFICATION`、
`CONFIG_WRITE_FAILED`、`CONFIG_BACKUP_FAILED`、`CONFIG_ROLLBACK_FAILED`、`CONFIG_RELOAD_UNSUPPORTED`、
`CONFIG_RESTART_REQUIRED`、`CONFIG_PROVIDER_ERROR`、`CONFIG_TIMEOUT`、`CONFIG_CANCELLED`、
`CONFIG_INTERNAL_ERROR`。

已明确新增扩展码：`CONFIG_INVALID_ARGUMENT`、`CONFIG_VALUE_TOO_LARGE`、`CONFIG_UNSUPPORTED_EDIT`、
`CONFIG_FIELD_READ_ONLY`、`CONFIG_ID_CONFLICT`、`CONFIG_IDEMPOTENCY_CONFLICT`（Phase 4 使用）、
`CONFIG_TARGET_MISMATCH`（Phase 4 使用）、`CONFIG_UNVERIFIED_WRITE`、`CONFIG_RATE_LIMITED`
（Phase 4 可能复用 `NP.limit.*`）。Phase 2 实际使用新增：`CONFIG_RESTART_REQUIRED`（`reload` 遇到待重启）、
`CONFIG_RELOAD_UNSUPPORTED`（离线 CLI 遇到待热重载/插件重载）、`CONFIG_UNVERIFIED_WRITE`、`CONFIG_NOT_FOUND`（外部删除/路径缺失）。当前未使用：`CONFIG_SECRET_REDACTED`（显式读 secret 无权限按
`CONFIG_PERMISSION_DENIED` 拒绝）、`CONFIG_TIMEOUT`/`CONFIG_CANCELLED`（Phase 3/4 异步/远程接线）。
错误结构：`{code, message, config_id?, path?, revision?, expected_revision?, details?, retryable}`。

---

### 2.12 Discovery（Phase 2，`discovery.rs`）

- 入口：`discover(workdir, &DiscoveryOptions) -> ConfigResult<DiscoveryReport>`；只读（stat + 少量小文件读取）、确定性、不执行命令、不跟随符号链接、不写文件、**不授予写权限**。
- 根：
  - **server root**：`config.yml` 的 `working_directory`（相对 `workdir`，默认 `server`）；绝对路径仅当位于 workdir 内且存在；否则 warning 并回退 `server`；相对根不存在时不告警、不回退；解析结果等于 workdir 时视作 legacy 根。
  - **legacy root**：`workdir` 本身（仅已知顶层文件 + `config/`、`plugins/`、`mods/`；不递归整个 workdir）。
  - **extra roots**：`config_hub.discovery.extra_roots`（相对 workdir；越界/绝对在外/不存在/符号链接/排除目录 → warning 跳过）内递归发现，ID=`discovered.<slug>`、category=Discovered、未校验。
  - 去重：同一 canonical path 只登记一次，优先级 server > legacy > extra；同名已知文件在两处都有时取 server 并 warning。
- 已知文件（仅主根）：`server.properties`→`minecraft.server.properties`（Properties）、`ops.json`→`minecraft.ops`、`whitelist.json`、`banned-players.json`、`banned-ips.json`（JSON）、`bukkit.yml`→`minecraft.bukkit`、`spigot.yml`→`minecraft.spigot`、`config/paper-global.yml`→`minecraft.paper.global`、`config/paper-world-defaults.yml`→`minecraft.paper.world_defaults`（YAML）；`known=true`、`schema_id=Some(id)`、默认可写（受 Schema/权限/secret 约束）。
- 泛发现（主根）：`config/**/*.{yml,yaml,json,toml}`→`minecraft.config.<slug>`（Minecraft）；`plugins/<plugin>/**`→`minecraft.plugins.<plugin>.<slug>`（Plugin）；`mods/**`→`minecraft.mods.<slug>`（Mod）；extra 根→`discovered.<slug>`（Discovered）。`schema_id=None`、known=false、`Unvalidated`、默认只读；`config_hub.unvalidated_write=true` 时允许基础修改（整文档替换仍拒绝）。
- ID：小写化/非法字符折叠 `_`/数字开头加 `n_`/单段截断；冲突（同基础 ID 或多文件）**所有冲突项**追加 `--<FNV-1a 64 低 6 位>`（seed=`relative_path`，与遍历顺序无关）；排序：已知文件固定顺序在前，泛发现按 `(category, relative_path, id)`。
- 排除：隐藏文件/目录，`logs`、`cache`、`.atlas`、`libraries`、`versions`、`crash-reports`、`world*`、`backup*`；`plugins`/`mods` 下的 `data`；`usercache.json`、`version_history.json`、`*.tmp/.lock/.log/.jar/.zip/.class/.wasm/.bak/.key/.pem`、`.env*`、`id_rsa*`；符号链接文件/目录/根跳过；文件 canonical 路径必须位于 workdir；`max_file_bytes`、`max_depth`、`max_files` 上限（超限 warning 跳过/截断）。
- 组件检测（顺序即优先级 Paper > Spigot > Bukkit > NeoForge > Forge > Fabric > Vanilla；`unknown` 不放入）：Paper（`config/paper-global.yml`/`paper-world-defaults.yml` High；根 `paper*.jar`/versions 标记 Medium）；Spigot（`spigot.yml` High 无 Paper / Medium 有 Paper）；Bukkit（`bukkit.yml`/jar Medium）；NeoForge（`libraries/net/neoforged`、`neoforge*.jar`、run 脚本标记 High；`config/neoforge-*.toml` Medium）；Forge（类似）；Fabric（launcher/libraries High、`fabric.mod.json`/`mods/*.jar` 且无 Forge 标记 Medium）；Vanilla（仅无其它组件时；`server.jar`/`minecraft_server*.jar` Medium；仅 server.properties/version 文件 Low）。版本：读 `<root>/version_history.json` 的 `currentVersion`（≤64 KiB 安全 JSON），回退 `version.json` 的 `id`/`name`；不读日志。
- 自动注册：`ConfigService::open`（CLI/`run`/`cmd`）扫描并注册已知 + 泛发现；`run` watcher 每轮把新文件注册并发出 `discovered`；`discover(register=true)` 对未注册候选补登记。`state.json` 保存发现条目 revision/hash；watcher 对外部删除置 `NotFound`、重建后恢复。
- 权限：`authorize_discovery`（Console/System 全量；插件需 `config.registry.read`；远程需启用且 scope 含 `config.registry.read`）。
- 已知限制：绝对/越界 server root、extra roots 不在 Phase 2 支持（warning 跳过/回退）；`workdir/config/**` 与旧插件私有配置目录（`config/<plugin>/config.yml`）重叠时 Phase 2 按泛发现登记为 `minecraft.config.*`（未校验），Phase 3 插件注册 `plugin.<id>.config` 将去重/优先（见 §6）。

### 2.13 内置 Minecraft / 权限 Schema（Phase 2，`minecraft.rs`）

- 10 个内置 Schema：`minecraft.server.properties`、`minecraft.ops`、`minecraft.whitelist`、`minecraft.banned_players`、`minecraft.banned_ips`、`minecraft.bukkit`、`minecraft.spigot`、`minecraft.paper.global`、`minecraft.paper.world_defaults`、`atlas.permission`；`builtins::builtin_schema` 对 Atlas 自身与上述 ID 统一解析。
- 保守约束：不设版本默认值；`additional_properties: true`（未知字段保留并 warning；bukkit/spigot/paper 已知顶层段用宽松 object/any 以免嵌套噪声）；无 `read_only`/`deprecated` 默认。
- `server.properties`：Properties 扁平键、全部字符串值；`difficulty`/`gamemode`/布尔字符串等 enum；数字字符串 pattern（`max-tick-time`/`network-compression-threshold` 等允许 `-1` 负值）；`rcon.password` 与 `management-server-tls-keystore-password` 标 `secret: true`（Properties 路径按字面量匹配）；根 `reload_strategy: server_restart`。
- `ops.json`：数组 of `{uuid,name,level 0..4,bypassesPlayerLimit}`；`whitelist.json`/`banned-*.json` 宽对象数组；`reload_strategy: none`（不假设生效）。
- `bukkit.yml`/`spigot.yml`/`config/paper-global.yml`/`config/paper-world-defaults.yml`：对象、宽松已知段、未知键 warning；`reload_strategy: server_restart`（保守）。
- `atlas.permission`：`default_level` enum 接受名称 `owner/admin/helper/user/guest` 与 PermissionFile 兼容数字别名 `0..4`（字符串或整数；写回规范化为名称）；`owner/admin/helper/user/guest` 为字符串数组；未知顶层键允许（`PermissionFile.extra` 保留）；`reload_strategy: none`（写文件≠生效；由调用方 reload/apply）；`default_level` 仅接受名称枚举（数字别名 `0..4` 会被拒绝）。
- `schema_id_for_relative_path`：供发现/接线映射已知相对路径 → 内置 ID；`plugins/**` 下同名文件不映射。

### 2.14 Watcher（Phase 2，主循环轮询）

- 无独立线程：`run` 主循环按 `config_hub.watch.interval_seconds`（默认 2s；0 或 `watch.enabled=false` 禁用）调用 `ConfigService::watch_tick`；CLI 单次命令在打开服务时做 fresh 检查（外部修改在 open 时采纳）。
- 检测：先看 `state.json` 的 revision/hash；hash 相同（touch/重写同内容/纯注释恢复）→ 忽略；hash 不同 → 解析/校验：
  - 有效：与上一 revision 快照 diff → `changed_paths`、pending（仅按实际字段变更；纯注释变更 `changed_paths=[]` 且不置 pending）、revision+1、快照/历史（`source=external`、`result=external_changed`）、`external_changed` 事件（`valid:true`）、审计 ok。
  - 解析/Schema 失败：保留磁盘内容与最后有效 revision；状态 `ParseError` + `last_error`（不可写）；`external_changed` 事件 `valid:false` + error、审计 error；不覆盖文件。
  - 外部内容恢复为最后有效 revision 原文：清除 `ParseError`（不推进 revision）；随后有效变更正常 revision+1。
  - 外部删除：状态 `NotFound`、不可写、`valid:false` 事件；重建后 revision+1 恢复。**删除不自动注销条目**（历史/快照保留）。
  - 新文件：每轮发现并注册，发出 `discovered` 事件。
- 自写抑制：Hub 写成功后立即更新 content_hash/revision；watcher 下一次 hash 相等 → 忽略；不使用“忽略 N 秒”。
- 事件派发：`run` 把 `watch_tick` 返回事件转为 `Event` 派发到 `EventBus`（CLI 打印 `[event] atlas.config.* | JSON`；插件需 `config.watch`，Phase 3 开放）；`config` CLI 的外部变更提示走 stderr（JSON 模式）。
- 运行中修改 `config_hub.watch.*` 需重启 `run` 生效（服务选项在打开时读取）；`reload.auto_restart/auto_reload` 预留（Phase 2 不自动重启/重载）。

### 2.15 Reload / Apply 语义（Phase 2）

- 策略来源：Schema 字段/祖先 `reload_strategy`（取最严格）；`atlas.node` 的 server 键=`ServerRestart`、`config_hub.*`/未声明键=`none`；`atlas.permission`=`None`；`ops/whitelist/banned`=`None`；`server.properties`/`bukkit`/`spigot`/`paper`=`ServerRestart`；泛发现无 Schema=`None`。
- 状态：
  - `persisted`：文件已原子写入（revision 更新）；`applied=false`。
  - `pending`：`PendingRestart { since_revision }` / `PendingReload { since_revision }`；由实际变更字段计算并合并（已有 restart 不被 reload 覆盖）。
  - `applied_revision`：初始=1；仅 `mark_applied`（Reload/Restart/Startup）推进；`None` 策略不推进（file-only）。
- `ConfigService::reload(ctx, id)`（离线 CLI / 进程内请求）：
  - 无 pending 且 `applied_revision==revision` → 成功，`applied=true`、`already_applied=true`、`apply_state=applied`；
  - 无 pending 且未 applied（file-only）→ 成功，`applied=false`、`apply_state=file_only`（不假装生效）；
  - pending=restart → `CONFIG_RESTART_REQUIRED`（提示 `apply --restart` / `!!atlas server restart`）；
  - pending=reload → `CONFIG_RELOAD_UNSUPPORTED`（离线 CLI 不执行组件/插件重载；Phase 3/4 在运行节点内执行后调用 `mark_applied(Reload)`）。
- `ConfigService::apply(ctx, id, restart)`：
  - `restart=true` 且有待应用变更 → **仅请求重启**：保留/置 `PendingRestart`、`restart_requested=true`、`pending=restart`、`apply_state=pending_restart`、`applied=false`、事件 `reload_requested`、审计 ok；**离线 CLI 不执行重启**；运行中的节点由主循环/远程/插件执行重启后调用 `mark_applied(Restart)`；无 pending 且已 applied → 成功 already；无 pending 且 file-only → file_only。
  - `restart=false` → 同 `reload`（`config.apply` 权限）。
- `mark_applied(ctx, id, mode)`（进程内真实执行后调用；Console/System 或 `config.apply`/`config.reload` 权限）：
  - `Reload`：pending=restart → `CONFIG_RESTART_REQUIRED`；pending=reload → 清除并 `applied_revision=revision`；无 pending → 已应用或 file-only。
  - `Restart`：清除任意 pending 并 `applied_revision=revision`。
  - `Startup`：节点启动装载 `config.yml` 后强制 `applied_revision=revision`、清 pending（不含服务端运行状态；服务端随后启动时读取该配置）。
- 旧命令集成：`!!atlas reload config` 经桥刷新 `NodeRuntime.config`（补齐默认键）；无 pending 时 `Startup` 标记 applied、pending=restart 时保留 pending；`!!atlas permission` → 运行时权限立即更新，`atlas.permission` 为 `None` 策略（不推进 applied_revision）；`perm.apply@v1` 写入后“待加载生效”，仍由 `reload permission`/重启加载。
- `atlas.runtime`：`update_runtime_snapshot(server_running, server_pid, players_online)` 由 `run` 主循环每轮刷新（变化才 revision+1）；`config get atlas.runtime` 在独立 CLI 进程看到的是该进程的静态基线（`server_running=false`、`runtime_backed=false`）；运行中节点内的插件/远程（Phase 3/4）看到实时值。
- 不自动重启/重载（默认）；`reload.auto_*` 预留；重启/重载后生效确认在 Phase 5 组件适配器范围。

### 2.16 旧配置写路径收口（Phase 2）

- `atlas-core::hub::ConfigHubBridge`（核心不依赖 `atlas-config`）：`prepare_node_config`/`write_node_config`/`write_permission`/`read_permission`/`mark_node_config_reloaded`/`mark_startup_applied`/`node_config_revision`；`atlas-cli::hub_bridge::AtlasConfigBridge` 用 `ConfigService` 实现；`run`/`cmd` 用 `NodeRuntime::load_with_config_backend`，核心单测/嵌入方直接 `NodeRuntime::load` 仍走旧路径（对照/兼容）。
- `atlas.node`（`config.yml`）：
  - 启动/`reload config`：`prepare_node_config` 读取当前值，按 `fill_config_defaults` 语义收集缺失键（旧配置缺 `working_directory` 不补 `server`），一次 `patch` 经 Hub 补齐（保留注释/未知键/已有值；原子写/历史/审计）；启动装载后 `Startup` 标记 applied。
  - `atlas-cli config` 与 `run`/`cmd` 都经 Hub 写；运行中的 `run` 通过 watcher 采纳 CLI/外部修改（`external_changed`、pending）。
- `atlas.permission`（`permission.yml`）：
  - 注册为受保护内置配置（`config.permissions.read/write`）；Schema 校验。
  - 旧路径（`!!atlas permission set/remove/setdefault`、插件 `permission_set`、`perm.apply@v1`）：仍由 `PermissionFile` 做内存变更并渲染 `to_yaml()`，经 `apply_text` 整文档写入（保留 MCDR 格式、`extra` 未识别顶层键、派生文件头部 `PermissionMeta`；**非语义注释不保留（与旧行为一致）**）；写后 `PermissionHistory`/审计/快照/原子写由 Hub 完成；`perm.apply` 待补写/最新覆盖/撤销优先语义不变（`PendingPermissions::retry_with` 走 Hub）。
  - 通过 `atlas-cli config set/patch atlas.permission` 的编辑走 YAML 最小编辑（保留注释/未知键）。
  - 旧路径权限语义不变（`permission.write`、gate、控制台 owner 等）；普通 `config.write`/`config.minecraft.write` 不能写 `permission.yml`。
  - 注意：`permission.yml` 的 `default_level` 接受名称与 PermissionFile 兼容数字别名（`0..4`，字符串或整数）；旧路径写回时由 `PermissionFile` 规范化为名称。
- 插件私有配置（`config/<id>/config.yml`、旧 9 个配置 API/默认值合并）：**Phase 2 仍为旧实现**（注释不保留、无 Hub 历史/审计）；Phase 3 委托 `ConfigService`（`plugin.<id>.config`）。Phase 2 的 `permission_set` 已走 Hub；`config` 发现可能把 `workdir/config/**` 登记为 `minecraft.config.*`（未校验），Phase 3 处理与 `plugin.<id>.config` 的重叠/去重。
- 迁移/升级：`migrate_node_files` 仍在启动前执行（备份+原子替换，旧实现）；升级备份默认不含 `.atlas/config-hub/`（D15 不变）；升级回滚后文件变化由 Hub 外部变更/watcher 采纳（不覆盖）。
- `fill_config_defaults` 旧函数保留（核心兼容）；CLI `run`/`cmd` 不再调用旧 `fs::write` 写回（除非未注入桥的嵌入方）。

### 2.17 CLI 扩展（Phase 2）

- 新增：`config discover`、`config reload`、`config apply [--restart]`；原 `list/describe/get/set/patch/validate/diff/history/backup/rollback` 对 Minecraft/权限配置工作。
- 输出：`--output json` 信封不变；`reload/apply` 的 `result` 为 `ConfigApplyResult`（`config_id/operation/revision/applied_revision/applied/pending/apply_state/restart_required/restart_requested/already_applied/reload_strategy/message`）。
- 退出码：0 成功（含 `apply --restart` 离线请求重启、file-only reload）；1 域错误（`CONFIG_RESTART_REQUIRED`、`CONFIG_RELOAD_UNSUPPORTED`、`CONFIG_VALIDATION_ERROR`、`CONFIG_UNVERIFIED_WRITE`、权限/冲突/未找到等）；参数解析错误 2。
- `discover`：人类输出 `component/detected/configs(registered)` + `newly_registered` + warnings（stderr）；JSON 为 `{configs,components,warnings,scanned_roots,newly_registered,already_registered}`。
- 示例（真实工作流）：
  ```powershell
  atlas-cli config discover --dir D:\mc-atlas
  atlas-cli config get minecraft.server.properties --path motd --dir D:\mc-atlas
  atlas-cli config set minecraft.server.properties difficulty hard --expected-revision 1 --dir D:\mc-atlas
  atlas-cli config reload minecraft.server.properties --dir D:\mc-atlas   # 待重启 → CONFIG_RESTART_REQUIRED
  atlas-cli config apply minecraft.server.properties --restart --dir D:\mc-atlas  # 离线仅请求重启
  atlas-cli config set minecraft.ops "[0].level" 3 --dir D:\mc-atlas
  atlas-cli config reload minecraft.ops --dir D:\mc-atlas                 # 无 reload 策略 → file_only
  atlas-cli config validate minecraft.server.properties --dir D:\mc-atlas
  atlas-cli config patch minecraft.config.custom --file patch.json --dir D:\mc-atlas  # 默认只读/未校验 → 需 unvalidated_write
  ```
- 旧命令不变：`!!atlas reload config|permission`、`!!atlas permission ...`、`!!atlas server restart`；不新增游戏内配置命令。

### 2.18 事件与审计（Phase 2 补充）

- `EventBus`：`events::CONFIG_EVENTS`（10）加入 `events::ATLAS_EVENTS`（12）；`run` 注册打印监听器（`[event] atlas.config.* | JSON`）；`watch_tick` 的 `discovered`/`external_changed` 事件派发；`changed`/`reloaded`/`rollback` 等由写路径进入服务队列（`config` CLI 在外部队列；`run` 中旧路径写入不额外派发总线事件，watcher 会把 CLI/外部修改按 `external_changed` 采纳；同一进程内的 Hub 写（若经服务）会更新 hash 而被 watcher 忽略）。
- 插件投递过滤：`host::dispatch_event` 对 `atlas.config.*` 要求 manifest 权限含 `config.watch`（Phase 2 manifest 尚不接受该权限 → 无插件收到；Phase 3 开放）。
- 审计新增：`config.reload`/`config.discover`/`config.external_changed`（错误/恢复）、旧路径 `config.apply`（actor 覆盖）；`QueueAuditSink` 单写者；`audit verify` 兼容（新动作只是字符串）。
- 历史新增：`external_changed`、`rollback_of`、`actor/principal` 映射；旧路径整文档写 `result=apply`。

### 2.19 Phase 2 兼容性与行为变化

1. `atlas-cli run`/`cmd` 首次启动会：创建 `.atlas/config-hub/`；经 Hub 补齐 `config.yml` 缺失默认键（含 `config_hub.discovery/watch/reload`）——**保留注释/未知键/已有值**（旧实现会整文件 `to_yaml()` 重写丢注释）；在 `audit.log`/历史新增记录（`config.patch`/`config.apply`）。
2. 发现自动注册：`run`/`cmd`/`config` 打开时扫描 Minecraft/Atlas 配置；发现的已知文件可写（按权限/Schema），泛发现默认只读；`workdir/config/**` 可能被登记为 `minecraft.config.*`（与插件私有配置重叠，Phase 3 处理）。
3. `permission.yml` 旧路径写入仍渲染 MCDR 格式（非语义注释丢弃，与旧一致；`extra`/`PermissionMeta` 保留）；`atlas.permission` 的 `default_level` 接受名称与数字别名（`0..4`）；插件私有配置 9 API 仍未收口（Phase 3）。
4. `atlas.node` 的 `config_hub.*` 为 `none` 策略（写文件→不置 pending；运行中的 `run` watcher 选项需重启生效）；server 键仍 `server_restart`；`server.properties`/bukkit/spigot/paper 保守 `server_restart`；ops/whitelist/banned/permission `none`。
5. 旧命令输出保持：`!!atlas permission ...`/`!!atlas reload config|permission` 消息文本不变（新增审计/历史副作用）；`!!atlas permission` 后 `applied_revision` 不推进（file-only 语义）。
6. 插件 `config.read/write` 行为不变（仍只覆盖本插件配置；Phase 3 才委托 Hub）；插件 `permission_set` 写入经 Hub（历史/审计 actor=`plugin:<id>`），文件格式/消息不变。
7. 事件：`atlas.config.*` 进入 `ATLAS_EVENTS`（数量 2→12）；旧插件转发不受影响；配置事件对插件按 `config.watch` 过滤（当前无插件可声明 → 不投递）。
8. 迁移/升级/备份行为不变；`.atlas/config-hub/` 被现有发现/升级备份排除（发现显式排除 `.atlas`；升级备份仅列配置/插件文件）。

## 3. 安全机制（Phase 1/2 已落地）

- **路径**：API 只接受 Config ID + 文档内路径；文件路径由注册表绑定，不接受调用方任意路径。写前
  `ensure_safe_target`：目标不得为符号链接；父目录 canonical 必须在 workdir 内；写入前再次核对磁盘
  hash（防并发/替换）；临时文件同目录 `create_new` + `rename`。
- **原子写**：临时文件 → `write_all` → `sync_all` → `rename` → Unix 目录 `sync_all`；失败清理临时
  文件、保留原文件；写前 `sysinfo` 检查磁盘可用空间（需要 ≈ 文件大小 + 64 KiB）；状态目录/快照/历史
  同样原子写。
- **并发**：跨进程锁文件（`locks/<id>.lock`，`create_new`，30s 陈旧锁清理，`max_lock_wait_ms` 超时 →
  `CONFIG_CONCURRENT_MODIFICATION`）；同一文件串行；不同文件可并行；`expected_revision` + hash 双重冲突
  检测。
- **外部修改**：写前 hash 检查 → `CONFIG_EXTERNAL_MODIFICATION`；`refresh`/重新打开采纳外部修改并
  记录历史/事件；不拿缓存覆盖磁盘。
- **敏感信息**：Schema `secret` 字段在 get（无 secret.read）/history/diff/事件/审计中脱敏；错误/警告
  不回显值；备份/快照为原始文件副本，位于 `.atlas/config-hub/`（节点账户权限；不经 API 返回内容）。
- **恶意内容**：文件大小/深度/条目上限；YAML 锚点/别名拒绝（避免别名爆炸）；JSON 重复键/非法转义
  拒绝；TOML/Properties 严格解析；解析失败不产生可写结果；不执行配置内容/外部命令。
- **未校验配置**：默认只读；开启 `unvalidated_write` 仅允许基础修改，整文档替换仍拒绝；始终带
  `unvalidated` 警告/`schema_validated=false`，不声称完整语义安全。
- **远程**（Phase 4 接线，策略已实现）：默认关闭；本地策略硬边界；`asserted` 不提升权限；scope 只能
  收紧；保护 ID/secret 显式开关；复用 `remote_limits` 与入站幂等（Phase 4）。
- **发现/watcher（Phase 2）**：只读、不跟随符号链接；根/extra 根 canonical 必须位于 workdir；排除密钥/玩家数据/世界/日志/缓存/备份；文件数/深度/大小上限；发现不授予写权限；外部修改不覆盖；非法外部修改只标记不可写；旧写路径经 Hub 校验/原子写；`permission.yml` 保护 ID；Properties secret 键（`rcon.password`）在 diff/history/审计/事件脱敏；`config.watch` 门控配置事件投递。

---

## 4. 测试报告（Phase 1 + Phase 2）

当前 `cargo test --workspace --offline`：**493 通过 / 0 失败**（core 98、link 67、plugin 104、
plugin-sdk 2、cli **136** = 57 单元 + 79 集成、atlas-config **86** = 38 单元 + 48 集成）；连续两轮通过；
`walkthrough.py` → `WALKTHROUGH OK`。Phase 2 新增 45 测试：

`atlas-config` 新增 44 测试：
- Provider 单元（JSON 5、Properties 5、TOML 5、YAML 11）：读写/注释/顺序/未知键、流式/块标量/序列映射、
  增删键/数组、非法输入、重复键、锚点等不支持项、Canonical 警告、Latin-1、TOML 数组表/内联表。
- Schema 单元 4：类型/约束/枚举/未知字段/必填、secret/read_only/reload 路径、受限正则与 Schema 解析错误、
  内置 `atlas.node` 接受默认配置（含 `config_hub` 段）。
- Permissions 单元 4：旧权限仅本插件、细粒度类别、grants 路径、保护 ID、远程策略/scope/secret/
  protected、通配符授权。
- Service 集成 6：初始化/读取/修改保留注释与未知键且 revision 持久化；dry-run/冲突/Schema 失败/外部修改
  与 refresh；备份/回滚/diff/历史；插件权限/grants/secret 脱敏（含历史/审计不泄露）；未校验配置只读与
  显式开启；patch 多键与 apply_document canonical 警告。
- CLI e2e 2：`config` 全链路（list/get/set/validate 失败/dry-run/patch/diff/history/backup/rollback/
  重开持久化/audit verify）；错误场景（未知 ID/路径/只读/缺快照/非法候选/外部修改/冲突/非法 patch）。
- **Phase 2 新增 45**：
  - Discovery 集成 22（`tests/discovery.rs`）：已知/泛发现/排除/去重/ID 冲突与规范化/上限/符号链接（Unix）/组件矩阵/版本/根解析/extra roots/无绝对路径/确定性。
  - Minecraft Schema 16（`tests/minecraft_schema.rs`）：10 个 Schema 解析、合法/非法样例、secret（含点扁平键）、reload 策略、枚举/范围/数组、相对路径映射。
  - Service Phase 2 4（`tests/phase2.rs`）：发现/组件/权限/secret/grants/保护 ID；server.properties+ops 最小编辑/校验/reload/apply/mark_applied/rollback/apply_text；watcher（注释变更/字段变更/非法/恢复/删除重建/新文件/register/权限）；unvalidated 策略与 runtime 快照。
  - CLI e2e 3：Minecraft 配置发现/CRUD/ops JSON 最小编辑/reload/apply --restart/rollback/unvalidated/audit；旧路径桥（权限命令/config 默认键补齐/reload config/插件 permission_set 的 Hub 历史与审计）；`run` watcher 外部变更事件。
  - 另：`atlas-plugin` 配置事件 `config.watch` 门控（host 过滤）由既有插件回归 + 逻辑覆盖（当前无插件可声明 → 不投递）。

未实现/未测试（后续阶段）：插件 manifest 新权限/grants/`config.watch` 声明、WASM Host API、旧 9 个配置 API 委托、远程协议/幂等/超时/取消/限流、Mod/Plugin Provider/组件适配器/模板/多文件事务/运行时 Provider、绝对 outside-workdir 发现根、自动重启/重载。

---

## 5. 兼容性与行为变化（Phase 1 + Phase 2）

- 旧 `Config`/`PermissionFile`/`migration`/`EventBus`/审计格式/远程动作/插件配置 API 行为**未改动**；
  Phase 2 收口了 `config.yml`/`permission.yml` 写路径（`NodeRuntime::load` 经桥、`!!atlas reload config`、
  `!!atlas permission`、插件 `permission_set`、`perm.apply@v1`）；插件私有配置 9 API 的委托仍在 Phase 3。
- `init` 默认 `config.yml` 新增 `config_hub` 段（含 discovery/watch/reload 子段；缺失按默认）；
  `schema_version` 保持 1；旧配置首次 `run`/`cmd` 时会经 Hub 补齐缺失键（保留注释/未知键/已有值，
  记录历史/审计）；`!!atlas reload config` 同样补齐但保留 pending_restart 语义。
- 旧配置补齐不再整文件 `to_yaml()` 重写：**注释与未知键保留**（改进）；`config_hub` 以块映射插入到文件末尾
  （若原文件已有 `config_hub` 则只补缺失子键）。
- `permission.yml`：旧路径写入仍渲染 MCDR 格式（非语义注释丢弃、与旧行为一致；`extra`/`PermissionMeta` 保留）；
  `atlas.permission` 通过 `config set/patch` 走 YAML 最小编辑可保留注释；Schema 接受 `default_level` 名称与数字别名（`0..4`），旧路径写回规范化为名称。
- 自动发现：`run`/`cmd`/`config` 会扫描并注册 Minecraft 配置（已知可写、泛发现默认只读/未校验）；
  可能新增 `minecraft.config.*` 条目对应 `workdir/config/**`（含旧插件私有配置目录），Phase 3 将处理与
  `plugin.<id>.config` 的重叠。发现不会修改/移动文件。
- 运行中 `run` 与外部/CLI 修改：watcher 以 `external_changed` 采纳（revision+1、pending 按实际字段），
  不覆盖外部内容；`config` CLI 与 `run` 同时写同一文件由锁文件 + hash 冲突保护（先写者成功，后者冲突/重试）。
- `events::ATLAS_EVENTS` 2→12（加入 `atlas.config.*`）；旧插件事件转发/订阅行为不变（配置事件按
  `config.watch` 过滤，当前无插件可声明 → 不投递）；`audit` 新增 `config.reload/discover/external_changed` 与旧路径
  `config.apply`（actor 覆盖）；`audit verify` 旧日志继续有效。
- `atlas-cli init` 输出不变；测试计数/文档更新；`DEFAULT_CONFIG_YAML` 新段（旧测试按值断言已回归）。
- 回退到旧二进制：`.atlas/config-hub/` 被忽略（保留历史/快照；不要删除）；`config.yml` 的
  `config_hub`/`discovery`/`watch`/`reload` 段为未知键保留；`permission.yml` 仍为旧格式（`extra` 键保留）；
  旧二进制不会自动补齐新默认键/发现/审计；升级回滚与 Hub 历史互不替代。

---

## 6. 当前不支持 / 尚未实现（明确清单，Phase 2 后）

- **插件（Phase 3）**：`atlas.config.*` Host API（`config_hub_call` 等）/API 1.1、manifest 新权限与
  `config_grants`/`config.watch` 声明、插件配置注册（`plugin.<id>.config`）与**旧 9 个配置 API 委托**
  （当前仍走旧实现：整文件重写/无 Hub 历史）、配置事件经 EventBus 的实际插件投递、异步请求/取消/超时/限流。
- **远程（Phase 4）**：`config.request@v1`/`config.response@v1`、能力 `config.remote@1`、主循环接线、
  Principal/Scope 接线、入站幂等缓存、超时/取消、`remote_limits` 复用、多节点 fan-out 文档/测试。
- **生态（Phase 5）**：Mod/Plugin Provider、Fabric/Forge/NeoForge/Paper 专用适配器与版本默认值、自定义
  Schema 注册（CLI/管理模块/本地 schemas 目录）、配置模板、多节点模板/同步、多文件变更计划/日志/事务、
  运行时 Provider（gamerules 等）。
- **发现/重载限制（Phase 2）**：绝对/位于 workdir 外的 server root 与 extra roots 不支持（warning 回退/
  跳过）；`plugins/**`、`mods/**` 文件仅泛发现为未校验（无 Mod/Plugin 专用 Schema）；版本探测不读日志；
  符号链接一律跳过；`logs/latest.log` 版本探测未做；不自动注销被删除文件（仅标记 `NotFound`，历史保留）。
- **重载/生效限制（Phase 2）**：离线 CLI 不执行组件热重载/插件重载/服务端重启（`apply --restart` 仅
  `restart_requested`/保留 pending）；`auto_restart`/`auto_reload` 预留未执行；无 RCON/组件 API 生效确认；
  `!!atlas permission` 后 `applied_revision` 不推进；运行中修改 `config_hub.watch.*` 需重启节点；
  `atlas.runtime` 仅在运行中的 `run` 进程内实时（独立 CLI 进程为静态基线）。
- **旧路径限制**：`permission.yml` 旧路径渲染不保留非语义注释（与旧行为一致）；`atlas.permission` 数字
  级别别名被 Schema 拒绝（用名称）；`workdir/config/**` 泛发现可能与插件私有配置目录重叠（Phase 3 去重）。
- **格式**：YAML 锚点/别名/标签/合并键/多文档、JSONC/JSON5、XML properties、`.jar` 内配置 —— 不支持。
- **能力**：跨文件 ACID、自动下载/安装 Minecraft、玩家数据/世界存档/日志/密钥作为配置管理、多节点自动一致。

---

## 7. 迁移/回退说明

1. 旧节点升级：`config.yml` 缺 `config_hub`/`discovery`/`watch`/`reload` → 默认值（远程关闭、未校验写关闭、
   watcher 2s）；首次 `run`/`cmd`/`config` 会经 Hub 补齐并保留注释/未知键；旧配置/权限/插件配置原样可读；
   首次 Hub 操作初始化 `.atlas/config-hub/`。运行中的 `run` 会开始按 2s 轮询外部配置变更（只采纳/记录，不
   自动重启/重载）。
2. 旧插件/旧远程模块：无影响（新权限/API/协议尚未启用；Phase 3/4 上线时旧 API/动作保持兼容）。
3. 回退旧二进制：删除/忽略 `.atlas/config-hub/` 即可；`config.yml` 的 `config_hub` 段为未知键保留；
   行为回到旧加载器。
4. Phase 2 已收口：`run`/`cmd` 的 `config.yml`/`permission.yml` 写入、`!!atlas reload config`、插件
   `permission_set`、`perm.apply@v1` 经 ConfigService（原子写/历史/审计）；插件 9 个配置 API 仍为旧实现
   （Phase 3）。`.atlas/config-hub/` 为运行状态：不要与旧二进制“回退”混用——旧二进制会忽略它，但新二进制
   再次启动会按 `state.json`/磁盘 hash 重新对齐；回退前无需删除（保留历史/快照），若要丢弃 Hub 历史可显式
   移除该目录（配置/权限文件不受影响）。

---

## 8. 路线图与验收映射

| 阶段 | 内容 | 状态 |
|-|-|-|
| Phase 0 | 架构分析/设计/计划（D1–D15 已批准） | ✅ |
| Phase 1 | Config Core（本文件 §1–§6） | ✅ 已实现（P38；当时 448 测试） |
| Phase 2 | Discovery/组件检测/Minecraft Schema、`atlas.permission`、Watcher、Reload/Apply、旧写路径收口、CLI/事件/审计（§2.12–§2.19） | ✅ 已实现（P39；493 测试） |
| Phase 3 | WASM Host API/权限/grants/事件/旧配置 API 统一/异步与限流 | ⏳ |
| Phase 4 | 远程协议/Principal/Scope/幂等/超时/取消/多节点 | ⏳ |
| Phase 5 | Mod/Plugin Provider、组件适配器、自定义 Schema/模板、多文件事务、运行时 Provider、同步 | ⏳ |

**最终验收**（用户需求）：一个 WASM 插件通过 Host API 查询并修改已授权 Minecraft 配置；管理模块经
现有远程通信执行相同操作；两者共用 ConfigService/Schema/Provider/权限/审计 —— 将在 Phase 3（插件侧）
与 Phase 4（远程侧）完成后满足；Phase 1/2 已提供共用核心与 CLI/Minecraft 能力。

---

## 9. 后续阶段设计要点（已批准；Phase 2 已实施，Phase 3–5 待实施）

- **Phase 2（已实施，见 §2.12–§2.19）**：完成发现/组件检测/版本、10 个内置 Schema、`atlas.permission`
  注册与旧路径桥、Watcher 主循环轮询（hash/快照 diff/自写抑制/外部删除与恢复/新文件发现）、
  `reload/apply` 离线语义与 `mark_applied`、`atlas.config.*` 事件接入 `run` EventBus/打印、
  `config.yml`/`permission.yml` 旧写路径收口、CLI `discover`/`reload`/`apply` 与 Minecraft 配置操作、
  `atlas.runtime` 由主循环刷新。**仍待后续阶段**：`HotReload`/`PluginReload` 的组件命令/插件重载真实执行
  （Phase 3/4/5 适配器）、插件私有配置 9 API 委托（Phase 3）、`config.watch` 插件事件投递（Phase 3）、
  绝对/outside-workdir 发现根与 Mod/Plugin 专用适配器（Phase 5）、自动重启/重载（默认不做）。
- **Phase 3**：`PLUGIN_API_MINOR=1`（API 1.1）；manifest `KNOWN_PERMISSIONS` 扩展（加入 §2.6 新权限）+
  可选 `config_grants`；Host 导入 `config_hub_call`（JSON 请求/响应）、`config_hub_cancel`、
  `config_hub_api_version`；读同步（有界预算）；写默认同步有界（≤500ms）+ `mode:"async"` 队列 +
  `atlas.config.result` 直投 + 总线事件；每插件速率/请求大小/回调次数限制；权限违规记录；旧 9 个配置
  API 委托 ConfigService（`plugin.<id>.config`）并保持返回码/键规则/64KiB/默认值合并；SDK/示例/WAT 测试。
- **Phase 4**：`config.request@v1`/`config.response@v1`（outbox P0）、能力 `config.remote@1`、
  `InboundAction::ConfigRequest`、`describe_inbound`/审计 actor/principal、节点策略（§2.6/§2.9）+
  请求 `scope`/`principal`/`target_node`、`remote_limits` 复用、幂等缓存（request_id，TTL 600s，
  冲突/持久化）、超时/取消（排队取消）、trace_id、多节点 fan-out 文档/测试。协议字段/错误/幂等语义
  在实现时固化到本文件。
- **Phase 5**：见 §6 生态清单；多文件变更计划/日志 `tx/` + 逆序回滚（不宣称 ACID）；自定义 Schema
  目录/API；配置模板；组件适配器与运行时 Provider；多节点模板/同步（模块编排）。

---

*文档版本：Phase 1 + Phase 2（P39）。最后更新：2026-12-20。*
