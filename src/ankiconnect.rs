//! Local AnkiConnect-compatible HTTP API — the same 24-action subset as
//! anki-qt's `ankiconnect.cpp` (B15), bound to 127.0.0.1 only. Requests are
//! handled strictly one at a time, mirroring the C++ GUI-loop semantics.
//!
//! One deliberate deviation: `sync` refuses only when no AnkiWeb login has
//! happened in this session; with session credentials it kicks off a
//! collection sync in the background (anki-qt refuses unconditionally).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::backend::Backend;

pub const PROTOCOL_VERSION: u64 = 6;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;

const WELCOME_PAGE: &str = "<html><head><title>anki-gpui AnkiConnect</title></head><body>\
<h1>AnkiConnect</h1>\
<p>anki-gpui local API — POST JSON to this endpoint, e.g.:</p>\
<pre>{\"action\": \"version\", \"version\": 6}</pre>\
<p>Supported actions: version, requestPermission, deckNames, deckNamesAndIds, \
modelNames, modelNamesAndIds, modelFieldNames, modelFields, findCards, findNotes, \
cardsInfo, notesInfo, addNote, addNotes, addTags, removeTags, getTags, suspend, \
unsuspend, bury, getEaseOfCards, cardsToNotes, storeMediaFile, sync.</p>\
</body></html>";

type SyncAuth = anki_proto::sync::SyncAuth;

pub struct AnkiConnectServer {
    sync_auth: Arc<Mutex<Option<SyncAuth>>>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    port: AtomicU16,
}

impl AnkiConnectServer {
    /// Bind 127.0.0.1:`port` (pass 0 to let the OS pick one, e.g. in tests)
    /// and serve until [`stop`](Self::stop). The accept loop runs on a plain
    /// std thread; connections are handled serially like anki-qt does.
    pub fn start(
        backend: Arc<Backend>,
        port: u16,
        sync_auth: Arc<Mutex<Option<SyncAuth>>>,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|error| format!("AnkiConnect 端口 {port} 监听失败：{error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("AnkiConnect 监听套接字设置失败：{error}"))?;
        let actual_port = listener
            .local_addr()
            .map_err(|error| format!("AnkiConnect 无法读取监听端口：{error}"))?
            .port();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_backend = backend;
        let worker_sync_auth = sync_auth.clone();
        let worker = thread::Builder::new()
            .name("ankiconnect".into())
            .spawn(move || accept_loop(listener, worker_stop, worker_backend, worker_sync_auth))
            .map_err(|error| format!("AnkiConnect 线程启动失败：{error}"))?;
        Ok(Arc::new(Self {
            sync_auth,
            stop,
            worker: Mutex::new(Some(worker)),
            port: AtomicU16::new(actual_port),
        }))
    }

    /// Flip the accept loop's stop flag and join the thread. The join waits at
    /// most one read timeout per half-open connection.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(worker) = guard.take() {
                let _ = worker.join();
            }
        }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    /// Share a logged-in AnkiWeb session with the `sync` action.
    pub fn set_sync_auth(&self, auth: Option<SyncAuth>) {
        if let Ok(mut guard) = self.sync_auth.lock() {
            *guard = auth;
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    backend: Arc<Backend>,
    sync_auth: Arc<Mutex<Option<SyncAuth>>>,
) {
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match listener.accept() {
            Ok((stream, addr)) => handle_connection(stream, addr, &backend, &sync_auth),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => thread::sleep(Duration::from_millis(40)),
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    _addr: SocketAddr,
    backend: &Arc<Backend>,
    sync_auth: &Mutex<Option<SyncAuth>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let Some((method, body)) = read_request(&mut stream) else {
        return;
    };
    let (status, content_type, payload, cors) = match method.as_str() {
        "OPTIONS" => (204u16, "text/plain", Vec::new(), true),
        // CORS preflight and browser probes land here; Yomichan & co. need the
        // same welcome page anki-qt serves.
        "POST" => {
            let reply = handle_request(&body, backend, sync_auth);
            let mut bytes = Vec::new();
            serde_json::to_writer(&mut bytes, &reply).expect("serializable reply");
            (200, "application/json", bytes, true)
        }
        _ => (200, "text/html; charset=utf-8", WELCOME_PAGE.as_bytes().to_vec(), true),
    };
    let response = http_response(status, content_type, &payload, cors);
    if stream.write_all(&response).is_ok() {
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Read one request (headers + Content-Length body). Returns `(method, body)`
/// or None when the peer timed out, sent garbage, or hit a size cap.
fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(position) = find_header_end(&buf) {
                    break position;
                }
                if buf.len() > MAX_HEADER_BYTES {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or("");
    let method = request_line.split(' ').next().unwrap_or("").to_ascii_uppercase();
    let mut content_length = 0usize;
    for line in lines {
        let trimmed = line.trim();
        if let Some(value) = trimmed
            .get(..15)
            .and_then(|prefix| (prefix.eq_ignore_ascii_case("content-length:")).then(|| &trimmed[15..]))
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    if content_length > MAX_BODY_BYTES {
        return None;
    }
    let body_start = header_end + 4;
    let body_end = body_start + content_length;
    while buf.len() < body_end {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let end = body_end.min(buf.len());
    Some((method, buf[body_start..end].to_vec()))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn http_response(status: u16, content_type: &str, body: &[u8], cors: bool) -> Vec<u8> {
    let mut response = format!("HTTP/1.1 {} OK\r\n", status).into_bytes();
    response.extend_from_slice(format!("Content-Type: {}\r\n", content_type).as_bytes());
    if cors {
        response.extend_from_slice(b"Access-Control-Allow-Origin: *\r\n");
        response.extend_from_slice(b"Access-Control-Allow-Headers: *\r\n");
        response.extend_from_slice(b"Access-Control-Allow-Methods: POST, OPTIONS\r\n");
    }
    response.extend_from_slice(b"Connection: close\r\n");
    response.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    response.extend_from_slice(body);
    response
}

/// Parse the AnkiConnect envelope and dispatch. Errors surface as the
/// `error` field with `result` forced to null (same as upstream and anki-qt).
fn handle_request(
    body: &[u8],
    backend: &Arc<Backend>,
    sync_auth: &Mutex<Option<SyncAuth>>,
) -> Value {
    let parsed: Result<Value, _> = serde_json::from_slice(body);
    let Ok(document) = parsed else {
        return error_reply("invalid request: body is not a JSON object");
    };
    if !document.is_object() {
        return error_reply("invalid request: body is not a JSON object");
    }
    let action = document
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let version = document.get("version").and_then(Value::as_u64).unwrap_or(PROTOCOL_VERSION);
    let empty = Map::new();
    let params = document.get("params").and_then(Value::as_object).unwrap_or(&empty);

    let result = if version > PROTOCOL_VERSION {
        Err(format!("unsupported version: {version}"))
    } else if version < PROTOCOL_VERSION {
        Err(format!("unsupported version: {version} (use 6)"))
    } else {
        dispatch(backend, sync_auth, &action, params)
    };
    match result {
        Ok(result) => json!({ "result": result, "error": Value::Null }),
        Err(error) => json!({ "result": Value::Null, "error": error }),
    }
}

fn error_reply(error: &str) -> Value {
    json!({ "result": Value::Null, "error": error })
}

fn id_list_from_json(value: &Value) -> Vec<i64> {
    match value {
        Value::Array(entries) => entries.iter().filter_map(Value::as_i64).collect(),
        Value::Number(number) => number.as_i64().map(|id| vec![id]).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn string_list_from_json(value: &Value) -> Vec<String> {
    match value {
        Value::Array(entries) => entries
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn id_name(id: i64, name: &str) -> Value {
    json!({ "id": id, "name": name })
}

fn dispatch(
    backend: &Arc<Backend>,
    sync_auth: &Mutex<Option<SyncAuth>>,
    action: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let param = |key: &str| params.get(key).cloned().unwrap_or(Value::Null);
    match action {
        // ---- trivial ----
        "version" => Ok(json!(PROTOCOL_VERSION)),
        "requestPermission" => Ok(json!({
            "permission": "granted",
            "requireApiKey": false,
            "version": PROTOCOL_VERSION,
        })),
        "sync" => {
            let auth = sync_auth.lock().map(|guard| guard.clone()).unwrap_or(None);
            match auth {
                Some(auth) => {
                    let backend = backend.clone();
                    thread::spawn(move || {
                        if let Err(error) = backend.sync_collection(&auth) {
                            eprintln!("ankiconnect sync failed: {error}");
                        }
                    });
                    Ok(Value::Null)
                }
                None => Err("sync 需要先在应用内完成一次 AnkiWeb 登录".into()),
            }
        }

        // ---- decks / models ----
        "deckNames" | "deckNamesAndIds" | "modelNames" | "modelNamesAndIds" => {
            let with_ids = action.ends_with("AndIds");
            let entries = if action.starts_with("deck") {
                backend.deck_names_with_default()?
            } else {
                backend.notetype_names()?
            };
            let items: Vec<Value> = entries
                .into_iter()
                .map(|(id, name)| if with_ids { id_name(id, &name) } else { json!(name) })
                .collect();
            Ok(Value::Array(items))
        }
        "modelFieldNames" | "modelFields" => {
            // anki-qt returns the field-name list for both spellings; upstream
            // returns an ordinal map for modelFields.
            let model = param("modelName").as_str().unwrap_or_default().to_string();
            let model_id = backend
                .notetype_names()?
                .into_iter()
                .find(|(_, name)| name.as_str() == model)
                .map(|(id, _)| id)
                .ok_or_else(|| format!("model was not found: {model}"))?;
            let fields = backend.notetype_field_names(model_id)?;
            Ok(json!(fields))
        }

        // ---- search ----
        "findCards" => Ok(json!(backend.search_card_ids(param("query").as_str().unwrap_or_default())?)),
        "findNotes" => Ok(json!(backend.search_note_ids(param("query").as_str().unwrap_or_default())?)),

        // ---- card / note payloads ----
        "cardsInfo" | "getEaseOfCards" | "cardsToNotes" => {
            let card_ids = id_list_from_json(&param("cards"));
            if card_ids.is_empty() {
                return Err("cards param must be a non-empty id list".into());
            }
            if action == "getEaseOfCards" {
                let mut ease = Map::new();
                for id in card_ids {
                    let card = fetch_card(backend, id)?;
                    ease.insert(id.to_string(), json!(card.ease_factor));
                }
                return Ok(Value::Object(ease));
            }
            if action == "cardsToNotes" {
                let mut notes = Vec::with_capacity(card_ids.len());
                for id in card_ids {
                    notes.push(json!(fetch_card(backend, id)?.note_id));
                }
                return Ok(Value::Array(notes));
            }
            let deck_names: std::collections::HashMap<i64, String> =
                backend.deck_names_with_default()?.into_iter().collect();
            let model_names: std::collections::HashMap<i64, String> =
                backend.notetype_names()?.into_iter().collect();
            let mut cards = Vec::with_capacity(card_ids.len());
            for id in card_ids {
                let card = fetch_card(backend, id)?;
                let note = backend.get_note(card.note_id)?;
                let field_names = backend.notetype_field_names(note.notetype_id)?;
                let mut fields = Map::new();
                for (index, name) in field_names.iter().enumerate() {
                    if let Some(value) = note.fields.get(index) {
                        fields.insert(name.clone(), json!(value));
                    }
                }
                cards.push(json!({
                    "id": card.id,
                    "noteId": card.note_id,
                    "deck": deck_names.get(&card.deck_id).cloned().unwrap_or_default(),
                    "modelName": model_names.get(&note.notetype_id).cloned().unwrap_or_default(),
                    "ord": card.template_idx,
                    "type": card.ctype,
                    "queue": card.queue,
                    "due": card.due,
                    "interval": card.interval,
                    "factor": card.ease_factor,
                    "reps": card.reps,
                    "lapses": card.lapses,
                    "flags": card.flags,
                    "fields": Value::Object(fields),
                }));
            }
            Ok(Value::Array(cards))
        }
        "notesInfo" => {
            let note_ids = id_list_from_json(&param("notes"));
            if note_ids.is_empty() {
                return Err("notes param must be a non-empty id list".into());
            }
            let mut notes = Vec::with_capacity(note_ids.len());
            for id in note_ids {
                let note = backend.get_note(id)?;
                let field_names = backend.notetype_field_names(note.notetype_id)?;
                let fields: Vec<Value> = field_names
                    .iter()
                    .enumerate()
                    .map(|(order, name)| {
                        json!({
                            "name": name,
                            "order": order,
                            "value": note.fields.get(order).cloned().unwrap_or_default(),
                        })
                    })
                    .collect();
                notes.push(json!({
                    "noteId": note.id,
                    "guid": note.guid,
                    "tags": note.tags,
                    "fields": fields,
                }));
            }
            Ok(Value::Array(notes))
        }

        // ---- adding ----
        "addNote" | "addNotes" => {
            let build_one = |note: &Value| -> Result<i64, String> {
                let deck_name = note.get("deckName").and_then(Value::as_str).unwrap_or_default();
                let model_name = note.get("modelName").and_then(Value::as_str).unwrap_or_default();
                let fields_json = note.get("fields").and_then(Value::as_object);

                let deck_id = backend
                    .deck_names_with_default()?
                    .into_iter()
                    .find(|(_, name)| name == deck_name)
                    .map(|(id, _)| id)
                    // upstream creates missing decks
                    .unwrap_or_else(|| backend.add_deck(deck_name).unwrap_or(-1));
                if deck_id < 0 {
                    return Err(format!("deck was not found: {deck_name}"));
                }
                let model_id = backend
                    .notetype_names()?
                    .into_iter()
                    .find(|(_, name)| name.as_str() == model_name)
                    .map(|(id, _)| id)
                    .ok_or_else(|| format!("model was not found: {model_name}"))?;
                let field_names = backend.notetype_field_names(model_id)?;
                let mut values = Vec::with_capacity(field_names.len());
                for name in &field_names {
                    let value = fields_json
                        .and_then(|fields| fields.get(name))
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("field was not found in note: {name}"))?;
                    values.push(value.to_string());
                }
                let requested_tags: Vec<String> = note
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|tags| {
                        tags.iter().filter_map(Value::as_str).filter(|tag| !tag.is_empty()).map(str::to_string).collect()
                    })
                    .unwrap_or_default();
                let mut draft = backend.new_note(model_id)?;
                draft.fields = values;
                let note_id = backend.add_note(draft, deck_id)?;
                if note_id <= 0 {
                    return Err("note could not be added".into());
                }
                // the add_note wire path carries no tags — apply them via the
                // tags service like upstream does after the note exists
                if !requested_tags.is_empty() {
                    backend.update_note_tags(vec![note_id], &requested_tags.join(" "), true)?;
                }
                Ok(note_id)
            };

            if action == "addNote" {
                let note_id = build_one(&param("note"))?;
                return Ok(json!(note_id));
            }
            let mut results = Vec::new();
            if let Some(notes) = param("notes").as_array() {
                for note in notes {
                    // per-note failures degrade to null so one bad note does
                    // not kill the batch
                    results.push(match build_one(note) {
                        Ok(note_id) if note_id > 0 => json!(note_id),
                        _ => Value::Null,
                    });
                }
            }
            Ok(Value::Array(results))
        }

        // ---- tags ----
        "getTags" => Ok(json!(backend.all_tags()?)),
        "addTags" | "removeTags" => {
            let note_ids = id_list_from_json(&param("notes"));
            if note_ids.is_empty() {
                return Err("notes param must be a non-empty id list".into());
            }
            // upstream takes a space-separated string here; accept an array too
            let mut tags = param("tags").as_str().unwrap_or_default().to_string();
            if tags.is_empty() {
                tags = string_list_from_json(&param("tags")).join(" ");
            }
            backend.update_note_tags(note_ids, &tags, action == "addTags")?;
            Ok(json!(true))
        }

        // ---- card scheduling ----
        "suspend" | "unsuspend" | "bury" => {
            let card_ids = id_list_from_json(&param("cards"));
            if card_ids.is_empty() {
                return Err("cards param must be a non-empty id list".into());
            }
            match action {
                "suspend" => backend.set_cards_suspended(card_ids.clone(), true)?,
                "unsuspend" => backend.restore_buried_cards(card_ids.clone())?,
                // upstream bury records SchedBuried (-2), not the reviewer's
                // UserBuried (-3)
                _ => backend.bury_cards_scheduled(card_ids)?,
            }
            Ok(json!(true))
        }

        // ---- media ----
        "storeMediaFile" => {
            use base64::Engine as _;
            let filename = param("filename").as_str().unwrap_or_default().to_string();
            let raw = param("data");
            let data = base64::engine::general_purpose::STANDARD
                .decode(raw.as_str().unwrap_or_default())
                .map_err(|error| format!("storeMediaFile data is not valid base64: {error}"))?;
            if filename.is_empty() || data.is_empty() {
                return Err("storeMediaFile needs a filename and base64 data".into());
            }
            Ok(json!(backend.add_media_file(&filename, data)?))
        }

        _ => Err(format!("unsupported action: {action}")),
    }
}

fn fetch_card(backend: &Backend, card_id: i64) -> Result<anki_proto::cards::Card, String> {
    backend.get_card(card_id)
}
