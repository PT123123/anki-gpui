//! LAN sync v2 协议核心的门：Rust 实现必须从 vectors.json 的固定输入**重算**出
//! 同样的字节（SPEC-v2 §4.6）。权威实现是 Python 的 lan_sync/{crypto,pairqr}.py，
//! 第二份是安卓的 LanPairQr.kt，第三份是 anki-qt 的 lansync.cpp；这里一个字节都
//! 不引用它们，只在开头把同一批固定输入读进来。门不能因为权威文件缺失就
//! "跳过然后绿"——那等于没有门。

use std::path::PathBuf;

use serde_json::Value;

use anki_gpui::lansync::crypto::{
    aes_gcm_decrypt, aes_gcm_encrypt, combine_secrets, decode_ticket, derive_route_key,
    encode_ticket, envelope_aad, envelope_json, envelope_url_safe_header, hkdf_sha256, kid_of,
    open_envelope, pair_wrap_key, seal, security_code_of, NonceCache, Ticket, AES_KEY_BYTES,
    NONCE_BYTES, NONCE_CACHE_SECS, TS_WINDOW_SECS,
};

fn vectors() -> Value {
    let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../docs/lan-sync/vectors.json");
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("cannot read vectors.json at {}: {error}", path.display()));
    serde_json::from_slice(&bytes).expect("vectors.json is valid JSON")
}

fn section<'a>(doc: &'a Value, name: &str) -> &'a serde_json::Map<String, Value> {
    doc.get(name)
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("vectors.json has no {name} section"))
}

fn input_str<'a>(doc: &'a Value, name: &str) -> &'a str {
    section(doc, "inputs")
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("inputs.{name} missing"))
}

fn input_bytes(doc: &Value, name: &str) -> Vec<u8> {
    hex::decode(input_str(doc, name)).expect("hex inputs")
}

fn input_int(doc: &Value, name: &str) -> i64 {
    section(doc, "inputs")
        .get(name)
        .and_then(Value::as_i64)
        .unwrap_or_else(|| panic!("inputs.{name} missing"))
}

fn shared_secret(doc: &Value) -> Vec<u8> {
    combine_secrets(
        &input_bytes(doc, "contribution_a_hex"),
        &input_bytes(doc, "contribution_b_hex"),
        input_str(doc, "device_id_a"),
        input_str(doc, "device_id_b"),
    )
}

// ---- §4.1 密钥协商 ----

#[test]
fn shared_secret_matches_vectors() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    assert_eq!(
        hex::encode(&shared),
        section(&doc, "pairing").get("shared_secret_hex").and_then(Value::as_str).expect("vector"),
    );
    assert_eq!(shared.len(), AES_KEY_BYTES);
}

/// 定序是必须的：按"发起/响应"角色拼接，两端会算出同一堆字节的不同顺序，配对当场作废。
#[test]
fn shared_secret_ignores_role_order() {
    let doc = vectors();
    let forward = shared_secret(&doc);
    let reversed = combine_secrets(
        &input_bytes(&doc, "contribution_b_hex"),
        &input_bytes(&doc, "contribution_a_hex"),
        input_str(&doc, "device_id_b"),
        input_str(&doc, "device_id_a"),
    );
    assert_eq!(reversed, forward);
}

#[test]
fn control_ordering_is_not_cosmetic() {
    // 把两半按调用顺序硬拼（不排序）应当算出**另一个**密钥。红了就说明这条向量
    // 根本没约束住定序。
    let doc = vectors();
    let unsorted = hkdf_sha256(
        &[input_bytes(&doc, "contribution_b_hex"), input_bytes(&doc, "contribution_a_hex")].concat(),
        crate_kx_salt(),
        b"pair",
        AES_KEY_BYTES,
    );
    assert_ne!(unsorted, shared_secret(&doc));
}

fn crate_kx_salt() -> &'static [u8] {
    anki_gpui::lansync::crypto::kx_salt()
}

#[test]
fn kid_and_security_code_match_vectors() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let pairing = section(&doc, "pairing");
    assert_eq!(kid_of(&shared), pairing.get("kid").and_then(Value::as_str).expect("kid"));
    assert_eq!(
        security_code_of(&shared),
        pairing.get("security_code").and_then(Value::as_str).expect("security_code")
    );
    // 两者都必须是 8/4 位十六进制：界面按这个长度排版，短了就是派生写错。
    assert_eq!(kid_of(&shared).len(), 8);
    assert_eq!(security_code_of(&shared).len(), 4);
}

#[test]
fn pair_wrap_key_matches_vectors() {
    let doc = vectors();
    let key = pair_wrap_key(input_str(&doc, "pair_code"));
    assert_eq!(
        hex::encode(&key),
        section(&doc, "pairing").get("pair_wrap_key_hex").and_then(Value::as_str).expect("vector"),
    );
}

// ---- §4.2 信封 ----

#[test]
fn route_key_and_aad_match_vectors() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let envelope = section(&doc, "envelope");
    let kid = section(&doc, "pairing").get("kid").and_then(Value::as_str).expect("kid");
    assert_eq!(
        hex::encode(derive_route_key(&shared, input_str(&doc, "route"))),
        envelope.get("route_key_hex").and_then(Value::as_str).expect("vector"),
    );
    // AAD 从向量里的 kid 与 ts 现拼，不从 aad 自己反推。
    assert_eq!(
        envelope_aad(kid, input_int(&doc, "ts")),
        envelope.get("aad").and_then(Value::as_str).expect("vector"),
    );
}

#[test]
fn sealed_envelope_matches_vectors() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let expected = section(&doc, "envelope").get("json").and_then(Value::as_object).expect("envelope.json");
    let sealed = seal(
        input_str(&doc, "plaintext_utf8").as_bytes(),
        &shared,
        input_str(&doc, "route"),
        expected.get("kid").and_then(Value::as_str).expect("kid"),
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal with fixed vector inputs");

    assert_eq!(sealed.kid, expected.get("kid").and_then(Value::as_str).expect("kid"));
    assert_eq!(sealed.ts, input_int(&doc, "ts"));
    use base64::Engine as _;
    assert_eq!(
        base64::engine::general_purpose::STANDARD.encode(&sealed.nonce),
        expected.get("nonce").and_then(Value::as_str).expect("nonce"),
    );
    assert_eq!(
        base64::engine::general_purpose::STANDARD.encode(&sealed.ciphertext),
        expected.get("ct").and_then(Value::as_str).expect("ct"),
    );

    // 信封放请求体时是这段 JSON；放 X-Anki-Envelope 头时是它的 urlsafe base64。
    // 两处都对齐才算同一种线格式。
    let header = envelope_url_safe_header(&sealed);
    assert_eq!(
        String::from_utf8(header).expect("ascii header"),
        section(&doc, "envelope").get("header_urlsafe_b64").and_then(Value::as_str).expect("vector"),
    );
    // JSON 形状也逐字段钉住（键序在 envelope_json 里写死）。
    let json: Value = serde_json::from_str(&envelope_json(&sealed)).expect("envelope json");
    assert_eq!(json.get("kid"), expected.get("kid"));
    assert_eq!(json.get("ts"), expected.get("ts"));
    assert_eq!(json.get("nonce"), expected.get("nonce"));
    assert_eq!(json.get("ct"), expected.get("ct"));

    // 打开自己封的，明文逐字节回来。
    let plain = open_envelope(&sealed, &shared, input_str(&doc, "route"), &sealed.kid, input_int(&doc, "ts"), None)
        .expect("open own envelope");
    assert_eq!(plain, input_str(&doc, "plaintext_utf8").as_bytes());
}

#[test]
fn pair_wrapped_contribution_matches_vectors() {
    // 包裹用的密钥只是 ikm，真正做 AES-GCM 的密钥还要再过一层 info="pair/wrap"；
    // 少派生这一层的实现能自解自包（单测全绿），一到对端就 decrypt_failed。
    let doc = vectors();
    let expected = section(&doc, "pairing")
        .get("pair_wrapped_contribution_a")
        .and_then(Value::as_object)
        .expect("pair_wrapped_contribution_a");
    let sealed = seal(
        &input_bytes(&doc, "contribution_a_hex"),
        &pair_wrap_key(input_str(&doc, "pair_code")),
        "pair/wrap",
        "pair",
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal pair wrap");
    use base64::Engine as _;
    assert_eq!(
        base64::engine::general_purpose::STANDARD.encode(&sealed.ciphertext),
        expected.get("ct").and_then(Value::as_str).expect("ct"),
    );
    assert_eq!(sealed.kid, expected.get("kid").and_then(Value::as_str).expect("kid"));

    let unwrapped = open_envelope(
        &sealed,
        &pair_wrap_key(input_str(&doc, "pair_code")),
        "pair/wrap",
        "pair",
        input_int(&doc, "ts"),
        None,
    )
    .expect("unwrap pair contribution");
    assert_eq!(unwrapped, input_bytes(&doc, "contribution_a_hex"));
}

#[test]
fn random_nonce_is_actually_random() {
    // 向量把 nonce 钉死是为了可比；线上必须每次随机，否则同 key 下两次请求会撞出相同前缀。
    let doc = vectors();
    let key = pair_wrap_key(input_str(&doc, "pair_code"));
    let plain = input_str(&doc, "plaintext_utf8").as_bytes();
    let a = seal(plain, &key, "pair/wrap", "pair", input_int(&doc, "ts"), None).expect("seal a");
    let b = seal(plain, &key, "pair/wrap", "pair", input_int(&doc, "ts"), None).expect("seal b");
    assert_eq!(a.nonce.len(), NONCE_BYTES);
    assert_ne!(a.nonce, b.nonce);
    assert_ne!(a.ciphertext, b.ciphertext);
}

// ---- 门的 control：这些都必须红 ----

#[test]
fn control_aad_separator_participates() {
    let doc = vectors();
    let key = pair_wrap_key(input_str(&doc, "pair_code"));
    let nonce = input_bytes(&doc, "nonce_hex");
    let plain = input_str(&doc, "plaintext_utf8").as_bytes();
    let good_aad = b"pair|1700000000";
    let bad_aad = b"pair_1700000000";
    let ct = aes_gcm_encrypt(&key, &nonce, plain, bad_aad).expect("encrypt with bad aad");
    // 用规范的分隔符去打开它：必须失败。竖线换成下划线是本类里最容易各写各的一处。
    assert!(aes_gcm_decrypt(&key, &nonce, &ct, good_aad).is_err());
    // 对照腿：同一侧同一 AAD 必须打得开，否则上面的"失败"什么都没证明。
    assert_eq!(aes_gcm_decrypt(&key, &nonce, &ct, bad_aad).expect("open with same aad"), plain);
}

#[test]
fn control_ciphertext_cannot_move_between_routes() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let sealed = seal(
        input_str(&doc, "plaintext_utf8").as_bytes(),
        &shared,
        "devices/sync",
        "6d77a43d",
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal");
    let error = open_envelope(&sealed, &shared, "round/notify", &sealed.kid, input_int(&doc, "ts"), None)
        .expect_err("route mismatch must fail");
    assert_eq!(error, "decrypt_failed");
}

#[test]
fn control_tamper_detection() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let mut sealed = seal(
        input_str(&doc, "plaintext_utf8").as_bytes(),
        &shared,
        "devices/sync",
        "6d77a43d",
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal");
    sealed.ciphertext[3] ^= 0x01;
    let error = open_envelope(&sealed, &shared, "devices/sync", &sealed.kid, input_int(&doc, "ts"), None)
        .expect_err("tampered ciphertext must fail");
    assert_eq!(error, "decrypt_failed");
}

#[test]
fn control_timestamp_window() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let sealed = seal(
        input_str(&doc, "plaintext_utf8").as_bytes(),
        &shared,
        "devices/sync",
        "6d77a43d",
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal");
    let error = open_envelope(
        &sealed,
        &shared,
        "devices/sync",
        &sealed.kid,
        input_int(&doc, "ts") + TS_WINDOW_SECS + 1,
        None,
    )
    .expect_err("stale ts must fail");
    assert_eq!(error, "stale_ts");
    // 窗内（差 1 秒）必须放行，否则这条 control 什么都没钉住。
    open_envelope(
        &sealed,
        &shared,
        "devices/sync",
        &sealed.kid,
        input_int(&doc, "ts") + TS_WINDOW_SECS - 1,
        None,
    )
    .expect("inside window must pass");
}

#[test]
fn control_replay_rejected_once() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let route = "devices/sync";
    let ts = input_int(&doc, "ts");
    let plain = input_str(&doc, "plaintext_utf8").as_bytes();
    let sealed = seal(plain, &shared, route, "6d77a43d", ts, Some(&input_bytes(&doc, "nonce_hex"))).expect("seal");
    let mut cache = NonceCache::default();
    use base64::Engine as _;
    let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(&sealed.nonce);
    assert!(open_envelope(&sealed, &shared, route, &sealed.kid, ts, Some(&mut cache)).is_ok());
    let error = open_envelope(&sealed, &shared, route, &sealed.kid, ts + 1, Some(&mut cache))
        .expect_err("same nonce must replay");
    assert_eq!(error, "replay");

    // 去重表的三条边界，直接按 (kid, nonce, now) 问，绕开 ts 窗口：
    // 别的 kid 用同一个 nonce 不算重放；窗口过期后允许重用；窗口内换 nonce 放行。
    assert!(!cache.check_and_store(&sealed.kid, &nonce_b64, ts + 2));
    assert!(cache.check_and_store("otherkid", &nonce_b64, ts + 2));
    assert!(cache.check_and_store("deadbeef", "sAECwQFBgcICQo=", ts + 2));
    assert!(cache.check_and_store(&sealed.kid, "differentNonce", ts + 2));
    assert!(cache.check_and_store(&sealed.kid, &nonce_b64, ts + NONCE_CACHE_SECS + 1));
}

#[test]
fn control_kid_mismatch() {
    let doc = vectors();
    let shared = shared_secret(&doc);
    let sealed = seal(
        input_str(&doc, "plaintext_utf8").as_bytes(),
        &shared,
        "devices/sync",
        "6d77a43d",
        input_int(&doc, "ts"),
        Some(&input_bytes(&doc, "nonce_hex")),
    )
    .expect("seal");
    let error = open_envelope(&sealed, &shared, "devices/sync", "deadbeef", input_int(&doc, "ts"), None)
        .expect_err("kid mismatch must fail");
    assert_eq!(error, "kid_mismatch");
}

// ---- §4.7 配对二维码票据 ----

#[test]
fn ticket_text_matches_vectors() {
    let doc = vectors();
    for who in ["desktop", "android"] {
        let entry = section(&doc, "pair_qr").get(who).and_then(Value::as_object).expect("pair_qr entry");
        let inputs = entry.get("inputs").and_then(Value::as_object).expect("inputs");
        let ticket = Ticket {
            device_id: inputs.get("device_id").and_then(Value::as_str).expect("device_id").into(),
            name: inputs.get("name").and_then(Value::as_str).expect("name").into(),
            kind: inputs.get("kind").and_then(Value::as_str).expect("kind").into(),
            host: inputs.get("host").and_then(Value::as_str).expect("host").into(),
            port: inputs.get("port").and_then(Value::as_i64).expect("port") as u16,
            pair_code: inputs.get("pair_code").and_then(Value::as_str).expect("pair_code").into(),
        };
        // 安卓那条的名字是 手机-π"：非 ASCII + 双引号同时出现，专治两端的转义分歧。
        let text = encode_ticket(&ticket).expect("encode ticket");
        assert_eq!(text, entry.get("text").and_then(Value::as_str).expect("vector text"));

        let decoded = decode_ticket(&text).expect("decode ticket");
        assert_eq!(decoded, ticket);
    }
}

#[test]
fn ticket_rejects_foreign_and_malformed() {
    struct Case {
        text: &'static str,
        code: Option<&'static str>,
    }
    let cases = [
        Case { text: "https://ankiweb.net", code: Some("not_our_qr") },
        Case { text: "", code: Some("not_our_qr") },
        Case { text: "anki-lan-pair/1 not-json", code: Some("bad_format") },
        // v / p 只接受 JSON 整数：不强转字符串与小数，否则畸形票据会被静默收下。
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":"2","id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("bad_format"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":true,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("bad_format"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":"5600","c":"123456"}"#,
            code: Some("bad_port"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600.5,"c":"123456"}"#,
            code: Some("bad_port"),
        },
        // `p` 缺失回退默认端口，仍然放行（这是唯一允许缺的字段）。
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","c":"123456"}"#,
            code: None,
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/2","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("bad_format"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("old_protocol"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":1,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("old_protocol"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456"}"#,
            code: Some("bad_id"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"8.8.8.8","p":5600,"c":"123456"}"#,
            code: Some("bad_address"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":70000,"c":"123456"}"#,
            code: Some("bad_port"),
        },
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"12345"}"#,
            code: Some("bad_code"),
        },
        // 未知字段必须被忽略（前向兼容 §9），不能让新对端多带一个键就把我们判死。
        Case {
            text: r#"anki-lan-pair/1 {"t":"anki-lan-pair/1","v":2,"id":"a","nk":"desktop","nm":"","h":"192.168.1.5","p":5600,"c":"123456","future":42}"#,
            code: None,
        },
    ];
    for one in cases {
        match decode_ticket(one.text) {
            Ok(ticket) => {
                assert!(one.code.is_none(), "expected {:?} for {}", one.code, one.text);
                // 两条放行用例的端口都应是 5600：一条写死了它，另一条缺 `p` 走默认。
                assert_eq!(ticket.port, 5600);
                assert_eq!(ticket.pair_code, "123456");
            }
            Err(error) => {
                assert_eq!(Some(error.as_str()), one.code, "case {}", one.text);
            }
        }
    }
}

#[test]
fn ascii_escaping_matches_python() {
    assert_eq!(
        anki_gpui::lansync::crypto::ascii_json_string("Desk-A"),
        "\"Desk-A\""
    );
    assert_eq!(
        anki_gpui::lansync::crypto::ascii_json_string("手机-π\""),
        "\"\\u624b\\u673a-\\u03c0\\\"\""
    );
    // 0x0B 没有短写法（Python 也写 \u000b），0x0A 有。反斜杠要成对。
    assert_eq!(
        anki_gpui::lansync::crypto::ascii_json_string("\u{000a}\u{000b}\\"),
        "\"\\n\\u000b\\\\\""
    );
    // 增补平面：UTF-16 里已经是代理对，两个 \u 各自出，和 Python 一致。
    assert_eq!(
        anki_gpui::lansync::crypto::ascii_json_string("\u{1F600}"),
        "\"\\ud83d\\ude00\""
    );
}

#[test]
fn site_local_address_rule() {
    for ok in ["10.0.0.7", "172.16.0.1", "172.31.255.255", "192.168.1.20"] {
        assert!(anki_gpui::lansync::crypto::is_site_local_ipv4(ok), "{ok}");
    }
    for bad in [
        "8.8.8.8", "127.0.0.1", "169.254.1.1", "172.15.0.1", "172.32.0.1", "192.167.1.1",
        "255.255.255.255", "10.0.0", "10.0.0.256", "010.0.0.7", "10.0.0.7.1", "", "not-an-ip",
    ] {
        assert!(!anki_gpui::lansync::crypto::is_site_local_ipv4(bad), "{bad}");
    }
}
