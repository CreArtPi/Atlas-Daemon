//! 节点运行时骨架（M0）：目录布局、配置/权限加载、服务端进程接管与日志→事件派发。
//!
//! 对应《Atlas-MCDR-rust》§3（目录与默认配置）、FR-CFG-01/02、FR-PERM-02、FR-EVT-03/07/08、
//! FR-SRV-01/04 的最小闭环。当前为 M0 骨架：
//! - 目录布局与 `.atlas/` 配置根按 WP-A A-2 裁决落地（`config.yml`、`permission.yml`、`plugins/`、
//!   `config/`、`logs/` 原位；`.atlas/{node.yml,keys,state,cache}` 归节点侧）；
//! - 服务端输出按行解析后派发事件：`mcdr.general_info`（每行）、`mcdr.player_joined` /
//!   `mcdr.player_left` / `mcdr.server_startup`（`handler: vanilla` 时）；
//!   `handler: vanilla` 时还会从 `<player> message` 提取玩家聊天，放入
//!   [`NodeRuntime::take_player_chat`] 队列供控制循环处理 `!!` 游戏内命令（命令输出经 `tell` 回给玩家）；
//!   非命令聊天不新增总线数据项（D31/D42：M0 由模块从节点日志条目提取与中继）；
//! - 阻塞型事件：`mcdr.server_start_pre` 经 [`GateDecider`] 裁决（拒绝返回 [`NodeError::Blocked`] 且不启动
//!   服务端）；`mcdr.server_stop` / `mcdr.mcdr_stop` 由 [`crate::controller::NodeController`]（或调用方的
//!   [`NodeRuntime::check_blocking`]）接入；裁决客户端与链路层在 `atlas-link`；
//! - 插件系统、自定义处理器尚未接入；`run_server` 保留为一次性运行循环（`NodeController` 为长驻控制循环）。

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;

use crate::config::{Config, ConfigError};
use crate::event::events::{
    GENERAL_INFO, PLAYER_JOINED, PLAYER_LEFT, SERVER_START, SERVER_STARTUP, USER_INFO,
};
use crate::event::{DispatchReport, Event, EventBus, EventPayload, Info, InfoSource};
use crate::hub::ConfigHubBridge;
use crate::log::LogLine;
use crate::permission::{PermissionError, PermissionFile};
use crate::process::{ProcessConfig, ProcessSession};

/// 默认 config.yml（MCDR 兼容键名；`server_start_command` 留空，需运维配置后才可启动服务端）。
///
/// 目录布局：Atlas 节点配置在 `<workdir>` 根目录，Minecraft 服务端文件放在 `<workdir>/server/`；
/// 新配置默认 `working_directory: server`，服务端启动命令在 `<workdir>/server/` 下执行。
pub const DEFAULT_CONFIG_YAML: &str = r#"# Atlas 节点默认配置（兼容 MCDR config.yml 结构与键名）
# 配置 schema 版本（FR-EVO-02；缺失视为 0，加载时按版本迁移并备份原文件）
schema_version: 1
# 开发者模式（P30）：仅控制开发工具/调试口是否可用（不授予权限、不降低签名/鉴权/回环等安全要求）；默认 false。
developer_mode: false
handler: vanilla
# 服务端启动命令（必填才能 run）；默认在 working_directory（server/）下执行，直接写 server.jar，不要写 server/server.jar。
# 示例：server_start_command: "java -Xmx2G -jar server.jar nogui"
server_start_command: ""
server_stop_command: stop
# 服务端工作目录：相对路径基于节点工作目录解析；默认 server（即 <workdir>/server，Minecraft 服务端文件放这里）。
# 兼容旧配置：留空 "" 或缺失该键时保持旧行为——继承节点进程当前目录（不自动迁移）。
working_directory: server
plugin_directories:
  - plugins
watchdog_threshold: 10
# 日志条目上报（FR-XS-16 原型；`log.entry@v1`，P1）；流控/截断/隐私过滤见 docs/USAGE.md
log_report:
  enabled: true
  max_line_bytes: 8192
  max_queue: 1000
  rate_per_second: 200
  privacy_filter: false
  batch_size: 16
# 节点自监控（FR-CAP-04）：内存/句柄/磁盘/队列深度超阈值时写日志并上报 node.resources@v1（P2）。
# 阈值 0 = 关闭该项检查；interval_seconds 最小 1。
self_monitor:
  enabled: true
  interval_seconds: 10
  memory_mb: 512
  handles: 4096
  disk_mb: 2048
  queue_depth: 800
# 远程指令滥用防护（FR-XS-25）：按来源的速率限制（令牌桶）与并发上限；0=关闭对应限制。
remote_limits:
  enabled: true
  rate_per_second: 20
  burst: 40
  max_concurrent: 32
# 受限目录文件接口（FR-XS-12 M1 / FR-XS-25）：模块访问节点白名单目录的降级通道（读/列目录/原子写/分片上传）。
# 白名单为空 = 全部拒绝且不上报 file.read@1/file.write@1/file.upload@1 能力；文件请求同时受 remote_limits 限流。
file_interface:
  enabled: true
  allowed_roots: []          # 节点侧白名单根目录（绝对路径或相对 <workdir>；空 = 全部拒绝）
  max_read_bytes: 524288     # 单次读取上限（字节；默认 512 KiB）
  max_write_bytes: 524288    # 单次写入上限（字节；默认 512 KiB）
  chunk_size: 262144         # 分片大小上限（字节；默认 256 KiB）
  max_upload_bytes: 67108864 # 分片上传总大小上限（字节；默认 64 MiB）
  max_concurrent: 2          # 同时活跃分片上传会话上限（0 = 不限）
  upload_idle_timeout_seconds: 600
# Configuration Hub（Phase 1；`config_hub.*` 可选，缺失按默认值；远程配置默认关闭，最小权限）。
# 详见 docs/CONFIG_HUB.md / docs/USAGE.md。
config_hub:
  max_file_bytes: 2097152
  history_keep: 200
  backup_keep: 20
  require_backup: true
  unvalidated_write: false
  max_lock_wait_ms: 2000
  audit_dry_run: true
  discovery:
    extra_roots: []
    max_files: 300
    max_depth: 6
  watch:
    enabled: true
    interval_seconds: 2
  reload:
    auto_restart: false
    auto_reload: false
  remote:
    enabled: false
    allow_write: false
    allow_secret: false
    allow_protected: false
    allowed_categories: []
    allowed_ids: []
# 模块长期不可达时的自治模式（FR-XS-23）：心跳阈值 + 不可达超过阈值后进入自治模式（0=不进入）。
autonomy:
  enabled: true
  offline_downgrade_seconds: 300
  heartbeat_interval_seconds: 10
  heartbeat_degraded_seconds: 30
  heartbeat_offline_seconds: 90
"#;

/// `.atlas/node.yml` 默认内容（节点侧配置；当前含节点本地日志保留 `node_logs:` 段，CAP-02 原型）。
pub const NODE_YML_PLACEHOLDER: &str = r#"# Atlas 节点侧配置（.atlas/node.yml）；可手工维护，缺失项按默认值处理。
# 配置 schema 版本（FR-EVO-02）
schema_version: 1
# 节点本地日志保留（CAP-02 原型）：时间（retention_days）与容量（max_storage_mb，硬约束）双阈值；
# 单文件上限 max_file_mb 触发同日轮转。配置键为节点侧 `node_logs.*`，与模块侧 `log.*` 无关。
node_logs:
  enabled: true
  retention_days: 7
  max_storage_mb: 64
  max_file_mb: 16
"#;

#[derive(Debug)]
pub enum NodeError {
    Io(std::io::Error),
    Process(std::io::Error),
    Config(ConfigError),
    Permission(PermissionError),
    MissingServerCommand,
    Migration(String),
    Layout(String),
    Hub(String),
    Blocked(String),
    UnknownBlockingEvent(String),
}

impl fmt::Display for NodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeError::Io(e) => write!(f, "io error: {e}"),
            NodeError::Process(e) => write!(f, "process error: {e}"),
            NodeError::Config(e) => write!(f, "config error: {e}"),
            NodeError::Permission(e) => write!(f, "permission error: {e}"),
            NodeError::Migration(message) => write!(f, "config migration error: {message}"),
            NodeError::Layout(message) => write!(f, "layout error: {message}"),
            NodeError::Hub(message) => write!(f, "config hub error: {message}"),
            NodeError::MissingServerCommand => {
                write!(
                    f,
                    "config.yml: `server_start_command` is empty; set it before running"
                )
            }
            NodeError::Blocked(event) => write!(f, "blocking event `{event}` was denied"),
            NodeError::UnknownBlockingEvent(event) => {
                write!(f, "`{event}` is not a blocking event")
            }
        }
    }
}

impl std::error::Error for NodeError {}

impl From<std::io::Error> for NodeError {
    fn from(value: std::io::Error) -> Self {
        NodeError::Io(value)
    }
}

impl From<ConfigError> for NodeError {
    fn from(value: ConfigError) -> Self {
        NodeError::Config(value)
    }
}

impl From<PermissionError> for NodeError {
    fn from(value: PermissionError) -> Self {
        NodeError::Permission(value)
    }
}

/// 阻塞型事件名（§7.2）。
pub const BLOCKING_SERVER_START_PRE: &str = "mcdr.server_start_pre";
pub const BLOCKING_SERVER_STOP: &str = "mcdr.server_stop";
pub const BLOCKING_MCDR_STOP: &str = "mcdr.mcdr_stop";

/// 阻塞型事件裁决入口（由上层链路/裁决客户端注入）。
pub trait GateDecider {
    /// 返回 `true` 允许放行；`false` 拒绝。`now_ms` 为调用方时钟（Unix 毫秒）。
    fn decide(&mut self, event: &str, context: &str, now_ms: u64) -> bool;
}

/// 默认裁决器：一律放行。
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysAllow;

impl GateDecider for AlwaysAllow {
    fn decide(&mut self, _event: &str, _context: &str, _now_ms: u64) -> bool {
        true
    }
}

/// 节点工作目录布局（按 WP-A A-2 裁决：MCDR 文件原位，`.atlas/` 放节点侧自有文件）。
#[derive(Debug, Clone)]
pub struct Layout {
    workdir: PathBuf,
}

impl Layout {
    pub fn new(workdir: impl Into<PathBuf>) -> Self {
        Self {
            workdir: workdir.into(),
        }
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub fn config_yml(&self) -> PathBuf {
        self.workdir.join("config.yml")
    }

    pub fn permission_yml(&self) -> PathBuf {
        self.workdir.join("permission.yml")
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.workdir.join("plugins")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.workdir.join("config")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.workdir.join("logs")
    }

    pub fn atlas_dir(&self) -> PathBuf {
        self.workdir.join(".atlas")
    }

    pub fn node_yml(&self) -> PathBuf {
        self.atlas_dir().join("node.yml")
    }

    pub fn keys_dir(&self) -> PathBuf {
        self.atlas_dir().join("keys")
    }

    pub fn state_dir(&self) -> PathBuf {
        self.atlas_dir().join("state")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.atlas_dir().join("cache")
    }

    /// Minecraft 服务端工作目录（`<workdir>/server`；`init` 自动创建，不覆盖已有内容）。
    pub fn server_dir(&self) -> PathBuf {
        self.workdir.join("server")
    }

    /// 建立目录与缺失的默认文件；不覆盖已存在文件。
    ///
    /// 额外创建 `<workdir>/server/`（Minecraft 服务端目录）：若该路径已存在但不是目录，返回明确错误且不覆盖；
    /// 已存在目录保持原样（不改权限/不删除其中任何文件）；新建目录时尽量设置 0755（Unix）。
    pub fn ensure(&self) -> Result<(), NodeError> {
        let server_dir = self.server_dir();
        // 冲突预检：在任何写入之前完成，避免部分初始化。
        if fs::symlink_metadata(&server_dir).is_ok() && !server_dir.is_dir() {
            return Err(NodeError::Layout(format!(
                "`{}` 已存在但不是目录（不会覆盖；请先移走该文件/链接，或改用其他工作目录）",
                server_dir.display()
            )));
        }
        let server_existed = server_dir.is_dir();
        for dir in [
            self.workdir.clone(),
            self.plugins_dir(),
            self.config_dir(),
            self.logs_dir(),
            self.atlas_dir(),
            self.keys_dir(),
            self.state_dir(),
            self.cache_dir(),
            server_dir.clone(),
        ] {
            fs::create_dir_all(dir)?;
        }
        // 仅新建的 server/ 尝试 0755（已存在目录保持原样）；Windows 忽略权限位。
        #[cfg(unix)]
        if !server_existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&server_dir, fs::Permissions::from_mode(0o755));
        }
        let _ = server_existed;
        if !self.config_yml().exists() {
            fs::write(self.config_yml(), DEFAULT_CONFIG_YAML)?;
        }
        if !self.permission_yml().exists() {
            fs::write(self.permission_yml(), PermissionFile::default().to_yaml())?;
        }
        if !self.node_yml().exists() {
            fs::write(self.node_yml(), NODE_YML_PLACEHOLDER)?;
        }
        Ok(())
    }
}

/// 初始化节点工作目录（供 CLI `init` 与首次启动使用）。
pub fn init_layout(workdir: impl Into<PathBuf>) -> Result<Layout, NodeError> {
    let layout = Layout::new(workdir);
    layout.ensure()?;
    Ok(layout)
}

/// 补齐配置缺失默认键；**旧配置缺失 `working_directory` 时不补入新默认 `server`**（保持“继承进程 cwd”兼容）。
///
/// 说明：旧配置（缺少 `working_directory`）与显式 `working_directory: ""` 都保持原有行为；
/// 仅新 `init` 生成的配置含 `working_directory: server`。
pub fn fill_config_defaults(config: &mut Config) -> Result<bool, ConfigError> {
    let mut defaults = Config::parse(DEFAULT_CONFIG_YAML)?;
    if config.get("working_directory").is_none() {
        defaults.remove("working_directory");
    }
    Ok(config.fill_defaults(&defaults))
}

/// 从服务端日志中提取的一条玩家聊天（`handler: vanilla` 时的 `<player> message`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerChat {
    pub player: String,
    pub message: String,
}

/// 解析 vanilla 玩家聊天行：`<player> message`（无消息时接受 `<player>`）。
pub fn parse_player_chat(message: &str) -> Option<(String, String)> {
    let trimmed = message.trim_start();
    let rest = trimmed.strip_prefix('<')?;
    let (player, text) = match rest.split_once("> ") {
        Some((player, text)) => (player, text),
        None => (rest.strip_suffix('>')?, ""),
    };
    let player = player.trim();
    if player.is_empty() || player.contains('<') || player.contains('>') {
        return None;
    }
    Some((player.to_owned(), text.to_owned()))
}

/// 节点运行时：配置、权限、事件总线与服务端进程接管。
pub struct NodeRuntime {
    pub layout: Layout,
    pub config: Config,
    pub permissions: PermissionFile,
    pub bus: EventBus,
    pending_chat: Vec<PlayerChat>,
    /// 当前在线玩家（由 `vanilla` 处理器的 joined/left 行维护；供节点状态上报/查询）。
    online_players: BTreeSet<String>,
    /// Phase 2：旧配置写路径桥（`config.yml`/`permission.yml` 经 ConfigService 写入）；`None` = 旧文件写回。
    config_backend: Option<Arc<dyn ConfigHubBridge>>,
    /// 最近一次装载/成功写入时 `atlas.permission` 的 Hub revision。整文档写回必须以此做 CAS，
    /// 防止用启动时缓存的旧权限覆盖 `config refresh` 已采纳的外部新版本。
    permission_revision: Option<u64>,
}

fn merge_report(total: &mut DispatchReport, part: DispatchReport) {
    total.delivered += part.delivered;
    total.failed += part.failed;
    total.cancelled |= part.cancelled;
}

fn player_suffix(message: &str, suffix: &str) -> Option<String> {
    let trimmed = message.trim_end();
    let name = trimmed.strip_suffix(suffix)?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn is_server_startup(message: &str) -> bool {
    message.trim().starts_with("Done (") && message.contains("For help, type")
}

impl NodeRuntime {
    /// 构造服务端启动配置：`server_start_command`（shell 形态）+ 可选 `working_directory`
    /// （相对路径基于 `<workdir>`；新配置默认 `server` → `<workdir>/server`；空/缺失 = 继承进程 cwd）
    /// （相对路径按节点工作目录解析；留空/缺失时继承节点进程当前目录，保持既有行为）。
    pub fn server_process_config(&self) -> ProcessConfig {
        let command = self
            .config
            .get_str("server_start_command")
            .unwrap_or("")
            .trim()
            .to_owned();
        let mut config = ProcessConfig::shell(command);
        if let Some(dir) = self.config.get_str("working_directory") {
            let dir = dir.trim();
            if !dir.is_empty() {
                let path = Path::new(dir);
                let resolved = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    self.layout.workdir().join(path)
                };
                config = config.cwd(resolved);
            }
        }
        config
    }

    /// 加载工作目录：建立缺失目录与默认文件，解析 `config.yml`（补齐默认键并写回）与 `permission.yml`。
    pub fn load(workdir: impl Into<PathBuf>) -> Result<Self, NodeError> {
        let layout = init_layout(workdir)?;
        // FR-EVO-02：配置 schema 版本迁移（备份 + 原子替换；失败不破坏原文件）。
        crate::migration::migrate_node_files(layout.workdir()).map_err(NodeError::Migration)?;
        let config_text = fs::read_to_string(layout.config_yml())?;
        let mut config = Config::parse(&config_text)?;
        if fill_config_defaults(&mut config)? {
            fs::write(layout.config_yml(), config.to_yaml())?;
        }
        let permission_text = fs::read_to_string(layout.permission_yml())?;
        let permissions = PermissionFile::parse(&permission_text)?;
        Ok(Self {
            layout,
            config,
            permissions,
            bus: EventBus::new(),
            pending_chat: Vec::new(),
            online_players: BTreeSet::new(),
            config_backend: None,
            permission_revision: None,
        })
    }

    /// Phase 2：带 Configuration Hub 桥接的加载（`atlas-cli run/cmd` 使用）。
    ///
    /// - 迁移仍先执行；`config.yml` 缺失默认键通过 Hub 补齐（保留注释/原子写/历史/审计）；
    /// - 读取 `permission.yml`；启动装载完成后调用桥接的 `mark_startup_applied`（服务端尚未启动，
    ///   节点配置视为已装载；不把写文件当服务端生效）；
    /// - 后续 `!!atlas permission`/`permission_set`/`perm.apply`/`reload config` 写入经桥接走 ConfigService。
    pub fn load_with_config_backend(
        workdir: impl Into<PathBuf>,
        backend: Arc<dyn ConfigHubBridge>,
    ) -> Result<Self, NodeError> {
        let layout = init_layout(workdir)?;
        crate::migration::migrate_node_files(layout.workdir()).map_err(NodeError::Migration)?;
        let config_text = backend.prepare_node_config().map_err(NodeError::Hub)?;
        let config = Config::parse(&config_text)?;
        let (permission_text, permission_revision) =
            backend.read_permission_snapshot().map_err(NodeError::Hub)?;
        let permissions = PermissionFile::parse(&permission_text)?;
        let runtime = Self {
            layout,
            config,
            permissions,
            bus: EventBus::new(),
            pending_chat: Vec::new(),
            online_players: BTreeSet::new(),
            config_backend: Some(backend.clone()),
            permission_revision,
        };
        // 启动装载：清 pending 并标记 atlas.node applied（失败不阻止启动；下一次写/审计可见）。
        let _ = backend.mark_startup_applied();
        Ok(runtime)
    }

    /// 旧配置写路径桥（存在时 `persist_permission_text`/`prepare_config_text` 走 Hub）。
    pub fn config_backend(&self) -> Option<&Arc<dyn ConfigHubBridge>> {
        self.config_backend.as_ref()
    }

    /// 写回权限文件全文：有 Hub 桥时经 ConfigService（原子写/历史/审计）；否则旧 `fs::write`。
    pub fn persist_permission_text(
        &mut self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String> {
        match self.config_backend.clone() {
            Some(backend) => {
                let revision = backend.write_permission_checked(
                    text,
                    actor,
                    principal,
                    source,
                    self.permission_revision,
                )?;
                self.permission_revision = revision;
                Ok(())
            }
            None => {
                fs::write(self.layout.permission_yml(), text).map_err(|error| error.to_string())
            }
        }
    }

    /// 原子读取权限原文和 revision；旧式无桥运行时返回 `None` revision。
    pub fn read_permission_snapshot(&self) -> Result<(String, Option<u64>), String> {
        match &self.config_backend {
            Some(backend) => backend.read_permission_snapshot(),
            None => Ok((
                fs::read_to_string(self.layout.permission_yml())
                    .map_err(|error| error.to_string())?,
                None,
            )),
        }
    }

    /// 在成功装载一份权限快照后更新 Hub 基线，使下一次整文档写回基于刚装载的版本。
    pub fn adopt_permission_revision(&mut self, revision: Option<u64>) {
        if self.config_backend.is_some() {
            self.permission_revision = revision;
        }
    }

    /// 读取并（经 Hub）补齐 `config.yml` 缺失默认键，返回最终文本；不覆盖已有值。
    pub fn prepare_config_text(&self) -> Result<String, String> {
        match &self.config_backend {
            Some(backend) => backend.prepare_node_config(),
            None => {
                let path = self.layout.config_yml();
                let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
                let mut config = Config::parse(&text).map_err(|error| error.to_string())?;
                if fill_config_defaults(&mut config).map_err(|error| error.to_string())? {
                    let rendered = config.to_yaml();
                    fs::write(&path, rendered.as_bytes()).map_err(|error| error.to_string())?;
                    Ok(rendered)
                } else {
                    Ok(text)
                }
            }
        }
    }

    /// 读取权限文件文本（优先经 Hub 适配器，保持与 `atlas.permission` 一致）。
    pub fn read_permission_text(&self) -> Result<String, String> {
        match &self.config_backend {
            // 显式 reload 必须重新读磁盘，不能只读 ConfigService 启动时的内存快照。
            Some(backend) => backend.read_permission(),
            None => fs::read_to_string(self.layout.permission_yml()).map_err(|e| e.to_string()),
        }
    }

    /// `!!atlas reload config` 后通知 Hub：无待重启变更时标记 applied（有待重启则保留）。
    pub fn mark_node_config_reloaded(&self) -> Result<(), String> {
        match &self.config_backend {
            Some(backend) => backend.mark_node_config_reloaded(),
            None => Ok(()),
        }
    }

    /// 取走自上次调用以来提取的玩家聊天（供控制循环处理 `!!` 游戏内命令）。
    pub fn take_player_chat(&mut self) -> Vec<PlayerChat> {
        std::mem::take(&mut self.pending_chat)
    }

    /// 处理一行服务端输出：派发 `mcdr.general_info`，并按 `handler` 解析玩家进出、服务端启动完成与玩家聊天。
    pub fn dispatch_server_line(&mut self, line: &LogLine) -> DispatchReport {
        let mut report = DispatchReport::default();
        let info = Info {
            raw: line.raw.clone(),
            source: InfoSource::Server,
            player: None,
            message: line.message.clone(),
        };
        merge_report(
            &mut report,
            self.bus
                .dispatch(&Event::new(GENERAL_INFO, EventPayload::Info(info.clone()))),
        );

        let handler = self.config.get_str("handler").unwrap_or("vanilla");
        if handler != "vanilla" {
            return report;
        }

        if let Some(name) = player_suffix(&line.message, " joined the game") {
            self.online_players.insert(name.clone());
            merge_report(
                &mut report,
                self.bus
                    .dispatch(&Event::new(PLAYER_JOINED, EventPayload::Player { name })),
            );
        } else if let Some(name) = player_suffix(&line.message, " left the game") {
            self.online_players.remove(&name);
            merge_report(
                &mut report,
                self.bus
                    .dispatch(&Event::new(PLAYER_LEFT, EventPayload::Player { name })),
            );
        }
        if is_server_startup(&line.message) {
            merge_report(
                &mut report,
                self.bus
                    .dispatch(&Event::new(SERVER_STARTUP, EventPayload::Info(info))),
            );
        }
        // 玩家聊天：入队供控制循环路由游戏内 `!!` 命令；非命令聊天不新增总线数据项（D31/D42）。
        if let Some((player, message)) = parse_player_chat(&line.message) {
            self.pending_chat.push(PlayerChat { player, message });
        }
        report
    }

    /// 当前在线玩家（按名字排序；来自 `vanilla` 处理器解析的 joined/left 行）。
    pub fn online_players(&self) -> Vec<String> {
        self.online_players.iter().cloned().collect()
    }

    /// 当前在线玩家数。
    pub fn online_player_count(&self) -> usize {
        self.online_players.len()
    }

    /// 处理一行控制台输入：派发 `mcdr.user_info`（用户来源）。
    pub fn dispatch_console_line(&mut self, raw: &str) -> DispatchReport {
        self.bus
            .dispatch(&Event::new(USER_INFO, EventPayload::Info(Info::user(raw))))
    }

    /// 启动 `server_start_command` 对应的服务端进程，逐行派发事件，等待进程退出。
    ///
    /// 等价于使用 [`AlwaysAllow`] 调用 [`NodeRuntime::run_server_with_gate`]。
    pub fn run_server(&mut self) -> Result<ExitStatus, NodeError> {
        let mut gate = AlwaysAllow;
        self.run_server_with_gate(&mut gate, 0)
    }

    /// 带阻塞型事件裁决的启动：启动前以 `mcdr.server_start_pre` 询问 `gate`，被拒绝则返回
    /// [`NodeError::Blocked`] 且不启动服务端；放行后照常启动、派发事件并等待退出。
    pub fn run_server_with_gate(
        &mut self,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Result<ExitStatus, NodeError> {
        let command = self
            .config
            .get_str("server_start_command")
            .unwrap_or("")
            .trim()
            .to_owned();
        if command.is_empty() {
            return Err(NodeError::MissingServerCommand);
        }
        let context = format!("server_start_command={command}");
        self.check_blocking(BLOCKING_SERVER_START_PRE, &context, gate, now_ms)?;
        let config = self.server_process_config();
        let mut session = ProcessSession::spawn(&config).map_err(NodeError::Process)?;
        self.bus
            .dispatch(&Event::new(SERVER_START, EventPayload::None));

        while let Some(pipe_line) = session.next_line() {
            let _ = pipe_line.stream;
            self.dispatch_server_line(&pipe_line.line);
        }
        session.wait().map_err(NodeError::Process)
    }

    /// 检查一个阻塞型事件：放行返回 `Ok(())`，拒绝返回 [`NodeError::Blocked`]；
    /// 事件名不是三个阻塞型事件之一时返回 [`NodeError::UnknownBlockingEvent`]。
    ///
    /// 当前原型没有长驻控制循环；调用方在发起停止服务端（`mcdr.server_stop`）或退出节点
    /// （`mcdr.mcdr_stop`）之前调用本方法接入裁决。
    pub fn check_blocking(
        &mut self,
        event: &str,
        context: &str,
        gate: &mut dyn GateDecider,
        now_ms: u64,
    ) -> Result<(), NodeError> {
        if !matches!(
            event,
            BLOCKING_SERVER_START_PRE | BLOCKING_SERVER_STOP | BLOCKING_MCDR_STOP
        ) {
            return Err(NodeError::UnknownBlockingEvent(event.to_owned()));
        }
        if gate.decide(event, context, now_ms) {
            Ok(())
        } else {
            Err(NodeError::Blocked(event.to_owned()))
        }
    }
}
