//! TCP 帧传输（§5.2 帧边界由 [`FrameDecoder`] 处理）。
//!
//! 非阻塞读 + 轮询写：`poll_frames` 在给定超时内返回已解码帧（可处理任意拆包/粘包），
//! 对端有序关闭（EOF）在已读帧交付后以 [`TransportError::Disconnected`] 表示。
//! 不负责握手/心跳/重连；这些由上层客户端状态机驱动。

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::frame::{Frame, FrameDecoder, FrameError};

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Frame(FrameError),
    Disconnected,
    InvalidAddress(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Io(e) => write!(f, "transport io error: {e}"),
            TransportError::Frame(e) => write!(f, "transport frame error: {e}"),
            TransportError::Disconnected => write!(f, "peer closed the connection"),
            TransportError::InvalidAddress(addr) => write!(f, "invalid address: {addr}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(value: io::Error) -> Self {
        TransportError::Io(value)
    }
}

impl From<FrameError> for TransportError {
    fn from(value: FrameError) -> Self {
        TransportError::Frame(value)
    }
}

impl fmt::Debug for TcpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpTransport")
            .field("peer", &self.peer)
            .field("eof", &self.eof)
            .finish()
    }
}

/// 非阻塞 TCP 帧连接。
pub struct TcpTransport {
    stream: TcpStream,
    decoder: FrameDecoder,
    peer: SocketAddr,
    eof: bool,
}

impl TcpTransport {
    /// 建立连接：解析地址、按超时连接、开启非阻塞与 `TCP_NODELAY`。
    pub fn connect(
        addr: &str,
        connect_timeout: Duration,
        read_timeout: Option<Duration>,
    ) -> Result<Self, TransportError> {
        let target = addr
            .to_socket_addrs()
            .map_err(|_| TransportError::InvalidAddress(addr.to_owned()))?
            .next()
            .ok_or_else(|| TransportError::InvalidAddress(addr.to_owned()))?;
        Self::connect_addr(target, connect_timeout, read_timeout)
    }

    pub fn connect_addr(
        target: SocketAddr,
        connect_timeout: Duration,
        read_timeout: Option<Duration>,
    ) -> Result<Self, TransportError> {
        let stream = TcpStream::connect_timeout(&target, connect_timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(read_timeout)?;
        stream.set_nonblocking(true)?;
        let peer = stream.peer_addr()?;
        Ok(Self {
            stream,
            decoder: FrameDecoder::new(),
            peer,
            eof: false,
        })
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer
    }

    /// 发送一帧；非阻塞写遇 `WouldBlock` 时短暂重试（最多约 1 秒）。
    pub fn send(&mut self, frame: &Frame) -> Result<(), TransportError> {
        let bytes = frame.encode()?;
        let mut written = 0usize;
        let mut spins = 0usize;
        while written < bytes.len() {
            match self.stream.write(&bytes[written..]) {
                Ok(0) => return Err(TransportError::Disconnected),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    spins += 1;
                    if spins > 1_000 {
                        return Err(TransportError::Io(e));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        Ok(())
    }

    /// 读取当前可读数据并解码已完整帧；无数据时返回空列表。
    ///
    /// 对端关闭（EOF）时：若本轮已解出完整帧先交付这些帧，下一次调用返回
    /// [`TransportError::Disconnected`]；不完整的尾帧同样按断连处理（丢弃）。
    pub fn try_read(&mut self) -> Result<Vec<Frame>, TransportError> {
        if self.eof {
            return Err(TransportError::Disconnected);
        }
        let mut buf = [0u8; 8192];
        let mut frames = Vec::new();
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    frames.extend(self.decoder.push(&buf[..n])?);
                    if n < buf.len() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        if !frames.is_empty() {
            Ok(frames)
        } else if self.eof {
            Err(TransportError::Disconnected)
        } else {
            Ok(frames)
        }
    }

    /// 在 `timeout` 内等待并返回已解码帧；超时返回空列表。遇到断连/错误立即返回。
    pub fn poll_frames(&mut self, timeout: Duration) -> Result<Vec<Frame>, TransportError> {
        let deadline = Instant::now() + timeout;
        loop {
            let frames = self.try_read()?;
            if !frames.is_empty() {
                return Ok(frames);
            }
            if Instant::now() >= deadline {
                return Ok(Vec::new());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    /// 关闭写方向（尽力而为）。
    pub fn shutdown(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}
