//! DFile 文件通道：帧编解码、控制帧加解密与接收落盘。
//!
//! 协议事实：
//! - 帧头 8 字节大端 `!BBHHH`：kind、flags、session、transaction、payload_len。
//! - DATA(kind4)：`fileID(u16) + seq(u32) + AES-GCM(ct‖tag‖nonce12)`；明文是
//!   `!HIH(fileID, seq, 1) + 内容`；密钥 file_key[:16]，AAD 64×ASCII `A`。
//! - 控制帧（Settings/文件头/ACK/DONE）：payload 整段 `ct‖tag‖nonce12`；明文是
//!   8B 时间戳 + 内层 DFile 帧（重复 kind/flags/session/transaction/len + payload）。
//! - 文件头：`u16 count + 每项(u16 id, u64 size, u16 nameLen + UTF-8 名)`。
//! - kind2/kind6 的 payload 是纯 u16 文件 ID 列表；kind7 为空。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rsa::rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use crate::transfer::backend::ActiveFile;
use crate::transfer::events::{emit, ProgressView, TransferEvent};
use crate::transfer::history::{self, HistoryEntry, HistoryFile};

use super::{crypto, state};

pub const KIND_FILE_HEADER: u8 = 1;
pub const KIND_ACK: u8 = 2;
pub const KIND_DATA: u8 = 4;
pub const KIND_DONE: u8 = 6;
pub const KIND_DONE_ACK: u8 = 7;
pub const KIND_SETTINGS: u8 = 8;
pub const KIND_CONGESTION: u8 = 11;

pub const MAX_DATA_BYTES: u32 = 1422;
pub const MAX_FRAME_MTU: u32 = 1472;
const MAX_FILES: usize = 16;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_FRAME_READ: usize = 4096;
const FILE_TIMEOUT: Duration = Duration::from_secs(90);
const FILE_READ_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub session: u16,
    pub transaction: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn parse(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < 8 {
            return Err("DFile 帧头不足 8 字节".to_string());
        }
        let payload_len = u16::from_be_bytes([buf[6], buf[7]]) as usize;
        let end = 8usize
            .checked_add(payload_len)
            .ok_or("DFile payload 长度溢出")?;
        if end > buf.len() {
            return Err("DFile payload 被截断".to_string());
        }
        Ok(Self {
            kind: buf[0],
            flags: buf[1],
            session: u16::from_be_bytes([buf[2], buf[3]]),
            transaction: u16::from_be_bytes([buf[4], buf[5]]),
            payload: buf[8..end].to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.payload.len());
        out.push(self.kind);
        out.push(self.flags);
        out.extend_from_slice(&self.session.to_be_bytes());
        out.extend_from_slice(&self.transaction.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

/// 解析控制帧明文：8B 时间戳 + 内层 DFile 帧。
pub fn parse_control_plain(plain: &[u8]) -> Result<Frame, String> {
    if plain.len() < 16 {
        return Err("DFile 控制帧明文过短".to_string());
    }
    Frame::parse(&plain[8..])
}

/// 组控制帧：外层 payload = AES-GCM(时间戳 + 内层帧)。
pub fn build_control_frame(
    kind: u8,
    flags: u8,
    session: u16,
    transaction: u16,
    payload: &[u8],
    file_key: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let inner = Frame {
        kind,
        flags,
        session,
        transaction,
        payload: payload.to_vec(),
    };
    let mut plain = Vec::with_capacity(8 + 8 + payload.len());
    plain.extend_from_slice(&now_ms().to_be_bytes());
    plain.extend_from_slice(&inner.encode());
    let mut rng = OsRng;
    let mut nonce = [0u8; 12];
    rng.fill_bytes(&mut nonce);
    let cipher = crypto::seal_dfile_with_nonce(file_key, &nonce, &plain)?;
    Ok(Frame {
        kind,
        flags,
        session,
        transaction,
        payload: cipher,
    }
    .encode())
}

/// DATA(kind4) 的明文头：fileID + seq。后接 AES-GCM 密文。
pub fn parse_data_header(payload: &[u8]) -> Result<(u16, u32, &[u8]), String> {
    if payload.len() < 6 + 16 + 12 {
        return Err("DFile 数据帧过短".to_string());
    }
    let file_id = u16::from_be_bytes([payload[0], payload[1]]);
    let seq = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    Ok((file_id, seq, &payload[6..]))
}

pub fn decrypt_data(file_key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    crypto::open_dfile(file_key, ciphertext)
}

/// Settings(kind8) 的固定 100 字节布局（协议事实）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub mtu: u16,
    pub connection_type: u16,
    pub header_enc: u8,
    pub caps_check: u32,
}

/// Settings 固定 100 字节布局（接收端回复用；与参考实现一致）。
pub fn settings_payload(encrypt_headers: bool) -> Vec<u8> {
    settings_payload_with(if encrypt_headers { 0x100 } else { 0 })
}

/// 发送端 Settings：真机协商值 MTU 1472 / conn 2 / headerEnc 1 / capsCheck 876。
pub fn settings_payload_with(caps_check: u32) -> Vec<u8> {
    let mut payload = vec![0u8; 100];
    payload[0..2].copy_from_slice(&1472u16.to_be_bytes());
    payload[2..4].copy_from_slice(&2u16.to_be_bytes());
    payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    payload[16..20].copy_from_slice(&1472u32.to_be_bytes());
    payload[20..24].copy_from_slice(&caps_check.to_be_bytes());
    payload[91] = 1;
    payload[96..100].copy_from_slice(&1u32.to_be_bytes());
    payload
}

pub fn parse_settings(payload: &[u8]) -> Result<Settings, String> {
    if payload.len() < 100 {
        return Err(format!("Settings payload 应为 100 字节，实际 {}", payload.len()));
    }
    Ok(Settings {
        mtu: u16::from_be_bytes([payload[0], payload[1]]),
        connection_type: u16::from_be_bytes([payload[2], payload[3]]),
        caps_check: u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]),
        header_enc: payload[91],
    })
}

/// 文件头：`u16 count + 每项(u16 id, u64 size, u16 nameLen + UTF-8 名)`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub id: u16,
    pub size: u64,
    pub name: String,
}

pub fn parse_file_header(payload: &[u8]) -> Result<Vec<FileEntry>, String> {
    if payload.len() < 2 {
        return Err("DFile 文件头过短".to_string());
    }
    let count = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if count == 0 {
        return Err("文件数量为 0".to_string());
    }
    if count > MAX_FILES {
        return Err(format!("文件数量超限：{count}"));
    }
    let mut pos = 2usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let end = pos
            .checked_add(12)
            .ok_or("DFile 文件头长度溢出")?;
        if end > payload.len() {
            return Err("DFile 文件条目被截断".to_string());
        }
        let id = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
        let size = u64::from_be_bytes([
            payload[pos + 2],
            payload[pos + 3],
            payload[pos + 4],
            payload[pos + 5],
            payload[pos + 6],
            payload[pos + 7],
            payload[pos + 8],
            payload[pos + 9],
        ]);
        let name_len = u16::from_be_bytes([payload[pos + 10], payload[pos + 11]]) as usize;
        let name_end = end
            .checked_add(name_len)
            .ok_or("DFile 文件名长度溢出")?;
        if name_end > payload.len() {
            return Err("DFile 文件名被截断".to_string());
        }
        out.push(FileEntry {
            id,
            size,
            name: String::from_utf8_lossy(&payload[end..name_end]).to_string(),
        });
        pos = name_end;
    }
    Ok(out)
}

/// DATA 解密后的可选内层头 `!HIH`（fileID、seq、1）。命中时返回内容偏移。
pub fn inner_data_offset(plain: &[u8], file_id: u16, seq: u32) -> usize {
    if plain.len() >= 8
        && u16::from_be_bytes([plain[0], plain[1]]) == file_id
        && u32::from_be_bytes([plain[2], plain[3], plain[4], plain[5]]) == seq
        && u16::from_be_bytes([plain[6], plain[7]]) == 1
    {
        8
    } else {
        0
    }
}

/// 单文件接收槽：临时文件 + 整文件 SHA-256。
pub struct FileSlot {
    pub file_id: u16,
    pub name: String,
    pub size: u64,
    pub written: u64,
    pub hasher: Sha256,
    pub temp_path: PathBuf,
    pub file: std::fs::File,
    pub last_seq: Option<u32>,
}

pub struct ReceivedFile {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

impl FileSlot {
    pub fn open(dir: &Path, file_id: u16, name: &str, size: u64) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建接收目录失败：{e}"))?;
        let safe_name = crate::transfer::sanitize::sanitize_filename(name);
        let mut rng = OsRng;
        let temp_path = dir.join(format!(
            ".vexto-hw-{}-{file_id}-{:016x}.part",
            std::process::id(),
            rng.next_u64()
        ));
        let file = std::fs::File::create(&temp_path)
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        Ok(Self {
            file_id,
            name: safe_name,
            size,
            written: 0,
            hasher: Sha256::new(),
            temp_path,
            file,
            last_seq: None,
        })
    }

    pub fn write_chunk(&mut self, seq: u32, content: &[u8]) -> Result<(), String> {
        if let Some(last) = self.last_seq {
            if seq <= last {
                return Ok(()); // 重传/重复块，忽略
            }
        }
        if self.size > 0
            && self
                .written
                .saturating_add(content.len() as u64)
                > self.size
        {
            return Err("数据块超出文件声明大小".to_string());
        }
        self.file
            .write_all(content)
            .map_err(|e| format!("写入临时文件失败：{e}"))?;
        self.hasher.update(content);
        self.written = self.written.saturating_add(content.len() as u64);
        self.last_seq = Some(seq);
        Ok(())
    }

    pub fn finish(mut self, dir: &Path) -> Result<ReceivedFile, String> {
        self.file
            .flush()
            .map_err(|e| format!("刷新临时文件失败：{e}"))?;
        if self.size > 0 && self.written != self.size {
            let _ = std::fs::remove_file(&self.temp_path);
            return Err(format!(
                "文件大小不符：期望 {}，实际 {}",
                self.size, self.written
            ));
        }
        let hash = self.hasher.clone().finalize();
        let sha256 = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let final_path = crate::transfer::sanitize::unique_path(dir, &self.name);
        std::fs::rename(&self.temp_path, &final_path)
            .map_err(|e| format!("文件落盘失败：{e}"))?;
        Ok(ReceivedFile {
            name: final_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| self.name.clone()),
            path: final_path,
            size: self.written,
            sha256,
        })
    }
}

impl Drop for FileSlot {
    fn drop(&mut self) {
        // 未 finish 的槽（出错/取消）清掉临时文件；finish 后路径已 rename，不会命中。
        if self.temp_path.exists() {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

pub struct FileSessionCtx {
    pub session_id: String,
    pub peer: String,
    pub dir: PathBuf,
    pub cancelled: Arc<AtomicBool>,
}

/// 文件端点：接受手机连入后读取 Settings → 文件头 → 数据 → 完成后 DONE/ACK。
pub fn receive_file_channel(
    mut stream: TcpStream,
    file_key: [u8; 32],
    ctx: FileSessionCtx,
) -> Result<(), String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(FILE_READ_POLL));
    let _ = stream.set_write_timeout(Some(FILE_TIMEOUT));
    let result = run_file_channel(&mut stream, &file_key, &ctx);
    if let Err(error) = &result {
        if ctx.cancelled.load(Ordering::Relaxed) {
            state::set_active_status_if_running(&ctx.session_id, "cancelled", None);
            emit_progress(&ctx.session_id, "", "cancelled", 0, 0, None, true);
        } else {
            state::set_active_status_if_running(&ctx.session_id, "failed", Some(error.clone()));
            emit_progress(&ctx.session_id, "", "failed", 0, 0, Some(error.clone()), true);
        }
    }
    result
}

fn run_file_channel(
    stream: &mut TcpStream,
    file_key: &[u8; 32],
    ctx: &FileSessionCtx,
) -> Result<(), String> {
    let mut slots: Vec<FileSlot> = Vec::new();
    let mut all_ids: Vec<u16> = Vec::new();
    let mut received_files: Vec<ReceivedFile> = Vec::new();
    let mut expected_total = 0u64;
    let mut received_total = 0u64;
    let mut session = 0u16;
    let mut transaction = 0u16;
    let mut last_progress = Instant::now();
    let mut last_emit = Instant::now();
    let mut last_emit_bytes = 0u64;

    loop {
        if ctx.cancelled.load(Ordering::Relaxed) {
            return Err("接收已取消".to_string());
        }
        let frame = match read_frame(stream) {
            Ok(frame) => {
                last_progress = Instant::now();
                frame
            }
            Err(error) => {
                if ctx.cancelled.load(Ordering::Relaxed) {
                    return Err("接收已取消".to_string());
                }
                let timed_out = error.contains("timed out") || error.contains("10060");
                if timed_out && last_progress.elapsed() < FILE_TIMEOUT {
                    continue;
                }
                return Err(error);
            }
        };
        match frame.kind {
            KIND_SETTINGS => {
                // 真机的 Settings 是明文帧；接收端校验后回一帧自己的 Settings。
                crate::dlog::dlog(&format!(
                    "huawei: {} DFile Settings len={}",
                    ctx.session_id,
                    frame.payload.len()
                ));
                let settings_bytes = if frame.payload.len() >= 100
                    && parse_settings(&frame.payload)
                        .map(|settings| settings.mtu >= 512 && settings.mtu <= 1500)
                        .unwrap_or(false)
                {
                    frame.payload.clone()
                } else {
                    let plain = crypto::open_dfile(file_key, &frame.payload)?;
                    let inner = parse_control_plain(&plain)?;
                    inner.payload
                };
                let settings = parse_settings(&settings_bytes)?;
                crate::dlog::dlog(&format!(
                    "huawei: {} Settings MTU={} conn={} headerEnc={} caps=0x{:X}",
                    ctx.session_id, settings.mtu, settings.connection_type,
                    settings.header_enc, settings.caps_check
                ));
                let reply = Frame {
                    kind: KIND_SETTINGS,
                    flags: 0,
                    session: 0,
                    transaction: 0,
                    payload: settings_payload(true),
                };
                stream
                    .write_all(&reply.encode())
                    .map_err(|e| format!("发送 DFile Settings 失败：{e}"))?;
            }
            KIND_FILE_HEADER => {
                let plain = crypto::open_dfile(file_key, &frame.payload)?;
                let inner = parse_control_plain(&plain)?;
                // kind2 ACK 的 session/transaction 要沿用来帧（真机 transaction=1）。
                session = frame.session;
                transaction = frame.transaction;
                let entries = parse_file_header(&inner.payload)?;
                crate::dlog::dlog(&format!(
                    "huawei: {} 文件头 {} 个文件 tx={}",
                    ctx.session_id,
                    entries.len(),
                    transaction
                ));
                for entry in &entries {
                    if entry.size > MAX_FILE_BYTES {
                        return Err(format!("单文件超过 4 GiB：{}", entry.size));
                    }
                    if !all_ids.contains(&entry.id) {
                        all_ids.push(entry.id);
                    }
                    expected_total = expected_total.saturating_add(entry.size);
                    if expected_total > MAX_TOTAL_BYTES {
                        return Err("文件总量超过 16 GiB".to_string());
                    }
                    if entry.size == 0 {
                        let slot = FileSlot::open(&ctx.dir, entry.id, &entry.name, 0)?;
                        let done = slot.finish(&ctx.dir)?;
                        emit_progress(
                            &ctx.session_id,
                            &done.name,
                            "done",
                            0,
                            0,
                            Some(done.path.to_string_lossy().to_string()),
                            false,
                        );
                        received_files.push(done);
                        continue;
                    }
                    slots.push(FileSlot::open(&ctx.dir, entry.id, &entry.name, entry.size)?);
                }
                let rows = all_ids
                    .iter()
                    .map(|id| ActiveFile {
                        name: slots
                            .iter()
                            .find(|slot| slot.file_id == *id)
                            .map(|slot| slot.name.clone())
                            .unwrap_or_default(),
                        bytes: 0,
                        total: slots
                            .iter()
                            .find(|slot| slot.file_id == *id)
                            .map(|slot| slot.size)
                            .unwrap_or(0),
                        status: "active".to_string(),
                        path: String::new(),
                    })
                    .collect();
                state::set_active_files(&ctx.session_id, rows);
                // 文件头到达即视为传输开始；真机不一定发 cmd10，
                // 不能只依赖控制通道那条 active 事件。
                state::set_active_status(&ctx.session_id, "active", None);
                emit_progress(
                    &ctx.session_id,
                    "",
                    "active",
                    0,
                    expected_total,
                    None,
                    true,
                );
                send_control(
                    stream,
                    KIND_ACK,
                    &ids_payload(&all_ids),
                    file_key,
                    session,
                    transaction,
                )?;
            }
            KIND_DATA => {
                let (file_id, seq, ciphertext) = parse_data_header(&frame.payload)?;
                let plain = decrypt_data(file_key, ciphertext)?;
                let offset = inner_data_offset(&plain, file_id, seq);
                let content = &plain[offset..];
                let Some(position) = slots.iter().position(|slot| slot.file_id == file_id) else {
                    crate::dlog::dlog(&format!(
                        "huawei: {} 收到未知文件 id={file_id} 的数据块",
                        ctx.session_id
                    ));
                    continue;
                };
                {
                    let slot = &mut slots[position];
                    slot.write_chunk(seq, content)?;
                    received_total = received_total.saturating_add(content.len() as u64);
                    // 大文件按 1.4 KB 分块逐个发事件会淹没 WebView；这里
                    // 每 100 ms 或每 256 KB 才推一次，文件完成事件仍即时发。
                    let now = Instant::now();
                    if now.duration_since(last_emit) >= Duration::from_millis(100)
                        || received_total.saturating_sub(last_emit_bytes) >= 256 * 1024
                    {
                        state::set_active_progress(
                            &ctx.session_id,
                            received_total,
                            expected_total,
                        );
                        emit_progress(
                            &ctx.session_id,
                            &slot.name,
                            "active",
                            slot.written,
                            slot.size,
                            None,
                            false,
                        );
                        last_emit = now;
                        last_emit_bytes = received_total;
                    }
                }
                let size = slots[position].size;
                let written = slots[position].written;
                if size > 0 && written >= size {
                    let slot = slots.remove(position);
                    let done = slot.finish(&ctx.dir)?;
                    emit_progress(
                        &ctx.session_id,
                        &done.name,
                        "done",
                        done.size,
                        done.size,
                        Some(done.path.to_string_lossy().to_string()),
                        false,
                    );
                    received_files.push(done);
                }
            }
            KIND_DONE => { /* 协议里由接收端发 DONE；手机发来的忽略 */ }
            KIND_DONE_ACK => { /* 由等待循环处理 */ }
            KIND_CONGESTION => {}
            _ => {}
        }

        if !all_ids.is_empty() && slots.is_empty() {
            send_control(
                stream,
                KIND_DONE,
                &ids_payload(&all_ids),
                file_key,
                session,
                transaction,
            )?;
            // 等手机的 DONE_ACK；超时不算失败。
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = read_frame(stream);
            break;
        }
    }

    finish_session(ctx, expected_total, received_total, received_files)
}

fn finish_session(
    ctx: &FileSessionCtx,
    expected_total: u64,
    received_total: u64,
    files: Vec<ReceivedFile>,
) -> Result<(), String> {
    state::set_active_progress(&ctx.session_id, received_total, expected_total);
    state::set_active_status(&ctx.session_id, "done", None);
    emit_progress(
        &ctx.session_id,
        "",
        "done",
        received_total,
        expected_total.max(received_total),
        None,
        true,
    );
    let at_ms = now_ms();
    history::append(HistoryEntry {
        id: format!("{}-{at_ms}", ctx.session_id),
        session_id: ctx.session_id.clone(),
        direction: "recv".to_string(),
        peer: ctx.peer.clone(),
        status: "done".to_string(),
        message: None,
        total_bytes: received_total,
        at_ms,
        files: files
            .into_iter()
            .map(|file| HistoryFile {
                name: file.name,
                size: file.size,
                path: file.path.to_string_lossy().to_string(),
            })
            .collect(),
    });
    Ok(())
}

pub struct SendFile {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

pub struct SendFileCtx {
    pub session_id: String,
    pub files: Vec<SendFile>,
    pub file_key: [u8; 32],
    pub cancelled: Arc<AtomicBool>,
}

pub struct SentFile {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
}

/// 文件头可超过 1400 字节；按参考实现分片，每片都以总文件数开头。
pub fn build_file_headers(files: &[SendFile]) -> Vec<Vec<u8>> {
    let count = files.len() as u16;
    let mut chunks = Vec::new();
    let mut current = count.to_be_bytes().to_vec();
    for (index, file) in files.iter().enumerate() {
        let id = (index + 1) as u16;
        let name = file.name.as_bytes();
        let mut unit = Vec::with_capacity(12 + name.len());
        unit.extend_from_slice(&id.to_be_bytes());
        unit.extend_from_slice(&file.size.to_be_bytes());
        unit.extend_from_slice(&(name.len() as u16).to_be_bytes());
        unit.extend_from_slice(name);
        if current.len() + unit.len() > 1400 {
            chunks.push(current);
            current = count.to_be_bytes().to_vec();
        }
        current.extend_from_slice(&unit);
    }
    chunks.push(current);
    chunks
}

/// 单测/单文件场景的简化入口。
pub fn build_file_header(files: &[SendFile]) -> Vec<u8> {
    build_file_headers(files)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// 先打开文件通道并完成 Settings；bytes 预览要等这里就绪后再发。
pub fn open_file_transport(mut stream: TcpStream, session_id: &str) -> Result<TcpStream, String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(FILE_TIMEOUT));
    let _ = stream.set_read_timeout(Some(FILE_READ_POLL));

    let settings = Frame {
        kind: KIND_SETTINGS,
        flags: 0,
        session: 0,
        transaction: 0,
        payload: settings_payload_with(876),
    };
    stream
        .write_all(&settings.encode())
        .map_err(|e| format!("发送 DFile Settings 失败：{e}"))?;

    // 手机可能回一帧自己的 Settings；读不到也继续。
    let settings_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < settings_deadline {
        match read_frame(&mut stream) {
            Ok(frame) if frame.kind == KIND_SETTINGS => {
                if let Ok(values) = parse_settings(&frame.payload) {
                    crate::dlog::dlog(&format!(
                        "huawei-send[{session_id}] DFile Settings MTU={} conn={} headerEnc={} caps=0x{:X}",
                        values.mtu, values.connection_type, values.header_enc, values.caps_check
                    ));
                }
                break;
            }
            Ok(_) => continue,
            Err(e) if is_timeout(&e) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(stream)
}

/// 发送端文件通道（Settings 已由 `open_file_transport` 完成）：文件头 → DATA → DONE。
pub fn send_file_channel(
    mut stream: TcpStream,
    ctx: SendFileCtx,
) -> Result<Vec<SentFile>, String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(FILE_TIMEOUT));
    let _ = stream.set_read_timeout(Some(FILE_READ_POLL));

    for header_payload in build_file_headers(&ctx.files) {
        let header = build_control_frame(
            KIND_FILE_HEADER,
            0,
            0,
            1,
            &header_payload,
            &ctx.file_key,
        )?;
        stream
            .write_all(&header)
            .map_err(|e| format!("发送 DFile 文件头失败：{e}"))?;
    }
    wait_for_header_acks(
        &mut stream,
        &ctx.file_key,
        ctx.files.len(),
        Duration::from_secs(10),
    )?;
    crate::dlog::dlog(&format!("huawei-send[{}] 文件头 ACK 已收到", ctx.session_id));

    let ack_stream = stream
        .try_clone()
        .map_err(|e| format!("克隆文件通道失败：{e}"))?;
    let done_ack = Arc::new(AtomicBool::new(false));
    let ack_done = done_ack.clone();
    let ctx_key = ctx.file_key;
    let _ = std::thread::Builder::new()
        .name("vexto-huawei-dfile-ack".to_string())
        .spawn(move || {
            let mut ack_stream = ack_stream;
            let _ = ack_stream.set_read_timeout(Some(Duration::from_secs(5)));
            loop {
                match read_frame(&mut ack_stream) {
                    Ok(frame) => match frame.kind {
                        // 接收端（手机）用 kind6 DONE 表示文件收完；发送端回 kind7。
                        KIND_DONE | KIND_DONE_ACK => {
                            crate::dlog::dlog(&format!(
                                "huawei-send DFile kind={} {}",
                                frame.kind,
                                control_detail(&ctx_key, &frame.payload)
                            ));
                            ack_done.store(true, Ordering::SeqCst);
                        }
                        KIND_CONGESTION => {}
                        other => {
                            crate::dlog::dlog(&format!(
                                "huawei-send DFile 收到帧 kind={other} len={} {}",
                                frame.payload.len(),
                                control_detail(&ctx_key, &frame.payload)
                            ));
                        }
                    },
                    Err(e) if is_timeout(&e) => {
                        if ack_done.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

    let total_expected = ctx.files.iter().map(|file| file.size).sum::<u64>();
    let mut sent_total = 0u64;
    let mut last_emit = Instant::now();
    let mut last_emit_bytes = 0u64;
    let mut sent_files = Vec::with_capacity(ctx.files.len());
    let mut rng = OsRng;

    for (index, file) in ctx.files.iter().enumerate() {
        if ctx.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let id = (index + 1) as u16;
        crate::dlog::dlog(&format!(
            "huawei-send[{}] 发送文件 id={id} {} {}B",
            ctx.session_id, file.name, file.size
        ));
        let mut source = std::fs::File::open(&file.path)
            .map_err(|e| format!("打开源文件失败 {}：{e}", file.path.display()))?;
        let mut buf = vec![0u8; MAX_DATA_BYTES as usize];
        let mut seq = 0u32;
        let mut sent = 0u64;
        loop {
            if ctx.cancelled.load(Ordering::Relaxed) {
                return Err("已取消".to_string());
            }
            let n = source
                .read(&mut buf)
                .map_err(|e| format!("读取源文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            let is_last = sent.saturating_add(n as u64) == file.size;
            let flags = if is_last {
                3
            } else if seq == 0 {
                0
            } else {
                1
            };
            let mut plain = Vec::with_capacity(8 + n);
            plain.extend_from_slice(&id.to_be_bytes());
            plain.extend_from_slice(&seq.to_be_bytes());
            plain.extend_from_slice(&1u16.to_be_bytes());
            plain.extend_from_slice(&buf[..n]);
            let mut nonce = [0u8; 12];
            rng.fill_bytes(&mut nonce);
            let sealed = crypto::seal_dfile_with_nonce(&ctx.file_key, &nonce, &plain)?;
            let mut payload = Vec::with_capacity(6 + sealed.len());
            payload.extend_from_slice(&id.to_be_bytes());
            payload.extend_from_slice(&seq.to_be_bytes());
            payload.extend_from_slice(&sealed);
            let frame = Frame {
                kind: KIND_DATA,
                flags,
                session: 0,
                transaction: 1,
                payload,
            };
            stream
                .write_all(&frame.encode())
                .map_err(|e| format!("发送 DFile 数据失败：{e}"))?;
            seq = seq.wrapping_add(1);
            sent = sent.saturating_add(n as u64);
            sent_total = sent_total.saturating_add(n as u64);
            let now = Instant::now();
            if now.duration_since(last_emit) >= Duration::from_millis(100)
                || sent_total.saturating_sub(last_emit_bytes) >= 256 * 1024
            {
                state::set_active_progress(&ctx.session_id, sent_total, total_expected);
                emit_send_progress(
                    &ctx.session_id,
                    &file.name,
                    "active",
                    sent,
                    file.size,
                    None,
                    false,
                );
                last_emit = now;
                last_emit_bytes = sent_total;
            }
        }
        emit_send_progress(
            &ctx.session_id,
            &file.name,
            "done",
            sent,
            file.size,
            Some(file.path.to_string_lossy().to_string()),
            false,
        );
        sent_files.push(SentFile {
            name: file.name.clone(),
            path: file.path.clone(),
            size: sent,
        });
    }

    // 手机作为接收端发 kind6 DONE；发送端等它，再回 kind7 DONE_ACK。
    let done_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < done_deadline {
        if ctx.cancelled.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        if done_ack.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !done_ack.load(Ordering::SeqCst) {
        return Err("等待手机 DONE 超时".to_string());
    }
    let ack = build_control_frame(KIND_DONE_ACK, 0, 0, 1, &[], &ctx.file_key)?;
    stream
        .write_all(&ack)
        .map_err(|e| format!("发送 DONE_ACK 失败：{e}"))?;
    crate::dlog::dlog(&format!(
        "huawei-send[{}] 收到手机 DONE，已回 DONE_ACK",
        ctx.session_id
    ));

    state::set_active_progress(&ctx.session_id, sent_total, total_expected);
    emit_send_progress(
        &ctx.session_id,
        "",
        "done",
        sent_total,
        total_expected,
        None,
        true,
    );
    Ok(sent_files)
}

fn control_detail(key: &[u8; 32], payload: &[u8]) -> String {
    let Ok(plain) = crypto::open_dfile(key, payload) else {
        return "解密失败".to_string();
    };
    let Ok(inner) = parse_control_plain(&plain) else {
        return format!("明文 {}B", plain.len());
    };
    let text: String = String::from_utf8_lossy(&inner.payload)
        .chars()
        .take(120)
        .collect();
    format!(
        "inner_kind={} tx={} payload={text}",
        inner.kind, inner.transaction
    )
}

fn wait_for_header_acks(
    stream: &mut TcpStream,
    file_key: &[u8; 32],
    count: usize,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut seen = std::collections::HashSet::new();
    while Instant::now() < deadline {
        match read_frame(stream) {
            Ok(frame) if frame.kind == KIND_ACK => {
                if let Ok(plain) = crypto::open_dfile(file_key, &frame.payload) {
                    if let Ok(inner) = parse_control_plain(&plain) {
                        let mut pos = 0usize;
                        while pos + 2 <= inner.payload.len() {
                            let id = u16::from_be_bytes([
                                inner.payload[pos],
                                inner.payload[pos + 1],
                            ]);
                            seen.insert(id);
                            pos += 2;
                        }
                    }
                }
                if seen.len() >= count {
                    return Ok(());
                }
            }
            Ok(frame) if frame.kind == 10 => {
                return Err(format!(
                    "手机拒绝文件通道（kind10，{} 字节）",
                    frame.payload.len()
                ));
            }
            Ok(_) => continue,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    Err("等待文件头 ACK 超时".to_string())
}

fn is_timeout(error: &str) -> bool {
    error.contains("timed out") || error.contains("10060") || error.contains("10035")
}

fn emit_send_progress(
    session_id: &str,
    file_name: &str,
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
            file_name: file_name.to_string(),
            bytes,
            total,
            speed_bps: None,
            status: status.to_string(),
            message,
            session_level,
        },
    });
}

fn send_control(
    stream: &mut TcpStream,
    kind: u8,
    payload: &[u8],
    file_key: &[u8; 32],
    session: u16,
    transaction: u16,
) -> Result<(), String> {
    let bytes = build_control_frame(kind, 0, session, transaction, payload, file_key)?;
    stream
        .write_all(&bytes)
        .map_err(|e| format!("发送 DFile 控制帧失败：{e}"))
}

fn ids_payload(ids: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ids.len() * 2);
    for id in ids {
        out.extend_from_slice(&id.to_be_bytes());
    }
    out
}

fn read_frame(stream: &mut TcpStream) -> Result<Frame, String> {
    let mut header = [0u8; 8];
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("读取 DFile 帧头失败：{e}"))?;
    let len = u16::from_be_bytes([header[6], header[7]]) as usize;
    if len > MAX_FRAME_READ {
        return Err(format!("DFile 帧过大：{len}"));
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("读取 DFile payload 失败：{e}"))?;
    Frame::parse(&[&header[..], &payload[..]].concat())
}

fn emit_progress(
    session_id: &str,
    file_name: &str,
    status: &str,
    bytes: u64,
    total: u64,
    message: Option<String>,
    session_level: bool,
) {
    emit(TransferEvent::Progress {
        view: ProgressView {
            session_id: session_id.to_string(),
            direction: "recv".to_string(),
            file_name: file_name.to_string(),
            bytes,
            total,
            speed_bps: None,
            status: status.to_string(),
            message,
            session_level,
        },
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_truncation() {
        let frame = Frame {
            kind: KIND_DATA,
            flags: 1,
            session: 7,
            transaction: 9,
            payload: vec![1, 2, 3],
        };
        let bytes = frame.encode();
        assert_eq!(Frame::parse(&bytes).unwrap(), frame);
        assert!(Frame::parse(&bytes[..7]).is_err());
        assert!(Frame::parse(&[KIND_DATA, 0, 0, 7, 0, 9, 0, 9, 1]).is_err());
    }

    #[test]
    fn data_decrypt_roundtrip() {
        let key = [5u8; 32];
        let nonce = [6u8; 12];
        let plain = b"hello dfile";
        let cipher = crypto::seal_dfile_with_nonce(&key, &nonce, plain).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&3u16.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&cipher);
        let (file_id, seq, rest) = parse_data_header(&payload).unwrap();
        assert_eq!((file_id, seq), (3, 1));
        assert_eq!(decrypt_data(&key, rest).unwrap(), plain);
    }

    #[test]
    fn control_frame_roundtrip() {
        let key = [8u8; 32];
        let bytes = build_control_frame(KIND_ACK, 0, 3, 4, &[0, 1, 0, 2], &key).unwrap();
        let frame = Frame::parse(&bytes).unwrap();
        let plain = crypto::open_dfile(&key, &frame.payload).unwrap();
        let inner = parse_control_plain(&plain).unwrap();
        assert_eq!(inner.kind, KIND_ACK);
        assert_eq!(inner.payload, vec![0, 1, 0, 2]);
        assert_eq!(inner.session, 3);
        assert_eq!(inner.transaction, 4);
    }

    #[test]
    fn file_header_parses_multi() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&2u16.to_be_bytes());
        for (id, size, name) in [(1u16, 10u64, "a.jpg"), (2u16, 20u64, "b.png")] {
            payload.extend_from_slice(&id.to_be_bytes());
            payload.extend_from_slice(&size.to_be_bytes());
            payload.extend_from_slice(&(name.len() as u16).to_be_bytes());
            payload.extend_from_slice(name.as_bytes());
        }
        let entries = parse_file_header(&payload).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.jpg");
        assert_eq!(entries[1].size, 20);
    }

    #[test]
    fn file_header_rejects_too_many_files() {
        let payload = 17u16.to_be_bytes();
        assert!(parse_file_header(&payload).is_err());
    }

    #[test]
    fn inner_header_detection() {
        let mut plain = Vec::new();
        plain.extend_from_slice(&3u16.to_be_bytes());
        plain.extend_from_slice(&4u32.to_be_bytes());
        plain.extend_from_slice(&1u16.to_be_bytes());
        plain.extend_from_slice(b"data");
        assert_eq!(inner_data_offset(&plain, 3, 4), 8);
        assert_eq!(inner_data_offset(&plain, 3, 5), 0);
        assert_eq!(inner_data_offset(b"plain", 3, 4), 0);
    }

    #[test]
    fn settings_parse_fixed_layout() {
        let mut payload = vec![0u8; 100];
        payload[0..2].copy_from_slice(&1472u16.to_be_bytes());
        payload[2..4].copy_from_slice(&2u16.to_be_bytes());
        payload[20..24].copy_from_slice(&0x100u32.to_be_bytes());
        payload[91] = 1;
        let settings = parse_settings(&payload).unwrap();
        assert_eq!(settings.mtu, 1472);
        assert_eq!(settings.connection_type, 2);
        assert_eq!(settings.header_enc, 1);
        assert_eq!(settings.caps_check, 0x100);
    }

    #[test]
    fn file_header_builder_roundtrips() {
        let files = vec![
            SendFile {
                path: PathBuf::from("a.txt"),
                name: "a.txt".into(),
                size: 3,
            },
            SendFile {
                path: PathBuf::from("b.jpg"),
                name: "b.jpg".into(),
                size: 10,
            },
        ];
        let payload = build_file_header(&files);
        let entries = parse_file_header(&payload).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[1].id, 2);
        assert_eq!(entries[1].size, 10);
    }

    #[test]
    fn file_headers_fragment_for_many_long_names() {
        let files: Vec<SendFile> = (0..16)
            .map(|index| SendFile {
                path: PathBuf::from(format!("f{index}.bin")),
                name: format!("file-{index}-{}", "x".repeat(100)),
                size: 10,
            })
            .collect();
        let chunks = build_file_headers(&files);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= 1400);
            assert_eq!(u16::from_be_bytes([chunk[0], chunk[1]]), 16);
        }
    }

    #[test]
    fn sender_settings_uses_caps_876() {
        let payload = settings_payload_with(876);
        let settings = parse_settings(&payload).unwrap();
        assert_eq!(settings.mtu, 1472);
        assert_eq!(settings.connection_type, 2);
        assert_eq!(settings.header_enc, 1);
        assert_eq!(settings.caps_check, 876);
    }

    #[test]
    fn data_frame_roundtrips() {
        let key = [7u8; 32];
        let id = 3u16;
        let seq = 9u32;
        let content = b"hello";
        let mut plain = Vec::new();
        plain.extend_from_slice(&id.to_be_bytes());
        plain.extend_from_slice(&seq.to_be_bytes());
        plain.extend_from_slice(&1u16.to_be_bytes());
        plain.extend_from_slice(content);
        let nonce = [1u8; 12];
        let sealed = crypto::seal_dfile_with_nonce(&key, &nonce, &plain).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&sealed);
        let (parsed_id, parsed_seq, cipher) = parse_data_header(&payload).unwrap();
        assert_eq!(parsed_id, id);
        assert_eq!(parsed_seq, seq);
        let decoded = decrypt_data(&key, cipher).unwrap();
        let offset = inner_data_offset(&decoded, id, seq);
        assert_eq!(&decoded[offset..], content);
    }
}
