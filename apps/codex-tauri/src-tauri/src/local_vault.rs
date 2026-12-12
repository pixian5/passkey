//! Small encrypted-file layer for local Tauri state.
//!
//! 启用主密码后，随机数据密钥仅保存在主密码包装和解锁会话中。

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngCore;
use std::fs;
use std::io::Write;
use std::path::Path;
use uuid::Uuid;

pub const KEY_FILE: &str = "pass-local-vault-key-v1";
const PREFIX: &str = "pass.local.encrypted.v1:";

fn set_private_permissions(path: &Path, directory: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if directory { 0o700 } else { 0o600 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, directory);
}

fn ensure_data_dir(data_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("创建本地数据目录失败: {e}"))?;
    set_private_permissions(data_dir, true);
    Ok(())
}

pub(crate) fn write_private_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "本地文件没有父目录".to_string())?;
    ensure_data_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("pass"),
        Uuid::new_v4()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("创建本地临时文件失败: {e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("持久化本地临时文件失败: {e}"))?;
    drop(file);
    set_private_permissions(&temp, false);
    if let Err(error) = crate::durable_fs::replace_file(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("更新本地文件失败: {error}"));
    }
    set_private_permissions(path, false);
    crate::durable_fs::sync_directory(parent).map_err(|e| format!("持久化本地目录失败: {e}"))?;
    Ok(())
}

pub(crate) fn load_or_create_key(data_dir: &Path) -> Result<[u8; 32], String> {
    ensure_data_dir(data_dir)?;
    let record_path = data_dir.join("app_lock.json");
    if record_path.exists() {
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).map_err(|e| e.to_string())?)
                .map_err(|_| "锁配置损坏，拒绝创建或读取裸数据密钥")?;
        if record
            .get("wrappedVaultKey")
            .is_some_and(|value| !value.is_null())
        {
            if let Some(key) = crate::vault_key::cached(data_dir) {
                return Ok(key);
            }
            return Err("应用已锁定，需要主密码解锁整份保险库".into());
        }
        if record.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
            if let Some(encoded) = record
                .get("unprotectedVaultKey")
                .and_then(serde_json::Value::as_str)
            {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| "关闭锁的数据密钥无效")?;
                return <[u8; 32]>::try_from(bytes.as_slice())
                    .map_err(|_| "关闭锁的数据密钥长度无效".into());
            }
        }
    }
    if let Some(key) = crate::vault_key::cached(data_dir) {
        return Ok(key);
    }
    let path = data_dir.join(KEY_FILE);
    if path.exists() {
        let raw = fs::read(&path).map_err(|e| format!("读取本地加密密钥失败: {e}"))?;
        if raw.len() != 32 {
            return Err("本地加密密钥无效，拒绝使用或重建数据".into());
        }
        set_private_permissions(&path, false);
        let mut key = [0u8; 32];
        key.copy_from_slice(&raw);
        return Ok(key);
    }

    if data_dir.join("pass-tauri.db").is_file() {
        let conn = rusqlite::Connection::open(data_dir.join("pass-tauri.db"))
            .map_err(|e| e.to_string())?;
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM kv WHERE value LIKE 'pass.local.encrypted.v1:%')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(true);
        if exists {
            return Err("保险库数据密钥丢失，拒绝生成新密钥覆盖恢复依据".into());
        }
    }
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    write_private_atomically(&path, &key)?;
    Ok(key)
}

/// Returns `None` for legacy plaintext so callers can transparently migrate it.
pub fn decrypt_text(
    data_dir: &Path,
    context: &str,
    stored: &str,
) -> Result<Option<String>, String> {
    let Some(encoded) = stored.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "本地加密数据格式无效".to_string())?;
    if bytes.len() < 12 + 16 {
        return Err("本地加密数据过短".into());
    }
    let (nonce, ciphertext) = bytes.split_at(12);
    let key = load_or_create_key(data_dir)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: context.as_bytes(),
            },
        )
        .map_err(|_| "本地加密数据无法解密".to_string())?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| "本地加密数据不是有效 UTF-8".to_string())
}

pub fn encrypt_text(data_dir: &Path, context: &str, plain: &str) -> Result<String, String> {
    let key = load_or_create_key(data_dir)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain.as_bytes(),
                aad: context.as_bytes(),
            },
        )
        .map_err(|e| format!("加密本地数据失败: {e}"))?;
    let mut combined = nonce.to_vec();
    combined.extend(ciphertext);
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(combined)))
}

pub fn read_text(data_dir: &Path, path: &Path, context: &str) -> Result<Option<String>, String> {
    let stored = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取本地文件失败: {e}")),
    };
    match decrypt_text(data_dir, context, &stored)? {
        Some(plain) => Ok(Some(plain)),
        None => {
            // One-time migration from the earlier 0600 plaintext files.
            write_text(data_dir, path, context, &stored)?;
            Ok(Some(stored))
        }
    }
}

pub fn write_text(data_dir: &Path, path: &Path, context: &str, plain: &str) -> Result<(), String> {
    let encrypted = encrypt_text(data_dir, context, plain)?;
    write_private_atomically(path, encrypted.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_context_binding() {
        let root = std::env::temp_dir().join(format!("pass-tauri-vault-test-{}", Uuid::new_v4()));
        let stored = encrypt_text(&root, "test.context", "secret").unwrap();
        assert_ne!(stored, "secret");
        assert_eq!(
            decrypt_text(&root, "test.context", &stored)
                .unwrap()
                .as_deref(),
            Some("secret")
        );
        assert!(decrypt_text(&root, "other.context", &stored).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn encrypted_file_can_be_saved_and_replaced() {
        let root = std::env::temp_dir().join(format!("pass-tauri-vault-write-{}", Uuid::new_v4()));
        let path = root.join("settings.enc");
        for value in ["first secret", "updated secret"] {
            write_text(&root, &path, "test.file", value).unwrap();
            assert_eq!(
                read_text(&root, &path, "test.file").unwrap().as_deref(),
                Some(value)
            );
            assert!(!fs::read_to_string(&path).unwrap().contains(value));
        }
        fs::remove_dir_all(root).unwrap();
    }
}
