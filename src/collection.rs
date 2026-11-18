use std::path::{Path, PathBuf};

fn config_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(path).join("anki-gpui"));
    }
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(path).join("anki-gpui"));
    }
    std::env::var_os("HOME").map(|path| PathBuf::from(path).join(".config").join("anki-gpui"))
}

fn last_collection_path() -> Option<PathBuf> {
    config_dir().map(|path| path.join("last-collection.txt"))
}

pub fn remembered_collection_dir() -> Option<PathBuf> {
    let path = last_collection_path()?;
    let value = std::fs::read_to_string(path).ok()?;
    let dir = PathBuf::from(value.trim());
    dir.join("collection.anki2").is_file().then_some(dir)
}

pub fn remember_collection_dir(dir: &Path) -> Result<(), String> {
    let path = last_collection_path().ok_or_else(|| "找不到 GPUI 配置目录，无法记住集合路径。".to_string())?;
    let parent = path.parent().ok_or_else(|| "GPUI 配置路径无效。".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    std::fs::write(&path, dir.to_string_lossy().as_bytes()).map_err(|error| error.to_string())
}
