use atlas_link::batch::{Batch, BatchError};
use atlas_link::cbor::Cbor;
use atlas_link::error::{ErrorCode, ErrorCodeError, ProtocolError, ProtocolErrorError, NP_DOMAINS};
use atlas_link::fragment::{split_payload, Fragment, FragmentError, Reassembler};
use atlas_link::frame::{types, Frame};

#[test]
fn batch_frame_round_trip() {
    let batch = Batch::new()
        .push(types::EVENT, b"ev1".to_vec())
        .push(types::HEARTBEAT, Vec::new())
        .push(types::GATE_DECISION, b"ok".to_vec());
    let frame = batch.to_frame().unwrap();
    assert_eq!(frame.kind, types::BATCH);
    let decoded = Batch::from_frame(&frame).unwrap();
    assert_eq!(decoded, batch);
    assert_eq!(decoded.messages.len(), 3);
    assert_eq!(decoded.messages[0].kind, types::EVENT);
    assert_eq!(decoded.messages[0].payload, b"ev1");
}

#[test]
fn batch_rejects_empty_and_malformed_payloads() {
    assert_eq!(Batch::new().to_frame().unwrap_err(), BatchError::Empty);
    assert_eq!(
        Batch::decode_payload(&Cbor::Array(vec![]).encode()).unwrap_err(),
        BatchError::Empty
    );
    let short_item = Cbor::Array(vec![Cbor::Array(vec![Cbor::UInt(1)])]).encode();
    assert!(matches!(
        Batch::decode_payload(&short_item),
        Err(BatchError::Malformed(_))
    ));
    let not_array = Cbor::UInt(1).encode();
    assert!(matches!(
        Batch::decode_payload(&not_array),
        Err(BatchError::Malformed(_))
    ));
    let event_frame = Frame::new(types::EVENT, Vec::new()).unwrap();
    assert_eq!(
        Batch::from_frame(&event_frame).unwrap_err(),
        BatchError::NotBatch(types::EVENT)
    );
}

#[test]
fn split_and_reassemble_out_of_order() {
    let payload = b"hello world";
    let fragments = split_payload(7, payload, 4).unwrap();
    assert_eq!(fragments.len(), 3);
    assert_eq!(fragments[0].data, b"hell");
    assert_eq!(fragments[1].data, b"o wo");
    assert_eq!(fragments[2].data, b"rld");
    for (i, f) in fragments.iter().enumerate() {
        assert_eq!(f.index, i as u32);
        assert_eq!(f.total, 3);
        assert_eq!(f.payload_id, 7);
    }

    let mut reassembler = Reassembler::new();
    assert_eq!(reassembler.in_progress(), 0);
    assert_eq!(reassembler.push(fragments[2].clone()).unwrap(), None);
    assert_eq!(reassembler.in_progress(), 1);
    assert_eq!(reassembler.push(fragments[0].clone()).unwrap(), None);
    let done = reassembler.push(fragments[1].clone()).unwrap();
    assert_eq!(done.as_deref(), Some(&payload[..]));
    assert_eq!(reassembler.in_progress(), 0);

    // 帧往返。
    for f in &fragments {
        let frame = f.to_frame().unwrap();
        assert_eq!(frame.kind, types::FRAGMENT);
        assert_eq!(&Fragment::from_frame(&frame).unwrap(), f);
    }
}

#[test]
fn fragment_errors_are_explicit() {
    assert!(matches!(
        split_payload(1, b"", 4),
        Err(FragmentError::EmptyPayload)
    ));
    assert!(matches!(
        split_payload(1, b"abc", 0),
        Err(FragmentError::Malformed(_))
    ));

    let mut reassembler = Reassembler::new();
    let f0 = Fragment {
        payload_id: 1,
        index: 0,
        total: 2,
        data: b"a".to_vec(),
    };
    assert_eq!(reassembler.push(f0.clone()).unwrap(), None);
    assert_eq!(
        reassembler.push(f0.clone()).unwrap_err(),
        FragmentError::DuplicateIndex {
            payload_id: 1,
            index: 0
        }
    );
    let wrong_total = Fragment {
        payload_id: 1,
        index: 1,
        total: 3,
        data: b"b".to_vec(),
    };
    assert_eq!(
        reassembler.push(wrong_total).unwrap_err(),
        FragmentError::InconsistentTotal {
            payload_id: 1,
            expected: 2,
            got: 3
        }
    );
    let bad_index = Fragment {
        payload_id: 9,
        index: 2,
        total: 2,
        data: vec![],
    };
    assert_eq!(
        reassembler.push(bad_index).unwrap_err(),
        FragmentError::IndexOutOfRange { index: 2, total: 2 }
    );
    let zero_total = Fragment {
        payload_id: 9,
        index: 0,
        total: 0,
        data: vec![],
    };
    assert_eq!(
        reassembler.push(zero_total).unwrap_err(),
        FragmentError::ZeroTotal
    );

    // 载荷形状错误。
    let malformed = Cbor::Array(vec![Cbor::UInt(1)]).encode();
    assert!(matches!(
        Fragment::decode_payload(&malformed),
        Err(FragmentError::Malformed(_))
    ));
    let zero_payload = Cbor::Array(vec![
        Cbor::UInt(1),
        Cbor::UInt(0),
        Cbor::UInt(0),
        Cbor::Bytes(vec![]),
    ])
    .encode();
    assert_eq!(
        Fragment::decode_payload(&zero_payload).unwrap_err(),
        FragmentError::ZeroTotal
    );
    let event_frame = Frame::new(types::EVENT, Vec::new()).unwrap();
    assert_eq!(
        Fragment::from_frame(&event_frame).unwrap_err(),
        FragmentError::NotFragment(types::EVENT)
    );
}

#[test]
fn error_code_parsing_and_http_mapping() {
    assert_eq!(NP_DOMAINS.len(), 10);

    let code = ErrorCode::parse("NP.proto.frame_malformed").unwrap();
    assert_eq!(code.domain, "proto");
    assert_eq!(code.reason, "frame_malformed");
    assert_eq!(code.to_string(), "NP.proto.frame_malformed");
    assert!(code.is_known_domain());
    assert_eq!(code.http_code(), "ATLAS.bus.frame_malformed");

    let auth = ErrorCode::parse("NP.auth.signature_invalid").unwrap();
    assert_eq!(auth.http_code(), "ATLAS.auth.signature_invalid");

    // 未知域 → ATLAS.impl.unknown。
    let unknown_domain = ErrorCode::parse("NP.foo.bar").unwrap();
    assert!(!unknown_domain.is_known_domain());
    assert_eq!(unknown_domain.http_code(), "ATLAS.impl.unknown");
    assert_eq!(
        unknown_domain.http_code_checked(&["bar"]),
        "ATLAS.impl.unknown"
    );

    // 已知域 + 原因表：未登记原因 → unknown。
    let rate = ErrorCode::proto("rate_limited").unwrap();
    assert_eq!(
        rate.http_code_checked(&["rate_limited"]),
        "ATLAS.bus.rate_limited"
    );
    assert_eq!(rate.http_code_checked(&[]), "ATLAS.bus.unknown");

    assert_eq!(
        ErrorCode::parse("ATLAS.proto.x").unwrap_err(),
        ErrorCodeError::MissingPrefix
    );
    assert_eq!(
        ErrorCode::parse("NP.proto").unwrap_err(),
        ErrorCodeError::MissingParts
    );
    assert_eq!(
        ErrorCode::parse("NP.Proto.x").unwrap_err(),
        ErrorCodeError::InvalidDomain("Proto".to_owned())
    );
    assert_eq!(
        ErrorCode::parse("NP.proto.Bad").unwrap_err(),
        ErrorCodeError::InvalidReason("Bad".to_owned())
    );
    assert_eq!(
        ErrorCode::parse("NP.proto.a.b").unwrap_err(),
        ErrorCodeError::InvalidReason("a.b".to_owned())
    );
    assert!(matches!(
        ErrorCode::new("proto", "bad reason"),
        Err(ErrorCodeError::InvalidReason(_))
    ));
}

#[test]
fn protocol_error_frame_round_trip() {
    let code = ErrorCode::proto("gate_conflict").unwrap();
    let error = ProtocolError::new(code, "gate conflict", false)
        .with_detail(Cbor::map([
            ("gate_id", Cbor::text("g-1")),
            ("node", Cbor::text("n-1")),
        ]))
        .with_reference("evt-123");

    let frame = error.to_frame().unwrap();
    assert_eq!(frame.kind, types::ERROR);
    assert_eq!(frame.kind, 0xE0);
    assert_eq!(ProtocolError::from_frame(&frame).unwrap(), error);

    // 载荷为 CBOR 映射，含 code/message/detail/retryable/ref。
    let payload = Cbor::decode(&frame.payload).unwrap();
    assert_eq!(
        payload.get("code").and_then(Cbor::as_text),
        Some("NP.proto.gate_conflict")
    );
    assert_eq!(
        payload.get("message").and_then(Cbor::as_text),
        Some("gate conflict")
    );
    assert_eq!(
        payload.get("retryable").and_then(Cbor::as_bool),
        Some(false)
    );
    assert_eq!(payload.get("ref").and_then(Cbor::as_text), Some("evt-123"));
    assert_eq!(
        payload
            .get("detail")
            .and_then(|d| d.get("gate_id"))
            .and_then(Cbor::as_text),
        Some("g-1")
    );

    // 无 ref、无 detail 时仍是合法错误帧。
    let minimal = ProtocolError::new(
        ErrorCode::new("node", "write_failed").unwrap(),
        "disk",
        true,
    );
    let frame = minimal.to_frame().unwrap();
    let decoded = ProtocolError::from_frame(&frame).unwrap();
    assert_eq!(decoded, minimal);
    assert_eq!(decoded.reference, None);
    assert_eq!(decoded.code.http_code(), "ATLAS.node.write_failed");
    assert_eq!(Cbor::decode(&frame.payload).unwrap().get("ref"), None);
}

#[test]
fn protocol_error_decode_rejects_bad_payloads() {
    let good_detail = Cbor::Map(vec![]);
    // 缺 message。
    let missing = Cbor::map([
        ("code", Cbor::text("NP.proto.x")),
        ("detail", good_detail.clone()),
        ("retryable", Cbor::Bool(false)),
    ])
    .encode();
    assert_eq!(
        ProtocolError::decode_payload(&missing).unwrap_err(),
        ProtocolErrorError::MissingField("message")
    );

    // 字段类型错。
    let wrong_message = Cbor::map([
        ("code", Cbor::text("NP.proto.x")),
        ("message", Cbor::UInt(1)),
        ("detail", good_detail.clone()),
        ("retryable", Cbor::Bool(false)),
    ])
    .encode();
    assert!(matches!(
        ProtocolError::decode_payload(&wrong_message),
        Err(ProtocolErrorError::MissingField("message"))
    ));
    let wrong_detail = Cbor::map([
        ("code", Cbor::text("NP.proto.x")),
        ("message", Cbor::text("m")),
        ("detail", Cbor::UInt(1)),
        ("retryable", Cbor::Bool(false)),
    ])
    .encode();
    assert_eq!(
        ProtocolError::decode_payload(&wrong_detail).unwrap_err(),
        ProtocolErrorError::InvalidField("detail")
    );
    let wrong_retryable = Cbor::map([
        ("code", Cbor::text("NP.proto.x")),
        ("message", Cbor::text("m")),
        ("detail", good_detail),
        ("retryable", Cbor::text("no")),
    ])
    .encode();
    assert!(matches!(
        ProtocolError::decode_payload(&wrong_retryable),
        Err(ProtocolErrorError::MissingField("retryable"))
    ));

    // 错误码非法。
    let bad_code = Cbor::map([
        ("code", Cbor::text("NOT_NP")),
        ("message", Cbor::text("m")),
        ("detail", Cbor::Map(vec![])),
        ("retryable", Cbor::Bool(false)),
    ])
    .encode();
    assert!(matches!(
        ProtocolError::decode_payload(&bad_code),
        Err(ProtocolErrorError::Code(ErrorCodeError::MissingPrefix))
    ));

    // 载荷不是映射。
    assert_eq!(
        ProtocolError::decode_payload(&Cbor::UInt(1).encode()).unwrap_err(),
        ProtocolErrorError::InvalidField("payload")
    );

    // 构造时 detail 不是映射。
    let error = ProtocolError::new(ErrorCode::proto("x").unwrap(), "m", false)
        .with_detail(Cbor::Bool(true));
    assert_eq!(
        error.encode_payload().unwrap_err(),
        ProtocolErrorError::InvalidField("detail")
    );

    // 非错误帧。
    let event_frame = Frame::new(types::EVENT, Vec::new()).unwrap();
    assert_eq!(
        ProtocolError::from_frame(&event_frame).unwrap_err(),
        ProtocolErrorError::NotErrorFrame(types::EVENT)
    );
}
