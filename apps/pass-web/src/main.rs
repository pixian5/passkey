mod vault_files;
use vault_files::*;
mod history_recovery;
use history_recovery::*;
mod sync_engine;
use sync_engine::*;
mod user_routes;
use user_routes::*;
mod static_assets;
use static_assets::*;
mod history_delta;
mod history_store;
mod write_profile;
use write_profile::WriteProfile;
#[cfg(test)]
mod history_tests;
mod http_security;
mod web_auth;

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use fs2::FileExt;
use history_store::{HistoryEntryMeta, HistoryIndex, SnapshotEntryMeta};
use http_security::{
    max_body_bytes_from_env, security_middleware, HttpSecurityConfig, UnlockThrottle,
};
use pass_csvio::{browser_csv_to_account_drafts, build_csv, host_from_site_value};
use pass_merge::v2::{
    evaluate_sync_safety, mark_folder_membership, normalize_all_regular_order,
    normalize_folder_regular_order, normalize_folder_regular_orders, permanently_delete_account,
    permanently_delete_folder, restore_account_fields, set_account_pinned, soft_delete_account,
    stamp_changed_field_clocks, sync_alias_groups, Folder, Passkey, PasswordAccount,
    SyncOperationReport, SyncPayload, SyncSafetyStatus,
};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use reqwest::blocking::Client;
use reqwest::header::{
    HeaderMap as ReqwestHeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, ETAG, IF_MATCH,
    IF_NONE_MATCH,
};
use reqwest::StatusCode as ReqwestStatusCode;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Seek, SeekFrom, Write},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

const KEY_FILE: &str = "pass-web-vault-key-v1";
const KEY_WRAPPER_FILE: &str = "pass-web-vault-key-wrapper-v1.json";
const LOCK_TRANSACTION_FILE: &str = "pass-web-lock-transaction-v1.json";
const LOCK_TRANSACTION_VAULT_FILE: &str = ".pass-web-lock-transaction-vault.enc";
const LOCK_TRANSACTION_CREDENTIAL_FILE: &str = ".pass-web-lock-transaction-credential";
const INSTANCE_LOCK_FILE: &str = "pass-web-instance.lock";
const VAULT_FILE: &str = "pass-web-vault-v1.enc";
const VAULT_KEY_WRAP_AAD: &[u8] = b"pass.web.vault-key-wrapper.v1";
const FIXED_FOLDER_ID: &str = pass_merge::v2::FIXED_NEW_ACCOUNT_FOLDER_ID;
const FIXED_FOLDER_NAME: &str = pass_merge::v2::FIXED_NEW_ACCOUNT_FOLDER_NAME;
const LOCK_PBKDF2_ITERS: u32 = 310_000;
const SYNC_OUTBOX_MAX_ATTEMPTS: u32 = 12;
const SYNC_OUTBOX_BASE_DELAY_MS: i64 = 5_000;
const SYNC_OUTBOX_MAX_DELAY_MS: i64 = 60 * 60 * 1_000;
const DEFAULT_SYNC_SERVER_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    default_vault: Option<VaultRuntime>,
    auth: Option<Arc<web_auth::WebAuth>>,
    tenants: Arc<Mutex<BTreeMap<String, VaultRuntime>>>,
    data_root: PathBuf,
    auth_token: String,
    static_dir: PathBuf,
}

#[derive(Clone)]
struct VaultRuntime {
    vault: Arc<Mutex<Vault>>,
    unlock_throttle: Arc<UnlockThrottle>,
    /// 串行处理昂贵的解锁验证，防止并发请求同时绕过失败退避。
    unlock_gate: Arc<Mutex<()>>,
    _instance_guard: Arc<InstanceGuard>,
}

impl VaultRuntime {
    fn open(dir: PathBuf) -> Result<Self, String> {
        let instance_guard = Arc::new(acquire_instance_guard(&dir)?);
        Ok(Self {
            vault: Arc::new(Mutex::new(Vault::open(dir)?)),
            unlock_throttle: Arc::new(UnlockThrottle::new()),
            unlock_gate: Arc::new(Mutex::new(())),
            _instance_guard: instance_guard,
        })
    }
}

impl AppState {
    fn runtime(&self, headers: &HeaderMap) -> Result<VaultRuntime, String> {
        if let Some(auth) = &self.auth {
            let (user, _) = auth.resolve(headers, true)?;
            let mut tenants = self.tenants.lock().map_err(|_| "租户状态不可用")?;
            if let Some(runtime) = tenants.get(&user.id) {
                return Ok(runtime.clone());
            }
            // 目录只取自服务端验证过的用户 UUID，任何客户端路径或租户标识都不能覆盖它。
            let runtime = VaultRuntime::open(self.data_root.join("tenants").join(&user.id))?;
            tenants.insert(user.id, runtime.clone());
            Ok(runtime)
        } else if authorized(headers, &self.auth_token) {
            self.default_vault
                .clone()
                .ok_or_else(|| "保险库不可用".into())
        } else {
            Err("未授权，请登录或配置 Web 访问令牌".into())
        }
    }
}

struct InstanceGuard {
    _file: fs::File,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HistoryItem {
    id: String,
    title: String,
    created_at_ms: i64,
    payload: SyncPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LocalSnapshot {
    id: String,
    created_at_ms: i64,
    reason: String,
    payload: SyncPayload,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalSnapshotSummary {
    id: String,
    unavailable_reason: Option<String>,
    created_at_ms: i64,
    reason: String,
    accounts: usize,
    folders: usize,
    passkeys: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncOutboxItem {
    source_key: String,
    payload: SyncPayload,
    #[serde(default = "default_sync_mode")]
    mode: String,
    payload_sha256: String,
    expected_etag: Option<String>,
    #[serde(default)]
    expected_revision: Option<i64>,
    idempotency_key: String,
    sync_session_id: String,
    operation_id: String,
    created_at_ms: i64,
    attempts: u32,
    next_retry_at_ms: i64,
    last_error: String,
    #[serde(default = "default_sync_outbox_status")]
    status: String,
}

fn default_sync_outbox_status() -> String {
    "pendingRetry".into()
}

fn default_sync_mode() -> String {
    "merge".into()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncOutboxSummary {
    source_key: String,
    mode: String,
    created_at_ms: i64,
    attempts: u32,
    next_retry_at_ms: i64,
    last_error: String,
    status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct VaultData {
    device_name: String,
    accounts: Vec<PasswordAccount>,
    folders: Vec<Folder>,
    passkeys: Vec<Passkey>,
    #[serde(default)]
    all_regular_account_ids: Vec<String>,
    #[serde(default)]
    all_regular_order_updated_at_ms: i64,
    #[serde(default)]
    all_regular_order_updated_device_name: String,
    #[serde(default)]
    folder_order_ids: Vec<String>,
    #[serde(default)]
    folder_order_updated_at_ms: i64,
    #[serde(default)]
    folder_order_updated_device_name: String,
    ui_prefs: Value,
    sync_settings: Value,
    /// 旧版单文件内嵌历史仅用于向分条加密存储迁移，新保存时为空且不再序列化。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    undo: Vec<HistoryItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    redo: Vec<HistoryItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    snapshots: Vec<LocalSnapshot>,
    #[serde(default)]
    sync_outbox: Vec<SyncOutboxItem>,
    #[serde(default)]
    lock: WebLockData,
    #[serde(default)]
    business_revision: i64,
    /// 轻量历史索引随主库同一次加密、原子替换，避免双文件提交不一致。
    #[serde(default)]
    history_index: Option<HistoryIndex>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebLockData {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    salt_b64: String,
    #[serde(default)]
    verifier_b64: String,
    #[serde(default = "default_lock_iterations")]
    iterations: u32,
    #[serde(default = "default_idle_lock_minutes")]
    idle_lock_minutes: u32,
    #[serde(default)]
    lock_policy: String,
    #[serde(default)]
    prefer_biometrics: bool,
    #[serde(default = "default_background_lock_delay")]
    background_lock_delay_seconds: u32,
}

/// Bootstrap metadata intentionally contains no vault data or raw vault key.
/// It lets a restarted process authenticate and unwrap the vault key before
/// reading the encrypted vault file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultKeyWrapper {
    version: u8,
    salt_b64: String,
    verifier_b64: String,
    nonce_b64: String,
    ciphertext_b64: String,
    iterations: u32,
    #[serde(default = "default_idle_lock_minutes")]
    idle_lock_minutes: u32,
    #[serde(default = "default_lock_policy")]
    lock_policy: String,
    #[serde(default)]
    prefer_biometrics: bool,
    #[serde(default = "default_background_lock_delay")]
    background_lock_delay_seconds: u32,
}

fn default_lock_policy() -> String {
    "onceUntilQuit".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockTransaction {
    version: u8,
    wrapped: bool,
    vault_sha256: String,
    credential_sha256: String,
}

impl Default for WebLockData {
    fn default() -> Self {
        Self {
            enabled: false,
            salt_b64: String::new(),
            verifier_b64: String::new(),
            iterations: default_lock_iterations(),
            idle_lock_minutes: default_idle_lock_minutes(),
            lock_policy: "onceUntilQuit".into(),
            prefer_biometrics: false,
            background_lock_delay_seconds: default_background_lock_delay(),
        }
    }
}

fn default_lock_iterations() -> u32 {
    LOCK_PBKDF2_ITERS
}
fn default_idle_lock_minutes() -> u32 {
    5
}
fn default_background_lock_delay() -> u32 {
    60
}

#[derive(Clone)]
struct StagedHistoryBegin {
    title: String,
    created_at_ms: i64,
    payload: Arc<SyncPayload>,
}

#[derive(Clone)]
struct Vault {
    dir: PathBuf,
    data: VaultData,
    key: Option<Zeroizing<[u8; 32]>>,
    key_wrapper: Option<VaultKeyWrapper>,
    history_index: HistoryIndex,
    staged_history: Vec<StagedHistoryBegin>,
    locked: bool,
    last_activity_ms: i64,
    persist_enabled: bool,
    /// Network commands run on a detached clone.  They may update the clone
    /// in memory while pulling/pushing, but must never write the vault file
    /// until the owning thread has performed its final compare-and-swap.
    defer_persist: bool,
    /// 本地命令期间以业务集合为版本依据，设置保存不使账号表单失效。
    revision_basis: Option<(i64, Arc<SyncPayload>)>,
    /// 任意持久化或锁状态变化都会递增，拒绝锁外密码计算返回的过期结果。
    state_epoch: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountInput {
    sites: Vec<String>,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    totp_secret: String,
    #[serde(default)]
    recovery_codes: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppStateOutput {
    device_name: String,
    active_accounts: Vec<PasswordAccount>,
    deleted_accounts: Vec<PasswordAccount>,
    folders: Vec<Folder>,
    passkeys: Vec<Passkey>,
    all_regular_account_ids: Vec<String>,
    #[serde(default)]
    business_revision: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UndoStatus {
    title: String,
    created_at_ms: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HistorySummary {
    id: String,
    unavailable_reason: Option<String>,
    restore_available: bool,
    title: String,
    created_at_ms: i64,
    stack: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn safe_export_target(
    root: &FsPath,
    requested: Option<&str>,
    default_name: &str,
) -> Result<PathBuf, String> {
    let root = fs::canonicalize(root).map_err(|e| format!("解析导出目录失败：{e}"))?;
    let value = requested.map(str::trim).filter(|value| !value.is_empty());
    let candidate = match value {
        None => root.join(default_name),
        Some(raw) => {
            let raw_path = FsPath::new(raw);
            if raw_path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err("导出路径不能包含 ..".into());
            }
            if raw_path.is_absolute() {
                if !raw_path.starts_with(&root) {
                    return Err("导出路径必须位于应用数据目录内".into());
                }
                raw_path.to_path_buf()
            } else {
                root.join(raw_path)
            }
        }
    };
    let target = if candidate.exists() && candidate.is_dir() {
        candidate.join(default_name)
    } else {
        candidate
    };
    let parent = target
        .parent()
        .ok_or_else(|| "导出路径缺少父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("创建导出目录失败：{e}"))?;
    let canonical_parent =
        fs::canonicalize(parent).map_err(|e| format!("解析导出目录失败：{e}"))?;
    if !canonical_parent.starts_with(&root) {
        return Err("导出路径必须位于应用数据目录内".into());
    }
    Ok(canonical_parent.join(
        target
            .file_name()
            .ok_or_else(|| "导出文件名无效".to_string())?,
    ))
}

fn ensure_fixed_folder(data: &mut VaultData) {
    if data.device_name.trim().is_empty() {
        data.device_name = "PassWeb".into();
    }
    if !data
        .folders
        .iter()
        .any(|f| f.id.eq_ignore_ascii_case(FIXED_FOLDER_ID))
    {
        data.folders.insert(
            0,
            Folder {
                id: FIXED_FOLDER_ID.into(),
                name: FIXED_FOLDER_NAME.into(),
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
                ..Default::default()
            },
        );
    }
}

fn normalize_order_state(data: &mut VaultData) {
    data.all_regular_account_ids =
        normalize_all_regular_order(&data.all_regular_account_ids, &data.accounts);
    data.folders =
        normalize_folder_regular_orders(std::mem::take(&mut data.folders), &data.accounts);
    let (folders, order) = pass_merge::v2::apply_folder_order(
        std::mem::take(&mut data.folders),
        &data.folder_order_ids,
    );
    data.folders = folders;
    data.folder_order_ids = order;
}

fn move_account_to_order_top(ids: &mut Vec<String>, account_id: &str) {
    let key = account_id.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    ids.retain(|id| !id.eq_ignore_ascii_case(&key));
    ids.insert(0, key);
}

fn move_account_to_folder_top(
    folders: &mut [Folder],
    folder_id: &str,
    account_id: &str,
    now: i64,
    device: &str,
) {
    if let Some(folder) = folders
        .iter_mut()
        .find(|folder| folder.id.eq_ignore_ascii_case(folder_id))
        .filter(|folder| !folder.is_deleted && !folder.is_permanently_deleted)
    {
        move_account_to_order_top(&mut folder.regular_account_ids, account_id);
        folder.regular_order_updated_at_ms = now;
        folder.regular_order_updated_device_name = device.to_string();
    }
}

fn move_accounts_to_folder_top(
    folders: &mut [Folder],
    folder_id: &str,
    account_ids: &[String],
    now: i64,
    device: &str,
) {
    // The primitive inserts one ID at the top, so apply IDs in reverse order.
    for account_id in account_ids.iter().rev() {
        move_account_to_folder_top(folders, folder_id, account_id, now, device);
    }
}

fn mark_account_permanently_deleted(account: &mut PasswordAccount, now: i64, device: &str) {
    let _ = permanently_delete_account(account, now, device);
}

impl Vault {
    fn open(dir: PathBuf) -> Result<Self, String> {
        private_dir_result(&dir)?;
        recover_lock_transaction(&dir)?;
        clean_interrupted_writes(&dir);
        clean_interrupted_writes(&dir.join(history_store::HISTORY_DIR_NAME));
        let path = dir.join(VAULT_FILE);
        if let Some(wrapper) = read_key_wrapper(&dir)? {
            if !path.exists() {
                return Err("Web vault 密钥已包装但密文文件不存在".into());
            }
            return Ok(Self {
                dir,
                data: VaultData::default(),
                key: None,
                key_wrapper: Some(wrapper),
                history_index: HistoryIndex::default(),
                staged_history: Vec::new(),
                locked: true,
                last_activity_ms: now_ms(),
                persist_enabled: true,
                defer_persist: false,
                revision_basis: None,
                state_epoch: 0,
            });
        }
        let key = Zeroizing::new(load_or_create_raw_key(&dir)?);
        let mut data = if path.exists() {
            load_data(&dir, &key)?
        } else {
            VaultData::default()
        };
        backup_before_history_migration(&dir, &data)?;
        let needs_index_commit = data.history_index.is_none();
        let mut history_index = load_history_index(&dir, &key, &data)?;
        let migrated_history =
            migrate_legacy_inline_history(&dir, &key, &mut data, &mut history_index)?;
        let was_enabled = data.lock.enabled && !data.lock.verifier_b64.trim().is_empty();
        let mut vault = Self {
            dir,
            data,
            key: Some(key),
            key_wrapper: None,
            history_index,
            staged_history: Vec::new(),
            locked: was_enabled,
            last_activity_ms: now_ms(),
            persist_enabled: true,
            defer_persist: false,
            revision_basis: None,
            state_epoch: 0,
        };
        ensure_fixed_folder(&mut vault.data);
        normalize_order_state(&mut vault.data);
        if !path.exists() || migrated_history || needs_index_commit {
            if path.exists() {
                vault.revision_basis =
                    Some((vault.data.business_revision, Arc::new(vault.payload())));
            }
            vault.save()?;
            vault.revision_basis = None;
        }
        history_store::gc_unreferenced_files(&vault.dir, &vault.history_index);
        Ok(vault)
    }
    fn save(&mut self) -> Result<(), String> {
        self.save_with_guard(None)
    }
    fn save_with_guard(&mut self, expected_revision: Option<i64>) -> Result<(), String> {
        if !self.persist_enabled || self.defer_persist {
            return Ok(());
        }
        if let Some(expected) = expected_revision {
            if self.data.business_revision != expected {
                return Err(format!(
                    "LOCAL_CHANGED: 本地业务版本已变化（期望 {expected}，实际 {}），请重新加载",
                    self.data.business_revision
                ));
            }
        }
        let mut profile = WriteProfile::start();
        // 本地写入前比较修改前快照，只为实际变化的附加字段写入字段时钟。
        // 同步合并结果若已经携带另一台设备的时钟，则保留来源时钟。
        if let Some(before) = self
            .staged_history
            .first()
            .map(|item| item.payload.as_ref())
            .or_else(|| {
                self.revision_basis
                    .as_ref()
                    .map(|(_, payload)| payload.as_ref())
            })
        {
            let mut after = self.payload();
            stamp_changed_field_clocks(before, &mut after, now_ms(), &self.data.device_name);
            self.data.replace_payload(after);
        }
        let next_revision = match &self.revision_basis {
            Some((revision, payload)) => revision + i64::from(!self.data.matches_payload(payload)),
            None => self.data.business_revision + 1,
        };
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| "应用已锁定，无法写入 Web vault".to_string())?;
        profile.mark("revision");
        let mut next_index = self.history_index.clone();
        for item in &self.staged_history {
            history_store::record_begin(
                &self.dir,
                key,
                &mut next_index,
                &item.title,
                item.created_at_ms,
                &item.payload,
            )?;
        }
        profile.mark("history");
        history_store::enforce_disk_budget(&self.dir, &mut next_index)?;
        profile.mark("budget");
        // 调用方独占保险库，只临时交换待提交的两个字段，失败时原样放回。
        let previous_revision = std::mem::replace(&mut self.data.business_revision, next_revision);
        let previous_index = self.data.history_index.replace(next_index.clone());
        profile.mark("prepare");
        if let Err(error) = save_data(&self.dir, key, &self.data) {
            self.data.business_revision = previous_revision;
            self.data.history_index = previous_index;
            return Err(error);
        }
        profile.mark("commit");
        #[cfg(test)]
        history_tests::interrupt("committed");
        // 主库原子替换成功后才能发布新索引、清空暂存和回收旧载荷。
        self.history_index = next_index;
        self.staged_history.clear();
        self.state_epoch = self.state_epoch.wrapping_add(1);
        profile.mark("publish");
        history_store::gc_unreferenced_files(&self.dir, &self.history_index);
        profile.mark("gc");
        profile.log("save");
        Ok(())
    }
    fn commit_lock_configuration(&mut self, password: Option<&str>) -> Result<(), String> {
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| "应用已锁定，无法更新 Web vault 密钥保护".to_string())?;
        let wrapper = password
            .map(|value| wrap_vault_key_with_policy(value, key, &self.data.lock))
            .transpose()?;
        if let Some(wrapper) = &wrapper {
            protect_history_migration_backups(&self.dir, key, wrapper)?;
        }
        prepare_lock_transaction(&self.dir, key, &self.data, wrapper.as_ref())?;
        recover_lock_transaction(&self.dir)?;
        self.key_wrapper = wrapper;
        self.state_epoch = self.state_epoch.wrapping_add(1);
        Ok(())
    }
    fn is_locked(&self) -> bool {
        self.key.is_none() || (self.data.lock.enabled && self.locked)
    }
    fn lock_and_clear_memory(&mut self) {
        if let Some(wrapper) = self.key_wrapper.as_mut() {
            if !self.data.lock.lock_policy.trim().is_empty() {
                wrapper.lock_policy = self.data.lock.lock_policy.clone();
                wrapper.idle_lock_minutes = self.data.lock.idle_lock_minutes.clamp(1, 60);
                wrapper.prefer_biometrics = self.data.lock.prefer_biometrics;
                wrapper.background_lock_delay_seconds =
                    self.data.lock.background_lock_delay_seconds.clamp(0, 3600);
            }
            // 锁定后立即清除内存中的数据密钥、解密后的业务数据和历史索引。
            self.key = None;
            self.data = VaultData::default();
            self.history_index = HistoryIndex::default();
            self.staged_history.clear();
        }
        self.locked = true;
        self.state_epoch = self.state_epoch.wrapping_add(1);
    }
    fn protect_key(&mut self, password: &str) -> Result<(), String> {
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| "应用已锁定，无法保护 Web vault 密钥".to_string())?;
        let wrapper = wrap_vault_key_with_policy(password, key, &self.data.lock)?;
        protect_history_migration_backups(&self.dir, key, &wrapper)?;
        write_key_wrapper(&self.dir, &wrapper)?;
        let raw_path = self.dir.join(KEY_FILE);
        if raw_path.exists() {
            fs::remove_file(&raw_path).map_err(|e| format!("删除明文 Web vault 密钥失败：{e}"))?;
            sync_dir_durable(&self.dir, " Web vault 密钥迁移")?;
        }
        self.key_wrapper = Some(wrapper);
        self.state_epoch = self.state_epoch.wrapping_add(1);
        Ok(())
    }
    fn apply_unlocked_state(
        &mut self,
        key: Zeroizing<[u8; 32]>,
        mut data: VaultData,
        mut history_index: HistoryIndex,
    ) -> Result<(), String> {
        backup_before_history_migration(&self.dir, &data)?;
        let needs_index_commit = data.history_index.is_none();
        let migrated =
            migrate_legacy_inline_history(&self.dir, &key, &mut data, &mut history_index)?;
        ensure_fixed_folder(&mut data);
        normalize_order_state(&mut data);
        if migrated || needs_index_commit {
            history_store::enforce_disk_budget(&self.dir, &mut history_index)?;
            data.history_index = Some(history_index.clone());
            save_data(&self.dir, &key, &data)?;
        }
        self.key = Some(key);
        self.data = data;
        self.history_index = history_index;
        self.staged_history.clear();
        self.locked = false;
        self.state_epoch = self.state_epoch.wrapping_add(1);
        // 成功认证本身就是新活动，不能先用解锁前的旧时间再次触发超时锁定。
        self.last_activity_ms = now_ms();
        history_store::gc_unreferenced_files(&self.dir, &self.history_index);
        Ok(())
    }
    fn unlock_with_password(&mut self, password: &str) -> Result<(), String> {
        if let Some(wrapper) = self.key_wrapper.clone() {
            let key = unwrap_vault_key(password, &wrapper)?;
            let data = load_data(&self.dir, &key)?;
            let history_index = load_history_index(&self.dir, &key, &data)?;
            return self.apply_unlocked_state(key, data, history_index);
        }
        let _ = verify_web_lock_password(&self.data.lock, password)?;
        self.protect_key(password)?;
        self.locked = false;
        self.last_activity_ms = now_ms();
        Ok(())
    }
    fn payload(&self) -> SyncPayload {
        SyncPayload {
            accounts: self.data.accounts.clone(),
            folders: self.data.folders.clone(),
            passkeys: self.data.passkeys.clone(),
            all_regular_account_ids: self.data.all_regular_account_ids.clone(),
            all_regular_order_updated_at_ms: self.data.all_regular_order_updated_at_ms,
            all_regular_order_updated_device_name: self
                .data
                .all_regular_order_updated_device_name
                .clone(),
            folder_order_ids: self.data.folder_order_ids.clone(),
            folder_order_updated_at_ms: self.data.folder_order_updated_at_ms,
            folder_order_updated_device_name: self.data.folder_order_updated_device_name.clone(),
        }
    }
    fn apply_payload(&mut self, payload: SyncPayload) {
        self.data.replace_payload(payload);
        ensure_fixed_folder(&mut self.data);
        normalize_order_state(&mut self.data);
    }
    fn maybe_lock(&mut self) {
        if !self.data.lock.enabled || self.locked {
            return;
        }
        if self.data.lock.lock_policy == "idleTimeout"
            && self.data.lock.idle_lock_minutes > 0
            && now_ms().saturating_sub(self.last_activity_ms)
                >= i64::from(self.data.lock.idle_lock_minutes) * 60_000
        {
            self.lock_and_clear_memory();
        }
    }
    fn touch(&mut self) {
        self.maybe_lock();
        if !self.locked {
            self.last_activity_ms = now_ms();
        }
    }
    fn lock_public_state(&mut self) -> Value {
        if self.key.is_none() {
            let (idle_lock_minutes, lock_policy, prefer_biometrics, background_lock_delay_seconds) =
                if let Some(wrapper) = &self.key_wrapper {
                    (
                        wrapper.idle_lock_minutes.clamp(1, 60),
                        if wrapper.lock_policy.trim().is_empty() {
                            default_lock_policy()
                        } else {
                            wrapper.lock_policy.clone()
                        },
                        wrapper.prefer_biometrics,
                        wrapper.background_lock_delay_seconds.clamp(0, 3600),
                    )
                } else {
                    (5, default_lock_policy(), false, 60)
                };
            return json!({
                "enabled": true,
                "locked": true,
                "idleLockMinutes": idle_lock_minutes,
                "hasPassword": true,
                "lockPolicy": lock_policy,
                "preferBiometrics": prefer_biometrics,
                "backgroundLockDelaySeconds": background_lock_delay_seconds,
                "biometricReady": false
            });
        }
        self.maybe_lock();
        if self.key.is_none() {
            return self.lock_public_state();
        }
        json!({
            "enabled": self.data.lock.enabled,
            "locked": self.data.lock.enabled && self.locked,
            "idleLockMinutes": self.data.lock.idle_lock_minutes,
            "hasPassword": self.data.lock.enabled && !self.data.lock.verifier_b64.is_empty(),
            "lockPolicy": if self.data.lock.lock_policy.is_empty() { "onceUntilQuit" } else { &self.data.lock.lock_policy },
            "preferBiometrics": self.data.lock.prefer_biometrics,
            "backgroundLockDelaySeconds": self.data.lock.background_lock_delay_seconds,
            "biometricReady": false
        })
    }
    fn begin(&mut self, title: &str) {
        // 本地命令通常先记历史再修改，复用回滚副本。若已修改过或是联网工作副本，按当前状态另存。
        let payload = match &self.revision_basis {
            Some((_, original)) if self.data.matches_payload(original) => Arc::clone(original),
            _ => Arc::new(self.payload()),
        };
        self.staged_history.push(StagedHistoryBegin {
            title: title.into(),
            created_at_ms: now_ms(),
            payload,
        });
    }
}

impl VaultData {
    // 原样交换业务数据，不像导入那样调整排序，以便失败时精确还原整个回滚副本。
    fn replace_payload(&mut self, mut payload: SyncPayload) -> SyncPayload {
        use std::mem::swap;
        let SyncPayload {
            accounts,
            folders,
            passkeys,
            all_regular_account_ids,
            all_regular_order_updated_at_ms,
            all_regular_order_updated_device_name,
            folder_order_ids,
            folder_order_updated_at_ms,
            folder_order_updated_device_name,
        } = &mut payload;
        swap(&mut self.accounts, accounts);
        swap(&mut self.folders, folders);
        swap(&mut self.passkeys, passkeys);
        swap(&mut self.all_regular_account_ids, all_regular_account_ids);
        swap(
            &mut self.all_regular_order_updated_at_ms,
            all_regular_order_updated_at_ms,
        );
        swap(
            &mut self.all_regular_order_updated_device_name,
            all_regular_order_updated_device_name,
        );
        swap(&mut self.folder_order_ids, folder_order_ids);
        swap(
            &mut self.folder_order_updated_at_ms,
            folder_order_updated_at_ms,
        );
        swap(
            &mut self.folder_order_updated_device_name,
            folder_order_updated_device_name,
        );
        payload
    }

    fn matches_payload(&self, payload: &SyncPayload) -> bool {
        self.accounts == payload.accounts
            && self.folders == payload.folders
            && self.passkeys == payload.passkeys
            && self.all_regular_account_ids == payload.all_regular_account_ids
            && self.all_regular_order_updated_at_ms == payload.all_regular_order_updated_at_ms
            && self.all_regular_order_updated_device_name
                == payload.all_regular_order_updated_device_name
            && self.folder_order_ids == payload.folder_order_ids
            && self.folder_order_updated_at_ms == payload.folder_order_updated_at_ms
            && self.folder_order_updated_device_name == payload.folder_order_updated_device_name
    }
}

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| format!("参数 {key} 无效：{e}"))
}
fn account_key(a: &PasswordAccount) -> String {
    a.record_id
        .clone()
        .or(a.id.clone())
        .unwrap_or_else(|| a.account_id.clone())
}
fn normalize_sites(sites: Vec<String>) -> Vec<String> {
    sites
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}
fn account_mut<'a>(
    accounts: &'a mut [PasswordAccount],
    id: &str,
) -> Option<&'a mut PasswordAccount> {
    accounts
        .iter_mut()
        .find(|a| account_key(a).eq_ignore_ascii_case(id) || a.account_id.eq_ignore_ascii_case(id))
}

fn app_state(v: &VaultData) -> AppStateOutput {
    AppStateOutput {
        device_name: v.device_name.clone(),
        active_accounts: v
            .accounts
            .iter()
            .filter(|a| !a.is_deleted && !a.is_permanently_deleted)
            .cloned()
            .collect(),
        deleted_accounts: v
            .accounts
            .iter()
            .filter(|a| a.is_deleted && !a.is_permanently_deleted)
            .cloned()
            .collect(),
        folders: v.folders.clone(),
        passkeys: v.passkeys.clone(),
        all_regular_account_ids: v.all_regular_account_ids.clone(),
        business_revision: v.business_revision,
    }
}

fn extract_payload(value: Value) -> Result<SyncPayload, String> {
    let payload = value.get("payload").cloned().unwrap_or(value);
    serde_json::from_value(payload).map_err(|e| format!("解析同步 payload 失败：{e}"))
}

fn parse_remote_sync_payload(
    body: Option<&[u8]>,
    encryption_key: &str,
    previous_key: &str,
    device_name: &str,
) -> Result<Option<SyncPayload>, String> {
    body.map(|body| decrypt_sync_document_with_fallback(body, encryption_key, previous_key))
        .transpose()?
        .map(extract_payload)
        .map(|result| result.map(|payload| canonicalize_sync_aliases(payload, device_name)))
        .transpose()
}

fn bundle_document(v: &Vault) -> Value {
    json!({
        "schema": "pass.sync.bundle.v2",
        "exportedAtMs": now_ms(),
        "source": {"app":"pass-web", "platform":"linux", "deviceName":v.data.device_name, "formatVersion":2},
        "payload": v.payload(),
    })
}

fn sync_bundle_document(v: &Vault, payload: &SyncPayload) -> Value {
    json!({
        "schema": "pass.sync.bundle.v2",
        "exportedAtMs": now_ms(),
        "source": {"app":"pass-web", "platform":"linux", "deviceName":v.data.device_name, "formatVersion":2},
        "payload": payload,
    })
}

fn full_csv(v: &Vault) -> String {
    let headers = [
        "account_id",
        "sites",
        "username",
        "password",
        "totp_secret",
        "recovery_codes",
        "note",
        "created_at_ms",
        "updated_at_ms",
        "is_deleted",
    ];
    let rows = v
        .data
        .accounts
        .iter()
        .map(|a| {
            vec![
                a.account_id.clone(),
                a.sites.join(";"),
                a.username.clone(),
                a.password.clone(),
                a.totp_secret.clone(),
                a.recovery_codes.clone(),
                a.note.clone(),
                a.created_at_ms.to_string(),
                a.updated_at_ms.to_string(),
                a.is_deleted.to_string(),
            ]
        })
        .collect::<Vec<_>>();
    build_csv(&headers, &rows)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderRuleResult {
    folder: Folder,
    matched_count: usize,
    added_count: usize,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderDuplicateGroup {
    id: String,
    site_aliases: Vec<String>,
    username: String,
    accounts: Vec<PasswordAccount>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeduplicateResult {
    deleted_count: usize,
    kept_count: usize,
    group_count: usize,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TotpImportResult {
    created: usize,
    updated: usize,
    skipped: usize,
}

fn imported_accounts_from_csv(text: &str) -> Result<Vec<PasswordAccount>, String> {
    let drafts = browser_csv_to_account_drafts(text)?;
    if drafts.is_empty() {
        return Err("CSV 中没有可导入的账号".into());
    }
    let timestamp = now_ms();
    let mut output = Vec::with_capacity(drafts.len());
    for draft in drafts {
        let site = draft
            .sites
            .first()
            .cloned()
            .or_else(|| host_from_site_value(&draft.note))
            .unwrap_or_default();
        if site.is_empty() {
            continue;
        }
        let id = Uuid::new_v4().to_string();
        output.push(PasswordAccount {
            record_id: Some(id.clone()),
            id: Some(id),
            account_id: format!("{site}-{timestamp}-{}", draft.username),
            canonical_site: site.clone(),
            username_at_create: draft.username.clone(),
            sites: draft.sites.clone(),
            username: draft.username,
            password: draft.password,
            note: draft.note,
            totp_secret: draft.totp_secret,
            created_at_ms: timestamp,
            updated_at_ms: timestamp,
            username_updated_at_ms: timestamp,
            password_updated_at_ms: timestamp,
            note_updated_at_ms: timestamp,
            totp_updated_at_ms: timestamp,
            created_device_name: "Web CSV 导入".into(),
            last_operated_device_name: "Web CSV 导入".into(),
            username_updated_device_name: "Web CSV 导入".into(),
            password_updated_device_name: "Web CSV 导入".into(),
            note_updated_device_name: "Web CSV 导入".into(),
            totp_updated_device_name: "Web CSV 导入".into(),
            ..Default::default()
        });
    }
    if output.is_empty() {
        return Err("CSV 中没有可导入的账号".into());
    }
    Ok(output)
}

fn merge_imported_accounts(
    existing: &[PasswordAccount],
    imported: &[PasswordAccount],
) -> Vec<PasswordAccount> {
    let mut merged = pass_merge::v2::merge_sync_payloads(
        SyncPayload {
            accounts: existing.to_vec(),
            ..Default::default()
        },
        SyncPayload {
            accounts: imported.to_vec(),
            ..Default::default()
        },
    )
    .accounts;
    for account in &mut merged {
        if account.last_operated_device_name.trim().is_empty() {
            account.last_operated_device_name = "Web CSV 导入".into();
        }
    }
    merged
}

fn folder_site_match(account: &PasswordAccount, rules: &[String]) -> bool {
    let aliases = account
        .sites
        .iter()
        .chain(std::iter::once(&account.canonical_site))
        .map(|v| v.to_ascii_lowercase())
        .collect::<Vec<_>>();
    rules.iter().any(|rule| {
        let normalized = rule.to_ascii_lowercase();
        aliases
            .iter()
            .any(|site| site == &normalized || site.ends_with(&format!(".{normalized}")))
    })
}

fn normalize_rules(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .flat_map(|value| {
            value
                .split([',', '，', '\n'])
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .map(|value| {
            value
                .trim()
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .to_ascii_lowercase()
        })
        .filter(|value| !value.is_empty())
        .collect()
}

fn account_matches_id(account: &PasswordAccount, id: &str) -> bool {
    account_key(account).eq_ignore_ascii_case(id.trim())
        || account.account_id.eq_ignore_ascii_case(id.trim())
}

fn duplicate_groups(accounts: &[PasswordAccount], folder_id: &str) -> Vec<FolderDuplicateGroup> {
    let mut grouped: BTreeMap<String, Vec<PasswordAccount>> = BTreeMap::new();
    for account in accounts.iter().filter(|a| {
        !a.is_deleted
            && !a.is_permanently_deleted
            && a.folder_ids
                .iter()
                .any(|id| id.eq_ignore_ascii_case(folder_id))
    }) {
        let mut sites = account.sites.clone();
        sites.push(account.canonical_site.clone());
        sites.sort();
        sites.dedup();
        let key = format!(
            "{}|{}",
            sites.join("|").to_ascii_lowercase(),
            account.username.trim().to_ascii_lowercase()
        );
        grouped.entry(key).or_default().push(account.clone());
    }
    grouped
        .into_values()
        .filter(|accounts| accounts.len() > 1)
        .map(|mut accounts| {
            accounts.sort_by_key(|item| std::cmp::Reverse(item.updated_at_ms));
            let mut aliases = accounts
                .iter()
                .flat_map(|account| account.sites.clone())
                .collect::<Vec<_>>();
            aliases.sort();
            aliases.dedup();
            FolderDuplicateGroup {
                id: Uuid::new_v4().to_string(),
                site_aliases: aliases,
                username: accounts
                    .first()
                    .map(|a| a.username.clone())
                    .unwrap_or_default(),
                accounts,
            }
        })
        .collect()
}

fn check_editor_revision(v: &Vault, args: &Value) -> Result<(), String> {
    if let Some(value) = args.get("expectedRevision") {
        let expected = value
            .as_i64()
            .filter(|value| *value >= 0)
            .ok_or("期望业务版本无效")?;
        if expected != v.data.business_revision {
            return Err(format!(
                "LOCAL_CHANGED: 记录已被其他页面修改（期望 {expected}，实际 {}），当前输入已保留，请关闭后重新打开",
                v.data.business_revision
            ));
        }
    }
    Ok(())
}

fn validate_account_folder_ids(folders: &[Folder], ids: &[String]) -> Result<(), String> {
    if ids.iter().any(|id| {
        !folders.iter().any(|folder| {
            !folder.is_deleted
                && !folder.is_permanently_deleted
                && folder.id.eq_ignore_ascii_case(id)
        })
    }) {
        return Err("包含不存在或已删除的文件夹".into());
    }
    Ok(())
}

fn apply_account_folder_ids(v: &mut Vault, id: &str, ids: Vec<String>) -> Result<(), String> {
    let mut canonical = Vec::new();
    for id in ids {
        let folder = v
            .data
            .folders
            .iter()
            .find(|folder| {
                !folder.is_deleted
                    && !folder.is_permanently_deleted
                    && folder.id.eq_ignore_ascii_case(&id)
            })
            .ok_or("包含不存在或已删除的文件夹")?;
        if !canonical.contains(&folder.id) {
            canonical.push(folder.id.clone());
        }
    }
    let now = now_ms();
    let device = v.data.device_name.clone();
    let account = account_mut(&mut v.data.accounts, id).ok_or("未找到账号")?;
    let previous = account.folder_ids.clone();
    let added: Vec<_> = canonical
        .iter()
        .filter(|id| !previous.iter().any(|value| value.eq_ignore_ascii_case(id)))
        .cloned()
        .collect();
    let removed: Vec<_> = previous
        .iter()
        .filter(|id| !canonical.iter().any(|value| value.eq_ignore_ascii_case(id)))
        .cloned()
        .collect();
    account.folder_ids = canonical;
    account.folder_id = account.folder_ids.first().cloned();
    for folder in &added {
        mark_folder_membership(account, folder, false, now, &device);
    }
    for folder in removed {
        mark_folder_membership(account, &folder, true, now, &device);
    }
    account.updated_at_ms = now;
    account.last_operated_device_name = device.clone();
    for folder in added {
        move_account_to_folder_top(&mut v.data.folders, &folder, id, now, &device);
    }
    normalize_order_state(&mut v.data);
    Ok(())
}

fn is_read_only_local_command(command: &str, args: &Value) -> bool {
    match command {
        "health_check"
        | "get_lock_state"
        | "lock_touch"
        | "lock_biometric_available"
        | "lock_unlock_biometric"
        | "get_app_state"
        | "get_ui_prefs"
        | "get_provision_draft"
        | "get_ssh_credential"
        | "get_sync_settings"
        | "get_sync_outbox_status"
        | "get_undo_status"
        | "get_redo_status"
        | "get_operation_history"
        | "list_local_snapshots"
        | "get_folder_duplicate_groups"
        | "choose_export_directory"
        | "sync_key_id"
        | "generate_sync_encryption_key"
        | "merge_sync_payloads"
        | "export_csv"
        | "export_csv_to_path"
        | "export_browser_csv_cmd"
        | "export_sync_bundle"
        | "verify_sync_endpoint"
        | "detect_existing_sync_service"
        | "inspect_ssh_host_key_cmd"
        | "trust_ssh_host_key_cmd"
        | "provision_self_hosted_server" => true,
        "import_sync_bundle_text" => !args.get("apply").and_then(Value::as_bool).unwrap_or(false),
        _ => false,
    }
}

fn is_business_mutation_command(command: &str, args: &Value) -> bool {
    match command {
        "create_account"
        | "update_account"
        | "soft_delete_account"
        | "soft_delete_accounts"
        | "add_accounts_to_folders"
        | "set_account_folders"
        | "set_accounts_folders"
        | "set_accounts_pinned"
        | "restore_account"
        | "restore_all_deleted_accounts"
        | "hard_delete_account"
        | "hard_delete_all_deleted_accounts"
        | "create_folder"
        | "rename_folder"
        | "delete_folder"
        | "configure_folder_site_rules"
        | "deduplicate_folder"
        | "toggle_account_pin"
        | "reorder_accounts"
        | "reorder_folders"
        | "undo_last_operation"
        | "redo_last_operation"
        | "restore_local_snapshot"
        | "import_browser_csv_text"
        | "import_google_authenticator_totp" => true,
        "import_sync_bundle_text" => args.get("apply").and_then(Value::as_bool).unwrap_or(false),
        _ => false,
    }
}

fn run_local_command(v: &mut Vault, command: &str, args: Value) -> Result<Value, String> {
    // 超时锁定发生在回滚快照之前，失败命令不能把已清除的密钥与明文恢复回来。
    v.maybe_lock();
    if is_read_only_local_command(command, &args) {
        return do_command(v, command, args);
    }
    // 写命令只克隆当前活跃 VaultData（不含历史载荷），并在失败时完整回滚内存状态。
    let mut profile = WriteProfile::start();
    let mut prev_data = v.data.clone();
    let prev_history_index = v.history_index.clone();
    let prev_key = v.key.clone();
    let prev_wrapper = v.key_wrapper.clone();
    let prev_locked = v.locked;
    let prev_activity = v.last_activity_ms;
    let prev_basis = v.revision_basis.take();
    let prev_epoch = v.state_epoch;
    v.staged_history.clear();
    profile.mark("rollback_clone");
    let original = Arc::new(prev_data.replace_payload(SyncPayload::default()));
    v.revision_basis = Some((prev_data.business_revision, Arc::clone(&original)));
    profile.mark("basis");
    let result = do_command(v, command, args);
    v.revision_basis = prev_basis;
    match result {
        Ok(result) => {
            profile.mark("execute");
            profile.log("command");
            Ok(result)
        }
        Err(error) => {
            v.staged_history.clear();
            prev_data.replace_payload(Arc::unwrap_or_clone(original));
            v.data = prev_data;
            v.history_index = prev_history_index;
            v.key = prev_key;
            v.key_wrapper = prev_wrapper;
            v.locked = prev_locked;
            v.last_activity_ms = prev_activity;
            v.state_epoch = prev_epoch;
            Err(error)
        }
    }
}

fn do_command(v: &mut Vault, command: &str, args: Value) -> Result<Value, String> {
    v.maybe_lock();
    let lock_exempt = matches!(
        command,
        "health_check"
            | "get_lock_state"
            | "lock_enable"
            | "lock_unlock"
            | "lock_unlock_biometric"
            | "lock_biometric_available"
            | "lock_touch"
    );
    if v.is_locked() && !lock_exempt {
        return Err("应用已锁定，请先解锁".into());
    }
    if !lock_exempt {
        v.touch();
    }
    if is_business_mutation_command(command, &args) {
        check_editor_revision(v, &args)?;
    }
    match command {
        "health_check" => Ok(json!({
            "app": "pass-web",
            "surface": "docker-web",
            "mode": "headless-web",
            "rustBackend": "ok",
            "sharedCore": ["pass-merge", "pass-csvio"],
            "capabilities": {
                "nativeFilePicker": false,
                "sshProvision": false,
                "biometricUnlock": false,
                "webdavSync": true,
                "serverVersions": true,
                "folderDedup": true,
                "selfHostedSync": true,
                "localSnapshots": true,
                "syncSafetyEvaluation": true,
                "fieldLevelTimestamps": true,
                "relationTombstones": true,
                "domainAliasSync": true,
                "sharedWebUi": true
            },
            "featureParityTarget": [
                "account-crud",
                "folders",
                "recycle-bin",
                "undo-redo",
                "snapshots",
                "self-hosted-sync",
                "webdav-sync",
                "folder-order-sync"
            ]
        })),
        "get_lock_state" => Ok(v.lock_public_state()),
        "lock_touch" => {
            v.touch();
            Ok(json!(null))
        }
        "lock_biometric_available" => Ok(json!(false)),
        "lock_unlock_biometric" => Err("Web 版不支持 Touch ID/指纹解锁，请使用主密码".into()),
        "lock_enable" => {
            if v.key.is_none() {
                return Err("应用已锁定，请先解锁".into());
            }
            if v.data.lock.enabled {
                return Err("应用锁已启用，请先关闭后再设置新的主密码".into());
            }
            let password: String = arg(&args, "password")?;
            let confirm: String = arg(&args, "confirm")?;
            if password.is_empty() {
                return Err("请输入主密码".into());
            }
            if password != confirm {
                return Err("两次输入的主密码不一致".into());
            }
            let mut salt = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut salt);
            let key = derive_web_lock_key(&password, &salt, LOCK_PBKDF2_ITERS);
            v.data.lock = WebLockData {
                enabled: true,
                salt_b64: STANDARD.encode(salt),
                verifier_b64: STANDARD.encode(Sha256::digest(key)),
                iterations: LOCK_PBKDF2_ITERS,
                idle_lock_minutes: arg(&args, "idleLockMinutes").unwrap_or(5u32).clamp(1, 60),
                lock_policy: arg::<String>(&args, "lockPolicy").unwrap_or_else(|_| "onceUntilQuit".into()),
                prefer_biometrics: arg(&args, "preferBiometrics").unwrap_or(false),
                background_lock_delay_seconds: arg(&args, "backgroundLockDelaySeconds").unwrap_or(60u32).clamp(0, 3600),
            };
            v.locked = false;
            v.touch();
            v.commit_lock_configuration(Some(&password))?;
            Ok(v.lock_public_state())
        }
        "lock_change_password" => {
            let old_password: String = arg(&args, "oldPassword")?;
            let new_password: String = arg(&args, "newPassword")?;
            let confirm: String = arg(&args, "confirm")?;
            let _ = verify_web_lock_password(&v.data.lock, &old_password)?;
            if new_password.is_empty() {
                return Err("请输入新主密码".into());
            }
            if new_password != confirm {
                return Err("两次输入的新主密码不一致".into());
            }
            let mut salt = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut salt);
            let key = derive_web_lock_key(&new_password, &salt, LOCK_PBKDF2_ITERS);
            v.data.lock.salt_b64 = STANDARD.encode(salt);
            v.data.lock.verifier_b64 = STANDARD.encode(Sha256::digest(key));
            v.data.lock.iterations = LOCK_PBKDF2_ITERS;
            v.locked = false;
            v.touch();
            v.commit_lock_configuration(Some(&new_password))?;
            Ok(v.lock_public_state())
        }
        "lock_disable" => {
            let password: String = arg(&args, "password")?;
            let _ = verify_web_lock_password(&v.data.lock, &password)?;
            v.data.lock.enabled = false;
            v.locked = false;
            v.touch();
            v.commit_lock_configuration(None)?;
            Ok(v.lock_public_state())
        }
        "lock_unlock" => {
            let password: String = arg(&args, "password")?;
            v.unlock_with_password(&password)?;
            Ok(v.lock_public_state())
        }
        "lock_now" => {
            if !v.data.lock.enabled && v.key_wrapper.is_none() {
                return Ok(v.lock_public_state());
            }
            v.lock_and_clear_memory();
            Ok(v.lock_public_state())
        }
        "lock_save_preferences" => {
            if !v.data.lock.enabled {
                return Err("应用锁未启用".into());
            }
            let policy: String = arg(&args, "lockPolicy").unwrap_or_else(|_| "onceUntilQuit".into());
            if !matches!(policy.as_str(), "onceUntilQuit" | "idleTimeout" | "onBackground") {
                return Err("锁定策略无效".into());
            }
            v.data.lock.lock_policy = policy;
            v.data.lock.idle_lock_minutes = arg(&args, "idleLockMinutes").unwrap_or(5u32).clamp(1, 60);
            v.data.lock.prefer_biometrics = arg(&args, "preferBiometrics").unwrap_or(false);
            v.data.lock.background_lock_delay_seconds = arg(&args, "backgroundLockDelaySeconds").unwrap_or(60u32).clamp(0, 3600);
            if let Some(wrapper) = v.key_wrapper.as_mut() {
                wrapper.lock_policy = v.data.lock.lock_policy.clone();
                wrapper.idle_lock_minutes = v.data.lock.idle_lock_minutes;
                wrapper.prefer_biometrics = v.data.lock.prefer_biometrics;
                wrapper.background_lock_delay_seconds = v.data.lock.background_lock_delay_seconds;
                let updated = wrapper.clone();
                write_key_wrapper(&v.dir, &updated)?;
            }
            v.touch();
            v.save()?;
            Ok(v.lock_public_state())
        }
        "get_app_state" => Ok(serde_json::to_value(app_state(&v.data)).unwrap()),
        "get_ui_prefs" => Ok(if v.data.ui_prefs.is_null() {
            json!({})
        } else {
            v.data.ui_prefs.clone()
        }),
        "set_ui_prefs" => {
            let prefs: Value = arg(&args, "prefs")?;
            if v.data.ui_prefs == prefs { return Ok(json!(null)); }
            v.data.ui_prefs = prefs;
            v.save()?;
            Ok(json!(null))
        }
        "get_provision_draft" => Ok(v
            .data
            .ui_prefs
            .get("webProvisionDraft")
            .cloned()
            .unwrap_or_else(|| json!({}))),
        "save_provision_draft" => {
            let draft: Value = arg(&args, "draft")?;
            if !draft.is_object() {
                return Err("创建服务草稿格式无效".into());
            }
            if !v.data.ui_prefs.is_object() {
                v.data.ui_prefs = json!({});
            }
            v.data.ui_prefs["webProvisionDraft"] = draft;
            v.save()?;
            Ok(json!(null))
        }
        "get_ssh_credential" => {
            let server_url: String = arg(&args, "serverUrl")?;
            let host = Url::parse(server_url.trim())
                .ok()
                .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                .ok_or("服务器地址无效，无法读取 SSH 凭据")?;
            Ok(v
                .data
                .ui_prefs
                .get("webSshCredentials")
                .and_then(Value::as_object)
                .and_then(|items| items.get(&host))
                .cloned()
                .unwrap_or_else(|| json!({
                    "username": "root",
                    "port": 22,
                    "authMode": "privateKey",
                    "secret": "",
                    "privateKeyPassphrase": ""
                })))
        }
        "save_ssh_credential_cmd" => {
            let server_url: String = arg(&args, "serverUrl")?;
            let credential: Value = arg(&args, "credential")?;
            let host = Url::parse(server_url.trim())
                .ok()
                .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                .ok_or("服务器地址无效，无法保存 SSH 凭据")?;
            if !credential.is_object() {
                return Err("SSH 凭据格式无效".into());
            }
            if !v.data.ui_prefs.is_object() {
                v.data.ui_prefs = json!({});
            }
            if !v.data.ui_prefs["webSshCredentials"].is_object() {
                v.data.ui_prefs["webSshCredentials"] = json!({});
            }
            v.data.ui_prefs["webSshCredentials"][host] = credential;
            v.save()?;
            Ok(json!(null))
        }
        "verify_sync_endpoint" => {
            let endpoint: String = arg(&args, "endpoint")?;
            let base = sync_base_url(&endpoint)?;
            let response = http_client()?.get(format!("{base}/healthz")).send();
            Ok(json!(response.map(|item| item.status().is_success()).unwrap_or(false)))
        }
        "detect_existing_sync_service" => {
            let server_url: String = arg(&args, "serverUrl")?;
            let base = sync_base_url(&server_url)?;
            let health = http_client()?.get(format!("{base}/healthz")).send();
            let healthy = health
                .as_ref()
                .map(|response| response.status().is_success())
                .unwrap_or(false);
            let state_response = if healthy {
                http_client()?.get(format!("{base}/v2/sync/state")).send().ok()
            } else {
                None
            };
            let state_exists = state_response
                .as_ref()
                .map(|response| response.status().is_success() || response.status() == ReqwestStatusCode::UNAUTHORIZED)
                .unwrap_or(false);
            let exists = healthy || state_exists;
            let mut findings = Vec::new();
            if healthy { findings.push("healthz 可访问".to_string()); }
            if state_exists { findings.push("同步状态接口可访问".to_string()); }
            Ok(json!({
                "host": Url::parse(&base).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default(),
                "endpoint": base,
                "exists": exists,
                "findings": findings,
                "summary": if exists { "检测到服务器上已有 Pass 同步服务" } else { "未发现已安装的 Pass 同步服务" }
            }))
        }
        "inspect_ssh_host_key_cmd" | "trust_ssh_host_key_cmd" => {
            Err("Web 版无法读取或信任 SSH 主机指纹，请使用桌面版执行服务器创建".into())
        }
        "provision_self_hosted_server" => Err("Web 版无法直接执行 SSH 部署。请在 Ubuntu/Docker 上启动同步服务器，或使用桌面版的“创建服务”功能；Web 版已支持端点检测、同步设置和凭据草稿保存。".into()),
        "get_sync_settings" => Ok(if v.data.sync_settings.is_null() {
            json!({})
        } else {
            v.data.sync_settings.clone()
        }),
        "set_sync_settings" => {
            let settings: Value = arg(&args, "settings")?;
            if v.data.sync_settings == settings { return Ok(json!(null)); }
            v.data.sync_settings = settings;
            v.save()?;
            Ok(json!(null))
        }
        "get_sync_outbox_status" => Ok(serde_json::to_value(
            v.data.sync_outbox.iter().map(|item| SyncOutboxSummary {
                source_key: item.source_key.clone(),
                mode: item.mode.clone(),
                created_at_ms: item.created_at_ms,
                attempts: item.attempts,
                next_retry_at_ms: item.next_retry_at_ms,
                last_error: item.last_error.clone(),
                status: item.status.clone(),
            }).collect::<Vec<_>>(),
        ).map_err(|error| error.to_string())?),
        "clear_inactive_sync_outbox" => {
            let mut active = BTreeSet::new();
            if v.data.sync_settings.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                if let Some(base) = v.data.sync_settings.get("baseUrl").and_then(Value::as_str) {
                    if let Ok(key) = sync_outbox_source_key("server", base) { active.insert(key); }
                }
            }
            if v.data.ui_prefs.get("webdavEnabled").and_then(Value::as_bool).unwrap_or(false) {
                let base = v.data.ui_prefs.get("webdavBaseUrl").and_then(Value::as_str).unwrap_or("");
                let path = v.data.ui_prefs.get("webdavRemotePath").and_then(Value::as_str).unwrap_or("pass-sync-bundle-v2.json");
                if let Ok(url) = webdav_resource_url(base, path) {
                    if let Ok(key) = sync_outbox_source_key("webdav", &url) { active.insert(key); }
                }
            }
            let original = v.data.sync_outbox.len();
            v.data.sync_outbox.retain(|item| active.contains(&item.source_key));
            let removed = original.saturating_sub(v.data.sync_outbox.len());
            if removed > 0 { v.save()?; }
            Ok(json!(removed))
        }
        "set_device_name" => {
            let name: String = arg(&args, "deviceName")?;
            if name.trim().is_empty() {
                return Err("设备名不能为空".into());
            }
            if v.data.device_name == name.trim() { return Ok(json!(null)); }
            v.begin("修改设备名");
            v.data.device_name = name.trim().into();
            v.save()?;
            Ok(json!(null))
        }
        "get_undo_status" => Ok(serde_json::to_value(v.history_index.undo.last().map(|x| UndoStatus {
            title: x.title.clone(),
            created_at_ms: x.created_at_ms,
        }))
        .unwrap()),
        "get_redo_status" => Ok(serde_json::to_value(v.history_index.redo.last().map(|x| UndoStatus {
            title: x.title.clone(),
            created_at_ms: x.created_at_ms,
        }))
        .unwrap()),
        "get_operation_history" => {
            let index = &v.history_index;
            let key = v.key.as_ref().ok_or("应用已锁定")?;
            let issues = history_store::unavailable(&v.dir, key, index,
                index.undo.iter().chain(&index.redo).map(HistoryEntryMeta::effective_payload_id));
            let rows = [("undo", &index.undo), ("redo", &index.redo)].into_iter()
                .flat_map(|(stack, entries)| entries.iter().rev().map(move |entry| (stack, entry)))
                .map(|(stack, entry)| HistorySummary {
                    id: entry.id.clone(),
                    unavailable_reason: issues.get(entry.effective_payload_id()).cloned(),
                    restore_available: !issues.contains_key(entry.effective_payload_id()),
                    title: entry.title.clone(),
                    created_at_ms: entry.created_at_ms,
                    stack: stack.into(),
                }).collect::<Vec<_>>();
            Ok(json!(rows))
        }
        "list_local_snapshots" => {
            let key = v.key.as_ref().ok_or("应用已锁定")?;
            let issues = history_store::unavailable(&v.dir, key, &v.history_index,
                v.history_index.snapshots.iter().map(SnapshotEntryMeta::effective_payload_id));
            Ok(json!(v.history_index
                .snapshots
                .iter()
                .map(|snapshot| LocalSnapshotSummary {
                    id: snapshot.id.clone(),
                    unavailable_reason: issues.get(snapshot.effective_payload_id()).cloned(),
                    created_at_ms: snapshot.created_at_ms,
                    reason: snapshot.reason.clone(),
                    accounts: snapshot.accounts,
                    folders: snapshot.folders,
                    passkeys: snapshot.passkeys,
                })
                .collect::<Vec<_>>()))
        }
        "restore_local_snapshot" => {
            // 整组快照都损坏时，可显式选择更早的历史。只接受当前索引中的记录标识。
            let index = &v.history_index;
            let (payload_id, restore_label, backup_title) = match (args.get("snapshotId"), args.get("historyId")) {
                (Some(Value::String(id)), None) => (
                    index.snapshots.iter()
                        .find(|s| s.id == *id).map(SnapshotEntryMeta::effective_payload_id)
                        .ok_or("未找到本地安全快照")?,
                    "本地安全快照",
                    "恢复本地安全快照前自动备份",
                ),
                (None, Some(Value::String(id))) => (
                    index.undo.iter().chain(&index.redo)
                        .find(|s| s.id == *id).map(HistoryEntryMeta::effective_payload_id)
                        .ok_or("操作历史已变化，请重新打开列表")?,
                    "操作历史记录",
                    "恢复操作历史前自动备份",
                ),
                _ => return Err("请选择一条快照或操作历史".into()),
            };
            let key = v
                .key
                .as_ref()
                .ok_or_else(|| format!("应用已锁定，无法读取{restore_label}"))?;
            let payload = history_store::read_payload(&v.dir, key, index, payload_id)?;
            let (accounts, folders, passkeys) = history_store::visible_counts(&payload);
            v.begin(backup_title);
            v.apply_payload(payload);
            v.save()?;
            Ok(json!({
                "message": format!("已恢复{restore_label}：账号 {accounts}，文件夹 {folders}，通行密钥 {passkeys}")
            }))
        }
        "undo_last_operation" => {
            let key = v
                .key
                .as_ref()
                .cloned()
                .ok_or_else(|| "应用已锁定，无法执行撤销".to_string())?;
            let current = v.payload();
            let mut chosen: Option<(HistoryEntryMeta, SyncPayload)> = None;
            while let Some(entry) = v.history_index.undo.pop() {
                let payload =
                    history_store::read_payload(&v.dir, &key, &v.history_index, entry.effective_payload_id())?;
                if payload == current {
                    continue;
                }
                chosen = Some((entry, payload));
                break;
            }
            let (entry, target_payload) = chosen.ok_or("没有可撤销的本地操作")?;
            let current_payload_id = history_store::write_history(&v.dir, &key, &mut v.history_index, &current)?;
            v.history_index.redo.push(HistoryEntryMeta {
                id: entry.id.clone(),
                title: entry.title.clone(),
                created_at_ms: now_ms(),
                payload_id: current_payload_id,
            });
            v.apply_payload(target_payload);
            v.save()?;
            Ok(json!({ "message": format!("已撤销：{}", entry.title) }))
        }
        "redo_last_operation" => {
            let key = v
                .key
                .as_ref()
                .cloned()
                .ok_or_else(|| "应用已锁定，无法执行重做".to_string())?;
            let entry = v.history_index.redo.pop().ok_or("没有可重做的本地操作")?;
            let target_payload =
                history_store::read_payload(&v.dir, &key, &v.history_index, entry.effective_payload_id())?;
            let current = v.payload();
            let current_payload_id = history_store::write_history(&v.dir, &key, &mut v.history_index, &current)?;
            v.history_index.undo.push(HistoryEntryMeta {
                id: entry.id.clone(),
                title: entry.title.clone(),
                created_at_ms: now_ms(),
                payload_id: current_payload_id,
            });
            while v.history_index.undo.len() > history_store::MAX_UNDO_ENTRIES {
                v.history_index.undo.remove(0);
            }
            v.apply_payload(target_payload);
            v.save()?;
            Ok(json!({ "message": format!("已重做：{}", entry.title) }))
        }
        "create_account" => {
            check_editor_revision(v, &args)?;
            let input: AccountInput = arg(&args, "input")?;
            let sites = normalize_sites(input.sites);
            if sites.is_empty() {
                return Err("至少填写一个站点".into());
            }
            let now = now_ms();
            let id = Uuid::new_v4().to_string();
            let canonical = sites[0].clone();
            v.begin("新建账号");
            let mut account = PasswordAccount {
                record_id: Some(id.clone()),
                id: Some(id),
                account_id: format!("{canonical}-{now}-{}", input.username.trim()),
                canonical_site: canonical,
                username_at_create: input.username.trim().into(),
                sites,
                username: input.username.trim().into(),
                password: input.password,
                totp_secret: input.totp_secret,
                recovery_codes: input.recovery_codes,
                note: input.note,
                created_at_ms: now,
                updated_at_ms: now,
                username_updated_at_ms: now,
                password_updated_at_ms: now,
                totp_updated_at_ms: now,
                recovery_codes_updated_at_ms: now,
                note_updated_at_ms: now,
                created_device_name: v.data.device_name.clone(),
                last_operated_device_name: v.data.device_name.clone(),
                ..Default::default()
            };
            account.folder_ids.push(FIXED_FOLDER_ID.into());
            account.folder_id = Some(FIXED_FOLDER_ID.into());
            v.data.accounts.push(account.clone());
            let account_id = account_key(&account);
            let device = v.data.device_name.clone();
            move_account_to_order_top(&mut v.data.all_regular_account_ids, &account_id);
            v.data.all_regular_order_updated_at_ms = now;
            v.data.all_regular_order_updated_device_name = device.clone();
            move_account_to_folder_top(
                &mut v.data.folders,
                FIXED_FOLDER_ID,
                &account_id,
                now,
                &device,
            );
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(serde_json::to_value(account).unwrap())
        }
        "generate_demo_accounts" => {
            let now = now_ms();
            let device = v.data.device_name.clone();
            let samples = [
                (vec!["github.com", "gist.github.com"], "alice"),
                (vec!["google.com", "mail.google.com"], "alice.g"),
                (vec!["example.com", "sub.example.com"], "demo-user"),
            ];
            v.begin("生成演示账号前自动备份");
            let mut created_ids = Vec::new();
            for (offset, (sites, username)) in samples.into_iter().enumerate() {
                let normalized = normalize_sites(sites.into_iter().map(str::to_string).collect());
                let id = Uuid::new_v4().to_string();
                let timestamp = now + offset as i64;
                let mut account = PasswordAccount {
                    record_id: Some(id.clone()),
                    id: Some(id),
                    account_id: format!("{}-{}-{username}", normalized[0], timestamp),
                    canonical_site: normalized[0].clone(),
                    username_at_create: username.into(),
                    sites: normalized,
                    username: username.into(),
                    password: format!("Demo#{}!{offset}", now % 10_000),
                    note: "演示账号".into(),
                    created_at_ms: timestamp,
                    updated_at_ms: timestamp,
                    username_updated_at_ms: timestamp,
                    password_updated_at_ms: timestamp,
                    note_updated_at_ms: timestamp,
                    created_device_name: device.clone(),
                    last_operated_device_name: device.clone(),
                    username_updated_device_name: device.clone(),
                    password_updated_device_name: device.clone(),
                    note_updated_device_name: device.clone(),
                    ..Default::default()
                };
                account.folder_ids.push(FIXED_FOLDER_ID.into());
                account.folder_id = Some(FIXED_FOLDER_ID.into());
                created_ids.push(account_key(&account));
                v.data.accounts.push(account);
            }
            for account_id in created_ids {
                move_account_to_order_top(&mut v.data.all_regular_account_ids, &account_id);
                move_account_to_folder_top(
                    &mut v.data.folders,
                    FIXED_FOLDER_ID,
                    &account_id,
                    now,
                    &device,
                );
            }
            v.data.all_regular_order_updated_at_ms = now;
            v.data.all_regular_order_updated_device_name = device.clone();
            normalize_order_state(&mut v.data);
            let _ = sync_alias_groups(&mut v.data.accounts, now, &device);
            v.save()?;
            Ok(json!(null))
        }
        "update_account" => {
            check_editor_revision(v, &args)?;
            let id: String = arg(&args, "id")?;
            let input: AccountInput = arg(&args, "input")?;
            let folder_ids: Option<Vec<String>> = args.get("folderIds")
                .map(|value| serde_json::from_value(value.clone()).map_err(|e| e.to_string()))
                .transpose()?;
            if let Some(ids) = &folder_ids {
                validate_account_folder_ids(&v.data.folders, ids)?;
            }
            let sites = normalize_sites(input.sites);
            if sites.is_empty() {
                return Err("至少填写一个站点".into());
            }
            let now = now_ms();
            let device = v.data.device_name.clone();
            v.begin("编辑账号");
            let a = account_mut(&mut v.data.accounts, &id).ok_or("未找到要更新的账号")?;
            a.sites = sites.clone();
            a.canonical_site = sites[0].clone();
            if a.username != input.username {
                a.username = input.username;
                a.username_updated_at_ms = now;
                a.username_updated_device_name = device.clone();
            }
            if a.password != input.password {
                a.password = input.password;
                a.password_updated_at_ms = now;
                a.password_updated_device_name = device.clone();
            }
            // 各字段只有实际变化时才更新时间和设备，避免旧快照在合并时覆盖新值。
            if a.totp_secret != input.totp_secret {
                a.totp_secret = input.totp_secret;
                a.totp_updated_at_ms = now;
                a.totp_updated_device_name = device.clone();
            }
            if a.recovery_codes != input.recovery_codes {
                a.recovery_codes = input.recovery_codes;
                a.recovery_codes_updated_at_ms = now;
                a.recovery_codes_updated_device_name = device.clone();
            }
            if a.note != input.note {
                a.note = input.note;
                a.note_updated_at_ms = now;
                a.note_updated_device_name = device.clone();
            }
            a.updated_at_ms = now;
            a.last_operated_device_name = device;
            if let Some(ids) = folder_ids {
                apply_account_folder_ids(v, &id, ids)?;
            }
            v.save()?;
            Ok(json!(null))
        }
        "soft_delete_account" => {
            let id: String = arg(&args, "id")?;
            v.begin("移入回收站");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let a = account_mut(&mut v.data.accounts, &id).ok_or("未找到账号")?;
            let _ = soft_delete_account(a, now, &device);
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(null))
        }
        "add_accounts_to_folders" => {
            let account_ids: Vec<String> = arg(&args, "accountIds")?;
            let folder_ids: Vec<String> = arg(&args, "folderIds")?;
            let active_folders: BTreeMap<String, String> = v
                .data
                .folders
                .iter()
                .filter(|folder| !folder.is_deleted && !folder.is_permanently_deleted)
                .map(|folder| (folder.id.to_ascii_lowercase(), folder.id.clone()))
                .collect();
            let mut normalized_folders = Vec::new();
            let mut folder_seen = BTreeSet::new();
            for raw_id in folder_ids {
                let key = raw_id.trim().to_ascii_lowercase();
                if key.is_empty() || !folder_seen.insert(key.clone()) {
                    continue;
                }
                normalized_folders.push(
                    active_folders
                        .get(&key)
                        .ok_or_else(|| "包含不存在或已删除的文件夹".to_string())?
                        .clone(),
                );
            }
            if normalized_folders.is_empty() {
                return Err("请至少选择一个文件夹".into());
            }
            let mut selected = Vec::new();
            let mut seen = BTreeSet::new();
            for raw_id in account_ids {
                let account = v
                    .data
                    .accounts
                    .iter()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&raw_id) || item.account_id.eq_ignore_ascii_case(&raw_id))
                    .ok_or_else(|| "包含不存在的账号".to_string())?;
                if account.is_deleted || account.is_permanently_deleted {
                    return Err("回收站账号不能添加到文件夹".into());
                }
                let id = account_key(account);
                if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                    selected.push(id);
                }
            }
            if selected.is_empty() {
                return Err("没有可添加的账号".into());
            }
            v.begin("批量添加账号到文件夹");
            let device = v.data.device_name.clone();
            let now = now_ms();
            let mut added_by_folder = vec![Vec::<String>::new(); normalized_folders.len()];
            for account_id in &selected {
                let account = v
                    .data
                    .accounts
                    .iter_mut()
                    .find(|item| account_key(item).eq_ignore_ascii_case(account_id))
                    .ok_or_else(|| "账号已不存在".to_string())?;
                let mut changed = false;
                for (index, folder_id) in normalized_folders.iter().enumerate() {
                    let already = account
                        .folder_ids
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(folder_id))
                        || account
                            .folder_id
                            .as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(folder_id));
                    if !already {
                        account.folder_ids.push(folder_id.clone());
                        if account.folder_id.is_none() {
                            account.folder_id = Some(folder_id.clone());
                        }
                        if !account.is_pinned {
                            added_by_folder[index].push(account_id.clone());
                        }
                        changed = true;
                    }
                }
                if changed {
                    account.updated_at_ms = now;
                    account.last_operated_device_name = device.clone();
                }
            }
            for (index, folder_id) in normalized_folders.iter().enumerate() {
                move_accounts_to_folder_top(
                    &mut v.data.folders,
                    folder_id,
                    &added_by_folder[index],
                    now,
                    &device,
                );
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(null))
        }
        "set_accounts_folders" => {
            let account_ids: Vec<String> = arg(&args, "accountIds")?;
            let folder_ids: Vec<String> = arg(&args, "folderIds")?;
            let active_folders: BTreeMap<String, String> = v
                .data
                .folders
                .iter()
                .filter(|folder| !folder.is_deleted && !folder.is_permanently_deleted)
                .map(|folder| (folder.id.to_ascii_lowercase(), folder.id.clone()))
                .collect();
            let mut normalized_folders = Vec::new();
            let mut folder_seen = BTreeSet::new();
            for raw_id in folder_ids {
                let key = raw_id.trim().to_ascii_lowercase();
                if key.is_empty() || !folder_seen.insert(key.clone()) {
                    continue;
                }
                normalized_folders.push(
                    active_folders
                        .get(&key)
                        .ok_or_else(|| "包含不存在或已删除的文件夹".to_string())?
                        .clone(),
                );
            }
            let mut selected = Vec::new();
            let mut seen = BTreeSet::new();
            for raw_id in account_ids {
                let account = v
                    .data
                    .accounts
                    .iter()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&raw_id) || item.account_id.eq_ignore_ascii_case(&raw_id))
                    .ok_or_else(|| "包含不存在的账号".to_string())?;
                if account.is_deleted || account.is_permanently_deleted {
                    return Err("回收站账号不能编辑文件夹归属".into());
                }
                let id = account_key(account);
                if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                    selected.push(id);
                }
            }
            if selected.is_empty() {
                return Err("没有可编辑的账号".into());
            }
            v.begin("批量设置账号文件夹");
            let device = v.data.device_name.clone();
            let now = now_ms();
            let mut added_by_folder = vec![Vec::<String>::new(); normalized_folders.len()];
            for account_id in &selected {
                let account = v
                    .data
                    .accounts
                    .iter_mut()
                    .find(|item| account_key(item).eq_ignore_ascii_case(account_id))
                    .ok_or_else(|| "账号已不存在".to_string())?;
                let previous = account.folder_ids.clone();
                let same_membership = account.folder_ids.len() == normalized_folders.len()
                    && account.folder_ids.iter().all(|existing| {
                        normalized_folders
                            .iter()
                            .any(|folder_id| folder_id.eq_ignore_ascii_case(existing))
                    });
                let newly_added = normalized_folders
                    .iter()
                    .enumerate()
                    .filter(|(_, folder_id)| {
                        !account
                            .folder_ids
                            .iter()
                            .any(|id| id.eq_ignore_ascii_case(folder_id))
                            && !account
                                .folder_id
                                .as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case(folder_id))
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                let is_pinned = account.is_pinned;
                if !same_membership {
                    let removed_folder_ids: Vec<String> = previous
                        .iter()
                        .filter(|folder_id| {
                            !normalized_folders
                                .iter()
                                .any(|current| current.eq_ignore_ascii_case(folder_id))
                        })
                        .cloned()
                        .collect();
                    account.folder_ids = normalized_folders.clone();
                    account.folder_id = normalized_folders.first().cloned();
                    for folder_id in &normalized_folders {
                        if !previous.iter().any(|current| current.eq_ignore_ascii_case(folder_id)) {
                            mark_folder_membership(account, folder_id, false, now, &device);
                        }
                    }
                    for folder_id in &removed_folder_ids {
                        mark_folder_membership(account, folder_id, true, now, &device);
                    }
                    account.updated_at_ms = now;
                    account.last_operated_device_name = device.clone();
                }
                if !is_pinned {
                    for index in newly_added {
                        added_by_folder[index].push(account_id.clone());
                    }
                }
            }
            for (index, folder_id) in normalized_folders.iter().enumerate() {
                move_accounts_to_folder_top(
                    &mut v.data.folders,
                    folder_id,
                    &added_by_folder[index],
                    now,
                    &device,
                );
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(true))
        }
        "set_accounts_pinned" => {
            let account_ids: Vec<String> = arg(&args, "accountIds")?;
            let pinned: bool = arg(&args, "pinned")?;
            let mut selected = Vec::new();
            let mut seen = BTreeSet::new();
            for raw_id in account_ids {
                let account = v
                    .data
                    .accounts
                    .iter()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&raw_id) || item.account_id.eq_ignore_ascii_case(&raw_id))
                    .ok_or_else(|| "包含不存在的账号".to_string())?;
                if account.is_deleted || account.is_permanently_deleted {
                    return Err("回收站账号不支持置顶".into());
                }
                let id = account_key(account);
                if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                    selected.push(id);
                }
            }
            if selected.is_empty() {
                return Err("没有可置顶的账号".into());
            }
            v.begin("批量置顶状态变更");
            let device = v.data.device_name.clone();
            let now = now_ms();
            let mut next_pin_order = v
                .data
                .accounts
                .iter()
                .filter(|item| !item.is_deleted && !item.is_permanently_deleted && item.is_pinned)
                .filter_map(|item| item.pinned_sort_order)
                .max()
                .unwrap_or(-1)
                + 1;
            for account_id in selected {
                if let Some(account) = v
                    .data
                    .accounts
                    .iter_mut()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&account_id))
                {
                    let was_pinned = account.is_pinned;
                    let order = if pinned && !was_pinned {
                        Some(next_pin_order)
                    } else {
                        account.pinned_sort_order
                    };
                    set_account_pinned(account, pinned, order, now, &device)?;
                    if pinned && !was_pinned {
                        next_pin_order += 1;
                    }
                }
            }
            v.save()?;
            Ok(json!(true))
        }
        "soft_delete_accounts" => {
            let account_ids: Vec<String> = arg(&args, "accountIds")?;
            let mut selected = Vec::new();
            let mut seen = BTreeSet::new();
            for raw_id in account_ids {
                let account = v
                    .data
                    .accounts
                    .iter()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&raw_id) || item.account_id.eq_ignore_ascii_case(&raw_id))
                    .ok_or_else(|| "包含不存在的账号".to_string())?;
                if account.is_deleted || account.is_permanently_deleted {
                    return Err("包含已在回收站的账号".into());
                }
                let id = account_key(account);
                if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                    selected.push(id);
                }
            }
            if selected.is_empty() {
                return Err("没有可移入回收站的账号".into());
            }
            v.begin("批量移入回收站");
            let device = v.data.device_name.clone();
            let now = now_ms();
            let mut count = 0;
            for account_id in selected {
                if let Some(account) = v
                    .data
                    .accounts
                    .iter_mut()
                    .find(|item| account_key(item).eq_ignore_ascii_case(&account_id))
                {
                    if soft_delete_account(account, now, &device) {
                        count += 1;
                    }
                }
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(count))
        }
        "restore_account" => {
            let id: String = arg(&args, "id")?;
            v.begin("恢复账号");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let (restored_id, folder_ids) = {
                let a = account_mut(&mut v.data.accounts, &id).ok_or("未找到账号")?;
                if a.is_permanently_deleted {
                    return Err("已永久删除的账号不能恢复".into());
                }
                if !restore_account_fields(a, now, &device)? {
                    return Err("账号不在回收站".into());
                }
                (account_key(a), a.folder_ids.clone())
            };
            move_account_to_order_top(&mut v.data.all_regular_account_ids, &restored_id);
            v.data.all_regular_order_updated_at_ms = now;
            v.data.all_regular_order_updated_device_name = device.clone();
            for folder_id in folder_ids {
                move_account_to_folder_top(
                    &mut v.data.folders,
                    &folder_id,
                    &restored_id,
                    now,
                    &device,
                );
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(true))
        }
        "hard_delete_account" => {
            let id: String = arg(&args, "id")?;
            v.begin("永久删除账号");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let a = account_mut(&mut v.data.accounts, &id).ok_or("未找到账号")?;
            if a.is_permanently_deleted {
                return Err("账号已永久删除".into());
            }
            mark_account_permanently_deleted(a, now, &device);
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(true))
        }
        "restore_all_deleted_accounts" => {
            v.begin("全部恢复账号");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let mut count = 0;
            let mut restored = Vec::new();
            for a in &mut v.data.accounts {
                if a.is_deleted
                    && !a.is_permanently_deleted
                    && restore_account_fields(a, now, &device).unwrap_or(false)
                {
                    restored.push((account_key(a), a.folder_ids.clone()));
                    count += 1;
                }
            }
            for (restored_id, folder_ids) in restored.into_iter().rev() {
                move_account_to_order_top(&mut v.data.all_regular_account_ids, &restored_id);
                for folder_id in folder_ids {
                    move_account_to_folder_top(
                        &mut v.data.folders,
                        &folder_id,
                        &restored_id,
                        now,
                        &device,
                    );
                }
            }
            if count > 0 {
                v.data.all_regular_order_updated_at_ms = now;
                v.data.all_regular_order_updated_device_name = device;
                normalize_order_state(&mut v.data);
            }
            v.save()?;
            Ok(json!(count))
        }
        "hard_delete_all_deleted_accounts" => {
            v.begin("清空回收站");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let mut count = 0;
            for a in &mut v.data.accounts {
                if a.is_deleted && !a.is_permanently_deleted {
                    mark_account_permanently_deleted(a, now, &device);
                    count += 1;
                }
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(count))
        }
        "create_folder" => {
            let name: String = arg(&args, "name")?;
            if name.trim().is_empty() {
                return Err("文件夹名不能为空".into());
            }
            v.begin("新建文件夹");
            let now = now_ms();
            let f = Folder {
                id: Uuid::new_v4().to_string(),
                name: name.trim().into(),
                created_at_ms: now,
                updated_at_ms: now,
                ..Default::default()
            };
            v.data.folders.push(f.clone());
            v.data.folder_order_ids.push(f.id.clone());
            v.data.folder_order_updated_at_ms = now;
            v.data.folder_order_updated_device_name = v.data.device_name.clone();
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(serde_json::to_value(f).unwrap())
        }
        "rename_folder" => {
            let id: String = arg(&args, "id")?;
            let name: String = arg(&args, "name")?;
            if id.eq_ignore_ascii_case(FIXED_FOLDER_ID) {
                return Err("固定文件夹不可重命名".into());
            }
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err("文件夹名不能为空".into());
            }
            let existing = v
                .data
                .folders
                .iter()
                .find(|folder| folder.id.eq_ignore_ascii_case(&id))
                .cloned()
                .ok_or("未找到文件夹")?;
            if existing.is_deleted || existing.is_permanently_deleted {
                return Err("文件夹已删除".into());
            }
            if existing.name == trimmed {
                return Ok(serde_json::to_value(existing).unwrap());
            }
            v.begin("重命名文件夹");
            let folder = v
                .data
                .folders
                .iter_mut()
                .find(|folder| folder.id.eq_ignore_ascii_case(&id))
                .ok_or("未找到文件夹")?;
            folder.name = trimmed.into();
            folder.updated_at_ms = now_ms();
            let renamed = folder.clone();
            v.save()?;
            Ok(serde_json::to_value(renamed).unwrap())
        }
        "configure_folder_site_rules" => {
            let folder_id: String = arg(&args, "folderId")?;
            let site_inputs: Vec<String> = arg(&args, "siteInputs")?;
            let auto_add: bool = arg(&args, "autoAdd").unwrap_or(true);
            let rules = normalize_rules(site_inputs);
            let folder = v
                .data
                .folders
                .iter()
                .find(|folder| {
                    folder.id.eq_ignore_ascii_case(&folder_id)
                        && !folder.is_deleted
                        && !folder.is_permanently_deleted
                })
                .cloned()
                .ok_or("未找到文件夹")?;
            v.begin("调整文件夹规则前自动备份");
            let mut updated_folder = folder.clone();
            updated_folder.matched_sites = rules.clone();
            updated_folder.auto_add_matching_sites = auto_add;
            updated_folder.updated_at_ms = now_ms();
            if let Some(target) = v
                .data
                .folders
                .iter_mut()
                .find(|item| item.id.eq_ignore_ascii_case(&folder_id))
            {
                *target = updated_folder.clone();
            }
            let mut matched_count = 0;
            let mut added_count = 0;
            let mut added_account_ids = Vec::new();
            for account in v
                .data
                .accounts
                .iter_mut()
                .filter(|account| !account.is_deleted && !account.is_permanently_deleted)
            {
                if folder_site_match(account, &rules) {
                    matched_count += 1;
                    if auto_add
                        && !account
                            .folder_ids
                            .iter()
                            .any(|id| id.eq_ignore_ascii_case(&folder_id))
                    {
                        account.folder_ids.push(folder_id.clone());
                        account.folder_id = Some(folder_id.clone());
                        account.updated_at_ms = now_ms();
                        added_account_ids.push(account_key(account));
                        added_count += 1;
                    }
                }
            }
            let order_now = now_ms();
            let order_device = v.data.device_name.clone();
            for account_id in added_account_ids {
                move_account_to_folder_top(
                    &mut v.data.folders,
                    &folder_id,
                    &account_id,
                    order_now,
                    &order_device,
                );
            }
            normalize_order_state(&mut v.data);
            v.data.folder_order_updated_at_ms = now_ms();
            v.data.folder_order_updated_device_name = v.data.device_name.clone();
            v.save()?;
            Ok(serde_json::to_value(FolderRuleResult {
                folder: updated_folder,
                matched_count,
                added_count,
                message: format!(
                    "已保存文件夹规则，匹配 {} 个账号，新增加入 {} 个账号",
                    matched_count, added_count
                ),
            })
            .unwrap())
        }
        "get_folder_duplicate_groups" => {
            let folder_id: String = arg(&args, "folderId")?;
            if !v.data.folders.iter().any(|folder| {
                folder.id.eq_ignore_ascii_case(&folder_id)
                    && !folder.is_deleted
                    && !folder.is_permanently_deleted
            }) {
                return Err("未找到文件夹".into());
            }
            Ok(serde_json::to_value(duplicate_groups(&v.data.accounts, &folder_id)).unwrap())
        }
        "deduplicate_folder" => {
            let folder_id: String = arg(&args, "folderId")?;
            let mode: String = arg(&args, "mode")?;
            let requested_id: Option<String> = arg(&args, "accountId").unwrap_or(None);
            let groups = duplicate_groups(&v.data.accounts, &folder_id);
            if groups.is_empty() {
                return Ok(json!(DeduplicateResult {
                    deleted_count: 0,
                    kept_count: 0,
                    group_count: 0,
                    message: "当前文件夹暂无重复账号".into(),
                }));
            }
            let mut keep = BTreeSet::new();
            for group in &groups {
                let selected = match mode.trim().to_ascii_lowercase().as_str() {
                    "latest" => group.accounts.first(),
                    "earliest" => group.accounts.last(),
                    "account" => requested_id.as_deref().and_then(|id| {
                        group
                            .accounts
                            .iter()
                            .find(|account| account_matches_id(account, id))
                    }),
                    _ => return Err("未知去重方式".into()),
                }
                .ok_or("当前重复分组中未找到指定账号")?;
                keep.insert(account_key(selected));
            }
            v.begin("文件夹去重前自动备份");
            let duplicate_ids = groups
                .iter()
                .flat_map(|group| group.accounts.iter().map(account_key))
                .collect::<BTreeSet<_>>();
            let now = now_ms();
            let device = v.data.device_name.clone();
            let mut deleted_count = 0;
            for account in &mut v.data.accounts {
                let id = account_key(account);
                if duplicate_ids.contains(&id)
                    && !keep.contains(&id)
                    && soft_delete_account(account, now, &device)
                {
                    deleted_count += 1;
                }
            }
            v.save()?;
            Ok(serde_json::to_value(DeduplicateResult {
                deleted_count,
                kept_count: keep.len(),
                group_count: groups.len(),
                message: format!(
                    "去重完成，已移入回收站 {} 个重复账号，保留 {} 个账号",
                    deleted_count,
                    keep.len()
                ),
            })
            .unwrap())
        }
        "delete_folder" => {
            let id: String = arg(&args, "id")?;
            if id.eq_ignore_ascii_case(FIXED_FOLDER_ID) {
                return Err("固定文件夹不可删除".into());
            }
            v.begin("删除文件夹");
            let now = now_ms();
            let device = v.data.device_name.clone();
            let f = v
                .data
                .folders
                .iter_mut()
                .find(|f| f.id.eq_ignore_ascii_case(&id))
                .ok_or("未找到文件夹")?;
            if !permanently_delete_folder(f, now, &device)? {
                return Err("文件夹已删除".into());
            }
            for a in &mut v.data.accounts {
                let was = a.folder_ids.iter().any(|x| x.eq_ignore_ascii_case(&id));
                a.folder_ids.retain(|x| !x.eq_ignore_ascii_case(&id));
                if a.folder_id
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(&id))
                {
                    a.folder_id = a.folder_ids.first().cloned();
                }
                if was {
                    mark_folder_membership(a, &id, true, now, &device);
                }
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(true))
        }
        "set_account_folders" => {
            let id: String = arg(&args, "id")?;
            let ids: Vec<String> = arg(&args, "folderIds")?;
            check_editor_revision(v, &args)?;
            validate_account_folder_ids(&v.data.folders, &ids)?;
            v.begin("调整账号文件夹");
            apply_account_folder_ids(v, &id, ids)?;
            v.save()?;
            Ok(json!(true))
        }
        "toggle_account_pin" => {
            let id: String = arg(&args, "id")?;
            v.begin("切换账号置顶");
            let target = v
                .data
                .accounts
                .iter()
                .find(|account| account_key(account).eq_ignore_ascii_case(&id) || account.account_id.eq_ignore_ascii_case(&id))
                .ok_or("未找到账号")?;
            if target.is_deleted || target.is_permanently_deleted {
                return Err("回收站账号不支持置顶".into());
            }
            let next_pinned = !target.is_pinned;
            let next_order = if next_pinned {
                Some(
                    v.data
                        .accounts
                        .iter()
                        .filter(|account| !account.is_deleted && !account.is_permanently_deleted && account.is_pinned)
                        .filter_map(|account| account.pinned_sort_order)
                        .max()
                        .unwrap_or(-1)
                        + 1,
                )
            } else {
                None
            };
            let now = now_ms();
            let device = v.data.device_name.clone();
            let a = account_mut(&mut v.data.accounts, &id).ok_or("未找到账号")?;
            set_account_pinned(a, next_pinned, next_order, now, &device)?;
            let updated = a.clone();
            v.save()?;
            Ok(serde_json::to_value(updated).unwrap())
        }
        "reorder_accounts" => {
            let order: Vec<String> = arg(&args, "orderedIds")?;
            let pinned: bool = arg(&args, "pinned").unwrap_or(false);
            let scope_id: String = arg(&args, "scopeId").unwrap_or_else(|_| "all".into());
            v.begin("调整账号顺序");
            if pinned {
                let rank = order
                    .iter()
                    .enumerate()
                    .map(|(i, x)| (x.to_ascii_lowercase(), i as i64))
                    .collect::<std::collections::HashMap<_, _>>();
                for a in &mut v.data.accounts {
                    if let Some(rank) = rank.get(&account_key(a).to_ascii_lowercase()) {
                        a.pinned_sort_order = Some(*rank);
                    }
                }
            } else if scope_id.eq_ignore_ascii_case("all") {
                v.data.all_regular_account_ids =
                    normalize_all_regular_order(&order, &v.data.accounts);
                v.data.all_regular_order_updated_at_ms = now_ms();
                v.data.all_regular_order_updated_device_name = v.data.device_name.clone();
            } else {
                let folder_id = scope_id.strip_prefix("folder:").unwrap_or(&scope_id);
                let folder = v
                    .data
                    .folders
                    .iter_mut()
                    .find(|folder| folder.id.eq_ignore_ascii_case(folder_id))
                    .ok_or("未找到文件夹")?;
                folder.regular_account_ids =
                    normalize_folder_regular_order(&order, &folder.id, &v.data.accounts);
                folder.regular_order_updated_at_ms = now_ms();
                folder.regular_order_updated_device_name = v.data.device_name.clone();
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(null))
        }
        "reorder_folders" => {
            let order: Vec<String> = arg(&args, "orderedIds")?;
            v.begin("调整文件夹顺序");
            let active = v.data.folders.iter().filter(|f| !f.is_deleted && !f.is_permanently_deleted);
            let mut known = std::collections::BTreeSet::new();
            let mut next = Vec::new();
            for id in order {
                let key = id.trim().to_ascii_lowercase();
                if !key.is_empty() && active.clone().any(|f| f.id.eq_ignore_ascii_case(&key)) && known.insert(key.clone()) { next.push(key); }
            }
            for folder in active {
                let key = folder.id.to_ascii_lowercase();
                if known.insert(key.clone()) { next.push(key); }
            }
            v.data.folder_order_ids = next;
            v.data.folder_order_updated_at_ms = now_ms();
            v.data.folder_order_updated_device_name = v.data.device_name.clone();
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!(null))
        }
        "generate_sync_encryption_key" => {
            let mut bytes = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut bytes);
            Ok(json!(URL_SAFE_NO_PAD.encode(bytes)))
        }
        "sync_key_id" => {
            let key: String = arg(&args, "key")?;
            if key.trim().is_empty() {
                Ok(json!(""))
            } else {
                let decoded = decode_sync_key(&key)?;
                let digest = Sha256::digest(decoded);
                Ok(json!(format!(
                    "k1-{}",
                    digest
                        .iter()
                        .take(8)
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                )))
            }
        }
        "sync_preview" => {
            let mode = SyncMode::parse(
                v.data
                    .sync_settings
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("merge"),
            );
            let primary_source = v
                .data
                .ui_prefs
                .get("syncPrimarySource")
                .and_then(Value::as_str)
                .unwrap_or("selfHosted");
            let use_webdav = v
                .data
                .ui_prefs
                .get("webdavEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && (primary_source == "webdav"
                    || !v
                        .data
                        .sync_settings
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false));
            if use_webdav {
                run_webdav_sync(v, mode, true, false, false)
            } else if v.data
                .sync_settings
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                run_self_hosted_sync(v, mode, true, false, false)
            } else {
                run_webdav_sync(v, mode, true, false, false)
            }
        }
        "sync_now" | "sync_now_mode" => {
            let mode = if command == "sync_now" {
                SyncMode::parse(
                    v.data
                        .sync_settings
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("merge"),
                )
            } else {
                SyncMode::parse(&arg::<String>(&args, "mode")?)
            };
            let force_outbox_retry = args
                .get("forceOutboxRetry")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            run_self_hosted_sync(v, mode, false, force_outbox_retry, args.get("resumeOutbox").and_then(Value::as_bool).unwrap_or(false))
        }
        "sync_webdav_now_mode" => {
            let mode = SyncMode::parse(&arg::<String>(&args, "mode")?);
            let force_outbox_retry = args
                .get("forceOutboxRetry")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            run_webdav_sync(v, mode, false, force_outbox_retry, args.get("resumeOutbox").and_then(Value::as_bool).unwrap_or(false))
        }
        "list_server_versions" => {
            let settings = &v.data.sync_settings;
            let base = settings
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("");
            let token = settings
                .get("authToken")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Array(self_hosted_versions(base, token)?))
        }
        "restore_server_version" => {
            let version_id: String = arg(&args, "versionId")?;
            let settings = &v.data.sync_settings;
            let base = settings
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("");
            let token = settings
                .get("authToken")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key = settings
                .get("encryptionKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let previous_key = v
                .data
                .ui_prefs
                .get("previousEncryptionKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let payload = self_hosted_restore_version(base, token, &version_id, key, previous_key)?;
            v.begin("恢复服务器快照前自动备份");
            v.apply_payload(payload.clone());
            v.save()?;
            Ok(json!({
                "message": format!(
                    "已恢复快照 {}：账号 {}，文件夹 {}，通行密钥 {}",
                    version_id,
                    visible_accounts(&payload),
                    visible_folders(&payload),
                    visible_passkeys(&payload)
                )
            }))
        }
        "merge_sync_payloads" => {
            let local: String = arg(&args, "localJson")?;
            let remote: String = arg(&args, "remoteJson")?;
            let merged = pass_merge::v2::merge_sync_payloads(
                extract_payload(serde_json::from_str(&local).map_err(|e| e.to_string())?)?,
                extract_payload(serde_json::from_str(&remote).map_err(|e| e.to_string())?)?,
            );
            Ok(json!(
                serde_json::to_string(&merged).map_err(|e| e.to_string())?
            ))
        }
        "choose_export_directory" => Ok(json!(v.dir.to_string_lossy().to_string())),
        "export_sync_bundle" => {
            let requested_path: Option<String> = arg(&args, "path").unwrap_or(None);
            let explicit_path = requested_path
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let default_name = format!("pass-sync-bundle-{}.json", now_ms());
            let key = v
                .data
                .sync_settings
                .get("encryptionKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let bytes = encrypt_sync_document(&bundle_document(v), key)?;
            let (display_path, download_name) = if let Some(target_arg) = explicit_path {
                let out = safe_export_target(&v.dir, Some(target_arg), &default_name)?;
                let parent = out.parent().ok_or("导出路径缺少父目录")?;
                let file_name = out
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("导出文件名无效")?;
                write_private_atomic(parent, file_name, &bytes)?;
                (out.to_string_lossy().to_string(), file_name.to_string())
            } else {
                // 浏览器直接下载不落盘服务器数据目录，避免遗留未加密副本。
                (default_name.clone(), default_name)
            };
            Ok(json!({
                "path": display_path,
                "message": format!("已导出同步包：{}（账号 {}，文件夹 {}，通行密钥 {}）", display_path, visible_accounts(&v.payload()), visible_folders(&v.payload()), visible_passkeys(&v.payload())),
                "downloadName": download_name,
                "downloadMime": "application/json",
                "downloadBase64": STANDARD.encode(bytes)
            }))
        }
        "export_csv" | "export_csv_to_path" | "export_browser_csv_cmd" => {
            let format: String = arg(&args, "format").unwrap_or_else(|_| "full".into());
            let csv = if format == "full" {
                full_csv(v)
            } else {
                let headers = if format == "firefox" {
                    vec!["url", "username", "password"]
                } else {
                    vec!["name", "url", "username", "password", "note"]
                };
                let rows = v
                    .data
                    .accounts
                    .iter()
                    .filter(|a| !a.is_deleted)
                    .map(|a| {
                        let site = a
                            .sites
                            .first()
                            .cloned()
                            .unwrap_or_else(|| a.canonical_site.clone());
                        if format == "firefox" {
                            vec![
                                format!("https://{site}"),
                                a.username.clone(),
                                a.password.clone(),
                            ]
                        } else {
                            vec![
                                site.clone(),
                                format!("https://{site}"),
                                a.username.clone(),
                                a.password.clone(),
                                a.note.clone(),
                            ]
                        }
                    })
                    .collect::<Vec<_>>();
                build_csv(&headers, &rows)
            };
            let requested_path: Option<String> = arg(&args, "path").unwrap_or(None);
            let explicit_path = requested_path
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let default_name = format!("pass-export-{}.csv", now_ms());
            let (display_path, download_name) = if let Some(target_arg) = explicit_path {
                let out = safe_export_target(&v.dir, Some(target_arg), &default_name)?;
                let parent = out.parent().ok_or("导出路径缺少父目录")?;
                let file_name = out
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("导出文件名无效")?;
                write_private_atomic(parent, file_name, csv.as_bytes())?;
                (out.to_string_lossy().to_string(), file_name.to_string())
            } else {
                // 浏览器 CSV 下载不向服务器数据目录落盘明文密码。
                (default_name.clone(), default_name)
            };
            if command == "export_csv" {
                Ok(
                    json!({"csvPath":display_path, "path":display_path, "downloadName":download_name, "downloadMime":"text/csv;charset=utf-8", "downloadBase64":STANDARD.encode(csv)}),
                )
            } else {
                Ok(
                    json!({"path":display_path,"message":format!("已导出 CSV：{display_path}"),"downloadName":download_name,"downloadMime":"text/csv;charset=utf-8","downloadBase64":STANDARD.encode(csv)}),
                )
            }
        }
        "import_browser_csv_text" => {
            let content: String = arg(&args, "content")?;
            let mut imported = imported_accounts_from_csv(&content)?;
            if imported.is_empty() {
                return Err("CSV 中没有可导入的账号".into());
            }
            let now = now_ms();
            let device = v.data.device_name.clone();
            for account in &mut imported {
                if account.folder_ids.is_empty() {
                    account.folder_ids.push(FIXED_FOLDER_ID.into());
                    account.folder_id = Some(FIXED_FOLDER_ID.into());
                    mark_folder_membership(account, FIXED_FOLDER_ID, false, now, &device);
                }
            }
            let existing_keys: BTreeSet<String> = v
                .data
                .accounts
                .iter()
                .map(|a| account_key(a).to_ascii_lowercase())
                .collect();
            let before = v.data.accounts.len();
            v.begin("导入浏览器 CSV 前自动备份");
            v.data.accounts = merge_imported_accounts(&v.data.accounts, &imported);
            let mut newly_added_ids = Vec::new();
            for account in &v.data.accounts {
                if !account.is_deleted && !account.is_permanently_deleted {
                    let key = account_key(account);
                    if !existing_keys.contains(&key.to_ascii_lowercase()) {
                        newly_added_ids.push(key);
                    }
                }
            }
            for added_id in newly_added_ids.iter().rev() {
                move_account_to_order_top(&mut v.data.all_regular_account_ids, added_id);
                move_account_to_folder_top(
                    &mut v.data.folders,
                    FIXED_FOLDER_ID,
                    added_id,
                    now,
                    &device,
                );
            }
            if !newly_added_ids.is_empty() {
                v.data.all_regular_order_updated_at_ms = now;
                v.data.all_regular_order_updated_device_name = device.clone();
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(json!({
                "imported": imported.len(),
                "total": v.data.accounts.len(),
                "message": format!("已导入 {} 条账号（本地 {} → {}）", imported.len(), before, v.data.accounts.len())
            }))
        }
        "import_google_authenticator_totp" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Entry {
                site: String,
                username: String,
                secret: String,
            }
            let entries: Vec<Entry> = arg(&args, "entries")?;
            v.begin("导入谷歌验证器二维码前自动备份");
            let mut created = 0;
            let mut updated = 0;
            let mut skipped = 0;
            let mut created_ids = Vec::new();
            let now = now_ms();
            let device = v.data.device_name.clone();
            for entry in entries {
                let site = entry.site.trim().to_ascii_lowercase();
                if site.is_empty() || entry.secret.trim().is_empty() {
                    skipped += 1;
                    continue;
                }
                if let Some(account) = v.data.accounts.iter_mut().find(|account| {
                    !account.is_deleted
                        && account.username == entry.username
                        && account
                            .sites
                            .iter()
                            .any(|value| value.eq_ignore_ascii_case(&site))
                }) {
                    if account.totp_secret == entry.secret {
                        skipped += 1;
                    } else {
                        account.totp_secret = entry.secret;
                        account.totp_updated_at_ms = now;
                        account.totp_updated_device_name = device.clone();
                        account.updated_at_ms = now;
                        account.last_operated_device_name = device.clone();
                        updated += 1;
                    }
                    continue;
                }
                let id = Uuid::new_v4().to_string();
                let mut account = PasswordAccount {
                    record_id: Some(id.clone()),
                    id: Some(id.clone()),
                    account_id: format!("{site}-{now}-{}", entry.username),
                    canonical_site: site.clone(),
                    username_at_create: entry.username.clone(),
                    sites: vec![site],
                    username: entry.username,
                    totp_secret: entry.secret,
                    totp_updated_at_ms: now,
                    totp_updated_device_name: device.clone(),
                    created_at_ms: now,
                    updated_at_ms: now,
                    created_device_name: device.clone(),
                    last_operated_device_name: device.clone(),
                    ..Default::default()
                };
                account.folder_ids.push(FIXED_FOLDER_ID.into());
                account.folder_id = Some(FIXED_FOLDER_ID.into());
                mark_folder_membership(&mut account, FIXED_FOLDER_ID, false, now, &device);
                v.data.accounts.push(account);
                created_ids.push(id);
                created += 1;
            }
            for added_id in created_ids.iter().rev() {
                move_account_to_order_top(&mut v.data.all_regular_account_ids, added_id);
                move_account_to_folder_top(
                    &mut v.data.folders,
                    FIXED_FOLDER_ID,
                    added_id,
                    now,
                    &device,
                );
            }
            if !created_ids.is_empty() {
                v.data.all_regular_order_updated_at_ms = now;
                v.data.all_regular_order_updated_device_name = device;
            }
            normalize_order_state(&mut v.data);
            v.save()?;
            Ok(serde_json::to_value(TotpImportResult {
                created,
                updated,
                skipped,
            })
            .unwrap())
        }
        "import_sync_bundle_text" => {
            let content: String = arg(&args, "content")?;
            let apply: bool = arg(&args, "apply").unwrap_or(false);
            let key = v
                .data
                .sync_settings
                .get("encryptionKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let previous_key = v
                .data
                .ui_prefs
                .get("previousEncryptionKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = extract_payload(decrypt_sync_document_with_fallback(
                content.as_bytes(),
                key,
                previous_key,
            )?)?;
            let local = v.payload();
            let merged = pass_merge::v2::merge_sync_payloads(local.clone(), remote.clone());
            let safety = evaluate_sync_safety(&local, Some(&remote), &merged, "merge");
            let local_count = visible_accounts(&local);
            let remote_count = visible_accounts(&remote);
            let merged_count = visible_accounts(&merged);
            if apply && safety.safe {
                v.begin("导入同步包写入本地前自动备份");
                v.apply_payload(merged.clone());
                v.save()?;
            }
            Ok(json!({
                "ok": safety.safe,
                "safe": safety.safe,
                "reasons": safety.reasons,
                "localAccounts": local_count,
                "remoteAccounts": remote_count,
                "mergedAccounts": merged_count,
                "localPayload": local,
                "message": if safety.safe {
                    format!("同步包合并预览：本地 {local_count} → 合并 {merged_count}（远端 {remote_count}）")
                } else {
                    format!("同步包导入停止：安全检查未通过（{}）", safety.reasons.join("、"))
                },
                "payload": merged
            }))
        }
        _ => Err(format!("Web 版暂未实现命令：{command}")),
    }
}

fn derive_web_lock_key(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations.max(1), &mut key);
    key
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn verify_web_lock_password(lock: &WebLockData, password: &str) -> Result<[u8; 32], String> {
    if !lock.enabled || lock.verifier_b64.trim().is_empty() {
        return Err("应用锁未启用".into());
    }
    let salt = STANDARD
        .decode(lock.salt_b64.trim())
        .map_err(|_| "应用锁配置损坏".to_string())?;
    let expected = STANDARD
        .decode(lock.verifier_b64.trim())
        .map_err(|_| "应用锁配置损坏".to_string())?;
    let actual = derive_web_lock_key(password, &salt, lock.iterations);
    if !constant_time_equal(&Sha256::digest(actual), &expected) {
        return Err("主密码错误".into());
    }
    Ok(actual)
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    if token.trim().is_empty() {
        return true;
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            constant_time_equal(
                v.strip_prefix("Bearer ").unwrap_or("").as_bytes(),
                token.as_bytes(),
            )
        })
        .unwrap_or(false)
}

fn is_loopback_bind_host(host: &str) -> bool {
    matches!(
        host.trim().trim_matches(['[', ']']),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn validate_startup_security(
    host: &str,
    auth_token: &str,
    trusted_loopback_proxy: bool,
    require_auth: bool,
) -> Result<(), String> {
    if require_auth && auth_token.trim().is_empty() {
        return Err("此部署已要求 Web 访问认证，请设置 PASS_WEB_AUTH_TOKEN".into());
    }
    if !is_loopback_bind_host(host) && auth_token.trim().is_empty() && !trusted_loopback_proxy {
        return Err(
            "PASS_WEB_HOST 为非回环地址时必须设置 PASS_WEB_AUTH_TOKEN；仅宿主机回环映射的可信 Docker 代理可设置 PASS_WEB_TRUSTED_LOOPBACK_PROXY=1"
                .into(),
        );
    }
    Ok(())
}

fn check_unlock_epoch(vault: &Vault, expected_epoch: u64) -> Result<(), String> {
    if vault.state_epoch != expected_epoch {
        return Err("LOCAL_CHANGED: 解锁期间保险库或锁状态已变化，请重新输入当前主密码".into());
    }
    Ok(())
}

fn finish_verified_unlock(
    vault: &mut Vault,
    expected_epoch: u64,
    key: Zeroizing<[u8; 32]>,
) -> Result<Value, String> {
    // 只把耗时派生放到锁外；核对代次、读盘及应用状态必须在同一全局锁内。
    check_unlock_epoch(vault, expected_epoch)?;
    let data = load_data(&vault.dir, &key)?;
    let history_index = load_history_index(&vault.dir, &key, &data)?;
    vault.apply_unlocked_state(key, data, history_index)?;
    Ok(vault.lock_public_state())
}

async fn invoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(command): Path<String>,
    Json(args): Json<Value>,
) -> Response {
    let runtime = match state.runtime(&headers) {
        Ok(runtime) => runtime,
        Err(error) => {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error":error}))).into_response()
        }
    };
    let vault = runtime.vault;
    let throttle = runtime.unlock_throttle;
    let unlock_gate = runtime.unlock_gate;
    let command_for_worker = command.clone();
    let result = tokio::task::spawn_blocking(move || {
        if command_for_worker == "lock_unlock" {
            let _unlock_guard = unlock_gate.lock().map_err(|_| "解锁请求队列异常".to_string())?;
            throttle.check_allowed(now_ms())?;
            let password: String = arg(&args, "password")?;
            let (epoch, wrapper_opt, legacy_lock_opt) = {
                let mut live = vault
                    .lock()
                    .map_err(|_| "Web vault 锁定失败".to_string())?;
                live.maybe_lock();
                (
                    live.state_epoch,
                    live.key_wrapper.clone(),
                    if live.key_wrapper.is_none() {
                        Some(live.data.lock.clone())
                    } else {
                        None
                    },
                )
            };
            // PBKDF2 31 万次迭代在释放 Vault 全局锁后执行，避免阻塞其他只读请求。
            if let Some(wrapper) = wrapper_opt {
                let unwrapped = match unwrap_vault_key(&password, &wrapper) {
                    Ok(key) => key,
                    Err(error) => {
                        throttle.record_failure(now_ms());
                        return Err(error);
                    }
                };
                let mut live = vault
                    .lock()
                    .map_err(|_| "Web vault 锁定失败".to_string())?;
                let result = finish_verified_unlock(&mut live, epoch, unwrapped)?;
                throttle.record_success();
                return Ok(result);
            }
            if let Some(legacy_lock) = legacy_lock_opt {
                if let Err(error) = verify_web_lock_password(&legacy_lock, &password) {
                    throttle.record_failure(now_ms());
                    return Err(error);
                }
                let mut live = vault
                    .lock()
                    .map_err(|_| "Web vault 锁定失败".to_string())?;
                check_unlock_epoch(&live, epoch)?;
                live.protect_key(&password)?;
                live.locked = false;
                live.last_activity_ms = now_ms();
                throttle.record_success();
                return Ok(live.lock_public_state());
            }
        }
        let network_command = matches!(
            command_for_worker.as_str(),
            "sync_preview"
                | "sync_now"
                | "sync_now_mode"
                | "sync_webdav_now_mode"
                | "list_server_versions"
                | "restore_server_version"
        );
        if network_command {
            let mutates_vault = matches!(
                command_for_worker.as_str(),
                "sync_now" | "sync_now_mode" | "sync_webdav_now_mode" | "restore_server_version"
            );
            let (mut worker, original_data) = {
                let mut live = vault
                    .lock()
                    .map_err(|_| "Web vault 锁定失败".to_string())?;
                live.maybe_lock();
                let original_data = if mutates_vault {
                    Some(serde_json::to_vec(&live.data).map_err(|e| e.to_string())?)
                } else {
                    None
                };
                let mut worker = live.clone();
                worker.persist_enabled = false;
                worker.defer_persist = true;
                worker.staged_history.clear();
                (worker, original_data)
            };
            let result = do_command(&mut worker, &command_for_worker, args)?;
            if mutates_vault {
                let mut live = vault
                    .lock()
                    .map_err(|_| "Web vault 锁定失败".to_string())?;
                let current_data = serde_json::to_vec(&live.data).map_err(|e| e.to_string())?;
                if Some(current_data) != original_data {
                    return Err("联网期间本地数据已变化，已保留本地修改，请重新同步".into());
                }
                let previous = live.data.clone();
                let previous_history_index = live.history_index.clone();
                live.data = worker.data;
                live.staged_history = worker.staged_history;
                if let Err(error) = live.save() {
                    live.data = previous;
                    live.history_index = previous_history_index;
                    live.staged_history.clear();
                    return Err(format!(
                        "联网同步结果未能写入本地，已保留同步前本地数据；若远端已更新请重新同步：{error}"
                    ));
                }
            }
            return Ok(result);
        }
        let mut v = vault.lock().map_err(|_| "Web vault 锁定失败".to_string())?;
        run_local_command(&mut v, &command_for_worker, args)
    })
    .await
    .map_err(|error| format!("Web 命令任务异常：{error}"))
    .and_then(|result| result);
    match result {
        Ok(result) => Json(json!({"result":result})).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error":error}))).into_response(),
    }
}

async fn health() -> Json<Value> {
    Json(json!({"ok":true,"service":"pass-web","version":env!("CARGO_PKG_VERSION")}))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 只有无参数启动才初始化异步运行时、加载配置、打开保险库和监听端口。
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => run_server(),
        [flag] if flag == "--version" || flag == "-V" => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [flag, path, name] if flag == "--add-user" => {
            let username = name.to_str().ok_or("用户名必须是有效的 UTF-8 文本")?;
            add_user(FsPath::new(path), username)
        }
        // 不回显传入的参数，避免误输入的敏感内容进入日志。
        _ => Err("用法：pass-web [--version | -V | --add-user 用户配置文件 用户名]，新增用户时密码从标准输入读取".into()),
    }
}

#[tokio::main]
async fn run_server() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = PathBuf::from(env::var("PASS_WEB_DATA_DIR").unwrap_or_else(|_| "./data".into()));
    let static_dir = PathBuf::from(
        env::var("PASS_WEB_STATIC_DIR").unwrap_or_else(|_| "../codex-tauri/dist".into()),
    );
    let host = env::var("PASS_WEB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = env::var("PASS_WEB_PORT")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(53335);
    let token = env::var("PASS_WEB_AUTH_TOKEN").unwrap_or_default();
    let users_path = env::var("PASS_WEB_USERS_FILE")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let secure_cookie = env::var("PASS_WEB_COOKIE_SECURE").as_deref() != Ok("0");
    let auth = users_path
        .map(|path| web_auth::WebAuth::load(FsPath::new(&path), secure_cookie).map(Arc::new))
        .transpose()?;
    let trusted_loopback_proxy = matches!(
        env::var("PASS_WEB_TRUSTED_LOOPBACK_PROXY").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    );
    let require_auth = matches!(
        env::var("PASS_WEB_REQUIRE_AUTH").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    );
    validate_startup_security(
        &host,
        if auth.is_some() {
            "session-auth"
        } else {
            &token
        },
        trusted_loopback_proxy,
        require_auth,
    )?;
    if auth.is_some() && !secure_cookie && !is_loopback_bind_host(&host) {
        return Err("非回环网页登录必须启用 Secure Cookie 并通过 HTTPS 代理访问".into());
    }
    // 尽早打印版本：即使后续 vault 打开失败，也能从日志确认跑的是哪一份构建。
    println!(
        "[Pass v{}] pass-web starting: data_dir={} static_dir={}",
        env!("CARGO_PKG_VERSION"),
        data_dir.display(),
        static_dir.display()
    );
    let default_vault = if auth.is_none() {
        Some(VaultRuntime::open(data_dir.clone())?)
    } else {
        None
    };
    let auth_enabled = auth.is_some() || !token.trim().is_empty();
    let security_config = HttpSecurityConfig::from_env(auth_enabled);
    let max_body_bytes = max_body_bytes_from_env();
    let state = AppState {
        default_vault,
        auth,
        tenants: Arc::new(Mutex::new(BTreeMap::new())),
        data_root: data_dir,
        auth_token: token,
        static_dir,
    };
    let app = Router::new()
        .route("/healthz", get(health))
        .route("/api/session", get(session))
        .route(
            "/api/login",
            post(login).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/logout", post(logout))
        .route("/api/invoke/:command", post(invoke))
        .fallback(any(static_file))
        .with_state(state)
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .layer(middleware::from_fn_with_state(
            security_config,
            security_middleware,
        ))
        .layer(TraceLayer::new_for_http());
    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    // 启动即打印版本，便于从容器日志确认线上实际运行的版本。
    println!(
        "[Pass v{}] pass-web ready: http://{host}:{port}",
        env!("CARGO_PKG_VERSION")
    );
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn versioned_assets_follow_module_imports_and_never_cache_the_entry_page() {
        let root = env::temp_dir().join(format!("pass-web-assets-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(root.join("vendor")).unwrap();
        fs::write(
            root.join("index.html"),
            r#"<link href="/src/styles.css"><script src="/vendor/jsQR.js"></script><script src="/src/main.js"></script>"#,
        )
        .unwrap();
        fs::write(root.join("src/main.js"), "import './app_version.js';").unwrap();
        fs::write(root.join("src/app_version.js"), "version").unwrap();
        fs::write(root.join("src/styles.css"), "body{}").unwrap();
        fs::write(root.join("vendor/jsQR.js"), "qr").unwrap();
        for path in ["/", "/index.html", "/folders/1"] {
            let page = static_response(&root, path);
            assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
            let body = axum::body::to_bytes(page.into_body(), 4096).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            for file in ["src/main.js", "src/styles.css", "vendor/jsQR.js"] {
                assert!(html.contains(&format!("\"{ASSET_PREFIX}{file}\"")));
            }
        }
        // 用浏览器相同的相对地址解析规则，检查二级模块仍指向当前版本。
        let main = Url::parse(&format!("https://localhost{ASSET_PREFIX}src/main.js")).unwrap();
        let version = main.join("./app_version.js").unwrap();
        let module = static_response(&root, version.path());
        assert_eq!(module.status(), StatusCode::OK);
        assert_eq!(
            module.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            axum::body::to_bytes(module.into_body(), 32).await.unwrap(),
            "version"
        );
        let legacy = static_response(&root, "/src/main.js");
        assert_eq!(legacy.headers()[header::CACHE_CONTROL], "no-store");
        for path in [
            "/assets/old/src/main.js",
            &format!("{ASSET_PREFIX}src/missing.js"),
            &format!("{ASSET_PREFIX}index.html"),
            "/vendor/missing.js",
        ] {
            let response = static_response(&root, path);
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn require_webdav_etag_for_existing_guard_contract() {
        let non_empty = Some(b"pass-payload".to_vec());
        let empty = Some(Vec::new());

        assert!(require_webdav_etag_for_existing(&non_empty, &None).is_err());
        assert!(require_webdav_etag_for_existing(&non_empty, &Some("".into())).is_err());
        assert!(require_webdav_etag_for_existing(&non_empty, &Some("etag-valid".into())).is_ok());
        assert!(require_webdav_etag_for_existing(&empty, &None).is_ok());
        assert!(require_webdav_etag_for_existing(&None, &None).is_ok());
    }

    #[test]
    fn self_hosted_upload_limit_uses_advertised_value_or_protocol_default() {
        let mut headers = ReqwestHeaderMap::new();
        assert_eq!(
            advertised_sync_max_body_bytes(&headers),
            DEFAULT_SYNC_SERVER_MAX_BODY_BYTES,
        );
        headers.insert("X-Sync-Max-Body-Bytes", HeaderValue::from_static("2097152"));
        assert_eq!(advertised_sync_max_body_bytes(&headers), 2 * 1024 * 1024);
        headers.insert("X-Sync-Max-Body-Bytes", HeaderValue::from_static("0"));
        assert_eq!(
            advertised_sync_max_body_bytes(&headers),
            DEFAULT_SYNC_SERVER_MAX_BODY_BYTES,
        );
    }

    #[test]
    fn outbox_retry_uses_fresh_idempotency_key_and_reconciles_remote() {
        let dir = std::env::temp_dir().join(format!("pass-web-sync-outbox-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let source_key = "server|https://sync.example";
        let payload = vault.payload();
        let original = new_sync_retry_context(SyncMode::Merge);
        record_sync_outbox_failure(
            &mut vault,
            source_key,
            &payload,
            &original,
            Some("etag-old".into()),
            "connection reset",
        );

        let retry =
            sync_outbox_context_or_wait(&mut vault, source_key, &payload, true, SyncMode::Merge)
                .unwrap()
                .unwrap();
        assert_ne!(retry.idempotency_key, original.idempotency_key);
        assert_eq!(retry.sync_session_id, original.sync_session_id);
        assert_eq!(retry.operation_id, original.operation_id);
        assert!(retry.reconcile_remote);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_sync_failure_persists_an_already_applied_candidate() {
        let dir = std::env::temp_dir().join(format!("pass-web-pending-sync-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let payload = vault.payload();
        let source_key = "server|https://sync.example";
        let context = new_sync_retry_context(SyncMode::Merge);
        let result = pending_sync_failure(
            &mut vault,
            source_key,
            "selfHosted",
            SyncMode::Merge,
            &context,
            &payload,
            visible_accounts(&payload),
            0,
            Some("etag-before-conflict".into()),
            "GET unavailable".into(),
            "pullingRemote",
        );

        assert_eq!(result["report"]["pendingRetry"], true);
        assert_eq!(result["report"]["applied"], true);
        assert_eq!(result["report"]["stage"], "pullingRemote");
        assert_eq!(vault.data.sync_outbox.len(), 1);
        assert_eq!(
            vault.data.sync_outbox[0].payload_sha256,
            sync_outbox_payload_sha256(&payload)
        );
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn creates_empty_vault_and_fixed_folder() {
        let dir = std::env::temp_dir().join(format!("pass-web-test-{}", Uuid::new_v4()));
        let vault = Vault::open(dir.clone()).unwrap();
        assert!(vault.data.folders.iter().any(|f| f.id == FIXED_FOLDER_ID));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn outbox_reconciliation_uses_a_fresh_idempotency_key() {
        let dir = std::env::temp_dir().join(format!("pass-web-sync-outbox-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let source_key = "server|https://sync.example";
        let payload = vault.payload();
        let original = new_sync_retry_context(SyncMode::Merge);
        record_sync_outbox_failure(
            &mut vault,
            source_key,
            &payload,
            &original,
            Some("etag-old".into()),
            "connection reset",
        );

        let retry =
            sync_outbox_context_or_wait(&mut vault, source_key, &payload, true, SyncMode::Merge)
                .unwrap()
                .unwrap();
        assert_ne!(retry.idempotency_key, original.idempotency_key);
        assert_eq!(retry.sync_session_id, original.sync_session_id);
        assert_eq!(retry.operation_id, original.operation_id);
        assert!(retry.reconcile_remote);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn non_loopback_web_bind_requires_access_token() {
        assert!(validate_startup_security("127.0.0.1", "", false, false).is_ok());
        assert!(validate_startup_security("::1", "", false, false).is_ok());
        assert!(validate_startup_security("0.0.0.0", "", false, false).is_err());
        assert!(validate_startup_security("0.0.0.0", "operator-token", false, false).is_ok());
        assert!(validate_startup_security("0.0.0.0", "", true, false).is_ok());
        assert!(validate_startup_security("127.0.0.1", "", false, true).is_err());
    }

    #[test]
    fn instance_guard_reuses_stale_marker_and_releases_kernel_lock() {
        let dir = std::env::temp_dir().join(format!("pass-web-instance-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(INSTANCE_LOCK_FILE);
        fs::write(&marker, b"pid=1 nonce=stale\n").unwrap();

        let first = acquire_instance_guard(&dir).unwrap();
        assert!(acquire_instance_guard(&dir).is_err());
        drop(first);

        let second = acquire_instance_guard(&dir).unwrap();
        drop(second);
        assert!(marker.exists(), "标记文件可以保留，内核锁必须已经释放");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn encrypt_round_trip() {
        let dir = std::env::temp_dir().join(format!("pass-web-crypto-{}", Uuid::new_v4()));
        let raw = b"secret";
        let key = load_or_create_raw_key(&dir).unwrap();
        let enc = encrypt(&key, raw).unwrap();
        assert_eq!(decrypt(&key, &enc).unwrap(), raw);
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn sync_document_round_trips_with_optional_encryption() {
        let document = json!({
            "schema": "pass.sync.bundle.v2",
            "exportedAtMs": 1,
            "payload": SyncPayload::default()
        });
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let encrypted = encrypt_sync_document(&document, key).unwrap();
        assert_eq!(decrypt_sync_document(&encrypted, key).unwrap(), document);
        let plain = encrypt_sync_document(&document, "").unwrap();
        assert_eq!(decrypt_sync_document(&plain, "").unwrap(), document);
        assert!(decrypt_sync_document(&plain, key).is_err());
    }

    #[test]
    fn sync_document_accepts_previous_key_during_rotation() {
        let document = json!({
            "schema": "pass.sync.bundle.v2",
            "exportedAtMs": 1,
            "payload": SyncPayload::default()
        });
        let previous = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let current = URL_SAFE_NO_PAD.encode([1u8; 32]);
        let encrypted = encrypt_sync_document(&document, previous).unwrap();
        assert_eq!(
            decrypt_sync_document_with_fallback(&encrypted, &current, previous).unwrap(),
            document
        );
        assert_eq!(
            decrypt_sync_document_with_fallback(&encrypted, "invalid-current-key", previous)
                .unwrap(),
            document
        );
        assert!(decrypt_sync_document_with_fallback(&encrypted, &current, &current).is_err());
    }

    #[test]
    fn web_sync_outbox_pauses_after_twelve_failures_and_manual_retry_recovers_context() {
        let dir = std::env::temp_dir().join(format!("pass-web-outbox-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let payload = SyncPayload::default();
        let source_key = "server|https://sync.example";
        let context = new_sync_retry_context(SyncMode::Merge);
        for _ in 0..SYNC_OUTBOX_MAX_ATTEMPTS {
            record_sync_outbox_failure(
                &mut vault, source_key, &payload, &context, None, "HTTP 503",
            );
        }
        let paused = vault.data.sync_outbox.first().unwrap().clone();
        assert_eq!(paused.attempts, SYNC_OUTBOX_MAX_ATTEMPTS);
        assert_eq!(paused.status, "paused");
        assert!(sync_outbox_context_or_wait(
            &mut vault,
            source_key,
            &payload,
            false,
            SyncMode::Merge
        )
        .unwrap()
        .is_err());
        let resumed =
            sync_outbox_context_or_wait(&mut vault, source_key, &payload, true, SyncMode::Merge)
                .unwrap()
                .unwrap();
        assert_ne!(resumed.idempotency_key, context.idempotency_key);
        assert_eq!(resumed.sync_session_id, context.sync_session_id);
        assert_eq!(resumed.operation_id, context.operation_id);
        assert!(resumed.reconcile_remote);
        let item = vault.data.sync_outbox.first().unwrap();
        assert_eq!(item.status, "pendingRetry");
        assert_eq!(item.attempts, 0);
        assert_eq!(item.next_retry_at_ms, 0);
        vault.save().unwrap();
        let restarted = Vault::open(dir.clone()).unwrap();
        assert_eq!(restarted.data.sync_outbox.len(), 1);
        assert_eq!(
            restarted.data.sync_outbox[0].idempotency_key,
            context.idempotency_key
        );
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn web_lock_blocks_vault_commands_until_password_unlock() {
        let dir = std::env::temp_dir().join(format!("pass-web-lock-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        do_command(
            &mut vault,
            "lock_enable",
            json!({
                "password": "test-password",
                "confirm": "test-password",
                "idleLockMinutes": 5,
                "lockPolicy": "onceUntilQuit"
            }),
        )
        .unwrap();
        do_command(&mut vault, "lock_now", json!({})).unwrap();
        assert!(do_command(&mut vault, "get_app_state", json!({})).is_err());
        assert!(do_command(&mut vault, "lock_unlock", json!({"password": "wrong"}),).is_err());
        do_command(
            &mut vault,
            "lock_unlock",
            json!({"password": "test-password"}),
        )
        .unwrap();
        assert!(do_command(&mut vault, "get_app_state", json!({})).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn new_folder_member_is_inserted_at_the_front_of_its_own_order() {
        let mut order = vec!["existing".to_string()];
        move_account_to_order_top(&mut order, "added");
        assert_eq!(order, vec!["added", "existing"]);
    }

    #[test]
    fn permanent_delete_keeps_tombstone_and_clears_secrets() {
        let mut account = PasswordAccount {
            record_id: Some("stable-account-id".into()),
            password: "secret".into(),
            totp_secret: "totp".into(),
            recovery_codes: "codes".into(),
            ..Default::default()
        };
        mark_account_permanently_deleted(&mut account, 1234, "Web test");
        assert_eq!(account.resolved_record_id(), "stable-account-id");
        assert!(account.is_deleted);
        assert!(account.is_permanently_deleted);
        assert_eq!(account.deleted_at_ms, Some(1234));
        assert_eq!(account.deleted_device_name, "Web test");
        assert_eq!(account.updated_at_ms, 1234);
        assert_eq!(account.last_operated_device_name, "Web test");
        assert!(account.password.is_empty());
        assert!(account.totp_secret.is_empty());
        assert!(account.recovery_codes.is_empty());
    }

    #[test]
    fn browser_csv_import_allows_optional_credentials() {
        let csv = "url,username,password,note\nhttps://www.Example.com/login,alice,secret,hello\nhttps://github.com,,,\n";
        let imported = imported_accounts_from_csv(csv).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0].canonical_site, "example.com");
        assert_eq!(imported[0].username, "alice");
        assert_eq!(imported[0].password, "secret");
        assert_eq!(imported[1].canonical_site, "github.com");
        assert!(imported[1].username.is_empty());
        assert!(imported[1].password.is_empty());
    }

    #[test]
    fn master_password_preserves_leading_and_trailing_spaces() {
        let dir = std::env::temp_dir().join(format!("pass-web-lock-space-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let password = "  secret-pass  ";
        do_command(
            &mut vault,
            "lock_enable",
            json!({
                "password": password,
                "confirm": password,
                "idleLockMinutes": 5,
                "lockPolicy": "onceUntilQuit",
                "preferBiometrics": false,
                "backgroundLockDelaySeconds": 0
            }),
        )
        .unwrap();
        vault.locked = true;
        assert!(verify_web_lock_password(&vault.data.lock, password).is_ok());
        assert!(verify_web_lock_password(&vault.data.lock, password.trim()).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn locked_web_vault_removes_raw_key_and_requires_password_after_restart() {
        let dir = std::env::temp_dir().join(format!("pass-web-wrapped-key-{}", Uuid::new_v4()));
        let password = "  secret-pass  ";
        let mut vault = Vault::open(dir.clone()).unwrap();
        do_command(
            &mut vault,
            "lock_enable",
            json!({"password": password, "confirm": password}),
        )
        .unwrap();
        assert!(!dir.join(KEY_FILE).exists());
        assert!(dir.join(KEY_WRAPPER_FILE).exists());

        let mut restarted = Vault::open(dir.clone()).unwrap();
        assert!(restarted.is_locked());
        assert!(do_command(&mut restarted, "get_app_state", json!({})).is_err());
        assert!(do_command(
            &mut restarted,
            "lock_unlock",
            json!({"password": password.trim()})
        )
        .is_err());
        do_command(&mut restarted, "lock_unlock", json!({"password": password})).unwrap();
        assert!(!restarted.is_locked());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn changed_master_password_survives_restart_as_one_commit() {
        let dir = std::env::temp_dir().join(format!("pass-web-change-lock-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        do_command(
            &mut vault,
            "lock_enable",
            json!({"password": "old-password", "confirm": "old-password"}),
        )
        .unwrap();
        do_command(
            &mut vault,
            "lock_change_password",
            json!({
                "oldPassword": "old-password",
                "newPassword": "new-password",
                "confirm": "new-password"
            }),
        )
        .unwrap();
        drop(vault);

        let mut restarted = Vault::open(dir.clone()).unwrap();
        assert!(do_command(
            &mut restarted,
            "lock_unlock",
            json!({"password": "old-password"})
        )
        .is_err());
        do_command(
            &mut restarted,
            "lock_unlock",
            json!({"password": "new-password"}),
        )
        .unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn restart_finishes_interrupted_lock_file_pair_commit() {
        let dir = std::env::temp_dir().join(format!("pass-web-lock-recovery-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        do_command(
            &mut vault,
            "lock_enable",
            json!({"password": "old-password", "confirm": "old-password"}),
        )
        .unwrap();

        let new_password = "new-password";
        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        let lock_key = derive_web_lock_key(new_password, &salt, LOCK_PBKDF2_ITERS);
        vault.data.lock.salt_b64 = STANDARD.encode(salt);
        vault.data.lock.verifier_b64 = STANDARD.encode(Sha256::digest(lock_key));
        let vault_key = vault.key.clone().unwrap();
        let wrapper = wrap_vault_key(new_password, &vault_key).unwrap();
        prepare_lock_transaction(&dir, &vault_key, &vault.data, Some(&wrapper)).unwrap();
        fs::rename(dir.join(LOCK_TRANSACTION_VAULT_FILE), dir.join(VAULT_FILE)).unwrap();
        drop(vault);

        let mut restarted = Vault::open(dir.clone()).unwrap();
        assert!(!dir.join(LOCK_TRANSACTION_FILE).exists());
        do_command(
            &mut restarted,
            "lock_unlock",
            json!({"password": new_password}),
        )
        .unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lock_transaction_rejects_missing_stage_with_stale_target() {
        let dir = std::env::temp_dir().join(format!("pass-web-lock-corrupt-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        vault.data.device_name = "new-state".into();
        let vault_key = vault.key.clone().unwrap();
        prepare_lock_transaction(&dir, &vault_key, &vault.data, None).unwrap();
        fs::remove_file(dir.join(LOCK_TRANSACTION_VAULT_FILE)).unwrap();

        let error = recover_lock_transaction(&dir).expect_err("stale target must be rejected");
        assert!(error.contains("校验失败"));
        assert!(dir.join(LOCK_TRANSACTION_FILE).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_command_rolls_back_memory_state() {
        let dir = std::env::temp_dir().join(format!("pass-web-rollback-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let before = vault.data.device_name.clone();
        // Point the vault at a regular file path so subsequent saves cannot create a data directory.
        let blocked = dir.join("not-a-directory");
        fs::write(&blocked, b"x").unwrap();
        vault.dir = blocked;
        let err = run_local_command(
            &mut vault,
            "set_device_name",
            json!({"deviceName": "ShouldNotPersist"}),
        )
        .expect_err("save should fail");
        assert!(!err.is_empty());
        assert_eq!(vault.data.device_name, before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn account_edit_preserves_independent_field_updates_during_merge() {
        let dir = std::env::temp_dir().join(format!("pass-web-field-clock-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        vault.data.device_name = "Device-A".into();
        let created = do_command(
            &mut vault,
            "create_account",
            json!({"input": {
                "sites": ["field-clock.invalid"],
                "username": "before",
                "password": "synthetic-before",
                "totpSecret": "JBSWY3DPEHPK3PXP",
                "recoveryCodes": "synthetic-recovery",
                "note": "before"
            }}),
        )
        .unwrap();
        let id = created["recordId"].as_str().unwrap().to_string();
        let base = &mut vault.data.accounts[0];
        // 固定旧字段时间，确保测试不依赖运行速度或毫秒级等待。
        base.updated_at_ms = 100;
        base.username_updated_at_ms = 100;
        base.password_updated_at_ms = 100;
        base.totp_updated_at_ms = 100;
        base.recovery_codes_updated_at_ms = 100;
        base.note_updated_at_ms = 100;
        let baseline = vault.payload();

        do_command(
            &mut vault,
            "update_account",
            json!({"id": id, "input": {
                "sites": ["field-clock.invalid"],
                "username": "before",
                "password": "synthetic-A",
                "totpSecret": "JBSWY3DPEHPK3PXP",
                "recoveryCodes": "synthetic-recovery",
                "note": "before"
            }}),
        )
        .unwrap();
        let branch_a = vault.payload();
        let a = &branch_a.accounts[0];
        assert!(a.password_updated_at_ms > 100);
        assert_eq!(a.password_updated_device_name, "Device-A");
        assert_eq!(a.note_updated_at_ms, 100);

        vault.apply_payload(baseline);
        vault.data.device_name = "Device-B".into();
        do_command(
            &mut vault,
            "update_account",
            json!({"id": id, "input": {
                "sites": ["field-clock.invalid"],
                "username": "after-B",
                "password": "synthetic-before",
                "totpSecret": "",
                "recoveryCodes": "",
                "note": "note-B"
            }}),
        )
        .unwrap();
        let branch_b = vault.payload();
        let b = &branch_b.accounts[0];
        assert_eq!(b.password_updated_at_ms, 100);
        assert_eq!(b.username_updated_device_name, "Device-B");
        assert_eq!(b.last_operated_device_name, "Device-B");
        assert_eq!(b.note_updated_device_name, "Device-B");
        assert_eq!(b.totp_updated_device_name, "Device-B");
        assert_eq!(b.recovery_codes_updated_device_name, "Device-B");
        assert!(b.note_updated_at_ms > 100);
        assert!(b.totp_updated_at_ms > 100);
        assert!(b.recovery_codes_updated_at_ms > 100);
        let merged = pass_merge::v2::merge_sync_payloads(branch_a.clone(), branch_b.clone());
        let reversed = pass_merge::v2::merge_sync_payloads(branch_b, branch_a);
        assert_eq!(merged, reversed);
        assert_eq!(merged.accounts.len(), 1);
        let account = &merged.accounts[0];
        assert_eq!(account.password, "synthetic-A");
        assert_eq!(account.username, "after-B");
        assert_eq!(account.note, "note-B");
        assert!(account.totp_secret.is_empty());
        assert!(account.recovery_codes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_business_revision_increments_and_guards_against_stale_expected_revision() {
        let dir = std::env::temp_dir().join(format!("pass-web-revision-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let initial_rev = vault.data.business_revision;

        // Save with expected revision matching current
        vault.save_with_guard(Some(initial_rev)).unwrap();
        assert_eq!(vault.data.business_revision, initial_rev + 1);

        // Stale expected revision must be rejected with LOCAL_CHANGED
        let err = vault
            .save_with_guard(Some(initial_rev))
            .expect_err("Stale revision must be rejected");
        assert!(err.contains("LOCAL_CHANGED"));
        assert!(err.contains(&format!("期望 {initial_rev}")));

        // Valid expected revision succeeds
        vault.save_with_guard(Some(initial_rev + 1)).unwrap();
        assert_eq!(vault.data.business_revision, initial_rev + 2);

        // App state reflects updated revision
        let state = app_state(&vault.data);
        assert_eq!(state.business_revision, initial_rev + 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_editor_cannot_overwrite_fields_or_partially_change_folders() {
        let dir = std::env::temp_dir().join(format!("pass-web-editor-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let initial_revision = vault.data.business_revision;
        let created = run_local_command(
            &mut vault,
            "create_account",
            json!({
                "input": {"sites":["editor.invalid"],"username":"before","note":"before"},
                "expectedRevision": initial_revision,
            }),
        )
        .unwrap();
        let id = created["recordId"].as_str().unwrap().to_string();
        let revision = vault.data.business_revision;
        let first = json!({"id":id,"input":{"sites":["editor.invalid"],"username":"new","note":"new"},
            "folderIds":[FIXED_FOLDER_ID], "expectedRevision":revision});
        run_local_command(&mut vault, "update_account", first).unwrap();
        let after = serde_json::to_value(&vault.data).unwrap();
        let stale = json!({"id":id,"input":{"sites":["editor.invalid"],"username":"stale","note":"stale"},
            "folderIds":[], "expectedRevision":revision});
        assert!(run_local_command(&mut vault, "update_account", stale)
            .unwrap_err()
            .contains("LOCAL_CHANGED"));
        assert_eq!(serde_json::to_value(&vault.data).unwrap(), after);
        let invalid = json!({"id":id,"input":{"sites":["editor.invalid"],"username":"partial"},
            "folderIds":["missing"], "expectedRevision":vault.data.business_revision});
        assert!(run_local_command(&mut vault, "update_account", invalid).is_err());
        assert_eq!(serde_json::to_value(&vault.data).unwrap(), after);
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_preferences_does_not_invalidate_an_account_editor() {
        let dir = std::env::temp_dir().join(format!("pass-web-prefs-revision-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let expected = vault.data.business_revision;
        run_local_command(
            &mut vault,
            "set_device_name",
            json!({"deviceName":"test-device"}),
        )
        .unwrap();
        run_local_command(
            &mut vault,
            "set_ui_prefs",
            json!({"prefs":{"autoSyncIntervalMinutes":0}}),
        )
        .unwrap();
        run_local_command(
            &mut vault,
            "set_sync_settings",
            json!({"settings":{"enabled":false}}),
        )
        .unwrap();
        assert_eq!(vault.data.business_revision, expected);
        run_local_command(
            &mut vault,
            "create_account",
            json!({
                "input":{"sites":["prefs.invalid"],"username":"saved"},"expectedRevision":expected
            }),
        )
        .unwrap();
        assert_eq!(vault.data.business_revision, expected + 1);
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "手动运行合成数据性能与全新目录恢复基线"]
    fn synthetic_vault_performance_and_restore_baseline() {
        for count in [100, 1_000, 10_000, 50_000, 100_000] {
            let dir = std::env::temp_dir().join(format!("pass-web-benchmark-{}", Uuid::new_v4()));
            let mut vault = Vault::open(dir.clone()).unwrap();
            vault.data.accounts = (0..count)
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
            let started = std::time::Instant::now();
            vault.save().unwrap();
            let initial_save_ms = started.elapsed().as_millis();
            let started = std::time::Instant::now();
            let merged = pass_merge::v2::merge_sync_payloads(vault.payload(), vault.payload());
            let merge_ms = started.elapsed().as_millis();
            assert_eq!(merged.accounts.len(), count);
            drop(merged);
            let started = std::time::Instant::now();
            for index in 0..3 {
                run_local_command(
                    &mut vault,
                    "update_account",
                    json!({
                        "id":"synthetic-0", "input":{"sites":["site-0.invalid"],"username":"user-0",
                        "password":"synthetic-only-password","note":format!("edit-{index}")}
                    }),
                )
                .unwrap();
            }
            let edits_ms = started.elapsed().as_millis();
            let expected = vault.payload();
            let bytes = fs::metadata(dir.join(VAULT_FILE)).unwrap().len();
            drop(vault);
            let restored_dir = dir.with_extension("restored");
            fs::create_dir(&restored_dir).unwrap();
            copy_complete_backup(&dir, &restored_dir);
            let total_bytes = directory_bytes(&restored_dir);
            let started = std::time::Instant::now();
            let restored = Vault::open(restored_dir.clone()).unwrap();
            let restore_ms = started.elapsed().as_millis();
            assert_eq!(restored.payload(), expected);
            assert_eq!(restored.history_index.bases.len(), 2);
            assert!(total_bytes < bytes * 3);
            println!("VAULT_BASELINE accounts={count} initial_save_ms={initial_save_ms} merge_ms={merge_ms} three_edits_ms={edits_ms} restore_ms={restore_ms} encrypted_bytes={bytes} total_bytes={total_bytes}");
            drop(restored);
            fs::remove_dir_all(dir).unwrap();
            fs::remove_dir_all(restored_dir).unwrap();
        }
    }

    #[test]
    fn browser_exports_leave_no_plaintext_files_in_data_dir() {
        let dir = std::env::temp_dir().join(format!("pass-web-export-clean-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(
            &mut vault,
            "create_account",
            json!({"input": {"sites": ["export-secret.invalid"], "username": "alice", "password": "do-not-write-to-disk"}}),
        )
        .unwrap();

        for (cmd, args) in [
            ("export_csv", json!({})),
            ("export_csv_to_path", json!({"path": null})),
            (
                "export_browser_csv_cmd",
                json!({"format": "chrome", "path": null}),
            ),
            ("export_sync_bundle", json!({"path": null})),
        ] {
            let result = run_local_command(&mut vault, cmd, args).unwrap();
            let b64 = result["downloadBase64"].as_str().unwrap();
            let decoded = String::from_utf8(STANDARD.decode(b64).unwrap()).unwrap();
            assert!(
                decoded.contains("do-not-write-to-disk"),
                "{cmd} 下载载荷应包含数据"
            );
        }

        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            !entries
                .iter()
                .any(|name| name.ends_with(".csv") || name.starts_with("pass-sync-bundle-")),
            "浏览器导出不应在服务端数据目录残留明文文件：{entries:?}"
        );
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lock_now_and_idle_timeout_clear_memory_and_preserve_policy() {
        let dir = std::env::temp_dir().join(format!("pass-web-lock-clear-{}", Uuid::new_v4()));
        let password = "  memory-wipe-master  ";
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(
            &mut vault,
            "create_account",
            json!({"input": {"sites": ["secret.invalid"], "username": "bob", "password": "live-secret"}}),
        )
        .unwrap();
        run_local_command(
            &mut vault,
            "lock_enable",
            json!({
                "password": password,
                "confirm": password,
                "lockPolicy": "idleTimeout",
                "idleLockMinutes": 7,
                "backgroundLockDelaySeconds": 45
            }),
        )
        .unwrap();

        let state = run_local_command(&mut vault, "lock_now", json!({})).unwrap();
        assert_eq!(state["locked"], true);
        assert_eq!(state["lockPolicy"], "idleTimeout");
        assert_eq!(state["idleLockMinutes"], 7);
        assert!(vault.key.is_none(), "锁定后必须清除内存中的数据密钥");
        assert!(
            vault.data.accounts.is_empty(),
            "锁定后必须清除内存中的明文账号"
        );
        assert!(
            vault.history_index.undo.is_empty(),
            "锁定后必须清除内存中的历史索引"
        );

        run_local_command(&mut vault, "lock_unlock", json!({"password": password})).unwrap();
        assert_eq!(vault.data.accounts.len(), 1);
        assert_eq!(vault.history_index.undo.len(), 1);

        // 模拟空闲超时超过 7 分钟，再次检查状态必须触发自动锁定并清内存。
        vault.last_activity_ms = now_ms() - 8 * 60_000;
        let idle_state = run_local_command(&mut vault, "get_lock_state", json!({})).unwrap();
        assert_eq!(idle_state["locked"], true);
        assert_eq!(idle_state["idleLockMinutes"], 7);
        assert!(vault.key.is_none());
        assert!(vault.data.accounts.is_empty());

        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn separated_history_store_caps_files_and_supports_undo_redo_snapshot_and_migration() {
        let dir = std::env::temp_dir().join(format!("pass-web-history-sep-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let created = run_local_command(
            &mut vault,
            "create_account",
            json!({"input": {"sites": ["hist.invalid"], "username": "u0", "note": "n0"}}),
        )
        .unwrap();
        let id = created["recordId"].as_str().unwrap().to_string();
        for idx in 1..=105 {
            run_local_command(
                &mut vault,
                "update_account",
                json!({"id": id, "input": {"sites": ["hist.invalid"], "username": "u0", "note": format!("n{idx}")}}),
            )
            .unwrap();
        }
        assert_eq!(
            vault.history_index.undo.len(),
            history_store::MAX_UNDO_ENTRIES
        );
        assert_eq!(
            vault.history_index.snapshots.len(),
            history_store::MAX_SNAPSHOT_ENTRIES
        );
        assert!(vault.data.undo.is_empty(), "主库不再内嵌 undo");
        assert!(vault.data.snapshots.is_empty(), "主库不再内嵌 snapshots");
        let history_files = fs::read_dir(dir.join(history_store::HISTORY_DIR_NAME))
            .unwrap()
            .count();
        assert!(
            history_files <= history_store::MAX_UNDO_ENTRIES + history_store::MAX_SNAPSHOT_ENTRIES,
            "淘汰的旧历史文件应已被回收：{history_files}"
        );

        // 撤销、重做、快照恢复均走分条加密历史
        run_local_command(&mut vault, "undo_last_operation", json!({})).unwrap();
        assert_eq!(vault.data.accounts[0].note, "n104");
        run_local_command(&mut vault, "redo_last_operation", json!({})).unwrap();
        assert_eq!(vault.data.accounts[0].note, "n105");
        let snaps = run_local_command(&mut vault, "list_local_snapshots", json!({})).unwrap();
        let oldest_snap = snaps.as_array().unwrap().last().unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        run_local_command(
            &mut vault,
            "restore_local_snapshot",
            json!({"snapshotId": oldest_snap}),
        )
        .unwrap();
        assert_ne!(vault.data.accounts[0].note, "n105");

        // 兼容旧版单文件内嵌 undo/snapshots 的自动迁移
        let legacy_dir =
            std::env::temp_dir().join(format!("pass-web-legacy-hist-{}", Uuid::new_v4()));
        let mut legacy = Vault::open(legacy_dir.clone()).unwrap();
        let key = legacy.key.clone().unwrap();
        legacy.data.undo.push(HistoryItem {
            id: "legacy-u1".into(),
            title: "旧撤销".into(),
            created_at_ms: 100,
            payload: legacy.payload(),
        });
        legacy.data.snapshots.push(LocalSnapshot {
            id: "legacy-s1".into(),
            created_at_ms: 200,
            reason: "旧快照".into(),
            payload: legacy.payload(),
        });
        legacy.data.history_index = None;
        save_data(&legacy_dir, &key, &legacy.data).unwrap();
        drop(legacy);
        let migrated = Vault::open(legacy_dir.clone()).unwrap();
        assert!(migrated.data.undo.is_empty());
        assert!(migrated.data.snapshots.is_empty());
        assert_eq!(migrated.history_index.undo.len(), 1);
        assert_eq!(migrated.history_index.snapshots.len(), 1);

        drop(vault);
        drop(migrated);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(legacy_dir).unwrap();
    }

    #[test]
    fn restore_complete_backup_rejects_corrupt_history_and_truncated_vault() {
        let dir = std::env::temp_dir().join(format!("pass-restore-drill-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let made = run_local_command(
            &mut vault,
            "create_account",
            json!({"input":{"sites":["restore.invalid"],"note":"before"}}),
        )
        .unwrap();
        run_local_command(
            &mut vault,
            "update_account",
            json!({"id":made["recordId"],"input":{"sites":["restore.invalid"],"note":"after"}}),
        )
        .unwrap();
        let expected = vault.payload();
        drop(vault);
        let copy = dir.with_extension("copy");
        copy_complete_backup(&dir, &copy);
        let mut restored = Vault::open(copy.clone()).unwrap();
        assert_eq!(restored.payload(), expected);
        run_local_command(&mut restored, "undo_last_operation", json!({})).unwrap();
        assert_eq!(restored.data.accounts[0].note, "before");
        run_local_command(&mut restored, "redo_last_operation", json!({})).unwrap();
        assert_eq!(restored.payload(), expected);
        // 故障只注入独立副本，原始备份随后还要能恢复。
        for file in fs::read_dir(copy.join(history_store::HISTORY_DIR_NAME)).unwrap() {
            fs::write(file.unwrap().path(), b"truncated").unwrap();
        }
        assert!(run_local_command(&mut restored, "undo_last_operation", json!({})).is_err());
        assert_eq!(restored.payload(), expected);
        drop(restored);
        fs::write(copy.join(VAULT_FILE), b"truncated").unwrap();
        assert!(Vault::open(copy.clone()).is_err());
        assert_eq!(fs::read(copy.join(VAULT_FILE)).unwrap(), b"truncated");
        assert_eq!(Vault::open(dir.clone()).unwrap().payload(), expected);
        fs::remove_dir_all(copy).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    // 完整复制分条加密历史与快照，避免只测主库而漏掉恢复依赖。
    fn copy_complete_backup(from: &FsPath, to: &FsPath) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                copy_complete_backup(&path, &to.join(entry.file_name()));
            } else if entry.file_name() != INSTANCE_LOCK_FILE {
                fs::copy(path, to.join(entry.file_name())).unwrap();
            }
        }
    }

    fn directory_bytes(dir: &FsPath) -> u64 {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let file = entry.unwrap();
                if file.path().is_dir() {
                    directory_bytes(&file.path())
                } else {
                    file.metadata().unwrap().len()
                }
            })
            .sum()
    }

    #[test]
    fn failed_business_write_preserves_redo_payload_and_disk_index() {
        let dir = std::env::temp_dir().join(format!("pass-web-failed-redo-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let created = run_local_command(
            &mut vault,
            "create_account",
            json!({"input":{"sites":["synthetic.invalid"],"note":"before"}}),
        )
        .unwrap();
        run_local_command(&mut vault, "update_account",
            json!({"id":created["recordId"],"input":{"sites":["synthetic.invalid"],"note":"after"}})).unwrap();
        run_local_command(&mut vault, "undo_last_operation", json!({})).unwrap();
        let index = vault.history_index.clone();
        let original = fs::read(dir.join(VAULT_FILE)).unwrap();
        // 模拟其他事务未恢复导致主库保存失败，不能提前发布历史或删除重做文件。
        fs::write(dir.join(LOCK_TRANSACTION_FILE), b"{}").unwrap();
        assert!(
            run_local_command(&mut vault, "create_folder", json!({"name":"must-fail"})).is_err()
        );
        assert_eq!(vault.history_index, index);
        assert_eq!(fs::read(dir.join(VAULT_FILE)).unwrap(), original);
        fs::remove_file(dir.join(LOCK_TRANSACTION_FILE)).unwrap();
        drop(vault);
        let mut reopened = Vault::open(dir.clone()).unwrap();
        assert_eq!(reopened.history_index, index);
        run_local_command(&mut reopened, "redo_last_operation", json!({})).unwrap();
        assert_eq!(reopened.data.accounts[0].note, "after");
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_undo_and_redo_leave_memory_and_disk_identical() {
        for command in ["undo_last_operation", "redo_last_operation"] {
            let dir =
                std::env::temp_dir().join(format!("pass-web-failed-history-{}", Uuid::new_v4()));
            let mut vault = Vault::open(dir.clone()).unwrap();
            let created = run_local_command(
                &mut vault,
                "create_account",
                json!({"input":{"sites":["synthetic.invalid"],"note":"before"}}),
            )
            .unwrap();
            run_local_command(&mut vault, "update_account",
                json!({"id":created["recordId"],"input":{"sites":["synthetic.invalid"],"note":"after"}})).unwrap();
            if command == "redo_last_operation" {
                run_local_command(&mut vault, "undo_last_operation", json!({})).unwrap();
            }
            let previous_data = serde_json::to_value(&vault.data).unwrap();
            let previous_index = vault.history_index.clone();
            let original_path = dir.join("original-vault.enc");
            fs::rename(dir.join(VAULT_FILE), &original_path).unwrap();
            fs::create_dir(dir.join(VAULT_FILE)).unwrap();
            assert!(run_local_command(&mut vault, command, json!({})).is_err());
            assert_eq!(serde_json::to_value(&vault.data).unwrap(), previous_data);
            assert_eq!(vault.history_index, previous_index);
            fs::remove_dir(dir.join(VAULT_FILE)).unwrap();
            fs::rename(original_path, dir.join(VAULT_FILE)).unwrap();
            drop(vault);
            let mut reopened = Vault::open(dir.clone()).unwrap();
            assert_eq!(serde_json::to_value(&reopened.data).unwrap(), previous_data);
            assert_eq!(reopened.history_index, previous_index);
            run_local_command(&mut reopened, command, json!({})).unwrap();
            drop(reopened);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn external_history_index_migrates_with_backup_and_has_one_commit_point() {
        let dir = std::env::temp_dir().join(format!("pass-web-index-migrate-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(&mut vault, "create_folder", json!({"name":"retained"})).unwrap();
        let key = vault.key.clone().unwrap();
        let original_index = vault.history_index.clone();
        history_store::save_index(&dir, &key, &original_index).unwrap();
        vault.data.history_index = None;
        save_data(&dir, &key, &vault.data).unwrap();
        let legacy_bytes = fs::read(dir.join(VAULT_FILE)).unwrap();
        let backup_dir = dir.join(format!(
            "history-migration-backup-{}",
            &sha256_hex(&legacy_bytes)[..16]
        ));
        drop(vault);
        let reopened = Vault::open(dir.clone()).unwrap();
        assert_eq!(reopened.history_index, original_index);
        assert!(reopened.data.history_index.is_some());
        assert_eq!(fs::read(backup_dir.join(VAULT_FILE)).unwrap(), legacy_bytes);
        assert_eq!(fs::read(backup_dir.join(KEY_FILE)).unwrap(), key.as_slice());
        assert!(backup_dir.join("history").is_dir());
        drop(reopened);
        // 迁移后的旧独立索引无论缺失还是损坏，都不能覆盖主库中的真实索引。
        fs::write(dir.join(history_store::HISTORY_INDEX_FILE), b"obsolete").unwrap();
        let mut reopened = Vault::open(dir.clone()).unwrap();
        assert_eq!(reopened.history_index, original_index);
        run_local_command(&mut reopened, "undo_last_operation", json!({})).unwrap();
        run_local_command(
            &mut reopened,
            "lock_enable",
            json!({"password":"backup-master","confirm":"backup-master"}),
        )
        .unwrap();
        assert!(
            !backup_dir.join(KEY_FILE).exists(),
            "启用保护后旧迁移备份也不能保留裸密钥"
        );
        let wrapper = read_key_wrapper(&backup_dir).unwrap().unwrap();
        assert!(unwrap_vault_key("wrong-master", &wrapper).is_err());
        let backup_key = unwrap_vault_key("backup-master", &wrapper).unwrap();
        assert!(load_data(&backup_dir, &backup_key).is_ok());
        let restore_dir =
            std::env::temp_dir().join(format!("pass-web-restored-{}", Uuid::new_v4()));
        fs::create_dir(&restore_dir).unwrap();
        for entry in fs::read_dir(&backup_dir).unwrap() {
            let entry = entry.unwrap();
            let target = restore_dir.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir(&target).unwrap();
                for item in fs::read_dir(entry.path()).unwrap() {
                    let item = item.unwrap();
                    fs::copy(item.path(), target.join(item.file_name())).unwrap();
                }
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
        let mut restored_backup = Vault::open(restore_dir.clone()).unwrap();
        run_local_command(
            &mut restored_backup,
            "lock_unlock",
            json!({"password":"backup-master"}),
        )
        .unwrap();
        run_local_command(&mut restored_backup, "lock_change_password",
            json!({"oldPassword":"backup-master","newPassword":"restored-master","confirm":"restored-master"})).unwrap();
        assert!(restored_backup.data.lock.enabled);
        drop(restored_backup);
        fs::remove_dir_all(restore_dir).unwrap();
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_verified_unlock_cannot_overwrite_password_change_save_or_relock() {
        let dir = std::env::temp_dir().join(format!("pass-web-unlock-cas-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(
            &mut vault,
            "lock_enable",
            json!({"password":"old-master","confirm":"old-master"}),
        )
        .unwrap();
        let captured_epoch = vault.state_epoch;
        let verified_key =
            unwrap_vault_key("old-master", vault.key_wrapper.as_ref().unwrap()).unwrap();
        run_local_command(
            &mut vault,
            "lock_change_password",
            json!({"oldPassword":"old-master","newPassword":"new-master","confirm":"new-master"}),
        )
        .unwrap();
        assert!(
            finish_verified_unlock(&mut vault, captured_epoch, verified_key.clone())
                .unwrap_err()
                .contains("LOCAL_CHANGED")
        );
        run_local_command(&mut vault, "lock_change_password",
            json!({"oldPassword":"new-master","newPassword":"third-master","confirm":"third-master"})).unwrap();
        let captured_epoch = vault.state_epoch;
        run_local_command(&mut vault, "create_folder", json!({"name":"latest"})).unwrap();
        assert!(finish_verified_unlock(&mut vault, captured_epoch, verified_key.clone()).is_err());
        assert!(vault
            .data
            .folders
            .iter()
            .any(|folder| folder.name == "latest"));
        let captured_epoch = vault.state_epoch;
        run_local_command(&mut vault, "lock_now", json!({})).unwrap();
        assert!(finish_verified_unlock(&mut vault, captured_epoch, verified_key).is_err());
        assert!(vault.key.is_none());
        assert!(vault.data.accounts.is_empty());
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn verified_unlock_after_idle_timeout_refreshes_activity_before_lock_check() {
        let dir = std::env::temp_dir().join(format!("pass-web-idle-unlock-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(&mut vault, "lock_enable",
            json!({"password":"idle-master","confirm":"idle-master","lockPolicy":"idleTimeout","idleLockMinutes":1})).unwrap();
        run_local_command(
            &mut vault,
            "create_folder",
            json!({"name":"preserved-after-idle"}),
        )
        .unwrap();
        vault.last_activity_ms = now_ms() - 120_000;
        vault.maybe_lock();
        assert!(vault.key.is_none());
        let epoch = vault.state_epoch;
        let key = unwrap_vault_key("idle-master", vault.key_wrapper.as_ref().unwrap()).unwrap();
        let state = finish_verified_unlock(&mut vault, epoch, key).unwrap();
        assert_eq!(state["locked"], false);
        assert!(vault.last_activity_ms >= now_ms() - 5_000);
        let state = run_local_command(&mut vault, "get_app_state", json!({})).unwrap();
        assert!(state["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|folder| folder["name"] == "preserved-after-idle"));
        // 直接命令解锁也必须刷新过期时间，不能只修复 HTTP 解锁分支。
        vault.last_activity_ms = now_ms() - 120_000;
        vault.maybe_lock();
        let state = run_local_command(&mut vault, "lock_unlock", json!({"password":"idle-master"}))
            .unwrap();
        assert_eq!(state["locked"], false);
        assert!(!vault.is_locked());
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_write_after_idle_timeout_does_not_resurrect_secrets() {
        let dir = std::env::temp_dir().join(format!("pass-web-idle-failure-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(&mut vault, "lock_enable",
            json!({"password":"idle-master","confirm":"idle-master","lockPolicy":"idleTimeout","idleLockMinutes":1})).unwrap();
        vault.last_activity_ms = now_ms() - 120_000;
        assert!(
            run_local_command(&mut vault, "create_folder", json!({"name":"forbidden"})).is_err()
        );
        assert!(vault.key.is_none());
        assert!(vault.locked);
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_business_mutations_enforce_expected_revision() {
        let dir = std::env::temp_dir().join(format!("pass-web-cas-all-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let created = run_local_command(
            &mut vault,
            "create_account",
            json!({"input": {"sites": ["cas.invalid"], "username": "u1"}}),
        )
        .unwrap();
        let id = created["recordId"].as_str().unwrap().to_string();
        let folder =
            run_local_command(&mut vault, "create_folder", json!({"name": "Work"})).unwrap();
        let folder_id = folder["id"].as_str().unwrap().to_string();
        let stale_rev = vault.data.business_revision - 1;

        for (cmd, args) in [
            (
                "soft_delete_account",
                json!({"id": id, "expectedRevision": stale_rev}),
            ),
            (
                "soft_delete_accounts",
                json!({"accountIds": [id], "expectedRevision": stale_rev}),
            ),
            (
                "set_accounts_folders",
                json!({"accountIds": [id], "folderIds": [folder_id], "expectedRevision": stale_rev}),
            ),
            (
                "set_accounts_pinned",
                json!({"accountIds": [id], "pinned": true, "expectedRevision": stale_rev}),
            ),
            (
                "toggle_account_pin",
                json!({"id": id, "expectedRevision": stale_rev}),
            ),
            (
                "rename_folder",
                json!({"id": folder_id, "name": "Renamed", "expectedRevision": stale_rev}),
            ),
            (
                "delete_folder",
                json!({"id": folder_id, "expectedRevision": stale_rev}),
            ),
            (
                "reorder_accounts",
                json!({"orderedIds": [id], "scopeId": "all", "expectedRevision": stale_rev}),
            ),
            (
                "reorder_folders",
                json!({"orderedIds": [FIXED_FOLDER_ID, folder_id], "expectedRevision": stale_rev}),
            ),
            (
                "undo_last_operation",
                json!({"expectedRevision": stale_rev}),
            ),
            (
                "import_browser_csv_text",
                json!({"content": "url,username,password\nhttps://a.invalid,u,p\n", "expectedRevision": stale_rev}),
            ),
            (
                "import_google_authenticator_totp",
                json!({"entries": [{"site":"ga.invalid","username":"u","secret":"JBSWY3DPEHPK3PXP"}], "expectedRevision": stale_rev}),
            ),
        ] {
            let err = run_local_command(&mut vault, cmd, args)
                .expect_err(&format!("{cmd} 必须拒绝过期 expectedRevision"));
            assert!(
                err.contains("LOCAL_CHANGED"),
                "{cmd} 错误应为 LOCAL_CHANGED，实际：{err}"
            );
        }
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn csv_and_totp_imports_populate_membership_and_normalized_order() {
        let dir = std::env::temp_dir().join(format!("pass-web-import-norm-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        run_local_command(
            &mut vault,
            "import_browser_csv_text",
            json!({"content": "url,username,password\nhttps://csv-norm.invalid,alice,pass1\n"}),
        )
        .unwrap();
        let csv_acc = vault
            .data
            .accounts
            .iter()
            .find(|a| a.canonical_site == "csv-norm.invalid")
            .unwrap();
        let csv_id = account_key(csv_acc);
        assert!(csv_acc.folder_ids.iter().any(|f| f == FIXED_FOLDER_ID));
        assert!(csv_acc
            .folder_membership_states
            .contains_key(&FIXED_FOLDER_ID.to_ascii_lowercase()));
        assert!(vault
            .data
            .all_regular_account_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&csv_id)));

        run_local_command(
            &mut vault,
            "import_google_authenticator_totp",
            json!({"entries": [{"site": "totp-norm.invalid", "username": "bob", "secret": "JBSWY3DPEHPK3PXP"}]}),
        )
        .unwrap();
        let totp_acc = vault
            .data
            .accounts
            .iter()
            .find(|a| a.canonical_site == "totp-norm.invalid")
            .unwrap();
        let totp_id = account_key(totp_acc);
        assert!(totp_acc
            .folder_membership_states
            .contains_key(&FIXED_FOLDER_ID.to_ascii_lowercase()));
        assert_eq!(
            vault
                .data
                .all_regular_account_ids
                .first()
                .map(String::as_str),
            Some(totp_id.to_ascii_lowercase().as_str())
        );
        let fixed_folder = vault
            .data
            .folders
            .iter()
            .find(|f| f.id == FIXED_FOLDER_ID)
            .unwrap();
        assert_eq!(
            fixed_folder.regular_account_ids.first().map(String::as_str),
            Some(totp_id.to_ascii_lowercase().as_str())
        );

        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "手动运行满历史（100次编辑+20快照）压力基线"]
    fn synthetic_vault_full_history_100_edits_baseline() {
        let dir = std::env::temp_dir().join(format!("pass-web-full-hist-{}", Uuid::new_v4()));
        let mut vault = Vault::open(dir.clone()).unwrap();
        let count = 1_000usize;
        vault.data.accounts = (0..count)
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
        let initial_bytes = fs::metadata(dir.join(VAULT_FILE)).unwrap().len();
        let started = std::time::Instant::now();
        for index in 0..100 {
            run_local_command(
                &mut vault,
                "update_account",
                json!({
                    "id":"synthetic-0", "input":{"sites":["site-0.invalid"],"username":"user-0",
                    "password":"synthetic-only-password","note":format!("full-hist-{index}")}
                }),
            )
            .unwrap();
        }
        let edits_100_ms = started.elapsed().as_millis();
        let after_bytes = fs::metadata(dir.join(VAULT_FILE)).unwrap().len();
        assert!(
            after_bytes < initial_bytes * 2,
            "分条历史后主库体积不应随 100 次编辑线性暴涨：{initial_bytes} -> {after_bytes}"
        );
        let read_started = std::time::Instant::now();
        for _ in 0..50 {
            let _ = run_local_command(&mut vault, "get_lock_state", json!({})).unwrap();
        }
        let fifty_reads_ms = read_started.elapsed().as_millis();
        let total_bytes = directory_bytes(&dir);
        assert!(total_bytes > after_bytes && total_bytes < initial_bytes * 7);
        assert_eq!(vault.history_index.bases.len(), 95);
        println!("FULL_HISTORY_BASELINE total_bytes={total_bytes} accounts={count} edits_100_ms={edits_100_ms} fifty_reads_ms={fifty_reads_ms} vault_before={initial_bytes} vault_after={after_bytes}");
        drop(vault);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod sync_regression_tests;
