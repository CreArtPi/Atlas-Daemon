//! FR-EVO-03：迁移预检（静态扫描插件目录；不加载插件、不启动被托管服务端）。
//!
//! 扫描 `<node>/plugins`（或 `--plugins PATH`）：
//! - 原生插件（开发目录 / `.disabled` 目录 / `.atlas` 包）：读取 manifest 与 WASM 导入表；
//!   报告缺失依赖/版本不符、未映射 host API（不在已知 `atlas.*` 导入表）、旧 ABI、未签名与禁用态；
//! - Python 插件（`.py` 单文件 / 目录插件 / `.mcdr`/`.pyz` 打包插件）：静态识别 MCDR Python API 与
//!   导入；因 Python 兼容运行时尚未实现（FR-HOST-02/FR-PLG-12），所有识别到的 MCDR API 记为未映射；
//! - 输出每个插件的发现项与风险等级（low/medium/high），给出汇总；`--strict` 在存在 high 时退出 1。
//!
//! 仅做文件读取与静态解析：不加载 WASM、不执行插件代码、不启动服务端、不写节点状态。

use std::path::{Path, PathBuf};

use atlas_core::config::Config;
use atlas_plugin::manifest::{PluginManifest, Version};
use atlas_plugin::package::AtlasPackage;
use atlas_plugin::signature::SignaturePolicy;

/// 已知 `atlas.*` 宿主导入（与 `crates/atlas-plugin/src/wasm.rs` 的 linker 同步；
/// 新增 host API 时需同步此表与测试）。
const KNOWN_HOST_IMPORTS: [&str; 55] = [
    "handle_len",
    "handle_read",
    "now_ms",
    "log",
    "register_command",
    "register_command_with_prefix",
    "reply",
    "config_get",
    "config_set",
    "config_get_int",
    "config_get_bool",
    "config_set_int",
    "config_set_bool",
    "subscribe",
    "permission_level",
    "event_field",
    "set_command_args",
    "set_command_args_with_prefix",
    "schedule",
    "cancel",
    "server_write",
    "sysinfo",
    "permission_set",
    "config_get_json",
    "config_set_json",
    "config_remove",
    "event_cancel",
    "event_set_payload",
    "event_set_info_message",
    "schedule_every",
    "event_time_ms",
    "server_status",
    "online_players",
    "store_get_json",
    "store_set_json",
    "store_delete",
    "store_keys",
    "register_event",
    "emit_event",
    "cbor_from_json",
    "cbor_to_json",
    "emit_event_cbor",
    "file_write",
    "file_read",
    "file_delete",
    "file_list",
    "file_read_external",
    "file_write_external",
    "file_delete_external",
    "file_list_external",
    "player_info",
    "http_request",
    "http_request_async",
    "rpc_export",
    "call_plugin",
];

/// 旧 ABI 导入（仍兼容，但建议迁移）。
const LEGACY_IMPORTS: [&str; 2] = ["register_command", "set_command_args"];

/// 识别的 MCDR Python API / 标记（静态匹配）。
const PYTHON_APIS: [&str; 42] = [
    "event_listener",
    "command",
    "command_node",
    "register_event_listener",
    "register_command",
    "register_help_message",
    "register_server_handler",
    "register_info_filter",
    "register_translation",
    "load_config_simple",
    "save_config_simple",
    "get_data_folder",
    "open_bundled_file",
    "schedule_task",
    "new_thread",
    "spam_proof",
    "rcon_query",
    "execute_command",
    "tell",
    "say",
    "broadcast",
    "get_permission_level",
    "set_permission_level",
    "get_preference",
    "set_preference",
    "dispatch_event",
    "get_plugin_instance",
    "get_mcdr_config",
    "modify_mcdr_config",
    "reload_config_file",
    "reload_permission_file",
    "get_plugin_list",
    "get_plugin_metadata",
    "SimpleCommandBuilder",
    "RText",
    "RTextList",
    "PluginServerInterface",
    "ServerInterface",
    "CommandSource",
    "CommandContext",
    "InfoActionFlag",
    "MCDRPluginEvents",
];

/// 风险等级（低 < 中 < 高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    Low,
    Medium,
    High,
}

impl Risk {
    pub fn as_str(self) -> &'static str {
        match self {
            Risk::Low => "low",
            Risk::Medium => "medium",
            Risk::High => "high",
        }
    }
}

/// 单个发现项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Risk,
    pub message: String,
}

/// 插件形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    Native,
    Python,
}

impl PluginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginKind::Native => "native",
            PluginKind::Python => "python",
        }
    }
}

/// 单个插件的扫描结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginScan {
    pub name: String,
    pub kind: PluginKind,
    pub version: Option<String>,
    pub findings: Vec<Finding>,
}

impl PluginScan {
    pub fn risk(&self) -> Risk {
        self.findings
            .iter()
            .map(|finding| finding.level)
            .max()
            .unwrap_or(Risk::Low)
    }
}

/// 扫描报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub plugins_dir: PathBuf,
    pub plugins: Vec<PluginScan>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn overall_risk(&self) -> Risk {
        self.plugins
            .iter()
            .map(PluginScan::risk)
            .max()
            .unwrap_or(Risk::Low)
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut high = 0;
        let mut medium = 0;
        let mut low = 0;
        for plugin in &self.plugins {
            match plugin.risk() {
                Risk::High => high += 1,
                Risk::Medium => medium += 1,
                Risk::Low => low += 1,
            }
        }
        (high, medium, low)
    }
}

/// 解析 `--strict` 的判定：存在 high 风险即失败。
pub fn strict_failed(report: &Report) -> bool {
    report.overall_risk() == Risk::High
}

/// 静态扫描插件目录。
pub fn scan_plugins(plugins_dir: &Path, signature_policy: SignaturePolicy) -> Report {
    let mut report = Report {
        plugins_dir: plugins_dir.to_path_buf(),
        plugins: Vec::new(),
        notes: Vec::new(),
    };
    let entries = match std::fs::read_dir(plugins_dir) {
        Ok(entries) => entries,
        Err(_) => {
            report.notes.push(format!(
                "插件目录不存在或不可读：{}（未发现插件）",
                plugins_dir.display()
            ));
            return report;
        }
    };
    let mut targets: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() || path.is_file() {
            targets.push((path, name));
        }
    }
    targets.sort_by(|a, b| a.1.cmp(&b.1));

    // 第一遍：读取原生 manifest（供依赖检查）。
    let mut raw: Vec<(
        PathBuf,
        String,
        Option<PluginManifest>,
        Option<Vec<u8>>,
        Option<String>,
    )> = Vec::new();
    for (path, name) in targets {
        let is_native = path.is_dir() && path.join("manifest.yml").is_file()
            || path.extension().and_then(|ext| ext.to_str()) == Some("atlas");
        if is_native {
            match AtlasPackage::load(&path) {
                Ok(package) => {
                    // 对 `.disabled` 目录/文件：`AtlasPackage::load` 通常按扩展名识别，失败时回退 manifest.yml。
                    raw.push((
                        path,
                        name,
                        Some(package.manifest),
                        Some(package.payload),
                        None,
                    ));
                }
                Err(error) => {
                    // 回退：`.disabled` 目录可能不在包的识别范围内，尝试直接读 manifest.yml。
                    let manifest_path = path.join("manifest.yml");
                    if let Ok(text) = std::fs::read_to_string(&manifest_path) {
                        match PluginManifest::from_yaml(&text) {
                            Ok(manifest) => {
                                let entry = path.join(&manifest.entry);
                                let payload = std::fs::read(&entry).ok();
                                raw.push((path, name, Some(manifest), payload, None));
                            }
                            Err(manifest_error) => {
                                raw.push((
                                    path,
                                    name,
                                    None,
                                    None,
                                    Some(format!("manifest 无效：{manifest_error}")),
                                ));
                            }
                        }
                    } else {
                        raw.push((path, name, None, None, Some(error.to_string())));
                    }
                }
            }
        } else {
            raw.push((path, name, None, None, None));
        }
    }

    let manifests: Vec<PluginManifest> = raw.iter().filter_map(|entry| entry.2.clone()).collect();
    let installed: Vec<(String, Version)> = manifests
        .iter()
        .map(|manifest| (manifest.id.clone(), manifest.version))
        .collect();
    // 依赖拓扑（循环检测）；缺失/版本错误由逐插件检查报告。
    if let Err(error) = atlas_plugin::resolve::resolve_load_order(&manifests) {
        let message = error.to_string();
        if message.contains("循环") {
            report.notes.push(format!("依赖拓扑存在循环：{message}"));
        }
    }

    for (path, name, manifest, payload, load_error) in raw {
        let is_disabled = name.ends_with(".disabled")
            || path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".disabled"));
        let native_like = manifest.is_some()
            || load_error.is_some()
            || path.join("manifest.yml").is_file()
            || path.extension().and_then(|ext| ext.to_str()) == Some("atlas");
        if native_like {
            let mut scan = PluginScan {
                name: name.clone(),
                kind: PluginKind::Native,
                version: manifest.as_ref().map(|m| m.version.to_string()),
                findings: Vec::new(),
            };
            if is_disabled {
                scan.findings.push(Finding {
                    level: Risk::Medium,
                    message: "插件处于禁用态（.disabled），迁移后需手动启用".to_owned(),
                });
            }
            if let Some(error) = &load_error {
                scan.findings.push(Finding {
                    level: Risk::High,
                    message: format!("无法读取原生插件：{error}"),
                });
                report.plugins.push(scan);
                continue;
            }
            let Some(manifest) = manifest else {
                report.plugins.push(scan);
                continue;
            };
            scan.name = manifest.id.clone();
            if let Err(error) = atlas_plugin::manifest::check_plugin_api_version(&manifest) {
                scan.findings.push(Finding {
                    level: Risk::High,
                    message: format!("插件 API 版本不兼容：{error}"),
                });
            }
            scan.findings
                .extend(dependency_findings(&manifest, &installed));
            if let Some(bytes) = &payload {
                scan.findings.extend(wasm_import_findings(bytes));
            } else {
                scan.findings.push(Finding {
                    level: Risk::High,
                    message: format!("缺少入口文件载荷（entry={}）", manifest.entry),
                });
            }
            // 签名状态（`.atlas` 包可带签名；开发目录无签名）。
            let signed = path.extension().and_then(|ext| ext.to_str()) == Some("atlas")
                && AtlasPackage::load(&path)
                    .ok()
                    .and_then(|package| package.signature)
                    .is_some();
            if !signed {
                match signature_policy {
                    SignaturePolicy::Enforce => scan.findings.push(Finding {
                        level: Risk::High,
                        message: "未签名；当前 signature_policy=enforce 下会被拒绝加载".to_owned(),
                    }),
                    SignaturePolicy::Warn => scan.findings.push(Finding {
                        level: Risk::Medium,
                        message: "未签名（signature_policy=warn 下加载时告警）".to_owned(),
                    }),
                    SignaturePolicy::Off => {}
                }
            }
            report.plugins.push(scan);
        } else {
            // Python 插件（.py / 目录 / .mcdr / .pyz）。
            let python_name = if path.is_file() {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| name.clone())
            } else {
                name.clone()
            };
            let mut scan = PluginScan {
                name: python_name,
                kind: PluginKind::Python,
                version: None,
                findings: Vec::new(),
            };
            let mut text = String::new();
            let mut packed = false;
            if path.is_file() {
                let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
                if ext == "py" || ext == "pyw" {
                    text = std::fs::read_to_string(&path).unwrap_or_default();
                } else if ext == "mcdr" || ext == "pyz" {
                    packed = true;
                } else {
                    // 未知文件：忽略（不计入插件）。
                    continue;
                }
            } else {
                // 目录：收集 .py 源码；若含 mcdreforged.plugin.json 也标注。
                let mut found_py = false;
                collect_python_sources(&path, &mut text, &mut found_py, 0);
                if !found_py {
                    // 既无 manifest 也无 .py：忽略（非插件目录，如资源目录）。
                    continue;
                }
            }
            scan.findings.extend(python_findings(&text, packed));
            report.plugins.push(scan);
        }
    }
    report
}

fn dependency_findings(manifest: &PluginManifest, installed: &[(String, Version)]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for dependency in &manifest.dependencies {
        match installed
            .iter()
            .find(|(id, _)| id == &dependency.id)
            .map(|(_, version)| *version)
        {
            None => findings.push(Finding {
                level: Risk::High,
                message: format!(
                    "缺失依赖：{}@{}（未在插件目录中找到；迁移后需安装/启用）",
                    dependency.id, dependency.requirement
                ),
            }),
            Some(version) => {
                if !dependency.requirement.matches(version) {
                    findings.push(Finding {
                        level: Risk::High,
                        message: format!(
                            "依赖版本不符：{} 需要 {}，已安装 {}",
                            dependency.id, dependency.requirement, version
                        ),
                    });
                }
            }
        }
    }
    findings
}

fn read_leb(bytes: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(pos)?;
        pos += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((result, pos));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn read_name(bytes: &[u8], pos: usize) -> Option<(String, usize)> {
    let (len, mut pos) = read_leb(bytes, pos)?;
    let len = usize::try_from(len).ok()?;
    let end = pos.checked_add(len)?;
    if end > bytes.len() {
        return None;
    }
    let text = std::str::from_utf8(bytes.get(pos..end)?).ok()?.to_owned();
    pos = end;
    Some((text, pos))
}

fn skip_limits(bytes: &[u8], pos: usize) -> Option<usize> {
    let flags = *bytes.get(pos)?;
    let mut pos = pos + 1;
    let (_, next) = read_leb(bytes, pos)?;
    pos = next;
    if flags & 0x01 != 0 {
        let (_, next) = read_leb(bytes, pos)?;
        pos = next;
    }
    Some(pos)
}

/// 解析 WASM 二进制导入表（仅导入段；不执行/不验证其余段）。
pub fn parse_wasm_imports(bytes: &[u8]) -> Option<Vec<(String, String)>> {
    if bytes.len() < 8 || &bytes[0..4] != b"\0asm" || bytes[4..8] != [1, 0, 0, 0] {
        return None;
    }
    let mut pos = 8usize;
    let mut imports = Vec::new();
    while pos < bytes.len() {
        let section_id = *bytes.get(pos)?;
        pos += 1;
        let (size, next) = read_leb(bytes, pos)?;
        pos = next;
        let size = usize::try_from(size).ok()?;
        let end = pos.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if section_id == 2 {
            let (count, mut cursor) = read_leb(bytes, pos)?;
            for _ in 0..count {
                let (module, next) = read_name(bytes, cursor)?;
                cursor = next;
                let (field, next) = read_name(bytes, cursor)?;
                cursor = next;
                let kind = *bytes.get(cursor)?;
                cursor += 1;
                cursor = match kind {
                    0 => read_leb(bytes, cursor)?.1, // func: typeidx
                    1 => {
                        // table: reftype + limits
                        let next = cursor + 1;
                        skip_limits(bytes, next)?
                    }
                    2 => skip_limits(bytes, cursor)?,    // memory
                    3 => cursor + 2,                     // global: valtype + mut
                    4 => read_leb(bytes, cursor + 1)?.1, // tag: attribute + typeidx
                    _ => return None,
                };
                if cursor > end {
                    return None;
                }
                imports.push((module, field));
            }
            break;
        }
        pos = end;
    }
    Some(imports)
}

fn wasm_import_findings(bytes: &[u8]) -> Vec<Finding> {
    let mut findings = Vec::new();
    let Some(imports) = parse_wasm_imports(bytes) else {
        findings.push(Finding {
            level: Risk::Medium,
            message: "无法解析 WASM 导入表（不是有效 core wasm 或格式异常）".to_owned(),
        });
        return findings;
    };
    let mut mapped = 0usize;
    for (module, field) in &imports {
        if module == "atlas" {
            if KNOWN_HOST_IMPORTS.contains(&field.as_str()) {
                mapped += 1;
                if LEGACY_IMPORTS.contains(&field.as_str()) {
                    findings.push(Finding {
                        level: Risk::Medium,
                        message: format!(
                            "使用旧 ABI `atlas.{field}`（兼容保留；建议迁移到 `*_with_prefix` 新 ABI）"
                        ),
                    });
                }
            } else {
                findings.push(Finding {
                    level: Risk::High,
                    message: format!("未映射 API：`atlas.{field}`（当前宿主 ABI 不提供）"),
                });
            }
        } else {
            findings.push(Finding {
                level: Risk::High,
                message: format!(
                    "未映射/未知导入：`{module}.{field}`（插件仅支持 `atlas` 宿主 API）"
                ),
            });
        }
    }
    if mapped == 0 && findings.is_empty() {
        findings.push(Finding {
            level: Risk::Low,
            message: "未发现 atlas 宿主导入（纯计算/库插件形态）".to_owned(),
        });
    }
    findings
}

fn collect_python_sources(dir: &Path, out: &mut String, found: &mut bool, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_python_sources(&path, out, found, depth + 1);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("py") {
            *found = true;
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
}

fn contains_identifier(text: &str, identifier: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = identifier.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut start = 0usize;
    while let Some(offset) = text[start..].find(identifier) {
        let index = start + offset;
        let before_ok = index == 0 || !is_ident(bytes[index - 1]);
        let after = index + needle.len();
        let after_ok = after >= bytes.len() || !is_ident(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = index + 1;
    }
    false
}

fn python_findings(text: &str, packed: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    if packed {
        findings.push(Finding {
            level: Risk::High,
            message: "打包 Python 插件（.mcdr/.pyz）：Python 兼容运行时未实现（FR-HOST-02/FR-PLG-12），无法静态展开".to_owned(),
        });
    }
    let has_mcdr_import = ["mcdreforged", "mcdr", "from mcdr", "import mcdr"]
        .iter()
        .any(|needle| text_lines_contain_import(text, needle));
    if has_mcdr_import {
        findings.push(Finding {
            level: Risk::High,
            message: "MCDR Python API 导入（Python 兼容运行时未实现，全部未映射）".to_owned(),
        });
    }
    let mut apis: Vec<&str> = Vec::new();
    for api in PYTHON_APIS {
        if contains_identifier(text, api) {
            apis.push(api);
        }
    }
    for api in apis {
        findings.push(Finding {
            level: Risk::High,
            message: format!("未映射 API：`{api}`（MCDR Python API；兼容运行时未实现）"),
        });
    }
    if text.contains("PLUGIN_METADATA") {
        findings.push(Finding {
            level: Risk::High,
            message: "未映射 API：`PLUGIN_METADATA`（单文件插件元数据声明，文档标注不可映射）"
                .to_owned(),
        });
    }
    if text.contains("requirements.txt") || text.contains("requirements_file") {
        findings.push(Finding {
            level: Risk::Medium,
            message: "缺失依赖：`requirements.txt` 声明的 Python 依赖未验证（无 Python 运行时）"
                .to_owned(),
        });
    }
    if findings.is_empty() && !text.trim().is_empty() {
        findings.push(Finding {
            level: Risk::Medium,
            message: "未识别到 MCDR API；请确认是否为目标插件或辅助模块".to_owned(),
        });
    }
    findings
}

/// 判断某行是否包含 `import`/`from` 与 `mcdr` 相关模块（避免普通字符串误报）。
fn text_lines_contain_import(text: &str, needle: &str) -> bool {
    for line in text.lines() {
        let trimmed = line.trim();
        let is_import = trimmed.starts_with("import ") || trimmed.starts_with("from ");
        if is_import && trimmed.contains(needle) {
            return true;
        }
    }
    false
}

/// 渲染文本报告。
pub fn render_report(report: &Report) -> String {
    let mut out = String::new();
    out.push_str("Atlas 迁移预检报告（FR-EVO-03；静态扫描，不加载插件、不启动服务端）\n");
    out.push_str(&format!("扫描目录：{}\n", report.plugins_dir.display()));
    let native = report
        .plugins
        .iter()
        .filter(|plugin| plugin.kind == PluginKind::Native)
        .count();
    let python = report
        .plugins
        .iter()
        .filter(|plugin| plugin.kind == PluginKind::Python)
        .count();
    out.push_str(&format!(
        "发现插件：{} 个（native {} / python {}）\n",
        report.plugins.len(),
        native,
        python
    ));
    for note in &report.notes {
        out.push_str(&format!("  - 备注：{note}\n"));
    }
    out.push('\n');
    for plugin in &report.plugins {
        let version = plugin
            .version
            .as_deref()
            .map(|version| format!(", v{version}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "[{}] {} ({}{}):\n",
            plugin.risk().as_str(),
            plugin.name,
            plugin.kind.as_str(),
            version
        ));
        if plugin.findings.is_empty() {
            out.push_str("  - 无发现\n");
        } else {
            for finding in &plugin.findings {
                out.push_str(&format!(
                    "  - [{}] {}\n",
                    finding.level.as_str(),
                    finding.message
                ));
            }
        }
    }
    let (high, medium, low) = report.counts();
    out.push_str(&format!(
        "\n汇总：high={high} medium={medium} low={low}；总体风险：{}\n",
        report.overall_risk().as_str()
    ));
    out.push_str("提示：本工具只做静态扫描；升级前请另做配置 schema 与协议版本自检（FR-EVO-01/02），并在测试节点验证。\n");
    out
}

/// 从节点配置读取签名策略（缺失/非法 → 默认 `warn`）。
pub fn signature_policy_from_config(config: &Config) -> SignaturePolicy {
    config
        .get_str("signature_policy")
        .and_then(|text| SignaturePolicy::parse(text).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wasm_imports_reads_atlas_and_unknown_modules() {
        // 手工构造最小 WASM：magic/version + import 段（两个导入：atlas.future_api、env.foo）。
        fn name(text: &str) -> Vec<u8> {
            let mut out = vec![text.len() as u8];
            out.extend_from_slice(text.as_bytes());
            out
        }
        let mut imports = vec![2u8]; // count
        imports.extend(name("atlas"));
        imports.extend(name("future_api"));
        imports.push(0); // func
        imports.push(0); // typeidx 0
        imports.extend(name("env"));
        imports.extend(name("foo"));
        imports.push(0);
        imports.push(0);
        let section = imports;
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        wasm.push(2); // import section id
        wasm.push(section.len() as u8);
        wasm.extend(section);
        let parsed = parse_wasm_imports(&wasm).expect("parse");
        assert_eq!(
            parsed,
            vec![
                ("atlas".to_owned(), "future_api".to_owned()),
                ("env".to_owned(), "foo".to_owned())
            ]
        );
        let findings = wasm_import_findings(&wasm);
        assert!(findings
            .iter()
            .any(|finding| finding.level == Risk::High && finding.message.contains("future_api")));
        assert!(findings
            .iter()
            .any(|finding| finding.level == Risk::High && finding.message.contains("env.foo")));
    }

    #[test]
    fn python_findings_and_report_aggregation() {
        let text = "from mcdreforged.api.all import *\n@event_listener('x')\ndef on_info(server, info):\n    server.tell(info.player, 'hi')\n";
        let findings = python_findings(text, false);
        assert!(findings
            .iter()
            .any(|finding| finding.level == Risk::High
                && finding.message.contains("MCDR Python API")));
        assert!(findings
            .iter()
            .any(|finding| finding.message.contains("event_listener")));
        assert!(findings
            .iter()
            .any(|finding| finding.message.contains("`tell`")));
        let report = Report {
            plugins_dir: PathBuf::from("plugins"),
            plugins: vec![
                PluginScan {
                    name: "low".to_owned(),
                    kind: PluginKind::Native,
                    version: Some("1.0.0".to_owned()),
                    findings: Vec::new(),
                },
                PluginScan {
                    name: "high".to_owned(),
                    kind: PluginKind::Python,
                    version: None,
                    findings,
                },
            ],
            notes: Vec::new(),
        };
        assert_eq!(report.counts(), (1, 0, 1));
        assert_eq!(report.overall_risk(), Risk::High);
        assert!(strict_failed(&report));
        let rendered = render_report(&report);
        assert!(rendered.contains("[high] high (python)"), "{rendered}");
        assert!(
            rendered.contains("[low] low (native, v1.0.0)"),
            "{rendered}"
        );
        // 未知扩展名/空目录不视作插件。
        assert!(python_findings("print('hi')\n", false)
            .iter()
            .any(|finding| finding.level == Risk::Medium));
    }

    #[test]
    fn scan_reports_incompatible_plugin_api_version() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-migrate-apiver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugin_dir = dir.join("plugins").join("future");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.yml"),
            "id: future\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\napi_version: \"2.0\"\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("plugin.wasm"),
            wat::parse_str(
                "(module (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) i32.const 0))",
            )
            .unwrap(),
        )
        .unwrap();
        let report = scan_plugins(&dir.join("plugins"), SignaturePolicy::default());
        let plugin = report
            .plugins
            .iter()
            .find(|plugin| plugin.name == "future")
            .expect("future plugin");
        assert_eq!(plugin.risk(), Risk::High, "{plugin:?}");
        assert!(
            plugin
                .findings
                .iter()
                .any(|finding| finding.message.contains("插件 API 版本不兼容")),
            "{plugin:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_recognizes_now_ms_as_known_host_import() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-migrate-nowms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugin_dir = dir.join("plugins").join("clock");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.yml"),
            "id: clock\nversion: 1.0.0\nentry: plugin.wasm\npermissions: [event.listen]\ndependencies: []\napi_version: \"1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("plugin.wasm"),
            wat::parse_str(
                "(module (import \"atlas\" \"now_ms\" (func $now (result i64))) (memory (export \"memory\") 1) (func (export \"atlas_on_event\") (param i64 i64) (result i32) call $now drop i32.const 0))",
            )
            .unwrap(),
        )
        .unwrap();
        let report = scan_plugins(&dir.join("plugins"), SignaturePolicy::default());
        let plugin = report
            .plugins
            .iter()
            .find(|plugin| plugin.name == "clock")
            .expect("clock plugin");
        assert!(
            !plugin
                .findings
                .iter()
                .any(|finding| finding.message.contains("未映射 API")),
            "now_ms 应被识别为已知导入：{plugin:?}"
        );
        assert_ne!(plugin.risk(), Risk::High, "{plugin:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
