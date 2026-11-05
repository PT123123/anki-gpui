//! Rust/GPUI reviewer. The card surface comes from Card IR; there is no
//! WebView anywhere in this binary.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anki_gpui::backend::Backend;
use anki_gpui::compile::IrCompiler;
use anki_gpui::ui::{RateAgain, RateEasy, RateGood, RateHard, RevealAnswer, Reviewer};
use gpui::{
    px, size, AppContext, Application, AssetSource, Bounds, KeyBinding, Result, SharedString,
    TitlebarOptions, WindowBounds, WindowOptions,
};

/// GPUI renders SVG through its asset source, and the card art lives in the
/// collection's media folder, so assets are read straight off the disk.
struct MediaAssets;

impl AssetSource for MediaAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(std::fs::read(path).ok().map(Cow::Owned))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

fn main() {
    let mut deck_id: Option<i64> = None;
    let mut dir: Option<PathBuf> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--deck" => {
                i += 1;
                deck_id = args.get(i).and_then(|value| value.parse().ok());
            }
            "--data" => {
                i += 1;
                dir = args.get(i).map(PathBuf::from);
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let dir = dir.unwrap_or_else(default_collection_dir);
    let media = dir.join("media");
    println!("anki-gpui collection: {}", dir.display());

    let backend = match Backend::open(&dir, Path::new("collection.anki2")) {
        Ok(backend) => Arc::new(backend),
        Err(error) => {
            eprintln!("打开牌库失败：{error}");
            std::process::exit(1);
        }
    };
    if let Some(deck_id) = deck_id {
        if let Err(error) = backend.set_current_deck(deck_id) {
            eprintln!("切换牌组失败：{error}");
        }
    }
    let compiler = Arc::new(IrCompiler::new(&dir, &media));

    Application::new().with_assets(MediaAssets).run(move |cx| {
        cx.bind_keys([
            KeyBinding::new("space", RevealAnswer, None),
            KeyBinding::new("enter", RevealAnswer, None),
            KeyBinding::new("1", RateAgain, None),
            KeyBinding::new("2", RateHard, None),
            KeyBinding::new("3", RateGood, None),
            KeyBinding::new("4", RateEasy, None),
        ]);

        let bounds = Bounds::centered(None, size(px(1180.), px(900.)), cx);
        let backend = backend.clone();
        let compiler = compiler.clone();
        let media = media.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(760.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("anki-gpui".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| Reviewer::new(backend, compiler, media, deck_id, cx))
            },
        )
        .expect("open window");
        cx.activate(true);
    });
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
