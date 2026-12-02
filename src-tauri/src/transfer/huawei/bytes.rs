//! 华为分享的 bytes（预览/取消）通道。
//!
//! 流程：手机连入 PC 的 byte 端口 → 24B SoftBus module6 握手（12B nonce +
//! session_key 加密的 JSON，含 base64 byte_key）→ PC 回 ACK（session_key）→
//! 手机发 16B 头 + byte_key 加密的预览帧 → PC 回 previewOK
//! （外层 byte_key，内层 session_key 的 M9 mode2 envelope）。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rsa::rand_core::{OsRng, RngCore};
use serde_json::{json, Value};

use super::softbus::{Header, HEADER_LEN};
use super::tlv::Tlv;
use super::{control, crypto};

const BYTES_MAGIC: u32 = 0xBABEFACE;
const BYTES_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_BYTES_FRAME: usize = 4 * 1024 * 1024;

pub fn receive_byte_channel(
    mut stream: TcpStream,
    session_key: [u8; 32],
    device_id: String,
    device_hash: [u8; 16],
) -> Result<(), String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(BYTES_TIMEOUT));
    let _ = stream.set_write_timeout(Some(BYTES_TIMEOUT));

    // 1) module6 握手：12B nonce + session_key 加密的 JSON。
    let (header, payload) = read_softbus_frame(&mut stream)?;
    if header.module != 6 {
        return Err(format!("bytes 首帧 module 不是 6：{}", header.module));
    }
    if payload.len() < 8 + 16 {
        return Err("bytes 握手载荷过短".to_string());
    }
    let (_, plain) = crypto::open_session_try(&session_key, &payload)?;
    let value: Value = serde_json::from_slice(trim_nul(&plain))
        .map_err(|e| format!("bytes 握手 JSON 解析失败：{e}"))?;
    let byte_key = decode_key(value.get("SESSION_KEY").and_then(Value::as_str))?;

    // 2) ACK：同样用 session_key 加密；inner seq/flags 沿用来帧（flags|1）。
    let ack = format!(
        "{}\0",
        json!({
            "CODE": 1,
            "API_VERSION": 2,
            "MTU_SIZE": 64 * 1024 * 1024u64,
            "DEVICE_ID": device_id,
            "PKG_NAME": "ohos.InterConnection.iShare",
            "TRANS_CAPABILITY": 0,
            "AUTH_STATE": "",
        })
    );
    write_softbus_frame(
        &mut stream,
        6,
        header.seq,
        header.flags | 1,
        &session_key,
        ack.as_bytes(),
    )?;

    // 3) 预览帧：16B bytes 头 + byte_key 加密的（M9 头 + mode2 envelope）。
    let (_flags, frame_payload) = read_bytes_frame(&mut stream)?;
    if frame_payload.len() < 8 + 16 {
        return Err("bytes 预览帧过短".to_string());
    }
    let (_, reply) = crypto::open_session_try(&byte_key, &frame_payload)?;
    // 预览帧的内层是 envelope 本身（16B device_hash 开头），没有 24B SoftBus 头。
    let envelope = control::parse_envelope(&reply)?;
    let command_plain = control::open_mode2(&envelope.meta, &envelope.cipher, &session_key)?;
    let (command, fields) = control::split_command(&command_plain)?;
    let names = control::parse_preview_names(&fields);
    crate::dlog::dlog(&format!(
        "huawei: bytes 预览 command={command} names={} mode={}",
        names.len(),
        envelope.mode
    ));

    // 4) previewOK：外层 byte_key，内层 session_key 的 mode2 envelope。
    let ok_plain = control::control_command(
        1,
        vec![Tlv {
            tag: 8,
            value: b"previewOK".to_vec(),
        }],
    );
    let envelope = control::build_mode2_envelope(&device_hash, &session_key, &ok_plain)?;
    let mut rng = OsRng;
    let mut nonce = [0u8; 12];
    rng.fill_bytes(&mut nonce);
    let cipher = crypto::seal_session(&byte_key, &nonce, &envelope)?;
    let mut payload = Vec::with_capacity(nonce.len() + cipher.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&cipher);
    write_bytes_frame(&mut stream, 0, &payload)?;

    // 5) 保持连接，读取消/后续帧直到对端关闭。
    while let Ok((_flags, data)) = read_bytes_frame(&mut stream) {
        if data.len() >= 8 + 16 {
            if let Ok((_, plain)) = crypto::open_session_try(&byte_key, &data) {
                crate::dlog::dlog(&format!(
                    "huawei: bytes 后续帧 {} 字节",
                    plain.len()
                ));
            }
        }
    }
    Ok(())
}

/// 打开发送端 bytes 通道：只做 module6 握手，预览要等文件通道就绪后再发。
pub fn open_byte_channel(
    mut stream: TcpStream,
    session_key: [u8; 32],
    byte_key: [u8; 32],
    device_id: String,
) -> Result<TcpStream, String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(BYTES_TIMEOUT));
    let _ = stream.set_write_timeout(Some(BYTES_TIMEOUT));

    let handshake = format!(
        "{}\0",
        json!({
            "CODE": 1,
            "API_VERSION": 2,
            "BUS_NAME": "IShareReceiverBytesSession",
            "CLIENT_BUS_NAME": "IShareSenderBytesSession",
            "PKG_NAME": "ohos.InterConnection.iShare",
            "MTU_SIZE": 4_194_304u64,
            "TRANS_CAPABILITY": 0,
            "ROUTE_TYPE": 2,
            "DEVICE_ID": device_id,
            "BUSINESS_TYPE": 1,
            "TRANS_FLAGS": 2,
            "SESSION_KEY": STANDARD.encode(byte_key),
        })
    );
    write_softbus_frame(&mut stream, 6, 0, 0x94, &session_key, handshake.as_bytes())?;

    let (header, payload) = read_softbus_frame(&mut stream)?;
    if header.module != 6 {
        return Err(format!("bytes 首帧应答 module 不是 6：{}", header.module));
    }
    let (_, ack) = crypto::open_session_try(&session_key, &payload)?;
    crate::dlog::dlog(&format!(
        "huawei-send bytes 握手应答：{}",
        String::from_utf8_lossy(trim_nul(&ack))
    ));
    Ok(stream)
}

/// 文件通道与 DFile Settings 就绪后，发送 cmd8 预览并等待 previewOK。
pub fn send_preview(
    stream: &mut TcpStream,
    session_key: [u8; 32],
    byte_key: [u8; 32],
    device_hash: [u8; 16],
    names: &[String],
) -> Result<(), String> {
    let names_text = names.join("|");
    // 和参考一致：tag13 是并行的文件名元数据数组，不是单个日期。
    let metadata = json!({
        "date_added": vec![-1i64; names.len()],
        "date_taken": vec![-1i64; names.len()],
        "detail_time": vec![String::new(); names.len()],
    })
    .to_string();
    let command = control::control_command(
        8,
        vec![
            Tlv {
                tag: 11,
                value: names_text.into_bytes(),
            },
            Tlv {
                tag: 13,
                value: metadata.into_bytes(),
            },
        ],
    );
    let envelope = control::build_mode2_envelope(&device_hash, &session_key, &command)?;
    let mut rng = OsRng;
    let mut nonce = [0u8; 12];
    rng.fill_bytes(&mut nonce);
    let cipher = crypto::seal_session(&byte_key, &nonce, &envelope)?;
    let mut payload = Vec::with_capacity(nonce.len() + cipher.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&cipher);
    write_bytes_frame(stream, 0, &payload)?;

    // 手机可能先发头像通知（command1/tag15）再发 previewOK；最多读 4 帧。
    for _ in 0..4 {
        let (_flags, data) = read_bytes_frame(stream)?;
        let (_, reply) = crypto::open_session_try(&byte_key, &data)?;
        let envelope = control::parse_envelope(&reply)?;
        let command_plain = control::open_mode2(&envelope.meta, &envelope.cipher, &session_key)?;
        let (number, fields) = control::split_command(&command_plain)?;
        if number == 1 {
            if super::tlv::get(&fields, 8)
                .map(|value| String::from_utf8_lossy(value).contains("previewOK"))
                .unwrap_or(false)
            {
                return Ok(());
            }
            if super::tlv::get(&fields, 15).is_some() {
                crate::dlog::dlog("huawei-send bytes 预览前收到手机头像通知，忽略");
                continue;
            }
        }
        crate::dlog::dlog(&format!(
            "huawei-send bytes 预览响应 command={number} fields={}",
            fields.len()
        ));
    }
    Err("手机未确认文件预览".to_string())
}

fn decode_key(value: Option<&str>) -> Result<[u8; 32], String> {
    let text = value.ok_or("bytes 握手缺少 SESSION_KEY")?;
    let bytes = STANDARD
        .decode(text)
        .map_err(|e| format!("byte_key base64 解码失败：{e}"))?;
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| format!("byte_key 长度不是 32：{}", bytes.len()))
}

fn read_softbus_frame(stream: &mut TcpStream) -> Result<(Header, Vec<u8>), String> {
    let mut header_buf = [0u8; HEADER_LEN];
    stream
        .read_exact(&mut header_buf)
        .map_err(|e| format!("读取 bytes SoftBus 头失败：{e}"))?;
    let header = Header::decode(&header_buf)?;
    if header.len as usize > MAX_BYTES_FRAME {
        return Err("bytes SoftBus 帧过大".to_string());
    }
    let mut payload = vec![0u8; header.len as usize];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("读取 bytes payload 失败：{e}"))?;
    Ok((header, payload))
}

fn write_softbus_frame(
    stream: &mut TcpStream,
    module: u32,
    seq: u64,
    flags: u32,
    key: &[u8; 32],
    plain: &[u8],
) -> Result<(), String> {
    let mut rng = OsRng;
    let mut nonce = [0u8; 12];
    rng.fill_bytes(&mut nonce);
    let cipher = crypto::seal_session(key, &nonce, plain)?;
    let mut payload = Vec::with_capacity(nonce.len() + cipher.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&cipher);
    let header = Header::new(module, seq, flags, payload.len() as u32);
    stream
        .write_all(&header.encode())
        .and_then(|_| stream.write_all(&payload))
        .map_err(|e| format!("写入 bytes SoftBus 帧失败：{e}"))
}

fn read_bytes_frame(stream: &mut TcpStream) -> Result<(u32, Vec<u8>), String> {
    let mut header = [0u8; 16];
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("读取 bytes 帧头失败：{e}"))?;
    let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if magic != BYTES_MAGIC {
        return Err(format!("bytes 帧 magic 不符：0x{magic:08X}"));
    }
    let flags = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let len = u32::from_le_bytes([header[12], header[13], header[14], header[15]]) as usize;
    if len > MAX_BYTES_FRAME {
        return Err("bytes 帧过大".to_string());
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("读取 bytes 帧失败：{e}"))?;
    Ok((flags, payload))
}

fn write_bytes_frame(stream: &mut TcpStream, flags: u32, payload: &[u8]) -> Result<(), String> {
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(&BYTES_MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&0u32.to_le_bytes());
    header[8..12].copy_from_slice(&flags.to_le_bytes());
    header[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    stream
        .write_all(&header)
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| format!("写入 bytes 帧失败：{e}"))
}

fn trim_nul(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    &bytes[..end]
}
