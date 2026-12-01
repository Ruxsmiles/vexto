//! 接收类传输协议的共同契约。
//!
//! `TransferBackend`（`backend.rs`）是 LocalSend 形状的收发契约；华为分享本轮
//! 只做「接收」，`peers()/send()` 那套语义套不上去。这里单独抽出接收面的
//! 最小接口，LocalSend 与华为分享各实现一份，由 `hub` 合并后给 IPC 与设置页。

use crate::config;
use crate::transfer::backend::{ActiveTransfer, IncomingRequest, RespondError};

/// 单个协议的服务状态快照（设置页状态行 / 传输页数据源）。
#[derive(Clone, Debug, PartialEq)]
pub enum ServiceState {
    /// 未在运行（模块停用，或从未启动过）。
    Stopped,
    /// 正在监听。
    Listening { port: u16 },
    /// 启动失败。原因要能直接展示给用户（端口被占等）。
    Failed(String),
}

impl ServiceState {
    pub fn kind(&self) -> &'static str {
        match self {
            ServiceState::Stopped => "stopped",
            ServiceState::Listening { .. } => "listening",
            ServiceState::Failed(_) => "failed",
        }
    }

    pub fn port(&self) -> Option<u16> {
        match self {
            ServiceState::Listening { port } => Some(*port),
            _ => None,
        }
    }

    pub fn detail(&self) -> Option<String> {
        match self {
            ServiceState::Failed(reason) => Some(reason.clone()),
            _ => None,
        }
    }
}

/// 给前端的一份协议状态（`transfer_protocol_states` 命令）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProtocolState {
    pub protocol: String,
    /// `stopped` / `listening` / `failed`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ProtocolState {
    pub fn new(protocol: &str, state: &ServiceState) -> Self {
        Self {
            protocol: protocol.to_string(),
            kind: state.kind().to_string(),
            port: state.port(),
            detail: state.detail(),
        }
    }
}

/// 只做接收的协议实现（LocalSend 额外实现 `TransferBackend` 的发送面）。
pub trait ReceiveProtocol: Send + Sync {
    /// 稳定标识：`localsend` / `huawei`。
    fn protocol(&self) -> &'static str;
    /// 起服务。失败要给出可直接展示的原因。
    fn start(&self, cfg: &config::Config) -> Result<(), String>;
    /// 停服务，幂等。
    fn stop(&self) -> Result<(), String>;
    /// 当前状态。
    fn state(&self) -> ServiceState;
    /// 待确认的传入请求（最旧在前）。
    fn pending(&self) -> Vec<IncomingRequest>;
    /// 接受 / 拒绝一条传入请求。
    fn respond(&self, session_id: &str, accept: bool) -> Result<(), RespondError>;
    /// 进行中 / 刚结束的传输快照。
    fn active(&self) -> Vec<ActiveTransfer>;
    /// 取消一次接收中的会话。
    fn cancel(&self, session_id: &str) -> Result<(), String>;
}
