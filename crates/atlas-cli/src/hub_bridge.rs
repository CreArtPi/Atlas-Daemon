//! Phase 2：`atlas-core::hub::ConfigHubBridge` 的 CLI 实现（旧写路径收口到 ConfigService）。
//!
//! - `cmd_run` / `cmd_builtin` 启动时创建 `ConfigService` + `QueueAuditSink`（主循环/命令末尾统一落审计，
//!   保证单一 `AuditLog` 写者与哈希链顺序）；
//! - `prepare_node_config` 补齐缺失默认键（保留注释/格式/原子写/历史/审计）；
//! - `!!atlas permission`/`permission_set`/`!!atlas reload config`/`perm.apply@v1` 写入经本桥接走 Hub；
//! - 旧权限语义/返回消息/文件格式保持不变；桥接以受信任 `System` 身份写入并携带原 actor/principal/source 审计。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::audit::AuditLog;
use crate::link::PermissionPayload;
use atlas_config::audit::{ConfigAuditRecord, ConfigAuditSink};
use atlas_config::service::{ApplyMode, ConfigContext, ConfigService};
use atlas_config::ConfigError;
use atlas_core::config::{Config, ConfigValue};
use atlas_core::hub::ConfigHubBridge;
use atlas_core::permission::{PermissionFile, PermissionLevel, PermissionMeta};

/// 缓冲式审计 sink：主循环/命令末尾统一刷入现有 `AuditLog`（避免多实例并发写哈希链）。
#[derive(Debug, Default)]
pub struct QueueAuditSink {
    records: Mutex<Vec<ConfigAuditRecord>>,
}

impl QueueAuditSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn drain(&self) -> Vec<ConfigAuditRecord> {
        self.records
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// 把排队记录刷入 `AuditLog`（保持入队顺序）；返回写入条数。
    pub fn flush_into(&self, audit_log: &mut AuditLog) -> usize {
        let records = self.drain();
        let count = records.len();
        for record in records {
            audit_log.record_traced(
                &record.source,
                &record.actor,
                &record.principal,
                &record.action,
                &record.target,
                &record.result,
                &record.event_id,
                &record.trace_id,
            );
        }
        count
    }
}

impl ConfigAuditSink for QueueAuditSink {
    fn record(&self, record: ConfigAuditRecord) {
        if let Ok(mut guard) = self.records.lock() {
            guard.push(record);
        }
    }
}

/// CLI 侧 Hub 桥：持有 ConfigService（共享句柄）。
pub struct AtlasConfigBridge {
    service: ConfigService,
    workdir: PathBuf,
}

impl AtlasConfigBridge {
    pub fn new(service: ConfigService, workdir: impl Into<PathBuf>) -> Self {
        Self {
            service,
            workdir: workdir.into(),
        }
    }

    pub fn service(&self) -> &ConfigService {
        &self.service
    }

    /// `permission.yml` 写入（保留 PermissionFile 渲染的格式/头部元数据）。
    pub fn write_permission_text(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String> {
        self.write_permission_text_checked(text, actor, principal, source, None)
            .map(|_| ())
    }

    /// 带 revision 校验的权限原文写入，返回提交后的 revision。
    pub fn write_permission_text_checked(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
        expected_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let ctx = ConfigContext::legacy(actor, principal, source);
        self.service
            .apply_text(&ctx, "atlas.permission", text, expected_revision, false)
            .map(|result| result.revision)
            .map_err(|error| error.to_string())
    }

    /// 原子读取权限原文和 revision（来自 ConfigService 同一份状态快照）。
    pub fn read_permission_snapshot(&self) -> Result<(String, Option<u64>), String> {
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        self.service
            .read_raw_text(&ctx, "atlas.permission")
            .map(|(text, revision)| (text, Some(revision)))
            .map_err(|error| error.to_string())
    }

    /// 旧 `perm.apply@v1` 的 Hub 写入：保留既有派生元数据/未知字段/默认等级，只覆盖五个等级列表；
    /// 原子写/历史/审计由 ConfigService 完成。
    pub fn apply_permission_push(
        &self,
        payload: &PermissionPayload,
        write_time: i64,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), (&'static str, String)> {
        let path = self.workdir.join("permission.yml");
        let existed = path.exists();
        let (current_text, expected_revision) = if existed {
            self.read_permission_snapshot().map_err(|error| {
                (
                    "NP.node.write_failed",
                    format!("读取现有 permission.yml 失败：{error}"),
                )
            })?
        } else {
            (String::new(), None)
        };
        let mut file = if existed {
            PermissionFile::parse(&current_text).map_err(|error| {
                (
                    "NP.node.write_failed",
                    format!("现有 permission.yml 解析失败（无法保留现有配置）：{error}"),
                )
            })?
        } else {
            PermissionFile::default()
        };
        for level in PermissionLevel::ALL {
            let names = match level {
                PermissionLevel::Owner => &payload.owner,
                PermissionLevel::Admin => &payload.admin,
                PermissionLevel::Helper => &payload.helper,
                PermissionLevel::User => &payload.user,
                PermissionLevel::Guest => &payload.guest,
            };
            *file.list_mut(level) = names.clone();
        }
        file.derived = Some(PermissionMeta {
            source: "module".to_owned(),
            version: payload.version.clone(),
            write_time,
        });
        let yaml = file.to_yaml();
        self.write_permission_text_checked(&yaml, actor, principal, source, expected_revision)
            .map(|_| ())
            .map_err(|reason| ("NP.node.write_failed", reason))
    }
}

fn legacy_error(error: ConfigError) -> String {
    error.to_string()
}

/// 收集默认配置中相对当前配置缺失的路径（与 `fill_config_defaults` 语义一致：旧配置缺 `working_directory`
/// 时不补入新默认 `server`；已有映射递归补齐缺失子键）。
fn collect_missing_defaults(
    defaults: &Config,
    current: &Config,
    prefix: &str,
    out: &mut Vec<(String, ConfigValue)>,
) {
    for key in defaults.keys() {
        let path = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(default_value) = defaults.get(&path) else {
            continue;
        };
        match current.get(&path) {
            None => out.push((path, default_value.clone())),
            Some(ConfigValue::Map(_)) if matches!(default_value, ConfigValue::Map(_)) => {
                collect_missing_defaults(defaults, current, &path, out);
            }
            _ => {}
        }
    }
}

impl ConfigHubBridge for AtlasConfigBridge {
    fn prepare_node_config(&self) -> Result<String, String> {
        let path = self.workdir.join("config.yml");
        let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
        let current = Config::parse(&text).map_err(|error| error.to_string())?;
        let mut defaults = Config::parse(atlas_core::node::DEFAULT_CONFIG_YAML)
            .map_err(|error| error.to_string())?;
        if current.get("working_directory").is_none() {
            defaults.remove("working_directory");
        }
        let mut missing: Vec<(String, ConfigValue)> = Vec::new();
        collect_missing_defaults(&defaults, &current, "", &mut missing);
        if missing.is_empty() {
            return Ok(text);
        }
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        let mut items: Vec<(atlas_config::value::ConfigPath, ConfigValue)> = Vec::new();
        for (path, value) in missing {
            let parsed =
                atlas_config::value::ConfigPath::parse(&path).map_err(|error| error.to_string())?;
            items.push((parsed, value));
        }
        // 补齐默认键走 Hub（保留注释/未知键、原子写、历史/审计；一次 patch 一个 revision）。
        self.service
            .patch(&ctx, "atlas.node", &items, None, false)
            .map_err(legacy_error)?;
        let updated = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
        // 确认补齐后仍可由旧 Config 解析（值语义不变）。
        Config::parse(&updated).map_err(|error| error.to_string())?;
        Ok(updated)
    }

    fn write_node_config(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String> {
        let ctx = ConfigContext::legacy(actor, principal, source);
        self.service
            .apply_text(&ctx, "atlas.node", text, None, false)
            .map(|_| ())
            .map_err(legacy_error)
    }

    fn write_permission(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
    ) -> Result<(), String> {
        self.write_permission_text(text, actor, principal, source)
    }

    fn write_permission_checked(
        &self,
        text: &str,
        actor: &str,
        principal: &str,
        source: &str,
        expected_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        self.write_permission_text_checked(text, actor, principal, source, expected_revision)
    }

    fn permission_revision(&self) -> Option<u64> {
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        self.service
            .describe(&ctx, "atlas.permission")
            .ok()
            .map(|entry| entry.revision)
    }

    fn read_permission_snapshot(&self) -> Result<(String, Option<u64>), String> {
        AtlasConfigBridge::read_permission_snapshot(self)
    }

    fn read_permission(&self) -> Result<String, String> {
        std::fs::read_to_string(self.workdir.join("permission.yml"))
            .map_err(|error| error.to_string())
    }

    fn mark_node_config_reloaded(&self) -> Result<(), String> {
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        let entry = self
            .service
            .describe(&ctx, "atlas.node")
            .map_err(legacy_error)?;
        match entry.pending_apply.as_ref().map(|pending| pending.as_str()) {
            Some("restart") => {
                // 节点侧 reload config 不会重启服务端；保留待重启状态，等待显式重启/apply。
                Ok(())
            }
            Some("reload") => self
                .service
                .mark_applied(&ctx, "atlas.node", ApplyMode::Reload)
                .map(|_| ())
                .map_err(legacy_error),
            _ => {
                // 无待重启：节点侧已重新装载 config.yml（handler/日志/节点侧选项等）；标记 applied。
                self.service
                    .mark_applied(&ctx, "atlas.node", ApplyMode::Startup)
                    .map(|_| ())
                    .map_err(legacy_error)
            }
        }
    }

    fn mark_startup_applied(&self) -> Result<(), String> {
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        self.service
            .mark_applied(&ctx, "atlas.node", ApplyMode::Startup)
            .map(|_| ())
            .map_err(legacy_error)
    }

    fn node_config_revision(&self) -> Option<u64> {
        let ctx = ConfigContext::console();
        self.service
            .describe(&ctx, "atlas.node")
            .ok()
            .map(|entry| entry.revision)
    }
}

/// 启动 helper：确保布局/迁移后打开 Hub 服务并返回审计队列 + 桥。
/// 调用方负责在 `run`/`cmd` 末尾把 `QueueAuditSink` 刷入 `AuditLog`。
pub fn open_hub_bridge(
    workdir: &Path,
) -> Result<(Arc<AtlasConfigBridge>, Arc<QueueAuditSink>), String> {
    let layout = atlas_core::node::init_layout(workdir).map_err(|error| error.to_string())?;
    atlas_core::migration::migrate_node_files(layout.workdir())
        .map_err(|error| format!("配置迁移失败：{error}"))?;
    let audit_queue = Arc::new(QueueAuditSink::new());
    let service = ConfigService::open(
        layout.workdir(),
        Arc::clone(&audit_queue) as Arc<dyn ConfigAuditSink>,
    )
    .map_err(|error| format!("初始化 Configuration Hub 失败：{error}"))?;
    let bridge = Arc::new(AtlasConfigBridge::new(service, layout.workdir()));
    Ok((bridge, audit_queue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::node::NodeRuntime;

    fn temp_workdir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-hub-bridge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn permission_write_back_rejects_stale_runtime_revision_and_recovers_after_reload() {
        let dir = temp_workdir("cas");
        let (bridge, _audit) = open_hub_bridge(&dir).expect("open hub bridge");
        let mut runtime = NodeRuntime::load_with_config_backend(&dir, bridge.clone())
            .expect("load runtime with hub");
        let (initial_text, initial_revision) =
            runtime.read_permission_snapshot().expect("snapshot");
        assert!(
            initial_revision.is_some(),
            "hub-backed runtime must track revision"
        );
        assert_eq!(runtime.permissions.default_level, PermissionLevel::User);

        // 模拟 ConfigService.refresh 已采纳外部手改的新版权限（revision 前进）。
        let mut external = PermissionFile::parse(&initial_text).expect("parse initial");
        external.default_level = PermissionLevel::Helper;
        let external_yaml = external.to_yaml();
        std::fs::write(dir.join("permission.yml"), &external_yaml).expect("external edit");
        let ctx = ConfigContext::legacy("system", "atlas:node", "system");
        bridge
            .service()
            .refresh(&ctx)
            .expect("refresh external edit");

        // runtime 内存仍持有启动时的旧权限；旧写回必须被 CAS 拒绝，不能覆盖外部手改。
        let mut stale = PermissionFile::parse(&initial_text).expect("parse stale");
        stale.default_level = PermissionLevel::Guest;
        let stale_yaml = stale.to_yaml();
        let error = runtime
            .persist_permission_text(&stale_yaml, "console", "console", "command")
            .expect_err("stale runtime must not overwrite newer hub revision");
        assert!(
            error.contains("revision 冲突") || error.contains("ConfigRevisionConflict"),
            "expected revision conflict, got: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("permission.yml")).expect("read disk"),
            external_yaml,
            "external permission edit must be preserved"
        );

        // 重载权限并采纳当前 revision 后，下一次编辑才能成功。
        let (latest_text, latest_revision) =
            runtime.read_permission_snapshot().expect("reload snapshot");
        let mut reloaded = PermissionFile::parse(&latest_text).expect("parse reloaded");
        assert_eq!(reloaded.default_level, PermissionLevel::Helper);
        runtime.permissions = reloaded.clone();
        runtime.adopt_permission_revision(latest_revision);
        reloaded.default_level = PermissionLevel::Guest;
        runtime
            .persist_permission_text(&reloaded.to_yaml(), "console", "console", "command")
            .expect("write after adopting fresh revision");
        let persisted = PermissionFile::parse(
            &std::fs::read_to_string(dir.join("permission.yml")).expect("read final disk"),
        )
        .expect("parse persisted");
        assert_eq!(persisted.default_level, PermissionLevel::Guest);
        let (_, after_revision) = runtime
            .read_permission_snapshot()
            .expect("snapshot after write");
        assert!(
            after_revision > latest_revision,
            "successful write must advance tracked revision"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
