//! 握手与会话恢复状态机（节点侧 + 模块侧模拟）。
//!
//! 时钟：`now` / `ts` 均为 Unix 秒（UTC）；`ts` 允许窗口默认 ±300 秒，会话有效期默认 24 小时。
//! `HelloReject` 用于主版本不兼容（不以错误帧表达，A-4）；其余拒绝以错误帧
//! `NP.auth.*` / `NP.node.*` 表达。

use std::collections::{HashMap, HashSet};

use crate::error::{ErrorCode, ProtocolError};
use crate::frame::{types, Frame};
use crate::handshake::{
    negotiate_capabilities, negotiate_version, session_resume_message, signed_message, Challenge,
    HandshakeError, HandshakeMessage, Hello, HelloReject, Identity, ProtocolVersion, Register,
    SessionOk, SessionResume, SignatureVerifier, Signed, SUPPORTED_VERSIONS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeState {
    Idle,
    AwaitingChallenge,
    AwaitingSession,
    Established,
}

/// 节点侧握手结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Established {
    pub session_id: String,
    pub expires_at: i64,
    pub principal: String,
    pub host_id: Option<String>,
}

/// 节点侧握手状态机（sans-IO：调用方负责把帧发出去并送入模块回帧）。
pub struct NodeHandshake {
    node_id: String,
    host_id: Option<String>,
    protocol_version: ProtocolVersion,
    capabilities: Vec<String>,
    state: NodeState,
    result: Option<Established>,
}

impl NodeHandshake {
    pub fn new(
        node_id: impl Into<String>,
        host_id: Option<String>,
        protocol_version: ProtocolVersion,
        capabilities: Vec<String>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            host_id,
            protocol_version,
            capabilities,
            state: NodeState::Idle,
            result: None,
        }
    }

    pub fn state(&self) -> NodeState {
        self.state
    }

    pub fn established(&self) -> Option<&Established> {
        self.result.as_ref()
    }

    /// 回到 Idle（例如会话恢复失败后改为完整握手）。
    pub fn reset(&mut self) {
        self.state = NodeState::Idle;
        self.result = None;
    }

    /// 构造 Register 帧（仅首次接入；不改变状态）。
    pub fn register_frame(&self, identity: &dyn Identity) -> Result<Frame, HandshakeError> {
        if self.state != NodeState::Idle {
            return Err(HandshakeError::InvalidState("register_frame requires Idle"));
        }
        HandshakeMessage::Register(Register {
            node_id: self.node_id.clone(),
            host_id: self.host_id.clone(),
            public_key: identity.public_key(),
        })
        .to_frame()
    }

    /// 发送 Hello，进入 AwaitingChallenge。
    pub fn hello_frame(&mut self) -> Result<Frame, HandshakeError> {
        if self.state != NodeState::Idle {
            return Err(HandshakeError::InvalidState("hello_frame requires Idle"));
        }
        let frame = HandshakeMessage::Hello(Hello {
            node_id: self.node_id.clone(),
            host_id: self.host_id.clone(),
            protocol_version: self.protocol_version,
            capabilities: self.capabilities.clone(),
        })
        .to_frame()?;
        self.state = NodeState::AwaitingChallenge;
        Ok(frame)
    }

    /// 发送会话恢复请求，进入 AwaitingSession（失败时调用方可 `reset()` 后走完整握手）。
    pub fn resume_frame(
        &mut self,
        identity: &dyn Identity,
        session_id: &str,
        nonce: &[u8],
        now: i64,
    ) -> Result<Frame, HandshakeError> {
        if self.state != NodeState::Idle {
            return Err(HandshakeError::InvalidState("resume_frame requires Idle"));
        }
        let signature = identity.sign(&session_resume_message(session_id, nonce, now));
        let frame = HandshakeMessage::SessionResume(SessionResume {
            node_id: self.node_id.clone(),
            session_id: session_id.to_owned(),
            nonce: nonce.to_vec(),
            ts: now,
            signature,
        })
        .to_frame()?;
        self.state = NodeState::AwaitingSession;
        Ok(frame)
    }

    /// 处理模块回帧：AwaitingChallenge 时对 Challenge 回 Signed；AwaitingSession 时收 SessionOk 完成。
    pub fn on_frame(
        &mut self,
        frame: Frame,
        identity: &dyn Identity,
        now: i64,
    ) -> Result<Option<Frame>, HandshakeError> {
        if types::is_error(frame.kind) {
            let error = ProtocolError::from_frame(&frame)
                .map_err(|e| HandshakeError::Malformed(format!("invalid error frame: {e}")))?;
            return Err(HandshakeError::Protocol(error));
        }
        let message = HandshakeMessage::from_frame(&frame)?;
        match self.state {
            NodeState::AwaitingChallenge => match message {
                HandshakeMessage::Challenge(challenge) => {
                    let signature =
                        identity.sign(&signed_message(&self.node_id, &challenge.nonce, now));
                    let signed = HandshakeMessage::Signed(Signed {
                        node_id: self.node_id.clone(),
                        nonce: challenge.nonce,
                        ts: now,
                        signature,
                    });
                    self.state = NodeState::AwaitingSession;
                    Ok(Some(signed.to_frame()?))
                }
                HandshakeMessage::HelloReject(reject) => Err(HandshakeError::VersionRejected {
                    supported: reject.supported,
                }),
                HandshakeMessage::RetryLater(retry) => Err(HandshakeError::RetryLater {
                    retry_after_ms: retry.retry_after_ms,
                }),
                other => Err(HandshakeError::UnexpectedFrame {
                    expected: "challenge",
                    kind: other.kind(),
                }),
            },
            NodeState::AwaitingSession => match message {
                HandshakeMessage::SessionOk(ok) => {
                    self.result = Some(Established {
                        session_id: ok.session_id,
                        expires_at: ok.expires_at,
                        principal: ok.principal,
                        host_id: ok.host_id,
                    });
                    self.state = NodeState::Established;
                    Ok(None)
                }
                HandshakeMessage::RetryLater(retry) => Err(HandshakeError::RetryLater {
                    retry_after_ms: retry.retry_after_ms,
                }),
                other => Err(HandshakeError::UnexpectedFrame {
                    expected: "session_ok",
                    kind: other.kind(),
                }),
            },
            _ => Err(HandshakeError::InvalidState(
                "on_frame called while Idle or Established",
            )),
        }
    }
}

/// 模块侧配置。
#[derive(Debug, Clone)]
pub struct ModuleConfig {
    pub supported_versions: Vec<ProtocolVersion>,
    pub supported_capabilities: Vec<String>,
    pub known_hosts: Vec<String>,
    pub session_ttl_secs: i64,
    pub ts_window_secs: i64,
}

impl Default for ModuleConfig {
    fn default() -> Self {
        Self {
            supported_versions: SUPPORTED_VERSIONS.to_vec(),
            supported_capabilities: Vec::new(),
            known_hosts: Vec::new(),
            session_ttl_secs: 24 * 60 * 60,
            ts_window_secs: 300,
        }
    }
}

#[derive(Debug, Clone)]
struct ChallengeEntry {
    nonce: Vec<u8>,
    carry_host: Option<String>,
    protocol_version: ProtocolVersion,
    capabilities: Vec<String>,
}

/// 已签发会话（供模块侧查询）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub node_id: String,
    pub expires_at: i64,
    pub principal: String,
    pub host_id: Option<String>,
    pub protocol_version: ProtocolVersion,
    pub capabilities: Vec<String>,
}

/// 模块侧握手状态机（测试/本地模拟用；真实模块实现应替换 nonce 与会话 ID 生成器）。
pub struct ModuleHandshake {
    config: ModuleConfig,
    pending: HashMap<String, Vec<u8>>,
    approved: HashMap<String, Vec<u8>>,
    bindings: HashMap<String, String>,
    challenges: HashMap<String, ChallengeEntry>,
    sessions: HashMap<String, SessionInfo>,
    used_resume_nonces: HashSet<(String, Vec<u8>)>,
    session_counter: u64,
    nonce_counter: u64,
}

impl ModuleHandshake {
    pub fn new(config: ModuleConfig) -> Self {
        Self {
            config,
            pending: HashMap::new(),
            approved: HashMap::new(),
            bindings: HashMap::new(),
            challenges: HashMap::new(),
            sessions: HashMap::new(),
            used_resume_nonces: HashSet::new(),
            session_counter: 0,
            nonce_counter: 0,
        }
    }

    /// 管理员审批：把待审批节点移入已审批（绑定注册时提交的公钥）。
    pub fn approve(&mut self, node_id: &str) -> bool {
        match self.pending.remove(node_id) {
            Some(key) => {
                self.approved.insert(node_id.to_owned(), key);
                true
            }
            None => false,
        }
    }

    pub fn pending_nodes(&self) -> Vec<&str> {
        self.pending.keys().map(String::as_str).collect()
    }

    pub fn session(&self, session_id: &str) -> Option<&SessionInfo> {
        self.sessions.get(session_id)
    }

    pub fn binding(&self, node_id: &str) -> Option<&str> {
        self.bindings.get(node_id).map(String::as_str)
    }

    /// 管理员在主机后补登记后把节点归入主机（A-1 缺省路径）。
    pub fn bind_host(&mut self, node_id: &str, host_id: &str) -> Result<(), HandshakeError> {
        if !self.config.known_hosts.iter().any(|h| h == host_id) {
            return Err(HandshakeError::Malformed(format!(
                "host `{host_id}` is not registered"
            )));
        }
        self.bindings.insert(node_id.to_owned(), host_id.to_owned());
        Ok(())
    }

    fn error_frame(
        &self,
        domain: &str,
        reason: &str,
        message: &str,
        retryable: bool,
    ) -> Result<Vec<Frame>, HandshakeError> {
        let code =
            ErrorCode::new(domain, reason).map_err(|e| HandshakeError::Malformed(e.to_string()))?;
        let error = ProtocolError::new(code, message.to_owned(), retryable);
        Ok(vec![error
            .to_frame()
            .map_err(|e| HandshakeError::Malformed(e.to_string()))?])
    }

    /// 处理一帧握手消息，返回 0 个或多个回帧。
    ///
    /// 拒绝类结果（未审批、版本不符、验签失败、会话无效等）以回帧表达：
    /// 版本不符用 `HelloReject`，其余用错误帧 `NP.auth.*` / `NP.node.*`。
    pub fn handle_frame(
        &mut self,
        frame: Frame,
        verifier: &dyn SignatureVerifier,
        now: i64,
    ) -> Result<Vec<Frame>, HandshakeError> {
        let message = HandshakeMessage::from_frame(&frame)?;
        match message {
            HandshakeMessage::Register(m) => self.handle_register(m),
            HandshakeMessage::Hello(m) => self.handle_hello(m),
            HandshakeMessage::Signed(m) => self.handle_signed(m, verifier, now),
            HandshakeMessage::SessionResume(m) => self.handle_resume(m, verifier, now),
            other => Err(HandshakeError::UnexpectedFrame {
                expected: "register/hello/signed/session_resume",
                kind: other.kind(),
            }),
        }
    }

    fn handle_register(&mut self, m: Register) -> Result<Vec<Frame>, HandshakeError> {
        match (self.bindings.get(&m.node_id).cloned(), m.host_id.as_deref()) {
            (Some(bound), Some(host)) if host != bound => {
                return self.error_frame(
                    "node",
                    "host_mismatch",
                    "node is already bound to another host",
                    false,
                );
            }
            (None, Some(host)) => {
                if !self.config.known_hosts.iter().any(|h| h == host) {
                    return self.error_frame(
                        "node",
                        "host_not_registered",
                        "reported host_id is not registered",
                        false,
                    );
                }
                self.bindings.insert(m.node_id.clone(), host.to_owned());
            }
            _ => {}
        }

        if let Some(key) = self.approved.get(&m.node_id) {
            if key != &m.public_key {
                return self.error_frame(
                    "auth",
                    "already_registered",
                    "node id already registered with a different key",
                    false,
                );
            }
            return Ok(Vec::new());
        }
        match self.pending.get(&m.node_id) {
            Some(key) if key == &m.public_key => Ok(Vec::new()),
            Some(_) => self.error_frame(
                "auth",
                "already_registered",
                "node id already pending with a different key",
                false,
            ),
            None => {
                self.pending.insert(m.node_id, m.public_key);
                Ok(Vec::new())
            }
        }
    }

    fn handle_hello(&mut self, m: Hello) -> Result<Vec<Frame>, HandshakeError> {
        if !self.approved.contains_key(&m.node_id) {
            return self.error_frame("auth", "not_approved", "node is not approved", false);
        }

        let negotiated_version =
            match negotiate_version(m.protocol_version, &self.config.supported_versions) {
                Ok(version) => version,
                Err(rejected) => {
                    let frame = HandshakeMessage::HelloReject(HelloReject {
                        supported: rejected.supported,
                    })
                    .to_frame()?;
                    return Ok(vec![frame]);
                }
            };

        // A-1/A-3：Hello 中与记录不一致或缺失的 host_id 不拒绝握手，以记录为准并在 SessionOk 回传；
        // 仅当无已确立绑定且自报的 host_id 未登记时按协议错误拒绝。
        let carry_host = match (self.bindings.get(&m.node_id).cloned(), m.host_id.as_deref()) {
            (Some(bound), Some(host)) if host == bound => None,
            (Some(bound), Some(_)) => Some(bound),
            (Some(bound), None) => Some(bound),
            (None, Some(host)) => {
                if !self.config.known_hosts.iter().any(|h| h == host) {
                    return self.error_frame(
                        "node",
                        "host_not_registered",
                        "reported host_id is not registered",
                        false,
                    );
                }
                self.bindings.insert(m.node_id.clone(), host.to_owned());
                Some(host.to_owned())
            }
            (None, None) => None,
        };

        let negotiated_capabilities =
            negotiate_capabilities(&m.capabilities, &self.config.supported_capabilities);

        self.nonce_counter += 1;
        let nonce = format!("nonce-{}", self.nonce_counter).into_bytes();
        self.challenges.insert(
            m.node_id.clone(),
            ChallengeEntry {
                nonce: nonce.clone(),
                carry_host,
                protocol_version: negotiated_version,
                capabilities: negotiated_capabilities,
            },
        );
        let frame = HandshakeMessage::Challenge(Challenge { nonce }).to_frame()?;
        Ok(vec![frame])
    }

    fn handle_signed(
        &mut self,
        m: Signed,
        verifier: &dyn SignatureVerifier,
        now: i64,
    ) -> Result<Vec<Frame>, HandshakeError> {
        let Some(entry) = self.challenges.get(&m.node_id).cloned() else {
            return self.error_frame(
                "auth",
                "challenge_missing",
                "no pending challenge for node",
                true,
            );
        };
        let Some(public_key) = self.approved.get(&m.node_id).cloned() else {
            return self.error_frame("auth", "not_approved", "node is not approved", false);
        };
        if m.nonce != entry.nonce {
            return self.error_frame(
                "auth",
                "nonce_mismatch",
                "signed nonce does not match the issued challenge",
                false,
            );
        }
        if (now - m.ts).abs() > self.config.ts_window_secs {
            return self.error_frame(
                "auth",
                "timestamp_out_of_window",
                "signed timestamp is outside the allowed window",
                true,
            );
        }
        let message = signed_message(&m.node_id, &m.nonce, m.ts);
        if !verifier.verify(&public_key, &message, &m.signature) {
            return self.error_frame(
                "auth",
                "signature_invalid",
                "signature verification failed",
                false,
            );
        }

        self.challenges.remove(&m.node_id);
        self.session_counter += 1;
        let session_id = format!("session-{}", self.session_counter);
        let expires_at = now + self.config.session_ttl_secs;
        let principal = format!("atlas:{}", m.node_id);
        let info = SessionInfo {
            session_id: session_id.clone(),
            node_id: m.node_id.clone(),
            expires_at,
            principal: principal.clone(),
            host_id: self.bindings.get(&m.node_id).cloned(),
            protocol_version: entry.protocol_version,
            capabilities: entry.capabilities,
        };
        self.sessions.insert(session_id.clone(), info);
        let frame = HandshakeMessage::SessionOk(SessionOk {
            session_id,
            expires_at,
            principal,
            host_id: entry.carry_host,
        })
        .to_frame()?;
        Ok(vec![frame])
    }

    fn handle_resume(
        &mut self,
        m: SessionResume,
        verifier: &dyn SignatureVerifier,
        now: i64,
    ) -> Result<Vec<Frame>, HandshakeError> {
        let Some(public_key) = self.approved.get(&m.node_id).cloned() else {
            return self.error_frame("auth", "session_invalid", "node is not approved", false);
        };
        let Some(session) = self.sessions.get(&m.session_id).cloned() else {
            return self.error_frame("auth", "session_invalid", "unknown session", false);
        };
        if session.node_id != m.node_id {
            return self.error_frame(
                "auth",
                "session_invalid",
                "session does not belong to this node",
                false,
            );
        }
        if now >= session.expires_at {
            return self.error_frame("auth", "session_expired", "session has expired", true);
        }
        if (now - m.ts).abs() > self.config.ts_window_secs {
            return self.error_frame(
                "auth",
                "timestamp_out_of_window",
                "resume timestamp is outside the allowed window",
                true,
            );
        }
        let message = session_resume_message(&m.session_id, &m.nonce, m.ts);
        if !verifier.verify(&public_key, &message, &m.signature) {
            return self.error_frame(
                "auth",
                "signature_invalid",
                "signature verification failed",
                false,
            );
        }
        if !self
            .used_resume_nonces
            .insert((m.node_id.clone(), m.nonce.clone()))
        {
            return self.error_frame("auth", "nonce_replayed", "resume nonce already used", false);
        }
        let frame = HandshakeMessage::SessionOk(SessionOk {
            session_id: session.session_id,
            expires_at: session.expires_at,
            principal: session.principal,
            host_id: None,
        })
        .to_frame()?;
        Ok(vec![frame])
    }
}
