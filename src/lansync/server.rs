//! SPEC-v2 §5 HTTP 面。移植自 anki-qt `src/lansync_server.{h,cpp}`：accept 线程 +
//! **每连接一线程**、阻塞读（NanoHTTPD 语义——安卓端就是这个模型，apkg 长腿可能
//! 跑几分钟而其余路由不受影响）。响应恒带 `Connection: close`（§5.1 对
//! leftover-body 污染问题的解法，也让解析器免去 keep-alive 状态）。sink 会被
//! 连接线程调用，必须线程安全。

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE as B64_URL};
use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::lansync::crypto::{
    envelope_from_json, envelope_json, open_envelope, seal, Envelope, NonceCache,
};

const MAX_CONTROL_BODY: usize = 64 * 1024;
const MAX_IMPORT_BYTES: i64 = 1024 * 1024 * 1024; // 1 GiB, SPEC §5
const PORT_FALLBACK: u16 = 10; // 5600..5610, SPEC §2

fn is_loopback_address(address: &str) -> bool {
    address.starts_with("127.") || address == "::1" || address == "0:0:0:0:0:0:1"
}

/// 错误码 → HTTP 状态，与 anki-qt statusForErrorCode 同表。
pub fn status_for_error_code(code: &str) -> u16 {
    match code {
        "bad_peer_info" => 400,
        "stale_ts" | "replay" | "kid_mismatch" | "decrypt_failed" | "bad_envelope"
        | "bad_payload" | "xfer_mismatch" | "pair_invalid" => 401,
        "need_magic" | "not_paired" | "hub_off" | "v1_disabled" | "loopback_only"
        | "profile_mismatch" => 403,
        "not_found" => 404,
        "BUSY" | "pair_consumed" | "hub_seed_required" => 409,
        "pair_expired" => 410,
        "length_required" => 411,
        "pair_throttled" => 429,
        "too_large" => 507,
        _ => 500,
    }
}

fn error_body(code: &str, message: &str) -> Value {
    json!({ "error": code, "message": if message.is_empty() { code } else { message } })
}

/// 节点侧的路由实现。方法都从连接线程调用。
pub trait LanServerSink: Send + Sync {
    /// GET /info — v2 body；非空 `pair_ticket` 额外播报 `autopair: true` + `pair_ticket`。
    fn info_document(&self) -> (Map<String, Value>, String);
    fn pair_begin_document(&self) -> Result<Map<String, Value>, String>;
    /// 对端发来的 `pair_code`+`peer_info`+`envelope`。Ok = 成功（返回 JSON 应答）。
    fn pair_commit_document(
        &self,
        payload: &Map<String, Value>,
        source_ip: &str,
    ) -> Result<Map<String, Value>, String>;
    /// 信封认证后的 /devices/sync；`request` 是解开的明文。
    fn devices_sync_document(&self, request: &Map<String, Value>) -> Result<Map<String, Value>, String>;
    fn round_notify_document(&self, peer_id: &str, peer_name: &str) -> Result<Map<String, Value>, String>;
    fn state_document(&self) -> Map<String, Value>;
    /// 空 secret = 未知 kid → 403 `not_paired`。
    fn secret_for_kid(&self, kid: &str) -> Vec<u8>;
    /// 空 = 导入不做 profile 路由守卫。
    fn profile_name(&self) -> String;
    /// 把整库包写到 `out_path`。阻塞；在连接线程上运行。返回字节数。
    fn export_collection_to(&self, peer_name: &str, out_path: &PathBuf) -> Result<i64, String>;
    /// spool 的 body 在 `spool_path`（服务器随后删除）。
    fn import_spooled(
        &self,
        peer_name: &str,
        meta: &Map<String, Value>,
        spool_path: &PathBuf,
        body_len: i64,
    ) -> Result<(), String>;
}

struct ServerShared {
    sink: Arc<dyn LanServerSink>,
    temp_dir: PathBuf,
    nonces: Mutex<NonceCache>,
    active: AtomicUsize,
    stop: AtomicBool,
}

pub struct LanSyncServer {
    shared: Arc<ServerShared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    port: AtomicU16,
}

impl LanSyncServer {
    /// `port_hint` 5600 按 SPEC §2 试 hint..hint+10；0 交给 OS 选（测试）。
    /// 实际端口在 start 返回后才有意义。
    pub fn start(
        sink: Arc<dyn LanServerSink>,
        temp_dir: PathBuf,
        port_hint: u16,
    ) -> Result<Arc<Self>, String> {
        let listener = bind_listener(port_hint)?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("LAN sync 端口读取失败：{error}"))?
            .port();
        let shared = Arc::new(ServerShared {
            sink,
            temp_dir,
            nonces: Mutex::new(NonceCache::default()),
            active: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("lansync-serve".into())
            .spawn(move || accept_loop(listener, thread_shared))
            .map_err(|error| format!("LAN sync 服务线程启动失败：{error}"))?;
        Ok(Arc::new(Self {
            shared,
            thread: Mutex::new(Some(thread)),
            port: AtomicU16::new(port),
        }))
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.thread.lock() {
            if let Some(thread) = guard.take() {
                let _ = thread.join();
            }
        }
        // 在途 handler 跑到自己的超时为止（最多等 10s，超出则交给进程退出回收）
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.shared.active.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }
}

/// 端口回退走 hint..hint+10（SPEC §2）；hint 0 = OS 任选。
fn bind_listener(port_hint: u16) -> Result<TcpListener, String> {
    if port_hint == 0 {
        return TcpListener::bind(("0.0.0.0", 0))
            .map_err(|error| format!("LAN sync 端口监听失败：{error}"));
    }
    for port in port_hint..=port_hint + PORT_FALLBACK {
        if let Ok(listener) = TcpListener::bind(("0.0.0.0", port)) {
            return Ok(listener);
        }
    }
    Err(format!("端口 {port_hint}-{end} 监听失败", end = port_hint + PORT_FALLBACK))
}

fn accept_loop(listener: TcpListener, shared: Arc<ServerShared>) {
    let _ = listener.set_nonblocking(true);
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, addr)) => {
                shared.active.fetch_add(1, Ordering::Relaxed);
                let thread_shared = shared.clone();
                std::thread::Builder::new()
                    .name("lansync-conn".into())
                    .spawn(move || {
                        let source_ip = addr.ip().to_string();
                        handle_connection(stream, &source_ip, &thread_shared);
                        thread_shared.active.fetch_sub(1, Ordering::Relaxed);
                    })
                    .ok();
            }
            Err(_) => {
                // 瞬时失败（对端在握手与 accept 之间重置等）睡了再继续；只有
                // stop 驱动的退出才结束循环。Python socketserver 同款容忍。
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, source_ip: &str, shared: &Arc<ServerShared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let (method, path, headers, body, spool) = match read_request(&mut stream, &shared.temp_dir) {
        Ok(parts) => parts,
        Err((status, message)) => {
            finish(&mut stream, status, &error_body("bad_request", &message));
            return;
        }
    };

    let now_secs = crate::lansync::crypto::now_secs();

    if method == "GET" && path == "/" {
        let magic = b"anki LAN sync ANKI-LAN/2 (legacy ANKIPLUS-LAN/1)";
        let head = format!(
            "HTTP/1.1 200 anki-lan\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            magic.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(magic);
        return;
    }

    if method == "GET" && path == "/info" {
        let (info, pair_ticket) = shared.sink.info_document();
        if headers.get("x-anki-sync").map(String::as_str) == Some("ANKI-LAN/2") {
            let mut v2 = info;
            v2.insert("autopair".into(), json!(!pair_ticket.is_empty()));
            if !pair_ticket.is_empty() {
                v2.insert("pair_ticket".into(), json!(pair_ticket));
            }
            finish(&mut stream, 200, &Value::Object(v2));
        } else {
            // 老客户端拿到 v1 形状
            finish(
                &mut stream,
                200,
                &json!({
                    "id": info.get("device_id").cloned().unwrap_or(Value::Null),
                    "name": info.get("name").cloned().unwrap_or(Value::Null),
                    "port": info.get("port").cloned().unwrap_or(Value::Null),
                    "platform": info.get("kind").cloned().unwrap_or(Value::Null),
                    "appVersion": Value::String(String::new()),
                    "protocol": 1,
                    "sentAt": now_secs,
                }),
            );
        }
        return;
    }

    if method == "POST" && path == "/pair/begin" {
        if !is_loopback_address(source_ip) {
            finish(&mut stream, status_for_error_code("loopback_only"), &error_body("loopback_only", "pair begin refused"));
        } else {
            match shared.sink.pair_begin_document() {
                Ok(reply) => finish(&mut stream, 200, &Value::Object(reply)),
                Err(code) => finish(&mut stream, status_for_error_code(&code), &error_body(&code, "pair begin refused")),
            }
        }
        return;
    }

    if method == "POST" && path == "/pair/commit" {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(payload)) => match shared.sink.pair_commit_document(&payload, source_ip) {
                Ok(reply) => finish(&mut stream, 200, &Value::Object(reply)),
                Err(code) => finish(&mut stream, status_for_error_code(&code), &error_body(&code, "pair commit refused")),
            },
            _ => finish(&mut stream, status_for_error_code("bad_payload"), &error_body("bad_payload", "pair commit refused")),
        }
        return;
    }

    if method == "GET" && path == "/state" {
        if !is_loopback_address(source_ip) {
            finish(&mut stream, 403, &error_body("loopback_only", "state is local only"));
        } else {
            finish(&mut stream, 200, &Value::Object(shared.sink.state_document()));
        }
        return;
    }

    if path == "/devices/sync" || path == "/round/notify" || path == "/apkg/export" || path == "/apkg/import" {
        handle_envelope_route(&mut stream, &path, &headers, &body, spool.as_ref(), shared, now_secs);
        return;
    }

    finish(&mut stream, 404, &error_body("not_found", "unknown route"));
}

fn handle_envelope_route(
    stream: &mut TcpStream,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    spool: Option<&SpooledBody>,
    shared: &Arc<ServerShared>,
    now_secs: i64,
) {
    let route = path.trim_start_matches('/');
    let kid = headers.get("x-anki-kid").cloned().unwrap_or_default();
    let secret = if kid.is_empty() { Vec::new() } else { shared.sink.secret_for_kid(&kid) };
    let mut error_code = String::new();
    let mut envelope = Envelope {
        kid: String::new(),
        ts: 0,
        nonce: Vec::new(),
        ciphertext: Vec::new(),
    };
    if secret.is_empty() {
        error_code = "not_paired".into();
    } else {
        let parsed = if path == "/apkg/import" {
            // urlsafe base64 的信封 JSON 放在 X-Anki-Envelope 头里
            let decoded = headers
                .get("x-anki-envelope")
                .and_then(|value| B64_URL.decode(value.as_bytes()).ok())
                .unwrap_or_default();
            match serde_json::from_slice::<Value>(&decoded) {
                Ok(Value::Object(object)) => envelope_from_json(&object),
                _ => Err("bad_envelope".into()),
            }
        } else {
            match serde_json::from_slice::<Value>(body) {
                Ok(Value::Object(object)) => envelope_from_json(&object),
                _ => Err("bad_envelope".into()),
            }
        };
        match parsed {
            Ok(parsed) => envelope = parsed,
            Err(code) => error_code = code,
        }
    }
    if error_code.is_empty() && envelope.kid != kid {
        error_code = "kid_mismatch".into();
    }
    let mut plain: Vec<u8> = Vec::new();
    if error_code.is_empty() {
        let mut cache = shared.nonces.lock().expect("nonce cache");
        match open_envelope(&envelope, &secret, route, &kid, now_secs, Some(&mut *cache)) {
            Ok(opened) => plain = opened,
            Err(code) => error_code = code,
        }
    }
    if !error_code.is_empty() {
        finish(stream, status_for_error_code(&error_code), &error_body(&error_code, "auth failed"));
        return;
    }

    match path {
        "/devices/sync" => {
            let request = serde_json::from_slice::<Value>(&plain)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            match shared.sink.devices_sync_document(&request) {
                Ok(reply) => {
                    let reply_bytes = match seal(
                        &serde_json::to_vec(&Value::Object(reply)).expect("reply serializes"),
                        &secret,
                        route,
                        &kid,
                        now_secs,
                        None,
                    ) {
                        Ok(sealed) => envelope_json(&sealed).into_bytes(),
                        Err(code) => {
                            finish(stream, status_for_error_code(&code), &error_body(&code, "devices sync failed"));
                            return;
                        }
                    };
                    write_envelope_body(stream, &reply_bytes);
                }
                Err(code) => finish(stream, status_for_error_code(&code), &error_body(&code, "devices sync failed")),
            }
        }
        "/round/notify" => {
            let peer_id = headers.get("x-anki-peer-id").cloned().unwrap_or_default();
            let peer_name = percent_decode(headers.get("x-anki-peer").map(String::as_str).unwrap_or_default());
            match shared.sink.round_notify_document(&peer_id, &peer_name) {
                Ok(_) => {
                    let reply_bytes = match seal(b"{\"queued\":true}", &secret, route, &kid, now_secs, None) {
                        Ok(sealed) => envelope_json(&sealed).into_bytes(),
                        Err(code) => {
                            finish(stream, status_for_error_code(&code), &error_body(&code, "notify refused"));
                            return;
                        }
                    };
                    write_envelope_body(stream, &reply_bytes);
                }
                Err(code) => finish(stream, status_for_error_code(&code), &error_body(&code, "notify refused")),
            }
        }
        "/apkg/export" => {
            let peer_name = percent_decode(headers.get("x-anki-peer").map(String::as_str).unwrap_or_default());
            let out_path = shared.temp_dir.join(format!("apkg-out-{}.colpkg", now_millis()));
            match shared.sink.export_collection_to(&peer_name, &out_path) {
                Ok(size) => {
                    match std::fs::File::open(&out_path) {
                        Ok(package) => {
                            // 原始字节带长度：客户端用回显的 nonce（SPEC §4.3）把它们
                            // 绑到已验证的请求上。
                            let head = format!(
                                "HTTP/1.1 200 anki-lan\r\nContent-Type: application/octet-stream\r\nX-Anki-Xfer: {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                                B64.encode(&envelope.nonce),
                                size
                            );
                            let _ = stream.write_all(head.as_bytes());
                            const CHUNK: usize = 512 * 1024;
                            let mut buffer = vec![0u8; CHUNK];
                            let mut reader = BufReader::new(package);
                            loop {
                                match reader.read(&mut buffer) {
                                    Ok(0) | Err(_) => break,
                                    Ok(got) => {
                                        if stream.write_all(&buffer[..got]).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => finish(stream, 500, &error_body("internal_error", "temp file")),
                    }
                    let _ = std::fs::remove_file(&out_path);
                }
                Err(code) => {
                    let _ = std::fs::remove_file(&out_path);
                    finish(stream, status_for_error_code(&code), &error_body(&code, "export failed"));
                }
            }
        }
        "/apkg/import" => {
            let peer_name = percent_decode(headers.get("x-anki-peer").map(String::as_str).unwrap_or_default());
            let meta = serde_json::from_slice::<Value>(&plain)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            let their_profile = meta.get("profile").and_then(Value::as_str).unwrap_or_default().to_string();
            let ours = shared.sink.profile_name();
            if !their_profile.is_empty() && !ours.is_empty() && their_profile != ours {
                finish(stream, status_for_error_code("profile_mismatch"), &error_body("profile_mismatch", "import refused"));
                return;
            }
            let Some(spool) = spool else {
                finish(stream, 500, &error_body("internal_error", "missing spool"));
                return;
            };
            let body_len = spool.declared_len;
            match shared.sink.import_spooled(&peer_name, &meta, &spool.path, body_len) {
                Ok(()) => {
                    let reply_bytes = match seal(
                        &serde_json::to_vec(&json!({ "imported": body_len })).expect("import reply"),
                        &secret,
                        route,
                        &kid,
                        now_secs,
                        None,
                    ) {
                        Ok(sealed) => envelope_json(&sealed).into_bytes(),
                        Err(code) => {
                            finish(stream, status_for_error_code(&code), &error_body(&code, "import failed"));
                            return;
                        }
                    };
                    write_envelope_body(stream, &reply_bytes);
                }
                Err(code) => finish(stream, status_for_error_code(&code), &error_body(&code, "import failed")),
            }
            let _ = std::fs::remove_file(&spool.path);
        }
        _ => unreachable!("guarded by caller"),
    }
}

fn write_envelope_body(stream: &mut TcpStream, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 anki-lan\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn finish(stream: &mut TcpStream, status: u16, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {} anki-lan\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        status,
        bytes.len()
    );
    let _ = stream.write_all(&head.into_bytes());
    let _ = stream.write_all(&bytes);
}

struct SpooledBody {
    path: PathBuf,
    declared_len: i64,
}

type RequestParts = (
    String,                     // method
    String,                     // path
    HashMap<String, String>,    // 小写键头
    Vec<u8>,                    // body（spool 路线里是声明的长度字符串）
    Option<SpooledBody>,
);

/// 读请求：头 15s 期限；控制体 ≤64KiB 进内存；/apkg/import **恒 spool**（body
/// 就是包本身，导入按文件路径跑——小包绝不能走内存路径，否则 importApkg 收到
/// 空路径；实测踩过）。早到的 body 字节要计入 declaredBody，否则读者会等双倍。
fn read_request(stream: &mut TcpStream, temp_dir: &PathBuf) -> Result<RequestParts, (u16, String)> {
    let mut raw: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_deadline = Instant::now() + Duration::from_secs(15);
    let header_len = loop {
        if Instant::now() > header_deadline {
            return Err((400, "no header".into()));
        }
        if let Some(position) = find_header_end(&raw) {
            break position + 4;
        }
        match stream.read(&mut buffer) {
            Ok(0) => return Err((400, "no header".into())),
            Ok(n) => raw.extend_from_slice(&buffer[..n]),
            Err(_) => return Err((400, "no header".into())),
        }
    };

    let head_text = String::from_utf8_lossy(&raw[..header_len]);
    let mut lines = head_text.split('\n');
    let request_line = lines.next().unwrap_or("").trim().to_string();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        let trimmed = line.trim();
        if let Some(colon) = trimmed.find(':') {
            headers.insert(
                trimmed[..colon].trim().to_ascii_lowercase(),
                trimmed[colon + 1..].trim().to_string(),
            );
        }
    }
    let declared_body: i64 = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(-1);

    // ---- body：控制体进内存，其余 spool 到磁盘 ----
    let import_route = path == "/apkg/import";
    if declared_body > MAX_IMPORT_BYTES {
        return Err((507, "package too large".into()));
    }

    if import_route || declared_body > MAX_CONTROL_BODY as i64 {
        if declared_body < 0 {
            // spool 路线必须有明确的长度（Content-Length 一直是本协议的硬要求）
            return Err((411, "length required".into()));
        }
        let spool_path = temp_dir.join(format!("apkg-in-{}.apkg", now_millis()));
        let mut spool_file = std::fs::File::create(&spool_path).map_err(|error| (500, format!("spool: {error}")))?;
        let early = raw[header_len.min(raw.len())..].to_vec();
        let mut received: i64 = early.len() as i64;
        let _ = spool_file.write_all(&early);
        raw.clear();
        let body_deadline = Instant::now() + Duration::from_secs(600);
        while received < declared_body && Instant::now() < body_deadline {
            let want = ((declared_body - received) as usize).min(buffer.len());
            match stream.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    if spool_file.write_all(&buffer[..n]).is_err() {
                        let _ = std::fs::remove_file(&spool_path);
                        return Err((500, "spool write".into()));
                    }
                    received += n as i64;
                }
                Err(_) => break,
            }
        }
        drop(spool_file);
        if received < declared_body {
            let _ = std::fs::remove_file(&spool_path);
            return Err((400, "body truncated".into()));
        }
        // 声明的长度走 body 槽
        return Ok((
            method,
            path,
            headers,
            declared_body.to_string().into_bytes(),
            Some(SpooledBody {
                path: spool_path,
                declared_len: declared_body,
            }),
        ));
    }

    let mut body: Vec<u8> = Vec::new();
    if declared_body > 0 {
        body = raw[header_len.min(raw.len())..].to_vec();
        let deadline = Instant::now() + Duration::from_secs(15);
        while body.len() < declared_body as usize && Instant::now() < deadline {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buffer[..n]),
                Err(_) => break,
            }
        }
        if body.len() < declared_body as usize {
            return Err((400, "body truncated".into()));
        }
    }
    raw.clear();
    Ok((method, path, headers, body, None))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(value) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
