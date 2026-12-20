//! FR-XS-12（M1 读写与分片上传）+ FR-XS-25（文件接口限流复用）：节点受限目录文件接口。
//!
//! ## 协议（节点侧原型；架构未定义具体下行字段，按既有 downlink 约定定义）
//!
//! - `file.read@v1`（读/列目录；能力 `file.read@1`）→ 响应 `query.answer@v1`（`component=file`）：
//!   载荷 `{ "op": "list" | "read", "path": "...", "offset"?: u64, "length"?: u64 }`；
//!   - `list`：`kind=file_list`，`data` 含 `path`、`entries`（`[{name, kind, size?, sensitivity}]`，
//!     按名称排序，跳过引擎临时文件 `.atlas-upload-*`/`.atlas-write-*`，最多 1000 项并置 `truncated`）；
//!   - `read`：`kind=file_read`，`data` 含 `path`、`offset`、`length`（实际读取字节数）、`size`、
//!     `eof`、`sensitivity`、`data`（CBOR bytes，≤ `max_read_bytes`）。
//! - `file.write@v1`（原子写；能力 `file.write@1`）→ 响应 `node.result@v1`（`component=file`）：
//!   载荷 `{ "path": "...", "data": <bytes>, "create_dirs"?: bool（默认 true） }`；先写同目录临时文件
//!   `.atlas-write-*` 并 `sync_all`，再 `rename` 原子替换（不产生半写文件）；`data` ≤ `max_write_bytes`。
//! - `file.upload@v1`（分片上传；能力 `file.upload@1`）→ 响应 `node.result@v1`（`component=file`）：
//!   载荷 `{ "op": "begin"|"chunk"|"finish"|"abort", "upload_id": "<[A-Za-z0-9_-]{1,64}>", ... }`；
//!   - `begin`：需 `path`、`total_size`（≤ `max_upload_bytes`）；创建同目录临时文件 `.atlas-upload-<id>.part`；
//!     活跃上传会话数达到 `max_concurrent`（>0 时）拒绝（`NP.file.upload_limit`）；
//!   - `chunk`：需 `offset`（必须等于已接收字节数，顺序写）、`data`（≤ `chunk_size`）；
//!   - `finish`：已接收字节数必须等于 `total_size`；`sync_all` 后 `rename` 原子替换目标；
//!   - `abort`：删除临时文件与会话。
//!
//! ## 白名单与敏感分级（FR-XS-12 / FR-XS-25）
//!
//! - 配置 `file_interface.*`：`enabled`（默认 true）、`allowed_roots`（节点侧白名单；绝对路径或相对
//!   `<workdir>`；空 = 全部拒绝；仅当启用且至少一个根目录存在时，Hello 才上报 `file.read@1`/
//!   `file.write@1`/`file.upload@1`）、`max_read_bytes`（默认 512 KiB，夹取 1–512 KiB）、
//!   `max_write_bytes`（默认 512 KiB，夹取 1–512 KiB）、`chunk_size`（默认 256 KiB，夹取 1–512 KiB；
//!   三者 ≤ 512 KiB 以适配协议 1 MB 单帧上限）、`max_upload_bytes`（默认 64 MiB）、`max_concurrent`
//!   （活跃上传会话上限，默认 2；0=不限）、`upload_idle_timeout_seconds`（默认 600；超时清理临时文件）。
//! - 路径解析：相对路径基于 `<workdir>`；先做词法规范化（处理 `.`/`..`），再对存在部分 `canonicalize`
//!   （解析符号链接）并拼接不存在后缀；最终必须落在某个规范化白名单根目录下（否则 `NP.file.outside_whitelist`）。
//! - 敏感分级：`secret` = `.atlas/keys/` 下任意文件、`node.key`、`.env*`、`id_rsa*`/`id_ed25519*`、
//!   密钥/凭据扩展名（`key`/`pem`/`p12`/`pfx`/`jks`/`keystore`/`secret`）或名称含 `secret`/`credential`/
//!   `password`/`token` 的文件 → 读/写/上传一律拒绝（`NP.file.sensitive_denied`，审计 `denied`）；
//!   `sensitive` = 常见配置/文本扩展名（`yml/yaml/properties/json/toml/ini/conf/cfg/xml`）→ 允许读写，
//!   但响应/列表标记 `sensitivity="sensitive"`；其余 `normal`。
//! - 权限：模块侧权限组 ∩ 节点白名单由模块侧 + 节点白名单共同保证；节点只强制白名单硬边界与敏感规则。
//! - 审计：每条文件请求在主循环记一条审计（`remote.file.read`/`remote.file.write`/`remote.file.upload`，
//!   `result=ok|error|denied`）；越权/敏感/超限拒绝均记 `denied`；不另发 accepted 记录。
//! - FR-XS-25：文件请求与其他远程动作共用 `remote_limits`（按来源令牌桶 + 并发上限）；超限由主循环在受理前
//!   拒绝并写审计 `denied` + `node.result@v1`（`NP.limit.*`），不进入本模块。
//! - 限制：不提供删除/重命名/移动操作（需求操作集合为列目录、读取、写入、分片上传）；写入/上传会覆盖
//!   同路径已有文件（原子替换），是否允许覆盖由模块侧授权与白名单范围共同约束。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use atlas_core::config::{Config, ConfigValue};
use atlas_link::cbor::Cbor;

use crate::link::{QueryAnswer, ResultReport};
use crate::storage::{config_bool, config_u64};

pub const DEFAULT_MAX_READ_BYTES: u64 = 512 * 1024;
pub const DEFAULT_MAX_WRITE_BYTES: u64 = 512 * 1024;
pub const DEFAULT_CHUNK_SIZE: u64 = 256 * 1024;
pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_UPLOADS: u64 = 2;
pub const DEFAULT_UPLOAD_IDLE_TIMEOUT_SECONDS: u64 = 600;
/// 单次列目录最多返回条目数（超出置 `truncated=true`；避免响应超过帧上限）。
pub const MAX_LIST_ENTRIES: usize = 1000;
/// 请求路径最大字节数。
const MAX_PATH_BYTES: usize = 4096;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 文件接口配置（`config.yml` 的 `file_interface.*`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInterfaceOptions {
    pub enabled: bool,
    /// 规范化后的白名单根目录（绝对路径；相对 `<workdir>` 的配置已解析）。
    pub allowed_roots: Vec<PathBuf>,
    pub max_read_bytes: u64,
    pub max_write_bytes: u64,
    pub chunk_size: u64,
    pub max_upload_bytes: u64,
    pub max_concurrent_uploads: u64,
    pub upload_idle_timeout_seconds: u64,
}

impl Default for FileInterfaceOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_roots: Vec::new(),
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_write_bytes: DEFAULT_MAX_WRITE_BYTES,
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            max_concurrent_uploads: DEFAULT_MAX_CONCURRENT_UPLOADS,
            upload_idle_timeout_seconds: DEFAULT_UPLOAD_IDLE_TIMEOUT_SECONDS,
        }
    }
}

impl FileInterfaceOptions {
    /// 从 `config.yml` 读取 `file_interface.*`；缺失/非法回退默认；白名单根目录解析为规范化绝对路径
    /// （不存在的根目录忽略并告警；空 = 全部拒绝）。
    pub fn from_config(config: &Config, workdir: &Path) -> Self {
        let defaults = Self::default();
        let enabled = config_bool(config, "file_interface.enabled", defaults.enabled)
            .unwrap_or(defaults.enabled);
        let mut roots = Vec::new();
        let raw_roots: Vec<String> = match config.get("file_interface.allowed_roots") {
            Some(ConfigValue::List(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(|text| text.trim().to_owned()))
                .filter(|text| !text.is_empty())
                .collect(),
            Some(ConfigValue::Str(text)) => text
                .split(',')
                .map(|part| part.trim().to_owned())
                .filter(|part| !part.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        for raw in raw_roots {
            let path = Path::new(&raw);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                workdir.join(path)
            };
            match std::fs::canonicalize(&absolute) {
                Ok(canonical) if canonical.is_dir() => {
                    if !roots.contains(&canonical) {
                        roots.push(canonical);
                    }
                }
                Ok(_) => eprintln!(
                    "[file-interface] 白名单根目录不是目录，已忽略：{}",
                    absolute.display()
                ),
                Err(error) => eprintln!(
                    "[file-interface] 白名单根目录不可访问，已忽略：{}（{error}）",
                    absolute.display()
                ),
            }
        }
        let clamp = |value: u64, default: u64, min: u64, max: u64| -> u64 {
            if value == 0 && default != 0 && min > 0 {
                default
            } else {
                value.clamp(min, max)
            }
        };
        // 单次读/写/分片载荷须能放入单帧（协议帧载荷上限 1 MB）；上限夹到 512 KiB 留出信封余量。
        Self {
            enabled,
            allowed_roots: roots,
            max_read_bytes: clamp(
                config_u64(
                    config,
                    "file_interface.max_read_bytes",
                    defaults.max_read_bytes,
                )
                .unwrap_or(defaults.max_read_bytes),
                defaults.max_read_bytes,
                1,
                512 * 1024,
            ),
            max_write_bytes: clamp(
                config_u64(
                    config,
                    "file_interface.max_write_bytes",
                    defaults.max_write_bytes,
                )
                .unwrap_or(defaults.max_write_bytes),
                defaults.max_write_bytes,
                1,
                512 * 1024,
            ),
            chunk_size: clamp(
                config_u64(config, "file_interface.chunk_size", defaults.chunk_size)
                    .unwrap_or(defaults.chunk_size),
                defaults.chunk_size,
                1,
                512 * 1024,
            ),
            max_upload_bytes: config_u64(
                config,
                "file_interface.max_upload_bytes",
                defaults.max_upload_bytes,
            )
            .unwrap_or(defaults.max_upload_bytes),
            max_concurrent_uploads: config_u64(
                config,
                "file_interface.max_concurrent",
                defaults.max_concurrent_uploads,
            )
            .unwrap_or(defaults.max_concurrent_uploads),
            upload_idle_timeout_seconds: config_u64(
                config,
                "file_interface.upload_idle_timeout_seconds",
                defaults.upload_idle_timeout_seconds,
            )
            .unwrap_or(defaults.upload_idle_timeout_seconds)
            .clamp(1, 86_400),
        }
    }

    /// 是否启用文件接口能力（启用且至少一个白名单根目录有效）。
    pub fn is_available(&self) -> bool {
        self.enabled && !self.allowed_roots.is_empty()
    }

    /// Hello 能力清单增量（AC-XS-14：仅上报实际具备且启用的能力；未启用/白名单为空则省略）。
    pub fn capabilities(&self) -> Vec<String> {
        if self.is_available() {
            vec![
                "file.read@1".to_owned(),
                "file.write@1".to_owned(),
                "file.upload@1".to_owned(),
            ]
        } else {
            Vec::new()
        }
    }
}

/// 文件接口错误（`NP.file.*`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError {
    pub code: &'static str,
    pub reason: String,
}

impl FileError {
    fn new(code: &'static str, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }

    fn is_denied(&self) -> bool {
        matches!(
            self.code,
            "NP.file.outside_whitelist"
                | "NP.file.sensitive_denied"
                | "NP.file.disabled"
                | "NP.file.upload_limit"
        )
    }
}

/// 文件操作响应（读/列目录走 `query.answer@v1`；写/上传走 `node.result@v1`）。
#[derive(Debug)]
pub enum FileReply {
    Answer(QueryAnswer),
    Result(ResultReport),
}

/// 一次文件操作的执行结果（含审计与日志信息）。
#[derive(Debug)]
pub struct FileOutcome {
    pub reply: FileReply,
    pub audit_target: String,
    /// 审计结果：`ok` / `error` / `denied`。
    pub audit_result: &'static str,
    /// 失败/拒绝时的控制台/节点日志行（成功为 None）。
    pub note: Option<String>,
}

/// 敏感文件分级（FR-XS-12 M0/M1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    Normal,
    Sensitive,
    Secret,
}

impl Sensitivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Sensitivity::Normal => "normal",
            Sensitivity::Sensitive => "sensitive",
            Sensitivity::Secret => "secret",
        }
    }
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// 敏感文件分级：基于规范化路径（`.atlas/keys/` 硬保护）与文件名/扩展名。
pub fn classify_sensitivity(workdir: &Path, resolved: &Path) -> Sensitivity {
    let keys_dir = workdir.join(".atlas").join("keys");
    if let Ok(canonical_keys) = std::fs::canonicalize(&keys_dir) {
        if resolved.starts_with(&canonical_keys) {
            return Sensitivity::Secret;
        }
    }
    if resolved.starts_with(&keys_dir) {
        return Sensitivity::Secret;
    }
    let name = resolved
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.is_empty() {
        return Sensitivity::Normal;
    }
    if name == "node.key"
        || name == ".env"
        || name.starts_with(".env.")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.contains("secret")
        || name.contains("credential")
        || name.contains("password")
        || name.contains("token")
    {
        return Sensitivity::Secret;
    }
    let extension = resolved
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        extension.as_str(),
        "key" | "pem" | "p12" | "pfx" | "jks" | "keystore" | "secret"
    ) {
        return Sensitivity::Secret;
    }
    if matches!(
        extension.as_str(),
        "yml" | "yaml" | "properties" | "json" | "toml" | "ini" | "conf" | "cfg" | "xml"
    ) {
        return Sensitivity::Sensitive;
    }
    Sensitivity::Normal
}

/// 词法规范化（处理 `.`/`..`；越过根则拒绝）。
fn lexical_clean(path: &Path) -> Result<PathBuf, FileError> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let before = out.clone();
                if !out.pop() {
                    return Err(FileError::new(
                        "NP.file.outside_whitelist",
                        "路径越界（.. 超出根）",
                    ));
                }
                // 不能弹出盘符/根。
                if out.as_os_str().is_empty() && !before.as_os_str().is_empty() {
                    return Err(FileError::new(
                        "NP.file.outside_whitelist",
                        "路径越界（.. 超出根）",
                    ));
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

/// 解析并规范化请求路径：相对 `<workdir>`；存在部分解析符号链接；必须落在白名单根目录下。
pub fn resolve_path(
    workdir: &Path,
    allowed_roots: &[PathBuf],
    raw: &str,
) -> Result<PathBuf, FileError> {
    if raw.is_empty() || raw.len() > MAX_PATH_BYTES || raw.contains('\0') {
        return Err(FileError::new(
            "NP.file.invalid_request",
            "路径为空、超过 4096 字节或含 NUL",
        ));
    }
    let path = Path::new(raw);
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    let cleaned = lexical_clean(&base)?;
    // 找到最长已存在前缀并规范化（解析符号链接），再拼回不存在后缀。
    let mut existing = cleaned.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let canonical = loop {
        if existing.exists() {
            match std::fs::canonicalize(&existing) {
                Ok(resolved) => break resolved,
                Err(error) => {
                    return Err(FileError::new(
                        "NP.file.io_failed",
                        format!("解析路径失败：{error}"),
                    ))
                }
            }
        }
        let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
            return Err(FileError::new(
                "NP.file.io_failed",
                "无法解析路径（不存在有效前缀）",
            ));
        };
        suffix.push(name);
        if !existing.pop() {
            return Err(FileError::new(
                "NP.file.io_failed",
                "无法解析路径（不存在有效前缀）",
            ));
        }
    };
    let mut resolved = canonical;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    if allowed_roots.is_empty()
        || !allowed_roots
            .iter()
            .any(|root| resolved == *root || resolved.starts_with(root))
    {
        return Err(FileError::new(
            "NP.file.outside_whitelist",
            "路径不在节点白名单目录内",
        ));
    }
    Ok(resolved)
}

fn text_field(payload: &Cbor, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Cbor::as_text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn request_op(payload: &Cbor, default: &str) -> String {
    text_field(payload, "op").unwrap_or_else(|| default.to_owned())
}

fn truncate_target(text: &str) -> String {
    text.chars().take(160).collect()
}

fn file_answer(
    event_id: &str,
    kind: &str,
    ok: bool,
    data: Vec<(String, Cbor)>,
    summary: String,
    failure_reason: Option<String>,
    error_code: Option<&'static str>,
    now_ms: u64,
) -> QueryAnswer {
    QueryAnswer {
        component: "file".to_owned(),
        related_event_id: event_id.to_owned(),
        kind: kind.to_owned(),
        ok,
        data,
        summary,
        failure_reason,
        error_code: error_code.map(str::to_owned),
        answered_at_ms: (now_ms / 1000) as i64,
    }
}

fn file_result(
    event_id: &str,
    ok: bool,
    summary: String,
    failure_reason: Option<String>,
    error_code: Option<&'static str>,
) -> ResultReport {
    ResultReport {
        component: "file".to_owned(),
        related_event_id: event_id.to_owned(),
        ok,
        summary,
        failure_reason,
        error_code: error_code.map(str::to_owned),
    }
}

fn read_failure(
    event_id: &str,
    kind: &str,
    op: &str,
    raw_path: &str,
    error: FileError,
    now_ms: u64,
) -> FileOutcome {
    let target = truncate_target(&format!("{op}:{raw_path}"));
    let note = format!(
        "[MCDR] 文件{}被拒绝：{raw_path}（{}：{}）",
        if op == "list" { "列目录" } else { "读取" },
        error.code,
        error.reason
    );
    FileOutcome {
        reply: FileReply::Answer(file_answer(
            event_id,
            kind,
            false,
            Vec::new(),
            format!(
                "文件{}失败：{}",
                if op == "list" { "列目录" } else { "读取" },
                error.reason
            ),
            Some(error.reason.clone()),
            Some(error.code),
            now_ms,
        )),
        audit_target: target,
        audit_result: if error.is_denied() { "denied" } else { "error" },
        note: Some(note),
    }
}

fn write_failure(
    event_id: &str,
    _action: &str,
    target: &str,
    error: FileError,
    note_prefix: &str,
) -> FileOutcome {
    let target = truncate_target(target);
    let note = format!(
        "[MCDR] {note_prefix}被拒绝：{target}（{}：{}）",
        error.code, error.reason
    );
    FileOutcome {
        reply: FileReply::Result(file_result(
            event_id,
            false,
            format!("{note_prefix}失败：{}", error.reason),
            Some(error.reason.clone()),
            Some(error.code),
        )),
        audit_target: target,
        audit_result: if error.is_denied() { "denied" } else { "error" },
        note: Some(note),
    }
}

fn check_secret(workdir: &Path, resolved: &Path, raw: &str) -> Result<Sensitivity, FileError> {
    let sensitivity = classify_sensitivity(workdir, resolved);
    if sensitivity == Sensitivity::Secret {
        return Err(FileError::new(
            "NP.file.sensitive_denied",
            format!("敏感文件（secret）禁止访问：{raw}"),
        ));
    }
    Ok(sensitivity)
}

/// 执行 `file.read@v1`（`list`/`read`），返回 `query.answer@v1` 与审计信息。
pub fn execute_read(
    options: &FileInterfaceOptions,
    workdir: &Path,
    payload: &Cbor,
    event_id: &str,
    now_ms: u64,
) -> FileOutcome {
    let op = request_op(payload, "read");
    let kind = if op == "list" {
        "file_list"
    } else {
        "file_read"
    };
    let raw_path = text_field(payload, "path").unwrap_or_default();
    let target = truncate_target(&format!("{op}:{raw_path}"));
    let fail = |error: FileError| read_failure(event_id, kind, &op, &raw_path, error, now_ms);
    if !options.enabled || options.allowed_roots.is_empty() {
        return fail(FileError::new(
            "NP.file.disabled",
            "节点文件接口未启用或白名单为空",
        ));
    }
    if !matches!(op.as_str(), "list" | "read") {
        return fail(FileError::new(
            "NP.file.invalid_request",
            format!("未知 op `{op}`（支持 list/read）"),
        ));
    }
    if raw_path.is_empty() {
        return fail(FileError::new("NP.file.invalid_request", "缺少 path"));
    }
    let resolved = match resolve_path(workdir, &options.allowed_roots, &raw_path) {
        Ok(path) => path,
        Err(error) => return fail(error),
    };
    if op == "list" {
        let metadata = match std::fs::metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return fail(FileError::new("NP.file.not_found", "路径不存在"))
            }
            Err(error) => {
                return fail(FileError::new(
                    "NP.file.io_failed",
                    format!("读取路径元数据失败：{error}"),
                ))
            }
        };
        if !metadata.is_dir() {
            return fail(FileError::new("NP.file.not_directory", "目标不是目录"));
        }
        let entries = match std::fs::read_dir(&resolved) {
            Ok(entries) => entries,
            Err(error) => {
                return fail(FileError::new(
                    "NP.file.io_failed",
                    format!("读取目录失败：{error}"),
                ))
            }
        };
        let mut items: Vec<(String, &'static str, Option<u64>, &'static str)> = Vec::new();
        let mut truncated = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".atlas-upload-") || name.starts_with(".atlas-write-") {
                continue;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let (item_kind, size) = if file_type.is_dir() {
                ("dir", None)
            } else if file_type.is_file() {
                ("file", entry.metadata().ok().map(|meta| meta.len()))
            } else {
                ("other", None)
            };
            let sensitivity = classify_sensitivity(workdir, &path);
            items.push((name, item_kind, size, sensitivity.as_str()));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        if items.len() > MAX_LIST_ENTRIES {
            items.truncate(MAX_LIST_ENTRIES);
            truncated = true;
        }
        let entries_cbor: Vec<Cbor> = items
            .iter()
            .map(|(name, item_kind, size, sensitivity)| {
                let mut fields = vec![
                    ("name".to_owned(), Cbor::text(name.clone())),
                    ("kind".to_owned(), Cbor::text(*item_kind)),
                    ("sensitivity".to_owned(), Cbor::text(*sensitivity)),
                ];
                if let Some(size) = size {
                    fields.push(("size".to_owned(), Cbor::UInt(*size)));
                }
                Cbor::map(fields)
            })
            .collect();
        let data = vec![
            (
                "path".to_owned(),
                Cbor::text(resolved.display().to_string()),
            ),
            ("entries".to_owned(), Cbor::Array(entries_cbor)),
            ("truncated".to_owned(), Cbor::Bool(truncated)),
        ];
        let summary = format!(
            "列目录完成：{}（{} 项{}）",
            raw_path,
            items.len(),
            if truncated { "，已截断" } else { "" }
        );
        return FileOutcome {
            reply: FileReply::Answer(file_answer(
                event_id,
                "file_list",
                true,
                data,
                summary,
                None,
                None,
                now_ms,
            )),
            audit_target: target,
            audit_result: "ok",
            note: None,
        };
    }
    // read
    let sensitivity = match check_secret(workdir, &resolved, &raw_path) {
        Ok(sensitivity) => sensitivity,
        Err(error) => return fail(error),
    };
    let metadata = match std::fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return fail(FileError::new("NP.file.not_found", "文件不存在"))
        }
        Err(error) => {
            return fail(FileError::new(
                "NP.file.io_failed",
                format!("读取文件元数据失败：{error}"),
            ))
        }
    };
    if metadata.is_dir() {
        return fail(FileError::new(
            "NP.file.is_directory",
            "目标是目录，请使用 op=list",
        ));
    }
    let size = metadata.len();
    let offset = payload.get("offset").and_then(Cbor::as_u64).unwrap_or(0);
    if offset > size {
        return fail(FileError::new(
            "NP.file.invalid_request",
            format!("offset {offset} 超过文件大小 {size}"),
        ));
    }
    let length = match payload.get("length").and_then(Cbor::as_u64) {
        Some(length) => {
            if length > options.max_read_bytes {
                return fail(FileError::new(
                    "NP.file.too_large",
                    format!(
                        "单次读取 {length} 字节超过上限 {} 字节",
                        options.max_read_bytes
                    ),
                ));
            }
            length
        }
        None => options.max_read_bytes.min(size - offset),
    };
    let length = length.min(size - offset);
    let mut file = match std::fs::File::open(&resolved) {
        Ok(file) => file,
        Err(error) => {
            return fail(FileError::new(
                "NP.file.io_failed",
                format!("打开文件失败：{error}"),
            ))
        }
    };
    if let Err(error) = file.seek(SeekFrom::Start(offset)) {
        return fail(FileError::new(
            "NP.file.io_failed",
            format!("定位文件失败：{error}"),
        ));
    }
    let mut buffer = vec![0u8; length as usize];
    if let Err(error) = file.read_exact(&mut buffer) {
        return fail(FileError::new(
            "NP.file.io_failed",
            format!("读取文件失败：{error}"),
        ));
    }
    let eof = offset.saturating_add(length) >= size;
    let data = vec![
        (
            "path".to_owned(),
            Cbor::text(resolved.display().to_string()),
        ),
        ("offset".to_owned(), Cbor::UInt(offset)),
        ("length".to_owned(), Cbor::UInt(length)),
        ("size".to_owned(), Cbor::UInt(size)),
        ("eof".to_owned(), Cbor::Bool(eof)),
        ("sensitivity".to_owned(), Cbor::text(sensitivity.as_str())),
        ("data".to_owned(), Cbor::Bytes(buffer)),
    ];
    FileOutcome {
        reply: FileReply::Answer(file_answer(
            event_id,
            "file_read",
            true,
            data,
            format!("读取文件完成：{raw_path}（{length}/{size} 字节）"),
            None,
            None,
            now_ms,
        )),
        audit_target: target,
        audit_result: "ok",
        note: None,
    }
}

fn temp_sibling(target: &Path, prefix: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        "{prefix}-{}-{}-{counter}",
        std::process::id(),
        now_nanos()
    ))
}

fn create_parents(parent: &Path) -> Result<(), FileError> {
    std::fs::create_dir_all(parent)
        .map_err(|error| FileError::new("NP.file.io_failed", format!("创建父目录失败：{error}")))
}

/// 执行 `file.write@v1`（原子写），返回 `node.result@v1` 与审计信息。
pub fn execute_write(
    options: &FileInterfaceOptions,
    workdir: &Path,
    payload: &Cbor,
    event_id: &str,
    _now_ms: u64,
) -> FileOutcome {
    let raw_path = text_field(payload, "path").unwrap_or_default();
    let target = truncate_target(&raw_path);
    let fail =
        |error: FileError| write_failure(event_id, "remote.file.write", &target, error, "文件写入");
    if !options.enabled || options.allowed_roots.is_empty() {
        return fail(FileError::new(
            "NP.file.disabled",
            "节点文件接口未启用或白名单为空",
        ));
    }
    let Some(data) = payload.get("data").and_then(Cbor::as_bytes) else {
        return fail(FileError::new(
            "NP.file.invalid_request",
            "缺少 data（CBOR bytes）",
        ));
    };
    if raw_path.is_empty() {
        return fail(FileError::new("NP.file.invalid_request", "缺少 path"));
    }
    if data.len() as u64 > options.max_write_bytes {
        return fail(FileError::new(
            "NP.file.too_large",
            format!(
                "单次写入 {} 字节超过上限 {} 字节",
                data.len(),
                options.max_write_bytes
            ),
        ));
    }
    let resolved = match resolve_path(workdir, &options.allowed_roots, &raw_path) {
        Ok(path) => path,
        Err(error) => return fail(error),
    };
    if let Err(error) = check_secret(workdir, &resolved, &raw_path) {
        return fail(error);
    }
    if resolved.is_dir() {
        return fail(FileError::new(
            "NP.file.is_directory",
            "目标是目录，不能覆盖写入",
        ));
    }
    let create_dirs = payload
        .get("create_dirs")
        .and_then(Cbor::as_bool)
        .unwrap_or(true);
    let Some(parent) = resolved.parent() else {
        return fail(FileError::new(
            "NP.file.invalid_request",
            "目标路径没有父目录",
        ));
    };
    if create_dirs {
        if let Err(error) = create_parents(parent) {
            return fail(error);
        }
    } else if !parent.is_dir() {
        return fail(FileError::new(
            "NP.file.not_found",
            "目标父目录不存在（create_dirs=false）",
        ));
    }
    let temp = temp_sibling(&resolved, ".atlas-write");
    let write_result = (|| -> Result<(), std::io::Error> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, &resolved)
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return fail(FileError::new(
            "NP.file.io_failed",
            format!("原子写入失败：{error}"),
        ));
    }
    let sensitivity = classify_sensitivity(workdir, &resolved);
    FileOutcome {
        reply: FileReply::Result(file_result(
            event_id,
            true,
            format!(
                "文件写入完成：{raw_path}（{} 字节；原子替换；sensitivity={}）",
                data.len(),
                sensitivity.as_str()
            ),
            None,
            None,
        )),
        audit_target: target,
        audit_result: "ok",
        note: None,
    }
}

#[derive(Debug, Clone)]
struct UploadSession {
    target: PathBuf,
    temp: PathBuf,
    received: u64,
    total_size: u64,
    updated_at_ms: u64,
}

/// 分片上传会话管理（内存会话 + 同目录临时文件；FR-XS-12 M1）。
#[derive(Debug)]
pub struct UploadManager {
    options: FileInterfaceOptions,
    workdir: PathBuf,
    sessions: HashMap<String, UploadSession>,
}

impl UploadManager {
    pub fn new(options: FileInterfaceOptions, workdir: PathBuf) -> Self {
        Self {
            options,
            workdir,
            sessions: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    /// 清理超时未活动的上传会话与临时文件；返回清理数量（主循环定期调用）。
    pub fn cleanup_expired(&mut self, now_ms: u64) -> usize {
        if self.sessions.is_empty() {
            return 0;
        }
        let timeout_ms = self
            .options
            .upload_idle_timeout_seconds
            .saturating_mul(1000);
        let expired: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| now_ms.saturating_sub(session.updated_at_ms) > timeout_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            if let Some(session) = self.sessions.remove(id) {
                let _ = std::fs::remove_file(&session.temp);
            }
        }
        expired.len()
    }

    /// 执行一次 `file.upload@v1`（begin/chunk/finish/abort），返回 `node.result@v1` 与审计信息。
    pub fn execute(&mut self, payload: &Cbor, event_id: &str, now_ms: u64) -> FileOutcome {
        let op = request_op(payload, "");
        let upload_id = text_field(payload, "upload_id").unwrap_or_default();
        let raw_path = text_field(payload, "path").unwrap_or_default();
        let target = truncate_target(&format!("{op}:{upload_id}:{raw_path}"));
        let fail = |error: FileError| {
            let mut out = write_failure(event_id, "remote.file.upload", &target, error, "文件上传");
            if let FileReply::Result(report) = &mut out.reply {
                report.summary = format!(
                    "文件上传（{op}）失败：{}",
                    report.failure_reason.clone().unwrap_or_default()
                );
            }
            if let Some(note) = &mut out.note {
                *note = note.replacen("文件上传被拒绝", &format!("文件上传（{op}）被拒绝"), 1);
            }
            out
        };
        if !self.options.enabled || self.options.allowed_roots.is_empty() {
            return fail(FileError::new(
                "NP.file.disabled",
                "节点文件接口未启用或白名单为空",
            ));
        }
        if !matches!(op.as_str(), "begin" | "chunk" | "finish" | "abort") {
            return fail(FileError::new(
                "NP.file.invalid_request",
                format!("未知 op `{op}`（支持 begin/chunk/finish/abort）"),
            ));
        }
        if upload_id.is_empty()
            || upload_id.len() > 64
            || !upload_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return fail(FileError::new(
                "NP.file.invalid_request",
                "upload_id 须为 1–64 字节 [A-Za-z0-9_-]",
            ));
        }
        match op.as_str() {
            "begin" => {
                if self.sessions.contains_key(&upload_id) {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        format!("upload_id 已存在：{upload_id}"),
                    ));
                }
                let limit = self.options.max_concurrent_uploads;
                if limit > 0 && self.sessions.len() as u64 >= limit {
                    return fail(FileError::new(
                        "NP.file.upload_limit",
                        format!("活跃上传会话已达上限 {limit}"),
                    ));
                }
                if raw_path.is_empty() {
                    return fail(FileError::new("NP.file.invalid_request", "begin 缺少 path"));
                }
                let Some(total_size) = payload.get("total_size").and_then(Cbor::as_u64) else {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        "begin 缺少 total_size",
                    ));
                };
                if total_size > self.options.max_upload_bytes {
                    return fail(FileError::new(
                        "NP.file.too_large",
                        format!(
                            "total_size {total_size} 超过上传上限 {} 字节",
                            self.options.max_upload_bytes
                        ),
                    ));
                }
                let resolved =
                    match resolve_path(&self.workdir, &self.options.allowed_roots, &raw_path) {
                        Ok(path) => path,
                        Err(error) => return fail(error),
                    };
                if let Err(error) = check_secret(&self.workdir, &resolved, &raw_path) {
                    return fail(error);
                }
                if resolved.is_dir() {
                    return fail(FileError::new(
                        "NP.file.is_directory",
                        "目标是目录，不能上传覆盖",
                    ));
                }
                let Some(parent) = resolved.parent() else {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        "目标路径没有父目录",
                    ));
                };
                if let Err(error) = create_parents(parent) {
                    return fail(error);
                }
                let temp = parent.join(format!(".atlas-upload-{upload_id}.part"));
                if temp.exists() {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        format!("临时文件已存在（upload_id 冲突）：{}", temp.display()),
                    ));
                }
                if let Err(error) = std::fs::File::create(&temp) {
                    return fail(FileError::new(
                        "NP.file.io_failed",
                        format!("创建上传临时文件失败：{error}"),
                    ));
                }
                self.sessions.insert(
                    upload_id.clone(),
                    UploadSession {
                        target: resolved,
                        temp,
                        received: 0,
                        total_size,
                        updated_at_ms: now_ms,
                    },
                );
                FileOutcome {
                    reply: FileReply::Result(file_result(
                        event_id,
                        true,
                        format!(
                            "上传已开始（upload_id={upload_id}，path={raw_path}，total_size={total_size}）"
                        ),
                        None,
                        None,
                    )),
                    audit_target: target,
                    audit_result: "ok",
                    note: None,
                }
            }
            "chunk" => {
                let Some(session) = self.sessions.get_mut(&upload_id) else {
                    return fail(FileError::new(
                        "NP.file.upload_not_found",
                        format!("上传会话不存在：{upload_id}"),
                    ));
                };
                let Some(offset) = payload.get("offset").and_then(Cbor::as_u64) else {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        "chunk 缺少 offset",
                    ));
                };
                let Some(data) = payload.get("data").and_then(Cbor::as_bytes) else {
                    return fail(FileError::new(
                        "NP.file.invalid_request",
                        "chunk 缺少 data（CBOR bytes）",
                    ));
                };
                if data.len() as u64 > self.options.chunk_size {
                    return fail(FileError::new(
                        "NP.file.too_large",
                        format!(
                            "分片 {} 字节超过 chunk_size {} 字节",
                            data.len(),
                            self.options.chunk_size
                        ),
                    ));
                }
                if offset != session.received {
                    return fail(FileError::new(
                        "NP.file.invalid_chunk",
                        format!(
                            "分片 offset {offset} 与已接收字节 {} 不一致（必须顺序上传）",
                            session.received
                        ),
                    ));
                }
                let new_received = session.received.saturating_add(data.len() as u64);
                if new_received > session.total_size || new_received > self.options.max_upload_bytes
                {
                    return fail(FileError::new(
                        "NP.file.too_large",
                        format!(
                            "上传字节 {new_received} 超过 total_size {} 或上限 {}",
                            session.total_size, self.options.max_upload_bytes
                        ),
                    ));
                }
                let write_result = (|| -> Result<(), std::io::Error> {
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&session.temp)?;
                    file.write_all(data)?;
                    file.sync_data()?;
                    Ok(())
                })();
                if let Err(error) = write_result {
                    return fail(FileError::new(
                        "NP.file.io_failed",
                        format!("写入分片失败：{error}"),
                    ));
                }
                session.received = new_received;
                session.updated_at_ms = now_ms;
                let total = session.total_size;
                FileOutcome {
                    reply: FileReply::Result(file_result(
                        event_id,
                        true,
                        format!(
                            "已接收分片（upload_id={upload_id}，offset={offset}，length={}，received={new_received}/{total}）",
                            data.len()
                        ),
                        None,
                        None,
                    )),
                    audit_target: target,
                    audit_result: "ok",
                    note: None,
                }
            }
            "finish" => {
                let Some(session) = self.sessions.get(&upload_id).cloned() else {
                    return fail(FileError::new(
                        "NP.file.upload_not_found",
                        format!("上传会话不存在：{upload_id}"),
                    ));
                };
                if session.received != session.total_size {
                    return fail(FileError::new(
                        "NP.file.invalid_chunk",
                        format!(
                            "上传未完成：已接收 {} / total_size {}",
                            session.received, session.total_size
                        ),
                    ));
                }
                let finish_result = (|| -> Result<(), std::io::Error> {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&session.temp)?;
                    file.sync_all()?;
                    drop(file);
                    std::fs::rename(&session.temp, &session.target)
                })();
                if let Err(error) = finish_result {
                    return fail(FileError::new(
                        "NP.file.io_failed",
                        format!("提交上传失败（原子替换）：{error}"),
                    ));
                }
                self.sessions.remove(&upload_id);
                FileOutcome {
                    reply: FileReply::Result(file_result(
                        event_id,
                        true,
                        format!(
                            "上传完成（upload_id={upload_id}，path={raw_path}，size={}；原子替换）",
                            session.received
                        ),
                        None,
                        None,
                    )),
                    audit_target: target,
                    audit_result: "ok",
                    note: None,
                }
            }
            "abort" => {
                let Some(session) = self.sessions.remove(&upload_id) else {
                    return fail(FileError::new(
                        "NP.file.upload_not_found",
                        format!("上传会话不存在：{upload_id}"),
                    ));
                };
                let _ = std::fs::remove_file(&session.temp);
                FileOutcome {
                    reply: FileReply::Result(file_result(
                        event_id,
                        true,
                        format!("上传已中止（upload_id={upload_id}；临时文件已清理）"),
                        None,
                        None,
                    )),
                    audit_target: target,
                    audit_result: "ok",
                    note: None,
                }
            }
            _ => unreachable!(),
        }
    }
}

/// 审计目标摘要（供 `audit::describe_inbound` 复用）：`op:path` 或 `op:upload_id:path`。
pub fn describe_payload_target(payload: &Cbor, default_op: &str) -> String {
    let op = request_op(payload, default_op);
    let path = text_field(payload, "path").unwrap_or_default();
    let upload_id = text_field(payload, "upload_id").unwrap_or_default();
    let text = if upload_id.is_empty() {
        format!("{op}:{path}")
    } else {
        format!("{op}:{upload_id}:{path}")
    };
    truncate_target(&text)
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
            .join(format!("atlas-file-if-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn options_for(dir: &Path, root_rel: &str) -> FileInterfaceOptions {
        let config = Config::parse(&format!(
            "file_interface:\n  enabled: true\n  allowed_roots:\n    - {root_rel}\n"
        ))
        .unwrap();
        FileInterfaceOptions::from_config(&config, dir)
    }

    fn cbor_map(fields: Vec<(&str, Cbor)>) -> Cbor {
        Cbor::map(fields)
    }

    fn answer_of(outcome: FileOutcome) -> QueryAnswer {
        match outcome.reply {
            FileReply::Answer(answer) => answer,
            other => panic!("expected answer, got {other:?}"),
        }
    }

    fn result_of(outcome: FileOutcome) -> ResultReport {
        match outcome.reply {
            FileReply::Result(result) => result,
            other => panic!("expected result, got {other:?}"),
        }
    }

    #[test]
    fn config_roots_capabilities_and_path_whitelist() {
        let dir = temp_dir("config");
        std::fs::create_dir_all(dir.join("shared").join("sub")).unwrap();
        std::fs::write(dir.join("shared").join("a.txt"), b"abc").unwrap();
        let options = options_for(&dir, "shared");
        assert!(options.is_available());
        assert_eq!(
            options.capabilities(),
            vec!["file.read@1", "file.write@1", "file.upload@1"]
        );
        // 默认配置（空白名单）：不可用、无能力、全部拒绝。
        let defaults = FileInterfaceOptions::from_config(&Config::default(), &dir);
        assert!(!defaults.is_available());
        assert!(defaults.capabilities().is_empty());
        let disabled =
            Config::parse("file_interface:\n  enabled: false\n  allowed_roots: [shared]\n")
                .unwrap();
        assert!(FileInterfaceOptions::from_config(&disabled, &dir)
            .capabilities()
            .is_empty());
        // 白名单内路径解析（相对/绝对/.. 规范化）。
        let root = options.allowed_roots[0].clone();
        let resolved = resolve_path(&dir, &options.allowed_roots, "shared/sub/../a.txt").unwrap();
        assert_eq!(resolved, root.join("a.txt"));
        let resolved_abs = resolve_path(
            &dir,
            &options.allowed_roots,
            root.join("sub").to_string_lossy().as_ref(),
        )
        .unwrap();
        assert_eq!(resolved_abs, root.join("sub"));
        // 越权：.. 逃逸、绝对路径在根外、符号链接逃逸（Unix）。
        assert_eq!(
            resolve_path(&dir, &options.allowed_roots, "shared/../config.yml")
                .unwrap_err()
                .code,
            "NP.file.outside_whitelist"
        );
        assert_eq!(
            resolve_path(
                &dir,
                &options.allowed_roots,
                dir.join("config.yml").to_string_lossy().as_ref()
            )
            .unwrap_err()
            .code,
            "NP.file.outside_whitelist"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("outside"), root.join("link")).unwrap();
            std::fs::create_dir_all(dir.join("outside")).unwrap();
            assert_eq!(
                resolve_path(&dir, &options.allowed_roots, "shared/link/x.txt")
                    .unwrap_err()
                    .code,
                "NP.file.outside_whitelist"
            );
        }
        // 空/非法路径。
        assert_eq!(
            resolve_path(&dir, &options.allowed_roots, "")
                .unwrap_err()
                .code,
            "NP.file.invalid_request"
        );
        // 敏感分级。
        assert_eq!(
            classify_sensitivity(&dir, &root.join("config.yml")),
            Sensitivity::Sensitive
        );
        assert_eq!(
            classify_sensitivity(&dir, &root.join("server.jar")),
            Sensitivity::Normal
        );
        assert_eq!(
            classify_sensitivity(&dir, &root.join("node.key")),
            Sensitivity::Secret
        );
        assert_eq!(
            classify_sensitivity(&dir, &root.join(".env")),
            Sensitivity::Secret
        );
        assert_eq!(
            classify_sensitivity(&dir, &dir.join(".atlas").join("keys").join("anything")),
            Sensitivity::Secret
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_list_offsets_limits_and_sensitive_rules() {
        let dir = temp_dir("read");
        std::fs::create_dir_all(dir.join("shared").join("sub")).unwrap();
        std::fs::write(dir.join("shared").join("hello.txt"), b"hello world").unwrap();
        std::fs::write(dir.join("shared").join("config.yml"), b"a: 1\n").unwrap();
        std::fs::write(dir.join("shared").join("node.key"), b"secret").unwrap();
        let options = options_for(&dir, "shared");
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("shared/hello.txt")),
            ]),
            "e1",
            1_700_000_000_000,
        );
        assert_eq!(outcome.audit_result, "ok");
        let answer = answer_of(outcome);
        assert_eq!(answer.kind, "file_read");
        assert!(answer.ok);
        assert_eq!(answer.component, "file");
        let data = answer.data.iter().cloned().collect::<HashMap<_, _>>();
        assert_eq!(
            data.get("data").and_then(Cbor::as_bytes),
            Some(b"hello world".as_slice())
        );
        assert_eq!(data.get("size").and_then(Cbor::as_u64), Some(11));
        assert_eq!(
            data.get("sensitivity").and_then(Cbor::as_text),
            Some("normal")
        );
        // 区间读取：offset=6, length=5 → "world"，eof=true。
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("shared/hello.txt")),
                ("offset", Cbor::UInt(6)),
                ("length", Cbor::UInt(5)),
            ]),
            "e2",
            1_700_000_000_000,
        );
        let answer = answer_of(outcome);
        let data = answer.data.iter().cloned().collect::<HashMap<_, _>>();
        assert_eq!(
            data.get("data").and_then(Cbor::as_bytes),
            Some(b"world".as_slice())
        );
        assert_eq!(data.get("eof").and_then(Cbor::as_bool), Some(true));
        // 敏感文件（config.yml）：可读但标记 sensitive。
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("shared/config.yml")),
            ]),
            "e3",
            1_700_000_000_000,
        );
        let answer = answer_of(outcome);
        assert!(answer.ok);
        let data = answer.data.iter().cloned().collect::<HashMap<_, _>>();
        assert_eq!(
            data.get("sensitivity").and_then(Cbor::as_text),
            Some("sensitive")
        );
        // secret：拒绝并审计 denied。
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("shared/node.key")),
            ]),
            "e4",
            1_700_000_000_000,
        );
        assert_eq!(outcome.audit_result, "denied");
        let answer = answer_of(outcome);
        assert!(!answer.ok);
        assert_eq!(
            answer.error_code.as_deref(),
            Some("NP.file.sensitive_denied")
        );
        // list：排序、敏感分级、跳过临时文件。
        std::fs::write(dir.join("shared").join(".atlas-upload-x.part"), b"tmp").unwrap();
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("list")),
                ("path", Cbor::text("shared")),
            ]),
            "e5",
            1_700_000_000_000,
        );
        let answer = answer_of(outcome);
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.kind, "file_list");
        let data = answer.data.iter().cloned().collect::<HashMap<_, _>>();
        let entries = data
            .get("entries")
            .and_then(Cbor::as_array)
            .expect("entries");
        let names: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry.get("name").and_then(Cbor::as_text))
            .collect();
        assert_eq!(names, vec!["config.yml", "hello.txt", "node.key", "sub"]);
        let key_entry = entries
            .iter()
            .find(|entry| entry.get("name").and_then(Cbor::as_text) == Some("node.key"))
            .unwrap();
        assert_eq!(
            key_entry.get("sensitivity").and_then(Cbor::as_text),
            Some("secret")
        );
        // 越权与超限。
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("config.yml")),
            ]),
            "e6",
            1_700_000_000_000,
        );
        assert_eq!(outcome.audit_result, "denied");
        let answer = answer_of(outcome);
        assert_eq!(
            answer.error_code.as_deref(),
            Some("NP.file.outside_whitelist")
        );
        let outcome = execute_read(
            &options,
            &dir,
            &cbor_map(vec![
                ("op", Cbor::text("read")),
                ("path", Cbor::text("shared/hello.txt")),
                ("length", Cbor::UInt(options.max_read_bytes + 1)),
            ]),
            "e7",
            1_700_000_000_000,
        );
        assert_eq!(outcome.audit_result, "error");
        assert_eq!(
            answer_of(outcome).error_code.as_deref(),
            Some("NP.file.too_large")
        );
        let _ = fs_clean(&dir);
    }

    fn fs_clean(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_is_atomic_respects_limits_and_blocks_secrets() {
        let dir = temp_dir("write");
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let options = options_for(&dir, "shared");
        // 正常写入（自动创建子目录）。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("shared/new/sub/out.txt")),
                ("data", Cbor::Bytes(b"first".to_vec())),
            ]),
            "w1",
            0,
        );
        assert_eq!(outcome.audit_result, "ok");
        assert!(result_of(outcome).ok);
        assert_eq!(
            std::fs::read(dir.join("shared").join("new").join("sub").join("out.txt")).unwrap(),
            b"first"
        );
        // 覆盖写入（原子替换）。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("shared/new/sub/out.txt")),
                ("data", Cbor::Bytes(b"second".to_vec())),
            ]),
            "w2",
            0,
        );
        assert!(result_of(outcome).ok);
        assert_eq!(
            std::fs::read(dir.join("shared").join("new").join("sub").join("out.txt")).unwrap(),
            b"second"
        );
        // 无残留临时文件。
        let leftovers: Vec<String> = std::fs::read_dir(dir.join("shared").join("new").join("sub"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".atlas-write-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // secret 拒绝。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("shared/.env")),
                ("data", Cbor::Bytes(b"X=1".to_vec())),
            ]),
            "w3",
            0,
        );
        assert_eq!(outcome.audit_result, "denied");
        assert_eq!(
            result_of(outcome).error_code.as_deref(),
            Some("NP.file.sensitive_denied")
        );
        assert!(!dir.join("shared").join(".env").exists());
        // 越权拒绝（不落盘）。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("config.yml")),
                ("data", Cbor::Bytes(b"x".to_vec())),
            ]),
            "w4",
            0,
        );
        assert_eq!(outcome.audit_result, "denied");
        assert_eq!(
            result_of(outcome).error_code.as_deref(),
            Some("NP.file.outside_whitelist")
        );
        assert!(!dir.join("config.yml").exists());
        // 大小上限。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("shared/big.bin")),
                (
                    "data",
                    Cbor::Bytes(vec![0u8; options.max_write_bytes as usize + 1]),
                ),
            ]),
            "w5",
            0,
        );
        assert_eq!(outcome.audit_result, "error");
        assert_eq!(
            result_of(outcome).error_code.as_deref(),
            Some("NP.file.too_large")
        );
        // create_dirs=false 且父目录不存在 → 失败。
        let outcome = execute_write(
            &options,
            &dir,
            &cbor_map(vec![
                ("path", Cbor::text("shared/missing/out.txt")),
                ("data", Cbor::Bytes(b"x".to_vec())),
                ("create_dirs", Cbor::Bool(false)),
            ]),
            "w6",
            0,
        );
        assert_eq!(
            result_of(outcome).error_code.as_deref(),
            Some("NP.file.not_found")
        );
        let _ = fs_clean(&dir);
    }

    #[test]
    fn upload_sessions_chunks_atomic_finish_abort_limits_and_expiry() {
        let dir = temp_dir("upload");
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let options = FileInterfaceOptions {
            chunk_size: 4,
            max_upload_bytes: 16,
            max_concurrent_uploads: 1,
            upload_idle_timeout_seconds: 10,
            ..options_for(&dir, "shared")
        };
        let mut uploads = UploadManager::new(options.clone(), dir.clone());
        // begin（total_size=10）→ chunk 4+4+2 → finish。
        let begin = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("begin")),
                ("upload_id", Cbor::text("up1")),
                ("path", Cbor::text("shared/world/level.dat")),
                ("total_size", Cbor::UInt(10)),
            ]),
            "u1",
            1_000,
        );
        assert_eq!(begin.audit_result, "ok");
        assert!(result_of(begin).ok);
        // 并发上限：另一个会话被拒（NP.file.upload_limit，audit denied）。
        let second = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("begin")),
                ("upload_id", Cbor::text("up2")),
                ("path", Cbor::text("shared/other.bin")),
                ("total_size", Cbor::UInt(1)),
            ]),
            "u2",
            1_000,
        );
        assert_eq!(second.audit_result, "denied");
        assert_eq!(
            result_of(second).error_code.as_deref(),
            Some("NP.file.upload_limit")
        );
        // chunk 顺序校验：offset 不等于已接收 → invalid_chunk。
        let bad = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("chunk")),
                ("upload_id", Cbor::text("up1")),
                ("offset", Cbor::UInt(2)),
                ("data", Cbor::Bytes(b"abcd".to_vec())),
            ]),
            "u3",
            1_000,
        );
        assert_eq!(bad.audit_result, "error");
        assert_eq!(
            result_of(bad).error_code.as_deref(),
            Some("NP.file.invalid_chunk")
        );
        // chunk 过大（> chunk_size=4）。
        let big = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("chunk")),
                ("upload_id", Cbor::text("up1")),
                ("offset", Cbor::UInt(0)),
                ("data", Cbor::Bytes(b"abcde".to_vec())),
            ]),
            "u4",
            1_000,
        );
        assert_eq!(
            result_of(big).error_code.as_deref(),
            Some("NP.file.too_large")
        );
        // 正常分片 4+4+2。
        for (offset, chunk) in [(0u64, &b"abcd"[..]), (4, &b"efgh"[..]), (8, &b"ij"[..])] {
            let outcome = uploads.execute(
                &cbor_map(vec![
                    ("op", Cbor::text("chunk")),
                    ("upload_id", Cbor::text("up1")),
                    ("offset", Cbor::UInt(offset)),
                    ("data", Cbor::Bytes(chunk.to_vec())),
                ]),
                "u5",
                1_000 + offset,
            );
            assert_eq!(outcome.audit_result, "ok", "{outcome:?}");
            assert!(result_of(outcome).ok);
        }
        // finish：原子替换写入目标，会话清除，临时文件删除。
        let finish = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("finish")),
                ("upload_id", Cbor::text("up1")),
            ]),
            "u6",
            1_100,
        );
        assert_eq!(finish.audit_result, "ok");
        assert!(result_of(finish).ok);
        assert_eq!(
            std::fs::read(dir.join("shared").join("world").join("level.dat")).unwrap(),
            b"abcdefghij"
        );
        assert_eq!(uploads.active_count(), 0);
        assert!(!dir
            .join("shared")
            .join("world")
            .join(".atlas-upload-up1.part")
            .exists());
        // abort：清理临时文件。
        assert!(
            result_of(uploads.execute(
                &cbor_map(vec![
                    ("op", Cbor::text("begin")),
                    ("upload_id", Cbor::text("up3")),
                    ("path", Cbor::text("shared/aborted.bin")),
                    ("total_size", Cbor::UInt(3)),
                ]),
                "u7",
                2_000,
            ))
            .ok
        );
        let abort = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("abort")),
                ("upload_id", Cbor::text("up3")),
            ]),
            "u8",
            2_000,
        );
        assert!(result_of(abort).ok);
        assert_eq!(uploads.active_count(), 0);
        assert!(!dir.join("shared").join(".atlas-upload-up3.part").exists());
        // 超时清理。
        assert!(
            result_of(uploads.execute(
                &cbor_map(vec![
                    ("op", Cbor::text("begin")),
                    ("upload_id", Cbor::text("up4")),
                    ("path", Cbor::text("shared/timeout.bin")),
                    ("total_size", Cbor::UInt(1)),
                ]),
                "u9",
                3_000,
            ))
            .ok
        );
        assert_eq!(uploads.cleanup_expired(3_000 + 9_999), 0);
        assert_eq!(uploads.cleanup_expired(3_000 + 10_001), 1);
        assert!(!dir.join("shared").join(".atlas-upload-up4.part").exists());
        // 未知会话、secret 上传拒绝。
        let unknown = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("finish")),
                ("upload_id", Cbor::text("nope")),
            ]),
            "u10",
            4_000,
        );
        assert_eq!(
            result_of(unknown).error_code.as_deref(),
            Some("NP.file.upload_not_found")
        );
        let secret = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("begin")),
                ("upload_id", Cbor::text("up5")),
                ("path", Cbor::text("shared/node.key")),
                ("total_size", Cbor::UInt(1)),
            ]),
            "u11",
            4_000,
        );
        assert_eq!(secret.audit_result, "denied");
        assert_eq!(
            result_of(secret).error_code.as_deref(),
            Some("NP.file.sensitive_denied")
        );
        // 非法 upload_id。
        let bad_id = uploads.execute(
            &cbor_map(vec![
                ("op", Cbor::text("begin")),
                ("upload_id", Cbor::text("bad id")),
                ("path", Cbor::text("shared/x")),
                ("total_size", Cbor::UInt(1)),
            ]),
            "u12",
            4_000,
        );
        assert_eq!(
            result_of(bad_id).error_code.as_deref(),
            Some("NP.file.invalid_request")
        );
        let _ = fs_clean(&dir);
    }

    #[test]
    fn describe_payload_target_formats_upload_and_read() {
        let read = cbor_map(vec![
            ("op", Cbor::text("read")),
            ("path", Cbor::text("server/a.txt")),
        ]);
        assert_eq!(describe_payload_target(&read, "read"), "read:server/a.txt");
        let upload = cbor_map(vec![
            ("op", Cbor::text("chunk")),
            ("upload_id", Cbor::text("up1")),
            ("path", Cbor::text("server/world/x")),
        ]);
        assert_eq!(
            describe_payload_target(&upload, "chunk"),
            "chunk:up1:server/world/x"
        );
    }
}
