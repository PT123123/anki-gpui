//! 配对会话与本地存储的门：移植 anki-qt `tst_lansync_pairing.cpp` /
//! `tst_lansync_store.cpp` 的核心语义。离屏可跑：这一层不碰网络。

use std::path::PathBuf;

use serde_json::{json, Value};

use anki_gpui::lansync::crypto::random_bytes;
use anki_gpui::lansync::paircodes::PairCodeBook;
use anki_gpui::lansync::pairing::{
    finish_commit, handle_commit, make_commit, parse_peer_info, PeerInfo,
};
use anki_gpui::lansync::store::{merge_endpoints, Device, TrustStore, MAX_ENDPOINTS};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anki-gpui-lansync-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn own_info(device_id: &str, name: &str) -> PeerInfo {
    PeerInfo {
        device_id: device_id.to_string(),
        name: name.to_string(),
        kind: "desktop".into(),
        protocol: 2,
        modes: vec!["apkg".into()],
        roles: vec!["p2p".into()],
        port: 5600,
        kids: Vec::new(),
        ts: 0,
        hub_port: 0,
    }
}

fn contribution() -> Vec<u8> {
    random_bytes(32)
}

/// 手动配对全流程：A 出码 → B make_commit → A handle_commit → B finish_commit。
/// 两端必须算出**同一个** kid / 安全码 / 共享密钥，互信表两边都落一条已配对设备。
#[test]
fn manual_pairing_round_trip() {
    let dir = temp_dir("pairing");
    let mut codes_a = PairCodeBook::new(dir.join("pair_codes.json"));
    let trust_a = TrustStore::new(dir.join("trust-a.json"));
    let trust_b = TrustStore::new(dir.join("trust-b.json"));
    let info_a = own_info("11111111-1111-4111-8111-111111111111", "Desk-A");
    let info_b = own_info("22222222-2222-4222-8222-222222222222", "Desk-B");
    let now = anki_gpui::lansync::crypto::now_secs();

    // A：/pair/begin 签发活码（贡献值只留在码本里）
    let begun = handle_commit_setup(&info_a, &mut codes_a, now);
    let pair_code = begun;

    // B：用自己的贡献值构造 commit 请求
    let own_contribution = contribution();
    let request = make_commit(&info_b, &pair_code, &own_contribution, now).expect("make commit");

    // A：烧码 → 解包裹 → 协商 → 落库 → 回包裹
    let result = handle_commit(&info_a, &mut codes_a, &trust_a, &request, now).expect("handle commit");
    // 线上传输时是一段 JSON（与 HTTP 响应体同形）
    let response = json!({
        "peer_info": Value::Object(result.peer_info.clone()),
        "envelope": result.envelope.clone(),
        "security_code": result.security_code,
    });

    // B：解 A 的包裹 → 协商 → 落库。响应里的 security_code 不采信，自己重算。
    let (peer_from_b, security_b) = finish_commit(
        &info_b,
        &trust_b,
        &pair_code,
        &own_contribution,
        response.as_object().expect("response object"),
        now,
    )
    .expect("finish commit");
    assert_eq!(peer_from_b.device_id, info_a.device_id);
    assert_eq!(security_b, result.security_code);

    let devices_a = trust_a.paired_devices().expect("trust a");
    let devices_b = trust_b.paired_devices().expect("trust b");
    assert_eq!(devices_a.len(), 1);
    assert_eq!(devices_b.len(), 1);
    let row_a = &devices_a[0];
    let row_b = &devices_b[0];
    assert_eq!(row_a.peer_id, info_b.device_id);
    assert_eq!(row_b.peer_id, info_a.device_id);
    assert!(row_a.paired && row_b.paired);
    assert_eq!(row_a.added_via, "pair"); // 展示端
    assert_eq!(row_b.added_via, "manual"); // 输入端
    // 共享密钥两边一致（配对的本质），安全码重算一致
    assert_eq!(row_a.secret_hex, row_b.secret_hex);
    assert_eq!(row_a.security_code, row_b.security_code);
    assert!(!row_a.kid.is_empty());
    assert_eq!(row_a.kid, row_b.kid);

    // 码已烧：同一个码第二次 commit → pair_consumed
    let request2 = make_commit(&info_b, &pair_code, &contribution(), now).expect("make commit 2");
    let error = handle_commit(&info_a, &mut codes_a, &trust_a, &request2, now + 1).expect_err("reuse must fail");
    assert_eq!(error, "pair_consumed");

    let _ = std::fs::remove_dir_all(&dir);
}

fn handle_commit_setup(_info_a: &PeerInfo, codes: &mut PairCodeBook, now: i64) -> String {
    anki_gpui::lansync::pairing::begin(codes, now).expect("begin").pair_code
}

/// 认不出的码不写盘，报 pair_invalid，与「码错了」同一个答复。
#[test]
fn wrong_code_is_refused() {
    let dir = temp_dir("wrong-code");
    let mut codes = PairCodeBook::new(dir.join("pair_codes.json"));
    let trust = TrustStore::new(dir.join("trust.json"));
    let info_a = own_info("11111111-1111-4111-8111-111111111111", "Desk-A");
    let info_b = own_info("22222222-2222-4222-8222-222222222222", "Desk-B");
    let now = anki_gpui::lansync::crypto::now_secs();

    let request = make_commit(&info_b, "999999", &contribution(), now).expect("make commit");
    let error = handle_commit(&info_a, &mut codes, &trust, &request, now).expect_err("unknown code");
    assert_eq!(error, "pair_invalid");
    assert!(trust.paired_devices().expect("trust").is_empty(), "refused commit must not write trust");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 过期 → pair_expired，并把该行删掉；恰好落在 expires_at 上仍算有效。
#[test]
fn expired_code_lifecycle() {
    let dir = temp_dir("expired-code");
    let codes = PairCodeBook::new(dir.join("pair_codes.json"));
    let now = 1700000000;

    let (expires_at, ttl) = codes
        .issue("123456", &random_bytes(32), now, 300)
        .expect("issue");
    assert_eq!(expires_at, now + 300);
    assert_eq!(ttl, 300);

    // 边界：expires_at 当刻仍有效（take 只是烧码，不判过期）
    codes.take("123456", expires_at).expect("expires_at itself is still valid");
    // 已消费 → pair_consumed
    let error = codes.take("123456", expires_at).expect_err("consumed");
    assert_eq!(error, "pair_consumed");

    codes.issue("234567", &random_bytes(32), now, 10).expect("issue second");
    // 严格小于：expires_at == now 不过期
    assert_eq!(codes.expire(now + 10).expect("expire"), 0);
    assert_eq!(codes.expire(now + 11).expect("expire"), 1);
    // 过期行删掉后再 take → pair_invalid（行没了）
    let error = codes.take("234567", now + 11).expect_err("removed row");
    assert_eq!(error, "pair_invalid");

    let _ = std::fs::remove_dir_all(&dir);
}

/// v1 对端只实现了 apkg 累积合并；别让它冒充支持 hub/配对。
#[test]
fn v1_peer_info_downgrades_modes() {
    let object = json!({
        "device_id": "v1-device",
        "name": "旧端",
        "kind": "android",
        "protocol": 1,
        "modes": ["apkg", "hub"],
        "roles": ["p2p"],
        "kids": ["deadbeef"],
        "port": 5600,
    });
    let info = parse_peer_info(object.as_object().expect("object")).expect("parse");
    assert_eq!(info.modes, vec!["apkg".to_string()]);
    assert!(info.roles.is_empty());
    assert!(info.kids.is_empty());

    // 别名兼容：id / platform / sentAt
    let legacy = json!({
        "id": "legacy-device",
        "platform": "android",
        "sentAt": 1234,
    });
    let info = parse_peer_info(legacy.as_object().expect("object")).expect("parse legacy");
    assert_eq!(info.device_id, "legacy-device");
    assert_eq!(info.kind, "android");
    assert_eq!(info.ts, 1234);
    assert_eq!(info.protocol, 2, "protocol 缺省 = 当前版本");

    // 缺 device_id → bad_peer_info
    let broken = json!({ "name": "无 id" });
    assert_eq!(
        parse_peer_info(broken.as_object().expect("object")).expect_err("no device id"),
        "bad_peer_info"
    );
}

/// §4.5 合并规则：paired 不被自动发现退回、first_seen 不重置、manual 粘住、
/// endpoints 新地址在前封顶 8、密钥落独立段。
#[test]
fn trust_store_upsert_rules() {
    let dir = temp_dir("trust");
    let trust = TrustStore::new(dir.join("trust.json"));
    let now = 1700000000;

    let device = Device {
        peer_id: "peer-1".into(),
        name: "手机".into(),
        kind: "android".into(),
        protocol: 2,
        endpoints: vec!["10.0.0.7:5600".into()],
        kid: "6d77a43d".into(),
        security_code: "ca92".into(),
        paired: true,
        added_via: "manual".into(),
        first_seen: now,
        last_seen: now,
        secret_hex: "aa".repeat(32),
        ..Device::default()
    };
    let merged = trust.upsert(&device, now).expect("upsert");
    assert_eq!(merged.first_seen, now);

    // 自动发现（announce）再来：不许退回未配对、不重置 first_seen、manual 粘住
    let rediscovered = Device {
        peer_id: "peer-1".into(),
        name: "手机-改名".into(),
        added_via: "announce".into(),
        endpoints: vec!["10.0.0.8:5600".into()],
        ..Device::default()
    };
    let merged = trust.upsert(&rediscovered, now + 100).expect("upsert again");
    assert!(merged.paired);
    assert_eq!(merged.first_seen, now);
    assert_eq!(merged.added_via, "manual");
    assert_eq!(merged.endpoints[0], "10.0.0.8:5600", "新地址在前");
    assert_eq!(merged.endpoints[1], "10.0.0.7:5600");
    assert_eq!(merged.secret_hex, "aa".repeat(32), "密钥合并保留");
    assert_eq!(merged.kid, "6d77a43d");
    assert_eq!(merged.name, "手机-改名");

    // touch 只更新「见过」，不动 paired / added_via
    trust.touch("peer-1", "10.0.0.9:5600", now + 200, true).expect("touch");
    let found = trust.find("peer-1").expect("find").expect("exists");
    assert!(found.paired);
    assert_eq!(found.added_via, "manual");
    assert_eq!(found.endpoints[0], "10.0.0.9:5600");
    assert_eq!(found.mdns_seen_at, now + 200);
    assert_eq!(trust.touch("ghost", "10.0.0.1:1", now, false).expect_err("unknown peer"), "not_found");

    // endpoints 封顶 8、去重、空串丢弃
    let mut long_history = Vec::new();
    for index in 0..12 {
        long_history.push(format!("10.0.0.{index}:5600"));
    }
    let merged_endpoints = merge_endpoints(&["10.0.0.99:5600".into(), "".into(), "10.0.0.99:5600".into()], &long_history);
    assert_eq!(merged_endpoints.len(), MAX_ENDPOINTS);
    assert_eq!(merged_endpoints[0], "10.0.0.99:5600");
    assert_eq!(merged_endpoints.iter().filter(|e| e == &&"10.0.0.99:5600").count(), 1);

    // 密钥不进设备行：文件里设备行没有 secret_hex 字段
    let raw = std::fs::read_to_string(dir.join("trust.json")).expect("read trust.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse trust.json");
    assert!(doc["devices"][0].get("secret_hex").is_none(), "secrets must not ride in device rows");
    assert_eq!(doc["secrets"]["peer-1"], Value::String("aa".repeat(32)));

    // remove_peer 删不存在的行为成功；mark_superseded 只贴指针
    trust.remove_peer("ghost").expect("remove nonexistent is a no-op");
    trust.mark_superseded("peer-1", "peer-2").expect("mark superseded");
    let found = trust.find("peer-1").expect("find").expect("row kept");
    assert_eq!(found.superseded_by, "peer-2");
    assert_eq!(found.secret_hex, "aa".repeat(32), "不折叠密钥");

    // 坏文件判 corrupt / bad_version，绝不给空表
    let trust_bad = TrustStore::new(dir.join("broken.json"));
    std::fs::write(dir.join("broken.json"), b"").expect("write empty");
    assert_eq!(trust_bad.load().expect_err("empty file"), "corrupt");
    std::fs::write(dir.join("broken.json"), br#"{"v":99,"devices":[]}"#).expect("write v99");
    assert_eq!(trust_bad.load().expect_err("version"), "bad_version");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 码本侧车：code_exists 拒绝重插（照抄 SQLite 主键行为）、坏行整表判 corrupt。
#[test]
fn pair_code_book_persistence() {
    let dir = temp_dir("codebook");
    let codes = PairCodeBook::new(dir.join("pair_codes.json"));
    let now = 1700000000;

    codes.issue("111111", &random_bytes(32), now, 300).expect("issue");
    let error = codes.issue("111111", &random_bytes(32), now, 300).expect_err("duplicate");
    assert_eq!(error, "code_exists");
    // 已消费或过期未清扫的行同样拒绝覆盖
    codes.issue("222222", &random_bytes(32), now, 300).expect("issue 2");
    codes.take("222222", now).expect("consume 2");
    assert_eq!(codes.issue("222222", &random_bytes(32), now, 300).expect_err("consumed row"), "code_exists");

    // 坏行（contribution 不是 32B）整表判 corrupt，绝不静默跳过
    std::fs::write(
        dir.join("pair_codes.json"),
        br#"{"v":1,"codes":[{"code":"333333","contribution":"AAAA","created_at":1,"expires_at":2,"consumed":false}]}"#,
    )
    .expect("write bad row");
    assert_eq!(codes.expire(now + 400).expect_err("bad row"), "corrupt");

    let _ = std::fs::remove_dir_all(&dir);
}
