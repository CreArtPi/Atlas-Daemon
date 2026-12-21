//! `!!atlas` 内置命令与执行（FR-CMD-01 至 FR-CMD-05）。
//!
//! - 命令树复用 [`crate::command`]：字面量/别名、参数节点、枚举、权限要求与补全；
//! - 内置命名空间为 `!!atlas`（根字面量）：`!!atlas <子命令>` 只走内置命令树，**永不**进入插件命令表；
//! - 命令名与缩写沿用 MCDR 2.16.x 兼容基线：`status`、`reload (r) <plugin|config|permission|all>`、
//!   `permission (perm) <list|set|query|remove|setdefault>`、`plugin (plg) ...`、
//!   `preference (pref) ...`、`server ...`；`!!help` 单独处理（不要求 admin，列出全部插件命令）；
//! - 插件命令由各插件自行声明前缀（`prefix + name`，如 `!!pb`、`@foo`、`@@bar`），不挂在 `!!atlas` 下；
//!   行首不是 `!!atlas` / `!!help` 时按完整触发词查插件命令表，未命中给出明确未知命令提示；
//! - 本增量真正执行：`status`、`reload config|permission|all`、`permission` 全部子命令、
//!   帮助与补全；`reload plugin`、`plugin`、`preference`、`server` 子命令会解析并给出明确的
//!   "尚未接入"提示（不静默失败，FR-CMD-05）；
//! - 控制台来源为 owner；游戏内玩家按 `permission.yml` 解析等级；裸 `!!atlas` 对低于 admin 的来源
//!   显示版本（MCDR 行为）；其余 `!!atlas` 内置命令至少需要 admin；
//! - 权限修改立即写入 `permission.yml`；`reload permission` / `reload config` 从磁盘重读。
//!
//! 插件命令匹配规则：完整触发词 = `prefix + name`（大小写敏感、整词精确，后接空白或行尾）；
//! 参数为触发词之后的整段原始文本（按空白切分）。保留命名空间：`!!atlas*`、`!!atlas*`、`!!help`
//! 不得被插件注册；`!!` 前缀下的其它内置顶层名（`status`/`reload` 等）不再保留（内置只认
//! `!!atlas <子命令>`）。匹配与分发在 [`BuiltinCommands::execute_with_plugins`]；
//! CLI 的 `atlas-cli cmd` 可直接执行内置命令与插件命令。

use std::str::FromStr;
use std::sync::{Arc, Mutex};

use crate::command::{
    CommandContext, CommandError, CommandNode, CommandSource, CommandTree, PermissionResolver,
};
use crate::config::Config;
use crate::hub::legacy_identity;
use crate::node::NodeRuntime;
use crate::permission::{PermissionFile, PermissionLevel};
use crate::plugin::{PluginCommandInfo, PluginControl, PluginControlOutcome};

/// 内置命令前缀（MCDR 兼容）。
pub const PREFIX: &str = "!!atlas";
/// 帮助命令（不要求 admin；列出内置总览与全部插件命令的完整触发词）。
pub const HELP_COMMAND: &str = "!!help";
/// 版本号（节点侧 crate 版本）。
pub const ATLAS_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 权限等级参数的可选值：等级名与整数（MCDR 兼容）。
const LEVEL_VALUES: [&str; 10] = [
    "guest", "user", "helper", "admin", "owner", "0", "1", "2", "3", "4",
];

/// 服务端控制命令（由 [`crate::controller::NodeController`] 执行；`atlas-cli run` 控制循环使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerCommand {
    Start,
    Stop,
    StopExit,
    Restart,
    Kill,
    Exit,
}

impl ServerCommand {
    pub fn name(self) -> &'static str {
        match self {
            ServerCommand::Start => "server start",
            ServerCommand::Stop => "server stop",
            ServerCommand::StopExit => "server stop_exit",
            ServerCommand::Restart => "server restart",
            ServerCommand::Kill => "server kill",
            ServerCommand::Exit => "server exit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpTopic {
    Root,
    Reload,
    Permission,
    Plugin,
    Preference,
    Server,
}

/// `!!atlas plugin ...` 子命令（由 [`PluginControl`] 执行生命周期操作）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PluginRequest {
    List,
    Info(String),
    Load(String),
    Enable(String),
    Reload(String),
    Unload(String),
    Disable(String),
    ReloadAll,
}

impl PluginRequest {
    fn label(&self) -> &'static str {
        match self {
            PluginRequest::List => "plugin list",
            PluginRequest::Info(_) => "plugin info",
            PluginRequest::Load(_) => "plugin load",
            PluginRequest::Enable(_) => "plugin enable",
            PluginRequest::Reload(_) => "plugin reload",
            PluginRequest::Unload(_) => "plugin unload",
            PluginRequest::Disable(_) => "plugin disable",
            PluginRequest::ReloadAll => "plugin reloadall",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Help(HelpTopic),
    Status,
    ReloadConfig,
    ReloadPermission,
    ReloadAll,
    ReloadPlugins,
    Plugin(PluginRequest),
    PermissionList { level: Option<String> },
    PermissionSet { player: String, level: String },
    PermissionQuery { player: Option<String> },
    PermissionRemove { player: String },
    PermissionSetDefault { level: String },
    Server(ServerCommand),
    Unavailable(&'static str),
}

/// 一条命令输入的处理结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// 不是内置命令（调用方应转发服务端或忽略）。
    NotBuiltin,
    /// 已由内置命令系统处理；`ok=false` 表示解析/权限/执行失败（错误信息已在 `messages` 中）。
    /// `server` 非空表示该命令请求控制循环执行一个服务端动作（`!!atlas server ...`）。
    Handled {
        ok: bool,
        messages: Vec<String>,
        server: Option<ServerCommand>,
    },
}

impl CommandOutcome {
    pub fn is_handled(&self) -> bool {
        matches!(self, CommandOutcome::Handled { .. })
    }
}

/// `!!atlas` 内置命令系统。
pub struct BuiltinCommands {
    tree: CommandTree,
    actions: Arc<Mutex<Vec<Action>>>,
}

impl Default for BuiltinCommands {
    fn default() -> Self {
        Self::new()
    }
}

impl BuiltinCommands {
    pub fn new() -> Self {
        let actions: Arc<Mutex<Vec<Action>>> = Arc::new(Mutex::new(Vec::new()));
        let tree = build_tree(&actions);
        Self { tree, actions }
    }

    /// 处理一行输入。非 `!!atlas` / `!!help` 命令返回 [`CommandOutcome::NotBuiltin`]。
    ///
    /// 无插件宿主（`plugins=None`）时，`plugin` 子命令与 `reload plugin` 返回"尚未接入"提示；
    /// 控制循环与 CLI 传入插件宿主后可真实执行生命周期操作。
    pub fn execute(
        &self,
        runtime: &mut NodeRuntime,
        line: &str,
        source: CommandSource,
    ) -> CommandOutcome {
        self.execute_with_plugins(runtime, line, source, None)
    }

    /// 带插件宿主控制入口的版本（见 [`PluginControl`]）。
    ///
    /// 匹配规则：
    /// 1. `!!help`（及 `!!help ...`）→ 帮助总览 + 全部插件命令（不要求 admin）；
    /// 2. 行首为 `!!atlas`（后接空白或行尾）→ **只走内置命令树**；后续 token 永不进入插件命令表；
    ///    裸 `!!atlas` 对低于 admin 的来源显示版本；其余内置命令至少需要 admin（根节点要求）；
    /// 3. 其它行：按首个空白切出完整触发词（`prefix + name`，如 `!!pb`、`@foo`、`@@bar`），
    ///    以整词精确查插件命令表；命中则执行（权限/参数数量/回调由宿主负责）；
    /// 4. 未命中：若行首像命令（`!!` / `@` / 已注册的非字母数字前缀，或与已注册触发词同名）
    ///    则回明确未知命令提示（`输入 !!help 查看帮助`）；否则返回 `NotBuiltin`
    ///    （控制台输入据此转发服务端 stdin；玩家聊天据此忽略）。
    pub fn execute_with_plugins(
        &self,
        runtime: &mut NodeRuntime,
        line: &str,
        source: CommandSource,
        mut plugins: Option<&mut (dyn PluginControl + 'static)>,
    ) -> CommandOutcome {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return CommandOutcome::NotBuiltin;
        }
        // `!!help` / `!!help ...`：不要求 admin；列出内置总览 + 全部插件命令（完整触发词）。
        if let Some(rest) = trimmed.strip_prefix(HELP_COMMAND) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                let mut messages = help_overview();
                if let Some(control) = plugins.as_deref_mut() {
                    for line in control.plugin_help() {
                        messages.push(format!("[MCDR] {line}"));
                    }
                }
                return CommandOutcome::Handled {
                    ok: true,
                    messages,
                    server: None,
                };
            }
        }

        let level = runtime.permissions.level_of(&source);
        let source_name = match &source {
            CommandSource::Console => "console".to_owned(),
            CommandSource::Player(name) => name.clone(),
            CommandSource::Plugin(id) => format!("plugin:{id}"),
            CommandSource::Remote { principal } => principal.clone(),
        };

        // 内置命名空间：`!!atlas` 或 `!!atlas <...>`；只走内置命令树，不做插件 fallback。
        if let Some(rest) = trimmed.strip_prefix(PREFIX) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                // MCDR 行为：只有低于 admin 时，裸 `!!atlas` 显示版本。
                if rest.trim().is_empty() && level < PermissionLevel::Admin {
                    return CommandOutcome::Handled {
                        ok: true,
                        messages: vec![format!(
                            "[MCDR] Atlas-MCDR {}（使用 !!atlas 命令至少需要 admin 权限）",
                            ATLAS_VERSION
                        )],
                        server: None,
                    };
                }
                self.actions.lock().unwrap().clear();
                let result = self.tree.execute(trimmed, source, &runtime.permissions);
                let queued: Vec<Action> = std::mem::take(&mut *self.actions.lock().unwrap());
                return match result {
                    Ok(ctx) => {
                        let mut ok = true;
                        let mut messages = Vec::new();
                        let mut server = None;
                        for action in queued {
                            match action {
                                Action::Server(command) => server = Some(command),
                                other => {
                                    let (action_ok, mut lines) =
                                        apply(runtime, &ctx, other, &mut plugins);
                                    ok &= action_ok;
                                    messages.append(&mut lines);
                                }
                            }
                        }
                        if messages.is_empty() && server.is_none() {
                            // 正常情况不会发生（节点均挂了 runs）；兜底给出明确提示。
                            ok = false;
                            messages.push("[MCDR] 命令没有可执行的处理器".to_owned());
                        }
                        CommandOutcome::Handled {
                            ok,
                            messages,
                            server,
                        }
                    }
                    Err(error) => CommandOutcome::Handled {
                        ok: false,
                        messages: vec![error_message(&error)],
                        server: None,
                    },
                };
            }
            // `!!atlasfoo` 不匹配内置根：继续按插件命令/未知命令处理（插件不得注册 `!!atlas*`）。
        }

        // 其他前缀：按首个空白切出完整触发词，查插件命令表（大小写敏感、整词精确）。
        let (trigger, args) = split_trigger(trimmed);
        if let Some(control) = plugins.as_deref_mut() {
            if !trigger.is_empty() {
                if let Some(outcome) =
                    control.plugin_execute_command(trigger, args, level.as_u8(), &source_name)
                {
                    return CommandOutcome::Handled {
                        ok: outcome.ok,
                        messages: prefix_messages(outcome.messages),
                        server: None,
                    };
                }
            }
        }
        // 未命中插件命令表：判断是否“命令意图”行，给出明确未知命令提示（不回落到内置解析错误）。
        let commands: Vec<PluginCommandInfo> = plugins
            .as_deref_mut()
            .map(|control| control.plugin_commands())
            .unwrap_or_default();
        let intent = trimmed.starts_with("!!")
            || trimmed.starts_with('@')
            || commands.iter().any(|info| {
                info.trigger == trigger
                    || (!info.prefix.is_empty()
                        && info
                            .prefix
                            .chars()
                            .next()
                            .is_some_and(|ch| !ch.is_ascii_alphanumeric())
                        && trimmed.starts_with(info.prefix.as_str()))
            });
        if intent {
            return CommandOutcome::Handled {
                ok: false,
                messages: vec![format!(
                    "[MCDR] 未知命令：{trimmed}（输入 !!help 查看帮助）"
                )],
                server: None,
            };
        }
        CommandOutcome::NotBuiltin
    }

    /// 补全建议（命令树补全；含别名与枚举值）。
    pub fn suggest(&self, input: &str) -> Vec<String> {
        self.tree.suggest(input)
    }

    /// 补全建议（内置命令树 + 已注册插件命令）：候选为当前输入位置的 token。
    ///
    /// - `!!atlas` / `!!atlas ...`：只补内置子命令，**不**出现插件命令；
    /// - 仍在输入完整触发词（如 `!!`、`@`、`@@`、`!!p`）→ 匹配的插件触发词（`!!pb`、`@foo`、`@@bar`）；
    /// - 触发词后接空白/参数（如 `!!pb `、`@foo A`）→ `plugin_suggest` 返回的参数候选；
    /// - 内置候选与插件候选合并去重；`plugins = None` 时等价于 [`Self::suggest`]。
    pub fn suggest_with_plugins(
        &self,
        input: &str,
        plugins: Option<&mut (dyn PluginControl + 'static)>,
    ) -> Vec<String> {
        let mut suggestions = self.suggest(input);
        let Some(plugins) = plugins else {
            return suggestions;
        };
        // `!!atlas` 命名空间只补内置子命令，不补插件命令。
        if input == PREFIX || input.starts_with("!!atlas ") || input.starts_with("!!atlas\t") {
            return suggestions;
        }
        let trimmed = input.trim_start();
        if trimmed.is_empty() {
            return suggestions;
        }
        let commands = plugins.plugin_commands();
        let trailing_space = trimmed.chars().last().is_some_and(char::is_whitespace);
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let first = parts.next().unwrap_or("");
        let rest = parts.next();
        if rest.is_none() && !trailing_space {
            // 仍在输入完整触发词：按已输入前缀匹配（`!!` → `!!pb`；`@` → `@foo`、`@@bar`）。
            for info in &commands {
                if info.trigger.starts_with(first) && !suggestions.contains(&info.trigger) {
                    suggestions.push(info.trigger.clone());
                }
            }
            return suggestions;
        }
        // 触发词已完整输入：命中插件命令时补参数候选。
        if commands.iter().any(|info| info.trigger == first) {
            let args_prefix = rest.unwrap_or("");
            for candidate in plugins.plugin_suggest(first, args_prefix) {
                if !suggestions.contains(&candidate) {
                    suggestions.push(candidate);
                }
            }
        }
        suggestions
    }

    /// 内置命令树根节点（供调试/导出）。
    pub fn tree(&self) -> &CommandTree {
        &self.tree
    }
}

/// 按首个空白切分完整触发词与原始参数：`!!pb a b` → (`!!pb`, `a b`)；`@foo` → (`@foo`, "")。
fn split_trigger(line: &str) -> (&str, &str) {
    let line = line.trim();
    match line.find(char::is_whitespace) {
        Some(index) => (&line[..index], line[index..].trim()),
        None => (line, ""),
    }
}

fn error_message(error: &CommandError) -> String {
    match error {
        CommandError::RequirementNotMet(level) => format!(
            "[MCDR] 权限不足：需要 {} ({}) 权限",
            level.name(),
            level.as_u8()
        ),
        CommandError::UnknownCommand(name) => format!("[MCDR] 未知命令：{name}"),
        CommandError::UnknownArgument(name) => {
            format!("[MCDR] 未知子命令或参数：{name}（输入 `!!atlas` 查看帮助）")
        }
        CommandError::MissingArgument(name) => format!("[MCDR] 缺少参数：{name}"),
        CommandError::InvalidArgument { name, reason } => {
            format!("[MCDR] 参数 `{name}` 无效：{reason}")
        }
        CommandError::Syntax(reason) => format!("[MCDR] 语法错误：{reason}"),
    }
}

type Queue = Arc<Mutex<Vec<Action>>>;

fn with_action(
    node: CommandNode,
    queue: &Queue,
    make: impl Fn(&CommandContext) -> Action + Send + Sync + 'static,
) -> CommandNode {
    let queue = Arc::clone(queue);
    node.runs(move |ctx| {
        queue.lock().unwrap().push(make(ctx));
    })
}

fn unavailable_text(queue: &Queue, arg: &str, what: &'static str) -> CommandNode {
    with_action(CommandNode::text(arg), queue, move |_| {
        Action::Unavailable(what)
    })
}

fn unavailable(queue: &Queue, names: &[&str], what: &'static str) -> CommandNode {
    with_action(
        CommandNode::literal(names.iter().copied()),
        queue,
        move |_| Action::Unavailable(what),
    )
}

fn level_enum(queue: &Queue, make: impl Fn(&str) -> Action + Send + Sync + 'static) -> CommandNode {
    let queue = Arc::clone(queue);
    CommandNode::enumeration("level", LEVEL_VALUES.iter().copied()).runs(move |ctx| {
        let level = ctx.str("level").unwrap_or("").to_owned();
        queue.lock().unwrap().push(make(&level));
    })
}

fn build_tree(actions: &Queue) -> CommandTree {
    // 根：!!atlas（至少 admin；裸命令显示帮助）。
    let mut root = with_action(
        CommandNode::literal([PREFIX]).requires(PermissionLevel::Admin),
        actions,
        |_| Action::Help(HelpTopic::Root),
    );

    // status
    root = root.then(with_action(
        CommandNode::literal(["status"]),
        actions,
        |_| Action::Status,
    ));

    // reload / r
    let reload = with_action(CommandNode::literal(["reload", "r"]), actions, |_| {
        Action::Help(HelpTopic::Reload)
    })
    .then(with_action(
        CommandNode::literal(["plugin", "plg"]),
        actions,
        |_| Action::ReloadPlugins,
    ))
    .then(with_action(
        CommandNode::literal(["config", "cfg"]),
        actions,
        |_| Action::ReloadConfig,
    ))
    .then(with_action(
        CommandNode::literal(["permission", "perm"]),
        actions,
        |_| Action::ReloadPermission,
    ))
    .then(with_action(CommandNode::literal(["all"]), actions, |_| {
        Action::ReloadAll
    }));
    root = root.then(reload);

    // permission / perm
    let list = with_action(CommandNode::literal(["list"]), actions, |_| {
        Action::PermissionList { level: None }
    })
    .then(level_enum(actions, |level| Action::PermissionList {
        level: Some(level.to_owned()),
    }));
    // `set` 需要同时拿到 player 与 level，使用专用节点回调。
    let set = CommandNode::literal(["set"]).then(CommandNode::text("player").then({
        let queue = Arc::clone(actions);
        CommandNode::enumeration("level", LEVEL_VALUES.iter().copied()).runs(move |ctx| {
            queue.lock().unwrap().push(Action::PermissionSet {
                player: ctx.str("player").unwrap_or("").to_owned(),
                level: ctx.str("level").unwrap_or("").to_owned(),
            });
        })
    }));
    let query = with_action(CommandNode::literal(["query", "q"]), actions, |_| {
        Action::PermissionQuery { player: None }
    })
    .then(with_action(CommandNode::text("player"), actions, |ctx| {
        Action::PermissionQuery {
            player: ctx.str("player").map(str::to_owned),
        }
    }));
    let remove = CommandNode::literal(["remove"]).then(with_action(
        CommandNode::text("player"),
        actions,
        |ctx| Action::PermissionRemove {
            player: ctx.str("player").unwrap_or("").to_owned(),
        },
    ));
    let setdefault =
        CommandNode::literal(["setdefault", "setd"]).then(level_enum(actions, |level| {
            Action::PermissionSetDefault {
                level: level.to_owned(),
            }
        }));
    let permission = with_action(
        CommandNode::literal(["permission", "perm"]),
        actions,
        |_| Action::Help(HelpTopic::Permission),
    )
    .then(list)
    .then(set)
    .then(query)
    .then(remove)
    .then(setdefault);
    root = root.then(permission);

    // plugin / plg（生命周期由 PluginControl 执行；无宿主时给出"尚未接入"提示）
    let plugin = with_action(CommandNode::literal(["plugin", "plg"]), actions, |_| {
        Action::Help(HelpTopic::Plugin)
    })
    .then(with_action(CommandNode::literal(["list"]), actions, |_| {
        Action::Plugin(PluginRequest::List)
    }))
    .then(CommandNode::literal(["info"]).then(with_action(
        CommandNode::text("plugin_id"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Info(
                ctx.str("plugin_id").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(CommandNode::literal(["load"]).then(with_action(
        CommandNode::text("file_name"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Load(
                ctx.str("file_name").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(CommandNode::literal(["enable"]).then(with_action(
        CommandNode::text("file_name"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Enable(
                ctx.str("file_name").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(CommandNode::literal(["reload"]).then(with_action(
        CommandNode::text("plugin_id"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Reload(
                ctx.str("plugin_id").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(CommandNode::literal(["unload"]).then(with_action(
        CommandNode::text("plugin_id"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Unload(
                ctx.str("plugin_id").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(CommandNode::literal(["disable"]).then(with_action(
        CommandNode::text("plugin_id"),
        actions,
        |ctx| {
            Action::Plugin(PluginRequest::Disable(
                ctx.str("plugin_id").unwrap_or("").to_owned(),
            ))
        },
    )))
    .then(with_action(
        CommandNode::literal(["reloadall", "ra"]),
        actions,
        |_| Action::Plugin(PluginRequest::ReloadAll),
    ));
    root = root.then(plugin);

    // preference / pref（偏好设置尚未接入）
    let preference = with_action(
        CommandNode::literal(["preference", "pref"]),
        actions,
        |_| Action::Help(HelpTopic::Preference),
    )
    .then(unavailable(
        actions,
        &["list"],
        "preference list（偏好设置尚未接入）",
    ))
    .then(
        with_action(CommandNode::text("pref_name"), actions, |_| {
            Action::Unavailable("preference（偏好设置尚未接入）")
        })
        .then(CommandNode::literal(["set"]).then(unavailable_text(
            actions,
            "value",
            "preference set（偏好设置尚未接入）",
        )))
        .then(unavailable(
            actions,
            &["reset"],
            "preference reset（偏好设置尚未接入）",
        )),
    );
    root = root.then(preference);

    // server（服务端控制：解析后产出 ServerCommand，由控制循环执行）
    let mut server = with_action(CommandNode::literal(["server"]), actions, |_| {
        Action::Help(HelpTopic::Server)
    });
    for (name, command) in [
        ("start", ServerCommand::Start),
        ("stop", ServerCommand::Stop),
        ("stop_exit", ServerCommand::StopExit),
        ("exit", ServerCommand::Exit),
        ("restart", ServerCommand::Restart),
        ("kill", ServerCommand::Kill),
    ] {
        server = server.then(with_action(
            CommandNode::literal([name]),
            actions,
            move |_| Action::Server(command),
        ));
    }
    root = root.then(server);

    CommandTree::new(root).expect("built-in command tree is valid")
}

fn parse_level(raw: &str) -> Option<PermissionLevel> {
    PermissionLevel::from_str(raw).ok()
}

fn help_overview() -> Vec<String> {
    vec![
        "[MCDR] 可用命令：".to_owned(),
        "[MCDR]   !!atlas ...（内置管理命令，至少需要 admin 权限；输入 `!!atlas` 查看帮助）"
            .to_owned(),
        format!("[MCDR]   {HELP_COMMAND}（显示本帮助与全部插件命令；不要求 admin）"),
        "[MCDR] 插件命令以完整触发词列出（如 `!!pb`、`@foo`、`@@bar`）；插件管理：`!!atlas plugin ...`"
            .to_owned(),
    ]
}

fn help_lines(topic: HelpTopic) -> Vec<String> {
    match topic {
        HelpTopic::Root => vec![
            format!("[MCDR] Atlas-MCDR {ATLAS_VERSION} 内置命令（MCDR 2.16.x 兼容子集）："),
            "[MCDR]   !!atlas status".to_owned(),
            "[MCDR]   !!atlas reload (r) <plugin|config|permission|all>".to_owned(),
            "[MCDR]   !!atlas permission (perm) <list|set|query|remove|setdefault>".to_owned(),
            "[MCDR]   !!atlas plugin (plg) <list|info|load|enable|reload|unload|disable|reloadall>"
                .to_owned(),
            "[MCDR]   !!atlas preference (pref) <list|<name> [set <value>|reset]>".to_owned(),
            "[MCDR]   !!atlas server <start|stop|stop_exit|exit|restart|kill>（由控制循环执行）"
                .to_owned(),
            format!(
                "[MCDR]   输入 `{HELP_COMMAND}` 查看全部命令与插件命令（完整触发词，如 `!!pb`、`@foo`）。"
            ),
        ],
        HelpTopic::Reload => vec![
            "[MCDR] 热重载用法：".to_owned(),
            "[MCDR]   !!atlas reload plugin (r plg)：重载所有有变化的插件".to_owned(),
            "[MCDR]   !!atlas reload config (r cfg)：重新载入配置文件".to_owned(),
            "[MCDR]   !!atlas reload permission (r perm)：重新载入权限文件".to_owned(),
            "[MCDR]   !!atlas reload all (r all)：重载上述所有".to_owned(),
        ],
        HelpTopic::Permission => vec![
            "[MCDR] 权限管理用法：".to_owned(),
            "[MCDR]   !!atlas permission list [<level>]：列出玩家权限".to_owned(),
            "[MCDR]   !!atlas permission set <player> <level>：设置玩家权限".to_owned(),
            "[MCDR]   !!atlas permission query (q) [<player>]：查询权限等级".to_owned(),
            "[MCDR]   !!atlas permission remove <player>：从权限文件移除玩家".to_owned(),
            "[MCDR]   !!atlas permission setdefault (setd) <level>：设置默认权限等级".to_owned(),
            "[MCDR]   <level> 可为 guest/user/helper/admin/owner 或 0–4".to_owned(),
        ],
        HelpTopic::Plugin => vec![
            "[MCDR] 插件管理用法（生命周期已可用；WASM 执行器尚未接入，当前仅校验与登记）："
                .to_owned(),
            "[MCDR]   !!atlas plugin list：列出已安装插件与状态".to_owned(),
            "[MCDR]   !!atlas plugin info <plugin_id>：显示插件详情".to_owned(),
            "[MCDR]   !!atlas plugin load <file_name>：加载已启用但未加载的插件".to_owned(),
            "[MCDR]   !!atlas plugin enable <file_name>：启用（.disabled）并加载".to_owned(),
            "[MCDR]   !!atlas plugin reload <plugin_id>：重载插件（含依赖它的已加载插件）"
                .to_owned(),
            "[MCDR]   !!atlas plugin unload <plugin_id>：卸载已加载插件".to_owned(),
            "[MCDR]   !!atlas plugin disable <plugin_id>：卸载并禁用（文件改名 .disabled）"
                .to_owned(),
            "[MCDR]   !!atlas plugin reloadall (ra)：加载/重载/卸载所有未禁用插件".to_owned(),
            "[MCDR]   !!atlas reload plugin (r plg)：同步启用集合（未变化的已加载插件保持不动）"
                .to_owned(),
        ],
        HelpTopic::Preference => vec![
            "[MCDR] 偏好设置用法（当前原型尚未接入偏好设置）：".to_owned(),
            "[MCDR]   !!atlas preference list / <name> / <name> set <value> / <name> reset"
                .to_owned(),
        ],
        HelpTopic::Server => vec![
            "[MCDR] 服务端控制用法（由节点控制循环执行）：".to_owned(),
            "[MCDR]   !!atlas server start：启动服务端".to_owned(),
            "[MCDR]   !!atlas server stop：关闭服务端，节点继续运行".to_owned(),
            "[MCDR]   !!atlas server stop_exit：关闭服务端并退出节点".to_owned(),
            "[MCDR]   !!atlas server exit：退出节点（服务端应已关闭）".to_owned(),
            "[MCDR]   !!atlas server restart：重启服务端".to_owned(),
            "[MCDR]   !!atlas server kill：杀死服务端及其子进程".to_owned(),
        ],
    }
}

fn permission_total(permissions: &PermissionFile) -> usize {
    permissions.owner.len()
        + permissions.admin.len()
        + permissions.helper.len()
        + permissions.user.len()
        + permissions.guest.len()
}

fn status_lines(
    runtime: &NodeRuntime,
    source: &CommandSource,
    plugins: Option<&mut (dyn PluginControl + 'static)>,
) -> Vec<String> {
    let level = runtime.permissions.level_of(source);
    let plugin_line = match plugins {
        Some(control) => {
            let (loaded, installed) = control.plugin_counts();
            format!("[MCDR] 已加载插件：{loaded}（已安装 {installed}）")
        }
        None => "[MCDR] 已加载插件：0（插件系统尚未接入）".to_owned(),
    };
    let command = runtime
        .config
        .get_str("server_start_command")
        .unwrap_or("")
        .trim();
    let mut lines = vec![
        format!("[MCDR] Atlas-MCDR 版本：{ATLAS_VERSION}"),
        format!(
            "[MCDR] handler：{}",
            runtime.config.get_str("handler").unwrap_or("（未配置）")
        ),
        format!(
            "[MCDR] server_start_command：{}",
            if command.is_empty() {
                "（未配置）"
            } else {
                command
            }
        ),
        format!(
            "[MCDR] 权限：default_level={}，共 {} 名玩家",
            runtime.permissions.default_level.name(),
            permission_total(&runtime.permissions)
        ),
        "[MCDR] 服务端状态：由控制循环管理（`!!atlas server start|stop|stop_exit|exit|restart|kill`）".to_owned(),
        plugin_line,
    ];
    if level == PermissionLevel::Owner {
        lines.push(format!(
            "[MCDR] (owner) config：{}",
            runtime.layout.config_yml().display()
        ));
        lines.push(format!(
            "[MCDR] (owner) permission：{}",
            runtime.layout.permission_yml().display()
        ));
        lines.push(
            "[MCDR] (owner) 服务端 PID：由控制循环维护（启动后见 `[MCDR] 服务端已启动（pid N）`）"
                .to_owned(),
        );
    }
    lines
}

fn save_permissions(runtime: &mut NodeRuntime, source: &CommandSource) -> Result<String, String> {
    let path = runtime.layout.permission_yml();
    let text = runtime.permissions.to_yaml();
    if runtime.config_backend().is_some() {
        let (actor, principal, audit_source) = legacy_identity(source);
        runtime.persist_permission_text(&text, &actor, &principal, &audit_source)?;
    } else {
        std::fs::write(&path, &text).map_err(|e| e.to_string())?;
    }
    Ok(path.display().to_string())
}

fn reload_config(runtime: &mut NodeRuntime) -> Result<String, String> {
    let path = runtime.layout.config_yml();
    // Phase 2：经 Hub 桥读取并补齐缺失默认键（保留注释/原子写/历史/审计）；无桥时保持旧行为。
    let text = runtime.prepare_config_text()?;
    let config = Config::parse(&text).map_err(|e| e.to_string())?;
    runtime.config = config;
    let _ = runtime.mark_node_config_reloaded();
    Ok(path.display().to_string())
}

fn reload_permission(runtime: &mut NodeRuntime) -> Result<String, String> {
    let path = runtime.layout.permission_yml();
    // 文本必须来自磁盘（`!!atlas reload permission` 的语义是重新装载手改文件）；
    // 从 Hub 快照仅取当前 revision，供之后整文档写回做 CAS，避免沿用过期的启动版本。
    let text = runtime.read_permission_text()?;
    let (_, revision) = runtime.read_permission_snapshot()?;
    runtime.permissions = PermissionFile::parse(&text).map_err(|e| e.to_string())?;
    runtime.adopt_permission_revision(revision);
    Ok(path.display().to_string())
}

fn apply(
    runtime: &mut NodeRuntime,
    ctx: &CommandContext,
    action: Action,
    plugins: &mut Option<&mut (dyn PluginControl + 'static)>,
) -> (bool, Vec<String>) {
    match action {
        Action::Help(topic) => (true, help_lines(topic)),
        Action::Status => {
            let lines = status_lines(runtime, &ctx.source, plugins.as_deref_mut());
            (true, lines)
        }
        Action::Plugin(request) => match plugins.as_deref_mut() {
            Some(control) => {
                let outcome = run_plugin_request(control, request);
                (outcome.ok, prefix_messages(outcome.messages))
            }
            None => (
                false,
                vec![format!(
                    "[MCDR] 子命令尚未接入：{}（插件系统尚未接入）",
                    request.label()
                )],
            ),
        },
        Action::ReloadConfig => match reload_config(runtime) {
            Ok(path) => (true, vec![format!("[MCDR] 配置文件已重新加载：{path}")]),
            Err(e) => (false, vec![format!("[MCDR] 重载配置失败：{e}")]),
        },
        Action::ReloadPermission => match reload_permission(runtime) {
            Ok(path) => (true, vec![format!("[MCDR] 权限文件已重新加载：{path}")]),
            Err(e) => (false, vec![format!("[MCDR] 重载权限失败：{e}")]),
        },
        Action::ReloadPlugins => match plugins.as_deref_mut() {
            Some(control) => {
                let outcome = control.plugin_reload_changed();
                (outcome.ok, prefix_messages(outcome.messages))
            }
            None => (
                false,
                vec!["[MCDR] 插件系统尚未接入，未重载插件（FR-PLG 后续增量）".to_owned()],
            ),
        },
        Action::ReloadAll => {
            let mut ok = true;
            let mut messages = Vec::new();
            match reload_config(runtime) {
                Ok(path) => messages.push(format!("[MCDR] 配置文件已重新加载：{path}")),
                Err(e) => {
                    ok = false;
                    messages.push(format!("[MCDR] 重载配置失败：{e}"));
                }
            }
            match reload_permission(runtime) {
                Ok(path) => messages.push(format!("[MCDR] 权限文件已重新加载：{path}")),
                Err(e) => {
                    ok = false;
                    messages.push(format!("[MCDR] 重载权限失败：{e}"));
                }
            }
            match plugins.as_deref_mut() {
                Some(control) => {
                    let outcome = control.plugin_reload_changed();
                    ok &= outcome.ok;
                    messages.append(&mut prefix_messages(outcome.messages));
                }
                None => messages
                    .push("[MCDR] 插件未重载：插件系统尚未接入（FR-PLG 后续增量）".to_owned()),
            }
            (ok, messages)
        }
        Action::PermissionList { level } => {
            let mut lines = Vec::new();
            let mut ok = true;
            let levels: Vec<PermissionLevel> = match level {
                Some(raw) => match parse_level(&raw) {
                    Some(level) => vec![level],
                    None => {
                        ok = false;
                        lines.push(format!("[MCDR] 无效的权限等级：{raw}"));
                        Vec::new()
                    }
                },
                None => vec![
                    PermissionLevel::Owner,
                    PermissionLevel::Admin,
                    PermissionLevel::Helper,
                    PermissionLevel::User,
                    PermissionLevel::Guest,
                ],
            };
            for level in levels {
                let players = runtime.permissions.list(level);
                let listing = if players.is_empty() {
                    "（空）".to_owned()
                } else {
                    players.join(", ")
                };
                lines.push(format!(
                    "[MCDR] {} ({}): {}",
                    level.name(),
                    level.as_u8(),
                    listing
                ));
            }
            lines.push(format!(
                "[MCDR] default_level：{} ({})",
                runtime.permissions.default_level.name(),
                runtime.permissions.default_level.as_u8()
            ));
            (ok, lines)
        }
        Action::PermissionSet { player, level } => {
            if player.trim().is_empty() {
                return (false, vec!["[MCDR] 玩家名不能为空".to_owned()]);
            }
            let Some(level) = parse_level(&level) else {
                return (false, vec![format!("[MCDR] 无效的权限等级：{level}")]);
            };
            runtime.permissions.set_level(&player, level);
            match save_permissions(runtime, &ctx.source) {
                Ok(path) => (
                    true,
                    vec![format!(
                        "[MCDR] 已设置 {player} 的权限等级为 {} ({})，并写入 {path}",
                        level.name(),
                        level.as_u8()
                    )],
                ),
                Err(e) => (
                    false,
                    vec![format!("[MCDR] 已更新内存权限，但写入权限文件失败：{e}")],
                ),
            }
        }
        Action::PermissionQuery { player } => {
            let (target, level) = match player {
                Some(name) => {
                    let level = runtime.permissions.effective_level(&name);
                    (name, level)
                }
                None => match &ctx.source {
                    CommandSource::Console => ("控制台".to_owned(), PermissionLevel::Owner),
                    CommandSource::Plugin(id) => (format!("插件 {id}"), PermissionLevel::Owner),
                    CommandSource::Player(name) => {
                        (name.clone(), runtime.permissions.effective_level(name))
                    }
                    CommandSource::Remote { principal } => (
                        principal.clone(),
                        runtime.permissions.effective_level(principal),
                    ),
                },
            };
            (
                true,
                vec![format!(
                    "[MCDR] {target} 的权限等级为 {} ({})",
                    level.name(),
                    level.as_u8()
                )],
            )
        }
        Action::PermissionRemove { player } => {
            if runtime.permissions.remove_player(&player) {
                match save_permissions(runtime, &ctx.source) {
                    Ok(path) => (
                        true,
                        vec![format!("[MCDR] 已从权限文件移除 {player}，并写入 {path}")],
                    ),
                    Err(e) => (
                        false,
                        vec![format!("[MCDR] 已从内存移除，但写入权限文件失败：{e}")],
                    ),
                }
            } else {
                (
                    true,
                    vec![format!("[MCDR] 玩家 {player} 不在权限文件中，无需移除")],
                )
            }
        }
        Action::PermissionSetDefault { level } => {
            let Some(level) = parse_level(&level) else {
                return (false, vec![format!("[MCDR] 无效的权限等级：{level}")]);
            };
            runtime.permissions.default_level = level;
            match save_permissions(runtime, &ctx.source) {
                Ok(path) => (
                    true,
                    vec![format!(
                        "[MCDR] 默认权限等级已设为 {} ({})，并写入 {path}",
                        level.name(),
                        level.as_u8()
                    )],
                ),
                Err(e) => (
                    false,
                    vec![format!(
                        "[MCDR] 已更新内存默认权限，但写入权限文件失败：{e}"
                    )],
                ),
            }
        }
        // Server 动作在 execute 中单独取出（由控制循环执行），不会进入 apply。
        Action::Server(_) => (true, Vec::new()),
        Action::Unavailable(what) => (false, vec![format!("[MCDR] 子命令尚未接入：{what}")]),
    }
}

fn run_plugin_request(
    control: &mut (dyn PluginControl + 'static),
    request: PluginRequest,
) -> PluginControlOutcome {
    match request {
        PluginRequest::List => control.plugin_list(),
        PluginRequest::Info(plugin_id) => control.plugin_info(&plugin_id),
        PluginRequest::Load(file_name) => control.plugin_load(&file_name),
        PluginRequest::Enable(file_name) => control.plugin_enable(&file_name),
        PluginRequest::Reload(plugin_id) => control.plugin_reload(&plugin_id),
        PluginRequest::Unload(plugin_id) => control.plugin_unload(&plugin_id),
        PluginRequest::Disable(plugin_id) => control.plugin_disable(&plugin_id),
        PluginRequest::ReloadAll => control.plugin_reloadall(),
    }
}

/// 给插件控制入口返回的原始消息行统一加 `[MCDR] ` 前缀。
fn prefix_messages(messages: Vec<String>) -> Vec<String> {
    messages
        .into_iter()
        .map(|line| format!("[MCDR] {line}"))
        .collect()
}
