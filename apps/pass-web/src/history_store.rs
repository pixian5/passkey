//! 分条加密的本地操作历史（undo / redo）与安全快照存储。
//!
//! 每条历史/快照载荷单独加密存放在 `<data_dir>/history/<payload_id>.enc`，
//! 轻量索引随主库密文原子提交；旧的独立索引仅作为一次性迁移来源。
//! 这样单次写入只需加密 1 份快照，常驻内存也不持有 120 份完整历史。

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use pass_merge::v2::SyncPayload;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const HISTORY_INDEX_FILE: &str = "pass-web-history-index-v1.enc";
pub const HISTORY_DIR_NAME: &str = "history";
pub const MAX_UNDO_ENTRIES: usize = 100;
pub const MAX_SNAPSHOT_ENTRIES: usize = 20;
const DEFAULT_HISTORY_MAX_BYTES: u64 = 256 * 1024 * 1024;

const HISTORY_INDEX_AAD: &[u8] = b"pass.web.history-index.v1";
const HISTORY_ENTRY_AAD_PREFIX: &str = "pass.web.history-entry.v1:";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntryMeta {
    pub id: String,
    pub title: String,
    pub created_at_ms: i64,
    #[serde(default)]
    pub payload_id: String,
}

impl HistoryEntryMeta {
    pub fn effective_payload_id(&self) -> &str {
        if self.payload_id.is_empty() {
            &self.id
        } else {
            &self.payload_id
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotEntryMeta {
    pub id: String,
    pub created_at_ms: i64,
    pub reason: String,
    pub accounts: usize,
    pub folders: usize,
    pub passkeys: usize,
    #[serde(default)]
    pub payload_id: String,
}

impl SnapshotEntryMeta {
    pub fn effective_payload_id(&self) -> &str {
        if self.payload_id.is_empty() {
            &self.id
        } else {
            &self.payload_id
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryIndex {
    #[serde(default = "default_index_version")]
    pub version: u8,
    #[serde(default)]
    pub undo: Vec<HistoryEntryMeta>,
    #[serde(default)]
    pub redo: Vec<HistoryEntryMeta>,
    #[serde(default)]
    pub snapshots: Vec<SnapshotEntryMeta>,
}

fn default_index_version() -> u8 {
    1
}

impl Default for HistoryIndex {
    fn default() -> Self {
        Self {
            version: 1,
            undo: Vec::new(),
            redo: Vec::new(),
            snapshots: Vec::new(),
        }
    }
}

impl HistoryIndex {
    pub fn live_payload_ids(&self) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        for entry in &self.undo {
            ids.insert(entry.effective_payload_id().to_string());
        }
        for entry in &self.redo {
            ids.insert(entry.effective_payload_id().to_string());
        }
        for entry in &self.snapshots {
            ids.insert(entry.effective_payload_id().to_string());
        }
        ids
    }
}

fn encrypt_with_aad(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let mut out = nonce.to_vec();
    out.extend(
        cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad })
            .map_err(|_| "加密 Web 历史数据失败".to_string())?,
    );
    Ok(out)
}

fn decrypt_with_aad(key: &[u8; 32], aad: &[u8], raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() < 28 {
        return Err("Web 历史密文损坏".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher
        .decrypt(
            Nonce::from_slice(&raw[..12]),
            Payload {
                msg: &raw[12..],
                aad,
            },
        )
        .map_err(|_| "Web 历史解密失败".to_string())
}

fn entry_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(HISTORY_DIR_NAME)
}

fn entry_file_name(payload_id: &str) -> Result<String, String> {
    if payload_id.is_empty()
        || payload_id.contains('/')
        || payload_id.contains('\\')
        || payload_id.contains("..")
    {
        return Err("历史载荷标识无效".into());
    }
    Ok(format!("{payload_id}.enc"))
}

fn entry_aad(payload_id: &str) -> Vec<u8> {
    format!("{HISTORY_ENTRY_AAD_PREFIX}{payload_id}").into_bytes()
}

pub fn load_index(data_dir: &Path, key: &[u8; 32]) -> Result<HistoryIndex, String> {
    let path = data_dir.join(HISTORY_INDEX_FILE);
    if !path.exists() {
        return Ok(HistoryIndex::default());
    }
    let raw = fs::read(&path).map_err(|e| format!("读取 Web 历史索引失败：{e}"))?;
    let plain = decrypt_with_aad(key, HISTORY_INDEX_AAD, &raw)?;
    let index: HistoryIndex =
        serde_json::from_slice(&plain).map_err(|e| format!("解析 Web 历史索引失败：{e}"))?;
    if index.version != 1 {
        return Err("Web 历史索引版本不受支持".into());
    }
    Ok(index)
}

#[cfg(test)]
pub fn save_index(data_dir: &Path, key: &[u8; 32], index: &HistoryIndex) -> Result<(), String> {
    let raw = serde_json::to_vec(index).map_err(|e| format!("序列化 Web 历史索引失败：{e}"))?;
    let encrypted = encrypt_with_aad(key, HISTORY_INDEX_AAD, &raw)?;
    crate::write_private_atomic(data_dir, HISTORY_INDEX_FILE, &encrypted)
}

pub fn write_payload(
    data_dir: &Path,
    key: &[u8; 32],
    payload_id: &str,
    payload: &SyncPayload,
) -> Result<(), String> {
    let dir = entry_dir(data_dir);
    let file_name = entry_file_name(payload_id)?;
    let raw = serde_json::to_vec(payload).map_err(|e| format!("序列化 Web 历史快照失败：{e}"))?;
    let encrypted = encrypt_with_aad(key, &entry_aad(payload_id), &raw)?;
    crate::write_private_atomic(&dir, &file_name, &encrypted)
}

pub fn read_payload(
    data_dir: &Path,
    key: &[u8; 32],
    payload_id: &str,
) -> Result<SyncPayload, String> {
    let file_name = entry_file_name(payload_id)?;
    let path = entry_dir(data_dir).join(file_name);
    let raw = fs::read(&path).map_err(|e| format!("读取 Web 历史快照失败：{e}"))?;
    let plain = decrypt_with_aad(key, &entry_aad(payload_id), &raw)?;
    serde_json::from_slice(&plain).map_err(|e| format!("解析 Web 历史快照失败：{e}"))
}

/// 只在主库及内嵌索引成功提交后回收，崩溃留下的未引用文件也能在重启后清理。
pub fn gc_unreferenced_files(data_dir: &Path, index: &HistoryIndex) {
    let live = index.live_payload_ids();
    let dir = entry_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("enc") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if !live.contains(id) {
            if let Err(error) = fs::remove_file(&path) {
                eprintln!(
                    "[Pass v{}] history_gc_deferred: {error}",
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
    }
}

/// 提交前按总字节预算淘汰最旧引用，至少保留最近一次变更的恢复点。
pub fn enforce_disk_budget(data_dir: &Path, index: &mut HistoryIndex) {
    let maximum = std::env::var("PASS_WEB_HISTORY_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_HISTORY_MAX_BYTES);
    loop {
        let live = index.live_payload_ids();
        let bytes: u64 = live
            .iter()
            .filter_map(|id| entry_file_name(id).ok())
            .filter_map(|name| fs::metadata(entry_dir(data_dir).join(name)).ok())
            .map(|meta| meta.len())
            .sum();
        if bytes <= maximum || live.len() <= 1 {
            break;
        }
        let oldest = index
            .undo
            .iter()
            .chain(index.redo.iter())
            .map(|entry| (entry.created_at_ms, entry.effective_payload_id()))
            .chain(
                index
                    .snapshots
                    .iter()
                    .map(|entry| (entry.created_at_ms, entry.effective_payload_id())),
            )
            .min_by_key(|(time, _)| *time)
            .map(|(_, id)| id.to_string());
        let Some(oldest) = oldest else {
            break;
        };
        index
            .undo
            .retain(|entry| entry.effective_payload_id() != oldest);
        index
            .redo
            .retain(|entry| entry.effective_payload_id() != oldest);
        index
            .snapshots
            .retain(|entry| entry.effective_payload_id() != oldest);
    }
}

pub fn visible_counts(payload: &SyncPayload) -> (usize, usize, usize) {
    let accounts = payload
        .accounts
        .iter()
        .filter(|a| !a.is_deleted && !a.is_permanently_deleted)
        .count();
    let folders = payload
        .folders
        .iter()
        .filter(|f| !f.is_deleted && !f.is_permanently_deleted)
        .count();
    let passkeys = payload
        .passkeys
        .iter()
        .filter(|p| !p.is_deleted && !p.is_permanently_deleted)
        .count();
    (accounts, folders, passkeys)
}

/// 预写变更前的加密载荷，只调整候选索引；发布索引和回收由主库提交统一负责。
pub fn record_begin(
    data_dir: &Path,
    key: &[u8; 32],
    index: &mut HistoryIndex,
    title: &str,
    created_at_ms: i64,
    payload: &SyncPayload,
) -> Result<(), String> {
    let payload_id = Uuid::new_v4().to_string();
    write_payload(data_dir, key, &payload_id, payload)?;

    index.redo.clear();

    let (accounts, folders, passkeys) = visible_counts(payload);
    index.snapshots.push(SnapshotEntryMeta {
        id: Uuid::new_v4().to_string(),
        created_at_ms,
        reason: title.to_string(),
        accounts,
        folders,
        passkeys,
        payload_id: payload_id.clone(),
    });
    index
        .snapshots
        .sort_by_key(|item| std::cmp::Reverse(item.created_at_ms));
    while index.snapshots.len() > MAX_SNAPSHOT_ENTRIES {
        index.snapshots.pop();
    }

    index.undo.push(HistoryEntryMeta {
        id: Uuid::new_v4().to_string(),
        title: title.to_string(),
        created_at_ms,
        payload_id,
    });
    while index.undo.len() > MAX_UNDO_ENTRIES {
        index.undo.remove(0);
    }
    Ok(())
}
