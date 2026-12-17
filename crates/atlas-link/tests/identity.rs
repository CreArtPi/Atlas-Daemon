use std::path::PathBuf;

use atlas_link::handshake::{
    HandshakeError, HandshakeMessage, Identity, ProtocolVersion, SignatureVerifier,
};
use atlas_link::identity::{
    decode_key_file, encode_key_file, load_or_create_private_key, load_private_key,
    save_private_key, Ed25519Identity, Ed25519Verifier, KEY_FILE_HEADER,
};
use atlas_link::session::{ModuleConfig, ModuleHandshake, NodeHandshake, NodeState};

const RFC8032_SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const RFC8032_PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const RFC8032_SIG_EMPTY: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";

fn hex(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    (0..bytes.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn seed() -> [u8; 32] {
    hex(RFC8032_SEED).try_into().unwrap()
}

fn temp_key_path(tag: &str) -> PathBuf {
    let dir = PathBuf::from("target/test-tmp")
        .join(format!("atlas-identity-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("node.key")
}

#[test]
fn ed25519_matches_rfc8032_test_vector() {
    let identity = Ed25519Identity::from_seed(&seed());
    assert_eq!(hex_string(&identity.public_key_bytes()), RFC8032_PUBLIC);
    assert_eq!(identity.public_key_hex(), RFC8032_PUBLIC);
    // 对空消息的签名与 RFC 8032 向量一致。
    assert_eq!(hex_string(&identity.sign_bytes(b"")), RFC8032_SIG_EMPTY);

    let verifier = Ed25519Verifier;
    let public_key = hex(RFC8032_PUBLIC);
    let signature = hex(RFC8032_SIG_EMPTY);
    assert!(verifier.verify(&public_key, b"", &signature));
    // 消息被篡改 → 验签失败。
    assert!(!verifier.verify(&public_key, b"x", &signature));
    // 签名被篡改 → 验签失败。
    let mut tampered = signature.clone();
    tampered[0] ^= 0x01;
    assert!(!verifier.verify(&public_key, b"", &tampered));
    // 换了公钥 → 验签失败。
    let other = Ed25519Identity::from_seed(&[7u8; 32]);
    assert!(!verifier.verify(&other.public_key(), b"", &signature));
    // 非法长度输入被拒绝而非 panic。
    assert!(!verifier.verify(&public_key[..31], b"", &signature));
    assert!(!verifier.verify(&public_key, b"", &signature[..63]));
}

#[test]
fn identity_trait_round_trip_and_debug_hides_seed() {
    let identity = Ed25519Identity::from_seed(&seed());
    let public_key = identity.public_key();
    let message = b"atlas handshake signed message";
    let signature = identity.sign(message);
    assert_eq!(public_key.len(), 32);
    assert_eq!(signature.len(), 64);
    assert!(Ed25519Verifier.verify(&public_key, message, &signature));

    // Debug 只暴露公钥，不泄露私钥种子。
    let debug = format!("{identity:?}");
    assert!(debug.contains(RFC8032_PUBLIC), "debug={debug}");
    assert!(!debug.contains(RFC8032_SEED), "debug leaks seed: {debug}");
    // 随机生成的身份可签名自验。
    let generated = Ed25519Identity::generate().unwrap();
    let sig = generated.sign(message);
    assert!(Ed25519Verifier.verify(&generated.public_key(), message, &sig));
}

#[test]
fn key_file_round_trip_and_format_errors() {
    let identity = Ed25519Identity::from_seed(&seed());
    let text = encode_key_file(&identity.seed());
    assert!(text.contains(KEY_FILE_HEADER));
    assert!(text.contains(RFC8032_SEED));
    assert_eq!(decode_key_file(&text).unwrap(), identity.seed());

    // 允许注释与空行；注释行不参与解析。
    let with_comments = format!("# comment\n\n{KEY_FILE_HEADER}\n\n  {RFC8032_SEED}  \n# tail\n");
    assert_eq!(decode_key_file(&with_comments).unwrap(), identity.seed());

    assert!(decode_key_file("").is_err());
    assert!(decode_key_file("wrong-header\n9d61b19d\n").is_err());
    assert!(decode_key_file(&format!("{KEY_FILE_HEADER}\nzz\n")).is_err());
    assert!(decode_key_file(&format!("{KEY_FILE_HEADER}\n{}\n", "ab".repeat(31))).is_err());
    assert!(decode_key_file(&format!("{KEY_FILE_HEADER}\n{RFC8032_SEED}\nextra\n")).is_err());

    let path = temp_key_path("roundtrip");
    save_private_key(&path, &identity).unwrap();
    let loaded = load_private_key(&path).unwrap();
    assert_eq!(loaded.public_key_bytes(), identity.public_key_bytes());
    // 加载后可继续签名且验签通过。
    let sig = loaded.sign(b"m");
    assert!(Ed25519Verifier.verify(&loaded.public_key(), b"m", &sig));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn load_or_create_generates_once_and_reuses() {
    let path = temp_key_path("create");
    let (first, created) = load_or_create_private_key(&path).unwrap();
    assert!(created, "missing key file should be created");
    assert!(path.is_file());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(KEY_FILE_HEADER));

    let (second, created_again) = load_or_create_private_key(&path).unwrap();
    assert!(!created_again, "existing key file must be reused");
    assert_eq!(first.public_key_bytes(), second.public_key_bytes());
    assert_eq!(first.seed(), second.seed());

    // 损坏的密钥文件必须报错而不是悄悄重生（避免节点身份被替换）。
    std::fs::write(&path, "garbage").unwrap();
    assert!(load_or_create_private_key(&path).is_err());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn real_ed25519_full_handshake() {
    let identity = Ed25519Identity::from_seed(&seed());
    let verifier = Ed25519Verifier;
    let now = 1_700_000_000i64;

    let mut module = ModuleHandshake::new(ModuleConfig {
        supported_versions: vec![ProtocolVersion::new(1, 0)],
        supported_capabilities: vec!["console.command@1".to_owned()],
        known_hosts: vec!["host-a".to_owned()],
        session_ttl_secs: 86_400,
        ts_window_secs: 300,
    });
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        vec!["console.command@1".to_owned()],
    );

    let register = node.register_frame(&identity).unwrap();
    assert!(module
        .handle_frame(register, &verifier, now)
        .unwrap()
        .is_empty());
    assert!(module.approve("node-1"));

    let hello = node.hello_frame().unwrap();
    let replies = module.handle_frame(hello, &verifier, now).unwrap();
    assert_eq!(replies.len(), 1);
    let signed = node
        .on_frame(replies[0].clone(), &identity, now)
        .unwrap()
        .expect("signed frame");
    let replies = module.handle_frame(signed, &verifier, now).unwrap();
    assert_eq!(replies.len(), 1);
    node.on_frame(replies[0].clone(), &identity, now).unwrap();
    assert_eq!(node.state(), NodeState::Established);
    let established = node.established().unwrap();
    assert_eq!(established.session_id, "session-1");
    assert_eq!(established.principal, "atlas:node-1");

    // 用错误公钥验签会被拒绝（例如模块侧记录的公钥被替换）。
    let mut wrong_key_module = ModuleHandshake::new(ModuleConfig {
        supported_versions: vec![ProtocolVersion::new(1, 0)],
        supported_capabilities: vec![],
        known_hosts: vec![],
        session_ttl_secs: 86_400,
        ts_window_secs: 300,
    });
    let mut other_node = NodeHandshake::new("node-2", None, ProtocolVersion::new(1, 0), vec![]);
    let other_identity = Ed25519Identity::from_seed(&[9u8; 32]);
    let register = other_node.register_frame(&other_identity).unwrap();
    assert!(wrong_key_module
        .handle_frame(register, &verifier, now)
        .unwrap()
        .is_empty());
    assert!(wrong_key_module.approve("node-2"));
    let hello = other_node.hello_frame().unwrap();
    let replies = wrong_key_module
        .handle_frame(hello, &verifier, now)
        .unwrap();
    assert_eq!(replies.len(), 1);
    let mut signed = other_node
        .on_frame(replies[0].clone(), &other_identity, now)
        .unwrap()
        .expect("signed");
    // 篡改 Signed 帧的签名 → 模块以错误帧拒绝。
    if let HandshakeMessage::Signed(value) = HandshakeMessage::from_frame(&signed).unwrap() {
        let mut tampered = value;
        tampered.signature[0] ^= 0xFF;
        signed = HandshakeMessage::Signed(tampered).to_frame().unwrap();
    }
    let replies = wrong_key_module
        .handle_frame(signed, &verifier, now)
        .unwrap();
    assert_eq!(replies.len(), 1);
    let error = atlas_link::error::ProtocolError::from_frame(&replies[0]).unwrap();
    assert_eq!(error.code.to_string(), "NP.auth.signature_invalid");
    // 未建立会话。
    assert!(matches!(
        other_node.on_frame(replies[0].clone(), &other_identity, now),
        Err(HandshakeError::Protocol(_))
    ));
    assert_eq!(other_node.state(), NodeState::AwaitingSession);
}
