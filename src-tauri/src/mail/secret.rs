//! 邮件授权码的 DPAPI 加密（M1）。
//!
//! 配置里只允许出现 `password_enc`；明文只在内存里短暂存在。DPAPI 的密文
//! 绑定当前 Windows 用户 / 机器，**配置复制到另一台电脑或另一个用户下无法
//! 解密**，这是有意的代价（没有明文回退），UI 会提示重新输入授权码。
//!
//! 不引入 OAuth2：Outlook / M365 基本封了基本认证，首版文档写明不支持。

use base64::{engine::general_purpose::STANDARD, Engine as _};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// 存储前缀。带这个前缀的值可以直接写回配置，重复加密是幂等的。
pub const PREFIX: &str = "dpapi:v1:";

/// 固定的附加熵：避免同机其他程序直接调用 DPAPI 解出邮件授权码。
const ENTROPY: &[u8] = b"vexto.mail.v1";

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// 加密。空串原样返回（没有密码的账号测试时允许空）；已带前缀的值原样返回。
pub fn protect(plain: &str) -> Result<String, String> {
    if plain.is_empty() || plain.starts_with(PREFIX) {
        return Ok(plain.to_string());
    }
    let input = blob(plain.as_bytes());
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|e| format!("授权码加密失败：{e}"))?;
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let encoded = STANDARD.encode(bytes);
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
    }
    Ok(format!("{PREFIX}{encoded}"))
}

/// 解密。只接受 `dpapi:v1:` 前缀；解密失败给出「重新输入授权码」的提示。
pub fn unprotect(enc: &str) -> Result<String, String> {
    if enc.is_empty() {
        return Ok(String::new());
    }
    let Some(body) = enc.strip_prefix(PREFIX) else {
        return Err("授权码不是本机保存的密文，请重新输入".to_string());
    };
    let bytes = STANDARD
        .decode(body)
        .map_err(|_| "授权码密文损坏，请重新输入".to_string())?;
    let input = blob(&bytes);
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|_| "密码无法解密，请重新输入授权码".to_string())?;
    }
    let plain = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let text = String::from_utf8_lossy(plain).into_owned();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
    }
    Ok(text)
}

/// 给「测试未保存草稿」用：有前缀走解密，没有就按明文处理。
///
/// 只应作用于草稿；写配置的路径必须走 [`protect`]，绝不能把明文落盘。
#[allow(dead_code)] // M2 发信草稿会用到
pub fn unseal_or_plain(value: &str) -> Result<String, String> {
    if value.starts_with(PREFIX) {
        unprotect(value)
    } else {
        Ok(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_protect_unprotect() {
        let plain = "abcd1234efgh";
        let enc = protect(plain).expect("加密应成功");
        assert!(enc.starts_with(PREFIX), "密文必须带前缀：{enc}");
        assert_ne!(enc, plain);
        assert_eq!(unprotect(&enc).unwrap(), plain);
    }

    #[test]
    fn empty_and_already_sealed_are_kept() {
        assert_eq!(protect("").unwrap(), "");
        assert_eq!(unprotect("").unwrap(), "");
        let enc = protect("secret").unwrap();
        assert_eq!(protect(&enc).unwrap(), enc, "重复加密必须幂等");
    }

    #[test]
    fn unseal_or_plain_accepts_drafts() {
        assert_eq!(unseal_or_plain("draft-password").unwrap(), "draft-password");
        let enc = protect("draft-password").unwrap();
        assert_eq!(unseal_or_plain(&enc).unwrap(), "draft-password");
    }

    #[test]
    fn corrupt_or_plain_sealed_value_is_rejected() {
        // 没有前缀的值不能当密文解：配置里绝不该出现明文。
        assert!(unprotect("plain-text").is_err());
        assert!(unprotect("dpapi:v1:not-base64!!").is_err());
        // 能解 base64 但不是 DPAPI 密文 → 解密失败。
        assert!(unprotect("dpapi:v1:YWJjZA==").is_err());
    }
}
