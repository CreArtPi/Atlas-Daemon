//! 插件命令参数规格（`atlas.set_command_args`）：解析、用法渲染、参数数量校验与补全候选。
//!
//! 规格语法：空白分隔的参数声明，按位置对应命令参数：
//! - `<name>`：必填自由文本参数；
//! - `[name]`：可选自由文本参数；
//! - `<name:a|b|c>` / `[name:a|b|c]`：带补全候选（候选仅作建议，不强制校验取值）。
//!
//! 示例：`<player> [count:1|2|3]` → 用法 `!!give <player> [count]`。
//! 插件命令参数按空白分隔（原型；不支持引号/转义）。

/// 单个命令参数声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArgSpec {
    pub name: String,
    pub required: bool,
    pub candidates: Vec<String>,
}

const MAX_ARGS: usize = 8;
const MAX_SPEC_LEN: usize = 256;
const MAX_NAME_LEN: usize = 32;
const MAX_CANDIDATE_LEN: usize = 32;

fn valid_arg_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if name.len() > MAX_NAME_LEN || !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 解析参数规格；非法时返回可直接展示的原因。
pub(crate) fn parse_arg_spec(spec: &str) -> Result<Vec<ArgSpec>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("参数规格不能为空".to_owned());
    }
    if spec.len() > MAX_SPEC_LEN {
        return Err(format!("参数规格过长（上限 {MAX_SPEC_LEN} 字节）"));
    }
    let mut args = Vec::new();
    for token in spec.split_whitespace() {
        if args.len() >= MAX_ARGS {
            return Err(format!("命令参数最多 {MAX_ARGS} 个"));
        }
        let (required, body) =
            if let Some(inner) = token.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
                (true, inner)
            } else if let Some(inner) = token.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
                (false, inner)
            } else {
                return Err(format!(
                    "参数 `{token}` 必须写成 `<name>`（必填）或 `[name]`（可选）"
                ));
            };
        let (name, candidates) = match body.split_once(':') {
            Some((name, candidates)) => {
                let candidates: Vec<String> = candidates
                    .split('|')
                    .map(str::trim)
                    .filter(|candidate| !candidate.is_empty())
                    .map(str::to_owned)
                    .collect();
                if candidates.is_empty() {
                    return Err(format!("参数 `{token}` 的候选列表为空"));
                }
                (name.trim(), candidates)
            }
            None => (body.trim(), Vec::new()),
        };
        if !valid_arg_name(name) {
            return Err(format!(
                "参数名 `{name}` 非法（字母/数字/下划线/连字符，首字符为字母或下划线，≤{MAX_NAME_LEN}）"
            ));
        }
        for candidate in &candidates {
            if candidate.len() > MAX_CANDIDATE_LEN
                || candidate
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '|' | '<' | '>' | '[' | ']'))
            {
                return Err(format!(
                    "候选 `{candidate}` 非法（≤{MAX_CANDIDATE_LEN} 字符，不含空白与 | < > [ ]）"
                ));
            }
        }
        args.push(ArgSpec {
            name: name.to_owned(),
            required,
            candidates,
        });
    }
    Ok(args)
}

/// 用法片段：`<player> [count]`。
pub(crate) fn usage_of(spec: &[ArgSpec]) -> String {
    spec.iter()
        .map(|arg| {
            if arg.required {
                format!("<{}>", arg.name)
            } else {
                format!("[{}]", arg.name)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 统计必填/总参数数。
pub(crate) fn required_count(spec: &[ArgSpec]) -> usize {
    spec.iter().filter(|arg| arg.required).count()
}

/// 校验参数数量；返回可读错误（不含 `用法` 前缀，由调用方拼接）。
pub(crate) fn validate_arg_count(spec: &[ArgSpec], args: &str) -> Result<(), String> {
    let count = args.split_whitespace().count();
    let required = required_count(spec);
    let total = spec.len();
    if count < required || count > total {
        return Err(format!(
            "参数数量不符（需要 {required}–{total} 个，实际 {count} 个）"
        ));
    }
    Ok(())
}

/// 当前正在输入的参数位置的候选（按前缀过滤；不含 `完整触发词` 前缀）。
pub(crate) fn suggest_candidates(spec: &[ArgSpec], args_prefix: &str) -> Vec<String> {
    let trailing_space = args_prefix.is_empty() || args_prefix.ends_with(' ');
    let tokens: Vec<&str> = args_prefix.split_whitespace().collect();
    let position = if trailing_space {
        tokens.len()
    } else {
        tokens.len().saturating_sub(1)
    };
    let current = if trailing_space {
        ""
    } else {
        tokens.last().copied().unwrap_or("")
    };
    let Some(arg) = spec.get(position) else {
        return Vec::new();
    };
    arg.candidates
        .iter()
        .filter(|candidate| candidate.starts_with(current))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usage_validates_and_suggests() {
        let spec = parse_arg_spec("<player> [count:1|2|3]").unwrap();
        assert_eq!(usage_of(&spec), "<player> [count]");
        assert_eq!(required_count(&spec), 1);
        assert!(validate_arg_count(&spec, "").is_err());
        assert!(validate_arg_count(&spec, "Alice").is_ok());
        assert!(validate_arg_count(&spec, "Alice 2").is_ok());
        assert!(validate_arg_count(&spec, "Alice 2 3").is_err());
        assert!(suggest_candidates(&spec, "").is_empty());
        assert_eq!(suggest_candidates(&spec, "Alice "), vec!["1", "2", "3"]);
        assert_eq!(suggest_candidates(&spec, "Alice 2"), vec!["2"]);
        assert!(suggest_candidates(&spec, "Alice 2 3").is_empty());
    }

    #[test]
    fn rejects_malformed_specs() {
        for bad in [
            "",
            "player",
            "<player",
            "<>",
            "<player:|>",
            "<1bad>",
            "<player> [a] [b] [c] [d] [e] [f] [g] [h] [i]",
            "<player> [a] [b] [c] [d] [e] [f] [g] [h]",
        ] {
            assert!(parse_arg_spec(bad).is_err(), "should reject `{bad}`");
        }
        // 纯可选参数合法。
        let spec = parse_arg_spec("[count:1|2]").unwrap();
        assert_eq!(usage_of(&spec), "[count]");
        assert!(validate_arg_count(&spec, "").is_ok());
        assert!(validate_arg_count(&spec, "1 2").is_err());
    }
}
