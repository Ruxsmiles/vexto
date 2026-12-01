//! 接收协议门面：IP C 命令与设置页只跟 `hub` 打交道，
//! LocalSend 与华为分享各自启停、各自报状态。

use crate::config;
use crate::transfer::backend::{ActiveTransfer, IncomingRequest, RespondError};
use crate::transfer::receive::{ProtocolState, ReceiveProtocol};
use crate::transfer::{huawei, server, HUAWEI_SESSION_PREFIX};

fn protocols() -> [&'static dyn ReceiveProtocol; 2] {
    [&server::BACKEND, &huawei::BACKEND]
}

/// 启动所有已启用的接收协议。单个协议失败不影响另一个，
/// 返回的警告由调用方写日志 / 状态行。
pub fn start_enabled(cfg: &config::Config) -> Vec<String> {
    let mut warnings = Vec::new();
    if !cfg.enable_transfer {
        return warnings;
    }

    if let Err(e) = server::BACKEND.start(cfg) {
        warnings.push(format!("LocalSend：{e}"));
    }
    if cfg.enable_huawei_share {
        if let Err(e) = huawei::BACKEND.start(cfg) {
            warnings.push(format!("华为分享：{e}"));
        }
    } else {
        let _ = huawei::BACKEND.stop();
    }
    warnings
}

pub fn stop_all() {
    for protocol in protocols() {
        if let Err(e) = protocol.stop() {
            crate::dlog::dlog(&format!("transfer: 停止 {} 失败：{e}", protocol.protocol()));
        }
    }
}

pub fn restart(cfg: &config::Config) -> Vec<String> {
    stop_all();
    start_enabled(cfg)
}

pub fn pending() -> Vec<IncomingRequest> {
    let mut out = Vec::new();
    for protocol in protocols() {
        out.extend(protocol.pending());
    }
    out
}

pub fn active() -> Vec<ActiveTransfer> {
    let mut out = Vec::new();
    for protocol in protocols() {
        out.extend(protocol.active());
    }
    out
}

pub fn respond(session_id: &str, accept: bool) -> Result<(), RespondError> {
    protocol_for(session_id).respond(session_id, accept)
}

pub fn cancel(session_id: &str) -> Result<(), String> {
    protocol_for(session_id).cancel(session_id)
}

pub fn states() -> Vec<ProtocolState> {
    protocols()
        .iter()
        .map(|protocol| ProtocolState::new(protocol.protocol(), &protocol.state()))
        .collect()
}

fn protocol_for(session_id: &str) -> &'static dyn ReceiveProtocol {
    if session_id.starts_with(HUAWEI_SESSION_PREFIX) {
        &huawei::BACKEND
    } else {
        &server::BACKEND
    }
}
