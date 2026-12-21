use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atlas_link::cbor::Cbor;
use atlas_link::client::{EventAck, LinkClient, LinkConfig, ReconnectConfig};
use atlas_link::envelope::{EventEnvelope, EventSource};
use atlas_link::frame::{types, Frame, FrameDecoder};
use atlas_link::gate::{DecisionSource, GateConfig, GateDecision, GateRequest, GateVote};
use atlas_link::handshake::{HandshakeMessage, Identity, ProtocolVersion, SignatureVerifier};
use atlas_link::heartbeat::{HeartbeatConfig, LinkStatus};
use atlas_link::outbox::OutboxConfig;
use atlas_link::session::{ModuleConfig, ModuleHandshake};

const NODE_ID: &str = "node-1";
const KEY: &str = "key-node-1";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn now_secs() -> i64 {
    (now_ms() / 1000) as i64
}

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

fn module_config() -> ModuleConfig {
    ModuleConfig {
        supported_versions: vec![ProtocolVersion::new(1, 0)],
        supported_capabilities: vec!["console.command@1".to_owned(), "event.report@1".to_owned()],
        known_hosts: vec!["host-a".to_owned()],
        session_ttl_secs: 86_400,
        ts_window_secs: 300,
    }
}

#[derive(Debug)]
struct MockState {
    events: Vec<EventEnvelope>,
    heartbeats: usize,
    registers: usize,
    hellos: usize,
    resumes: usize,
    sessions_issued: usize,
    resume_failures: usize,
    gate_requests: usize,
    allow_gates: bool,
    ignore_gates: bool,
    silent: bool,
    reset_on_next_connection: bool,
    close_now: bool,
    close_before_ack_after_events: Option<usize>,
    events_on_conn: usize,
    push_module_event: bool,
    module_events_sent: usize,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            heartbeats: 0,
            registers: 0,
            hellos: 0,
            resumes: 0,
            sessions_issued: 0,
            resume_failures: 0,
            gate_requests: 0,
            allow_gates: true,
            ignore_gates: false,
            silent: false,
            reset_on_next_connection: false,
            close_now: false,
            close_before_ack_after_events: None,
            events_on_conn: 0,
            push_module_event: true,
            module_events_sent: 0,
        }
    }
}

struct MockHandle {
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
}

fn spawn_mock(config: ModuleConfig) -> (String, MockHandle, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(true).unwrap();
    let state = Arc::new(Mutex::new(MockState::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let state_for_thread = Arc::clone(&state);
    let stop_for_thread = Arc::clone(&stop);
    let join = thread::spawn(move || {
        let mut module = ModuleHandshake::new(config.clone());
        while !stop_for_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let reset = {
                        let mut s = state_for_thread.lock().unwrap();
                        let reset = s.reset_on_next_connection;
                        s.reset_on_next_connection = false;
                        s.events_on_conn = 0;
                        reset
                    };
                    if reset {
                        module = ModuleHandshake::new(config.clone());
                    }
                    stream.set_nonblocking(false).unwrap();
                    stream.set_nodelay(true).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_millis(20)))
                        .unwrap();
                    handle_connection(stream, &mut module, &state_for_thread, &stop_for_thread);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    (addr, MockHandle { state, stop }, join)
}

fn send_frame(stream: &mut TcpStream, frame: &Frame) {
    stream.write_all(&frame.encode().unwrap()).unwrap();
    stream.flush().unwrap();
}

fn handle_connection(
    mut stream: TcpStream,
    module: &mut ModuleHandshake,
    state: &Arc<Mutex<MockState>>,
    stop: &Arc<AtomicBool>,
) {
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 8192];
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if state.lock().unwrap().close_now {
            state.lock().unwrap().close_now = false;
            return;
        }
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let frames = match decoder.push(&buf[..n]) {
                    Ok(frames) => frames,
                    Err(_) => return,
                };
                for frame in frames {
                    if state.lock().unwrap().close_now {
                        state.lock().unwrap().close_now = false;
                        return;
                    }
                    if state.lock().unwrap().silent {
                        continue;
                    }
                    if process_frame(&mut stream, frame, module, state) {
                        return;
                    }
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue
            }
            Err(_) => return,
        }
    }
}

/// 处理一帧；返回 `true` 表示随后关闭连接（不发送 ACK）。
fn process_frame(
    stream: &mut TcpStream,
    frame: Frame,
    module: &mut ModuleHandshake,
    state: &Arc<Mutex<MockState>>,
) -> bool {
    match frame.kind {
        types::REGISTER => {
            let Ok(HandshakeMessage::Register(register)) = HandshakeMessage::from_frame(&frame)
            else {
                return false;
            };
            if let Ok(replies) = module.handle_frame(frame, &ToyVerifier, now_secs()) {
                for reply in &replies {
                    send_frame(stream, reply);
                }
            }
            module.approve(&register.node_id);
            state.lock().unwrap().registers += 1;
            false
        }
        kind @ (types::HELLO | types::SIGNED | types::SESSION_RESUME) => {
            {
                let mut s = state.lock().unwrap();
                match kind {
                    types::HELLO => s.hellos += 1,
                    types::SESSION_RESUME => s.resumes += 1,
                    _ => {}
                }
            }
            let Ok(replies) = module.handle_frame(frame, &ToyVerifier, now_secs()) else {
                return true;
            };
            let mut ok = false;
            let mut error = false;
            for reply in &replies {
                if reply.kind == types::SESSION_OK {
                    ok = true;
                }
                if reply.kind == types::ERROR {
                    error = true;
                }
            }
            {
                let mut s = state.lock().unwrap();
                if ok {
                    s.sessions_issued += 1;
                }
                if error && kind == types::SESSION_RESUME {
                    s.resume_failures += 1;
                }
            }
            for reply in &replies {
                send_frame(stream, reply);
            }
            if ok {
                let push = {
                    let mut s = state.lock().unwrap();
                    let push = s.push_module_event && s.module_events_sent == 0;
                    if push {
                        s.module_events_sent += 1;
                    }
                    push
                };
                if push {
                    // 同一条模块事件发送两次，验证节点侧去重。
                    let frame = module_event().to_frame().unwrap();
                    send_frame(stream, &frame);
                    send_frame(stream, &frame);
                }
            }
            false
        }
        types::HEARTBEAT => {
            state.lock().unwrap().heartbeats += 1;
            send_frame(stream, &Frame::new(types::HEARTBEAT, Vec::new()).unwrap());
            false
        }
        types::EVENT => {
            let Ok(envelope) = EventEnvelope::from_frame(&frame) else {
                return false;
            };
            let event_id = envelope.event_id.clone();
            {
                let mut s = state.lock().unwrap();
                s.events.push(envelope);
                s.events_on_conn += 1;
                if s.close_before_ack_after_events == Some(s.events_on_conn) {
                    s.close_before_ack_after_events = None;
                    return true;
                }
            }
            let ack = EventAck { event_id }.to_frame().unwrap();
            send_frame(stream, &ack);
            false
        }
        types::GATE_REQUEST => {
            let Ok(request) = GateRequest::from_frame(&frame) else {
                return false;
            };
            let (ignore, allow) = {
                let s = state.lock().unwrap();
                (s.ignore_gates, s.allow_gates)
            };
            state.lock().unwrap().gate_requests += 1;
            if !ignore {
                let decision = GateDecision::aggregate(
                    request.gate_id,
                    vec![GateVote {
                        decider: "mock-module".to_owned(),
                        allow,
                        reason: None,
                    }],
                )
                .unwrap();
                send_frame(stream, &decision.to_frame().unwrap());
            }
            false
        }
        _ => false,
    }
}

fn module_event() -> EventEnvelope {
    EventEnvelope::new(
        "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "module:hello:1",
        "module.hello@v1",
        EventSource {
            host_id: None,
            node_id: None,
            component: Some("module".to_owned()),
        },
        1_700_000_000,
        "INFO",
        "P1",
        Cbor::map([("message", Cbor::text("hi"))]),
    )
    .unwrap()
}

fn local_event(id: &str, message: &str) -> EventEnvelope {
    EventEnvelope::new(
        id,
        format!("idem:{id}"),
        "mcdr.general_info@v1",
        EventSource::node(NODE_ID, Some("host-a".to_owned()), "server"),
        1_700_000_000,
        "INFO",
        "P1",
        Cbor::map([("message", Cbor::text(message.to_owned()))]),
    )
    .unwrap()
}

fn base_config(addr: &str) -> LinkConfig {
    LinkConfig {
        addr: addr.to_owned(),
        node_id: NODE_ID.to_owned(),
        host_id: Some("host-a".to_owned()),
        protocol_version: ProtocolVersion::new(1, 0),
        capabilities: vec![
            "console.command@1".to_owned(),
            "event.report@1".to_owned(),
            "file.read@1".to_owned(),
        ],
        register: true,
        connect_timeout_ms: 1_000,
        handshake_timeout_ms: 400,
        register_retry_ms: 40,
        reconnect: ReconnectConfig {
            base_ms: 20,
            max_ms: 100,
            first_extra_ms: 0,
        },
        heartbeat: HeartbeatConfig {
            interval_ms: 40,
            degraded_after_ms: 200,
            offline_after_ms: 500,
        },
        gate: GateConfig {
            timeout_ms: 300,
            ..GateConfig::default()
        },
        outbox: OutboxConfig::default(),
        inbox_window_ms: 600_000,
        outbox_path: None,
        max_batch: 16,
    }
}

#[test]
fn offline_send_event_persists_immediately_and_reports_overflow_drops() {
    let dir = std::path::PathBuf::from("target/test-tmp");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("offline-outbox-{}.cbor", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let first = local_event("01ARZ3NDEKTSV4RRFFQ69G5FA1", "AAAAA");
    let second = local_event("01ARZ3NDEKTSV4RRFFQ69G5FA2", "BBBBB");
    let entry_size = first.encode().unwrap().len();
    let mut client = new_client("127.0.0.1:1", |config| {
        config.outbox_path = Some(path.clone());
        config.outbox.max_bytes = entry_size;
    });
    // 没有建立连接、没有 step：仅 send_event 就应落盘，且溢出丢弃要在统计中可见。
    client.send_event(first, now_ms()).unwrap();
    client.send_event(second, now_ms()).unwrap();
    assert_eq!(client.stats().events_dropped_overflow, 1);
    assert_eq!(client.outbox().len(), 1);
    assert_eq!(client.outbox().dropped_count(), 1);
    drop(client);

    assert!(path.exists(), "offline enqueue must create the outbox file");
    let mut config = base_config("127.0.0.1:1");
    config.outbox_path = Some(path.clone());
    config.outbox.max_bytes = entry_size;
    let reloaded = LinkClient::new(config, Box::new(ToyIdentity::new(KEY)), now_ms()).unwrap();
    assert_eq!(reloaded.outbox().len(), 1);
    assert_eq!(
        reloaded.outbox().entries()[0].envelope.event_id,
        "01ARZ3NDEKTSV4RRFFQ69G5FA2",
        "latest event must survive an offline process restart"
    );
    let _ = std::fs::remove_file(&path);
}

fn new_client(addr: &str, tweak: impl FnOnce(&mut LinkConfig)) -> LinkClient {
    let mut config = base_config(addr);
    tweak(&mut config);
    LinkClient::new(config, Box::new(ToyIdentity::new(KEY)), now_ms()).unwrap()
}

fn drive_until(
    client: &mut LinkClient,
    handle: &MockHandle,
    timeout_ms: u64,
    mut cond: impl FnMut(&LinkClient, &MockHandle) -> bool,
) -> bool {
    let deadline = now_ms() + timeout_ms;
    loop {
        client.step(now_ms()).unwrap();
        if cond(client, handle) {
            return true;
        }
        if now_ms() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn finish(handle: MockHandle, server: thread::JoinHandle<()>) {
    handle.stop.store(true, Ordering::SeqCst);
    let _ = server.join();
}

#[test]
fn event_ack_frame_round_trip() {
    let ack = EventAck {
        event_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
    };
    let frame = ack.to_frame().unwrap();
    assert_eq!(frame.kind, types::ACK);
    assert_eq!(EventAck::from_frame(&frame).unwrap(), ack);
    assert!(EventAck::from_frame(&Frame::new(types::EVENT, Vec::new()).unwrap()).is_err());
    assert!(EventAck {
        event_id: String::new()
    }
    .to_frame()
    .is_err());
}

#[test]
fn connect_register_handshake_heartbeats_and_module_event_dedupe() {
    let (addr, handle, server) = spawn_mock(module_config());
    let mut client = new_client(&addr, |_| {});

    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.is_established() && c.session().is_some()
    }));
    assert_eq!(client.status(), LinkStatus::Alive);
    assert_eq!(client.stats().full_handshakes, 1);
    assert_eq!(client.stats().session_resumes, 0);
    assert_eq!(client.stats().connect_attempts, 1);
    let session = client.session().unwrap();
    assert_eq!(session.session_id, "session-1");
    assert_eq!(session.principal, "atlas:node-1");
    // host_id 在 Register 时已绑定且 Hello 自报一致 → SessionOk 不重复回传。
    assert_eq!(session.host_id, None);
    {
        let s = handle.state.lock().unwrap();
        assert_eq!(s.registers, 1);
        assert_eq!(s.hellos, 1);
        assert_eq!(s.sessions_issued, 1);
        assert_eq!(s.resume_failures, 0);
    }

    // 模块推送的同一条事件发了两次，节点经 Inbox 去重后只交付一次。
    let deadline = now_ms() + 2_000;
    let mut received = Vec::new();
    while now_ms() < deadline && received.is_empty() {
        client.step(now_ms()).unwrap();
        received.extend(client.drain_received());
        thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].event_type, "module.hello@v1");
    assert_eq!(client.stats().events_received, 1);
    assert_eq!(client.stats().events_deduplicated, 1);

    // 心跳：每 40ms 一次，期间持续在线。
    assert!(drive_until(&mut client, &handle, 2_000, |_, h| {
        h.state.lock().unwrap().heartbeats >= 2
    }));
    assert_eq!(client.status(), LinkStatus::Alive);
    assert_eq!(client.stats().reconnect_attempts, 0);
    finish(handle, server);
}

#[test]
fn events_are_queued_acked_and_retried_after_disconnect() {
    let (addr, handle, server) = spawn_mock(module_config());
    let mut client = new_client(&addr, |_| {});
    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.is_established()
    }));

    let e1 = local_event("01ARZ3NDEKTSV4RRFFQ69G5FAV", "one");
    let e2 = local_event("01ARZ3NDEKTSV4RRFFQ69G5FAW", "two");
    client.send_event(e1.clone(), now_ms()).unwrap();
    client.send_event(e2.clone(), now_ms()).unwrap();
    assert_eq!(client.outbox().len(), 2);
    assert!(drive_until(&mut client, &handle, 3_000, |c, h| {
        c.outbox().is_empty() && h.state.lock().unwrap().events.len() >= 2
    }));
    assert_eq!(client.stats().events_sent, 2);
    assert_eq!(client.stats().events_acked, 2);
    {
        let s = handle.state.lock().unwrap();
        assert_eq!(s.events.len(), 2);
        assert_eq!(s.events[0].event_id, e1.event_id);
        assert_eq!(s.events[1].event_id, e2.event_id);
    }

    // 模块收到下一条事件后关闭连接且不 ACK → 事件留在 outbox，重连恢复后重发并确认。
    {
        let mut s = handle.state.lock().unwrap();
        s.close_before_ack_after_events = Some(s.events_on_conn + 1);
    }
    let e3 = local_event("01ARZ3NDEKTSV4RRFFQ69G5FAX", "three");
    client.send_event(e3.clone(), now_ms()).unwrap();
    assert!(drive_until(&mut client, &handle, 6_000, |c, h| {
        let s = h.state.lock().unwrap();
        s.events
            .iter()
            .filter(|e| e.event_id == e3.event_id)
            .count()
            >= 2
            && c.outbox().is_empty()
            && c.is_established()
    }));
    // 断线走会话恢复，不重新完整握手。
    assert_eq!(client.stats().full_handshakes, 1);
    assert!(client.stats().session_resumes >= 1);
    assert!(client.stats().reconnect_attempts >= 1);
    assert!(client.stats().events_sent >= 3);
    assert_eq!(client.stats().events_acked, 3);
    assert!(client.expired_events().is_empty());
    finish(handle, server);
}

#[test]
fn session_resume_failure_falls_back_to_full_handshake_with_reregistration() {
    let (addr, handle, server) = spawn_mock(module_config());
    let mut client = new_client(&addr, |_| {});
    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.is_established()
    }));

    // 模拟模块重启：下一次连接重置 ModuleHandshake（会话与已审批注册均丢失），当前连接断开。
    {
        let mut s = handle.state.lock().unwrap();
        s.reset_on_next_connection = true;
        s.close_now = true;
    }
    assert!(drive_until(&mut client, &handle, 8_000, |c, h| {
        let s = h.state.lock().unwrap();
        c.is_established() && c.stats().full_handshakes == 2 && s.registers >= 2
    }));
    assert_eq!(client.stats().full_handshakes, 2);
    assert_eq!(client.stats().session_resumes, 0);
    assert!(client.is_established());
    assert_eq!(client.session().unwrap().principal, "atlas:node-1");
    {
        let s = handle.state.lock().unwrap();
        assert_eq!(
            s.resume_failures, 1,
            "resume against fresh module must fail"
        );
        assert_eq!(s.registers, 2, "re-register after not_approved");
        assert_eq!(
            s.hellos, 3,
            "initial hello + fallback hello + retry after register"
        );
        assert_eq!(s.sessions_issued, 2);
    }
    finish(handle, server);
}

#[test]
fn gate_uses_module_decisions_timeout_and_local_fallback() {
    let (addr, handle, server) = spawn_mock(module_config());
    let mut client = new_client(&addr, |_| {});
    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.is_established()
    }));

    // 模块允许。
    let gid = client
        .begin_gate(
            "mcdr.server_start_pre",
            Cbor::map([("reason", Cbor::text("test"))]),
            now_ms(),
        )
        .unwrap();
    let mut outcome = None;
    let deadline = now_ms() + 3_000;
    while now_ms() < deadline && outcome.is_none() {
        client.step(now_ms()).unwrap();
        outcome = client.gate_outcome(&gid, now_ms()).unwrap();
        thread::sleep(Duration::from_millis(4));
    }
    let view = outcome.expect("module decision");
    assert!(view.allow);
    assert_eq!(view.source, DecisionSource::Module);
    assert_eq!(view.deciders.len(), 1);
    assert_eq!(view.deciders[0].decider, "mock-module");
    assert_eq!(handle.state.lock().unwrap().gate_requests, 1);
    // gate.decided 通知经 outbox 送达并被 ACK，随后确认落盘。
    assert!(drive_until(&mut client, &handle, 3_000, |c, h| {
        let s = h.state.lock().unwrap();
        s.events.iter().any(|e| e.event_type == "gate.decided@v1") && c.outbox().is_empty()
    }));
    assert!(client.gate_client().decided(&gid).unwrap().confirmed);

    // 模块拒绝。
    handle.state.lock().unwrap().allow_gates = false;
    let gid = client
        .begin_gate(
            "mcdr.server_stop",
            Cbor::map(Vec::<(String, Cbor)>::new()),
            now_ms(),
        )
        .unwrap();
    let mut outcome = None;
    let deadline = now_ms() + 3_000;
    while now_ms() < deadline && outcome.is_none() {
        client.step(now_ms()).unwrap();
        outcome = client.gate_outcome(&gid, now_ms()).unwrap();
        thread::sleep(Duration::from_millis(4));
    }
    let view = outcome.expect("deny decision");
    assert!(!view.allow);
    assert_eq!(view.source, DecisionSource::Module);
    assert_eq!(handle.state.lock().unwrap().gate_requests, 2);

    // 模块不答复 → 超时按默认策略放行。
    handle.state.lock().unwrap().ignore_gates = true;
    let gid = client
        .begin_gate(
            "mcdr.mcdr_stop",
            Cbor::map(Vec::<(String, Cbor)>::new()),
            now_ms(),
        )
        .unwrap();
    let mut outcome = None;
    let deadline = now_ms() + 3_000;
    while now_ms() < deadline && outcome.is_none() {
        client.step(now_ms()).unwrap();
        outcome = client.gate_outcome(&gid, now_ms()).unwrap();
        thread::sleep(Duration::from_millis(4));
    }
    let view = outcome.expect("timeout decision");
    assert!(view.allow);
    assert_eq!(view.source, DecisionSource::TimeoutDefault);
    assert_eq!(view.deciders[0].decider, "local_default_policy");
    assert_eq!(handle.state.lock().unwrap().gate_requests, 3);
    assert!(drive_until(&mut client, &handle, 3_000, |c, h| {
        let s = h.state.lock().unwrap();
        s.events
            .iter()
            .filter(|e| e.event_type == "gate.decided@v1")
            .count()
            >= 3
            && c.outbox().is_empty()
    }));

    // 断线期间发起裁决 → 立即本地降级，gate.decided 在重连后补发并被确认。
    handle.state.lock().unwrap().ignore_gates = false;
    handle.state.lock().unwrap().close_now = true;
    assert!(drive_until(&mut client, &handle, 2_000, |c, _| {
        !c.is_connected()
    }));
    let gid = client
        .begin_gate(
            "mcdr.mcdr_stop",
            Cbor::map(Vec::<(String, Cbor)>::new()),
            now_ms(),
        )
        .unwrap();
    let view = client
        .gate_outcome(&gid, now_ms())
        .unwrap()
        .expect("immediate local fallback");
    assert!(view.allow);
    assert_eq!(view.source, DecisionSource::LocalFallback);
    assert_eq!(view.deciders[0].decider, "local_fallback");
    assert!(
        client.stats().gate_local_decisions >= 2,
        "timeout + local fallback"
    );
    assert!(drive_until(&mut client, &handle, 6_000, |c, h| {
        let s = h.state.lock().unwrap();
        let delivered = s.events.iter().any(|e| {
            e.event_type == "gate.decided@v1"
                && e.payload.get("gate_id").and_then(Cbor::as_text) == Some(gid.as_str())
        });
        delivered && c.outbox().is_empty() && c.is_established()
    }));
    assert!(client.gate_client().decided(&gid).unwrap().confirmed);
    finish(handle, server);
}

#[test]
fn heartbeat_degrades_then_reconnects_after_module_goes_silent() {
    let (addr, handle, server) = spawn_mock(module_config());
    let mut client = new_client(&addr, |config| {
        config.heartbeat = HeartbeatConfig {
            interval_ms: 30,
            degraded_after_ms: 120,
            offline_after_ms: 300,
        };
        config.handshake_timeout_ms = 150;
        config.reconnect = ReconnectConfig {
            base_ms: 20,
            max_ms: 80,
            first_extra_ms: 0,
        };
        config.register_retry_ms = 30;
    });
    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.is_established()
    }));
    assert_eq!(client.status(), LinkStatus::Alive);

    // 模块静默：不再回复心跳与握手帧。
    handle.state.lock().unwrap().silent = true;
    assert!(drive_until(&mut client, &handle, 2_000, |c, _| {
        c.status() == LinkStatus::Degraded
    }));
    assert!(drive_until(&mut client, &handle, 2_000, |c, _| {
        c.status() == LinkStatus::Offline
    }));
    // 离线后断开并由心跳/握手超时驱动重连；模块仍静默，重连不会完成握手。
    assert!(drive_until(&mut client, &handle, 5_000, |c, _| {
        c.stats().connect_attempts >= 2 && !c.is_established()
    }));

    // 模块恢复响应：下一次重连用会话恢复成功（不重新完整握手）。
    handle.state.lock().unwrap().silent = false;
    assert!(drive_until(&mut client, &handle, 8_000, |c, _| {
        c.is_established() && c.status() == LinkStatus::Alive
    }));
    assert!(client.stats().session_resumes >= 1);
    assert_eq!(client.stats().full_handshakes, 1);
    assert!(client.session().is_some());
    finish(handle, server);
}
