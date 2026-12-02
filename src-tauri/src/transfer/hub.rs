//! 接收协议门面：IP C 命令与设置页只跟 `hub` 打交道，
//! LocalSend 与华为分享各自启停、各自报状态。

use std::path::PathBuf;

use crate::config;
use crate::transfer::backend::{ActiveTransfer, IncomingRequest, Peer, RespondError, TransferHandle};
use crate::transfer::receive::{ProtocolState, ReceiveProtocol};
use crate::transfer::{
    huawei, is_huawei_session, server, HUAWEI_SEND_PREFIX,
};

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

/// 发送页的设备列表：LocalSend 快照 + 华为分享设备。
pub fn peers() -> Vec<Peer> {
    let mut out = crate::transfer::backend::TransferBackend::peers(&server::BACKEND);
    for device in huawei::state::devices() {
        out.push(Peer {
            fingerprint: format!("hw:{}", device.id),
            alias: if device.name.trim().is_empty() {
                device.ip.clone()
            } else {
                device.name.clone()
            },
            ip: device.ip.clone(),
            port: device.port,
            device_model: device.model.clone(),
            device_type: "mobile".to_string(),
            version: String::new(),
            protocol: String::new(),
            source: "huawei".to_string(),
        });
    }
    out
}

/// 主动探测华为设备；返回探测后的快照。`full` 会扫描本机各私网网段的 /24。
pub fn probe_huawei(timeout_ms: Option<u64>, full: bool) -> Vec<huawei::HuaweiDevice> {
    huawei::discovery::probe_devices(timeout_ms, full)
}

/// 发送入口：按来源协议分发。华为发送在后续阶段接入。
pub fn send(
    source: &str,
    target: &str,
    files: &[PathBuf],
    pin: Option<String>,
) -> Result<TransferHandle, String> {
    match source {
        "huawei" => huawei::send::send_files(target, files).map(|session_id| TransferHandle {
            session_id,
        }),
        "" | "localsend" => crate::transfer::backend::TransferBackend::send(
            &server::BACKEND,
            target,
            files,
            pin,
        ),
        other => Err(format!("未知的传输协议：{other}")),
    }
}

/// 取消一次发送：`hws-` 走华为，其余仍走 LocalSend。
pub fn cancel_send(session_id: &str) -> Result<(), String> {
    if session_id.starts_with(HUAWEI_SEND_PREFIX) {
        huawei::send::cancel_send(session_id)
    } else {
        crate::transfer::send::cancel_send(session_id)
    }
}

fn protocol_for(session_id: &str) -> &'static dyn ReceiveProtocol {
    if is_huawei_session(session_id) {
        &huawei::BACKEND
    } else {
        &server::BACKEND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_merge_huawei_devices_with_source() {
        let id = format!("hub-{}", std::process::id());
        huawei::state::note_device(
            id.clone(),
            "Mate 80".into(),
            "192.168.1.77".into(),
            "Mate 80".into(),
            40000,
        );
        let listed = peers();
        let peer = listed
            .into_iter()
            .find(|peer| peer.fingerprint == format!("hw:{id}"))
            .expect("华为设备应出现在合并列表里");
        assert_eq!(peer.source, "huawei");
        assert_eq!(peer.device_type, "mobile");
        assert_eq!(peer.port, 40000);
        assert!(peer.protocol.is_empty());
    }

    #[test]
    fn huawei_send_requires_known_device() {
        assert!(send("huawei", "hw:missing", &[], None).is_err());
    }
}
