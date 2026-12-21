use std::path::PathBuf;

use atlas_link::cbor::Cbor;
use atlas_link::envelope::{EventEnvelope, EventSource};
use atlas_link::outbox::{
    Inbox, Outbox, OutboxConfig, OutboxError, OverflowPolicy, DEFAULT_MAX_BYTES,
    DEFAULT_RETRY_WINDOW_MS,
};
use atlas_link::ulid::UlidGenerator;

fn make_envelope(
    generator: &mut UlidGenerator,
    node: &str,
    payload_len: usize,
    droppability: &str,
) -> EventEnvelope {
    let event_id = generator.generate(1_000).to_string();
    EventEnvelope::new(
        event_id.clone(),
        format!("idem:{event_id}"),
        "mcdr.general_info@v1",
        EventSource::node(node, None, "node"),
        1_700_000_000,
        "INFO",
        droppability,
        Cbor::text("x".repeat(payload_len)),
    )
    .unwrap()
}

fn temp_path(name: &str) -> PathBuf {
    let dir = PathBuf::from("target/test-tmp");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}-{}.cbor", std::process::id()))
}

#[test]
fn outbox_push_pump_ack_and_expiry() {
    assert_eq!(DEFAULT_RETRY_WINDOW_MS, 10 * 60 * 1000);
    assert_eq!(DEFAULT_MAX_BYTES, 64 * 1024 * 1024);

    let mut generator = UlidGenerator::with_seed(11);
    let mut outbox = Outbox::new(OutboxConfig::default());
    let mut dropped = Vec::new();
    let e1 = make_envelope(&mut generator, "node-1", 4, "P0");
    let e2 = make_envelope(&mut generator, "node-1", 4, "P1");
    let e3 = make_envelope(&mut generator, "node-1", 4, "P2");
    outbox.push(e1.clone(), 0, &mut dropped).unwrap();
    outbox.push(e2.clone(), 10, &mut dropped).unwrap();
    outbox.push(e3.clone(), 20, &mut dropped).unwrap();
    assert_eq!(outbox.len(), 3);
    assert_eq!(outbox.dropped_count(), 0);
    assert!(dropped.is_empty());

    // 选出前 2 条并记录尝试次数。
    let result = outbox.pump(100, 2).unwrap();
    assert_eq!(result.due.len(), 2);
    assert_eq!(result.due[0].event_id, e1.event_id);
    assert_eq!(result.due[1].event_id, e2.event_id);
    assert!(result.expired.is_empty());
    assert!(result.dropped.is_empty());
    assert_eq!(outbox.entries()[0].attempts, 1);
    assert_eq!(outbox.entries()[0].last_attempt_ms, Some(100));
    assert_eq!(outbox.entries()[2].attempts, 0);

    // 确认后移除。
    assert!(outbox.ack(&e1.event_id));
    assert!(!outbox.ack(&e1.event_id));
    assert_eq!(outbox.len(), 2);

    // 未确认的下次继续被选出。
    let result = outbox.pump(200, 10).unwrap();
    assert_eq!(result.due.len(), 2);
    assert_eq!(result.due[0].event_id, e2.event_id);
    assert_eq!(outbox.entries()[0].attempts, 2);

    // 重试窗口：超窗后不再重发，由 expired 返回。
    let mut short = Outbox::new(OutboxConfig {
        retry_window_ms: 500,
        ..OutboxConfig::default()
    });
    let e = make_envelope(&mut generator, "node-1", 4, "P1");
    short.push(e.clone(), 0, &mut dropped).unwrap();
    let result = short.pump(499, 10).unwrap();
    assert_eq!(result.due.len(), 1);
    assert!(result.expired.is_empty());
    let result = short.pump(500, 10).unwrap();
    assert!(result.due.is_empty());
    assert_eq!(result.expired, vec![e.event_id.clone()]);
    assert!(short.is_empty());
    let result = short.pump(600, 10).unwrap();
    assert!(result.expired.is_empty());
}

#[test]
fn outbox_duplicate_push_is_rejected() {
    let mut generator = UlidGenerator::with_seed(12);
    let mut outbox = Outbox::new(OutboxConfig::default());
    let mut dropped = Vec::new();
    let e = make_envelope(&mut generator, "node-1", 4, "P0");
    outbox.push(e.clone(), 0, &mut dropped).unwrap();
    assert!(matches!(
        outbox.push(e.clone(), 1, &mut dropped),
        Err(OutboxError::Duplicate(id)) if id == e.event_id
    ));
    assert_eq!(outbox.len(), 1);
}

#[test]
fn outbox_overflow_drops_p2_then_p1_but_never_p0() {
    let mut generator = UlidGenerator::with_seed(13);
    let p2 = make_envelope(&mut generator, "node-1", 200, "P2");
    let p1 = make_envelope(&mut generator, "node-1", 20, "P1");
    let p0a = make_envelope(&mut generator, "node-1", 1, "P0");
    let p0b = make_envelope(&mut generator, "node-1", 1, "P0");
    let p0c = make_envelope(&mut generator, "node-1", 1, "P0");
    let size_p2 = p2.encode().unwrap().len();
    let size_p1 = p1.encode().unwrap().len();
    let size_p0 = p0a.encode().unwrap().len();
    assert!(size_p0 <= size_p2);
    assert!(size_p1 < size_p2);

    // 容量恰好容纳 P2 + P1。
    let mut outbox = Outbox::new(OutboxConfig {
        max_bytes: size_p2 + size_p1,
        ..OutboxConfig::default()
    });
    let mut dropped = Vec::new();
    outbox.push(p2.clone(), 0, &mut dropped).unwrap();
    outbox.push(p1.clone(), 1, &mut dropped).unwrap();
    assert_eq!(outbox.len(), 2);

    // 放入 P0a：先丢最旧的 P2（§5.4），P1 与 P0a 保留。
    outbox.push(p0a.clone(), 2, &mut dropped).unwrap();
    assert_eq!(dropped, vec![p2.event_id.clone()]);
    assert_eq!(outbox.dropped_count(), 1);
    assert_eq!(outbox.len(), 2);
    assert!(outbox
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == p1.event_id));
    assert!(outbox
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == p0a.event_id));

    // 再放入 P0b：无 P2，丢最旧的 P1；P0 保留。
    outbox.push(p0b.clone(), 3, &mut dropped).unwrap();
    assert_eq!(dropped, vec![p2.event_id.clone(), p1.event_id.clone()]);
    assert_eq!(outbox.dropped_count(), 2);
    assert_eq!(outbox.len(), 2);
    assert!(outbox
        .entries()
        .iter()
        .all(|e| e.envelope.droppability == "P0"));

    // 只剩 P0：继续放入 P0 直到容量耗尽；此时拒绝新事件，既有 P0 不被丢弃。
    let mut pushed = 0usize;
    let mut hit_full = false;
    for _ in 0..16 {
        let extra = make_envelope(&mut generator, "node-1", 1, "P0");
        match outbox.push(extra, 4, &mut dropped) {
            Ok(()) => pushed += 1,
            Err(OutboxError::Full(_)) => {
                hit_full = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(hit_full, "outbox should reject once only P0 events remain");
    assert_eq!(outbox.len(), 2 + pushed);
    assert_eq!(outbox.dropped_count(), 2);
    assert!(outbox
        .entries()
        .iter()
        .all(|e| e.envelope.droppability == "P0"));
    assert!(!outbox
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == p0c.event_id));
}

#[test]
fn outbox_overflow_policies_and_oversize_event() {
    let mut generator = UlidGenerator::with_seed(14);
    let p1 = make_envelope(&mut generator, "node-1", 20, "P1");
    let p0 = make_envelope(&mut generator, "node-1", 1, "P0");
    let p2 = make_envelope(&mut generator, "node-1", 200, "P2");
    let size_p1 = p1.encode().unwrap().len();
    let size_p0 = p0.encode().unwrap().len();

    // RejectNew：满了直接拒绝，不丢弃既有事件。
    let mut reject = Outbox::new(OutboxConfig {
        max_bytes: size_p1 + size_p0,
        overflow: OverflowPolicy::RejectNew,
        ..OutboxConfig::default()
    });
    let mut dropped = Vec::new();
    reject.push(p1.clone(), 0, &mut dropped).unwrap();
    reject.push(p0.clone(), 1, &mut dropped).unwrap();
    let err = reject
        .push(
            make_envelope(&mut generator, "node-1", 1, "P0"),
            2,
            &mut dropped,
        )
        .unwrap_err();
    assert!(matches!(err, OutboxError::Full(_)));
    assert!(dropped.is_empty());
    assert_eq!(reject.len(), 2);
    assert_eq!(reject.dropped_count(), 0);

    // 单条事件超过总容量 → 拒绝（即使策略为丢弃）。
    let mut tiny = Outbox::new(OutboxConfig {
        max_bytes: 10,
        ..OutboxConfig::default()
    });
    assert!(matches!(
        tiny.push(p2, 0, &mut dropped),
        Err(OutboxError::Full(_))
    ));
    assert!(tiny.is_empty());
}

#[test]
fn outbox_save_load_round_trip() {
    let path = temp_path("outbox");
    let _ = std::fs::remove_file(&path);

    // 不存在的文件 → 空队列。
    let empty = Outbox::load(&path, OutboxConfig::default()).unwrap();
    assert!(empty.is_empty());

    let mut generator = UlidGenerator::with_seed(15);
    let config = OutboxConfig::default();
    let mut outbox = Outbox::new(config.clone());
    let mut dropped = Vec::new();
    let e1 = make_envelope(&mut generator, "node-1", 8, "P0");
    let e2 = make_envelope(&mut generator, "node-1", 8, "P2");
    outbox.push(e1.clone(), 1_000, &mut dropped).unwrap();
    outbox.push(e2.clone(), 2_000, &mut dropped).unwrap();
    outbox.pump(3_000, 1).unwrap();
    outbox.save(&path).unwrap();

    let mut loaded = Outbox::load(&path, config.clone()).unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded.bytes(), outbox.bytes());
    assert_eq!(loaded.entries(), outbox.entries());
    assert_eq!(loaded.entries()[0].attempts, 1);
    assert_eq!(loaded.entries()[0].last_attempt_ms, Some(3_000));
    assert_eq!(loaded.entries()[1].attempts, 0);

    // 加载后可继续确认、入队与持久化（未确认事件跨重启续传）。
    assert!(loaded.ack(&e1.event_id));
    let e3 = make_envelope(&mut generator, "node-1", 8, "P1");
    loaded.push(e3.clone(), 4_000, &mut dropped).unwrap();
    loaded.save(&path).unwrap();
    let reloaded = Outbox::load(&path, config).unwrap();
    assert_eq!(reloaded.len(), 2);
    assert!(reloaded
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == e2.event_id));
    assert!(reloaded
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == e3.event_id));
    assert!(!reloaded
        .entries()
        .iter()
        .any(|e| e.envelope.event_id == e1.event_id));

    // 损坏文件 → 明确报错。
    std::fs::write(&path, b"not cbor").unwrap();
    assert!(matches!(
        Outbox::load(&path, OutboxConfig::default()),
        Err(OutboxError::Cbor(_)) | Err(OutboxError::Invalid(_))
    ));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn inbox_dedupes_within_sliding_window() {
    let mut generator = UlidGenerator::with_seed(16);
    let envelope = make_envelope(&mut generator, "node-1", 8, "P1");
    let window = 600_000;
    let mut inbox = Inbox::new(window);
    assert_eq!(inbox.window_ms(), window);

    assert!(inbox.accept(&envelope, 0).unwrap());
    assert!(!inbox.accept(&envelope, 1).unwrap());
    assert!(!inbox.accept(&envelope, window - 1).unwrap());
    // 窗口边界：now - first_seen >= window → 视为过期，可再次接收并重置起点。
    assert!(inbox.accept(&envelope, window).unwrap());
    assert!(!inbox.accept(&envelope, window + 1).unwrap());

    // 不同节点相同 event_id 不受影响。
    let mut other_node = envelope.clone();
    other_node.source.node_id = Some("node-2".to_owned());
    assert!(inbox.accept(&other_node, window + 1).unwrap());

    // 缺少 node_id → 去重键无效。
    let mut no_node = envelope.clone();
    no_node.source = EventSource {
        host_id: None,
        node_id: None,
        component: Some("node".to_owned()),
    };
    assert!(matches!(
        inbox.accept(&no_node, 0),
        Err(OutboxError::Invalid(_))
    ));

    // purge 清理过期项。
    let mut inbox = Inbox::new(1_000);
    let a = make_envelope(&mut generator, "node-1", 1, "P1");
    let b = make_envelope(&mut generator, "node-2", 1, "P1");
    assert!(inbox.accept(&a, 0).unwrap());
    assert!(inbox.accept(&b, 100).unwrap());
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox.purge(1_000), 1);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox.purge(1_100), 1);
    assert!(inbox.is_empty());
    assert_eq!(inbox.purge(2_000), 0);
}

#[test]
fn inbox_accept_bounds_unique_history_without_explicit_purge() {
    let mut generator = UlidGenerator::with_seed(17);
    let window = 100u64;
    let mut inbox = Inbox::new(window);
    // 每个时间点都是不同 event_id（自然生成）且时间持续前进 10 个窗口。
    // 未显式调用 purge 时也必须在每个窗口清理过期条目；两次清理之间最多新增一个窗口的条目，
    // 因而表大小受“每窗口事件数 × 2”约束，不能随运行时间无限增长。
    for tick in 0..(window * 10) {
        let envelope = make_envelope(&mut generator, "node-1", tick as usize, "P1");
        assert!(inbox.accept(&envelope, tick).unwrap());
        assert!(
            inbox.len() <= (window * 2) as usize,
            "tick={tick} len={}",
            inbox.len()
        );
    }
    assert!(inbox.len() <= (window * 2) as usize, "len={}", inbox.len());
    // 窗口内相同事件仍拒绝，窗口之后同一 key 允许再次接收。
    let envelope = make_envelope(&mut generator, "node-1", 1, "P1");
    let mut bounded = Inbox::new(window);
    assert!(bounded.accept(&envelope, 1_000).unwrap());
    assert!(!bounded.accept(&envelope, 1_000 + window - 1).unwrap());
    assert!(bounded.accept(&envelope, 1_000 + window).unwrap());
    assert_eq!(bounded.len(), 1);
}
