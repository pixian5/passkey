//! 历史索引、旧格式迁移与迁移前备份。
use super::*;

pub(super) fn migrate_legacy_inline_history(
    dir: &FsPath,
    key: &[u8; 32],
    data: &mut VaultData,
    index: &mut HistoryIndex,
) -> Result<bool, String> {
    if data.undo.is_empty() && data.redo.is_empty() && data.snapshots.is_empty() {
        return Ok(false);
    }
    let mut changed = false;
    for item in data.undo.drain(..) {
        let payload_id = Uuid::new_v4().to_string();
        history_store::write_payload(dir, key, &payload_id, &item.payload)?;
        index.undo.push(HistoryEntryMeta {
            id: item.id,
            title: item.title,
            created_at_ms: item.created_at_ms,
            payload_id,
        });
        changed = true;
    }
    while index.undo.len() > history_store::MAX_UNDO_ENTRIES {
        index.undo.remove(0);
    }
    for item in data.redo.drain(..) {
        let payload_id = Uuid::new_v4().to_string();
        history_store::write_payload(dir, key, &payload_id, &item.payload)?;
        index.redo.push(HistoryEntryMeta {
            id: item.id,
            title: item.title,
            created_at_ms: item.created_at_ms,
            payload_id,
        });
        changed = true;
    }
    for item in data.snapshots.drain(..) {
        let payload_id = Uuid::new_v4().to_string();
        history_store::write_payload(dir, key, &payload_id, &item.payload)?;
        let (accounts, folders, passkeys) = history_store::visible_counts(&item.payload);
        index.snapshots.push(SnapshotEntryMeta {
            id: item.id,
            created_at_ms: item.created_at_ms,
            reason: item.reason,
            accounts,
            folders,
            passkeys,
            payload_id,
        });
        changed = true;
    }
    index
        .snapshots
        .sort_by_key(|item| std::cmp::Reverse(item.created_at_ms));
    index
        .snapshots
        .truncate(history_store::MAX_SNAPSHOT_ENTRIES);
    Ok(changed)
}

pub(super) fn load_history_index(
    dir: &FsPath,
    key: &[u8; 32],
    data: &VaultData,
) -> Result<HistoryIndex, String> {
    match &data.history_index {
        Some(index) if index.version == 1 => Ok(index.clone()),
        Some(_) => Err("Web 历史索引版本不受支持".into()),
        None => history_store::load_index(dir, key),
    }
}

/// 迁移前保留完整密文及对应密钥材料，原历史载荷也一起备份。
pub(super) fn backup_before_history_migration(
    dir: &FsPath,
    data: &VaultData,
) -> Result<(), String> {
    if data.history_index.is_some() || !dir.join(VAULT_FILE).is_file() {
        return Ok(());
    }
    let encrypted =
        fs::read(dir.join(VAULT_FILE)).map_err(|e| format!("读取迁移备份源失败：{e}"))?;
    let backup = dir.join(format!(
        "history-migration-backup-{}",
        &sha256_hex(&encrypted)[..16]
    ));
    private_dir(&backup)?;
    for name in [
        VAULT_FILE,
        KEY_FILE,
        KEY_WRAPPER_FILE,
        history_store::HISTORY_INDEX_FILE,
    ] {
        let source = dir.join(name);
        if source.is_file() {
            let bytes = fs::read(&source).map_err(|e| format!("读取历史迁移备份失败：{e}"))?;
            write_private_atomic(&backup, name, &bytes)?;
        }
    }
    let old_history = dir.join(history_store::HISTORY_DIR_NAME);
    if old_history.is_dir() {
        let entries = fs::read_dir(old_history).map_err(|e| format!("读取旧历史目录失败：{e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("读取旧历史项失败：{e}"))?;
            if entry.file_type().map_err(|e| e.to_string())?.is_file() {
                let bytes = fs::read(entry.path()).map_err(|e| e.to_string())?;
                write_private_atomic(
                    &backup.join("history"),
                    &entry.file_name().to_string_lossy(),
                    &bytes,
                )?;
            }
        }
    }
    sync_dir_durable(dir, "历史迁移备份目录")?;
    eprintln!(
        "[Pass v{}] history_migration_backup_created",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

pub(super) fn protect_history_migration_backups(
    dir: &FsPath,
    key: &[u8; 32],
    wrapper: &VaultKeyWrapper,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("读取迁移备份目录失败：{e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("history-migration-backup-")
            || !entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            continue;
        }
        let backup = entry.path();
        recover_lock_transaction(&backup)?;
        let raw_path = backup.join(KEY_FILE);
        if raw_path.is_file() {
            let raw = Zeroizing::new(fs::read(&raw_path).map_err(|e| e.to_string())?);
            if !constant_time_equal(&raw, key) {
                return Err("迁移备份数据密钥不一致，拒绝删除唯一恢复材料".into());
            }
            // 包装和备份锁配置同事务提交，恢复后可继续用当前主密码改密或关闭保护。
            let mut data = load_data(&backup, key)?;
            data.lock = WebLockData {
                enabled: true,
                salt_b64: wrapper.salt_b64.clone(),
                verifier_b64: wrapper.verifier_b64.clone(),
                iterations: wrapper.iterations,
                idle_lock_minutes: wrapper.idle_lock_minutes,
                lock_policy: wrapper.lock_policy.clone(),
                prefer_biometrics: wrapper.prefer_biometrics,
                background_lock_delay_seconds: wrapper.background_lock_delay_seconds,
            };
            prepare_lock_transaction(&backup, key, &data, Some(wrapper))?;
            recover_lock_transaction(&backup)?;
        }
    }
    Ok(())
}
