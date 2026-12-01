//! 华为分享的 CoAP 发现（UDP 5684）。
//!
//! 时序（协议事实）：
//! 1. 手机 → 本机：`CON POST /device_discover`，payload 是手机自己的设备 JSON。
//! 2. 本机 → 手机：4 字节空 ACK（code 0.00）。
//! 3. 本机 → 手机：另发一条新的 `CON POST /device_discover`，payload 是本机 JSON
//!    （Content-Format=50）。2 秒内同一手机只回一次。
//! 4. 手机 → 本机：空 ACK。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{coap, state};

/// 回复同一台手机的最小间隔。
const REPLY_THROTTLE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct DiscoveryCtx {
    pub alias: String,
    pub tcp_port: u16,
    pub device_id: String,
    pub interface_whitelist: String,
}

struct PhoneProbe {
    id: String,
    name: String,
    ip: String,
    model: String,
    port: u16,
}

/// 同一时间只跑一轮主动探测，避免发送页定时器与手动刷新叠加。
static PROBING: AtomicBool = AtomicBool::new(false);

pub fn run_udp(socket: UdpSocket, ctx: DiscoveryCtx, running: Arc<AtomicBool>) {
    let mut buf = vec![0u8; 4096];
    let mut last_reply: HashMap<IpAddr, Instant> = HashMap::new();
    let mut seq: u64 = 1;

    while running.load(Ordering::Relaxed) {
        match socket.recv_from(&mut buf) {
            Ok((n, peer)) => {
                for reply in handle_datagram(&buf[..n], peer, &ctx, &mut last_reply, seq) {
                    if let Err(e) = socket.send_to(&reply, peer) {
                        crate::dlog::dlog(&format!("huawei: 发现回复发送失败：{e}"));
                    }
                }
                seq = seq.wrapping_add(1);
                if last_reply.len() > 64 {
                    let now = Instant::now();
                    last_reply.retain(|_, at| now.duration_since(*at) < Duration::from_secs(60));
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                crate::dlog::dlog(&format!("huawei: UDP 接收失败：{e}"));
            }
        }
        state::expire_devices();
    }
}

fn handle_datagram(
    buf: &[u8],
    peer: SocketAddr,
    ctx: &DiscoveryCtx,
    last_reply: &mut HashMap<IpAddr, Instant>,
    seq: u64,
) -> Vec<Vec<u8>> {
    if !is_private(peer.ip()) {
        return Vec::new();
    }
    let message = match coap::decode(buf) {
        Ok(message) => message,
        Err(_) => return Vec::new(),
    };

    let mut replies = Vec::new();
    if message.kind == coap::TYPE_CON {
        replies.push(coap::encode(&coap::empty_ack(message.id)));
    }

    if message.code != coap::CODE_POST || message.uri_path() != "device_discover" {
        return replies;
    }

    let payload = trim_trailing_nuls(&message.payload);
    if payload.is_empty() {
        return replies;
    }

    let Some(local_ip) = local_ip_for(peer) else {
        return replies;
    };
    if !allowed_local_ip(local_ip, &ctx.interface_whitelist) {
        return replies;
    }
    let Some(probe) = parse_probe(payload, peer) else {
        return replies;
    };

    state::note_device(probe.id, probe.name, probe.ip, probe.model, probe.port);

    let now = Instant::now();
    let due = last_reply
        .get(&peer.ip())
        .map(|at| now.duration_since(*at) >= REPLY_THROTTLE)
        .unwrap_or(true);
    if !due {
        return replies;
    }
    last_reply.insert(peer.ip(), now);

    let advertisement = build_advertisement(ctx, local_ip, seq);
    let reply = coap::Message {
        kind: coap::TYPE_CON,
        code: coap::CODE_POST,
        id: next_message_id(seq),
        token: token_for(seq),
        options: vec![
            (coap::OPT_URI_PATH, b"device_discover".to_vec()),
            (coap::OPT_CONTENT_FORMAT, vec![50]),
        ],
        payload: with_trailing_nul(advertisement.into_bytes()),
    };
    replies.push(coap::encode(&reply));
    replies
}

/// 主动探测：发送页刷新/定时器调用。默认 1.5 s，夹在 0.5–3 s。
pub fn probe_devices(timeout_ms: Option<u64>) -> Vec<state::HuaweiDevice> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1500).clamp(500, 3000));
    if PROBING.swap(true, Ordering::SeqCst) {
        return state::devices();
    }
    let Some(ctx) = state::probe_context() else {
        PROBING.store(false, Ordering::SeqCst);
        return state::devices();
    };
    let mut targets: Vec<IpAddr> = state::devices()
        .iter()
        .filter_map(|device| device.ip.parse::<IpAddr>().ok())
        .collect();
    targets.sort();
    targets.dedup();
    targets.push(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)));
    targets.push(IpAddr::V4(Ipv4Addr::BROADCAST));
    probe_targets(&ctx, &targets, timeout);
    state::expire_devices();
    PROBING.store(false, Ordering::SeqCst);
    state::devices()
}

/// 发送前对单台设备补一次探测（端口未知或快照过期时）。
pub fn probe_one(ip: IpAddr, timeout_ms: Option<u64>) -> Option<state::HuaweiDevice> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1500).clamp(500, 3000));
    let ctx = state::probe_context()?;
    if !PROBING.swap(true, Ordering::SeqCst) {
        probe_targets(&ctx, &[ip], timeout);
        PROBING.store(false, Ordering::SeqCst);
    }
    state::devices()
        .into_iter()
        .find(|device| device.ip == ip.to_string())
}

fn probe_targets(ctx: &DiscoveryCtx, targets: &[IpAddr], timeout: Duration) {
    let socket = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(socket) => socket,
        Err(e) => {
            crate::dlog::dlog(&format!("huawei: 探测 socket 创建失败：{e}"));
            return;
        }
    };
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(150)));

    let rounds = 3u32;
    let round_timeout = timeout / rounds;
    let mut buf = vec![0u8; 4096];
    let mut seq: u64 = 1;
    for _ in 0..rounds {
        for target in targets {
            let local_ip = route_local_ip(*target);
            if !allowed_local_ip(local_ip, &ctx.interface_whitelist) {
                continue;
            }
            let advertisement = build_advertisement(ctx, local_ip, seq);
            let message = coap::Message {
                kind: coap::TYPE_CON,
                code: coap::CODE_POST,
                id: next_message_id(seq),
                token: token_for(seq),
                options: vec![
                    (coap::OPT_URI_PATH, b"device_discover".to_vec()),
                    (coap::OPT_CONTENT_FORMAT, vec![50]),
                ],
                payload: with_trailing_nul(advertisement.into_bytes()),
            };
            let dest = SocketAddr::new(*target, state::UDP_PORT);
            if let Err(e) = socket.send_to(&coap::encode(&message), dest) {
                crate::dlog::dlog(&format!("huawei: 探测发送到 {dest} 失败：{e}"));
            }
            seq = seq.wrapping_add(1);
        }

        let deadline = Instant::now() + round_timeout;
        while Instant::now() < deadline {
            match socket.recv_from(&mut buf) {
                Ok((n, peer)) => {
                    if !is_private(peer.ip()) {
                        continue;
                    }
                    if let Some(probe) = parse_probe(&buf[..n], peer) {
                        state::note_device(
                            probe.id,
                            probe.name,
                            probe.ip,
                            probe.model,
                            probe.port,
                        );
                    }
                }
                Err(ref e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    crate::dlog::dlog(&format!("huawei: 探测接收失败：{e}"));
                    return;
                }
            }
        }
    }
}

fn route_local_ip(target: IpAddr) -> IpAddr {
    local_ip_for(SocketAddr::new(target, state::UDP_PORT))
        .filter(|ip| !ip.is_unspecified())
        .or_else(|| {
            local_ip_for(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                53,
            ))
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

fn parse_probe(payload: &[u8], peer: SocketAddr) -> Option<PhoneProbe> {
    let text = trim_trailing_nuls(payload);
    if text.is_empty() {
        return None;
    }
    let stream = serde_json::Deserializer::from_slice(text).into_iter::<Value>();
    for value in stream.flatten() {
        if let Some(probe) = probe_from_value(&value, peer) {
            return Some(probe);
        }
    }
    None
}

fn probe_from_value(value: &Value, peer: SocketAddr) -> Option<PhoneProbe> {
    // 手机自报的 wlanIp 必须与 UDP 源一致（协议事实里的来源校验）。
    let wlan_ip = value.get("wlanIp").and_then(Value::as_str).unwrap_or("");
    if !wlan_ip.is_empty() && wlan_ip != peer.ip().to_string() {
        return None;
    }
    if value.get("bType").and_then(Value::as_u64).unwrap_or(5) != 5 {
        return None;
    }
    // type 12 是电脑；只接收手机/平板等非电脑设备。
    if value.get("type").and_then(Value::as_u64).unwrap_or(0) == 12 {
        return None;
    }

    let raw_id = value
        .get("deviceId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = parse_udid(raw_id).unwrap_or_else(|| peer.ip().to_string());
    let name = value
        .get("devicename")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let model = value
        .get("model")
        .or_else(|| value.get("deviceModel"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let port = value
        .get("serviceData")
        .and_then(Value::as_str)
        .and_then(parse_service_port)
        .unwrap_or(0);

    Some(PhoneProbe {
        id: id.chars().take(64).collect(),
        name: name.chars().take(64).collect(),
        ip: peer.ip().to_string(),
        model: model.chars().take(64).collect(),
        port,
    })
}

/// `serviceData` 形如 `port:33651,`；容忍无逗号、空串与非法值。
pub fn parse_service_port(service_data: &str) -> Option<u16> {
    service_data.split(',').find_map(|part| {
        let value = part.trim().strip_prefix("port:")?.trim();
        value.parse::<u16>().ok().filter(|port| *port > 0)
    })
}

/// `deviceId` 的值本身是 JSON 字符串：`{"UDID":"..."}`。
fn parse_udid(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        if let Some(udid) = value.get("UDID").and_then(Value::as_str) {
            return Some(udid.to_string());
        }
    }
    Some(raw.to_string())
}

fn build_advertisement(ctx: &DiscoveryCtx, local_ip: IpAddr, seq: u64) -> String {
    json!({
        "deviceId": json!({ "UDID": ctx.device_id }).to_string(),
        "devicename": ctx.alias,
        "type": 12,
        "mode": 10,
        "deviceHash": "",
        "serviceData": format!("port:{},", ctx.tcp_port),
        "extendServiceData": "osType:2,nbVer:9,rssi:-58,abl:8",
        "wlanIp": local_ip.to_string(),
        "capabilityBitmap": [256],
        "bType": 5,
        "seqNo": seq,
    })
    .to_string()
}

fn local_ip_for(peer: SocketAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(peer).ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
}

pub(crate) fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn allowed_local_ip(local_ip: IpAddr, whitelist: &str) -> bool {
    let whitelist = whitelist.trim();
    if whitelist.is_empty() {
        return true;
    }
    let ip = local_ip.to_string();
    whitelist
        .split(',')
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty())
        .any(|prefix| ip.starts_with(prefix))
}

fn next_message_id(seq: u64) -> u16 {
    (seq as u16).wrapping_mul(31).wrapping_add(0xA55A)
}

fn token_for(seq: u64) -> Vec<u8> {
    let bytes = seq.to_le_bytes();
    vec![bytes[0] ^ 0x5A, bytes[1], bytes[2], bytes[3]]
}

fn with_trailing_nul(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() != Some(&0) {
        bytes.push(0);
    }
    bytes
}

fn trim_trailing_nuls(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    &bytes[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn peer() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::new(192, 168, 1, 5), 5684))
    }

    fn phone_json(wlan: &str) -> Vec<u8> {
        format!(
            r#"{{"deviceId":"{{\"UDID\":\"A1B2C3D4E5F6\"}}","devicename":"Mate 60","type":14,"mode":1,"bType":5,"wlanIp":"{wlan}","serviceData":"port:33651,","capabilityBitmap":[256]}}"#
        )
        .into_bytes()
    }

    #[test]
    fn parses_phone_probe() {
        let probe = parse_probe(&phone_json("192.168.1.5"), peer()).unwrap();
        assert_eq!(probe.id, "A1B2C3D4E5F6");
        assert_eq!(probe.name, "Mate 60");
        assert_eq!(probe.ip, "192.168.1.5");
        assert_eq!(probe.port, 33651);
    }

    #[test]
    fn service_port_variants() {
        assert_eq!(parse_service_port("port:33651,"), Some(33651));
        assert_eq!(parse_service_port("port:33651"), Some(33651));
        assert_eq!(parse_service_port("foo:1, port:40000 ,bar:2"), Some(40000));
        assert_eq!(parse_service_port(""), None);
        assert_eq!(parse_service_port("port:0,"), None);
        assert_eq!(parse_service_port("port:abc,"), None);
    }

    #[test]
    fn parses_first_json_object_in_concatenated_payload() {
        let payload = format!(
            "{}{}",
            String::from_utf8(phone_json("192.168.1.5")).unwrap(),
            r#"{"deviceId":"{\"UDID\":\"FFFF\"}","devicename":"Other","type":14,"bType":5,"wlanIp":"192.168.1.5"}"#
        );
        let probe = parse_probe(payload.as_bytes(), peer()).unwrap();
        assert_eq!(probe.id, "A1B2C3D4E5F6");
    }

    #[test]
    fn rejects_foreign_wlan_ip_and_pc_type() {
        assert!(parse_probe(&phone_json("192.168.1.99"), peer()).is_none());
        let pc = br#"{"deviceId":"x","type":12,"bType":5,"wlanIp":"192.168.1.5"}"#;
        assert!(parse_probe(pc, peer()).is_none());
    }

    #[test]
    fn advertisement_contains_required_fields() {
        let ctx = DiscoveryCtx {
            alias: "我的电脑".into(),
            tcp_port: 38790,
            device_id: "A1B2C3D4E5F6".into(),
            interface_whitelist: String::new(),
        };
        let text = build_advertisement(&ctx, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9)), 7);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], 12);
        assert_eq!(value["mode"], 10);
        assert_eq!(value["bType"], 5);
        assert_eq!(value["serviceData"], "port:38790,");
        assert_eq!(value["wlanIp"], "192.168.1.9");
        assert_eq!(value["capabilityBitmap"][0], 256);
        assert!(value["deviceId"].as_str().unwrap().contains("UDID"));
    }

    #[test]
    fn private_ip_filter() {
        assert!(is_private(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))));
        assert!(is_private(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))));
        assert!(!is_private(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(allowed_local_ip(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9)),
            "192.168.1.,10."
        ));
        assert!(!allowed_local_ip(
            IpAddr::V4(Ipv4Addr::new(192, 168, 2, 9)),
            "192.168.1."
        ));
    }
}
