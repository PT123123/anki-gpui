//! Headless proof of the WebView-free path: rslib render -> RenderBundle ->
//! headless-Chromium Card IR -> parsed IR. No window, no GPU, no Qt.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anki_gpui::backend::Backend;
use anki_gpui::compile::IrCompiler;
use anki_gpui::ir::{Document, Side};

fn main() {
    let mut card_id: Option<i64> = None;
    let mut deck_id: Option<i64> = None;
    let mut limit = 1u32;
    let mut data_dir: Option<PathBuf> = None;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--card" => {
                i += 1;
                card_id = args.get(i).and_then(|v| v.parse().ok());
            }
            "--deck" => {
                i += 1;
                deck_id = args.get(i).and_then(|v| v.parse().ok());
            }
            "--limit" => {
                i += 1;
                limit = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(1);
            }
            "--data" => {
                i += 1;
                data_dir = args.get(i).map(PathBuf::from);
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if let Err(error) = run(card_id, deck_id, limit, data_dir) {
        eprintln!("FAIL: {error}");
        std::process::exit(1);
    }
}

fn run(
    card_id: Option<i64>,
    deck_id: Option<i64>,
    limit: u32,
    data_dir: Option<PathBuf>,
) -> Result<(), String> {
    let dir = data_dir.unwrap_or_else(default_collection_dir);
    let media = dir.join("media");
    println!("collection: {}", dir.display());

    let backend = Backend::open(&dir, Path::new("collection.anki2"))?;
    println!("decks: {:?}", backend.deck_names()?.len());

    if let Some(deck_id) = deck_id {
        backend.set_current_deck(deck_id)?;
        println!("current deck set to {deck_id}");
    }

    let (target_id, notetype) = match card_id {
        Some(id) => (id, "card".to_string()),
        None => {
            let queued = backend.queued_cards(limit)?;
            println!(
                "queued: {} new={} learning={} review={}",
                queued.cards.len(),
                queued.new_count,
                queued.learning_count,
                queued.review_count
            );
            let card = queued
                .cards
                .first()
                .and_then(|c| c.card.as_ref())
                .ok_or_else(|| "牌组今天没有待复习的卡片".to_string())?;
            (card.id, "card".to_string())
        }
    };

    let started = Instant::now();
    let rendered = backend.render_card(target_id)?;
    println!(
        "render: card {target_id} question={}B answer={}B css={}B in {:?}",
        rendered.question.len(),
        rendered.answer.len(),
        rendered.css.len(),
        started.elapsed()
    );

    let compiler = IrCompiler::new(&dir, &media);
    println!("compiler: {}", compiler.script.display());
    let started = Instant::now();
    let path = compiler.ensure(target_id, &rendered, &notetype)?;
    println!("ir: {} (compile {:?})", path.display(), started.elapsed());

    let doc = Document::from_path(&path)?;
    let question = doc
        .select(Side::Question, false, 800.0)
        .ok_or_else(|| "IR 没有 question 变体".to_string())?;
    let answer = doc
        .select(Side::Answer, false, 800.0)
        .ok_or_else(|| "IR 没有 answer 变体".to_string())?;
    println!(
        "ir ok: version={} variants={:?} question={} {}x{} nodes={} answer={} {}x{} nodes={} unsupported={:?}",
        doc.ir_version,
        doc.variants,
        question.key,
        question.frame.width,
        question.frame.height,
        question.frame.node_count,
        answer.key,
        answer.frame.width,
        answer.frame.height,
        answer.frame.node_count,
        doc.unsupported
    );
    Ok(())
}

fn default_collection_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ANKI_GPUI_COL_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("ANKI_QT_COL_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("anki-qt").join("anki-qt");
    }
    PathBuf::from(".")
}
