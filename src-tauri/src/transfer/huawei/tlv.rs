//! 华为分享自定义 TLV 与变长整数。
//!
//! 变长整数是「小端 7-bit 分组 + 末字节 bit7=1」（与 protobuf 的 LEB128 相反）：
//! 0 → `80`，127 → `FF`，128 → `00 81`，16383 → `7F FF`。
//! TLV body 为 `[varint tag][varint len][value]` 的连续拼接。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tlv {
    pub tag: u64,
    pub value: Vec<u8>,
}

pub fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        let byte = *buf.get(*pos).ok_or("varint 被截断")?;
        *pos += 1;
        let group = (byte & 0x7F) as u64;
        value |= group
            .checked_shl(shift)
            .ok_or("varint 溢出")?;
        if byte & 0x80 != 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err("varint 过长".to_string());
        }
    }
}

pub fn write_varint(value: u64, out: &mut Vec<u8>) {
    let mut v = value;
    loop {
        let group = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(group | 0x80);
            return;
        }
        out.push(group);
    }
}

pub fn parse(buf: &[u8]) -> Result<Vec<Tlv>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let len = read_varint(buf, &mut pos)? as usize;
        let end = pos.checked_add(len).ok_or("TLV 长度溢出")?;
        if end > buf.len() {
            return Err("TLV value 被截断".to_string());
        }
        out.push(Tlv {
            tag,
            value: buf[pos..end].to_vec(),
        });
        pos = end;
    }
    Ok(out)
}

pub fn encode(items: &[Tlv]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        write_varint(item.tag, &mut out);
        write_varint(item.value.len() as u64, &mut out);
        out.extend_from_slice(&item.value);
    }
    out
}

pub fn get(items: &[Tlv], tag: u64) -> Option<&[u8]> {
    items
        .iter()
        .find(|item| item.tag == tag)
        .map(|item| item.value.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_matches_protocol_examples() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[0x80]),
            (127, &[0xFF]),
            (128, &[0x00, 0x81]),
            (16383, &[0x7F, 0xFF]),
        ];
        for (value, expected) in cases {
            let mut out = Vec::new();
            write_varint(*value, &mut out);
            assert_eq!(&out, expected, "编码 {value} 不符");
            let mut pos = 0;
            assert_eq!(read_varint(expected, &mut pos).unwrap(), *value);
            assert_eq!(pos, expected.len());
        }
    }

    #[test]
    fn body_roundtrip_and_nested_value() {
        let inner = encode(&[
            Tlv {
                tag: 1,
                value: b"1".to_vec(),
            },
            Tlv {
                tag: 3,
                value: b"harmony".to_vec(),
            },
        ]);
        let items = vec![
            Tlv {
                tag: 6,
                value: inner.clone(),
            },
            Tlv {
                tag: 9,
                value: vec![0, 1, 2],
            },
        ];
        let bytes = encode(&items);
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed, items);
        assert_eq!(get(&parsed, 6), Some(inner.as_slice()));
        let nested = parse(get(&parsed, 6).unwrap()).unwrap();
        assert_eq!(get(&nested, 1), Some(b"1".as_slice()));
    }

    #[test]
    fn rejects_truncated_body() {
        assert!(parse(&[0x81]).is_err());
        assert!(parse(&[0x81, 0x81]).is_err());
    }
}
