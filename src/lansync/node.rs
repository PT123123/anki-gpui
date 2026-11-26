//! LanSyncNode——LAN sync 的协调器。移植自 anki-qt `src/lansync_node.{h,cpp}`
//! （B17/B18/B20/B22）：身份、互信表镜像、常驻配对票据、自动配对扫描、worker
//! 线程 + 事件驱动的同步轮次 + apkg 数据面（媒体启发式）。
//!
//! 调度是 B22 的事件驱动：轮次只在真实变更事件上触发——①本地写入（去抖）→
//! push+pull；②对端 /round/notify → pull；③安全网（两端都离线时漏掉的通知）→
//! pull。没有定时盲导出。常量与 C++ 同值。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::backend::Backend;
use crate::lansync::client::{LanHttpClient, LanHttpResult};
use crate::lansync::crypto::{
    decode_ticket, encode_ticket, envelope_from_json, envelope_json, envelope_url_safe_header,
    open_envelope, seal, now_secs, Ticket, PROTOCOL_VERSION,
};
use crate::lansync::discovery::LanDiscovery;
use crate::lansync::paircodes::PairCodeBook;
use crate::lansync::pairing::{
    finish_commit, handle_commit, make_commit, peer_info_object, PeerInfo,
};
use crate::lansync::server::{LanServerSink, LanSyncServer};
use crate::lansync::store::{Device, TrustStore};

const HTTP_PORT: u16 = 5600;
/// SPEC §8，固定节奏（无档位）
const SAFETY_NET_MS: i64 = 10 * 60 * 1000;
const WRITE_DEBOUNCE_MS: i64 = 5000;
const MIN_ROUND_INTERVAL_MS: i64 = 15000;
const AUTO_PAIR_SCAN_MS: i64 = 5000;
const AUTO_PAIR_COOLDOWN_MS: i64 = 60000;
const TICKET_REFRESH_MARGIN_SECS: i64 = 60;
const ONLINE_WINDOW_SECS: i64 = 20;
const LOG_MAX_LINES: usize = 100;

const DEVICE_KIND: &str = "desktop";

#[derive(Debug, Clone, Default)]
pub struct PeerView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub paired: bool,
    pub online: bool,
    pub last_seen: i64,
    pub last_sync: i64,
    pub security_code: String,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub at: i64,
    pub text: String,
}

struct NodeState {
    devices: Vec<Device>,
    log: Vec<LogLine>,
    auto_pair_retry: HashMap<String, i64>,
    last_sync_by_peer: HashMap<String, i64>,
    pair_ticket: String,
    ticket_expires: i64,
    notify_due: bool,
    notify_peer_id: String,
    progress_peer: String,
    progress_step: String,
    auto_pair_enabled: bool,
    presets: Option<Vec<u8>>,
    media_snap_files: i64,
    media_snap_bytes: i64,
}

struct NodeInner {
    state: Mutex<NodeState>,
    busy: AtomicBool,
    local_write_at: AtomicI64,
    local_dirty: AtomicBool,
    run_once: AtomicBool,
    last_round_at: AtomicI64,
    last_scan_at: AtomicI64,
    stop_worker: AtomicBool,
    backend: Arc<Backend>,
    data_dir: PathBuf,
    device_id: String,
    device_name: String,
    trust: TrustStore,
    codes: PairCodeBook,
    port: AtomicI64,
    /// LocalSend 式同网段信任：未配对设备也能直接用公开 kid 收发。关闭时行为与 v2 完全一致。
    direct_mode: bool,
}

/// LAN sync 节点句柄。一个集合目录一个身份（lansync-identity.json）。
pub struct LanSyncNode {
    inner: Arc<NodeInner>,
    server: Option<Arc<LanSyncServer>>,
    discovery: Option<LanDiscovery>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LanSyncNode {
    /// 启动 HTTP 面（端口回退走 hint..hint+10）+ 发现广播 + worker。
    /// `data_dir` 是集合目录（身份/互信表/码本/临时文件都在这里）。
    /// `discovery_port`：`Some(46000)`（生产，§3 固定端口）或 `None`（跳过发现，
    /// 只靠显式注入/手动端点——受控环境与测试用）。
    pub fn start(
        backend: Arc<Backend>,
        data_dir: &Path,
        port_hint: u16,
        discovery_port: Option<u16>,
        auto_pair_enabled: bool,
        direct_mode: bool,
    ) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(data_dir).map_err(|error| format!("创建数据目录失败：{error}"))?;

        // ---- 身份：一个集合目录一个 device_id，永远 ----
        let identity_path = data_dir.join("lansync-identity.json");
        let mut identity: Map<String, Value> = std::fs::read(&identity_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let device_id = identity
            .get("device_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let id = crate::lansync::crypto::random_bytes(16);
                // uuid v4 形状（与 QUuid::WithoutBraces 的产出同形）
                format!(
                    "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-8{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    id[0], id[1], id[2], id[3], id[4], id[5],
                    id[6] & 0x0f, id[7],
                    id[8] & 0x0f, id[9],
                    id[10], id[11], id[12], id[13], id[14], id[15]
                )
            });
        identity.insert("device_id".into(), json!(device_id));
        let device_name = identity
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(hostname);
        identity.insert("name".into(), json!(device_name));
        std::fs::write(
            &identity_path,
            serde_json::to_vec(&Value::Object(identity)).expect("identity serializes"),
        )
        .map_err(|error| format!("写身份文件失败：{error}"))?;

        // ---- 互信表 + 配对码本 ----
        let trust = TrustStore::new(data_dir.join("trust.json"));
        let devices = trust.load().map_err(|error| format!("互信表读取失败：{error}"))?;
        let codes = PairCodeBook::new(data_dir.join("pair_codes.json"));

        let inner = Arc::new(NodeInner {
            state: Mutex::new(NodeState {
                devices,
                log: Vec::new(),
                auto_pair_retry: HashMap::new(),
                last_sync_by_peer: HashMap::new(),
                pair_ticket: String::new(),
                ticket_expires: 0,
                notify_due: false,
                notify_peer_id: String::new(),
                progress_peer: String::new(),
                progress_step: String::new(),
                auto_pair_enabled,
                presets: None,
                media_snap_files: -1,
                media_snap_bytes: 0,
            }),
            busy: AtomicBool::new(false),
            local_write_at: AtomicI64::new(0),
            local_dirty: AtomicBool::new(false),
            run_once: AtomicBool::new(false),
            last_round_at: AtomicI64::new(0),
            last_scan_at: AtomicI64::new(0),
            stop_worker: AtomicBool::new(false),
            backend,
            data_dir: data_dir.to_path_buf(),
            device_id,
            device_name,
            trust,
            codes,
            port: AtomicI64::new(0),
            direct_mode,
        });

        // ---- HTTP 面 + 发现 ----
        let temp_dir = data_dir.join("apkg-tmp");
        std::fs::create_dir_all(&temp_dir).map_err(|error| format!("创建临时目录失败：{error}"))?;
        let sink: Arc<dyn LanServerSink> = Arc::new(NodeSink(inner.clone()));
        let server = LanSyncServer::start(sink, temp_dir, port_hint)
            .map_err(|error| error)?;
        let port = server.port();
        inner.port.store(port as i64, Ordering::Relaxed);

        let discovery = match discovery_port {
            Some(udp_port) => {
                let mut announce = peer_info_object(&inner.own_peer_info(now_secs()));
                announce.insert("autopair".into(), json!(true));
                let discovery_inner = inner.clone();
                match LanDiscovery::start_on(
                    udp_port,
                    announce,
                    move |peer, source_ip, protocol| {
                        discovery_inner.peer_discovered(peer, source_ip, protocol)
                    },
                ) {
                    Ok(discovery) => Some(discovery),
                    // 发现起不来：把已起的 HTTP 面也停掉再报错，别泄漏 accept 线程
                    Err(error) => {
                        server.stop();
                        return Err(error);
                    }
                }
            }
            None => None,
        };

        // ---- worker ----
        inner.stop_worker.store(false, Ordering::Relaxed);
        let worker_inner = inner.clone();
        let worker = std::thread::Builder::new()
            .name("lansync-worker".into())
            .spawn(move || worker_loop(worker_inner))
            .map_err(|error| format!("LAN sync worker 启动失败：{error}"))?;

        inner.add_log(format!("LAN sync 已启动，端口 {port}"));

        let node = Arc::new(Self {
            inner,
            server: Some(server),
            discovery,
            worker: Mutex::new(Some(worker)),
        });
        Ok(node)
    }

    pub fn stop(&self) {
        self.inner.stop_worker.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(worker) = guard.take() {
                let _ = worker.join();
            }
        }
        if let Some(discovery) = &self.discovery {
            discovery.request_stop();
        }
        if let Some(server) = &self.server {
            server.stop();
        }
        self.inner.add_log("LAN sync 已停止".into());
    }

    pub fn device_id(&self) -> &str {
        &self.inner.device_id
    }

    pub fn port(&self) -> u16 {
        self.inner.port.load(Ordering::Relaxed) as u16
    }

    /// 本地集合有任何数据变更就调一次——"任何数据变更都值得一次 LAN sync 轮次"。
    pub fn note_local_write(&self) {
        let now = crate::lansync::client::now_millis();
        self.inner.local_write_at.store(now, Ordering::Relaxed);
        self.inner.local_dirty.store(true, Ordering::Relaxed);
    }

    pub fn run_once_now(&self) {
        self.inner.run_once.store(true, Ordering::Relaxed);
    }

    pub fn unpair(&self, peer_id: &str) {
        let _ = self.inner.trust.remove_peer(peer_id);
        if let Ok(devices) = self.inner.trust.load() {
            if let Ok(mut state) = self.inner.state.lock() {
                state.devices = devices;
                state.last_sync_by_peer.remove(peer_id);
                let shown = if peer_id.len() > 8 { format!("{}…", &peer_id[..8]) } else { peer_id.to_string() };
                state.log.push(LogLine { at: now_secs(), text: format!("已解除配对 {shown}") });
                trim_log(&mut state.log);
            }
        }
    }

    pub fn set_auto_pair_enabled(&self, enabled: bool) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.auto_pair_enabled = enabled;
        }
    }

    pub fn progress_text(&self) -> Option<String> {
        let state = self.inner.state.lock().expect("node state");
        if state.progress_step.is_empty() {
            None
        } else {
            Some(format!("{}：{}", state.progress_peer, state.progress_step))
        }
    }

    pub fn busy(&self) -> bool {
        self.inner.busy.load(Ordering::Relaxed)
    }

    pub fn peer_views(&self) -> Vec<PeerView> {
        let state = self.inner.state.lock().expect("node state");
        let now = now_secs();
        state
            .devices
            .iter()
            .map(|device| PeerView {
                id: device.peer_id.clone(),
                name: device.name.clone(),
                kind: device.kind.clone(),
                paired: device.paired,
                online: now - device.last_seen <= ONLINE_WINDOW_SECS,
                last_seen: device.last_seen,
                last_sync: state.last_sync_by_peer.get(&device.peer_id).copied().unwrap_or(0),
                security_code: device.security_code.clone(),
            })
            .collect()
    }

    pub fn log_lines(&self) -> Vec<LogLine> {
        self.inner.state.lock().expect("node state").log.clone()
    }

    /// 测试注入口：直接喂一条发现事件，绕过 UDP（与 anki-qt transport 门的
    /// feedDiscovery 同一接缝）。`added_via` 走互信表的来历字段（"manual" =
    /// 操作者指定的对端，自动配对时无条件发起）。
    pub fn feed_discovery(&self, peer: Map<String, Value>, source_ip: &str, protocol: i64) {
        self.feed_discovery_with_via(peer, source_ip, protocol, "");
    }

    pub fn feed_discovery_with_via(
        &self,
        peer: Map<String, Value>,
        source_ip: &str,
        protocol: i64,
        added_via: &str,
    ) {
        self.inner.peer_discovered_with_via(peer, source_ip.to_string(), protocol, added_via);
    }
}

/// Drop 兜底：句柄被丢弃时也把线程停干净。
impl Drop for LanSyncNode {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------- 发现回调 ----------------

impl NodeInner {
    fn peer_discovered(&self, peer: Map<String, Value>, source_ip: String, protocol: i64) {
        self.peer_discovered_with_via(peer, source_ip, protocol, "");
    }

    fn peer_discovered_with_via(&self, peer: Map<String, Value>, source_ip: String, protocol: i64, added_via: &str) {
        let id = peer
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if id.is_empty() || id == self.device_id || protocol < 2 {
            return;
        }
        let device = Device {
            peer_id: id.clone(),
            name: peer.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            kind: peer.get("kind").and_then(Value::as_str).unwrap_or(DEVICE_KIND).to_string(),
            protocol: protocol as i64,
            endpoints: vec![format!("{}:{}", source_ip, peer.get("port").and_then(Value::as_i64).unwrap_or(0))],
            last_seen: now_secs(),
            added_via: added_via.to_string(),
            ..Device::default()
        };
        let paired = {
            let _ = self.trust.upsert(&device, now_secs());
            self.refresh_devices();
            let already_paired = self
                .state
                .lock()
                .ok()
                .and_then(|state| state.devices.iter().find(|d| d.peer_id == id).map(|d| d.paired))
                .unwrap_or(false);
            // 已配对对端上线 → 拉它在离线期间的变更
            if already_paired {
                if let Ok(mut state) = self.state.lock() {
                    state.notify_due = true;
                }
            }
            already_paired
        };
        let _ = paired;
    }

    fn add_log(&self, text: String) {
        if let Ok(mut state) = self.state.lock() {
            state.log.push(LogLine { at: now_secs(), text });
            trim_log(&mut state.log);
        }
    }

    fn own_peer_info(&self, now_secs_value: i64) -> PeerInfo {
        PeerInfo {
            device_id: self.device_id.clone(),
            name: self.device_name.clone(),
            kind: DEVICE_KIND.to_string(),
            protocol: PROTOCOL_VERSION,
            modes: vec!["apkg".to_string()],
            roles: vec!["p2p".to_string()],
            port: (self.port.load(Ordering::Relaxed) as i64).max(HTTP_PORT as i64),
            kids: Vec::new(),
            ts: now_secs_value,
            hub_port: 0,
        }
    }

    fn secret_for_peer(&self, peer_id: &str) -> Vec<u8> {
        let state = self.state.lock().expect("node state");
        let device = state.devices.iter().find(|device| device.peer_id == peer_id);
        // 免配对直连：未配对（甚至尚未入表）的对端直接用公开密钥，跳过握手。
        if self.direct_mode && device.map(|d| !d.paired).unwrap_or(true) {
            return crate::lansync::crypto::direct_secret();
        }
        device
            .map(|device| hex::decode(&device.secret_hex).unwrap_or_default())
            .unwrap_or_default()
    }

    fn kid_for_peer(&self, peer_id: &str) -> String {
        let state = self.state.lock().expect("node state");
        let device = state.devices.iter().find(|device| device.peer_id == peer_id);
        if self.direct_mode && device.map(|d| !d.paired).unwrap_or(true) {
            return crate::lansync::crypto::direct_kid();
        }
        device
            .map(|device| device.kid.clone())
            .unwrap_or_default()
    }

    fn refresh_devices(&self) {
        if let Ok(devices) = self.trust.load() {
            if let Ok(mut state) = self.state.lock() {
                state.devices = devices;
            }
        }
    }

    /// B22 媒体启发式：媒体目录的廉价变更签名 = 文件数 + 总字节。一次全遍历
    /// ~几百 ms，只在变更轮次跑。
    fn media_scan(&self) -> (i64, i64) {
        let mut files: i64 = 0;
        let mut bytes: i64 = 0;
        let media_dir = self.data_dir.join("media");
        if let Ok(entries) = std::fs::read_dir(&media_dir) {
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_file() {
                    files += 1;
                    bytes += meta.len() as i64;
                }
            }
        }
        (files, bytes)
    }
}

fn trim_log(log: &mut Vec<LogLine>) {
    while log.len() > LOG_MAX_LINES {
        log.remove(0);
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "anki-gpui".to_string())
}

// ---------------- LanServerSink ----------------

struct NodeSink(Arc<NodeInner>);

impl LanServerSink for NodeSink {
    fn info_document(&self) -> (Map<String, Value>, String) {
        let mut state = self.0.state.lock().expect("node state");
        let now = now_secs();
        if !state.auto_pair_enabled {
            return (peer_info_object(&self.0.own_peer_info(now)), String::new());
        }
        ensure_ticket(&self.0, &mut state, now);
        let mut info = self.0.own_peer_info(now);
        for device in &state.devices {
            if device.paired && !device.kid.is_empty() && !info.kids.contains(&device.kid) {
                info.kids.push(device.kid.clone());
            }
        }
        let ticket = state.pair_ticket.clone();
        (peer_info_object(&info), ticket)
    }

    fn pair_begin_document(&self) -> Result<Map<String, Value>, String> {
        let mut state = self.0.state.lock().expect("node state");
        let now = now_secs();
        ensure_ticket(&self.0, &mut state, now);
        if state.pair_ticket.is_empty() {
            return Err("internal_error".into());
        }
        let begun = begin_pair(&self.0, now)?;
        let mut reply = Map::new();
        reply.insert("pair_code".into(), json!(begun.0));
        reply.insert("security_code".into(), Value::Null);
        reply.insert("expires_in".into(), json!(begun.1));
        reply.insert("hint".into(), json!("输入到对端，或由自动配对消费"));
        Ok(reply)
    }

    fn pair_commit_document(
        &self,
        payload: &Map<String, Value>,
        _source_ip: &str,
    ) -> Result<Map<String, Value>, String> {
        let now = now_secs();
        let own = self.0.own_peer_info(now);
        // handle_commit / refresh_devices 不许在持有 state 锁时调用（Mutex
        // 不可重入，嵌套锁 = 当场死锁，transport 门已抓过一次）。
        let result = handle_commit(&own, &self.0.codes, &self.0.trust, payload, now)?;
        self.0.refresh_devices();
        {
            let mut state = self.0.state.lock().expect("node state");
            let shown = result.peer_id.clone();
            state.log.push(LogLine {
                at: now,
                text: format!("已配对 {}（安全码 {}，日志备查）", shown, result.security_code),
            });
            trim_log(&mut state.log);
        }
        let mut reply = Map::new();
        reply.insert("peer_info".into(), Value::Object(result.peer_info));
        reply.insert("envelope".into(), result.envelope);
        reply.insert("security_code".into(), json!(result.security_code));
        reply.insert("peer_id".into(), json!(result.peer_id));
        Ok(reply)
    }

    fn devices_sync_document(&self, request: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let mut state = self.0.state.lock().expect("node state");
        // 只收公开字段：name/kind/protocol 刷新；地址和配对状态留在本地（SPEC §5）
        let incoming = request.get("devices").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut changed = false;
        for value in incoming {
            let Some(device) = value.as_object() else { continue };
            let peer_id = device.get("peer_id").and_then(Value::as_str).unwrap_or_default().to_string();
            for known in &mut state.devices {
                if known.peer_id == peer_id {
                    if let Some(name) = device.get("name").and_then(Value::as_str) {
                        known.name = name.to_string();
                    }
                    if let Some(kind) = device.get("kind").and_then(Value::as_str) {
                        known.kind = kind.to_string();
                    }
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.0.trust.save(&state.devices);
        }
        let now = now_secs();
        let out: Vec<Value> = state
            .devices
            .iter()
            .map(|device| {
                json!({
                    "peer_id": device.peer_id,
                    "name": device.name,
                    "kind": device.kind,
                    "protocol": device.protocol,
                    "kid": device.kid,
                    "paired": device.paired,
                    "last_seen": device.last_seen,
                })
            })
            .collect();
        let mut reply = Map::new();
        reply.insert("devices".into(), Value::Array(out));
        reply.insert("now".into(), json!(now));
        Ok(reply)
    }

    fn round_notify_document(&self, peer_id: &str, peer_name: &str) -> Result<Map<String, Value>, String> {
        let mut state = self.0.state.lock().expect("node state");
        state.notify_due = true;
        state.notify_peer_id = peer_id.to_string();
        let shown = if peer_name.is_empty() { peer_id.to_string() } else { peer_name.to_string() };
        state.log.push(LogLine { at: now_secs(), text: format!("对端 {shown} 通知有变更") });
        trim_log(&mut state.log);
        Ok(Map::from_iter([("queued".to_string(), json!(true))]))
    }

    fn state_document(&self) -> Map<String, Value> {
        let state = self.0.state.lock().expect("node state");
        let log: Vec<Value> = state
            .log
            .iter()
            .map(|line| json!(format!("{}  {}", format_secs_hhmmss(line.at), line.text)))
            .collect();
        let mut object = Map::new();
        object.insert("busy".into(), json!(self.0.busy.load(Ordering::Relaxed)));
        object.insert("log".into(), Value::Array(log));
        if !state.progress_step.is_empty() {
            object.insert(
                "progress".into(),
                json!({ "peer": state.progress_peer, "step": state.progress_step }),
            );
        }
        object
    }

    fn secret_for_kid(&self, kid: &str) -> Vec<u8> {
        // 直连公开 kid：只在开关打开时放行；关掉后同一份密文立刻失效。
        if self.0.direct_mode && kid == crate::lansync::crypto::direct_kid() {
            return crate::lansync::crypto::direct_secret();
        }
        let state = self.0.state.lock().expect("node state");
        state
            .devices
            .iter()
            .find(|device| device.paired && device.kid == kid)
            .map(|device| hex::decode(&device.secret_hex).unwrap_or_default())
            .unwrap_or_default()
    }

    fn profile_name(&self) -> String {
        // 与 anki-qt 一致：apkg 模式不做 profile 路由守卫
        String::new()
    }

    fn export_collection_to(&self, peer_name: &str, out_path: &PathBuf) -> Result<i64, String> {
        if self.0.busy.swap(true, Ordering::SeqCst) {
            return Err("BUSY".into());
        }
        {
            let mut state = self.0.state.lock().expect("node state");
            state.progress_peer = peer_name.to_string();
            state.progress_step = "导出整库".into();
        }
        let result = self.0.backend.export_apkg_opt(out_path, true);
        if let Err(error) = &result {
            self.0.add_log(format!("导出失败：{error}"));
        }
        self.0.busy.store(false, Ordering::SeqCst);
        result?;
        {
            let mut state = self.0.state.lock().expect("node state");
            state.progress_step = "传输".into();
        }
        Ok(std::fs::metadata(out_path).map(|meta| meta.len() as i64).unwrap_or(0))
    }

    fn import_spooled(
        &self,
        peer_name: &str,
        _meta: &Map<String, Value>,
        spool_path: &PathBuf,
        body_len: i64,
    ) -> Result<(), String> {
        let _ = body_len;
        if self.0.busy.swap(true, Ordering::SeqCst) {
            return Err("BUSY".into());
        }
        {
            let mut state = self.0.state.lock().expect("node state");
            state.progress_peer = peer_name.to_string();
            state.progress_step = "导入整库".into();
        }
        let presets = {
            let mut state = self.0.state.lock().expect("node state");
            if state.presets.is_none() {
                state.presets = self.0.backend.import_apkg_presets().ok();
            }
            state.presets.clone()
        };
        let result = match presets {
            Some(presets) => self.0.backend.import_apkg(spool_path, &presets),
            None => self.0.backend.import_package(spool_path),
        };
        self.0.busy.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => {
                self.0.add_log(format!("导入 {peer_name}：完成"));
                Ok(())
            }
            Err(error) => {
                self.0.add_log(format!("导入失败：{error}"));
                Err("internal_error".into())
            }
        }
    }
}

/// 一次配对 begin：返回 (pair_code, ttl_secs)。
fn begin_pair(node: &Arc<NodeInner>, now: i64) -> Result<(String, i64), String> {
    let code = PairCodeBook::generate_code();
    let contribution = PairCodeBook::generate_contribution();
    let (_expires_at, ttl) = node.codes.issue(&code, &contribution, now, crate::lansync::paircodes::DEFAULT_TTL_SECS)?;
    Ok((code, ttl))
}

fn ensure_ticket(node: &Arc<NodeInner>, state: &mut NodeState, now: i64) {
    if state.ticket_expires == 0 || now + TICKET_REFRESH_MARGIN_SECS >= state.ticket_expires {
        match begin_pair(node, now) {
            Ok((code, _ttl)) => {
                let local_ip = crate::lansync::discovery::local_site_local_addresses()
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                let ticket = Ticket {
                    device_id: node.device_id.clone(),
                    name: node.device_name.clone(),
                    kind: DEVICE_KIND.to_string(),
                    host: local_ip,
                    port: (node.port.load(Ordering::Relaxed) as u16).max(HTTP_PORT),
                    pair_code: code,
                };
                match encode_ticket(&ticket) {
                    Ok(text) => state.pair_ticket = text,
                    Err(_) => state.pair_ticket.clear(),
                }
                state.ticket_expires = now + crate::lansync::paircodes::DEFAULT_TTL_SECS;
            }
            Err(_) => state.pair_ticket.clear(),
        }
    }
}

fn format_secs_hhmmss(secs: i64) -> String {
    format_hhmmss(secs)
}

/// 供状态面板复用的 HH:MM:SS 展示格式（本地时区，对齐 anki-qt 的日志列）。
pub fn format_hhmmss(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|time| time.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

// ---------------- worker ----------------

fn worker_loop(inner: Arc<NodeInner>) {
    while !inner.stop_worker.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(1000));
        if inner.stop_worker.load(Ordering::Relaxed) {
            break;
        }
        let now_ms = crate::lansync::client::now_millis();

        if now_ms - inner.last_scan_at.load(Ordering::Relaxed) >= AUTO_PAIR_SCAN_MS {
            inner.last_scan_at.store(now_ms, Ordering::Relaxed);
            auto_pair_scan(&inner, now_ms);
        }

        let mut round_due = inner.run_once.swap(false, Ordering::Relaxed);
        let mut want_push = false;
        let mut want_pull = false;
        // B22 事件驱动：轮次只在真实变更事件上触发——没有定时盲导出。
        // ① 本地写入（去抖）→ push + pull
        let write_at = inner.local_write_at.load(Ordering::Relaxed);
        if write_at > 0
            && now_ms - write_at >= WRITE_DEBOUNCE_MS
            && now_ms - inner.last_round_at.load(Ordering::Relaxed) >= MIN_ROUND_INTERVAL_MS
        {
            round_due = true;
            want_push = true;
            want_pull = true;
        }
        // ② 对端 round/notify → 拉它的变更
        if inner.state.lock().map(|mut state| {
            let due = state.notify_due;
            state.notify_due = false;
            due
        }).unwrap_or(false) {
            round_due = true;
            want_pull = true;
        }
        // ③ 安全网：已配对对端可能在两端都离线时变了（漏掉的通知）——慢节奏 pull
        if now_ms - inner.last_round_at.load(Ordering::Relaxed) >= SAFETY_NET_MS {
            round_due = true;
            want_pull = true;
        }
        if round_due && !inner.busy.load(Ordering::Relaxed) {
            run_rounds(&inner, now_ms, want_push, want_pull);
        }
    }
}

/// 自动配对扫描：每 5 秒对未配对已见设备做一次。**只有 device_id 字典序较小的
/// 一方发起**（added_via == manual 例外）——否则双方同时握手会铸出两把不同的
/// 共享密钥，永不收敛。手动行（用户已宣告该对端；对端未必认识我们）总是发起。
fn auto_pair_scan(inner: &Arc<NodeInner>, now_ms: i64) {
    struct Candidate {
        id: String,
        name: String,
        ip: String,
        port: u16,
    }
    let candidates: Vec<Candidate> = {
        let state = inner.state.lock().expect("node state");
        if !state.auto_pair_enabled || inner.direct_mode {
            // 直连模式不需要共享密钥，跳过握手，否则会为了已经能用的对端白跑一轮。
            return;
        }
        let mut candidates = Vec::new();
        for device in &state.devices {
            if device.paired || device.peer_id == inner.device_id {
                continue;
            }
            let retry_at = state.auto_pair_retry.get(&device.peer_id).copied().unwrap_or(0);
            if now_ms < retry_at {
                continue;
            }
            let manual = device.added_via == "manual";
            if !manual && !(inner.device_id < device.peer_id) {
                continue;
            }
            let mut ip = String::new();
            let mut port: u16 = 0;
            for endpoint in &device.endpoints {
                let mut host = endpoint.clone();
                // ::ffff:192.168.x.x 映射 v4 形式——按 v4 解析前先剥掉
                if let Some(rest) = host.strip_prefix("::ffff:") {
                    host = rest.to_string();
                }
                if let Some(colon) = host.rfind(':') {
                    let candidate_port: u16 = host[colon + 1..].parse().unwrap_or(0);
                    if candidate_port == 0 {
                        continue;
                    }
                    ip = host[..colon].to_string();
                    port = candidate_port;
                    if !ip.starts_with("::ffff:") {
                        break; // 优先干净的 v4 端点
                    }
                }
            }
            if ip.is_empty() || port == 0 {
                continue;
            }
            candidates.push(Candidate {
                id: device.peer_id.clone(),
                name: device.name.clone(),
                ip,
                port,
            });
        }
        candidates
    };

    for candidate in candidates {
        if inner.stop_worker.load(Ordering::Relaxed) || inner.busy.load(Ordering::Relaxed) {
            return;
        }
        let mut client = LanHttpClient::new();
        client.peer_name = inner.device_name.clone();
        client.peer_id = inner.device_id.clone();
        let headers = HashMap::new();
        let reply = client.request("GET", &candidate.ip, candidate.port, "/info", &headers, &[], 8000);
        if !reply.ok() {
            if let Ok(mut state) = inner.state.lock() {
                state.auto_pair_retry.insert(candidate.id.clone(), now_ms + AUTO_PAIR_COOLDOWN_MS);
                state.log.push(LogLine {
                    at: now_secs(),
                    text: format!("自动配对 {} 探测失败：{}", candidate.name, reply.error),
                });
                trim_log(&mut state.log);
            }
            return;
        }
        let info: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        if !info.get("autopair").and_then(Value::as_bool).unwrap_or(false) {
            continue; // 对端要手动配对；别打扰
        }
        let ticket = info.get("pair_ticket").and_then(Value::as_str).unwrap_or_default().to_string();
        if ticket.is_empty() {
            continue;
        }
        let parsed = match decode_ticket(&ticket) {
            Ok(parsed) if !parsed.pair_code.is_empty() && parsed.device_id == candidate.id => parsed,
            Ok(_) | Err(_) => {
                if let Ok(mut state) = inner.state.lock() {
                    state.auto_pair_retry.insert(candidate.id.clone(), now_ms + AUTO_PAIR_COOLDOWN_MS);
                }
                continue;
            }
        };

        // ---- 完全带内（in-band）的握手 ----
        let own_contribution = PairCodeBook::generate_contribution();
        let commit = {
            let now_secs_value = now_ms / 1000;
            let own = inner.own_peer_info(now_secs_value);
            match make_commit(&own, &parsed.pair_code, &own_contribution, now_secs_value) {
                Ok(commit) => commit,
                Err(error) => {
                    if let Ok(mut state) = inner.state.lock() {
                        state.auto_pair_retry.insert(candidate.id.clone(), now_ms + AUTO_PAIR_COOLDOWN_MS);
                        state.log.push(LogLine { at: now_secs(), text: format!("自动配对 {} 失败：{error}", candidate.name) });
                        trim_log(&mut state.log);
                    }
                    return;
                }
            }
        };
        let mut client = LanHttpClient::new();
        client.peer_name = inner.device_name.clone();
        client.peer_id = inner.device_id.clone();
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let body = serde_json::to_vec(&Value::Object(commit)).expect("commit serializes");
        let reply: LanHttpResult = client.request("POST", &candidate.ip, candidate.port, "/pair/commit", &headers, &body, 15000);
        let answer: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        if !reply.ok() || !answer.is_object() {
            if let Ok(mut state) = inner.state.lock() {
                state.auto_pair_retry.insert(candidate.id.clone(), now_ms + AUTO_PAIR_COOLDOWN_MS);
                let code = answer.get("error").and_then(Value::as_str).unwrap_or_default().to_string();
                state.log.push(LogLine {
                    at: now_secs(),
                    text: format!("自动配对 {} 失败：{}", candidate.name, if code.is_empty() { reply.error } else { code }),
                });
                trim_log(&mut state.log);
            }
            return;
        }
        {
            let now_secs_value = now_ms / 1000;
            let own = inner.own_peer_info(now_secs_value);
            let answer_object = answer.as_object().expect("checked above");
            match finish_commit(&own, &inner.trust, &parsed.pair_code, &own_contribution, answer_object, now_secs_value) {
                Ok((peer_info, security_code)) => {
                    inner.refresh_devices();
                    if let Ok(mut state) = inner.state.lock() {
                        state.auto_pair_retry.remove(&candidate.id);
                        let shown = if peer_info.name.is_empty() { candidate.name.clone() } else { peer_info.name.clone() };
                        state.log.push(LogLine {
                            at: now_secs(),
                            text: format!("自动配对 {shown} 完成（安全码 {security_code}，日志备查）"),
                        });
                        trim_log(&mut state.log);
                    }
                }
                Err(error) => {
                    if let Ok(mut state) = inner.state.lock() {
                        state.auto_pair_retry.insert(candidate.id.clone(), now_ms + AUTO_PAIR_COOLDOWN_MS);
                        state.log.push(LogLine { at: now_secs(), text: format!("自动配对 {} 失败：{error}", candidate.name) });
                        trim_log(&mut state.log);
                    }
                    return;
                }
            }
        }
    }
}

/// 对每个在线的已配对对端跑一轮 push+pull。
fn run_rounds(inner: &Arc<NodeInner>, now_ms: i64, want_push: bool, want_pull: bool) {
    struct Target {
        id: String,
        name: String,
        ip: String,
        port: u16,
        last_sync: i64,
    }
    let targets: Vec<Target> = {
        let state = inner.state.lock().expect("node state");
        let now_secs_value = now_ms / 1000;
        let mut targets = Vec::new();
        for device in &state.devices {
            // 直连模式下所有在线设备都可直接同步，不再要求配对。
            if (!device.paired && !inner.direct_mode) || device.peer_id == inner.device_id {
                continue;
            }
            if now_secs_value - device.last_seen > ONLINE_WINDOW_SECS {
                continue;
            }
            let mut ip = String::new();
            let mut port: u16 = 0;
            for endpoint in &device.endpoints {
                let mut host = endpoint.clone();
                if let Some(rest) = host.strip_prefix("::ffff:") {
                    host = rest.to_string();
                }
                if let Some(colon) = host.rfind(':') {
                    ip = host[..colon].to_string();
                    port = host[colon + 1..].parse().unwrap_or(0);
                    break;
                }
            }
            if ip.is_empty() || port == 0 {
                continue;
            }
            // "从没和我们同步过" = 还没有成功轮次记录；lastSeen == 0 的设备上面已滤掉，
            // 所以 last-sync map 是唯一可靠的来源。
            targets.push(Target {
                id: device.peer_id.clone(),
                name: device.name.clone(),
                ip,
                port,
                last_sync: state.last_sync_by_peer.get(&device.peer_id).copied().unwrap_or(0),
            });
        }
        targets
    };
    if targets.is_empty() {
        inner.last_round_at.store(now_ms, Ordering::Relaxed); // 没人对端在线；下个事件 tick 照常
        return;
    }
    // 导入预设取一次原样复用（C++ m_presetsFetched 同款）
    if let Ok(mut state) = inner.state.lock() {
        if state.presets.is_none() {
            state.presets = inner.backend.import_apkg_presets().ok();
        }
    }
    for target in targets {
        if inner.stop_worker.load(Ordering::Relaxed) || inner.busy.load(Ordering::Relaxed) {
            return;
        }
        round_one(inner, &target.id, &target.name, &target.ip, target.port, want_push, want_pull, target.last_sync);
    }
    inner.last_round_at.store(crate::lansync::client::now_millis(), Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn round_one(
    inner: &Arc<NodeInner>,
    peer_id: &str,
    peer_name: &str,
    ip: &str,
    port: u16,
    want_push: bool,
    want_pull: bool,
    peer_last_sync: i64,
) {
    if inner.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = crate::lansync::client::now_millis();
    let set_progress = |step: &str| {
        if let Ok(mut state) = inner.state.lock() {
            state.progress_peer = peer_name.to_string();
            state.progress_step = step.to_string();
        }
    };

    let mut push_bytes: i64 = 0;
    let mut pull_bytes: i64 = 0;
    let mut failure = String::new();

    // ---- push：导出 → POST /apkg/import（信封在头里）----
    // B22 媒体启发式：常规轮次只带收藏；只有对端从没同步过、或媒体目录在上次
    // 带媒体推送之后变了，才带上媒体。
    let never_synced = peer_last_sync == 0;
    let with_media = want_push && (never_synced || media_changed_since_push(inner));
    let out_path = inner.data_dir.join(format!("apkg-push-{}.colpkg", crate::lansync::client::now_millis()));
    if want_push {
        set_progress(if with_media { "导出整库（含媒体）" } else { "导出收藏" });
        if let Err(error) = inner.backend.export_apkg_opt(&out_path, with_media) {
            failure = format!("导出失败：{error}");
        } else {
            set_progress("推送");
            let kid = inner.kid_for_peer(peer_id);
            let secret = inner.secret_for_peer(peer_id);
            push_bytes = std::fs::metadata(&out_path).map(|meta| meta.len() as i64).unwrap_or(0);
            let meta = json!({ "profile": Value::Null, "bytes": push_bytes });
            let sealed = seal(&serde_json::to_vec(&meta).expect("meta"), &secret, "apkg/import", &kid, now_secs(), None);
            match sealed {
                Ok(envelope) => {
                    let mut client = LanHttpClient::new();
                    client.peer_name = inner.device_name.clone();
                    client.peer_id = inner.device_id.clone();
                    let mut headers = HashMap::new();
                    headers.insert("X-Anki-Kid".to_string(), kid.clone());
                    headers.insert(
                        "X-Anki-Envelope".to_string(),
                        String::from_utf8(envelope_url_safe_header(&envelope)).expect("ascii header"),
                    );
                    let reply = client.post_file(ip, port, "/apkg/import", &headers, &out_path, 300_000);
                    if !reply.ok() {
                        failure = format!("推送失败：{} {}", reply.status, String::from_utf8_lossy(&reply.body[..reply.body.len().min(200)]));
                    } else {
                        let answer: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
                        let opened = answer
                            .as_object()
                            .and_then(|object| envelope_from_json(object).ok())
                            .ok_or_else(|| "推送应答不是信封".to_string())
                            .and_then(|answer_envelope| {
                                open_envelope(&answer_envelope, &secret, "apkg/import", &kid, now_secs(), None)
                            });
                        match opened {
                            Ok(_) => {}
                            Err(open_error) => failure = format!("推送应答失败：{open_error}"),
                        }
                    }
                }
                Err(error) => failure = format!("推送失败：{error}"),
            }
            let _ = std::fs::remove_file(&out_path);
        }
    }

    // ---- pull：POST /apkg/export（信封在 body 里）→ 导入 ----
    if failure.is_empty() && want_pull {
        set_progress("拉取");
        let in_path = inner.data_dir.join(format!("apkg-pull-{}.colpkg", crate::lansync::client::now_millis()));
        let kid = inner.kid_for_peer(peer_id);
        let secret = inner.secret_for_peer(peer_id);
        let request_envelope = seal(b"{}", &secret, "apkg/export", &kid, now_secs(), None);
        match request_envelope {
            Ok(request_envelope) => {
                let export_body = envelope_json(&request_envelope).into_bytes();
                let mut client = LanHttpClient::new();
                client.peer_name = inner.device_name.clone();
                client.peer_id = inner.device_id.clone();
                let mut headers = HashMap::new();
                headers.insert("X-Anki-Kid".to_string(), kid.clone());
                let reply = client.download_to_file(ip, port, "/apkg/export", &headers, &export_body, &in_path, 600_000);
                let nonce_echo = reply.headers.get("x-anki-xfer").cloned().unwrap_or_default();
                use base64::Engine as _;
                if !reply.ok() {
                    failure = format!(
                        "拉取失败：{} {} {}",
                        reply.status,
                        String::from_utf8_lossy(&reply.body[..reply.body.len().min(120)]),
                        reply.error
                    );
                } else if nonce_echo != base64::engine::general_purpose::STANDARD.encode(&request_envelope.nonce) {
                    failure = "拉取失败：xfer_mismatch".into();
                } else {
                    pull_bytes = std::fs::metadata(&in_path).map(|meta| meta.len() as i64).unwrap_or(0);
                    set_progress("导入整库");
                    let presets = inner
                        .state
                        .lock()
                        .ok()
                        .and_then(|state| state.presets.clone());
                    let import_result = match presets {
                        Some(presets) => inner.backend.import_apkg(&in_path, &presets),
                        None => inner.backend.import_package(&in_path),
                    };
                    match import_result {
                        Ok(()) => {}
                        Err(error) => failure = format!("导入失败：{error}"),
                    }
                }
                let _ = std::fs::remove_file(&in_path);
            }
            Err(error) => failure = format!("拉取失败：{error}"),
        }
    }

    let millis = crate::lansync::client::now_millis() - started;
    inner.busy.store(false, Ordering::SeqCst);
    {
        let mut state = inner.state.lock().expect("node state");
        state.progress_step.clear();
        if failure.is_empty() {
            state.last_sync_by_peer.insert(peer_id.to_string(), now_secs());
            state.log.push(LogLine {
                at: now_secs(),
                text: format!("同步 {peer_name} 完成（推送 {push_bytes} / 拉取 {pull_bytes} 字节，{millis} ms）"),
            });
        } else {
            state.log.push(LogLine { at: now_secs(), text: format!("同步 {peer_name} 失败：{failure}") });
        }
        trim_log(&mut state.log);
    }
    if failure.is_empty() {
        // 对端收到了我们的全部内容；常规推送停到收藏或媒体再次变化为止
        inner.local_dirty.store(false, Ordering::Relaxed);
        if with_media {
            note_media_pushed(inner);
        }
        // 尽力而为的"我也变了"，对齐安卓引擎（§5）
        notify_peer(inner, peer_id, peer_name, ip, port);
    }
}

fn media_changed_since_push(inner: &Arc<NodeInner>) -> bool {
    let (files, bytes) = inner.media_scan();
    let (snap_files, snap_bytes) = {
        let state = inner.state.lock().expect("node state");
        (state.media_snap_files, state.media_snap_bytes)
    };
    snap_files < 0 || files != snap_files || bytes != snap_bytes
}

fn note_media_pushed(inner: &Arc<NodeInner>) {
    let (files, bytes) = inner.media_scan();
    if let Ok(mut state) = inner.state.lock() {
        state.media_snap_files = files;
        state.media_snap_bytes = bytes;
    }
}

fn notify_peer(inner: &Arc<NodeInner>, peer_id: &str, _peer_name: &str, ip: &str, port: u16) {
    let kid = inner.kid_for_peer(peer_id);
    let secret = inner.secret_for_peer(peer_id);
    if secret.is_empty() {
        return;
    }
    let Ok(envelope) = seal(b"{}", &secret, "round/notify", &kid, now_secs(), None) else {
        return;
    };
    let mut client = LanHttpClient::new();
    client.peer_name = inner.device_name.clone();
    client.peer_id = inner.device_id.clone();
    let mut headers = HashMap::new();
    headers.insert("X-Anki-Kid".to_string(), kid);
    let _reply: LanHttpResult = client.request(
        "POST",
        ip,
        port,
        "/round/notify",
        &headers,
        envelope_json(&envelope).as_bytes(),
        10_000,
    );
}
