use std::sync::{Arc, Mutex};

use atlas_core::command::{
    ArgValue, CommandContext, CommandError, CommandNode, CommandSource, CommandTree,
};
use atlas_core::permission::{PermissionFile, PermissionLevel};

type Log = Arc<Mutex<Vec<String>>>;

fn push(log: &Log, text: impl Into<String>) {
    log.lock().unwrap().push(text.into());
}

fn build_tree(log: Log) -> CommandTree {
    let l_say = Arc::clone(&log);
    let l_echo = Arc::clone(&log);
    let l_quoted = Arc::clone(&log);
    let l_add = Arc::clone(&log);
    let l_admin = Arc::clone(&log);
    let l_tag = Arc::clone(&log);
    let root = CommandNode::literal(["!!test", "!!T"])
        .then(
            CommandNode::literal(["say"]).then(CommandNode::greedy_text("message").runs(
                move |ctx| {
                    push(&l_say, format!("say:{}", ctx.str("message").unwrap_or("")));
                },
            )),
        )
        .then(
            CommandNode::literal(["echo"]).then(CommandNode::text("text").runs(move |ctx| {
                push(&l_echo, format!("echo:{}", ctx.str("text").unwrap_or("")));
            })),
        )
        .then(
            CommandNode::literal(["quoted"]).then(CommandNode::quoted_text("value").runs(
                move |ctx| {
                    push(
                        &l_quoted,
                        format!("quoted:{}", ctx.str("value").unwrap_or("")),
                    );
                },
            )),
        )
        .then(
            CommandNode::literal(["add"]).then(CommandNode::integer("a").then(
                CommandNode::float("b").then(CommandNode::boolean("flag").runs(move |ctx| {
                    push(
                        &l_add,
                        format!(
                            "add:{}:{}:{}",
                            ctx.int("a").unwrap_or_default(),
                            ctx.float("b").unwrap_or_default(),
                            ctx.bool("flag").unwrap_or_default()
                        ),
                    );
                })),
            )),
        )
        .then(
            CommandNode::literal(["color"])
                .then(CommandNode::enumeration("which", ["red", "green"]).runs(|_| {})),
        )
        .then(CommandNode::literal(["ping"]).runs({
            let l = Arc::clone(&log);
            move |_| push(&l, "ping")
        }))
        .then(
            CommandNode::literal(["admin"]).then(
                CommandNode::integer("count")
                    .requires(PermissionLevel::Admin)
                    .runs(move |ctx| {
                        push(
                            &l_admin,
                            format!("admin:{}", ctx.int("count").unwrap_or_default()),
                        );
                    }),
            ),
        )
        .then(
            CommandNode::literal(["tag"]).then(
                CommandNode::text("name")
                    .suggests(|partial| {
                        ["alpha", "beta"]
                            .iter()
                            .filter(|c| c.starts_with(partial))
                            .map(|c| (*c).to_owned())
                            .collect()
                    })
                    .runs(move |ctx| {
                        push(&l_tag, format!("tag:{}", ctx.str("name").unwrap_or("")))
                    }),
            ),
        );
    CommandTree::new(root).expect("valid tree")
}

fn console_tree() -> (CommandTree, Log) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    (build_tree(Arc::clone(&log)), log)
}

#[test]
fn greedy_text_takes_rest_of_line() {
    let (tree, log) = console_tree();
    let perms = PermissionFile::default();
    let ctx = tree
        .execute("!!test say hello world", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(ctx.str("message"), Some("hello world"));
    assert_eq!(*log.lock().unwrap(), vec!["say:hello world"]);
}

#[test]
fn text_quoted_float_integer_and_boolean_parse() {
    let (tree, log) = console_tree();
    let perms = PermissionFile::default();

    let ctx = tree
        .execute("!!test echo abc", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(ctx.str("text"), Some("abc"));

    let ctx = tree
        .execute(
            r#"!!test quoted "hello \"world\"""#,
            CommandSource::Console,
            &perms,
        )
        .unwrap();
    assert_eq!(ctx.str("value"), Some("hello \"world\""));

    let ctx = tree
        .execute("!!test add 42 3.5 true", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(ctx.int("a"), Some(42));
    assert_eq!(ctx.float("b"), Some(3.5));
    assert_eq!(ctx.bool("flag"), Some(true));
    assert_eq!(
        *log.lock().unwrap(),
        vec!["echo:abc", "quoted:hello \"world\"", "add:42:3.5:true"]
    );
}

#[test]
fn root_aliases_both_work() {
    let (tree, log) = console_tree();
    let perms = PermissionFile::default();
    tree.execute("!!test ping", CommandSource::Console, &perms)
        .unwrap();
    tree.execute("!!T ping", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["ping", "ping"]);
}

#[test]
fn enumeration_accepts_listed_values_and_rejects_others() {
    let (tree, log) = console_tree();
    let perms = PermissionFile::default();
    let ctx = tree
        .execute("!!test color red", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(ctx.arg("which"), Some(&ArgValue::Str("red".to_owned())));
    let err = tree
        .execute("!!test color blue", CommandSource::Console, &perms)
        .unwrap_err();
    match err {
        CommandError::InvalidArgument { name, .. } => assert_eq!(name, "which"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn permission_requirement_is_enforced_per_source() {
    let (tree, log) = console_tree();
    let mut perms = PermissionFile::default();
    perms.admin.push("Steve".to_owned());

    // 控制台：所有者，放行。
    tree.execute("!!test admin 1", CommandSource::Console, &perms)
        .unwrap();
    // 管理员列表中的玩家：放行。
    tree.execute(
        "!!test admin 2",
        CommandSource::Player("Steve".to_owned()),
        &perms,
    )
    .unwrap();
    // 普通玩家：拒绝。
    let err = tree
        .execute(
            "!!test admin 3",
            CommandSource::Player("Alex".to_owned()),
            &perms,
        )
        .unwrap_err();
    assert_eq!(err, CommandError::RequirementNotMet(PermissionLevel::Admin));
    // 远程来源按映射后的权限主体查权限文件（FR-PERM-03）。
    tree.execute(
        "!!test admin 4",
        CommandSource::Remote {
            principal: "Steve".to_owned(),
        },
        &perms,
    )
    .unwrap();
    let err = tree
        .execute(
            "!!test admin 5",
            CommandSource::Remote {
                principal: "Alex".to_owned(),
            },
            &perms,
        )
        .unwrap_err();
    assert_eq!(err, CommandError::RequirementNotMet(PermissionLevel::Admin));
    // 插件来源权限最高。
    tree.execute(
        "!!test admin 6",
        CommandSource::Plugin("p".to_owned()),
        &perms,
    )
    .unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        vec!["admin:1", "admin:2", "admin:4", "admin:6"]
    );
}

#[test]
fn errors_are_explicit_not_silent() {
    let (tree, _log) = console_tree();
    let perms = PermissionFile::default();
    let source = || CommandSource::Console;

    assert_eq!(
        tree.execute("!!nope", source(), &perms).unwrap_err(),
        CommandError::UnknownCommand("!!nope".to_owned())
    );
    assert_eq!(
        tree.execute("!!test nope", source(), &perms).unwrap_err(),
        CommandError::UnknownArgument("nope".to_owned())
    );
    assert_eq!(
        tree.execute("!!test ping extra", source(), &perms)
            .unwrap_err(),
        CommandError::UnknownArgument("extra".to_owned())
    );
    assert_eq!(
        tree.execute("!!test say", source(), &perms).unwrap_err(),
        CommandError::MissingArgument("message".to_owned())
    );
    assert_eq!(
        tree.execute("!!test add 1 2.5", source(), &perms)
            .unwrap_err(),
        CommandError::MissingArgument("flag".to_owned())
    );
    match tree
        .execute("!!test add 1 x true", source(), &perms)
        .unwrap_err()
    {
        CommandError::InvalidArgument { name, .. } => assert_eq!(name, "b"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(matches!(
        tree.execute("", source(), &perms).unwrap_err(),
        CommandError::UnknownCommand(_)
    ));
}

#[test]
fn suggestions_cover_literals_enums_booleans_and_custom() {
    let (tree, _log) = console_tree();
    assert_eq!(tree.suggest("!!te"), vec!["!!test".to_owned()]);
    let children = tree.suggest("!!test ");
    for name in [
        "say", "echo", "quoted", "add", "color", "ping", "admin", "tag",
    ] {
        assert!(
            children.contains(&name.to_owned()),
            "missing {name} in {children:?}"
        );
    }
    assert_eq!(tree.suggest("!!test col"), vec!["color".to_owned()]);
    assert_eq!(tree.suggest("!!test color r"), vec!["red".to_owned()]);
    assert_eq!(
        tree.suggest("!!test color "),
        vec!["red".to_owned(), "green".to_owned()]
    );
    assert_eq!(
        tree.suggest("!!test add 1 2.5 "),
        vec!["true".to_owned(), "false".to_owned()]
    );
    assert_eq!(tree.suggest("!!test tag a"), vec!["alpha".to_owned()]);
    assert_eq!(tree.suggest("!!test ping "), Vec::<String>::new());
    assert_eq!(tree.suggest("nope"), Vec::<String>::new());
}

#[test]
fn root_must_be_literal() {
    assert!(CommandTree::new(CommandNode::integer("x")).is_err());
    assert!(CommandTree::new(CommandNode::literal(Vec::<String>::new())).is_err());
    assert!(CommandTree::new(CommandNode::enumeration("e", Vec::<String>::new())).is_err());
}

#[test]
fn context_exposes_source_raw_and_typed_args() {
    let (tree, _log) = console_tree();
    let perms = PermissionFile::default();
    let ctx = tree
        .execute("!!test add 7 -1.25 false", CommandSource::Console, &perms)
        .unwrap();
    assert_eq!(ctx.source, CommandSource::Console);
    assert_eq!(ctx.raw, "!!test add 7 -1.25 false");
    assert_eq!(ctx.int("a"), Some(7));
    assert_eq!(ctx.float("b"), Some(-1.25));
    assert_eq!(ctx.bool("flag"), Some(false));
    assert_eq!(ctx.arg("missing"), None);
}

#[test]
fn callback_can_be_registered_and_context_passed() {
    let seen: Arc<Mutex<Option<CommandContext>>> = Arc::new(Mutex::new(None));
    let seen2 = Arc::clone(&seen);
    let tree = CommandTree::new(CommandNode::literal(["!!x"]).then(
        CommandNode::literal(["go"]).then(
            CommandNode::text("target").runs(move |ctx| *seen2.lock().unwrap() = Some(ctx.clone())),
        ),
    ))
    .unwrap();
    let perms = PermissionFile::default();
    tree.execute("!!x go world", CommandSource::Console, &perms)
        .unwrap();
    let ctx = seen.lock().unwrap().clone().expect("callback ran");
    assert_eq!(ctx.str("target"), Some("world"));
}
