use atlas_link::cbor::Cbor;
use atlas_link::envelope::{EnvelopeError, EventEnvelope, EventSource};
use atlas_link::frame::{types, Frame};
use atlas_link::gate::{
    DecisionSource, GateClient, GateConfig, GateDecision, GateError, GateRequest, GateVote,
    BLOCKING_EVENTS, DEFAULT_TIMEOUT_MS, RESEND_WINDOW_MS,
};
use atlas_link::ulid::{Ulid, UlidGenerator};

const KNOWN_ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn empty_map() -> Cbor {
    Cbor::Map(Vec::new())
}

fn sample_envelope() -> EventEnvelope {
    EventEnvelope::new(
        KNOWN_ULID,
        "node-1:event-1",
        "mcdr.general_info@v1",
        EventSource::node("node-1", Some("host-a".to_owned()), "server"),
        1_700_000_000,
        "INFO",
        "P1",
        Cbor::map([("message", Cbor::text("hello world"))]),
    )
    .unwrap()
}

#[test]
fn event_envelope_round_trip_and_optional_fields() {
    let envelope = sample_envelope();
    let bytes = envelope.encode().unwrap();
    let decoded = EventEnvelope::decode(&bytes).unwrap();
    assert_eq!(decoded, envelope);
    // 节点外发：seq 与 ts_received 省略。
    let map = Cbor::decode(&bytes).unwrap();
    assert_eq!(map.get("seq"), None);
    assert_eq!(map.get("ts_received"), None);
    assert_eq!(
        map.get("type").and_then(Cbor::as_text),
        Some("mcdr.general_info@v1")
    );
    assert_eq!(
        map.get("ts_event").and_then(Cbor::as_i64),
        Some(1_700_000_000)
    );
    assert_eq!(
        map.get("source")
            .and_then(|s| s.get("node_id"))
            .and_then(Cbor::as_text),
        Some("node-1")
    );

    // 模块补 seq 与 ts_received 后可往返。
    let mut filled = envelope.clone();
    filled.seq = Some(42);
    filled.ts_received = Some(1_700_000_001);
    let bytes = filled.encode().unwrap();
    assert_eq!(EventEnvelope::decode(&bytes).unwrap(), filled);

    // 帧往返。
    let frame = envelope.to_frame().unwrap();
    assert_eq!(frame.kind, types::EVENT);
    assert_eq!(EventEnvelope::from_frame(&frame).unwrap(), envelope);

    // 缺 source 的节点事件也可用（由 component 标识来源）。
    let source = EventSource {
        host_id: None,
        node_id: None,
        component: Some("module".to_owned()),
    };
    let env = EventEnvelope::new(
        KNOWN_ULID,
        "k",
        "node.result@v1",
        source,
        1,
        "INFO",
        "P0",
        Cbor::Null,
    )
    .unwrap();
    assert_eq!(EventEnvelope::decode(&env.encode().unwrap()).unwrap(), env);
}

#[test]
fn event_envelope_validation_rejects_bad_fields() {
    let base = sample_envelope();

    let mut bad = base.clone();
    bad.event_id = "not-a-ulid".to_owned();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    let mut bad = base.clone();
    bad.idempotency_key = "  ".to_owned();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    let mut bad = base.clone();
    bad.event_type = "no-at-sign".to_owned();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    let mut bad = base.clone();
    bad.source = EventSource::default();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    let mut bad = base.clone();
    bad.severity = String::new();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    let mut bad = base.clone();
    bad.droppability = "P3".to_owned();
    assert!(matches!(bad.encode(), Err(EnvelopeError::Invalid(_))));

    // 解码缺字段。
    let missing = Cbor::map([
        ("event_id", Cbor::text(KNOWN_ULID)),
        ("idempotency_key", Cbor::text("k")),
    ])
    .encode();
    assert!(matches!(
        EventEnvelope::decode(&missing),
        Err(EnvelopeError::Invalid(_))
    ));

    // 非事件帧。
    let heartbeat = Frame::new(types::HEARTBEAT, Vec::new()).unwrap();
    assert_eq!(
        EventEnvelope::from_frame(&heartbeat).unwrap_err(),
        EnvelopeError::NotEventFrame(types::HEARTBEAT)
    );
}

#[test]
fn gate_request_round_trip_and_validation() {
    let request = GateRequest::new(
        KNOWN_ULID,
        BLOCKING_EVENTS[0],
        Cbor::map([("reason", Cbor::text("manual"))]),
    )
    .unwrap();
    let frame = request.to_frame().unwrap();
    assert_eq!(frame.kind, types::GATE_REQUEST);
    assert_eq!(GateRequest::from_frame(&frame).unwrap(), request);

    // 非阻塞事件。
    assert!(matches!(
        GateRequest::new(KNOWN_ULID, "mcdr.general_info", empty_map()),
        Err(GateError::NotBlockingEvent(_))
    ));
    // 非 ULID 的 gate_id。
    assert!(matches!(
        GateRequest::new("bad-id", BLOCKING_EVENTS[0], empty_map()),
        Err(GateError::Invalid(_))
    ));
    // 上下文必须是映射。
    assert!(matches!(
        GateRequest::new(KNOWN_ULID, BLOCKING_EVENTS[0], Cbor::Bool(true)),
        Err(GateError::Invalid(_))
    ));
    // 帧类型不符。
    let wrong = Frame::new(types::GATE_DECISION, Vec::new()).unwrap();
    assert!(matches!(
        GateRequest::from_frame(&wrong),
        Err(GateError::Invalid(_))
    ));
}

#[test]
fn gate_decision_aggregation_and_round_trip() {
    let allow = GateDecision::aggregate(
        KNOWN_ULID,
        vec![
            GateVote {
                decider: "module".to_owned(),
                allow: true,
                reason: None,
            },
            GateVote {
                decider: "ops".to_owned(),
                allow: true,
                reason: Some("ok".to_owned()),
            },
        ],
    )
    .unwrap();
    assert!(allow.allow);
    let frame = allow.to_frame().unwrap();
    assert_eq!(frame.kind, types::GATE_DECISION);
    assert_eq!(GateDecision::from_frame(&frame).unwrap(), allow);

    // 任一拒绝即拒绝，并保留全部裁决者与理由。
    let deny = GateDecision::aggregate(
        KNOWN_ULID,
        vec![
            GateVote {
                decider: "module".to_owned(),
                allow: true,
                reason: None,
            },
            GateVote {
                decider: "ops".to_owned(),
                allow: false,
                reason: Some("maintenance".to_owned()),
            },
        ],
    )
    .unwrap();
    assert!(!deny.allow);
    assert_eq!(deny.votes.len(), 2);
    let frame = deny.to_frame().unwrap();
    let decoded = GateDecision::from_frame(&frame).unwrap();
    assert_eq!(decoded, deny);
    assert_eq!(decoded.votes[1].reason.as_deref(), Some("maintenance"));

    // 无裁决者非法。
    assert!(matches!(
        GateDecision::aggregate(KNOWN_ULID, vec![]),
        Err(GateError::Invalid(_))
    ));

    // 手工构造 allow 与 votes 不一致的裁决帧 → 拒绝。
    let inconsistent = Cbor::map([
        ("gate_id", Cbor::text(KNOWN_ULID)),
        ("allow", Cbor::Bool(true)),
        (
            "votes",
            Cbor::Array(vec![Cbor::map([
                ("decider", Cbor::text("ops")),
                ("allow", Cbor::Bool(false)),
                ("reason", Cbor::text("no")),
            ])]),
        ),
    ]);
    let frame = Frame::new(types::GATE_DECISION, inconsistent.encode()).unwrap();
    assert!(matches!(
        GateDecision::from_frame(&frame),
        Err(GateError::Invalid(_))
    ));

    let wrong = Frame::new(types::GATE_REQUEST, Vec::new()).unwrap();
    assert!(matches!(
        GateDecision::from_frame(&wrong),
        Err(GateError::Invalid(_))
    ));
}

#[test]
fn module_decision_flow_and_decision_envelope() {
    let mut client = GateClient::new("node-1", GateConfig::default());
    let (request, frame) = client
        .begin_gate(
            "mcdr.server_start_pre",
            Cbor::map([("phase", Cbor::text("start"))]),
            1_000,
        )
        .unwrap();
    assert_eq!(request.event, "mcdr.server_start_pre");
    let generated = Ulid::parse(&request.gate_id).expect("gate_id is a ULID");
    assert_eq!(generated.to_string(), request.gate_id);
    assert_eq!(frame.kind, types::GATE_REQUEST);
    assert_eq!(client.pending_ids(), vec![request.gate_id.as_str()]);
    assert!(!client.is_decided(&request.gate_id));

    let decision = GateDecision::aggregate(
        request.gate_id.clone(),
        vec![GateVote {
            decider: "module".to_owned(),
            allow: true,
            reason: None,
        }],
    )
    .unwrap();
    let decided = client
        .on_decision(decision.to_frame().unwrap(), 1_100)
        .unwrap();
    assert!(decided.allow);
    assert_eq!(decided.source, DecisionSource::Module);
    assert_eq!(decided.decided_at_ms, 1_100);
    assert_eq!(decided.resend_until_ms, 1_100 + RESEND_WINDOW_MS);
    assert!(client.is_decided(&request.gate_id));
    assert!(client.pending_ids().is_empty());

    // 已裁决：不再重复裁决/请求/降级。
    assert!(matches!(
        client.on_decision(decision.to_frame().unwrap(), 1_200),
        Err(GateError::AlreadyDecided(_))
    ));
    assert_eq!(client.on_timeout(&request.gate_id, 9_999).unwrap(), None);
    assert!(matches!(
        client.local_fallback(&request.gate_id, "late", 9_999),
        Err(GateError::AlreadyDecided(_))
    ));

    // gate.decided 通知信封。
    let envelope = client.decision_envelope(&request.gate_id).unwrap();
    assert_eq!(envelope.event_type, "gate.decided@v1");
    assert_eq!(envelope.droppability, "P0");
    assert_eq!(envelope.source.node_id.as_deref(), Some("node-1"));
    assert_eq!(envelope.source.component.as_deref(), Some("node"));
    assert_eq!(envelope.event_id, decided.notification_event_id);
    assert_eq!(
        envelope.idempotency_key,
        format!("gate.decided:{}", request.gate_id)
    );
    assert_eq!(envelope.ts_event, 1);
    assert_eq!(
        envelope.payload.get("allow").and_then(Cbor::as_bool),
        Some(true)
    );
    assert_eq!(
        envelope.payload.get("source").and_then(Cbor::as_text),
        Some("module")
    );
    assert_eq!(
        envelope.payload.get("event").and_then(Cbor::as_text),
        Some("mcdr.server_start_pre")
    );
    assert_eq!(
        envelope.payload.get("gate_id").and_then(Cbor::as_text),
        Some(request.gate_id.as_str())
    );
    // 信封可走事件帧往返。
    let frame = envelope.to_frame().unwrap();
    assert_eq!(EventEnvelope::from_frame(&frame).unwrap(), envelope);

    // 未知 gate 的裁决/信封。
    assert!(matches!(
        client.decision_envelope(KNOWN_ULID),
        Err(GateError::UnknownGate(_))
    ));
    let stray = GateDecision::aggregate(
        KNOWN_ULID,
        vec![GateVote {
            decider: "module".to_owned(),
            allow: true,
            reason: None,
        }],
    )
    .unwrap();
    assert!(matches!(
        client.on_decision(stray.to_frame().unwrap(), 1_300),
        Err(GateError::UnknownGate(_))
    ));
}

#[test]
fn multi_decider_deny_is_propagated() {
    let mut client = GateClient::new("node-1", GateConfig::default());
    let (request, _) = client
        .begin_gate("mcdr.server_stop", empty_map(), 0)
        .unwrap();
    let decision = GateDecision::aggregate(
        request.gate_id.clone(),
        vec![
            GateVote {
                decider: "module".to_owned(),
                allow: true,
                reason: None,
            },
            GateVote {
                decider: "ops".to_owned(),
                allow: false,
                reason: Some("maintenance".to_owned()),
            },
        ],
    )
    .unwrap();
    let decided = client
        .on_decision(decision.to_frame().unwrap(), 10)
        .unwrap();
    assert!(!decided.allow);
    assert_eq!(decided.votes.len(), 2);
    let envelope = client.decision_envelope(&request.gate_id).unwrap();
    assert_eq!(
        envelope.payload.get("allow").and_then(Cbor::as_bool),
        Some(false)
    );
    assert_eq!(
        envelope
            .payload
            .get("deciders")
            .and_then(Cbor::as_array)
            .map(|v| v.len()),
        Some(2)
    );
}

#[test]
fn timeout_uses_default_policy_allow_or_deny() {
    let mut client = GateClient::new("node-1", GateConfig::default());
    assert_eq!(client.config().timeout_ms, DEFAULT_TIMEOUT_MS);
    assert_eq!(client.config().timeout_ms, 5_000);
    assert_eq!(client.config().resend_window_ms, RESEND_WINDOW_MS);
    assert!(client.config().default_allow);

    let (request, _) = client
        .begin_gate("mcdr.server_start_pre", empty_map(), 0)
        .unwrap();
    assert_eq!(client.on_timeout(&request.gate_id, 4_999).unwrap(), None);
    assert!(!client.is_decided(&request.gate_id));
    let decided = client
        .on_timeout(&request.gate_id, 5_000)
        .unwrap()
        .expect("timeout decision");
    assert!(decided.allow);
    assert_eq!(decided.source, DecisionSource::TimeoutDefault);
    assert_eq!(decided.votes.len(), 1);
    assert_eq!(decided.votes[0].decider, "local_default_policy");
    assert_eq!(
        decided.votes[0].reason.as_deref(),
        Some("timeout waiting for module decision")
    );
    assert!(client.is_decided(&request.gate_id));
    assert!(client.pending_ids().is_empty());
    // 已裁决后再次超时检查不再产生新裁决。
    assert_eq!(client.on_timeout(&request.gate_id, 6_000).unwrap(), None);
    let envelope = client.decision_envelope(&request.gate_id).unwrap();
    assert_eq!(
        envelope.payload.get("source").and_then(Cbor::as_text),
        Some("timeout_default")
    );

    // 可配置为默认拒绝。
    let mut deny_client = GateClient::new(
        "node-1",
        GateConfig {
            default_allow: false,
            ..GateConfig::default()
        },
    );
    let (request, _) = deny_client
        .begin_gate("mcdr.mcdr_stop", empty_map(), 0)
        .unwrap();
    let decided = deny_client
        .on_timeout(&request.gate_id, 5_000)
        .unwrap()
        .unwrap();
    assert!(!decided.allow);
    assert_eq!(decided.source, DecisionSource::TimeoutDefault);
}

#[test]
fn local_fallback_when_module_unreachable() {
    let mut client = GateClient::new("node-1", GateConfig::default());
    let (request, _) = client
        .begin_gate("mcdr.server_start_pre", empty_map(), 0)
        .unwrap();
    let decided = client
        .local_fallback(&request.gate_id, "module unreachable", 120)
        .unwrap();
    assert!(decided.allow);
    assert_eq!(decided.source, DecisionSource::LocalFallback);
    assert_eq!(decided.votes[0].decider, "local_fallback");
    assert_eq!(
        decided.votes[0].reason.as_deref(),
        Some("module unreachable")
    );
    assert!(client.is_decided(&request.gate_id));

    // 模块迟到的裁决不推翻本地裁决。
    let late = GateDecision::aggregate(
        request.gate_id.clone(),
        vec![GateVote {
            decider: "module".to_owned(),
            allow: false,
            reason: Some("deny".to_owned()),
        }],
    )
    .unwrap();
    assert!(matches!(
        client.on_decision(late.to_frame().unwrap(), 200),
        Err(GateError::AlreadyDecided(_))
    ));
    assert!(client.decided(&request.gate_id).unwrap().allow);
    let envelope = client.decision_envelope(&request.gate_id).unwrap();
    assert_eq!(
        envelope.payload.get("source").and_then(Cbor::as_text),
        Some("local_fallback")
    );

    // 未知 gate。
    assert!(matches!(
        client.local_fallback(KNOWN_ULID, "x", 0),
        Err(GateError::UnknownGate(_))
    ));
}

#[test]
fn resend_is_disabled_without_rate_config_and_respects_window() {
    // 默认配置：补发速率/突发未定稿 → 不得补发。
    let mut client = GateClient::new("node-1", GateConfig::default());
    let (request, _) = client
        .begin_gate("mcdr.server_stop", empty_map(), 0)
        .unwrap();
    client
        .local_fallback(&request.gate_id, "module unreachable", 100)
        .unwrap();
    assert!(client.tick_resend(100).is_empty());
    assert!(client.tick_resend(1_000).is_empty());

    // 短窗口：窗口内补发，超窗后停止补发，但已裁决标记保留（不再重复请求）。
    let config = GateConfig {
        resend_rate_per_sec: Some(10.0),
        resend_burst: Some(10.0),
        resend_window_ms: 1_000,
        ..GateConfig::default()
    };
    let mut client = GateClient::new("node-1", config);
    let (request, _) = client.begin_gate("mcdr.mcdr_stop", empty_map(), 0).unwrap();
    client
        .local_fallback(&request.gate_id, "module unreachable", 0)
        .unwrap();
    assert_eq!(client.tick_resend(0).len(), 1);
    assert_eq!(client.tick_resend(1_000).len(), 0);
    assert_eq!(client.tick_resend(1_001).len(), 0);
    assert!(client.is_decided(&request.gate_id));
}

#[test]
fn resend_token_bucket_rotates_and_confirmation_stops_it() {
    let config = GateConfig {
        resend_rate_per_sec: Some(2.0),
        resend_burst: Some(2.0),
        ..GateConfig::default()
    };
    let mut client = GateClient::new("node-1", config);
    let (r1, _) = client
        .begin_gate("mcdr.server_start_pre", empty_map(), 0)
        .unwrap();
    let (r2, _) = client
        .begin_gate("mcdr.server_stop", empty_map(), 0)
        .unwrap();
    let d1 = client
        .local_fallback(&r1.gate_id, "module unreachable", 0)
        .unwrap();
    let d2 = client
        .local_fallback(&r2.gate_id, "module unreachable", 0)
        .unwrap();
    assert_ne!(d1.notification_event_id, d2.notification_event_id);

    // burst = 2：同一毫秒可发两条（两个 gate 各一条），随后令牌耗尽。
    let first = client.tick_resend(0);
    assert_eq!(first.len(), 2);
    assert!(client.tick_resend(0).is_empty());
    let mut sent: Vec<String> = first.iter().map(|e| e.idempotency_key.clone()).collect();
    sent.sort();
    let mut expected = vec![
        format!("gate.decided:{}", r1.gate_id),
        format!("gate.decided:{}", r2.gate_id),
    ];
    expected.sort();
    assert_eq!(sent, expected);

    // 同一裁决复用同一 event_id 与幂等键。
    assert_eq!(
        client.decision_envelope(&r1.gate_id).unwrap().event_id,
        d1.notification_event_id
    );
    assert_eq!(
        client.decision_envelope(&r2.gate_id).unwrap().event_id,
        d2.notification_event_id
    );

    // 500ms 后按 2 条/秒补 1 条令牌。
    assert_eq!(client.tick_resend(500).len(), 1);

    // 确认后停止补发该 gate。
    assert!(client.confirm_decided(&r1.gate_id));
    assert!(!client.confirm_decided(&r1.gate_id));
    let after_confirm = client.tick_resend(1_000);
    assert_eq!(after_confirm.len(), 1);
    assert_eq!(
        after_confirm[0].idempotency_key,
        format!("gate.decided:{}", r2.gate_id)
    );

    assert!(client.confirm_decided(&r2.gate_id));
    assert!(client.tick_resend(2_000).is_empty());
    assert!(client.tick_resend(10_000).is_empty());
    assert!(client.is_decided(&r1.gate_id));
    assert!(client.is_decided(&r2.gate_id));
}

#[test]
fn gate_ids_are_monotonic_ulids_per_client() {
    let mut client = GateClient::new("node-1", GateConfig::default());
    let mut ids = Vec::new();
    for i in 0..5 {
        let (request, _) = client
            .begin_gate(
                BLOCKING_EVENTS[i % BLOCKING_EVENTS.len()],
                empty_map(),
                1_000,
            )
            .unwrap();
        ids.push(request.gate_id);
    }
    for pair in ids.windows(2) {
        assert!(pair[0] < pair[1], "{} vs {}", pair[0], pair[1]);
    }
    // 另一个生成器可用于确定性测试：同毫秒连续生成严格递增。
    let mut generator = UlidGenerator::with_seed(7);
    let a = generator.generate(500).to_string();
    let b = generator.generate(500).to_string();
    assert!(a < b);
}
