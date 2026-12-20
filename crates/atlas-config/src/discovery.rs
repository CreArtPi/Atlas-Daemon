//! Phase 2：Minecraft / Atlas 配置发现（只读、确定性）。
//!
//! 设计依据：`docs/superpowers/specs/2026-12-20-atlas-configuration-hub-phase0-design.md` §3.7。
//! 本模块**只读**（stat + 少量小文件读取），不写文件、不执行命令、不跟随符号链接，也**不授予任何写权限**；
//! 发现结果只用于注册与展示（`ConfigService` 决定是否登记、是否可写）。
//!
//! # 发现根
//!
//! - **server root**：`config.yml` 的 `working_directory`（相对 workdir 或位于 workdir 内的绝对路径），
//!   缺省/空为 `<workdir>/server`。绝对路径在 workdir 外、越界、不存在、是符号链接或不是目录时记 warning
//!   并回退到 `<workdir>/server`；解析结果等于 workdir 本身时视作 legacy 根（不重复扫描）。
//! - **legacy 根**：`<workdir>` 本身。只扫描已知顶层文件与 `config/`、`plugins/`、`mods/` 三个目录，
//!   不递归整个 workdir。
//! - **extra roots**：`config_hub.discovery.extra_roots`（相对 workdir，或位于 workdir 内的绝对路径）。
//!   越界/位于 workdir 外/不存在/符号链接/本身属于排除目录（如 `.atlas`、`logs`、`world`、`backup*`）
//!   的根记 warning 并跳过；在 extra root 内递归发现配置扩展名文件（同样应用排除规则；若 extra root
//!   本身位于 `plugins`/`mods` 之下，其下 `data` 目录同样排除）。
//!
//! 同一物理文件（canonical path）只登记一次，优先级：server root > legacy workdir 根 > extra roots
//! （extra 按配置顺序）；重复项记 warning 并跳过。
//!
//! # 已知文件（仅主根；server root 优先于 legacy 根）
//!
//! `server.properties`、`ops.json`、`whitelist.json`、`banned-players.json`、`banned-ips.json`、
//! `bukkit.yml`、`spigot.yml`、`config/paper-global.yml`、`config/paper-world-defaults.yml`；
//! 各自映射到固定内置 ID（`schema_id` = 内置 Config ID），`known = true`、`writable_by_default = true`，
//! 按固定顺序输出。
//!
//! # 泛发现（主根与 extra roots；非已知路径）
//!
//! - `config/**/*.{yml,yaml,json,toml}` → `minecraft.config.<slug>`，类别 `Minecraft`；
//! - `plugins/**/*.{yml,yaml,json,toml}` → `minecraft.plugins.<plugin>.<slug>`，类别 `Plugin`，`component = "plugin"`；
//! - `mods/**/*.{yml,yaml,json,toml}` → `minecraft.mods.<slug>`，类别 `Mod`，`component = "mod"`；
//! - extra root 内任意层 → `discovered.<slug>`，类别 `Discovered`，`root = Extra(name)`。
//!
//! 泛发现项一律 `known = false`、`schema_id = None`、`writable_by_default = false`（未校验、默认只读）。
//! 泛发现文件只 stat，不读取内容。
//!
//! # 排除规则
//!
//! - 目录（任一层）：隐藏目录（`.` 开头）、`logs`、`cache`、`.atlas`、`libraries`、`versions`、
//!   `crash-reports`、`world` 与 `world*`、`backup` 与 `backup*`；`plugins`/`mods` 下的 `data`（任意层）。
//! - 文件：扩展名不在 `{yml,yaml,json,toml}`、隐藏文件、`*.tmp`、`*.lock`、`*.log`、`*.jar`、`*.zip`、
//!   `*.class`、`*.wasm`、`*.bak`、`*.key`、`*.pem`、`.env*`、`id_rsa*`、`usercache.json`、
//!   `version_history.json`；`paper-global.yml`、`paper-world-defaults.yml`、`bukkit.yml`、`spigot.yml`
//!   在泛扫描中跳过（由已知文件规则处理）。
//! - 符号链接文件/目录一律跳过（不跟随）；扫描根为符号链接时告警跳过；文件 canonical path 必须位于
//!   workdir 内。
//! - 深度：目录深度从扫描根（server/legacy 根或 extra 根）算起，`config/`、`plugins/`、`mods/` 位于深度 1；
//!   目录深度超过 `max_depth` 时不再向下扫描（extra 根自身深度为 0）。`max_depth = 0` 时不扫描主根的
//!   `config/`、`plugins/`、`mods/`，但仍扫描 extra 根顶层文件。
//! - 数量：`max_files` 为**总配置数**上限（已知文件也计入）；已知文件始终登记，泛发现达到上限后停止并记
//!   warning（按确定性的扫描顺序截断）。
//! - 大小：单文件 `len > max_file_bytes` 时记 warning 跳过（已知文件与泛发现文件均适用）。
//!
//! # ID 规则
//!
//! 相对路径按目录/文件名拆段：小写化、非 `[a-z0-9]` 连续替换为 `_`、去首尾 `_`；段内 `.` 作为段分隔符
//! 保留（`config/foo.bar.yml` → `minecraft.config.foo.bar`）；空段用 `file`；数字开头的段加 `n_` 前缀；
//! 单段 ≤ 48 字符（`n_` 后 ≤ 50），整个基础 ID ≤ 120 字符。同一基础 ID 对应多个文件（或与已知 ID 冲突）
//! 时，**所有冲突项**追加 `--<FNV-1a 64 十六进制后 6 位>`（基于相对 workdir 的 `relative_path`，稳定），
//! 并记 warning；最终 ID 仍满足 [`ConfigId`] 规则（≤ 128 字符、每段 ≤ 64 字符）。
//!
//! # 组件检测与版本探测（只读少量小文件）
//!
//! 在主根（server root 与 legacy 根，按优先级合并证据）检测 Paper / Spigot / Bukkit / NeoForge /
//! Forge / Fabric / Vanilla（见 [`DetectedComponent`]）。版本只从 `<root>/version_history.json` 的
//! `currentVersion` 字符串或 `<root>/version.json` 的 `id`/`name` 字符串探测（单文件 ≤ 64 KiB，安全 JSON
//! 解析）；**不读取** `logs/latest.log` 或其它日志。探测不到版本时为 `None`，不臆造版本默认值。
//! `Vanilla` 仅在未探测到任何服务端/加载器组件时给出：`server.jar`/`minecraft_server*.jar` → Medium，
//! 仅有 `server.properties`、`version_history.json` 或 `version.json` 等标记 → Low。
//! 未探测到任何组件时 `components` 为空（不放入 `Unknown`），`primary_component()` 返回 `None`。
//!
//! # 错误处理
//!
//! 除 workdir 本身不可访问/不是目录时返回 `Err`（`CONFIG_INVALID_ARGUMENT` 或 `CONFIG_WRITE_FAILED`）外，
//! 其余不可读目录、坏文件、越界根等一律记 warning 并继续。所有 evidence/warning 只包含相对 workdir 的
//! 路径（正斜杠），不包含绝对路径或 secret 值。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use atlas_core::config::ConfigValue;

use crate::document::{ConfigCategory, ConfigFormat, SourceRoot};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::json;
use crate::registry::ConfigId;

/// 默认 `max_files`（总配置数上限）。
const DEFAULT_MAX_FILES: usize = 300;
/// 默认 `max_depth`（目录深度上限）。
const DEFAULT_MAX_DEPTH: usize = 6;
/// 默认 `max_file_bytes`（单文件大小上限，2 MiB）。
const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// `version_history.json` / `version.json` 读取上限（64 KiB）。
const VERSION_FILE_MAX_BYTES: u64 = 64 * 1024;
/// `run.sh` / `run.bat` 仅读取前 16 KiB 用于探测 Forge/NeoForge 标记。
const RUN_SCRIPT_READ_BYTES: u64 = 16 * 1024;
/// 单个 ID 段的最大长度（为 `--<hash6>` 预留空间，保证附加后缀后仍 ≤ 64）。
const MAX_SLUG_SEGMENT_LEN: usize = 48;
/// 基础 ID（未加哈希后缀）最大长度；附加 `--<hash6>` 后 ≤ 128。
const MAX_BASE_ID_LEN: usize = 120;
/// [`ConfigId`] 允许的最大长度。
const MAX_ID_LEN: usize = 128;

/// 泛发现允许的配置扩展名（小写）。
const CONFIG_EXTENSIONS: [&str; 4] = ["yml", "yaml", "json", "toml"];
/// 泛扫描中跳过的已知文件 basename（由已知文件规则处理）。
const GENERIC_SKIP_BASENAMES: [&str; 4] = [
    "paper-global.yml",
    "paper-world-defaults.yml",
    "bukkit.yml",
    "spigot.yml",
];
/// 泛发现排除的后缀（小写）。
const EXCLUDED_FILE_SUFFIXES: [&str; 11] = [
    ".tmp", ".lock", ".log", ".jar", ".zip", ".class", ".wasm", ".bak", ".key", ".pem", ".env",
];

// ---------------------------------------------------------------------------
// 公共 API
// ---------------------------------------------------------------------------

/// 探测到的服务端/组件类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedComponent {
    Paper,
    Spigot,
    Bukkit,
    Fabric,
    Forge,
    NeoForge,
    Vanilla,
    Unknown,
}

impl DetectedComponent {
    pub fn as_str(&self) -> &'static str {
        match self {
            DetectedComponent::Paper => "paper",
            DetectedComponent::Spigot => "spigot",
            DetectedComponent::Bukkit => "bukkit",
            DetectedComponent::Fabric => "fabric",
            DetectedComponent::Forge => "forge",
            DetectedComponent::NeoForge => "neoforge",
            DetectedComponent::Vanilla => "vanilla",
            DetectedComponent::Unknown => "unknown",
        }
    }

    /// 主组件优先级（越小越高）：Paper > Spigot > Bukkit > NeoForge > Forge > Fabric > Vanilla。
    fn priority(&self) -> u8 {
        match self {
            DetectedComponent::Paper => 0,
            DetectedComponent::Spigot => 1,
            DetectedComponent::Bukkit => 2,
            DetectedComponent::NeoForge => 3,
            DetectedComponent::Forge => 4,
            DetectedComponent::Fabric => 5,
            DetectedComponent::Vanilla => 6,
            DetectedComponent::Unknown => 7,
        }
    }
}

/// 检测置信度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }
}

/// 单个组件的检测结果（evidence 只含相对 workdir 的路径，不含绝对路径/secret）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentInfo {
    pub component: DetectedComponent,
    pub version: Option<String>,
    pub confidence: Confidence,
    pub evidence: Vec<String>,
}

/// 发现到的单个配置项（只用于注册与展示；不代表可写）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredConfig {
    pub id: ConfigId,
    pub name: String,
    pub description: String,
    pub category: ConfigCategory,
    pub format: ConfigFormat,
    /// `Server`（server root 下）/ `Workdir`（legacy 根）/ `Extra(name)`（extra root）。
    pub root: SourceRoot,
    /// 相对 workdir 的路径，正斜杠；例如 `server/server.properties`、`config/foo.yml`。
    pub relative_path: String,
    pub size: u64,
    /// 已知内置 Minecraft 文件（有内置 Schema）。
    pub known: bool,
    /// 已知文件 = 内置 Config ID；泛发现 = `None`（Unvalidated）。
    pub schema_id: Option<String>,
    /// 已知文件 `true`；泛发现 `false`。
    pub writable_by_default: bool,
    /// 关联组件标签（如 `paper`/`spigot`/`bukkit`/`mod`/`plugin`），可为 `None`。
    pub component: Option<String>,
}

/// 发现选项（`config.yml` → `working_directory` + `config_hub.discovery.*`）。
///
/// 注意：`#[derive(Default)]` 会给出 0 上限，因此这里手写 [`Default`]（300 / 6 / 2 MiB）。
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// `config.yml` 的 `working_directory` 原始值（`None`/空 → 默认 `"server"`；相对 workdir；
    /// 绝对路径若在 workdir 内可用，否则 warning 并回退到 `"server"`）。
    pub working_directory: Option<String>,
    /// `config_hub.discovery.extra_roots` 原始值（相对 workdir；绝对路径若在 workdir 内可用，否则 warning 跳过）。
    pub extra_roots: Vec<String>,
    /// 总配置数上限（默认 300）；达到后停止泛发现并 warning。
    pub max_files: usize,
    /// 目录深度上限（默认 6；从扫描根算起，`config/`/`plugins/`/`mods/` 为深度 1）。
    pub max_depth: usize,
    /// 单文件大小上限（默认 2 MiB）；超过则 warning 跳过。
    pub max_file_bytes: u64,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            working_directory: None,
            extra_roots: Vec::new(),
            max_files: DEFAULT_MAX_FILES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

/// 一次发现的结果。
#[derive(Debug, Clone, Default)]
pub struct DiscoveryReport {
    /// 已知文件在前（固定顺序），泛发现按 `(category, relative_path)` 字典序。
    pub configs: Vec<DiscoveredConfig>,
    /// 探测到的组件，按优先级排序（Paper > Spigot > Bukkit > NeoForge > Forge > Fabric > Vanilla）。
    pub components: Vec<ComponentInfo>,
    /// 告警（不包含绝对路径/secret）。
    pub warnings: Vec<String>,
    /// 人类可读的根标签：`"server"`、`"workdir"`、`"extra:<name>"`。
    pub scanned_roots: Vec<String>,
}

impl DiscoveryReport {
    /// 结构化 JSON 值：`{configs, components, warnings, scanned_roots}`。
    pub fn to_value(&self) -> ConfigValue {
        let configs = ConfigValue::List(
            self.configs
                .iter()
                .map(discovered_config_to_value)
                .collect(),
        );
        let components = ConfigValue::List(
            self.components
                .iter()
                .map(component_info_to_value)
                .collect(),
        );
        let warnings = ConfigValue::List(
            self.warnings
                .iter()
                .map(|warning| ConfigValue::Str(warning.clone()))
                .collect(),
        );
        let scanned_roots = ConfigValue::List(
            self.scanned_roots
                .iter()
                .map(|root| ConfigValue::Str(root.clone()))
                .collect(),
        );
        ConfigValue::Map(vec![
            ("configs".to_owned(), configs),
            ("components".to_owned(), components),
            ("warnings".to_owned(), warnings),
            ("scanned_roots".to_owned(), scanned_roots),
        ])
    }

    /// 优先级最高的已探测组件（跳过 `Unknown`）；未探测到任何组件时为 `None`。
    pub fn primary_component(&self) -> Option<&ComponentInfo> {
        self.components
            .iter()
            .filter(|info| info.component != DetectedComponent::Unknown)
            .min_by_key(|info| info.component.priority())
    }
}

fn discovered_config_to_value(config: &DiscoveredConfig) -> ConfigValue {
    ConfigValue::Map(vec![
        (
            "id".to_owned(),
            ConfigValue::Str(config.id.as_str().to_owned()),
        ),
        ("name".to_owned(), ConfigValue::Str(config.name.clone())),
        (
            "description".to_owned(),
            ConfigValue::Str(config.description.clone()),
        ),
        (
            "category".to_owned(),
            ConfigValue::Str(config.category.as_str().to_owned()),
        ),
        (
            "format".to_owned(),
            ConfigValue::Str(config.format.as_str().to_owned()),
        ),
        (
            "root".to_owned(),
            ConfigValue::Str(config.root.as_str().to_owned()),
        ),
        (
            "relative_path".to_owned(),
            ConfigValue::Str(config.relative_path.clone()),
        ),
        (
            "size".to_owned(),
            ConfigValue::Int(config.size.min(i64::MAX as u64) as i64),
        ),
        ("known".to_owned(), ConfigValue::Bool(config.known)),
        (
            "schema_id".to_owned(),
            match &config.schema_id {
                Some(schema_id) => ConfigValue::Str(schema_id.clone()),
                None => ConfigValue::Null,
            },
        ),
        (
            "writable_by_default".to_owned(),
            ConfigValue::Bool(config.writable_by_default),
        ),
        (
            "component".to_owned(),
            match &config.component {
                Some(component) => ConfigValue::Str(component.clone()),
                None => ConfigValue::Null,
            },
        ),
    ])
}

fn component_info_to_value(info: &ComponentInfo) -> ConfigValue {
    ConfigValue::Map(vec![
        (
            "component".to_owned(),
            ConfigValue::Str(info.component.as_str().to_owned()),
        ),
        (
            "version".to_owned(),
            match &info.version {
                Some(version) => ConfigValue::Str(version.clone()),
                None => ConfigValue::Null,
            },
        ),
        (
            "confidence".to_owned(),
            ConfigValue::Str(info.confidence.as_str().to_owned()),
        ),
        (
            "evidence".to_owned(),
            ConfigValue::List(
                info.evidence
                    .iter()
                    .map(|evidence| ConfigValue::Str(evidence.clone()))
                    .collect(),
            ),
        ),
    ])
}

// ---------------------------------------------------------------------------
// 发现入口
// ---------------------------------------------------------------------------

/// 发现配置（不写文件、不注册；只读 stat/少量读取已知小文件/组件探测/版本文件）。
///
/// 确定性：`configs` 顺序稳定（已知文件按固定列表顺序，其后泛发现按 `(category, relative_path)` 排序）；
/// 同一输入两次调用返回相同结果。只有 workdir 不可访问时返回 `Err`。
pub fn discover(workdir: &Path, options: &DiscoveryOptions) -> ConfigResult<DiscoveryReport> {
    let workdir_canon = canonicalize_workdir(workdir)?;
    let mut warnings: Vec<String> = Vec::new();

    // 1. 解析发现根。
    let server_root = resolve_server_root(
        &workdir_canon,
        options.working_directory.as_deref(),
        &mut warnings,
    );
    let legacy_root = Root {
        kind: RootKind::Legacy,
        path: workdir_canon.clone(),
        rel_from_workdir: String::new(),
    };
    let mut extra_roots: Vec<Root> = Vec::new();
    let mut seen_extra: HashSet<PathBuf> = HashSet::new();
    for raw in &options.extra_roots {
        if let Some(root) = resolve_extra_root(&workdir_canon, raw, &mut seen_extra, &mut warnings)
        {
            extra_roots.push(root);
        }
    }

    // 2. 已知文件（server root 优先于 legacy 根）。
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut known_configs: Vec<DiscoveredConfig> = Vec::new();
    let mut known_ids: HashSet<String> = HashSet::new();
    collect_known_files(
        &workdir_canon,
        server_root.as_ref(),
        &legacy_root,
        options,
        &mut seen_paths,
        &mut known_configs,
        &mut known_ids,
        &mut warnings,
    );

    // 3. 泛发现：server root → legacy 根 → extra roots。
    let mut roots_for_scan: Vec<&Root> = Vec::new();
    if let Some(server) = &server_root {
        roots_for_scan.push(server);
    }
    roots_for_scan.push(&legacy_root);
    roots_for_scan.extend(extra_roots.iter());

    let mut state = ScanState {
        workdir: workdir_canon.clone(),
        options,
        warnings: std::mem::take(&mut warnings),
        seen_paths,
        known_count: known_configs.len(),
        candidates: Vec::new(),
        truncated: false,
    };
    for root in &roots_for_scan {
        match &root.kind {
            RootKind::Extra(_) => {
                // 解析阶段已确认是 workdir 内的真实目录；仍保守复核一次。
                if let Ok(meta) = fs::symlink_metadata(&root.path) {
                    if meta.is_dir() && !meta.file_type().is_symlink() {
                        // extra root 位于 plugins/mods 之下时，其下 `data` 目录同样排除。
                        let data_excluded = root.rel_from_workdir.split('/').any(|part| {
                            let lower = part.to_ascii_lowercase();
                            lower == "plugins" || lower == "mods"
                        });
                        let _ = walk_dir(
                            &mut state,
                            root,
                            Zone::Extra,
                            &root.path,
                            "",
                            0,
                            data_excluded,
                        );
                    }
                }
            }
            _ => {
                if options.max_depth >= 1 {
                    for (zone, dirname) in [
                        (Zone::Config, "config"),
                        (Zone::Plugins, "plugins"),
                        (Zone::Mods, "mods"),
                    ] {
                        let dir = root.path.join(dirname);
                        let display = join_rel(&root.rel_from_workdir, dirname);
                        match fs::symlink_metadata(&dir) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                state
                                    .warnings
                                    .push(format!("跳过符号链接目录：`{display}`"));
                            }
                            Ok(meta) if meta.is_dir() => {
                                let data_excluded = matches!(zone, Zone::Plugins | Zone::Mods);
                                if !walk_dir(
                                    &mut state,
                                    root,
                                    zone,
                                    &dir,
                                    dirname,
                                    1,
                                    data_excluded,
                                ) {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        if state.truncated {
                            break;
                        }
                    }
                }
            }
        }
        if state.truncated {
            break;
        }
    }

    let mut candidates = std::mem::take(&mut state.candidates);
    let mut warnings = std::mem::take(&mut state.warnings);
    if state.truncated {
        warnings.push(format!(
            "泛发现数量达到 max_files 上限（{}），已截断其余候选",
            options.max_files
        ));
    }

    // 4. ID 归一化/去冲突 + 确定性排序。
    assign_ids(&mut candidates, &known_ids, &mut warnings);
    candidates.sort_by(|a, b| {
        a.category
            .as_str()
            .cmp(b.category.as_str())
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut configs = known_configs;
    configs.extend(candidates.into_iter().map(Candidate::into_discovered));

    // 5. 组件检测（主根：server root 与 legacy 根）。
    let mut detection_roots: Vec<(PathBuf, String)> = Vec::new();
    if let Some(server) = &server_root {
        detection_roots.push((server.path.clone(), server.rel_from_workdir.clone()));
    }
    detection_roots.push((legacy_root.path.clone(), String::new()));
    let components = detect_components(&detection_roots, &mut warnings);

    // 6. 扫描根标签（不含绝对路径）。
    let mut scanned_roots: Vec<String> = Vec::new();
    if server_root.is_some() {
        scanned_roots.push("server".to_owned());
    }
    scanned_roots.push("workdir".to_owned());
    for extra in &extra_roots {
        if let RootKind::Extra(name) = &extra.kind {
            scanned_roots.push(format!("extra:{name}"));
        }
    }

    Ok(DiscoveryReport {
        configs,
        components,
        warnings,
        scanned_roots,
    })
}

// ---------------------------------------------------------------------------
// 已知文件表
// ---------------------------------------------------------------------------

struct KnownFile {
    rel: &'static str,
    id: &'static str,
    format: ConfigFormat,
    name: &'static str,
    description: &'static str,
    component: Option<&'static str>,
}

/// 已知 Minecraft 文件（顺序即输出顺序）：
/// server.properties, ops, whitelist, banned_players, banned_ips, bukkit, spigot,
/// paper.global, paper.world_defaults。
const KNOWN_FILES: [KnownFile; 9] = [
    KnownFile {
        rel: "server.properties",
        id: "minecraft.server.properties",
        format: ConfigFormat::Properties,
        name: "Minecraft 服务端设置（server.properties）",
        description: "Minecraft 服务端核心设置；修改通常需要重启服务端。",
        component: None,
    },
    KnownFile {
        rel: "ops.json",
        id: "minecraft.ops",
        format: ConfigFormat::Json,
        name: "Minecraft 管理员列表（ops.json）",
        description: "Minecraft 管理员（OP）名单（JSON 数组）；属于玩家数据类配置。",
        component: None,
    },
    KnownFile {
        rel: "whitelist.json",
        id: "minecraft.whitelist",
        format: ConfigFormat::Json,
        name: "Minecraft 白名单（whitelist.json）",
        description: "Minecraft 白名单玩家列表（JSON 数组）；属于玩家数据类配置。",
        component: None,
    },
    KnownFile {
        rel: "banned-players.json",
        id: "minecraft.banned_players",
        format: ConfigFormat::Json,
        name: "Minecraft 封禁玩家列表（banned-players.json）",
        description: "Minecraft 被封禁玩家列表（JSON 数组）；属于玩家数据类配置。",
        component: None,
    },
    KnownFile {
        rel: "banned-ips.json",
        id: "minecraft.banned_ips",
        format: ConfigFormat::Json,
        name: "Minecraft 封禁 IP 列表（banned-ips.json）",
        description: "Minecraft 被封禁 IP 列表（JSON 数组）；属于玩家数据类配置。",
        component: None,
    },
    KnownFile {
        rel: "bukkit.yml",
        id: "minecraft.bukkit",
        format: ConfigFormat::Yaml,
        name: "Bukkit 设置（bukkit.yml）",
        description: "Bukkit 服务端设置；修改通常需要重启服务端。",
        component: Some("bukkit"),
    },
    KnownFile {
        rel: "spigot.yml",
        id: "minecraft.spigot",
        format: ConfigFormat::Yaml,
        name: "Spigot 设置（spigot.yml）",
        description: "Spigot 服务端设置；修改通常需要重启服务端。",
        component: Some("spigot"),
    },
    KnownFile {
        rel: "config/paper-global.yml",
        id: "minecraft.paper.global",
        format: ConfigFormat::Yaml,
        name: "Paper 全局设置（config/paper-global.yml）",
        description: "Paper 全局设置；修改通常需要重启服务端。",
        component: Some("paper"),
    },
    KnownFile {
        rel: "config/paper-world-defaults.yml",
        id: "minecraft.paper.world_defaults",
        format: ConfigFormat::Yaml,
        name: "Paper 世界默认设置（config/paper-world-defaults.yml）",
        description: "Paper 世界默认设置；修改通常需要重启服务端。",
        component: Some("paper"),
    },
];

// ---------------------------------------------------------------------------
// 根解析
// ---------------------------------------------------------------------------

/// 发现根类型。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RootKind {
    /// server root（`working_directory` 解析结果）。
    Server,
    /// legacy 根（workdir 本身）。
    Legacy,
    /// extra root（`Extra(name)`，`name` 为相对 workdir 的正斜杠路径）。
    Extra(String),
}

impl RootKind {
    fn root(&self) -> SourceRoot {
        match self {
            RootKind::Server => SourceRoot::Server,
            RootKind::Legacy => SourceRoot::Workdir,
            RootKind::Extra(name) => SourceRoot::Extra(name.clone()),
        }
    }
}

/// 已解析的发现根。
#[derive(Debug, Clone)]
struct Root {
    kind: RootKind,
    /// 根的真实路径（已 canonicalize，位于 workdir 内）。
    path: PathBuf,
    /// 根相对 workdir 的正斜杠路径（legacy 根为空串）。
    rel_from_workdir: String,
}

/// 校验并 canonicalize workdir。
fn canonicalize_workdir(workdir: &Path) -> ConfigResult<PathBuf> {
    let meta = match fs::metadata(workdir) {
        Ok(meta) => meta,
        Err(error) => {
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                ConfigErrorCode::ConfigInvalidArgument
            } else {
                ConfigErrorCode::ConfigWriteFailed
            };
            return Err(ConfigError::new(
                code,
                format!("workdir 不可访问（{}）", error.kind()),
            ));
        }
    };
    if !meta.is_dir() {
        return Err(ConfigError::invalid_argument("workdir 不是目录"));
    }
    match fs::canonicalize(workdir) {
        Ok(path) => Ok(strip_verbatim(path)),
        Err(error) => Err(ConfigError::new(
            ConfigErrorCode::ConfigWriteFailed,
            format!("workdir 无法解析真实路径（{}）", error.kind()),
        )),
    }
}

/// 解析 server root。仅在根真实存在（目录、非符号链接、位于 workdir 内）且不等于 workdir 时返回 `Some`。
fn resolve_server_root(
    workdir: &Path,
    raw: Option<&str>,
    warnings: &mut Vec<String>,
) -> Option<Root> {
    let default = workdir.join("server");
    let explicit = raw.map(str::trim).filter(|text| !text.is_empty());
    let candidate: PathBuf = match explicit {
        None => default.clone(),
        Some(text) => {
            let path = Path::new(text);
            if path.is_absolute() {
                let norm = normalize_absolute(path);
                if !path_within(&norm, workdir) {
                    warnings
                        .push("working_directory 指向 workdir 之外，已回退到 `server`".to_owned());
                    default.clone()
                } else {
                    let rel = strip_base(workdir, &norm).unwrap_or_default();
                    let rel_disp = if rel.is_empty() { ".".to_owned() } else { rel };
                    match fs::symlink_metadata(&norm) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            warnings.push(format!(
                                "working_directory `{rel_disp}` 是符号链接，已回退到 `server`"
                            ));
                            default.clone()
                        }
                        Ok(meta) if !meta.is_dir() => {
                            warnings.push(format!(
                                "working_directory `{rel_disp}` 不是目录，已回退到 `server`"
                            ));
                            default.clone()
                        }
                        Ok(_) => match fs::canonicalize(&norm) {
                            Ok(canonical) => {
                                let canonical = strip_verbatim(canonical);
                                if path_within(&canonical, workdir) {
                                    canonical
                                } else {
                                    warnings.push(
                                        "working_directory 真实路径位于 workdir 之外，已回退到 `server`"
                                            .to_owned(),
                                    );
                                    default.clone()
                                }
                            }
                            Err(_) => {
                                warnings.push(format!(
                                    "working_directory `{rel_disp}` 无法解析真实路径，已回退到 `server`"
                                ));
                                default.clone()
                            }
                        },
                        Err(_) => {
                            warnings.push(format!(
                                "working_directory `{rel_disp}` 不存在，已回退到 `server`"
                            ));
                            default.clone()
                        }
                    }
                }
            } else {
                match resolve_relative_under(workdir, text) {
                    Some(path) => path,
                    None => {
                        warnings.push(format!(
                            "working_directory `{text}` 越出 workdir，已回退到 `server`"
                        ));
                        default.clone()
                    }
                }
            }
        }
    };

    let rel_disp = strip_base(workdir, &candidate).unwrap_or_default();
    let label = if rel_disp.is_empty() {
        "server".to_owned()
    } else {
        rel_disp
    };
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        // 默认/相对根尚未创建：不扫描，也不告警（服务端目录可能稍后才生成）。
        Err(_) => return None,
    };
    if meta.file_type().is_symlink() {
        warnings.push(format!("server 根 `{label}` 是符号链接，已跳过"));
        return None;
    }
    if !meta.is_dir() {
        warnings.push(format!("server 根 `{label}` 不是目录，已跳过"));
        return None;
    }
    let canonical = match fs::canonicalize(&candidate) {
        Ok(canonical) => strip_verbatim(canonical),
        Err(_) => {
            warnings.push(format!("server 根 `{label}` 无法解析真实路径，已跳过"));
            return None;
        }
    };
    if !path_within(&canonical, workdir) {
        warnings.push("server 根真实路径位于 workdir 之外，已跳过".to_owned());
        return None;
    }
    if canonical == workdir {
        // 视作 legacy 根，避免重复扫描。
        return None;
    }
    let rel = strip_base(workdir, &canonical).unwrap_or_default();
    if rel.is_empty() {
        return None;
    }
    Some(Root {
        kind: RootKind::Server,
        path: canonical,
        rel_from_workdir: rel,
    })
}

/// 解析 extra root。仅返回真实存在、非符号链接、位于 workdir 内且不重复的目录。
fn resolve_extra_root(
    workdir: &Path,
    raw: &str,
    seen: &mut HashSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> Option<Root> {
    let text = raw.trim();
    if text.is_empty() {
        warnings.push("extra_roots 含空值，已跳过".to_owned());
        return None;
    }
    let path = Path::new(text);
    let candidate: PathBuf = if path.is_absolute() {
        let norm = normalize_absolute(path);
        if !path_within(&norm, workdir) {
            warnings.push("额外根（绝对路径）位于 workdir 之外，已跳过".to_owned());
            return None;
        }
        norm
    } else {
        match resolve_relative_under(workdir, text) {
            Some(path) => path,
            None => {
                warnings.push(format!("额外根 `{text}` 越出 workdir，已跳过"));
                return None;
            }
        }
    };
    let rel_disp = strip_base(workdir, &candidate).unwrap_or_default();
    let display = if rel_disp.is_empty() {
        "workdir".to_owned()
    } else {
        rel_disp
    };
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(_) => {
            warnings.push(format!("额外根 `{display}` 不存在，已跳过"));
            return None;
        }
    };
    if meta.file_type().is_symlink() {
        warnings.push(format!("额外根 `{display}` 是符号链接，已跳过"));
        return None;
    }
    if !meta.is_dir() {
        warnings.push(format!("额外根 `{display}` 不是目录，已跳过"));
        return None;
    }
    let canonical = match fs::canonicalize(&candidate) {
        Ok(canonical) => strip_verbatim(canonical),
        Err(_) => {
            warnings.push(format!("额外根 `{display}` 无法解析真实路径，已跳过"));
            return None;
        }
    };
    if !path_within(&canonical, workdir) {
        warnings.push("额外根真实路径位于 workdir 之外，已跳过".to_owned());
        return None;
    }
    if canonical == workdir {
        warnings.push("额外根不能是 workdir 本身，已跳过".to_owned());
        return None;
    }
    // 显式配置的 extra root 若本身是排除目录（隐藏目录、logs/cache/world*/backup* 等），
    // 同样不扫描（避免把 `.atlas` 自身状态、世界/备份数据等当作配置）。
    let final_name = canonical
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if is_excluded_dir(&final_name, false) {
        warnings.push(format!(
            "额外根 `{display}` 属于排除目录（隐藏/日志/缓存/世界/备份等），已跳过"
        ));
        return None;
    }
    if !seen.insert(canonical.clone()) {
        warnings.push(format!("额外根 `{display}` 重复，已跳过"));
        return None;
    }
    let rel = strip_base(workdir, &canonical).unwrap_or_default();
    if rel.is_empty() {
        warnings.push("额外根不能是 workdir 本身，已跳过".to_owned());
        return None;
    }
    Some(Root {
        kind: RootKind::Extra(rel.clone()),
        path: canonical,
        rel_from_workdir: rel,
    })
}

// ---------------------------------------------------------------------------
// 已知文件
// ---------------------------------------------------------------------------

enum FileProbe {
    Regular(fs::Metadata),
    Symlink,
    Other,
    Missing,
    Error,
}

fn probe_file(path: &Path) -> FileProbe {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                FileProbe::Symlink
            } else if meta.is_file() {
                FileProbe::Regular(meta)
            } else {
                FileProbe::Other
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileProbe::Missing,
        Err(_) => FileProbe::Error,
    }
}

/// 已知文件相对路径中是否经过符号链接目录（例如 `config` 是符号链接）。
fn ancestor_is_symlink(root: &Path, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() <= 1 {
        return false;
    }
    let mut current = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn collect_known_files(
    workdir: &Path,
    server_root: Option<&Root>,
    legacy_root: &Root,
    options: &DiscoveryOptions,
    seen_paths: &mut HashSet<PathBuf>,
    configs: &mut Vec<DiscoveredConfig>,
    known_ids: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) {
    for known in KNOWN_FILES.iter() {
        let mut found: Vec<(&Root, PathBuf, fs::Metadata)> = Vec::new();

        if let Some(server) = server_root {
            let display = join_rel(&server.rel_from_workdir, known.rel);
            if ancestor_is_symlink(&server.path, known.rel) {
                warnings.push(format!("跳过位于符号链接目录中的已知文件：`{display}`"));
            } else {
                let path = server.path.join(known.rel);
                match probe_file(&path) {
                    FileProbe::Regular(meta) => found.push((server, path, meta)),
                    FileProbe::Symlink => warnings.push(format!("跳过符号链接：`{display}`")),
                    FileProbe::Other => {
                        warnings.push(format!("已知文件不是常规文件，已跳过：`{display}`"))
                    }
                    FileProbe::Error => {
                        warnings.push(format!("无法读取文件元数据，已跳过：`{display}`"))
                    }
                    FileProbe::Missing => {}
                }
            }
        }

        let legacy_display = join_rel(&legacy_root.rel_from_workdir, known.rel);
        if ancestor_is_symlink(&legacy_root.path, known.rel) {
            warnings.push(format!(
                "跳过位于符号链接目录中的已知文件：`{legacy_display}`"
            ));
        } else {
            let legacy_path = legacy_root.path.join(known.rel);
            match probe_file(&legacy_path) {
                FileProbe::Regular(meta) => found.push((legacy_root, legacy_path, meta)),
                FileProbe::Symlink => warnings.push(format!("跳过符号链接：`{legacy_display}`")),
                FileProbe::Other => {
                    warnings.push(format!("已知文件不是常规文件，已跳过：`{legacy_display}`"))
                }
                FileProbe::Error => {
                    warnings.push(format!("无法读取文件元数据，已跳过：`{legacy_display}`"))
                }
                FileProbe::Missing => {}
            }
        }

        if found.is_empty() {
            continue;
        }
        if found.len() > 1 {
            let displays: Vec<String> = found
                .iter()
                .map(|(root, _, _)| join_rel(&root.rel_from_workdir, known.rel))
                .collect();
            warnings.push(format!(
                "已知文件 `{}` 同时存在于 server 根与 workdir 根（{}），已采用 server 根版本",
                known.rel,
                displays.join("、")
            ));
        }

        let (root, path, meta) = &found[0];
        let relative_path = join_rel(&root.rel_from_workdir, known.rel);
        if meta.len() > options.max_file_bytes {
            warnings.push(format!(
                "文件超过大小上限（{} 字节 > {} 字节），已跳过：`{relative_path}`",
                meta.len(),
                options.max_file_bytes
            ));
            continue;
        }
        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => strip_verbatim(canonical),
            Err(_) => {
                warnings.push(format!("无法解析文件真实路径，已跳过：`{relative_path}`"));
                continue;
            }
        };
        if !path_within(&canonical, workdir) {
            warnings.push(format!(
                "已知文件真实路径位于 workdir 之外，已跳过：`{relative_path}`"
            ));
            continue;
        }
        if !seen_paths.insert(canonical) {
            warnings.push(format!("重复的物理文件，已跳过：`{relative_path}`"));
            continue;
        }
        let id = match ConfigId::parse(known.id) {
            Ok(id) => id,
            Err(_) => {
                warnings.push(format!("内置配置 ID 非法，已跳过：`{}`", known.id));
                continue;
            }
        };
        known_ids.insert(known.id.to_owned());
        configs.push(DiscoveredConfig {
            id,
            name: known.name.to_owned(),
            description: known.description.to_owned(),
            category: ConfigCategory::Minecraft,
            format: known.format.clone(),
            root: root.kind.root(),
            relative_path,
            size: meta.len(),
            known: true,
            schema_id: Some(known.id.to_owned()),
            writable_by_default: true,
            component: known.component.map(str::to_owned),
        });
    }
}

// ---------------------------------------------------------------------------
// 泛发现遍历
// ---------------------------------------------------------------------------

/// 泛发现区域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Config,
    Plugins,
    Mods,
    Extra,
}

impl Zone {
    fn prefix(self) -> &'static str {
        match self {
            Zone::Config => "minecraft.config",
            Zone::Plugins => "minecraft.plugins",
            Zone::Mods => "minecraft.mods",
            Zone::Extra => "discovered",
        }
    }

    fn category(self) -> ConfigCategory {
        match self {
            Zone::Config => ConfigCategory::Minecraft,
            Zone::Plugins => ConfigCategory::Plugin,
            Zone::Mods => ConfigCategory::Mod,
            Zone::Extra => ConfigCategory::Discovered,
        }
    }

    fn component(self) -> Option<&'static str> {
        match self {
            Zone::Config | Zone::Extra => None,
            Zone::Plugins => Some("plugin"),
            Zone::Mods => Some("mod"),
        }
    }

    fn zone_dir(self) -> Option<&'static str> {
        match self {
            Zone::Config => Some("config"),
            Zone::Plugins => Some("plugins"),
            Zone::Mods => Some("mods"),
            Zone::Extra => None,
        }
    }
}

/// 泛发现候选（ID 冲突处理前的中间结构）。
struct Candidate {
    base_id: String,
    id: String,
    name: String,
    description: String,
    category: ConfigCategory,
    format: ConfigFormat,
    root: SourceRoot,
    relative_path: String,
    size: u64,
    component: Option<String>,
}

impl Candidate {
    fn into_discovered(self) -> DiscoveredConfig {
        let id = ConfigId::parse(&self.id).unwrap_or_else(|_| {
            ConfigId::parse("discovered.file").expect("静态 ID `discovered.file` 合法")
        });
        DiscoveredConfig {
            id,
            name: self.name,
            description: self.description,
            category: self.category,
            format: self.format,
            root: self.root,
            relative_path: self.relative_path,
            size: self.size,
            known: false,
            schema_id: None,
            writable_by_default: false,
            component: self.component,
        }
    }
}

/// 泛扫描状态（跨根共享去重/数量上限/warning）。
struct ScanState<'a> {
    workdir: PathBuf,
    options: &'a DiscoveryOptions,
    warnings: Vec<String>,
    seen_paths: HashSet<PathBuf>,
    known_count: usize,
    candidates: Vec<Candidate>,
    truncated: bool,
}

impl ScanState<'_> {
    fn cap_reached(&self) -> bool {
        self.known_count + self.candidates.len() >= self.options.max_files
    }
}

/// 目录名是否排除。`data` 仅在 `plugins`/`mods` 语境下排除（`under_plugins_or_mods`）。
fn is_excluded_dir(name: &str, under_plugins_or_mods: bool) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "logs" | "cache" | "libraries" | "versions" | "crash-reports" | "world" | "backup"
    ) {
        return true;
    }
    if lower.starts_with("world") || lower.starts_with("backup") {
        return true;
    }
    if lower == "data" && under_plugins_or_mods {
        return true;
    }
    false
}

/// 泛发现文件是否排除（含扩展名/隐藏/后缀/密钥/玩家数据/已知 basename 规则）。
fn is_excluded_generic_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with('.') {
        return true;
    }
    if lower.starts_with("id_rsa") {
        return true;
    }
    if lower == "usercache.json" || lower == "version_history.json" {
        return true;
    }
    if GENERIC_SKIP_BASENAMES.contains(&lower.as_str()) {
        return true;
    }
    if EXCLUDED_FILE_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return true;
    }
    match lower.rsplit_once('.') {
        Some((_, extension)) => !CONFIG_EXTENSIONS.contains(&extension),
        None => false,
    }
}

/// 递归扫描一个目录。返回 `false` 表示已达 `max_files` 上限、应停止后续扫描。
fn walk_dir(
    state: &mut ScanState,
    root: &Root,
    zone: Zone,
    dir_abs: &Path,
    rel_dir: &str,
    depth: usize,
    data_excluded: bool,
) -> bool {
    if depth > state.options.max_depth {
        return true;
    }
    let reader = match fs::read_dir(dir_abs) {
        Ok(reader) => reader,
        Err(_) => {
            let display = if rel_dir.is_empty() {
                root_label(&root.rel_from_workdir)
            } else {
                join_rel(&root.rel_from_workdir, rel_dir)
            };
            state
                .warnings
                .push(format!("无法读取目录 `{display}`，已跳过"));
            return true;
        }
    };
    let mut entries: Vec<(String, fs::DirEntry)> = Vec::new();
    for entry in reader {
        match entry {
            Ok(entry) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                entries.push((name, entry));
            }
            Err(_) => {
                let display = join_rel(&root.rel_from_workdir, rel_dir);
                state
                    .warnings
                    .push(format!("读取目录项失败，已跳过：`{display}`"));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, entry) in entries {
        let abs = entry.path();
        let rel = join_rel(rel_dir, &name);
        let display = join_rel(&root.rel_from_workdir, &rel);
        let meta = match fs::symlink_metadata(&abs) {
            Ok(meta) => meta,
            Err(_) => {
                state
                    .warnings
                    .push(format!("无法读取文件元数据，已跳过：`{display}`"));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            state.warnings.push(format!("跳过符号链接：`{display}`"));
            continue;
        }
        if meta.is_dir() {
            if is_excluded_dir(&name, data_excluded) {
                continue;
            }
            if depth + 1 > state.options.max_depth {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let child_data_excluded = data_excluded || matches!(lower.as_str(), "plugins" | "mods");
            if !walk_dir(
                state,
                root,
                zone,
                &abs,
                &rel,
                depth + 1,
                child_data_excluded,
            ) {
                return false;
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if is_excluded_generic_file(&name) {
            continue;
        }
        let extension = match Path::new(&name)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
        {
            Some(extension) if CONFIG_EXTENSIONS.contains(&extension.as_str()) => extension,
            _ => continue,
        };
        let format = match ConfigFormat::from_extension(&extension) {
            Some(format) => format,
            None => continue,
        };
        if meta.len() > state.options.max_file_bytes {
            state.warnings.push(format!(
                "文件超过大小上限（{} 字节 > {} 字节），已跳过：`{display}`",
                meta.len(),
                state.options.max_file_bytes
            ));
            continue;
        }
        let canonical = match fs::canonicalize(&abs) {
            Ok(canonical) => strip_verbatim(canonical),
            Err(_) => {
                state
                    .warnings
                    .push(format!("无法解析文件真实路径，已跳过：`{display}`"));
                continue;
            }
        };
        if !path_within(&canonical, &state.workdir) {
            state.warnings.push(format!(
                "文件真实路径位于 workdir 之外，已跳过：`{display}`"
            ));
            continue;
        }
        if state.seen_paths.contains(&canonical) {
            state
                .warnings
                .push(format!("重复的物理文件，已跳过：`{display}`"));
            continue;
        }
        if state.cap_reached() {
            state.truncated = true;
            return false;
        }
        let candidate = make_candidate(root, zone, &rel, &format, meta.len());
        state.seen_paths.insert(canonical);
        state.candidates.push(candidate);
    }
    true
}

/// 由文件相对路径构造泛发现候选（基础 ID、名称、描述；ID 冲突在后续统一处理）。
fn make_candidate(
    root: &Root,
    zone: Zone,
    rel: &str,
    format: &ConfigFormat,
    size: u64,
) -> Candidate {
    let id_rel = match zone.zone_dir() {
        Some(dir) => rel
            .strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(rel),
        None => rel,
    };
    let parts: Vec<&str> = id_rel.split('/').filter(|part| !part.is_empty()).collect();
    let mut raw_parts: Vec<String> = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        if index + 1 == parts.len() {
            let stem = Path::new(part)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(part);
            raw_parts.push(stem.to_owned());
        } else {
            raw_parts.push((*part).to_owned());
        }
    }
    let segments = slug_path_components(&raw_parts);
    let base_id = build_base_id(zone.prefix(), &segments);
    let display = join_rel(&root.rel_from_workdir, rel);
    let (name, description) = match zone {
        Zone::Config => (
            format!("Minecraft 配置：{display}"),
            "自动发现的 Minecraft 配置文件（未经过 Schema 校验，默认只读）。".to_owned(),
        ),
        Zone::Plugins => {
            let name = match id_rel.split_once('/') {
                Some((plugin, rest)) if !rest.is_empty() => {
                    format!("插件 {plugin} 配置：{rest}")
                }
                _ => format!("插件配置：{id_rel}"),
            };
            (
                name,
                "自动发现的插件配置文件（未经过 Schema 校验，默认只读）。".to_owned(),
            )
        }
        Zone::Mods => (
            format!("模组配置：{id_rel}"),
            "自动发现的模组配置文件（未经过 Schema 校验，默认只读）。".to_owned(),
        ),
        Zone::Extra => {
            let root_name = match &root.kind {
                RootKind::Extra(name) => name.clone(),
                _ => root_label(&root.rel_from_workdir),
            };
            (
                format!("外部配置：{id_rel}"),
                format!(
                    "额外根 `{root_name}` 中自动发现的配置文件（未经过 Schema 校验，默认只读）。"
                ),
            )
        }
    };
    Candidate {
        id: base_id.clone(),
        base_id,
        name,
        description,
        category: zone.category(),
        format: format.clone(),
        root: root.kind.root(),
        relative_path: display,
        size,
        component: zone.component().map(str::to_owned),
    }
}

// ---------------------------------------------------------------------------
// ID 生成
// ---------------------------------------------------------------------------

/// 小写化、非 `[a-z0-9]` 连续替换为 `_`、去首尾 `_`。
fn slug_piece(text: &str) -> String {
    let mut out = String::new();
    let mut pending_underscore = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_underscore && !out.is_empty() {
                out.push('_');
            }
            pending_underscore = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            pending_underscore = true;
        }
    }
    out
}

/// 规范化单个 slug 段：截断到 48 字符、空段用 `file`、数字开头加 `n_` 前缀。
fn normalize_segment(mut slug: String) -> String {
    if slug.len() > MAX_SLUG_SEGMENT_LEN {
        slug.truncate(MAX_SLUG_SEGMENT_LEN);
        while slug.ends_with('_') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        return "file".to_owned();
    }
    if slug
        .as_bytes()
        .first()
        .map(|byte| byte.is_ascii_digit())
        .unwrap_or(false)
    {
        slug = format!("n_{slug}");
    }
    slug
}

/// 把路径各组成部分（目录名/文件 stem）转成 slug 段；段内 `.` 作为段分隔符保留。
fn slug_path_components(parts: &[String]) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    for part in parts {
        let mut added = false;
        for piece in part.split('.') {
            let slug = slug_piece(piece);
            if slug.is_empty() {
                continue;
            }
            segments.push(normalize_segment(slug));
            added = true;
        }
        if !added {
            segments.push("file".to_owned());
        }
    }
    if segments.is_empty() {
        segments.push("file".to_owned());
    }
    segments
}

/// 拼接基础 ID（`prefix.seg1.seg2...`），保证总长度 ≤ 120；过长时从尾部丢弃段。
fn build_base_id(prefix: &str, segments: &[String]) -> String {
    let mut segs: Vec<String> = if segments.is_empty() {
        vec!["file".to_owned()]
    } else {
        segments.to_vec()
    };
    loop {
        let id = format!("{prefix}.{}", segs.join("."));
        if id.len() <= MAX_BASE_ID_LEN {
            return id;
        }
        if segs.len() > 1 {
            segs.pop();
            continue;
        }
        let budget = MAX_BASE_ID_LEN.saturating_sub(prefix.len() + 1);
        let mut last = segs.pop().unwrap_or_else(|| "file".to_owned());
        last.truncate(budget);
        while last.ends_with('_') {
            last.pop();
        }
        if last.is_empty() {
            last = "file".to_owned();
        }
        return format!("{prefix}.{last}");
    }
}

/// FNV-1a 64 位哈希。
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 稳定哈希后缀：FNV-1a 64 的十六进制后 6 位。
fn stable_hash6(seed: &str) -> String {
    let hex = format!("{:016x}", fnv1a64(seed.as_bytes()));
    hex[hex.len() - 6..].to_owned()
}

/// 分配最终 ID：同一基础 ID 对应多个文件（或与已知 ID 冲突）时，**所有冲突项**追加
/// `--<hash6>`（基于 `relative_path`，稳定），并记录 warning；随后校验 [`ConfigId`] 规则。
fn assign_ids(
    candidates: &mut [Candidate],
    known_ids: &HashSet<String>,
    warnings: &mut Vec<String>,
) {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for candidate in candidates.iter() {
        groups
            .entry(candidate.base_id.clone())
            .or_default()
            .push(candidate.relative_path.clone());
    }
    let mut used: HashSet<String> = known_ids.clone();
    let mut warned_bases: HashSet<String> = HashSet::new();

    for candidate in candidates.iter_mut() {
        let base = candidate.base_id.clone();
        let collides_peer = groups
            .get(&base)
            .map(|files| files.len() > 1)
            .unwrap_or(false);
        let collides_known = used.contains(&base);
        let mut id = base.clone();

        if collides_peer || collides_known {
            if warned_bases.insert(base.clone()) {
                if collides_known {
                    warnings.push(format!(
                        "配置 ID 与已知配置冲突：`{base}`（`{}`），已追加稳定哈希后缀 `--<hash6>`",
                        candidate.relative_path
                    ));
                } else {
                    let files = groups
                        .get(&base)
                        .map(|files| files.join("、"))
                        .unwrap_or_default();
                    warnings.push(format!(
                        "配置 ID 冲突：`{base}` 对应多个文件（{files}），已为冲突项追加稳定哈希后缀 `--<hash6>`"
                    ));
                }
            }
            let mut attempt: u32 = 0;
            loop {
                let seed = if attempt == 0 {
                    candidate.relative_path.clone()
                } else {
                    format!("{}#{attempt}", candidate.relative_path)
                };
                let suffixed = format!("{base}--{}", stable_hash6(&seed));
                if suffixed.len() <= MAX_ID_LEN
                    && !used.contains(&suffixed)
                    && ConfigId::parse(&suffixed).is_ok()
                {
                    id = suffixed;
                    break;
                }
                attempt += 1;
                if attempt > 64 {
                    // 极罕见（哈希碰撞/超长）：退回数字后缀。
                    let mut numeric: u32 = 1;
                    loop {
                        let fallback = format!("{base}--{numeric}");
                        if fallback.len() <= MAX_ID_LEN
                            && !used.contains(&fallback)
                            && ConfigId::parse(&fallback).is_ok()
                        {
                            id = fallback;
                            break;
                        }
                        numeric += 1;
                    }
                    break;
                }
            }
        }

        if ConfigId::parse(&id).is_err() {
            let mut attempt: u32 = 0;
            loop {
                let seed = if attempt == 0 {
                    candidate.relative_path.clone()
                } else {
                    format!("{}#{attempt}", candidate.relative_path)
                };
                let fallback = format!("discovered.file--{}", stable_hash6(&seed));
                if !used.contains(&fallback) && ConfigId::parse(&fallback).is_ok() {
                    id = fallback;
                    break;
                }
                attempt += 1;
                if attempt > 64 {
                    id = "discovered.file".to_owned();
                    break;
                }
            }
            warnings.push(format!(
                "配置 ID 无法通过校验，已回退到 `{id}`（`{}`）",
                candidate.relative_path
            ));
        }

        candidate.id = id.clone();
        used.insert(id);
    }
}

// ---------------------------------------------------------------------------
// 组件检测
// ---------------------------------------------------------------------------

const PAPER_CONFIG_FILES: [&str; 2] =
    ["config/paper-global.yml", "config/paper-world-defaults.yml"];
const FABRIC_LAUNCHER_JARS: [&str; 2] = ["fabric-server-launch.jar", "fabric-server-launcher.jar"];

#[derive(Debug, Default)]
struct RootFacts {
    prefix: String,
    paper_config: Vec<String>,
    paper_jars: Vec<String>,
    paper_versions: Vec<String>,
    spigot_yml: bool,
    spigot_jars: Vec<String>,
    bukkit_yml: bool,
    bukkit_jars: Vec<String>,
    fabric_launcher: Vec<String>,
    fabric_mod_json: bool,
    mod_jars: usize,
    forge_libraries: bool,
    forge_jars: Vec<String>,
    forge_configs: Vec<String>,
    forge_run_marker: Option<String>,
    neoforge_libraries: bool,
    neoforge_jars: Vec<String>,
    neoforge_configs: Vec<String>,
    neoforge_run_marker: Option<String>,
    vanilla_jars: Vec<String>,
    server_properties: bool,
    version_history: bool,
    version_json: bool,
    version: Option<String>,
    version_source: Option<String>,
}

enum RunMarker {
    Forge,
    NeoForge,
}

/// 读取目录项（按名称排序；跳过符号链接项）。读取失败返回 `None`。
fn list_dir_entries(dir: &Path) -> Option<Vec<(String, fs::FileType)>> {
    let reader = fs::read_dir(dir).ok()?;
    let mut entries: Vec<(String, fs::FileType)> = Vec::new();
    for entry in reader.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        entries.push((name, file_type));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Some(entries)
}

/// 读取文件（不跟随符号链接；限制字节数）。
fn read_small_text(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut buffer: Vec<u8> = Vec::new();
    file.by_ref()
        .take(max_bytes)
        .read_to_end(&mut buffer)
        .ok()?;
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// 逐段检查相对路径（`/` 分隔）的符号链接；返回末段元数据（中间段必须是目录）。
fn safe_meta(root: &Path, rel: &str) -> Option<fs::Metadata> {
    let parts: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let mut current = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let is_last = index + 1 == parts.len();
        if is_last {
            return Some(meta);
        }
        if !meta.is_dir() {
            return None;
        }
    }
    None
}

fn safe_file(root: &Path, rel: &str) -> bool {
    safe_meta(root, rel)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

fn safe_dir(root: &Path, rel: &str) -> bool {
    safe_meta(root, rel)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
}

/// 扫描 `run.sh` / `run.bat` 前 16 KiB，探测 Forge/NeoForge 启动标记（`neoforge` 优先）。
fn scan_run_script(path: &Path) -> Option<RunMarker> {
    let text = read_small_text(path, RUN_SCRIPT_READ_BYTES)?.to_ascii_lowercase();
    if text.contains("neoforge") {
        Some(RunMarker::NeoForge)
    } else if text.contains("forge") {
        Some(RunMarker::Forge)
    } else {
        None
    }
}

fn collect_root_facts(root: &Path, prefix: &str, warnings: &mut Vec<String>) -> RootFacts {
    let mut facts = RootFacts {
        prefix: prefix.to_owned(),
        ..RootFacts::default()
    };
    let label = root_label(prefix);
    let entries = match list_dir_entries(root) {
        Some(entries) => entries,
        None => {
            warnings.push(format!("无法读取根目录内容，组件探测可能不完整：`{label}`"));
            Vec::new()
        }
    };

    for (name, file_type) in &entries {
        let lower = name.to_ascii_lowercase();
        if file_type.is_file() {
            match lower.as_str() {
                "spigot.yml" => facts.spigot_yml = true,
                "bukkit.yml" => facts.bukkit_yml = true,
                "server.properties" => facts.server_properties = true,
                "version_history.json" => facts.version_history = true,
                "version.json" => facts.version_json = true,
                "fabric.mod.json" => facts.fabric_mod_json = true,
                "run.sh" | "run.bat" => match scan_run_script(&root.join(name)) {
                    Some(RunMarker::NeoForge) => facts.neoforge_run_marker = Some(name.clone()),
                    Some(RunMarker::Forge) => facts.forge_run_marker = Some(name.clone()),
                    None => {}
                },
                _ => {}
            }
            if lower.ends_with(".jar") {
                if lower.starts_with("paper") {
                    facts.paper_jars.push(name.clone());
                } else if lower.starts_with("neoforge") {
                    facts.neoforge_jars.push(name.clone());
                } else if lower.starts_with("forge") {
                    facts.forge_jars.push(name.clone());
                } else if lower.starts_with("spigot") {
                    facts.spigot_jars.push(name.clone());
                } else if lower.starts_with("bukkit") || lower.starts_with("craftbukkit") {
                    facts.bukkit_jars.push(name.clone());
                } else if lower == "server.jar" || lower.starts_with("minecraft_server") {
                    facts.vanilla_jars.push(name.clone());
                } else if FABRIC_LAUNCHER_JARS.contains(&lower.as_str())
                    || lower.starts_with("fabric-loader")
                {
                    facts.fabric_launcher.push(name.clone());
                }
            }
        }
    }

    // Paper 配置文件。
    for rel in PAPER_CONFIG_FILES {
        if safe_file(root, rel) {
            facts.paper_config.push(rel.to_owned());
        }
    }

    // Forge / NeoForge 配置（config/forge-*.toml、config/neoforge-*.toml）。
    if safe_dir(root, "config") {
        if let Some(config_entries) = list_dir_entries(&root.join("config")) {
            for (name, file_type) in config_entries {
                if !file_type.is_file() {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if !lower.ends_with(".toml") {
                    continue;
                }
                if lower.starts_with("neoforge-") {
                    facts.neoforge_configs.push(format!("config/{name}"));
                } else if lower.starts_with("forge-") {
                    facts.forge_configs.push(format!("config/{name}"));
                }
            }
        }
    }

    // 库目录标记。
    if safe_dir(root, "libraries/net/minecraftforge") {
        facts.forge_libraries = true;
    }
    if safe_dir(root, "libraries/net/neoforged") {
        facts.neoforge_libraries = true;
    }
    if safe_dir(root, "libraries/net/fabricmc") {
        facts
            .fabric_launcher
            .push("libraries/net/fabricmc".to_owned());
    }

    // versions/ 下的 paper 标记（最多记录 8 条）。
    if safe_dir(root, "versions") {
        if let Some(version_entries) = list_dir_entries(&root.join("versions")) {
            for (name, file_type) in version_entries {
                if facts.paper_versions.len() >= 8 {
                    break;
                }
                let lower = name.to_ascii_lowercase();
                if lower.contains("paper") {
                    facts.paper_versions.push(format!("versions/{name}"));
                    continue;
                }
                if file_type.is_dir() {
                    if let Some(sub_entries) = list_dir_entries(&root.join("versions").join(&name))
                    {
                        for (sub_name, _) in sub_entries {
                            if sub_name.to_ascii_lowercase().contains("paper") {
                                facts
                                    .paper_versions
                                    .push(format!("versions/{name}/{sub_name}"));
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // mods/*.jar 计数。
    if safe_dir(root, "mods") {
        if let Some(mod_entries) = list_dir_entries(&root.join("mods")) {
            facts.mod_jars = mod_entries
                .iter()
                .filter(|(name, file_type)| {
                    file_type.is_file() && name.to_ascii_lowercase().ends_with(".jar")
                })
                .count();
        }
    }

    // 版本探测：version_history.json 的 currentVersion，或 version.json 的 id/name。
    if let Some(meta) = safe_meta(root, "version_history.json").filter(|meta| meta.is_file()) {
        let display = root_display(prefix, "version_history.json");
        if meta.len() > VERSION_FILE_MAX_BYTES {
            warnings.push(format!(
                "`{display}` 超过 {VERSION_FILE_MAX_BYTES} 字节，已跳过版本探测"
            ));
        } else if let Some(text) =
            read_small_text(&root.join("version_history.json"), VERSION_FILE_MAX_BYTES)
        {
            match json::parse_value(&text) {
                Ok(ConfigValue::Map(fields)) => {
                    if let Some(version) = fields
                        .iter()
                        .find(|(key, _)| key == "currentVersion")
                        .and_then(|(_, value)| value.as_str())
                        .map(str::trim)
                        .filter(|version| !version.is_empty())
                    {
                        facts.version = Some(version.to_owned());
                        facts.version_source = Some("version_history.json".to_owned());
                    }
                }
                Ok(_) => {}
                Err(_) => warnings.push(format!("`{display}` 解析失败，已跳过版本探测")),
            }
        }
    }
    if facts.version.is_none() {
        if let Some(meta) = safe_meta(root, "version.json").filter(|meta| meta.is_file()) {
            if meta.len() <= VERSION_FILE_MAX_BYTES {
                if let Some(text) =
                    read_small_text(&root.join("version.json"), VERSION_FILE_MAX_BYTES)
                {
                    if let Ok(ConfigValue::Map(fields)) = json::parse_value(&text) {
                        let pick = |key: &str| {
                            fields
                                .iter()
                                .find(|(field, _)| field == key)
                                .and_then(|(_, value)| value.as_str())
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(str::to_owned)
                        };
                        if let Some(version) = pick("id").or_else(|| pick("name")) {
                            facts.version = Some(version);
                            facts.version_source = Some("version.json".to_owned());
                        }
                    }
                }
            }
        }
    }

    facts
}

fn root_display(prefix: &str, rel: &str) -> String {
    join_rel(prefix, rel)
}

fn root_label(prefix: &str) -> String {
    if prefix.is_empty() {
        "workdir".to_owned()
    } else {
        prefix.to_owned()
    }
}

fn push_component(
    components: &mut Vec<ComponentInfo>,
    component: DetectedComponent,
    version: Option<String>,
    confidence: Confidence,
    evidence: Vec<String>,
) {
    components.push(ComponentInfo {
        component,
        version,
        confidence,
        evidence,
    });
}

/// 基于主根事实合并组件检测结果（顺序即优先级：Paper > Spigot > Bukkit > NeoForge > Forge > Fabric > Vanilla）。
fn detect_components(
    roots: &[(PathBuf, String)],
    warnings: &mut Vec<String>,
) -> Vec<ComponentInfo> {
    let facts: Vec<RootFacts> = roots
        .iter()
        .map(|(path, prefix)| collect_root_facts(path, prefix, warnings))
        .collect();

    // 版本：按根优先级取第一个探测到的版本。
    let mut version: Option<String> = None;
    let mut version_source: Option<String> = None;
    for root_facts in &facts {
        if version.is_some() {
            break;
        }
        if let Some(detected) = &root_facts.version {
            version = Some(detected.clone());
            if let Some(source) = &root_facts.version_source {
                version_source = Some(root_display(&root_facts.prefix, source));
            }
        }
    }

    let mut components: Vec<ComponentInfo> = Vec::new();

    // ---- Paper ----
    {
        let mut evidence = Vec::new();
        let mut high = false;
        for root_facts in &facts {
            for rel in &root_facts.paper_config {
                high = true;
                evidence.push(format!(
                    "存在 `{}`（Paper 配置文件）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            for rel in &root_facts.paper_jars {
                evidence.push(format!(
                    "存在 `{}`（Paper 服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            if !root_facts.paper_versions.is_empty() {
                let joined = root_facts
                    .paper_versions
                    .iter()
                    .map(|rel| format!("`{}`", root_display(&root_facts.prefix, rel)))
                    .collect::<Vec<_>>()
                    .join("、");
                evidence.push(format!("versions 下存在 paper 标记：{joined}"));
            }
        }
        if !evidence.is_empty() {
            let confidence = if high {
                Confidence::High
            } else {
                Confidence::Medium
            };
            push_component(
                &mut components,
                DetectedComponent::Paper,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    let paper_detected = components
        .iter()
        .any(|info| info.component == DetectedComponent::Paper);

    // ---- Spigot ----
    {
        let mut evidence = Vec::new();
        let mut from_yml = false;
        for root_facts in &facts {
            if root_facts.spigot_yml {
                from_yml = true;
                evidence.push(format!(
                    "存在 `{}`（Spigot 配置）",
                    root_display(&root_facts.prefix, "spigot.yml")
                ));
            }
            for rel in &root_facts.spigot_jars {
                evidence.push(format!(
                    "存在 `{}`（Spigot 服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
        }
        if !evidence.is_empty() {
            // Paper 同时存在时 Spigot 为 Medium；仅 spigot.yml 且无 Paper 时为 High。
            let confidence = if from_yml && !paper_detected {
                Confidence::High
            } else {
                Confidence::Medium
            };
            push_component(
                &mut components,
                DetectedComponent::Spigot,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    // ---- Bukkit ----
    {
        let mut evidence = Vec::new();
        for root_facts in &facts {
            if root_facts.bukkit_yml {
                evidence.push(format!(
                    "存在 `{}`（Bukkit 配置）",
                    root_display(&root_facts.prefix, "bukkit.yml")
                ));
            }
            for rel in &root_facts.bukkit_jars {
                evidence.push(format!(
                    "存在 `{}`（Bukkit 服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
        }
        if !evidence.is_empty() {
            push_component(
                &mut components,
                DetectedComponent::Bukkit,
                version.clone(),
                Confidence::Medium,
                evidence,
            );
        }
    }

    // ---- NeoForge ----
    {
        let mut evidence = Vec::new();
        let mut high = false;
        for root_facts in &facts {
            if root_facts.neoforge_libraries {
                high = true;
                evidence.push(format!(
                    "存在 `{}`（NeoForge 库目录）",
                    root_display(&root_facts.prefix, "libraries/net/neoforged")
                ));
            }
            for rel in &root_facts.neoforge_jars {
                high = true;
                evidence.push(format!(
                    "存在 `{}`（NeoForge 服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            if let Some(script) = &root_facts.neoforge_run_marker {
                high = true;
                evidence.push(format!(
                    "`{}` 含 NeoForge 启动标记",
                    root_display(&root_facts.prefix, script)
                ));
            }
            for rel in &root_facts.neoforge_configs {
                evidence.push(format!(
                    "存在 `{}`（NeoForge 配置）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
        }
        if !evidence.is_empty() {
            let confidence = if high {
                Confidence::High
            } else {
                Confidence::Medium
            };
            push_component(
                &mut components,
                DetectedComponent::NeoForge,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    // ---- Forge ----
    {
        let mut evidence = Vec::new();
        let mut high = false;
        for root_facts in &facts {
            if root_facts.forge_libraries {
                high = true;
                evidence.push(format!(
                    "存在 `{}`（Forge 库目录）",
                    root_display(&root_facts.prefix, "libraries/net/minecraftforge")
                ));
            }
            for rel in &root_facts.forge_jars {
                high = true;
                evidence.push(format!(
                    "存在 `{}`（Forge 服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            if let Some(script) = &root_facts.forge_run_marker {
                high = true;
                evidence.push(format!(
                    "`{}` 含 Forge 启动标记",
                    root_display(&root_facts.prefix, script)
                ));
            }
            for rel in &root_facts.forge_configs {
                evidence.push(format!(
                    "存在 `{}`（Forge 配置）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
        }
        if !evidence.is_empty() {
            let confidence = if high {
                Confidence::High
            } else {
                Confidence::Medium
            };
            push_component(
                &mut components,
                DetectedComponent::Forge,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    // ---- Fabric ----
    {
        let loader_present = components.iter().any(|info| {
            matches!(
                info.component,
                DetectedComponent::Forge | DetectedComponent::NeoForge
            )
        });
        let mut evidence = Vec::new();
        let mut high = false;
        for root_facts in &facts {
            for rel in &root_facts.fabric_launcher {
                high = true;
                let reason = if rel.starts_with("libraries/") {
                    "Fabric 库目录"
                } else {
                    "Fabric 启动器/加载器 jar"
                };
                evidence.push(format!(
                    "存在 `{}`（{reason}）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            if root_facts.fabric_mod_json {
                evidence.push(format!(
                    "存在 `{}`（Fabric mod 清单）",
                    root_display(&root_facts.prefix, "fabric.mod.json")
                ));
            }
            if root_facts.mod_jars > 0 && !loader_present {
                evidence.push(format!(
                    "`{}` 下存在 {} 个 .jar（未发现 Forge/NeoForge 标记）",
                    root_display(&root_facts.prefix, "mods"),
                    root_facts.mod_jars
                ));
            }
        }
        if !evidence.is_empty() {
            let confidence = if high {
                Confidence::High
            } else {
                Confidence::Medium
            };
            push_component(
                &mut components,
                DetectedComponent::Fabric,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    // ---- Vanilla（仅当未探测到任何服务端/加载器组件） ----
    if components.is_empty() {
        let mut evidence = Vec::new();
        let mut has_jar = false;
        for root_facts in &facts {
            for rel in &root_facts.vanilla_jars {
                has_jar = true;
                evidence.push(format!(
                    "存在 `{}`（原版服务端 jar）",
                    root_display(&root_facts.prefix, rel)
                ));
            }
            if root_facts.server_properties {
                evidence.push(format!(
                    "存在 `{}`（server.properties，未发现 mod loader 标记）",
                    root_display(&root_facts.prefix, "server.properties")
                ));
            }
            if root_facts.version_history {
                match (&root_facts.version, &root_facts.version_source) {
                    (Some(detected), Some(source)) if source == "version_history.json" => {
                        evidence.push(format!(
                            "存在 `{}`（currentVersion={detected}）",
                            root_display(&root_facts.prefix, "version_history.json")
                        ));
                    }
                    _ => evidence.push(format!(
                        "存在 `{}`（Minecraft 版本记录）",
                        root_display(&root_facts.prefix, "version_history.json")
                    )),
                }
            }
            if root_facts.version_json {
                evidence.push(format!(
                    "存在 `{}`（Minecraft 版本描述）",
                    root_display(&root_facts.prefix, "version.json")
                ));
            }
        }
        if !evidence.is_empty() {
            let confidence = if has_jar {
                Confidence::Medium
            } else {
                Confidence::Low
            };
            push_component(
                &mut components,
                DetectedComponent::Vanilla,
                version.clone(),
                confidence,
                evidence,
            );
        }
    }

    // 版本来源补充到主组件的 evidence（Vanilla 的 evidence 已包含版本文件）。
    if let (Some(detected), Some(source)) = (&version, &version_source) {
        if let Some(primary) = components.first_mut() {
            if primary.component != DetectedComponent::Vanilla {
                primary.evidence.push(format!(
                    "版本来自 `{source}`（{detected}），仅用于展示/适配器选择"
                ));
            }
        }
    }

    // 按优先级稳定排序（构造顺序已满足，这里再保证一次）。
    components.sort_by_key(|info| info.component.priority());
    components
}

// ---------------------------------------------------------------------------
// 路径/字符串辅助
// ---------------------------------------------------------------------------

/// 正斜杠拼接相对路径（忽略空段）。
fn join_rel(prefix: &str, rel: &str) -> String {
    match (prefix.is_empty(), rel.is_empty()) {
        (true, true) => String::new(),
        (true, false) => rel.to_owned(),
        (false, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}/{rel}"),
    }
}

/// Windows `canonicalize` 产生的 `\\?\` 前缀剥离为普通路径（仅内部使用；不改变指向）。
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
                return PathBuf::from(rest);
            }
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(windows)]
fn os_path_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(not(windows))]
fn os_path_eq(a: &str, b: &str) -> bool {
    a == b
}

fn component_eq(a: &Component<'_>, b: &Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(left), Component::Prefix(right)) => os_path_eq(
            &left.as_os_str().to_string_lossy(),
            &right.as_os_str().to_string_lossy(),
        ),
        (Component::RootDir, Component::RootDir) => true,
        (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(left), Component::Normal(right)) => {
            os_path_eq(&left.to_string_lossy(), &right.to_string_lossy())
        }
        _ => false,
    }
}

/// `child` 是否位于 `base` 内（两者均为绝对路径；Windows 下盘符/路径段大小写不敏感）。
fn path_within(child: &Path, base: &Path) -> bool {
    if !child.is_absolute() || !base.is_absolute() {
        return false;
    }
    let mut child_components = child.components();
    for base_component in base.components() {
        match child_components.next() {
            Some(child_component) if component_eq(&child_component, &base_component) => {}
            _ => return false,
        }
    }
    true
}

/// 若 `path` 位于 `base` 内，返回相对 `base` 的正斜杠路径（等于 `base` 时为空串）。
fn strip_base(base: &Path, path: &Path) -> Option<String> {
    if !path_within(path, base) {
        return None;
    }
    let base_components: Vec<Component<'_>> = base.components().collect();
    let path_components: Vec<Component<'_>> = path.components().collect();
    let mut parts: Vec<String> = Vec::new();
    for component in &path_components[base_components.len()..] {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// 把相对路径按 workdir 归一化并拼接（`..` 不得越出 workdir；越出返回 `None`）。
fn resolve_relative_under(workdir: &Path, raw: &str) -> Option<PathBuf> {
    let mut out = workdir.to_path_buf();
    let mut depth: usize = 0;
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
            Component::ParentDir => {
                if depth == 0 {
                    return None;
                }
                out.pop();
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// 绝对路径归一化（解析 `.`/`..`；不做文件系统访问）。
fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                out.pop();
            }
        }
    }
    out
}
