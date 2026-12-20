//! FR-SEC-01：审计日志（追加写 + SHA-256 哈希链；轮转/保留期/锚点；校验与导出）。
//!
//! 字段（每条）：时间 `ts`、来源 `source`、原始操作者 `actor`、映射后的权限主体 `principal`、
//! 动作 `action`、目标 `target`、结果 `result`、关联事件 ID `event_id`，以及链字段 `seq`、
//! `prev_hash`、`hash`。
//!
//! 存储：
//! - 活动文件 `<node>/logs/audit.log`（JSONL，一行一条）；轮转片段 `<node>/logs/audit-<首ts>-<末ts>.log`；
//! - `hash = SHA-256(prev_hash + "\n" + canonical_fields_json)`，`prev_hash` 链式指向上一條（首条为
//!   `0`×64 或锚点 `logs/audit.anchor` 中的 `last_hash`）；
//! - `audit.anchor` 记录已清理片段最后的 `seq`/`hash`，使保留期清理后剩余链仍可验证；
//! - 保留期：`audit_retention_days`（默认 30；0=不清理）在启动时清理过期轮转片段；
//! - 单文件上限：`audit_max_file_bytes`（默认 8 MiB；0=不轮转），写前超限即轮转（链跨片段连续）；
//! - 写入失败：不阻塞主流程，`failures` 计数并告警（首次及每 100 次 stderr 提示）；
//! - 导出：`atlas-cli audit export [--format jsonl|csv] [--output FILE] [--since UNIX] [--until UNIX]`；
//!   校验：`atlas-cli audit verify`；查看：`atlas-cli audit tail [--n N]`。
//!
//! 说明：远程动作载荷当前不含模块用户 ID，`actor` 记为 `module`、`principal` 记为 `atlas:module`；
//! 普通远程动作在受理时记入审计（`result=accepted`），执行结果另经 `node.result@v1` 上报（原型限制）；
//! 文件接口动作（`remote.file.read`/`remote.file.write`/`remote.file.upload`，FR-XS-12/FR-XS-25）
//! 每个请求只记一条最终审计：`ok`/`error`/`denied`（越权/敏感/超限拒绝记 `denied`），不另记 `accepted`。

use atlas_core::config::{Config, ConfigValue};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::link::InboundAction;
use crate::storage::unix_now;

/// 审计条目（含链字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub seq: u64,
    pub ts: u64,
    pub source: String,
    pub actor: String,
    pub principal: String,
    pub action: String,
    pub target: String,
    pub result: String,
    pub event_id: String,
    /// 链路追踪 ID（FR-OPS-08；仅跨服消息/远程动作可能非空；旧条目为空）。
    pub trace_id: String,
    pub prev_hash: String,
    pub hash: String,
}

/// 校验结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub ok: bool,
    pub entries: usize,
    pub segments: usize,
    pub errors: Vec<String>,
}

/// 审计日志句柄（单写者：节点主循环）。
pub struct AuditLog {
    logs_dir: PathBuf,
    active_path: PathBuf,
    expected_prev: String,
    next_seq: u64,
    max_file_bytes: u64,
    retention_days: u64,
    pub failures: u64,
    pub written: u64,
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn zero_hash() -> String {
    "0".repeat(64)
}

/// 活动文件/片段文件枚举：返回 `(segments, anchor)`；segments 按首时间排序（不含活动文件）。
pub fn list_segments(logs_dir: &Path) -> Vec<PathBuf> {
    let mut segments: Vec<(u64, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("audit-") || !name.ends_with(".log") {
            continue;
        }
        let middle = &name["audit-".len()..name.len() - ".log".len()];
        let start = middle
            .split('-')
            .next()
            .and_then(|text| text.parse::<u64>().ok())
            .unwrap_or(0);
        segments.push((start, path));
    }
    segments.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    segments.into_iter().map(|(_, path)| path).collect()
}

/// 读取锚点 `(last_seq, last_hash)`。
pub fn read_anchor(logs_dir: &Path) -> Option<(u64, String)> {
    let text = std::fs::read_to_string(logs_dir.join("audit.anchor")).ok()?;
    let value = atlas_plugin::json::parse_json(&text).ok()?;
    let seq = value
        .as_map()?
        .iter()
        .find(|(key, _)| key == "last_seq")
        .and_then(|(_, value)| value.as_i64())? as u64;
    let hash = value
        .as_map()?
        .iter()
        .find(|(key, _)| key == "last_hash")
        .and_then(|(_, value)| value.as_str())?
        .to_owned();
    Some((seq, hash))
}

fn write_anchor(logs_dir: &Path, last_seq: u64, last_hash: &str) -> std::io::Result<()> {
    let value = ConfigValue::Map(vec![
        ("last_seq".to_owned(), ConfigValue::Int(last_seq as i64)),
        (
            "last_hash".to_owned(),
            ConfigValue::Str(last_hash.to_owned()),
        ),
    ]);
    std::fs::write(
        logs_dir.join("audit.anchor"),
        atlas_plugin::json::to_json(&value),
    )
}

#[allow(clippy::too_many_arguments)]
fn canonical_fields(
    seq: u64,
    ts: u64,
    source: &str,
    actor: &str,
    principal: &str,
    action: &str,
    target: &str,
    result: &str,
    event_id: &str,
    trace_id: &str,
    prev_hash: &str,
) -> String {
    let mut entries = vec![
        ("seq".to_owned(), ConfigValue::Int(seq as i64)),
        ("ts".to_owned(), ConfigValue::Int(ts as i64)),
        ("source".to_owned(), ConfigValue::Str(source.to_owned())),
        ("actor".to_owned(), ConfigValue::Str(actor.to_owned())),
        (
            "principal".to_owned(),
            ConfigValue::Str(principal.to_owned()),
        ),
        ("action".to_owned(), ConfigValue::Str(action.to_owned())),
        ("target".to_owned(), ConfigValue::Str(target.to_owned())),
        ("result".to_owned(), ConfigValue::Str(result.to_owned())),
        ("event_id".to_owned(), ConfigValue::Str(event_id.to_owned())),
    ];
    // 仅非空 trace_id 写入（保持与历史审计日志的哈希兼容：旧条目无 trace_id 字段）。
    if !trace_id.is_empty() {
        entries.push(("trace_id".to_owned(), ConfigValue::Str(trace_id.to_owned())));
    }
    entries.push((
        "prev_hash".to_owned(),
        ConfigValue::Str(prev_hash.to_owned()),
    ));
    atlas_plugin::json::to_json(&ConfigValue::Map(entries))
}

fn entry_hash(prev_hash: &str, body: &str) -> String {
    sha256_hex(&format!("{prev_hash}\n{body}"))
}

/// 从 `logs_dir` 解析全部条目（片段按顺序 + 活动文件）；解析失败的行跳过并返回错误列表。
pub fn read_entries_with_errors(logs_dir: &Path) -> (Vec<AuditEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut paths = list_segments(logs_dir);
    paths.push(logs_dir.join("audit.log"));
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match parse_entry(line) {
                Some(entry) => entries.push(entry),
                None => errors.push(format!("{}:{}: 无法解析审计行", path.display(), index + 1)),
            }
        }
    }
    (entries, errors)
}

/// 解析 JSONL 审计行（校验字段齐全）。
pub fn parse_entry(line: &str) -> Option<AuditEntry> {
    let value = atlas_plugin::json::parse_json(line).ok()?;
    let map = value.as_map()?;
    let field = |name: &str| -> Option<&ConfigValue> {
        map.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let int_field = |name: &str| -> Option<u64> {
        field(name)
            .and_then(|value| value.as_i64())
            .filter(|value| *value >= 0)
            .map(|value| value as u64)
    };
    let str_field = |name: &str| -> Option<String> {
        field(name)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    Some(AuditEntry {
        seq: int_field("seq")?,
        ts: int_field("ts")?,
        source: str_field("source")?,
        actor: str_field("actor")?,
        principal: str_field("principal")?,
        action: str_field("action")?,
        target: str_field("target")?,
        result: str_field("result")?,
        event_id: str_field("event_id")?,
        trace_id: str_field("trace_id").unwrap_or_default(),
        prev_hash: str_field("prev_hash")?,
        hash: str_field("hash")?,
    })
}

impl AuditLog {
    /// 打开/初始化审计日志（清理过期片段、加载链尾与锚点）；IO 异常时告警但不阻塞启动。
    pub fn open(workdir: &Path, config: &Config) -> Self {
        let logs_dir = workdir.join("logs");
        let active_path = logs_dir.join("audit.log");
        let max_file_bytes = match config.get("audit_max_file_bytes") {
            Some(ConfigValue::Int(value)) if *value >= 0 => *value as u64,
            Some(ConfigValue::Str(text)) => text.trim().parse::<u64>().unwrap_or(8 * 1024 * 1024),
            _ => 8 * 1024 * 1024,
        };
        let retention_days = match config.get("audit_retention_days") {
            Some(ConfigValue::Int(value)) if *value >= 0 => *value as u64,
            Some(ConfigValue::Str(text)) => text.trim().parse::<u64>().unwrap_or(30),
            _ => 30,
        };
        let mut log = Self {
            logs_dir,
            active_path,
            expected_prev: zero_hash(),
            next_seq: 0,
            max_file_bytes,
            retention_days,
            failures: 0,
            written: 0,
        };
        if let Err(error) = log.initialize() {
            log.warn(&format!("初始化审计日志失败：{error}"));
        }
        log
    }

    fn initialize(&mut self) -> Result<(), String> {
        std::fs::create_dir_all(&self.logs_dir)
            .map_err(|error| format!("创建 {} 失败：{error}", self.logs_dir.display()))?;
        // 保留期：清理过期轮转片段，并用锚点保持链可验证。
        self.prune_expired_segments()?;
        let (entries, errors) = read_entries_with_errors(&self.logs_dir);
        for error in errors.iter().take(3) {
            self.warn(error);
        }
        if let Some(last) = entries.last() {
            self.expected_prev = last.hash.clone();
            self.next_seq = last.seq + 1;
        } else if let Some((seq, hash)) = read_anchor(&self.logs_dir) {
            self.expected_prev = hash;
            self.next_seq = seq.saturating_add(1);
        }
        if !self.active_path.exists() {
            // 不预创建空文件；首次写入时创建。
        }
        Ok(())
    }

    /// 清理过期轮转片段（按末条时间戳；更新锚点）。
    pub fn prune_expired_segments(&mut self) -> Result<usize, String> {
        if self.retention_days == 0 {
            return Ok(0);
        }
        let now = unix_now();
        let cutoff = now.saturating_sub(self.retention_days.saturating_mul(86_400));
        let mut removed = 0usize;
        for segment in list_segments(&self.logs_dir) {
            let Ok(text) = std::fs::read_to_string(&segment) else {
                continue;
            };
            let mut last: Option<AuditEntry> = None;
            let mut all = true;
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                match parse_entry(line) {
                    Some(entry) => last = Some(entry),
                    None => {
                        all = false;
                        break;
                    }
                }
            }
            let (Some(last), true) = (last, all) else {
                continue;
            };
            if last.ts < cutoff {
                if let Err(error) = std::fs::remove_file(&segment) {
                    return Err(format!(
                        "删除过期审计片段 {} 失败：{error}",
                        segment.display()
                    ));
                }
                // 锚点记录被清理片段的链尾，使剩余片段可校验。
                write_anchor(&self.logs_dir, last.seq, &last.hash)
                    .map_err(|error| format!("写入审计锚点失败：{error}"))?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn warn(&self, message: &str) {
        eprintln!(
            "[MCDR] 审计写入失败（累计 {} 次，不阻塞主流程）：{message}",
            self.failures
        );
    }

    /// 追加一条审计（时间 = 当前 Unix 秒；无 trace_id）；失败不阻塞主流程，计数并告警。
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        source: &str,
        actor: &str,
        principal: &str,
        action: &str,
        target: &str,
        result: &str,
        event_id: &str,
    ) {
        self.record_traced(
            source, actor, principal, action, target, result, event_id, "",
        );
    }

    /// 追加一条带链路追踪 ID 的审计（FR-OPS-08）；失败不阻塞主流程。
    #[allow(clippy::too_many_arguments)]
    pub fn record_traced(
        &mut self,
        source: &str,
        actor: &str,
        principal: &str,
        action: &str,
        target: &str,
        result: &str,
        event_id: &str,
        trace_id: &str,
    ) {
        self.record_at_traced(
            unix_now(),
            source,
            actor,
            principal,
            action,
            target,
            result,
            event_id,
            trace_id,
        );
    }

    /// 以指定时间追加（测试/回放用；无 trace_id）。
    #[allow(clippy::too_many_arguments, dead_code)]
    pub fn record_at(
        &mut self,
        ts: u64,
        source: &str,
        actor: &str,
        principal: &str,
        action: &str,
        target: &str,
        result: &str,
        event_id: &str,
    ) {
        self.record_at_traced(
            ts, source, actor, principal, action, target, result, event_id, "",
        );
    }

    /// 以指定时间/Trace ID 追加（测试/回放用）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_at_traced(
        &mut self,
        ts: u64,
        source: &str,
        actor: &str,
        principal: &str,
        action: &str,
        target: &str,
        result: &str,
        event_id: &str,
        trace_id: &str,
    ) {
        if let Err(error) = self.try_append(
            ts, source, actor, principal, action, target, result, event_id, trace_id,
        ) {
            self.failures += 1;
            if self.failures == 1 || self.failures % 100 == 0 {
                self.warn(&error);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_append(
        &mut self,
        ts: u64,
        source: &str,
        actor: &str,
        principal: &str,
        action: &str,
        target: &str,
        result: &str,
        event_id: &str,
        trace_id: &str,
    ) -> Result<(), String> {
        std::fs::create_dir_all(&self.logs_dir)
            .map_err(|error| format!("创建 {} 失败：{error}", self.logs_dir.display()))?;
        // 超限轮转（写前）：把活动文件改名为片段，链尾保持不变。
        if self.max_file_bytes > 0 {
            if let Ok(metadata) = std::fs::metadata(&self.active_path) {
                if metadata.len() >= self.max_file_bytes && metadata.len() > 0 {
                    self.rotate_active()?;
                }
            }
        }
        let seq = self.next_seq;
        let prev_hash = self.expected_prev.clone();
        let body = canonical_fields(
            seq, ts, source, actor, principal, action, target, result, event_id, trace_id,
            &prev_hash,
        );
        let hash = entry_hash(&prev_hash, &body);
        let line = format!(
            "{},\"hash\":\"{}\"}}",
            body.strip_suffix('}').unwrap_or(&body),
            hash
        );
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.active_path)
            .map_err(|error| format!("打开 {} 失败：{error}", self.active_path.display()))?;
        writeln!(file, "{line}").map_err(|error| format!("写入审计日志失败：{error}"))?;
        file.flush()
            .map_err(|error| format!("刷新审计日志失败：{error}"))?;
        self.expected_prev = hash;
        self.next_seq = seq + 1;
        self.written += 1;
        Ok(())
    }

    fn rotate_active(&mut self) -> Result<(), String> {
        let text = std::fs::read_to_string(&self.active_path)
            .map_err(|error| format!("读取活动审计日志失败：{error}"))?;
        let entries: Vec<AuditEntry> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(parse_entry)
            .collect();
        let (Some(first), Some(last)) = (entries.first(), entries.last()) else {
            return Ok(());
        };
        let mut target = self
            .logs_dir
            .join(format!("audit-{}-{}.log", first.ts, last.ts));
        let mut suffix = 1u32;
        while target.exists() {
            target = self
                .logs_dir
                .join(format!("audit-{}-{}-{suffix}.log", first.ts, last.ts));
            suffix += 1;
        }
        std::fs::rename(&self.active_path, &target)
            .map_err(|error| format!("轮转审计日志失败：{error}"))?;
        Ok(())
    }
}

/// 校验审计链：返回首个/全部错误。
pub fn verify(logs_dir: &Path) -> VerifyReport {
    let mut report = VerifyReport::default();
    let (anchor_seq, anchor_hash) = match read_anchor(logs_dir) {
        Some((seq, hash)) => (Some(seq), Some(hash)),
        None => (None, None),
    };
    let mut expected_prev = anchor_hash.clone().unwrap_or_else(zero_hash);
    let mut expected_seq = anchor_seq.map(|seq| seq + 1).unwrap_or(0);
    let mut paths = list_segments(logs_dir);
    paths.push(logs_dir.join("audit.log"));
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        report.segments += 1;
        for (index, line) in lines.iter().enumerate() {
            let Some(entry) = parse_entry(line) else {
                report
                    .errors
                    .push(format!("{}:{}: 无法解析审计行", path.display(), index + 1));
                continue;
            };
            report.entries += 1;
            if entry.prev_hash != expected_prev {
                report.errors.push(format!(
                    "{}:{}: prev_hash 不连续（期望 {}…，得到 {}…）",
                    path.display(),
                    index + 1,
                    &expected_prev[..8.min(expected_prev.len())],
                    &entry.prev_hash[..8.min(entry.prev_hash.len())]
                ));
            }
            if entry.seq != expected_seq {
                report.errors.push(format!(
                    "{}:{}: seq 不连续（期望 {expected_seq}，得到 {}）",
                    path.display(),
                    index + 1,
                    entry.seq
                ));
            }
            let body = canonical_fields(
                entry.seq,
                entry.ts,
                &entry.source,
                &entry.actor,
                &entry.principal,
                &entry.action,
                &entry.target,
                &entry.result,
                &entry.event_id,
                &entry.trace_id,
                &entry.prev_hash,
            );
            let expected_hash = entry_hash(&entry.prev_hash, &body);
            if entry.hash != expected_hash {
                report.errors.push(format!(
                    "{}:{}: 哈希不匹配（条目被篡改？）",
                    path.display(),
                    index + 1
                ));
            }
            expected_prev = entry.hash.clone();
            expected_seq = entry.seq + 1;
        }
    }
    report.ok = report.errors.is_empty();
    report
}

/// 读取审计条目（可按时间过滤；`since`/`until` 为 Unix 秒，闭区间）。
pub fn read_entries(
    workdir: &Path,
    since: Option<u64>,
    until: Option<u64>,
) -> (Vec<AuditEntry>, Vec<String>) {
    let logs_dir = workdir.join("logs");
    let (mut entries, errors) = read_entries_with_errors(&logs_dir);
    entries.retain(|entry| {
        since.is_none_or(|since| entry.ts >= since) && until.is_none_or(|until| entry.ts <= until)
    });
    (entries, errors)
}

fn csv_escape(text: &str) -> String {
    if text.contains(',') || text.contains('"') || text.contains('\n') || text.contains('\r') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

/// 导出：JSONL 或 CSV（含表头）。
pub fn render_export(entries: &[AuditEntry], format: &str) -> Result<String, String> {
    match format {
        "jsonl" => {
            let mut out = String::new();
            for entry in entries {
                let body = canonical_fields(
                    entry.seq,
                    entry.ts,
                    &entry.source,
                    &entry.actor,
                    &entry.principal,
                    &entry.action,
                    &entry.target,
                    &entry.result,
                    &entry.event_id,
                    &entry.trace_id,
                    &entry.prev_hash,
                );
                out.push_str(&format!(
                    "{},\"hash\":\"{}\"}}\n",
                    body.strip_suffix('}').unwrap_or(&body),
                    entry.hash
                ));
            }
            Ok(out)
        }
        "csv" => {
            let mut out = String::from(
                "seq,ts,source,actor,principal,action,target,result,event_id,trace_id,prev_hash,hash\n",
            );
            for entry in entries {
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{},{},{}\n",
                    entry.seq,
                    entry.ts,
                    csv_escape(&entry.source),
                    csv_escape(&entry.actor),
                    csv_escape(&entry.principal),
                    csv_escape(&entry.action),
                    csv_escape(&entry.target),
                    csv_escape(&entry.result),
                    csv_escape(&entry.event_id),
                    csv_escape(&entry.trace_id),
                    csv_escape(&entry.prev_hash),
                    csv_escape(&entry.hash),
                ));
            }
            Ok(out)
        }
        other => Err(format!("不支持的导出格式 `{other}`（可选：jsonl / csv）")),
    }
}

/// 控制台命令结果启发式：消息含失败/错误/未知/权限不足/无法/拒绝 → `error`，否则 `ok`。
pub fn console_result(messages: &[String]) -> &'static str {
    for message in messages {
        for needle in ["失败", "错误", "未知", "权限不足", "无法", "拒绝", "未找到"]
        {
            if message.contains(needle) {
                return "error";
            }
        }
    }
    "ok"
}

/// 远程动作 → 审计 `(action, target, event_id, trace_id)`；跨服消息使用载荷中的 trace_id
/// （缺省回退 event_id），其余远程动作以 event_id 作为 trace_id（模块可据此串到节点侧；FR-OPS-08）。
pub fn describe_inbound(action: &InboundAction) -> (&'static str, String, String, String) {
    match action {
        InboundAction::ConsoleCommand { event_id, command } => (
            "remote.console.command",
            command.clone(),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::ServerControl { event_id, action } => (
            "remote.server.control",
            action.clone(),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::Reload { event_id, target } => (
            "remote.reload",
            target.clone(),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::Query {
            event_id,
            kind,
            plugin_id,
        } => (
            "remote.query",
            match plugin_id {
                Some(plugin_id) => format!("{kind}:{plugin_id}"),
                None => kind.clone(),
            },
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::PermApply { event_id, .. } => (
            "remote.perm.apply",
            "permission payload".to_owned(),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::PlayerObserve {
            event_id,
            action,
            player,
            ..
        } => (
            "remote.player.observe",
            match player {
                Some(player) => format!("{action}:{player}"),
                None => action.clone(),
            },
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::BridgeMessage {
            event_id,
            message,
            trace_id,
        } => (
            "remote.bridge.message",
            message.chars().take(120).collect(),
            event_id.clone(),
            trace_id.clone().unwrap_or_else(|| event_id.clone()),
        ),
        InboundAction::FileRead { event_id, payload } => (
            "remote.file.read",
            crate::file_interface::describe_payload_target(payload, "read"),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::FileWrite { event_id, payload } => (
            "remote.file.write",
            crate::file_interface::describe_payload_target(payload, "write"),
            event_id.clone(),
            event_id.clone(),
        ),
        InboundAction::FileUpload { event_id, payload } => (
            "remote.file.upload",
            crate::file_interface::describe_payload_target(payload, "upload"),
            event_id.clone(),
            event_id.clone(),
        ),
    }
}

/// 跨服消息的节点日志行（FR-OPS-08：trace_id 存在时记录同一 ID）。
pub fn bridge_log_line(message: &str, trace_id: Option<&str>) -> String {
    match trace_id {
        Some(trace) if !trace.is_empty() => format!("[bridge] {message} (trace_id={trace})"),
        _ => format!("[bridge] {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workdir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-audit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(extra: &str) -> Config {
        Config::parse(extra).unwrap()
    }

    #[test]
    fn append_chain_verify_and_tamper_detection() {
        let workdir = temp_workdir("chain");
        let mut log = AuditLog::open(&workdir, &config("audit_retention_days: 30\n"));
        log.record_at(
            100,
            "console",
            "console",
            "console",
            "console.command",
            "!!atlas status",
            "ok",
            "",
        );
        log.record_at(
            101,
            "remote",
            "module",
            "atlas:module",
            "remote.reload",
            "config",
            "accepted",
            "ev-1",
        );
        log.record_at(
            102,
            "console",
            "console",
            "console",
            "console.command",
            "!!atlas plugin load x",
            "error",
            "",
        );
        assert_eq!(log.written, 3);
        assert_eq!(log.failures, 0);
        let report = verify(&workdir.join("logs"));
        assert!(report.ok, "{report:?}");
        assert_eq!(report.entries, 3);
        assert_eq!(report.segments, 1);

        // 篡改字段 → 校验失败。
        let path = workdir.join("logs").join("audit.log");
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replacen("atlas:module", "atlas:owner", 1);
        std::fs::write(&path, tampered).unwrap();
        let report = verify(&workdir.join("logs"));
        assert!(!report.ok, "{report:?}");
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("哈希不匹配")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn rotation_retention_and_anchor_verify() {
        let workdir = temp_workdir("rotate");
        // 每写一条即轮转（max_file_bytes=1）。
        let mut log = AuditLog::open(
            &workdir,
            &config("audit_max_file_bytes: 1\naudit_retention_days: 0\n"),
        );
        log.record_at(
            1_000,
            "console",
            "console",
            "console",
            "console.command",
            "a",
            "ok",
            "",
        );
        log.record_at(
            1_001,
            "console",
            "console",
            "console",
            "console.command",
            "b",
            "ok",
            "",
        );
        log.record_at(
            1_002,
            "console",
            "console",
            "console",
            "console.command",
            "c",
            "ok",
            "",
        );
        // 轮转后活动文件仅剩最后一条，片段为前两条（可能各自成段）。
        let segments = list_segments(&workdir.join("logs"));
        assert!(!segments.is_empty(), "expected rotated segments");
        let report = verify(&workdir.join("logs"));
        assert!(report.ok, "{report:?}");
        assert_eq!(report.entries, 3);
        assert!(report.segments >= 2, "{report:?}");
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn export_formats_and_inbound_describe() {
        let workdir = temp_workdir("export");
        let mut log = AuditLog::open(&workdir, &config("audit_retention_days: 30\n"));
        log.record_at(
            200,
            "console",
            "console",
            "console",
            "console.command",
            "!!atlas, plugin \"x\"",
            "ok",
            "",
        );
        log.record_at(
            201,
            "remote",
            "module",
            "atlas:module",
            "remote.reload",
            "all",
            "accepted",
            "ev-9",
        );
        let (entries, errors) = read_entries(&workdir, Some(201), None);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].event_id, "ev-9");
        let (entries, _) = read_entries(&workdir, None, None);
        let jsonl = render_export(&entries, "jsonl").unwrap();
        assert!(jsonl.contains("\"action\":\"console.command\""), "{jsonl}");
        let csv = render_export(&entries, "csv").unwrap();
        assert!(
            csv.starts_with(
                "seq,ts,source,actor,principal,action,target,result,event_id,trace_id,prev_hash,hash"
            ),
            "{csv}"
        );
        assert!(csv.contains("\"!!atlas, plugin \"\"x\"\"\""), "{csv}");
        assert!(render_export(&entries, "xml").is_err());
        let action = InboundAction::Reload {
            event_id: "e1".to_owned(),
            target: "config".to_owned(),
        };
        let (name, target, event_id, trace_id) = describe_inbound(&action);
        assert_eq!(name, "remote.reload");
        assert_eq!(target, "config");
        assert_eq!(event_id, "e1");
        assert_eq!(trace_id, "e1");
        assert_eq!(console_result(&["[MCDR] 权限不足：x".to_owned()]), "error");
        assert_eq!(console_result(&["[MCDR] ok".to_owned()]), "ok");
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn trace_id_roundtrip_legacy_compat_and_bridge_log() {
        let workdir = temp_workdir("trace");
        let mut log = AuditLog::open(&workdir, &config("audit_retention_days: 30\n"));
        // 无 trace 条目：与旧格式一致（不写 trace_id 字段），且可校验。
        log.record_at(
            300,
            "console",
            "console",
            "console",
            "console.command",
            "!!atlas status",
            "ok",
            "",
        );
        // 带 trace 条目：写入 trace_id 并参与哈希。
        log.record_at_traced(
            301,
            "remote",
            "module",
            "atlas:module",
            "remote.bridge.message",
            "hello cross-server",
            "accepted",
            "ev-bridge-1",
            "trace-abc-123",
        );
        let text = std::fs::read_to_string(workdir.join("logs").join("audit.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines[0].contains("\"trace_id\""), "{}", lines[0]);
        assert!(
            lines[1].contains("\"trace_id\":\"trace-abc-123\""),
            "{}",
            lines[1]
        );
        let report = verify(&workdir.join("logs"));
        assert!(report.ok, "{report:?}");
        let (entries, _) = read_entries(&workdir, None, None);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].trace_id, "");
        assert_eq!(entries[1].trace_id, "trace-abc-123");
        assert_eq!(entries[1].event_id, "ev-bridge-1");
        let jsonl = render_export(&entries, "jsonl").unwrap();
        assert!(jsonl.contains("\"trace_id\":\"trace-abc-123\""), "{jsonl}");
        let csv = render_export(&entries, "csv").unwrap();
        assert!(csv.contains("trace-abc-123"), "{csv}");
        // 跨服消息日志行带同一 trace_id；无 trace 保持原格式。
        assert_eq!(
            bridge_log_line("hello cross-server", Some("trace-abc-123")),
            "[bridge] hello cross-server (trace_id=trace-abc-123)"
        );
        assert_eq!(bridge_log_line("hello", None), "[bridge] hello");
        // 跨服动作描述：trace 优先载荷 trace_id；缺省回退 event_id。
        let bridge = InboundAction::BridgeMessage {
            event_id: "ev-1".to_owned(),
            message: "hi".to_owned(),
            trace_id: Some("tr-9".to_owned()),
        };
        let (action, _, event_id, trace_id) = describe_inbound(&bridge);
        assert_eq!(action, "remote.bridge.message");
        assert_eq!(event_id, "ev-1");
        assert_eq!(trace_id, "tr-9");
        let bridge_no_trace = InboundAction::BridgeMessage {
            event_id: "ev-2".to_owned(),
            message: "hi".to_owned(),
            trace_id: None,
        };
        let (_, _, _, trace_id) = describe_inbound(&bridge_no_trace);
        assert_eq!(trace_id, "ev-2");
        let _ = std::fs::remove_dir_all(&workdir);
    }
}
