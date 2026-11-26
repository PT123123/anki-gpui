//! LAN sync v2 协议核心（SPEC-v2 §4）——只碰字节，不碰网络。移植自 anki-qt
//! `src/lansync.{h,cpp}`，权威语义同 anki-desktop `lan_sync/{crypto,pairqr}.py`。
//! 互操作由 `docs/lan-sync/vectors.json` 逐字节钉死（tests/lansync_vectors.rs）。

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE as B64_URL};
use base64::Engine as _;

// §4.2 的时间戳窗口与 nonce 去重窗口（秒）
pub const TS_WINDOW_SECS: i64 = 300;
pub const NONCE_CACHE_SECS: i64 = TS_WINDOW_SECS * 2;

pub const AES_KEY_BYTES: usize = 32;
pub const NONCE_BYTES: usize = 12;
pub const TAG_BYTES: usize = 16;

// §4.7 配对二维码票据
pub const PAIR_QR_MAGIC: &str = "anki-lan-pair/1";
pub const PAIR_QR_PROTOCOL: i64 = 2;
pub const DEFAULT_PORT: u16 = 5600;

// 协议版本（PeerInfo.protocol）
pub const PROTOCOL_VERSION: i64 = 2;

// §4.1 / §4.2 里写死的三段 salt。故意不共用：协商输入只有 64B 熵，
// 信封输入是长期密钥，同一把 salt 会让两者在 KDF 层面可比。
pub fn pair_salt() -> &'static [u8] {
    b"anki-lan-sync/2/pair"
}

pub fn kx_salt() -> &'static [u8] {
    b"anki-lan-sync/2/kx"
}

pub fn envelope_salt() -> &'static [u8] {
    b"anki-lan-sync/2"
}

fn hmac_sha256_raw(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac_sha256_raw(key, data)
}

/// RFC 5869 HKDF-SHA256（Extract+Expand；salt 为空时按规范用 32 个 0 字节）。
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], length: usize) -> Vec<u8> {
    let hk = hkdf::Hkdf::<Sha256>::new(if salt.is_empty() { None } else { Some(salt) }, ikm);
    let mut okm = vec![0u8; length];
    // 32B 输出一步 expand 即完成，超过 255*32B 的请求不该出现。
    hk.expand(info, &mut okm).expect("HKDF output length within bounds");
    okm
}

/// 两端各贡献 32B。两半**按 device_id 字典序定序**后 HKDF —— 按"发起/响应"
/// 角色拼接会让两端算出同一堆字节的不同顺序，配对当场作废。
pub fn combine_secrets(
    own_contribution: &[u8],
    peer_contribution: &[u8],
    own_device_id: &str,
    peer_device_id: &str,
) -> Vec<u8> {
    let own_first = own_device_id <= peer_device_id;
    let (first, second) = if own_first {
        (own_contribution, peer_contribution)
    } else {
        (peer_contribution, own_contribution)
    };
    let mut ikm = Vec::with_capacity(first.len() + second.len());
    ikm.extend_from_slice(first);
    ikm.extend_from_slice(second);
    hkdf_sha256(&ikm, kx_salt(), b"pair", AES_KEY_BYTES)
}

/// 公开侧只留两样，且都必须从共享密钥派生（不能随机）：kid = HMAC(shared,"kid")
/// 前 8 位十六进制，安全码 = sha256(shared) 前 4 位。安全码是对"配对通道被
/// 中间人接管"的唯一人工防线。
pub fn kid_of(shared_secret: &[u8]) -> String {
    hex::encode(&hmac_sha256_raw(shared_secret, b"kid")[..4])
}

/// LocalSend 式免配对直连（同网段信任）：两端共用一个**公开**的共享密钥。
/// 它让现有 envelope / route / HKDF 格式原样复用，任何同网段设备都能推导出来，
/// 所以只提供格式兼容与误触防护，**不提供机密性**。UI 必须明说这一点。
/// 配对模式仍用各自协商出的私钥，两者互不干扰。
pub const DIRECT_IKM: &[u8] = b"anki-lan-sync/direct/open-trust/v1";

pub fn direct_secret() -> Vec<u8> {
    hkdf_sha256(DIRECT_IKM, envelope_salt(), b"direct-shared", AES_KEY_BYTES)
}

/// 所有设备共用的固定 kid；服务端只在直连开关打开时接受它。
pub fn direct_kid() -> String {
    kid_of(&direct_secret())
}

pub fn security_code_of(shared_secret: &[u8]) -> String {
    let digest = Sha256::digest(shared_secret);
    hex::encode(&digest[..2])
}

/// 每条路由派生独立密钥，所以一份密文搬到另一条路由上必然解不开。
pub fn derive_route_key(shared_secret: &[u8], route: &str) -> Vec<u8> {
    hkdf_sha256(shared_secret, envelope_salt(), route.as_bytes(), AES_KEY_BYTES)
}

/// 配对阶段包裹贡献值的密钥（它只是 §4.2 路由派生的 ikm，还要再过一层 info="wrap"）。
pub fn pair_wrap_key(pair_code: &str) -> Vec<u8> {
    hkdf_sha256(pair_code.as_bytes(), pair_salt(), b"wrap", AES_KEY_BYTES)
}

/// AES-256-GCM。密文按 GCM 惯例是 ct || 16B tag。
pub fn aes_gcm_encrypt(key: &[u8], nonce: &[u8], plain: &[u8], aad: &[u8]) -> Result<Vec<u8>, ()> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ())?;
    let nonce = Nonce::from_slice(nonce);
    cipher
        .encrypt(nonce, Payload { msg: plain, aad })
        .map_err(|_| ())
}

pub fn aes_gcm_decrypt(
    key: &[u8],
    nonce: &[u8],
    cipher_with_tag: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, ()> {
    if cipher_with_tag.len() < TAG_BYTES {
        return Err(());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ())?;
    let nonce = Nonce::from_slice(nonce);
    cipher
        .decrypt(nonce, Payload { msg: cipher_with_tag, aad })
        .map_err(|_| ())
}

pub fn random_bytes(count: usize) -> Vec<u8> {
    let mut out = vec![0u8; count];
    OsRng.fill_bytes(&mut out);
    out
}

/// 当前 Unix 整秒（时间戳窗口与配对 TTL 都用它）。
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// AAD 是 ASCII `"<kid>|<ts>"`，ts 为整秒十进制、无零填充。竖线看着无所谓，
/// 它恰恰是"两端各自实现得都很合理、合起来一个字节都对不上"的地方。
pub fn envelope_aad(kid: &str, ts: i64) -> String {
    format!("{kid}|{ts}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub kid: String,
    pub ts: i64,
    /// 12B 随机；测试向量场景由调用方给死。
    pub nonce: Vec<u8>,
    /// ct || tag
    pub ciphertext: Vec<u8>,
}

/// `nonce` 参数只为可复现的互操作向量存在（SPEC-v2 §4.6）；传 None 即 12B 随机。
/// `secret` + `route` 走 §4.2 的路由派生，所以配对包裹也是同一套 seal，
/// 只是 ikm 换成 [`pair_wrap_key`]。
pub fn seal(
    plain: &[u8],
    secret: &[u8],
    route: &str,
    kid: &str,
    now_secs_value: i64,
    nonce: Option<&[u8]>,
) -> Result<Envelope, String> {
    let nonce_bytes = match nonce {
        Some(bytes) if bytes.len() == NONCE_BYTES => bytes.to_vec(),
        Some(_) => return Err("bad_nonce".into()),
        None => random_bytes(NONCE_BYTES),
    };
    let aad = envelope_aad(kid, now_secs_value);
    let ciphertext = aes_gcm_encrypt(
        &derive_route_key(secret, route),
        &nonce_bytes,
        plain,
        aad.as_bytes(),
    )
    .map_err(|_| "encrypt_failed".to_string())?;
    Ok(Envelope {
        kid: kid.to_string(),
        ts: now_secs_value,
        nonce: nonce_bytes,
        ciphertext,
    })
}

/// 失败时错误码与 Python 侧 LanError 同名：bad_envelope / stale_ts / kid_mismatch /
/// replay / decrypt_failed（界面按码选文案）。
pub fn open_envelope(
    envelope: &Envelope,
    secret: &[u8],
    route: &str,
    expected_kid: &str,
    now_secs_value: i64,
    mut nonces: Option<&mut NonceCache>,
) -> Result<Vec<u8>, String> {
    if envelope.kid.is_empty()
        || envelope.nonce.len() != NONCE_BYTES
        || envelope.ciphertext.is_empty()
    {
        return Err("bad_envelope".into());
    }
    if (now_secs_value - envelope.ts).abs() > TS_WINDOW_SECS {
        return Err("stale_ts".into());
    }
    if envelope.kid != expected_kid {
        return Err("kid_mismatch".into());
    }
    let nonce_b64 = B64.encode(&envelope.nonce);
    if let Some(cache) = nonces.as_deref_mut() {
        if !cache.check_and_store(&envelope.kid, &nonce_b64, now_secs_value) {
            return Err("replay".into());
        }
    }
    let plain = aes_gcm_decrypt(
        &derive_route_key(secret, route),
        &envelope.nonce,
        &envelope.ciphertext,
        envelope_aad(&envelope.kid, envelope.ts).as_bytes(),
    )
    .map_err(|_| "decrypt_failed".to_string())?;
    Ok(plain)
}

/// 信封 JSON：紧凑、键序固定 kid,ts,nonce,ct；两处 base64 是**标准表 + 保留 = 填充**。
pub fn envelope_json(envelope: &Envelope) -> String {
    let mut json = String::with_capacity(128);
    json.push_str("{\"kid\":");
    json.push_str(&ascii_json_string(&envelope.kid));
    json.push_str(",\"ts\":");
    json.push_str(&envelope.ts.to_string());
    json.push_str(",\"nonce\":");
    json.push_str(&ascii_json_string(&B64.encode(&envelope.nonce)));
    json.push_str(",\"ct\":");
    json.push_str(&ascii_json_string(&B64.encode(&envelope.ciphertext)));
    json.push('}');
    json
}

/// apkg/import 的信封挪进 X-Anki-Envelope 头：整段 JSON 的 **urlsafe** base64
/// （与信封内的标准表不同）。
pub fn envelope_url_safe_header(envelope: &Envelope) -> Vec<u8> {
    B64_URL.encode(envelope_json(envelope).as_bytes()).into_bytes()
}

/// 反方向：畸形（缺字段 / 类型不对 / base64 不合法 / nonce 不是 12B / ct 装不下
/// 一个 tag）一律 `bad_envelope`，不猜着往下解。`ts` 只接受 JSON 整数。
pub fn envelope_from_json(object: &Map<String, Value>) -> Result<Envelope, String> {
    let kid = object.get("kid").and_then(Value::as_str).ok_or("bad_envelope")?;
    let ts = object.get("ts").and_then(Value::as_i64).ok_or("bad_envelope")?;
    let nonce_b64 = object.get("nonce").and_then(Value::as_str).ok_or("bad_envelope")?;
    let ct_b64 = object.get("ct").and_then(Value::as_str).ok_or("bad_envelope")?;
    // 严格解码：非规范 base64（坏字符/截断）直接拒绝，畸形信封不能变成
    // 一串看着合法的短字节。
    let nonce = B64.decode(nonce_b64).map_err(|_| "bad_envelope".to_string())?;
    let ciphertext = B64.decode(ct_b64).map_err(|_| "bad_envelope".to_string())?;
    if nonce.len() != NONCE_BYTES || ciphertext.len() < TAG_BYTES {
        return Err("bad_envelope".into());
    }
    Ok(Envelope {
        kid: kid.to_string(),
        ts,
        nonce,
        ciphertext,
    })
}

/// 600s 窗口内的 (kid, nonce) 去重。调用方自己保证并发安全（节点状态锁下使用）。
#[derive(Default)]
pub struct NonceCache {
    entries: HashMap<(String, String), i64>,
}

impl NonceCache {
    /// true = 新鲜；false = 600s 窗口内该 (kid, nonce) 已见过。
    pub fn check_and_store(&mut self, kid: &str, nonce_b64: &str, now_secs_value: i64) -> bool {
        self.entries.retain(|_, seen_at| *seen_at >= now_secs_value - NONCE_CACHE_SECS);
        let key = (kid.to_string(), nonce_b64.to_string());
        if self.entries.contains_key(&key) {
            return false;
        }
        self.entries.insert(key, now_secs_value);
        true
    }
}

/// Python json.dumps(ensure_ascii=True) 的字符串转义：控制字符走短写法（0x0B
/// 竖制表符没有短写法，Python 也走 \u000b），其余非 ASCII 一律 \uXXXX（小写
/// 十六进制，码点 > 0xFFFF 拆代理对）。票据文本恒为 ASCII 就靠它。
pub fn ascii_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    out.push('"');
    for unit in text.encode_utf16() {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0A => out.push_str("\\n"),
            0x0C => out.push_str("\\f"),
            0x0D => out.push_str("\\r"),
            u if (0x20..=0x7E).contains(&u) => out.push(char::from_u32(u as u32).expect("ASCII")),
            u => out.push_str(&format!("\\u{u:04x}")),
        }
    }
    out.push('"');
    out
}

/// 只接受 site-local IPv4：10/8、172.16/12、192.168/16（SPEC-v2 §3.7）。
pub fn is_site_local_ipv4(address: &str) -> bool {
    let parts: Vec<&str> = address.split('.').filter(|part| !part.is_empty()).collect();
    if parts.len() != 4 {
        return false;
    }
    let mut octets = [0u32; 4];
    for (index, part) in parts.iter().enumerate() {
        if part.len() > 3 || (part.len() > 1 && part.starts_with('0')) {
            return false; // 前导零不是合法点分十进制，别猜它想表达什么
        }
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let value: u32 = match part.parse() {
            Ok(value) => value,
            Err(_) => return false,
        };
        if value > 255 {
            return false;
        }
        octets[index] = value;
    }
    octets[0] == 10
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

/// §4.7 配对二维码票据。仅展示用字段可含非 ASCII；`c` 是敏感项，绝不进日志。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ticket {
    pub device_id: String,
    pub name: String,
    /// desktop | android
    pub kind: String,
    /// site-local IPv4
    pub host: String,
    pub port: u16,
    /// 6 位十进制
    pub pair_code: String,
}

pub fn encode_ticket(ticket: &Ticket) -> Result<String, String> {
    if ticket.device_id.is_empty() {
        return Err("bad_id".into());
    }
    if !is_six_digits(&ticket.pair_code) {
        return Err("bad_code".into());
    }
    if !is_site_local_ipv4(&ticket.host) {
        return Err("bad_address".into());
    }
    if ticket.kind != "desktop" && ticket.kind != "android" {
        return Err("bad_kind".into());
    }
    let port = if ticket.port == 0 { DEFAULT_PORT } else { ticket.port };
    if port == 0 {
        return Err("bad_port".into());
    }
    // 键序 t v id nk nm h p c 参与字节对齐，紧凑分隔符 + ensure_ascii 同理。
    let mut json = String::with_capacity(256);
    json.push_str("{\"t\":");
    json.push_str(&ascii_json_string(PAIR_QR_MAGIC));
    json.push_str(",\"v\":2");
    json.push_str(",\"id\":");
    json.push_str(&ascii_json_string(&ticket.device_id));
    json.push_str(",\"nk\":");
    json.push_str(&ascii_json_string(&ticket.kind));
    json.push_str(",\"nm\":");
    json.push_str(&ascii_json_string(&ticket.name));
    json.push_str(",\"h\":");
    json.push_str(&ascii_json_string(&ticket.host));
    json.push_str(",\"p\":");
    json.push_str(&port.to_string());
    json.push_str(",\"c\":");
    json.push_str(&ascii_json_string(&ticket.pair_code));
    json.push('}');
    Ok(format!("{PAIR_QR_MAGIC} {json}"))
}

/// 陌生二维码 → `not_our_qr`，绝不往下解析（摄像头会扫到千奇百怪的码）。
/// 未知字段忽略（前向兼容）；`v`/`p` 只接受 JSON 整数，不做强转。
pub fn decode_ticket(text: &str) -> Result<Ticket, String> {
    let prefix = format!("{PAIR_QR_MAGIC} ");
    let Some(payload) = text.strip_prefix(&prefix) else {
        return Err("not_our_qr".into());
    };
    let document: Value = serde_json::from_str(payload).map_err(|_| "bad_format".to_string())?;
    let object = document.as_object().ok_or("bad_format")?;
    if object.get("t").and_then(Value::as_str) != Some(PAIR_QR_MAGIC) {
        return Err("bad_format".into());
    }
    // `v` 缺失与 Python 的 data.get("v", 0) 一样落到 old_protocol（错误码要和
    // 另两端对齐，界面按 code 选文案）。
    let Some(version) = object.get("v") else {
        return Err("old_protocol".into());
    };
    let version = json_whole_number(version).ok_or("bad_format")?;
    if version < PAIR_QR_PROTOCOL {
        return Err("old_protocol".into());
    }
    let device_id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if device_id.is_empty() {
        return Err("bad_id".into());
    }
    let pair_code = object
        .get("c")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !is_six_digits(&pair_code) {
        return Err("bad_code".into());
    }
    let host = object
        .get("h")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !is_site_local_ipv4(&host) {
        return Err("bad_address".into());
    }
    let port = match object.get("p") {
        None => DEFAULT_PORT as i64,
        Some(raw) => {
            let value = json_whole_number(raw).ok_or("bad_port")?;
            if !(1..=65535).contains(&value) {
                return Err("bad_port".into());
            }
            value
        }
    };
    Ok(Ticket {
        device_id,
        name: object
            .get("nm")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        kind: object
            .get("nk")
            .and_then(Value::as_str)
            .unwrap_or("desktop")
            .to_string(),
        host,
        port: port as u16,
        pair_code,
    })
}

fn json_whole_number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Some(int);
            }
            let float = number.as_f64()?;
            // C++ 侧接受 2.0 这类整数值 double（JSON 解析器把 2 与 2.0 都存成
            // double）；serde_json 对 2 会给 i64、对 2.0 给 f64，两者都按整数收。
            if float.fract() == 0.0 && float.abs() <= 9.2e18 {
                Some(float as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn is_six_digits(text: &str) -> bool {
    text.len() == 6 && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_json_matches_python_ensure_ascii() {
        assert_eq!(ascii_json_string("Desk-A"), "\"Desk-A\"");
        assert_eq!(ascii_json_string("手机-\u{03c0}\""), "\"\\u624b\\u673a-\\u03c0\\\"\"");
        // 增补平面字符拆成两个代理项，各自转义（同 Python）
        assert_eq!(ascii_json_string("\u{1F534}"), "\"\\ud83d\\udd34\"");
        assert_eq!(ascii_json_string("\u{000B}"), "\"\\u000b\"");
    }

    #[test]
    fn site_local_rules() {
        assert!(is_site_local_ipv4("10.0.0.7"));
        assert!(is_site_local_ipv4("172.16.0.1"));
        assert!(is_site_local_ipv4("172.31.255.255"));
        assert!(is_site_local_ipv4("192.168.1.20"));
        assert!(!is_site_local_ipv4("127.0.0.1"));
        assert!(!is_site_local_ipv4("169.254.1.1"));
        assert!(!is_site_local_ipv4("8.8.8.8"));
        assert!(!is_site_local_ipv4("192.168.1"));
        assert!(!is_site_local_ipv4("010.0.0.7"));
        assert!(!is_site_local_ipv4("192.168.1.999"));
    }
}
