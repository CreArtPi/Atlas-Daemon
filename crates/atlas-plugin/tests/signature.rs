//! `.atlas` 签名（FR-PLG-16）：签发/验签/容器 v2、过期与吊销、策略 off/warn/enforce、宿主集成。

use std::fs;
use std::path::PathBuf;

use atlas_plugin::host::{PluginHost, PluginState, StubRuntime};
use atlas_plugin::manifest::{PluginManifest, Version};
use atlas_plugin::package::{
    AtlasPackage, PACKAGE_MAGIC, SIGNATURE_BLOCK_LEN, SIGNED_PACKAGE_MAGIC,
};
use atlas_plugin::signature::{
    apply_policy, load_configured, load_source, parse_public_key_hex, public_key_hex, unix_now,
    SignaturePolicy, SignatureVerdict, TrustSourceKind, TrustStore,
};

const SEED: [u8; 32] = [0x11; 32];
const OTHER_SEED: [u8; 32] = [0x22; 32];

fn manifest(id: &str) -> PluginManifest {
    PluginManifest::new(
        id,
        Version::new(1, 0, 0),
        "plugin.wasm",
        vec!["event.listen".to_owned()],
        vec![],
    )
    .unwrap()
}

fn unsigned_package(id: &str) -> AtlasPackage {
    AtlasPackage::new(manifest(id), b"\0asm\x01\0\0\0fake".to_vec()).unwrap()
}

fn public_key_of(seed: &[u8; 32]) -> [u8; 32] {
    let now = unix_now();
    let signed = unsigned_package("demo").sign(seed, now, 0).unwrap();
    signed.signature.expect("signed").public_key
}

fn has_line(outcome: &atlas_core::plugin::PluginControlOutcome, needle: &str) -> bool {
    outcome.messages.iter().any(|line| line.contains(needle))
}

#[test]
fn sign_encode_decode_and_verdicts() {
    let now = unix_now();
    let package = unsigned_package("demo");
    let trust = TrustStore::new();

    // 未签名：v1 魔数；结论 Unsigned。
    assert_eq!(package.verify(now, &trust), SignatureVerdict::Unsigned);
    let unsigned_bytes = package.encode().unwrap();
    assert_eq!(&unsigned_bytes[..8], &PACKAGE_MAGIC);
    assert_eq!(&unsigned_bytes[..8], b"ATLASP01");

    // 签发：v2 魔数 + 114 字节签名块；编解码保留签名。
    let signed = package.sign(&SEED, now - 10, 0).unwrap();
    assert!(signed.signature.is_some());
    let signed_bytes = signed.encode().unwrap();
    assert_eq!(&signed_bytes[..8], &SIGNED_PACKAGE_MAGIC);
    assert_eq!(&signed_bytes[..8], b"ATLASP02");
    assert_eq!(
        signed_bytes.len(),
        unsigned_bytes.len() + SIGNATURE_BLOCK_LEN
    );
    let decoded = AtlasPackage::decode(&signed_bytes).unwrap();
    assert_eq!(decoded, signed);

    // 空信任根：签名有效但不受信任。
    let pk = public_key_of(&SEED);
    assert_eq!(
        signed.verify(now, &trust),
        SignatureVerdict::Untrusted {
            public_key: pk,
            signed_at: now - 10,
            expires_at: 0,
        }
    );
    assert_eq!(public_key_hex(&pk).len(), 64);
    assert_eq!(parse_public_key_hex(&public_key_hex(&pk)).unwrap(), pk);

    // 加入信任根：Trusted。
    let mut trust = TrustStore::new();
    trust.add_trusted(pk);
    let verdict = signed.verify(now, &trust);
    assert!(verdict.is_trusted(), "verdict={verdict:?}");
    assert!(verdict.detail().contains("受信任"), "{}", verdict.detail());
    assert_eq!(verdict.public_key(), Some(pk));
    assert_eq!(
        decoded.verify(now, &trust),
        signature_expected_trusted(pk, now - 10, 0)
    );
}

fn signature_expected_trusted(pk: [u8; 32], signed_at: u64, expires_at: u64) -> SignatureVerdict {
    SignatureVerdict::Trusted {
        public_key: pk,
        signed_at,
        expires_at,
    }
}

#[test]
fn tampering_manifest_payload_or_signature_is_invalid() {
    let now = unix_now();
    let pk = public_key_of(&SEED);
    let mut trust = TrustStore::new();
    trust.add_trusted(pk);
    let signed = unsigned_package("demo").sign(&SEED, now - 10, 0).unwrap();
    assert!(signed.verify(now, &trust).is_trusted());

    // 篡改载荷。
    let tampered_payload = AtlasPackage {
        manifest: signed.manifest.clone(),
        payload: b"another-component".to_vec(),
        signature: signed.signature.clone(),
    };
    let verdict = tampered_payload.verify(now, &trust);
    assert!(
        matches!(verdict, SignatureVerdict::Invalid(ref reason) if reason.contains("不匹配")),
        "verdict={verdict:?}"
    );
    assert!(!verdict.is_trusted());

    // 篡改 manifest（仍保持 manifest 校验通过）。
    let tampered_manifest = AtlasPackage {
        manifest: manifest("evil_plugin"),
        payload: signed.payload.clone(),
        signature: signed.signature.clone(),
    };
    let verdict = tampered_manifest.verify(now, &trust);
    assert!(
        matches!(verdict, SignatureVerdict::Invalid(_)),
        "verdict={verdict:?}"
    );

    // 篡改签名（改一个字节）。
    let mut signature = signed.signature.clone().unwrap();
    signature.signature[0] ^= 0xFF;
    let tampered_signature = AtlasPackage {
        manifest: signed.manifest.clone(),
        payload: signed.payload.clone(),
        signature: Some(signature),
    };
    let verdict = tampered_signature.verify(now, &trust);
    assert!(
        matches!(verdict, SignatureVerdict::Invalid(_)),
        "verdict={verdict:?}"
    );
    assert!(verdict.detail().contains("无效"), "{}", verdict.detail());

    // 用另一把密钥签名：验签失败（不是"不受信任"）。
    let other = unsigned_package("demo")
        .sign(&OTHER_SEED, now - 10, 0)
        .unwrap();
    let mut other_sig = other.signature.clone().unwrap();
    // 保留原公钥但换签名内容。
    other_sig.public_key = pk;
    let forged = AtlasPackage {
        manifest: signed.manifest.clone(),
        payload: signed.payload.clone(),
        signature: Some(other_sig),
    };
    assert!(matches!(
        forged.verify(now, &trust),
        SignatureVerdict::Invalid(_)
    ));

    // 非法公钥（非曲线点）→ Invalid。
    let mut bad_key = signed.signature.clone().unwrap();
    bad_key.public_key = [0xFF; 32];
    let bad = AtlasPackage {
        manifest: signed.manifest.clone(),
        payload: signed.payload.clone(),
        signature: Some(bad_key),
    };
    assert!(matches!(
        bad.verify(now, &trust),
        SignatureVerdict::Invalid(_)
    ));
}

#[test]
fn expiry_revocation_and_clock_skew() {
    let now = unix_now();
    let pk = public_key_of(&SEED);
    let mut trust = TrustStore::new();
    trust.add_trusted(pk);
    let package = unsigned_package("demo");

    // 有效期内。
    let valid = package.sign(&SEED, now - 100, now + 1000).unwrap();
    assert!(valid.verify(now, &trust).is_trusted());

    // 过期。
    let expired = package.sign(&SEED, now - 100, now - 10).unwrap();
    let verdict = expired.verify(now, &trust);
    assert_eq!(
        verdict,
        SignatureVerdict::Expired {
            public_key: pk,
            expires_at: now - 10,
        }
    );
    assert!(verdict.detail().contains("过期"), "{}", verdict.detail());

    // 吊销（即使签名有效且未过期）。
    let mut revoked_trust = TrustStore::new();
    revoked_trust.add_trusted(pk);
    revoked_trust.add_revoked(pk);
    let verdict = valid.verify(now, &revoked_trust);
    assert_eq!(verdict, SignatureVerdict::Revoked { public_key: pk });
    assert!(verdict.detail().contains("吊销"), "{}", verdict.detail());

    // 签发时间明显晚于当前时间（超出允许偏差）。
    let future = package.sign(&SEED, now + 1000, 0).unwrap();
    let verdict = future.verify(now, &trust);
    assert_eq!(
        verdict,
        SignatureVerdict::NotYetValid {
            public_key: pk,
            signed_at: now + 1000,
        }
    );
    // 允许 300 秒偏差内视为有效。
    let skewed = package.sign(&SEED, now + 100, 0).unwrap();
    assert!(skewed.verify(now, &trust).is_trusted());

    // expires_at == 0 表示永不过期。
    let permanent = package.sign(&SEED, 1, 0).unwrap();
    assert!(permanent.verify(now, &trust).is_trusted());
}

#[test]
fn policy_off_warn_enforce_and_parsing() {
    let now = unix_now();
    let pk = public_key_of(&SEED);
    let mut trust = TrustStore::new();
    trust.add_trusted(pk);
    let trusted = unsigned_package("demo").sign(&SEED, now - 10, 0).unwrap();
    let untrusted = unsigned_package("demo")
        .sign(&OTHER_SEED, now - 10, 0)
        .unwrap();
    let unsigned = unsigned_package("demo");
    let expired = unsigned_package("demo")
        .sign(&SEED, now - 100, now - 5)
        .unwrap();

    let trusted_verdict = trusted.verify(now, &trust);
    let untrusted_verdict = untrusted.verify(now, &trust);
    let unsigned_verdict = unsigned.verify(now, &trust);
    let expired_verdict = expired.verify(now, &trust);

    // Trusted：任何策略都放行且无告警。
    for policy in [
        SignaturePolicy::Off,
        SignaturePolicy::Warn,
        SignaturePolicy::Enforce,
    ] {
        assert_eq!(apply_policy(&trusted_verdict, policy).unwrap(), None);
    }

    // Unsigned：off 放行；warn 放行并告警；enforce 拒绝。
    assert_eq!(
        apply_policy(&unsigned_verdict, SignaturePolicy::Off).unwrap(),
        None
    );
    let warning = apply_policy(&unsigned_verdict, SignaturePolicy::Warn)
        .unwrap()
        .expect("warn 应产生告警");
    assert!(warning.contains("未签名"), "warning={warning}");
    let error = apply_policy(&unsigned_verdict, SignaturePolicy::Enforce).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("enforce")
            && message.contains("签名校验未通过")
            && message.contains("未签名"),
        "error={error}"
    );

    // Untrusted：warn 告警（不受信任），enforce 拒绝。
    let warning = apply_policy(&untrusted_verdict, SignaturePolicy::Warn)
        .unwrap()
        .expect("warn 应产生告警");
    assert!(warning.contains("不受信任"), "warning={warning}");
    let error = apply_policy(&untrusted_verdict, SignaturePolicy::Enforce).unwrap_err();
    assert!(error.to_string().contains("不受信任"), "error={error}");
    assert_eq!(
        apply_policy(&untrusted_verdict, SignaturePolicy::Off).unwrap(),
        None
    );

    // Expired：warn 告警（过期），enforce 拒绝。
    let warning = apply_policy(&expired_verdict, SignaturePolicy::Warn)
        .unwrap()
        .expect("warn 应产生告警");
    assert!(warning.contains("过期"), "warning={warning}");
    assert!(apply_policy(&expired_verdict, SignaturePolicy::Enforce).is_err());

    // 策略解析与默认值。
    assert_eq!(SignaturePolicy::default(), SignaturePolicy::Warn);
    assert_eq!(SignaturePolicy::parse("off").unwrap(), SignaturePolicy::Off);
    assert_eq!(
        SignaturePolicy::parse(" OFF ").unwrap(),
        SignaturePolicy::Off
    );
    assert_eq!(
        SignaturePolicy::parse("warn").unwrap(),
        SignaturePolicy::Warn
    );
    assert_eq!(
        SignaturePolicy::parse("warning").unwrap(),
        SignaturePolicy::Warn
    );
    assert_eq!(
        SignaturePolicy::parse("enforce").unwrap(),
        SignaturePolicy::Enforce
    );
    assert_eq!(
        SignaturePolicy::parse("strict").unwrap(),
        SignaturePolicy::Enforce
    );
    assert!(SignaturePolicy::parse("bogus").is_err());
    assert_eq!(SignaturePolicy::Enforce.as_str(), "enforce");
    assert_eq!(SignaturePolicy::Enforce.to_string(), "enforce");
}

#[test]
fn trust_store_parse_render_and_errors() {
    let key_a = public_key_of(&SEED);
    let key_b = public_key_of(&OTHER_SEED);
    let text = format!(
        "# comment\n\ntrusted {}\nrevoked {}\n",
        public_key_hex(&key_a),
        public_key_hex(&key_b)
    );
    let trust = TrustStore::parse(&text).unwrap();
    assert!(trust.is_trusted(&key_a));
    assert!(!trust.is_trusted(&key_b));
    assert!(trust.is_revoked(&key_b));
    assert!(!trust.is_revoked(&key_a));
    assert_eq!(trust.trusted_keys(), &[key_a]);
    assert_eq!(trust.revoked_keys(), &[key_b]);
    // 文本往返。
    let rendered = trust.to_text();
    assert_eq!(TrustStore::parse(&rendered).unwrap(), trust);

    // 重复加入去重。
    let mut dedup = TrustStore::new();
    dedup.add_trusted(key_a);
    dedup.add_trusted(key_a);
    dedup.add_revoked(key_b);
    dedup.add_revoked(key_b);
    assert_eq!(dedup.trusted_keys().len(), 1);
    assert_eq!(dedup.revoked_keys().len(), 1);

    // 非法文本。
    for bad in [
        "trusted",
        &format!("allow {}", public_key_hex(&key_a)),
        &format!("trusted {} extra", public_key_hex(&key_a)),
        "trusted abc",
        "trusted zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
    ] {
        assert!(TrustStore::parse(bad).is_err(), "expected error: {bad}");
    }
    assert!(parse_public_key_hex("abc").is_err());
    assert!(parse_public_key_hex(&"g".repeat(64)).is_err());
    assert!(
        parse_public_key_hex(&"A".repeat(64)).is_ok(),
        "大写十六进制可接受"
    );

    // 缺失信任根文件：明确错误。
    let missing = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join("no-such-trust-file.txt");
    let error = TrustStore::load(&missing).unwrap_err();
    assert!(
        error.to_string().contains("读取信任根文件"),
        "error={error}"
    );
}

#[test]
fn signed_container_rejects_corrupt_signature_blocks() {
    let now = unix_now();
    let signed = unsigned_package("demo").sign(&SEED, now - 10, 0).unwrap();
    let bytes = signed.encode().unwrap();
    let block_start = bytes.len() - SIGNATURE_BLOCK_LEN;

    // 截断签名块。
    let error = AtlasPackage::decode(&bytes[..bytes.len() - 1]).unwrap_err();
    assert!(
        error.to_string().contains("签名块") || error.to_string().contains("截断"),
        "error={error}"
    );
    // 尾随字节。
    let mut trailing = bytes.clone();
    trailing.push(0xAB);
    let error = AtlasPackage::decode(&trailing).unwrap_err();
    assert!(error.to_string().contains("多余字节"), "error={error}");
    // 未知魔数。
    let mut bad_magic = bytes.clone();
    bad_magic[7] = b'3';
    let error = AtlasPackage::decode(&bad_magic).unwrap_err();
    assert!(error.to_string().contains("magic"), "error={error}");
    // v2 但缺少签名块。
    let unsigned_bytes = unsigned_package("demo").encode().unwrap();
    let mut missing_block = unsigned_bytes.clone();
    missing_block[..8].copy_from_slice(&SIGNED_PACKAGE_MAGIC);
    let error = AtlasPackage::decode(&missing_block).unwrap_err();
    assert!(error.to_string().contains("签名块"), "error={error}");
    // 签名块版本 / 算法不支持。
    let mut bad_version = bytes.clone();
    bad_version[block_start] = 9;
    let error = AtlasPackage::decode(&bad_version).unwrap_err();
    assert!(error.to_string().contains("签名块版本"), "error={error}");
    let mut bad_alg = bytes.clone();
    bad_alg[block_start + 1] = 9;
    let error = AtlasPackage::decode(&bad_alg).unwrap_err();
    assert!(error.to_string().contains("签名算法"), "error={error}");
    // 篡改载荷：容器仍可解析，但验签失败。
    let mut tampered = bytes.clone();
    let payload_offset = 8 + 4 + signed.manifest.to_yaml().len() + 4;
    tampered[payload_offset] ^= 0xFF;
    let decoded = AtlasPackage::decode(&tampered).unwrap();
    assert!(matches!(
        decoded.verify(now, &TrustStore::new()),
        SignatureVerdict::Invalid(_)
    ));
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-tmp")
        .join(format!("atlas-plugin-sig-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_dev_plugin(dir: &PathBuf, id: &str) {
    let plugin_dir = dir.join("plugins").join(id);
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("manifest.yml"),
        format!("id: {id}\nversion: 1.0.0\nentry: plugin.wasm\npermissions:\n  - event.listen\ndependencies: []\n"),
    )
    .unwrap();
    fs::write(plugin_dir.join("plugin.wasm"), b"component").unwrap();
}

fn write_atlas(dir: &PathBuf, id: &str, seed: Option<&[u8; 32]>, expires_at: u64) -> PathBuf {
    let package = unsigned_package(id);
    let package = match seed {
        Some(seed) => package
            .sign(seed, unix_now().saturating_sub(10), expires_at)
            .unwrap(),
        None => package,
    };
    let path = dir.join("plugins").join(format!("{id}.atlas"));
    package.save(&path).unwrap();
    path
}

#[test]
fn host_applies_signature_policy_off_warn_enforce() {
    let pk = public_key_of(&SEED);
    let mut trust = TrustStore::new();
    trust.add_trusted(pk);

    // --- enforce + 信任根：签名受信任者加载；未签名/不受信任/已过期/已吊销者拒绝 ---
    let dir = temp_dir("enforce");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    write_atlas(&dir, "trusted", Some(&SEED), 0);
    write_atlas(&dir, "untrusted", Some(&OTHER_SEED), 0);
    write_atlas(&dir, "unsigned", None, 0);
    write_atlas(&dir, "expired", Some(&SEED), 1);
    let mut revoked_trust = trust.clone();
    revoked_trust.add_revoked(pk);
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(StubRuntime::new()))
        .with_signature_policy(SignaturePolicy::Enforce, trust.clone());
    let out = host.reload_all();
    assert!(!out.ok, "未签名/不受信任/过期应失败：{out:?}");
    assert_eq!(host.loaded_ids(), vec!["trusted"]);
    assert!(has_line(&out, "已加载插件 `trusted`"), "{out:?}");
    assert!(
        has_line(&out, "加载插件 `untrusted` 失败") && has_line(&out, "不受信任"),
        "{out:?}"
    );
    assert!(
        has_line(&out, "加载插件 `unsigned` 失败") && has_line(&out, "签名校验未通过"),
        "{out:?}"
    );
    assert!(
        has_line(&out, "加载插件 `expired` 失败") && has_line(&out, "签名已过期"),
        "{out:?}"
    );
    let info = host.info("trusted");
    assert!(info.ok, "{info:?}");
    assert!(
        info.messages
            .iter()
            .any(|line| line.starts_with("签名：Ed25519 公钥 ")),
        "{info:?}"
    );
    assert!(has_line(&info, "状态：已加载"), "{info:?}");
    // 失败记录可查询（加载失败）。
    assert!(host
        .failures()
        .iter()
        .any(|failure| failure.plugin_id == "unsigned" && failure.stage == "load"));
    let _ = fs::remove_dir_all(&dir);

    // 已吊销：即使签名有效且在信任根中也拒绝。
    let dir = temp_dir("revoked");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    write_atlas(&dir, "trusted", Some(&SEED), 0);
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(StubRuntime::new()))
        .with_signature_policy(SignaturePolicy::Enforce, revoked_trust);
    let out = host.reload_all();
    assert!(!out.ok, "{out:?}");
    assert!(host.loaded_ids().is_empty());
    assert!(has_line(&out, "吊销"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);

    // --- warn（默认策略，空信任根）：未签名/不受信任仍加载，但给出告警且 ok=true ---
    let dir = temp_dir("warn");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    write_atlas(&dir, "unsigned", None, 0);
    write_dev_plugin(&dir, "dev");
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(StubRuntime::new()));
    assert_eq!(host.signature_policy(), SignaturePolicy::Warn);
    assert_eq!(host.trust_store().trusted_keys().len(), 0);
    let out = host.reload_all();
    assert!(out.ok, "warn 不应导致失败：{out:?}");
    assert_eq!(host.loaded_ids(), vec!["dev", "unsigned"]);
    assert!(
        has_line(&out, "警告：插件 `unsigned` 未签名（策略 warn，仍加载）"),
        "{out:?}"
    );
    assert!(
        has_line(&out, "警告：插件 `dev` 未签名（策略 warn，仍加载）"),
        "{out:?}"
    );
    // 加信任根后：受信任签名无告警。
    let dir2 = temp_dir("warn-trusted");
    fs::create_dir_all(dir2.join("plugins")).unwrap();
    write_atlas(&dir2, "trusted", Some(&SEED), 0);
    let mut host = PluginHost::new(vec![dir2.join("plugins")], Box::new(StubRuntime::new()))
        .with_signature_policy(SignaturePolicy::Warn, trust.clone());
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert!(!has_line(&out, "警告"), "受信任签名不应告警：{out:?}");
    assert!(has_line(&out, "已加载插件 `trusted`"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);

    // --- off：不校验，未签名/不受信任/过期都放行且无告警 ---
    let dir = temp_dir("off");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    write_atlas(&dir, "unsigned", None, 0);
    write_atlas(&dir, "untrusted", Some(&OTHER_SEED), 0);
    write_atlas(&dir, "expired", Some(&SEED), 1);
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(StubRuntime::new()))
        .with_signature_policy(SignaturePolicy::Off, TrustStore::new());
    let out = host.reload_all();
    assert!(out.ok, "{out:?}");
    assert_eq!(host.loaded_ids().len(), 3);
    assert!(!has_line(&out, "警告"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);

    // --- 单插件 load：enforce 下未签名文件被拒绝并记录失败 ---
    let dir = temp_dir("load-single");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    write_atlas(&dir, "unsigned", None, 0);
    let mut host = PluginHost::new(vec![dir.join("plugins")], Box::new(StubRuntime::new()))
        .with_signature_policy(SignaturePolicy::Enforce, trust);
    let out = host.load("unsigned.atlas");
    assert!(!out.ok, "{out:?}");
    assert!(has_line(&out, "签名校验未通过"), "{out:?}");
    assert!(host.loaded_ids().is_empty());
    let list = host.list();
    assert!(has_line(&list, "unsigned (1.0.0) [未加载]"), "{list:?}");
    assert_eq!(PluginState::NotLoaded.label(), "未加载");
    let _ = fs::remove_dir_all(&dir);
}

fn spawn_http_server(
    responses: Vec<String>,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_thread = Arc::clone(&hits);
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let bodies: Vec<Vec<u8>> = responses
            .iter()
            .map(|body| body.as_bytes().to_vec())
            .collect();
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buffer = [0u8; 1024];
                    let _ = stream.read(&mut buffer);
                    let index = hits_thread.fetch_add(1, Ordering::SeqCst);
                    let body = bodies
                        .get(index.min(bodies.len().saturating_sub(1)))
                        .cloned()
                        .unwrap_or_default();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let mut response = head.into_bytes();
                    response.extend_from_slice(&body);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
    });
    (format!("http://{addr}"), hits, stop, handle)
}

fn fetch_for_test(
    url: &str,
    cache_dir: &std::path::Path,
    prefix: &str,
    ttl: u64,
    now: u64,
) -> (TrustStore, atlas_plugin::signature::TrustLoadReport) {
    let mut last = None;
    for _ in 0..10 {
        match load_source(url, Some(cache_dir), prefix, ttl, now) {
            // 刷新场景下首次尝试可能因回环 HTTP 瞬时失败而回退旧缓存（StaleFallback）；继续重试直到真正 Fetched。
            Ok(result) if result.1.kind == TrustSourceKind::Fetched => return result,
            Ok(result) => {
                last = Some(format!("kind={:?}", result.1.kind));
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            Err(error) => {
                last = Some(error.to_string());
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        }
    }
    panic!("load_source failed after retries: {last:?}");
}

#[test]
fn trust_source_url_fetch_cache_ttl_and_stale_fallback() {
    use std::sync::atomic::Ordering;
    let pk = public_key_of(&SEED);
    let (base, hits, stop, handle) =
        spawn_http_server(vec![format!("trusted {}\n", public_key_hex(&pk))]);
    let url = format!("{base}/trust.txt");
    let cache_dir = temp_dir("trust-cache");
    let now = 1_000u64;

    let (store, report) = fetch_for_test(&url, &cache_dir, "trust", 60, now);
    assert_eq!(report.kind, TrustSourceKind::Fetched);
    assert!(store.is_trusted(&pk));
    let cache_path = report.cache_path.clone().expect("cache path written");
    assert!(cache_path.exists(), "{cache_path:?}");
    let hits_after_first = hits.load(Ordering::SeqCst);
    assert!(
        hits_after_first >= 1,
        "initial fetch hits={hits_after_first}"
    );

    // TTL 内命中缓存，不再请求。
    let (store, report) =
        load_source(&url, Some(&cache_dir), "trust", 60, now + 10).expect("cached");
    assert_eq!(report.kind, TrustSourceKind::Cached);
    assert!(store.is_trusted(&pk));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        hits_after_first,
        "cached read must not hit server"
    );

    // 超过 TTL 重新拉取（TTL=60；now+100 - fetched 1000 = 100 ≥ 60）。
    let (_, report) = fetch_for_test(&url, &cache_dir, "trust", 60, now + 100);
    assert_eq!(report.kind, TrustSourceKind::Fetched);
    assert!(
        hits.load(Ordering::SeqCst) > hits_after_first,
        "refresh must issue a new request"
    );

    // 停服后：TTL 内仍用缓存；超过 TTL 拉取失败 → 回退旧缓存并告警。
    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    let (store, report) =
        load_source(&url, Some(&cache_dir), "trust", 60, now + 130).expect("cached after stop");
    assert_eq!(report.kind, TrustSourceKind::Cached);
    assert!(store.is_trusted(&pk));
    let (store, report) =
        load_source(&url, Some(&cache_dir), "trust", 60, now + 200).expect("stale fallback");
    assert_eq!(report.kind, TrustSourceKind::StaleFallback);
    assert!(store.is_trusted(&pk));
    let warning = report.warning.unwrap_or_default();
    assert!(warning.contains("回退到缓存"), "{warning}");
    let _ = fs::remove_dir_all(&cache_dir);
}

#[test]
fn revocation_source_stale_cache_fallback_and_missing_cache_error() {
    use std::sync::atomic::Ordering;
    let pk = public_key_of(&OTHER_SEED);
    let (base, _hits, stop, handle) =
        spawn_http_server(vec![format!("revoked {}\n", public_key_hex(&pk))]);
    let url = format!("{base}/revocation.txt");
    let cache_dir = temp_dir("revocation-cache");
    let (store, report) = fetch_for_test(&url, &cache_dir, "revocation", 10, 1_000);
    assert_eq!(report.kind, TrustSourceKind::Fetched);
    assert!(store.is_revoked(&pk));

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    // 超 TTL 拉取失败 → 回退缓存，仍保持吊销。
    let (store, report) =
        load_source(&url, Some(&cache_dir), "revocation", 10, 2_000).expect("fallback");
    assert_eq!(report.kind, TrustSourceKind::StaleFallback);
    assert!(store.is_revoked(&pk));
    assert!(report.warning.is_some());

    // 无缓存 + 拉取失败 → 明确错误。
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_url = format!("http://{dead_addr}/revocation.txt");
    let fresh_cache = temp_dir("revocation-empty");
    let error = load_source(&dead_url, Some(&fresh_cache), "revocation", 10, 2_000)
        .expect_err("must fail without cache")
        .to_string();
    assert!(error.contains("加载信任源"), "{error}");
    let _ = fs::remove_dir_all(&cache_dir);
    let _ = fs::remove_dir_all(&fresh_cache);
}

#[test]
fn configured_sources_merge_trust_and_revocation_files() {
    let pk_a = public_key_of(&SEED);
    let pk_b = public_key_of(&OTHER_SEED);
    let dir = temp_dir("merge");
    let trust_path = dir.join("trust.txt");
    let revocation_path = dir.join("revocation.txt");
    fs::write(&trust_path, format!("trusted {}\n", public_key_hex(&pk_a))).unwrap();
    fs::write(
        &revocation_path,
        format!("revoked {}\n", public_key_hex(&pk_b)),
    )
    .unwrap();
    let (store, reports) = load_configured(
        Some(trust_path.to_str().unwrap()),
        Some(revocation_path.to_str().unwrap()),
        Some(&dir.join("cache")),
        60,
        1_000,
    )
    .expect("load configured");
    assert!(store.is_trusted(&pk_a));
    assert!(store.is_revoked(&pk_b));
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .all(|report| report.kind == TrustSourceKind::File));
    assert!(reports.iter().all(|report| report.warning.is_none()));
    // 空来源 → 明确错误。
    assert!(load_source("  ", None, "trust", 60, 1_000).is_err());
    let _ = fs::remove_dir_all(&dir);
}
