//! 华为分享控制通道（TCP）：SoftBus 认证、offer 确认与控制命令。
//!
//! clean-room：按协议事实独立实现。帧序（PC 为接收方）：
//! 手机 M8 opening → PC ACK；手机能力请求 → PC 能力响应；手机公钥 → PC 公钥；
//! 手机 M9 mode3 OAEP 挑战 → PC 回 AES-GCM 包裹的 32B 会话密钥；
//! 手机 M9 mode2 offer → PC 确认卡 → user_confirm；随后 cmd4/5、cmd10/10。

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rsa::pkcs8::DecodePublicKey;
use rsa::rand_core::{OsRng, RngCore};
use rsa::RsaPublicKey;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::transfer::backend::{ActiveFile, ActiveTransfer, IncomingFile, IncomingRequest};
use crate::transfer::events::{emit, ProgressView, TransferEvent};

use super::{bytes, crypto, dfile};
use super::identity::HwIdentity;
use super::softbus::{self, Header};
use super::state;
use super::tlv::{self, Tlv};

pub const MAX_FRAME_BYTES: u32 = 2 * 1024 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(8);
const AUTH_DEADLINE: Duration = Duration::from_secs(24);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(45);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct ControlCtx {
    pub identity: Arc<HwIdentity>,
    pub alias: String,
    pub tcp_port: u16,
    pub auto_accept: bool,
    pub receive_dir: PathBuf,
}

/// 一次 offer 的结构（TLV tag 按协议事实）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// 1 = 纯照片，3 = 文件。
    pub send_type: u64,
    pub display_name: String,
    pub count: u64,
    pub total_bytes: u64,
    pub file_count: u64,
    pub extensions: String,
}

/// SoftBus 的 24 字节头 + payload。
pub fn read_frame(stream: &mut TcpStream, max_len: u32) -> Result<(Header, Vec<u8>), String> {
    let mut header_buf = [0u8; softbus::HEADER_LEN];
    stream
        .read_exact(&mut header_buf)
        .map_err(|e| format!("读取 SoftBus 头失败：{e}"))?;
    let header = Header::decode(&header_buf)?;
    if header.len > max_len {
        return Err(format!(
            "SoftBus 帧过大：{} 字节（上限 {max_len}）",
            header.len
        ));
    }
    let mut payload = vec![0u8; header.len as usize];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("读取 SoftBus payload 失败：{e}"))?;
    Ok((header, payload))
}

pub fn write_frame(
    stream: &mut TcpStream,
    module: u32,
    seq: u64,
    flags: u32,
    payload: &[u8],
) -> Result<(), String> {
    if payload.len() > MAX_FRAME_BYTES as usize {
        return Err("SoftBus 发送帧过大".to_string());
    }
    let header = Header::new(module, seq, flags, payload.len() as u32);
    stream
        .write_all(&header.encode())
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| format!("写入 SoftBus 帧失败：{e}"))
}

// ---------- envelope ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// 0 = 明文能力/公钥，2 = 加密控制，3 = 挑战/会话密钥。
    pub mode: u64,
    pub extra: Vec<u8>,
    pub body: Vec<u8>,
    pub meta: Vec<u8>,
    pub cipher: Vec<u8>,
}

fn envelope_prefix(device_hash: &[u8; 16], mode: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(device_hash);
    tlv::write_varint(1, &mut out);
    tlv::write_varint(101, &mut out);
    tlv::write_varint(mode, &mut out);
    out
}

pub fn build_envelope(device_hash: &[u8; 16], mode: u64, body: &[u8]) -> Vec<u8> {
    let mut out = envelope_prefix(device_hash, mode);
    tlv::write_varint(0, &mut out); // extraLen
    tlv::write_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

pub fn build_challenge(device_hash: &[u8; 16], meta: &[u8], cipher: &[u8]) -> Vec<u8> {
    build_encrypted_frame(device_hash, 3, meta, cipher)
}

/// mode2/3 的加密帧：meta 段（含 nonce）与 cipher 段各自带 varint 长度。
pub fn build_encrypted_frame(
    device_hash: &[u8; 16],
    mode: u64,
    meta: &[u8],
    cipher: &[u8],
) -> Vec<u8> {
    let mut out = envelope_prefix(device_hash, mode);
    tlv::write_varint(meta.len() as u64, &mut out);
    out.extend_from_slice(meta);
    tlv::write_varint(cipher.len() as u64, &mut out);
    out.extend_from_slice(cipher);
    out
}

pub fn parse_envelope(buf: &[u8]) -> Result<Envelope, String> {
    if buf.len() < 19 {
        return Err("envelope 过短".to_string());
    }
    let mut pos = 16usize; // 前 16 字节是设备 hash 的大写 hex
    let version = tlv::read_varint(buf, &mut pos)?;
    if version != 1 {
        return Err(format!("envelope 版本 {version} 不支持"));
    }
    let protocol = tlv::read_varint(buf, &mut pos)?;
    if protocol != 101 {
        return Err(format!("envelope 协议 {protocol} 不支持"));
    }
    let mode = tlv::read_varint(buf, &mut pos)?;

    if mode == 2 || mode == 3 {
        let meta = take_section(buf, &mut pos, "meta")?;
        let cipher = take_section(buf, &mut pos, "cipher")?;
        Ok(Envelope {
            mode,
            extra: Vec::new(),
            body: Vec::new(),
            meta,
            cipher,
        })
    } else {
        let extra = take_section(buf, &mut pos, "extra")?;
        let body = take_section(buf, &mut pos, "body")?;
        Ok(Envelope {
            mode,
            extra,
            body,
            meta: Vec::new(),
            cipher: Vec::new(),
        })
    }
}

fn take_section(buf: &[u8], pos: &mut usize, name: &str) -> Result<Vec<u8>, String> {
    let len = tlv::read_varint(buf, pos)? as usize;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| format!("{name} 长度溢出"))?;
    if end > buf.len() {
        return Err(format!("{name} 被截断"));
    }
    let value = buf[*pos..end].to_vec();
    *pos = end;
    Ok(value)
}

// ---------- 控制命令 ----------

pub fn control_command(number: u64, fields: Vec<Tlv>) -> Vec<u8> {
    tlv::encode(&[Tlv {
        tag: number,
        value: tlv::encode(&fields),
    }])
}

pub(crate) fn open_mode2(
    meta: &[u8],
    ciphertext: &[u8],
    session_key: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let items = tlv::parse(meta)?;
    let nonce = tlv::get(&items, 1).ok_or("控制帧 meta 缺少 nonce")?;
    crypto::open_session_any(session_key, nonce, ciphertext)
}

pub(crate) fn send_control(
    stream: &mut TcpStream,
    device_hash: &[u8; 16],
    session_key: &[u8; 32],
    seq: &mut u64,
    command: u64,
    fields: Vec<Tlv>,
) -> Result<(), String> {
    let plain = control_command(command, fields);
    let mut rng = OsRng;
    let mut nonce = [0u8; 16];
    rng.fill_bytes(&mut nonce);
    let ciphertext = crypto::seal_control(session_key, &nonce, &plain)?;
    let meta = tlv::encode(&[Tlv {
        tag: 1,
        value: nonce.to_vec(),
    }]);
    let envelope = build_encrypted_frame(device_hash, 2, &meta, &ciphertext);
    write_frame(stream, 9, *seq, 0, &envelope)?;
    *seq = seq.wrapping_add(1);
    Ok(())
}

/// 供 bytes 通道组装 previewOK 的内层 M9 mode2 envelope。
pub(crate) fn build_mode2_envelope(
    device_hash: &[u8; 16],
    session_key: &[u8; 32],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let mut rng = OsRng;
    let mut nonce = [0u8; 16];
    rng.fill_bytes(&mut nonce);
    let ciphertext = crypto::seal_control(session_key, &nonce, plaintext)?;
    let meta = tlv::encode(&[Tlv {
        tag: 1,
        value: nonce.to_vec(),
    }]);
    Ok(build_encrypted_frame(
        device_hash,
        2,
        &meta,
        &ciphertext,
    ))
}

pub(crate) fn split_command(plain: &[u8]) -> Result<(u64, Vec<Tlv>), String> {
    let outer = tlv::parse(plain)?;
    let command = outer.first().ok_or("控制命令为空")?;
    let fields = tlv::parse(&command.value)?;
    Ok((command.tag, fields))
}

pub(crate) fn is_peer_cancel(fields: &[Tlv]) -> bool {
    let Some(raw) = tlv::get(fields, 1) else {
        return false;
    };
    let Ok(inner) = tlv::parse(raw) else {
        return false;
    };
    inner.iter().any(|item| {
        matches!(item.tag, 2 | 3)
            && String::from_utf8_lossy(&item.value)
                .to_ascii_lowercase()
                .contains("cancel")
    })
}

// ---------- module21：MetaNode / 端点协商 ----------

struct MediaCtx {
    session_id: String,
    peer_name: String,
    peer_ip: IpAddr,
    local_ip: IpAddr,
    session_key: [u8; 32],
    device_id: String,
    device_hash: [u8; 16],
    receive_dir: PathBuf,
    control_port: u16,
    cancelled: Arc<AtomicBool>,
}

fn trim_nul_bytes(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    &bytes[..end]
}

pub(crate) fn open_m21(payload: &[u8], session_key: &[u8; 32]) -> Result<(Header, Vec<u8>), String> {
    if payload.len() < softbus::HEADER_LEN + 8 + 16 {
        return Err("module21 帧过短".to_string());
    }
    let inner = Header::decode_any(&payload[..softbus::HEADER_LEN])?;
    let end = softbus::HEADER_LEN
        .checked_add(inner.len as usize)
        .ok_or("module21 长度溢出")?;
    if end > payload.len() {
        return Err("module21 内层帧被截断".to_string());
    }
    let (_, plain) =
        crypto::open_session_try(session_key, &payload[softbus::HEADER_LEN..end])?;
    Ok((inner, plain))
}

pub(crate) fn build_m21(
    session_key: &[u8; 32],
    magic: u32,
    module: u32,
    inner_seq: u64,
    flags: u32,
    plain: &[u8],
) -> Result<Vec<u8>, String> {
    let mut rng = OsRng;
    let mut nonce = [0u8; 12];
    rng.fill_bytes(&mut nonce);
    let ciphertext = crypto::seal_session(session_key, &nonce, plain)?;
    let inner_len = nonce.len() + ciphertext.len();
    let inner = Header {
        magic,
        module,
        seq: inner_seq,
        flags,
        len: inner_len as u32,
    };
    let mut body = Vec::with_capacity(softbus::HEADER_LEN + inner_len);
    body.extend_from_slice(&inner.encode());
    body.extend_from_slice(&nonce);
    body.extend_from_slice(&ciphertext);
    let outer = Header::new(21, 0, 0, body.len() as u32);
    let mut out = Vec::with_capacity(softbus::HEADER_LEN + body.len());
    out.extend_from_slice(&outer.encode());
    out.extend_from_slice(&body);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn send_m21(
    stream: &mut TcpStream,
    seq: &mut u64,
    session_key: &[u8; 32],
    magic: u32,
    module: u32,
    inner_seq: u64,
    flags: u32,
    plain: &[u8],
) -> Result<(), String> {
    // `build_m21` 已经包含外层 24B SoftBus 头，不能再走 write_frame 包一层。
    let bytes = build_m21(session_key, magic, module, inner_seq, flags, plain)?;
    let _ = seq;
    stream
        .write_all(&bytes)
        .map_err(|e| format!("写入 module21 帧失败：{e}"))
}

fn bind_endpoint(control_port: u16) -> Result<(TcpListener, u16), String> {
    for port in 38790..=38819 {
        if port == control_port {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("0.0.0.0", port)) {
            return Ok((listener, port));
        }
    }
    let listener = TcpListener::bind(("0.0.0.0", 0))
        .map_err(|e| format!("端点端口绑定失败：{e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取端点端口失败：{e}"))?
        .port();
    Ok((listener, port))
}

fn spawn_endpoint<F>(listener: TcpListener, expected: IpAddr, handler: F)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let _ = std::thread::Builder::new()
        .name("vexto-huawei-endpoint".to_string())
        .spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        if peer.ip() != expected {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nonblocking(false);
                        handler(stream);
                        return;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => return,
                }
            }
        });
}

fn handle_meta_info(
    stream: &mut TcpStream,
    seq: &mut u64,
    session_key: &[u8; 32],
    inner: &Header,
    plain: &[u8],
    ctx: &ControlCtx,
) -> Result<(), String> {
    let value: Value = serde_json::from_slice(trim_nul_bytes(plain))
        .map_err(|e| format!("MetaNode JSON 解析失败：{e}"))?;
    crate::dlog::dlog(&format!(
        "huawei: MetaNode info {} type={} seq={}",
        value
            .get("DEVICE_NAME")
            .and_then(Value::as_str)
            .unwrap_or(""),
        value
            .get("DEVICE_TYPE_ID")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        inner.seq
    ));
    let our_meta = format!(
        "{}\0",
        json!({
            "DEVICE_NAME": ctx.alias,
            "DEVICE_TYPE_ID": 12,
            "META_NODE_ID": ctx.identity.meta_node_id,
            "FLAG": 100,
        })
    );
    send_m21(
        stream,
        seq,
        session_key,
        0xFFFF0002,
        5,
        0,
        0,
        our_meta.as_bytes(),
    )?;
    // 参考实现：META_ACK 的 inner seq 沿用来帧 seq。
    send_m21(
        stream,
        seq,
        session_key,
        0xFFFF0008,
        5,
        inner.seq,
        0,
        b"META_DEVICE_INFO_ACK\0",
    )
}

fn handle_byte_endpoint(
    stream: &mut TcpStream,
    seq: &mut u64,
    session_key: &[u8; 32],
    inner: &Header,
    plain: &[u8],
    media: &MediaCtx,
) -> Result<(), String> {
    let value: Value = serde_json::from_slice(trim_nul_bytes(plain))
        .map_err(|e| format!("module16 JSON 解析失败：{e}"))?;
    crate::dlog::dlog(&format!(
        "huawei: module16 请求 CODE={} P2P_PORT={} seq={}",
        value.get("CODE").and_then(Value::as_u64).unwrap_or(0),
        value.get("P2P_PORT").and_then(Value::as_u64).unwrap_or(0),
        inner.seq
    ));
    let (listener, port) = bind_endpoint(media.control_port)?;
    let key = media.session_key;
    let device_id = media.device_id.clone();
    let device_hash = media.device_hash;
    let peer_ip = media.peer_ip;
    spawn_endpoint(listener, peer_ip, move |s| {
        if let Err(e) = bytes::receive_byte_channel(s, key, device_id, device_hash) {
            crate::dlog::dlog(&format!("huawei: bytes 通道结束：{e}"));
        }
    });
    let reply = format!(
        "{}\0",
        json!({
            "CODE": 3,
            "P2P_IP": media.local_ip.to_string(),
            "P2P_PORT": port,
            "PROTOCOL_TYPE": 4,
        })
    );
    send_m21(
        stream,
        seq,
        session_key,
        0xFFFF0004,
        16,
        inner.seq,
        1,
        reply.as_bytes(),
    )
}

fn handle_file_endpoint(
    stream: &mut TcpStream,
    seq: &mut u64,
    session_key: &[u8; 32],
    inner: &Header,
    plain: &[u8],
    media: &MediaCtx,
) -> Result<(), String> {
    let value: Value = serde_json::from_slice(trim_nul_bytes(plain))
        .map_err(|e| format!("module17 JSON 解析失败：{e}"))?;
    crate::dlog::dlog(&format!(
        "huawei: module17 请求 CODE={} seq={}",
        value.get("CODE").and_then(Value::as_u64).unwrap_or(0),
        inner.seq
    ));
    let key_text = value
        .get("SESSION_KEY")
        .and_then(Value::as_str)
        .ok_or("module17 缺少 SESSION_KEY")?;
    let raw = STANDARD
        .decode(key_text)
        .map_err(|e| format!("file_key base64 解码失败：{e}"))?;
    let file_key: [u8; 32] = raw
        .as_slice()
        .try_into()
        .map_err(|_| format!("file_key 长度不是 32：{}", raw.len()))?;

    let (listener, port) = bind_endpoint(media.control_port)?;
    let ctx = dfile::FileSessionCtx {
        session_id: media.session_id.clone(),
        peer: media.peer_name.clone(),
        dir: media.receive_dir.clone(),
        cancelled: media.cancelled.clone(),
    };
    let peer_ip = media.peer_ip;
    spawn_endpoint(listener, peer_ip, move |s| {
        if let Err(e) = dfile::receive_file_channel(s, file_key, ctx) {
            crate::dlog::dlog(&format!("huawei: 文件通道结束：{e}"));
        }
    });
    let reply = format!(
        "{}\0",
        json!({
            "MY_CHANNEL_ID": 1,
            "P2P_PORT": port,
            "MY_IP": media.local_ip.to_string(),
            "CODE": 1538,
            "STREAM_TYPE": 255,
            "BUSINESS_TYPE": 3,
            "API_VERSION": 0,
        })
    );
    send_m21(
        stream,
        seq,
        session_key,
        0xFFFF0004,
        17,
        inner.seq,
        1,
        reply.as_bytes(),
    )
}

// ---------- offer / 预览 ----------

pub fn parse_offer(items: &[Tlv]) -> Option<Offer> {
    let send_type = tlv_u64(items, 1)?;
    let display_name = tlv_str(items, 2).unwrap_or_default();
    let count = tlv_u64(items, 3).unwrap_or(0);
    let total_bytes = tlv_u64(items, 4).unwrap_or(0);
    let file_count = tlv_u64(items, 6).unwrap_or(count);
    let extensions = tlv_str(items, 7).unwrap_or_default();
    Some(Offer {
        send_type,
        display_name,
        count,
        total_bytes,
        file_count,
        extensions,
    })
}

/// 发送方向的 cmd7 offer；字段按协议事实全部是 UTF-8 文本。
pub(crate) fn build_offer(offer: &Offer) -> Vec<Tlv> {
    vec![
        Tlv {
            tag: 1,
            value: offer.send_type.to_string().into_bytes(),
        },
        Tlv {
            tag: 2,
            value: offer.display_name.as_bytes().to_vec(),
        },
        Tlv {
            tag: 3,
            value: offer.count.to_string().into_bytes(),
        },
        Tlv {
            tag: 4,
            value: offer.total_bytes.to_string().into_bytes(),
        },
        Tlv {
            tag: 5,
            value: b"0".to_vec(),
        },
        Tlv {
            tag: 6,
            value: offer.file_count.to_string().into_bytes(),
        },
        Tlv {
            tag: 7,
            value: offer.extensions.as_bytes().to_vec(),
        },
        Tlv {
            tag: 16,
            value: b"0".to_vec(),
        },
    ]
}

/// 预览命令 tag 11：文件名用 `|` 连接。
pub fn parse_preview_names(items: &[Tlv]) -> Vec<String> {
    let Some(raw) = tlv::get(items, 11) else {
        return Vec::new();
    };
    String::from_utf8_lossy(raw)
        .split('|')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .take(256)
        .collect()
}

/// 把 offer 与可选的预览文件名映射成前端确认卡的数据形状。
pub fn incoming_from_offer(
    session_id: &str,
    peer: SocketAddr,
    fallback_name: &str,
    offer: &Offer,
    preview_names: &[String],
) -> IncomingRequest {
    let sender_alias = if offer.display_name.trim().is_empty() {
        fallback_name.to_string()
    } else {
        offer.display_name.clone()
    };
    let files: Vec<IncomingFile> = if preview_names.is_empty() {
        (0..offer.count.min(256))
            .map(|index| IncomingFile {
                id: index.to_string(),
                name: format!("file-{}", index + 1),
                size: 0,
            })
            .collect()
    } else {
        preview_names
            .iter()
            .enumerate()
            .map(|(index, name)| IncomingFile {
                id: index.to_string(),
                name: crate::transfer::sanitize::sanitize_filename(name),
                size: 0,
            })
            .collect()
    };
    IncomingRequest {
        session_id: session_id.to_string(),
        protocol: "huawei".to_string(),
        sender_alias,
        sender_ip: peer.ip().to_string(),
        sender_model: String::new(),
        sender_type: "mobile".to_string(),
        total_bytes: offer.total_bytes,
        files,
    }
}

fn tlv_u64(items: &[Tlv], tag: u64) -> Option<u64> {
    let value = tlv::get(items, tag)?;
    let mut pos = 0usize;
    if let Ok(number) = tlv::read_varint(value, &mut pos) {
        if pos == value.len() {
            return Some(number);
        }
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
}

fn tlv_str(items: &[Tlv], tag: u64) -> Option<String> {
    tlv::get(items, tag).map(|value| String::from_utf8_lossy(value).trim().to_string())
}

// ---------- 认证辅助 ----------

fn parse_json_payload(payload: &[u8]) -> Result<Value, String> {
    let end = payload
        .iter()
        .rposition(|byte| *byte != 0)
        .map(|index| index + 1)
        .unwrap_or(0);
    serde_json::from_slice(&payload[..end]).map_err(|e| format!("opening JSON 解析失败：{e}"))
}

/// 发起方 opening（发送方向）：seq=1、flags=0，DEVICE_ID 与 PEER_NETWORK_ID
/// 都是本机 protocol_v2 id，REQ_ID 固定 "0"（协议事实）。
pub(crate) fn build_send_opening(identity: &HwIdentity) -> Vec<u8> {
    let text = json!({
        "CODE": 4,
        "DEVICE_ID": identity.device_id,
        "PEER_NETWORK_ID": identity.device_id,
        "PKG_NAME": "ohos.InterConnection.iShare",
        "SRC_BUS_NAME": "IShareEcologyAuthSession",
        "DST_BUS_NAME": "IShareEcologyAuthSession",
        "REQ_ID": "0",
        "API_VERSION": 2,
        "MTU_SIZE": 39968,
        "ROUTE_TYPE": 2,
    })
    .to_string();
    let mut bytes = text.into_bytes();
    bytes.push(0);
    bytes
}

fn opening_ack(identity: &HwIdentity, phone_id: &str, req_id: &str) -> Vec<u8> {
    build_opening(identity, phone_id, req_id)
}

/// 发起方 opening（发送方向）与接收方 ACK 的字段形状相同，按协议事实复用。
pub(crate) fn build_opening(identity: &HwIdentity, peer_id: &str, req_id: &str) -> Vec<u8> {
    let text = json!({
        "CODE": 4,
        "DEVICE_ID": identity.device_id,
        "PEER_NETWORK_ID": peer_id,
        "API_VERSION": 2,
        "PKG_NAME": "ohos.InterConnection.iShare",
        "SRC_BUS_NAME": "IShareEcologyAuthSession",
        "DST_BUS_NAME": "IShareEcologyAuthSession",
        "REQ_ID": req_id,
        "MTU_SIZE": 39968,
        "ROUTE_TYPE": 2,
    })
    .to_string();
    let mut bytes = text.into_bytes();
    bytes.push(0);
    bytes
}

pub(crate) fn parse_capability(body: &[u8]) -> Result<u8, String> {
    let outer = tlv::parse(body)?;
    let inner_raw = tlv::get(&outer, 2).ok_or("能力请求缺少 TLV2")?;
    let inner = tlv::parse(inner_raw)?;
    let value = tlv::get(&inner, 1).unwrap_or(&[]);
    if let Ok(version) = String::from_utf8_lossy(value).trim().parse::<u8>() {
        return Ok(version);
    }
    let mut pos = 0usize;
    Ok(tlv::read_varint(value, &mut pos).unwrap_or(0) as u8)
}

pub(crate) fn public_key_body(tag: u64, der: &[u8]) -> Vec<u8> {
    tlv::encode(&[Tlv {
        tag: 6,
        value: tlv::encode(&[Tlv {
            tag,
            value: der.to_vec(),
        }]),
    }])
}

pub(crate) fn parse_public_key(body: &[u8], tag: u64) -> Result<Vec<u8>, String> {
    let outer = tlv::parse(body)?;
    let inner_raw = tlv::get(&outer, 6).ok_or("公钥帧缺少 TLV6")?;
    let inner = tlv::parse(inner_raw)?;
    let der = tlv::get(&inner, tag)
        .ok_or("公钥帧缺少 SPKI")?
        .to_vec();
    RsaPublicKey::from_public_key_der(&der).map_err(|e| format!("手机公钥无效：{e}"))?;
    Ok(der)
}

fn ensure_auth_time(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("认证超时".to_string())
    } else {
        Ok(())
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn emit_progress(
    session_id: &str,
    status: &str,
    bytes: u64,
    total: u64,
    message: Option<String>,
) {
    emit(TransferEvent::Progress {
        view: ProgressView {
            session_id: session_id.to_string(),
            direction: "recv".to_string(),
            file_name: String::new(),
            bytes,
            total,
            speed_bps: None,
            status: status.to_string(),
            message,
            session_level: true,
        },
    });
}

struct SessionGuard {
    session_id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        state::drop_pending(&self.session_id);
        state::unregister_session(&self.session_id);
    }
}

enum End {
    /// 文件线程已经把会话写成 done/failed/cancelled，控制通道正常收尾。
    Finished,
    Cancelled,
    Failed(String),
}

// ---------- 主流程 ----------

pub fn handle(mut stream: TcpStream, peer: SocketAddr, ctx: Arc<ControlCtx>) -> Result<(), String> {
    // 监听器是非阻塞的，accept 出来的 socket 在 Windows 上会继承该模式；
    // 会话线程按「阻塞 + 超时」工作，这里必须显式切回阻塞。
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("设置控制通道为阻塞模式失败：{e}"))?;
    stream
        .set_read_timeout(Some(FRAME_TIMEOUT))
        .map_err(|e| format!("设置控制通道超时失败：{e}"))?;
    stream
        .set_write_timeout(Some(FRAME_TIMEOUT))
        .map_err(|e| format!("设置控制通道写超时失败：{e}"))?;
    let auth_deadline = Instant::now() + AUTH_DEADLINE;
    let device_hash = ctx.identity.device_hash;

    // 1) 手机 M8 opening → PC ACK。
    let (header, payload) = read_frame(&mut stream, MAX_FRAME_BYTES)?;
    if header.module != 8 {
        return Err(format!("首帧不是 opening（module {}）", header.module));
    }
    let opening = parse_json_payload(&payload)?;
    let phone_id = opening
        .get("DEVICE_ID")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let req_id = opening
        .get("REQ_ID")
        .and_then(Value::as_str)
        .unwrap_or("0")
        .to_string();
    let ack = opening_ack(&ctx.identity, &phone_id, &req_id);
    write_frame(&mut stream, 8, 0, 1, &ack)?;

    // 2) 能力请求 → 能力响应（PC 报 secure_version=0）。
    ensure_auth_time(auth_deadline)?;
    let (_, payload) = read_frame(&mut stream, MAX_FRAME_BYTES)?;
    let envelope = parse_envelope(&payload)?;
    let secure_version = parse_capability(&envelope.body)?;
    let capability = tlv::encode(&[Tlv {
        tag: 3,
        value: tlv::encode(&[Tlv {
            tag: 1,
            value: Vec::new(),
        }]),
    }]);
    write_frame(
        &mut stream,
        9,
        0,
        0,
        &build_envelope(&device_hash, 0, &capability),
    )?;

    // 3) 手机公钥 → PC 公钥。
    ensure_auth_time(auth_deadline)?;
    let (_, payload) = read_frame(&mut stream, MAX_FRAME_BYTES)?;
    let envelope = parse_envelope(&payload)?;
    let phone_public = parse_public_key(&envelope.body, 1)?;
    let our_public = public_key_body(2, &ctx.identity.pub_spki_der);
    write_frame(
        &mut stream,
        9,
        0,
        0,
        &build_envelope(&device_hash, 0, &our_public),
    )?;

    // 4) OAEP 挑战 → 会话密钥确认。
    ensure_auth_time(auth_deadline)?;
    let (_, payload) = read_frame(&mut stream, MAX_FRAME_BYTES)?;
    let envelope = parse_envelope(&payload)?;
    if envelope.mode != 3 {
        return Err(format!("挑战帧 mode 不是 3：{}", envelope.mode));
    }
    crate::dlog::dlog(&format!(
        "huawei: challenge meta={} cipher={} secure={}",
        hex_bytes(&envelope.meta),
        envelope.cipher.len(),
        secure_version
    ));
    // 参考实现的流程：OAEP 明文 = TLV6{TLV3{48B 挑战材料}}；
    // 挑战材料 = 16B nonce + 32B AES key。PC 生成新的 32B 会话密钥，
    // 先用挑战的 AES key/nonce 保护它，再用手机公钥做 RSA-OAEP 发回。
    let plain = ctx
        .identity
        .decrypt_session_key(&envelope.cipher, secure_version)?;
    crate::dlog::dlog(&format!(
        "huawei: challenge plain={} len={}",
        hex_bytes(&plain[..plain.len().min(8)]),
        plain.len()
    ));
    let outer = tlv::parse(&plain)?;
    let inner_raw = tlv::get(&outer, 6).ok_or("挑战明文缺少 TLV6")?;
    let inner = tlv::parse(inner_raw)?;
    let challenge = tlv::get(&inner, 3).ok_or("挑战明文缺少 TLV3")?;
    if challenge.len() != 48 {
        return Err(format!("挑战材料长度异常：{}", challenge.len()));
    }
    let challenge_nonce = &challenge[..16];
    let challenge_key = &challenge[16..];
    let mut rng = OsRng;
    let mut session_key = [0u8; 32];
    rng.fill_bytes(&mut session_key);
    let encrypted = crypto::seal_control(challenge_key, challenge_nonce, &session_key)?;
    let confirm_payload = tlv::encode(&[Tlv {
        tag: 6,
        value: tlv::encode(&[Tlv {
            tag: 4,
            value: encrypted,
        }]),
    }]);
    let rsa_cipher =
        ctx.identity
            .encrypt_to_peer(&phone_public, &confirm_payload, secure_version)?;
    let mut meta_bytes = [0u8; 8];
    rng.fill_bytes(&mut meta_bytes);
    let meta_tlv = tlv::encode(&[Tlv {
        tag: 1,
        value: meta_bytes.to_vec(),
    }]);
    write_frame(
        &mut stream,
        9,
        0,
        0,
        &build_challenge(&device_hash, &meta_tlv, &rsa_cipher),
    )?;

    // 5) 手机 M9 mode2 offer。
    ensure_auth_time(auth_deadline)?;
    let (_, payload) = read_frame(&mut stream, MAX_FRAME_BYTES)?;
    let envelope = parse_envelope(&payload)?;
    if envelope.mode != 2 {
        return Err(format!("offer 帧 mode 不是 2：{}", envelope.mode));
    }
    let plain = open_mode2(&envelope.meta, &envelope.cipher, &session_key)?;
    let (command, fields) = split_command(&plain)?;
    if command != 7 {
        return Err(format!("认证后第一条命令不是 offer：{command}"));
    }
    let offer = parse_offer(&fields).ok_or("offer 字段缺失")?;

    let session_id = format!("hw-{}", Uuid::new_v4());
    let cancelled = state::register_session(&session_id);
    let _guard = SessionGuard {
        session_id: session_id.clone(),
    };
    let mut seq = 1u64;
    let view = incoming_from_offer(
        &session_id,
        peer,
        &peer.ip().to_string(),
        &offer,
        &[],
    );
    let total = offer.total_bytes;

    // 6) 本地确认（或自动接受）。
    let accepted = if ctx.auto_accept {
        true
    } else {
        let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
        state::add_pending(view.clone(), decision_tx);
        let wait_until = Instant::now() + CONFIRM_TIMEOUT;
        let mut decision = None;
        loop {
            if cancelled.load(Ordering::Relaxed) || Instant::now() >= wait_until {
                break;
            }
            match decision_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(value) => {
                    decision = Some(value);
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        state::drop_pending(&session_id);
        decision == Some(true)
    };

    if !accepted {
        let _ = send_control(
            &mut stream,
            &device_hash,
            &session_key,
            &mut seq,
            1,
            vec![Tlv {
                tag: 1,
                value: b"user_reject".to_vec(),
            }],
        );
        return Ok(());
    }

    send_control(
        &mut stream,
        &device_hash,
        &session_key,
        &mut seq,
        1,
        vec![Tlv {
            tag: 1,
            value: b"user_confirm".to_vec(),
        }],
    )?;
    state::upsert_active(ActiveTransfer {
        session_id: session_id.clone(),
        protocol: "huawei".to_string(),
        direction: "recv".to_string(),
        peer: view.sender_alias.clone(),
        status: "preparing".to_string(),
        message: None,
        bytes: 0,
        total,
        speed_bps: None,
        files: view
            .files
            .iter()
            .map(|file| ActiveFile {
                name: file.name.clone(),
                bytes: 0,
                total: 0,
                status: "active".to_string(),
                path: String::new(),
            })
            .collect(),
        recorded: false,
    });
    emit_progress(&session_id, "preparing", 0, total, None);

    // 7) 控制命令循环：cmd4/5、cmd10/10、module21 的 MetaNode / 端点协商。
    let local_ip = stream.local_addr().map(|addr| addr.ip()).unwrap_or_else(|_| peer.ip());
    let media = MediaCtx {
        session_id: session_id.clone(),
        peer_name: view.sender_alias.clone(),
        peer_ip: peer.ip(),
        local_ip,
        session_key,
        device_id: ctx.identity.device_id.clone(),
        device_hash,
        receive_dir: ctx.receive_dir.clone(),
        control_port: ctx.tcp_port,
        cancelled: cancelled.clone(),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let session_deadline = Instant::now() + SESSION_TIMEOUT;
    let mut saw_cmd10 = false;
    let end = loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = send_control(
                &mut stream,
                &device_hash,
                &session_key,
                &mut seq,
                1,
                vec![Tlv {
                    tag: 4,
                    value: b"receiverCancel".to_vec(),
                }],
            );
            break End::Cancelled;
        }
        if Instant::now() >= session_deadline {
            break End::Failed("会话超时".to_string());
        }
        let (header, payload) = match read_frame(&mut stream, MAX_FRAME_BYTES) {
            Ok(frame) => frame,
            Err(e) => {
                // 文件线程是独立线程；它写完会改 active 状态。控制通道的空闲
                // 超时不应打断正在进行的文件传输。
                let status = state::active_status(&session_id);
                if matches!(status.as_deref(), Some("done" | "failed" | "cancelled")) {
                    break End::Finished;
                }
                let timed_out = e.contains("timed out") || e.contains("10060");
                if timed_out && Instant::now() < session_deadline {
                    continue;
                }
                break End::Failed(e);
            }
        };
        if header.module == 21 {
            match open_m21(&payload, &session_key) {
                Ok((inner, plain)) => {
                    crate::dlog::dlog(&format!(
                        "huawei: {session_id} module21 magic=0x{:08X} module={} seq={} flags={}",
                        inner.magic, inner.module, inner.seq, inner.flags
                    ));
                    let result = match (inner.magic, inner.module) {
                        (0xFFFF0002, 5) => handle_meta_info(
                            &mut stream,
                            &mut seq,
                            &session_key,
                            &inner,
                            &plain,
                            ctx.as_ref(),
                        ),
                        (0xFFFF0008, 5) => {
                            crate::dlog::dlog(&format!(
                                "huawei: {session_id} 收到手机 META_ACK"
                            ));
                            Ok(())
                        }
                        (0xFFFF0004, 16) => handle_byte_endpoint(
                            &mut stream,
                            &mut seq,
                            &session_key,
                            &inner,
                            &plain,
                            &media,
                        ),
                        (0xFFFF0004, 17) => handle_file_endpoint(
                            &mut stream,
                            &mut seq,
                            &session_key,
                            &inner,
                            &plain,
                            &media,
                        ),
                        (magic, module) => {
                            crate::dlog::dlog(&format!(
                                "huawei: {session_id} 忽略 module21 magic=0x{magic:08X} module={module}"
                            ));
                            Ok(())
                        }
                    };
                    if let Err(e) = result {
                        break End::Failed(e);
                    }
                }
                Err(e) => {
                    crate::dlog::dlog(&format!(
                        "huawei: {session_id} module21 解析失败：{e}"
                    ));
                }
            }
            continue;
        }
        if header.module != 9 {
            crate::dlog::dlog(&format!(
                "huawei: {session_id} 忽略 module {} 帧",
                header.module
            ));
            continue;
        }
        let envelope = match parse_envelope(&payload) {
            Ok(value) => value,
            Err(e) => break End::Failed(e),
        };
        if envelope.mode != 2 {
            continue;
        }
        let plain = match open_mode2(&envelope.meta, &envelope.cipher, &session_key) {
            Ok(value) => value,
            Err(e) => break End::Failed(e),
        };
        let (command, fields) = match split_command(&plain) {
            Ok(value) => value,
            Err(e) => break End::Failed(e),
        };
        match command {
            1 => {
                if is_peer_cancel(&fields) {
                    break End::Cancelled;
                }
            }
            4 => {
                let reply = vec![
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
                ];
                if let Err(e) =
                    send_control(&mut stream, &device_hash, &session_key, &mut seq, 5, reply)
                {
                    break End::Failed(e);
                }
            }
            8 => {
                let names = parse_preview_names(&fields);
                if !names.is_empty() && !saw_cmd10 {
                    let updated = incoming_from_offer(
                        &session_id,
                        peer,
                        &peer.ip().to_string(),
                        &offer,
                        &names,
                    );
                    state::update_pending_view(&session_id, updated);
                }
            }
            10 => {
                let reply = vec![Tlv {
                    tag: 1,
                    value: local_ip.to_string().into_bytes(),
                }];
                if let Err(e) =
                    send_control(&mut stream, &device_hash, &session_key, &mut seq, 10, reply)
                {
                    break End::Failed(e);
                }
                saw_cmd10 = true;
                state::set_active_status(&session_id, "active", None);
                emit_progress(&session_id, "active", 0, total, None);
            }
            other => {
                crate::dlog::dlog(&format!("huawei: {session_id} 忽略控制命令 {other}"));
            }
        }
    };

    match end {
        End::Finished => {}
        End::Cancelled => {
            state::set_active_status_if_running(&session_id, "cancelled", None);
            emit_progress(&session_id, "cancelled", 0, total, None);
        }
        End::Failed(message) => {
            state::set_active_status_if_running(&session_id, "failed", Some(message.clone()));
            emit_progress(&session_id, "failed", 0, total, Some(message));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 40000)
    }

    fn encoded_varint(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        tlv::write_varint(value, &mut out);
        out
    }

    #[test]
    fn envelope_roundtrip_modes_0_and_3() {
        let hash = [b'A'; 16];
        let body = vec![1, 2, 3];
        let frame = build_envelope(&hash, 0, &body);
        let parsed = parse_envelope(&frame).unwrap();
        assert_eq!(parsed.mode, 0);
        assert_eq!(parsed.body, body);

        let meta = vec![9, 9];
        let cipher = vec![7, 7, 7];
        let frame = build_challenge(&hash, &meta, &cipher);
        let parsed = parse_envelope(&frame).unwrap();
        assert_eq!(parsed.mode, 3);
        assert_eq!(parsed.meta, meta);
        assert_eq!(parsed.cipher, cipher);
    }

    #[test]
    fn mode2_roundtrip_with_session_key() {
        let key = [3u8; 32];
        let nonce = [4u8; 16];
        let plain = control_command(1, vec![Tlv {
            tag: 1,
            value: b"user_confirm".to_vec(),
        }]);
        let ciphertext = crypto::seal_control(&key, &nonce, &plain).unwrap();
        let meta = tlv::encode(&[Tlv {
            tag: 1,
            value: nonce.to_vec(),
        }]);
        assert_eq!(open_mode2(&meta, &ciphertext, &key).unwrap(), plain);
    }

    #[test]
    fn user_confirm_matches_protocol_bytes() {
        let payload = control_command(1, vec![Tlv {
            tag: 1,
            value: b"user_confirm".to_vec(),
        }]);
        let expected = vec![
            0x81, 0x8E, 0x81, 0x8C, b'u', b's', b'e', b'r', b'_', b'c', b'o', b'n', b'f',
            b'i', b'r', b'm',
        ];
        assert_eq!(payload, expected);
    }

    #[test]
    fn offer_parses_numeric_and_text_tags() {
        let items = vec![
            Tlv {
                tag: 1,
                value: encoded_varint(3),
            },
            Tlv {
                tag: 2,
                value: "Mate 60".as_bytes().to_vec(),
            },
            Tlv {
                tag: 3,
                value: encoded_varint(2),
            },
            Tlv {
                tag: 4,
                value: encoded_varint(1024),
            },
            Tlv {
                tag: 6,
                value: encoded_varint(2),
            },
            Tlv {
                tag: 7,
                value: br#"{".jpg":2}"#.to_vec(),
            },
        ];
        let offer = parse_offer(&items).unwrap();
        assert_eq!(offer.send_type, 3);
        assert_eq!(offer.display_name, "Mate 60");
        assert_eq!(offer.count, 2);
        assert_eq!(offer.total_bytes, 1024);
        assert_eq!(offer.file_count, 2);
        assert!(offer.extensions.contains("jpg"));
    }

    #[test]
    fn offer_requires_send_type() {
        assert!(parse_offer(&[]).is_none());
    }

    #[test]
    fn preview_names_split_and_sanitize() {
        let items = vec![Tlv {
            tag: 11,
            value: "a.jpg|../b.png|".as_bytes().to_vec(),
        }];
        let names = parse_preview_names(&items);
        assert_eq!(names, vec!["a.jpg".to_string(), "../b.png".to_string()]);

        let offer = Offer {
            send_type: 3,
            display_name: String::new(),
            count: 2,
            total_bytes: 9,
            file_count: 2,
            extensions: String::new(),
        };
        let view = incoming_from_offer("hw-1", peer(), "Phone", &offer, &names);
        assert_eq!(view.protocol, "huawei");
        assert_eq!(view.sender_alias, "Phone");
        assert_eq!(view.files.len(), 2);
        assert!(!view.files[1].name.contains(".."));
    }

    #[test]
    fn offer_without_preview_uses_placeholders() {
        let offer = Offer {
            send_type: 1,
            display_name: "Phone".into(),
            count: 2,
            total_bytes: 0,
            file_count: 2,
            extensions: String::new(),
        };
        let view = incoming_from_offer("hw-2", peer(), "", &offer, &[]);
        assert_eq!(view.files.len(), 2);
        assert_eq!(view.files[0].name, "file-1");
    }
}
