//! 华为分享的设备身份：持久 RSA-2048、设备 ID、OAEP 会话密钥加密。
//!
//! 设备 ID = HMAC-SHA256(key = SPKI DER 前 16 字节, msg = SPKI DER) 前 6 字节，
//! 大写十六进制（12 字符）。envelope 里的 device_hash 取同一 HMAC 的前 8 字节。

use std::path::Path;

use hmac::{Hmac, Mac};
use rsa::pkcs8::{
    DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding,
};
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub struct HwIdentity {
    pub(crate) private: RsaPrivateKey,
    pub pub_spki_der: Vec<u8>,
    pub device_id: String,
    /// envelope 头的 16 字节大写 ASCII 十六进制（HMAC 前 8 字节的 hex）。
    pub device_hash: [u8; 16],
    /// MetaNode 的 64 位十六进制 ID（完整 HMAC-SHA256）。
    pub meta_node_id: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredIdentity {
    key_pem: String,
}

/// 从数据目录加载身份；文件缺失/损坏时重新生成并尽力落盘。
pub fn load_or_generate(path: &Path) -> Result<HwIdentity, String> {
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(stored) = serde_json::from_str::<StoredIdentity>(&text) {
            if let Ok(key) = RsaPrivateKey::from_pkcs8_pem(&stored.key_pem) {
                return from_key(key);
            }
        }
    }

    let mut rng = rsa::rand_core::OsRng;
    let key = RsaPrivateKey::new(&mut rng, 2048)
        .map_err(|e| format!("生成华为分享 RSA 身份失败：{e}"))?;
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| format!("导出华为分享私钥失败：{e}"))?;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stored = serde_json::to_string_pretty(&StoredIdentity {
        key_pem: pem.to_string(),
    })
    .map_err(|e| format!("序列化华为分享身份失败：{e}"))?;
    if let Err(e) = std::fs::write(path, stored) {
        // 落盘失败不阻断：本次运行仍可用，只是重启后手机会重新识别本机。
        crate::dlog::dlog(&format!("huawei: 身份落盘失败：{e}"));
    }

    from_key(key)
}

fn from_key(private: RsaPrivateKey) -> Result<HwIdentity, String> {
    let pub_spki_der = private
        .to_public_key()
        .to_public_key_der()
        .map_err(|e| format!("导出华为分享公钥失败：{e}"))?
        .as_bytes()
        .to_vec();
    let mac = hmac_sha256(pub_spki_der.get(..16).unwrap_or(&pub_spki_der), &pub_spki_der);
    let device_id = hex_upper(&mac[..6]);
    let mut device_hash = [0u8; 16];
    device_hash.copy_from_slice(hex_upper(&mac[..8]).as_bytes());
    let meta_node_id = hex_upper(&mac);
    Ok(HwIdentity {
        private,
        pub_spki_der,
        device_id,
        device_hash,
        meta_node_id,
    })
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(msg);
    let out = mac.finalize().into_bytes();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&out);
    bytes
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

impl HwIdentity {
    /// 用手机公钥做 RSA-OAEP（确认新会话密钥用）。
    pub fn encrypt_to_peer(
        &self,
        peer_spki_der: &[u8],
        plaintext: &[u8],
        secure_version: u8,
    ) -> Result<Vec<u8>, String> {
        let peer = RsaPublicKey::from_public_key_der(peer_spki_der)
            .map_err(|e| format!("解析手机公钥失败：{e}"))?;
        let mut rng = rsa::rand_core::OsRng;
        if secure_version == 1 {
            peer.encrypt(
                &mut rng,
                Oaep::new_with_mgf_hash::<Sha256, Sha1>(),
                plaintext,
            )
            .map_err(|e| format!("OAEP 加密确认失败：{e}"))
        } else {
            peer.encrypt(&mut rng, Oaep::new::<Sha256>(), plaintext)
                .map_err(|e| format!("OAEP 加密确认失败：{e}"))
        }
    }

    /// 解密手机用 RSA-OAEP 发来的挑战（TLV6→TLV3→48B）。
    pub fn decrypt_session_key(
        &self,
        ciphertext: &[u8],
        secure_version: u8,
    ) -> Result<Vec<u8>, String> {
        let result = if secure_version == 1 {
            self.private
                .decrypt(Oaep::new_with_mgf_hash::<Sha256, Sha1>(), ciphertext)
        } else {
            self.private.decrypt(Oaep::new::<Sha256>(), ciphertext)
        };
        result.map_err(|e| format!("OAEP 解密会话密钥失败：{e}"))
    }

    /// 用手机的公钥加密 16B nonce + 32B 会话密钥。
    /// `secure_version = 1` 时 MGF1 用 SHA-1，否则用 SHA-256（协议事实）。
    pub fn encrypt_session_key(
        &self,
        peer_spki_der: &[u8],
        nonce: &[u8; 16],
        key: &[u8; 32],
        secure_version: u8,
    ) -> Result<Vec<u8>, String> {
        let peer = RsaPublicKey::from_public_key_der(peer_spki_der)
            .map_err(|e| format!("解析手机公钥失败：{e}"))?;
        let mut plain = Vec::with_capacity(48);
        plain.extend_from_slice(nonce);
        plain.extend_from_slice(key);
        let mut rng = rsa::rand_core::OsRng;
        if secure_version == 1 {
            peer.encrypt(
                &mut rng,
                Oaep::new_with_mgf_hash::<Sha256, Sha1>(),
                &plain,
            )
            .map_err(|e| format!("OAEP 加密会话密钥失败：{e}"))
        } else {
            peer.encrypt(&mut rng, Oaep::new::<Sha256>(), &plain)
                .map_err(|e| format!("OAEP 加密会话密钥失败：{e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let unique = format!("vexto_hw_ident_{tag}_{}", std::process::id());
        std::env::temp_dir().join(unique).join("identity.json")
    }

    fn small_identity() -> HwIdentity {
        let mut rng = rsa::rand_core::OsRng;
        let key = RsaPrivateKey::new(&mut rng, 1024).unwrap();
        from_key(key).unwrap()
    }

    #[test]
    fn device_id_is_stable_and_12_hex() {
        let id = small_identity();
        assert_eq!(id.device_id.len(), 12);
        assert!(id.device_id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id.device_id, id.device_id.to_uppercase());

        let path = temp_path("stable");
        let first = load_or_generate(&path).unwrap();
        let second = load_or_generate(&path).unwrap();
        assert_eq!(first.device_id, second.device_id);
        assert_eq!(first.pub_spki_der, second.pub_spki_der);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn oaep_roundtrip_both_mgf_hashes() {
        let peer = small_identity();
        let me = small_identity();
        let nonce = [7u8; 16];
        let key = [9u8; 32];

        let ct = me
            .encrypt_session_key(&peer.pub_spki_der, &nonce, &key, 0)
            .unwrap();
        let plain = peer
            .private
            .decrypt(Oaep::new::<Sha256>(), &ct)
            .unwrap();
        assert_eq!(&plain[..16], &nonce);
        assert_eq!(&plain[16..], &key);

        let ct1 = me
            .encrypt_session_key(&peer.pub_spki_der, &nonce, &key, 1)
            .unwrap();
        let plain1 = peer
            .private
            .decrypt(Oaep::new_with_mgf_hash::<Sha256, Sha1>(), &ct1)
            .unwrap();
        assert_eq!(&plain1[..16], &nonce);
        assert_eq!(&plain1[16..], &key);
    }
}
