//! 华为分享服务的生命周期、设备快照与共享状态。
//!
//! 与 LocalSend 的 `Globals` 完全隔离：独立线程（`vexto-huawei-udp` /
//! `vexto-huawei-tcp`）、独立状态表。停止时置位 `AtomicBool`，两个线程
//! 分别在 500 ms / 200 ms 内退出。

use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config;
use crate::transfer::backend::ActiveTransfer;
use crate::transfer::receive::ServiceState;

use super::{discovery, identity};

pub const UDP_PORT: u16 = 5684;
pub const TCP_PORT_START: u16 = 38790;
pub const TCP_PORT_END: u16 = 38819;
pub const DEVICE_TTL_MS: u64 = 10_000;
const MAX_DEVICES: usize = 16;

/// 最近联系过的华为分享设备（只做接收，列表仅用于展示）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct HuaweiDevice {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub last_seen_ms: u64,
    pub model: String,
}

struct Globals {
    state: Mutex<ServiceState>,
    devices: Mutex<Vec<HuaweiDevice>>,
    active: Mutex<Vec<ActiveTransfer>>,
    stop: Mutex<Option<Arc<AtomicBool>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    identity: Mutex<Option<identity::HwIdentity>>,
}

static GLOBALS: OnceLock<Globals> = OnceLock::new();

fn globals() -> &'static Globals {
    GLOBALS.get_or_init(|| Globals {
        state: Mutex::new(ServiceState::Stopped),
        devices: Mutex::new(Vec::new()),
        active: Mutex::new(Vec::new()),
        stop: Mutex::new(None),
        threads: Mutex::new(Vec::new()),
        identity: Mutex::new(None),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn state() -> ServiceState {
    lock(&globals().state).clone()
}

pub fn devices() -> Vec<HuaweiDevice> {
    lock(&globals().devices).clone()
}

pub fn active_transfers() -> Vec<ActiveTransfer> {
    lock(&globals().active).clone()
}

pub fn start_service(cfg: &config::Config) -> Result<(), String> {
    if matches!(*lock(&globals().state), ServiceState::Listening { .. }) {
        return Ok(());
    }

    let identity = identity::load_or_generate(
        &config::data_dir().join("huawei-identity.json"),
    )?;

    let udp = UdpSocket::bind(("0.0.0.0", UDP_PORT))
        .map_err(|e| format!("UDP {UDP_PORT} 绑定失败（可能被其它华为组件占用）：{e}"))?;
    udp.join_multicast_v4(&Ipv4Addr::new(224, 0, 0, 1), &Ipv4Addr::UNSPECIFIED)
        .map_err(|e| format!("加入发现组播 224.0.0.1 失败：{e}"))?;
    let _ = udp.set_read_timeout(Some(Duration::from_millis(500)));

    let (tcp, port) = bind_tcp(cfg.huawei_port)?;
    let _ = tcp.set_nonblocking(true);

    let running = Arc::new(AtomicBool::new(true));
    *lock(&globals().stop) = Some(running.clone());

    let ctx = discovery::DiscoveryCtx {
        alias: resolve_alias(cfg),
        tcp_port: port,
        device_id: identity.device_id.clone(),
        interface_whitelist: cfg.transfer_interface_whitelist.clone(),
    };

    let udp_running = running.clone();
    let udp_thread = thread::Builder::new()
        .name("vexto-huawei-udp".to_string())
        .spawn(move || discovery::run_udp(udp, ctx, udp_running))
        .map_err(|e| format!("启动华为分享发现线程失败：{e}"))?;

    let tcp_running = running.clone();
    let tcp_thread = match thread::Builder::new()
        .name("vexto-huawei-tcp".to_string())
        .spawn(move || run_tcp(tcp, port, tcp_running))
    {
        Ok(handle) => handle,
        Err(e) => {
            running.store(false, Ordering::Relaxed);
            let _ = udp_thread.join();
            return Err(format!("启动华为分享控制线程失败：{e}"));
        }
    };

    *lock(&globals().threads) = vec![udp_thread, tcp_thread];
    *lock(&globals().identity) = Some(identity);
    *lock(&globals().state) = ServiceState::Listening { port };
    crate::dlog::dlog(&format!(
        "huawei: 华为分享接收已启动（UDP {UDP_PORT}，TCP {port}）"
    ));
    Ok(())
}

pub fn stop_service() -> Result<(), String> {
    if let Some(running) = lock(&globals().stop).take() {
        running.store(false, Ordering::Relaxed);
    }
    let threads: Vec<JoinHandle<()>> = {
        let mut guard = lock(&globals().threads);
        guard.drain(..).collect()
    };
    for thread in threads {
        let _ = thread.join();
    }
    *lock(&globals().identity) = None;
    lock(&globals().devices).clear();
    lock(&globals().active).clear();
    *lock(&globals().state) = ServiceState::Stopped;
    Ok(())
}

fn bind_tcp(preferred: u16) -> Result<(TcpListener, u16), String> {
    if preferred != 0 {
        let listener = TcpListener::bind(("0.0.0.0", preferred))
            .map_err(|e| format!("TCP 端口 {preferred} 绑定失败：{e}"))?;
        return Ok((listener, preferred));
    }
    for port in TCP_PORT_START..=TCP_PORT_END {
        if let Ok(listener) = TcpListener::bind(("0.0.0.0", port)) {
            return Ok((listener, port));
        }
    }
    Err(format!(
        "TCP 端口 {TCP_PORT_START}–{TCP_PORT_END} 全部被占用"
    ))
}

fn run_tcp(listener: TcpListener, port: u16, running: Arc<AtomicBool>) {
    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                // P2 接入 SoftBus 认证；当前先礼貌地拒绝，避免手机端长时间挂起。
                crate::dlog::dlog(&format!(
                    "huawei: {peer} 连接控制端口 {port}（认证通道尚未实现）"
                ));
                drop(stream);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                crate::dlog::dlog(&format!("huawei: accept 失败：{e}"));
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn resolve_alias(cfg: &config::Config) -> String {
    let alias = cfg.device_alias.trim();
    if !alias.is_empty() {
        return alias.to_string();
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Vexto".to_string())
}

pub fn note_device(id: String, name: String, ip: String, model: String) {
    if id.is_empty() {
        return;
    }
    let now = now_ms();
    let mut list = lock(&globals().devices);
    let mut changed = false;
    let mut is_new = false;

    if let Some(device) = list.iter_mut().find(|d| d.id == id) {
        if device.name != name || device.ip != ip {
            changed = true;
        }
        device.name = name;
        device.ip = ip.clone();
        device.model = model;
        device.last_seen_ms = now;
    } else {
        list.push(HuaweiDevice {
            id: id.clone(),
            name,
            ip: ip.clone(),
            last_seen_ms: now,
            model,
        });
        list.sort_by_key(|device| std::cmp::Reverse(device.last_seen_ms));
        is_new = true;
        changed = true;
    }

    let before = list.len();
    list.retain(|d| now.saturating_sub(d.last_seen_ms) <= DEVICE_TTL_MS);
    if list.len() > MAX_DEVICES {
        list.truncate(MAX_DEVICES);
    }
    if list.len() != before {
        changed = true;
    }

    if is_new {
        crate::dlog::dlog(&format!("huawei: 发现华为分享设备 {ip}"));
    }
    if changed {
        let snapshot = list.clone();
        drop(list);
        emit_devices(snapshot);
    }
}

pub fn expire_devices() {
    let now = now_ms();
    let mut list = lock(&globals().devices);
    let before = list.len();
    list.retain(|d| now.saturating_sub(d.last_seen_ms) <= DEVICE_TTL_MS);
    if list.len() != before {
        let snapshot = list.clone();
        drop(list);
        emit_devices(snapshot);
    }
}

fn emit_devices(devices: Vec<HuaweiDevice>) {
    crate::transfer::events::emit(crate::transfer::events::TransferEvent::HuaweiDevices {
        devices,
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_range_constants_are_sane() {
        assert!(TCP_PORT_START < TCP_PORT_END);
        assert_eq!(UDP_PORT, 5684);
    }

    #[test]
    fn device_snapshot_expires() {
        let id = format!("test-{}", std::process::id());
        note_device(id.clone(), "phone".into(), "192.168.1.2".into(), String::new());
        assert!(devices().iter().any(|d| d.id == id));

        // 手工把时间拨到过期之外，再触发清理。
        {
            let mut list = lock(&globals().devices);
            if let Some(d) = list.iter_mut().find(|d| d.id == id) {
                d.last_seen_ms = now_ms().saturating_sub(DEVICE_TTL_MS + 1);
            }
        }
        expire_devices();
        assert!(!devices().iter().any(|d| d.id == id));
    }
}
