use atlas_core::permission::{PermissionError, PermissionFile, PermissionLevel};

const SAMPLE: &str = r#"
# MCDR permission.yml
default_level: user
owner:
  - Steve
  - Alex
admin:
  - Bob  # inline comment
helper: [Carol, "Dave"]
user:
  - Eve
guest: []
custom_note: keep-me
"#;

#[test]
fn parses_default_level_and_all_level_lists() {
    let file = PermissionFile::parse(SAMPLE).unwrap();
    assert_eq!(file.default_level, PermissionLevel::User);
    assert_eq!(file.owner, vec!["Steve", "Alex"]);
    assert_eq!(file.admin, vec!["Bob"]);
    assert_eq!(file.helper, vec!["Carol", "Dave"]);
    assert_eq!(file.user, vec!["Eve"]);
    assert!(file.guest.is_empty());
    // 未知顶层键保留。
    assert_eq!(file.extra, vec!["custom_note: keep-me"]);
}

#[test]
fn effective_level_takes_highest_match_then_default() {
    let file = PermissionFile::parse(SAMPLE).unwrap();
    assert_eq!(file.effective_level("Steve"), PermissionLevel::Owner);
    assert_eq!(file.effective_level("Dave"), PermissionLevel::Helper);
    assert_eq!(file.effective_level("Eve"), PermissionLevel::User);
    assert_eq!(file.effective_level("Nobody"), PermissionLevel::User);

    let mut f = PermissionFile::default();
    f.default_level = PermissionLevel::Guest;
    f.user.push("Zoe".to_owned());
    f.admin.push("Zoe".to_owned());
    assert_eq!(f.effective_level("Zoe"), PermissionLevel::Admin);
}

#[test]
fn default_level_defaults_to_user_when_absent() {
    let file = PermissionFile::parse("owner:\n  - Steve\n").unwrap();
    assert_eq!(file.default_level, PermissionLevel::User);
    assert_eq!(file.effective_level("Steve"), PermissionLevel::Owner);
}

#[test]
fn set_level_moves_player_across_lists() {
    let mut file = PermissionFile::default();
    file.set_level("Steve", PermissionLevel::User);
    assert_eq!(file.effective_level("Steve"), PermissionLevel::User);
    file.set_level("Steve", PermissionLevel::Owner);
    assert!(file.user.is_empty());
    assert_eq!(file.owner, vec!["Steve"]);
    assert_eq!(file.effective_level("Steve"), PermissionLevel::Owner);
}

#[test]
fn remove_player_removes_from_all_lists() {
    let mut file = PermissionFile::parse(SAMPLE).unwrap();
    assert!(file.remove_player("Alex"));
    assert!(!file.remove_player("Alex"));
    assert_eq!(file.owner, vec!["Steve"]);
}

#[test]
fn yaml_round_trip_preserves_known_fields_and_extra() {
    let file = PermissionFile::parse(SAMPLE).unwrap();
    let rendered = file.to_yaml();
    let again = PermissionFile::parse(&rendered).unwrap();
    assert_eq!(file, again);
    // 规范输出顺序：default_level → owner → admin → helper → user → guest → extra。
    let owner_pos = rendered.find("owner:").unwrap();
    let admin_pos = rendered.find("admin:").unwrap();
    let guest_pos = rendered.find("guest:").unwrap();
    let extra_pos = rendered.find("custom_note:").unwrap();
    assert!(owner_pos < admin_pos && admin_pos < guest_pos && guest_pos < extra_pos);
}

#[test]
fn block_list_without_indent_is_accepted() {
    let file = PermissionFile::parse("owner:\n- Steve\n- Alex\n").unwrap();
    assert_eq!(file.owner, vec!["Steve", "Alex"]);
}

#[test]
fn invalid_default_level_is_rejected() {
    assert_eq!(
        PermissionFile::parse("default_level: superuser\n").unwrap_err(),
        PermissionError::InvalidLevel("superuser".to_owned())
    );
}

#[test]
fn malformed_lines_and_orphan_items_are_rejected() {
    assert_eq!(
        PermissionFile::parse("this is not yaml\n").unwrap_err(),
        PermissionError::MalformedLine(1)
    );
    assert_eq!(
        PermissionFile::parse("- orphan\n").unwrap_err(),
        PermissionError::UnexpectedItem(1)
    );
    assert!(matches!(
        PermissionFile::parse("owner: [a, b\n"),
        Err(PermissionError::UnterminatedList(1))
    ));
}

#[test]
fn level_parsing_and_display() {
    assert_eq!(
        "admin".parse::<PermissionLevel>().unwrap(),
        PermissionLevel::Admin
    );
    assert_eq!(
        "4".parse::<PermissionLevel>().unwrap(),
        PermissionLevel::Owner
    );
    assert!("5".parse::<PermissionLevel>().is_err());
    assert_eq!(PermissionLevel::Helper.as_u8(), 2);
    assert_eq!(PermissionLevel::from_u8(3), Some(PermissionLevel::Admin));
    assert_eq!(PermissionLevel::from_u8(9), None);
    assert_eq!(PermissionLevel::Owner.to_string(), "owner");
    assert!(PermissionLevel::Owner > PermissionLevel::Admin);
}

#[test]
fn utf8_bom_is_tolerated() {
    let file = PermissionFile::parse("\u{feff}default_level: user\nowner:\n  - Steve\n").unwrap();
    assert_eq!(file.default_level, PermissionLevel::User);
    assert_eq!(file.owner, vec!["Steve"]);
}

#[test]
fn derived_metadata_round_trips_and_manual_files_have_none() {
    use atlas_core::permission::PermissionMeta;

    // 手工文件：无 derived 元数据，渲染不带头部。
    let manual = PermissionFile::parse("default_level: helper\nadmin:\n  - Alice\n").unwrap();
    assert_eq!(manual.derived, None);
    assert!(!manual.to_yaml().contains("atlas-derived"));

    // 派生文件：头部元数据解析 + 未知字段保留 + 渲染回写。
    let text = "# Atlas 派生权限文件（由模块下发；机器生成，请勿手工编辑）\n\
                # atlas-derived: module\n\
                # atlas-version: v1\n\
                # atlas-write-time: 1700000000\n\
                default_level: helper\n\
                owner:\n  - Alice\n\
                admin: []\n\
                helper: []\n\
                user:\n  - Bob\n\
                guest: []\n\
                custom_field: keep-me\n\
                extra_list:\n  - a\n";
    let parsed = PermissionFile::parse(text).unwrap();
    let meta = parsed.derived.clone().expect("应解析出派生元数据");
    assert_eq!(meta.source, "module");
    assert_eq!(meta.version, "v1");
    assert_eq!(meta.write_time, 1_700_000_000);
    assert_eq!(parsed.default_level, PermissionLevel::Helper);
    assert_eq!(
        parsed.list(PermissionLevel::Owner),
        &vec!["Alice".to_owned()]
    );
    // 未知字段原样保留并写回。
    let rendered = parsed.to_yaml();
    assert!(rendered.starts_with("# Atlas 派生权限文件"), "{rendered}");
    assert!(rendered.contains("# atlas-version: v1"));
    assert!(rendered.contains("custom_field: keep-me"));
    assert!(rendered.contains("extra_list:\n  - a"));
    assert_eq!(rendered.trim_end(), text.trim_end());

    // 元数据提取：缺任一标记/空 version → None。
    assert_eq!(PermissionMeta::extract("default_level: user\n"), None);
    assert_eq!(
        PermissionMeta::extract(
            "# atlas-derived: module\n# atlas-version: \n# atlas-write-time: 1\n"
        ),
        None
    );
}
