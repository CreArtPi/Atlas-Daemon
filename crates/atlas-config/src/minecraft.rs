//! Phase 2 内置 Schema：Minecraft 生态（`server.properties` / `ops.json` / `whitelist.json` /
//! `banned-players.json` / `banned-ips.json` / `bukkit.yml` / `spigot.yml` /
//! `config/paper-global.yml` / `config/paper-world-defaults.yml`）与 `atlas.permission`
//! （MCDR `permission.yml`）。
//!
//! 设计约定（见 `docs/superpowers/specs/2026-12-20-atlas-configuration-hub-phase0-design.md`
//! §3.6/§3.7 与 `docs/CONFIG_HUB.md` §2.3）：
//! - **约束保守**：只描述确定的结构、类型与明显范围；不设置 `default`（不臆造 Minecraft/组件
//!   版本默认值）；不确定的键用宽松类型或干脆不列（未知键仍保留）。
//! - **未知键保留**：对象/数组元素均 `additional_properties: true`，未知键校验只产生
//!   `unknown_field` warning，不删除、不报错。
//! - **`server.properties` 是 Properties 扁平键空间**：键名原样作为单个字符串（如 `query.port`、
//!   `rcon.password`、`online-mode`），值一律为字符串。服务层对 Properties 会把路径规范化为
//!   `ConfigPath::literal`（见 `value::normalize_path_for_format`），因此含 `.` 的键按字面量匹配：
//!   `read_requires_secret(&ConfigPath::literal("rcon.password"))` 为 true；而
//!   `ConfigPath::parse("rcon.password")` 会拆成 `rcon` / `password` 两段，不匹配扁平键
//!   （为 false）。校验 `validate` 按配置文件中的真实键名匹配，故扁平键始终可被校验。
//! - **reload 策略写在根节点**：`SchemaNode::reload_strategy_for` 会收集“根到目标路径”上的策略并取
//!   最严格者，因此 `server.properties` / `bukkit.yml` / `spigot.yml` / `paper-*.yml` 下任意路径
//!   （包括未知键）都返回 `server_restart`；`ops.json` / `whitelist.json` / `banned-*.json` 与
//!   `permission.yml` 返回 `none`（写文件不等于运行时生效，由调用方 reload/apply）。
//! - **数字/布尔字符串**：`server.properties` 的值都是字符串，布尔键用 `enum: ["true", "false"]`，
//!   数字键用受限正则校验整数形式。多数数字键为 `^[0-9]+$`；对文档明确允许负值（如 `-1` 关闭
//!   watchdog/压缩/上限/暂停）的键使用 `^-?[0-9]+$`，避免把真实配置误判为非法。
//! - **secret**：`rcon.password` 与较新版本管理协议 keystore 密码
//!   `management-server-tls-keystore-password` 标记 `secret: true`（读取/写入均需 secret 权限）。

use crate::schema::ConfigSchema;

/// `minecraft.server.properties`（Properties 扁平键；所有值均为字符串）。
pub const MINECRAFT_SERVER_PROPERTIES_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: server_restart
description: Minecraft server.properties；Properties 扁平键（含点号键整体作为键名），值均为字符串；未知键保留并告警
properties:
  difficulty:
    type: string
    enum: [peaceful, easy, normal, hard]
    description: 游戏难度
  gamemode:
    type: string
    enum: [survival, creative, adventure, spectator]
    description: 默认游戏模式
  level-type:
    type: string
    description: 世界生成类型；不同版本与服务端取值不同（如 minecraft 命名空间下的 normal、flat 等），不做枚举
  motd:
    type: string
    description: 服务器列表显示的描述文本
  server-ip:
    type: string
    description: 监听地址；留空表示监听所有地址
  server-port:
    type: string
    pattern: '^[0-9]+$'
    description: 监听端口（字符串形式的整数）
  max-players:
    type: string
    pattern: '^[0-9]+$'
    description: 最大在线玩家数（字符串形式的整数）
  online-mode:
    type: string
    enum: ["true", "false"]
    description: 是否校验正版账号（true/false）
  white-list:
    type: string
    enum: ["true", "false"]
    description: 是否启用白名单（true/false）
  enforce-whitelist:
    type: string
    enum: ["true", "false"]
    description: 白名单变更后是否立即踢出不在白名单的玩家
  pvp:
    type: string
    enum: ["true", "false"]
    description: 是否允许玩家互相伤害
  hardcore:
    type: string
    enum: ["true", "false"]
    description: 是否启用极限模式
  allow-flight:
    type: string
    enum: ["true", "false"]
    description: 是否允许飞行（避免误踢使用飞行模组的玩家）
  allow-nether:
    type: string
    enum: ["true", "false"]
    description: 是否允许进入下界；较新版本改用游戏规则，旧文件仍可能出现该键
  enable-command-block:
    type: string
    enum: ["true", "false"]
    description: 是否启用命令方块
  enable-query:
    type: string
    enum: ["true", "false"]
    description: 是否启用查询协议
  "query.port":
    type: string
    pattern: '^[0-9]+$'
    description: 查询端口（字符串形式的整数）
  enable-rcon:
    type: string
    enum: ["true", "false"]
    description: 是否启用 RCON 远程控制
  "rcon.port":
    type: string
    pattern: '^[0-9]+$'
    description: RCON 端口（字符串形式的整数）
  "rcon.password":
    type: string
    secret: true
    description: RCON 密码；secret 字段，读取/写入均需 secret 权限
  enable-status:
    type: string
    enum: ["true", "false"]
    description: 是否在服务器列表显示在线状态
  force-gamemode:
    type: string
    enum: ["true", "false"]
    description: 玩家加入时是否强制设为默认游戏模式
  generate-structures:
    type: string
    enum: ["true", "false"]
    description: 是否生成结构
  hide-online-players:
    type: string
    enum: ["true", "false"]
    description: 是否在服务器列表隐藏在线玩家
  prevent-proxy-connections:
    type: string
    enum: ["true", "false"]
    description: 是否阻止通过代理连接
  require-resource-pack:
    type: string
    enum: ["true", "false"]
    description: 是否要求玩家接受资源包
  resource-pack:
    type: string
    description: 资源包地址；留空表示不使用
  resource-pack-sha1:
    type: string
    description: 资源包 SHA-1 校验值
  resource-pack-prompt:
    type: string
    description: 资源包提示文本
  spawn-animals:
    type: string
    enum: ["true", "false"]
    description: 是否生成动物
  spawn-monsters:
    type: string
    enum: ["true", "false"]
    description: 是否生成怪物
  spawn-npcs:
    type: string
    enum: ["true", "false"]
    description: 是否生成村民等 NPC
  spawn-protection:
    type: string
    pattern: '^[0-9]+$'
    description: 出生点保护半径（字符串形式的整数）
  broadcast-console-to-ops:
    type: string
    enum: ["true", "false"]
    description: 是否把控制台命令反馈广播给 OP
  broadcast-rcon-to-ops:
    type: string
    enum: ["true", "false"]
    description: 是否把 RCON 命令反馈广播给 OP
  enable-jmx-monitoring:
    type: string
    enum: ["true", "false"]
    description: 是否启用 JMX 监控
  sync-chunk-writes:
    type: string
    enum: ["true", "false"]
    description: 是否同步写入区块
  use-native-transport:
    type: string
    enum: ["true", "false"]
    description: 是否使用原生传输
  enforce-secure-profile:
    type: string
    enum: ["true", "false"]
    description: 是否要求玩家使用安全聊天签名
  enable-code-of-conduct:
    type: string
    enum: ["true", "false"]
    description: 是否启用行为准则文件（较新版本）
  allow-cheats:
    type: string
    description: 兼容用键；是否为布尔键随服务端实现不同，按字符串宽松处理
  debug:
    type: string
    description: 兼容用键；是否为布尔键随服务端实现不同，按字符串宽松处理
  op-permission-level:
    type: string
    pattern: '^[0-9]+$'
    description: OP 默认权限等级（通常 0-4，字符串形式的整数；按整数宽松校验）
  function-permission-level:
    type: string
    pattern: '^[0-9]+$'
    description: 函数默认权限等级（通常 1-4，字符串形式的整数；按整数宽松校验）
  view-distance:
    type: string
    pattern: '^[0-9]+$'
    description: 视距（区块数，字符串形式的整数）
  simulation-distance:
    type: string
    pattern: '^[0-9]+$'
    description: 模拟距离（区块数，字符串形式的整数）
  entity-broadcast-range-percentage:
    type: string
    pattern: '^[0-9]+$'
    description: 实体广播范围百分比（字符串形式的整数）
  max-world-size:
    type: string
    pattern: '^[0-9]+$'
    description: 世界边界最大半径（字符串形式的整数）
  max-build-height:
    type: string
    pattern: '^[0-9]+$'
    description: 最大建筑高度（字符串形式的整数；部分版本可能忽略该键）
  max-tick-time:
    type: string
    pattern: '^-?[0-9]+$'
    description: 单 tick 超时阈值（毫秒，字符串形式的整数；-1 表示关闭 watchdog）
  player-idle-timeout:
    type: string
    pattern: '^[0-9]+$'
    description: 玩家空闲踢出时间（分钟，字符串形式的整数；0 表示不踢出）
  network-compression-threshold:
    type: string
    pattern: '^-?[0-9]+$'
    description: 数据包压缩阈值（字节，字符串形式的整数；-1 表示关闭压缩）
  rate-limit:
    type: string
    pattern: '^[0-9]+$'
    description: 每玩家数据包速率上限（字符串形式的整数；0 表示关闭限制）
  max-chained-neighbor-updates:
    type: string
    pattern: '^-?[0-9]+$'
    description: 连锁方块更新上限（字符串形式的整数；负值表示关闭上限）
  level-name:
    type: string
    description: 世界目录名
  level-seed:
    type: string
    description: 世界种子
  generator-settings:
    type: string
    description: 自定义生成器设置（JSON 文本）
  initial-enabled-packs:
    type: string
    description: 初始启用的数据包列表
  initial-disabled-packs:
    type: string
    description: 初始禁用的数据包列表
  text-filtering-config:
    type: string
    description: 文本过滤配置
  pause-when-empty-seconds:
    type: string
    pattern: '^-?[0-9]+$'
    description: 无人在线后暂停服务器的等待秒数（字符串形式的整数；负值表示关闭）
  region-file-compression:
    type: string
    description: 区域文件压缩算法；不同版本/服务端支持的值不同，不做枚举
  management-server-enabled:
    type: string
    enum: ["true", "false"]
    description: 是否启用服务器管理协议（较新版本）
  management-server-host:
    type: string
    description: 服务器管理协议监听地址（较新版本）
  management-server-port:
    type: string
    pattern: '^[0-9]+$'
    description: 服务器管理协议端口（字符串形式的整数）
  management-server-tls-enabled:
    type: string
    enum: ["true", "false"]
    description: 服务器管理协议是否启用 TLS（较新版本）
  management-server-tls-keystore:
    type: string
    description: 服务器管理协议 TLS keystore 文件路径（较新版本）
  management-server-tls-keystore-password:
    type: string
    secret: true
    description: 服务器管理协议 TLS keystore 密码；secret 字段（较新版本）
"#;

/// `minecraft.ops`（`ops.json`；JSON 数组）。
pub const MINECRAFT_OPS_SCHEMA: &str = r#"
schema_version: 1
type: array
additional_properties: true
reload_strategy: none
description: Minecraft ops.json（JSON 数组）；写文件不等于运行时生效，由服务端/调用方 reload 或执行命令
items:
  type: object
  optional: false
  additional_properties: true
  properties:
    uuid:
      type: string
      description: 玩家 UUID
    name:
      type: string
      description: 玩家名
    level:
      type: integer
      minimum: 0
      maximum: 4
      description: OP 权限等级（0-4）
    bypassesPlayerLimit:
      type: boolean
      description: 是否忽略最大在线玩家数限制
"#;

/// `minecraft.whitelist`（`whitelist.json`；JSON 数组）。
pub const MINECRAFT_WHITELIST_SCHEMA: &str = r#"
schema_version: 1
type: array
additional_properties: true
reload_strategy: none
description: Minecraft whitelist.json（JSON 数组）；写文件不等于运行时生效
items:
  type: object
  optional: false
  additional_properties: true
  properties:
    uuid:
      type: string
      description: 玩家 UUID
    name:
      type: string
      description: 玩家名
"#;

/// `minecraft.banned_players`（`banned-players.json`；JSON 数组）。
pub const MINECRAFT_BANNED_PLAYERS_SCHEMA: &str = r#"
schema_version: 1
type: array
additional_properties: true
reload_strategy: none
description: Minecraft banned-players.json（JSON 数组）；写文件不等于运行时生效；字段保守按字符串处理
items:
  type: object
  optional: false
  additional_properties: true
  properties:
    uuid:
      type: string
      description: 玩家 UUID
    name:
      type: string
      description: 玩家名
    created:
      type: string
      description: 封禁创建时间（服务端写入的日期时间文本）
    source:
      type: string
      description: 封禁来源
    expires:
      type: string
      description: 过期时间；forever 或日期时间文本
    reason:
      type: string
      description: 封禁原因；可为空字符串
"#;

/// `minecraft.banned_ips`（`banned-ips.json`；JSON 数组）。
pub const MINECRAFT_BANNED_IPS_SCHEMA: &str = r#"
schema_version: 1
type: array
additional_properties: true
reload_strategy: none
description: Minecraft banned-ips.json（JSON 数组）；写文件不等于运行时生效；字段保守按字符串处理
items:
  type: object
  optional: false
  additional_properties: true
  properties:
    ip:
      type: string
      description: 被封禁的 IP 地址
    created:
      type: string
      description: 封禁创建时间（服务端写入的日期时间文本）
    source:
      type: string
      description: 封禁来源
    expires:
      type: string
      description: 过期时间；forever 或日期时间文本
    reason:
      type: string
      description: 封禁原因；可为空字符串
"#;

/// `minecraft.bukkit`（`bukkit.yml`；YAML 对象，宽松约束）。
pub const MINECRAFT_BUKKIT_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: server_restart
description: Bukkit 配置（bukkit.yml）；约束宽松：仅对少量确定顶层段做对象类型约束，段内键与未知顶层键均宽松保留
properties:
  settings:
    type: object
    additional_properties: { type: any }
    description: 全局设置；内部键随版本/服务端变化，按 any 宽松处理
  spawn-limits:
    type: object
    additional_properties: { type: any }
    description: 各类实体生成上限；内部键按 any 宽松处理
  chunk-gc:
    type: object
    additional_properties: { type: any }
    description: 区块回收（chunk GC）设置；内部键按 any 宽松处理
  ticks-per:
    type: object
    additional_properties: { type: any }
    description: 各类周期任务间隔（tick）；内部键按 any 宽松处理
  auto-save-interval:
    type: any
    description: 自动保存间隔；不同版本/服务端可能为整数、字符串或位于其它键下，故不做类型约束
  messages:
    type: object
    additional_properties: { type: any }
    description: 消息文本；内部键按 any 宽松处理
  aliases:
    type: any
    description: 命令别名；新版可能为字符串（指向 commands.yml）或映射
  worlds:
    type: any
    description: 按世界覆盖的设置
  auto-updater:
    type: any
    description: 旧版自动更新设置
  database:
    type: any
    description: 数据库设置（旧版）
"#;

/// `minecraft.spigot`（`spigot.yml`；YAML 对象，宽松约束）。
pub const MINECRAFT_SPIGOT_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: server_restart
description: Spigot 配置（spigot.yml）；约束宽松：已知顶层段仅要求为对象，段内键与未知顶层键均宽松保留
properties:
  settings:
    type: object
    additional_properties: { type: any }
    description: 全局设置；内部键按 any 宽松处理
  messages:
    type: object
    additional_properties: { type: any }
    description: 消息文本；内部键按 any 宽松处理
  commands:
    type: object
    additional_properties: { type: any }
    description: 命令相关设置；内部键按 any 宽松处理
  advanced:
    type: object
    additional_properties: { type: any }
    description: 高级设置；内部键按 any 宽松处理
  world-settings:
    type: object
    additional_properties: { type: any }
    description: 按世界（含 default）覆盖的设置；内部键按 any 宽松处理
  players:
    type: object
    additional_properties: { type: any }
    description: 玩家相关设置；内部键按 any 宽松处理
  stats:
    type: object
    additional_properties: { type: any }
    description: 统计相关设置；内部键按 any 宽松处理
  watchdog:
    type: object
    additional_properties: { type: any }
    description: watchdog 相关设置；内部键按 any 宽松处理
"#;

/// `minecraft.paper.global`（`config/paper-global.yml`；Paper 各版本键差异大，全部宽松 `any`）。
pub const MINECRAFT_PAPER_GLOBAL_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: server_restart
description: Paper 全局配置（config/paper-global.yml）；Paper 各版本顶层键差异大，已知顶层键均按 any 宽松处理，未知键保留并告警
properties:
  _version:
    type: any
    description: Paper 配置版本标记（通常为整数）
  verbose:
    type: any
  config:
    type: any
  messages:
    type: any
  logging:
    type: any
  anticheat:
    type: any
  chunk-loading:
    type: any
  chunk-loading-advanced:
    type: any
  chunk-loading-basic:
    type: any
  chunk-system:
    type: any
  spam-limiter:
    type: any
  packet-limiter:
    type: any
  misc:
    type: any
  watchdog:
    type: any
  item-validation:
    type: any
  proxies:
    type: any
  proxy:
    type: any
  console:
    type: any
  collisions:
    type: any
  scoreboards:
    type: any
  timings:
    type: any
  spark:
    type: any
  unsupported-settings:
    type: any
  block-updates:
    type: any
  commands:
    type: any
  player-auto-save:
    type: any
"#;

/// `minecraft.paper.world_defaults`（`config/paper-world-defaults.yml`；Paper 各版本键差异大，全部宽松 `any`）。
pub const MINECRAFT_PAPER_WORLD_DEFAULTS_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: server_restart
description: Paper 世界默认配置（config/paper-world-defaults.yml）；Paper 各版本顶层键差异大，已知顶层键均按 any 宽松处理，未知键保留并告警
properties:
  _version:
    type: any
    description: Paper 配置版本标记（通常为整数）
  anticheat:
    type: any
  chunk-loading:
    type: any
  chunk-system:
    type: any
  chunks:
    type: any
  collisions:
    type: any
  command-blocks:
    type: any
  commands:
    type: any
  entities:
    type: any
  environment:
    type: any
  feature-seeds:
    type: any
  fishing-time-range:
    type: any
  fixes:
    type: any
  hopper:
    type: any
  lootables:
    type: any
  maps:
    type: any
  max-growth-height:
    type: any
  misc:
    type: any
  players:
    type: any
  scoreboards:
    type: any
  spawn:
    type: any
  tick-rates:
    type: any
  tick-ratelimiter:
    type: any
  ticking:
    type: any
  timings:
    type: any
  unsupported-settings:
    type: any
  world:
    type: any
"#;

/// `atlas.permission`（MCDR `permission.yml`；YAML 对象，宽松约束）。
///
/// `reload_strategy: none`：写文件不等于运行时生效，由调用方执行 reload/apply。
/// 不设置 `default`：`PermissionFile::default` 的 `user` 是文件缺失时的组件默认值，不是 Schema 默认值，
/// 避免影响 `reset` 语义。
pub const ATLAS_PERMISSION_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
reload_strategy: none
description: MCDR 权限配置（permission.yml）；未知顶层键保留（原样追加）并告警；写文件不等于运行时生效，由调用方 reload/apply
properties:
  default_level:
    type: enum
    enum: [owner, admin, helper, user, guest, "0", "1", "2", "3", "4", 0, 1, 2, 3, 4]
    description: 未命中任何列表时的默认权限等级（名称；兼容 PermissionFile 的数字别名 0..4，写回规范化为名称）
  owner:
    type: array
    items:
      type: string
      optional: false
    description: owner 等级玩家名列表
  admin:
    type: array
    items:
      type: string
      optional: false
    description: admin 等级玩家名列表
  helper:
    type: array
    items:
      type: string
      optional: false
    description: helper 等级玩家名列表
  user:
    type: array
    items:
      type: string
      optional: false
    description: user 等级玩家名列表
  guest:
    type: array
    items:
      type: string
      optional: false
    description: guest 等级玩家名列表
"#;

/// 已知 Minecraft 内置 Config ID（顺序固定；不含 `atlas.permission`——由 `schema_text`/`schema_for`
/// 额外支持，供 builtins 接线调用）。
pub const KNOWN_MINECRAFT_IDS: &[&str] = &[
    "minecraft.server.properties",
    "minecraft.ops",
    "minecraft.whitelist",
    "minecraft.banned_players",
    "minecraft.banned_ips",
    "minecraft.bukkit",
    "minecraft.spigot",
    "minecraft.paper.global",
    "minecraft.paper.world_defaults",
];

/// 已知内置 ID 列表（顺序固定）。
pub fn known_minecraft_ids() -> &'static [&'static str] {
    KNOWN_MINECRAFT_IDS
}

/// 按 Config ID 取 Schema 文本；未知返回 `None`。
///
/// 除 [`known_minecraft_ids`] 外还支持 `atlas.permission`（`atlas.node` / `atlas.node_settings` /
/// `atlas.runtime` 仍由 `builtins::builtin_schema` 负责，不在此映射）。
pub fn schema_text(id: &str) -> Option<&'static str> {
    match id {
        "minecraft.server.properties" => Some(MINECRAFT_SERVER_PROPERTIES_SCHEMA),
        "minecraft.ops" => Some(MINECRAFT_OPS_SCHEMA),
        "minecraft.whitelist" => Some(MINECRAFT_WHITELIST_SCHEMA),
        "minecraft.banned_players" => Some(MINECRAFT_BANNED_PLAYERS_SCHEMA),
        "minecraft.banned_ips" => Some(MINECRAFT_BANNED_IPS_SCHEMA),
        "minecraft.bukkit" => Some(MINECRAFT_BUKKIT_SCHEMA),
        "minecraft.spigot" => Some(MINECRAFT_SPIGOT_SCHEMA),
        "minecraft.paper.global" => Some(MINECRAFT_PAPER_GLOBAL_SCHEMA),
        "minecraft.paper.world_defaults" => Some(MINECRAFT_PAPER_WORLD_DEFAULTS_SCHEMA),
        "atlas.permission" => Some(ATLAS_PERMISSION_SCHEMA),
        _ => None,
    }
}

/// 解析为 `ConfigSchema`；解析失败返回 `None` 并 `eprintln!` 警告（与 `builtins::builtin_schema` 行为一致）。
pub fn schema_for(id: &str) -> Option<ConfigSchema> {
    let text = schema_text(id)?;
    match ConfigSchema::parse_yaml(text) {
        Ok(schema) => Some(schema),
        Err(error) => {
            eprintln!("[config-hub] 内置 Schema `{id}` 解析失败：{error}");
            None
        }
    }
}

/// 相对 workdir 的路径（正斜杠）是否包含 `plugins` 段：`plugins/**` 下的同名文件属于插件自身内容，
/// 不应映射为服务端内置配置。
fn has_plugins_segment(prefix: &str) -> bool {
    prefix.split('/').any(|segment| segment == "plugins")
}

/// 匹配以 `suffix` 结尾且前面为路径边界（空或 `/`）的路径；并排除 `plugins/**` 前缀。
fn ends_with_config_suffix(normalized: &str, suffix: &str) -> bool {
    match normalized.strip_suffix(suffix) {
        Some(prefix) if prefix.is_empty() || prefix.ends_with('/') => !has_plugins_segment(prefix),
        _ => false,
    }
}

/// 由相对 workdir 的路径（正斜杠）映射已知内置 Config ID。
///
/// - 单段文件名（`server.properties`、`ops.json`、`whitelist.json`、`banned-players.json`、
///   `banned-ips.json`、`bukkit.yml`、`spigot.yml`）：按末段匹配，允许前缀（如 `server/server.properties`）。
/// - Paper 配置：必须以 `config/paper-global.yml` / `config/paper-world-defaults.yml` 结尾
///   （如 `config/paper-global.yml`、`server/config/paper-global.yml`）；`plugins/**` 下的同名文件不映射。
/// - 仅映射 Minecraft 已知文件；`atlas.node` / `atlas.permission` 等 Atlas 配置由 builtins/discovery 处理，
///   此处返回 `None`。
pub fn schema_id_for_relative_path(relative_path: &str) -> Option<&'static str> {
    let normalized = relative_path.trim().replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_start_matches('/');

    if ends_with_config_suffix(normalized, "config/paper-global.yml") {
        return Some("minecraft.paper.global");
    }
    if ends_with_config_suffix(normalized, "config/paper-world-defaults.yml") {
        return Some("minecraft.paper.world_defaults");
    }

    let (prefix, basename) = match normalized.rsplit_once('/') {
        Some((prefix, basename)) => (prefix, basename),
        None => ("", normalized),
    };
    if has_plugins_segment(prefix) {
        return None;
    }
    match basename {
        "server.properties" => Some("minecraft.server.properties"),
        "ops.json" => Some("minecraft.ops"),
        "whitelist.json" => Some("minecraft.whitelist"),
        "banned-players.json" => Some("minecraft.banned_players"),
        "banned-ips.json" => Some("minecraft.banned_ips"),
        "bukkit.yml" => Some("minecraft.bukkit"),
        "spigot.yml" => Some("minecraft.spigot"),
        _ => None,
    }
}
