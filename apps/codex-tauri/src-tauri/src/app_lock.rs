//! App lock: PBKDF2-SHA256 password verifier + idle lock policy.
//! Also derives a session key to encrypt sync secrets at rest.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(target_os = "macos")]
use tauri::{AppHandle, Manager};
use zeroize::Zeroizing;

use crate::{local_vault, vault_key};

const LOCK_FILE: &str = "app_lock.json";
const SECRETS_FILE: &str = "sync_secrets.enc";
const BIOMETRIC_SESSION_FILE: &str = "biometric_session.enc";
const PBKDF2_ITERS: u32 = 310_000;
const SALT_LEN: usize = 16;
const KEY_LEN: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// Lock behaviours shared with the older Swift desktop client.
///
/// Values are camel-cased on disk and over Tauri IPC so the frontend does not
/// need platform-specific translations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum AppLockPolicy {
    /// Keep the current session unlocked until the application exits or the
    /// user explicitly locks it.
    #[default]
    OnceUntilQuit,
    /// Lock after a configured period without user activity.
    IdleTimeout,
    /// Lock immediately when the main window is no longer focused.
    OnBackground,
}

// Tauri builds before lock policies existed always used an idle timeout.
// Preserve that behaviour for existing users rather than silently weakening
// their current lock setting after the upgrade.
fn legacy_lock_policy() -> AppLockPolicy {
    AppLockPolicy::IdleTimeout
}

fn default_prefer_biometrics() -> bool {
    true
}

// Default grace period between losing window focus and locking under the
// OnBackground policy. Avoids locking on transient focus loss (Spotlight,
// quick copy-paste) while still protecting an app left in the background.
fn default_background_lock_delay_seconds() -> u32 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppLockPublicState {
    pub enabled: bool,
    pub locked: bool,
    pub idle_lock_minutes: u32,
    pub has_password: bool,
    pub lock_policy: AppLockPolicy,
    pub prefer_biometrics: bool,
    #[serde(default = "default_background_lock_delay_seconds")]
    pub background_lock_delay_seconds: u32,
    /// Biometric unlock is ready (session key sealed after a successful password unlock).
    #[serde(default)]
    pub biometric_ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppLockRecord {
    enabled: bool,
    salt_b64: String,
    verifier_b64: String,
    iterations: u32,
    idle_lock_minutes: u32,
    #[serde(default = "legacy_lock_policy")]
    lock_policy: AppLockPolicy,
    #[serde(default = "default_prefer_biometrics")]
    prefer_biometrics: bool,
    #[serde(default = "default_background_lock_delay_seconds")]
    background_lock_delay_seconds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wrapped_vault_key: Option<vault_key::WrappedKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unprotected_vault_key: Option<String>,
}

#[derive(Debug, Default)]
struct SessionInner {
    unlocked: bool,
    /// Session key used to decrypt sync secrets while unlocked (32 bytes).
    session_key: Option<Zeroizing<[u8; KEY_LEN]>>,
    last_activity_ms: i64,
    /// When the main window last lost focus while OnBackground is active.
    /// `None` means the window is currently focused (or focus is irrelevant).
    blurred_since_ms: Option<i64>,
    failed_unlock_attempts: u32,
    unlock_locked_until_ms: i64,
}

const UNLOCK_FREE_ATTEMPTS: u32 = 3;
const UNLOCK_BASE_COOLDOWN_MS: i64 = 1_000;
const UNLOCK_MAX_COOLDOWN_MS: i64 = 60_000;

pub struct AppLockState {
    inner: Mutex<SessionInner>,
}

impl Default for AppLockState {
    fn default() -> Self {
        Self {
            inner: Mutex::new(SessionInner {
                unlocked: false,
                session_key: None,
                last_activity_ms: now_ms(),
                blurred_since_ms: None,
                failed_unlock_attempts: 0,
                unlock_locked_until_ms: 0,
            }),
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOCK_FILE)
}

fn secrets_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SECRETS_FILE)
}

/// Replace a private state file only after its complete new contents have been
/// written. Both lock records and wrapped sync credentials use this helper so
/// a crash cannot leave a truncated JSON document behind.
fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "内部文件名无效".to_string())?;
    let mut random = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut random);
    let temp = path.with_file_name(format!(
        ".{file_name}.{:016x}.tmp",
        u64::from_le_bytes(random)
    ));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    if let Err(error) = crate::durable_fs::replace_file(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    if let Some(parent) = path.parent() {
        crate::durable_fs::sync_directory(parent).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn load_record(data_dir: &Path) -> Option<AppLockRecord> {
    let raw = std::fs::read_to_string(lock_path(data_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_record(data_dir: &Path, record: &AppLockRecord) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = lock_path(data_dir);
    let raw = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    write_private_file_atomic(&path, raw.as_bytes())
}

fn remove_raw_vault_key(data_dir: &Path) -> Result<(), String> {
    let path = data_dir.join(local_vault::KEY_FILE);
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| format!("删除裸数据密钥失败: {e}"))?;
        crate::durable_fs::sync_directory(data_dir).map_err(|e| e.to_string())?;
    }
    // 旧指纹缓存依赖裸数据密钥，升级后必须由系统钥匙串重新建立。
    let legacy = data_dir.join(BIOMETRIC_SESSION_FILE);
    if legacy.exists() {
        std::fs::remove_file(legacy).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct ProtectionBackup {
    version: u32,
    lock: AppLockRecord,
    files: std::collections::BTreeMap<String, vault_key::WrappedKey>,
    integrity: vault_key::WrappedKey,
}

impl ProtectionBackup {
    /// 文件名、文件密文和锁参数一起认证，拒绝删文件、调换文件名或篡改参数。
    fn manifest_digest(&self) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(&(self.version, &self.lock, &self.files))
            .map_err(|e| e.to_string())?;
        Ok(Sha256::digest(bytes).to_vec())
    }
}

/// 仅清理本次新建的恢复临时目录；成功发布后原临时路径已经不存在。
struct RestoreStaging(PathBuf);

impl Drop for RestoreStaging {
    fn drop(&mut self) {
        vault_key::clear(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn backup_before_protection(
    data_dir: &Path,
    record: &AppLockRecord,
    master: &[u8; KEY_LEN],
) -> Result<(), String> {
    fn collect(
        root: &Path,
        dir: &Path,
        master: &[u8; KEY_LEN],
        files: &mut std::collections::BTreeMap<String, vault_key::WrappedKey>,
    ) -> Result<(), String> {
        for item in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            let path = item.path();
            let kind = item.file_type().map_err(|e| e.to_string())?;
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or("备份文件名无效")?;
            if name == "protected-backups"
                || name.ends_with(".lock")
                || name.ends_with("-wal")
                || name.ends_with("-shm")
                || name.ends_with(".tmp")
                || name == BIOMETRIC_SESSION_FILE
            {
                continue;
            }
            if kind.is_symlink() {
                return Err("备份目录包含符号链接，拒绝跨目录读取".into());
            }
            if kind.is_dir() {
                collect(root, &path, master, files)?;
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let bytes = Zeroizing::new(if name == "pass-tauri.db" {
                // 用 SQLite 一致性快照包含 WAL 中已提交的修改。
                let temporary = root.join(format!(".backup-{}.tmp", uuid::Uuid::new_v4()));
                let conn = rusqlite::Connection::open(&path).map_err(|e| e.to_string())?;
                conn.execute("VACUUM INTO ?1", [temporary.to_string_lossy().as_ref()])
                    .map_err(|e| format!("备份数据库失败: {e}"))?;
                let result = std::fs::read(&temporary).map_err(|e| e.to_string());
                let _ = std::fs::remove_file(temporary);
                result?
            } else {
                std::fs::read(&path).map_err(|e| e.to_string())?
            });
            let relative = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            files.insert(relative, vault_key::wrap(master, &bytes)?);
        }
        Ok(())
    }
    let mut files = std::collections::BTreeMap::new();
    collect(data_dir, data_dir, master, &mut files)?;
    let mut backup = ProtectionBackup {
        version: 2,
        lock: record.clone(),
        files,
        integrity: vault_key::wrap(master, &[])?,
    };
    backup.integrity = vault_key::wrap(master, &backup.manifest_digest()?)?;
    let target = data_dir.join("protected-backups").join(format!(
        "before-key-protection-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(target.parent().ok_or("备份路径无父目录")?)
        .map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(&backup).map_err(|e| e.to_string())?;
    local_vault::write_private_atomically(&target, &bytes)?;
    eprintln!("已保存主密码加密恢复备份: {}", target.display());
    Ok(())
}

pub fn restore_protection_backup(
    backup: &Path,
    target: &Path,
    password: &str,
) -> Result<(), String> {
    let backup: ProtectionBackup =
        serde_json::from_slice(&std::fs::read(backup).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if backup.version != 2 {
        return Err("恢复备份版本不支持".into());
    }
    let salt = STANDARD
        .decode(&backup.lock.salt_b64)
        .map_err(|e| e.to_string())?;
    let key = Zeroizing::new(derive_key(password, &salt, backup.lock.iterations)?);
    if !timing_eq(
        verifier_from_key(&key).as_bytes(),
        backup.lock.verifier_b64.as_bytes(),
    ) {
        return Err("恢复备份主密码错误".into());
    }
    let authenticated = vault_key::unwrap(&key, &backup.integrity)?;
    if !timing_eq(&authenticated, &backup.manifest_digest()?) {
        return Err("恢复备份清单认证失败，拒绝恢复不完整或被修改的数据".into());
    }
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(target)
    };
    if target.symlink_metadata().is_ok() {
        return Err("恢复目标必须是新的空路径".into());
    }
    // 先全部认证解密，再创建目标，错误密码或损坏备份不能留下半份恢复结果。
    let mut files = Vec::new();
    for (name, wrapped) in backup.files {
        let relative = Path::new(&name);
        if name.is_empty()
            || relative
                .components()
                .any(|value| !matches!(value, std::path::Component::Normal(_)))
        {
            return Err("备份含越界路径".into());
        }
        files.push((relative.to_path_buf(), vault_key::unwrap(&key, &wrapped)?));
    }
    let parent = target.parent().ok_or("恢复目标没有父目录")?;
    let staging_path = parent.join(format!(".pass-restore-{}.tmp", uuid::Uuid::new_v4()));
    std::fs::create_dir(&staging_path).map_err(|e| format!("创建恢复临时目录失败: {e}"))?;
    let staging = RestoreStaging(staging_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staging.0, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    for (name, bytes) in files {
        local_vault::write_private_atomically(&staging.0.join(name), &bytes)?;
    }
    // 完成后立即保护旧格式备份中的数据密钥。
    let data_key = Zeroizing::new(local_vault::load_or_create_key(&staging.0)?);
    let mut record = backup.lock;
    record.enabled = true;
    record.unprotected_vault_key = None;
    record.wrapped_vault_key = Some(vault_key::wrap(&key, data_key.as_ref())?);
    save_record(&staging.0, &record)?;
    remove_raw_vault_key(&staging.0)?;
    crate::durable_fs::publish_new_directory(&staging.0, &target).map_err(|e| e.to_string())?;
    crate::durable_fs::sync_directory(parent).map_err(|e| e.to_string())?;
    eprintln!("主密码加密备份已完整恢复到新目录: {}", target.display());
    Ok(())
}

fn derive_key(password: &str, salt: &[u8], iterations: u32) -> Result<[u8; KEY_LEN], String> {
    if salt.len() != SALT_LEN || !(100_000..=2_000_000).contains(&iterations) {
        return Err("锁配置的派生参数无效".into());
    }
    let mut key = [0u8; KEY_LEN];
    pbkdf2::<HmacSha256>(password.as_bytes(), salt, iterations, &mut key)
        .map_err(|e| format!("PBKDF2 failed: {e}"))?;
    Ok(key)
}

fn verifier_from_key(key: &[u8; KEY_LEN]) -> String {
    let digest = Sha256::digest(key);
    STANDARD.encode(digest)
}

fn timing_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        d |= x ^ y;
    }
    d == 0
}

impl AppLockState {
    pub fn public_state(&self, data_dir: &Path) -> AppLockPublicState {
        let record = load_record(data_dir);
        let invalid_record = lock_path(data_dir).exists() && record.is_none();
        let enabled = invalid_record || record.as_ref().map(|r| r.enabled).unwrap_or(false);
        let has_password = record.is_some();
        let idle = record
            .as_ref()
            .map(|r| r.idle_lock_minutes)
            .unwrap_or(5)
            .clamp(1, 60);
        let policy = record.as_ref().map(|r| r.lock_policy).unwrap_or_default();
        let prefer_biometrics = record
            .as_ref()
            .map(|r| r.prefer_biometrics)
            .unwrap_or_else(default_prefer_biometrics);
        let background_delay = record
            .as_ref()
            .map(|r| r.background_lock_delay_seconds)
            .unwrap_or_else(default_background_lock_delay_seconds)
            .clamp(0, 3600);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if invalid_record {
            guard.unlocked = false;
            guard.session_key = None;
        }
        if enabled {
            match policy {
                AppLockPolicy::IdleTimeout => {
                    // Auto-lock on idle
                    let elapsed = now_ms().saturating_sub(guard.last_activity_ms);
                    if guard.unlocked && elapsed >= (idle as i64) * 60_000 {
                        guard.unlocked = false;
                        guard.session_key = None;
                    }
                }
                AppLockPolicy::OnBackground => {
                    // Lock once the window has stayed unfocused past the grace
                    // period, so transient focus loss (Spotlight, quick
                    // copy-paste) does not force a re-unlock.
                    if let Some(since) = guard.blurred_since_ms {
                        let elapsed = now_ms().saturating_sub(since);
                        if guard.unlocked && elapsed >= (background_delay as i64) * 1000 {
                            guard.unlocked = false;
                            guard.session_key = None;
                            guard.blurred_since_ms = None;
                        }
                    }
                }
                AppLockPolicy::OnceUntilQuit => {}
            }
        } else {
            // Lock disabled → treat as unlocked for vault access
            guard.unlocked = true;
        }
        if enabled && !guard.unlocked {
            vault_key::clear(data_dir);
            guard.session_key = None;
        }
        AppLockPublicState {
            enabled,
            locked: enabled && !guard.unlocked,
            idle_lock_minutes: idle,
            has_password,
            lock_policy: policy,
            prefer_biometrics,
            background_lock_delay_seconds: background_delay,
            biometric_ready: data_dir.join("biometric-keychain-ready").is_file(),
        }
    }

    pub fn touch(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.last_activity_ms = now_ms();
        }
    }

    pub fn require_unlocked(&self, data_dir: &Path) -> Result<(), String> {
        let st = self.public_state(data_dir);
        if st.locked {
            return Err("应用已锁定，请先解锁".into());
        }
        self.touch();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enable(
        &self,
        data_dir: &Path,
        password: &str,
        confirm: &str,
        idle_lock_minutes: u32,
        lock_policy: AppLockPolicy,
        prefer_biometrics: bool,
        background_lock_delay_seconds: u32,
    ) -> Result<AppLockPublicState, String> {
        if load_record(data_dir).is_some_and(|record| record.enabled) {
            return Err("应用锁已启用，请先关闭后再设置新的主密码".into());
        }
        if password.is_empty() {
            return Err("请输入主密码".into());
        }
        if password != confirm {
            return Err("两次输入的主密码不一致".into());
        }
        let mut salt = [0u8; SALT_LEN];
        rand::thread_rng().fill_bytes(&mut salt);
        let key = derive_key(password, &salt, PBKDF2_ITERS)?;
        let record = AppLockRecord {
            enabled: true,
            salt_b64: STANDARD.encode(salt),
            verifier_b64: verifier_from_key(&key),
            iterations: PBKDF2_ITERS,
            idle_lock_minutes: idle_lock_minutes.clamp(1, 60),
            lock_policy,
            prefer_biometrics,
            background_lock_delay_seconds: background_lock_delay_seconds.clamp(0, 3600),
            wrapped_vault_key: None,
            unprotected_vault_key: None,
        };
        let mut record = record;
        let data_key = local_vault::load_or_create_key(data_dir)?;
        backup_before_protection(data_dir, &record, &key)?;
        record.wrapped_vault_key = Some(vault_key::wrap(&key, &data_key)?);
        save_record(data_dir, &record)?;
        vault_key::cache(data_dir, data_key)?;
        remove_raw_vault_key(data_dir)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.unlocked = true;
        guard.session_key = Some(Zeroizing::new(key));
        guard.last_activity_ms = now_ms();
        guard.blurred_since_ms = None;
        drop(guard);
        // Re-seal any plaintext secrets with the new session key if present.
        Ok(self.public_state(data_dir))
    }

    /// Disable after the caller has already verified the password and safely
    /// migrated any session-key-encrypted data out of the lock domain.
    pub fn disable_unlocked(&self, data_dir: &Path) -> Result<AppLockPublicState, String> {
        let data_key = local_vault::load_or_create_key(data_dir)?;
        if let Some(mut record) = load_record(data_dir) {
            // 关闭保护和释放裸密钥同文件原子提交，避免中断时状态与保护范围矛盾。
            record.enabled = false;
            record.wrapped_vault_key = None;
            record.unprotected_vault_key = Some(STANDARD.encode(data_key));
            save_record(data_dir, &record)?;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.unlocked = true;
        drop(guard);
        Ok(self.public_state(data_dir))
    }

    pub fn unlock(&self, data_dir: &Path, password: &str) -> Result<AppLockPublicState, String> {
        let mut record = load_record(data_dir).ok_or_else(|| "尚未设置主密码".to_string())?;
        if !record.enabled {
            let _ = std::fs::remove_file(data_dir.join("biometric-keychain-ready"));
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.unlocked = true;
            drop(guard);
            return Ok(self.public_state(data_dir));
        }
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = now_ms();
            if guard.unlock_locked_until_ms > now {
                let wait_secs = (guard.unlock_locked_until_ms - now + 999) / 1000;
                return Err(format!(
                    "主密码连续错误次数过多，请等待 {wait_secs} 秒后重试"
                ));
            }
        }
        let salt = STANDARD
            .decode(&record.salt_b64)
            .map_err(|_| "锁配置损坏".to_string())?;
        let key = derive_key(password, &salt, record.iterations)?;
        let expected = STANDARD
            .decode(&record.verifier_b64)
            .map_err(|_| "锁配置损坏".to_string())?;
        let actual = Sha256::digest(key);
        if !timing_eq(&actual, &expected) {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.failed_unlock_attempts = guard.failed_unlock_attempts.saturating_add(1);
            if guard.failed_unlock_attempts > UNLOCK_FREE_ATTEMPTS {
                let shift = (guard.failed_unlock_attempts - UNLOCK_FREE_ATTEMPTS - 1).min(6);
                let cooldown = UNLOCK_BASE_COOLDOWN_MS
                    .saturating_mul(1_i64 << shift)
                    .min(UNLOCK_MAX_COOLDOWN_MS);
                guard.unlock_locked_until_ms = now_ms().saturating_add(cooldown);
            }
            return Err("主密码错误".into());
        }
        let data_key = if let Some(wrapped) = &record.wrapped_vault_key {
            let raw = vault_key::unwrap(&key, wrapped)?;
            <[u8; KEY_LEN]>::try_from(raw.as_slice()).map_err(|_| "数据密钥长度无效")?
        } else {
            let raw = local_vault::load_or_create_key(data_dir)?;
            backup_before_protection(data_dir, &record, &key)?;
            record.wrapped_vault_key = Some(vault_key::wrap(&key, &raw)?);
            record.unprotected_vault_key = None;
            save_record(data_dir, &record)?;
            raw
        };
        vault_key::cache(data_dir, data_key)?;
        remove_raw_vault_key(data_dir)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.unlocked = true;
        guard.session_key = Some(Zeroizing::new(key));
        guard.last_activity_ms = now_ms();
        guard.failed_unlock_attempts = 0;
        guard.unlock_locked_until_ms = 0;
        drop(guard);
        if secrets_path(data_dir).is_file() {
            let (token, sync_key) = self.open_sync_secrets(data_dir)?;
            self.seal_sync_secrets(data_dir, &token, &sync_key)?;
        }
        Ok(self.public_state(data_dir))
    }

    #[cfg(target_os = "macos")]
    pub fn store_biometric_key(&self, app: &AppHandle) -> Result<(), String> {
        let key = self.session_key()?;
        let dir = crate::app_data_dir(app)?;
        run_biometric_helper_cmd(
            app,
            &["--store", &biometric_service(&dir)],
            Some(&STANDARD.encode(key)),
        )?;
        local_vault::write_private_atomically(&dir.join("biometric-keychain-ready"), b"1")
    }

    #[cfg(not(target_os = "macos"))]
    pub fn store_biometric_key(&self, _app: &tauri::AppHandle) -> Result<(), String> {
        Err("当前平台不支持指纹解锁".into())
    }

    #[cfg(target_os = "macos")]
    pub fn unlock_biometric(
        &self,
        app: &AppHandle,
        data_dir: &Path,
    ) -> Result<AppLockPublicState, String> {
        let raw = run_biometric_helper_cmd(app, &["--load", &biometric_service(data_dir)], None)?;
        let bytes = STANDARD
            .decode(raw.trim())
            .map_err(|_| "指纹解锁返回的会话密钥无效".to_string())?;
        if bytes.len() != KEY_LEN {
            return Err("指纹解锁返回的会话密钥长度无效".into());
        }
        let record = load_record(data_dir).ok_or_else(|| "尚未设置主密码".to_string())?;
        if !record.enabled {
            return Ok(self.public_state(data_dir));
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&bytes);
        if !timing_eq(
            &Sha256::digest(key),
            &STANDARD
                .decode(&record.verifier_b64)
                .map_err(|_| "指纹凭据无效")?,
        ) {
            return Err("指纹凭据已过期，请用主密码解锁".into());
        }
        let wrapped = record
            .wrapped_vault_key
            .as_ref()
            .ok_or("请先用主密码完成数据密钥升级")?;
        let data_key = vault_key::unwrap(&key, wrapped)?;
        vault_key::cache(
            data_dir,
            <[u8; KEY_LEN]>::try_from(data_key.as_slice()).map_err(|_| "数据密钥无效")?,
        )?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.unlocked = true;
        guard.session_key = Some(Zeroizing::new(key));
        guard.last_activity_ms = now_ms();
        guard.failed_unlock_attempts = 0;
        guard.unlock_locked_until_ms = 0;
        drop(guard);
        Ok(self.public_state(data_dir))
    }

    #[cfg(not(target_os = "macos"))]
    pub fn unlock_biometric(
        &self,
        _app: &tauri::AppHandle,
        _data_dir: &Path,
    ) -> Result<AppLockPublicState, String> {
        Err("当前平台不支持指纹解锁".into())
    }

    #[cfg(target_os = "macos")]
    pub fn clear_biometric_key(&self, app: &AppHandle) -> Result<(), String> {
        let dir = crate::app_data_dir(app)?;
        let _ = std::fs::remove_file(dir.join(BIOMETRIC_SESSION_FILE));
        run_biometric_helper_cmd(app, &["--delete", &biometric_service(&dir)], None)?;
        let _ = std::fs::remove_file(dir.join("biometric-keychain-ready"));
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn clear_biometric_key(&self, _app: &tauri::AppHandle) -> Result<(), String> {
        Ok(())
    }

    pub fn lock_now(&self, data_dir: &Path) -> AppLockPublicState {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.unlocked = false;
        guard.session_key = None;
        vault_key::clear(data_dir);
        drop(guard);
        self.public_state(data_dir)
    }

    pub fn set_preferences(
        &self,
        data_dir: &Path,
        lock_policy: AppLockPolicy,
        idle_lock_minutes: u32,
        prefer_biometrics: bool,
        background_lock_delay_seconds: u32,
    ) -> Result<(), String> {
        let mut record = load_record(data_dir).ok_or_else(|| "尚未设置主密码".to_string())?;
        record.lock_policy = lock_policy;
        record.idle_lock_minutes = idle_lock_minutes.clamp(1, 60);
        record.prefer_biometrics = prefer_biometrics;
        record.background_lock_delay_seconds = background_lock_delay_seconds.clamp(0, 3600);
        save_record(data_dir, &record)
    }

    /// Called from Tauri's cross-platform window lifecycle when the main window
    /// loses focus. Under OnBackground with a zero delay this locks at once;
    /// otherwise it just records when focus was lost so `public_state` can lock
    /// after the grace period elapses. Transient focus loss (Spotlight, quick
    /// copy-paste) that regains focus before the delay never locks.
    pub fn note_window_blurred(&self, data_dir: &Path) -> AppLockPublicState {
        let record = load_record(data_dir);
        let policy = record.as_ref().map(|r| r.lock_policy).unwrap_or_default();
        if policy != AppLockPolicy::OnBackground {
            return self.public_state(data_dir);
        }
        let delay = record
            .as_ref()
            .map(|r| r.background_lock_delay_seconds)
            .unwrap_or_else(default_background_lock_delay_seconds)
            .clamp(0, 3600);
        if delay == 0 {
            return self.lock_now(data_dir);
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.blurred_since_ms.is_none() {
                guard.blurred_since_ms = Some(now_ms());
            }
        }
        self.public_state(data_dir)
    }

    /// Called when the main window regains focus: cancels a pending background
    /// lock so a brief switch away does not force a re-unlock.
    pub fn note_window_focused(&self, data_dir: &Path) -> AppLockPublicState {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.blurred_since_ms = None;
        }
        self.public_state(data_dir)
    }

    /// Change the master password in-place without ever writing sync secrets to
    /// disk in plaintext. Verifies the old password, decrypts the sealed sync
    /// secrets with the current session key, derives a new session key from the
    /// new password, and re-seals the secrets under it. All within one unlocked
    /// session, so there is no disable→enable round-trip and no plaintext window.
    pub fn change_password(
        &self,
        data_dir: &Path,
        old_password: &str,
        new_password: &str,
        confirm: &str,
    ) -> Result<AppLockPublicState, String> {
        let mut record = load_record(data_dir).ok_or_else(|| "尚未设置主密码".to_string())?;
        if !record.enabled {
            return Err("应用锁未启用".into());
        }
        if new_password.is_empty() {
            return Err("请输入新的主密码".into());
        }
        if new_password != confirm {
            return Err("两次输入的新主密码不一致".into());
        }
        // Verify the old password against the stored verifier.
        let old_salt = STANDARD
            .decode(&record.salt_b64)
            .map_err(|_| "锁配置损坏".to_string())?;
        let old_key = derive_key(old_password, &old_salt, record.iterations)?;
        let expected = STANDARD
            .decode(&record.verifier_b64)
            .map_err(|_| "锁配置损坏".to_string())?;
        if !timing_eq(&Sha256::digest(old_key), &expected) {
            return Err("原主密码错误".into());
        }
        let data_key = if let Some(wrapped) = &record.wrapped_vault_key {
            let raw = vault_key::unwrap(&old_key, wrapped)?;
            <[u8; KEY_LEN]>::try_from(raw.as_slice()).map_err(|_| "数据密钥长度无效")?
        } else {
            local_vault::load_or_create_key(data_dir)?
        };
        // Load the currently sealed secrets under the OLD session key before we
        // swap keys. Establish the old key as the session key so open works even
        // if the app was unlocked via biometrics.
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.unlocked = true;
            guard.session_key = Some(Zeroizing::new(old_key));
        }
        let has_sealed_secrets = secrets_path(data_dir).is_file();
        let (token, encryption_key) = self.open_sync_secrets(data_dir)?;
        // Prepare a dual-slot file first. Before the record switch the old
        // verifier still opens slot 0; after it, the new verifier opens slot 1.
        // Thus either side of the atomic record replacement remains recoverable.
        let mut new_salt = [0u8; SALT_LEN];
        rand::thread_rng().fill_bytes(&mut new_salt);
        let new_key = derive_key(new_password, &new_salt, PBKDF2_ITERS)?;
        if has_sealed_secrets {
            let plain = sync_secret_plain(&token, &encryption_key)?;
            let dual_file = serde_json::json!({
                "v": 3,
                "slots": [
                    seal_sync_secret_slot(&old_key, &plain)?,
                    seal_sync_secret_slot(&new_key, &plain)?,
                ],
            });
            let bytes = serde_json::to_vec_pretty(&dual_file).map_err(|e| e.to_string())?;
            write_private_file_atomic(&secrets_path(data_dir), &bytes)?;
        }

        // The lock record itself is atomically replaced only after the dual
        // ciphertext has been written successfully.
        record.salt_b64 = STANDARD.encode(new_salt);
        record.verifier_b64 = verifier_from_key(&new_key);
        record.iterations = PBKDF2_ITERS;
        record.wrapped_vault_key = Some(vault_key::wrap(&new_key, &data_key)?);
        record.unprotected_vault_key = None;
        let _ = std::fs::remove_file(data_dir.join("biometric-keychain-ready"));
        save_record(data_dir, &record)?;
        vault_key::cache(data_dir, data_key)?;
        remove_raw_vault_key(data_dir)?;
        // Install the new session key. The v3 file is intentionally retained;
        // 提交后压缩为新槽。崩溃遗留双槽会在下一次成功解锁时清理。
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.unlocked = true;
            guard.session_key = Some(Zeroizing::new(new_key));
            guard.last_activity_ms = now_ms();
        }
        if has_sealed_secrets {
            self.seal_sync_secrets(data_dir, &token, &encryption_key)?;
        }
        Ok(self.public_state(data_dir))
    }

    /// Delete secrets that were encrypted with the session key after their
    /// plaintext replacement has been durably saved by the caller.
    pub fn clear_sync_secrets(&self, data_dir: &Path) -> Result<(), String> {
        let path = secrets_path(data_dir);
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| format!("删除旧同步密钥失败: {e}"))?;
        }
        Ok(())
    }

    fn session_key(&self) -> Result<[u8; KEY_LEN], String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .session_key
            .as_ref()
            .map(|key| **key)
            .ok_or_else(|| "未解锁，无法访问加密密钥".to_string())
    }

    /// Encrypt sensitive sync fields for disk when lock is enabled.
    pub fn seal_sync_secrets(
        &self,
        data_dir: &Path,
        auth_token: &str,
        encryption_key: &str,
    ) -> Result<(), String> {
        let record = load_record(data_dir);
        if record.as_ref().map(|r| r.enabled).unwrap_or(false) {
            let key = self.session_key()?;
            let plain = sync_secret_plain(auth_token, encryption_key)?;
            let file = serde_json::json!({ "v": 1, "slot": seal_sync_secret_slot(&key, &plain)? });
            let path = secrets_path(data_dir);
            let bytes = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
            write_private_file_atomic(&path, &bytes)?;
        }
        Ok(())
    }

    pub fn open_sync_secrets(&self, data_dir: &Path) -> Result<(String, String), String> {
        let path = secrets_path(data_dir);
        if !path.exists() {
            return Ok((String::new(), String::new()));
        }
        let record = load_record(data_dir);
        if !record.as_ref().map(|r| r.enabled).unwrap_or(false) {
            // Should not normally use enc file without lock; try read as plain json fallback
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if v.get("authToken").is_some() {
                        return Ok((
                            v.get("authToken")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            v.get("encryptionKey")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                        ));
                    }
                }
            }
        }
        let key = self.session_key()?;
        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let file: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("同步密钥文件损坏: {e}"))?;
        // v1 stored nonce/ct at the top level; v2 stores one slot and v3
        // keeps old+new slots briefly during master-password rotation. Trying
        // each authenticated slot is safe: AES-GCM rejects the wrong key.
        let slots: Vec<&serde_json::Value> =
            if let Some(values) = file.get("slots").and_then(|v| v.as_array()) {
                values.iter().collect()
            } else if let Some(slot) = file.get("slot") {
                vec![slot]
            } else {
                vec![&file]
            };
        for slot in slots {
            if let Ok(plain) = open_sync_secret_slot(&key, slot) {
                return parse_sync_secret_plain(&plain);
            }
        }
        Err("解密同步密钥失败，请解锁后重试".into())
    }
}

fn sync_secret_plain(auth_token: &str, encryption_key: &str) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&serde_json::json!({
        "authToken": auth_token,
        "encryptionKey": encryption_key,
    }))
    .map_err(|e| e.to_string())
}

fn seal_sync_secret_slot(key: &[u8; KEY_LEN], plain: &[u8]) -> Result<serde_json::Value, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain,
                aad: b"pass.tauri.sync_secrets.v1",
            },
        )
        .map_err(|e| format!("加密同步密钥失败: {e}"))?;
    Ok(serde_json::json!({
        "nonceB64": STANDARD.encode(nonce),
        "ctB64": STANDARD.encode(ct),
    }))
}

fn open_sync_secret_slot(key: &[u8; KEY_LEN], slot: &serde_json::Value) -> Result<Vec<u8>, String> {
    let nonce = STANDARD
        .decode(slot.get("nonceB64").and_then(|x| x.as_str()).unwrap_or(""))
        .map_err(|_| "nonce 无效".to_string())?;
    let ct = STANDARD
        .decode(slot.get("ctB64").and_then(|x| x.as_str()).unwrap_or(""))
        .map_err(|_| "密文无效".to_string())?;
    if nonce.len() != 12 {
        return Err("nonce 长度无效".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ct,
                aad: b"pass.tauri.sync_secrets.v1",
            },
        )
        .map_err(|_| "解密失败".to_string())
}

fn parse_sync_secret_plain(plain: &[u8]) -> Result<(String, String), String> {
    let value: serde_json::Value =
        serde_json::from_slice(plain).map_err(|e| format!("密钥 JSON 无效: {e}"))?;
    Ok((
        value
            .get("authToken")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        value
            .get("encryptionKey")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    ))
}

#[cfg(target_os = "macos")]
fn biometric_helper_path(app: &AppHandle) -> Result<PathBuf, String> {
    let resource_path = app
        .path()
        .resource_dir()
        .map_err(|e| format!("解析应用资源目录失败: {e}"))?
        .join("resources/pass-biometric-helper");
    let source_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/pass-biometric-helper");
    [resource_path, source_path]
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| "指纹解锁组件未安装，请重新打包应用".into())
}

#[cfg(target_os = "macos")]
fn biometric_service(dir: &Path) -> String {
    format!(
        "com.pixian5.pass.vault.{}",
        STANDARD.encode(Sha256::digest(dir.to_string_lossy().as_bytes()))
    )
}

#[cfg(target_os = "macos")]
fn run_biometric_helper_cmd(
    app: &AppHandle,
    args: &[&str],
    input: Option<&str>,
) -> Result<String, String> {
    let helper = biometric_helper_path(app)?;
    let mut command = Command::new(helper);
    command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动指纹解锁组件失败: {e}"))?;
    if let Some(input) = input {
        use std::io::Write;
        child
            .stdin
            .take()
            .ok_or("指纹组件输入不可用")?
            .write_all(input.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("等待指纹解锁结果失败: {e}"))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if message.is_empty() {
            "指纹解锁失败".into()
        } else {
            message
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Probe whether Touch ID / biometrics can be used (no prompt).
#[cfg(target_os = "macos")]
pub fn biometric_available(app: &AppHandle) -> bool {
    run_biometric_helper_cmd(app, &["--check"], None).is_ok()
}

#[cfg(not(target_os = "macos"))]
pub fn biometric_available(_app: &tauri::AppHandle) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("pass-tauri-app-lock-{name}-{}", now_ms()));
        std::fs::create_dir_all(&path).expect("create temporary lock directory");
        path
    }

    #[test]
    fn protected_directory_copy_requires_password_and_backup_restores() {
        let dir = test_dir("whole-vault");
        let cipher = local_vault::encrypt_text(&dir, "test.account", "synthetic-account").unwrap();
        std::fs::write(dir.join("record.enc"), &cipher).unwrap();
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                " master ",
                " master ",
                5,
                AppLockPolicy::OnceUntilQuit,
                false,
                60,
            )
            .unwrap();
        assert!(!dir.join(local_vault::KEY_FILE).exists());
        let copied = dir.with_extension("copied");
        std::fs::create_dir(&copied).unwrap();
        for name in ["app_lock.json", "record.enc"] {
            std::fs::copy(dir.join(name), copied.join(name)).unwrap();
        }
        assert!(local_vault::decrypt_text(&copied, "test.account", &cipher).is_err());
        let copy_state = AppLockState::default();
        assert!(copy_state.unlock(&copied, "master").is_err());
        copy_state.unlock(&copied, " master ").unwrap();
        assert_eq!(
            local_vault::decrypt_text(&copied, "test.account", &cipher)
                .unwrap()
                .unwrap(),
            "synthetic-account"
        );
        let backup = std::fs::read_dir(dir.join("protected-backups"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let restored = dir.with_extension("restored");
        assert!(restore_protection_backup(&backup, &restored, "wrong").is_err());
        assert!(!restored.exists());
        let original_backup = std::fs::read(&backup).unwrap();
        let mut tampered: ProtectionBackup = serde_json::from_slice(&original_backup).unwrap();
        let removed = tampered.files.remove("record.enc").unwrap();
        tampered.files.insert("renamed.enc".into(), removed);
        let tampered_path = dir.join("tampered-backup.json");
        std::fs::write(&tampered_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(restore_protection_backup(&tampered_path, &restored, " master ").is_err());
        assert!(!restored.exists());
        let parent_file = dir.join("not-a-directory");
        std::fs::write(&parent_file, b"preserve").unwrap();
        assert!(
            restore_protection_backup(&backup, &parent_file.join("restored"), " master ").is_err()
        );
        assert_eq!(std::fs::read(&parent_file).unwrap(), b"preserve");
        // 制造目录和文件的冲突；即使失败发生在部分文件落盘后也不能发布目标。
        let mut conflicting: ProtectionBackup = serde_json::from_slice(&original_backup).unwrap();
        conflicting.files.insert(
            "record.enc/child".into(),
            vault_key::wrap(
                &derive_key(
                    " master ",
                    &STANDARD.decode(&conflicting.lock.salt_b64).unwrap(),
                    conflicting.lock.iterations,
                )
                .unwrap(),
                b"synthetic-child",
            )
            .unwrap(),
        );
        let master = derive_key(
            " master ",
            &STANDARD.decode(&conflicting.lock.salt_b64).unwrap(),
            conflicting.lock.iterations,
        )
        .unwrap();
        conflicting.integrity =
            vault_key::wrap(&master, &conflicting.manifest_digest().unwrap()).unwrap();
        std::fs::write(&tampered_path, serde_json::to_vec(&conflicting).unwrap()).unwrap();
        let failed_target = dir.join("failed-restore");
        assert!(restore_protection_backup(&tampered_path, &failed_target, " master ").is_err());
        assert!(!failed_target.exists());
        assert!(std::fs::read_dir(&dir).unwrap().all(|item| !item
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".pass-restore-")));
        restore_protection_backup(&backup, &restored, " master ").unwrap();
        assert!(restore_protection_backup(&backup, &restored, " master ").is_err());
        assert!(!restored.join(local_vault::KEY_FILE).exists());
        let restored_state = AppLockState::default();
        restored_state.unlock(&restored, " master ").unwrap();
        assert_eq!(
            local_vault::decrypt_text(&restored, "test.account", &cipher)
                .unwrap()
                .unwrap(),
            "synthetic-account"
        );
        restored_state.disable_unlocked(&restored).unwrap();
        vault_key::clear(&restored);
        assert_eq!(
            local_vault::decrypt_text(&restored, "test.account", &cipher)
                .unwrap()
                .unwrap(),
            "synthetic-account"
        );
        for path in [&dir, &copied, &restored] {
            vault_key::clear(path);
            std::fs::remove_dir_all(path).unwrap();
        }
    }

    #[test]
    fn malformed_derivation_parameters_fail_before_expensive_work() {
        assert!(derive_key("synthetic", &[0; SALT_LEN], 0).is_err());
        assert!(derive_key("synthetic", &[0; SALT_LEN], u32::MAX).is_err());
        assert!(derive_key("synthetic", &[0; 8], PBKDF2_ITERS).is_err());
    }

    #[test]
    fn interrupted_key_protection_finishes_on_next_unlock() {
        let dir = test_dir("interrupted-protection");
        let cipher = local_vault::encrypt_text(&dir, "test.account", "before-crash").unwrap();
        let raw = std::fs::read(dir.join(local_vault::KEY_FILE)).unwrap();
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "old",
                "old",
                5,
                AppLockPolicy::OnceUntilQuit,
                false,
                60,
            )
            .unwrap();
        let old_record = std::fs::read(lock_path(&dir)).unwrap();
        state.seal_sync_secrets(&dir, "token", "sync-key").unwrap();
        state.change_password(&dir, "old", "new", "new").unwrap();
        let new_record = std::fs::read(lock_path(&dir)).unwrap();
        // 模拟记录提交后的裸密钥清理中断，下次解锁必须收尾。
        std::fs::write(dir.join(local_vault::KEY_FILE), &raw).unwrap();
        state.lock_now(&dir);
        assert!(local_vault::decrypt_text(&dir, "test.account", &cipher).is_err());
        let restarted = AppLockState::default();
        assert!(restarted.unlock(&dir, "old").is_err());
        restarted.unlock(&dir, "new").unwrap();
        assert!(!dir.join(local_vault::KEY_FILE).exists());
        assert_eq!(
            restarted.open_sync_secrets(&dir).unwrap(),
            ("token".into(), "sync-key".into())
        );
        // 模拟新记录提交前，旧记录仍能解开旧包装。
        std::fs::write(lock_path(&dir), old_record).unwrap();
        restarted.lock_now(&dir);
        vault_key::clear(&dir);
        // 此处只验证数据密钥包装，当前同步凭据已经完成新密码压缩。
        let record: AppLockRecord =
            serde_json::from_slice(&std::fs::read(lock_path(&dir)).unwrap()).unwrap();
        let salt = STANDARD.decode(record.salt_b64).unwrap();
        let old_key = derive_key("old", &salt, record.iterations).unwrap();
        assert_eq!(
            vault_key::unwrap(&old_key, record.wrapped_vault_key.as_ref().unwrap())
                .unwrap()
                .as_slice(),
            raw
        );
        std::fs::write(lock_path(&dir), new_record).unwrap();
        vault_key::clear(&dir);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_lock_file_can_be_saved_and_replaced() {
        let dir = test_dir("replace");
        let path = lock_path(&dir);
        for value in [b"first".as_slice(), b"replacement".as_slice()] {
            write_private_file_atomic(&path, value).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), value);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_lock_record_keeps_idle_timeout_policy() {
        let dir = test_dir("legacy");
        std::fs::write(
            lock_path(&dir),
            r#"{"enabled":true,"saltB64":"c2FsdA==","verifierB64":"dmVyaWZpZXI=","iterations":310000,"idleLockMinutes":7}"#,
        )
        .expect("write legacy record");

        let state = AppLockState::default();
        let public = state.public_state(&dir);
        assert_eq!(public.lock_policy, AppLockPolicy::IdleTimeout);
        assert!(public.prefer_biometrics);
        assert_eq!(public.idle_lock_minutes, 7);
        assert!(public.locked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn once_until_quit_never_locks_on_blur() {
        let dir = test_dir("once");
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "correct horse battery staple",
                "correct horse battery staple",
                5,
                AppLockPolicy::OnceUntilQuit,
                false,
                60,
            )
            .expect("enable once-until-quit");
        assert!(!state.note_window_blurred(&dir).locked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_zero_delay_locks_immediately_on_blur() {
        let dir = test_dir("bg-zero");
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "correct horse battery staple",
                "correct horse battery staple",
                5,
                AppLockPolicy::OnBackground,
                false,
                0,
            )
            .expect("enable background zero-delay");
        assert!(state.note_window_blurred(&dir).locked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_delay_defers_and_regaining_focus_cancels_lock() {
        let dir = test_dir("bg-delay");
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "correct horse battery staple",
                "correct horse battery staple",
                5,
                AppLockPolicy::OnBackground,
                false,
                60,
            )
            .expect("enable background delay");
        // Blur starts the grace timer but does not lock within the delay.
        assert!(!state.note_window_blurred(&dir).locked);
        assert!(!state.public_state(&dir).locked);
        // Regaining focus clears the pending timer.
        assert!(!state.note_window_focused(&dir).locked);

        // Simulate the grace period having already elapsed.
        {
            let mut guard = state.inner.lock().unwrap();
            guard.blurred_since_ms = Some(now_ms() - 61_000);
        }
        assert!(state.public_state(&dir).locked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn password_rotation_preserves_sealed_sync_secrets() {
        let dir = test_dir("password-rotation");
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "old master password",
                "old master password",
                5,
                AppLockPolicy::OnceUntilQuit,
                false,
                60,
            )
            .expect("enable lock");
        state
            .seal_sync_secrets(&dir, "sync-token", "sync-key")
            .expect("seal secrets");
        state
            .change_password(
                &dir,
                "old master password",
                "new master password",
                "new master password",
            )
            .expect("rotate password");

        state.lock_now(&dir);
        assert!(state.unlock(&dir, "old master password").is_err());
        state
            .unlock(&dir, "new master password")
            .expect("unlock using new password");
        assert_eq!(
            state.open_sync_secrets(&dir).expect("open secrets"),
            ("sync-token".to_string(), "sync-key".to_string())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlock_throttles_after_three_wrong_passwords() {
        let dir = test_dir("unlock-throttle");
        let state = AppLockState::default();
        state
            .enable(
                &dir,
                "correct horse battery staple",
                "correct horse battery staple",
                5,
                AppLockPolicy::OnceUntilQuit,
                false,
                60,
            )
            .expect("enable lock");
        state.lock_now(&dir);
        for _ in 0..3 {
            assert!(state.unlock(&dir, "wrong").is_err());
        }
        assert_eq!(state.unlock(&dir, "wrong").unwrap_err(), "主密码错误");
        let err = state
            .unlock(&dir, "correct horse battery staple")
            .expect_err("4th failure must activate cooldown");
        assert!(err.contains("等待"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
