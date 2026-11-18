//! 局域网同步的互信表（SPEC-v2 §4.5）。移植自 anki-qt `src/lansync_store.{h,cpp}`。
//!
//! 权威实现是 `anki-desktop/lan_sync/store.py`（SQLite `sync.db`）。这里**故意**
//! 存独立 JSON 侧车（`trust.json`）而不是 SQLite——库的 schema、apkg 格式与官方
//! sync 协议都是本项目的禁区，而且这张表是**本机私有状态**（密钥、地址历史），
//! 不该跟着牌库同步走。这张表不参与任何跨端字节对账（互操作由 vectors.json
//! 管），所以介质偏离不影响协议。**但 §7 的设计意图照抄了**：密钥不进设备行，
//! 单独放一段，界面上的「设备列表」拿不到它（桌面的理由是任何 `/devices`
//! 响应都不带密钥）。
//!
//! 共享密钥以十六进制明文存在这个文件里，与桌面端一致。保护的边界是
//! 「文件系统的用户隔离」——局域网配对的威胁模型（SPEC §4.1）里，偷走这台
//! 机器的磁盘已经算彻底沦陷。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::lansync::paircodes::atomic_write;

/// 存储格式版本；与 LAN sync 的**线上协议**版本无关，别混用。
pub const SCHEMA_VERSION: i64 = 1;
/// SPEC §4.5：换 IP 保留历史行，endpoints 最多留 8 个，新地址在前。
pub const MAX_ENDPOINTS: usize = 8;

/// 一条已配对/已见过的设备。字段名与 SPEC §4.5 的列名一一对应。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Device {
    /// 对端的 device_id（= 表主键）
    #[serde(rename = "peer_id")]
    pub peer_id: String,
    /// 仅展示
    #[serde(default)]
    pub name: String,
    /// desktop | android
    #[serde(default)]
    pub kind: String,
    /// 对端报告的协议版本（SPEC §9 的 `v`）
    #[serde(default)]
    pub protocol: i64,
    /// "host:port"，**新的在前**，最多 [`MAX_ENDPOINTS`] 个
    #[serde(default)]
    pub endpoints: Vec<String>,
    /// §4.1 的配对标识
    #[serde(default)]
    pub kid: String,
    /// §4.1 的人工核对码
    #[serde(default)]
    pub security_code: String,
    /// 只有走完配对流程才是 true
    #[serde(default)]
    pub paired: bool,
    /// pair_qr | manual | mdns | announce | pair
    #[serde(rename = "added_via", default)]
    pub added_via: String,
    /// 整秒；一旦写下不再重置
    #[serde(default)]
    pub first_seen: i64,
    #[serde(default)]
    pub last_seen: i64,
    /// 0 = 从没被 mDNS 宣告过
    #[serde(rename = "mdns_seen_at", default)]
    pub mdns_seen_at: i64,
    /// 重装换了 device_id 时指向新 id；**不自动折叠**
    #[serde(rename = "superseded_by", default)]
    pub superseded_by: String,
    /// 归并提示用（桌面=机器 uid，安卓=安装标识）
    #[serde(rename = "machine_uid", default)]
    pub machine_uid: String,
    /// §4.1 协商出的共享密钥（64 位十六进制）；落盘走独立段，不进设备行
    #[serde(skip)]
    pub secret_hex: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Sidecar {
    v: i64,
    devices: Vec<Device>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    secrets: std::collections::HashMap<String, String>,
}

pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// 整表读入。文件不存在 → 空表（真的还没配对过）。
    /// JSON 坏了 / 版本不认识 → read_failed / corrupt / bad_version，**绝不**给出空表。
    pub fn load(&self) -> Result<Vec<Device>, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("read_failed".into()),
        };
        if bytes.is_empty() {
            // 空文件多半是写一半断电，绝不能当成空表：那会把用户的配对历史静默清零。
            return Err("corrupt".into());
        }
        let sidecar: Sidecar = serde_json::from_slice(&bytes).map_err(|_| "corrupt".to_string())?;
        if sidecar.v != SCHEMA_VERSION {
            return Err("bad_version".into());
        }
        let mut devices = Vec::with_capacity(sidecar.devices.len());
        for row in sidecar.devices {
            // 一条坏行就整表判坏：默默跳过它等于悄悄丢掉一台设备的密钥。
            if row.peer_id.is_empty() {
                return Err("bad_peer_id".into());
            }
            devices.push(row);
        }
        // 按 peer_id 贴回密钥；段里多出来的（设备已删）不认识就直接丢，
        // 下一次 save 也就把它写没了。
        for device in &mut devices {
            if let Some(secret) = sidecar.secrets.get(&device.peer_id) {
                device.secret_hex = secret.clone();
            }
        }
        Ok(devices)
    }

    /// 整表写出：临时文件 + 原子改名。密钥进顶层 `secrets` 段，不进设备行。
    pub fn save(&self, devices: &[Device]) -> Result<(), String> {
        let mut sidecar = Sidecar {
            v: SCHEMA_VERSION,
            devices: Vec::with_capacity(devices.len()),
            secrets: std::collections::HashMap::new(),
        };
        for device in devices {
            if !device.secret_hex.is_empty() {
                sidecar.secrets.insert(device.peer_id.clone(), device.secret_hex.clone());
            }
            sidecar.devices.push(device.clone());
        }
        let payload = serde_json::to_vec_pretty(&sidecar).map_err(|_| "write_failed".to_string())?;
        atomic_write(&self.path, &payload)
    }

    /// 按 §4.5 的合并规则插入或更新一条设备，然后落盘，返回合并后的那一条：
    ///  - 已有同 `peer_id`：`paired` 与 `first_seen` **不重置**（除非这次真的是配对成功）；
    ///  - `endpoints` 去重后新地址在前，超出 8 个丢最旧的；
    ///  - `added_via`：`manual` 粘住，不被自动发现覆盖。
    pub fn upsert(&self, device: &Device, now: i64) -> Result<Device, String> {
        if device.peer_id.is_empty() {
            return Err("bad_peer_id".into());
        }
        let mut all = self.load()?;
        let mut entry = device.clone();
        entry.endpoints = merge_endpoints(&device.endpoints, &[]);
        if let Some(existing) = all.iter_mut().find(|row| row.peer_id == device.peer_id) {
            let existing = existing.clone();
            // 换 IP / 重复发现**不许**把已经配好的设备退回未配对，也不许重置 first_seen。
            entry.paired = existing.paired || device.paired;
            if entry.first_seen == 0 {
                entry.first_seen = if existing.first_seen != 0 { existing.first_seen } else { now };
            }
            if existing.added_via == "manual" {
                entry.added_via = existing.added_via.clone(); // 手输的来历粘住，不被自动发现覆盖
            } else if entry.added_via.is_empty() {
                entry.added_via = existing.added_via.clone();
            }
            entry.endpoints = merge_endpoints(&device.endpoints, &existing.endpoints);
            if entry.kid.is_empty() {
                entry.kid = existing.kid.clone();
            }
            if entry.security_code.is_empty() {
                entry.security_code = existing.security_code.clone();
            }
            if entry.secret_hex.is_empty() {
                entry.secret_hex = existing.secret_hex.clone();
            }
            if entry.machine_uid.is_empty() {
                entry.machine_uid = existing.machine_uid.clone();
            }
            if entry.mdns_seen_at == 0 {
                entry.mdns_seen_at = existing.mdns_seen_at;
            }
            if entry.superseded_by.is_empty() {
                entry.superseded_by = existing.superseded_by.clone();
            }
            if existing.last_seen > entry.last_seen {
                entry.last_seen = existing.last_seen;
            }
        }
        if entry.last_seen < now {
            entry.last_seen = now;
        }
        if let Some(row) = all.iter_mut().find(|row| row.peer_id == device.peer_id) {
            *row = entry.clone();
        } else {
            if entry.first_seen == 0 {
                entry.first_seen = now;
            }
            all.push(entry.clone());
        }
        self.save(&all)?;
        Ok(entry)
    }

    /// 只更新「见过」：地址、last_seen（可选 mdns_seen_at），不动 paired /
    /// first_seen / added_via。找不到该 peer_id 时 `not_found`（不新建记录）。
    pub fn touch(&self, peer_id: &str, endpoint: &str, now: i64, via_mdns: bool) -> Result<(), String> {
        let mut all = self.load()?;
        let Some(row) = all.iter_mut().find(|row| row.peer_id == peer_id) else {
            return Err("not_found".into());
        };
        let fresh = vec![endpoint.to_string()];
        row.endpoints = merge_endpoints(&fresh, &row.endpoints);
        if now > row.last_seen {
            row.last_seen = now;
        }
        if via_mdns {
            row.mdns_seen_at = now;
        }
        self.save(&all)
    }

    pub fn find(&self, peer_id: &str) -> Result<Option<Device>, String> {
        Ok(self.load()?.into_iter().find(|row| row.peer_id == peer_id))
    }

    /// 已配对设备（界面列表用：未配对的候选行不该出现在「我的设备」里）。
    pub fn paired_devices(&self) -> Result<Vec<Device>, String> {
        Ok(self.load()?.into_iter().filter(|row| row.paired).collect())
    }

    pub fn remove_peer(&self, peer_id: &str) -> Result<(), String> {
        let all = self.load()?;
        let kept: Vec<Device> = all
            .iter()
            .filter(|row| row.peer_id != peer_id)
            .cloned()
            .collect();
        if kept.len() == all.len() {
            // 删不存在的行为成功：重复点删除不该弹错误。
            return Ok(());
        }
        self.save(&kept)
    }

    /// 重装导致 device_id 变化：旧行的 `superseded_by` 指向新 id 并落盘。
    /// **不做任何自动归并**——归并要人确认（SPEC §4.5）。
    pub fn mark_superseded(&self, old_peer_id: &str, new_peer_id: &str) -> Result<(), String> {
        if new_peer_id.is_empty() {
            return Err("bad_peer_id".into());
        }
        let mut all = self.load()?;
        let mut changed = false;
        for row in &mut all {
            if row.peer_id == old_peer_id {
                row.superseded_by = new_peer_id.to_string();
                changed = true;
                break;
            }
        }
        if !changed {
            return Err("not_found".into());
        }
        // 只贴指针，不删旧行也不折叠密钥：归并要人在界面上确认。
        self.save(&all)
    }
}

/// 新的在前 + 去重 + 封顶 8（SPEC §4.5）。空串一律丢掉，免得列表里长出空地址。
pub fn merge_endpoints(fresh: &[String], history: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(MAX_ENDPOINTS);
    for endpoint in fresh.iter().chain(history.iter()) {
        if !endpoint.is_empty() && !out.contains(endpoint) {
            out.push(endpoint.clone());
        }
        if out.len() >= MAX_ENDPOINTS {
            break;
        }
    }
    out
}
