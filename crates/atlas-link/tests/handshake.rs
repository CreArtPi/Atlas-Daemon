use atlas_link::error::ProtocolError;
use atlas_link::frame::{types, Frame};
use atlas_link::handshake::{
    negotiate_capabilities, negotiate_version, session_resume_message, signed_message, Challenge,
    HandshakeError, HandshakeMessage, Hello, HelloReject, Identity, ProtocolVersion, Register,
    RetryLater, SessionOk, SessionResume, SignatureVerifier, Signed, VersionRejected,
};
use atlas_link::session::{Established, ModuleConfig, ModuleHandshake, NodeHandshake, NodeState};

const T0: i64 = 1_700_000_000;
const TTL: i64 = 86_400;

/// 测试用签名：签名 = 公钥 || 原文；验签按同规则校验。仅用于协议状态机测试，不是密码学实现。
struct ToyIdentity {
    key: Vec<u8>,
}

impl ToyIdentity {
    fn new(key: &str) -> Self {
        Self {
            key: key.as_bytes().to_vec(),
        }
    }
}

impl Identity for ToyIdentity {
    fn public_key(&self) -> Vec<u8> {
        self.key.clone()
    }
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let mut out = self.key.clone();
        out.extend_from_slice(message);
        out
    }
}

struct ToyVerifier;

impl SignatureVerifier for ToyVerifier {
    fn verify(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
        signature.len() == public_key.len() + message.len()
            && signature.starts_with(public_key)
            && &signature[public_key.len()..] == message
    }
}

struct BadVerifier;

impl SignatureVerifier for BadVerifier {
    fn verify(&self, _public_key: &[u8], _message: &[u8], _signature: &[u8]) -> bool {
        false
    }
}

fn module_config() -> ModuleConfig {
    ModuleConfig {
        supported_versions: vec![ProtocolVersion::new(1, 0)],
        supported_capabilities: vec!["console.command@1".to_owned(), "event.report@1".to_owned()],
        known_hosts: vec!["host-a".to_owned(), "host-b".to_owned()],
        session_ttl_secs: TTL,
        ts_window_secs: 300,
    }
}

fn node_caps() -> Vec<String> {
    vec![
        "console.command@1".to_owned(),
        "event.report@1".to_owned(),
        "file.read@1".to_owned(),
    ]
}

fn error_code(frame: &Frame) -> String {
    ProtocolError::from_frame(frame)
        .expect("error frame")
        .code
        .to_string()
}

fn full_handshake(
    module: &mut ModuleHandshake,
    node: &mut NodeHandshake,
    identity: &ToyIdentity,
    verifier: &dyn SignatureVerifier,
    now: i64,
) -> Result<Established, HandshakeError> {
    let hello = node.hello_frame()?;
    let replies = module.handle_frame(hello, verifier, now)?;
    assert_eq!(replies.len(), 1, "expected challenge or rejection");
    let signed = node
        .on_frame(replies[0].clone(), identity, now)?
        .expect("expected signed frame from node");
    let replies = module.handle_frame(signed, verifier, now)?;
    assert_eq!(replies.len(), 1, "expected session_ok or rejection");
    node.on_frame(replies[0].clone(), identity, now)?;
    Ok(node.established().cloned().expect("established"))
}

#[test]
fn version_and_capability_negotiation() {
    assert_eq!(
        ProtocolVersion::parse("1.2"),
        Some(ProtocolVersion::new(1, 2))
    );
    assert_eq!(ProtocolVersion::parse("bad"), None);
    assert_eq!(ProtocolVersion::new(1, 0).to_string(), "1.0");

    let module = [
        ProtocolVersion::new(1, 0),
        ProtocolVersion::new(1, 1),
        ProtocolVersion::new(2, 0),
    ];
    assert_eq!(
        negotiate_version(ProtocolVersion::new(1, 5), &module),
        Ok(ProtocolVersion::new(1, 1))
    );
    assert_eq!(
        negotiate_version(ProtocolVersion::new(1, 0), &module),
        Ok(ProtocolVersion::new(1, 0))
    );
    // 主版本不兼容：拒绝并返回支持列表。
    assert_eq!(
        negotiate_version(ProtocolVersion::new(3, 0), &module),
        Err(VersionRejected {
            supported: module.to_vec()
        })
    );
    // 节点次版本低于模块最低次版本 → 拒绝。
    assert_eq!(
        negotiate_version(ProtocolVersion::new(1, 0), &[ProtocolVersion::new(1, 1)]),
        Err(VersionRejected {
            supported: vec![ProtocolVersion::new(1, 1)]
        })
    );

    let node = vec![
        "console.command@1".to_owned(),
        "event.report@1".to_owned(),
        "file.read@1".to_owned(),
        "bad".to_owned(),
    ];
    let module = vec![
        "console.command@1".to_owned(),
        "event.report@2".to_owned(),
        "file.read@1".to_owned(),
        "gate.request@1".to_owned(),
    ];
    assert_eq!(
        negotiate_capabilities(&node, &module),
        vec!["console.command@1".to_owned(), "file.read@1".to_owned()]
    );
}

#[test]
fn handshake_messages_round_trip() {
    let messages = vec![
        HandshakeMessage::Register(Register {
            node_id: "node-1".to_owned(),
            host_id: Some("host-a".to_owned()),
            public_key: b"pk".to_vec(),
        }),
        HandshakeMessage::Hello(Hello {
            node_id: "node-1".to_owned(),
            host_id: None,
            protocol_version: ProtocolVersion::new(1, 0),
            capabilities: node_caps(),
        }),
        HandshakeMessage::Challenge(Challenge {
            nonce: b"n-1".to_vec(),
        }),
        HandshakeMessage::Signed(Signed {
            node_id: "node-1".to_owned(),
            nonce: b"n-1".to_vec(),
            ts: T0,
            signature: b"sig".to_vec(),
        }),
        HandshakeMessage::SessionOk(SessionOk {
            session_id: "session-1".to_owned(),
            expires_at: T0 + TTL,
            principal: "atlas:node-1".to_owned(),
            host_id: Some("host-a".to_owned()),
        }),
        HandshakeMessage::SessionResume(SessionResume {
            node_id: "node-1".to_owned(),
            session_id: "session-1".to_owned(),
            nonce: b"r-1".to_vec(),
            ts: T0 + 60,
            signature: b"sig".to_vec(),
        }),
        HandshakeMessage::HelloReject(HelloReject {
            supported: vec![ProtocolVersion::new(1, 0)],
        }),
        HandshakeMessage::RetryLater(RetryLater {
            retry_after_ms: 2_500,
        }),
    ];
    for message in messages {
        let frame = message.to_frame().unwrap();
        assert_eq!(frame.kind, message.kind());
        assert_eq!(HandshakeMessage::from_frame(&frame).unwrap(), message);
    }

    // 非握手帧类型。
    let event = Frame::new(types::EVENT, Vec::new()).unwrap();
    assert!(matches!(
        HandshakeMessage::from_frame(&event),
        Err(HandshakeError::UnexpectedFrame {
            expected: "handshake message",
            kind: 0x30
        })
    ));
    // 载荷不是合法 CBOR。
    let bad = Frame::new(types::HELLO, b"not cbor".to_vec()).unwrap();
    assert!(matches!(
        HandshakeMessage::from_frame(&bad),
        Err(HandshakeError::Cbor(_))
    ));

    // 签名原文包含域分隔、长度前缀与时间戳，字段变化会改变原文。
    let base = signed_message("node-1", b"n-1", T0);
    assert_ne!(base, signed_message("node-2", b"n-1", T0));
    assert_ne!(base, signed_message("node-1", b"n-2", T0));
    assert_ne!(base, signed_message("node-1", b"n-1", T0 + 1));
    assert_ne!(
        session_resume_message("session-1", b"r-1", T0),
        signed_message("session-1", b"r-1", T0)
    );
}

#[test]
fn full_handshake_establishes_session_with_host_binding_and_capability_intersection() {
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );

    // 注册（含 host_id）→ 待审批；host_id 已登记，绑定在首次自报时确立。
    let register = node.register_frame(&identity).unwrap();
    assert!(module
        .handle_frame(register, &ToyVerifier, T0)
        .unwrap()
        .is_empty());
    assert_eq!(module.binding("node-1"), Some("host-a"));
    assert_eq!(module.pending_nodes(), vec!["node-1"]);
    assert!(!module.pending_nodes().is_empty());
    assert!(module.approve("node-1"));
    assert!(!module.approve("node-1"));

    let established = full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0).unwrap();
    assert_eq!(node.state(), NodeState::Established);
    assert_eq!(established.session_id, "session-1");
    assert_eq!(established.expires_at, T0 + TTL);
    assert_eq!(established.principal, "atlas:node-1");
    // 绑定已在注册时确立且 Hello 自报一致，不重复回传 host_id。
    assert_eq!(established.host_id, None);

    let session = module.session("session-1").unwrap();
    assert_eq!(session.node_id, "node-1");
    assert_eq!(session.host_id.as_deref(), Some("host-a"));
    assert_eq!(session.protocol_version, ProtocolVersion::new(1, 0));
    assert_eq!(
        session.capabilities,
        vec!["console.command@1".to_owned(), "event.report@1".to_owned()]
    );
}

#[test]
fn unapproved_node_is_rejected_with_error_frame() {
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let err = full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0).unwrap_err();
    match err {
        HandshakeError::Protocol(error) => {
            assert_eq!(error.code.to_string(), "NP.auth.not_approved");
            assert_eq!(error.code.http_code(), "ATLAS.auth.not_approved");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(node.state(), NodeState::AwaitingChallenge);
}

#[test]
fn major_version_mismatch_returns_hello_reject_with_supported_list() {
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(2, 0),
        node_caps(),
    );
    let register = node.register_frame(&identity).unwrap();
    assert!(module
        .handle_frame(register, &ToyVerifier, T0)
        .unwrap()
        .is_empty());
    assert!(module.approve("node-1"));

    let err = full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0).unwrap_err();
    assert_eq!(
        err,
        HandshakeError::VersionRejected {
            supported: vec![ProtocolVersion::new(1, 0)]
        }
    );
    assert_eq!(node.state(), NodeState::AwaitingChallenge);
}

#[test]
fn host_id_default_backfill_correction_and_rejections() {
    // 场景 1：Register 缺省 host_id → 未归属主机在线，SessionOk 不带 host_id。
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new("node-1", None, ProtocolVersion::new(1, 0), node_caps());
    let register = node.register_frame(&identity).unwrap();
    assert!(module
        .handle_frame(register, &ToyVerifier, T0)
        .unwrap()
        .is_empty());
    assert_eq!(module.binding("node-1"), None);
    assert!(module.approve("node-1"));
    let established = full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0).unwrap();
    assert_eq!(established.host_id, None);
    assert_eq!(module.binding("node-1"), None);

    // 场景 2：主机后补登记，管理员把节点归入主机；下一次完整握手回传 host_id。
    module.bind_host("node-1", "host-b").unwrap();
    assert_eq!(module.binding("node-1"), Some("host-b"));
    let mut node = NodeHandshake::new("node-1", None, ProtocolVersion::new(1, 0), node_caps());
    let established =
        full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0 + 10).unwrap();
    assert_eq!(established.host_id.as_deref(), Some("host-b"));
    assert_eq!(established.session_id, "session-2");

    // 场景 3：Hello 自报与记录不一致 → 不拒绝，以记录为准并在 SessionOk 纠正。
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let established =
        full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0 + 20).unwrap();
    assert_eq!(established.host_id.as_deref(), Some("host-b"));
    assert_eq!(module.binding("node-1"), Some("host-b"));

    // 场景 4：已绑定节点再次 Register 自报不同主机 → 拒绝。
    let reg_node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let register = reg_node.register_frame(&identity).unwrap();
    let replies = module
        .handle_frame(register, &ToyVerifier, T0 + 30)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.node.host_mismatch");

    // 场景 5：未登记主机在 Register 中自报 → 拒绝。
    let other = NodeHandshake::new(
        "node-2",
        Some("host-x".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let register = other.register_frame(&identity).unwrap();
    let replies = module
        .handle_frame(register, &ToyVerifier, T0 + 40)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.node.host_not_registered");

    // 场景 6：未归属节点在 Hello 中自报未登记主机 → 拒绝。
    let unbound = NodeHandshake::new("node-3", None, ProtocolVersion::new(1, 0), node_caps());
    let register = unbound.register_frame(&identity).unwrap();
    assert!(module
        .handle_frame(register, &ToyVerifier, T0 + 50)
        .unwrap()
        .is_empty());
    assert!(module.approve("node-3"));
    let mut unbound_with_host = NodeHandshake::new(
        "node-3",
        Some("host-x".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let hello = unbound_with_host.hello_frame().unwrap();
    let replies = module.handle_frame(hello, &ToyVerifier, T0 + 51).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.node.host_not_registered");
}

#[test]
fn bad_signature_timestamp_and_nonce_are_rejected() {
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let register = node.register_frame(&identity).unwrap();
    let _ = module.handle_frame(register, &ToyVerifier, T0).unwrap();
    assert!(module.approve("node-1"));

    // 先取得 Challenge，构造节点侧 Signed 帧。
    let hello = node.hello_frame().unwrap();
    let replies = module.handle_frame(hello, &ToyVerifier, T0).unwrap();
    assert_eq!(replies.len(), 1);
    let signed_frame = node
        .on_frame(replies[0].clone(), &identity, T0)
        .unwrap()
        .expect("signed frame");

    // 时间戳超窗（now 与 ts 相差 1000 秒 > 300 秒窗口）。
    let replies = module
        .handle_frame(signed_frame.clone(), &ToyVerifier, T0 + 1000)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.timestamp_out_of_window");

    // 验签失败。
    let replies = module
        .handle_frame(signed_frame.clone(), &BadVerifier, T0)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.signature_invalid");
    // 节点收到错误帧 → Protocol 错误，错误码可映射。
    let node_err = node
        .on_frame(replies[0].clone(), &identity, T0)
        .unwrap_err();
    match node_err {
        HandshakeError::Protocol(error) => {
            assert_eq!(error.code.to_string(), "NP.auth.signature_invalid");
            assert_eq!(error.code.http_code(), "ATLAS.auth.signature_invalid");
            assert!(!error.retryable);
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // nonce 被篡改。
    let mut tampered = HandshakeMessage::from_frame(&signed_frame).unwrap();
    if let HandshakeMessage::Signed(signed) = &mut tampered {
        signed.nonce = b"tampered".to_vec();
    }
    let replies = module
        .handle_frame(tampered.to_frame().unwrap(), &ToyVerifier, T0)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.nonce_mismatch");

    // 无待处理挑战的节点直接发 Signed。
    let orphan = HandshakeMessage::Signed(Signed {
        node_id: "node-2".to_owned(),
        nonce: b"whatever".to_vec(),
        ts: T0,
        signature: b"sig".to_vec(),
    });
    let replies = module
        .handle_frame(orphan.to_frame().unwrap(), &ToyVerifier, T0)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.challenge_missing");
}

#[test]
fn session_resume_works_and_rejects_replay_expiry_bad_signature_and_unknown_session() {
    let identity = ToyIdentity::new("key-node-1");
    let mut module = ModuleHandshake::new(module_config());
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let register = node.register_frame(&identity).unwrap();
    let _ = module.handle_frame(register, &ToyVerifier, T0).unwrap();
    assert!(module.approve("node-1"));
    let established = full_handshake(&mut module, &mut node, &identity, &ToyVerifier, T0).unwrap();
    assert_eq!(established.session_id, "session-1");

    // 会话恢复成功：跳过完整握手，会话信息不变；恢复成功不回传 host_id。
    let mut resume_node =
        NodeHandshake::new("node-1", None, ProtocolVersion::new(1, 0), node_caps());
    let frame = resume_node
        .resume_frame(&identity, "session-1", b"resume-1", T0 + 60)
        .unwrap();
    let replies = module.handle_frame(frame, &ToyVerifier, T0 + 60).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].kind, types::SESSION_OK);
    resume_node
        .on_frame(replies[0].clone(), &identity, T0 + 60)
        .unwrap();
    let resumed = resume_node.established().unwrap();
    assert_eq!(resumed.session_id, "session-1");
    assert_eq!(resumed.expires_at, T0 + TTL);
    assert_eq!(resumed.principal, "atlas:node-1");
    assert_eq!(resumed.host_id, None);

    // 重放同一 nonce → 拒绝。
    let mut replay_node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let frame = replay_node
        .resume_frame(&identity, "session-1", b"resume-1", T0 + 61)
        .unwrap();
    let replies = module.handle_frame(frame, &ToyVerifier, T0 + 61).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.nonce_replayed");

    // 会话过期 → 拒绝（可重试；调用方退回完整握手）。
    let mut expired_node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let frame = expired_node
        .resume_frame(&identity, "session-1", b"resume-2", T0 + TTL + 1)
        .unwrap();
    let replies = module
        .handle_frame(frame, &ToyVerifier, T0 + TTL + 1)
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.session_expired");

    // 验签失败 → 拒绝。
    let mut bad_sig_node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let frame = bad_sig_node
        .resume_frame(&identity, "session-1", b"resume-3", T0 + 70)
        .unwrap();
    let replies = module.handle_frame(frame, &BadVerifier, T0 + 70).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.signature_invalid");

    // 未知会话 → 拒绝。
    let mut unknown_node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let frame = unknown_node
        .resume_frame(&identity, "session-999", b"resume-4", T0 + 80)
        .unwrap();
    let replies = module.handle_frame(frame, &ToyVerifier, T0 + 80).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(error_code(&replies[0]), "NP.auth.session_invalid");

    // 恢复失败后退回完整握手：reset 后重新走 Hello/Challenge/Signed/SessionOk。
    let mut fallback = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let frame = fallback
        .resume_frame(&identity, "session-999", b"resume-5", T0 + 90)
        .unwrap();
    let replies = module.handle_frame(frame, &ToyVerifier, T0 + 90).unwrap();
    let err = fallback
        .on_frame(replies[0].clone(), &identity, T0 + 90)
        .unwrap_err();
    assert!(matches!(err, HandshakeError::Protocol(_)));
    fallback.reset();
    assert_eq!(fallback.state(), NodeState::Idle);
    assert!(fallback.established().is_none());
    let established =
        full_handshake(&mut module, &mut fallback, &identity, &ToyVerifier, T0 + 91).unwrap();
    assert_eq!(established.session_id, "session-2");
}

#[test]
fn node_state_machine_rejects_invalid_transitions_and_unexpected_frames() {
    let identity = ToyIdentity::new("key-node-1");
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    // Idle 状态收帧非法。
    let challenge = HandshakeMessage::Challenge(Challenge {
        nonce: b"n".to_vec(),
    })
    .to_frame()
    .unwrap();
    assert!(matches!(
        node.on_frame(challenge.clone(), &identity, T0),
        Err(HandshakeError::InvalidState(_))
    ));
    // 进入 AwaitingChallenge 后重复 hello / register 非法。
    let _hello = node.hello_frame().unwrap();
    assert_eq!(node.state(), NodeState::AwaitingChallenge);
    assert!(matches!(
        node.hello_frame(),
        Err(HandshakeError::InvalidState(_))
    ));
    assert!(matches!(
        node.register_frame(&identity),
        Err(HandshakeError::InvalidState(_))
    ));
    // AwaitingChallenge 收到 SessionOk → UnexpectedFrame。
    let session_ok = HandshakeMessage::SessionOk(SessionOk {
        session_id: "s".to_owned(),
        expires_at: 0,
        principal: "p".to_owned(),
        host_id: None,
    })
    .to_frame()
    .unwrap();
    assert!(matches!(
        node.on_frame(session_ok, &identity, T0),
        Err(HandshakeError::UnexpectedFrame {
            expected: "challenge",
            kind: 0x05
        })
    ));
    // AwaitingSession 收到 Challenge → UnexpectedFrame。
    let signed = node
        .on_frame(challenge, &identity, T0)
        .unwrap()
        .expect("signed");
    assert_eq!(signed.kind, types::SIGNED);
    assert_eq!(node.state(), NodeState::AwaitingSession);
    let challenge_again = HandshakeMessage::Challenge(Challenge {
        nonce: b"n2".to_vec(),
    })
    .to_frame()
    .unwrap();
    assert!(matches!(
        node.on_frame(challenge_again, &identity, T0),
        Err(HandshakeError::UnexpectedFrame {
            expected: "session_ok",
            kind: 0x03
        })
    ));
}

#[test]
fn retry_later_asks_node_to_back_off_without_changing_state() {
    let identity = ToyIdentity::new("key-node-1");
    let mut node = NodeHandshake::new(
        "node-1",
        Some("host-a".to_owned()),
        ProtocolVersion::new(1, 0),
        node_caps(),
    );
    let _hello = node.hello_frame().unwrap();
    let retry = HandshakeMessage::RetryLater(RetryLater {
        retry_after_ms: 2_500,
    })
    .to_frame()
    .unwrap();
    assert_eq!(retry.kind, types::RETRY_LATER);
    assert_eq!(types::range_name(retry.kind), "handshake");
    let err = node.on_frame(retry, &identity, T0).unwrap_err();
    assert_eq!(
        err,
        HandshakeError::RetryLater {
            retry_after_ms: 2_500
        }
    );
    assert_eq!(node.state(), NodeState::AwaitingChallenge);

    // 签名阶段同样可能收到限流应答。
    let challenge = HandshakeMessage::Challenge(Challenge {
        nonce: b"n".to_vec(),
    })
    .to_frame()
    .unwrap();
    let _signed = node
        .on_frame(challenge, &identity, T0)
        .unwrap()
        .expect("signed");
    let retry = HandshakeMessage::RetryLater(RetryLater {
        retry_after_ms: 1_000,
    })
    .to_frame()
    .unwrap();
    let err = node.on_frame(retry, &identity, T0).unwrap_err();
    assert_eq!(
        err,
        HandshakeError::RetryLater {
            retry_after_ms: 1_000
        }
    );
    assert_eq!(node.state(), NodeState::AwaitingSession);

    // 退避后可 reset 后重新完整握手。
    node.reset();
    assert_eq!(node.state(), NodeState::Idle);
    assert!(node.established().is_none());
}
