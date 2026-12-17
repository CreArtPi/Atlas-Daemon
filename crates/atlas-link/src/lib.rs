//! atlas-link：节点与模块的二进制帧链路（M0 契约 §5.2、WP-A A-4）。
//!
//! 已实现（均含测试）：
//! - [`cbor`]：CBOR 子集编解码（整数、字节串、文本、数组、映射、布尔、null、浮点）；
//! - [`frame`]：帧结构 `长度(4B) | 版本(1B) | 类型(1B) | 标志(2B) | 载荷`，1 MB 上限、
//!   帧头类型分段（A-4）、流式拆包 [`frame::FrameDecoder`]；
//! - [`batch`]：批次帧（`0x20`，一帧多条消息）；
//! - [`fragment`]：分片帧（`0x21`）与按 `payload_id` 重组 [`fragment::Reassembler`]；
//! - [`error`]：`NP.<域>.<原因>` 错误码、到 §6.2 HTTP 错误码的映射、错误帧（`0xE0`）；
//! - [`handshake`]：握手消息（Register/Hello/Challenge/Signed/SessionOk/SessionResume/HelloReject/RetryLater）、
//!   版本协商与能力交集、签名原文；
//! - [`session`]：节点侧握手状态机与模块侧模拟（审批、挑战、验签、会话签发、恢复校验与重放保护、host_id 绑定）；
//! - [`ulid`]：单调 ULID 生成与解析（`gate_id`、`event_id` 共用）；
//! - [`envelope`]：事件信封（§6.4 公共信封 + 可丢性 + 来源/幂等键）；
//! - [`gate`]：同步裁决请求/结果消息、节点侧裁决状态、超时默认/本地降级、已裁决去重、
//!   `gate.decided` 补发窗口与令牌桶限流；
//! - [`outbox`]：外发队列持久化（原子保存/加载、重试窗口、P2→P1→P0 溢出丢弃、P0 永不丢弃）
//!   与接收去重窗口 `Inbox`；
//! - [`heartbeat`]：心跳（每 10 秒；30 秒未收到判降级、90 秒判离线）与重连退避
//!   （指数退避 + 全抖动、上限 60 秒、首次重连附加 0–5 秒随机延迟、尊重「稍后重试」建议）；
//! - [`transport`]：非阻塞 TCP 帧传输 `TcpTransport`（拆包/粘包、EOF 交付已读帧后报断连）；
//! - [`client`]：节点侧链路客户端状态机 `LinkClient`（连接/重连 → 会话恢复或完整握手 → 心跳 →
//!   outbox/inbox → gate 请求/裁决/本地降级 → `gate.decided` 通知），以 [`client::LinkClient::step`]
//!   单步驱动；`ACK` 帧（`0x42`）为事件投递确认的实现约定；
//! - [`identity`]：Ed25519 节点身份（`Ed25519Identity`）与验签器（`Ed25519Verifier`）、
//!   `.atlas/keys/node.key` 私钥文件读写（`load_or_create_private_key`）。
//!
//! 待实现：模块侧握手限流；`gate.resend` 默认值定稿；`mcdr.server_stop` / `mcdr.mcdr_stop`
//! 停止路径接入；私钥静态加密/备份/轮换流程（FR-XS-24 其余部分）。

pub mod batch;
pub use atlas_core::cbor;
pub mod client;
pub mod envelope;
pub mod error;
pub mod fragment;
pub mod frame;
pub mod gate;
pub mod handshake;
pub mod heartbeat;
pub mod identity;
pub mod outbox;
pub mod session;
pub mod transport;
pub mod ulid;
