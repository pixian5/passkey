//! 保险库文件、密钥封装、原子提交及中断恢复。
use super::*;

pub(super) fn private_file(path: &FsPath) {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

pub(super) fn private_dir(path: &FsPath) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("创建数据目录失败：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(super) fn private_dir_result(path: &FsPath) -> Result<(), String> {
    private_dir(path)
}

pub(super) fn acquire_instance_guard(dir: &FsPath) -> Result<InstanceGuard, String> {
    private_dir_result(dir)?;
    let path = dir.join(INSTANCE_LOCK_FILE);
    let contents = format!("pid={} nonce={}\n", std::process::id(), Uuid::new_v4());
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("打开 Web 单实例锁失败：{error}"))?;
    file.try_lock_exclusive().map_err(|_| {
        format!(
            "数据目录已被另一 Pass Web 实例占用：{}。请停止占用该数据卷的旧实例后重试。",
            path.display()
        )
    })?;
    file.set_len(0)
        .and_then(|_| file.seek(SeekFrom::Start(0)).map(|_| ()))
        .and_then(|_| file.write_all(contents.as_bytes()))
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("写入 Web 单实例锁失败：{e}"))?;
    private_file(&path);
    Ok(InstanceGuard { _file: file })
}

pub(super) fn load_or_create_raw_key(dir: &FsPath) -> Result<[u8; 32], String> {
    private_dir_result(dir)?;
    let path = dir.join(KEY_FILE);
    if let Ok(bytes) = fs::read(&path) {
        if bytes.len() != 32 {
            return Err("Web vault 密钥长度无效".into());
        }
        let mut key = [0; 32];
        key.copy_from_slice(&bytes);
        private_file(&path);
        return Ok(key);
    }
    let mut key = [0; 32];
    rand::thread_rng().fill_bytes(&mut key);
    write_private_atomic(dir, KEY_FILE, &key)?;
    private_file(&path);
    Ok(key)
}

pub(super) fn sync_dir_durable(dir: &FsPath, description: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::File::open(dir)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| format!("持久化{description}失败：{e}"))
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, description);
        Ok(())
    }
}

pub(super) fn write_private_atomic(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<(), String> {
    private_dir_result(dir)?;
    let path = dir.join(name);
    // 临时名不重复目标文件名，降低 Windows 深层备份路径触及长度上限的概率。
    let temp = dir.join(format!(".pass-{}.tmp", Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| format!("创建 {name} 临时文件失败：{e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("持久化 {name} 临时文件失败：{e}"))?;
    drop(file);
    private_file(&temp);
    #[cfg(test)]
    if name == VAULT_FILE {
        crate::history_tests::interrupt("replacing");
    } else if dir.ends_with(history_store::HISTORY_DIR_NAME) {
        crate::history_tests::interrupt("history_temp");
    }
    if let Err(error) = replace_private_file(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("更新 {name} 失败：{error}"));
    }
    private_file(&path);
    sync_dir_durable(dir, " Web vault 目录")
}

/// 取得实例独占锁并恢复事务后，清理本程序中断时留下的临时文件。保留其他命名的文件。
pub(super) fn clean_interrupted_writes(dir: &FsPath) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for file in entries.flatten() {
        let name = file.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(".pass-"))
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            continue;
        };
        if id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && file.file_type().is_ok_and(|ty| ty.is_file())
        {
            if let Err(error) = fs::remove_file(file.path()) {
                eprintln!(
                    "[Pass v{}] temp_cleanup_deferred: {error}",
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
    }
}

#[cfg(not(windows))]
pub(super) fn replace_private_file(from: &FsPath, to: &FsPath) -> std::io::Result<()> {
    fs::rename(from, to)
}

#[cfg(windows)]
pub(super) fn replace_private_file(from: &FsPath, to: &FsPath) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // 安全：两个路径均以 NUL 结尾且在调用期间存活；替换已有文件并要求写穿。
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x1 | 0x8) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn write_private_staged(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<(), String> {
    private_dir_result(dir)?;
    let path = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|e| format!("创建 {name} 暂存文件失败：{e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("持久化 {name} 暂存文件失败：{e}"))?;
    drop(file);
    private_file(&path);
    Ok(())
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn finish_staged_file(
    dir: &FsPath,
    staged_name: &str,
    target_name: &str,
    expected_sha256: &str,
    description: &str,
) -> Result<(), String> {
    let staged = dir.join(staged_name);
    let target = dir.join(target_name);
    let source = if staged.exists() { &staged } else { &target };
    let bytes = fs::read(source).map_err(|_| format!("Web 应用锁事务缺少{description}"))?;
    if sha256_hex(&bytes) != expected_sha256 {
        return Err(format!(
            "Web 应用锁事务的{description}校验失败，拒绝继续覆盖"
        ));
    }
    if staged.exists() {
        replace_private_file(&staged, &target)
            .map_err(|e| format!("完成{description}事务失败：{e}"))?;
    }
    private_file(&target);
    Ok(())
}

pub(super) fn prepare_lock_transaction(
    dir: &FsPath,
    key: &[u8; 32],
    data: &VaultData,
    wrapper: Option<&VaultKeyWrapper>,
) -> Result<(), String> {
    if dir.join(LOCK_TRANSACTION_FILE).exists() {
        return Err("存在尚未恢复的 Web 应用锁写入，请重启服务后重试".into());
    }
    for name in [
        LOCK_TRANSACTION_VAULT_FILE,
        LOCK_TRANSACTION_CREDENTIAL_FILE,
    ] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("清理 Web 应用锁暂存文件失败：{error}")),
        }
    }
    let raw = serde_json::to_vec(data).map_err(|e| format!("序列化 Web vault 失败：{e}"))?;
    let encrypted_vault = encrypt(key, &raw)?;
    write_private_staged(dir, LOCK_TRANSACTION_VAULT_FILE, &encrypted_vault)?;
    let credential = match wrapper {
        Some(value) => {
            serde_json::to_vec(value).map_err(|e| format!("序列化 Web vault 密钥包装失败：{e}"))?
        }
        None => key.to_vec(),
    };
    write_private_staged(dir, LOCK_TRANSACTION_CREDENTIAL_FILE, &credential)?;
    let transaction = serde_json::to_vec(&LockTransaction {
        version: 1,
        wrapped: wrapper.is_some(),
        vault_sha256: sha256_hex(&encrypted_vault),
        credential_sha256: sha256_hex(&credential),
    })
    .map_err(|e| format!("序列化 Web 应用锁事务失败：{e}"))?;
    write_private_atomic(dir, LOCK_TRANSACTION_FILE, &transaction)
}

pub(super) fn recover_lock_transaction(dir: &FsPath) -> Result<(), String> {
    let transaction_path = dir.join(LOCK_TRANSACTION_FILE);
    if !transaction_path.exists() {
        return Ok(());
    }
    let transaction: LockTransaction = serde_json::from_slice(
        &fs::read(&transaction_path).map_err(|e| format!("读取 Web 应用锁事务失败：{e}"))?,
    )
    .map_err(|_| "Web 应用锁事务格式无效，拒绝继续覆盖保险库".to_string())?;
    if transaction.version != 1 {
        return Err("Web 应用锁事务版本无效，拒绝继续覆盖保险库".into());
    }
    let target_credential = if transaction.wrapped {
        KEY_WRAPPER_FILE
    } else {
        KEY_FILE
    };
    finish_staged_file(
        dir,
        LOCK_TRANSACTION_VAULT_FILE,
        VAULT_FILE,
        &transaction.vault_sha256,
        "保险库密文",
    )?;
    finish_staged_file(
        dir,
        LOCK_TRANSACTION_CREDENTIAL_FILE,
        target_credential,
        &transaction.credential_sha256,
        "密钥凭据",
    )?;
    let obsolete = if transaction.wrapped {
        dir.join(KEY_FILE)
    } else {
        dir.join(KEY_WRAPPER_FILE)
    };
    match fs::remove_file(obsolete) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("清理旧 Web vault 密钥凭据失败：{error}")),
    }
    sync_dir_durable(dir, " Web 应用锁事务")?;
    fs::remove_file(&transaction_path).map_err(|e| format!("清理 Web 应用锁事务失败：{e}"))?;
    sync_dir_durable(dir, " Web 应用锁事务清理")
}

pub(super) fn read_key_wrapper(dir: &FsPath) -> Result<Option<VaultKeyWrapper>, String> {
    let path = dir.join(KEY_WRAPPER_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&path).map_err(|e| format!("读取 Web vault 密钥包装失败：{e}"))?;
    let wrapper: VaultKeyWrapper =
        serde_json::from_slice(&raw).map_err(|_| "Web vault 密钥包装格式无效".to_string())?;
    if wrapper.version != 1 || wrapper.iterations < 1 {
        return Err("Web vault 密钥包装版本无效".into());
    }
    Ok(Some(wrapper))
}

pub(super) fn write_key_wrapper(dir: &FsPath, wrapper: &VaultKeyWrapper) -> Result<(), String> {
    let encoded =
        serde_json::to_vec(wrapper).map_err(|e| format!("序列化 Web vault 密钥包装失败：{e}"))?;
    write_private_atomic(dir, KEY_WRAPPER_FILE, &encoded)
}

pub(super) fn wrap_vault_key_with_policy(
    password: &str,
    key: &[u8; 32],
    lock: &WebLockData,
) -> Result<VaultKeyWrapper, String> {
    if password.is_empty() {
        return Err("主密码不能为空".into());
    }
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let wrapping_key = Zeroizing::new(derive_web_lock_key(password, &salt, LOCK_PBKDF2_ITERS));
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new_from_slice(&*wrapping_key).map_err(|e| e.to_string())?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            aes_gcm::aead::Payload {
                msg: key,
                aad: VAULT_KEY_WRAP_AAD,
            },
        )
        .map_err(|_| "包装 Web vault 密钥失败".to_string())?;
    let lock_policy = if lock.lock_policy.trim().is_empty() {
        default_lock_policy()
    } else {
        lock.lock_policy.clone()
    };
    Ok(VaultKeyWrapper {
        version: 1,
        salt_b64: STANDARD.encode(salt),
        verifier_b64: STANDARD.encode(Sha256::digest(*wrapping_key)),
        nonce_b64: STANDARD.encode(nonce),
        ciphertext_b64: STANDARD.encode(ciphertext),
        iterations: LOCK_PBKDF2_ITERS,
        idle_lock_minutes: lock.idle_lock_minutes.clamp(1, 60),
        lock_policy,
        prefer_biometrics: lock.prefer_biometrics,
        background_lock_delay_seconds: lock.background_lock_delay_seconds.clamp(0, 3600),
    })
}

#[cfg(test)]
pub(super) fn wrap_vault_key(password: &str, key: &[u8; 32]) -> Result<VaultKeyWrapper, String> {
    wrap_vault_key_with_policy(password, key, &WebLockData::default())
}

pub(super) fn unwrap_vault_key(
    password: &str,
    wrapper: &VaultKeyWrapper,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let salt = STANDARD
        .decode(&wrapper.salt_b64)
        .map_err(|_| "Web vault 密钥包装 salt 无效".to_string())?;
    let nonce = STANDARD
        .decode(&wrapper.nonce_b64)
        .map_err(|_| "Web vault 密钥包装 nonce 无效".to_string())?;
    let ciphertext = STANDARD
        .decode(&wrapper.ciphertext_b64)
        .map_err(|_| "Web vault 密钥包装密文无效".to_string())?;
    if salt.len() != 16 || nonce.len() != 12 || ciphertext.len() != 48 {
        return Err("Web vault 密钥包装格式无效".into());
    }
    let wrapping_key = Zeroizing::new(derive_web_lock_key(password, &salt, wrapper.iterations));
    let expected = STANDARD
        .decode(&wrapper.verifier_b64)
        .map_err(|_| "Web vault 密钥包装验证值无效".to_string())?;
    if !constant_time_equal(&Sha256::digest(*wrapping_key), &expected) {
        return Err("主密码错误".into());
    }
    let cipher = Aes256Gcm::new_from_slice(&*wrapping_key).map_err(|e| e.to_string())?;
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: &ciphertext,
                    aad: VAULT_KEY_WRAP_AAD,
                },
            )
            .map_err(|_| "Web vault 密钥解包失败".to_string())?,
    );
    if plain.len() != 32 {
        return Err("Web vault 密钥长度无效".into());
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&plain);
    Ok(key)
}

pub(super) fn encrypt(key: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let mut out = nonce.to_vec();
    out.extend(
        cipher
            .encrypt(Nonce::from_slice(&nonce), plain)
            .map_err(|_| "加密 Web vault 失败".to_string())?,
    );
    Ok(out)
}

pub(super) fn decrypt(key: &[u8; 32], raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() < 28 {
        return Err("Web vault 数据损坏".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher
        .decrypt(Nonce::from_slice(&raw[..12]), &raw[12..])
        .map_err(|_| "Web vault 解密失败".to_string())
}

pub(super) fn load_data(dir: &FsPath, key: &[u8; 32]) -> Result<VaultData, String> {
    let path = dir.join(VAULT_FILE);
    serde_json::from_slice(&decrypt(
        key,
        &fs::read(&path).map_err(|e| format!("读取 Web vault 失败：{e}"))?,
    )?)
    .map_err(|e| format!("解析 Web vault 失败：{e}"))
}

pub(super) fn save_data(dir: &FsPath, key: &[u8; 32], data: &VaultData) -> Result<(), String> {
    let mut profile = WriteProfile::start();
    if dir.join(LOCK_TRANSACTION_FILE).exists() {
        return Err("存在尚未恢复的 Web 应用锁写入，拒绝覆盖保险库".into());
    }
    private_dir_result(dir)?;
    let raw = serde_json::to_vec(data).map_err(|e| format!("序列化 Web vault 失败：{e}"))?;
    profile.mark("vault_serialize");
    let encrypted = encrypt(key, &raw)?;
    profile.mark("vault_encrypt");
    write_private_atomic(dir, VAULT_FILE, &encrypted)?;
    profile.mark("vault_replace");
    profile.log("vault");
    Ok(())
}
