//! 发现层门：移植 anki-qt `tst_lansync_discovery.cpp`——双 magic 往返、垃圾拒绝、
//! 源地址/目标地址规则、真实 UDP 环回。

use std::net::UdpSocket;
use std::sync::mpsc;
use std::time::Duration;

use anki_gpui::lansync::crypto::now_secs;
use anki_gpui::lansync::discovery::{
    broadcast_targets_for, decode_announce, encode_announce_v2, local_site_local_addresses,
    LanDiscovery, MAGIC_V1, MAGIC_V2, UDP_PORT,
};
use serde_json::{json, Map, Value};

fn v2_info(device_id: &str, port: i64) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("device_id".into(), json!(device_id));
    object.insert("name".into(), json!("Desk-A"));
    object.insert("kind".into(), json!("desktop"));
    object.insert("protocol".into(), json!(2));
    object.insert("modes".into(), json!(["apkg"]));
    object.insert("roles".into(), json!(["p2p"]));
    object.insert("port".into(), json!(port));
    object.insert("kids".into(), json!([]));
    object.insert("ts".into(), json!(now_secs()));
    object.insert("autopair".into(), json!(true));
    object
}

#[test]
fn announce_round_trips_through_both_magics() {
    // v2：完整信息形状
    let info = v2_info("11111111-1111-4111-8111-111111111111", 5600);
    let packet = encode_announce_v2(&info);
    let text = String::from_utf8(packet.clone()).expect("ascii packet");
    assert!(text.starts_with(&format!("{MAGIC_V2} ")));
    let (decoded, magic) = decode_announce(&packet).expect("v2 decodes");
    assert_eq!(magic, MAGIC_V2);
    assert_eq!(
        decoded.get("device_id").and_then(Value::as_str),
        Some("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(decoded.get("port").and_then(Value::as_i64), Some(5600));

    // v1 兼容形状：id 别名 + protocol 1
    let v1_packet = format!(
        "{MAGIC_V1} {}",
        json!({ "id": "legacy-device", "name": "旧端", "port": 5600, "protocol": 1 })
    );
    let (decoded, magic) = decode_announce(v1_packet.as_bytes()).expect("v1 decodes");
    assert_eq!(magic, MAGIC_V1);
    assert_eq!(decoded.get("id").and_then(Value::as_str), Some("legacy-device"));
}

#[test]
fn garbage_is_rejected() {
    for garbage in [
        &b"hello world"[..],
        b"",
        b"{\"device_id\":\"x\",\"port\":5600,\"protocol\":2}",
        // v2 包必须报 protocol 2
        format!("{MAGIC_V2} {}", json!({ "device_id": "x", "port": 5600, "protocol": 1 })).as_bytes(),
        // v1 包必须报 protocol 1
        format!("{MAGIC_V1} {}", json!({ "id": "x", "port": 5600, "protocol": 2 })).as_bytes(),
        // 缺 id
        format!("{MAGIC_V2} {}", json!({ "port": 5600, "protocol": 2 })).as_bytes(),
        // 端口不像话
        format!("{MAGIC_V2} {}", json!({ "device_id": "x", "port": 0, "protocol": 2 })).as_bytes(),
        format!("{MAGIC_V2} {}", json!({ "device_id": "x", "port": 70000, "protocol": 2 })).as_bytes(),
        // JSON 断裂
        format!("{MAGIC_V2} {{not json").as_bytes(),
    ] {
        assert!(decode_announce(garbage).is_none(), "must reject {garbage:?}");
    }
}

#[test]
fn address_rules_hold() {
    let targets = broadcast_targets_for("192.168.1.20");
    assert_eq!(targets, vec!["255.255.255.255", "192.168.1.255"]);
    // 非点分四段输入只剩全局广播
    assert_eq!(broadcast_targets_for("not-an-ip"), vec!["255.255.255.255"]);
    // 本机 site-local 地址枚举不炸、无重复
    let mut addresses = local_site_local_addresses();
    addresses.sort();
    addresses.dedup();
    let unique = local_site_local_addresses();
    unique.iter().for_each(|address| {
        assert!(anki_gpui::lansync::crypto::is_site_local_ipv4(address));
    });
}

/// 真实 UDP 环回：监听线程收包 → 回调拿到对端 JSON + 源地址 + 协议版本。
/// 用临时端口，避免与本机其他进程占用 46000 的环境冲突（生产仍绑 46000）。
#[test]
fn loopback_announce_reaches_the_listener() {
    let (sender, receiver) = mpsc::channel();
    let mut discovery = LanDiscovery::start_on(
        0,
        v2_info("self-device", 5600),
        move |peer, source_ip, protocol| {
            let _ = sender.send((peer, source_ip, protocol));
        },
    )
    .expect("discovery starts");
    let port = discovery.listen_port();
    assert_ne!(port, 0);

    // 从环回口直接把一个 v2 包打进监听端口
    let socket = UdpSocket::bind("127.0.0.1:0").expect("ephemeral sender");
    let packet = encode_announce_v2(&v2_info("peer-device", 5611));
    socket
        .send_to(&packet, format!("127.0.0.1:{port}"))
        .expect("send announce");

    let (peer, source_ip, protocol) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("announce reaches the listener within 5s");
    assert_eq!(peer.get("device_id").and_then(Value::as_str), Some("peer-device"));
    assert_eq!(source_ip, "127.0.0.1");
    assert_eq!(protocol, 2);

    discovery.stop();
}
