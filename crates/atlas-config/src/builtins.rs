//! 内置 Schema 与 Atlas 自身配置注册（Phase 1：`atlas.node`、`atlas.node_settings`、`atlas.runtime`）。
//!
//! 约束保守：只描述确定的结构/类型/明显范围；不把 Schema 默认值当成 Minecraft 版本默认值。

use crate::schema::ConfigSchema;

/// `atlas.node`（`config.yml`）Schema。`additional_properties: true`——未知键保留并告警，不删除。
pub const ATLAS_NODE_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
properties:
  schema_version: { type: integer, minimum: 0 }
  developer_mode: { type: boolean }
  handler: { type: string, reload_strategy: server_restart }
  server_start_command: { type: string, reload_strategy: server_restart }
  server_stop_command: { type: string, reload_strategy: server_restart }
  working_directory: { type: string, reload_strategy: server_restart }
  plugin_directories:
    type: array
    reload_strategy: server_restart
    items: { type: string }
  watchdog_threshold: { type: integer, minimum: 0 }
  log_report:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      max_line_bytes: { type: integer, minimum: 1 }
      max_queue: { type: integer, minimum: 1 }
      rate_per_second: { type: integer, minimum: 0 }
      privacy_filter: { type: boolean }
      batch_size: { type: integer, minimum: 1, maximum: 64 }
  self_monitor:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      interval_seconds: { type: integer, minimum: 1 }
      memory_mb: { type: integer, minimum: 0 }
      handles: { type: integer, minimum: 0 }
      disk_mb: { type: integer, minimum: 0 }
      queue_depth: { type: integer, minimum: 0 }
  remote_limits:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      rate_per_second: { type: integer, minimum: 0 }
      burst: { type: integer, minimum: 0 }
      max_concurrent: { type: integer, minimum: 0 }
  file_interface:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      allowed_roots: { type: array, items: { type: string } }
      max_read_bytes: { type: integer, minimum: 1, maximum: 524288 }
      max_write_bytes: { type: integer, minimum: 1, maximum: 524288 }
      chunk_size: { type: integer, minimum: 1, maximum: 524288 }
      max_upload_bytes: { type: integer, minimum: 0 }
      max_concurrent: { type: integer, minimum: 0 }
      upload_idle_timeout_seconds: { type: integer, minimum: 1 }
  autonomy:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      offline_downgrade_seconds: { type: integer, minimum: 0 }
      heartbeat_interval_seconds: { type: integer, minimum: 1 }
      heartbeat_degraded_seconds: { type: integer, minimum: 1 }
      heartbeat_offline_seconds: { type: integer, minimum: 1 }
  config_hub:
    type: object
    reload_strategy: none
    additional_properties: true
    properties:
      max_file_bytes: { type: integer, minimum: 1024 }
      history_keep: { type: integer, minimum: 1 }
      backup_keep: { type: integer, minimum: 1 }
      require_backup: { type: boolean }
      unvalidated_write: { type: boolean }
      max_lock_wait_ms: { type: integer, minimum: 1 }
      audit_dry_run: { type: boolean }
      discovery:
        type: object
        reload_strategy: none
        additional_properties: true
        properties:
          extra_roots: { type: array, items: { type: string } }
          max_files: { type: integer, minimum: 1 }
          max_depth: { type: integer, minimum: 1 }
      watch:
        type: object
        reload_strategy: none
        additional_properties: true
        properties:
          enabled: { type: boolean }
          interval_seconds: { type: integer, minimum: 0 }
      reload:
        type: object
        reload_strategy: none
        additional_properties: true
        properties:
          auto_restart: { type: boolean }
          auto_reload: { type: boolean }
      remote:
        type: object
        additional_properties: true
        properties:
          enabled: { type: boolean }
          allow_write: { type: boolean }
          allow_secret: { type: boolean }
          allow_protected: { type: boolean }
          allowed_categories: { type: array, items: { type: string } }
          allowed_ids: { type: array, items: { type: string } }
  # 其它既有节点配置键（宽松类型；避免未知键告警噪声）
  http_allowed_hosts: { type: string }
  file_allowed_roots: { type: string }
  audit_retention_days: { type: integer, minimum: 0 }
  audit_max_file_bytes: { type: integer, minimum: 0 }
  metrics_enabled: { type: boolean }
  metrics_bind: { type: string }
  metrics_token: { type: string }
  metrics_token_file: { type: string }
  health_enabled: { type: boolean }
  health_bind: { type: string }
  debug_http_enabled: { type: boolean }
  debug_http_bind: { type: string }
  debug_http_token: { type: string }
  debug_http_token_file: { type: string }
  signature_policy: { type: string }
  trust_file: { type: string }
  revocation_file: { type: string }
  plugin_data_quota_mb: { type: integer, minimum: 0 }
  cache_quota_mb: { type: integer, minimum: 0 }
  cache_max_age_seconds: { type: integer, minimum: 0 }
  cache_cleanup_on_start: { type: boolean }
  gate_timeout_ms: { type: integer, minimum: 1 }
  default_allow: { type: boolean }
"#;

/// `atlas.node_settings`（`.atlas/node.yml`）Schema。
pub const ATLAS_NODE_SETTINGS_SCHEMA: &str = r#"
schema_version: 1
type: object
additional_properties: true
properties:
  schema_version: { type: integer, minimum: 0 }
  node_logs:
    type: object
    reload_strategy: server_restart
    additional_properties: true
    properties:
      enabled: { type: boolean }
      retention_days: { type: integer, minimum: 0 }
      max_storage_mb: { type: integer, minimum: 0 }
      max_file_mb: { type: integer, minimum: 0 }
"#;

/// `atlas.runtime`（只读运行时视图）Schema。
pub const ATLAS_RUNTIME_SCHEMA: &str = r#"
schema_version: 1
type: object
read_only: true
additional_properties: true
properties:
  api_version: { type: integer, read_only: true }
  config_hub_version: { type: integer, read_only: true }
  node_version: { type: string, read_only: true }
  server_running: { type: boolean, read_only: true }
  server_pid: { type: integer, read_only: true, nullable: true }
  players_online: { type: integer, read_only: true }
  runtime_backed: { type: boolean, read_only: true }
"#;

/// 内置 Schema 查询（按 Config ID）。覆盖 Atlas 自身配置与 Phase 2 Minecraft/权限 Schema。
pub fn builtin_schema(id: &str) -> Option<ConfigSchema> {
    let text = match id {
        "atlas.node" => ATLAS_NODE_SCHEMA,
        "atlas.node_settings" => ATLAS_NODE_SETTINGS_SCHEMA,
        "atlas.runtime" => ATLAS_RUNTIME_SCHEMA,
        _ => return crate::minecraft::schema_for(id),
    };
    match ConfigSchema::parse_yaml(text) {
        Ok(schema) => Some(schema),
        Err(error) => {
            eprintln!("[config-hub] 内置 Schema `{id}` 解析失败：{error}");
            None
        }
    }
}

/// 内置配置建议权限（describe/文档）。
pub fn builtin_permissions(id: &str) -> crate::registry::ConfigPermissions {
    use crate::permissions::*;
    use crate::registry::ConfigPermissions;
    match id {
        "atlas.runtime" => ConfigPermissions {
            read: vec![CONFIG_ATLAS_READ.to_owned()],
            write: Vec::new(),
            secret_read: Vec::new(),
            secret_write: Vec::new(),
            reload: Vec::new(),
        },
        "atlas.permission" => ConfigPermissions {
            read: vec![CONFIG_PERMISSIONS_READ.to_owned()],
            write: vec![CONFIG_PERMISSIONS_WRITE.to_owned()],
            secret_read: Vec::new(),
            secret_write: Vec::new(),
            reload: vec![CONFIG_RELOAD.to_owned(), CONFIG_APPLY.to_owned()],
        },
        _ => ConfigPermissions {
            read: vec![CONFIG_ATLAS_READ.to_owned()],
            write: vec![CONFIG_ATLAS_WRITE.to_owned()],
            secret_read: vec![CONFIG_SECRET_READ.to_owned()],
            secret_write: vec![CONFIG_SECRET_WRITE.to_owned()],
            reload: vec![CONFIG_RELOAD.to_owned(), CONFIG_APPLY.to_owned()],
        },
    }
}

/// `atlas.runtime` 只读视图值（Phase 1：节点侧静态信息；服务端运行状态在 Phase 2 接入）。
pub fn runtime_snapshot() -> atlas_core::config::ConfigValue {
    use atlas_core::config::ConfigValue;
    ConfigValue::Map(vec![
        (
            "api_version".to_owned(),
            ConfigValue::Int(crate::CONFIG_HUB_API_VERSION as i64),
        ),
        (
            "config_hub_version".to_owned(),
            ConfigValue::Int(crate::CONFIG_HUB_API_VERSION as i64),
        ),
        (
            "node_version".to_owned(),
            ConfigValue::Str(env!("CARGO_PKG_VERSION").to_owned()),
        ),
        ("server_running".to_owned(), ConfigValue::Bool(false)),
        ("server_pid".to_owned(), ConfigValue::Null),
        ("players_online".to_owned(), ConfigValue::Int(0)),
        ("runtime_backed".to_owned(), ConfigValue::Bool(false)),
    ])
}
