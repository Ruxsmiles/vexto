//! 华为分享服务的生命周期、设备快照与共享状态。
//!
//! 与 LocalSend 的 `Globals` 完全隔离：独立线程（`vexto-huawei-udp` /
//! `vexto-huawei-tcp`）、独立状态表。停止时置位 `AtomicBool`，两个线程
//! 分别在 500 ms / 200 ms 内退出。

use std::collections::HashMap;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config;
use crate::transfer::backend::{ActiveTransfer, IncomingRequest, RespondError};
use crate::transfer::events::{emit, TransferEvent};
use crate::transfer::receive::ServiceState;

use super::{control, discovery, identity};

pub const UDP_PORT: u16 = 5684;
pub const TCP_PORT_START: u16 = 38790;
pub const TCP_PORT_END: u16 = 38819;
pub const DEVICE_TTL_MS: u64 = 10_000;
const MAX_DEVICES: usize = 16;

/// 最近联系过的华为分享设备。`port` 来自发现 JSON 的 `serviceData`；
/// 为 0 表示还没拿到控制端口，发送前需要再探测一次。
#[derive(Clone, Debug, serde::Serialize)]
pub struct HuaweiDevice {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub last_seen_ms: u64,
    pub model: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub sendable: bool,
}

/// 一条待确认的华为分享请求。`decision` 发给控制线程：true = 接受。
pub struct PendingHuawei {
    pub view: IncomingRequest,
    pub decision: Sender<bool>,
}

struct Globals {
    state: Mutex<ServiceState>,
    devices: Mutex<Vec<HuaweiDevice>>,
    active: Mutex<Vec<ActiveTransfer>>,
    pending: Mutex<Vec<PendingHuawei>>,
    /// 会话 id → 取消标志（控制线程在帧间检查）。
    sessions: Mutex<HashMap<String, Arc<AtomicBool>>>,
    stop: Mutex<Option<Arc<AtomicBool>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    identity: Mutex<Option<Arc<identity::HwIdentity>>>,
    probe: Mutex<Option<discovery::DiscoveryCtx>>,
    probe_tx: Mutex<Option<Sender<discovery::ProbeRequest>>>,
}

static GLOBALS: OnceLock<Globals> = OnceLock::new();

/// 认证前的 TCP 连接也算并发：最多 3 个会话线程。
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

fn globals() -> &'static Globals {
    GLOBALS.get_or_init(|| Globals {
        state: Mutex::new(ServiceState::Stopped),
        devices: Mutex::new(Vec::new()),
        active: Mutex::new(Vec::new()),
        pending: Mutex::new(Vec::new()),
        sessions: Mutex::new(HashMap::new()),
        stop: Mutex::new(None),
        threads: Mutex::new(Vec::new()),
        identity: Mutex::new(None),
        probe: Mutex::new(None),
        probe_tx: Mutex::new(None),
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

/// 主动探测需要的本机广告上下文；服务未启动时为 `None`。
pub fn probe_context() -> Option<discovery::DiscoveryCtx> {
    lock(&globals().probe).clone()
}

/// 把探测请求交给接收 UDP 线程，让它用已绑定的 5684 源端口发包。
pub fn send_probe_request(request: discovery::ProbeRequest) -> Result<(), String> {
    let sender = lock(&globals().probe_tx).clone();
    sender
        .ok_or_else(|| "华为分享服务未启动".to_string())?
        .send(request)
        .map_err(|_| "华为分享发现线程已退出".to_string())
}

pub fn identity() -> Option<Arc<identity::HwIdentity>> {
    lock(&globals().identity).clone()
}

pub fn active_transfers() -> Vec<ActiveTransfer> {
    lock(&globals().active).clone()
}

/// 控制连接的来源必须已经在发现缓存里（手机探测过本机）。
pub fn is_known_peer(ip: std::net::IpAddr) -> bool {
    let ip = ip.to_string();
    lock(&globals().devices).iter().any(|d| d.ip == ip)
}

pub fn session_count() -> usize {
    lock(&globals().sessions).len()
}

pub fn register_session(session_id: &str) -> Arc<AtomicBool> {
    let cancelled = Arc::new(AtomicBool::new(false));
    lock(&globals().sessions).insert(session_id.to_string(), cancelled.clone());
    cancelled
}

pub fn unregister_session(session_id: &str) {
    lock(&globals().sessions).remove(session_id);
}

pub fn cancel_session(session_id: &str) -> Result<(), String> {
    let sessions = lock(&globals().sessions);
    match sessions.get(session_id) {
        Some(cancelled) => {
            cancelled.store(true, Ordering::Relaxed);
            Ok(())
        }
        None => Err("会话不存在或已结束".to_string()),
    }
}

pub fn add_pending(view: IncomingRequest, decision: Sender<bool>) {
    lock(&globals().pending).push(PendingHuawei {
        view: view.clone(),
        decision,
    });
    emit(TransferEvent::Incoming { req: view });
}

pub fn pending_requests() -> Vec<IncomingRequest> {
    // 会话线程退出时会通过 guard 调 `drop_pending`；这里只做快照。
    lock(&globals().pending)
        .iter()
        .map(|item| item.view.clone())
        .collect()
}

/// 预览等后到信息到达时刷新待确认卡；只有确实存在待确认项才重新发事件。
pub fn update_pending_view(session_id: &str, view: IncomingRequest) -> bool {
    let updated = {
        let mut list = lock(&globals().pending);
        match list.iter_mut().find(|item| item.view.session_id == session_id) {
            Some(item) => {
                item.view = view.clone();
                true
            }
            None => false,
        }
    };
    if updated {
        emit(TransferEvent::Incoming { req: view });
    }
    updated
}

pub fn respond_pending(session_id: &str, accept: bool) -> Result<(), RespondError> {
    let entry = {
        let mut list = lock(&globals().pending);
        let position = list
            .iter()
            .position(|item| item.view.session_id == session_id);
        position.map(|index| list.remove(index))
    };
    let Some(entry) = entry else {
        return Err(RespondError::Expired);
    };
    entry
        .decision
        .send(accept)
        .map_err(|_| RespondError::PeerCancelled)
}

pub fn drop_pending(session_id: &str) {
    lock(&globals().pending).retain(|item| item.view.session_id != session_id);
}

pub fn upsert_active(transfer: ActiveTransfer) {
    let mut list = lock(&globals().active);
    list.retain(|item| item.session_id != transfer.session_id);
    // 新会话开始前清掉已结束的老会话，页面只显示本次。
    list.retain(|item| !matches!(item.status.as_str(), "done" | "failed" | "cancelled"));
    list.push(transfer);
    if list.len() > 4 {
        list.remove(0);
    }
}

pub fn set_active_status(session_id: &str, status: &str, message: Option<String>) {
    let mut list = lock(&globals().active);
    if let Some(item) = list.iter_mut().find(|item| item.session_id == session_id) {
        item.status = status.to_string();
        if message.is_some() {
            item.message = message;
        }
    }
}

/// 只在会话仍处于 preparing/active 时更新终态，避免控制线程的 EOF
/// 覆盖文件线程已经写入的 done/failed。
pub fn set_active_status_if_running(
    session_id: &str,
    status: &str,
    message: Option<String>,
) {
    let mut list = lock(&globals().active);
    if let Some(item) = list.iter_mut().find(|item| item.session_id == session_id) {
        if matches!(item.status.as_str(), "preparing" | "active") {
            item.status = status.to_string();
            if message.is_some() {
                item.message = message;
            }
        }
    }
}

pub fn active_status(session_id: &str) -> Option<String> {
    lock(&globals().active)
        .iter()
        .find(|item| item.session_id == session_id)
        .map(|item| item.status.clone())
}

pub fn set_active_files(session_id: &str, files: Vec<crate::transfer::backend::ActiveFile>) {
    let mut list = lock(&globals().active);
    if let Some(item) = list.iter_mut().find(|item| item.session_id == session_id) {
        item.files = files;
    }
}

pub fn set_active_progress(session_id: &str, bytes: u64, total: u64) {
    let mut list = lock(&globals().active);
    if let Some(item) = list.iter_mut().find(|item| item.session_id == session_id) {
        item.bytes = bytes;
        if total > 0 {
            item.total = total;
        }
    }
}

pub fn start_service(cfg: &config::Config) -> Result<(), String> {
    if matches!(*lock(&globals().state), ServiceState::Listening { .. }) {
        return Ok(());
    }

    let identity = Arc::new(identity::load_or_generate(
        &config::data_dir().join("huawei-identity.json"),
    )?);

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
    let control_ctx = Arc::new(control::ControlCtx {
        identity: identity.clone(),
        alias: ctx.alias.clone(),
        tcp_port: port,
        auto_accept: cfg.transfer_auto_accept,
        receive_dir: crate::transfer::server::resolve_receive_dir(cfg),
    });

    let udp_running = running.clone();
    *lock(&globals().probe) = Some(ctx.clone());
    let (probe_tx, probe_rx) = std::sync::mpsc::channel();
    *lock(&globals().probe_tx) = Some(probe_tx);
    let udp_thread = thread::Builder::new()
        .name("vexto-huawei-udp".to_string())
        .spawn(move || discovery::run_udp(udp, ctx, udp_running, probe_rx))
        .map_err(|e| format!("启动华为分享发现线程失败：{e}"))?;

    let tcp_running = running.clone();
    let tcp_thread = match thread::Builder::new()
        .name("vexto-huawei-tcp".to_string())
        .spawn(move || run_tcp(tcp, tcp_running, control_ctx))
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
    *lock(&globals().probe) = None;
    *lock(&globals().probe_tx) = None;
    lock(&globals().devices).clear();
    lock(&globals().active).clear();
    lock(&globals().pending).clear();
    // 停用工具 / 退出时让进行中的会话尽快收尾（控制线程与文件线程都会看这个标志）。
    {
        let sessions = lock(&globals().sessions);
        for cancelled in sessions.values() {
            cancelled.store(true, Ordering::Relaxed);
        }
    }
    lock(&globals().sessions).clear();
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

fn run_tcp(listener: TcpListener, running: Arc<AtomicBool>, ctx: Arc<control::ControlCtx>) {
    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                if !discovery::is_private(peer.ip()) {
                    crate::dlog::dlog(&format!("huawei: 拒绝非私网来源 {peer}"));
                    drop(stream);
                    continue;
                }
                if !is_known_peer(peer.ip()) {
                    crate::dlog::dlog(&format!(
                        "huawei: {peer} 未出现在发现缓存，拒绝控制连接"
                    ));
                    drop(stream);
                    continue;
                }
                if session_count() >= 3 {
                    crate::dlog::dlog(&format!("huawei: 并发会话已达上限，拒绝 {peer}"));
                    drop(stream);
                    continue;
                }
                if ACTIVE_CONNECTIONS.fetch_add(1, Ordering::SeqCst) >= 3 {
                    ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
                    crate::dlog::dlog(&format!("huawei: 并发连接已达上限，拒绝 {peer}"));
                    drop(stream);
                    continue;
                }
                let ctx = ctx.clone();
                let spawned = thread::Builder::new()
                    .name("vexto-huawei-session".to_string())
                    .spawn(move || {
                        if let Err(e) = control::handle(stream, peer, ctx) {
                            crate::dlog::dlog(&format!("huawei: 会话 {peer} 结束：{e}"));
                        }
                        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
                    });
                if let Err(e) = spawned {
                    ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
                    crate::dlog::dlog(&format!("huawei: 会话线程启动失败：{e}"));
                }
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

pub fn note_device(id: String, name: String, ip: String, model: String, port: u16) {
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
        if port > 0 && device.port != port {
            device.port = port;
            changed = true;
        }
        device.sendable = device.port > 0;
        device.last_seen_ms = now;
    } else {
        list.push(HuaweiDevice {
            id: id.clone(),
            name,
            ip: ip.clone(),
            last_seen_ms: now,
            model,
            port,
            sendable: port > 0,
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
        note_device(
            id.clone(),
            "phone".into(),
            "192.168.1.2".into(),
            String::new(),
            0,
        );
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

    #[test]
    fn device_port_is_not_overwritten_by_zero() {
        let id = format!("port-{}", std::process::id());
        note_device(
            id.clone(),
            "phone".into(),
            "192.168.1.3".into(),
            String::new(),
            33651,
        );
        let device = devices().into_iter().find(|d| d.id == id).unwrap();
        assert_eq!(device.port, 33651);
        assert!(device.sendable);

        note_device(
            id.clone(),
            "phone".into(),
            "192.168.1.3".into(),
            String::new(),
            0,
        );
        let device = devices().into_iter().find(|d| d.id == id).unwrap();
        assert_eq!(device.port, 33651);
        assert!(device.sendable);
    }

    #[test]
    fn pending_respond_roundtrip() {
        let (tx, rx) = std::sync::mpsc::channel();
        let session_id = format!("hw-test-{}", std::process::id());
        let view = IncomingRequest {
            session_id: session_id.clone(),
            protocol: "huawei".into(),
            sender_alias: "Phone".into(),
            sender_ip: "192.168.1.2".into(),
            sender_model: String::new(),
            sender_type: "mobile".into(),
            total_bytes: 10,
            files: Vec::new(),
        };
        add_pending(view, tx);
        assert!(pending_requests()
            .iter()
            .any(|req| req.session_id == session_id));

        respond_pending(&session_id, true).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(!pending_requests()
            .iter()
            .any(|req| req.session_id == session_id));
        assert!(respond_pending(&session_id, true).is_err());
    }

    #[test]
    fn session_cancel_flag_is_shared() {
        let id = format!("hw-cancel-{}", std::process::id());
        let flag = register_session(&id);
        assert!(session_count() >= 1);
        assert!(!flag.load(Ordering::Relaxed));
        cancel_session(&id).unwrap();
        assert!(flag.load(Ordering::Relaxed));
        unregister_session(&id);
        assert_eq!(session_count(), 0);
    }
}
