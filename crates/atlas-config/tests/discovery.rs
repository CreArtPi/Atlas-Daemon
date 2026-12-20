//! Phase 2 配置发现（`atlas_config::discovery`）集成测试。
//!
//! 仅通过公共 API（`discover` / `DiscoveryReport` / `to_value`）验证行为；
//! 临时目录位于 `target/test-tmp/`，每个测试独立目录并在结束时清理。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use atlas_config::discovery::{
    discover, ComponentInfo, Confidence, DetectedComponent, DiscoveredConfig, DiscoveryOptions,
    DiscoveryReport,
};
use atlas_config::document::{ConfigCategory, ConfigFormat, SourceRoot};
use atlas_config::json;
use atlas_config::registry::ConfigId;
use atlas_config::ConfigErrorCode;
use atlas_core::config::ConfigValue;

// ---------------------------------------------------------------------------
// 测试辅助
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 测试用临时 workdir（`target/test-tmp/atlas-discovery-<tag>-<pid>-<n>`）；Drop 时清理。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-discovery-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn config<'a>(report: &'a DiscoveryReport, id: &str) -> &'a DiscoveredConfig {
    report
        .configs
        .iter()
        .find(|config| config.id.as_str() == id)
        .unwrap_or_else(|| {
            panic!(
                "缺少配置 `{id}`；实际：{:?}",
                report
                    .configs
                    .iter()
                    .map(|config| config.id.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn config_by_rel<'a>(report: &'a DiscoveryReport, rel: &str) -> &'a DiscoveredConfig {
    report
        .configs
        .iter()
        .find(|config| config.relative_path == rel)
        .unwrap_or_else(|| {
            panic!(
                "缺少 relative_path=`{rel}`；实际：{:?}",
                report
                    .configs
                    .iter()
                    .map(|config| config.relative_path.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn has_rel(report: &DiscoveryReport, rel: &str) -> bool {
    report
        .configs
        .iter()
        .any(|config| config.relative_path == rel)
}

fn has_id(report: &DiscoveryReport, id: &str) -> bool {
    report.configs.iter().any(|config| config.id.as_str() == id)
}

fn component<'a>(
    report: &'a DiscoveryReport,
    kind: &DetectedComponent,
) -> Option<&'a ComponentInfo> {
    report
        .components
        .iter()
        .find(|info| &info.component == kind)
}

fn assert_hash_suffix(id: &str) {
    let (_, suffix) = id
        .rsplit_once("--")
        .unwrap_or_else(|| panic!("ID 应含 `--<hash6>` 后缀：`{id}`"));
    assert_eq!(suffix.len(), 6, "hash 后缀应为 6 位：`{id}`");
    assert!(
        suffix.chars().all(|ch| ch.is_ascii_hexdigit()),
        "hash 后缀应为十六进制：`{id}`"
    );
}

/// 收集 report 中所有对外字符串（用于断言不含绝对路径/secret）。
fn report_strings(report: &DiscoveryReport) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for config in &report.configs {
        out.push(config.id.as_str().to_owned());
        out.push(config.name.clone());
        out.push(config.description.clone());
        out.push(config.category.as_str().to_owned());
        out.push(config.format.as_str().to_owned());
        out.push(config.root.as_str().to_owned());
        out.push(config.relative_path.clone());
        if let Some(schema_id) = &config.schema_id {
            out.push(schema_id.clone());
        }
        if let Some(component) = &config.component {
            out.push(component.clone());
        }
    }
    for info in &report.components {
        out.push(info.component.as_str().to_owned());
        if let Some(version) = &info.version {
            out.push(version.clone());
        }
        out.push(info.confidence.as_str().to_owned());
        out.extend(info.evidence.iter().cloned());
    }
    out.extend(report.warnings.iter().cloned());
    out.extend(report.scanned_roots.iter().cloned());
    out
}

fn path_variants(path: &Path) -> Vec<String> {
    let mut variants: Vec<String> = Vec::new();
    let raw = path.to_string_lossy().into_owned();
    variants.push(raw.clone());
    variants.push(raw.replace('\\', "/"));
    if let Ok(canonical) = fs::canonicalize(path) {
        let canonical = canonical.to_string_lossy().into_owned();
        variants.push(canonical.clone());
        variants.push(canonical.replace('\\', "/"));
        if let Some(stripped) = canonical.strip_prefix(r"\\?\") {
            variants.push(stripped.to_owned());
            variants.push(stripped.replace('\\', "/"));
        }
    }
    variants
}

/// 断言 report 的所有字符串都不包含给定路径的绝对路径形式（含 Windows `\\?\` 变体）。
fn assert_no_absolute_paths(report: &DiscoveryReport, paths: &[&Path]) {
    let strings = report_strings(report);
    for path in paths {
        for variant in path_variants(path) {
            if variant.is_empty() || variant == "/" || variant == "\\" {
                continue;
            }
            for text in &strings {
                assert!(
                    !text.contains(&variant),
                    "report 字符串包含绝对路径 `{variant}`：`{text}`"
                );
            }
        }
    }
}

/// 断言 report 的 JSON 序列化结果不含给定绝对路径，且可往返解析。
fn assert_json_roundtrip_without_absolute_paths(report: &DiscoveryReport, paths: &[&Path]) {
    let value = report.to_value();
    let text = json::to_json(&value);
    let parsed = json::parse_value(&text).expect("to_value 应可被 JSON 解析");
    assert_eq!(parsed, value, "to_value JSON 往返应一致");
    for path in paths {
        for variant in path_variants(path) {
            if variant.is_empty() || variant == "/" || variant == "\\" {
                continue;
            }
            assert!(
                !text.contains(&variant),
                "JSON 包含绝对路径 `{variant}`：{text}"
            );
        }
    }
}

fn map_get<'a>(value: &'a ConfigValue, key: &str) -> Option<&'a ConfigValue> {
    match value {
        ConfigValue::Map(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn map_keys(value: &ConfigValue) -> Vec<&str> {
    match value {
        ConfigValue::Map(fields) => fields.iter().map(|(key, _)| key.as_str()).collect(),
        _ => Vec::new(),
    }
}

fn run_case(tag: &str, setup: impl FnOnce(&Path)) -> (TempDir, DiscoveryReport) {
    let wd = TempDir::new(tag);
    setup(wd.path());
    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();
    (wd, report)
}

#[cfg(unix)]
fn make_symlink_file(src: &Path, dst: &Path) -> bool {
    std::os::unix::fs::symlink(src, dst).is_ok()
}

#[cfg(windows)]
fn make_symlink_file(src: &Path, dst: &Path) -> bool {
    std::os::windows::fs::symlink_file(src, dst).is_ok()
}

#[cfg(unix)]
fn make_symlink_dir(src: &Path, dst: &Path) -> bool {
    std::os::unix::fs::symlink(src, dst).is_ok()
}

#[cfg(windows)]
fn make_symlink_dir(src: &Path, dst: &Path) -> bool {
    std::os::windows::fs::symlink_dir(src, dst).is_ok()
}

// ---------------------------------------------------------------------------
// 1. 完整 server 布局：已知文件 + 泛发现 + 排除 + 组件/版本
// ---------------------------------------------------------------------------

#[test]
fn full_server_layout_known_generic_and_exclusions() {
    let wd = TempDir::new("full-server");
    let server = wd.path().join("server");

    // 已知文件（9 个全部存在）。
    write(
        &server,
        "server.properties",
        "# server\nserver-port=25565\n",
    );
    write(&server, "ops.json", "[]\n");
    write(&server, "whitelist.json", "[]\n");
    write(&server, "banned-players.json", "[]\n");
    write(&server, "banned-ips.json", "[]\n");
    write(&server, "bukkit.yml", "settings:\n  allow-end: true\n");
    write(&server, "spigot.yml", "settings:\n  bungeecord: false\n");
    write(&server, "config/paper-global.yml", "proxies: {}\n");
    write(&server, "config/paper-world-defaults.yml", "chunks: {}\n");

    // 泛发现。
    write(&server, "config/foo.yml", "a: 1\n");
    write(&server, "config/nested/bar.toml", "x = 1\n");
    write(&server, "plugins/Demo/config.yml", "enabled: true\n");
    write(&server, "mods/foo.toml", "mod = 1\n");

    // 排除项。
    write(&server, "plugins/Demo/data/x.yml", "data: 1\n");
    write(&server, "logs/x.log", "log\n");
    write(&server, "world/region/r.0.0.mca", "mca\n");
    write(&server, "world_nether/level.dat", "dat\n");

    // 版本探测（不登记为配置）。
    write(
        &server,
        "version_history.json",
        "{\"currentVersion\":\"1.21.1\",\"oldVersion\":[]}\n",
    );

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    // 已知文件按固定顺序在前。
    let expected_known = [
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
    let actual_known: Vec<&str> = report
        .configs
        .iter()
        .take(expected_known.len())
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(actual_known, expected_known, "已知文件应按固定顺序输出");

    // 已知文件字段。
    let props = config(&report, "minecraft.server.properties");
    assert_eq!(props.format, ConfigFormat::Properties);
    assert_eq!(props.category, ConfigCategory::Minecraft);
    assert_eq!(props.root, SourceRoot::Server);
    assert_eq!(props.relative_path, "server/server.properties");
    assert_eq!(props.size, "# server\nserver-port=25565\n".len() as u64);
    assert!(props.known);
    assert_eq!(
        props.schema_id.as_deref(),
        Some("minecraft.server.properties")
    );
    assert!(props.writable_by_default);
    assert_eq!(props.component, None);
    assert!(props.name.contains("server.properties"));
    assert!(!props.description.is_empty());

    let ops = config(&report, "minecraft.ops");
    assert_eq!(ops.format, ConfigFormat::Json);
    assert_eq!(ops.relative_path, "server/ops.json");
    assert_eq!(ops.schema_id.as_deref(), Some("minecraft.ops"));
    assert_eq!(ops.component, None);

    let banned_players = config(&report, "minecraft.banned_players");
    assert_eq!(banned_players.format, ConfigFormat::Json);
    assert_eq!(banned_players.relative_path, "server/banned-players.json");

    let banned_ips = config(&report, "minecraft.banned_ips");
    assert_eq!(banned_ips.relative_path, "server/banned-ips.json");

    let bukkit = config(&report, "minecraft.bukkit");
    assert_eq!(bukkit.format, ConfigFormat::Yaml);
    assert_eq!(bukkit.relative_path, "server/bukkit.yml");
    assert_eq!(bukkit.schema_id.as_deref(), Some("minecraft.bukkit"));
    assert_eq!(bukkit.component.as_deref(), Some("bukkit"));

    let spigot = config(&report, "minecraft.spigot");
    assert_eq!(spigot.relative_path, "server/spigot.yml");
    assert_eq!(spigot.component.as_deref(), Some("spigot"));

    let paper_global = config(&report, "minecraft.paper.global");
    assert_eq!(paper_global.relative_path, "server/config/paper-global.yml");
    assert_eq!(paper_global.component.as_deref(), Some("paper"));
    assert_eq!(
        paper_global.schema_id.as_deref(),
        Some("minecraft.paper.global")
    );

    let paper_world = config(&report, "minecraft.paper.world_defaults");
    assert_eq!(
        paper_world.relative_path,
        "server/config/paper-world-defaults.yml"
    );
    assert_eq!(paper_world.component.as_deref(), Some("paper"));
    assert_eq!(
        paper_world.schema_id.as_deref(),
        Some("minecraft.paper.world_defaults")
    );

    // 泛发现项：ID/格式/类别/root/路径/known/schema_id/可写性/component。
    let foo = config(&report, "minecraft.config.foo");
    assert_eq!(foo.format, ConfigFormat::Yaml);
    assert_eq!(foo.category, ConfigCategory::Minecraft);
    assert_eq!(foo.root, SourceRoot::Server);
    assert_eq!(foo.relative_path, "server/config/foo.yml");
    assert!(!foo.known);
    assert_eq!(foo.schema_id, None);
    assert!(!foo.writable_by_default);
    assert_eq!(foo.component, None);
    assert!(!foo.name.is_empty());
    assert!(!foo.description.is_empty());

    let bar = config(&report, "minecraft.config.nested.bar");
    assert_eq!(bar.format, ConfigFormat::Toml);
    assert_eq!(bar.relative_path, "server/config/nested/bar.toml");
    assert!(!bar.known);
    assert_eq!(bar.schema_id, None);

    let plugin = config(&report, "minecraft.plugins.demo.config");
    assert_eq!(plugin.format, ConfigFormat::Yaml);
    assert_eq!(plugin.category, ConfigCategory::Plugin);
    assert_eq!(plugin.root, SourceRoot::Server);
    assert_eq!(plugin.relative_path, "server/plugins/Demo/config.yml");
    assert_eq!(plugin.component.as_deref(), Some("plugin"));
    assert!(!plugin.known);
    assert!(!plugin.writable_by_default);

    let mod_config = config(&report, "minecraft.mods.foo");
    assert_eq!(mod_config.format, ConfigFormat::Toml);
    assert_eq!(mod_config.category, ConfigCategory::Mod);
    assert_eq!(mod_config.relative_path, "server/mods/foo.toml");
    assert_eq!(mod_config.component.as_deref(), Some("mod"));

    // 泛发现按 (category, relative_path) 排序：minecraft < mod < plugin。
    let generic_ids: Vec<&str> = report.configs[expected_known.len()..]
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        generic_ids,
        vec![
            "minecraft.config.foo",
            "minecraft.config.nested.bar",
            "minecraft.mods.foo",
            "minecraft.plugins.demo.config",
        ]
    );
    assert_eq!(report.configs.len(), 13);

    // 排除项不在结果中。
    let excluded_fragments = [
        "plugins/Demo/data",
        "logs/",
        "world/",
        "world_nether",
        "r.0.0.mca",
        ".log",
        "usercache.json",
        "version_history.json",
    ];
    for fragment in excluded_fragments {
        assert!(
            !report
                .configs
                .iter()
                .any(|config| config.relative_path.contains(fragment)),
            "排除项不应出现：{fragment}"
        );
    }
    assert!(!has_id(&report, "minecraft.config.data.x"));

    // 扫描根。
    assert_eq!(report.scanned_roots, vec!["server", "workdir"]);

    // 组件：Paper High > Spigot Medium > Bukkit Medium；Paper 为主组件。
    let paper = component(&report, &DetectedComponent::Paper).expect("应检测到 Paper");
    assert_eq!(paper.confidence, Confidence::High);
    assert_eq!(paper.version.as_deref(), Some("1.21.1"));
    assert!(paper
        .evidence
        .iter()
        .any(|line| line.contains("server/config/paper-global.yml")));
    assert!(paper
        .evidence
        .iter()
        .any(|line| line.contains("server/config/paper-world-defaults.yml")));

    let spigot_comp = component(&report, &DetectedComponent::Spigot).expect("应检测到 Spigot");
    assert_eq!(
        spigot_comp.confidence,
        Confidence::Medium,
        "Paper 同时存在时 Spigot 应为 Medium"
    );
    assert!(spigot_comp
        .evidence
        .iter()
        .any(|line| line.contains("server/spigot.yml")));

    let bukkit_comp = component(&report, &DetectedComponent::Bukkit).expect("应检测到 Bukkit");
    assert_eq!(bukkit_comp.confidence, Confidence::Medium);
    assert!(bukkit_comp
        .evidence
        .iter()
        .any(|line| line.contains("server/bukkit.yml")));

    assert_eq!(
        report.components.len(),
        3,
        "不应多出 Vanilla/Fabric 等组件：{:?}",
        report
            .components
            .iter()
            .map(|info| info.component.as_str())
            .collect::<Vec<_>>()
    );
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Paper);
    assert_eq!(primary.version.as_deref(), Some("1.21.1"));

    // 无 warning；不含绝对路径。
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );
    assert_no_absolute_paths(&report, &[wd.path()]);
    assert_json_roundtrip_without_absolute_paths(&report, &[wd.path()]);
}

// ---------------------------------------------------------------------------
// 2. legacy 根布局 + server root 优先级
// ---------------------------------------------------------------------------

#[test]
fn legacy_root_layout_uses_workdir_root() {
    let wd = TempDir::new("legacy-only");
    // 不创建 workdir/server：server root 缺失 → 仅 legacy 根。
    write(wd.path(), "server.properties", "motd=legacy\n");
    write(wd.path(), "ops.json", "[]\n");
    write(wd.path(), "config/paper-global.yml", "proxies: {}\n");
    write(wd.path(), "mods/foo.toml", "mod = 1\n");
    write(wd.path(), "server.jar", "fake jar");
    write(
        wd.path(),
        "version_history.json",
        "{\"currentVersion\":\"1.21.1\"}\n",
    );

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    let props = config(&report, "minecraft.server.properties");
    assert_eq!(props.root, SourceRoot::Workdir);
    assert_eq!(props.relative_path, "server.properties");

    let ops = config(&report, "minecraft.ops");
    assert_eq!(ops.root, SourceRoot::Workdir);
    assert_eq!(ops.relative_path, "ops.json");

    let paper = config(&report, "minecraft.paper.global");
    assert_eq!(paper.root, SourceRoot::Workdir);
    assert_eq!(paper.relative_path, "config/paper-global.yml");

    let mod_config = config(&report, "minecraft.mods.foo");
    assert_eq!(mod_config.root, SourceRoot::Workdir);
    assert_eq!(mod_config.relative_path, "mods/foo.toml");

    // server 根缺失：扫描根只有 workdir。
    assert_eq!(report.scanned_roots, vec!["workdir"]);
    assert_eq!(report.configs.len(), 4);

    // Paper 优先于 Vanilla；版本从 version_history.json 探测。
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Paper);
    assert_eq!(primary.confidence, Confidence::High);
    assert_eq!(primary.version.as_deref(), Some("1.21.1"));
    assert!(component(&report, &DetectedComponent::Vanilla).is_none());
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );
}

#[test]
fn server_root_takes_priority_over_legacy_for_same_known_file() {
    let wd = TempDir::new("server-priority");
    let server = wd.path().join("server");
    // legacy 根（workdir）文件。
    write(wd.path(), "server.properties", "motd=legacy\n");
    write(wd.path(), "whitelist.json", "[]\n");
    write(wd.path(), "spigot.yml", "settings:\n  bungeecord: false\n");
    write(wd.path(), "config/legacy.yml", "legacy: true\n");
    write(wd.path(), "plugins/Demo/config.yml", "enabled: true\n");
    // server root 文件。
    write(&server, "server.properties", "motd=server\n");
    write(&server, "config/paper-global.yml", "proxies: {}\n");
    write(&server, "config/foo.yml", "foo: 1\n");

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    // 同名已知文件只出现一次，且采用 server 根版本。
    let props_matches: Vec<&DiscoveredConfig> = report
        .configs
        .iter()
        .filter(|config| config.relative_path.ends_with("server.properties"))
        .collect();
    assert_eq!(props_matches.len(), 1, "server.properties 只应登记一次");
    let props = config(&report, "minecraft.server.properties");
    assert_eq!(props.root, SourceRoot::Server);
    assert_eq!(props.relative_path, "server/server.properties");
    assert_eq!(props.size, "motd=server\n".len() as u64);
    assert_eq!(
        report
            .configs
            .iter()
            .filter(|config| config.id.as_str() == "minecraft.server.properties")
            .count(),
        1
    );

    // legacy 独有的已知文件仍使用 legacy 根。
    let whitelist = config(&report, "minecraft.whitelist");
    assert_eq!(whitelist.root, SourceRoot::Workdir);
    assert_eq!(whitelist.relative_path, "whitelist.json");
    let spigot = config(&report, "minecraft.spigot");
    assert_eq!(spigot.root, SourceRoot::Workdir);
    assert_eq!(spigot.relative_path, "spigot.yml");
    // server 根的已知文件。
    let paper = config(&report, "minecraft.paper.global");
    assert_eq!(paper.root, SourceRoot::Server);
    assert_eq!(paper.relative_path, "server/config/paper-global.yml");
    // 两处泛发现配置。
    let legacy = config(&report, "minecraft.config.legacy");
    assert_eq!(legacy.root, SourceRoot::Workdir);
    assert_eq!(legacy.relative_path, "config/legacy.yml");
    let foo = config(&report, "minecraft.config.foo");
    assert_eq!(foo.root, SourceRoot::Server);
    assert_eq!(foo.relative_path, "server/config/foo.yml");
    let plugin = config(&report, "minecraft.plugins.demo.config");
    assert_eq!(plugin.root, SourceRoot::Workdir);
    assert_eq!(plugin.relative_path, "plugins/Demo/config.yml");

    assert_eq!(report.configs.len(), 7);
    assert_eq!(report.scanned_roots, vec!["server", "workdir"]);

    // 同名的 server/legacy 副本产生 warning。
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("server.properties") && line.contains("已采用 server 根版本")),
        "应记录已知文件优先级 warning：{:?}",
        report.warnings
    );

    // 组件：server 根 Paper + legacy 根 Spigot（Paper 存在 → Spigot Medium）。
    assert_eq!(
        report.primary_component().map(|info| &info.component),
        Some(&DetectedComponent::Paper)
    );
    let spigot_comp = component(&report, &DetectedComponent::Spigot).expect("应检测到 Spigot");
    assert_eq!(spigot_comp.confidence, Confidence::Medium);
    assert!(spigot_comp
        .evidence
        .iter()
        .any(|line| line == "存在 `spigot.yml`（Spigot 配置）"));
    assert_no_absolute_paths(&report, &[wd.path()]);
}

// ---------------------------------------------------------------------------
// 3. extra roots：发现、排除、越界/绝对根 warning
// ---------------------------------------------------------------------------

#[test]
fn extra_roots_discovery_and_boundary_warnings() {
    let wd = TempDir::new("extra-roots");
    write(wd.path(), "extra/app.yml", "app: 1\n");
    write(wd.path(), "extra/sub/db.json", "{\"db\":true}\n");
    write(wd.path(), "extra/config/thing.yml", "thing: 1\n");
    write(wd.path(), "extra/logs/no.yml", "log: 1\n");
    write(wd.path(), "extra/plugins/foo/data/no.yml", "data: 1\n");
    write(wd.path(), "extra/.hidden/no.yml", "hidden: 1\n");
    write(wd.path(), "extra/README.md", "# not config\n");
    // 绝对路径 extra root（位于 workdir 内）。
    write(wd.path(), "extra_abs/abs.yml", "abs: 1\n");
    // 位于 workdir 之外的兄弟目录（用于越界绝对根）。
    let outside = TempDir::new("outside-extra");
    write(outside.path(), "secret.yml", "outside: true\n");
    // 本身属于排除目录的 extra root（隐藏目录/.atlas/日志/世界/备份）不应被扫描。
    write(wd.path(), ".atlas/node.yml", "node: 1\n");
    write(wd.path(), "logs/x.yml", "log: 1\n");
    write(wd.path(), "world/x.yml", "world: 1\n");
    write(wd.path(), "backup/x.yml", "backup: 1\n");

    let options = DiscoveryOptions {
        extra_roots: vec![
            "extra".to_owned(),
            "extra_abs".to_owned(),
            "../escape".to_owned(),
            outside.path().to_string_lossy().into_owned(),
            ".atlas".to_owned(),
            "logs".to_owned(),
            "world".to_owned(),
            "backup".to_owned(),
        ],
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    let app = config(&report, "discovered.app");
    assert_eq!(app.category, ConfigCategory::Discovered);
    assert_eq!(app.format, ConfigFormat::Yaml);
    assert_eq!(app.root, SourceRoot::Extra("extra".to_owned()));
    assert_eq!(app.relative_path, "extra/app.yml");
    assert!(!app.known);
    assert_eq!(app.schema_id, None);
    assert!(!app.writable_by_default);
    assert_eq!(app.component, None);

    let sub = config(&report, "discovered.sub.db");
    assert_eq!(sub.format, ConfigFormat::Json);
    assert_eq!(sub.relative_path, "extra/sub/db.json");
    assert_eq!(sub.root, SourceRoot::Extra("extra".to_owned()));

    let thing = config(&report, "discovered.config.thing");
    assert_eq!(thing.relative_path, "extra/config/thing.yml");

    // 绝对路径（位于 workdir 内）→ name 为相对 workdir 的路径，不泄露绝对路径。
    let abs = config(&report, "discovered.abs");
    assert_eq!(abs.root, SourceRoot::Extra("extra_abs".to_owned()));
    assert_eq!(abs.relative_path, "extra_abs/abs.yml");

    // 排除项与越界根不登记。
    assert!(!has_rel(&report, "extra/logs/no.yml"));
    assert!(!has_rel(&report, "extra/plugins/foo/data/no.yml"));
    assert!(!has_rel(&report, "extra/.hidden/no.yml"));
    assert!(!has_rel(&report, "extra/README.md"));
    assert!(!has_rel(&report, "outside/secret.yml"));
    assert!(!has_id(&report, "discovered.secret"));
    assert!(!report
        .configs
        .iter()
        .any(|config| config.relative_path.contains("escape")
            || config.relative_path.contains("outside")));
    assert!(!has_id(&report, "discovered.node"));
    assert!(!has_rel(&report, "logs/x.yml"));
    assert!(!has_rel(&report, "world/x.yml"));
    assert!(!has_rel(&report, "backup/x.yml"));

    assert_eq!(report.configs.len(), 4);
    assert_eq!(
        report.scanned_roots,
        vec!["workdir", "extra:extra", "extra:extra_abs"]
    );

    // 越界相对根 + 越界绝对根均产生 warning。
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("../escape") && line.contains("越出 workdir")),
        "应记录越界相对根 warning：{:?}",
        report.warnings
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("额外根（绝对路径）位于 workdir 之外")),
        "应记录越界绝对根 warning：{:?}",
        report.warnings
    );
    for root in [".atlas", "logs", "world", "backup"] {
        assert!(
            report
                .warnings
                .iter()
                .any(|line| line.contains(&format!("额外根 `{root}`")) && line.contains("排除目录")),
            "应记录排除目录 extra root warning（{root}）：{:?}",
            report.warnings
        );
    }
    // 空根/不存在的根等不出现；无组件、无主组件。
    assert!(report.components.is_empty());
    assert!(report.primary_component().is_none());

    assert_no_absolute_paths(&report, &[wd.path(), outside.path()]);
    assert_json_roundtrip_without_absolute_paths(&report, &[wd.path(), outside.path()]);
}

// ---------------------------------------------------------------------------
// 4. ID 冲突/规范化/稳定哈希
// ---------------------------------------------------------------------------

#[test]
fn id_conflict_normalization_and_stable_hash_suffix() {
    let wd = TempDir::new("id-conflict");
    let server = wd.path().join("server");
    write(&server, "config/a-b.yml", "a: 1\n");
    write(&server, "config/a_b.yml", "a: 2\n");
    write(&server, "config/123.yml", "n: 1\n");
    write(&server, "config/My Plugin (v2).yml", "p: 1\n");
    write(&server, "config/foo.bar.yml", "d: 1\n");
    write(&server, "config/___.yml", "e: 1\n");
    write(&server, "plugins/MyPlugin/config.yml", "enabled: true\n");
    write(&server, "plugins/top.yml", "top: 1\n");
    // 超长段（> 64）：应截断后仍可通过 ConfigId::parse。
    let long_name = format!("config/{}.yml", "a".repeat(80));
    write(&server, &long_name, "long: 1\n");
    // 两个长文件名截断后基础 ID 相同 → 冲突，均加 hash 后仍合法且 ≤ 128。
    let long_conflict_a = format!("config/{}-b.yml", "a".repeat(70));
    let long_conflict_b = format!("config/{}_b.yml", "a".repeat(70));
    write(&server, &long_conflict_a, "x: 1\n");
    write(&server, &long_conflict_b, "x: 2\n");

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    // a-b.yml 与 a_b.yml → 同一基础 slug `minecraft.config.a_b`，两者均加 hash 后缀。
    let a_dash = config_by_rel(&report, "server/config/a-b.yml");
    let a_under = config_by_rel(&report, "server/config/a_b.yml");
    assert_ne!(a_dash.id, a_under.id, "冲突文件必须得到不同 ID");
    for id in [a_dash.id.as_str(), a_under.id.as_str()] {
        assert!(
            id.starts_with("minecraft.config.a_b--"),
            "冲突 ID 应为基础 ID + hash 后缀：`{id}`"
        );
        assert_hash_suffix(id);
        assert!(ConfigId::parse(id).is_ok());
    }
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("配置 ID 冲突") && line.contains("minecraft.config.a_b")),
        "应记录 ID 冲突 warning：{:?}",
        report.warnings
    );

    // 规范化：数字开头加 n_ 前缀；非法字符折叠为 _；`.` 保留为段；全非法 → file。
    let numeric = config_by_rel(&report, "server/config/123.yml");
    assert_eq!(numeric.id.as_str(), "minecraft.config.n_123");
    let cleaned = config_by_rel(&report, "server/config/My Plugin (v2).yml");
    assert_eq!(cleaned.id.as_str(), "minecraft.config.my_plugin_v2");
    let dotted = config_by_rel(&report, "server/config/foo.bar.yml");
    assert_eq!(dotted.id.as_str(), "minecraft.config.foo.bar");
    let empty = config_by_rel(&report, "server/config/___.yml");
    assert_eq!(empty.id.as_str(), "minecraft.config.file");
    let plugin = config_by_rel(&report, "server/plugins/MyPlugin/config.yml");
    assert_eq!(plugin.id.as_str(), "minecraft.plugins.myplugin.config");
    // plugins 根下文件（无 <plugin> 目录）→ minecraft.plugins.<slug>。
    let plugin_root = config_by_rel(&report, "server/plugins/top.yml");
    assert_eq!(plugin_root.id.as_str(), "minecraft.plugins.top");
    assert_eq!(plugin_root.category, ConfigCategory::Plugin);
    assert_eq!(plugin_root.component.as_deref(), Some("plugin"));

    // 超长文件名的 ID 仍合法（段 ≤ 64、总长 ≤ 128）。
    let long_id = report
        .configs
        .iter()
        .find(|config| config.relative_path == format!("server/{long_name}"))
        .expect("应发现超长文件名配置")
        .id
        .as_str();
    assert!(long_id.starts_with("minecraft.config."));
    assert!(long_id.len() <= 128, "ID 过长：`{long_id}`");
    assert!(ConfigId::parse(long_id).is_ok(), "ID 非法：`{long_id}`");
    for segment in long_id.split('.') {
        assert!(segment.len() <= 64, "单段过长：`{long_id}`");
    }

    // 长文件名截断后的冲突：两个不同 ID，均含 hash 后缀，均合法且 ≤ 128。
    let long_a = config_by_rel(&report, &format!("server/{long_conflict_a}"));
    let long_b = config_by_rel(&report, &format!("server/{long_conflict_b}"));
    assert_ne!(long_a.id, long_b.id);
    for id in [long_a.id.as_str(), long_b.id.as_str()] {
        assert_hash_suffix(id);
        assert!(id.len() <= 128, "ID 过长：`{id}`");
        assert!(ConfigId::parse(id).is_ok(), "ID 非法：`{id}`");
        for segment in id.split('.') {
            assert!(segment.len() <= 64, "单段过长：`{id}`");
        }
    }

    // 所有 ID 合法且唯一。
    let mut ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    let total = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), total, "所有 ID 应唯一");
    for config in &report.configs {
        assert!(
            ConfigId::parse(config.id.as_str()).is_ok(),
            "ID 非法：`{}`",
            config.id
        );
    }
    // 无基础 slug 冲突的 ID 不应被加后缀（单个文件保持干净 slug）。
    for config in &report.configs {
        if config.id.as_str() == "minecraft.config.n_123"
            || config.id.as_str() == "minecraft.config.foo.bar"
            || config.id.as_str() == "minecraft.config.file"
            || config.id.as_str() == "minecraft.plugins.myplugin.config"
        {
            assert!(!config.id.as_str().contains("--"));
        }
    }

    // 确定性：同一输入两次发现结果一致（ID/顺序/JSON）。
    let report_again = discover(wd.path(), &DiscoveryOptions::default()).unwrap();
    let ids_again: Vec<&str> = report_again
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    let ids_first: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(ids_first, ids_again);
    assert_eq!(
        json::to_json(&report.to_value()),
        json::to_json(&report_again.to_value())
    );
}

// ---------------------------------------------------------------------------
// 5. 上限：max_files / max_depth / max_file_bytes
// ---------------------------------------------------------------------------

#[test]
fn max_depth_limits_generic_scanning() {
    let wd = TempDir::new("limits-depth");
    let server = wd.path().join("server");
    write(&server, "server.properties", "# p\n");
    write(&server, "ops.json", "[]\n");
    write(&server, "config/top.yml", "#\n");
    write(&server, "config/deep/mid.yml", "y\n");
    write(&server, "config/deep/nested/deep.yml", "x\n");
    write(&server, "plugins/Demo/config.yml", "z\n");
    write(&server, "mods/small.toml", "s\n");

    let options = DiscoveryOptions {
        max_depth: 1,
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    // 深度 1：config/*.yml、mods/*.toml、已知文件可见；plugins/<plugin>/... 与 config/deep/... 不可见。
    assert!(has_rel(&report, "server/config/top.yml"));
    assert!(has_rel(&report, "server/mods/small.toml"));
    assert!(!has_rel(&report, "server/config/deep/mid.yml"));
    assert!(!has_rel(&report, "server/config/deep/nested/deep.yml"));
    assert!(!has_rel(&report, "server/plugins/Demo/config.yml"));
    let ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "minecraft.server.properties",
            "minecraft.ops",
            "minecraft.config.top",
            "minecraft.mods.small",
        ]
    );
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );

    // max_depth=0：主根 config/plugins/mods 完全不扫描（已知文件仍在）。
    let options_zero = DiscoveryOptions {
        max_depth: 0,
        ..DiscoveryOptions::default()
    };
    let report_zero = discover(wd.path(), &options_zero).unwrap();
    let zero_ids: Vec<&str> = report_zero
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        zero_ids,
        vec!["minecraft.server.properties", "minecraft.ops"]
    );
}

#[test]
fn max_file_bytes_skips_oversized_files_with_warning() {
    let wd = TempDir::new("limits-size");
    let server = wd.path().join("server");
    write(&server, "server.properties", "# p\n"); // 4 bytes
    write(&server, "config/top.yml", "#\n"); // 2 bytes
    write(
        &server,
        "config/big.yml",
        "0123456789abcdef0123456789abcdef\n",
    ); // 33 bytes
    write(
        &server,
        "mods/big.toml",
        "0123456789abcdef0123456789abcdef\n",
    ); // 33 bytes
    write(&server, "mods/small.toml", "s\n"); // 2 bytes

    let options = DiscoveryOptions {
        max_file_bytes: 8,
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    assert!(has_rel(&report, "server/config/top.yml"));
    assert!(has_rel(&report, "server/mods/small.toml"));
    assert!(!has_rel(&report, "server/config/big.yml"));
    assert!(!has_rel(&report, "server/mods/big.toml"));
    assert!(!has_id(&report, "minecraft.config.big"));
    assert!(!has_id(&report, "minecraft.mods.big"));

    let big_warnings: Vec<&String> = report
        .warnings
        .iter()
        .filter(|line| line.contains("大小上限"))
        .collect();
    assert_eq!(big_warnings.len(), 2, "warnings: {:?}", report.warnings);
    assert!(big_warnings
        .iter()
        .any(|line| line.contains("server/config/big.yml")));
    assert!(big_warnings
        .iter()
        .any(|line| line.contains("server/mods/big.toml")));

    // 已知文件同样受大小上限约束：上限 1 字节时 server.properties（4 字节）被跳过并 warning。
    let tiny = DiscoveryOptions {
        max_file_bytes: 1,
        ..DiscoveryOptions::default()
    };
    let tiny_report = discover(wd.path(), &tiny).unwrap();
    assert!(!has_id(&tiny_report, "minecraft.server.properties"));
    assert!(tiny_report
        .warnings
        .iter()
        .any(|line| line.contains("大小上限") && line.contains("server/server.properties")));
    assert!(!tiny_report.configs.is_empty() || !tiny_report.warnings.is_empty());
}

#[test]
fn max_files_counts_total_configs_and_truncates_generic_discovery() {
    // 2 个已知文件 + 3 个泛发现候选；max_files=3 → 2 已知 + 1 泛发现（按扫描顺序取第一个）。
    let wd = TempDir::new("limits-files");
    let server = wd.path().join("server");
    write(&server, "server.properties", "# p\n");
    write(&server, "ops.json", "[]\n");
    write(&server, "config/a.yml", "a: 1\n");
    write(&server, "config/b.yml", "b: 1\n");
    write(&server, "plugins/P/config.yml", "p: 1\n");

    let options = DiscoveryOptions {
        max_files: 3,
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();
    let ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "minecraft.server.properties",
            "minecraft.ops",
            "minecraft.config.a",
        ],
        "达到 max_files 后应截断后续泛发现"
    );
    assert!(!has_id(&report, "minecraft.config.b"));
    assert!(!has_id(&report, "minecraft.plugins.p.config"));
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("max_files") && line.contains("截断")),
        "应记录截断 warning：{:?}",
        report.warnings
    );

    // max_files 小于已知文件数：已知文件仍全部登记，泛发现完全不扫描（总配置数已达到上限）。
    let tight = DiscoveryOptions {
        max_files: 1,
        ..DiscoveryOptions::default()
    };
    let tight_report = discover(wd.path(), &tight).unwrap();
    let tight_ids: Vec<&str> = tight_report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        tight_ids,
        vec!["minecraft.server.properties", "minecraft.ops"],
        "已知文件不因 max_files 被丢弃"
    );
    assert!(tight_report
        .warnings
        .iter()
        .any(|line| line.contains("max_files")));

    // 上限足够大时无截断 warning。
    let roomy = DiscoveryOptions {
        max_files: 100,
        ..DiscoveryOptions::default()
    };
    let roomy_report = discover(wd.path(), &roomy).unwrap();
    assert_eq!(roomy_report.configs.len(), 5);
    assert!(!roomy_report
        .warnings
        .iter()
        .any(|line| line.contains("max_files")));
}

// ---------------------------------------------------------------------------
// 5b. 默认 max_files=300
// ---------------------------------------------------------------------------

#[test]
fn default_max_files_caps_generic_discovery_at_300() {
    let wd = TempDir::new("limits-default");
    let server = wd.path().join("server");
    // 305 个小文件：默认 max_files=300 → 只登记按名称排序的前 300 个，并 warning 截断。
    for index in 0..305 {
        write(
            &server,
            &format!("config/f{index:03}.yml"),
            &format!("n: {index}\n"),
        );
    }
    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();
    assert_eq!(report.configs.len(), 300);
    assert_eq!(report.configs[0].id.as_str(), "minecraft.config.f000");
    assert_eq!(report.configs[299].id.as_str(), "minecraft.config.f299");
    assert!(!has_id(&report, "minecraft.config.f300"));
    assert!(report
        .warnings
        .iter()
        .any(|line| line.contains("max_files") && line.contains("300")));
}

// ---------------------------------------------------------------------------
// 6. 符号链接跳过
// ---------------------------------------------------------------------------

#[test]
fn symlinks_are_not_followed() {
    let wd = TempDir::new("symlink");
    let server = wd.path().join("server");
    write(&server, "config/real.yml", "a: 1\n");
    write(&server, "config/real_dir/inner.yml", "b: 1\n");

    let link_file = server.join("config/link.yml");
    let link_dir = server.join("config/linkdir");
    let file_ok = make_symlink_file(&server.join("config/real.yml"), &link_file);
    let dir_ok = make_symlink_dir(&server.join("config/real_dir"), &link_dir);
    if !file_ok || !dir_ok {
        // Windows 无创建符号链接权限：按约定跳过（不视为失败）。
        eprintln!("跳过符号链接测试：当前环境无法创建符号链接");
        return;
    }

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    assert!(has_rel(&report, "server/config/real.yml"));
    assert!(has_rel(&report, "server/config/real_dir/inner.yml"));
    assert!(!has_rel(&report, "server/config/link.yml"));
    assert!(!has_rel(&report, "server/config/linkdir/inner.yml"));
    assert_eq!(
        report.configs.len(),
        2,
        "符号链接不复制/不跟随，配置应恰好 2 个"
    );
    for config in &report.configs {
        assert!(!config.relative_path.contains("link"));
    }
    assert!(
        report.warnings.iter().any(|line| line.contains("符号链接")),
        "应记录跳过符号链接 warning：{:?}",
        report.warnings
    );
    assert_no_absolute_paths(&report, &[wd.path()]);

    // server 根本身是符号链接 → warning 跳过（不扫描目标目录）。
    let target = wd.path().join("real-server");
    write(&target, "config/foo.yml", "foo: 1\n");
    let link_root = wd.path().join("link-server");
    if !make_symlink_dir(&target, &link_root) {
        eprintln!("跳过符号链接根测试：当前环境无法创建符号链接");
        return;
    }
    let options = DiscoveryOptions {
        working_directory: Some("link-server".to_owned()),
        ..DiscoveryOptions::default()
    };
    let root_report = discover(wd.path(), &options).unwrap();
    assert!(
        !root_report
            .configs
            .iter()
            .any(|config| config.relative_path.contains("link-server")),
        "符号链接根不应被扫描：{:?}",
        root_report
            .configs
            .iter()
            .map(|config| config.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        root_report
            .warnings
            .iter()
            .any(|line| line.contains("符号链接") && line.contains("server 根")),
        "应记录符号链接根 warning：{:?}",
        root_report.warnings
    );
    assert_eq!(root_report.scanned_roots, vec!["workdir"]);

    // 符号链接形式的 extra root 同样跳过。
    let extra_target = wd.path().join("real-extra");
    write(&extra_target, "app.yml", "app: 1\n");
    let extra_link = wd.path().join("link-extra");
    if make_symlink_dir(&extra_target, &extra_link) {
        let extra_options = DiscoveryOptions {
            extra_roots: vec!["link-extra".to_owned()],
            ..DiscoveryOptions::default()
        };
        let extra_report = discover(wd.path(), &extra_options).unwrap();
        assert!(!extra_report
            .configs
            .iter()
            .any(|config| config.relative_path.contains("link-extra")));
        assert!(extra_report
            .warnings
            .iter()
            .any(|line| line.contains("额外根") && line.contains("符号链接")));
    }
}

// ---------------------------------------------------------------------------
// 7. 组件检测矩阵
// ---------------------------------------------------------------------------

#[test]
fn component_detection_paper_spigot_bukkit() {
    // Paper 配置文件 → High；无 Paper + spigot.yml → Spigot High；Bukkit → Medium。
    let (wd, report) = run_case("comp-spigot", |root| {
        write(
            root,
            "server/spigot.yml",
            "settings:\n  bungeecord: false\n",
        );
        write(root, "server/bukkit.yml", "settings:\n  allow-end: true\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Spigot);
    assert_eq!(primary.confidence, Confidence::High);
    let bukkit = component(&report, &DetectedComponent::Bukkit).expect("应检测到 Bukkit");
    assert_eq!(bukkit.confidence, Confidence::Medium);
    assert!(component(&report, &DetectedComponent::Paper).is_none());
    assert!(component(&report, &DetectedComponent::Vanilla).is_none());
    assert_eq!(report.components.len(), 2);
    assert_no_absolute_paths(&report, &[wd.path()]);

    // 仅 bukkit.yml → Bukkit Medium。
    let (_wd, report) = run_case("comp-bukkit", |root| {
        write(root, "server/bukkit.yml", "settings: {}\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Bukkit);
    assert_eq!(primary.confidence, Confidence::Medium);

    // 仅 paper-*.jar → Paper Medium。
    let (_wd, report) = run_case("comp-paper-jar", |root| {
        write(root, "server/paper-1.21.1-123.jar", "fake");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Paper);
    assert_eq!(primary.confidence, Confidence::Medium);
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/paper-1.21.1-123.jar")));

    // Paper 配置 + spigot.yml → Paper High 为主，Spigot 降为 Medium。
    let (_wd, report) = run_case("comp-paper-spigot", |root| {
        write(root, "server/config/paper-global.yml", "proxies: {}\n");
        write(root, "server/spigot.yml", "settings: {}\n");
    });
    assert_eq!(
        report.primary_component().map(|info| &info.component),
        Some(&DetectedComponent::Paper)
    );
    let paper = component(&report, &DetectedComponent::Paper).unwrap();
    assert_eq!(paper.confidence, Confidence::High);
    let spigot = component(&report, &DetectedComponent::Spigot).unwrap();
    assert_eq!(spigot.confidence, Confidence::Medium);
}

#[test]
fn component_detection_fabric_forge_neoforge() {
    // Fabric：启动器 jar + fabric.mod.json + mods/*.jar → High。
    let (_wd, report) = run_case("comp-fabric-high", |root| {
        write(root, "server/fabric-server-launch.jar", "fake");
        write(root, "server/fabric.mod.json", "{\"id\":\"fabric\"}\n");
        write(root, "server/mods/foo.jar", "fake");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Fabric);
    assert_eq!(primary.confidence, Confidence::High);
    assert!(component(&report, &DetectedComponent::Forge).is_none());
    assert!(component(&report, &DetectedComponent::NeoForge).is_none());
    assert!(component(&report, &DetectedComponent::Vanilla).is_none());
    assert_eq!(report.components.len(), 1);
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/fabric-server-launch.jar")));

    // Fabric：仅 mods/*.jar（无 Forge/NeoForge 标记）→ Medium。
    let (_wd, report) = run_case("comp-fabric-mods", |root| {
        write(root, "server/mods/foo.jar", "fake");
        write(root, "server/mods/bar.jar", "fake");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Fabric);
    assert_eq!(primary.confidence, Confidence::Medium);
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/mods") && line.contains("2 个 .jar")));

    // Forge：libraries/net/minecraftforge + run.sh 标记 + mods/*.jar + config/forge-*.toml。
    let (_wd, report) = run_case("comp-forge", |root| {
        write(
            root,
            "server/libraries/net/minecraftforge/forge/1.20.1/forge.jar",
            "fake",
        );
        write(
            root,
            "server/run.sh",
            "#!/bin/sh\njava @user_jvm_args.txt @libraries/net/minecraftforge/forge/1.20.1/unix_args.txt\n",
        );
        write(root, "server/mods/foo.jar", "fake");
        write(root, "server/config/forge-server.toml", "a = 1\n");
        write(root, "server/config/forge-common.toml", "b = 2\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Forge);
    assert_eq!(primary.confidence, Confidence::High);
    assert!(
        component(&report, &DetectedComponent::Fabric).is_none(),
        "存在 Forge 标记时不应从 mods/*.jar 推断 Fabric：{:?}",
        report
            .components
            .iter()
            .map(|info| info.component.as_str())
            .collect::<Vec<_>>()
    );
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/libraries/net/minecraftforge")));
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/run.sh") && line.contains("Forge")));

    // NeoForge：libraries/net/neoforged + run.sh（neoforge 标记）+ neoforge jar + config/neoforge-*.toml。
    let (_wd, report) = run_case("comp-neoforge", |root| {
        write(
            root,
            "server/libraries/net/neoforged/neoforge/21.1.1/neoforge.jar",
            "fake",
        );
        write(
            root,
            "server/run.sh",
            "#!/bin/sh\njava @libraries/net/neoforged/neoforge/21.1.1/unix_args.txt\n",
        );
        write(
            root,
            "server/neoforge-21.1.1-installer.jar",
            "fake installer",
        );
        write(root, "server/mods/foo.jar", "fake");
        write(root, "server/config/neoforge-server.toml", "a = 1\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::NeoForge);
    assert_eq!(primary.confidence, Confidence::High);
    assert!(component(&report, &DetectedComponent::Forge).is_none());
    assert!(component(&report, &DetectedComponent::Fabric).is_none());
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/libraries/net/neoforged")));
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/config/neoforge-server.toml")));

    // 仅 config/neoforge-*.toml → NeoForge Medium。
    let (_wd, report) = run_case("comp-neoforge-config", |root| {
        write(root, "server/config/neoforge-server.toml", "a = 1\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::NeoForge);
    assert_eq!(primary.confidence, Confidence::Medium);

    // 仅 config/forge-*.toml → Forge Medium。
    let (_wd, report) = run_case("comp-forge-config", |root| {
        write(root, "server/config/forge-server.toml", "a = 1\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Forge);
    assert_eq!(primary.confidence, Confidence::Medium);
}

#[test]
fn component_detection_vanilla_and_version_sources() {
    // 纯 server.properties + server.jar + version_history.json → Vanilla Medium + 版本。
    let (wd, report) = run_case("comp-vanilla", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
        write(root, "server/server.jar", "fake");
        write(
            root,
            "server/version_history.json",
            "{\"currentVersion\":\"1.21.4\",\"oldVersion\":[]}\n",
        );
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Vanilla);
    assert_eq!(primary.confidence, Confidence::Medium);
    assert_eq!(primary.version.as_deref(), Some("1.21.4"));
    assert_eq!(report.components.len(), 1);
    let vanilla = component(&report, &DetectedComponent::Vanilla).unwrap();
    assert!(vanilla
        .evidence
        .iter()
        .any(|line| line.contains("server/server.jar")));
    assert!(vanilla
        .evidence
        .iter()
        .any(|line| line.contains("server/server.properties")));
    assert!(vanilla
        .evidence
        .iter()
        .any(|line| line.contains("currentVersion=1.21.4")));
    assert_no_absolute_paths(&report, &[wd.path()]);

    // 仅 server.properties → Vanilla Low；无版本。
    let (_wd, report) = run_case("comp-vanilla-low", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Vanilla);
    assert_eq!(primary.confidence, Confidence::Low);
    assert_eq!(primary.version, None);

    // version.json（id/name）+ minecraft_server*.jar → Vanilla Medium + 版本。
    let (_wd, report) = run_case("comp-version-json", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
        write(root, "server/minecraft_server.1.20.6.jar", "fake");
        write(
            root,
            "server/version.json",
            "{\"id\":\"1.20.6\",\"name\":\"1.20.6\",\"world_version\":3700}\n",
        );
    });
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Vanilla);
    assert_eq!(primary.confidence, Confidence::Medium);
    assert_eq!(primary.version.as_deref(), Some("1.20.6"));
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/version.json")));

    // 空 workdir：无配置、无组件、无主组件、无 warning。
    let empty = TempDir::new("comp-empty");
    let report = discover(empty.path(), &DiscoveryOptions::default()).unwrap();
    assert!(report.configs.is_empty());
    assert!(report.components.is_empty());
    assert!(report.primary_component().is_none());
    assert!(report.warnings.is_empty());
    assert_eq!(report.scanned_roots, vec!["workdir"]);

    // 加载器存在时即便有 server.properties / server.jar 也不推断 Vanilla。
    let (_wd, report) = run_case("comp-paper-with-server-jar", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
        write(root, "server/server.jar", "fake");
        write(root, "server/config/paper-global.yml", "proxies: {}\n");
        write(
            root,
            "server/version_history.json",
            "{\"currentVersion\":\"1.21.1\"}\n",
        );
    });
    assert!(component(&report, &DetectedComponent::Vanilla).is_none());
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Paper);
    assert_eq!(primary.version.as_deref(), Some("1.21.1"));
}

#[test]
fn malformed_or_oversized_version_files_only_warn() {
    // version_history.json 非法 JSON：warning，不失败；回退到 version.json 的 id。
    let (_wd, report) = run_case("version-malformed", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
        write(root, "server/config/foo.yml", "foo: 1\n");
        write(root, "server/version_history.json", "{not-json\n");
        write(root, "server/version.json", "{\"id\":\"1.21.2\"}\n");
    });
    let foo = config(&report, "minecraft.config.foo");
    assert_eq!(foo.relative_path, "server/config/foo.yml");
    assert!(report
        .warnings
        .iter()
        .any(|line| line.contains("version_history.json") && line.contains("解析失败")));
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Vanilla);
    assert_eq!(primary.version.as_deref(), Some("1.21.2"));
    assert!(primary
        .evidence
        .iter()
        .any(|line| line.contains("server/version.json")));

    // version_history.json 超过 64 KiB：warning，不读取/不解析。
    let large = format!(
        "{{\"currentVersion\":\"1.21.1\",\"pad\":\"{}\"}}",
        "a".repeat(70 * 1024)
    );
    let (_wd, report) = run_case("version-oversized", |root| {
        write(root, "server/server.properties", "server-port=25565\n");
        write(root, "server/version_history.json", &large);
    });
    assert!(report
        .warnings
        .iter()
        .any(|line| line.contains("version_history.json") && line.contains("超过")));
    let primary = report.primary_component().expect("应有主组件");
    assert_eq!(primary.component, DetectedComponent::Vanilla);
    assert_eq!(primary.version, None, "超大版本文件不应被解析");
}

// ---------------------------------------------------------------------------
// 8. working_directory 解析
// ---------------------------------------------------------------------------

#[test]
fn working_directory_relative_and_absolute_inside_workdir() {
    // 自定义相对根 srv。
    let wd = TempDir::new("wd-relative");
    write(wd.path(), "srv/server.properties", "motd=srv\n");
    write(wd.path(), "srv/config/foo.yml", "foo: 1\n");
    write(wd.path(), "config/legacy.yml", "legacy: 1\n");
    // 默认 server 目录不应被扫描（working_directory=srv 覆盖）。
    write(wd.path(), "server/ops.json", "[]\n");

    let options = DiscoveryOptions {
        working_directory: Some("srv".to_owned()),
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    let props = config(&report, "minecraft.server.properties");
    assert_eq!(props.root, SourceRoot::Server);
    assert_eq!(props.relative_path, "srv/server.properties");
    let foo = config(&report, "minecraft.config.foo");
    assert_eq!(foo.root, SourceRoot::Server);
    assert_eq!(foo.relative_path, "srv/config/foo.yml");
    let legacy = config(&report, "minecraft.config.legacy");
    assert_eq!(legacy.root, SourceRoot::Workdir);
    assert_eq!(legacy.relative_path, "config/legacy.yml");
    assert!(
        !has_id(&report, "minecraft.ops"),
        "默认 server 目录不应被扫描"
    );
    assert_eq!(report.scanned_roots, vec!["server", "workdir"]);
    // srv 有 server.properties 且无加载器标记 → Vanilla Low。
    assert_eq!(
        report.primary_component().map(|info| &info.component),
        Some(&DetectedComponent::Vanilla)
    );
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );

    // 位于 workdir 内的绝对路径 → 等价于相对根（无 warning）。
    let abs = wd.path().join("srv");
    let abs_options = DiscoveryOptions {
        working_directory: Some(abs.to_string_lossy().into_owned()),
        ..DiscoveryOptions::default()
    };
    let abs_report = discover(wd.path(), &abs_options).unwrap();
    assert_eq!(
        abs_report
            .configs
            .iter()
            .map(|config| config.relative_path.as_str())
            .collect::<Vec<_>>(),
        report
            .configs
            .iter()
            .map(|config| config.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        abs_report.warnings.is_empty(),
        "warnings: {:?}",
        abs_report.warnings
    );
    assert_eq!(
        config(&abs_report, "minecraft.server.properties").relative_path,
        "srv/server.properties"
    );
}

#[test]
fn working_directory_out_of_bounds_and_dot_fallback() {
    // 绝对路径位于 workdir 外 → warning + 回退到默认 server。
    let wd = TempDir::new("wd-outside");
    let outside = TempDir::new("wd-outside-target");
    write(outside.path(), "server.properties", "motd=outside\n");
    write(wd.path(), "server/server.properties", "motd=fallback\n");

    let options = DiscoveryOptions {
        working_directory: Some(outside.path().to_string_lossy().into_owned()),
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();
    let props = config(&report, "minecraft.server.properties");
    assert_eq!(props.root, SourceRoot::Server);
    assert_eq!(props.relative_path, "server/server.properties");
    assert_eq!(props.size, "motd=fallback\n".len() as u64);
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("working_directory") && line.contains("workdir 之外")),
        "应记录回退 warning：{:?}",
        report.warnings
    );
    assert_eq!(report.scanned_roots, vec!["server", "workdir"]);
    assert_no_absolute_paths(&report, &[wd.path(), outside.path()]);

    // 相对越界 `../escape` → warning + 回退到默认 server。
    let escape_options = DiscoveryOptions {
        working_directory: Some("../escape".to_owned()),
        ..DiscoveryOptions::default()
    };
    let escape_report = discover(wd.path(), &escape_options).unwrap();
    assert_eq!(
        config(&escape_report, "minecraft.server.properties").relative_path,
        "server/server.properties"
    );
    assert!(escape_report
        .warnings
        .iter()
        .any(|line| line.contains("../escape") && line.contains("越出 workdir")));

    // "." → 视作 legacy 根（不重复扫描 server 子目录）。
    let dot_wd = TempDir::new("wd-dot");
    write(dot_wd.path(), "server.properties", "motd=root\n");
    write(dot_wd.path(), "config/a.yml", "a: 1\n");
    write(dot_wd.path(), "server/server.properties", "motd=nested\n");
    let dot_options = DiscoveryOptions {
        working_directory: Some(".".to_owned()),
        ..DiscoveryOptions::default()
    };
    let dot_report = discover(dot_wd.path(), &dot_options).unwrap();
    let dot_ids: Vec<&str> = dot_report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        dot_ids,
        vec!["minecraft.server.properties", "minecraft.config.a"],
        "workdir 根视作 legacy 根，不应扫描 server/ 子目录"
    );
    let props = config(&dot_report, "minecraft.server.properties");
    assert_eq!(props.root, SourceRoot::Workdir);
    assert_eq!(props.relative_path, "server.properties");
    assert_eq!(props.size, "motd=root\n".len() as u64);
    assert_eq!(dot_report.scanned_roots, vec!["workdir"]);

    // 相对的 working_directory 不存在 → 不回退、不告警，也不扫描默认 server 目录。
    let missing_wd = TempDir::new("wd-missing");
    write(
        missing_wd.path(),
        "server/server.properties",
        "motd=default\n",
    );
    let missing_options = DiscoveryOptions {
        working_directory: Some("srv".to_owned()),
        ..DiscoveryOptions::default()
    };
    let missing_report = discover(missing_wd.path(), &missing_options).unwrap();
    assert!(
        missing_report.configs.is_empty(),
        "不应回退扫描默认 server 目录"
    );
    assert!(missing_report.components.is_empty());
    assert!(
        missing_report.warnings.is_empty(),
        "相对根尚未创建不应告警：{:?}",
        missing_report.warnings
    );
    assert_eq!(missing_report.scanned_roots, vec!["workdir"]);

    // working_directory 为空/空白 → 默认 "server"。
    let blank_wd = TempDir::new("wd-blank");
    write(
        blank_wd.path(),
        "server/server.properties",
        "motd=default\n",
    );
    let blank_options = DiscoveryOptions {
        working_directory: Some("   ".to_owned()),
        ..DiscoveryOptions::default()
    };
    let blank_report = discover(blank_wd.path(), &blank_options).unwrap();
    assert_eq!(
        config(&blank_report, "minecraft.server.properties").relative_path,
        "server/server.properties"
    );
    assert!(blank_report.warnings.is_empty());

    // 位于 workdir 内但不存在的绝对 working_directory → warning + 回退到默认 server。
    let missing_abs = blank_wd.path().join("missing-abs");
    let missing_abs_options = DiscoveryOptions {
        working_directory: Some(missing_abs.to_string_lossy().into_owned()),
        ..DiscoveryOptions::default()
    };
    let missing_abs_report = discover(blank_wd.path(), &missing_abs_options).unwrap();
    assert_eq!(
        config(&missing_abs_report, "minecraft.server.properties").relative_path,
        "server/server.properties"
    );
    assert!(missing_abs_report
        .warnings
        .iter()
        .any(|line| line.contains("working_directory") && line.contains("已回退到 `server`")));
    assert_no_absolute_paths(&missing_abs_report, &[blank_wd.path()]);
}

// ---------------------------------------------------------------------------
// 9. 跨根去重（canonical path）
// ---------------------------------------------------------------------------

#[test]
fn dedupe_across_roots_prefers_server_then_legacy_then_extra() {
    let wd = TempDir::new("dedupe");
    write(wd.path(), "server/config/foo.yml", "foo: 1\n");
    write(
        wd.path(),
        "server/plugins/Demo/config.yml",
        "enabled: true\n",
    );
    write(wd.path(), "config/legacy.yml", "legacy: 1\n");

    // extra root 与 server 根、legacy config 目录重叠：应全部按 canonical path 去重。
    let options = DiscoveryOptions {
        extra_roots: vec!["server".to_owned(), "config".to_owned()],
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    let ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "minecraft.config.legacy",
            "minecraft.config.foo",
            "minecraft.plugins.demo.config",
        ],
        "重叠 extra root 不应产生重复配置或 discovered.* 配置"
    );
    assert_eq!(
        config(&report, "minecraft.config.foo").root,
        SourceRoot::Server
    );
    assert_eq!(
        config(&report, "minecraft.config.legacy").root,
        SourceRoot::Workdir
    );
    assert_eq!(
        config(&report, "minecraft.plugins.demo.config").root,
        SourceRoot::Server
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("重复的物理文件")),
        "应记录重复物理文件 warning：{:?}",
        report.warnings
    );
    assert_eq!(
        report.scanned_roots,
        vec!["server", "workdir", "extra:server", "extra:config"]
    );

    // 同一 extra root 只配置一次；重复配置记 warning 并跳过。
    let dup_options = DiscoveryOptions {
        extra_roots: vec!["config".to_owned(), "config".to_owned()],
        ..DiscoveryOptions::default()
    };
    let dup_report = discover(wd.path(), &dup_options).unwrap();
    assert_eq!(
        dup_report
            .configs
            .iter()
            .filter(|config| config.relative_path == "config/legacy.yml")
            .count(),
        1
    );
    assert!(dup_report
        .warnings
        .iter()
        .any(|line| line.contains("额外根") && line.contains("重复")));
    assert_eq!(
        dup_report.scanned_roots,
        vec!["server", "workdir", "extra:config"]
    );
}

// ---------------------------------------------------------------------------
// 10. 排除规则（目录/文件/已知 basename/密钥/玩家数据）
// ---------------------------------------------------------------------------

#[test]
fn extra_root_under_plugins_or_mods_still_excludes_data() {
    let wd = TempDir::new("extra-under-plugins");
    write(wd.path(), "server/plugins/Demo/foo.yml", "foo: 1\n");
    write(wd.path(), "server/plugins/Demo/data/x.yml", "x: 1\n");
    write(wd.path(), "server/mods/foo/conf.toml", "c = 1\n");
    write(wd.path(), "server/mods/foo/data/x.toml", "x: 1\n");

    // extra root 指向 server/plugins 与 server/mods：不重复登记，且 data 目录仍排除。
    let options = DiscoveryOptions {
        extra_roots: vec!["server/plugins".to_owned(), "server/mods".to_owned()],
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    let ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["minecraft.mods.foo.conf", "minecraft.plugins.demo.foo"],
        "重叠 extra root 不应重复登记，data 目录不应被登记"
    );
    assert!(!has_rel(&report, "server/plugins/Demo/data/x.yml"));
    assert!(!has_rel(&report, "server/mods/foo/data/x.toml"));
    assert!(!report
        .configs
        .iter()
        .any(|config| config.id.as_str().starts_with("discovered.")));
    assert!(
        report
            .warnings
            .iter()
            .any(|line| line.contains("重复的物理文件")),
        "应记录重复物理文件 warning：{:?}",
        report.warnings
    );
    assert_eq!(
        report.scanned_roots,
        vec![
            "server",
            "workdir",
            "extra:server/plugins",
            "extra:server/mods"
        ]
    );
}

#[test]
fn exclusion_rules_for_directories_and_files() {
    let wd = TempDir::new("exclusions");
    let server = wd.path().join("server");

    // 允许的配置。
    write(&server, "config/allowed.yml", "a: 1\n");
    write(&server, "config/keep/ok.yml", "ok: 1\n");
    write(&server, "config/data/keep.yml", "data: 1\n"); // data 仅在 plugins/mods 下排除
    write(&server, "plugins/Demo/foo.yml", "foo: 1\n");
    write(&server, "mods/foo.toml", "mod: 1\n");
    write(&server, "mods/bar.yml", "mod: 2\n");

    // 排除的目录（任一层）。
    for dir in [
        "logs",
        "cache",
        ".atlas",
        "libraries",
        "versions",
        "crash-reports",
        "world",
        "world_nether",
        "world_the_end",
        "backup",
        "backup-2026",
        ".hidden",
    ] {
        write(&server, &format!("config/{dir}/x.yml"), "x: 1\n");
    }
    write(&server, "plugins/Demo/data/x.yml", "x: 1\n");
    write(&server, "plugins/Demo/cache/x.yml", "x: 1\n");
    write(&server, "plugins/Demo/backup/x.yml", "x: 1\n");
    write(&server, "plugins/Demo/sub/data/x.yml", "x: 1\n");
    write(&server, "plugins/Demo/.hidden/x.yml", "x: 1\n");
    write(&server, "mods/data/x.toml", "x: 1\n");
    write(&server, "mods/cache/x.toml", "x: 1\n");
    write(&server, "config/plugins/data/x.yml", "x: 1\n"); // 任一层 plugins 下的 data 也排除
    write(&server, "config/world_extra/x.yml", "x: 1\n");
    write(&server, "config/libraries/x.yml", "x: 1\n");

    // 排除的文件。
    for file in [
        "config/.hidden.yml",
        "config/id_rsa.yml",
        "config/id_rsa.pub",
        "config/usercache.json",
        "config/version_history.json",
        "config/foo.key",
        "config/foo.pem",
        "config/foo.tmp",
        "config/foo.lock",
        "config/foo.log",
        "config/foo.jar",
        "config/foo.zip",
        "config/foo.class",
        "config/foo.wasm",
        "config/foo.bak",
        "config/.env",
        "config/.env.local",
        "config/foo.txt",
        "config/foo.properties",
        "config/noext",
    ] {
        write(&server, file, "x\n");
    }
    // 已知 basename 在泛扫描中跳过（无论位于何处）。
    write(&server, "plugins/Demo/bukkit.yml", "x: 1\n");
    write(&server, "plugins/Demo/spigot.yml", "x: 1\n");
    write(&server, "plugins/Demo/paper-global.yml", "x: 1\n");
    write(&server, "plugins/Demo/paper-world-defaults.yml", "x: 1\n");
    // 非法扩展名 / jar / tmp 在 mods 与 plugins 下。
    write(&server, "mods/foo.jar", "fake");
    write(&server, "mods/foo.tmp", "x");
    write(&server, "plugins/Demo/foo.jar", "fake");
    write(&server, "plugins/Demo/foo.txt", "x");

    let report = discover(wd.path(), &DiscoveryOptions::default()).unwrap();

    let mut rels: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.relative_path.as_str())
        .collect();
    rels.sort_unstable();
    assert_eq!(
        rels,
        vec![
            "server/config/allowed.yml",
            "server/config/data/keep.yml",
            "server/config/keep/ok.yml",
            "server/mods/bar.yml",
            "server/mods/foo.toml",
            "server/plugins/Demo/foo.yml",
        ],
        "排除规则结果不符"
    );
    let ids: Vec<&str> = report
        .configs
        .iter()
        .map(|config| config.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "minecraft.config.allowed",
            "minecraft.config.data.keep",
            "minecraft.config.keep.ok",
            "minecraft.mods.bar",
            "minecraft.mods.foo",
            "minecraft.plugins.demo.foo",
        ]
    );
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );
}

// ---------------------------------------------------------------------------
// 11. to_value 结构 / JSON 序列化 / 不含绝对路径
// ---------------------------------------------------------------------------

#[test]
fn to_value_structure_and_json_serialization() {
    let wd = TempDir::new("to-value");
    write(wd.path(), "server/server.properties", "server-port=25565\n");
    write(wd.path(), "server/config/foo.yml", "foo: 1\n");
    write(
        wd.path(),
        "server/version_history.json",
        "{\"currentVersion\":\"1.21.1\"}\n",
    );
    write(wd.path(), "extra/app.yml", "app: 1\n");

    let options = DiscoveryOptions {
        extra_roots: vec!["extra".to_owned(), "../outside".to_owned()],
        ..DiscoveryOptions::default()
    };
    let report = discover(wd.path(), &options).unwrap();

    let value = report.to_value();
    assert_eq!(
        map_keys(&value),
        vec!["configs", "components", "warnings", "scanned_roots"],
        "to_value 顶层字段顺序"
    );

    let configs = match map_get(&value, "configs") {
        Some(ConfigValue::List(items)) => items,
        other => panic!("configs 应为列表：{other:?}"),
    };
    assert_eq!(
        configs.len(),
        3,
        "server.properties + config/foo.yml + extra/app.yml"
    );
    assert_eq!(
        map_keys(&configs[0]),
        vec![
            "id",
            "name",
            "description",
            "category",
            "format",
            "root",
            "relative_path",
            "size",
            "known",
            "schema_id",
            "writable_by_default",
            "component",
        ],
        "config 字段顺序"
    );
    assert_eq!(
        map_get(&configs[0], "id"),
        Some(&ConfigValue::Str("minecraft.server.properties".to_owned()))
    );
    assert_eq!(
        map_get(&configs[0], "root"),
        Some(&ConfigValue::Str("server".to_owned()))
    );
    assert_eq!(
        map_get(&configs[0], "relative_path"),
        Some(&ConfigValue::Str("server/server.properties".to_owned()))
    );
    assert_eq!(
        map_get(&configs[0], "schema_id"),
        Some(&ConfigValue::Str("minecraft.server.properties".to_owned()))
    );
    assert_eq!(
        map_get(&configs[0], "known"),
        Some(&ConfigValue::Bool(true))
    );
    assert_eq!(
        map_get(&configs[0], "writable_by_default"),
        Some(&ConfigValue::Bool(true))
    );
    assert_eq!(map_get(&configs[0], "component"), Some(&ConfigValue::Null));
    assert!(matches!(
        map_get(&configs[0], "size"),
        Some(ConfigValue::Int(_))
    ));

    // 泛发现项：schema_id/component 为 null，known/writable 为 false。
    let extra_config = configs
        .iter()
        .find(|item| map_get(item, "id") == Some(&ConfigValue::Str("discovered.app".to_owned())))
        .expect("应含 discovered.app");
    assert_eq!(map_get(extra_config, "schema_id"), Some(&ConfigValue::Null));
    assert_eq!(map_get(extra_config, "component"), Some(&ConfigValue::Null));
    assert_eq!(
        map_get(extra_config, "known"),
        Some(&ConfigValue::Bool(false))
    );
    assert_eq!(
        map_get(extra_config, "writable_by_default"),
        Some(&ConfigValue::Bool(false))
    );
    assert_eq!(
        map_get(extra_config, "category"),
        Some(&ConfigValue::Str("discovered".to_owned()))
    );
    assert_eq!(
        map_get(extra_config, "root"),
        Some(&ConfigValue::Str("extra".to_owned()))
    );
    assert_eq!(
        map_get(extra_config, "relative_path"),
        Some(&ConfigValue::Str("extra/app.yml".to_owned()))
    );

    let components = match map_get(&value, "components") {
        Some(ConfigValue::List(items)) => items,
        other => panic!("components 应为列表：{other:?}"),
    };
    assert_eq!(
        components.len(),
        1,
        "server.properties 无加载器标记 → Vanilla"
    );
    assert_eq!(
        map_keys(&components[0]),
        vec!["component", "version", "confidence", "evidence"],
        "component 字段顺序"
    );
    assert_eq!(
        map_get(&components[0], "component"),
        Some(&ConfigValue::Str("vanilla".to_owned()))
    );
    assert_eq!(
        map_get(&components[0], "version"),
        Some(&ConfigValue::Str("1.21.1".to_owned()))
    );
    assert_eq!(
        map_get(&components[0], "confidence"),
        Some(&ConfigValue::Str("low".to_owned()))
    );

    let warnings = match map_get(&value, "warnings") {
        Some(ConfigValue::List(items)) => items,
        other => panic!("warnings 应为列表：{other:?}"),
    };
    assert!(warnings
        .iter()
        .any(|item| matches!(item, ConfigValue::Str(text) if text.contains("../outside"))));
    let scanned_roots = match map_get(&value, "scanned_roots") {
        Some(ConfigValue::List(items)) => items,
        other => panic!("scanned_roots 应为列表：{other:?}"),
    };
    assert_eq!(
        scanned_roots,
        &vec![
            ConfigValue::Str("server".to_owned()),
            ConfigValue::Str("workdir".to_owned()),
            ConfigValue::Str("extra:extra".to_owned()),
        ]
    );

    // 相对路径必须相对 workdir、正斜杠、不是绝对路径。
    for config in &report.configs {
        assert!(!config.relative_path.starts_with('/'));
        assert!(!config.relative_path.contains('\\'));
        assert!(!config.relative_path.contains(':'));
    }
    assert_eq!(report.warnings.len(), 1, "warnings: {:?}", report.warnings);

    // JSON 往返 + 不含绝对路径（含 workdir 与其各种形式）。
    assert_json_roundtrip_without_absolute_paths(&report, &[wd.path()]);
    assert_no_absolute_paths(&report, &[wd.path()]);
}

// ---------------------------------------------------------------------------
// 12. API 默认值 / as_str / 空报告
// ---------------------------------------------------------------------------

#[test]
fn api_defaults_and_string_representations() {
    let defaults = DiscoveryOptions::default();
    assert_eq!(defaults.working_directory, None);
    assert!(defaults.extra_roots.is_empty());
    assert_eq!(defaults.max_files, 300);
    assert_eq!(defaults.max_depth, 6);
    assert_eq!(defaults.max_file_bytes, 2 * 1024 * 1024);

    assert_eq!(DetectedComponent::Paper.as_str(), "paper");
    assert_eq!(DetectedComponent::Spigot.as_str(), "spigot");
    assert_eq!(DetectedComponent::Bukkit.as_str(), "bukkit");
    assert_eq!(DetectedComponent::Fabric.as_str(), "fabric");
    assert_eq!(DetectedComponent::Forge.as_str(), "forge");
    assert_eq!(DetectedComponent::NeoForge.as_str(), "neoforge");
    assert_eq!(DetectedComponent::Vanilla.as_str(), "vanilla");
    assert_eq!(DetectedComponent::Unknown.as_str(), "unknown");

    assert_eq!(Confidence::High.as_str(), "high");
    assert_eq!(Confidence::Medium.as_str(), "medium");
    assert_eq!(Confidence::Low.as_str(), "low");

    let empty = DiscoveryReport::default();
    assert!(empty.configs.is_empty());
    assert!(empty.components.is_empty());
    assert!(empty.warnings.is_empty());
    assert!(empty.scanned_roots.is_empty());
    assert!(empty.primary_component().is_none());
    let value = empty.to_value();
    assert_eq!(
        map_keys(&value),
        vec!["configs", "components", "warnings", "scanned_roots"]
    );
    for key in ["configs", "components", "warnings", "scanned_roots"] {
        assert_eq!(map_get(&value, key), Some(&ConfigValue::List(Vec::new())));
    }
}

// ---------------------------------------------------------------------------
// 13. 错误处理：仅 workdir 不可访问时 Err
// ---------------------------------------------------------------------------

#[test]
fn workdir_errors_only_when_workdir_unusable() {
    // 不存在的 workdir。
    let wd = TempDir::new("errors");
    let missing = wd.path().join("does-not-exist");
    let error = discover(&missing, &DiscoveryOptions::default()).unwrap_err();
    assert!(
        matches!(
            error.code,
            ConfigErrorCode::ConfigInvalidArgument | ConfigErrorCode::ConfigWriteFailed
        ),
        "错误码应为 CONFIG_INVALID_ARGUMENT 或 CONFIG_WRITE_FAILED：{:?}",
        error.code
    );

    // workdir 是文件（不是目录）。
    write(wd.path(), "not-a-dir.txt", "x");
    let file_error = discover(
        &wd.path().join("not-a-dir.txt"),
        &DiscoveryOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(
            file_error.code,
            ConfigErrorCode::ConfigInvalidArgument | ConfigErrorCode::ConfigWriteFailed
        ),
        "错误码应为 CONFIG_INVALID_ARGUMENT 或 CONFIG_WRITE_FAILED：{:?}",
        file_error.code
    );

    // 可访问的空 workdir → Ok（不可读的坏文件只 warning，不失败）。
    let ok = discover(wd.path(), &DiscoveryOptions::default()).unwrap();
    assert!(ok.configs.is_empty());
    assert!(ok.warnings.is_empty());
}
