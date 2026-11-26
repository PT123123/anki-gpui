//! 端到端收敛门：移植 anki-qt `tst_lansync_round.cpp`。两个真实 AnkiBackend +
//! 两个临时集合，自动配对后：B 加一条笔记 → note_local_write + run_once_now →
//! 该笔记必须 120s 内能在 A 上搜到；然后反向 A→B。apkg 数据面的真验收。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anki_gpui::backend::Backend;
use anki_gpui::lansync::node::LanSyncNode;
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anki-gpui-lanround-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn wait_for<F: Fn() -> bool>(predicate: F, timeout: Duration, what: &str) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("timeout waiting for {what}");
}

/// 在集合里加一条探针笔记（走 new_note → add_note 的正常路径，与 UI 一致）。
fn add_probe_note(backend: &Backend, front: &str, back: &str) -> i64 {
    let models = backend.notetype_names().expect("notetypes");
    let (model_id, _) = models.first().cloned().expect("at least one notetype");
    let field_names = backend.notetype_field_names(model_id).expect("fields");
    let mut note = backend.new_note(model_id).expect("new note");
    for (index, value) in note.fields.iter_mut().enumerate() {
        *value = match index {
            0 => front.to_string(),
            n if n + 1 == field_names.len() => back.to_string(),
            _ => format!("{front}-补充{index}"),
        };
    }
    let deck_id = backend
        .deck_names_with_default()
        .expect("decks")
        .first()
        .map(|(id, _)| *id)
        .expect("default deck");
    backend.add_note(note, deck_id).expect("add note")
}

#[test]
fn lan_round_converges_both_ways_within_120s() {
    let dir_a = temp_dir("a");
    let dir_b = temp_dir("b");
    let backend_a = Arc::new(Backend::open(&dir_a, std::path::Path::new("collection.anki2")).expect("open a"));
    let backend_b = Arc::new(Backend::open(&dir_b, std::path::Path::new("collection.anki2")).expect("open b"));
    let node_a = LanSyncNode::start(backend_a.clone(), &dir_a, 0, None, true, false).expect("node a");
    let node_b = LanSyncNode::start(backend_b.clone(), &dir_b, 0, None, true, false).expect("node b");

    // 互相喂发现事件 → 自动配对收敛
    let mut peer = serde_json::Map::new();
    peer.insert("device_id".into(), json!(node_b.device_id()));
    peer.insert("name".into(), json!("Desk-B"));
    peer.insert("kind".into(), json!("desktop"));
    peer.insert("protocol".into(), json!(2));
    peer.insert("port".into(), json!(node_b.port()));
    node_a.feed_discovery(peer.clone(), "127.0.0.1", 2);
    peer.insert("device_id".into(), json!(node_a.device_id()));
    peer.insert("name".into(), json!("Desk-A"));
    peer.insert("port".into(), json!(node_a.port()));
    node_b.feed_discovery(peer, "127.0.0.1", 2);

    wait_for(
        || {
            node_a.peer_views().iter().any(|view| view.paired)
                && node_b.peer_views().iter().any(|view| view.paired)
        },
        Duration::from_secs(20),
        "autopair convergence",
    );

    // ---- B 加笔记 → 本地写入 + 立即一轮 → A 可搜到 ----
    let note_b = add_probe_note(&backend_b, "探针正面-B", "探针背面-B");
    assert!(note_b > 0);
    node_b.note_local_write();
    node_b.run_once_now();

    wait_for(
        || {
            backend_a
                .search_note_ids("探针正面-B")
                .map(|ids| !ids.is_empty())
                .unwrap_or(false)
        },
        Duration::from_secs(120),
        "note from B appears on A",
    );

    // ---- 反向：A 加笔记 → B 可搜到 ----
    let note_a = add_probe_note(&backend_a, "探针正面-A", "探针背面-A");
    assert!(note_a > 0);
    node_a.note_local_write();
    node_a.run_once_now();

    wait_for(
        || {
            backend_b
                .search_note_ids("探针正面-A")
                .map(|ids| !ids.is_empty())
                .unwrap_or(false)
        },
        Duration::from_secs(120),
        "note from A appears on B",
    );

    // 两条日志都应记录到成功轮次（界面的日志尾部与此同源）。对端名是配对
    // 提交里带回来的真实设备名（= 主机名），不一定是发现广播里注入的名字。
    let log_a = node_a.log_lines();
    assert!(
        log_a.iter().any(|line| line.text.starts_with("同步 ") && line.text.contains("完成")),
        "a should log a successful round: {log_a:?}"
    );

    node_a.stop();
    node_b.stop();
    drop(node_a);
    drop(node_b);
    drop(backend_a);
    drop(backend_b);
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// LocalSend 式免配对直连：自动配对彻底关掉，两个节点从未交换过密钥，
/// 只靠公开的直连 kid 就必须能双向同步。这是本功能的验收门。
#[test]
fn lan_round_converges_without_pairing_in_direct_mode() {
    let dir_a = temp_dir("direct-a");
    let dir_b = temp_dir("direct-b");
    let backend_a = Arc::new(Backend::open(&dir_a, std::path::Path::new("collection.anki2")).expect("open a"));
    let backend_b = Arc::new(Backend::open(&dir_b, std::path::Path::new("collection.anki2")).expect("open b"));
    // auto_pair = false：握手路径完全不走；direct_mode = true：公开 kid 放行。
    let node_a = LanSyncNode::start(backend_a.clone(), &dir_a, 0, None, false, true).expect("node a");
    let node_b = LanSyncNode::start(backend_b.clone(), &dir_b, 0, None, false, true).expect("node b");

    let mut peer = serde_json::Map::new();
    peer.insert("device_id".into(), json!(node_b.device_id()));
    peer.insert("name".into(), json!("Direct-B"));
    peer.insert("kind".into(), json!("desktop"));
    peer.insert("protocol".into(), json!(2));
    peer.insert("port".into(), json!(node_b.port()));
    node_a.feed_discovery(peer.clone(), "127.0.0.1", 2);
    peer.insert("device_id".into(), json!(node_a.device_id()));
    peer.insert("name".into(), json!("Direct-A"));
    peer.insert("port".into(), json!(node_a.port()));
    node_b.feed_discovery(peer, "127.0.0.1", 2);

    wait_for(
        || {
            node_a.peer_views().iter().any(|v| v.id == node_b.device_id())
                && node_b.peer_views().iter().any(|v| v.id == node_a.device_id())
        },
        Duration::from_secs(15),
        "direct-mode discovery",
    );
    assert!(
        node_a.peer_views().iter().all(|v| !v.paired) && node_b.peer_views().iter().all(|v| !v.paired),
        "direct mode must never pair: a={:?} b={:?}",
        node_a.peer_views(),
        node_b.peer_views()
    );

    // B → A，全程没有任何配对调用
    let note_b = add_probe_note(&backend_b, "直连探针-B", "直连背面-B");
    assert!(note_b > 0);
    node_b.note_local_write();
    node_b.run_once_now();
    wait_for(
        || {
            backend_a
                .search_note_ids("直连探针-B")
                .map(|ids| !ids.is_empty())
                .unwrap_or(false)
        },
        Duration::from_secs(120),
        "unpaired note from B appears on A",
    );

    // A → B 反向同样成立
    let note_a = add_probe_note(&backend_a, "直连探针-A", "直连背面-A");
    assert!(note_a > 0);
    node_a.note_local_write();
    node_a.run_once_now();
    wait_for(
        || {
            backend_b
                .search_note_ids("直连探针-A")
                .map(|ids| !ids.is_empty())
                .unwrap_or(false)
        },
        Duration::from_secs(120),
        "unpaired note from A appears on B",
    );

    node_a.stop();
    node_b.stop();
    drop(node_a);
    drop(node_b);
    drop(backend_a);
    drop(backend_b);
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}
