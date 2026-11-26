//! 传输层门：移植 anki-qt `tst_lansync_transport.cpp`——两个真实节点、发现直接
//! 注入（feed_discovery），验证：自动配对 ≤20s 收敛且安全码一致、关掉自动配对
//! 就不配对、错码 commit 被拒、/devices/sync 与 /state 服务正常、未知 kid 拒绝。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anki_gpui::backend::Backend;
use anki_gpui::lansync::client::LanHttpClient;
use anki_gpui::lansync::crypto::{
    envelope_json, now_secs, pair_wrap_key, seal, NONCE_BYTES,
};
use anki_gpui::lansync::node::LanSyncNode;
use serde_json::{json, Map, Value};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anki-gpui-lantransport-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn open_backend(dir: &PathBuf) -> Arc<Backend> {
    Arc::new(Backend::open(dir, std::path::Path::new("collection.anki2")).expect("open collection"))
}

fn feed_peer(node: &LanSyncNode, peer_id: &str, peer_name: &str, peer_port: u16) {
    let mut peer = Map::new();
    peer.insert("device_id".into(), json!(peer_id));
    peer.insert("name".into(), json!(peer_name));
    peer.insert("kind".into(), json!("desktop"));
    peer.insert("protocol".into(), json!(2));
    peer.insert("port".into(), json!(peer_port));
    node.feed_discovery(peer, "127.0.0.1", 2);
}

fn wait_for<F: Fn() -> bool>(predicate: F, timeout: Duration, what: &str) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    panic!("timeout waiting for {what}");
}

struct TwoNodes {
    dir_a: PathBuf,
    dir_b: PathBuf,
    node_a: Arc<LanSyncNode>,
    node_b: Arc<LanSyncNode>,
}

fn spawn_two_nodes(dir_a: &PathBuf, dir_b: &PathBuf, auto_pair: bool) -> TwoNodes {
    let node_a = LanSyncNode::start(open_backend(dir_a), dir_a, 0, None, auto_pair, false).expect("node a");
    let node_b = LanSyncNode::start(open_backend(dir_b), dir_b, 0, None, auto_pair, false).expect("node b");
    // 互相喂发现事件（真实的广播发现跨进程也能到，但测试里注入保证确定性）
    feed_peer(&node_a, node_b.device_id(), "Desk-B", node_b.port());
    feed_peer(&node_b, node_a.device_id(), "Desk-A", node_a.port());
    TwoNodes {
        dir_a: dir_a.clone(),
        dir_b: dir_b.clone(),
        node_a,
        node_b,
    }
}

impl Drop for TwoNodes {
    fn drop(&mut self) {
        self.node_a.stop();
        self.node_b.stop();
    }
}

/// 确定性单一发起方：只有字典序较小的 device_id 发起握手（两端互相可见时），
/// 否则双重握手会铸出两把不同的共享密钥、永不收敛。
#[test]
fn auto_pair_converges_within_20s_with_identical_security_codes() {
    let dir_a = temp_dir("pair-a");
    let dir_b = temp_dir("pair-b");
    let nodes = spawn_two_nodes(&dir_a, &dir_b, true);

    wait_for(
        || {
            let a = nodes.node_a.peer_views();
            let b = nodes.node_b.peer_views();
            a.iter().any(|view| view.paired) && b.iter().any(|view| view.paired)
        },
        Duration::from_secs(20),
        "autopair convergence on both sides",
    );

    let view_a = nodes
        .node_a
        .peer_views()
        .into_iter()
        .find(|view| view.paired)
        .expect("a has a paired peer");
    let view_b = nodes
        .node_b
        .peer_views()
        .into_iter()
        .find(|view| view.paired)
        .expect("b has a paired peer");
    assert_eq!(view_a.id, nodes.node_b.device_id());
    assert_eq!(view_b.id, nodes.node_a.device_id());
    // 安全码是对人工可见的同一把共享密钥的摘要——两端必须一致
    assert_eq!(view_a.security_code, view_b.security_code);
    assert!(!view_a.security_code.is_empty());
    assert!(view_a.online && view_b.online);

    let _ = std::fs::remove_dir_all(&nodes.dir_a);
    let _ = std::fs::remove_dir_all(&nodes.dir_b);
}

#[test]
fn auto_pair_disabled_means_no_pairing() {
    let dir_a = temp_dir("nopair-a");
    let dir_b = temp_dir("nopair-b");
    let nodes = spawn_two_nodes(&dir_a, &dir_b, false);

    // 扫描节拍 5s + 冷却 60s：关掉开关之后等几个节拍也不该配对
    std::thread::sleep(Duration::from_secs(8));
    for node in [&nodes.node_a, &nodes.node_b] {
        assert!(
            node.peer_views().iter().all(|view| !view.paired),
            "auto-pair disabled must not pair"
        );
    }

    let _ = std::fs::remove_dir_all(&nodes.dir_a);
    let _ = std::fs::remove_dir_all(&nodes.dir_b);
}

/// 错码 commit 被拒：码本烧码先行 → 认不出的码报 401 pair_invalid。
#[test]
fn wrong_code_commit_is_refused() {
    let dir_a = temp_dir("wrong-a");
    let node_a = LanSyncNode::start(open_backend(&dir_a), &dir_a, 0, None, true, false).expect("node a");

    // 随便捏一个 commit：码不在码本里，信封用同码派生的包裹密钥封好
    // （协议要求信封结构合法，这里借 vectors 之外的本地输入）
    let own_info = json!({
        "device_id": "11111111-1111-4111-8111-111111111111",
        "name": "Intruder",
        "kind": "desktop",
        "protocol": 2,
        "modes": ["apkg"],
        "roles": ["p2p"],
        "port": 5600,
        "kids": [],
        "ts": now_secs(),
        "hub_port": 0,
    });
    let sealed = seal(
        &[0u8; 32],
        &pair_wrap_key("000000"),
        "pair/wrap",
        "pair",
        now_secs(),
        None,
    )
    .expect("seal wrong commit");
    let payload = json!({
        "pair_code": "000000",
        "peer_info": own_info,
        "envelope": serde_json::from_str::<Value>(&envelope_json(&sealed)).expect("envelope object"),
    });

    let client = LanHttpClient::new();
    let mut headers = std::collections::HashMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    let reply = client.request(
        "POST",
        "127.0.0.1",
        node_a.port(),
        "/pair/commit",
        &headers,
        &serde_json::to_vec(&payload).expect("payload"),
        8000,
    );
    assert_eq!(reply.status, 401, "wrong pair code must be 401");
    let answer: Value = serde_json::from_slice(&reply.body).expect("error body");
    assert_eq!(answer.get("error").and_then(Value::as_str), Some("pair_invalid"));

    node_a.stop();
    let _ = std::fs::remove_dir_all(&dir_a);
}

/// 信封认证路由：/devices/sync 正常应答（回包重新封好）、/state 仅回环、
/// 未知 kid → 403 not_paired。
#[test]
fn devices_sync_and_state_are_served() {
    let dir_a = temp_dir("sync-a");
    let node_a = LanSyncNode::start(open_backend(&dir_a), &dir_a, 0, None, true, false).expect("node a");

    // 手工放一条已配对设备（跳过配对流程，直接给节点一把共享密钥）
    let secret = anki_gpui::lansync::crypto::random_bytes(32);
    let secret_hex = hex::encode(&secret);
    let trust_path = dir_a.join("trust.json");
    std::fs::write(
        &trust_path,
        json!({
            "v": 1,
            "devices": [{
                "peer_id": "22222222-2222-4222-8222-222222222222",
                "name": "Desk-B",
                "kind": "desktop",
                "protocol": 2,
                "endpoints": ["127.0.0.1:5601"],
                "kid": "deadbeef",
                "security_code": "abcd",
                "paired": true,
                "added_via": "manual",
                "first_seen": now_secs(),
                "last_seen": now_secs(),
                "mdns_seen_at": 0,
                "superseded_by": "",
                "machine_uid": "",
            }],
            "secrets": {
                "22222222-2222-4222-8222-222222222222": secret_hex,
            },
        })
        .to_string(),
    )
    .expect("write trust");
    // 互信表在 start 时读入镜像——重启节点让它生效
    node_a.stop();
    drop(node_a); // 先关掉第一个后端，否则同一集合二次打开会被拒
    let node_a = LanSyncNode::start(open_backend(&dir_a), &dir_a, 0, None, false, false).expect("node a restart");
    let kid = "deadbeef";
    let secret = hex::decode(&secret_hex).expect("secret hex");

    // ---- /devices/sync：信封在 body，应答是重新封好的信封 JSON ----
    let client = LanHttpClient::new();
    let request_body = json!({
        "devices": [
            { "peer_id": "22222222-2222-4222-8222-222222222222", "name": "Desk-B 改名", "kind": "desktop" },
        ],
    })
    .to_string()
    .into_bytes();
    let sealed_request = seal(&request_body, &secret, "devices/sync", kid, now_secs(), None).expect("seal request");
    let mut headers = std::collections::HashMap::new();
    headers.insert("X-Anki-Kid".to_string(), kid.to_string());
    let reply = client.request(
        "POST",
        "127.0.0.1",
        node_a.port(),
        "/devices/sync",
        &headers,
        envelope_json(&sealed_request).as_bytes(),
        8000,
    );
    assert!(reply.ok(), "devices/sync must be 200: {}", reply.error);
    let answer_envelope: Value =
        serde_json::from_slice(&reply.body).expect("devices/sync reply is an envelope");
    let opened = anki_gpui::lansync::crypto::open_envelope(
        &anki_gpui::lansync::crypto::envelope_from_json(answer_envelope.as_object().expect("object"))
            .expect("envelope parse"),
        &secret,
        "devices/sync",
        kid,
        now_secs(),
        None,
    )
    .expect("reply opens with the shared secret");
    let answer: Value = serde_json::from_slice(&opened).expect("reply body");
    let devices = answer.get("devices").and_then(Value::as_array).expect("devices");
    assert!(
        devices.iter().any(|device| device.get("name").and_then(Value::as_str) == Some("Desk-B 改名")),
        "public fields refreshed: {devices:?}"
    );

    // ---- /state：仅回环可见 ----
    let client = LanHttpClient::new();
    let reply = client.request("GET", "127.0.0.1", node_a.port(), "/state", &std::collections::HashMap::new(), &[], 5000);
    assert!(reply.ok(), "loopback /state must be 200");
    let state: Value = serde_json::from_slice(&reply.body).expect("state body");
    assert!(state.get("busy").and_then(Value::as_bool).is_some());
    assert!(state.get("log").and_then(Value::as_array).is_some());

    // ---- 未知 kid → not_paired ----
    let sealed_request = seal(&request_body, &secret, "devices/sync", "deadbeef", now_secs(), None).expect("seal");
    let mut headers = std::collections::HashMap::new();
    headers.insert("X-Anki-Kid".to_string(), "unknownkid".to_string());
    let client = LanHttpClient::new();
    let reply = client.request(
        "POST",
        "127.0.0.1",
        node_a.port(),
        "/devices/sync",
        &headers,
        envelope_json(&sealed_request).as_bytes(),
        8000,
    );
    assert_eq!(reply.status, 403, "unknown kid must be 403");
    let answer: Value = serde_json::from_slice(&reply.body).expect("error body");
    assert_eq!(answer.get("error").and_then(Value::as_str), Some("not_paired"));

    node_a.stop();
    let _ = std::fs::remove_dir_all(&dir_a);
    // 让 unused 警告闭嘴：NONCE_BYTES 在向量场景使用
    let _ = NONCE_BYTES;
}
