//! SoftBus 24 字节帧头（小端 `<IIQII`）。
//!
//! magic `0xBABEFACE` + module + seq + flags + len。module 8 认证 opening、
//! 9 TLV envelope、6 bytes 会话、17 file 会话、21 AES-GCM channel frame。

pub const MAGIC: u32 = 0xBABE_FACE;
pub const HEADER_LEN: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub module: u32,
    pub seq: u64,
    pub flags: u32,
    pub len: u32,
}

impl Header {
    pub fn new(module: u32, seq: u64, flags: u32, len: u32) -> Self {
        Self {
            magic: MAGIC,
            module,
            seq,
            flags,
            len,
        }
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..8].copy_from_slice(&self.module.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..20].copy_from_slice(&self.flags.to_le_bytes());
        out[20..24].copy_from_slice(&self.len.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        let header = Self::decode_any(buf)?;
        if header.magic != MAGIC {
            return Err(format!("SoftBus magic 不符：0x{:08X}", header.magic));
        }
        Ok(header)
    }

    /// MetaNode / 端点帧的内层头使用 0xFFFF00xx，不是 BABEFACE；
    /// 这里只解析字段，不校验 magic。
    pub fn decode_any(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < HEADER_LEN {
            return Err("SoftBus 头不足 24 字节".to_string());
        }
        Ok(Self {
            magic: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            module: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            seq: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            len: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_header() {
        let header = Header::new(8, 0x0102_0304_0506_0708, 0x94, 4096);
        let bytes = header.encode();
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(Header::decode(&bytes).unwrap(), header);
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = Header::new(9, 1, 0, 0).encode();
        bytes[0] ^= 0xFF;
        assert!(Header::decode(&bytes).is_err());
        assert!(Header::decode(&[0u8; 4]).is_err());
    }
}
