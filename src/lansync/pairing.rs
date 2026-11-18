//! 配对会话编排（SPEC-v2 §4.1）。移植自 anki-qt `src/lansync_pairing.{h,cpp}`。
//! 永远不碰网络；安全码总是本地重算，**不采信**响应里的值。

use serde_json::{json, Map, Value};

use crate::lansync::crypto::{
    combine_secrets, kid_of, open_envelope, pair_wrap_key, security_code_of, seal, Envelope,
    PROTOCOL_VERSION,
};
use crate::lansync::paircodes::{PairCodeBook, CONTRIBUTION_BYTES};
use crate::lansync::store::{Device, TrustStore};

/// 对端信息（发现广播、/info、配对 commit 共用同一形状）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerInfo {
    pub device_id: String,
    pub name: String,
    /// desktop | android
    pub kind: String,
    /// 对端报告的协议版本
    pub protocol: i64,
    pub modes: Vec<String>,
    pub roles: Vec<String>,
    pub port: i64,
    pub kids: Vec<String>,
    pub ts: i64,
    pub hub_port: i64,
}

/// 与桌面端 QJsonDocument 一致：紧凑 JSON、键按字典序输出、非 ASCII 原样
/// UTF-8（ensure_ascii=False 口径）。serde_json 的 Map 默认就是 BTreeMap。
pub fn peer_info_json(info: &PeerInfo) -> String {
    serde_json::to_string(&Value::Object(peer_info_object(info))).expect("peer info serializes")
}

/// 序列化时键序不参与跨端字节对账（对端按字段名解析），但保持与桌面端
/// QJsonObject 一样的字典序输出，排查问题时两边日志可直接对读。
pub fn peer_info_object(info: &PeerInfo) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("device_id".into(), json!(info.device_id));
    object.insert("name".into(), json!(info.name));
    object.insert("kind".into(), json!(info.kind));
    object.insert("protocol".into(), json!(info.protocol));
    object.insert("modes".into(), json!(info.modes));
    object.insert("roles".into(), json!(info.roles));
    object.insert("port".into(), json!(info.port));
    object.insert("kids".into(), json!(info.kids));
    object.insert("ts".into(), json!(info.ts));
    object.insert("hub_port".into(), json!(info.hub_port));
    object
}

/// 解析对端 PeerInfo。旧字段别名（id/platform/sentAt）兼容 v1 广播；v1 只实现
/// 了 apkg 累积合并，别让它冒充支持 hub/配对（同桌面 PeerInfo.from_json）。
pub fn parse_peer_info(object: &Map<String, Value>) -> Result<PeerInfo, String> {
    let value = |key: &str, alias: Option<&str>| -> Option<&Value> {
        object.get(key).or_else(|| alias.and_then(|alias| object.get(alias)))
    };
    let string_field = |key: &str, alias: Option<&str>| -> Result<Option<String>, String> {
        match value(key, alias) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err("bad_peer_info".into()),
        }
    };
    let int_field = |key: &str, alias: Option<&str>, fallback: i64| -> Result<i64, String> {
        match value(key, alias) {
            None => Ok(fallback),
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
                .ok_or_else(|| "bad_peer_info".to_string()),
            Some(_) => Err("bad_peer_info".into()),
        }
    };
    let list_field = |key: &str| -> Result<Vec<String>, String> {
        match object.get(key) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "bad_peer_info".to_string())
                })
                .collect(),
            Some(_) => Err("bad_peer_info".into()),
        }
    };

    let device_id = string_field("device_id", Some("id"))?.unwrap_or_default();
    if device_id.is_empty() {
        return Err("bad_peer_info".into());
    }
    let mut info = PeerInfo {
        device_id,
        name: string_field("name", None)?.unwrap_or_default(),
        kind: string_field("kind", Some("platform"))?.unwrap_or_default(),
        protocol: int_field("protocol", None, PROTOCOL_VERSION)?,
        modes: list_field("modes")?,
        roles: list_field("roles")?,
        port: int_field("port", None, 0)?,
        kids: list_field("kids")?,
        ts: int_field("ts", Some("sentAt"), 0)?,
        hub_port: int_field("hub_port", None, 0)?,
    };
    if info.protocol < PROTOCOL_VERSION {
        info.modes = vec!["apkg".to_string()];
        info.roles.clear();
        info.kids.clear();
    }
    Ok(info)
}

fn envelope_value(envelope: &Envelope) -> Value {
    serde_json::from_str(&crate::lansync::crypto::envelope_json(envelope))
        .expect("envelope json is valid json")
}

fn envelope_from_value(value: &Value) -> Result<Envelope, String> {
    let object = value.as_object().ok_or_else(|| "bad_envelope".to_string())?;
    crate::lansync::crypto::envelope_from_json(object)
}

/// 配对成功后的落库：endpoints 留给传输层补（这一层只见过报文，没见过 socket
/// 的对端地址）。
fn remember_peer(
    trust: &TrustStore,
    peer: &PeerInfo,
    shared: &[u8],
    kid: &str,
    security_code: &str,
    added_via: &str,
    now: i64,
) -> Result<(), String> {
    let device = Device {
        peer_id: peer.device_id.clone(),
        name: peer.name.clone(),
        kind: peer.kind.clone(),
        protocol: peer.protocol,
        endpoints: Vec::new(),
        kid: kid.to_string(),
        security_code: security_code.to_string(),
        paired: true,
        added_via: added_via.to_string(),
        secret_hex: hex::encode(shared),
        ..Device::default()
    };
    trust.upsert(&device, now).map(|_| ())
}

#[derive(Debug)]
pub struct PairBegin {
    pub pair_code: String,
    pub expires_at: i64,
    pub ttl_secs: i64,
}

/// `/pair/begin`：签发一个码 + 32B 贡献值（贡献值只留在码本里，不落日志）。
pub fn begin(
    codes: &mut PairCodeBook,
    now: i64,
) -> Result<PairBegin, String> {
    let code = PairCodeBook::generate_code();
    let contribution = PairCodeBook::generate_contribution();
    let (expires_at, ttl_secs) = codes.issue(&code, &contribution, now, crate::lansync::paircodes::DEFAULT_TTL_SECS)?;
    Ok(PairBegin {
        pair_code: code,
        expires_at,
        ttl_secs,
    })
}

#[derive(Debug)]
pub struct PairCommitResult {
    pub peer_info: Map<String, Value>,
    pub envelope: Value,
    pub security_code: String,
    pub peer_id: String,
}

/// `/pair/commit`（服务端半边）：码一匹配就烧，**然后**才解包裹。反过来写等于
/// 允许同一个 20-bit 的活码被反复试密文。认不出的码不写盘（码本自己保证），
/// 所以这里不会「烧掉一个不存在的会话」；码被烧掉后解不开就是一次作废，与
/// 桌面 handle_pair_commit 一致。
pub fn handle_commit(
    own_info: &PeerInfo,
    codes: &mut PairCodeBook,
    trust: &TrustStore,
    request: &Map<String, Value>,
    now: i64,
) -> Result<PairCommitResult, String> {
    let code = request
        .get("pair_code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mine = codes.take(&code, now)?;

    let wrapped = envelope_from_value(request.get("envelope").unwrap_or(&Value::Null))?;
    let theirs = open_envelope(
        &wrapped,
        &pair_wrap_key(&code),
        "pair/wrap",
        "pair",
        now,
        None,
    )?;
    if theirs.len() != CONTRIBUTION_BYTES {
        return Err("bad_contribution".into());
    }

    let peer = parse_peer_info(
        request
            .get("peer_info")
            .and_then(Value::as_object)
            .ok_or_else(|| "bad_peer_info".to_string())?,
    )?;

    let shared = combine_secrets(&mine, &theirs, &own_info.device_id, &peer.device_id);
    let kid = kid_of(&shared);
    let security = security_code_of(&shared);
    remember_peer(trust, &peer, &shared, &kid, &security, "pair", now)?;

    let reply_envelope = seal(&mine, &pair_wrap_key(&code), "pair/wrap", "pair", now, None)?;
    Ok(PairCommitResult {
        peer_info: peer_info_object(own_info),
        envelope: envelope_value(&reply_envelope),
        security_code: security,
        peer_id: peer.device_id,
    })
}

/// `/pair/commit`（发起端半边）：用自己的贡献值构造请求体。
pub fn make_commit(
    own_info: &PeerInfo,
    pair_code: &str,
    own_contribution: &[u8],
    now: i64,
) -> Result<Map<String, Value>, String> {
    if own_contribution.len() != CONTRIBUTION_BYTES {
        return Err("bad_contribution".into());
    }
    let wrapped = seal(own_contribution, &pair_wrap_key(pair_code), "pair/wrap", "pair", now, None)
        .map_err(|error| error)?;
    let mut request = Map::new();
    request.insert("pair_code".into(), json!(pair_code));
    request.insert("peer_info".into(), Value::Object(peer_info_object(own_info)));
    request.insert("envelope".into(), envelope_value(&wrapped));
    Ok(request)
}

/// 发起端处理 `/pair/commit` 的响应：解对端贡献值、算共享密钥并落库
/// （输入端在桌面记 `manual`，展示端在 handle_commit 里记 `pair`）。
/// 响应里的 security_code **不采信**：自己重算，两端显示的数才有可比性。
pub fn finish_commit(
    own_info: &PeerInfo,
    trust: &TrustStore,
    pair_code: &str,
    own_contribution: &[u8],
    response: &Map<String, Value>,
    now: i64,
) -> Result<(PeerInfo, String), String> {
    if own_contribution.len() != CONTRIBUTION_BYTES {
        return Err("bad_contribution".into());
    }
    let wrapped = envelope_from_value(response.get("envelope").unwrap_or(&Value::Null))?;
    let theirs = open_envelope(
        &wrapped,
        &pair_wrap_key(pair_code),
        "pair/wrap",
        "pair",
        now,
        None,
    )?;
    if theirs.len() != CONTRIBUTION_BYTES {
        return Err("bad_contribution".into());
    }
    let peer = parse_peer_info(
        response
            .get("peer_info")
            .and_then(Value::as_object)
            .ok_or_else(|| "bad_peer_info".to_string())?,
    )?;
    let shared = combine_secrets(own_contribution, &theirs, &own_info.device_id, &peer.device_id);
    let kid = kid_of(&shared);
    let security = security_code_of(&shared);
    remember_peer(trust, &peer, &shared, &kid, &security, "manual", now)?;
    Ok((peer, security))
}
