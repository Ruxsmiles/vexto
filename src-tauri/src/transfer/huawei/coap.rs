//! 最小 CoAP 编解码（只覆盖华为分享发现用到的子集）。
//!
//! 报文：4 字节头（ver/type/TKL, code, message-id）+ token + options + 0xFF + payload。
//! option 的 delta/length 支持 13/14 扩展；15 保留位直接拒绝。

pub const TYPE_CON: u8 = 0;
pub const TYPE_NON: u8 = 1;
pub const TYPE_ACK: u8 = 2;
pub const TYPE_RST: u8 = 3;

pub const CODE_EMPTY: u8 = 0;
pub const CODE_POST: u8 = 2;

pub const OPT_URI_HOST: u32 = 3;
pub const OPT_URI_PATH: u32 = 11;
pub const OPT_CONTENT_FORMAT: u32 = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: u8,
    pub code: u8,
    pub id: u16,
    pub token: Vec<u8>,
    /// 按 option number 升序保存。
    pub options: Vec<(u32, Vec<u8>)>,
    pub payload: Vec<u8>,
}

impl Message {
    /// Uri-Path 多个分段时用 `/` 连接（华为分享只有一段 `device_discover`）。
    pub fn uri_path(&self) -> String {
        let mut parts = Vec::new();
        for (num, value) in &self.options {
            if *num == OPT_URI_PATH {
                parts.push(String::from_utf8_lossy(value).into_owned());
            }
        }
        parts.join("/")
    }

    /// Content-Format option（无符号整数，通常 0–2 字节）。
    pub fn content_format(&self) -> Option<u16> {
        let value = self
            .options
            .iter()
            .find(|(num, _)| *num == OPT_CONTENT_FORMAT)
            .map(|(_, v)| v)?;
        let mut out = 0u16;
        for b in value {
            out = (out << 8) | *b as u16;
        }
        Some(out)
    }
}

/// 4 字节空 ACK（code 0.00，无 token/option/payload）。
pub fn empty_ack(id: u16) -> Message {
    Message {
        kind: TYPE_ACK,
        code: CODE_EMPTY,
        id,
        token: Vec::new(),
        options: Vec::new(),
        payload: Vec::new(),
    }
}

pub fn decode(buf: &[u8]) -> Result<Message, String> {
    if buf.len() < 4 {
        return Err("CoAP 报文短于 4 字节".to_string());
    }
    let version = buf[0] >> 6;
    if version != 1 {
        return Err(format!("不支持的 CoAP 版本：{version}"));
    }
    let kind = (buf[0] >> 4) & 0x03;
    let tkl = (buf[0] & 0x0F) as usize;
    if tkl > 8 {
        return Err(format!("非法 token 长度：{tkl}"));
    }
    if buf.len() < 4 + tkl {
        return Err("token 被截断".to_string());
    }
    let code = buf[1];
    let id = u16::from_be_bytes([buf[2], buf[3]]);
    let token = buf[4..4 + tkl].to_vec();

    let mut idx = 4 + tkl;
    let mut options = Vec::new();
    let mut option_number: u32 = 0;

    while idx < buf.len() {
        let first = buf[idx];
        idx += 1;
        if first == 0xFF {
            if idx >= buf.len() {
                return Err("payload marker 后没有 payload".to_string());
            }
            return Ok(Message {
                kind,
                code,
                id,
                token,
                options,
                payload: buf[idx..].to_vec(),
            });
        }

        let mut delta = (first >> 4) as u32;
        let mut length = (first & 0x0F) as u32;

        delta = match delta {
            13 => {
                let ext = *buf.get(idx).ok_or("option delta 扩展字节缺失")? as u32;
                idx += 1;
                ext + 13
            }
            14 => {
                let hi = *buf.get(idx).ok_or("option delta 扩展字节缺失")? as u32;
                let lo = *buf.get(idx + 1).ok_or("option delta 扩展字节缺失")? as u32;
                idx += 2;
                (hi << 8 | lo) + 269
            }
            15 => return Err("option delta 保留值 15".to_string()),
            other => other,
        };

        length = match length {
            13 => {
                let ext = *buf.get(idx).ok_or("option length 扩展字节缺失")? as u32;
                idx += 1;
                ext + 13
            }
            14 => {
                let hi = *buf.get(idx).ok_or("option length 扩展字节缺失")? as u32;
                let lo = *buf.get(idx + 1).ok_or("option length 扩展字节缺失")? as u32;
                idx += 2;
                (hi << 8 | lo) + 269
            }
            15 => return Err("option length 保留值 15".to_string()),
            other => other,
        };

        option_number = option_number
            .checked_add(delta)
            .ok_or("option number 溢出")?;
        let end = idx
            .checked_add(length as usize)
            .ok_or("option length 溢出")?;
        if end > buf.len() {
            return Err("option 值被截断".to_string());
        }
        options.push((
            option_number,
            buf[idx..end].to_vec(),
        ));
        idx = end;
    }

    Ok(Message {
        kind,
        code,
        id,
        token,
        options,
        payload: Vec::new(),
    })
}

pub fn encode(msg: &Message) -> Vec<u8> {
    let tkl = msg.token.len().min(8);
    let mut out = Vec::with_capacity(4 + tkl + 32 + msg.payload.len());
    out.push(0x40 | ((msg.kind & 0x03) << 4) | tkl as u8);
    out.push(msg.code);
    out.extend_from_slice(&msg.id.to_be_bytes());
    out.extend_from_slice(&msg.token[..tkl]);

    let mut options = msg.options.clone();
    options.sort_by_key(|(num, _)| *num);
    let mut last: u32 = 0;
    for (number, value) in options {
        let delta = number.saturating_sub(last);
        let (delta_nibble, delta_ext) = nibble_and_ext(delta);
        let (length_nibble, length_ext) = nibble_and_ext(value.len() as u32);
        out.push((delta_nibble << 4) | length_nibble);
        out.extend_from_slice(&delta_ext);
        out.extend_from_slice(&length_ext);
        out.extend_from_slice(&value);
        last = number;
    }

    if !msg.payload.is_empty() {
        out.push(0xFF);
        out.extend_from_slice(&msg.payload);
    }
    out
}

fn nibble_and_ext(value: u32) -> (u8, Vec<u8>) {
    if value < 13 {
        (value as u8, Vec::new())
    } else if value < 269 {
        (13, vec![(value - 13) as u8])
    } else {
        let v = value - 269;
        (14, vec![(v >> 8) as u8, v as u8])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ack_is_four_bytes() {
        let bytes = encode(&empty_ack(0x1234));
        assert_eq!(bytes, vec![0x60, 0x00, 0x12, 0x34]);
    }

    /// 手机探测的实际字节布局：CON POST + Uri-Path(15B) + Content-Format=50 + payload。
    #[test]
    fn decode_report_example() {
        let mut buf = vec![0x42, 0x02, 0x12, 0x34, 0xAB, 0xCD];
        buf.extend_from_slice(&[0xBD, 0x02]);
        buf.extend_from_slice(b"device_discover");
        buf.extend_from_slice(&[0x11, 0x32, 0xFF]);
        buf.extend_from_slice(br#"{"deviceId":"x"}"#);
        buf.push(0x00);

        let msg = decode(&buf).unwrap();
        assert_eq!(msg.kind, TYPE_CON);
        assert_eq!(msg.code, CODE_POST);
        assert_eq!(msg.id, 0x1234);
        assert_eq!(msg.token, vec![0xAB, 0xCD]);
        assert_eq!(msg.uri_path(), "device_discover");
        assert_eq!(msg.content_format(), Some(50));
        let mut expected_payload = br#"{"deviceId":"x"}"#.to_vec();
        expected_payload.push(0);
        assert_eq!(msg.payload, expected_payload);
    }

    #[test]
    fn roundtrip_with_extended_options() {
        let msg = Message {
            kind: TYPE_CON,
            code: CODE_POST,
            id: 0x0102,
            token: vec![1, 2, 3, 4],
            options: vec![
                (OPT_URI_PATH, b"device_discover".to_vec()),
                (OPT_CONTENT_FORMAT, vec![50]),
            ],
            payload: b"hello".to_vec(),
        };
        let decoded = decode(&encode(&msg)).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn rejects_truncated_and_reserved() {
        assert!(decode(&[0x40]).is_err());
        assert!(decode(&[0x4F, 0x02, 0x00, 0x01]).is_err());
        // option 15 是保留值
        assert!(decode(&[0x40, 0x02, 0x00, 0x01, 0xF0]).is_err());
    }
}
