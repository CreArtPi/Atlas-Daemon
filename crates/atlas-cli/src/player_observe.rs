//! 玩家观察（FR-EVT-07 / `player.observe@1` 原型）：只读观察在线玩家列表与玩家名 ↔ UUID 查询。
//!
//! - 在线玩家列表来自 `vanilla` 日志的 joined/left 解析（`NodeRuntime::online_players`）；
//! - 名称 ↔ UUID 解析来自服务端工作目录的 `usercache.json`（Mojang 标准格式
//!   `[{"name": "...", "uuid": "...", "expiresOn": "..."}]`）；不访问网络、不推导离线 UUID；
//! - 仅观察，不含踢出/封禁/白名单/OP 等任何处置；节点不修改服务端文件。
//!
//! 本模块只做解析与查询（纯逻辑可单测）；协议解析/回答构造在 `main.rs` 与 `link.rs`。

use std::path::Path;

/// `usercache.json` 中的一条玩家记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsercacheEntry {
    pub name: String,
    pub uuid: String,
}

/// 解析 `usercache.json`：提取所有同时含 `name` 与 `uuid` 的条目；非法/缺字段条目忽略。
///
/// 这是按 usercache 结构做的最小扫描（容忍前后空白、字段顺序、额外字段与常见转义），
/// 不是通用 JSON 解析器；无法解析时返回空列表（调用方按"无 UUID 信息"处理）。
pub fn parse_usercache(text: &str) -> Vec<UsercacheEntry> {
    let mut entries = Vec::new();
    for chunk in text.split('}') {
        let Some(name) = json_string_field(chunk, "name") else {
            continue;
        };
        let Some(uuid) = json_string_field(chunk, "uuid") else {
            continue;
        };
        if name.trim().is_empty() || uuid.trim().is_empty() {
            continue;
        }
        entries.push(UsercacheEntry {
            name: name.trim().to_owned(),
            uuid: uuid.trim().to_owned(),
        });
    }
    entries
}

/// 读取服务端目录下的 `usercache.json`；文件缺失/不可读返回 `None`（区别于"存在但为空"）。
pub fn read_usercache(server_dir: &Path) -> Option<Vec<UsercacheEntry>> {
    let text = std::fs::read_to_string(server_dir.join("usercache.json")).ok()?;
    Some(parse_usercache(&text))
}

/// 按玩家名查找（ASCII 大小写不敏感；返回 usercache 中的规范记录）。
pub fn find_by_name<'a>(entries: &'a [UsercacheEntry], name: &str) -> Option<&'a UsercacheEntry> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    entries
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(name))
}

/// 按 UUID 查找（忽略大小写与连字符；返回 usercache 中的规范记录）。
pub fn find_by_uuid<'a>(entries: &'a [UsercacheEntry], uuid: &str) -> Option<&'a UsercacheEntry> {
    let wanted = normalize_uuid(uuid);
    if wanted.is_empty() {
        return None;
    }
    entries
        .iter()
        .find(|entry| normalize_uuid(&entry.uuid) == wanted)
}

/// UUID 归一化：去连字符 + 小写（仅用于比较，不改变返回的原始值）。
pub fn normalize_uuid(uuid: &str) -> String {
    uuid.chars()
        .filter(|ch| *ch != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// 从一段文本中提取 `"<key>": "<value>"` 的字符串值（最小 JSON 字符串解码）。
fn json_string_field(chunk: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let index = chunk.find(&needle)?;
    let rest = &chunk[index + needle.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => {
                let escaped = chars.next()?;
                match escaped {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Some(decoded) =
                            u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                        {
                            out.push(decoded);
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CACHE: &str = r#"[
  {"name": "Alice", "uuid": "11111111-2222-3333-4444-555555555555", "expiresOn": "2027-01-01 00:00:00 +0000"},
  {"uuid": "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE", "name": "Bob", "expiresOn": "2027-01-01 00:00:00 +0000"},
  {"name": "NoUuid"},
  {"name": "Esc\"aped", "uuid": "99999999-8888-7777-6666-555555555555"}
]"#;

    #[test]
    fn parses_entries_ignoring_incomplete_and_decoding_escapes() {
        let entries = parse_usercache(CACHE);
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[0].name, "Alice");
        assert_eq!(entries[0].uuid, "11111111-2222-3333-4444-555555555555");
        assert_eq!(entries[1].name, "Bob");
        assert_eq!(entries[1].uuid, "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE");
        assert_eq!(entries[2].name, "Esc\"aped");
        assert!(parse_usercache("").is_empty());
        assert!(parse_usercache("not json").is_empty());
        assert!(parse_usercache("[{\"name\":\"\",\"uuid\":\"x\"}]").is_empty());
    }

    #[test]
    fn lookups_are_case_insensitive_and_uuid_dash_insensitive() {
        let entries = parse_usercache(CACHE);
        assert_eq!(find_by_name(&entries, "alice").unwrap().name, "Alice");
        assert_eq!(find_by_name(&entries, "  BOB ").unwrap().name, "Bob");
        assert!(find_by_name(&entries, "nobody").is_none());
        assert!(find_by_name(&entries, "  ").is_none());
        // UUID 大小写与连字符均可省略；返回规范记录。
        let by_uuid = find_by_uuid(&entries, "11111111222233334444555555555555").unwrap();
        assert_eq!(by_uuid.name, "Alice");
        let by_uuid = find_by_uuid(&entries, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        assert_eq!(by_uuid.name, "Bob");
        assert!(find_by_uuid(&entries, "00000000-0000-0000-0000-000000000000").is_none());
        assert!(find_by_uuid(&entries, "").is_none());
        assert_eq!(
            normalize_uuid("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"),
            "aaaaaaaabbbbccccddddeeeeeeeeeeee"
        );
    }

    #[test]
    fn read_usercache_distinguishes_missing_from_empty() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-usercache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_usercache(&dir).is_none(), "缺失文件应返回 None");
        std::fs::write(dir.join("usercache.json"), "[]").unwrap();
        assert_eq!(read_usercache(&dir), Some(Vec::new()));
        std::fs::write(
            dir.join("usercache.json"),
            "[{\"name\":\"Alice\",\"uuid\":\"11111111-2222-3333-4444-555555555555\"}]",
        )
        .unwrap();
        let entries = read_usercache(&dir).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            find_by_name(&entries, "Alice").unwrap().uuid,
            entries[0].uuid
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
