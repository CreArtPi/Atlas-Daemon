use atlas_link::cbor::{Cbor, CborError};
use atlas_link::frame::{types, Frame, FrameDecoder, FrameError, FRAME_VERSION, MAX_PAYLOAD};

#[test]
fn cbor_known_encodings_match_rfc_8949() {
    let cases: Vec<(Cbor, Vec<u8>)> = vec![
        (Cbor::UInt(0), vec![0x00]),
        (Cbor::UInt(23), vec![0x17]),
        (Cbor::UInt(24), vec![0x18, 0x18]),
        (Cbor::UInt(256), vec![0x19, 0x01, 0x00]),
        (Cbor::UInt(1_000_000), vec![0x1A, 0x00, 0x0F, 0x42, 0x40]),
        (Cbor::NInt(-1), vec![0x20]),
        (Cbor::NInt(-24), vec![0x37]),
        (Cbor::NInt(-25), vec![0x38, 0x18]),
        (Cbor::Bytes(vec![1, 2, 3]), vec![0x43, 0x01, 0x02, 0x03]),
        (Cbor::Text(String::new()), vec![0x60]),
        (Cbor::Text("a".to_owned()), vec![0x61, 0x61]),
        (
            Cbor::Array(vec![Cbor::UInt(1), Cbor::UInt(2)]),
            vec![0x82, 0x01, 0x02],
        ),
        (
            Cbor::map([("a", Cbor::UInt(1))]),
            vec![0xA1, 0x61, 0x61, 0x01],
        ),
        (Cbor::Bool(false), vec![0xF4]),
        (Cbor::Bool(true), vec![0xF5]),
        (Cbor::Null, vec![0xF6]),
        (
            Cbor::Float(1.5),
            vec![0xFB, 0x3F, 0xF8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
    ];
    for (value, bytes) in cases {
        assert_eq!(value.encode(), bytes, "encode {value:?}");
        assert_eq!(Cbor::decode(&bytes).unwrap(), value, "decode {bytes:02X?}");
    }
}

#[test]
fn cbor_round_trips_edge_values() {
    let values = vec![
        Cbor::UInt(u64::MAX),
        Cbor::NInt(i64::MIN),
        Cbor::NInt(-2),
        Cbor::Bytes(vec![]),
        Cbor::Text("中文·emoji😀".to_owned()),
        Cbor::Float(-0.25),
        Cbor::Array(vec![
            Cbor::Null,
            Cbor::Bool(true),
            Cbor::Text("x".to_owned()),
        ]),
        Cbor::map([
            ("code", Cbor::text("NP.proto.frame_malformed")),
            ("retryable", Cbor::Bool(false)),
            ("detail", Cbor::Map(vec![])),
        ]),
    ];
    for value in values {
        let bytes = value.encode();
        assert_eq!(Cbor::decode(&bytes).unwrap(), value);
    }
}

#[test]
fn cbor_accessors_and_map_lookup() {
    let value = Cbor::map([
        ("text", Cbor::text("hello")),
        ("uint", Cbor::UInt(7)),
        ("neg", Cbor::NInt(-3)),
        ("bool", Cbor::Bool(true)),
        ("bytes", Cbor::Bytes(vec![9])),
        ("list", Cbor::Array(vec![Cbor::UInt(1)])),
    ]);
    assert_eq!(value.get("text").and_then(Cbor::as_text), Some("hello"));
    assert_eq!(value.get("uint").and_then(Cbor::as_u64), Some(7));
    assert_eq!(value.get("neg").and_then(Cbor::as_i64), Some(-3));
    assert_eq!(value.get("bool").and_then(Cbor::as_bool), Some(true));
    assert_eq!(
        value.get("bytes").and_then(Cbor::as_bytes),
        Some(&[9u8][..])
    );
    assert_eq!(
        value.get("list").and_then(Cbor::as_array).map(|v| v.len()),
        Some(1)
    );
    assert_eq!(value.get("missing"), None);
    assert_eq!(Cbor::UInt(5).get("x"), None);
}

#[test]
fn cbor_rejects_malformed_input() {
    assert_eq!(Cbor::decode(&[]).unwrap_err(), CborError::UnexpectedEof);
    assert_eq!(
        Cbor::decode(&[0x00, 0x00]).unwrap_err(),
        CborError::TrailingBytes
    );
    assert_eq!(
        Cbor::decode(&[0x61, 0xFF]).unwrap_err(),
        CborError::InvalidUtf8
    );
    assert!(matches!(
        Cbor::decode(&[0x9F, 0xFF]),
        Err(CborError::Unsupported(_))
    ));
    assert_eq!(
        Cbor::decode(&[0x82, 0x01]).unwrap_err(),
        CborError::UnexpectedEof
    );
    assert_eq!(
        Cbor::decode(&[0x19, 0x01]).unwrap_err(),
        CborError::UnexpectedEof
    );
    // 70 层嵌套数组触发深度上限。
    let mut deep = vec![0x81u8; 70];
    deep.push(0x00);
    assert_eq!(Cbor::decode(&deep).unwrap_err(), CborError::DepthLimit);
}

#[test]
fn frame_encodes_header_big_endian() {
    let frame = Frame::new(types::EVENT, b"abc".to_vec()).unwrap();
    let bytes = frame.encode().unwrap();
    assert_eq!(
        bytes,
        vec![
            0,
            0,
            0,
            3,
            FRAME_VERSION,
            types::EVENT,
            0,
            0,
            b'a',
            b'b',
            b'c'
        ]
    );
    let (decoded, used) = Frame::decode_one(&bytes).unwrap().unwrap();
    assert_eq!(decoded, frame);
    assert_eq!(used, bytes.len());

    let flagged = Frame::new(types::HEARTBEAT, Vec::new())
        .unwrap()
        .with_flags(0x1234);
    let bytes = flagged.encode().unwrap();
    assert_eq!(&bytes[6..8], &[0x12, 0x34]);
    assert_eq!(Frame::decode_one(&bytes).unwrap().unwrap().0.flags, 0x1234);
}

#[test]
fn frame_rejects_oversize_and_bad_version() {
    let big = vec![0u8; MAX_PAYLOAD + 1];
    assert!(matches!(
        Frame::new(types::EVENT, big.clone()),
        Err(FrameError::PayloadTooLarge { .. })
    ));
    let mut oversized = Frame {
        version: FRAME_VERSION,
        kind: types::EVENT,
        flags: 0,
        payload: big,
    };
    assert!(matches!(
        oversized.encode(),
        Err(FrameError::PayloadTooLarge { .. })
    ));
    // 声明长度超限：只需 8 字节帧头即可判错。
    oversized.payload.clear();
    let mut header = vec![0u8; 8];
    header[0..4].copy_from_slice(&((MAX_PAYLOAD as u32) + 1).to_be_bytes());
    header[4] = FRAME_VERSION;
    header[5] = types::EVENT;
    assert!(matches!(
        Frame::decode_one(&header),
        Err(FrameError::PayloadTooLarge { .. })
    ));
    // 版本不符。
    let mut bad_version = Frame::new(types::EVENT, Vec::new())
        .unwrap()
        .encode()
        .unwrap();
    bad_version[4] = 2;
    assert_eq!(
        Frame::decode_one(&bad_version).unwrap_err(),
        FrameError::UnsupportedVersion(2)
    );
}

#[test]
fn frame_decode_one_waits_for_complete_frame() {
    let frame = Frame::new(types::EVENT, b"hello".to_vec()).unwrap();
    let bytes = frame.encode().unwrap();
    for cut in 0..bytes.len() {
        assert!(
            Frame::decode_one(&bytes[..cut]).unwrap().is_none(),
            "cut={cut}"
        );
    }
    let (decoded, used) = Frame::decode_one(&bytes).unwrap().unwrap();
    assert_eq!(decoded, frame);
    assert_eq!(used, bytes.len());
}

#[test]
fn frame_decoder_handles_partial_and_coalesced_reads() {
    let f1 = Frame::new(types::EVENT, b"one".to_vec()).unwrap();
    let f2 = Frame::new(types::HEARTBEAT, Vec::new()).unwrap();
    let mut buf = f1.encode().unwrap();
    buf.extend_from_slice(&f2.encode().unwrap());

    // 粘包一次收到两帧。
    let mut decoder = FrameDecoder::new();
    let frames = decoder.push(&buf).unwrap();
    assert_eq!(frames, vec![f1.clone(), f2.clone()]);
    assert_eq!(decoder.pending(), 0);

    // 逐字节喂入。
    let mut decoder = FrameDecoder::new();
    let mut got = Vec::new();
    for byte in &buf {
        got.extend(decoder.push(std::slice::from_ref(byte)).unwrap());
    }
    assert_eq!(got, vec![f1, f2]);
    assert_eq!(decoder.pending(), 0);

    // 半包：先收 5 字节。
    let mut decoder = FrameDecoder::new();
    assert!(decoder.push(&buf[..5]).unwrap().is_empty());
    assert_eq!(decoder.pending(), 5);
    let frames = decoder.push(&buf[5..]).unwrap();
    assert_eq!(frames.len(), 2);
}

#[test]
fn frame_type_ranges_follow_a4_allocation() {
    assert_eq!(types::range_name(types::REGISTER), "handshake");
    assert_eq!(types::range_name(types::HEARTBEAT), "heartbeat");
    assert_eq!(types::range_name(types::BATCH), "batch_fragment");
    assert_eq!(types::range_name(types::FRAGMENT), "batch_fragment");
    assert_eq!(types::range_name(types::EVENT), "event");
    assert_eq!(types::range_name(types::QUERY), "query_request");
    assert_eq!(types::range_name(types::GATE_REQUEST), "gate");
    assert_eq!(types::range_name(types::CONSOLE_COMMAND), "console_file");
    assert_eq!(types::range_name(types::ERROR), "error");
    assert_eq!(types::range_name(0x70), "reserved");
    assert_eq!(types::ERROR, 0xE0);
    assert!(types::is_error(0xE0));
    assert!(types::is_error(0xEF));
    assert!(!types::is_error(types::EVENT));
}
