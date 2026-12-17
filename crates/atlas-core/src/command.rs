//! 命令树（M0）：字面量、参数节点、权限要求、回调与补全。
//!
//! 对应《Atlas-MCDR-rust》FR-CMD-03、FR-CMD-05 与附录 A.1 的命令树语义子集：
//! - 节点类型：`Literal`（可含别名）、`Integer`、`Float`、`Boolean`、`Text`、`QuotedText`、
//!   `GreedyText`、`Enumeration`；
//! - 节点可挂 `runs` 回调与 `requires` 最低权限等级；权限由 [`PermissionResolver`] 解析；
//! - `Literal` 按整词精确匹配，参数节点匹配失败给出 `InvalidArgument`；
//! - 解析到叶子且输入耗尽时执行 `runs`；输入多余或缺少参数给出明确错误，不静默失败；
//! - `suggest` 支持字面量、`Enumeration`、`Boolean` 与自定义建议回调。
//!
//! 与完整 MCDR 命令树的差异（有意留待后续增量）：
//! - 未实现 `CountingLiteral`、节点级 `on_error` / `precondition` / `redirects`；
//! - 未实现节点级 `requires` 之外的任意谓词 `Requirement`；
//! - 一次 `execute` 只调用最深命中节点的 `runs`，不做多节点级联。

use std::fmt;
use std::sync::Arc;

use crate::permission::{PermissionFile, PermissionLevel};

/// 命令来源；权限等级由 [`PermissionResolver`] 解析。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    /// 控制台输入：视为所有者（FR-PERM-01）。
    Console,
    /// 游戏内玩家。
    Player(String),
    /// 插件发起的命令：MCDR 语义下权限最高。
    Plugin(String),
    /// 来自跨服/远程来源的命令，映射到明确的权限主体（FR-PERM-03）。
    Remote { principal: String },
}

/// 命令来源的权限解析。
pub trait PermissionResolver {
    fn level_of(&self, source: &CommandSource) -> PermissionLevel;
}

/// 默认解析：控制台与插件视为所有者；玩家按 `permission.yml`；远程按映射后的权限主体查 `permission.yml`。
impl PermissionResolver for PermissionFile {
    fn level_of(&self, source: &CommandSource) -> PermissionLevel {
        match source {
            CommandSource::Console => PermissionLevel::Owner,
            CommandSource::Plugin(_) => PermissionLevel::Owner,
            CommandSource::Player(name) => self.effective_level(name),
            CommandSource::Remote { principal } => self.effective_level(principal),
        }
    }
}

/// 一个参数解析后的取值。
#[derive(Debug, Clone, PartialEq)]
pub enum ArgValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

/// 命令执行上下文：来源、原始命令与已解析参数。
#[derive(Debug, Clone, PartialEq)]
pub struct CommandContext {
    pub source: CommandSource,
    pub raw: String,
    pub args: Vec<(String, ArgValue)>,
}

impl CommandContext {
    pub fn arg(&self, name: &str) -> Option<&ArgValue> {
        self.args
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    }

    pub fn str(&self, name: &str) -> Option<&str> {
        match self.arg(name) {
            Some(ArgValue::Str(s)) => Some(s),
            _ => None,
        }
    }

    pub fn int(&self, name: &str) -> Option<i64> {
        match self.arg(name) {
            Some(ArgValue::Int(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn float(&self, name: &str) -> Option<f64> {
        match self.arg(name) {
            Some(ArgValue::Float(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        match self.arg(name) {
            Some(ArgValue::Bool(v)) => Some(*v),
            _ => None,
        }
    }
}

/// 命令错误；错误信息面向用户，不静默失败（FR-CMD-05）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    UnknownCommand(String),
    UnknownArgument(String),
    RequirementNotMet(PermissionLevel),
    InvalidArgument { name: String, reason: String },
    MissingArgument(String),
    Syntax(String),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::UnknownCommand(name) => write!(f, "unknown command: {name}"),
            CommandError::UnknownArgument(name) => write!(f, "unknown argument: {name}"),
            CommandError::RequirementNotMet(level) => {
                write!(f, "permission denied: requires {level}")
            }
            CommandError::InvalidArgument { name, reason } => {
                write!(f, "invalid argument `{name}`: {reason}")
            }
            CommandError::MissingArgument(name) => write!(f, "missing argument: {name}"),
            CommandError::Syntax(reason) => write!(f, "syntax error: {reason}"),
        }
    }
}

impl std::error::Error for CommandError {}

/// 节点类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Literal,
    Integer,
    Float,
    Boolean,
    Text,
    QuotedText,
    GreedyText,
    Enumeration,
}

type Callback = Arc<dyn Fn(&CommandContext) + Send + Sync>;
type SuggestCallback = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;

/// 命令树节点。
#[derive(Clone)]
pub struct CommandNode {
    kind: NodeKind,
    names: Vec<String>,
    enum_values: Vec<String>,
    children: Vec<CommandNode>,
    requirement: Option<PermissionLevel>,
    runs: Option<Callback>,
    suggests: Option<SuggestCallback>,
}

impl CommandNode {
    fn base(kind: NodeKind, names: Vec<String>, enum_values: Vec<String>) -> Self {
        Self {
            kind,
            names,
            enum_values,
            children: Vec::new(),
            requirement: None,
            runs: None,
            suggests: None,
        }
    }

    /// 字面量节点；`names` 的第一个为主名，其余为别名。
    pub fn literal(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::base(
            NodeKind::Literal,
            names.into_iter().map(Into::into).collect(),
            Vec::new(),
        )
    }

    pub fn integer(name: impl Into<String>) -> Self {
        Self::base(NodeKind::Integer, vec![name.into()], Vec::new())
    }

    pub fn float(name: impl Into<String>) -> Self {
        Self::base(NodeKind::Float, vec![name.into()], Vec::new())
    }

    pub fn boolean(name: impl Into<String>) -> Self {
        Self::base(NodeKind::Boolean, vec![name.into()], Vec::new())
    }

    pub fn text(name: impl Into<String>) -> Self {
        Self::base(NodeKind::Text, vec![name.into()], Vec::new())
    }

    pub fn quoted_text(name: impl Into<String>) -> Self {
        Self::base(NodeKind::QuotedText, vec![name.into()], Vec::new())
    }

    pub fn greedy_text(name: impl Into<String>) -> Self {
        Self::base(NodeKind::GreedyText, vec![name.into()], Vec::new())
    }

    pub fn enumeration(
        name: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::base(
            NodeKind::Enumeration,
            vec![name.into()],
            values.into_iter().map(Into::into).collect(),
        )
    }

    /// 追加子节点。
    pub fn then(mut self, child: CommandNode) -> Self {
        self.children.push(child);
        self
    }

    /// 要求来源达到的最低权限等级。
    pub fn requires(mut self, level: PermissionLevel) -> Self {
        self.requirement = Some(level);
        self
    }

    /// 注册执行回调。
    pub fn runs(mut self, callback: impl Fn(&CommandContext) + Send + Sync + 'static) -> Self {
        self.runs = Some(Arc::new(callback));
        self
    }

    /// 注册补全回调；优先于枚举/布尔默认建议。
    pub fn suggests(
        mut self,
        callback: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
    ) -> Self {
        self.suggests = Some(Arc::new(callback));
        self
    }

    pub fn kind(&self) -> NodeKind {
        self.kind
    }

    pub fn is_literal(&self) -> bool {
        self.kind == NodeKind::Literal
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn enum_values(&self) -> &[String] {
        &self.enum_values
    }

    fn arg_name(&self) -> &str {
        self.names.first().map(String::as_str).unwrap_or("")
    }

    fn display_name(&self) -> String {
        self.names.first().cloned().unwrap_or_default()
    }

    fn matches_literal(&self, token: &str) -> bool {
        self.kind == NodeKind::Literal && self.names.iter().any(|n| n == token)
    }

    fn accepts_token(&self, token: &str) -> bool {
        match self.kind {
            NodeKind::Literal => self.matches_literal(token),
            NodeKind::Integer => token.parse::<i64>().is_ok(),
            NodeKind::Float => token.parse::<f64>().is_ok(),
            NodeKind::Boolean => matches!(token.to_ascii_lowercase().as_str(), "true" | "false"),
            NodeKind::Enumeration => self.enum_values.iter().any(|v| v == token),
            NodeKind::Text | NodeKind::QuotedText | NodeKind::GreedyText => !token.is_empty(),
        }
    }
}

/// 命令树。
#[derive(Clone)]
pub struct CommandTree {
    root: CommandNode,
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    fn at_end(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn skip_spaces(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn read_word(&mut self) -> &'a str {
        self.skip_spaces();
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                break;
            }
            self.pos += c.len_utf8();
        }
        &self.input[start..self.pos]
    }

    fn read_quoted(&mut self, quote: char) -> Result<String, CommandError> {
        self.pos += quote.len_utf8();
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(CommandError::Syntax(
                    "unterminated quoted string".to_owned(),
                ));
            };
            self.pos += c.len_utf8();
            if c == quote {
                break;
            }
            if c == '\\' {
                let Some(esc) = self.peek() else {
                    return Err(CommandError::Syntax("unterminated escape".to_owned()));
                };
                self.pos += esc.len_utf8();
                out.push(match esc {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    other => other,
                });
            } else {
                out.push(c);
            }
        }
        Ok(out)
    }

    fn remaining_word(&self) -> String {
        self.rest()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_owned()
    }
}

fn validate_node(node: &CommandNode) -> Result<(), CommandError> {
    if node.names.is_empty() || node.names.iter().any(|n| n.trim().is_empty()) {
        return Err(CommandError::Syntax(
            "node names must be non-empty".to_owned(),
        ));
    }
    if node.kind == NodeKind::Enumeration && node.enum_values.is_empty() {
        return Err(CommandError::Syntax(format!(
            "enumeration `{}` needs at least one value",
            node.arg_name()
        )));
    }
    for child in &node.children {
        validate_node(child)?;
    }
    Ok(())
}

fn parse_argument(node: &CommandNode, parser: &mut Parser) -> Result<ArgValue, CommandError> {
    let name = node.arg_name().to_owned();
    if node.kind == NodeKind::GreedyText {
        parser.skip_spaces();
        let rest = parser.rest().trim_end().to_owned();
        if rest.is_empty() {
            return Err(CommandError::MissingArgument(name));
        }
        parser.pos = parser.input.len();
        return Ok(ArgValue::Str(rest));
    }

    let token =
        if node.kind == NodeKind::QuotedText && matches!(parser.peek(), Some('"') | Some('\'')) {
            let quote = parser.peek().unwrap();
            parser
                .read_quoted(quote)
                .map_err(|e| CommandError::InvalidArgument {
                    name: name.clone(),
                    reason: e.to_string(),
                })?
        } else {
            let word = parser.read_word();
            if word.is_empty() {
                return Err(CommandError::MissingArgument(name));
            }
            word.to_owned()
        };

    match node.kind {
        NodeKind::Integer => {
            token
                .parse::<i64>()
                .map(ArgValue::Int)
                .map_err(|_| CommandError::InvalidArgument {
                    name,
                    reason: format!("expected integer, got `{token}`"),
                })
        }
        NodeKind::Float => {
            token
                .parse::<f64>()
                .map(ArgValue::Float)
                .map_err(|_| CommandError::InvalidArgument {
                    name,
                    reason: format!("expected number, got `{token}`"),
                })
        }
        NodeKind::Boolean => match token.to_ascii_lowercase().as_str() {
            "true" => Ok(ArgValue::Bool(true)),
            "false" => Ok(ArgValue::Bool(false)),
            _ => Err(CommandError::InvalidArgument {
                name,
                reason: format!("expected true or false, got `{token}`"),
            }),
        },
        NodeKind::Enumeration => {
            if node.enum_values.iter().any(|v| v == &token) {
                Ok(ArgValue::Str(token))
            } else {
                Err(CommandError::InvalidArgument {
                    name,
                    reason: format!("expected one of {:?}, got `{token}`", node.enum_values),
                })
            }
        }
        NodeKind::Text | NodeKind::QuotedText | NodeKind::GreedyText => Ok(ArgValue::Str(token)),
        NodeKind::Literal => unreachable!("literal nodes are handled by consume_node"),
    }
}

/// 尝试消费子节点；`Ok(false)` 表示不是这个节点（调用方回滚位置与参数）。
fn consume_node(
    node: &CommandNode,
    parser: &mut Parser,
    ctx: &mut CommandContext,
    resolver: &dyn PermissionResolver,
) -> Result<bool, CommandError> {
    if node.is_literal() {
        let token = parser.read_word();
        if token.is_empty() || !node.matches_literal(token) {
            return Ok(false);
        }
        parse_from(node, parser, ctx, resolver)?;
        Ok(true)
    } else {
        let value = parse_argument(node, parser)?;
        ctx.args.push((node.arg_name().to_owned(), value));
        parse_from(node, parser, ctx, resolver)?;
        Ok(true)
    }
}

fn parse_from(
    node: &CommandNode,
    parser: &mut Parser,
    ctx: &mut CommandContext,
    resolver: &dyn PermissionResolver,
) -> Result<(), CommandError> {
    if let Some(required) = node.requirement {
        if resolver.level_of(&ctx.source) < required {
            return Err(CommandError::RequirementNotMet(required));
        }
    }

    parser.skip_spaces();
    if !parser.at_end() {
        let mut first_err: Option<CommandError> = None;
        for child in &node.children {
            let saved_pos = parser.pos;
            let saved_args = ctx.args.len();
            match consume_node(child, parser, ctx, resolver) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    parser.pos = saved_pos;
                    ctx.args.truncate(saved_args);
                }
                Err(e) => {
                    parser.pos = saved_pos;
                    ctx.args.truncate(saved_args);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        return Err(
            first_err.unwrap_or_else(|| CommandError::UnknownArgument(parser.remaining_word()))
        );
    }

    if let Some(callback) = &node.runs {
        callback(ctx);
        return Ok(());
    }
    if let Some(child) = node.children.first() {
        return Err(CommandError::MissingArgument(child.display_name()));
    }
    Err(CommandError::Syntax(format!(
        "command `{}` has no handler",
        node.display_name()
    )))
}

impl CommandTree {
    /// 构建命令树；根节点必须是带名字的 `Literal`。
    pub fn new(root: CommandNode) -> Result<Self, CommandError> {
        if !root.is_literal() {
            return Err(CommandError::Syntax(
                "root node must be a literal".to_owned(),
            ));
        }
        validate_node(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &CommandNode {
        &self.root
    }

    /// 解析并执行一行命令；成功时返回含参数与来源的上下文。
    pub fn execute(
        &self,
        line: &str,
        source: CommandSource,
        resolver: &dyn PermissionResolver,
    ) -> Result<CommandContext, CommandError> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(CommandError::UnknownCommand(String::new()));
        }
        let mut parser = Parser::new(trimmed);
        let first = parser.read_word();
        if !self.root.matches_literal(first) {
            return Err(CommandError::UnknownCommand(first.to_owned()));
        }
        let mut ctx = CommandContext {
            source,
            raw: line.to_owned(),
            args: Vec::new(),
        };
        parse_from(&self.root, &mut parser, &mut ctx, resolver)?;
        Ok(ctx)
    }

    /// 补全建议：对当前输入位置给出候选（字面量、枚举值与布尔值；自定义 `suggests` 优先）。
    pub fn suggest(&self, input: &str) -> Vec<String> {
        let trailing_space = input.chars().last().map_or(true, |c| c.is_whitespace());
        let tokens: Vec<&str> = input.split_whitespace().collect();
        if tokens.is_empty() {
            return literal_candidates(&self.root.names, "");
        }
        let (completed, partial): (Vec<&str>, &str) = if trailing_space {
            (tokens, "")
        } else {
            let last = *tokens.last().unwrap();
            (tokens[..tokens.len() - 1].to_vec(), last)
        };
        if completed.is_empty() {
            return literal_candidates(&self.root.names, partial);
        }
        if !self.root.matches_literal(completed[0]) {
            return Vec::new();
        }
        let mut node = &self.root;
        for token in &completed[1..] {
            let Some(child) = node
                .children
                .iter()
                .find(|child| child.accepts_token(token))
            else {
                return Vec::new();
            };
            node = child;
        }
        next_candidates(node, partial)
    }
}

fn literal_candidates(names: &[String], partial: &str) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.starts_with(partial))
        .cloned()
        .collect()
}

fn next_candidates(node: &CommandNode, partial: &str) -> Vec<String> {
    let mut out = Vec::new();
    for child in &node.children {
        if let Some(custom) = &child.suggests {
            out.extend(custom(partial));
            continue;
        }
        match child.kind {
            NodeKind::Literal => out.extend(literal_candidates(&child.names, partial)),
            NodeKind::Enumeration => {
                out.extend(literal_candidates(&child.enum_values, partial));
            }
            NodeKind::Boolean => out.extend(literal_candidates(
                &["true".to_owned(), "false".to_owned()],
                partial,
            )),
            _ => {}
        }
    }
    out
}
