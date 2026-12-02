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

#[derive(Clone)]
struct PhoneProbe {
    id: String,
    name: String,
    ip: String,
    model: String,
    port: u16,
}
/// 同一时间只跑一轮主动探测，避免发送页定时器与手动刷新叠加。
static PROBING: AtomicBool = AtomicBool::new(false);

pub fn run_udp(
    socket: UdpSocket,
    ctx: DiscoveryCtx,
    running: Arc<AtomicBool>,
    probe_rx: std::sync::mpsc::Receiver<ProbeRequest>,
) {
    let mut buf = vec![0u8; 4096];
    let mut last_reply: HashMap<IpAddr, Instant> = HashMap::new();
    let mut seq: u64 = 1;
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));

    while running.load(Ordering::Relaxed) {
        while let Ok(request) = probe_rx.try_recv() {
            send_probe_rounds(&socket, &ctx, &request.targets, &mut seq);
        }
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
        Err(_) => {
            // 少数设备会直接回裸 JSON；能解析就入库，不能就丢弃。
            if let Some(probe) = parse_probe(buf, peer) {
                state::note_device(probe.id, probe.name, probe.ip, probe.model, probe.port);
            }
            return Vec::new();
        }
    };

    let mut replies = Vec::new();
    if message.kind == coap::TYPE_CON {
        replies.push(coap::encode(&coap::empty_ack(message.id)));
    }

    // 手机对主动探测的回复可能是 ACK / NON / 2.05，不只 CON POST；
    // 只要带设备 JSON 就入库。
    let payload = trim_trailing_nuls(&message.payload);
    let probe = if payload.is_empty() {
        None
    } else {
        parse_probe(payload, peer)
    };
    if let Some(found) = &probe {
        state::note_device(
            found.id.clone(),
            found.name.clone(),
            found.ip.clone(),
            found.model.clone(),
            found.port,
        );
    }

    if message.code != coap::CODE_POST || message.uri_path() != "device_discover" {
        return replies;
    }

    if probe.is_none() || payload.is_empty() {
        return replies;
    }

    let Some(local_ip) = local_ip_for(peer) else {
        return replies;
    };
    if !allowed_local_ip(local_ip, &ctx.interface_whitelist) {
        return replies;
    }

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

/// 一次主动探测的目标：目标 IP + 本机在该网段的源 IP（用于 wlanIp）。
#[derive(Clone, Debug)]
pub struct ProbeTarget {
    pub ip: IpAddr,
    pub local_ip: IpAddr,
}

#[derive(Clone, Debug)]
pub struct ProbeRequest {
    pub targets: Vec<ProbeTarget>,
}

/// 主动探测：发送页刷新/定时器调用。默认 1.5 s。
/// `full` = 扫描本机各私网网段的 /24；否则只探测已知设备。
pub fn probe_devices(timeout_ms: Option<u64>, full: bool) -> Vec<state::HuaweiDevice> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1500).clamp(500, 3000));
    if PROBING.swap(true, Ordering::SeqCst) {
        return state::devices();
    }
    if state::probe_context().is_none() {
        PROBING.store(false, Ordering::SeqCst);
        return state::devices();
    }
    let targets = probe_targets(full);
    if targets.is_empty() {
        PROBING.store(false, Ordering::SeqCst);
        return state::devices();
    }
    if let Err(e) = state::send_probe_request(ProbeRequest { targets }) {
        crate::dlog::dlog(&format!("huawei: 探测请求发送失败：{e}"));
        PROBING.store(false, Ordering::SeqCst);
        return state::devices();
    }
    std::thread::sleep(timeout);
    state::expire_devices();
    PROBING.store(false, Ordering::SeqCst);
    state::devices()
}

/// 发送前对单台设备补一次探测（端口未知或快照过期时）。
pub fn probe_one(ip: IpAddr, timeout_ms: Option<u64>) -> Option<state::HuaweiDevice> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1500).clamp(500, 3000));
    state::probe_context()?;
    if !PROBING.swap(true, Ordering::SeqCst) {
        let target = ProbeTarget {
            ip,
            local_ip: route_local_ip(ip),
        };
        match state::send_probe_request(ProbeRequest {
            targets: vec![target],
        }) {
            Ok(()) => std::thread::sleep(timeout),
            Err(e) => crate::dlog::dlog(&format!("huawei: 单台探测请求失败：{e}")),
        }
        PROBING.store(false, Ordering::SeqCst);
    }
    state::devices()
        .into_iter()
        .find(|device| device.ip == ip.to_string())
}

fn probe_targets(full: bool) -> Vec<ProbeTarget> {
    let mut out: Vec<ProbeTarget> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for device in state::devices() {
        if let Ok(ip) = device.ip.parse::<IpAddr>() {
            if seen.insert(ip) {
                out.push(ProbeTarget {
                    ip,
                    local_ip: route_local_ip(ip),
                });
            }
        }
    }
    if full || out.is_empty() {
        for target in subnet_targets() {
            if seen.insert(target.ip) {
                out.push(target);
            }
        }
    }
    out.truncate(600);
    out
}

/// 本机各私网 IPv4 网段的 /24 主机（家庭/办公 LAN 的常见形态）。
fn subnet_targets() -> Vec<ProbeTarget> {
    let mut out = Vec::new();
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            let if_addrs::IfAddr::V4(v4) = interface.addr else {
                continue;
            };
            let ip = v4.ip;
            if !ip.is_private() || ip.is_loopback() || ip.is_link_local() {
                continue;
            }
            out.extend(slash24_targets(ip));
        }
    }
    if out.is_empty() {
        if let IpAddr::V4(local) = route_local_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))) {
            out.extend(slash24_targets(local));
        }
    }
    out
}

fn slash24_targets(local: Ipv4Addr) -> Vec<ProbeTarget> {
    let octets = local.octets();
    (1..=254u8)
        .filter_map(|last| {
            if last == octets[3] {
                return None;
            }
            Some(ProbeTarget {
                ip: IpAddr::V4(Ipv4Addr::new(octets[0], octets[1], octets[2], last)),
                local_ip: IpAddr::V4(local),
            })
        })
        .collect()
}

fn send_probe_rounds(
    socket: &UdpSocket,
    ctx: &DiscoveryCtx,
    targets: &[ProbeTarget],
    seq: &mut u64,
) {
    // Windows 上向未解析 ARP 的地址 send_to 可能阻塞；扫描 /24 时必须非阻塞，
    // 否则 UDP 线程会被几十个未知主机拖住。
    let _ = socket.set_nonblocking(true);
    for round in 0..3 {
        for target in targets {
            if !allowed_local_ip(target.local_ip, &ctx.interface_whitelist) {
                continue;
            }
            let payload = build_probe_payload(ctx, target.local_ip, *seq);
            let message = coap::Message {
                kind: coap::TYPE_CON,
                code: coap::CODE_POST,
                id: next_message_id(*seq),
                token: probe_token(*seq),
                options: vec![
                    (coap::OPT_URI_PATH, b"device_discover".to_vec()),
                    (coap::OPT_CONTENT_FORMAT, vec![50]),
                ],
                payload: payload.into_bytes(),
            };
            let dest = SocketAddr::new(target.ip, state::UDP_PORT);
            if let Err(e) = socket.send_to(&coap::encode(&message), dest) {
                if !matches!(e.kind(), std::io::ErrorKind::WouldBlock) {
                    crate::dlog::dlog(&format!("huawei: 探测发送到 {dest} 失败：{e}"));
                }
            }
            *seq = seq.wrapping_add(1);
        }
        if round < 2 {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let _ = socket.set_nonblocking(false);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));
}

/// 探测用 payload 与接收端广告不同：mode=1、serviceData 为空、带 coapUri。
fn build_probe_payload(ctx: &DiscoveryCtx, local_ip: IpAddr, seq: u64) -> String {
    json!({
        "deviceId": json!({ "UDID": ctx.device_id }).to_string(),
        "devicename": ctx.alias,
        "type": 12,
        "hicomversion": "",
        "mode": 1,
        "deviceHash": "",
        "serviceData": "",
        "extendServiceData": "osType:2,nbVer:9,rssi:-58,abl:8",
        "wlanIp": local_ip.to_string(),
        "capabilityBitmap": [256],
        "coapUri": format!("coap://{local_ip}:5684/device_discover"),
        "bType": 5,
        "seqNo": seq,
    })
    .to_string()
}

fn probe_token(seq: u64) -> Vec<u8> {
    let bytes = seq.to_le_bytes();
    vec![bytes[0], bytes[1]]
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
    // 手机可能把 CoAP ACK 和 JSON 拼在同一 datagram 里，也可能直接回裸 JSON；
    // 从每个 `{` 起尝试解析，取第一条能识别的设备记录。
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(offset) = text[cursor..].iter().position(|byte| *byte == b'{') else {
            break;
        };
        let start = cursor + offset;
        let mut stream = serde_json::Deserializer::from_slice(&text[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                if let Some(probe) = probe_from_value(&value, peer) {
                    return Some(probe);
                }
                let consumed = stream.byte_offset().max(1);
                cursor = start + consumed;
            }
            _ => {
                cursor = start + 1;
            }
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
    fn parses_json_after_coap_ack_in_same_datagram() {
        let mut payload = vec![0x60, 0x00, 0x12, 0x34];
        payload.extend_from_slice(&phone_json("192.168.1.5"));
        let probe = parse_probe(&payload, peer()).unwrap();
        assert_eq!(probe.id, "A1B2C3D4E5F6");
        assert_eq!(probe.port, 33651);
    }

    #[test]
    fn handles_probe_response_and_notes_port() {
        let ctx = DiscoveryCtx {
            alias: "我的电脑".into(),
            tcp_port: 38790,
            device_id: "A1B2C3D4E5F6".into(),
            interface_whitelist: String::new(),
        };
        let json = r#"{"deviceId":"{\"UDID\":\"MATE80\"}","devicename":"Mate 80","type":14,"hicomversion":"5.0.0","mode":1,"deviceHash":"123","serviceData":"port:36975,","extendServiceData":"","wlanIp":"192.168.3.5","capabilityBitmap":[192],"bType":5,"bData":""}"#;
        let mut packet = vec![0x50, 0x02, 0x12, 0x34];
        packet.extend_from_slice(&[0x3C]);
        packet.extend_from_slice(b"192.168.3.79");
        packet.extend_from_slice(&[0x8D, 0x02]);
        packet.extend_from_slice(b"device_discover");
        packet.push(0xFF);
        packet.extend_from_slice(json.as_bytes());
        packet.push(0);

        let target = SocketAddr::from(([192, 168, 3, 5], 5684));
        let mut last_reply = HashMap::new();
        let replies = handle_datagram(&packet, target, &ctx, &mut last_reply, 9);
        assert!(!replies.is_empty());

        let device = state::devices()
            .into_iter()
            .find(|device| device.id == "MATE80")
            .expect("Mate 80 应写入设备快照");
        assert_eq!(device.port, 36975);
        assert!(device.sendable);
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
    fn probe_payload_uses_probe_mode_and_coap_uri() {
        let ctx = DiscoveryCtx {
            alias: "我的电脑".into(),
            tcp_port: 38790,
            device_id: "A1B2C3D4E5F6".into(),
            interface_whitelist: String::new(),
        };
        let text = build_probe_payload(&ctx, IpAddr::V4(Ipv4Addr::new(192, 168, 3, 79)), 7);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], 12);
        assert_eq!(value["mode"], 1);
        assert_eq!(value["serviceData"], "");
        assert_eq!(value["bType"], 5);
        assert_eq!(value["wlanIp"], "192.168.3.79");
        assert_eq!(
            value["coapUri"],
            "coap://192.168.3.79:5684/device_discover"
        );
        assert_eq!(value["seqNo"], 7);
    }

    #[test]
    fn slash24_targets_skip_self_and_edges() {
        let local = Ipv4Addr::new(192, 168, 3, 79);
        let targets = slash24_targets(local);
        assert_eq!(targets.len(), 253);
        assert!(!targets
            .iter()
            .any(|target| target.ip == IpAddr::V4(local)));
        assert!(targets
            .iter()
            .any(|target| target.ip == IpAddr::V4(Ipv4Addr::new(192, 168, 3, 1))));
        assert!(targets
            .iter()
            .any(|target| target.ip == IpAddr::V4(Ipv4Addr::new(192, 168, 3, 254))));
        assert!(!targets
            .iter()
            .any(|target| target.ip == IpAddr::V4(Ipv4Addr::new(192, 168, 3, 0))));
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
