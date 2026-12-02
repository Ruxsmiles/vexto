//! 华为分享发送（电脑 → 手机）。
//!
//! S2：TCP 连接、SoftBus 认证（发起方角色）、cmd7 offer、等待手机确认、
//! cmd4/5 与 cmd10。文件通道在后续阶段接入；本阶段在 cmd10 后主动收尾。
//!
//! clean-room：只依据协议事实独立实现，未拷贝参考项目源码/命名/文档原文。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rsa::pkcs8::DecodePublicKey;
use rsa::rand_core::{OsRng, RngCore};
use uuid::Uuid;

use crate::transfer::backend::{ActiveFile, ActiveTransfer};
use crate::transfer::events::{emit, ProgressView, TransferEvent};
use crate::transfer::history::{self, HistoryEntry, HistoryFile};

use super::control::{self, Offer, MAX_FRAME_BYTES};
use super::identity::HwIdentity;
use super::softbus::Header;
use super::{bytes, crypto, dfile, discovery, state, tlv};
use super::tlv::Tlv;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const AUTH_DEADLINE: Duration = Duration::from_secs(24);
const CONFIRM_DEADLINE: Duration = Duration::from_secs(90);
const POST_CONFIRM_DEADLINE: Duration = Duration::from_secs(10);
const FRAME_POLL: Duration = Duration::from_millis(500);
const MAX_FILES: usize = 16;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// 首版单会话：已有华为发送在跑时直接拒绝。
static SEND_ACTIVE: AtomicBool = AtomicBool::new(false);

struct SendGuard;

impl Drop for SendGuard {
    fn drop(&mut self) {
        SEND_ACTIVE.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
struct FileMeta {
    path: PathBuf,
    name: String,
    size: u64,
}

struct SendPlan {
    session_id: String,
    ip: IpAddr,
    port: u16,
    peer_name: String,
    files: Vec<FileMeta>,
    identity: Arc<HwIdentity>,
    cancelled: Arc<AtomicBool>,
}

struct Auth {
    session_key: [u8; 32],
    secure_version: u8,
}

/// 发送入口：同步完成校验与目标解析，连接/认证在独立线程进行。
pub fn send_files(target: &str, files: &[PathBuf]) -> Result<String, String> {
    if SEND_ACTIVE.swap(true, Ordering::SeqCst) {
        return Err("已有华为分享发送进行中，请稍后再试".to_string());
    }
    let plan = match prepare(target, files) {
        Ok(plan) => plan,
        Err(e) => {
            SEND_ACTIVE.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    let session_id = plan.session_id.clone();
    let spawned = std::thread::Builder::new()
        .name("vexto-huawei-send".to_string())
        .spawn(move || run_send(plan));
    if let Err(e) = spawned {
        SEND_ACTIVE.store(false, Ordering::SeqCst);
        return Err(format!("启动华为分享发送线程失败：{e}"));
    }
    Ok(session_id)
}

pub fn cancel_send(session_id: &str) -> Result<(), String> {
    state::cancel_session(session_id)
}

fn prepare(target: &str, files: &[PathBuf]) -> Result<SendPlan, String> {
    let metas = preflight(files)?;
    let identity = state::identity().ok_or_else(|| "请先开启华为分享".to_string())?;
    let (ip, port, peer_name, _phone_id) = resolve_target(target)?;
    let total = metas.iter().map(|file| file.size).sum::<u64>();
    let session_id = format!("{}{}", crate::transfer::HUAWEI_SEND_PREFIX, Uuid::new_v4());
    let cancelled = state::register_session(&session_id);

    state::upsert_active(ActiveTransfer {
        session_id: session_id.clone(),
        direction: "send".to_string(),
        peer: peer_name.clone(),
        status: "preparing".to_string(),
        message: None,
        bytes: 0,
        total,
        speed_bps: None,
        files: metas
            .iter()
            .map(|file| ActiveFile {
                name: file.name.clone(),
                bytes: 0,
                total: file.size,
                status: "active".to_string(),
                path: file.path.to_string_lossy().to_string(),
            })
            .collect(),
        protocol: "huawei".to_string(),
        recorded: false,
    });
    emit_progress(
        &session_id,
        "preparing",
        0,
        total,
        Some("正在连接华为手机…".to_string()),
        true,
    );

    Ok(SendPlan {
        session_id,
        ip,
        port,
        peer_name,
        files: metas,
        identity,
        cancelled,
    })
}

fn preflight(files: &[PathBuf]) -> Result<Vec<FileMeta>, String> {
    if files.is_empty() {
        return Err("没有选择要发送的文件".to_string());
    }
    if files.len() > MAX_FILES {
        return Err(format!("华为分享最多一次发送 {MAX_FILES} 个文件"));
    }
    let mut out = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for path in files {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("只能发送普通文件：{}", path.display()));
        }
        let size = meta.len();
        if size > MAX_FILE_BYTES {
            return Err(format!("单文件不能超过 4 GiB：{}", path.display()));
        }
        total = total.saturating_add(size);
        if total > MAX_TOTAL_BYTES {
            return Err("一次发送的总大小不能超过 16 GiB".to_string());
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| format!("文件名无效：{}", path.display()))?;
        out.push(FileMeta {
            path: path.clone(),
            name,
            size,
        });
    }
    Ok(out)
}

fn resolve_target(target: &str) -> Result<(IpAddr, u16, String, String), String> {
    let devices = state::devices();

    let found = if let Some(id) = target.strip_prefix("hw:") {
        devices.into_iter().find(|device| device.id == id)
    } else if let Ok(addr) = target.parse::<SocketAddr>() {
        match devices
            .into_iter()
            .find(|device| device.ip == addr.ip().to_string())
        {
            Some(device) => Some(device),
            None => {
                let name = addr.ip().to_string();
                return Ok((addr.ip(), addr.port(), name.clone(), name));
            }
        }
    } else if let Ok(ip) = target.parse::<IpAddr>() {
        devices
            .into_iter()
            .find(|device| device.ip == ip.to_string())
    } else {
        devices
            .into_iter()
            .find(|device| device.id == target || device.name == target)
    };

    let Some(device) = found else {
        return Err("设备已离线，请刷新设备列表后重试".to_string());
    };
    let ip: IpAddr = device
        .ip
        .parse()
        .map_err(|_| "设备 IP 无效".to_string())?;
    let mut port = device.port;
    if port == 0 {
        if let Some(refreshed) = discovery::probe_one(ip, Some(1500)) {
            port = refreshed.port;
        }
    }
    if port == 0 {
        return Err(
            "手机未就绪（没有拿到控制端口）。请打开手机上的华为分享面板后重试。".to_string(),
        );
    }
    Ok((ip, port, device.name, device.id))
}

fn run_send(plan: SendPlan) {
    let _guard = SendGuard;
    let session_id = plan.session_id.clone();
    let cancelled = plan.cancelled.clone();
    let total = plan.files.iter().map(|file| file.size).sum::<u64>();
    let result = run_send_inner(&plan);
    if let Err(error) = &result {
        if cancelled.load(Ordering::Relaxed) {
            state::set_active_status(&session_id, "cancelled", None);
            emit_progress(&session_id, "cancelled", 0, total, None, true);
        } else {
            state::set_active_status(&session_id, "failed", Some(error.clone()));
            emit_progress(
                &session_id,
                "failed",
                0,
                total,
                Some(error.clone()),
                true,
            );
        }
        log(&session_id, &format!("失败：{error}"));
    }
    state::unregister_session(&session_id);
}

fn run_send_inner(plan: &SendPlan) -> Result<(), String> {
    let sid = &plan.session_id;
    let addr = SocketAddr::new(plan.ip, plan.port);
    log(sid, &format!("连接 {addr}"));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("连接手机失败：{e}"))?;
    stream
        .set_read_timeout(Some(FRAME_POLL))
        .map_err(|e| format!("设置读超时失败：{e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(8)))
        .map_err(|e| format!("设置写超时失败：{e}"))?;
    log(sid, "TCP 已连接");

    let auth = authenticate(&mut stream, plan)?;
    log(sid, "认证完成");

    let mut seq = 5u64;
    send_offer(
        &mut stream,
        plan,
        &auth.session_key,
        &auth.secure_version,
        &mut seq,
    )?;
    log(sid, "offer 已发送，等待手机确认");
    emit_progress(
        sid,
        "preparing",
        0,
        plan.files.iter().map(|file| file.size).sum(),
        Some("等待手机确认接收…".to_string()),
        true,
    );
    wait_for_confirm(&mut stream, plan, &auth.session_key)?;
    log(sid, "手机已确认");
    state::set_active_status(sid, "active", None);
    emit_progress(
        sid,
        "active",
        0,
        plan.files.iter().map(|file| file.size).sum(),
        Some("手机已确认，正在建立通道…".to_string()),
        true,
    );

    let local_ip = stream
        .local_addr()
        .map(|addr| addr.ip())
        .unwrap_or(plan.ip);
    send_cmd4(&mut stream, plan, &auth.session_key, &mut seq, local_ip)?;
    wait_for_command(
        &mut stream,
        plan,
        &auth.session_key,
        &mut seq,
        5,
        POST_CONFIRM_DEADLINE,
    )?;
    log(sid, "收到 cmd5");
    send_cmd10(&mut stream, plan, &auth.session_key, &mut seq, local_ip)?;
    wait_for_command(
        &mut stream,
        plan,
        &auth.session_key,
        &mut seq,
        10,
        POST_CONFIRM_DEADLINE,
    )?;
    log(sid, "收到 cmd10");

    let sent = match send_after_confirm(&mut stream, plan, &auth, &mut seq, local_ip) {
        Ok(sent) => sent,
        Err(error) => {
            let _ = control::send_control(
                &mut stream,
                &plan.identity.device_hash,
                &auth.session_key,
                &mut seq,
                2,
                vec![Tlv {
                    tag: 1,
                    value: b"senderCancel".to_vec(),
                }],
            );
            return Err(error);
        }
    };

    let total = plan.files.iter().map(|file| file.size).sum::<u64>();
    state::set_active_progress(sid, total, total);
    state::set_active_status(sid, "done", None);
    emit_progress(sid, "done", total, total, None, true);
    let at_ms = now_ms();
    history::append(HistoryEntry {
        id: format!("{sid}-{at_ms}"),
        session_id: sid.clone(),
        direction: "send".to_string(),
        peer: plan.peer_name.clone(),
        status: "done".to_string(),
        message: None,
        total_bytes: total,
        at_ms,
        files: sent
            .into_iter()
            .map(|file| HistoryFile {
                name: file.name,
                size: file.size,
                path: file.path.to_string_lossy().to_string(),
            })
            .collect(),
    });
    log(sid, "发送完成");
    Ok(())
}

fn send_after_confirm(
    stream: &mut TcpStream,
    plan: &SendPlan,
    auth: &Auth,
    _seq: &mut u64,
    local_ip: IpAddr,
) -> Result<Vec<dfile::SentFile>, String> {
    let sid = &plan.session_id;
    let key = &auth.session_key;

    send_meta_node(stream, plan, key)?;
    log(sid, "MetaNode 握手完成");

    let byte_listener = TcpListener::bind(("0.0.0.0", 0))
        .map_err(|e| format!("绑定 bytes 本地端口失败：{e}"))?;
    let local_port = byte_listener
        .local_addr()
        .map_err(|e| format!("读取 bytes 本地端口失败：{e}"))?
        .port();
    let listener_id = sid.clone();
    let _ = std::thread::Builder::new()
        .name("vexto-huawei-send-byte-listen".to_string())
        .spawn(move || {
            let _ = byte_listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                match byte_listener.accept() {
                    Ok((stream, peer)) => {
                        log(&listener_id, &format!("手机反向连接 bytes 端口 {peer}"));
                        drop(stream);
                        return;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => return,
                }
            }
        });

    let request = format!(
        "{}\0",
        serde_json::json!({
            "CODE": 3,
            "P2P_IP": local_ip.to_string(),
            "P2P_PORT": local_port,
            "PROTOCOL_TYPE": 4,
        })
    );
    let byte_port = negotiate_endpoint(
        stream,
        plan,
        key,
        16,
        &request,
        Duration::from_secs(10),
    )?;
    log(sid, &format!("bytes 端口 {byte_port}"));

    let mut byte_key = [0u8; 32];
    let mut rng = OsRng;
    rng.fill_bytes(&mut byte_key);
    let names: Vec<String> = plan
        .files
        .iter()
        .map(|file| file.name.clone())
        .collect();
    let byte_conn = connect_media(plan.ip, byte_port)?;
    let mut byte_stream = bytes::open_byte_channel(
        byte_conn,
        *key,
        byte_key,
        plan.identity.device_id.clone(),
    )?;

    let mut file_key = [0u8; 32];
    rng.fill_bytes(&mut file_key);
    let request = format!(
        "{}\0",
        serde_json::json!({
            "MY_CHANNEL_ID": 1,
            "MY_IP": local_ip.to_string(),
            "DEVICE_ID": plan.identity.device_id,
            "CODE": 1538,
            "API_VERSION": 2,
            "BUSINESS_TYPE": 3,
            "STREAM_TYPE": 255,
            "CHANNEL_TYPE": 1,
            "UDP_CONN_TYPE": 1,
            "BUS_NAME": "IShareReceiverFileSession",
            "CLIENT_BUS_NAME": "IShareSenderFileSession",
            "PKG_NAME": "ohos.InterConnection.iShare",
            "SESSION_KEY": STANDARD.encode(file_key),
            "TRANS_CAPABILITY": 0,
            "UDP_CHANNEL_CAPABILITY": 0,
            "ROUTE_TYPE": 2,
        })
    );
    let file_port = negotiate_endpoint(
        stream,
        plan,
        key,
        17,
        &request,
        Duration::from_secs(10),
    )?;
    log(sid, &format!("文件端口 {file_port}"));

    let file_conn = connect_media(plan.ip, file_port)?;
    let file_stream = dfile::open_file_transport(file_conn, sid)?;
    // 参考实现：文件通道与 DFile Settings 就绪后再发预览，手机会给
    // 目标文件注册保存回调；提前发会导致 file name fail / 保存失败。
    bytes::send_preview(
        &mut byte_stream,
        *key,
        byte_key,
        plan.identity.device_hash,
        &names,
    )?;
    log(sid, "bytes 预览已确认");

    let stop = Arc::new(AtomicBool::new(false));
    let control_stream = stream
        .try_clone()
        .map_err(|e| format!("克隆控制通道失败：{e}"))?;
    spawn_control_reader(
        control_stream,
        *key,
        plan.cancelled.clone(),
        stop.clone(),
        sid.clone(),
    );

    let result = dfile::send_file_channel(
        file_stream,
        dfile::SendFileCtx {
            session_id: sid.clone(),
            files: plan
                .files
                .iter()
                .map(|file| dfile::SendFile {
                    path: file.path.clone(),
                    name: file.name.clone(),
                    size: file.size,
                })
                .collect(),
            file_key,
            cancelled: plan.cancelled.clone(),
        },
    );
    stop.store(true, Ordering::SeqCst);
    result
}

fn send_meta_node(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
) -> Result<(), String> {
    let meta = format!(
        "{}\0",
        serde_json::json!({
            "DEVICE_NAME": state::probe_context()
                .map(|ctx| ctx.alias)
                .unwrap_or_else(|| "Vexto".to_string()),
            "DEVICE_TYPE_ID": 12,
            "META_NODE_ID": plan.identity.meta_node_id,
            "FLAG": 100,
        })
    );
    let mut seq = 0u64;
    control::send_m21(
        stream,
        &mut seq,
        session_key,
        0xFFFF0002,
        5,
        0,
        0,
        meta.as_bytes(),
    )?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 21 {
            continue;
        }
        let Ok((inner, plain)) = control::open_m21(&payload, session_key) else {
            continue;
        };
        if inner.magic == 0xFFFF0002 && inner.module == 5 {
            let _ = control::send_m21(
                stream,
                &mut seq,
                session_key,
                0xFFFF0002,
                5,
                0,
                0,
                meta.as_bytes(),
            );
            let _ = control::send_m21(
                stream,
                &mut seq,
                session_key,
                0xFFFF0008,
                5,
                inner.seq,
                0,
                b"META_DEVICE_INFO_ACK\0",
            );
        }
        if inner.magic == 0xFFFF0008 {
            crate::dlog::dlog(&format!(
                "huawei-send[{}] META_ACK {}",
                plan.session_id,
                String::from_utf8_lossy(trim_nul(&plain))
            ));
            return Ok(());
        }
    }
    Err("等待 MetaNode ACK 超时".to_string())
}

fn negotiate_endpoint(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
    module: u32,
    request: &str,
    timeout: Duration,
) -> Result<u16, String> {
    let mut seq = 0u64;
    let mut rng = OsRng;
    let inner_seq = rng.next_u64();
    control::send_m21(
        stream,
        &mut seq,
        session_key,
        0xFFFF0004,
        module,
        inner_seq,
        0,
        request.as_bytes(),
    )?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 21 {
            continue;
        }
        let Ok((inner, plain)) = control::open_m21(&payload, session_key) else {
            continue;
        };
        if inner.magic != 0xFFFF0004 || inner.module != module {
            continue;
        }
        let value: serde_json::Value = serde_json::from_slice(trim_nul(&plain))
            .map_err(|e| format!("module{module} 应答 JSON 无效：{e}"))?;
        let port = value
            .get("P2P_PORT")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        if !(1..=u16::MAX as u64).contains(&port) {
            return Err(format!("module{module} 应答缺少有效端口：{value}"));
        }
        crate::dlog::dlog(&format!(
            "huawei-send[{}] module{module} 应答 {}",
            plan.session_id,
            String::from_utf8_lossy(trim_nul(&plain))
        ));
        return Ok(port as u16);
    }
    Err(format!("等待 module{module} 端口超时"))
}

fn connect_media(ip: IpAddr, port: u16) -> Result<TcpStream, String> {
    let stream = TcpStream::connect_timeout(&SocketAddr::new(ip, port), CONNECT_TIMEOUT)
        .map_err(|e| format!("连接媒体端口 {ip}:{port} 失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(90)));
    Ok(stream)
}

fn spawn_control_reader(
    mut stream: TcpStream,
    session_key: [u8; 32],
    cancelled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    session_id: String,
) {
    let _ = std::thread::Builder::new()
        .name("vexto-huawei-send-ctl".to_string())
        .spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            while !stop.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) {
                match control::read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok((header, payload)) => {
                        if header.module != 9 {
                            continue;
                        }
                        let Ok(envelope) = control::parse_envelope(&payload) else {
                            continue;
                        };
                        if envelope.mode != 2 {
                            continue;
                        }
                        let Ok(plain) =
                            control::open_mode2(&envelope.meta, &envelope.cipher, &session_key)
                        else {
                            continue;
                        };
                        let Ok((command, fields)) = control::split_command(&plain) else {
                            continue;
                        };
                        if command == 2
                            || command == 12
                            || control::is_peer_cancel(&fields)
                        {
                            log(&session_id, &format!("手机发送控制命令 {command}，取消发送"));
                            cancelled.store(true, Ordering::SeqCst);
                        }
                    }
                    Err(e) if is_timeout_error(&e) => continue,
                    Err(_) => break,
                }
            }
        });
}

fn trim_nul(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    &bytes[..end]
}

fn is_timeout_error(error: &str) -> bool {
    error.contains("timed out") || error.contains("10060") || error.contains("10035")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn authenticate(stream: &mut TcpStream, plan: &SendPlan) -> Result<Auth, String> {
    let sid = &plan.session_id;
    let hash = plan.identity.device_hash;
    let opening = control::build_send_opening(&plan.identity);
    control::write_frame(stream, 8, 1, 0, &opening)?;
    log(sid, "opening 已发送");

    // 参考实现先等 opening 应答，再发能力请求；提前发会被手机忽略。
    wait_for_module(stream, plan, 8, Duration::from_secs(10))?;
    log(sid, "收到 opening 应答");

    let capability_fields = tlv::encode(&[
        Tlv {
            tag: 1,
            value: b"1".to_vec(),
        },
        Tlv {
            tag: 2,
            value: b"1.0.0".to_vec(),
        },
        Tlv {
            tag: 3,
            value: b"10.0".to_vec(),
        },
        Tlv {
            tag: 4,
            value: b"x86_64".to_vec(),
        },
    ]);
    let capability_request = tlv::encode(&[Tlv {
        tag: 2,
        value: capability_fields,
    }]);
    control::write_frame(
        stream,
        9,
        2,
        0,
        &control::build_envelope(&hash, 0, &capability_request),
    )?;

    let mut secure_version = 0u8;
    let mut phone_public: Option<Vec<u8>> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 9 {
            continue;
        }
        let envelope = control::parse_envelope(&payload)?;
        if envelope.mode != 0 {
            continue;
        }
        let outer = tlv::parse(&envelope.body)?;
        if tlv::get(&outer, 2).is_some() {
            reply_capability(stream, &hash)?;
            continue;
        }
        if let Some(inner_raw) = tlv::get(&outer, 3) {
            if let Ok(inner) = tlv::parse(inner_raw) {
                secure_version = parse_u8(tlv::get(&inner, 1).unwrap_or(&[]));
            }
            break;
        }
        if let Some(key) = extract_phone_key(&envelope.body) {
            phone_public = Some(key);
            break;
        }
    }
    log(sid, &format!("能力协商完成，secure_version={secure_version}"));

    if phone_public.is_none() {
        let our = control::public_key_body(1, &plan.identity.pub_spki_der);
        control::write_frame(
            stream,
            9,
            3,
            0,
            &control::build_envelope(&hash, 0, &our),
        )?;
        log(sid, "本机公钥已发送");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if plan.cancelled.load(Ordering::Relaxed) {
                return Err("已取消".to_string());
            }
            let Some((header, payload)) = read_frame_or_timeout(stream)? else {
                continue;
            };
            if header.module != 9 {
                continue;
            }
            let envelope = control::parse_envelope(&payload)?;
            if envelope.mode != 0 {
                continue;
            }
            let outer = tlv::parse(&envelope.body)?;
            if tlv::get(&outer, 2).is_some() {
                reply_capability(stream, &hash)?;
                continue;
            }
            if let Some(key) = extract_phone_key(&envelope.body) {
                phone_public = Some(key);
                break;
            }
        }
    }

    let Some(phone_public) = phone_public else {
        return Err("认证超时：没有收到手机公钥".to_string());
    };
    let phone_public = phone_public.as_slice();
    log(
        sid,
        &format!(
            "手机公钥 {}B，secure_version={secure_version}",
            phone_public.len()
        ),
    );

    let mut rng = OsRng;
    let mut challenge_nonce = [0u8; 16];
    let mut challenge_key = [0u8; 32];
    rng.fill_bytes(&mut challenge_nonce);
    rng.fill_bytes(&mut challenge_key);

    let mut challenge_material = Vec::with_capacity(48);
    challenge_material.extend_from_slice(&challenge_nonce);
    challenge_material.extend_from_slice(&challenge_key);
    let challenge_plain = tlv::encode(&[Tlv {
        tag: 6,
        value: tlv::encode(&[Tlv {
            tag: 3,
            value: challenge_material,
        }]),
    }]);
    let rsa_cipher =
        plan.identity
            .encrypt_to_peer(phone_public, &challenge_plain, secure_version)?;
    let mut meta_bytes = [0u8; 8];
    rng.fill_bytes(&mut meta_bytes);
    let meta = tlv::encode(&[Tlv {
        tag: 1,
        value: meta_bytes.to_vec(),
    }]);
    control::write_frame(
        stream,
        9,
        4,
        0,
        &control::build_challenge(&hash, &meta, &rsa_cipher),
    )?;
    log(sid, "挑战已发送");

    let reply_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < reply_deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 9 {
            continue;
        }
        let envelope = control::parse_envelope(&payload)?;
        if envelope.mode != 3 {
            continue;
        }
        let plain = plan
            .identity
            .decrypt_session_key(&envelope.cipher, secure_version)?;
        let outer = tlv::parse(&plain)?;
        let inner_raw = tlv::get(&outer, 6).ok_or("会话密钥应答缺少 TLV6")?;
        let inner = tlv::parse(inner_raw)?;
        let sealed = tlv::get(&inner, 4).ok_or("会话密钥应答缺少 TLV4")?;
        let session_plain = crypto::open_session_any(&challenge_key, &challenge_nonce, sealed)
            .or_else(|_| crypto::open_control(&challenge_key, &challenge_nonce, sealed))
            .map_err(|e| format!("会话密钥解密失败：{e}"))?;
        if session_plain.len() != 32 {
            return Err(format!("会话密钥长度异常：{}", session_plain.len()));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&session_plain);
        return Ok(Auth {
            session_key: key,
            secure_version,
        });
    }
    Err("认证超时：没有收到会话密钥".to_string())
}

fn wait_for_module(
    stream: &mut TcpStream,
    plan: &SendPlan,
    module: u32,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, _payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module == module {
            return Ok(());
        }
    }
    Err(format!("等待手机 module {module} 超时"))
}

fn reply_capability(stream: &mut TcpStream, hash: &[u8; 16]) -> Result<(), String> {
    let capability = tlv::encode(&[Tlv {
        tag: 3,
        value: tlv::encode(&[Tlv {
            tag: 1,
            value: Vec::new(),
        }]),
    }]);
    control::write_frame(
        stream,
        9,
        0,
        0,
        &control::build_envelope(hash, 0, &capability),
    )
}

fn extract_phone_key(body: &[u8]) -> Option<Vec<u8>> {
    let outer = tlv::parse(body).ok()?;
    let inner_raw = tlv::get(&outer, 6)?;
    let inner = tlv::parse(inner_raw).ok()?;
    for tag in [1u64, 2] {
        if let Some(key) = tlv::get(&inner, tag) {
            if !key.is_empty() && rsa::RsaPublicKey::from_public_key_der(key).is_ok() {
                return Some(key.to_vec());
            }
        }
    }
    None
}

fn parse_u8(value: &[u8]) -> u8 {
    if value.is_empty() {
        return 0;
    }
    if let Ok(text) = std::str::from_utf8(value) {
        if let Ok(number) = text.trim().parse::<u8>() {
            return number;
        }
    }
    let mut pos = 0usize;
    tlv::read_varint(value, &mut pos).unwrap_or(0) as u8
}

fn send_offer(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
    _secure_version: &u8,
    seq: &mut u64,
) -> Result<(), String> {
    let mut extensions: HashMap<String, u64> = HashMap::new();
    let mut all_images = true;
    for file in &plan.files {
        let ext = file
            .path
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if !is_image_extension(ext.trim_start_matches('.')) {
            all_images = false;
        }
        *extensions.entry(ext).or_insert(0) += 1;
    }
    let offer = Offer {
        send_type: if all_images { 1 } else { 3 },
        display_name: state::probe_context()
            .map(|ctx| ctx.alias)
            .unwrap_or_else(|| "Vexto".to_string()),
        count: plan.files.len() as u64,
        total_bytes: plan.files.iter().map(|file| file.size).sum(),
        file_count: plan.files.len() as u64,
        extensions: serde_json::to_string(&extensions).unwrap_or_default(),
    };
    control::send_control(
        stream,
        &plan.identity.device_hash,
        session_key,
        seq,
        7,
        control::build_offer(&offer),
    )
}

fn is_image_extension(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" | "tif" | "tiff"
    )
}

fn wait_for_confirm(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
) -> Result<(), String> {
    let deadline = Instant::now() + CONFIRM_DEADLINE;
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 9 {
            log(&plan.session_id, &format!("确认阶段忽略 module {} 帧", header.module));
            continue;
        }
        let envelope = control::parse_envelope(&payload)?;
        if envelope.mode != 2 {
            continue;
        }
        let plain = control::open_mode2(&envelope.meta, &envelope.cipher, session_key)?;
        let (command, fields) = control::split_command(&plain)?;
        match command {
            1 => {
                let value = tlv::get(&fields, 1)
                    .map(|value| String::from_utf8_lossy(value).to_ascii_lowercase())
                    .unwrap_or_default();
                if value.contains("user_confirm") {
                    return Ok(());
                }
                if value.contains("user_reject") || control::is_peer_cancel(&fields) {
                    return Err("手机拒绝了本次发送".to_string());
                }
            }
            2 => return Err("手机取消了发送".to_string()),
            12 => return Err("手机取消了发送".to_string()),
            other => log(
                &plan.session_id,
                &format!("确认阶段忽略控制命令 {other}"),
            ),
        }
    }
    Err("等待手机确认超时".to_string())
}

fn send_cmd4(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
    seq: &mut u64,
    local_ip: IpAddr,
) -> Result<(), String> {
    control::send_control(
        stream,
        &plan.identity.device_hash,
        session_key,
        seq,
        4,
        vec![
            Tlv {
                tag: 1,
                value: Vec::new(),
            },
            Tlv {
                tag: 2,
                value: Vec::new(),
            },
            Tlv {
                tag: 3,
                value: b"true".to_vec(),
            },
            Tlv {
                tag: 4,
                value: local_ip.to_string().into_bytes(),
            },
        ],
    )
}

fn send_cmd10(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
    seq: &mut u64,
    local_ip: IpAddr,
) -> Result<(), String> {
    control::send_control(
        stream,
        &plan.identity.device_hash,
        session_key,
        seq,
        10,
        vec![Tlv {
            tag: 1,
            value: local_ip.to_string().into_bytes(),
        }],
    )
}

fn wait_for_command(
    stream: &mut TcpStream,
    plan: &SendPlan,
    session_key: &[u8; 32],
    _seq: &mut u64,
    wanted: u64,
    timeout: Duration,
) -> Result<Vec<Tlv>, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if plan.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let Some((header, payload)) = read_frame_or_timeout(stream)? else {
            continue;
        };
        if header.module != 9 {
            continue;
        }
        let envelope = control::parse_envelope(&payload)?;
        if envelope.mode != 2 {
            continue;
        }
        let plain = control::open_mode2(&envelope.meta, &envelope.cipher, session_key)?;
        let (command, fields) = control::split_command(&plain)?;
        if command == wanted {
            return Ok(fields);
        }
        if command == 2 || command == 12 || control::is_peer_cancel(&fields) {
            return Err("手机取消了发送".to_string());
        }
        log(
            &plan.session_id,
            &format!("等待 cmd{wanted} 时收到 cmd{command}"),
        );
    }
    Err(format!("等待手机 cmd{wanted} 超时"))
}

fn read_frame_or_timeout(stream: &mut TcpStream) -> Result<Option<(Header, Vec<u8>)>, String> {
    match control::read_frame(stream, MAX_FRAME_BYTES) {
        Ok(frame) => Ok(Some(frame)),
        Err(error)
            if error.contains("timed out")
                || error.contains("10060")
                || error.contains("10035") =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn emit_progress(
    session_id: &str,
    status: &str,
    bytes: u64,
    total: u64,
    message: Option<String>,
    session_level: bool,
) {
    emit(TransferEvent::Progress {
        view: ProgressView {
            session_id: session_id.to_string(),
            direction: "send".to_string(),
            file_name: String::new(),
            bytes,
            total,
            speed_bps: None,
            status: status.to_string(),
            message,
            session_level,
        },
    });
}

fn log(session_id: &str, message: &str) {
    crate::dlog::dlog(&format!("huawei-send[{session_id}] {message}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_rejects_empty_and_directory() {
        assert!(preflight(&[]).is_err());

        let dir = std::env::temp_dir();
        assert!(preflight(std::slice::from_ref(&dir)).is_err());
    }

    #[test]
    fn image_extension_classification() {
        assert!(is_image_extension("jpg"));
        assert!(is_image_extension("heic"));
        assert!(!is_image_extension("pdf"));
        assert!(!is_image_extension(""));
    }

    #[test]
    fn offer_builder_roundtrips_with_parser() {
        let offer = Offer {
            send_type: 3,
            display_name: "Vexto".into(),
            count: 2,
            total_bytes: 1234,
            file_count: 2,
            extensions: r#"{"jpg":2}"#.into(),
        };
        let fields = control::build_offer(&offer);
        let parsed = control::parse_offer(&fields).unwrap();
        assert_eq!(parsed, offer);
    }

    #[test]
    fn resolve_target_rejects_unknown_device() {
        assert!(resolve_target("hw:does-not-exist").is_err());
    }
}
