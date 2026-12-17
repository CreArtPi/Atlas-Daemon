//! 权限等级与 permission.yml 读写（M0）。
//!
//! 对应《Atlas-MCDR-rust》FR-PERM-01 至 FR-PERM-05 与附录 A.4：
//! - 0–4 等级（guest / user / helper / admin / owner），照搬 MCDR 语义，不做二次映射；
//! - permission.yml 顶层键为 `default_level` 与五个等级列表；
//! - 同一玩家命中多个列表时取最高等级；
//! - 未知顶层键原样保留、渲染时写回（C-04 要求保留未知字段）；
//! - 本模块只负责本地文件解析/渲染；权限下发的版本、三态与生效回报由后续模块处理。

use std::fmt;
use std::str::FromStr;

/// 权限等级：访客 0、用户 1、助手 2、管理员 3、所有者 4。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PermissionLevel {
    Guest = 0,
    User = 1,
    Helper = 2,
    Admin = 3,
    Owner = 4,
}

impl PermissionLevel {
    pub const ALL: [PermissionLevel; 5] = [
        PermissionLevel::Guest,
        PermissionLevel::User,
        PermissionLevel::Helper,
        PermissionLevel::Admin,
        PermissionLevel::Owner,
    ];

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Guest),
            1 => Some(Self::User),
            2 => Some(Self::Helper),
            3 => Some(Self::Admin),
            4 => Some(Self::Owner),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 小写名称，也是 permission.yml 的键名。
    pub fn name(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::User => "user",
            Self::Helper => "helper",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "guest" => Some(Self::Guest),
            "user" => Some(Self::User),
            "helper" => Some(Self::Helper),
            "admin" => Some(Self::Admin),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }
}

impl fmt::Display for PermissionLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for PermissionLevel {
    type Err = PermissionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "guest" | "0" => Ok(Self::Guest),
            "user" | "1" => Ok(Self::User),
            "helper" | "2" => Ok(Self::Helper),
            "admin" | "3" => Ok(Self::Admin),
            "owner" | "4" => Ok(Self::Owner),
            other => Err(PermissionError::InvalidLevel(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionError {
    /// 行内缺少 `key: value` 结构（行号从 1 起）。
    MalformedLine(usize),
    /// 列表项 `- x` 前没有对应键。
    UnexpectedItem(usize),
    /// default_level 或等级值非法。
    InvalidLevel(String),
    /// 行内列表 `[` 未闭合。
    UnterminatedList(usize),
}

impl fmt::Display for PermissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedLine(line) => write!(f, "permission.yml:{line}: expected `key: value`"),
            Self::UnexpectedItem(line) => {
                write!(f, "permission.yml:{line}: list item without a key")
            }
            Self::InvalidLevel(v) => write!(f, "invalid permission level: {v:?}"),
            Self::UnterminatedList(line) => {
                write!(f, "permission.yml:{line}: unterminated inline list")
            }
        }
    }
}

impl std::error::Error for PermissionError {}

/// 派生权限文件的元数据（`permission.yml` 头部注释；手工维护文件为 `None`）。
///
/// 节点收到模块下发的权限内容后原子写入 `permission.yml` 时附带：来源（`module`）、内容版本
/// `version` 与原子写入完成时刻 `write_time`（Unix 秒，与 `ts_event` 同一时间表示）。重启/重载
/// 加载该文件时据此回传 `perm.applied@v1` 的 `version`、`write_time`；不带元数据的手工文件
/// 不发出 `perm.*` 回报（架构 §10）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionMeta {
    /// 来源标识（当前固定 `module`）。
    pub source: String,
    /// 模块下发的内容版本标识（原样回传）。
    pub version: String,
    /// 本次内容原子写入完成的时刻（Unix 秒）。
    pub write_time: i64,
}

impl PermissionMeta {
    /// 从 `permission.yml` 文本的头部注释提取派生元数据（三个标记齐全才算派生文件）。
    pub fn extract(text: &str) -> Option<Self> {
        let mut source = None;
        let mut version = None;
        let mut write_time = None;
        for line in text.lines() {
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if let Some(value) = trimmed.strip_prefix("# atlas-derived:") {
                source = Some(value.trim().to_owned());
            } else if let Some(value) = trimmed.strip_prefix("# atlas-version:") {
                version = Some(value.trim().to_owned());
            } else if let Some(value) = trimmed.strip_prefix("# atlas-write-time:") {
                write_time = value.trim().parse::<i64>().ok();
            }
        }
        match (source, version, write_time) {
            (Some(source), Some(version), Some(write_time))
                if !source.is_empty() && !version.is_empty() =>
            {
                Some(Self {
                    source,
                    version,
                    write_time,
                })
            }
            _ => None,
        }
    }
}

/// permission.yml 的内存表示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionFile {
    pub default_level: PermissionLevel,
    pub owner: Vec<String>,
    pub admin: Vec<String>,
    pub helper: Vec<String>,
    pub user: Vec<String>,
    pub guest: Vec<String>,
    /// 未知顶层键的原始行（含其块列表项），渲染时原样写回。
    pub extra: Vec<String>,
    /// 派生文件元数据（模块下发的文件）；手工维护文件为 `None`，渲染时不写头部。
    pub derived: Option<PermissionMeta>,
}

impl Default for PermissionFile {
    fn default() -> Self {
        Self {
            default_level: PermissionLevel::User,
            owner: Vec::new(),
            admin: Vec::new(),
            helper: Vec::new(),
            user: Vec::new(),
            guest: Vec::new(),
            extra: Vec::new(),
            derived: None,
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '#' {
                    return &line[..idx];
                }
            }
        }
    }
    line
}

fn unquote(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        let inner = &s[1..s.len() - 1];
        return inner.replace("''", "'");
    }
    s.to_owned()
}

fn quote_if_needed(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.trim() != value
        || value
            .chars()
            .any(|c| matches!(c, '#' | ':' | '"' | '\'' | '[' | ']' | ',' | '\n' | '\r'));
    if !needs_quote {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn parse_inline_list(value: &str, line_no: usize) -> Result<Vec<String>, PermissionError> {
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or(PermissionError::UnterminatedList(line_no))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    current.push(ch);
                    escaped = true;
                } else if ch == q {
                    current.push(ch);
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    out.push(unquote(&current));
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if !current.trim().is_empty() {
        out.push(unquote(&current));
    }
    Ok(out)
}

impl PermissionFile {
    /// 解析 permission.yml 文本；兼容行内列表 `[a, b]` 与块列表 `- a`，忽略空行与注释。
    pub fn parse(text: &str) -> Result<Self, PermissionError> {
        // 容忍 UTF-8 BOM（见 `Config::parse`）。
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw: Vec<&str> = text.lines().collect();
        let mut file = Self::default();
        file.derived = PermissionMeta::extract(text);
        let mut i = 0usize;
        while i < raw.len() {
            let line_no = i + 1;
            let line = strip_comment(raw[i]).trim().to_owned();
            if line.is_empty() {
                i += 1;
                continue;
            }
            if line.starts_with("- ") || line == "-" {
                return Err(PermissionError::UnexpectedItem(line_no));
            }
            let Some((key, value)) = line.split_once(':') else {
                return Err(PermissionError::MalformedLine(line_no));
            };
            let key = key.trim().to_owned();
            let value = value.trim().to_owned();

            // 收集紧随其后的块列表项。
            let mut block_items = Vec::new();
            let mut j = i + 1;
            if value.is_empty() {
                while j < raw.len() {
                    let item_line = strip_comment(raw[j]).trim();
                    if item_line.is_empty() {
                        j += 1;
                        continue;
                    }
                    if let Some(item) = item_line.strip_prefix("- ") {
                        block_items.push(unquote(item));
                        j += 1;
                    } else if item_line == "-" {
                        block_items.push(String::new());
                        j += 1;
                    } else {
                        break;
                    }
                }
            }

            let level_key = PermissionLevel::from_key(&key);
            if key == "default_level" {
                if value.is_empty() {
                    return Err(PermissionError::InvalidLevel(String::new()));
                }
                file.default_level = PermissionLevel::from_str(&unquote(&value))?;
            } else if let Some(level) = level_key {
                let items = if value.is_empty() {
                    block_items
                } else if value.starts_with('[') {
                    parse_inline_list(&value, line_no)?
                } else {
                    vec![unquote(&value)]
                };
                *file.list_mut(level) = items;
            } else {
                // 未知顶层键：原样保留其块（含块列表项）。
                let end = if value.is_empty() { j } else { i + 1 };
                for line in &raw[i..end] {
                    file.extra.push(line.trim_end().to_owned());
                }
                i = end;
                continue;
            }
            i = j;
        }
        Ok(file)
    }

    /// 渲染为规范 permission.yml 文本；派生文件带头部元数据注释，未知顶层键原样追加在末尾。
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        if let Some(meta) = &self.derived {
            out.push_str("# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）\n");
            out.push_str(&format!("# atlas-derived: {}\n", meta.source));
            out.push_str(&format!("# atlas-version: {}\n", meta.version));
            out.push_str(&format!("# atlas-write-time: {}\n", meta.write_time));
        }
        out.push_str(&format!("default_level: {}\n", self.default_level.name()));
        for level in PermissionLevel::ALL.into_iter().rev() {
            let list = self.list(level);
            if list.is_empty() {
                out.push_str(&format!("{}: []\n", level.name()));
            } else {
                out.push_str(&format!("{}:\n", level.name()));
                for player in list {
                    out.push_str(&format!("  - {}\n", quote_if_needed(player)));
                }
            }
        }
        for line in &self.extra {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    pub fn list(&self, level: PermissionLevel) -> &Vec<String> {
        match level {
            PermissionLevel::Owner => &self.owner,
            PermissionLevel::Admin => &self.admin,
            PermissionLevel::Helper => &self.helper,
            PermissionLevel::User => &self.user,
            PermissionLevel::Guest => &self.guest,
        }
    }

    pub fn list_mut(&mut self, level: PermissionLevel) -> &mut Vec<String> {
        match level {
            PermissionLevel::Owner => &mut self.owner,
            PermissionLevel::Admin => &mut self.admin,
            PermissionLevel::Helper => &mut self.helper,
            PermissionLevel::User => &mut self.user,
            PermissionLevel::Guest => &mut self.guest,
        }
    }

    /// 玩家生效等级：命中多个列表时取最高等级；都未命中时取 `default_level`。
    pub fn effective_level(&self, player: &str) -> PermissionLevel {
        let mut best: Option<PermissionLevel> = None;
        for level in PermissionLevel::ALL {
            if self.list(level).iter().any(|p| p == player) {
                best = Some(level);
            }
        }
        best.unwrap_or(self.default_level)
    }

    /// 设置玩家等级：先从所有列表移除，再加入目标列表。
    pub fn set_level(&mut self, player: &str, level: PermissionLevel) {
        for l in PermissionLevel::ALL {
            self.list_mut(l).retain(|p| p != player);
        }
        self.list_mut(level).push(player.to_owned());
    }

    /// 从所有列表移除玩家，返回是否曾有命中。
    pub fn remove_player(&mut self, player: &str) -> bool {
        let mut removed = false;
        for l in PermissionLevel::ALL {
            let before = self.list(l).len();
            self.list_mut(l).retain(|p| p != player);
            if self.list(l).len() != before {
                removed = true;
            }
        }
        removed
    }
}
