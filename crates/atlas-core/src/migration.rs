//! FR-EVO-02：配置 schema 版本与迁移。
//!
//! - 配置文件（`config.yml`、`.atlas/node.yml`）携带顶层 `schema_version`（当前 [`CURRENT_CONFIG_SCHEMA`]）；
//!   缺少该键视为版本 0（MCDR 兼容旧配置）。
//! - 加载时按版本顺序执行迁移；迁移在内存中完成后**先备份原文件**（`<file>.bak.<unix_ts>`），
//!   再写临时文件并原子替换（`rename`）；任一步失败时原文件保持不变（临时文件清理）。
//! - `schema_version` 高于当前支持版本 → 拒绝（不降级、不修改文件）。
//! - 备份保留（不自动清理）；`migrate` 可重复执行（已是当前版本则不做任何写入）。
//!
//! 当前迁移：v0 → v1：写入 `schema_version: 1`（MCDR 兼容键与其余内容保持不变）。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Config, ConfigValue};

/// 当前支持的配置 schema 版本。
pub const CURRENT_CONFIG_SCHEMA: u64 = 1;
/// 配置中的 schema 版本键名。
pub const CONFIG_SCHEMA_KEY: &str = "schema_version";

/// 一步配置迁移（从 `from` 到 `to`）。
pub struct ConfigMigration {
    pub from: u64,
    pub to: u64,
    pub description: &'static str,
    pub apply: fn(&mut Config) -> Result<(), String>,
}

/// 单文件迁移结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub path: PathBuf,
    pub from: u64,
    pub to: u64,
    pub applied: Vec<String>,
    pub backup: Option<PathBuf>,
    pub migrated: bool,
}

/// 读取配置的 `schema_version`（缺失 = 0；必须是非负整数）。
pub fn config_schema_version(config: &Config) -> Result<u64, String> {
    match config.get(CONFIG_SCHEMA_KEY) {
        None => Ok(0),
        Some(ConfigValue::Int(value)) if *value >= 0 => Ok(*value as u64),
        Some(ConfigValue::Str(text)) => text
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("配置项 `{CONFIG_SCHEMA_KEY}` 必须是非负整数")),
        Some(_) => Err(format!("配置项 `{CONFIG_SCHEMA_KEY}` 必须是非负整数")),
    }
}

/// 默认迁移列表（按 `from` 升序）。
pub fn default_migrations() -> Vec<ConfigMigration> {
    vec![ConfigMigration {
        from: 0,
        to: 1,
        description: "写入 schema_version=1（MCDR 兼容旧配置；其余键保持不变）",
        apply: |config| {
            config.set(CONFIG_SCHEMA_KEY, ConfigValue::Int(1));
            Ok(())
        },
    }]
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn backup_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_owned());
    let stamp = unix_now();
    let mut candidate = path.with_file_name(format!("{name}.bak.{stamp}"));
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{name}.bak.{stamp}-{suffix}"));
        suffix += 1;
    }
    candidate
}

/// 迁移单个配置文件（默认迁移链；失败不破坏原文件）。
pub fn migrate_config_file(path: &Path) -> Result<MigrationOutcome, String> {
    migrate_config_file_with(path, &default_migrations(), CURRENT_CONFIG_SCHEMA)
}

/// 以指定迁移链与目标版本迁移单个文件（可测试注入失败步骤）。
pub fn migrate_config_file_with(
    path: &Path,
    migrations: &[ConfigMigration],
    target_version: u64,
) -> Result<MigrationOutcome, String> {
    let original = std::fs::read_to_string(path)
        .map_err(|error| format!("读取配置 {} 失败：{error}", path.display()))?;
    let mut config = Config::parse(&original)
        .map_err(|error| format!("解析配置 {} 失败：{error}", path.display()))?;
    let from =
        config_schema_version(&config).map_err(|error| format!("{}：{error}", path.display()))?;
    if from > target_version {
        return Err(format!(
            "配置 {} 的 schema_version={from} 高于当前支持版本 {target_version}（不降级、不修改）",
            path.display()
        ));
    }
    if from == target_version {
        return Ok(MigrationOutcome {
            path: path.to_path_buf(),
            from,
            to: target_version,
            applied: Vec::new(),
            backup: None,
            migrated: false,
        });
    }
    // 备份原文件（仅在实际需要迁移时）。
    let backup = backup_path(path);
    std::fs::copy(path, &backup)
        .map_err(|error| format!("备份配置到 {} 失败：{error}", backup.display()))?;
    // 在内存中按版本链应用迁移；失败时原文件未被触碰。
    let mut applied = Vec::new();
    let mut current = from;
    while current < target_version {
        let Some(step) = migrations
            .iter()
            .find(|step| step.from == current && step.to > step.from && step.to <= target_version)
        else {
            let _ = std::fs::remove_file(&backup);
            return Err(format!(
                "缺少从 schema_version={current} 到 {target_version} 的迁移步骤（配置 {} 未修改）",
                path.display()
            ));
        };
        if let Err(error) = (step.apply)(&mut config) {
            let _ = std::fs::remove_file(&backup);
            return Err(format!(
                "迁移 {}（v{}→v{}：{}）失败：{error}（原文件未修改）",
                path.display(),
                step.from,
                step.to,
                step.description
            ));
        }
        config.set(
            CONFIG_SCHEMA_KEY,
            ConfigValue::Int(i64::try_from(step.to).map_err(|_| "版本号溢出".to_owned())?),
        );
        applied.push(format!("v{}→v{}：{}", step.from, step.to, step.description));
        current = step.to;
    }
    // 原子写：临时文件 + rename；失败清理临时文件并保留原文件（及备份）。
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config".to_owned())
    ));
    if let Err(error) = std::fs::write(&tmp, config.to_yaml()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "写入临时配置 {} 失败：{error}（原文件未修改）",
            tmp.display()
        ));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "替换配置 {} 失败：{error}（原文件未修改；备份 {}）",
            path.display(),
            backup.display()
        ));
    }
    Ok(MigrationOutcome {
        path: path.to_path_buf(),
        from,
        to: current,
        applied,
        backup: Some(backup),
        migrated: true,
    })
}

/// 迁移节点配置文件：`config.yml` 与 `.atlas/node.yml`（存在才处理）；返回各文件结果。
pub fn migrate_node_files(workdir: &Path) -> Result<Vec<MigrationOutcome>, String> {
    let candidates = [
        workdir.join("config.yml"),
        workdir.join(".atlas").join("node.yml"),
    ];
    let mut outcomes = Vec::new();
    for path in candidates {
        if !path.exists() {
            continue;
        }
        outcomes.push(migrate_config_file(&path)?);
    }
    Ok(outcomes)
}

/// 只读检查（dry-run）：不写文件不备份，返回 `(path, from, to, 是否需要迁移/步骤)`；错误时返回 Err。
pub fn inspect_node_files(workdir: &Path) -> Result<Vec<(PathBuf, u64, Vec<String>)>, String> {
    let candidates = [
        workdir.join("config.yml"),
        workdir.join(".atlas").join("node.yml"),
    ];
    let migrations = default_migrations();
    let mut out = Vec::new();
    for path in candidates {
        if !path.exists() {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("读取配置 {} 失败：{error}", path.display()))?;
        let config = Config::parse(&text)
            .map_err(|error| format!("解析配置 {} 失败：{error}", path.display()))?;
        let from = config_schema_version(&config)?;
        let mut steps = Vec::new();
        let mut current = from;
        if from > CURRENT_CONFIG_SCHEMA {
            return Err(format!(
                "配置 {} 的 schema_version={from} 高于当前支持版本 {CURRENT_CONFIG_SCHEMA}",
                path.display()
            ));
        }
        while current < CURRENT_CONFIG_SCHEMA {
            let Some(step) = migrations.iter().find(|step| {
                step.from == current && step.to > step.from && step.to <= CURRENT_CONFIG_SCHEMA
            }) else {
                return Err(format!(
                    "缺少从 schema_version={current} 到 {CURRENT_CONFIG_SCHEMA} 的迁移步骤（{}）",
                    path.display()
                ));
            };
            steps.push(format!("v{}→v{}：{}", step.from, step.to, step.description));
            current = step.to;
        }
        out.push((path, from, steps));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-migration-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.contains(".bak."))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn legacy_config_migrates_with_backup_and_preserves_keys() {
        let dir = temp_dir("legacy");
        let path = dir.join("config.yml");
        std::fs::write(&path, "handler: vanilla\nserver_start_command: java -jar server.jar\nlog_report:\n  enabled: true\n").unwrap();
        let outcome = migrate_config_file(&path).expect("migrate");
        assert!(outcome.migrated, "{outcome:?}");
        assert_eq!(outcome.from, 0);
        assert_eq!(outcome.to, 1);
        assert_eq!(outcome.applied.len(), 1);
        let backup = outcome.backup.expect("backup");
        assert!(backup.exists());
        let backup_text = std::fs::read_to_string(&backup).unwrap();
        assert!(!backup_text.contains("schema_version"), "{backup_text}");
        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("schema_version: 1"), "{migrated}");
        assert!(migrated.contains("handler: vanilla"), "{migrated}");
        assert!(
            migrated.contains("server_start_command: java -jar server.jar"),
            "{migrated}"
        );
        // 再次迁移为 no-op（不产生新备份）。
        let backups_before = backups(&dir).len();
        let again = migrate_config_file(&path).expect("noop");
        assert!(!again.migrated, "{again:?}");
        assert_eq!(backups(&dir).len(), backups_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_version_is_rejected_without_touching_file() {
        let dir = temp_dir("future");
        let path = dir.join("config.yml");
        let original = "schema_version: 99\nhandler: vanilla\n";
        std::fs::write(&path, original).unwrap();
        let error = migrate_config_file(&path)
            .expect_err("must reject")
            .to_string();
        assert!(error.contains("高于当前支持版本"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(backups(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_migration_keeps_original_and_cleans_backup() {
        let dir = temp_dir("fail");
        let path = dir.join("node.yml");
        let original = "node_logs:\n  enabled: true\n";
        std::fs::write(&path, original).unwrap();
        let failing = vec![ConfigMigration {
            from: 0,
            to: 1,
            description: "故意失败",
            apply: |_config| Err("模拟迁移错误".to_owned()),
        }];
        let error = migrate_config_file_with(&path, &failing, 1)
            .expect_err("must fail")
            .to_string();
        assert!(error.contains("模拟迁移错误"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            backups(&dir).is_empty(),
            "failed migration should remove backup"
        );
        assert!(!dir.join("node.yml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
