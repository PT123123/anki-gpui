//! LAN sync worker 线程用的阻塞 HTTP 客户端。移植自 anki-qt
//! `src/lansync_client.{h,cpp}`：一次请求一条 TCP 连接、恒 `Connection: close`
//! （SPEC-v2 §5.1 让它成为安全选择，也保证解析器无状态）。套接字在每次调用内
//! 创建，可以在任意线程使用。Magic/peer/envelope 头是调用方的事（按路由不同）；
//! 这一层只搬字节并回报状态行。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};

pub const MAGIC_V2: &str = "ANKI-LAN/2";
const CONNECT_TIMEOUT_MS: u64 = 5000;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// 当前 Unix 毫秒（去抖 / 轮次节流 / 临时文件名都用它）。
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Default)]
pub struct LanHttpResult {
    pub status: u16,
    pub body: Vec<u8>,
    /// 小写键
    pub headers: HashMap<String, String>,
    /// 传输失败（连接/超时），绝不是 HTTP 错误状态
    pub error: String,
}

impl LanHttpResult {
    pub fn ok(&self) -> bool {
        self.status == 200 && self.error.is_empty()
    }
}

#[derive(Debug, Default)]
pub struct LanHttpClient {
    /// X-Anki-Peer（本层做 URL 编码）
    pub peer_name: String,
    /// X-Anki-Peer-Id
    pub peer_id: String,
    /// X-Anki-Sync，默认 ANKI-LAN/2
    pub magic: String,
}

impl LanHttpClient {
    pub fn new() -> Self {
        Self {
            magic: MAGIC_V2.to_string(),
            ..Default::default()
        }
    }

    fn connect(host: &str, port: u16, error: &mut String) -> Option<TcpStream> {
        let target = match (host, port).to_socket_addrs() {
            Ok(mut addrs) => addrs.find(|addr| addr.is_ipv4()),
            Err(_) => None,
        };
        let Some(target) = target else {
            *error = format!("bad host {host}");
            return None;
        };
        match TcpStream::connect_timeout(&SocketAddr::V4(
            match target {
                SocketAddr::V4(v4) => v4,
                SocketAddr::V6(_) => unreachable!("filtered to ipv4 above"),
            },
        ), Duration::from_millis(CONNECT_TIMEOUT_MS)) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                Some(stream)
            }
            Err(io_error) => {
                *error = format!("connect {host}:{port} failed ({io_error})");
                None
            }
        }
    }

    fn write_request_head(
        stream: &mut TcpStream,
        method: &str,
        host: &str,
        port: u16,
        path: &str,
        client: &LanHttpClient,
        extra_headers: &HashMap<String, String>,
        content_length: u64,
    ) -> Result<(), String> {
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n");
        if !client.magic.is_empty() {
            head += &format!("X-Anki-Sync: {}\r\n", client.magic);
        }
        if !client.peer_name.is_empty() {
            head += &format!("X-Anki-Peer: {}\r\n", percent_encode(&client.peer_name));
        }
        if !client.peer_id.is_empty() {
            head += &format!("X-Anki-Peer-Id: {}\r\n", client.peer_id);
        }
        for (key, value) in extra_headers {
            head += &format!("{key}: {value}\r\n");
        }
        head += &format!("Content-Length: {content_length}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(head.as_bytes())
            .map_err(|error| format!("send head failed: {error}"))
    }

    /// 一次请求：连接 → 头 → body → 读响应。
    pub fn request(
        &self,
        method: &str,
        host: &str,
        port: u16,
        path: &str,
        extra_headers: &HashMap<String, String>,
        body: &[u8],
        timeout_ms: u64,
    ) -> LanHttpResult {
        let mut result = LanHttpResult::default();
        let Some(mut stream) = Self::connect(host, port, &mut result.error) else {
            return result;
        };
        if let Err(error) = Self::write_request_head(&mut stream, method, host, port, path, self, extra_headers, body.len() as u64) {
            result.error = error;
            return result;
        }
        if !body.is_empty() && stream.write_all(body).is_err() {
            result.error = "send body failed".into();
            return result;
        }
        read_response(&mut stream, timeout_ms, &mut result);
        result
    }

    /// POST 文件字节，body 从磁盘流式读——1 GiB 的导入绝不整体进内存。
    pub fn post_file(
        &self,
        host: &str,
        port: u16,
        path: &str,
        extra_headers: &HashMap<String, String>,
        file_path: &Path,
        timeout_ms: u64,
    ) -> LanHttpResult {
        let mut result = LanHttpResult::default();
        let Ok(file_size) = std::fs::metadata(file_path) else {
            result.error = format!("cannot stat {}", file_path.display());
            return result;
        };
        let file_size = file_size.len();
        let mut file = match std::fs::File::open(file_path) {
            Ok(file) => file,
            Err(error) => {
                result.error = format!("cannot open {}: {error}", file_path.display());
                return result;
            }
        };

        let Some(mut stream) = Self::connect(host, port, &mut result.error) else {
            return result;
        };
        if let Err(error) = Self::write_request_head(&mut stream, "POST", host, port, path, self, extra_headers, file_size) {
            result.error = error;
            return result;
        }

        const CHUNK: usize = 512 * 1024;
        let mut buffer = vec![0u8; CHUNK];
        let mut sent: u64 = 0;
        while sent < file_size {
            let want = ((file_size - sent) as usize).min(CHUNK);
            match file.read(&mut buffer[..want]) {
                Ok(0) => {
                    result.error = format!("read {} failed at {}", file_path.display(), sent);
                    return result;
                }
                Ok(got) => {
                    if let Err(error) = stream.write_all(&buffer[..got]) {
                        result.error = format!("upload stalled at {sent}: {error}");
                        return result;
                    }
                    sent += got as u64;
                }
                Err(error) => {
                    result.error = format!("read {} failed: {error}", file_path.display());
                    return result;
                }
            }
        }
        read_response(&mut stream, timeout_ms, &mut result);
        result
    }

    /// POST `body`（/apkg/export 的封好的信封），把响应体边到边写进 `out_path`；
    /// 头照常返回（供 X-Anki-Xfer 校验）。拉取腿最多 1 GiB → 直接落盘。
    pub fn download_to_file(
        &self,
        host: &str,
        port: u16,
        path: &str,
        extra_headers: &HashMap<String, String>,
        body: &[u8],
        out_path: &Path,
        timeout_ms: u64,
    ) -> LanHttpResult {
        let mut result = LanHttpResult::default();
        let mut out = match std::fs::File::create(out_path) {
            Ok(file) => file,
            Err(error) => {
                result.error = format!("cannot write {}: {error}", out_path.display());
                return result;
            }
        };
        let Some(mut stream) = Self::connect(host, port, &mut result.error) else {
            return result;
        };
        if let Err(error) = Self::write_request_head(&mut stream, "POST", host, port, path, self, extra_headers, body.len() as u64) {
            result.error = error;
            return result;
        }
        if stream.write_all(body).is_err() {
            result.error = "send body failed".into();
            return result;
        }

        let started = Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let mut header_state: Option<(usize, Option<u64>)> = None; // (header bytes, content-length)
        let mut raw: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 65536];
        let mut written: u64 = 0;
        loop {
            if started.elapsed() > deadline {
                break;
            }
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buffer[..n]);
                    if header_state.is_none() {
                        let Some(position) = find_header_end(&raw) else {
                            continue;
                        };
                        parse_status_and_headers(&raw[..position], &mut result);
                        let declared = result
                            .headers
                            .get("content-length")
                            .and_then(|value| value.parse::<u64>().ok());
                        header_state = Some((position + 4, declared));
                    }
                    let (header_len, declared) = header_state.expect("set above");
                    let available = raw.len() - header_len;
                    if available > 0 {
                        if out.write_all(&raw[header_len..]).is_err() {
                            result.error = "cannot write spool".into();
                            return result;
                        }
                        written += available as u64;
                        raw.clear();
                        header_state = Some((0, declared)); // 之后 raw 里只剩纯 body 字节
                    }
                    if header_state
                        .as_ref()
                        .and_then(|(_, declared)| *declared)
                        .is_some_and(|declared| written >= declared)
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if header_state.is_none() {
            result.error = "no HTTP header from peer".into();
            return result;
        }
        // body 槽放写入字节数，与 C++ 的 QByteArray::number(written) 同形
        result.body = written.to_string().into_bytes();
        result
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_status_and_headers(head: &[u8], result: &mut LanHttpResult) {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split('\n');
    result.status = lines
        .next()
        .unwrap_or("")
        .trim()
        .split(' ')
        .nth(1)
        .and_then(|code| code.trim().parse().ok())
        .unwrap_or(0);
    for line in lines {
        let trimmed = line.trim();
        if let Some(colon) = trimmed.find(':') {
            result.headers.insert(
                trimmed[..colon].trim().to_ascii_lowercase(),
                trimmed[colon + 1..].trim().to_string(),
            );
        }
    }
}

fn read_response(stream: &mut TcpStream, timeout_ms: u64, result: &mut LanHttpResult) {
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut raw: Vec<u8> = Vec::new();
    let mut header_len: Option<usize> = None;
    let mut declared: Option<u64> = None;
    let mut buffer = [0u8; 16384];
    loop {
        if started.elapsed() > deadline {
            break;
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buffer[..n]);
                if header_len.is_none() {
                    let Some(position) = find_header_end(&raw) else {
                        continue;
                    };
                    parse_status_and_headers(&raw[..position], result);
                    declared = result
                        .headers
                        .get("content-length")
                        .and_then(|value| value.parse::<u64>().ok());
                    header_len = Some(position + 4);
                }
                if let (Some(header), Some(length)) = (header_len, declared) {
                    if raw.len() - header >= length as usize {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let Some(header) = header_len else {
        result.error = format!("no HTTP header from peer ({} bytes)", raw.len());
        return;
    };
    let body_start = header.min(raw.len());
    result.body = match declared {
        Some(length) => raw[body_start..(body_start + length as usize).min(raw.len())].to_vec(),
        None => raw[body_start..].to_vec(),
    };
}

/// Qt QUrl::toPercentEncoding 的常见口径：非保留字符保留，其余转 %XX。
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
