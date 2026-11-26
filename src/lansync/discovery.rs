//! UDP 广播发现（SPEC-v2 §3）。移植自 anki-qt `src/lansync_discovery.{h,cpp}`。
//! 包 = magic + 空格 + 紧凑 JSON；每 5 秒对 /24 子网定向广播 + 全局广播各发一份；
//! **数据报源地址才是真相**（包内自报地址不可信）。接收 v2 并兼容 v1 magic。

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Map, Value};

pub const UDP_PORT: u16 = 46000;
/// 协议端口被别的程序占用时向后退让的端口数；广播目标始终是 [UDP_PORT]。
const UDP_PORT_FALLBACK: u16 = 2;
pub const ANNOUNCE_INTERVAL_MS: u64 = 5000;
pub const MAGIC_V2: &str = "ANKI-LAN/2";
pub const MAGIC_V1: &str = "ANKIPLUS-LAN/1";

/// v2 广播包：`ANKI-LAN/2 <紧凑 JSON>`。键序不参与跨端字节对账（对端按字段解析），
/// 但 serde_json 的 BTreeMap 与桌面端 QJsonObject 一样按字典序输出。
pub fn encode_announce_v2(info: &Map<String, Value>) -> Vec<u8> {
    let mut packet = format!("{MAGIC_V2} ");
    packet += &serde_json::to_string(&Value::Object(info.clone())).expect("announce serializes");
    packet.into_bytes()
}

/// 双 magic 解码。要求：有 id/device_id、端口 1–65535、协议号与 magic 一致
/// （v2 必须报 protocol 2，v1 必须报 1）。
pub fn decode_announce(packet: &[u8]) -> Option<(Map<String, Value>, &'static str)> {
    let text = String::from_utf8_lossy(packet);
    let text = text.trim();
    let magic = if text.starts_with(&format!("{MAGIC_V2} ")) {
        MAGIC_V2
    } else if text.starts_with(&format!("{MAGIC_V1} ")) {
        MAGIC_V1
    } else {
        return None;
    };
    // 第一个空格后是完整 JSON（JSON 内部的空格不受影响）
    let document: Value = serde_json::from_str(text.splitn(2, ' ').nth(1)?).ok()?;
    let object = document.as_object()?.clone();
    // 两种形状都至少带一个 id 和一个像样的端口；其余是噪声
    let has_id = !object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .is_empty()
        || !object
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .is_empty();
    if !has_id {
        return None;
    }
    let port = object.get("port").and_then(Value::as_i64).unwrap_or(0);
    if !(1..=65535).contains(&port) {
        return None;
    }
    // 协议一致：v2 包必须报 protocol 2，v1 包报 1
    let claimed = object.get("protocol").and_then(Value::as_i64).unwrap_or(-1);
    match magic {
        MAGIC_V2 if claimed != 2 => return None,
        MAGIC_V1 if claimed != 1 => return None,
        _ => {}
    }
    Some((object, magic))
}

/// 全局广播 + 子网定向广播：192.168.1.20 -> 192.168.1.255（常见 /24 家用网；
/// 其它掩码照样有全局广播兜底）。
pub fn broadcast_targets_for(local_ip: &str) -> Vec<String> {
    let mut targets = vec!["255.255.255.255".to_string()];
    let parts: Vec<&str> = local_ip.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|part| part.parse::<u16>().map(|v| v <= 255).unwrap_or(false)) {
        targets.push(format!("{}.{}.{}.255", parts[0], parts[1], parts[2]));
    }
    targets
}

/// 本机所有 site-local IPv4 地址（Up 且 Running 的接口）。
pub fn local_site_local_addresses() -> Vec<String> {
    let mut out = Vec::new();
    for interface in if_addrs::get_if_addrs().into_iter().flatten() {
        if let if_addrs::IfAddr::V4(v4) = interface.addr {
            let address = v4.ip.to_string();
            if crate::lansync::crypto::is_site_local_ipv4(&address) && !out.contains(&address) {
                out.push(address);
            }
        }
    }
    out
}

pub struct LanDiscovery {
    stop: Arc<AtomicBool>,
    listen_port: u16,
    announcer: Option<JoinHandle<()>>,
    listener: Option<JoinHandle<()>>,
}

impl LanDiscovery {
    /// 生产入口：绑定 §3 的固定发现端口 46000。
    pub fn start(
        self_info: Map<String, Value>,
        on_peer_seen: impl Fn(Map<String, Value>, String, i64) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::start_on(UDP_PORT, self_info, on_peer_seen)
    }

    /// `self_info` 是广播包里的 JSON（节点会带 autopair:true）；`on_peer_seen`
    /// 在监听线程上被调（参数：对端 JSON、源 IP、协议版本）。`udp_port` 传 0 =
    /// 临时端口（测试直接往监听端口打环回包）。
    pub fn start_on(
        udp_port: u16,
        self_info: Map<String, Value>,
        on_peer_seen: impl Fn(Map<String, Value>, String, i64) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));

        let listen_socket = bind_udp(udp_port)?;
        let listen_port = listen_socket
            .local_addr()
            .map_err(|error| format!("UDP 地址读取失败：{error}"))?
            .port();
        listen_socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .map_err(|error| format!("UDP 读超时设置失败：{error}"))?;
        let announce_socket = bind_udp(0)?;

        let listener_stop = stop.clone();
        let listener = std::thread::Builder::new()
            .name("lansync-discover".into())
            .spawn(move || {
                let callback = on_peer_seen;
                let mut buffer = [0u8; 4096];
                while !listener_stop.load(Ordering::Relaxed) {
                    match listen_socket.recv_from(&mut buffer) {
                        Ok((size, source)) => {
                            let Some(source_ip) = source_ip(&source) else { continue };
                            // 包内自报地址不可信；套接字源地址才是真相（§3）。
                            let Some((peer, magic)) = decode_announce(&buffer[..size]) else {
                                continue;
                            };
                            let protocol = if magic == MAGIC_V2 { 2 } else { 1 };
                            callback(peer, source_ip, protocol);
                        }
                        Err(_) => continue, // 超时即轮询 stop 标志
                    }
                }
            })
            .map_err(|error| format!("发现线程启动失败：{error}"))?;

        // 立即广播一次，然后每 5 秒一次；广播目标每次现算，网卡/地址变化自愈
        let announcer_stop = stop.clone();
        let announcer = std::thread::Builder::new()
            .name("lansync-announce".into())
            .spawn(move || {
                while !announcer_stop.load(Ordering::Relaxed) {
                    // 每次现推广播包：ts 必须保持新鲜，否则对端会把我们当成陈旧行
                    let mut info = self_info.clone();
                    info.insert(
                        "ts".into(),
                        json!(crate::lansync::crypto::now_secs()),
                    );
                    let packet = encode_announce_v2(&info);
                    let mut sent_targets: Vec<String> = Vec::new();
                    for address in local_site_local_addresses() {
                        for target in broadcast_targets_for(&address) {
                            if sent_targets.contains(&target) {
                                continue;
                            }
                            if let Ok(target_addr) = format!("{target}:{UDP_PORT}").parse::<std::net::SocketAddr>() {
                                let _ = announce_socket.send_to(&packet, target_addr);
                                sent_targets.push(target);
                            }
                        }
                    }
                    // 没有 site-local 地址（离线）就静默：§3，不许撒谎
                    for _ in 0..ANNOUNCE_INTERVAL_MS / 300 {
                        if announcer_stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(300));
                    }
                }
            })
            .map_err(|error| format!("广播线程启动失败：{error}"))?;

        Ok(Self {
            stop,
            listen_port,
            announcer: Some(announcer),
            listener: Some(listener),
        })
    }

    /// 实际监听的 UDP 端口（= [`UDP_PORT`]，或 start_on 传入的临时端口）。
    pub fn listen_port(&self) -> u16 {
        self.listen_port
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.listener.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.announcer.take() {
            let _ = handle.join();
        }
    }

    /// 只置停止标志不 join——供 `&self` 上下文（节点 stop）调用；线程在
    /// 下一个轮询点（≤300ms）自行退出，Drop 兜底再 join。
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        self.stop();
    }
}

/// SO_REUSEADDR 绑定（同机两节点、广播组都靠它）。
///
/// 协议端口 46000 也可能被**别的**程序（实测：aw-server 用 `--port 5600` 启动时还占着
/// UDP 46000）占住，且对方没开 REUSEADDR——那不是同机双节点，退让也救不了。
/// 这里向后退 2 个端口重试；广播目标仍是协议固定的 [UDP_PORT]，所以对端照旧能在
/// 46000 收到我们的公告，发现链路不需要对端改一行代码（安卓只收 46000）。
fn bind_udp(port: u16) -> Result<UdpSocket, String> {
    let mut last_error = String::new();
    for candidate in port..=port.saturating_add(UDP_PORT_FALLBACK) {
        match bind_udp_once(candidate) {
            Ok(socket) => return Ok(socket),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn bind_udp_once(port: u16) -> Result<UdpSocket, String> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .map_err(|error| format!("UDP {port} socket 创建失败：{error}"))?;
    socket
        .set_reuse_address(true)
        .map_err(|error| format!("UDP {port} REUSEADDR 设置失败：{error}"))?;
    socket
        .bind(&socket2::SockAddr::from(std::net::SocketAddrV4::new(
            std::net::Ipv4Addr::UNSPECIFIED,
            port,
        )))
        .map_err(|error| format!("UDP {port} 监听失败：{error}"))?;
    Ok(UdpSocket::from(socket))
}

fn source_ip(addr: &std::net::SocketAddr) -> Option<String> {
    match addr.ip() {
        std::net::IpAddr::V4(v4) => Some(v4.to_string()),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map(|v4| v4.to_string()),
    }
}
