use std::fs;
use std::path::PathBuf;

use atlas_plugin::manifest::{
    validate_entry, validate_plugin_id, PluginDependency, PluginError, PluginManifest, Version,
    VersionRequirement, KNOWN_PERMISSIONS, MANIFEST_FILE_NAME,
};
use atlas_plugin::package::{AtlasPackage, MAX_MANIFEST_BYTES, MAX_PAYLOAD_BYTES, PACKAGE_MAGIC};
use atlas_plugin::resolve::resolve_load_order;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-plugin-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest_yaml(id: &str, version: &str, deps: &[&str]) -> String {
    let mut out = format!(
        "id: {id}\nversion: {version}\nentry: plugin.wasm\npermissions:\n  - event.listen\n"
    );
    if deps.is_empty() {
        out.push_str("dependencies: []\n");
    } else {
        out.push_str("dependencies:\n");
        for dep in deps {
            out.push_str(&format!("  - \"{dep}\"\n"));
        }
    }
    out
}

fn manifest(id: &str, version: &str, deps: &[&str]) -> PluginManifest {
    PluginManifest::from_yaml(&manifest_yaml(id, version, deps)).unwrap()
}

#[test]
fn version_parsing_display_and_ordering() {
    let version = Version::parse("1.2.3").unwrap();
    assert_eq!(version, Version::new(1, 2, 3));
    assert_eq!(version.to_string(), "1.2.3");
    assert_eq!(
        " 10.0.7 ".parse::<Version>().unwrap(),
        Version::new(10, 0, 7)
    );
    assert!(Version::new(1, 2, 3) < Version::new(1, 2, 4));
    assert!(Version::new(1, 2, 4) < Version::new(1, 3, 0));
    assert!(Version::new(1, 3, 0) < Version::new(2, 0, 0));

    for bad in [
        "1.2",
        "1.2.3.4",
        "1.2.x",
        "v1.2.3",
        "01.2.3",
        "1.-2.3",
        "1.2.3-beta",
        "",
        "1..3",
        "1.2.",
        "a.b.c",
    ] {
        assert!(
            Version::parse(bad).is_err(),
            "expected invalid version: {bad:?}"
        );
    }
}

#[test]
fn version_requirements_parse_match_and_round_trip() {
    let cases = [
        ("*", VersionRequirement::Any),
        ("", VersionRequirement::Any),
        ("1.2.3", VersionRequirement::Exact(Version::new(1, 2, 3))),
        ("=1.2.3", VersionRequirement::Exact(Version::new(1, 2, 3))),
        ("==1.2.3", VersionRequirement::Exact(Version::new(1, 2, 3))),
        (
            ">=1.0.0",
            VersionRequirement::AtLeast(Version::new(1, 0, 0)),
        ),
        ("<=1.5.0", VersionRequirement::AtMost(Version::new(1, 5, 0))),
        (">1.0.0", VersionRequirement::Greater(Version::new(1, 0, 0))),
        ("<2.0.0", VersionRequirement::Less(Version::new(2, 0, 0))),
        (
            "^1.2.3",
            VersionRequirement::Compatible(Version::new(1, 2, 3)),
        ),
        (
            ">= 1.0.0",
            VersionRequirement::AtLeast(Version::new(1, 0, 0)),
        ),
    ];
    for (text, expected) in cases {
        let parsed = VersionRequirement::parse(text).unwrap();
        assert_eq!(parsed, expected, "text={text:?}");
        // Display 后再解析得到等价约束。
        assert_eq!(
            VersionRequirement::parse(&parsed.to_string()).unwrap(),
            parsed,
            "roundtrip {text:?}"
        );
    }

    let any = VersionRequirement::Any;
    assert!(any.matches(Version::new(0, 0, 1)));

    let exact = VersionRequirement::Exact(Version::new(1, 2, 3));
    assert!(exact.matches(Version::new(1, 2, 3)));
    assert!(!exact.matches(Version::new(1, 2, 4)));

    let at_least = VersionRequirement::parse(">=1.0.0").unwrap();
    assert!(at_least.matches(Version::new(1, 0, 0)));
    assert!(at_least.matches(Version::new(2, 0, 0)));
    assert!(!at_least.matches(Version::new(0, 9, 9)));

    let at_most = VersionRequirement::parse("<=1.5.0").unwrap();
    assert!(at_most.matches(Version::new(1, 5, 0)));
    assert!(!at_most.matches(Version::new(1, 5, 1)));

    let greater = VersionRequirement::parse(">1.0.0").unwrap();
    assert!(!greater.matches(Version::new(1, 0, 0)));
    assert!(greater.matches(Version::new(1, 0, 1)));

    let less = VersionRequirement::parse("<2.0.0").unwrap();
    assert!(less.matches(Version::new(1, 9, 9)));
    assert!(!less.matches(Version::new(2, 0, 0)));

    // Cargo 风格兼容约束。
    let caret1 = VersionRequirement::parse("^1.2.3").unwrap();
    assert!(!caret1.matches(Version::new(1, 2, 2)));
    assert!(caret1.matches(Version::new(1, 2, 3)));
    assert!(caret1.matches(Version::new(1, 9, 9)));
    assert!(!caret1.matches(Version::new(2, 0, 0)));

    let caret0_minor = VersionRequirement::parse("^0.2.3").unwrap();
    assert!(caret0_minor.matches(Version::new(0, 2, 3)));
    assert!(caret0_minor.matches(Version::new(0, 2, 9)));
    assert!(!caret0_minor.matches(Version::new(0, 3, 0)));

    let caret0_patch = VersionRequirement::parse("^0.0.3").unwrap();
    assert!(caret0_patch.matches(Version::new(0, 0, 3)));
    assert!(!caret0_patch.matches(Version::new(0, 0, 4)));

    for bad in [">>1.0.0", "~1.2.3", "abc", ">=1.0", "1.x", "^^1.0.0"] {
        assert!(
            VersionRequirement::parse(bad).is_err(),
            "expected invalid requirement: {bad:?}"
        );
    }
}

#[test]
fn plugin_ids_entries_and_dependency_specs() {
    for good in ["demo_plugin", "a", "a1_b", "plugin_2024"] {
        validate_plugin_id(good).unwrap();
    }
    for bad in ["", "Demo", "1abc", "a-b", "a b", "插件"] {
        assert!(
            validate_plugin_id(bad).is_err(),
            "expected invalid id: {bad:?}"
        );
    }
    let long_ok = "a".repeat(64);
    validate_plugin_id(&long_ok).unwrap();
    assert!(validate_plugin_id(&"a".repeat(65)).is_err());

    for good in ["plugin.wasm", "x-1_2.bin", "component"] {
        validate_entry(good).unwrap();
    }
    for bad in [
        "",
        ".hidden",
        "a/b",
        "a\\b",
        "..",
        MANIFEST_FILE_NAME,
        "a b",
        "x:y",
    ] {
        assert!(
            validate_entry(bad).is_err(),
            "expected invalid entry: {bad:?}"
        );
    }

    let dep = PluginDependency::parse("base@^1.0.0").unwrap();
    assert_eq!(dep.id, "base");
    assert_eq!(
        dep.requirement,
        VersionRequirement::Compatible(Version::new(1, 0, 0))
    );
    assert_eq!(dep.describe(), "base@^1.0.0");
    assert_eq!(PluginDependency::parse(&dep.describe()).unwrap(), dep);

    let any = PluginDependency::parse("base").unwrap();
    assert_eq!(any.requirement, VersionRequirement::Any);
    assert_eq!(any.describe(), "base@*");
    assert_eq!(
        PluginDependency::parse("base@*").unwrap().requirement,
        VersionRequirement::Any
    );

    assert!(PluginDependency::parse("Base@^1.0.0").is_err());
    assert!(PluginDependency::parse("base@>>1.0").is_err());
    assert!(PluginDependency::parse("").is_err());
}

#[test]
fn manifest_parse_render_round_trip_and_forms() {
    let yaml = concat!(
        "id: demo_plugin\n",
        "version: 1.2.3\n",
        "entry: plugin.wasm\n",
        "permissions:\n",
        "  - event.listen\n",
        "  - command.register\n",
        "dependencies:\n",
        "  - \"base@^1.0.0\"\n",
        "  - \"lib@>=0.2.0\"\n",
    );
    let parsed = PluginManifest::from_yaml(yaml).unwrap();
    assert_eq!(parsed.id, "demo_plugin");
    assert_eq!(parsed.version, Version::new(1, 2, 3));
    assert_eq!(parsed.entry, "plugin.wasm");
    assert_eq!(parsed.permissions, vec!["event.listen", "command.register"]);
    assert!(parsed.has_permission("event.listen"));
    assert!(!parsed.has_permission("config.write"));
    assert_eq!(parsed.dependencies.len(), 2);
    assert_eq!(parsed.dependencies[0].id, "base");
    assert_eq!(
        parsed.dependencies[1].requirement,
        VersionRequirement::AtLeast(Version::new(0, 2, 0))
    );
    assert_eq!(
        PluginManifest::from_yaml(&parsed.to_yaml()).unwrap(),
        parsed,
        "yaml roundtrip"
    );

    // 内联列表写法。
    let inline = "id: inline_plugin\nversion: 2.0.0\nentry: component.wasm\n\
permissions: [event.listen, config.read]\ndependencies: [\"base@^1.0.0\"]\n";
    let parsed = PluginManifest::from_yaml(inline).unwrap();
    assert_eq!(parsed.permissions, vec!["event.listen", "config.read"]);
    assert_eq!(parsed.dependencies[0].id, "base");

    // 映射形式的依赖声明。
    let map_form = concat!(
        "id: map_plugin\n",
        "version: 1.0.0\n",
        "entry: plugin.wasm\n",
        "dependencies:\n",
        "  - id: base\n",
        "    requirement: \"^1.0.0\"\n",
    );
    let parsed = PluginManifest::from_yaml(map_form).unwrap();
    assert_eq!(parsed.dependencies.len(), 1);
    assert_eq!(parsed.dependencies[0].id, "base");
    assert_eq!(
        parsed.dependencies[0].requirement,
        VersionRequirement::Compatible(Version::new(1, 0, 0))
    );

    // 最小 manifest：permissions / dependencies 可省略。
    let minimal =
        PluginManifest::from_yaml("id: minimal\nversion: 0.1.0\nentry: plugin.wasm\n").unwrap();
    assert!(minimal.permissions.is_empty());
    assert!(minimal.dependencies.is_empty());
    assert!(minimal.to_yaml().contains("permissions: []"));
    assert!(minimal.to_yaml().contains("dependencies: []"));
}

#[test]
fn manifest_with_utf8_bom_is_accepted() {
    // Windows 工具可能写入带 BOM 的 manifest.yml；解析应剥离 BOM 而非报未知字段。
    let yaml = "\u{feff}id: bom_plugin\nversion: 1.0.0\nentry: plugin.wasm\n";
    let parsed = PluginManifest::from_yaml(yaml).unwrap();
    assert_eq!(parsed.id, "bom_plugin");
    assert_eq!(parsed.version, Version::new(1, 0, 0));
}

#[test]
fn manifest_validation_rejects_bad_input() {
    let ok = manifest_yaml("demo_plugin", "1.0.0", &[]);

    let cases: Vec<(String, &str)> = vec![
        ("version: 1.0.0\nentry: plugin.wasm\n".to_owned(), "id"),
        ("id: demo_plugin\nentry: plugin.wasm\n".to_owned(), "version"),
        ("id: demo_plugin\nversion: 1.0.0\n".to_owned(), "entry"),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\nunknown_field: x\n".to_owned(),
            "未知的 manifest 字段",
        ),
        (
            "id: Demo\nversion: 1.0.0\nentry: plugin.wasm\n".to_owned(),
            "小写字母开头",
        ),
        (
            "id: demo_plugin\nversion: 1.0\nentry: plugin.wasm\n".to_owned(),
            "version",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: ../plugin.wasm\n".to_owned(),
            "entry",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\npermissions:\n  - fs.write\n"
                .to_owned(),
            "未知权限",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\npermissions:\n  - event.listen\n  - event.listen\n"
                .to_owned(),
            "重复声明",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\ndependencies:\n  - demo_plugin@^1.0.0\n"
                .to_owned(),
            "不能依赖自身",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\ndependencies:\n  - base@^1.0.0\n  - base@^1.0.0\n"
                .to_owned(),
            "重复声明",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\ndependencies: base\n".to_owned(),
            "dependencies",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\npermissions: event.listen\n"
                .to_owned(),
            "permissions",
        ),
        (
            "id: demo_plugin\nversion: 1.0.0\nentry: plugin.wasm\ndependencies:\n  - id: base\n    requirement: 5\n"
                .to_owned(),
            "requirement",
        ),
    ];
    for (yaml, needle) in cases {
        let error = PluginManifest::from_yaml(&yaml).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(needle),
            "yaml={yaml:?}\nmessage should contain {needle:?}: {message}"
        );
    }

    // 已知权限清单本身：至少包含文档化的 16 项且无重复。
    assert_eq!(KNOWN_PERMISSIONS.len(), 16);
    for permission in KNOWN_PERMISSIONS {
        assert!(PluginManifest::new(
            "p",
            Version::new(1, 0, 0),
            "plugin.wasm",
            vec![permission.to_owned()],
            vec![]
        )
        .is_ok());
    }
    // ok 的 manifest 正常通过。
    assert!(PluginManifest::from_yaml(&ok).is_ok());
}

fn sample_package() -> AtlasPackage {
    let manifest = manifest("demo_plugin", "1.2.3", &["base@^1.0.0"]);
    AtlasPackage::new(manifest, b"\0asm\x01\0\0\0fake-component".to_vec()).unwrap()
}

#[test]
fn package_round_trip_file_and_directory_packaging() {
    let package = sample_package();
    let bytes = package.encode().unwrap();
    assert_eq!(&bytes[..8], &PACKAGE_MAGIC);
    let decoded = AtlasPackage::decode(&bytes).unwrap();
    assert_eq!(decoded, package);
    assert_eq!(
        AtlasPackage::decode(&package.encode().unwrap()).unwrap(),
        package
    );

    let dir = temp_dir("package");
    let file = dir.join("demo.atlas");
    package.save(&file).unwrap();
    assert_eq!(AtlasPackage::load(&file).unwrap(), package);

    // 开发形态目录 → 加载 → 打包 → 再加载，三者一致。
    let dev = dir.join("dev");
    fs::create_dir_all(&dev).unwrap();
    fs::write(dev.join(MANIFEST_FILE_NAME), package.manifest.to_yaml()).unwrap();
    fs::write(dev.join("plugin.wasm"), &package.payload).unwrap();
    let loaded = AtlasPackage::load(&dev).unwrap();
    assert_eq!(loaded, package);
    let output = dir.join("out").join("demo.atlas");
    let packed = AtlasPackage::pack_directory(&dev, &output).unwrap();
    assert_eq!(packed, package);
    assert_eq!(AtlasPackage::load(&output).unwrap(), package);

    // 开发形态缺入口文件 / 缺 manifest → 明确错误。
    let broken = dir.join("broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join(MANIFEST_FILE_NAME), package.manifest.to_yaml()).unwrap();
    let error = AtlasPackage::load(&broken).unwrap_err();
    assert!(
        matches!(&error, PluginError::Io(what) if what.contains("入口文件")),
        "error={error:?}"
    );
    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(matches!(
        AtlasPackage::load(&empty),
        Err(PluginError::Io(_))
    ));
    // 不存在的路径也是 Io 错误。
    assert!(matches!(
        AtlasPackage::load(&dir.join("missing.atlas")),
        Err(PluginError::Io(_))
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn package_rejects_bad_containers() {
    let package = sample_package();
    let manifest_text = package.manifest.to_yaml().into_bytes();
    let payload = &package.payload;

    // 空载荷。
    assert!(matches!(
        AtlasPackage::new(package.manifest.clone(), Vec::new()),
        Err(PluginError::Package(_))
    ));

    // 太短 / 魔数不符。
    assert!(matches!(
        AtlasPackage::decode(b"ATLAS"),
        Err(PluginError::Package(_))
    ));
    let mut wrong_magic = package.encode().unwrap();
    wrong_magic[0] = b'X';
    let error = AtlasPackage::decode(&wrong_magic).unwrap_err();
    assert!(error.to_string().contains("magic"), "{error}");

    // 缺少 manifest 长度字段 / 截断 manifest。
    let mut truncated = PACKAGE_MAGIC.to_vec();
    assert!(matches!(
        AtlasPackage::decode(&truncated),
        Err(PluginError::Package(_))
    ));
    truncated.extend_from_slice(&(manifest_text.len() as u32).to_be_bytes());
    assert!(matches!(
        AtlasPackage::decode(&truncated),
        Err(PluginError::Package(_))
    ));

    // manifest 长度超限。
    let mut oversized = PACKAGE_MAGIC.to_vec();
    oversized.extend_from_slice(&((MAX_MANIFEST_BYTES + 1) as u32).to_be_bytes());
    oversized.extend_from_slice(&[0u8; 16]);
    let error = AtlasPackage::decode(&oversized).unwrap_err();
    assert!(error.to_string().contains("manifest 过长"), "{error}");

    // manifest 非 UTF-8。
    let mut non_utf8 = PACKAGE_MAGIC.to_vec();
    non_utf8.extend_from_slice(&2u32.to_be_bytes());
    non_utf8.extend_from_slice(&[0xFF, 0xFE]);
    non_utf8.extend_from_slice(&1u32.to_be_bytes());
    non_utf8.push(b'x');
    let error = AtlasPackage::decode(&non_utf8).unwrap_err();
    assert!(error.to_string().contains("UTF-8"), "{error}");

    // manifest 内容非法（未知权限）。
    let bad_manifest =
        b"id: demo\nversion: 1.0.0\nentry: plugin.wasm\npermissions:\n  - fs.write\n";
    let mut bad_content = PACKAGE_MAGIC.to_vec();
    bad_content.extend_from_slice(&(bad_manifest.len() as u32).to_be_bytes());
    bad_content.extend_from_slice(bad_manifest);
    bad_content.extend_from_slice(&1u32.to_be_bytes());
    bad_content.push(b'x');
    let error = AtlasPackage::decode(&bad_content).unwrap_err();
    assert!(error.to_string().contains("manifest 校验失败"), "{error}");

    // 空载荷。
    let mut empty_payload = PACKAGE_MAGIC.to_vec();
    empty_payload.extend_from_slice(&(manifest_text.len() as u32).to_be_bytes());
    empty_payload.extend_from_slice(&manifest_text);
    empty_payload.extend_from_slice(&0u32.to_be_bytes());
    assert!(matches!(
        AtlasPackage::decode(&empty_payload),
        Err(PluginError::Package(_))
    ));

    // 载荷长度超限。
    let mut huge_payload = PACKAGE_MAGIC.to_vec();
    huge_payload.extend_from_slice(&(manifest_text.len() as u32).to_be_bytes());
    huge_payload.extend_from_slice(&manifest_text);
    huge_payload.extend_from_slice(&((MAX_PAYLOAD_BYTES + 1) as u32).to_be_bytes());
    huge_payload.extend_from_slice(&[0u8; 8]);
    let error = AtlasPackage::decode(&huge_payload).unwrap_err();
    assert!(error.to_string().contains("载荷过长"), "{error}");

    // 截断载荷。
    let mut truncated_payload = PACKAGE_MAGIC.to_vec();
    truncated_payload.extend_from_slice(&(manifest_text.len() as u32).to_be_bytes());
    truncated_payload.extend_from_slice(&manifest_text);
    truncated_payload.extend_from_slice(&((payload.len() + 5) as u32).to_be_bytes());
    truncated_payload.extend_from_slice(payload);
    assert!(matches!(
        AtlasPackage::decode(&truncated_payload),
        Err(PluginError::Package(_))
    ));

    // 尾随字节。
    let mut trailing = package.encode().unwrap();
    trailing.push(0xAB);
    let error = AtlasPackage::decode(&trailing).unwrap_err();
    assert!(error.to_string().contains("多余字节"), "{error}");
}

#[test]
fn resolve_load_order_orders_dependencies_first() {
    // app → lib；zed 独立；期望 lib 先于 app，且就绪时按 ID 字典序（lib < zed → lib，app < zed → app）。
    let manifests = vec![
        manifest("zed", "1.0.0", &[]),
        manifest("app", "1.0.0", &["lib@^1.0.0"]),
        manifest("lib", "1.5.0", &[]),
    ];
    let order = resolve_load_order(&manifests).unwrap();
    assert_eq!(order, vec!["lib", "app", "zed"]);

    // 链式依赖：c ← b ← a，依赖在前。
    let chain = vec![
        manifest("a", "1.0.0", &["b@^1.0.0"]),
        manifest("b", "1.0.0", &["c@^1.0.0"]),
        manifest("c", "1.0.0", &[]),
    ];
    assert_eq!(resolve_load_order(&chain).unwrap(), vec!["c", "b", "a"]);

    // 无依赖（或空列表）：按 ID 字典序。
    let independent = vec![
        manifest("beta", "1.0.0", &[]),
        manifest("alpha", "1.0.0", &[]),
    ];
    assert_eq!(
        resolve_load_order(&independent).unwrap(),
        vec!["alpha", "beta"]
    );
    assert!(resolve_load_order(&[]).unwrap().is_empty());

    // 版本约束按兼容语义生效。
    let ok = vec![
        manifest("app", "1.0.0", &["lib@^1.0.0"]),
        manifest("lib", "1.9.9", &[]),
    ];
    assert_eq!(resolve_load_order(&ok).unwrap(), vec!["lib", "app"]);
}

#[test]
fn resolve_load_order_rejects_missing_duplicate_incompatible_and_cycles() {
    // 缺少依赖。
    let missing = vec![manifest("app", "1.0.0", &["ghost@^1.0.0"])];
    let error = resolve_load_order(&missing).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("缺少依赖") && message.contains("ghost"),
        "{error}"
    );

    // 版本不满足。
    let mismatch = vec![
        manifest("app", "1.0.0", &["lib@^2.0.0"]),
        manifest("lib", "1.5.0", &[]),
    ];
    let error = resolve_load_order(&mismatch).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("要求依赖") && message.contains("1.5.0"),
        "{error}"
    );

    // ID 重复。
    let duplicate = vec![manifest("lib", "1.0.0", &[]), manifest("lib", "2.0.0", &[])];
    let error = resolve_load_order(&duplicate).unwrap_err();
    assert!(error.to_string().contains("重复"), "{error}");

    // 循环依赖 a ↔ b。
    let cycle = vec![
        manifest("a", "1.0.0", &["b@^1.0.0"]),
        manifest("b", "1.0.0", &["a@^1.0.0"]),
    ];
    let error = resolve_load_order(&cycle).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("循环依赖") && message.contains("a") && message.contains("b"),
        "{error}"
    );

    // 依赖了循环中的插件：同样拒绝并列明涉及插件。
    let dependent_cycle = vec![
        manifest("a", "1.0.0", &["b"]),
        manifest("b", "1.0.0", &["a"]),
        manifest("c", "1.0.0", &["a"]),
    ];
    let error = resolve_load_order(&dependent_cycle).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("循环依赖")
            && message.contains("a")
            && message.contains("b")
            && message.contains("c"),
        "{error}"
    );
}

#[test]
fn manifest_config_defaults_parse_validate_and_render_roundtrip() {
    let yaml = "id: demo\nversion: 1.2.3\nentry: plugin.wasm\npermissions: [event.listen]\nconfig:\n  greeting: hello\n  count: 7\n  enabled: true\n  nested:\n    host: example.org\ndependencies: []\n";
    let manifest = PluginManifest::from_yaml(yaml).unwrap();
    assert!(manifest.has_config_defaults());
    let defaults = manifest.config_defaults().unwrap();
    assert_eq!(defaults.get_str("greeting"), Some("hello"));
    assert_eq!(defaults.get_i64("count"), Some(7));
    assert_eq!(defaults.get_bool("enabled"), Some(true));
    assert_eq!(defaults.get_str("nested.host"), Some("example.org"));
    // 渲染后可还原（含 config 默认值）。
    let again = PluginManifest::from_yaml(&manifest.to_yaml()).unwrap();
    assert_eq!(again, manifest);

    // 未声明 config 默认值。
    let plain = PluginManifest::new(
        "demo",
        Version::new(1, 0, 0),
        "plugin.wasm",
        vec!["event.listen".to_owned()],
        vec![],
    )
    .unwrap();
    assert!(!plain.has_config_defaults());
    assert!(plain.config_defaults().is_none());

    // 非法 config：非映射 / null 值。
    let bad = "id: demo\nversion: 1.0.0\nentry: plugin.wasm\nconfig:\n  - a\n  - b\n";
    assert!(PluginManifest::from_yaml(bad).is_err());
    let bad = "id: demo\nversion: 1.0.0\nentry: plugin.wasm\nconfig:\n  key: null\n";
    assert!(PluginManifest::from_yaml(bad).is_err());

    // 未知顶层字段仍然拒绝。
    let bad = "id: demo\nversion: 1.0.0\nentry: plugin.wasm\nunknown: 1\n";
    let error = PluginManifest::from_yaml(bad).unwrap_err().to_string();
    assert!(error.contains("未知的 manifest 字段"), "error={error}");
}
