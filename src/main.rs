//! Rust/GPUI reviewer. The card surface comes from Card IR; there is no
//! WebView anywhere in this binary.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anki_gpui::backend::Backend;
use anki_gpui::compile::IrCompiler;
use anki_gpui::ui::{
    RateAgain, RateEasy, RateGood, RateHard, RevealAnswer, RevealCloze, Reviewer,
    RedoReview, SubmitTypeAnswer, UndoReview,
};
use gpui::{
    px, size, AppContext, Application, AssetSource, Bounds, KeyBinding, Result, SharedString,
    TitlebarOptions, WindowBounds, WindowOptions,
};

/// GPUI renders SVG through its asset source, and the card art lives in the
/// collection's media folder, so assets are read straight off the disk.
struct MediaAssets;

impl AssetSource for MediaAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        // 界面图标是内嵌资源（ui/ 前缀），先于用户媒体目录查询。
        if let Some(source) = anki_gpui::icons::lookup(path) {
            return Ok(Some(Cow::Borrowed(source.as_bytes())));
        }
        Ok(std::fs::read(path).ok().map(Cow::Owned))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

/// 单实例互斥（qt 侧一直是缺口，主程序补上）：命名互斥体活到进程退出。
/// 创建失败就放行——锁不工作不该拦着用户复习。
#[cfg(windows)]
fn acquire_single_instance_lock() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    unsafe {
        let name: Vec<u16> = "Global\\anki-gpui-single-instance\0".encode_utf16().collect();
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle.is_null() {
            return true;
        }
        // 句柄故意不关：进程活着锁才有效，进程退出由系统回收。
        GetLastError() != ERROR_ALREADY_EXISTS
    }
}

#[cfg(windows)]
fn notify_already_running() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MessageBoxW};
    let title: Vec<u16> = "anki-gpui\0".encode_utf16().collect();
    let text: Vec<u16> = "anki-gpui 已经在运行了。\0".encode_utf16().collect();
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONINFORMATION);
    }
}

fn main() {
    #[cfg(windows)]
    if !acquire_single_instance_lock() {
        eprintln!("anki-gpui 已经在运行了。");
        notify_already_running();
        std::process::exit(0);
    }

    let mut deck_id: Option<i64> = None;
    let mut dir: Option<PathBuf> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--deck" | "--review" => {
                // --review 是 anki-qt 的入口别名（`--review <deckId>`），肌肉记忆兼容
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
    let shortcuts = anki_gpui::ui::load_shortcut_settings(&dir.join("anki-gpui-settings.json"));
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
        macro_rules! bind_shortcut {
            ($keystroke:expr, $action:expr) => {{
                let keystroke = $keystroke;
            let keystroke = gpui::Keystroke::parse(keystroke)
                .map(|_| keystroke)
                .unwrap_or_else(|_| "space");
                cx.bind_keys([KeyBinding::new(keystroke, $action, None)]);
            }};
        }
        bind_shortcut!(shortcuts.reveal_answer.as_str(), RevealAnswer);
        bind_shortcut!(shortcuts.submit_answer.as_str(), SubmitTypeAnswer);
        bind_shortcut!(shortcuts.reveal_cloze.as_str(), RevealCloze);
        bind_shortcut!(shortcuts.rate_again.as_str(), RateAgain);
        bind_shortcut!(shortcuts.rate_hard.as_str(), RateHard);
        bind_shortcut!(shortcuts.rate_good.as_str(), RateGood);
        bind_shortcut!(shortcuts.rate_easy.as_str(), RateEasy);
        bind_shortcut!(shortcuts.undo.as_str(), UndoReview);
        bind_shortcut!(shortcuts.redo.as_str(), RedoReview);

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
    if let Some(dir) = anki_gpui::collection::remembered_collection_dir() {
        return dir;
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("anki-qt").join("anki-qt");
    }
    PathBuf::from(".")
}
