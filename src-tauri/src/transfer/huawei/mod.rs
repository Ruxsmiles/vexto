//! 华为分享接收实现。
//!
//! **clean-room**：只依据协议事实独立实现，未拷贝 androp / nekodrop 的源码、
//! 注释或文档原文（两者均为 GPL）。本轮只做「手机 → 电脑」接收；发送、
//! 互传联盟与 Wi-Fi Direct 不在范围内。
//!
//! 协议面：CoAP(UDP 5684) 发现 → SoftBus(TCP) 认证/控制 → DFile 文件通道。
//! 当前阶段（P1）只接发现；认证与文件通道在后续阶段接入。

// P2（认证）/ P3（文件）会消费 SoftBus / TLV / AES-GCM 等原语；在此之前
// 这些接口只有单测调用。完成接线后删掉这一行，恢复按使用情况检查。
#![allow(dead_code)]

pub mod bytes;
pub mod coap;
pub mod control;
pub mod crypto;
pub mod dfile;
pub mod discovery;
pub mod identity;
pub mod send;
pub mod softbus;
pub mod state;
pub mod tlv;

pub use state::HuaweiDevice;

use crate::config;
use crate::transfer::backend::{ActiveTransfer, IncomingRequest, RespondError};
use crate::transfer::receive::{ReceiveProtocol, ServiceState};

/// 全局唯一实现。
pub static BACKEND: HuaweiBackend = HuaweiBackend;

pub struct HuaweiBackend;

impl ReceiveProtocol for HuaweiBackend {
    fn protocol(&self) -> &'static str {
        "huawei"
    }

    fn start(&self, cfg: &config::Config) -> Result<(), String> {
        state::start_service(cfg)
    }

    fn stop(&self) -> Result<(), String> {
        state::stop_service()
    }

    fn state(&self) -> ServiceState {
        state::state()
    }

    fn pending(&self) -> Vec<IncomingRequest> {
        state::pending_requests()
    }

    fn respond(&self, session_id: &str, accept: bool) -> Result<(), RespondError> {
        state::respond_pending(session_id, accept)
    }

    fn active(&self) -> Vec<ActiveTransfer> {
        state::active_transfers()
    }

    fn cancel(&self, session_id: &str) -> Result<(), String> {
        state::cancel_session(session_id)
    }
}
