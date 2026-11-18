//! AnkiConnect gate — mirrors anki-qt's `tst_ankiconnect.cpp` slots against
//! the Rust server: version/permission/unknown, deck+model queries, search+info
//! round trip, addNote (with the tags-after-add pitfall), tags, suspend/bury,
//! media + malformed requests. One backend + one server on an OS-picked port.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anki_gpui::ankiconnect::AnkiConnectServer;
use anki_gpui::backend::Backend;
use serde_json::{json, Value};

fn temp_collection_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "anki-gpui-ankiconnect-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp collection dir");
    dir
}

fn http_get(port: u16, request: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .write_all(request.as_bytes())
        .expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read reply");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    (status, body)
}

/// POST one AnkiConnect action; returns the parsed reply object with
/// transport problems folded into the `error` field like the C++ harness.
fn send_action(port: u16, action: &str, params: Value) -> Value {
    let body = json!({ "action": action, "version": 6, "params": params });
    let request = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.to_string().len(),
        body
    );
    let (status, reply) = http_get(port, &request);
    let mut parsed: Value = serde_json::from_str(&reply).unwrap_or(Value::Null);
    if !parsed.is_object() {
        parsed = json!({ "result": Value::Null, "error": if reply.is_empty() {
            format!("transport: status {status} with unparseable reply")
        } else {
            format!("transport: status {status} with unparseable reply body")
        }});
    }
    parsed
}

fn result_string(reply: &Value) -> Option<String> {
    reply.get("result").and_then(Value::as_str).map(str::to_string)
}

fn expect_ok(reply: &Value, context: &str) -> Value {
    if let Some(error) = reply.get("error").and_then(Value::as_str) {
        panic!("{context} 失败：{error}");
    }
    reply.get("result").cloned().unwrap_or(Value::Null)
}

fn first_model(port: u16) -> (String, Vec<String>) {
    let models = expect_ok(&send_action(port, "modelNames", json!({})), "modelNames")
        .as_array()
        .cloned()
        .expect("modelNames array");
    let model = models
        .first()
        .and_then(Value::as_str)
        .expect("at least one stock notetype")
        .to_string();
    let fields = expect_ok(
        &send_action(port, "modelFieldNames", json!({ "modelName": model })),
        "modelFieldNames",
    )
    .as_array()
    .expect("field array")
    .iter()
    .filter_map(Value::as_str)
    .map(str::to_string)
    .collect();
    (model, fields)
}

#[test]
fn ankiconnect_gate() {
    let dir = temp_collection_dir();
    let backend = Arc::new(Backend::open(&dir, std::path::Path::new("collection.anki2")).expect("open collection"));
    let sync_auth = Arc::new(Mutex::new(None));
    let server = AnkiConnectServer::start(backend, 0, sync_auth).expect("start ankiconnect server");
    let port = server.port();

    slot_version_permission_and_unknown_actions(port);
    slot_deck_and_model_queries(port);
    let note_id = slot_search_and_info_round_trip(port);
    slot_add_note_via_api(port);
    slot_tags_round_trip(port, note_id);
    slot_suspend_bury_round_trip(port);
    slot_media_and_malformed_requests(port, &dir);

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

fn slot_version_permission_and_unknown_actions(port: u16) {
    let reply = send_action(port, "version", json!({}));
    assert_eq!(reply.get("result").and_then(Value::as_u64), Some(6));
    assert!(reply.get("error").and_then(Value::as_str).is_none());

    let reply = send_action(port, "requestPermission", json!({}));
    let permission = expect_ok(&reply, "requestPermission");
    assert_eq!(permission.get("permission").and_then(Value::as_str), Some("granted"));
    assert_eq!(permission.get("requireApiKey").and_then(Value::as_bool), Some(false));
    assert_eq!(permission.get("version").and_then(Value::as_u64), Some(6));

    let reply = send_action(port, "noSuchAction", json!({}));
    assert!(result_string(&reply).is_none());
    assert_eq!(
        reply.get("error").and_then(Value::as_str),
        Some("unsupported action: noSuchAction")
    );

    let (status, body) = http_get(port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(status, 200);
    assert!(body.contains("AnkiConnect"));

    let (status, _) = http_get(port, "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(status, 204);

    let request = format!(
        "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{{broken",
        "{broken".len()
    );
    let (_, body) = http_get(port, &request);
    let parsed: Value = serde_json::from_str(&body).expect("invalid-json reply is JSON");
    assert!(parsed
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .starts_with("invalid request"));

    let legacy = json!({ "action": "version", "version": 5, "params": {} });
    let request = format!(
        "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{}",
        legacy.to_string().len(),
        legacy
    );
    let (_, body) = http_get(port, &request);
    let parsed: Value = serde_json::from_str(&body).expect("legacy reply is JSON");
    assert_eq!(
        parsed.get("error").and_then(Value::as_str),
        Some("unsupported version: 5 (use 6)")
    );
}

fn slot_deck_and_model_queries(port: u16) {
    let decks = expect_ok(&send_action(port, "deckNames", json!({})), "deckNames");
    let decks = decks.as_array().expect("deck array");
    assert!(!decks.is_empty(), "fresh collection has a default deck");

    let pairs = expect_ok(&send_action(port, "deckNamesAndIds", json!({})), "deckNamesAndIds");
    let first = pairs.as_array().expect("deck pair array").first().cloned().expect("pair");
    assert!(first.get("id").and_then(Value::as_i64).unwrap_or_default() > 0);
    assert!(!first.get("name").and_then(Value::as_str).unwrap_or_default().is_empty());

    let models = expect_ok(&send_action(port, "modelNames", json!({})), "modelNames");
    assert!(!models.as_array().expect("model array").is_empty());

    let (model, _) = first_model(port);
    let fields = expect_ok(
        &send_action(port, "modelFieldNames", json!({ "modelName": model })),
        "modelFieldNames",
    );
    assert!(!fields.as_array().expect("fields").is_empty());

    let reply = send_action(port, "modelFieldNames", json!({ "modelName": "无此模板" }));
    assert_eq!(
        reply.get("error").and_then(Value::as_str),
        Some("model was not found: 无此模板")
    );
}

fn slot_search_and_info_round_trip(port: u16) -> i64 {
    let (model, fields) = first_model(port);
    // fill every field of the notetype — AnkiConnect requires all of them
    let mut note_fields = serde_json::Map::new();
    for (index, field) in fields.iter().enumerate() {
        let value = if index == 0 {
            "探针正面".to_string()
        } else if index + 1 == fields.len() {
            "探针背面".to_string()
        } else {
            format!("探针补充{index}")
        };
        note_fields.insert(field.clone(), json!(value));
    }
    let reply = send_action(
        port,
        "addNote",
        json!({ "note": { "deckName": "API探针", "modelName": model, "fields": Value::Object(note_fields) } }),
    );
    let note_id = expect_ok(&reply, "addNote").as_i64().expect("note id");
    assert!(note_id > 0);

    let cards = expect_ok(
        &send_action(port, "findCards", json!({ "query": "deck:\"API探针\"" })),
        "findCards",
    );
    let cards = cards.as_array().expect("card ids");
    assert_eq!(cards.len(), 1);
    let card_id = cards[0].as_i64().expect("card id");

    let notes = expect_ok(
        &send_action(port, "findNotes", json!({ "query": "deck:\"API探针\"" })),
        "findNotes",
    );
    assert_eq!(notes.as_array().expect("note ids").len(), 1);

    let info = expect_ok(&send_action(port, "cardsInfo", json!({ "cards": [card_id] })), "cardsInfo");
    let card = info.as_array().expect("cardsInfo array").first().cloned().expect("card");
    assert_eq!(card.get("id").and_then(Value::as_i64), Some(card_id));
    assert_eq!(card.get("noteId").and_then(Value::as_i64), Some(note_id));
    let card_fields = card.get("fields").and_then(Value::as_object).expect("card fields map");
    assert!(
        card_fields.values().any(|value| value.as_str() == Some("探针正面")),
        "cardsInfo fields carry the probe content: {card_fields:?}"
    );

    let info = expect_ok(&send_action(port, "notesInfo", json!({ "notes": [note_id] })), "notesInfo");
    let note = info.as_array().expect("notesInfo array").first().cloned().expect("note");
    assert!(!note.get("guid").and_then(Value::as_str).unwrap_or_default().is_empty());
    let fields = note.get("fields").and_then(Value::as_array).expect("note fields");
    assert_eq!(fields[0].get("value").and_then(Value::as_str), Some("探针正面"));

    let ease = expect_ok(&send_action(port, "getEaseOfCards", json!({ "cards": [card_id] })), "getEaseOfCards");
    assert!(ease.get(card_id.to_string()).and_then(Value::as_i64).is_some());

    let mapping = expect_ok(&send_action(port, "cardsToNotes", json!({ "cards": [card_id] })), "cardsToNotes");
    assert_eq!(
        mapping.as_array().expect("mapping").first().and_then(Value::as_i64),
        Some(note_id)
    );

    note_id
}

fn slot_add_note_via_api(port: u16) {
    let (model, fields) = first_model(port);
    let mut note_fields = serde_json::Map::new();
    for (index, field) in fields.iter().enumerate() {
        note_fields.insert(field.clone(), json!(format!("接口新增第{}字段", index + 1)));
    }
    let reply = send_action(
        port,
        "addNote",
        json!({ "note": {
            "deckName": "API探针",
            "modelName": model,
            "fields": Value::Object(note_fields.clone()),
            "tags": ["接口标签"],
        } }),
    );
    let note_id = expect_ok(&reply, "addNote with tags").as_i64().expect("note id");
    // the add_note wire path carries no tags — the server must apply them via
    // the tags service afterwards or they silently vanish
    let info = expect_ok(&send_action(port, "notesInfo", json!({ "notes": [note_id] })), "notesInfo");
    let tags = info.as_array().expect("notes")[0]
        .get("tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        tags.iter().any(|tag| tag.as_str() == Some("接口标签")),
        "tags after addNote: {tags:?}"
    );

    let reply = send_action(
        port,
        "addNote",
        json!({ "note": { "deckName": "API探针", "modelName": "无此模板", "fields": {} } }),
    );
    assert_eq!(
        reply.get("error").and_then(Value::as_str),
        Some("model was not found: 无此模板")
    );

    let mut good_fields = serde_json::Map::new();
    for (index, field) in fields.iter().enumerate() {
        good_fields.insert(field.clone(), json!(format!("批量第{}字段", index + 1)));
    }
    let reply = send_action(
        port,
        "addNotes",
        json!({ "notes": [
            { "deckName": "API探针", "modelName": "无此模板", "fields": {} },
            { "deckName": "API探针", "modelName": model, "fields": Value::Object(good_fields) },
        ] }),
    );
    let results = expect_ok(&reply, "addNotes").as_array().cloned().expect("results");
    assert_eq!(results.len(), 2);
    assert!(results[0].is_null(), "bad note degrades to null");
    assert!(results[1].as_i64().unwrap_or_default() > 0);
}

fn slot_tags_round_trip(port: u16, note_id: i64) {
    let reply = send_action(
        port,
        "addTags",
        json!({ "notes": [note_id], "tags": "probe-tag-1 probe-tag-2" }),
    );
    assert_eq!(expect_ok(&reply, "addTags"), json!(true));

    let tags = expect_ok(&send_action(port, "getTags", json!({})), "getTags");
    let tags = tags.as_array().cloned().unwrap_or_default();
    assert!(tags.iter().any(|tag| tag.as_str() == Some("probe-tag-1")));
    assert!(tags.iter().any(|tag| tag.as_str() == Some("probe-tag-2")));

    let reply = send_action(
        port,
        "removeTags",
        json!({ "notes": [note_id], "tags": "probe-tag-1" }),
    );
    assert_eq!(expect_ok(&reply, "removeTags"), json!(true));
    // rslib keeps removed tags in the registry until cleanup — the removal is
    // observable on the note itself (same assertion shape as the C++ gate)
    let info = expect_ok(&send_action(port, "notesInfo", json!({ "notes": [note_id] })), "notesInfo after removeTags");
    let tags = info.as_array().expect("notes")[0]
        .get("tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(!tags.iter().any(|tag| tag.as_str() == Some("probe-tag-1")));
    assert!(tags.iter().any(|tag| tag.as_str() == Some("probe-tag-2")));
}

fn slot_suspend_bury_round_trip(port: u16) {
    let cards = expect_ok(
        &send_action(port, "findCards", json!({ "query": "deck:\"API探针\"" })),
        "findCards",
    );
    let card_ids: Vec<i64> = cards
        .as_array()
        .expect("cards")
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert!(!card_ids.is_empty());

    let queue_of = |card_id: i64, context: &str| -> i64 {
        let info = expect_ok(&send_action(port, "cardsInfo", json!({ "cards": [card_id] })), context);
        info.as_array().expect("cardsInfo")[0]
            .get("queue")
            .and_then(Value::as_i64)
            .expect("queue value")
    };

    assert_eq!(expect_ok(&send_action(port, "suspend", json!({ "cards": card_ids })), "suspend"), json!(true));
    assert_eq!(queue_of(card_ids[0], "cardsInfo after suspend"), -1);
    assert_eq!(expect_ok(&send_action(port, "unsuspend", json!({ "cards": card_ids })), "unsuspend"), json!(true));
    assert_eq!(queue_of(card_ids[0], "cardsInfo after unsuspend"), 0);

    assert_eq!(expect_ok(&send_action(port, "bury", json!({ "cards": card_ids })), "bury"), json!(true));
    assert_eq!(queue_of(card_ids[0], "cardsInfo after bury"), -2);
    assert_eq!(expect_ok(&send_action(port, "unsuspend", json!({ "cards": card_ids })), "unsuspend after bury"), json!(true));
    assert_eq!(queue_of(card_ids[0], "cardsInfo after bury unsuspend"), 0);
}

fn slot_media_and_malformed_requests(port: u16, dir: &std::path::Path) {
    use base64::Engine as _;
    let reply = send_action(
        port,
        "storeMediaFile",
        json!({
            "filename": "探针.txt",
            "data": base64::engine::general_purpose::STANDARD.encode("probe media bytes"),
        }),
    );
    assert_eq!(expect_ok(&reply, "storeMediaFile"), json!("探针.txt"));
    let stored = dir.join("media").join("探针.txt");
    assert_eq!(
        std::fs::read(&stored).expect("stored media bytes"),
        b"probe media bytes".to_vec(),
        "media landed in the collection media folder at {}",
        stored.display()
    );

    let reply = send_action(port, "storeMediaFile", json!({ "filename": "空.txt", "data": "" }));
    assert_eq!(
        reply.get("error").and_then(Value::as_str),
        Some("storeMediaFile needs a filename and base64 data")
    );
}
