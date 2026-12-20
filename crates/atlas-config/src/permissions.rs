//! 配置权限模型：Principal、权限常量、`config_grants`、保护 ID/secret/只读与远程策略。
//!
//! 权限设计（Phase 0 §3.11）：
//! - 旧 `config.read`/`config.write` 仅覆盖 `plugin.<自身 id>.config`；
//! - 新细粒度权限按类别/专用 ID/操作；保护 ID（atlas.permission / atlas.node / atlas.node_settings /
//!   atlas.runtime）不能被 grants 覆盖；secret 字段需 `config.secret.read/write`；
//! - 远程 Principal：节点本地策略（`RemoteConfigPolicy`）是硬边界，请求 `scope` 只能进一步收紧；
//!   `asserted` 仅审计/展示，不提升权限。

use crate::document::ConfigCategory;
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::registry::{ConfigEntry, ConfigId};
use crate::value::{path_matches_pattern, ConfigPath};

pub const CONFIG_REGISTRY_READ: &str = "config.registry.read";
pub const CONFIG_MINECRAFT_READ: &str = "config.minecraft.read";
pub const CONFIG_MINECRAFT_WRITE: &str = "config.minecraft.write";
pub const CONFIG_SERVER_PROPERTIES_READ: &str = "config.server_properties.read";
pub const CONFIG_SERVER_PROPERTIES_WRITE: &str = "config.server_properties.write";
pub const CONFIG_PERMISSIONS_READ: &str = "config.permissions.read";
pub const CONFIG_PERMISSIONS_WRITE: &str = "config.permissions.write";
pub const CONFIG_MOD_READ: &str = "config.mod.read";
pub const CONFIG_MOD_WRITE: &str = "config.mod.write";
pub const CONFIG_PLUGIN_READ: &str = "config.plugin.read";
pub const CONFIG_PLUGIN_WRITE: &str = "config.plugin.write";
pub const CONFIG_ATLAS_READ: &str = "config.atlas.read";
pub const CONFIG_ATLAS_WRITE: &str = "config.atlas.write";
pub const CONFIG_SECRET_READ: &str = "config.secret.read";
pub const CONFIG_SECRET_WRITE: &str = "config.secret.write";
pub const CONFIG_RELOAD: &str = "config.reload";
pub const CONFIG_APPLY: &str = "config.apply";
pub const CONFIG_ROLLBACK: &str = "config.rollback";
pub const CONFIG_HISTORY_READ: &str = "config.history.read";
pub const CONFIG_WATCH: &str = "config.watch";
pub const LEGACY_CONFIG_READ: &str = "config.read";
pub const LEGACY_CONFIG_WRITE: &str = "config.write";

/// 新增配置权限清单（供 manifest/文档/测试使用；旧 18 项权限保持兼容）。
pub const CONFIG_HUB_PERMISSIONS: [&str; 20] = [
    CONFIG_REGISTRY_READ,
    CONFIG_MINECRAFT_READ,
    CONFIG_MINECRAFT_WRITE,
    CONFIG_SERVER_PROPERTIES_READ,
    CONFIG_SERVER_PROPERTIES_WRITE,
    CONFIG_PERMISSIONS_READ,
    CONFIG_PERMISSIONS_WRITE,
    CONFIG_MOD_READ,
    CONFIG_MOD_WRITE,
    CONFIG_PLUGIN_READ,
    CONFIG_PLUGIN_WRITE,
    CONFIG_ATLAS_READ,
    CONFIG_ATLAS_WRITE,
    CONFIG_SECRET_READ,
    CONFIG_SECRET_WRITE,
    CONFIG_RELOAD,
    CONFIG_APPLY,
    CONFIG_ROLLBACK,
    CONFIG_HISTORY_READ,
    CONFIG_WATCH,
];

/// 调用身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigPrincipal {
    /// 控制台/本地 CLI 操作者（owner；审计仍记录）。
    Console,
    Plugin {
        id: String,
        permissions: Vec<String>,
        grants: Vec<ConfigGrant>,
    },
    /// 管理模块远程调用：`module_session` 来自既有链路会话；`asserted` 为模块声明的用户/角色
    /// （仅审计/展示，不提升权限）；`scopes` 为请求声明的权限名（None=未提供，按节点策略）。
    Remote {
        module_session: String,
        asserted: Option<String>,
        scopes: Option<Vec<String>>,
    },
    /// 节点内部（watcher / 后台维护）。
    System,
}

impl ConfigPrincipal {
    pub fn plugin(
        id: impl Into<String>,
        permissions: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        ConfigPrincipal::Plugin {
            id: id.into(),
            permissions: permissions.into_iter().map(Into::into).collect(),
            grants: Vec::new(),
        }
    }

    pub fn plugin_with_grants(
        id: impl Into<String>,
        permissions: impl IntoIterator<Item = impl Into<String>>,
        grants: Vec<ConfigGrant>,
    ) -> Self {
        ConfigPrincipal::Plugin {
            id: id.into(),
            permissions: permissions.into_iter().map(Into::into).collect(),
            grants,
        }
    }

    pub fn remote(
        module_session: impl Into<String>,
        asserted: Option<String>,
        scopes: Option<Vec<String>>,
    ) -> Self {
        ConfigPrincipal::Remote {
            module_session: module_session.into(),
            asserted,
            scopes,
        }
    }

    pub fn is_console(&self) -> bool {
        matches!(self, ConfigPrincipal::Console)
    }
}

/// `config_grants` 条目：按 Config ID + 路径模式授予读/写（Phase 3 由 manifest 解析）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigGrant {
    pub config_id: String,
    /// 读路径模式（`*` 全部；`foo.*` 等）；空 = 不授予读。
    pub read: Vec<String>,
    /// 写路径模式；空 = 不授予写。
    pub write: Vec<String>,
}

impl ConfigGrant {
    pub fn new(config_id: impl Into<String>, read: Vec<String>, write: Vec<String>) -> Self {
        Self {
            config_id: config_id.into(),
            read,
            write,
        }
    }
}

/// 远程配置访问节点策略（`config_hub.remote.*`；默认关闭/最小权限）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfigPolicy {
    pub enabled: bool,
    pub allow_write: bool,
    pub allow_secret: bool,
    pub allow_protected: bool,
    /// 空 = 不限制类别（非空时仅允许列出的类别）。
    pub allowed_categories: Vec<String>,
    /// 空 = 不限制 ID（非空时仅允许列出的 ID）。
    pub allowed_ids: Vec<String>,
}

impl Default for RemoteConfigPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_write: false,
            allow_secret: false,
            allow_protected: false,
            allowed_categories: Vec::new(),
            allowed_ids: Vec::new(),
        }
    }
}

/// 配置操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigOperation {
    List,
    Describe,
    Read,
    Validate,
    Diff,
    History,
    Write,
    Backup,
    Rollback,
    Reload,
    Apply,
    Watch,
    Register,
    Unregister,
    SetSchema,
}

impl ConfigOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigOperation::List => "list",
            ConfigOperation::Describe => "describe",
            ConfigOperation::Read => "get",
            ConfigOperation::Validate => "validate",
            ConfigOperation::Diff => "diff",
            ConfigOperation::History => "history",
            ConfigOperation::Write => "write",
            ConfigOperation::Backup => "backup",
            ConfigOperation::Rollback => "rollback",
            ConfigOperation::Reload => "reload",
            ConfigOperation::Apply => "apply",
            ConfigOperation::Watch => "watch",
            ConfigOperation::Register => "register",
            ConfigOperation::Unregister => "unregister",
            ConfigOperation::SetSchema => "set_schema",
        }
    }
}

fn category_read_perms(
    id: &ConfigId,
    entry: &ConfigEntry,
    principal_plugin_id: Option<&str>,
) -> Vec<String> {
    if id.is_protected() {
        return match id.as_str() {
            "atlas.permission" => vec![CONFIG_PERMISSIONS_READ.to_owned()],
            "atlas.runtime" => vec![CONFIG_ATLAS_READ.to_owned()],
            _ => vec![CONFIG_ATLAS_READ.to_owned()],
        };
    }
    match &entry.category {
        ConfigCategory::Minecraft | ConfigCategory::Discovered => {
            let mut perms = vec![CONFIG_MINECRAFT_READ.to_owned()];
            if id.as_str() == "minecraft.server.properties" {
                perms.push(CONFIG_SERVER_PROPERTIES_READ.to_owned());
            }
            perms
        }
        ConfigCategory::Mod => vec![CONFIG_MOD_READ.to_owned()],
        ConfigCategory::Plugin => {
            let mut perms = vec![CONFIG_PLUGIN_READ.to_owned()];
            if let (Some(owner), Some(plugin)) = (id.plugin_owner(), principal_plugin_id) {
                if owner == plugin {
                    perms.push(LEGACY_CONFIG_READ.to_owned());
                }
            }
            perms
        }
        ConfigCategory::Atlas => vec![CONFIG_ATLAS_READ.to_owned()],
        ConfigCategory::Custom(name) => vec![format!("config.{name}.read")],
    }
}

fn category_write_perms(
    id: &ConfigId,
    entry: &ConfigEntry,
    principal_plugin_id: Option<&str>,
) -> Vec<String> {
    if id.is_protected() {
        return match id.as_str() {
            "atlas.permission" => vec![CONFIG_PERMISSIONS_WRITE.to_owned()],
            "atlas.runtime" => Vec::new(), // 运行时只读
            _ => vec![CONFIG_ATLAS_WRITE.to_owned()],
        };
    }
    match &entry.category {
        ConfigCategory::Minecraft | ConfigCategory::Discovered => {
            let mut perms = vec![CONFIG_MINECRAFT_WRITE.to_owned()];
            if id.as_str() == "minecraft.server.properties" {
                perms.push(CONFIG_SERVER_PROPERTIES_WRITE.to_owned());
            }
            perms
        }
        ConfigCategory::Mod => vec![CONFIG_MOD_WRITE.to_owned()],
        ConfigCategory::Plugin => {
            let mut perms = vec![CONFIG_PLUGIN_WRITE.to_owned()];
            if let (Some(owner), Some(plugin)) = (id.plugin_owner(), principal_plugin_id) {
                if owner == plugin {
                    perms.push(LEGACY_CONFIG_WRITE.to_owned());
                }
            }
            perms
        }
        ConfigCategory::Atlas => vec![CONFIG_ATLAS_WRITE.to_owned()],
        ConfigCategory::Custom(name) => vec![format!("config.{name}.write")],
    }
}

/// 判断 principal 是否拥有任一候选权限（仅插件语义；远程用 scope 另行处理）。
fn plugin_has_any(permissions: &[String], candidates: &[String]) -> bool {
    candidates
        .iter()
        .any(|candidate| permissions.iter().any(|perm| perm == candidate))
}

fn plugin_grants_cover(
    grants: &[ConfigGrant],
    id: &ConfigId,
    paths: &[ConfigPath],
    write: bool,
) -> bool {
    if id.is_protected() {
        return false;
    }
    let matching: Vec<&ConfigGrant> = grants
        .iter()
        .filter(|grant| grant.config_id == id.as_str())
        .collect();
    if matching.is_empty() {
        return false;
    }
    let patterns: Vec<&str> = matching
        .iter()
        .flat_map(|grant| {
            if write {
                grant.write.iter().map(String::as_str).collect::<Vec<_>>()
            } else {
                grant.read.iter().map(String::as_str).collect::<Vec<_>>()
            }
        })
        .collect();
    if patterns.is_empty() {
        return false;
    }
    if paths.is_empty() || paths.iter().all(|path| path.is_root()) {
        return patterns
            .iter()
            .any(|pattern| *pattern == "*" || *pattern == "**");
    }
    paths.iter().all(|path| {
        patterns
            .iter()
            .any(|pattern| path_matches_pattern(pattern, path))
    })
}

fn secret_required_for_paths(entry: &ConfigEntry, paths: &[ConfigPath], write: bool) -> bool {
    let Some(schema) = &entry.schema else {
        return false;
    };
    if paths.is_empty() {
        return false;
    }
    paths.iter().any(|path| {
        if write {
            schema.write_requires_secret(path)
        } else {
            schema.read_requires_secret(path)
        }
    })
}

fn operation_required_perms(
    operation: ConfigOperation,
    entry: &ConfigEntry,
    principal_plugin_id: Option<&str>,
    paths: &[ConfigPath],
) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    match operation {
        ConfigOperation::List | ConfigOperation::Describe => {
            groups.push(vec![CONFIG_REGISTRY_READ.to_owned()]);
        }
        ConfigOperation::Read | ConfigOperation::Validate | ConfigOperation::Diff => {
            groups.push(category_read_perms(&entry.id, entry, principal_plugin_id));
            if secret_required_for_paths(entry, paths, false) {
                groups.push(vec![CONFIG_SECRET_READ.to_owned()]);
            }
        }
        ConfigOperation::History => {
            groups.push(vec![CONFIG_REGISTRY_READ.to_owned()]);
            groups.push(vec![CONFIG_HISTORY_READ.to_owned()]);
            groups.push(category_read_perms(&entry.id, entry, principal_plugin_id));
        }
        ConfigOperation::Write | ConfigOperation::Backup => {
            // 写整个含 secret 字段的文档时也必须 secret.write（paths 为空/root 由 service 传入 root）
            let effective_paths: Vec<ConfigPath>;
            let paths_ref: &[ConfigPath] = if paths.is_empty() {
                effective_paths = vec![ConfigPath::root()];
                &effective_paths
            } else {
                paths
            };
            groups.push(category_write_perms(&entry.id, entry, principal_plugin_id));
            if secret_required_for_paths(entry, paths_ref, true) {
                groups.push(vec![CONFIG_SECRET_WRITE.to_owned()]);
            }
        }
        ConfigOperation::Rollback => {
            groups.push(vec![CONFIG_ROLLBACK.to_owned()]);
            groups.push(category_write_perms(&entry.id, entry, principal_plugin_id));
            if secret_required_for_paths(entry, &[ConfigPath::root()], true) {
                groups.push(vec![CONFIG_SECRET_WRITE.to_owned()]);
            }
        }
        ConfigOperation::Reload => {
            groups.push(vec![CONFIG_RELOAD.to_owned()]);
            groups.push(category_read_perms(&entry.id, entry, principal_plugin_id));
        }
        ConfigOperation::Apply => {
            groups.push(vec![CONFIG_APPLY.to_owned()]);
            groups.push(category_write_perms(&entry.id, entry, principal_plugin_id));
        }
        ConfigOperation::Watch => {
            groups.push(vec![CONFIG_WATCH.to_owned()]);
            groups.push(category_read_perms(&entry.id, entry, principal_plugin_id));
        }
        ConfigOperation::Register | ConfigOperation::Unregister | ConfigOperation::SetSchema => {}
    }
    groups
}

fn check_remote(
    policy: &RemoteConfigPolicy,
    entry: &ConfigEntry,
    operation: ConfigOperation,
    scopes: &Option<Vec<String>>,
    groups: &[Vec<String>],
    secret_read: bool,
    secret_write: bool,
) -> ConfigResult<()> {
    let deny = |message: &str| {
        Err(ConfigError::new(
            ConfigErrorCode::ConfigPermissionDenied,
            message.to_owned(),
        ))
    };
    if !policy.enabled {
        return deny("远程配置接口未启用（config_hub.remote.enabled=false）");
    }
    if !policy.allowed_ids.is_empty()
        && !policy.allowed_ids.iter().any(|id| id == entry.id.as_str())
    {
        return deny("配置 ID 不在远程允许列表（config_hub.remote.allowed_ids）");
    }
    if !policy.allowed_categories.is_empty()
        && !policy
            .allowed_categories
            .iter()
            .any(|category| category == entry.category.as_str())
    {
        return deny("配置类别不在远程允许列表（config_hub.remote.allowed_categories）");
    }
    let is_write = matches!(
        operation,
        ConfigOperation::Write
            | ConfigOperation::Backup
            | ConfigOperation::Rollback
            | ConfigOperation::Reload
            | ConfigOperation::Apply
            | ConfigOperation::SetSchema
    );
    if is_write && !policy.allow_write {
        return deny("远程配置写入未启用（config_hub.remote.allow_write=false）");
    }
    if entry.id.is_protected() && !policy.allow_protected {
        return deny("远程配置访问受保护配置需 config_hub.remote.allow_protected=true");
    }
    if (secret_read || secret_write) && !policy.allow_secret {
        return deny("远程配置访问 secret 字段需 config_hub.remote.allow_secret=true");
    }
    if let Some(scopes) = scopes {
        for group in groups {
            if !group
                .iter()
                .any(|required| scopes.iter().any(|scope| scope == required))
            {
                return deny(&format!(
                    "远程请求 scope 缺少所需权限（需要其一：{}）",
                    group.join(" / ")
                ));
            }
        }
    } else if is_write {
        // 未提供 scope 的写请求：要求节点策略显式允许写；仍受类别/ID/保护/secret 限制。
        // （节点策略 allow_write 已检查；保留以明确语义。）
    }
    Ok(())
}

/// 统一权限判定：不通过返回 `CONFIG_PERMISSION_DENIED`。
pub fn authorize(
    principal: &ConfigPrincipal,
    remote_policy: &RemoteConfigPolicy,
    entry: &ConfigEntry,
    operation: ConfigOperation,
    paths: &[ConfigPath],
) -> ConfigResult<()> {
    if matches!(
        principal,
        ConfigPrincipal::Console | ConfigPrincipal::System
    ) {
        return Ok(());
    }
    let plugin_id = match principal {
        ConfigPrincipal::Plugin { id, .. } => Some(id.as_str()),
        _ => None,
    };
    let groups = operation_required_perms(operation, entry, plugin_id, paths);
    match principal {
        ConfigPrincipal::Console | ConfigPrincipal::System => Ok(()),
        ConfigPrincipal::Plugin {
            permissions,
            grants,
            ..
        } => {
            if matches!(
                operation,
                ConfigOperation::Register
                    | ConfigOperation::Unregister
                    | ConfigOperation::SetSchema
            ) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigPermissionDenied,
                    "插件不允许注册/注销配置或修改 Schema（仅本地 owner/适配器）",
                ));
            }
            for group in &groups {
                let allowed_by_perm = plugin_has_any(permissions, group);
                let is_category_group = group.iter().any(|perm| {
                    perm.starts_with("config.minecraft.")
                        || perm.starts_with("config.mod.")
                        || perm.starts_with("config.plugin.")
                        || perm.starts_with("config.atlas.")
                        || perm.starts_with("config.permissions.")
                        || perm.starts_with("config.server_properties.")
                        || perm == LEGACY_CONFIG_READ
                        || perm == LEGACY_CONFIG_WRITE
                        || perm.starts_with("config.")
                            && !perm.starts_with("config.secret.")
                            && !matches!(
                                perm.as_str(),
                                CONFIG_REGISTRY_READ
                                    | CONFIG_RELOAD
                                    | CONFIG_APPLY
                                    | CONFIG_ROLLBACK
                                    | CONFIG_HISTORY_READ
                                    | CONFIG_WATCH
                            )
                });
                let write_group = matches!(
                    operation,
                    ConfigOperation::Write | ConfigOperation::Backup | ConfigOperation::Rollback
                ) && group
                    .iter()
                    .any(|perm| perm.ends_with(".write") || perm == LEGACY_CONFIG_WRITE);
                let allowed_by_grant = is_category_group
                    && !group
                        .iter()
                        .any(|perm| perm == CONFIG_SECRET_READ || perm == CONFIG_SECRET_WRITE)
                    && plugin_grants_cover(grants, &entry.id, paths, write_group);
                if !allowed_by_perm && !allowed_by_grant {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigPermissionDenied,
                        format!(
                            "插件 `{}` 缺少配置权限（需要其一：{}）",
                            plugin_id.unwrap_or("?"),
                            group.join(" / ")
                        ),
                    ));
                }
            }
            Ok(())
        }
        ConfigPrincipal::Remote { scopes, .. } => {
            if matches!(
                operation,
                ConfigOperation::Register
                    | ConfigOperation::Unregister
                    | ConfigOperation::SetSchema
            ) {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigPermissionDenied,
                    "远程调用不允许注册/注销配置或修改 Schema",
                ));
            }
            let secret_read = secret_required_for_paths(entry, paths, false);
            let secret_write = secret_required_for_paths(entry, paths, true)
                || (matches!(
                    operation,
                    ConfigOperation::Write | ConfigOperation::Apply | ConfigOperation::Rollback
                ) && paths.is_empty());
            check_remote(
                remote_policy,
                entry,
                operation,
                scopes,
                &groups,
                secret_read,
                secret_write,
            )
        }
        ConfigPrincipal::Console | ConfigPrincipal::System => Ok(()),
    }
}

/// 是否允许读取 secret 值（用于脱敏决策；不通过不报错，而是返回脱敏后的值）。
pub fn may_read_secret(
    principal: &ConfigPrincipal,
    remote_policy: &RemoteConfigPolicy,
    entry: &ConfigEntry,
    path: &ConfigPath,
) -> bool {
    if matches!(
        principal,
        ConfigPrincipal::Console | ConfigPrincipal::System
    ) {
        return true;
    }
    let required = entry
        .schema
        .as_ref()
        .map(|schema| schema.read_requires_secret(path))
        .unwrap_or(false);
    if !required {
        return true;
    }
    match principal {
        ConfigPrincipal::Plugin { permissions, .. } => {
            permissions.iter().any(|perm| perm == CONFIG_SECRET_READ)
        }
        ConfigPrincipal::Remote { scopes, .. } => {
            remote_policy.enabled
                && remote_policy.allow_secret
                && match scopes {
                    Some(scopes) => scopes.iter().any(|scope| scope == CONFIG_SECRET_READ),
                    None => true,
                }
        }
        ConfigPrincipal::Console | ConfigPrincipal::System => true,
    }
}

/// 发现/元数据查询（`config discover`）授权：Console/System 全量；插件需 `config.registry.read`；
/// 远程需启用且（若提供 scope）包含 `config.registry.read`。发现结果不授予写权限；远程调用方仍需按候选逐项过滤。
pub fn authorize_discovery(
    principal: &ConfigPrincipal,
    remote_policy: &RemoteConfigPolicy,
) -> ConfigResult<()> {
    match principal {
        ConfigPrincipal::Console | ConfigPrincipal::System => Ok(()),
        ConfigPrincipal::Plugin { permissions, .. } => {
            if permissions.iter().any(|perm| perm == CONFIG_REGISTRY_READ) {
                Ok(())
            } else {
                Err(ConfigError::new(
                    ConfigErrorCode::ConfigPermissionDenied,
                    "配置发现需要 config.registry.read 权限",
                ))
            }
        }
        ConfigPrincipal::Remote { scopes, .. } => {
            if !remote_policy.enabled {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigPermissionDenied,
                    "远程配置接口未启用（config_hub.remote.enabled=false）",
                ));
            }
            if let Some(scopes) = scopes {
                if !scopes.iter().any(|scope| scope == CONFIG_REGISTRY_READ) {
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigPermissionDenied,
                        "远程配置发现需要 scope 包含 config.registry.read",
                    ));
                }
            }
            Ok(())
        }
    }
}

/// 是否可查看 secret 字段的值（用于整文档/对象返回时的脱敏决策；不报错）。
pub fn may_read_secret_fields(
    principal: &ConfigPrincipal,
    remote_policy: &RemoteConfigPolicy,
    entry: &ConfigEntry,
) -> bool {
    let _ = entry;
    match principal {
        ConfigPrincipal::Console | ConfigPrincipal::System => true,
        ConfigPrincipal::Plugin { permissions, .. } => {
            permissions.iter().any(|perm| perm == CONFIG_SECRET_READ)
        }
        ConfigPrincipal::Remote { scopes, .. } => {
            remote_policy.enabled
                && remote_policy.allow_secret
                && match scopes {
                    Some(scopes) => scopes.iter().any(|scope| scope == CONFIG_SECRET_READ),
                    None => true,
                }
        }
    }
}

/// 判断 principal 是否拥有配置级写权限（用于「整体允许写」的粗判；详细见 `authorize`）。
pub fn may_write(
    principal: &ConfigPrincipal,
    remote_policy: &RemoteConfigPolicy,
    entry: &ConfigEntry,
    paths: &[ConfigPath],
) -> bool {
    authorize(
        principal,
        remote_policy,
        entry,
        ConfigOperation::Write,
        paths,
    )
    .is_ok()
}

/// 配置/测试辅助：列出某 principal 需要的权限组（错误信息/文档用）。
pub fn required_permissions_for(
    entry: &ConfigEntry,
    operation: ConfigOperation,
    paths: &[ConfigPath],
    plugin_id: Option<&str>,
) -> Vec<Vec<String>> {
    operation_required_perms(operation, entry, plugin_id, paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{ConfigFormat, ConfigSource};
    use crate::registry::{ConfigCapabilities, ConfigEntry, ConfigPermissions, RegistrationOrigin};
    use crate::schema::ConfigSchema;

    fn entry(id: &str, category: ConfigCategory, schema: Option<ConfigSchema>) -> ConfigEntry {
        ConfigEntry {
            id: ConfigId::parse(id).unwrap(),
            name: id.to_owned(),
            description: None,
            category,
            format: ConfigFormat::Yaml,
            source: ConfigSource::Virtual {
                provider: "test".to_owned(),
            },
            schema,
            capabilities: ConfigCapabilities::standard(true),
            permissions: ConfigPermissions::default(),
            revision: 1,
            applied_revision: None,
            pending_apply: None,
            status: crate::document::ConfigStatus::Ready,
            content_hash: "x".to_owned(),
            file_fingerprint: None,
            registered_by: RegistrationOrigin::Builtin,
            last_error: None,
            disabled: false,
        }
    }

    fn server_schema() -> ConfigSchema {
        ConfigSchema::parse_yaml(
            "schema_version: 1\ntype: object\nadditional_properties: true\nproperties:\n  motd: { type: string }\n  api_token: { type: string, secret: true }\n",
        )
        .unwrap()
    }

    #[test]
    fn plugin_legacy_permissions_are_scoped_to_own_config() {
        let schema = server_schema();
        let own = entry("plugin.demo.config", ConfigCategory::Plugin, None);
        let other = entry("plugin.other.config", ConfigCategory::Plugin, None);
        let minecraft = entry(
            "minecraft.server.properties",
            ConfigCategory::Minecraft,
            Some(schema),
        );
        let demo = ConfigPrincipal::plugin("demo", vec!["config.read", "config.write"]);
        assert!(authorize(
            &demo,
            &RemoteConfigPolicy::default(),
            &own,
            ConfigOperation::Read,
            &[]
        )
        .is_ok());
        assert!(authorize(
            &demo,
            &RemoteConfigPolicy::default(),
            &own,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        assert!(authorize(
            &demo,
            &RemoteConfigPolicy::default(),
            &other,
            ConfigOperation::Read,
            &[]
        )
        .is_err());
        assert!(authorize(
            &demo,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[]
        )
        .is_err());
        // 无 config.registry.read 不能 list/describe
        assert!(authorize(
            &demo,
            &RemoteConfigPolicy::default(),
            &own,
            ConfigOperation::Describe,
            &[]
        )
        .is_err());
        // 细粒度类别权限：minecraft.read
        let reader = ConfigPrincipal::plugin("demo", vec![CONFIG_MINECRAFT_READ.to_owned()]);
        assert!(authorize(
            &reader,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[]
        )
        .is_ok());
        let err = authorize(
            &reader,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[ConfigPath::parse("api_token").unwrap()],
        )
        .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
        // grants 按 Config ID + 路径授权
        let granted = ConfigPrincipal::plugin_with_grants(
            "demo",
            Vec::<String>::new(),
            vec![ConfigGrant::new(
                "minecraft.server.properties",
                vec!["motd".to_owned()],
                vec!["motd".to_owned()],
            )],
        );
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[ConfigPath::parse("motd").unwrap()]
        )
        .is_ok());
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[ConfigPath::parse("api_token").unwrap()]
        )
        .is_err());
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Write,
            &[ConfigPath::parse("motd").unwrap()]
        )
        .is_ok());
    }

    #[test]
    fn protected_ids_require_specific_permissions() {
        let schema = server_schema();
        let permission = entry("atlas.permission", ConfigCategory::Atlas, None);
        let node = entry("atlas.node", ConfigCategory::Atlas, Some(schema));
        let runtime = entry("atlas.runtime", ConfigCategory::Atlas, None);
        // 普通 config.write 不能写 permission.yml / config.yml
        let generic = ConfigPrincipal::plugin(
            "demo",
            vec![
                "config.write".to_owned(),
                "config.minecraft.write".to_owned(),
            ],
        );
        assert!(authorize(
            &generic,
            &RemoteConfigPolicy::default(),
            &permission,
            ConfigOperation::Read,
            &[]
        )
        .is_err());
        assert!(authorize(
            &generic,
            &RemoteConfigPolicy::default(),
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_err());
        assert!(authorize(
            &generic,
            &RemoteConfigPolicy::default(),
            &node,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_err());
        // grants 不能覆盖保护 ID
        let granted = ConfigPrincipal::plugin_with_grants(
            "demo",
            Vec::<String>::new(),
            vec![ConfigGrant::new(
                "atlas.permission",
                vec!["*".to_owned()],
                vec!["*".to_owned()],
            )],
        );
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_err());
        // 专用权限
        let perm_admin = ConfigPrincipal::plugin(
            "demo",
            vec![
                CONFIG_PERMISSIONS_READ.to_owned(),
                CONFIG_PERMISSIONS_WRITE.to_owned(),
            ],
        );
        assert!(authorize(
            &perm_admin,
            &RemoteConfigPolicy::default(),
            &permission,
            ConfigOperation::Read,
            &[]
        )
        .is_ok());
        assert!(authorize(
            &perm_admin,
            &RemoteConfigPolicy::default(),
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        let atlas_admin = ConfigPrincipal::plugin(
            "demo",
            vec![
                CONFIG_ATLAS_READ.to_owned(),
                CONFIG_ATLAS_WRITE.to_owned(),
                CONFIG_SECRET_WRITE.to_owned(),
            ],
        );
        assert!(authorize(
            &atlas_admin,
            &RemoteConfigPolicy::default(),
            &node,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        assert!(authorize(
            &atlas_admin,
            &RemoteConfigPolicy::default(),
            &runtime,
            ConfigOperation::Read,
            &[]
        )
        .is_ok());
        assert!(authorize(
            &atlas_admin,
            &RemoteConfigPolicy::default(),
            &runtime,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_err());
    }

    #[test]
    fn remote_policy_is_local_hard_boundary_with_scope_narrowing() {
        let schema = server_schema();
        let minecraft = entry(
            "minecraft.server.properties",
            ConfigCategory::Minecraft,
            Some(schema),
        );
        let permission = entry("atlas.permission", ConfigCategory::Atlas, None);
        let disabled = RemoteConfigPolicy::default();
        let remote = ConfigPrincipal::remote("session-1", Some("user:alice".to_owned()), None);
        let err =
            authorize(&remote, &disabled, &minecraft, ConfigOperation::Read, &[]).unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
        // 启用后默认只读；scope 可进一步收紧
        let read_only = RemoteConfigPolicy {
            enabled: true,
            ..RemoteConfigPolicy::default()
        };
        assert!(authorize(&remote, &read_only, &minecraft, ConfigOperation::Read, &[]).is_ok());
        let scoped = ConfigPrincipal::remote(
            "session-1",
            Some("user:alice".to_owned()),
            Some(vec![CONFIG_SERVER_PROPERTIES_READ.to_owned()]),
        );
        assert!(authorize(&scoped, &read_only, &minecraft, ConfigOperation::Read, &[]).is_ok());
        let empty_scope = ConfigPrincipal::remote("session-1", None, Some(Vec::new()));
        assert!(authorize(
            &empty_scope,
            &read_only,
            &minecraft,
            ConfigOperation::Read,
            &[]
        )
        .is_err());
        // 写需 allow_write + scope
        let err = authorize(
            &remote,
            &read_only,
            &minecraft,
            ConfigOperation::Write,
            &[ConfigPath::root()],
        )
        .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
        let writable = RemoteConfigPolicy {
            enabled: true,
            allow_write: true,
            ..RemoteConfigPolicy::default()
        };
        let motd = ConfigPath::parse("motd").unwrap();
        // 写非 secret 字段：allow_write 即可（写整个含 secret 的文档还需 secret.write）
        assert!(authorize(
            &remote,
            &writable,
            &minecraft,
            ConfigOperation::Write,
            &[motd.clone()]
        )
        .is_ok());
        assert!(authorize(
            &remote,
            &writable,
            &minecraft,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_err());
        let write_scope = ConfigPrincipal::remote(
            "session-1",
            None,
            Some(vec![CONFIG_MINECRAFT_WRITE.to_owned()]),
        );
        assert!(authorize(
            &write_scope,
            &writable,
            &minecraft,
            ConfigOperation::Write,
            &[motd.clone()]
        )
        .is_ok());
        let read_scope = ConfigPrincipal::remote(
            "session-1",
            None,
            Some(vec![CONFIG_MINECRAFT_READ.to_owned()]),
        );
        assert!(authorize(
            &read_scope,
            &writable,
            &minecraft,
            ConfigOperation::Write,
            &[motd.clone()]
        )
        .is_err());
        // secret 字段：需要 allow_secret + secret scope
        let secret_path = ConfigPath::parse("api_token").unwrap();
        let err = authorize(
            &remote,
            &writable,
            &minecraft,
            ConfigOperation::Read,
            &[secret_path.clone()],
        )
        .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
        let secret_ok = RemoteConfigPolicy {
            enabled: true,
            allow_write: true,
            allow_secret: true,
            ..RemoteConfigPolicy::default()
        };
        assert!(authorize(
            &remote,
            &secret_ok,
            &minecraft,
            ConfigOperation::Read,
            &[secret_path.clone()]
        )
        .is_ok());
        let secret_scope = ConfigPrincipal::remote(
            "session-1",
            None,
            Some(vec![
                CONFIG_MINECRAFT_READ.to_owned(),
                CONFIG_SECRET_READ.to_owned(),
            ]),
        );
        assert!(authorize(
            &secret_scope,
            &secret_ok,
            &minecraft,
            ConfigOperation::Read,
            &[secret_path.clone()]
        )
        .is_ok());
        // 保护 ID：需 allow_protected + config.permissions.write
        let err = authorize(
            &remote,
            &writable,
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()],
        )
        .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigPermissionDenied, "{err}");
        let protected = RemoteConfigPolicy {
            enabled: true,
            allow_write: true,
            allow_protected: true,
            ..RemoteConfigPolicy::default()
        };
        assert!(authorize(
            &remote,
            &protected,
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        let protected_scope = ConfigPrincipal::remote(
            "session-1",
            None,
            Some(vec![CONFIG_PERMISSIONS_WRITE.to_owned()]),
        );
        assert!(authorize(
            &protected_scope,
            &protected,
            &permission,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        // 远程不能注册/修改 Schema
        assert!(authorize(
            &remote,
            &protected,
            &permission,
            ConfigOperation::Register,
            &[]
        )
        .is_err());
        assert!(authorize(
            &remote,
            &protected,
            &permission,
            ConfigOperation::SetSchema,
            &[]
        )
        .is_err());
    }

    #[test]
    fn wildcard_grants_and_mode_helpers() {
        let schema = server_schema();
        let minecraft = entry(
            "minecraft.server.properties",
            ConfigCategory::Minecraft,
            Some(schema),
        );
        let granted = ConfigPrincipal::plugin_with_grants(
            "demo",
            vec![CONFIG_SECRET_WRITE.to_owned()],
            vec![ConfigGrant::new(
                "minecraft.server.properties",
                vec!["*".to_owned()],
                vec!["*".to_owned()],
            )],
        );
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Read,
            &[]
        )
        .is_ok());
        assert!(authorize(
            &granted,
            &RemoteConfigPolicy::default(),
            &minecraft,
            ConfigOperation::Write,
            &[ConfigPath::root()]
        )
        .is_ok());
        assert!(
            may_read_secret_fields(&granted, &RemoteConfigPolicy::default(), &minecraft) == false
        );
        let secret_reader = ConfigPrincipal::plugin("demo", vec![CONFIG_SECRET_READ.to_owned()]);
        assert!(may_read_secret_fields(
            &secret_reader,
            &RemoteConfigPolicy::default(),
            &minecraft
        ));
        assert!(may_read_secret_fields(
            &ConfigPrincipal::Console,
            &RemoteConfigPolicy::default(),
            &minecraft
        ));
        assert!(!may_read_secret_fields(
            &ConfigPrincipal::remote("s", None, Some(Vec::new())),
            &RemoteConfigPolicy::default(),
            &minecraft
        ));
    }
}
