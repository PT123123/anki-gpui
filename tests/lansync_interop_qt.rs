//! 跨实现互通验收：anki-gpui 的 Rust 节点 ↔ anki-qt 的**真实 C++ LanSyncNode**
//! （tools/lansync_probe_main.cpp 构建出的 lansync-probe.exe）。配对握手（两端
//! 各自的 HKDF/AES 实现）+ apkg 推送腿（C++ rslib 真导入 gpui 导出的整库包）。
//!
//! 默认 `#[ignore]`（依赖 anki-qt 的构建产物）；显式跑：
//! `cargo test --test lansync_interop_qt -- --ignored`
//! 探针路径可用 `ANKI_QT_LANSYNC_PROBE` 覆盖；需要 Qt bin 与
//! `ANKI_QT_BACKEND_DLL`（测试自动设为仓库内已知产物）。

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anki_gpui::backend::Backend;
use anki_gpui::lansync::node::LanSyncNode;
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anki-gpui-interop-{name}-{}", std::process::id()));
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
        std::thread::sleep(Duration::from_millis(400));
    }
    panic!("timeout waiting for {what}");
}

fn probe_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ANKI_QT_LANSYNC_PROBE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../anki-qt/out/build/lansync-probe.exe");
    default.is_file().then_some(default)
}

struct QtProbe {
    child: Child,
    port: u16,
    device_id: String,
}

impl Drop for QtProbe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_qt_probe(dir: &PathBuf) -> QtProbe {
    let probe = probe_path().expect("lansync-probe.exe not built — run anki-qt's build first");
    let qt_bin = PathBuf::from("C:/Qt/6.8.3/msvc2022_64/bin");
    let dll = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../anki-qt/out/dist/anki-qt/anki_cxx.dll");
    let port = 15700 + (std::process::id() % 2000) as u16;
    let mut command = Command::new(&probe);
    command
        .arg("--dir").arg(dir)
        .arg("--port").arg(port.to_string())
        .arg("--seconds").arg("180")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if qt_bin.is_dir() {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{};{path}", qt_bin.display()));
    }
    if dll.is_file() {
        command.env("ANKI_QT_BACKEND_DLL", &dll);
    }
    let mut child = command.spawn().expect("spawn lansync-probe");
    let mut stdout = child.stdout.take().expect("piped stdout");
    // 读 READY 行（C++ 侧每行 flush）
    let (port, device_id) = {
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("probe never printed READY");
            }
            let mut byte = [0u8; 1];
            use std::io::Read as _;
            match stdout.read(&mut byte) {
                Ok(0) => panic!("probe exited before READY"),
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0] as char);
                }
                Err(_) => panic!("probe stdout read failed"),
            }
        }
        let ready = line.trim().to_string();
        let port = ready
            .split_whitespace()
            .find_map(|part| part.strip_prefix("port=").map(|value| value.to_string()))
            .and_then(|value| value.parse().ok())
            .unwrap_or(port);
        let device_id = ready
            .split_whitespace()
            .find_map(|part| part.strip_prefix("id=").map(|value| value.to_string()))
            .expect("READY carries id=");
        (port, device_id)
    };
    QtProbe {
        child,
        port,
        device_id,
    }
}

#[test]
#[ignore = "needs anki-qt build artifacts (lansync-probe.exe + anki_cxx.dll)"]
fn pairs_and_rounds_with_the_qt_node() {
    let Some(_) = probe_path() else {
        panic!("lansync-probe.exe missing");
    };
    let qt_dir = temp_dir("qt");
    let gpui_dir = temp_dir("gpui");
    let probe = spawn_qt_probe(&qt_dir);
    println!("qt probe: port={} id={}", probe.port, probe.device_id);

    let backend = Arc::new(Backend::open(&gpui_dir, std::path::Path::new("collection.anki2")).expect("open gpui collection"));
    let node = LanSyncNode::start(backend.clone(), &gpui_dir, 0, None, true, false).expect("gpui node");

    // 注入 C++ 节点的发现事件（生产里由 UDP 广播提供同一信息）。探针无法收到
    // 我们的广播，按"操作者指定的对端"注入 → manual 来历 → 无条件发起，
    // 与 C++ VIA_MANUAL 同规则。
    let mut peer = serde_json::Map::new();
    peer.insert("device_id".into(), json!(probe.device_id));
    peer.insert("name".into(), json!("qt-probe"));
    peer.insert("kind".into(), json!("desktop"));
    peer.insert("protocol".into(), json!(2));
    peer.insert("port".into(), json!(probe.port));
    node.feed_discovery_with_via(peer, "127.0.0.1", 2, "manual");

    // ---- 配对握手互通：两端各自的 HKDF/GCM 实现必须算出同一把共享密钥 ----
    wait_for(
        || {
            node.peer_views()
                .iter()
                .any(|view| view.paired && view.id == probe.device_id)
        },
        Duration::from_secs(20),
        "autopair with the real C++ node",
    );
    let view = node
        .peer_views()
        .into_iter()
        .find(|view| view.id == probe.device_id)
        .expect("paired view");
    println!("paired with qt node, security code: {}", view.security_code);
    assert_eq!(view.security_code.len(), 4);

    // ---- apkg 推送腿互通：C++ rslib 真导入 gpui 导出的整库包 ----
    let models = backend.notetype_names().expect("notetypes");
    let (model_id, _) = models.first().cloned().expect("stock notetype");
    let field_names = backend.notetype_field_names(model_id).expect("fields");
    let mut note = backend.new_note(model_id).expect("new note");
    for (index, value) in note.fields.iter_mut().enumerate() {
        *value = if index == 0 { "互通探针正面".to_string() } else { format!("互通探针补充{index}") };
        let _ = field_names.get(index);
    }
    let deck_id = backend
        .deck_names_with_default()
        .expect("decks")
        .first()
        .map(|(id, _)| *id)
        .expect("default deck");
    let note_id = backend.add_note(note, deck_id).expect("add note");
    assert!(note_id > 0);
    node.note_local_write();
    node.run_once_now();

    // 推送成功 = 对端 /apkg/import 真的把包导进了 C++ rslib（失败会回 4xx/5xx，
    // 推送腿就报"推送失败"而不是"完成"）
    wait_for(
        || {
            node.log_lines().iter().any(|line| {
                line.text.starts_with("同步 ")
                    && line.text.contains("完成")
                    && !line.text.contains("推送 0 /")
            })
        },
        Duration::from_secs(120),
        "a successful push round to the C++ node",
    );
    let round_log = node
        .log_lines()
        .into_iter()
        .find(|line| line.text.starts_with("同步 ") && line.text.contains("完成"))
        .expect("round log");
    println!("interop round: {}", round_log.text);

    node.stop();
    drop(node);
    drop(backend);
    let _ = std::fs::remove_dir_all(&qt_dir);
    let _ = std::fs::remove_dir_all(&gpui_dir);
}
