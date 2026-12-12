//! 本地保险库加密与主密码包装。业务密钥只在解锁会话中驻留内存。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const WRAP_SCOPE: &[u8] = b"pass.tauri.vault-key-wrapper.v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WrappedKey {
    nonce: String,
    ciphertext: String,
}

fn sessions() -> &'static Mutex<BTreeMap<PathBuf, Zeroizing<[u8; 32]>>> {
    static KEYS: OnceLock<Mutex<BTreeMap<PathBuf, Zeroizing<[u8; 32]>>>> = OnceLock::new();
    KEYS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn identity(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

pub fn cached(dir: &Path) -> Option<[u8; 32]> {
    sessions()
        .lock()
        .ok()?
        .get(&identity(dir))
        .map(|value| **value)
}

pub fn cache(dir: &Path, key: [u8; 32]) -> Result<(), String> {
    sessions()
        .lock()
        .map_err(|_| "数据密钥会话不可用")?
        .insert(identity(dir), Zeroizing::new(key));
    Ok(())
}

pub fn clear(dir: &Path) {
    if let Ok(mut keys) = sessions().lock() {
        keys.remove(&identity(dir));
    }
}

pub fn wrap(master: &[u8; 32], key: &[u8]) -> Result<WrappedKey, String> {
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ciphertext = Aes256Gcm::new_from_slice(master)
        .map_err(|e| e.to_string())?
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: key,
                aad: WRAP_SCOPE,
            },
        )
        .map_err(|_| "包装数据密钥失败")?;
    Ok(WrappedKey {
        nonce: STANDARD.encode(nonce),
        ciphertext: STANDARD.encode(ciphertext),
    })
}

pub fn unwrap(master: &[u8; 32], value: &WrappedKey) -> Result<Zeroizing<Vec<u8>>, String> {
    let nonce = STANDARD
        .decode(&value.nonce)
        .map_err(|_| "密钥包装随机数无效")?;
    if nonce.len() != 12 {
        return Err("密钥包装随机数长度无效".into());
    }
    let ciphertext = STANDARD
        .decode(&value.ciphertext)
        .map_err(|_| "密钥包装密文无效")?;
    Aes256Gcm::new_from_slice(master)
        .map_err(|e| e.to_string())?
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad: WRAP_SCOPE,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| "数据密钥无法解密，请核对主密码或恢复备份".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapping_authenticates_password_and_tampering() {
        let wrapped = wrap(&[1; 32], &[9; 32]).unwrap();
        assert_eq!(unwrap(&[1; 32], &wrapped).unwrap().as_slice(), &[9; 32]);
        assert!(unwrap(&[2; 32], &wrapped).is_err());
        let mut tampered = wrapped;
        tampered.ciphertext = STANDARD.encode([0u8; 48]);
        assert!(unwrap(&[1; 32], &tampered).is_err());
    }
}
