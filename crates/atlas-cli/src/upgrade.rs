//! FR-EVO-01：升级路径与升级前自检（不自动升级自身进程；脚本化流程 + 失败回滚）。
//!
//! - `upgrade check`：升级前自检——配置 schema（`config.yml`/`.atlas/node.yml`）、插件兼容性
//!   （复用 FR-EVO-03 静态扫描）、协议版本（节点协议 1.0 / 帧版本 1；可指定 `--target-protocol`）；
//!   `block` 项导致退出 1，`warn` 项在 `--strict` 下导致退出 1。
//! - `upgrade plan`：输出版本无关的可脚本化升级步骤、回滚步骤与迁移期文件清理清单。
//! - `upgrade backup --output DIR [--with-plugins]`：备份配置（`config.yml`、`permission.yml`、
//!   `.atlas/node.yml`；可选 `plugins/`）与 `backup.json` 清单。
//! - `upgrade rollback --backup DIR [--with-plugins]`：按清单恢复配置（可选恢复插件目录，当前
//!   `plugins/` 先重命名为 `plugins.before-rollback.<ts>` 保留）；失败不改动已恢复文件之外的内容。
//!
//! 不自动升级：`upgrade` 不会下载/替换 `atlas-cli` 可执行文件，也不自动重启节点；这些步骤由脚本按
//! `upgrade plan` 执行，失败时用 `upgrade rollback` 回滚配置/插件。

use std::path::Path;

use atlas_core::config::{Config, ConfigValue};
use atlas_link::frame::FRAME_VERSION;
use atlas_link::handshake::{ProtocolVersion, SUPPORTED_VERSIONS};

use crate::migrate::{self, Risk};
use crate::storage::unix_now;

/// 自检项级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckLevel {
    Ok,
    Warn,
    Block,
}

impl CheckLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckLevel::Ok => "ok",
            CheckLevel::Warn => "warn",
            CheckLevel::Block => "block",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub name: &'static str,
    pub level: CheckLevel,
    pub detail: String,
}

/// 升级前自检报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub items: Vec<CheckItem>,
}

impl CheckReport {
    pub fn blocks(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.level == CheckLevel::Block)
            .count()
    }

    pub fn warns(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.level == CheckLevel::Warn)
            .count()
    }

    pub fn passed(&self, strict: bool) -> bool {
        self.blocks() == 0 && (!strict || self.warns() == 0)
    }
}

/// 当前节点协议版本（与 `LinkConfig` 默认值一致）。
pub fn node_protocol_version() -> ProtocolVersion {
    SUPPORTED_VERSIONS
        .first()
        .copied()
        .unwrap_or(ProtocolVersion::new(1, 0))
}

/// 升级前自检：
/// - 配置 schema：缺失/需迁移 → warn；解析失败/高于支持版本 → block；
/// - 插件兼容性：FR-EVO-03 扫描；high → block（列出插件）；medium → warn；low → ok；
/// - 协议版本：默认与当前节点协议一致 → ok；`target_protocol` 不兼容 → block；仅次版本差异 → warn；
/// - 布局：缺少 `config.yml`/`permission.yml` → block/warn。
pub fn check(
    workdir: &Path,
    config: &Config,
    target_protocol: Option<ProtocolVersion>,
) -> CheckReport {
    let mut report = CheckReport::default();
    // 1) 布局与配置。
    if !workdir.join("config.yml").exists() {
        report.items.push(CheckItem {
            name: "config_schema",
            level: CheckLevel::Block,
            detail: format!(
                "未找到 {}（请确认 --dir 或先运行 init）",
                workdir.join("config.yml").display()
            ),
        });
    } else {
        match atlas_core::migration::inspect_node_files(workdir) {
            Ok(items) => {
                let mut pending = Vec::new();
                for (path, from, steps) in items {
                    if !steps.is_empty() {
                        pending.push(format!(
                            "{}: schema_version={from} → {}（启动时自动迁移并备份）",
                            path.display(),
                            atlas_core::migration::CURRENT_CONFIG_SCHEMA
                        ));
                    }
                }
                if pending.is_empty() {
                    report.items.push(CheckItem {
                        name: "config_schema",
                        level: CheckLevel::Ok,
                        detail: format!(
                            "配置 schema_version 均为当前版本 {}",
                            atlas_core::migration::CURRENT_CONFIG_SCHEMA
                        ),
                    });
                } else {
                    report.items.push(CheckItem {
                        name: "config_schema",
                        level: CheckLevel::Warn,
                        detail: format!("存在待迁移配置：{}", pending.join("；")),
                    });
                }
            }
            Err(error) => report.items.push(CheckItem {
                name: "config_schema",
                level: CheckLevel::Block,
                detail: error,
            }),
        }
    }
    let permission_ok = workdir.join("permission.yml").exists();
    report.items.push(CheckItem {
        name: "node_layout",
        level: if permission_ok {
            CheckLevel::Ok
        } else {
            CheckLevel::Block
        },
        detail: if permission_ok {
            "config.yml / permission.yml 存在".to_owned()
        } else {
            format!("缺少 {}", workdir.join("permission.yml").display())
        },
    });
    // 2) 插件兼容性（FR-EVO-03 静态扫描）。
    let policy = crate::migrate::signature_policy_from_config(config);
    let scan = migrate::scan_plugins(&workdir.join("plugins"), policy);
    let (high, medium, low) = scan.counts();
    let high_ids: Vec<&str> = scan
        .plugins
        .iter()
        .filter(|plugin| plugin.risk() == Risk::High)
        .map(|plugin| plugin.name.as_str())
        .collect();
    let medium_ids: Vec<&str> = scan
        .plugins
        .iter()
        .filter(|plugin| plugin.risk() == Risk::Medium)
        .map(|plugin| plugin.name.as_str())
        .collect();
    let (level, detail) = if high > 0 {
        (
            CheckLevel::Block,
            format!(
                "存在 high 风险插件（{} 个）：{}；请先运行 `atlas-cli migrate scan` 查看明细",
                high,
                high_ids.join(", ")
            ),
        )
    } else if medium > 0 {
        (
            CheckLevel::Warn,
            format!(
                "无 high 风险插件（medium {} 个：{}；low {} 个）",
                medium,
                medium_ids.join(", "),
                low
            ),
        )
    } else {
        (
            CheckLevel::Ok,
            format!("全部 {} 个插件扫描通过（low {low}）", scan.plugins.len()),
        )
    };
    report.items.push(CheckItem {
        name: "plugins",
        level,
        detail,
    });
    // 3) 协议版本。
    let node = node_protocol_version();
    match target_protocol {
        None => report.items.push(CheckItem {
            name: "protocol",
            level: CheckLevel::Ok,
            detail: format!(
                "节点协议 {node}（支持：{}）/ 帧版本 v{FRAME_VERSION}；未指定 --target-protocol",
                SUPPORTED_VERSIONS
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
        Some(target) => {
            let supported = SUPPORTED_VERSIONS.contains(&target);
            let level = if target.major != node.major || !supported {
                CheckLevel::Block
            } else if target != node {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            };
            let detail = match level {
                CheckLevel::Block => format!(
                    "目标协议 {target} 与当前节点协议 {node}（支持 {}）不兼容：需要支持该协议的节点/模块配对",
                    SUPPORTED_VERSIONS
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                CheckLevel::Warn => format!("目标协议 {target} 为次版本差异（当前 {node}），协商后按能力交集运行"),
                CheckLevel::Ok => format!("目标协议 {target} 与当前节点协议 {node} 兼容"),
            };
            report.items.push(CheckItem {
                name: "protocol",
                level,
                detail,
            });
        }
    }
    report
}

/// 渲染自检报告文本。
pub fn render_check(report: &CheckReport) -> String {
    let mut out = String::from("Atlas 升级前自检报告（FR-EVO-01；不自动升级进程）\n");
    for item in &report.items {
        out.push_str(&format!(
            "[{}] {}：{}\n",
            item.level.as_str(),
            item.name,
            item.detail
        ));
    }
    out.push_str(&format!(
        "汇总：block={} warn={}；判断：{}\n",
        report.blocks(),
        report.warns(),
        if report.blocks() == 0 {
            "可继续升级（按 upgrade plan 执行）"
        } else {
            "存在阻塞项，请先处理后再升级"
        }
    ));
    out
}

/// 可脚本化升级/回滚步骤与迁移期文件清理清单（不自动执行）。
pub fn plan(workdir: &Path) -> String {
    let dir = workdir.display();
    format!(
        "Atlas 升级流程（FR-EVO-01；不自动升级自身进程，脚本按序执行）\n\
         工作目录：{dir}\n\
         \n\
         [升级步骤]\n\
         1. 备份：atlas-cli upgrade backup --dir {dir} --output <备份目录> [--with-plugins]\n\
         2. 自检：atlas-cli upgrade check --dir {dir} [--target-protocol 1.0] [--strict]\n\
         3. 停止节点：atlas-cli cmd --dir {dir} \"!!atlas server stop\" 或停止 atlas-cli 进程\n\
         4. 替换可执行文件：人工/脚本替换 atlas-cli 为新版本（不自动升级、不自动重启）\n\
         5. 启动新版本：atlas-cli run --dir {dir}\n\
            （首次加载自动执行配置 schema 迁移：先备份 <file>.bak.<ts> 再原子替换；失败保留原文件）\n\
         6. 升级后验证：atlas-cli upgrade check --dir {dir} --strict；atlas-cli audit verify --dir {dir}；\n\
            atlas-cli plugin validate ... --policy enforce（按需；插件开发工具，需开发者模式）\n\
         \n\
         [回滚步骤（升级失败）]\n\
         1. 停止节点\n\
         2. 恢复配置/插件：atlas-cli upgrade rollback --backup <备份目录> --dir {dir} [--with-plugins]\n\
         3. 替换回旧版 atlas-cli 可执行文件\n\
         4. 启动旧版并验证：atlas-cli run --dir {dir}；atlas-cli audit verify --dir {dir}\n\
         \n\
         [迁移期产生文件清理清单（回滚后可清理）]\n\
         - 配置迁移备份：config.yml.bak.*、node.yml.bak.*（确认无需回滚后删除）\n\
         - 回滚保留目录：plugins.before-rollback.*（确认无需保留后删除）\n\
         - 缓存：.atlas/cache/*（可重新拉取；或 atlas-cli storage prune）\n\
         - 审计：logs/audit*.log、logs/audit.anchor（审计合规要求保留；不建议清理）\n\
         - 备份目录：<备份目录>（保留至升级验证通过）\n",
        dir = dir
    )
}

/// 备份清单（`backup.json`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupManifest {
    pub created_at: u64,
    pub atlas_version: String,
    pub source_workdir: String,
    pub files: Vec<String>,
    pub with_plugins: bool,
}

fn write_manifest(path: &Path, manifest: &BackupManifest) -> Result<(), String> {
    let value = ConfigValue::Map(vec![
        (
            "created_at".to_owned(),
            ConfigValue::Int(manifest.created_at as i64),
        ),
        (
            "atlas_version".to_owned(),
            ConfigValue::Str(manifest.atlas_version.clone()),
        ),
        (
            "source_workdir".to_owned(),
            ConfigValue::Str(manifest.source_workdir.clone()),
        ),
        (
            "files".to_owned(),
            ConfigValue::List(
                manifest
                    .files
                    .iter()
                    .map(|file| ConfigValue::Str(file.clone()))
                    .collect(),
            ),
        ),
        (
            "with_plugins".to_owned(),
            ConfigValue::Bool(manifest.with_plugins),
        ),
    ]);
    std::fs::write(path, atlas_plugin::json::to_json(&value))
        .map_err(|error| format!("写入备份清单 {} 失败：{error}", path.display()))
}

fn read_manifest(path: &Path) -> Result<BackupManifest, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取备份清单 {} 失败：{error}", path.display()))?;
    let value = atlas_plugin::json::parse_json(&text)
        .map_err(|error| format!("解析备份清单 {} 失败：{error}", path.display()))?;
    let map = value
        .as_map()
        .ok_or_else(|| format!("备份清单 {} 不是对象", path.display()))?;
    let get = |name: &str| {
        map.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let created_at = get("created_at")
        .and_then(|value| value.as_i64())
        .filter(|value| *value >= 0)
        .ok_or_else(|| "备份清单缺少 created_at".to_owned())? as u64;
    let atlas_version = get("atlas_version")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "备份清单缺少 atlas_version".to_owned())?
        .to_owned();
    let source_workdir = get("source_workdir")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "备份清单缺少 source_workdir".to_owned())?
        .to_owned();
    let files = get("files")
        .and_then(|value| value.as_list())
        .ok_or_else(|| "备份清单缺少 files".to_owned())?
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let with_plugins = get("with_plugins")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    Ok(BackupManifest {
        created_at,
        atlas_version,
        source_workdir,
        files,
        with_plugins,
    })
}

fn copy_dir_recursive(source: &Path, target: &Path) -> Result<(), String> {
    let mut stack = vec![(source.to_path_buf(), target.to_path_buf())];
    while let Some((src, dst)) = stack.pop() {
        std::fs::create_dir_all(&dst)
            .map_err(|error| format!("创建目录 {} 失败：{error}", dst.display()))?;
        let entries = std::fs::read_dir(&src)
            .map_err(|error| format!("读取目录 {} 失败：{error}", src.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let out = dst.join(entry.file_name());
            if path.is_dir() {
                stack.push((path, out));
            } else if path.is_file() {
                std::fs::copy(&path, &out)
                    .map_err(|error| format!("复制 {} 失败：{error}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// 备份配置（可选插件目录）；返回输出目录。
pub fn backup(
    workdir: &Path,
    output_dir: &Path,
    with_plugins: bool,
    atlas_version: &str,
) -> Result<BackupManifest, String> {
    if output_dir.exists() {
        let non_empty = std::fs::read_dir(output_dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if non_empty {
            return Err(format!(
                "备份目录 {} 已存在且非空；请指定新的空目录",
                output_dir.display()
            ));
        }
    }
    std::fs::create_dir_all(output_dir)
        .map_err(|error| format!("创建备份目录 {} 失败：{error}", output_dir.display()))?;
    let candidates = ["config.yml", "permission.yml", ".atlas/node.yml"];
    let mut files = Vec::new();
    for relative in candidates {
        let source = workdir.join(relative);
        if !source.is_file() {
            continue;
        }
        let target = output_dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
        }
        std::fs::copy(&source, &target)
            .map_err(|error| format!("备份 {} 失败：{error}", source.display()))?;
        files.push(relative.to_owned());
    }
    if with_plugins && workdir.join("plugins").is_dir() {
        copy_dir_recursive(&workdir.join("plugins"), &output_dir.join("plugins"))?;
        files.push("plugins".to_owned());
    }
    let manifest = BackupManifest {
        created_at: unix_now(),
        atlas_version: atlas_version.to_owned(),
        source_workdir: workdir.display().to_string(),
        files,
        with_plugins,
    };
    write_manifest(&output_dir.join("backup.json"), &manifest)?;
    Ok(manifest)
}

/// 按备份清单恢复配置（可选插件目录）；返回恢复的条目列表。
pub fn rollback(
    workdir: &Path,
    backup_dir: &Path,
    with_plugins: bool,
) -> Result<Vec<String>, String> {
    let manifest = read_manifest(&backup_dir.join("backup.json"))?;
    let mut restored = Vec::new();
    for relative in &manifest.files {
        if relative == "plugins" {
            continue;
        }
        let source = backup_dir.join(relative);
        if !source.is_file() {
            return Err(format!(
                "备份缺少文件 {}，中止回滚（未修改工作目录）",
                source.display()
            ));
        }
    }
    // 逐文件恢复：先复制到临时文件再原子替换，避免写一半破坏目标。
    for relative in &manifest.files {
        if relative == "plugins" {
            continue;
        }
        let source = backup_dir.join(relative);
        let target = workdir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
        }
        let tmp = target.with_file_name(format!(
            "{}.rollback.tmp",
            target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "rollback".to_owned())
        ));
        std::fs::copy(&source, &tmp)
            .map_err(|error| format!("复制备份 {} 失败：{error}", source.display()))?;
        if let Err(error) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("恢复 {} 失败：{error}", target.display()));
        }
        restored.push(relative.clone());
    }
    if with_plugins && manifest.with_plugins && backup_dir.join("plugins").is_dir() {
        let current = workdir.join("plugins");
        if current.exists() {
            let stamp = unix_now();
            let mut moved = workdir.join(format!("plugins.before-rollback.{stamp}"));
            let mut suffix = 1u32;
            while moved.exists() {
                moved = workdir.join(format!("plugins.before-rollback.{stamp}-{suffix}"));
                suffix += 1;
            }
            std::fs::rename(&current, &moved)
                .map_err(|error| format!("保留当前 plugins 失败：{error}"))?;
        }
        copy_dir_recursive(&backup_dir.join("plugins"), &current)?;
        restored.push("plugins".to_owned());
    } else if with_plugins {
        return Err("备份未包含 plugins（请用 --with-plugins 重新备份）".to_owned());
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_workdir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-upgrade-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_node(workdir: &Path, config: &str, plugins: &[(&str, &str)]) {
        std::fs::write(workdir.join("config.yml"), config).unwrap();
        std::fs::write(workdir.join("permission.yml"), "default_level: guest\n").unwrap();
        let plugins_dir = workdir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        for (name, manifest) in plugins {
            let dir = plugins_dir.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("manifest.yml"), manifest).unwrap();
            std::fs::write(dir.join("plugin.wasm"), b"\0asm\x01\0\0\0").unwrap();
        }
    }

    #[test]
    fn check_reports_schema_plugins_and_protocol() {
        let dir = temp_workdir("check");
        write_node(
            &dir,
            "schema_version: 1\nhandler: vanilla\n",
            &[(
                "good",
                "id: good\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\n",
            )],
        );
        // 注意：最小 wasm 无导入段；插件为开发目录未签名（warn 下 medium）。
        let config = Config::parse("schema_version: 1\nhandler: vanilla\n").unwrap();
        let report = check(&dir, &config, None);
        assert_eq!(report.blocks(), 0, "{report:?}");
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "protocol" && item.level == CheckLevel::Ok));
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "config_schema" && item.level == CheckLevel::Ok));
        // 旧 schema → warn（待迁移）。
        write_node(&dir, "handler: vanilla\nserver_start_command: \"\"\n", &[]);
        let config_legacy = Config::parse("handler: vanilla\n").unwrap();
        let report = check(&dir, &config_legacy, Some(ProtocolVersion::new(2, 0)));
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "config_schema" && item.level == CheckLevel::Warn));
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "protocol" && item.level == CheckLevel::Block));
        assert_eq!(report.blocks(), 1);
        assert!(!report.passed(false));
        // 未来 schema → block。
        std::fs::write(
            dir.join("config.yml"),
            "schema_version: 99\nhandler: vanilla\n",
        )
        .unwrap();
        let report = check(&dir, &Config::default(), None);
        assert!(report
            .items
            .iter()
            .any(|item| item.name == "config_schema" && item.level == CheckLevel::Block));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_and_rollback_restore_configs_with_manifest() {
        let dir = temp_workdir("backup");
        write_node(
            &dir,
            "schema_version: 1\nhandler: vanilla\nserver_start_command: old\n",
            &[(
                "demo",
                "id: demo\nversion: 1.0.0\nentry: plugin.wasm\npermissions: []\ndependencies: []\n",
            )],
        );
        let backup_dir = dir.join("backup-out");
        let manifest = backup(&dir, &backup_dir, true, "test-version").expect("backup");
        assert_eq!(
            manifest.files,
            vec!["config.yml", "permission.yml", "plugins"]
        );
        assert!(backup_dir.join("backup.json").is_file());
        assert!(backup_dir
            .join("plugins")
            .join("demo")
            .join("manifest.yml")
            .is_file());
        // 修改现场：配置变化 + 插件目录被升级替换。
        std::fs::write(
            dir.join("config.yml"),
            "schema_version: 1\nhandler: vanilla\nserver_start_command: new\n",
        )
        .unwrap();
        std::fs::remove_dir_all(dir.join("plugins")).unwrap();
        std::fs::create_dir_all(dir.join("plugins").join("new")).unwrap();
        let restored = rollback(&dir, &backup_dir, true).expect("rollback");
        assert!(restored.contains(&"config.yml".to_owned()));
        assert!(restored.contains(&"plugins".to_owned()));
        let config = std::fs::read_to_string(dir.join("config.yml")).unwrap();
        assert!(config.contains("server_start_command: old"), "{config}");
        assert!(dir
            .join("plugins")
            .join("demo")
            .join("manifest.yml")
            .is_file());
        assert!(dir.join("plugins").join("new").exists() == false);
        // 当前 plugins 已被保留为 plugins.before-rollback.*。
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("plugins.before-rollback.")));
        // 无 backup.json → 明确错误。
        let empty = dir.join("empty-backup");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(rollback(&dir, &empty, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_contains_scriptable_steps_and_cleanup_list() {
        let text = plan(Path::new("D:/mc-atlas"));
        for needle in [
            "upgrade backup",
            "upgrade check",
            "替换可执行文件",
            "upgrade rollback",
            "迁移期产生文件清理清单",
            "config.yml.bak.*",
            "plugins.before-rollback.*",
        ] {
            assert!(text.contains(needle), "missing {needle}\n{text}");
        }
    }
}
