//! 华为分享的 AES-128-GCM 通道与 DFile 数据帧加解密。
//!
//! 协议事实：DFile 数据帧 payload = `ciphertext || tag || nonce(12B)`，
//! 密钥取会话密钥前 16 字节，AAD 为 64 个 ASCII `A`；nonce 每帧随机。

use aes::Aes256;
use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce};

/// 控制通道：AES-256-GCM + 16 字节 nonce（协议事实）。
type Aes256Gcm16 = AesGcm<Aes256, U16>;

/// module21 内层帧：AES-256-GCM + 12 字节 nonce（AAD 为空）。
pub fn open_session(key: &[u8], nonce: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!("module21 nonce 必须是 12 字节，实际 {}", nonce.len()));
    }
    let key = key.get(..32).ok_or("module21 密钥不足 32 字节")?;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| format!("module21 初始化失败：{e}"))?;
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: &[],
            },
        )
        .map_err(|_| "module21 解密失败".to_string())
}

pub fn seal_session(
    key: &[u8],
    nonce: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!("module21 nonce 必须是 12 字节，实际 {}", nonce.len()));
    }
    let key = key.get(..32).ok_or("module21 密钥不足 32 字节")?;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| format!("module21 初始化失败：{e}"))?;
    cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad: &[],
            },
        )
        .map_err(|e| format!("module21 加密失败：{e}"))
}

pub const DFILE_AAD: [u8; 64] = [b'A'; 64];

fn cipher(key: &[u8]) -> Result<Aes128Gcm, String> {
    let key = key
        .get(..16)
        .ok_or("AES-GCM 密钥不足 16 字节")?;
    Aes128Gcm::new_from_slice(key).map_err(|e| format!("AES-128-GCM 初始化失败：{e}"))
}

fn cipher256(key: &[u8]) -> Result<Aes256Gcm16, String> {
    let key = key
        .get(..32)
        .ok_or("AES-256-GCM 密钥不足 32 字节")?;
    Aes256Gcm16::new_from_slice(key).map_err(|e| format!("AES-256-GCM 初始化失败：{e}"))
}

/// 控制通道（M9 mode2）：AES-256-GCM，16B nonce，空 AAD。
pub fn open_control(key: &[u8], nonce: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if nonce.len() != 16 {
        return Err(format!("控制通道 nonce 必须是 16 字节，实际 {}", nonce.len()));
    }
    cipher256(key)?
        .decrypt(
            Nonce::<U16>::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: &[],
            },
        )
        .map_err(|_| "控制通道解密失败".to_string())
}

pub fn seal_control(
    key: &[u8],
    nonce: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if nonce.len() != 16 {
        return Err(format!("控制通道 nonce 必须是 16 字节，实际 {}", nonce.len()));
    }
    cipher256(key)?
        .encrypt(
            Nonce::<U16>::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad: &[],
            },
        )
        .map_err(|e| format!("控制通道加密失败：{e}"))
}

pub fn open_channel(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!("AES-GCM nonce 必须是 12 字节，实际 {}", nonce.len()));
    }
    cipher(key)?
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| "AES-GCM 解密失败（密钥/nonce/AAD 不匹配或密文被篡改）".to_string())
}

pub fn seal_channel(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if nonce.len() != 12 {
        return Err(format!("AES-GCM nonce 必须是 12 字节，实际 {}", nonce.len()));
    }
    cipher(key)?
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|e| format!("AES-GCM 加密失败：{e}"))
}

/// 解 DFile 数据帧：`ciphertext || tag || nonce(12B)`。
pub fn open_dfile(key: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() < 16 + 12 {
        return Err("DFile 数据帧过短".to_string());
    }
    let (cipher_and_tag, nonce) = payload.split_at(payload.len() - 12);
    open_channel(key, nonce, &DFILE_AAD, cipher_and_tag)
}

/// 组 DFile 数据帧（nonce 由调用方提供，测试与后续发送方向用）。
pub fn seal_dfile_with_nonce(
    key: &[u8],
    nonce: &[u8; 12],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let mut out = seal_channel(key, nonce, &DFILE_AAD, plaintext)?;
    out.extend_from_slice(nonce);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nist_empty_plaintext_vector() {
        let key = [0u8; 16];
        let nonce = [0u8; 12];
        let out = seal_channel(&key, &nonce, &[], &[]).unwrap();
        let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "58e2fccefa7e3061367f1d57a4e7455a");
        let opened = open_channel(&key, &nonce, &[], &out).unwrap();
        assert!(opened.is_empty());
    }

    #[test]
    fn dfile_roundtrip_and_aad_check() {
        let key = [7u8; 16];
        let nonce = [3u8; 12];
        let plain = b"Vexto huawei share";
        let payload = seal_dfile_with_nonce(&key, &nonce, plain).unwrap();
        assert_eq!(open_dfile(&key, &payload).unwrap(), plain);

        // 改 AAD 必须失败（防止同密钥跨通道误用）。
        let mut wrong = Vec::new();
        wrong.extend_from_slice(b"not-64-A");
        assert!(open_channel(&key, &nonce, &wrong, &payload[..payload.len() - 12]).is_err());
    }

    #[test]
    fn control_channel_roundtrip() {
        let key = [5u8; 32];
        let nonce = [6u8; 16];
        let plain = b"user_confirm";
        let ct = seal_control(&key, &nonce, plain).unwrap();
        assert_eq!(open_control(&key, &nonce, &ct).unwrap(), plain);
        assert!(open_control(&[0u8; 16], &nonce, &ct).is_err());
    }

    #[test]
    fn rejects_short_payloads() {
        assert!(open_dfile(&[0u8; 16], &[0u8; 20]).is_err());
        assert!(open_channel(&[0u8; 8], &[0u8; 12], &[], &[]).is_err());
    }
}
