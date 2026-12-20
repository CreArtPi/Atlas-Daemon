//! `atlas-cli config ...`：Configuration Hub Phase 1 CLI（只调用 `ConfigService`，不直接读写配置文件）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use atlas_config::audit::{ConfigAuditRecord, ConfigAuditSink};
use atlas_config::document::ValidationResult;
use atlas_config::events::ConfigEventKind;
use atlas_config::json;
use atlas_config::service::{
    ConfigApplyResult, ConfigContext, ConfigDiscoveryResult, ConfigGetResult, ConfigMutationResult,
    ConfigService,
};
use atlas_config::value::ConfigPath;
use atlas_config::ConfigError;
use atlas_core::config::{Config, ConfigValue};

use crate::audit::AuditLog;

/// 把 Config Hub 审计接到现有 `AuditLog`（哈希链/轮转/导出不变）。
struct CliAuditSink {
    log: Mutex<AuditLog>,
}

impl ConfigAuditSink for CliAuditSink {
    fn record(&self, record: ConfigAuditRecord) {
        if let Ok(mut log) = self.log.lock() {
            log.record_traced(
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
    }
}

fn record_field<'a>(record: &'a ConfigValue, key: &str) -> Option<&'a ConfigValue> {
    match record {
        ConfigValue::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn usage() -> &'static str {
    "usage: atlas-cli config <discover|list|describe|get|set|patch|validate|diff|history|backup|rollback|reload|apply> [--dir PATH] [--output json]\n\
  atlas-cli config discover [--register] [--output json]\n\
  atlas-cli config list [--category CATEGORY] [--output json]\n\
  atlas-cli config describe <config_id> [--output json]\n\
  atlas-cli config get <config_id> [--path PATH] [--output json]\n\
  atlas-cli config set <config_id> <path> <value> [--json-value|--raw] [--dry-run] [--expected-revision N] [--output json]\n\
  atlas-cli config patch <config_id> --file patch.json [--dry-run] [--expected-revision N] [--output json]\n\
  atlas-cli config validate <config_id> [--file candidate] [--output json]\n\
  atlas-cli config diff <config_id> [--from N] [--to N] [--output json]\n\
  atlas-cli config history <config_id> [--limit N] [--output json]\n\
  atlas-cli config backup <config_id> [--output json]\n\
  atlas-cli config rollback <config_id> --revision N [--dry-run] [--expected-revision N] [--output json]\n\
  atlas-cli config reload <config_id> [--output json]\n\
  atlas-cli config apply <config_id> [--restart] [--output json]\n\
  --dir PATH 指定节点工作目录（默认当前目录）；--output json 输出机器可读 JSON。"
}

#[derive(Debug, Default)]
struct Parsed {
    values: HashMap<String, String>,
    bools: HashSet<String>,
    positionals: Vec<String>,
}

fn parse_args(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if value_flags.contains(&arg.as_str()) {
            let Some(value) = args.get(index + 1) else {
                return Err(format!("参数 `{arg}` 缺少值"));
            };
            if parsed.values.insert(arg.clone(), value.clone()).is_some() {
                return Err(format!("参数 `{arg}` 重复"));
            }
            index += 2;
        } else if bool_flags.contains(&arg.as_str()) {
            parsed.bools.insert(arg.clone());
            index += 1;
        } else if arg.starts_with("--") {
            return Err(format!("未知参数 `{arg}`"));
        } else {
            parsed.positionals.push(arg.clone());
            index += 1;
        }
    }
    Ok(parsed)
}

fn wants_json(parsed: &Parsed) -> bool {
    let output = parsed
        .values
        .get("--output")
        .or_else(|| parsed.values.get("--format"));
    matches!(output.map(String::as_str), Some("json"))
}

fn print_error(error: &ConfigError, json_mode: bool) -> i32 {
    if json_mode {
        let envelope = ConfigValue::Map(vec![
            ("ok".to_owned(), ConfigValue::Bool(false)),
            ("error".to_owned(), error.to_json()),
        ]);
        println!("{}", json::to_json_pretty(&envelope));
    }
    eprintln!("[config] {error}");
    1
}

fn print_result(result: &ConfigValue, json_mode: bool, human: impl FnOnce()) -> i32 {
    if json_mode {
        let envelope = ConfigValue::Map(vec![
            ("ok".to_owned(), ConfigValue::Bool(true)),
            ("result".to_owned(), result.clone()),
        ]);
        println!("{}", json::to_json_pretty(&envelope));
    } else {
        human();
    }
    0
}

fn parse_optional_u64(parsed: &Parsed, flag: &str) -> Result<Option<u64>, String> {
    match parsed.values.get(flag) {
        Some(text) => text
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("`{flag}` 需要非负整数：{text}")),
        None => Ok(None),
    }
}

fn parse_value(parsed: &Parsed, raw: Option<&str>) -> Result<ConfigValue, String> {
    let Some(raw) = raw else {
        return Err("缺少值".to_owned());
    };
    if parsed.bools.contains("--raw") {
        return Ok(ConfigValue::Str(raw.to_owned()));
    }
    match json::parse_value(raw) {
        Ok(value) => Ok(value),
        Err(_) if parsed.bools.contains("--json-value") => Err(format!("值不是合法 JSON：{raw}")),
        Err(_) => Ok(ConfigValue::Str(raw.to_owned())),
    }
}

fn value_text(value: &ConfigValue) -> String {
    match value {
        ConfigValue::Str(text) => text.clone(),
        other => json::to_json(other),
    }
}

fn mutation_human(result: &ConfigMutationResult) {
    println!("config: {}", result.config_id);
    println!("operation: {}", result.operation);
    match (result.revision_before, result.revision) {
        (Some(before), Some(after)) => println!("revision: {before} -> {after}"),
        (None, Some(after)) => println!("revision: {after}"),
        _ => {}
    }
    println!("persisted: {}", result.persisted);
    println!("dry_run: {}", result.dry_run);
    if !result.changed_paths.is_empty() {
        println!("changed: {}", result.changed_paths.join(", "));
    }
    println!("applied: {}", result.applied);
    println!("apply_state: {}", result.apply_state);
    if let Some(pending) = &result.pending {
        println!("pending: {pending}");
    }
    if let Some(strategy) = &result.reload_strategy {
        println!("reload_strategy: {strategy}");
    }
    if result.restart_required {
        println!("restart_required: true");
    }
    for warning in &result.warnings {
        match &warning.path {
            Some(path) => println!("warning: {} ({path}): {}", warning.code, warning.message),
            None => println!("warning: {}: {}", warning.code, warning.message),
        }
    }
}

fn print_validation(result: &ValidationResult, json_mode: bool) -> i32 {
    let value = validation_json(result);
    if json_mode {
        let envelope = ConfigValue::Map(vec![
            ("ok".to_owned(), ConfigValue::Bool(result.ok)),
            ("result".to_owned(), value),
        ]);
        println!("{}", json::to_json_pretty(&envelope));
    } else {
        println!("validation: {}", if result.ok { "ok" } else { "failed" });
        println!("schema_validated: {}", result.schema_validated);
        println!("checked_paths: {}", result.checked_paths);
        for issue in &result.issues {
            println!(
                "  [{}] {} {}: {}",
                issue.severity.as_str(),
                issue.code,
                issue.path,
                issue.message
            );
        }
    }
    if result.ok {
        0
    } else {
        1
    }
}

fn validation_json(result: &ValidationResult) -> ConfigValue {
    ConfigValue::Map(vec![
        ("ok".to_owned(), ConfigValue::Bool(result.ok)),
        (
            "schema_validated".to_owned(),
            ConfigValue::Bool(result.schema_validated),
        ),
        (
            "checked_paths".to_owned(),
            ConfigValue::Int(result.checked_paths as i64),
        ),
        (
            "issues".to_owned(),
            ConfigValue::List(
                result
                    .issues
                    .iter()
                    .map(|issue| {
                        ConfigValue::Map(vec![
                            (
                                "severity".to_owned(),
                                ConfigValue::Str(issue.severity.as_str().to_owned()),
                            ),
                            ("code".to_owned(), ConfigValue::Str(issue.code.clone())),
                            ("path".to_owned(), ConfigValue::Str(issue.path.clone())),
                            (
                                "message".to_owned(),
                                ConfigValue::Str(issue.message.clone()),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn print_get(result: &ConfigGetResult, path: Option<&ConfigPath>, json_mode: bool) -> i32 {
    if json_mode {
        return print_result(&result.to_value(), true, || {});
    }
    if let Some(path) = path {
        println!("{}", value_text(&result.value));
    } else {
        println!("{}", json::to_json_pretty(&result.value));
    }
    if result.redacted {
        eprintln!("[config] 注意：部分 secret 字段已脱敏（[REDACTED]）");
    }
    let _ = path;
    0
}

fn print_events(events: &[atlas_config::events::ConfigEvent], json_mode: bool) {
    for event in events {
        if event.kind == ConfigEventKind::ExternalChanged {
            let line = format!(
                "[config] external change detected: {} ({})",
                event.config_id.as_deref().unwrap_or("?"),
                if event.valid.unwrap_or(false) {
                    "adopted"
                } else {
                    "invalid"
                }
            );
            if json_mode {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
        }
    }
}

/// `atlas-cli config ...` 入口。
pub fn cmd_config(args: &[String]) -> i32 {
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    if sub.is_empty() || sub == "--help" || sub == "-h" || sub == "help" {
        eprintln!("{}", usage());
        return if sub.is_empty() { 2 } else { 0 };
    }
    let value_flags = [
        "--dir",
        "--output",
        "--format",
        "--category",
        "--path",
        "--expected-revision",
        "--revision",
        "--from",
        "--to",
        "--limit",
        "--file",
    ];
    let bool_flags = [
        "--dry-run",
        "--json-value",
        "--raw",
        "--help",
        "-h",
        "--register",
        "--no-register",
        "--restart",
    ];
    let parsed = match parse_args(&args[2..], &value_flags, &bool_flags) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[config] {error}\n{}", usage());
            return 2;
        }
    };
    if parsed.bools.contains("--help") || parsed.bools.contains("-h") {
        eprintln!("{}", usage());
        return 0;
    }
    let json_mode = wants_json(&parsed);
    let workdir = parsed
        .values
        .get("--dir")
        .cloned()
        .unwrap_or_else(|| ".".to_owned());
    let workdir = std::path::PathBuf::from(workdir);
    // 旧 Config：用于读取 config_hub.* 选项与审计保留参数；缺失/非法回退默认。
    let legacy = std::fs::read_to_string(workdir.join("config.yml"))
        .ok()
        .and_then(|text| Config::parse(&text).ok())
        .unwrap_or_default();
    let audit_log = AuditLog::open(&workdir, &legacy);
    let audit = Arc::new(CliAuditSink {
        log: Mutex::new(audit_log),
    });
    let service = match ConfigService::open(&workdir, audit) {
        Ok(service) => service,
        Err(error) => return print_error(&error, json_mode),
    };
    let ctx = ConfigContext::console();
    let result = match sub {
        "discover" => cmd_discover(&service, &ctx, &parsed),
        "list" => cmd_list(&service, &ctx, &parsed),
        "describe" => cmd_describe(&service, &ctx, &parsed),
        "get" => cmd_get(&service, &ctx, &parsed),
        "set" => cmd_set(&service, &ctx, &parsed),
        "patch" => cmd_patch(&service, &ctx, &parsed),
        "validate" => cmd_validate(&service, &ctx, &parsed),
        "diff" => cmd_diff(&service, &ctx, &parsed),
        "history" => cmd_history(&service, &ctx, &parsed),
        "backup" => cmd_backup(&service, &ctx, &parsed),
        "rollback" => cmd_rollback(&service, &ctx, &parsed),
        "reload" => cmd_reload(&service, &ctx, &parsed),
        "apply" => cmd_apply(&service, &ctx, &parsed),
        other => Err(ConfigError::invalid_argument(format!(
            "未知 config 子命令 `{other}`（可用：list/describe/get/set/patch/validate/diff/history/backup/rollback）"
        ))),
    };
    match result {
        Ok(code) => {
            print_events(&service.drain_events(), json_mode);
            code
        }
        Err(error) => print_error(&error, json_mode),
    }
}

fn apply_human(result: &ConfigApplyResult) {
    println!("config: {}", result.config_id);
    println!("operation: {}", result.operation);
    println!("revision: {}", result.revision);
    if let Some(applied) = result.applied_revision {
        println!("applied_revision: {applied}");
    }
    println!("applied: {}", result.applied);
    println!("apply_state: {}", result.apply_state);
    if result.already_applied {
        println!("already_applied: true");
    }
    if let Some(pending) = &result.pending {
        println!("pending: {pending}");
    }
    if result.restart_required {
        println!("restart_required: true");
    }
    if result.restart_requested {
        println!("restart_requested: true");
    }
    if let Some(strategy) = &result.reload_strategy {
        println!("reload_strategy: {strategy}");
    }
    println!("{}", result.message);
}

fn cmd_discover(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let register = parsed.bools.contains("--register") && !parsed.bools.contains("--no-register");
    let result = service.discover(ctx, register)?;
    let value = result.to_value();
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || discover_human(&result)))
}

fn discover_human(result: &ConfigDiscoveryResult) {
    if let Some(primary) = result.report.primary_component() {
        println!(
            "component: {}{} ({})",
            primary.component.as_str(),
            primary
                .version
                .as_ref()
                .map(|version| format!("@{version}"))
                .unwrap_or_default(),
            primary.confidence.as_str()
        );
    }
    for component in &result.report.components {
        println!(
            "detected: {} ({}){}",
            component.component.as_str(),
            component.confidence.as_str(),
            if component.evidence.is_empty() {
                String::new()
            } else {
                format!(" [{}]", component.evidence.join("; "))
            }
        );
    }
    if result.report.configs.is_empty() {
        println!(
            "(未发现配置；请检查 working_directory / server 目录 / config_hub.discovery.extra_roots)"
        );
    }
    for config in &result.report.configs {
        let registered = result
            .already_registered
            .iter()
            .any(|id| id == config.id.as_str())
            || result
                .newly_registered
                .iter()
                .any(|id| id == config.id.as_str());
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            config.id.as_str(),
            config.root.as_str(),
            config.relative_path,
            config.format,
            if config.known { "known" } else { "unvalidated" },
            if registered {
                "registered"
            } else {
                "not-registered"
            }
        );
    }
    if !result.newly_registered.is_empty() {
        println!("newly_registered: {}", result.newly_registered.join(", "));
    }
    for warning in &result.report.warnings {
        eprintln!("[config] discover warning: {warning}");
    }
}

fn cmd_reload(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let result = service.reload(ctx, id)?;
    let json_mode = wants_json(parsed);
    Ok(print_result(&result.to_value(), json_mode, || {
        apply_human(&result)
    }))
}

fn cmd_apply(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let restart = parsed.bools.contains("--restart");
    let result = service.apply(ctx, id, restart)?;
    let json_mode = wants_json(parsed);
    Ok(print_result(&result.to_value(), json_mode, || {
        apply_human(&result)
    }))
}

type CmdResult = Result<i32, ConfigError>;

fn cmd_list(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let category = parsed.values.get("--category").map(String::as_str);
    let entries = service.list(ctx, category)?;
    let summaries: Vec<ConfigValue> = entries.iter().map(|entry| entry.summary_value()).collect();
    let value = ConfigValue::List(summaries);
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || {
        if entries.is_empty() {
            println!("(无可读配置；若尚未初始化请先运行 atlas-cli init)");
        }
        for entry in &entries {
            println!(
                "{}\t{}\t{}\trev={}\t{}",
                entry.id,
                entry.category,
                entry.format,
                entry.revision,
                entry.status.as_str()
            );
        }
    }))
}

fn cmd_describe(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let entry = service.describe(ctx, id)?;
    let value = entry.description_value();
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || {
        println!("id: {}", entry.id);
        println!("name: {}", entry.name);
        if let Some(description) = &entry.description {
            println!("description: {description}");
        }
        println!("category: {}", entry.category);
        println!("format: {}", entry.format);
        println!("revision: {}", entry.revision);
        println!("status: {}", entry.status.as_str());
        println!("schema_validated: {}", entry.schema.is_some());
        println!(
            "capabilities: {}",
            json::to_json(&entry.capabilities.to_value())
        );
        println!("source: {}", json::to_json(&entry.source_value()));
        if let Some(error) = &entry.last_error {
            println!("last_error: {error}");
        }
    }))
}

fn cmd_get(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let path = match parsed.values.get("--path") {
        Some(raw) => Some(ConfigPath::parse(raw)?),
        None => None,
    };
    let result = service.get(ctx, id, path.as_ref())?;
    let json_mode = wants_json(parsed);
    Ok(print_get(&result, path.as_ref(), json_mode))
}

fn cmd_set(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    if parsed.positionals.len() < 3 {
        return Err(ConfigError::invalid_argument(
            "用法：config set <config_id> <path> <value> [--dry-run] [--expected-revision N]",
        ));
    }
    let id = &parsed.positionals[0];
    let path = ConfigPath::parse(&parsed.positionals[1])?;
    let value = parse_value(parsed, Some(parsed.positionals[2].as_str()))
        .map_err(ConfigError::invalid_argument)?;
    let expected =
        parse_optional_u64(parsed, "--expected-revision").map_err(ConfigError::invalid_argument)?;
    let dry_run = parsed.bools.contains("--dry-run");
    let result = service.set(ctx, id, &path, value, expected, dry_run)?;
    let json_mode = wants_json(parsed);
    Ok(print_result(&result.to_value(), json_mode, || {
        mutation_human(&result)
    }))
}

fn cmd_patch(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let Some(file) = parsed.values.get("--file") else {
        return Err(ConfigError::invalid_argument("缺少 --file patch.json"));
    };
    let text = std::fs::read_to_string(file).map_err(|error| {
        ConfigError::invalid_argument(format!("读取 patch 文件失败 {file}：{error}"))
    })?;
    let value = json::parse_value(&text).map_err(|error| {
        ConfigError::invalid_argument(format!("patch 文件不是合法 JSON：{}", error.message))
    })?;
    let ConfigValue::Map(entries) = value else {
        return Err(ConfigError::invalid_argument(
            "patch 文件必须是 JSON 对象（path -> value）",
        ));
    };
    let mut items = Vec::new();
    for (path_text, value) in entries {
        items.push((ConfigPath::parse(&path_text)?, value));
    }
    if items.is_empty() {
        return Err(ConfigError::invalid_argument("patch 文件为空对象"));
    }
    let expected =
        parse_optional_u64(parsed, "--expected-revision").map_err(ConfigError::invalid_argument)?;
    let dry_run = parsed.bools.contains("--dry-run");
    let result = service.patch(ctx, id, &items, expected, dry_run)?;
    let json_mode = wants_json(parsed);
    Ok(print_result(&result.to_value(), json_mode, || {
        mutation_human(&result)
    }))
}

fn cmd_validate(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let candidate = match parsed.values.get("--file") {
        Some(file) => Some(std::fs::read_to_string(file).map_err(|error| {
            ConfigError::invalid_argument(format!("读取候选文件失败 {file}：{error}"))
        })?),
        None => None,
    };
    let result = service.validate(ctx, id, candidate.as_deref(), None)?;
    let json_mode = wants_json(parsed);
    Ok(print_validation(&result, json_mode))
}

fn cmd_diff(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let from = parse_optional_u64(parsed, "--from").map_err(ConfigError::invalid_argument)?;
    let to = parse_optional_u64(parsed, "--to").map_err(ConfigError::invalid_argument)?;
    let diff = service.diff(ctx, id, from, to)?;
    let value = diff.to_value();
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || {
        println!(
            "config: {} (revision {} -> {})",
            diff.config_id, diff.from_revision, diff.to_revision
        );
        if diff.changed_paths.is_empty() {
            println!("(无差异)");
        } else {
            println!("changed: {}", diff.changed_paths.join(", "));
            println!("{}", json::to_json_pretty(&diff.diff));
        }
    }))
}

fn cmd_history(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let limit =
        match parsed.values.get("--limit") {
            Some(text) => Some(text.parse::<usize>().map_err(|_| {
                ConfigError::invalid_argument(format!("`--limit` 需要正整数：{text}"))
            })?),
            None => None,
        };
    let records = service.history(ctx, id, limit)?;
    let value = ConfigValue::List(records.clone());
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || {
        if records.is_empty() {
            println!("(无历史记录)");
        }
        for record in &records {
            let revision = record_field(record, "revision_after")
                .and_then(ConfigValue::as_i64)
                .unwrap_or(-1);
            let actor = record_field(record, "actor")
                .and_then(ConfigValue::as_str)
                .unwrap_or("?");
            let result = record_field(record, "result")
                .and_then(ConfigValue::as_str)
                .unwrap_or("?");
            let paths = record_field(record, "changed_paths")
                .and_then(ConfigValue::as_list)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(ConfigValue::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            println!("rev={revision}\tactor={actor}\tresult={result}\t{paths}");
        }
    }))
}

fn cmd_backup(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let record = service.backup(ctx, id)?;
    let value = record.to_value();
    let json_mode = wants_json(parsed);
    Ok(print_result(&value, json_mode, || {
        println!(
            "backup: {} (revision {})",
            record.backup_id, record.revision
        );
        println!("path: .atlas/config-hub/{}", record.relative_path);
        println!("size: {}", record.size);
    }))
}

fn cmd_rollback(service: &ConfigService, ctx: &ConfigContext, parsed: &Parsed) -> CmdResult {
    let Some(id) = parsed.positionals.first() else {
        return Err(ConfigError::invalid_argument("缺少 <config_id>"));
    };
    let Some(revision_text) = parsed.values.get("--revision") else {
        return Err(ConfigError::invalid_argument("缺少 --revision N"));
    };
    let revision = revision_text.parse::<u64>().map_err(|_| {
        ConfigError::invalid_argument(format!("`--revision` 需要非负整数：{revision_text}"))
    })?;
    let expected =
        parse_optional_u64(parsed, "--expected-revision").map_err(ConfigError::invalid_argument)?;
    let dry_run = parsed.bools.contains("--dry-run");
    let result = service.rollback(ctx, id, revision, expected, dry_run)?;
    let json_mode = wants_json(parsed);
    Ok(print_result(&result.to_value(), json_mode, || {
        mutation_human(&result)
    }))
}
