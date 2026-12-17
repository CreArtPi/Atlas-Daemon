use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use atlas_link::frame::{types, Frame, FrameDecoder};
use atlas_link::transport::{TcpTransport, TransportError};

fn start_server<F>(handler: F) -> (String, thread::JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_nodelay(true).unwrap();
        handler(stream);
    });
    (addr, handle)
}

fn read_at_least_one(stream: &mut TcpStream) -> Vec<Frame> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let mut frames = Vec::new();
    while frames.is_empty() {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        frames.extend(decoder.push(&buf[..n]).unwrap());
    }
    frames
}

fn collect(client: &mut TcpTransport, expected: usize, timeout: Duration) -> Vec<Frame> {
    let deadline = Instant::now() + timeout;
    let mut frames = Vec::new();
    while frames.len() < expected && Instant::now() < deadline {
        frames.extend(client.poll_frames(Duration::from_millis(50)).unwrap());
    }
    frames
}

#[test]
fn tcp_round_trip_handles_fragmentation_and_coalescing() {
    let (addr, server) = start_server(|mut stream| {
        let got = read_at_least_one(&mut stream);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, types::EVENT);
        assert_eq!(got[0].payload, b"hello");

        let reply1 = Frame::new(types::EVENT, b"world".to_vec()).unwrap();
        let reply2 = Frame::new(types::HEARTBEAT, Vec::new()).unwrap();
        let bytes1 = reply1.encode().unwrap();
        // 拆包：先发前 3 字节，再补完剩余字节。
        stream.write_all(&bytes1[..3]).unwrap();
        stream.flush().unwrap();
        thread::sleep(Duration::from_millis(20));
        stream.write_all(&bytes1[3..]).unwrap();
        // 粘包：紧接着发第二帧。
        stream.write_all(&reply2.encode().unwrap()).unwrap();
        stream.flush().unwrap();
    });

    let mut client = TcpTransport::connect(&addr, Duration::from_secs(5), None).unwrap();
    assert_eq!(client.peer_addr().to_string(), addr);
    client
        .send(&Frame::new(types::EVENT, b"hello".to_vec()).unwrap())
        .unwrap();

    let got = collect(&mut client, 2, Duration::from_secs(5));
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].kind, types::EVENT);
    assert_eq!(got[0].payload, b"world");
    assert_eq!(got[1].kind, types::HEARTBEAT);
    assert!(got[1].payload.is_empty());

    // 对端关闭：先交付已读帧（上面已交付），后续轮询报告断连。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut disconnected = false;
    while Instant::now() < deadline {
        match client.poll_frames(Duration::from_millis(100)) {
            Err(TransportError::Disconnected) => {
                disconnected = true;
                break;
            }
            Ok(_) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(disconnected, "expected disconnect after peer closed");
    assert!(client.is_eof());
    server.join().unwrap();
}

#[test]
fn tcp_large_frame_round_trip() {
    let (addr, server) = start_server(|mut stream| {
        let got = read_at_least_one(&mut stream);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, types::EVENT);
        assert_eq!(got[0].payload.len(), 100_000);
        assert!(got[0].payload.iter().all(|b| *b == 0xAB));
        stream.write_all(&got[0].encode().unwrap()).unwrap();
        stream.flush().unwrap();
    });

    let mut client = TcpTransport::connect(&addr, Duration::from_secs(5), None).unwrap();
    let payload = vec![0xABu8; 100_000];
    client
        .send(&Frame::new(types::EVENT, payload.clone()).unwrap())
        .unwrap();
    let got = collect(&mut client, 1, Duration::from_secs(5));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, payload);
    server.join().unwrap();
}

#[test]
fn poll_frames_returns_empty_on_timeout_then_reports_disconnect() {
    let (addr, server) = start_server(|stream| {
        // 保持连接打开一段时间但不发任何帧。
        thread::sleep(Duration::from_millis(250));
        drop(stream);
    });
    let mut client = TcpTransport::connect(&addr, Duration::from_secs(5), None).unwrap();
    let started = Instant::now();
    let frames = client.poll_frames(Duration::from_millis(60)).unwrap();
    assert!(frames.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(50));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut disconnected = false;
    while Instant::now() < deadline {
        match client.poll_frames(Duration::from_millis(100)) {
            Err(TransportError::Disconnected) => {
                disconnected = true;
                break;
            }
            Ok(_) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(disconnected);
    server.join().unwrap();
}

#[test]
fn invalid_address_and_connection_refused_are_reported() {
    assert!(matches!(
        TcpTransport::connect("not an address", Duration::from_millis(100), None),
        Err(TransportError::InvalidAddress(_)) | Err(TransportError::Io(_))
    ));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = TcpTransport::connect_addr(addr, Duration::from_millis(500), None).unwrap_err();
    assert!(matches!(err, TransportError::Io(_)), "err={err:?}");
    assert!(format!("{}", TransportError::Disconnected).contains("closed"));
}
