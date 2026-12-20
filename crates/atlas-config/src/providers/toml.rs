//! TOML Provider：基于 `toml_edit` 的格式/注释保留解析与编辑。
//!
//! - 解析：TOML → `ConfigValue`（表→Map、数组→List、数组表→List<Map>、内联表→Map、
//!   日期时间→字符串、字符串/整数/浮点/布尔原样）；TOML 无 null（`ConfigValue::Null` 不允许写入）。
//! - 编辑：通过 `toml_edit::DocumentMut` 按路径设置/删除/替换，保留未改区域的注释/空白/顺序；
//!   整文档替换（`SetDocument` 或 `Canonical`）由 `ConfigValue` 重建（注释丢失，返回警告）。
//! - 不支持：TOML 根为标量/数组；TOML null；超出大小/深度限制。

use atlas_core::config::ConfigValue;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

use crate::document::{
    ConfigDocument, ConfigEdit, ConfigFormat, ConfigSource, ConfigWarning, EditOutcome,
    ProviderCapabilities, RewritePolicy, Span, SyntaxTree, TextEncoding, TextStyle,
};
use crate::error::{ConfigError, ConfigErrorCode, ConfigResult};
use crate::provider::{ConfigProvider, Limits};
use crate::value::PathSegment;

/// TOML 文档（无独立 CST：编辑时重新解析当前文本交给 `toml_edit`）。
#[derive(Debug, Clone)]
pub struct TomlDoc {
    pub style: TextStyle,
}

fn toml_error(message: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::ConfigParseError, message.into())
}

fn item_to_value(item: &Item) -> ConfigValue {
    match item {
        Item::None => ConfigValue::Null,
        Item::Value(value) => value_to_value(value),
        Item::Table(table) => table_to_value(table),
        Item::ArrayOfTables(tables) => {
            ConfigValue::List(tables.iter().map(|table| table_to_value(table)).collect())
        }
    }
}

fn table_to_value(table: &Table) -> ConfigValue {
    ConfigValue::Map(
        table
            .iter()
            .map(|(key, item)| (key.to_owned(), item_to_value(item)))
            .collect(),
    )
}

fn value_to_value(value: &Value) -> ConfigValue {
    match value {
        Value::String(text) => ConfigValue::Str(text.value().to_owned()),
        Value::Integer(number) => ConfigValue::Int(*number.value()),
        Value::Float(number) => ConfigValue::Float(*number.value()),
        Value::Boolean(flag) => ConfigValue::Bool(*flag.value()),
        Value::Datetime(datetime) => ConfigValue::Str(datetime.value().to_string()),
        Value::Array(array) => ConfigValue::List(array.iter().map(value_to_value).collect()),
        Value::InlineTable(table) => ConfigValue::Map(
            table
                .iter()
                .map(|(key, value)| (key.to_owned(), value_to_value(value)))
                .collect(),
        ),
    }
}

fn check_depth(value: &ConfigValue, depth: usize, limits: &Limits) -> ConfigResult<()> {
    if depth > limits.max_depth {
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigValueTooLarge,
            format!("TOML 嵌套深度超过上限 {}（或循环引用）", limits.max_depth),
        ));
    }
    match value {
        ConfigValue::Map(entries) => {
            for (_, child) in entries {
                check_depth(child, depth + 1, limits)?;
            }
        }
        ConfigValue::List(items) => {
            for child in items {
                check_depth(child, depth + 1, limits)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_document(text: &str, limits: &Limits) -> ConfigResult<ConfigValue> {
    if text.len() > limits.max_file_bytes {
        return Err(ConfigError::new(
            ConfigErrorCode::ConfigValueTooLarge,
            format!(
                "TOML 文件 {} 字节超过上限 {} 字节",
                text.len(),
                limits.max_file_bytes
            ),
        ));
    }
    let document: DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| toml_error(format!("TOML 解析错误：{error}")))?;
    let value = table_to_value(document.as_table());
    check_depth(&value, 0, limits)?;
    Ok(value)
}

fn scalar_value(value: &ConfigValue) -> ConfigResult<Value> {
    match value {
        ConfigValue::Bool(flag) => Ok(Value::from(*flag)),
        ConfigValue::Int(number) => Ok(Value::from(*number)),
        ConfigValue::Float(number) => {
            if number.is_finite() {
                Ok(Value::from(*number))
            } else {
                Err(ConfigError::new(
                    ConfigErrorCode::ConfigValidationError,
                    "TOML 不支持非有限浮点数",
                ))
            }
        }
        ConfigValue::Str(text) => {
            // 含换行/控制字符时使用多行基本字符串，否则普通字符串。
            Ok(Value::from(text.clone()))
        }
        ConfigValue::Null => Err(ConfigError::new(
            ConfigErrorCode::ConfigValidationError,
            "TOML 不支持 null（请删除该字段而非写入 null）",
        )),
        ConfigValue::List(_) | ConfigValue::Map(_) => {
            Err(ConfigError::invalid_argument("内部错误：期望标量值"))
        }
    }
}

fn value_to_toml_value(value: &ConfigValue) -> ConfigResult<Value> {
    match value {
        ConfigValue::List(items) => {
            let mut array = Array::new();
            for item in items {
                match item {
                    ConfigValue::Map(_) => {
                        array.push(Value::InlineTable(map_to_inline_table(item)?));
                    }
                    _ => array.push(value_to_toml_value(item)?),
                }
            }
            Ok(Value::Array(array))
        }
        ConfigValue::Map(_) => Ok(Value::InlineTable(map_to_inline_table(value)?)),
        other => scalar_value(other),
    }
}

fn map_to_inline_table(value: &ConfigValue) -> ConfigResult<InlineTable> {
    let ConfigValue::Map(entries) = value else {
        return Err(ConfigError::invalid_argument("期望映射"));
    };
    let mut table = InlineTable::new();
    for (key, item) in entries {
        let value = value_to_toml_value(item)?;
        table.insert(key, value);
    }
    Ok(table)
}

fn map_to_table(value: &ConfigValue, limits: &Limits) -> ConfigResult<Table> {
    let ConfigValue::Map(entries) = value else {
        return Err(ConfigError::invalid_argument("TOML 根文档必须是表"));
    };
    let mut table = Table::new();
    for (key, item) in entries {
        let converted = value_to_item(item, limits)?;
        table.insert(key, converted);
    }
    Ok(table)
}

fn value_to_item(value: &ConfigValue, limits: &Limits) -> ConfigResult<Item> {
    check_depth(value, 0, limits)?;
    match value {
        ConfigValue::Map(entries) if !entries.is_empty() => {
            // 映射：含数组的表用 Table；数组元素中的映射用内联表（由父级数组转换处理）
            let mut table = Table::new();
            for (key, item) in entries {
                table.insert(key, value_to_item(item, limits)?);
            }
            Ok(Item::Table(table))
        }
        ConfigValue::Map(_) => Ok(Item::Value(Value::InlineTable(InlineTable::new()))),
        ConfigValue::List(items) => Ok(Item::Value(value_to_toml_value(&ConfigValue::List(
            items.clone(),
        ))?)),
        ConfigValue::Null => Err(ConfigError::new(
            ConfigErrorCode::ConfigValidationError,
            "TOML 不支持 null（请删除该字段而非写入 null）",
        )),
        other => Ok(Item::Value(scalar_value(other)?)),
    }
}

fn set_in_table(
    table: &mut Table,
    segments: &[PathSegment],
    value: &ConfigValue,
    limits: &Limits,
) -> ConfigResult<()> {
    let (first, rest) = segments.split_first().expect("non-empty");
    match first {
        PathSegment::Key(key) => {
            if rest.is_empty() {
                let item = value_to_item(value, limits)?;
                table.insert(key, item);
                Ok(())
            } else {
                let entry = table.entry(key).or_insert(Item::None);
                set_in_item(entry, rest, value, limits)
            }
        }
        PathSegment::Index(_) => Err(ConfigError::invalid_argument(
            "TOML 表不能直接以数组下标作为键路径（请从数组字段进入）",
        )),
    }
}

fn set_in_item(
    item: &mut Item,
    segments: &[PathSegment],
    value: &ConfigValue,
    limits: &Limits,
) -> ConfigResult<()> {
    if segments.is_empty() {
        *item = value_to_item(value, limits)?;
        return Ok(());
    }
    match segments.first().expect("non-empty") {
        PathSegment::Key(key) => {
            if item.is_none() {
                *item = Item::Table(Table::new());
            }
            if let Some(table) = item.as_table_mut() {
                return set_in_table(table, segments, value, limits);
            }
            if let Some(inline) = item
                .as_value_mut()
                .and_then(|value| value.as_inline_table_mut())
            {
                if segments.len() == 1 {
                    inline.insert(key, value_to_toml_value(value)?);
                    return Ok(());
                }
                let entry = inline
                    .entry(key.clone())
                    .or_insert_with(|| Value::InlineTable(InlineTable::new()));
                return set_in_value(entry, &segments[1..], value, limits);
            }
            Err(ConfigError::new(
                ConfigErrorCode::ConfigUnsupportedEdit,
                format!("TOML 路径中间节点不是表：`{key}`"),
            ))
        }
        PathSegment::Index(index) => {
            if let Some(tables) = item.as_array_of_tables_mut() {
                if segments.len() == 1 {
                    if *index == tables.len() {
                        let ConfigValue::Map(_) = value else {
                            return Err(ConfigError::invalid_argument(
                                "TOML 数组表元素必须是表（map）",
                            ));
                        };
                        tables.push(map_to_table(value, limits)?);
                        return Ok(());
                    }
                    return Err(ConfigError::new(
                        ConfigErrorCode::ConfigUnsupportedEdit,
                        "替换整个 TOML 数组表元素暂不支持；请按其子路径设置",
                    ));
                }
                if *index > tables.len() {
                    return Err(ConfigError::invalid_argument(format!(
                        "TOML 数组表下标越界：{index}（长度 {}）",
                        tables.len()
                    )));
                }
                if *index == tables.len() {
                    tables.push(Table::new());
                }
                let table = tables
                    .get_mut(*index)
                    .ok_or_else(|| ConfigError::internal("TOML 数组表索引失效"))?;
                return set_in_table(table, &segments[1..], value, limits);
            }
            let Some(toml_value) = item.as_value_mut() else {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnsupportedEdit,
                    "TOML 路径中间节点不是数组",
                ));
            };
            set_in_value(toml_value, segments, value, limits)
        }
    }
}

fn set_in_value(
    value: &mut Value,
    segments: &[PathSegment],
    new_value: &ConfigValue,
    limits: &Limits,
) -> ConfigResult<()> {
    if segments.is_empty() {
        *value = value_to_toml_value(new_value)?;
        return Ok(());
    }
    match segments.first().expect("non-empty") {
        PathSegment::Key(key) => {
            let Some(inline) = value.as_inline_table_mut() else {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnsupportedEdit,
                    "TOML 路径中间节点不是表（仅支持普通表/内联表）",
                ));
            };
            let (first, rest) = segments.split_first().expect("non-empty");
            let PathSegment::Key(key) = first else {
                unreachable!()
            };
            if rest.is_empty() {
                inline.insert(key.clone(), value_to_toml_value(new_value)?);
                return Ok(());
            }
            let entry = inline
                .entry(key.clone())
                .or_insert_with(|| Value::InlineTable(InlineTable::new()));
            set_in_value(entry, rest, new_value, limits)
        }
        PathSegment::Index(index) => {
            let Some(array) = value.as_array_mut() else {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigUnsupportedEdit,
                    "TOML 路径中间节点不是数组",
                ));
            };
            if *index > array.len() {
                return Err(ConfigError::invalid_argument(format!(
                    "TOML 数组下标越界：{index}（长度 {}）",
                    array.len()
                )));
            }
            if segments.len() == 1 {
                let converted = value_to_toml_value(new_value)?;
                if *index == array.len() {
                    array.push(converted);
                } else {
                    array.replace(*index, converted);
                }
                return Ok(());
            }
            if *index >= array.len() {
                return Err(ConfigError::new(
                    ConfigErrorCode::ConfigPathForbidden,
                    format!("TOML 数组下标不存在：{index}"),
                ));
            }
            let element = array
                .get_mut(*index)
                .ok_or_else(|| ConfigError::internal("TOML 数组元素索引失效"))?;
            set_in_value(element, &segments[1..], new_value, limits)
        }
    }
}

fn delete_in_table(table: &mut Table, segments: &[PathSegment]) -> ConfigResult<bool> {
    let (first, rest) = segments.split_first().expect("non-empty");
    match first {
        PathSegment::Key(key) => {
            if rest.is_empty() {
                return Ok(table.remove(key).is_some());
            }
            let Some(item) = table.get_mut(key) else {
                return Ok(false);
            };
            delete_in_item(item, rest)
        }
        PathSegment::Index(_) => Err(ConfigError::invalid_argument(
            "TOML 表不能直接以数组下标作为键路径",
        )),
    }
}

fn delete_in_item(item: &mut Item, segments: &[PathSegment]) -> ConfigResult<bool> {
    match segments.first().expect("non-empty") {
        PathSegment::Key(key) => {
            if let Some(table) = item.as_table_mut() {
                return delete_in_table(table, segments);
            }
            if let Some(inline) = item
                .as_value_mut()
                .and_then(|value| value.as_inline_table_mut())
            {
                if segments.len() == 1 {
                    return Ok(inline.remove(key).is_some());
                }
                let Some(child) = inline.get_mut(key) else {
                    return Ok(false);
                };
                return delete_in_value(child, &segments[1..]);
            }
            Ok(false)
        }
        PathSegment::Index(index) => {
            if let Some(tables) = item.as_array_of_tables_mut() {
                if *index >= tables.len() {
                    return Ok(false);
                }
                if segments.len() == 1 {
                    tables.remove(*index);
                    return Ok(true);
                }
                let Some(table) = tables.get_mut(*index) else {
                    return Ok(false);
                };
                return delete_in_table(table, &segments[1..]);
            }
            let Some(value) = item.as_value_mut() else {
                return Ok(false);
            };
            delete_in_value(value, segments)
        }
    }
}

fn delete_in_value(value: &mut Value, segments: &[PathSegment]) -> ConfigResult<bool> {
    match segments.first().expect("non-empty") {
        PathSegment::Key(key) => {
            let Some(inline) = value.as_inline_table_mut() else {
                return Ok(false);
            };
            if segments.len() == 1 {
                return Ok(inline.remove(key).is_some());
            }
            let Some(child) = inline.get_mut(key) else {
                return Ok(false);
            };
            delete_in_value(child, &segments[1..])
        }
        PathSegment::Index(index) => {
            let Some(array) = value.as_array_mut() else {
                return Ok(false);
            };
            if *index >= array.len() {
                return Ok(false);
            }
            if segments.len() == 1 {
                array.remove(*index);
                return Ok(true);
            }
            let Some(child) = array.get_mut(*index) else {
                return Ok(false);
            };
            delete_in_value(child, &segments[1..])
        }
    }
}

pub struct TomlProvider;

impl ConfigProvider for TomlProvider {
    fn format(&self) -> ConfigFormat {
        ConfigFormat::Toml
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            preserve_comments: true,
            preserve_formatting: true,
            preserve_order: true,
            structural_edits: true,
            canonical_rewrite: true,
        }
    }

    fn load(
        &self,
        _source: &ConfigSource,
        text: &str,
        encoding: TextEncoding,
        limits: &Limits,
    ) -> ConfigResult<ConfigDocument> {
        if !matches!(encoding, TextEncoding::Utf8 | TextEncoding::Utf8Bom) {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigFormatUnsupported,
                "TOML 仅支持 UTF-8 编码",
            ));
        }
        let value = parse_document(text, limits)?;
        let style = TextStyle {
            indent: "  ".to_owned(),
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned(),
            pretty: true,
        };
        Ok(ConfigDocument::new(
            ConfigFormat::Toml,
            value,
            text.to_owned(),
            encoding,
            style.clone(),
            SyntaxTree::Toml(TomlDoc { style }),
        ))
    }

    fn apply_edits(
        &self,
        doc: &ConfigDocument,
        edits: &[ConfigEdit],
        policy: RewritePolicy,
        limits: &Limits,
    ) -> ConfigResult<EditOutcome> {
        if !matches!(doc.syntax, SyntaxTree::Toml(_)) {
            return Err(ConfigError::internal("TOML Provider 收到非 TOML 文档"));
        }
        let mut text = doc.original.clone();
        let mut canonical = false;
        let mut warnings = Vec::new();
        for edit in edits {
            let mut document: DocumentMut =
                text.parse().map_err(|error: toml_edit::TomlError| {
                    toml_error(format!("TOML 解析错误：{error}"))
                })?;
            match edit {
                ConfigEdit::SetDocument { value } => {
                    if policy != RewritePolicy::Canonical {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigUnsupportedEdit,
                            "整文档替换需要显式 rewrite=canonical（会丢失 TOML 注释与原有排版）",
                        ));
                    }
                    let table = map_to_table(value, limits)?;
                    document = DocumentMut::new();
                    for (key, item) in table.iter() {
                        document.as_table_mut().insert(key, item.clone());
                    }
                    canonical = true;
                }
                ConfigEdit::Set { path, value } => {
                    if path.is_root() {
                        let ConfigValue::Map(entries) = value else {
                            return Err(ConfigError::invalid_argument("TOML 根文档必须是表"));
                        };
                        let table = map_to_table(value, limits)?;
                        let _ = entries;
                        document = DocumentMut::new();
                        for (key, item) in table.iter() {
                            document.as_table_mut().insert(key, item.clone());
                        }
                        canonical = true;
                    } else {
                        set_in_table(document.as_table_mut(), path.segments(), value, limits)?;
                    }
                }
                ConfigEdit::Delete { path } => {
                    if path.is_root() {
                        return Err(ConfigError::invalid_argument("不能删除根文档"));
                    }
                    if !delete_in_table(document.as_table_mut(), path.segments())? {
                        return Err(ConfigError::new(
                            ConfigErrorCode::ConfigPathForbidden,
                            format!("路径不存在：{}", path.display()),
                        ));
                    }
                }
            }
            text = document.to_string();
            parse_document(&text, limits).map_err(|error| {
                ConfigError::new(
                    ConfigErrorCode::ConfigParseError,
                    format!("编辑后 TOML 重新解析失败：{}", error.message),
                )
            })?;
        }
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "编辑后的 TOML 超过文件大小上限",
            ));
        }
        if canonical {
            warnings.push(ConfigWarning::new(
                "canonical_rewrite",
                "Canonical 重写：TOML 注释/现有排版按当前映射重新生成",
            ));
        }
        Ok(EditOutcome {
            text,
            canonical,
            warnings,
        })
    }

    fn serialize(&self, value: &ConfigValue, limits: &Limits) -> ConfigResult<String> {
        let table = map_to_table(value, limits)?;
        let mut document = DocumentMut::new();
        for (key, item) in table.iter() {
            document.as_table_mut().insert(key, item.clone());
        }
        let text = document.to_string();
        if text.len() > limits.max_file_bytes {
            return Err(ConfigError::new(
                ConfigErrorCode::ConfigValueTooLarge,
                "序列化后的 TOML 超过文件大小上限",
            ));
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::ConfigPath;

    fn limits() -> Limits {
        Limits::default()
    }

    fn load(text: &str) -> ConfigDocument {
        TomlProvider
            .load(
                &ConfigSource::Virtual {
                    provider: "test".to_owned(),
                },
                text,
                TextEncoding::Utf8,
                &limits(),
            )
            .unwrap()
    }

    fn apply(text: &str, edits: &[ConfigEdit]) -> String {
        let doc = load(text);
        TomlProvider
            .apply_edits(&doc, edits, RewritePolicy::PreserveOnly, &limits())
            .unwrap()
            .text
    }

    #[test]
    fn parse_and_preserve_comments() {
        let text = "# top comment\n[server]\nmotd = \"Hello\" # inline\nview-distance = 10\n\n[world]\nname = \"world\"\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("server.motd").unwrap()),
            Some(&ConfigValue::Str("Hello".to_owned()))
        );
        assert_eq!(
            crate::value::get_value(
                &doc.root,
                &ConfigPath::parse("server.view-distance").unwrap()
            ),
            Some(&ConfigValue::Int(10))
        );
        let edited = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("server.view-distance").unwrap(),
                value: ConfigValue::Int(12),
            }],
        );
        assert!(edited.contains("# top comment"), "{edited}");
        assert!(edited.contains("motd = \"Hello\" # inline"), "{edited}");
        assert!(edited.contains("view-distance = 12"), "{edited}");
    }

    #[test]
    fn add_table_key_array_and_delete() {
        let text = "[a]\nx = 1\nlist = [\"p1\", \"p2\"]\n";
        let added = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("a.y").unwrap(),
                value: ConfigValue::Str("new".to_owned()),
            }],
        );
        assert!(added.contains("x = 1"), "{added}");
        assert!(added.contains("y = \"new\""), "{added}");
        let array_set = apply(
            &added,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("a.list[1]").unwrap(),
                value: ConfigValue::Str("changed".to_owned()),
            }],
        );
        assert!(array_set.contains("\"p1\""), "{array_set}");
        assert!(array_set.contains("\"changed\""), "{array_set}");
        let appended = apply(
            &array_set,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("a.list[2]").unwrap(),
                value: ConfigValue::Str("p3".to_owned()),
            }],
        );
        assert!(appended.contains("\"p3\""), "{appended}");
        let deleted = apply(
            &appended,
            &[ConfigEdit::Delete {
                path: ConfigPath::parse("a.x").unwrap(),
            }],
        );
        assert!(!deleted.contains("x = 1"), "{deleted}");
        let new_table = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("b.flag").unwrap(),
                value: ConfigValue::Bool(true),
            }],
        );
        assert!(new_table.contains("[b]"), "{new_table}");
        assert!(new_table.contains("flag = true"), "{new_table}");
    }

    #[test]
    fn arrays_of_tables_and_inline_tables_parse() {
        let text = "[[items]]\nname = \"a\"\n\n[[items]]\nname = \"b\"\n\n[extra]\ninline = { k = 1, s = \"x\" }\n";
        let doc = load(text);
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("items[1].name").unwrap()),
            Some(&ConfigValue::Str("b".to_owned()))
        );
        assert_eq!(
            crate::value::get_value(&doc.root, &ConfigPath::parse("extra.inline.k").unwrap()),
            Some(&ConfigValue::Int(1))
        );
        let edited = apply(
            text,
            &[ConfigEdit::Set {
                path: ConfigPath::parse("items[0].name").unwrap(),
                value: ConfigValue::Str("z".to_owned()),
            }],
        );
        assert!(edited.contains("name = \"z\""), "{edited}");
        assert!(edited.contains("name = \"b\""), "{edited}");
    }

    #[test]
    fn null_and_invalid_toml_rejected() {
        let doc = load("a = 1\n");
        let err = TomlProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::Set {
                    path: ConfigPath::parse("a").unwrap(),
                    value: ConfigValue::Null,
                }],
                RewritePolicy::PreserveOnly,
                &limits(),
            )
            .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigValidationError);
        for bad in ["a = ", "[a\nb = 1", "a = 1\na = 2\n"] {
            assert!(
                TomlProvider
                    .load(
                        &ConfigSource::Virtual {
                            provider: "test".to_owned()
                        },
                        bad,
                        TextEncoding::Utf8,
                        &limits()
                    )
                    .is_err(),
                "should reject: {bad}"
            );
        }
    }

    #[test]
    fn canonical_rewrite_warns() {
        let doc = load("# c\na = 1\n");
        let value = ConfigValue::Map(vec![(
            "b".to_owned(),
            ConfigValue::Map(vec![("x".to_owned(), ConfigValue::Int(2))]),
        )]);
        let err = TomlProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument {
                    value: value.clone(),
                }],
                RewritePolicy::PreserveOnly,
                &limits(),
            )
            .unwrap_err();
        assert_eq!(err.code, ConfigErrorCode::ConfigUnsupportedEdit);
        let outcome = TomlProvider
            .apply_edits(
                &doc,
                &[ConfigEdit::SetDocument { value }],
                RewritePolicy::Canonical,
                &limits(),
            )
            .unwrap();
        assert!(outcome.canonical);
        assert!(outcome.text.contains("[b]"));
        assert!(outcome.text.contains("x = 2"));
        let _ = Span::new(0, 0);
    }
}
