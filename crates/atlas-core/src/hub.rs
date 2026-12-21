//! Phase 2：旧配置写路径（`config.yml` / `permission.yml`）到 Configuration Hub 的桥接接口。
//!
//! 设计约束：`atlas-core` 不能依赖 `atlas-config`（后者依赖前者，会形成环）。因此核心层只定义
//! 最小桥接 trait；由 `atlas-cli` 用 `ConfigService` 实现并注入（`NodeRuntime::load_with_config_backend`）。
//! 未注入桥接时（核心单测/嵌入方直接 `NodeRuntime::load`）保持旧的文件读写行为，便于回归对照。

use crate::command::CommandSource;

/// 旧路径桥接：写 `config.yml` / `permission.yml` 时交给 Hub（原子写/校验/历史/审计）；
/// 调用方已经完成旧权限语义检查（`permission.write`、控制台 owner 等），桥接层以受信任 `System`
/// 身份写入并保留原 actor/principal/source 供审计/事件使用。
pub trait ConfigHubBridge: Send + Sync {
    /// 读取 `config.yml` 并补齐缺失默认键（保留注释/格式），返回补齐后的文本；不覆盖已有值。
    /// 注意：旧配置缺失 `working_directory` 时不补入新默认 `server`（与 `fill_config_defaults` 一致）。
    fn prepare_node_config(&self) -> Result<String, String>;

    /// 写入 `config.yml` 整文档文本（Hub 校验/历史/审计/原子写）。返回错误信息（不落盘时）。
    fn write_node_config(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String>;

    /// 写入 `permission.yml` 整文档文本（保留 `PermissionFile::to_yaml()` 的格式/头部元数据）。
    fn write_permission(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String>;

    /// 带乐观并发校验的整文档写入：仅当 Hub 中 `atlas.permission` 的 revision 仍为
    /// `expected_revision` 时落盘，并返回本次提交后的 revision。默认实现保持旧桥接兼容，
    /// 但无法提供并发保护；Hub 实现必须覆盖。
    fn write_permission_checked(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
        expected_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let _ = expected_revision;
        self.write_permission(text, actor, principal, source)?;
        Ok(self.permission_revision())
    }

    /// 当前 `atlas.permission` revision（若有）。
    fn permission_revision(&self) -> Option<u64> {
        None
    }

    /// 原子读取权限文本及其对应 revision，避免“读文本后再查 revision”之间被外部修改穿透。
    fn read_permission_snapshot(&self) -> Result<(String, Option<u64>), String> {
        Ok((self.read_permission()?, self.permission_revision()))
    }

    /// 读取 `permission.yml` 当前文本（用于 `!!atlas reload permission`）。
    fn read_permission(&self) -> Result<String, String>;

    /// 节点侧 `!!atlas reload config` 完成后的应用状态提示（无待重启变更时标记 applied；有 pending_restart 则保留）。
    fn mark_node_config_reloaded(&self) -> Result<(), String>;

    /// 节点启动装载 `config.yml` 完成（服务端尚未启动）：清 pending 并标记 applied。
    fn mark_startup_applied(&self) -> Result<(), String>;

    /// 当前 `atlas.node` revision（若有）。
    fn node_config_revision(&self) -> Option<u64>;
}

/// 旧路径来源 → 审计 `(actor, principal, source)` 映射（不改变权限语义）。
pub fn legacy_identity(source: &CommandSource) -> (String, String, String) {
    match source {
        CommandSource::Console => (
            "console".to_owned(),
            "atlas:owner".to_owned(),
            "console".to_owned(),
        ),
        CommandSource::Player(name) => (
            format!("player:{name}"),
            format!("atlas:player:{name}"),
            "console".to_owned(),
        ),
        CommandSource::Plugin(id) => (
            format!("plugin:{id}"),
            format!("atlas:plugin:{id}"),
            format!("plugin:{id}"),
        ),
        CommandSource::Remote { principal } => (
            "module".to_owned(),
            format!("atlas:module/{principal}"),
            "remote".to_owned(),
        ),
    }
}
