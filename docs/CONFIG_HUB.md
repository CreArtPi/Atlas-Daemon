# Atlas Configuration Hub

> 状态：**Phase 1（Config Core）已实现**；Phase 2（Minecraft 发现/Atlas 配置收口/Watcher/Reload）、
> Phase 3（WASM Host API/插件权限/事件）、Phase 4（远程协议/Principal/Scope/幂等）、
> Phase 5（Mod/Plugin Provider/适配器/模板/多节点同步）**尚未实施**，详见 §10 路线图。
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
├─ builtins.rs       # atlas.node / atlas.node_settings / atlas.runtime 内置 Schema 与只读视图
├─ registry.rs       # ConfigId、ConfigEntry、能力/权限描述、文件指纹、摘要/描述序列化
├─ permissions.rs    # Principal、权限常量、ConfigGrant、RemoteConfigPolicy、authorize
├─ events.rs         # atlas.config.* 事件结构与 JSON
├─ audit.rs          # ConfigAuditSink、actor/principal 映射
└─ service.rs        # ConfigService：查询/修改/历史/备份/回滚/刷新/注册/锁/原子写/脱敏
```

`atlas-cli` 新增：
- `crates/atlas-cli/src/config_cli.rs`：`atlas-cli config ...`（只调用 `ConfigService`）。
- `crates/atlas-cli/src/main.rs`：新增 `config` 顶层命令与 usage 文案；`config_hub` 默认配置段由
  `atlas-core::node::DEFAULT_CONFIG_YAML` 提供。

**同步模型**：Atlas 主循环、WASM 回调、远程动作循环均为同步；`ConfigService` 为同步 API（内部锁 +
原子写），不引入异步运行时。写互斥用跨进程锁文件（同进程多线程也经 `create_new` 串行化）。

---

## 2. 当前已实现（Phase 1）

### 2.1 配置注册（Registry）

- `ConfigId`：`^[a-z][a-z0-9_]*(\.[a-z0-9_][a-z0-9_-]*)+$`（1–128 字节）；`ConfigEntry` 含 id/name/
  description/category/format/source/schema/capabilities/permissions/revision/applied_revision/
  pending_apply/status/content_hash/file_fingerprint/registered_by/last_error。
- `ConfigService::open` 自动注册内置配置：
  - `atlas.node` → `<workdir>/config.yml`（YAML，内置 Schema，可写，`ServerRestart` 语义）
  - `atlas.node_settings` → `<workdir>/.atlas/node.yml`（YAML，内置 Schema，可写）
  - `atlas.runtime` → 只读运行时视图（Runtime Provider；Phase 1 为静态节点/版本信息）
- 未初始化的 workdir：内置文件缺失时注册为 `status=not_found`、可读/可写=false；`get` 返回
  `CONFIG_NOT_FOUND`（提示先 `atlas-cli init`）。
- 注册/注销/更新 Schema：`ConfigService::register/unregister/set_schema`（本地 Console/System；
  插件与远程不允许，见 §5）。ID 冲突返回 `CONFIG_ID_CONFLICT`。
- 序列化：`ConfigEntry::summary_value()` / `description_value()`；`ConfigSource` 对外只暴露
  root 标识 + 相对路径，不暴露绝对路径与 secret 值。
- 无 Schema 的文件：以 `Unvalidated` 标记（`schema_validated=false`）；**默认只读**
  （见 §2.6）。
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
```

`ConfigContext { principal, request_id, trace_id }`；`ConfigContext::console()` 生成本地 CLI 标识。
响应示例（`ConfigMutationResult`）：`persisted`、`dry_run`、`revision_before`、`revision`、
`changed_paths`、`diff`（脱敏）、`warnings`、`persisted_state`（`persisted`/`dry_run`/`unchanged`）、
`applied`（Phase 1 恒 false，直到显式 reload/apply）、`apply_state`（`pending_restart`/`pending_reload`/
`not_applied`）、`pending`、`reload_strategy`、`restart_required`、`backup`、`validation`。

**修改管线**（`ConfigService::mutate`）：解析/权限（含 secret/保护 ID）→ 只读/可写性检查 →
获取锁文件 → 读取磁盘并校验 `expected_revision` 与内容 hash（外部修改拒绝覆盖）→ Provider 解析 →
最小编辑 → 重新解析 + Schema 校验 → Diff（脱敏）→ dry-run 返回 → 新 revision 快照 → 提交前 hash
复核 → 原子写（临时文件 + fsync + rename + Unix 目录 fsync；写前磁盘空间检查）→ 更新 revision/
状态/history/state → 裁剪保留 → 审计 → 事件。失败路径审计 `error`/`denied` 并按需发冲突/校验失败事件。

**明确的语义**：
- 写文件成功 ≠ 运行时生效：`set/patch/apply_document/rollback` 只置 `persisted=true`，
  `applied=false`；`pending` 由变更字段的 Schema `reload_strategy` 决定；`applied_revision` Phase 1
  不推进（`config.reload/apply` 在 Phase 2 接入）。
- `dry-run` 不备份/不写/不改 revision；审计 `result=dry_run`（`config_hub.audit_dry_run=false` 可关闭）。
- `expected_revision` 可选；提供则强校验；未提供仍以缓存 hash 检测外部修改。外部变更未被采纳时写请求
  返回 `CONFIG_EXTERNAL_MODIFICATION`；`refresh` 采纳后 revision+1 并记录外部变更。
- 无变化：不写文件、不产生 revision（`persisted_state=unchanged`）。
- 只支持单文件原子；**不提供跨文件 ACID 事务**（多文件变更计划/日志/逆序回滚在 Phase 5）。

### 2.5 Revision、历史、备份、回滚

- 初始有效 revision=1；每次成功修改/回滚/外部有效变更 +1；revision 与内容 SHA-256 绑定。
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
  （有效文件 revision+1、创建快照/历史；解析失败则不推进有效 revision，状态 `ParseError`）。

### 2.6 权限（Phase 1 已实现判定；插件/远程接线在 Phase 3/4）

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
    `permission.yml`、`config.yml` 或 secret 字段。
  - 无 Schema 的配置：默认只读（`CONFIG_UNVERIFIED_WRITE`）；`config_hub.unvalidated_write=true` 时
    允许已有字段的基础 set/delete/patch，仍不支持整文档替换（`CONFIG_UNVERIFIED_WRITE`）。
  - 远程（`RemoteConfigPolicy`，`config_hub.remote.*`）：默认 `enabled=false`（全部拒绝）；启用后默认
    只读非保护/非 secret；写需 `allow_write`；secret 需 `allow_secret`；保护 ID 需 `allow_protected`；
    `allowed_categories`/`allowed_ids` 可进一步限制；请求 `scope`（权限名列表）只能收紧不能放宽；
    `asserted` principal 仅审计/展示。
- **Phase 1 接入边界**：WASM 插件 manifest 的权限清单仍为旧 18 项；新权限常量已实现但尚未加入
  `KNOWN_PERMISSIONS`（Phase 3）；插件/远程调用路径尚未接入（Phase 3/4）。CLI 以 `Console` 运行。

### 2.7 审计

- `ConfigService` 通过 `ConfigAuditSink` 记录：`ConfigAuditRecord { source, actor, principal, action,
  target, result, event_id, trace_id }`；CLI 实现为 `AuditLog::record_traced`（哈希链/轮转/导出不变）。
- action：`config.set`/`config.patch`/`config.delete`/`config.apply`/`config.reset`/`config.rollback`/
  `config.backup`/`config.register`/`config.unregister`/`config.set_schema`/`config.external_changed`/
  `config.get`（拒绝）/`config.secret_read`（显式读 secret 成功）；`result=ok|error|denied|dry_run`。
- target：`<config_id>` 或 `<config_id>#<path>`（回滚 `#@revN`，备份 `#manual-...`）。
- 不记录 secret 值；错误信息不回显 secret 值。
- 失败审计：权限/只读/未校验 = `denied`；校验/冲突/写入失败 = `error`；dry-run 可配。

### 2.8 事件（Phase 1：服务内队列，总线接入在 Phase 2）

- 结构：`ConfigEvent`（`events.rs`），`atlas.config.{registered,discovered,changed,external_changed,
  reload_requested,reloaded,validation_failed,conflict,backup_created,rollback}`；`to_value()/to_json()`
  为脱敏 JSON（`config_id, revision, revision_before, changed_paths, source, timestamp, request_id,
  trace_id, persisted, applied, pending, valid, error`, extra）。
- Phase 1 已发出：`changed`（修改/回滚/外部）、`external_changed`（重开检测/refresh）、`conflict`、
  `validation_failed`、`backup_created`、`registered`、`rollback`。事件由 `drain_events()` 取出；
  **尚未接入 `EventBus`/插件转发**（Phase 2/3）。`EventBus`/插件 `subscribe`/`config.watch` 过滤见路线图。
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
| `config_hub.remote.enabled` | `false` | 远程配置接口开关（Phase 4 生效；Phase 1 仅策略判定与测试） |
| `config_hub.remote.allow_write` / `allow_secret` / `allow_protected` | `false` | 远程写 / secret / 保护 ID 显式开关 |
| `config_hub.remote.allowed_categories` / `allowed_ids` | `[]` | 远程可访问类别/ID 白名单（空=不额外限制） |

### 2.10 CLI

```powershell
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
- Phase 1 可操作对象：内置 `atlas.node`、`atlas.node_settings`、`atlas.runtime`（只读）。
  `config discover`、`config reload`、`config apply`、Minecraft 配置 CLI 属 Phase 2。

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
（Phase 4 可能复用 `NP.limit.*`）。当前未使用：`CONFIG_SECRET_REDACTED`（显式读 secret 无权限按
`CONFIG_PERMISSION_DENIED` 拒绝）、`CONFIG_TIMEOUT`/`CONFIG_CANCELLED`（Phase 3/4 异步/远程接线）。
错误结构：`{code, message, config_id?, path?, revision?, expected_revision?, details?, retryable}`。

---

## 3. 安全机制（Phase 1 已落地）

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

---

## 4. 测试报告（Phase 1）

当前 `cargo test --workspace --offline`：**448 通过 / 0 失败**（core 98、link 67、plugin 104、
plugin-sdk 2、cli **133**、atlas-config **44** = 38 单元 + 6 集成）；连续两轮通过；
`walkthrough.py` → `WALKTHROUGH OK`。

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

未实现/未测试（后续阶段）：Minecraft 发现与组件适配、Watcher 主循环、reload/apply 生效推进、插件
manifest 新权限/grants 解析与 WASM Host API、远程协议/幂等/超时/取消/限流、Mod/Plugin Provider、
多文件事务、运行时 Provider。

---

## 5. 兼容性与行为变化

- 旧 `Config`/`PermissionFile`/`migration`/`EventBus`/插件配置 API/远程动作/审计格式**未改动**；
  Atlas 配置写路径收口（`NodeRuntime::load`/`builtin`/`perm.apply`/`permission_set`）在 Phase 2。
- `init` 默认 `config.yml` 新增 `config_hub` 段（可选键；缺失按默认）；`schema_version` 保持 1。
- Phase 1 中 `atlas.node`（`config.yml`）写入经 ConfigService（最小编辑保留注释；`config_hub` 段及
  未知键保留；`ServerRestart` 语义）。**注意**：Phase 1 期间 `NodeRuntime::load` 仍按旧方式补齐默认值
  （`fs::write`），若先跑 `atlas-cli run` 再跑 `config set`，文件可能被旧加载器重写（丢注释/新段）——
  Phase 2 将把 `NodeRuntime::load`/`reload config` 一并收口到 ConfigService；在 Phase 2 完成前建议
  `config` CLI 与 `run` 不同时对同一文件写入。这是已知过渡限制（见 §10）。
- `atlas-cli init` 输出/测试计数/文档更新；`audit` 新增 `config.*` 动作（哈希链/字段不变，旧日志可校验）。
- 回退到旧二进制：`config_hub` 未知键保留；`.atlas/config-hub/` 被忽略；旧二进制仍可读 `config.yml`
  （旧 `Config` 保留未知键；`config_hub` 段不影响旧行为）。

---

## 6. 当前不支持 / 尚未实现（明确清单）

- **Minecraft 生态**：自动发现/注册（server.properties、ops/whitelist/banned、Paper/Spigot/Bukkit、
  config/plugins/mods 扫描）、组件检测/版本、Minecraft 内置 Schema、watcher 主循环、`config.reload/
  apply/discover` CLI、reload/apply 生效状态推进、启动/重启编排 —— **Phase 2**。
- **插件**：`atlas.config.*` Host API（`config_hub_call` 等）/API 1.1、manifest 新权限与 `config_grants`
  解析、插件配置注册（`plugin.<id>.config`）/旧配置 API 委托、配置事件经 EventBus 转发与 `config.watch`
  过滤、异步请求/取消/超时/限流 —— **Phase 3**。
- **远程**：`config.request@v1`/`config.response@v1`、能力 `config.remote@1`、主循环接线、Principal/
  Scope 接线、入站幂等缓存、超时/取消、`remote_limits` 复用、多节点 fan-out 文档/测试 —— **Phase 4**。
- **生态**：Mod/Plugin Provider、Fabric/Forge/NeoForge/Paper 适配器与版本默认值、自定义 Schema 注册
  （CLI/管理模块/本地 schemas 目录）、配置模板、多节点模板/同步、多文件变更计划/日志/事务、运行时
  Provider（gamerules 等）、配置发现规则 `extra_roots` —— **Phase 5**。
- **格式**：YAML 锚点/别名/标签/合并键/多文档、JSONC/JSON5、XML properties、`.jar` 内配置 —— 不支持。
- **能力**：跨文件 ACID、自动重启/重载（Phase 2 显式操作）、自动下载/安装 Minecraft、玩家数据/世界
  存档/日志/密钥作为配置管理、热重载生效确认（仅 Phase 2 保守实现）。

---

## 7. 迁移/回退说明

1. 旧节点升级：`config.yml` 缺 `config_hub` → 默认值（远程关闭、未校验写关闭）；旧配置/权限/插件配置
   原样可读；首次 `config` 操作初始化 `.atlas/config-hub/`。
2. 旧插件/旧远程模块：无影响（新权限/API/协议尚未启用；Phase 3/4 上线时旧 API/动作保持兼容）。
3. 回退旧二进制：删除/忽略 `.atlas/config-hub/` 即可；`config.yml` 的 `config_hub` 段为未知键保留；
   行为回到旧加载器。
4. Phase 2 收口后将更新本节（`NodeRuntime::load`/权限写入经 ConfigService、旧路径兼容入口）。

---

## 8. 路线图与验收映射

| 阶段 | 内容 | 状态 |
|-|-|-|
| Phase 0 | 架构分析/设计/计划（D1–D15 已批准） | ✅ |
| Phase 1 | Config Core（本文件 §1–§6） | ✅ 已实现（448 测试） |
| Phase 2 | Minecraft 发现/注册、Atlas 自身配置/权限写路径收口、Watcher、Reload/Apply、CLI 全量、事件总线 | ⏳ |
| Phase 3 | WASM Host API/权限/grants/事件/旧配置 API 统一/异步与限流 | ⏳ |
| Phase 4 | 远程协议/Principal/Scope/幂等/超时/取消/多节点 | ⏳ |
| Phase 5 | Mod/Plugin Provider、组件适配器、自定义 Schema/模板、多文件事务、运行时 Provider、同步 | ⏳ |

**最终验收**（用户需求）：一个 WASM 插件通过 Host API 查询并修改已授权 Minecraft 配置；管理模块经
现有远程通信执行相同操作；两者共用 ConfigService/Schema/Provider/权限/审计 —— 将在 Phase 3（插件侧）
与 Phase 4（远程侧）完成后满足；Phase 1 已提供共用核心。

---

## 9. 后续阶段设计要点（已批准，待实施）

- **Phase 2**：发现根 = `working_directory`（默认 `<workdir>/server/`）+ 旧根 `<workdir>` + 显式
  `config_hub.discovery.extra_roots`；排除 logs/cache/world/data/.atlas/keys/临时/密钥；组件检测
  （paper/spigot/bukkit/fabric/forge/neoforge/vanilla）与置信度；无 Schema 文件 `Unvalidated` +
  `unvalidated_write` 策略；内置 Minecraft Schema（server.properties/ops/whitelist/banned 等，保守约束、
  不臆造版本默认值）；Watcher 主循环轮询（hash/指纹、自写抑制、外部变更不覆盖）；`atlas.config.*`
  接入 `EventBus`/插件转发（`config.watch` 过滤）；`config.reload/apply`：`HotReload` 需显式配置命令，
  `ServerRestart` 需 `apply --restart`，不把写文件当生效；收口 `NodeRuntime::load`/`reload`、
  `permission.yml`（`PermissionFile` 适配器 + `perm.apply` 待补写语义）、插件配置；`atlas.permission`
  注册为保护 ID；`atlas.config.*` 事件和审计全量；CLI `discover/reload/apply` 及 Minecraft 配置命令；
  `atlas.runtime` 接入服务端运行状态。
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

*文档版本：Phase 1（P38）。最后更新：2026-12-20。*
