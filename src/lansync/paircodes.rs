//! 配对码本（SPEC-v2 §4.1 的**服务端半边**）：签发 / 一次性消费 / 过期清扫。
//! 权威语义是 `anki-desktop/lan_sync/store.py` 的 `new_pair_code` / `take_pair_code` /
//! `expire_pair_codes`；本文件移植 anki-qt `src/lansync_paircodes.{h,cpp}`：
//!   - 码 = 6 位十进制（零填充），TTL 默认 300 秒；
//!   - 码一匹配就烧，然后才解包裹 —— 顺序反过来等于允许同一个 20-bit 的活码被
//!     反复试密文（§4.1「一次性消费的准确边界」）。[`PairCodeBook::take`] 只负责
//!     烧码，**调用方**必须先它再解包；
//!   - 认不出的码不写盘，也报 `pair_invalid`，与「码错了」同一个答复（不泄露
//!     该码是否存在）；
//!   - 已消费 → `pair_consumed`；过期 → `pair_expired`，并把该行删掉；
//!   - 恰好落在 `expires_at` 上仍算有效（`now > expires_at` 才过期），清扫同理用严格小于。
//!
//! 与 §7 的已知偏离同互信表：这一版是独立 JSON 侧车（`pair_codes.json`），不是
//! `sync.db` 里的 `pair_codes` 表。码本与互信表**分文件**，免得两条写路径踩同一份文件。

use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rand::Rng;
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: i64 = 1;
pub const CODE_DIGITS: usize = 6;
pub const CONTRIBUTION_BYTES: usize = 32;
pub const DEFAULT_TTL_SECS: i64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub code: String,
    /// 标准表 base64 + 填充
    pub contribution: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub consumed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sidecar {
    v: i64,
    codes: Vec<Entry>,
}

pub struct PairCodeBook {
    path: PathBuf,
}

impl PairCodeBook {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// 6 位十进制，拒绝采样去掉取模偏置（与 Python `secrets.randbelow(10**6)` 同性质）。
    pub fn generate_code() -> String {
        let mut rng = rand::thread_rng();
        loop {
            let value: u32 = rng.gen_range(0..1_000_000);
            return format!("{value:06}");
        }
    }

    pub fn generate_contribution() -> Vec<u8> {
        crate::lansync::crypto::random_bytes(CONTRIBUTION_BYTES)
    }

    /// 整表读入。文件不存在 → 空表（真的还没签发过）；读坏了 / 版本不认识 →
    /// 错误码 read_failed / corrupt / bad_version，**绝不**给出空表盖掉历史。
    fn load(&self) -> Result<Vec<Entry>, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("read_failed".into()),
        };
        if bytes.is_empty() {
            // 空文件多半是写一半断电，绝不能当成空表：那会把活码静默清零。
            return Err("corrupt".into());
        }
        let sidecar: Sidecar =
            serde_json::from_slice(&bytes).map_err(|_| "corrupt".to_string())?;
        if sidecar.v != SCHEMA_VERSION {
            return Err("bad_version".into());
        }
        let mut seen_codes = std::collections::HashSet::new();
        for entry in &sidecar.codes {
            if !crate::lansync::crypto::is_six_digits(&entry.code) || seen_codes.contains(&entry.code) {
                // 同一个码两行，消费哪一行都说不清；坏行一律整表判坏。
                return Err("corrupt".into());
            }
            seen_codes.insert(entry.code.clone());
            let decoded = B64.decode(entry.contribution.as_bytes())
                .map_err(|_| "corrupt".to_string())?;
            if decoded.len() != CONTRIBUTION_BYTES {
                return Err("corrupt".into());
            }
        }
        Ok(sidecar.codes)
    }

    /// 整表写出：临时文件 + 原子改名。
    fn save(&self, entries: &[Entry]) -> Result<(), String> {
        let sidecar = Sidecar {
            v: SCHEMA_VERSION,
            codes: entries.to_vec(),
        };
        let payload = serde_json::to_vec_pretty(&sidecar).map_err(|_| "write_failed".to_string())?;
        atomic_write(&self.path, &payload)
    }

    /// 签发一个码并落盘，返回 `(expires_at, ttl)`。同一码在表里还有行（活的、
    /// 已消费或过期未清扫）就拒绝（`code_exists`）：覆盖会悄悄作废另一端的会话。
    /// 桌面的 SQLite 主键同样拒绝重插，这条是本端照抄的行为而不是新规矩。
    pub fn issue(
        &self,
        code: &str,
        contribution: &[u8],
        now: i64,
        ttl_secs: i64,
    ) -> Result<(i64, i64), String> {
        if !crate::lansync::crypto::is_six_digits(code) {
            return Err("bad_code".into());
        }
        if contribution.len() != CONTRIBUTION_BYTES {
            return Err("bad_contribution".into());
        }
        if ttl_secs <= 0 {
            return Err("bad_ttl".into());
        }
        let mut entries = self.load()?;
        if entries.iter().any(|entry| entry.code == code) {
            return Err("code_exists".into());
        }
        let expires_at = now + ttl_secs;
        entries.push(Entry {
            code: code.to_string(),
            contribution: B64.encode(contribution),
            created_at: now,
            expires_at,
            consumed: false,
        });
        self.save(&entries)?;
        Ok((expires_at, ttl_secs))
    }

    /// 一次性消费：成功时返回 32B 贡献值，且该行已标成已消费并落盘
    /// （烧码没落盘就不给贡献值）。认不出的码不写盘。
    pub fn take(&self, code: &str, now: i64) -> Result<Vec<u8>, String> {
        let mut entries = self.load()?;
        let Some(index) = entries.iter().position(|entry| entry.code == code) else {
            return Err("pair_invalid".into());
        };
        if entries[index].consumed {
            return Err("pair_consumed".into());
        }
        if now > entries[index].expires_at {
            // 过期的行顺手删掉，清扫同口径（严格小于不在这里碰）。
            entries.remove(index);
            self.save(&entries)?;
            return Err("pair_expired".into());
        }
        let contribution = B64.decode(entries[index].contribution.as_bytes())
            .map_err(|_| "corrupt".to_string())?;
        entries[index].consumed = true;
        self.save(&entries)?;
        Ok(contribution)
    }

    /// 删掉 `expires_at < now` 的行，返回删掉的条数；读/写失败返回错误码。
    /// 文件不存在返回 0 且不创建文件；表读坏了就拒绝，绝不写空表盖掉它。
    pub fn expire(&self, now: i64) -> Result<usize, String> {
        let entries = self.load()?;
        let before = entries.len();
        let kept: Vec<Entry> = entries
            .into_iter()
            .filter(|entry| entry.expires_at >= now)
            .collect();
        let removed = before - kept.len();
        if removed > 0 {
            self.save(&kept)?;
        }
        Ok(removed)
    }
}

/// 临时文件 + 原子改名（Windows 上 std::fs::rename 用 MOVEFILE_REPLACE_EXISTING）。
/// 旧文件在新文件完整落盘前一直可读，同 card_ir_store / QSaveFile 的规矩。
pub(crate) fn atomic_write(path: &Path, payload: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|_| "write_failed".to_string())?;
    let temp = path.with_extension(format!(
        "tmp-{}",
        crate::lansync::crypto::random_bytes(6).iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    ));
    std::fs::write(&temp, payload).map_err(|_| "write_failed".to_string())?;
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = std::fs::remove_file(&temp);
            Err("rename_failed".into())
        }
    }
}
