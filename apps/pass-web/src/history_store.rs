//! 分条加密的本地操作历史（undo / redo）与安全快照存储。
//!
//! 每条历史/快照载荷单独加密存放在 `<data_dir>/history/<payload_id>.enc`，
//! 轻量索引随主库密文原子提交；旧的独立索引仅作为一次性迁移来源。
//! 增量只依赖一个完整恢复点。依赖关系保存在加密主库中，文件名不暴露记录之间的关系。

use aes_gcm::{
    aead::{Aead, AeadInPlace, KeyInit, Payload},
    Aes256Gcm, Nonce, Tag,
};
use pass_merge::v2::SyncPayload;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const HISTORY_INDEX_FILE: &str = "pass-web-history-index-v1.enc";
pub const HISTORY_DIR_NAME: &str = "history";
pub const MAX_UNDO_ENTRIES: usize = 100;
pub const MAX_SNAPSHOT_ENTRIES: usize = 20;
const DEFAULT_HISTORY_MAX_BYTES: u64 = 256 * 1024 * 1024;
const CHECKPOINT_INTERVAL: u8 = 20;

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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bases: BTreeMap<String, String>,
    /// 当前写入组的完整恢复点与已写条数。游标自身不保活任何文件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<(String, u8)>,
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
            bases: BTreeMap::new(),
            checkpoint: None,
        }
    }
}

impl HistoryIndex {
    fn direct_ids(&self) -> BTreeSet<String> {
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

    pub fn live_payload_ids(&self) -> BTreeSet<String> {
        let mut live = self.direct_ids();
        for (id, base) in &self.bases {
            if live.contains(id) {
                live.insert(base.clone());
            }
        }
        live
    }

    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.version, 1 | 2) || (self.version == 1 && !self.bases.is_empty()) {
            return Err("Web 历史索引版本不受支持".into());
        }
        let direct = self.direct_ids();
        for (id, base) in &self.bases {
            entry_file_name(base)?;
            if !direct.contains(id) || self.bases.contains_key(base) {
                return Err("历史增量依赖无效，拒绝回收历史文件".into());
            }
        }
        if let Some((base, count)) = &self.checkpoint {
            if !(1..=CHECKPOINT_INTERVAL).contains(count)
                || self.bases.contains_key(base)
                || !self.live_payload_ids().contains(base)
            {
                return Err("历史恢复点游标无效".into());
            }
        }
        Ok(())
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
        return Err("密文被截断".into());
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
        .map_err(|_| "密文认证失败".to_string())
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
    index.validate()?;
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

fn read_bytes(
    data_dir: &Path,
    key: &[u8; 32],
    payload_id: &str,
    aad: &[u8],
) -> Result<Vec<u8>, String> {
    let file_name = entry_file_name(payload_id)?;
    let path = entry_dir(data_dir).join(file_name);
    let raw = fs::read(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "文件缺失",
        std::io::ErrorKind::PermissionDenied => "没有文件读取权限",
        _ => "文件读取失败",
    })?;
    decrypt_with_aad(key, aad, &raw)
}

/// 仅认证完整恢复点并返回明文长度，避免为列表可用性检查额外分配一份完整明文。
/// 每次调用仍会从磁盘读取并完整执行 AES-GCM（高级加密标准-Galois/计数器模式）认证。
fn verify_len_with_aad(
    data_dir: &Path,
    key: &[u8; 32],
    payload_id: &str,
    aad: &[u8],
) -> Result<usize, String> {
    let file_name = entry_file_name(payload_id)?;
    let path = entry_dir(data_dir).join(file_name);
    let mut raw = fs::read(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "文件缺失",
        std::io::ErrorKind::PermissionDenied => "没有文件读取权限",
        _ => "文件读取失败",
    })?;
    if raw.len() < 28 {
        return Err("密文被截断".into());
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&raw[..12]);
    let tag_offset = raw.len() - 16;
    let mut tag_bytes = [0u8; 16];
    tag_bytes.copy_from_slice(&raw[tag_offset..]);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&nonce_bytes),
            aad,
            &mut raw[12..tag_offset],
            Tag::from_slice(&tag_bytes),
        )
        .map_err(|_| "密文认证失败".to_string())?;
    Ok(tag_offset - 12)
}

fn delta_aad(id: &str, base: &str) -> Vec<u8> {
    format!("pass.web.history-delta.v1:{id}:{base}").into_bytes()
}

/// 仅在打开列表时校验所需的密文。共享恢复点只读一次，结果只保留长度或错误。
pub fn unavailable<'a>(
    data_dir: &Path,
    key: &[u8; 32],
    index: &'a HistoryIndex,
    ids: impl Iterator<Item = &'a str>,
) -> BTreeMap<&'a str, String> {
    let started = std::time::Instant::now();
    let mut checkpoints = BTreeMap::new();
    let mut failures = BTreeMap::new();
    let ids = ids.collect::<BTreeSet<_>>();
    let base_ids = ids
        .iter()
        .map(|id| index.bases.get(*id).map_or(*id, String::as_str))
        .collect::<BTreeSet<_>>();
    let base_vec = base_ids.iter().copied().collect::<Vec<_>>();
    let worker_count = std::thread::available_parallelism()
        .map(|count| count.get().min(4).min(base_vec.len()))
        .unwrap_or(1);
    if worker_count <= 1 {
        for &base in &base_vec {
            checkpoints.insert(
                base,
                verify_len_with_aad(data_dir, key, base, &entry_aad(base)),
            );
        }
    } else {
        let chunk_size = base_vec.len().div_ceil(worker_count);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in base_vec.chunks(chunk_size) {
                handles.push(scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|&base| {
                            (
                                base,
                                verify_len_with_aad(data_dir, key, base, &entry_aad(base)),
                            )
                        })
                        .collect::<Vec<_>>()
                }));
            }
            for handle in handles {
                for (base, result) in handle.join().expect("历史恢复点校验线程异常") {
                    checkpoints.insert(base, result);
                }
            }
        });
    }
    for &id in &ids {
        let base = index.bases.get(id).map_or(id, String::as_str);
        let checked = checkpoints.get(base).expect("历史恢复点校验结果缺失");
        let reason = match checked {
            Err(error) => Some(format!("完整恢复点{error}")),
            Ok(_) if id == base => None,
            Ok(len) => match read_bytes(data_dir, key, id, &delta_aad(id, base)) {
                Err(error) => Some(format!("增量{error}")),
                Ok(patch) if !crate::history_delta::valid_ranges(*len, &patch) => {
                    Some("增量区间无效".into())
                }
                Ok(_) => None,
            },
        };
        if let Some(reason) = reason {
            failures.insert(id, reason);
        }
    }
    eprintln!(
        "[Pass v{}] history_checked records={} checkpoints={} unavailable={} elapsed_ms={}",
        env!("CARGO_PKG_VERSION"),
        ids.len(),
        checkpoints.len(),
        failures.len(),
        started.elapsed().as_millis()
    );
    failures
}

pub fn read_payload(
    data_dir: &Path,
    key: &[u8; 32],
    index: &HistoryIndex,
    payload_id: &str,
) -> Result<SyncPayload, String> {
    let plain = if let Some(base) = index.bases.get(payload_id) {
        let patch = read_bytes(data_dir, key, payload_id, &delta_aad(payload_id, base))
            .map_err(|e| format!("读取历史增量失败：{e}"))?;
        let original = read_bytes(data_dir, key, base, &entry_aad(base))
            .map_err(|e| format!("读取历史完整恢复点失败：{e}"))?;
        crate::history_delta::apply(&original, &patch).ok_or("历史增量区间无效")?
    } else {
        read_bytes(data_dir, key, payload_id, &entry_aad(payload_id))
            .map_err(|e| format!("读取历史完整恢复点失败：{e}"))?
    };
    serde_json::from_slice(&plain).map_err(|e| format!("解析 Web 历史快照失败：{e}"))
}

/// 只在首次成功写入增量时升级索引，旧程序将拒绝加载新版索引，避免误删间接引用。
pub fn write_history(
    data_dir: &Path,
    key: &[u8; 32],
    index: &mut HistoryIndex,
    payload: &SyncPayload,
) -> Result<String, String> {
    let id = Uuid::new_v4().to_string();
    let started = std::time::Instant::now();
    let mut profile = crate::WriteProfile::start();
    let raw = serde_json::to_vec(payload).map_err(|e| format!("序列化 Web 历史快照失败：{e}"))?;
    profile.mark("history_serialize");
    let mut delta = None;
    if let Some((base, count)) = &index.checkpoint {
        if *count < CHECKPOINT_INTERVAL {
            match read_bytes(data_dir, key, base, &entry_aad(base)) {
                Ok(original) => {
                    profile.mark("checkpoint_read_decrypt");
                    // 库大幅缩小时释放过大的旧基准，避免单个增量长期占用整个预算。
                    if original.len() <= raw.len() + raw.len() / 2 {
                        if let Some(patch) = crate::history_delta::encode(&original, &raw) {
                            if (original.len() + patch.len() + 56) as u64 <= disk_budget() {
                                delta = Some((base.clone(), count + 1, patch));
                            }
                        }
                    }
                }
                Err(error) => eprintln!(
                    "[Pass v{}] history_checkpoint_unavailable: {error}，改写独立恢复点",
                    env!("CARGO_PKG_VERSION")
                ),
            }
        }
    }
    profile.mark("encode");
    let (aad, bytes) = match &delta {
        Some((base, _, patch)) => (delta_aad(&id, base), patch),
        None => (entry_aad(&id), &raw),
    };
    let encrypted = encrypt_with_aad(key, &aad, bytes)?;
    profile.mark("history_encrypt");
    crate::write_private_atomic(&entry_dir(data_dir), &entry_file_name(&id)?, &encrypted)?;
    profile.mark("history_replace");
    profile.log("history");
    #[cfg(test)]
    crate::history_tests::interrupt(if delta.is_some() { "delta" } else { "full" });
    eprintln!(
        "[Pass v{}] history_staged kind={} full_bytes={} stored_bytes={} elapsed_ms={}",
        env!("CARGO_PKG_VERSION"),
        if delta.is_some() { "delta" } else { "full" },
        raw.len(),
        encrypted.len(),
        started.elapsed().as_millis()
    );
    if let Some((base, count, _)) = delta {
        index.version = 2;
        index.bases.insert(id.clone(), base.clone());
        index.checkpoint = Some((base, count));
    } else {
        index.checkpoint = Some((id.clone(), 1));
    }
    Ok(id)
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
            #[cfg(test)]
            crate::history_tests::interrupt("collecting");
        }
    }
}

fn disk_budget() -> u64 {
    std::env::var("PASS_WEB_HISTORY_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_HISTORY_MAX_BYTES)
}

/// 共享基准只计一次，按直接引用的数量判断是否只剩最后一个可恢复状态。
pub fn enforce_disk_budget(data_dir: &Path, index: &mut HistoryIndex) -> Result<(), String> {
    prune(data_dir, index, disk_budget())
}

pub(super) fn prune(data_dir: &Path, index: &mut HistoryIndex, maximum: u64) -> Result<(), String> {
    let mut evicted = 0;
    let mut sizes = BTreeMap::new();
    // Windows 的目录枚举已带文件大小。只在本次核算中复用，缺项和链接仍按原路径核实。
    #[cfg(windows)]
    if let Ok(entries) = fs::read_dir(entry_dir(data_dir)) {
        let live = index.live_payload_ids();
        for entry in entries.flatten() {
            let filename = entry.file_name();
            let Some(id) = filename.to_str().and_then(|name| name.strip_suffix(".enc")) else {
                continue;
            };
            if live.contains(id) {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        sizes.insert(id.to_owned(), Ok(meta.len()));
                    }
                }
            }
        }
    }
    loop {
        let direct = index.direct_ids();
        index.bases.retain(|id, _| direct.contains(id));
        let live = index.live_payload_ids();
        let mut bytes = 0_u64;
        for id in &live {
            let name = entry_file_name(id)?;
            let size = sizes.entry(id.clone()).or_insert_with(|| {
                match fs::metadata(entry_dir(data_dir).join(name)) {
                    Ok(meta) => Ok(meta.len()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
                    Err(e) => Err(format!("无法核算历史文件大小：{e}")),
                }
            });
            bytes = bytes.saturating_add(size.clone()?);
        }
        if bytes <= maximum || direct.len() <= 1 {
            if index
                .checkpoint
                .as_ref()
                .is_some_and(|(id, _)| !live.contains(id))
            {
                index.checkpoint = None;
            }
            if evicted > 0 || bytes > maximum {
                eprintln!(
                    "[Pass v{}] history_budget evicted={evicted} bytes={bytes} maximum={maximum} files={}",
                    env!("CARGO_PKG_VERSION"),live.len()
                );
            }
            break;
        }
        evicted += 1;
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
    index.validate()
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
    let payload_id = write_history(data_dir, key, index, payload)?;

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

#[cfg(test)]
mod performance_tests {
    use super::*;
    use crate::{normalize_order_state, PasswordAccount, Vault};
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    fn current_rss_kib() -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
    }

    struct RssSampler {
        baseline_kib: Option<u64>,
        peak_kib: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    // 性能测试失败时也清理临时目录，避免 100k 账号基线遗留数百 MB 合成数据。
    struct TempHistoryDir(PathBuf);

    impl Drop for TempHistoryDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl RssSampler {
        fn start() -> Self {
            let baseline_kib = current_rss_kib();
            let peak_kib = Arc::new(AtomicU64::new(baseline_kib.unwrap_or_default()));
            let stop = Arc::new(AtomicBool::new(false));
            let worker_peak = Arc::clone(&peak_kib);
            let worker_stop = Arc::clone(&stop);
            let worker = thread::spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    if let Some(rss) = current_rss_kib() {
                        worker_peak.fetch_max(rss, Ordering::Relaxed);
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            });
            Self {
                baseline_kib,
                peak_kib,
                stop,
                worker: Some(worker),
            }
        }

        fn finish(mut self) -> Option<(u64, u64)> {
            if let Some(rss) = current_rss_kib() {
                self.peak_kib.fetch_max(rss, Ordering::Relaxed);
            }
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take()?.join().ok()?;
            let baseline = self.baseline_kib?;
            let peak = self.peak_kib.load(Ordering::Relaxed);
            Some((peak, peak.saturating_sub(baseline)))
        }
    }

    fn percentile(samples: &[u128], percentile: usize) -> u128 {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let index = (sorted.len() * percentile).div_ceil(100).saturating_sub(1);
        sorted[index.min(sorted.len() - 1)]
    }

    fn history_directory_bytes(path: &Path) -> u64 {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter_map(|path| fs::metadata(path).ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum()
    }

    fn install_synthetic_history(vault: &mut Vault) -> (usize, usize) {
        let payload = vault.payload();
        let base_raw = serde_json::to_vec(&payload).unwrap();
        let mut changed = payload;
        changed.accounts[0].note.push_str("history-probe");
        let changed_raw = serde_json::to_vec(&changed).unwrap();
        let patch = crate::history_delta::encode(&base_raw, &changed_raw)
            .expect("合成历史增量应小于完整载荷");
        let key = vault.key.as_deref().expect("测试保险库应已解锁");
        let history_dir = entry_dir(&vault.dir);
        if history_dir.exists() {
            fs::remove_dir_all(&history_dir).unwrap();
        }
        fs::create_dir_all(&history_dir).unwrap();

        let mut index = HistoryIndex {
            version: 2,
            ..HistoryIndex::default()
        };
        let mut payload_ids = Vec::with_capacity(100);
        let mut bases = BTreeSet::new();
        for group in 0..5 {
            let base_id = Uuid::new_v4().to_string();
            bases.insert(base_id.clone());
            let base_cipher = encrypt_with_aad(key, &entry_aad(&base_id), &base_raw).unwrap();
            fs::write(
                history_dir.join(entry_file_name(&base_id).unwrap()),
                base_cipher,
            )
            .unwrap();

            for offset in 0..20 {
                let id = if offset == 0 {
                    base_id.clone()
                } else {
                    Uuid::new_v4().to_string()
                };
                if offset > 0 {
                    let encrypted =
                        encrypt_with_aad(key, &delta_aad(&id, &base_id), &patch).unwrap();
                    fs::write(history_dir.join(entry_file_name(&id).unwrap()), encrypted).unwrap();
                    index.bases.insert(id.clone(), base_id.clone());
                }
                let sequence = group * 20 + offset;
                index.undo.push(HistoryEntryMeta {
                    id: Uuid::new_v4().to_string(),
                    title: format!("合成历史 {sequence}"),
                    created_at_ms: sequence as i64,
                    payload_id: id.clone(),
                });
                payload_ids.push(id);
            }
        }

        for (sequence, payload_id) in payload_ids.iter().enumerate().skip(80).take(20) {
            index.snapshots.push(SnapshotEntryMeta {
                id: Uuid::new_v4().to_string(),
                created_at_ms: sequence as i64,
                reason: "合成快照".into(),
                accounts: vault.data.accounts.len(),
                folders: 0,
                passkeys: 0,
                payload_id: payload_id.clone(),
            });
        }
        let history_checkpoint_count = bases.len();
        let snapshot_checkpoint_count = index
            .snapshots
            .iter()
            .map(|snapshot| {
                index
                    .bases
                    .get(snapshot.effective_payload_id())
                    .map_or(snapshot.effective_payload_id(), String::as_str)
            })
            .collect::<BTreeSet<_>>()
            .len();
        vault.history_index = index;
        (history_checkpoint_count, snapshot_checkpoint_count)
    }

    #[test]
    #[ignore = "手动运行 1k/10k/100k 账号满历史可用性扫描性能基线"]
    fn history_availability_scan_full_history_baseline() {
        for account_count in [1_000usize, 10_000, 100_000] {
            let dir = std::env::temp_dir().join(format!(
                "pass-web-history-scan-benchmark-{}",
                Uuid::new_v4()
            ));
            let _cleanup = TempHistoryDir(dir.clone());
            let mut vault = Vault::open(dir.clone()).unwrap();
            vault.data.accounts = (0..account_count)
                .map(|index| PasswordAccount {
                    record_id: Some(format!("synthetic-{index}")),
                    account_id: format!("account-{index}"),
                    sites: vec![format!("site-{index}.invalid")],
                    username: format!("user-{index}"),
                    password: "synthetic-only-password".into(),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                    password_updated_at_ms: 100,
                    ..Default::default()
                })
                .collect();
            normalize_order_state(&mut vault.data);
            vault.save().unwrap();
            let (history_checkpoints, snapshot_checkpoints) = install_synthetic_history(&mut vault);
            assert_eq!(vault.history_index.undo.len(), 100);
            assert_eq!(vault.history_index.snapshots.len(), 20);
            assert_eq!(history_checkpoints, 5);
            assert_eq!(snapshot_checkpoints, 1);
            let history_bytes = history_directory_bytes(&entry_dir(&dir));

            let mut history_samples = Vec::with_capacity(7);
            let mut snapshot_samples = Vec::with_capacity(7);
            let mut history_rss = Vec::new();
            let mut snapshot_rss = Vec::new();
            for round in 0..8 {
                for (command, samples, rss_samples) in [
                    (
                        "get_operation_history",
                        &mut history_samples,
                        &mut history_rss,
                    ),
                    (
                        "list_local_snapshots",
                        &mut snapshot_samples,
                        &mut snapshot_rss,
                    ),
                ] {
                    let sampler = RssSampler::start();
                    let started = Instant::now();
                    let result =
                        crate::run_local_command(&mut vault, command, serde_json::json!({}))
                            .unwrap();
                    let elapsed_us = started.elapsed().as_micros();
                    let sample_count = if command == "get_operation_history" {
                        100
                    } else {
                        20
                    };
                    assert_eq!(result.as_array().unwrap().len(), sample_count);
                    if round > 0 {
                        samples.push(elapsed_us);
                        if let Some((peak_kib, delta_kib)) = sampler.finish() {
                            rss_samples.push((peak_kib, delta_kib));
                        }
                    } else {
                        let _ = sampler.finish();
                    }
                }
            }

            let max_history_rss = history_rss.iter().map(|sample| sample.1).max();
            let max_snapshot_rss = snapshot_rss.iter().map(|sample| sample.1).max();
            let peak_history_rss = history_rss.iter().map(|sample| sample.0).max();
            let peak_snapshot_rss = snapshot_rss.iter().map(|sample| sample.0).max();
            println!(
                "HISTORY_AVAILABILITY_BASELINE accounts={account_count} undo_records=100 snapshots=20 history_records=100 history_checkpoints_per_scan={history_checkpoints} snapshot_records=20 snapshot_checkpoints_per_scan={snapshot_checkpoints} history_p50_us={} history_p95_us={} snapshots_p50_us={} snapshots_p95_us={} history_sampled_peak_rss_kib={} history_sampled_peak_rss_delta_kib={} snapshots_sampled_peak_rss_kib={} snapshots_sampled_peak_rss_delta_kib={} history_directory_bytes={history_bytes}",
                percentile(&history_samples, 50),
                percentile(&history_samples, 95),
                percentile(&snapshot_samples, 50),
                percentile(&snapshot_samples, 95),
                peak_history_rss.map_or_else(|| "unavailable".into(), |value| value.to_string()),
                max_history_rss.map_or_else(|| "unavailable".into(), |value| value.to_string()),
                peak_snapshot_rss.map_or_else(|| "unavailable".into(), |value| value.to_string()),
                max_snapshot_rss.map_or_else(|| "unavailable".into(), |value| value.to_string()),
            );
        }
    }
}
