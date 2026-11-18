//! Import-time / first-view Card IR compilation.
//!
//! The only browser in this path is the headless Chromium inside
//! compile_card.mjs. This module turns rslib's rendered card into a
//! RenderBundle, runs the compiler once, and returns the cached IR path.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::backend::Rendered;

const VARIANTS: &str = "light@800x1,dark@800x1";

pub struct IrCompiler {
    pub node: PathBuf,
    pub script: PathBuf,
    pub cache_dir: PathBuf,
    pub work_dir: PathBuf,
    pub media_dir: PathBuf,
}

impl IrCompiler {
    pub fn new(root: &Path, media_dir: &Path) -> Self {
        Self {
            node: std::env::var_os("ANKI_GPUI_NODE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("node")),
            script: workspace_root()
                .join("anki-qt/docs/native-card-render/compiler/compile_card.mjs"),
            cache_dir: root.join("card_ir"),
            work_dir: root.join("compile-work"),
            media_dir: media_dir.to_path_buf(),
        }
    }

    /// Returns the IR path, compiling from the rendered card when the sidecar
    /// is missing. Compilation is a few seconds (Chromium launch), so callers
    /// run this off the UI thread.
    pub fn ensure(
        &self,
        card_id: i64,
        rendered: &Rendered,
        notetype: &str,
    ) -> Result<PathBuf, String> {
        let out = self.cache_dir.join("cards").join(format!("{card_id}.json"));
        if out.is_file() {
            return Ok(out);
        }

        let bundle = self.work_dir.join(card_id.to_string());
        if bundle.exists() {
            fs::remove_dir_all(&bundle)
                .map_err(|e| format!("清理编译目录失败 {}: {e}", bundle.display()))?;
        }
        fs::create_dir_all(bundle.join("media"))
            .map_err(|e| format!("创建编译目录失败: {e}"))?;

        write(&bundle.join("q.html"), &rendered.question)?;
        write(&bundle.join("a.html"), &rendered.answer)?;
        write(&bundle.join("style.css"), &rendered.css)?;

        let refs = collect_refs(&rendered.css, &rendered.question, &rendered.answer);
        let mut assets = Vec::new();
        for name in &refs {
            let source = self.media_dir.join(name);
            if !source.is_file() {
                continue;
            }
            let target = bundle.join("media").join(name);
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::copy(&source, &target).is_err() {
                continue;
            }
            assets.push(serde_json::json!({
                "name": name,
                "kind": asset_kind(name),
                "bytes": fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
            }));
        }

        let manifest = serde_json::json!({
            "bundle_version": "0.1.0",
            "card_id": card_id.to_string(),
            "notetype": notetype,
            "question": "q.html",
            "answer": "a.html",
            "css": "style.css",
            "media_dir": "media",
            "assets": assets,
            "variants": VARIANTS.split(',').collect::<Vec<_>>(),
        });
        write(
            &bundle.join("bundle.json"),
            &serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?,
        )?;

        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建 IR 目录失败: {e}"))?;
        }
        let output = Command::new(&self.node)
            .arg(&self.script)
            .arg("--bundle")
            .arg(&bundle)
            .arg("--out")
            .arg(&out)
            .arg("--variants")
            .arg(VARIANTS)
            .output()
            .map_err(|e| format!("无法运行 node: {e}"))?;
        if !output.status.success() || !out.is_file() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let tail = format!("{}\n{}", stdout, stderr);
            return Err(format!(
                "Card IR 编译失败（card {card_id}）：{}",
                tail.trim().chars().rev().take(900).collect::<String>().chars().rev().collect::<String>()
            ));
        }
        Ok(out)
    }

    /// Remove cached IR and compiler bundles after replacing the collection.
    pub fn clear_cache(&self) -> Result<(), String> {
        let root = self.cache_dir.parent().ok_or_else(|| "Card IR 缓存路径缺少集合根目录".to_string())?;
        let canonical_root = fs::canonicalize(root)
            .map_err(|error| format!("读取集合根目录失败 {}：{error}", root.display()))?;
        for path in [self.cache_dir.join("cards"), self.work_dir.clone()] {
            if path.exists() {
                let canonical_path = fs::canonicalize(&path)
                    .map_err(|error| format!("解析 Card IR 缓存路径失败 {}：{error}", path.display()))?;
                if canonical_path == canonical_root || !canonical_path.starts_with(&canonical_root) {
                    return Err(format!("拒绝清理集合目录以外的缓存路径：{}", canonical_path.display()));
                }
                fs::remove_dir_all(&path)
                    .map_err(|error| format!("清理集合替换前的 Card IR 缓存失败 {}：{error}", path.display()))?;
            }
        }
        Ok(())
    }
}

fn write(path: &Path, contents: &str) -> Result<(), String> {
    fs::write(path, contents).map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

/// Local media references only. The compiler expands [sound:...] into an
/// audio button, so those names have to be collected from the fragment before
/// it runs.
pub fn collect_refs(css: &str, question: &str, answer: &str) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for text in [css, question, answer] {
        collect_from(text, &mut refs);
    }
    refs.into_iter()
        .filter(|name| !name.is_empty())
        .collect()
}

fn collect_from(text: &str, refs: &mut BTreeSet<String>) {
    let mut i = 0;
    while i < text.len() {
        let Some(rest) = text.get(i..) else {
            i += 1;
            continue;
        };
        if rest.starts_with("url(") {
            if let Some(end) = rest[4..].find(')') {
                let raw = rest[4..4 + end].trim();
                if let Some(name) = local_name(raw) {
                    refs.insert(name);
                }
                i += 4 + end + 1;
                continue;
            }
        }
        for attr in ["src=\"", "src='", "poster=\"", "poster='"] {
            if rest.starts_with(attr) {
                let inner = &rest[attr.len()..];
                if let Some(end) = inner.find(attr.chars().last().unwrap()) {
                    if let Some(name) = local_name(&inner[..end]) {
                        refs.insert(name);
                    }
                    i += attr.len() + end + 1;
                    break;
                }
            }
        }
        let Some(rest) = text.get(i..) else {
            i += 1;
            continue;
        };
        if rest.starts_with("[sound:") {
            if let Some(end) = rest[7..].find(']') {
                if let Some(name) = local_name(&rest[7..7 + end]) {
                    refs.insert(name);
                }
                i += 7 + end + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn local_name(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches(['"', '\'']);
    if raw.is_empty()
        || raw.starts_with("data:")
        || raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with("//")
        || raw.starts_with('#')
    {
        return None;
    }
    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    let decoded = percent_decode(without_query);
    let name = decoded.rsplit(['/', '\\']).next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn asset_kind(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "otf" | "ttf" | "ttc" | "otc" | "woff" | "woff2" => "font",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "avif" => "image",
        "svg" => "svg",
        "mp3" | "ogg" | "wav" | "m4a" | "flac" | "opus" | "mp4" | "webm" => "audio",
        "css" => "css",
        "js" => "script",
        _ => "other",
    }
}

/// Walks up until anki-desktop/package.json is visible, so the compiler is
/// found regardless of where the app is launched from.
fn workspace_root() -> PathBuf {
    for dir in Path::new(env!("CARGO_MANIFEST_DIR")).ancestors() {
        if dir.join("anki-desktop/package.json").exists() {
            return dir.to_path_buf();
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
