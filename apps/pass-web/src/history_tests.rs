//! 使用临时合成库。故障注入只编入测试程序，生产二进制没有中断开关。
use super::*;
use history_store::{gc_unreferenced_files, prune, read_payload, record_begin};

fn directory() -> PathBuf {
    env::temp_dir().join(format!("pass-history-{}", Uuid::new_v4()))
}

fn fixture() -> SyncPayload {
    let mut payload = SyncPayload::default();
    for i in 0..12 {
        let id = format!("id-{i}");
        payload.accounts.push(PasswordAccount {
            record_id: Some(id.clone()),
            sites: vec!["test.invalid".into()],
            note: format!("第{i}条"),
            ..Default::default()
        });
        payload.all_regular_account_ids.push(id);
    }
    payload.folders.push(Folder {
        id: "f".into(),
        regular_account_ids: payload.all_regular_account_ids.clone(),
        ..Default::default()
    });
    payload.folder_order_ids.push("f".into());
    payload.passkeys.push(Passkey {
        credential_id_b64u: "synthetic".into(),
        alg: -7,
        mode: "managed".into(),
        ..Default::default()
    });
    payload
}

fn edit(vault: &mut Vault, n: usize) {
    run_local_command(
        vault,
        "update_account",
        json!({"id":"id-0","input":{"sites":["test.invalid"],"note":format!("edit-{n}")}}),
    )
    .unwrap();
}

#[test]
fn delta_round_trip_across_fields_and_malformed_ranges() {
    let mut target = fixture();
    let base = serde_json::to_vec(&target).unwrap();
    target.accounts[0].note = "两处变化🌱".into();
    target.accounts[0].note_updated_device_name = "设备一".into();
    target.accounts[0].note_updated_at_ms = 22;
    target.accounts[7].is_deleted = true;
    target.accounts[8].is_permanently_deleted = true;
    target.accounts.remove(10);
    target.accounts.push(PasswordAccount {
        record_id: Some("新".into()),
        ..Default::default()
    });
    target.folders[0].regular_account_ids.reverse();
    target.passkeys[0].sign_count = 9;
    target.passkeys[0].private_jwk = Some(json!({"k":"synthetic"}));
    target.all_regular_account_ids.swap(2, 3);
    target.all_regular_order_updated_at_ms = 100;
    target.all_regular_order_updated_device_name = "甲".into();
    target.folder_order_ids.clear();
    target.folder_order_updated_at_ms = 101;
    target.folder_order_updated_device_name = "乙".into();
    let bytes = serde_json::to_vec(&target).unwrap();
    let patch = history_delta::encode(&base, &bytes).unwrap();
    assert_eq!(history_delta::apply(&base, &patch).unwrap(), bytes);
    assert!(history_delta::apply(&base, &patch[..patch.len() - 1]).is_none());
    assert!(history_delta::apply(&base, &[255; 24]).is_none());
    assert!(history_delta::encode(&base, &vec![0; base.len()]).is_none());
    for offset in (0..base.len()).step_by(139) {
        let mut changed = base.clone();
        changed.splice(offset..offset + 1, [0, 1, 2, 3]);
        changed.truncate(base.len() - 1);
        let patch = history_delta::encode(&base, &changed).unwrap();
        assert_eq!(history_delta::apply(&base, &patch).unwrap(), changed);
    }
}

#[test]
fn budget_keeps_indirect_base_and_collects_last_reference() {
    let dir = directory();
    let mut index = HistoryIndex::default();
    let mut payload = fixture();
    let key = [7; 32];
    for n in 0..3 {
        payload.accounts[1].note = n.to_string();
        record_begin(&dir, &key, &mut index, "预算", n, &payload).unwrap();
    }
    let base = index.undo[0].payload_id.clone();
    let delta = index.undo[2].payload_id.clone();
    let file = |id: &str| dir.join("history").join(format!("{id}.enc"));
    let size = |id: &str| fs::metadata(file(id)).unwrap().len();
    let budget = size(&base) + size(&delta);
    prune(&dir, &mut index, budget).unwrap();
    assert_eq!(index.undo.len(), 1);
    assert_eq!(index.snapshots.len(), 1);
    assert_eq!(index.bases.len(), 1);
    assert_eq!(index.live_payload_ids().len(), 2);
    gc_unreferenced_files(&dir, &index);
    assert_eq!(read_payload(&dir, &key, &index, &delta).unwrap(), payload);
    let mut bad = index.clone();
    bad.bases.insert(delta.clone(), delta.clone());
    assert!(bad.validate().is_err());
    bad.version = 99;
    assert!(bad.validate().is_err());
    index.undo.clear();
    index.snapshots.clear();
    prune(&dir, &mut index, 0).unwrap();
    gc_unreferenced_files(&dir, &index);
    assert!(!file(&base).exists() && !file(&delta).exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn availability_verifies_aead_and_reports_damaged_base_and_delta() {
    let dir = directory();
    let key = [29; 32];
    let mut index = HistoryIndex::default();
    let payload = fixture();
    let base = history_store::write_history(&dir, &key, &mut index, &payload).unwrap();
    index.undo.push(HistoryEntryMeta {
        id: "full".into(),
        title: "完整点".into(),
        created_at_ms: 1,
        payload_id: base.clone(),
    });
    let delta = history_store::write_history(&dir, &key, &mut index, &payload).unwrap();
    index.undo.push(HistoryEntryMeta {
        id: "delta".into(),
        title: "增量点".into(),
        created_at_ms: 2,
        payload_id: delta.clone(),
    });
    index.bases.insert(delta.clone(), base.clone());

    let ids = [base.as_str(), delta.as_str()];
    assert!(history_store::unavailable(&dir, &key, &index, ids.into_iter()).is_empty());

    let base_path = dir.join("history").join(format!("{base}.enc"));
    let mut raw = fs::read(&base_path).unwrap();
    *raw.last_mut().unwrap() ^= 1;
    fs::write(&base_path, raw).unwrap();
    let issues = history_store::unavailable(&dir, &key, &index, ids.into_iter());
    assert_eq!(issues.len(), 2);
    assert!(issues[base.as_str()].contains("完整恢复点密文认证失败"));
    assert!(issues[delta.as_str()].contains("完整恢复点密文认证失败"));

    // 恢复基准后单独损坏增量密文，确保增量也在每次扫描时通过认证。
    history_store::write_payload(&dir, &key, &base, &fixture()).unwrap();
    let delta_path = dir.join("history").join(format!("{delta}.enc"));
    let mut raw = fs::read(&delta_path).unwrap();
    *raw.last_mut().unwrap() ^= 1;
    fs::write(&delta_path, raw).unwrap();
    let issues = history_store::unavailable(&dir, &key, &index, ids.into_iter());
    assert_eq!(issues.len(), 1);
    assert!(issues[delta.as_str()].contains("增量密文认证失败"));
}

#[test]
fn bad_dependencies_do_not_commit_or_poison_the_next_checkpoint() {
    let dir = directory();
    let mut v = Vault::open(dir.clone()).unwrap();
    v.apply_payload(fixture());
    edit(&mut v, 1);
    edit(&mut v, 2);
    let expected = v.payload();
    let old = v.history_index.clone();
    let (delta, base) = old.bases.iter().next().unwrap();
    let main = fs::read(dir.join(VAULT_FILE)).unwrap();
    for (id, kind) in [(delta, "增量"), (base, "完整恢复点")] {
        let path = dir.join("history").join(format!("{id}.enc"));
        let saved = fs::read(&path).unwrap();
        let mut damaged = saved.clone();
        damaged[14] ^= 1;
        for bytes in [None, Some(&saved[..9]), Some(damaged.as_slice())] {
            if let Some(bytes) = bytes {
                fs::write(&path, bytes).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let error = run_local_command(&mut v, "undo_last_operation", json!({})).unwrap_err();
            assert!(error.contains(kind), "{error}");
            let expected_reason = match bytes {
                None => "缺失",
                Some(b) if b.len() < 28 => "截断",
                _ => "认证失败",
            };
            for command in ["get_operation_history", "list_local_snapshots"] {
                let rows = run_local_command(&mut v, command, json!({})).unwrap();
                let reason = rows[0]["unavailableReason"].as_str().unwrap();
                assert!(
                    reason.contains(kind) && reason.contains(expected_reason),
                    "{reason}"
                );
                assert_eq!(rows[1]["unavailableReason"].is_null(), id == delta);
                assert!(!rows.to_string().contains(base));
            }
            assert_eq!(v.payload(), expected);
            assert_eq!(v.history_index, old);
            assert_eq!(fs::read(dir.join(VAULT_FILE)).unwrap(), main);
        }
        if id == delta {
            assert!(read_payload(&dir, v.key.as_ref().unwrap(), &old, base).is_ok());
            fs::write(path, saved).unwrap();
        }
    }
    // 当前基准已损坏，下一次正常编辑要能独立撤销。
    edit(&mut v, 3);
    run_local_command(&mut v, "undo_last_operation", json!({})).unwrap();
    assert_eq!(v.payload(), expected);
    drop(v);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn damaged_group_does_not_block_explicit_restore_of_an_older_delta() {
    let dir = directory();
    let mut v = Vault::open(dir.clone()).unwrap();
    v.apply_payload(fixture());
    for n in 1..=40 {
        edit(&mut v, n);
    }
    let latest = v.payload();
    let old_index = v.history_index.clone();
    let older = &old_index.undo[19];
    let broken = &old_index.undo[20];
    let base = dir
        .join("history")
        .join(format!("{}.enc", broken.payload_id));
    let saved = fs::read(&base).unwrap();
    fs::write(&base, b"short").unwrap();
    let main = fs::read(dir.join(VAULT_FILE)).unwrap();
    let rev = v.data.business_revision;
    let rows = run_local_command(&mut v, "get_operation_history", json!({})).unwrap();
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .filter(|x| !x["unavailableReason"].is_null())
            .count(),
        20
    );
    assert_eq!(rows[20]["id"], older.id);
    assert!(rows[20]["unavailableReason"].is_null());
    assert!(rows[20]["restoreAvailable"].as_bool().unwrap());
    assert!(!rows[0]["restoreAvailable"].as_bool().unwrap());
    let snapshots = run_local_command(&mut v, "list_local_snapshots", json!({})).unwrap();
    assert!(snapshots
        .as_array()
        .unwrap()
        .iter()
        .all(|x| !x["unavailableReason"].is_null()));
    for args in [
        json!({"historyId":broken.id}),
        json!({"historyId":older.id, "expectedRevision":rev-1}),
        json!({"historyId":older.id, "snapshotId":old_index.snapshots[0].id}),
        json!({"historyId":older.payload_id}),
    ] {
        assert!(run_local_command(&mut v, "restore_local_snapshot", args).is_err());
    }
    assert_eq!(v.history_index, old_index);
    assert_eq!(v.payload(), latest);
    assert_eq!(fs::read(dir.join(VAULT_FILE)).unwrap(), main);
    let restored = run_local_command(
        &mut v,
        "restore_local_snapshot",
        json!({"historyId":older.id, "expectedRevision":rev}),
    )
    .unwrap();
    assert!(restored["message"]
        .as_str()
        .unwrap()
        .starts_with("已恢复操作历史记录："));
    assert_eq!(
        v.history_index.undo.last().unwrap().title,
        "恢复操作历史前自动备份"
    );
    assert_eq!(v.data.accounts[0].note, "edit-19");
    assert_eq!(fs::read(&base).unwrap(), b"short");
    drop(v);
    let mut v = Vault::open(dir.clone()).unwrap();
    run_local_command(&mut v, "undo_last_operation", json!({})).unwrap();
    assert_eq!(v.payload(), latest);
    fs::write(base, saved).unwrap();
    let rows = run_local_command(&mut v, "get_operation_history", json!({})).unwrap();
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["unavailableReason"].is_null()));
    drop(v);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rollback_preserves_every_field_and_failed_save_restores_commit_metadata() {
    let dir = directory();
    let mut v = Vault::open(dir.clone()).unwrap();
    v.apply_payload(fixture());
    edit(&mut v, 1);
    let before = serde_json::to_vec(&v.data).unwrap();
    let epoch = v.state_epoch;
    let index = v.history_index.clone();
    let marker = dir.join(LOCK_TRANSACTION_FILE);
    fs::write(&marker, b"blocked").unwrap();
    v.history_index.snapshots.clear();
    assert!(v.save().is_err());
    assert_eq!(serde_json::to_vec(&v.data).unwrap(), before);
    v.history_index = index.clone();
    let args = json!({"id":"id-0", "input":{"sites":["changed.invalid"],"note":"new"}});
    assert!(run_local_command(&mut v, "update_account", args).is_err());
    assert_eq!(v.state_epoch, epoch);
    assert_eq!(v.history_index, index);
    assert_eq!(serde_json::to_vec(&v.data).unwrap(), before);
    assert!(v.revision_basis.is_none() && v.staged_history.is_empty());
    fs::remove_file(marker).unwrap();
    drop(v);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn delta_block_edges_and_preflight_match_reconstruction() {
    for size in [255, 256, 257, 511, 512, 513, 4096] {
        let original = vec![1u8; size];
        for offset in [0, 1, 254, 255, 256, 257, size / 2, size - 1, size] {
            if offset > size {
                continue;
            }
            let mut edited = original.clone();
            edited.insert(offset, 9);
            let patch = history_delta::encode(&original, &edited).unwrap();
            assert!(history_delta::valid_ranges(size, &patch));
            assert_eq!(history_delta::apply(&original, &patch).unwrap(), edited);
            assert!(!history_delta::valid_ranges(
                size,
                &patch[..patch.len() - 1]
            ));
        }
    }
    for numbers in [
        vec![1u64, 3, 0, 2, 1, 0],
        vec![9, 2, 0],
        vec![u64::MAX, 1, 0],
    ] {
        let patch = numbers
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect::<Vec<_>>();
        assert!(!history_delta::valid_ranges(10, &patch));
        assert!(history_delta::apply(&[0; 10], &patch).is_none());
    }
}

#[test]
fn one_hundred_undo_and_redo_after_restart_and_snapshot_branch() {
    let dir = directory();
    let mut v = Vault::open(dir.clone()).unwrap();
    v.apply_payload(fixture());
    let mut states = vec![v.payload()];
    for n in 1..=100 {
        edit(&mut v, n);
        states.push(v.payload());
    }
    assert_eq!(v.history_index.bases.len(), 95);
    drop(v);
    let mut v = Vault::open(dir.clone()).unwrap();
    for state in states[..100].iter().rev() {
        run_local_command(&mut v, "undo_last_operation", json!({})).unwrap();
        assert_eq!(&v.payload(), state);
    }
    drop(v);
    let mut v = Vault::open(dir.clone()).unwrap();
    for state in &states[1..] {
        run_local_command(&mut v, "redo_last_operation", json!({})).unwrap();
        assert_eq!(&v.payload(), state);
    }
    let snap = v
        .history_index
        .snapshots
        .iter()
        .find(|s| v.history_index.bases.contains_key(&s.payload_id))
        .unwrap()
        .clone();
    let expected = read_payload(
        &dir,
        v.key.as_ref().unwrap(),
        &v.history_index,
        &snap.payload_id,
    )
    .unwrap();
    let restored = run_local_command(
        &mut v,
        "restore_local_snapshot",
        json!({"snapshotId":snap.id}),
    )
    .unwrap();
    assert!(restored["message"]
        .as_str()
        .unwrap()
        .starts_with("已恢复本地安全快照："));
    assert_eq!(
        v.history_index.undo.last().unwrap().title,
        "恢复本地安全快照前自动备份"
    );
    assert_eq!(v.payload(), expected);
    edit(&mut v, 200);
    run_local_command(&mut v, "undo_last_operation", json!({})).unwrap();
    assert_eq!(v.payload(), expected);
    drop(v);
    fs::remove_dir_all(dir).unwrap();
}

pub(super) fn interrupt(stage: &str) {
    if env::var("PASS_TEST_CUT").as_deref() == Ok(stage) {
        std::process::exit(77);
    }
}

#[test]
fn interrupted_history_write() {
    if let Some(dir) = env::var_os("PASS_TEST_CUT_DIR") {
        let mut v = Vault::open(PathBuf::from(dir)).unwrap();
        // 打开后才制造两个无引用载荷，保证清理过程中退出发生在新主库提交之后。
        if env::var("PASS_TEST_CUT").unwrap() == "collecting" {
            for name in ["orphan1.enc", "orphan2.enc"] {
                fs::write(v.dir.join("history").join(name), b"test").unwrap();
            }
        }
        edit(&mut v, 2);
        panic!("未命中中断点");
    }
    for stage in [
        "full",
        "history_temp",
        "delta",
        "replacing",
        "committed",
        "collecting",
    ] {
        let dir = directory();
        let mut v = Vault::open(dir.clone()).unwrap();
        v.apply_payload(fixture());
        v.save().unwrap();
        if stage != "full" {
            edit(&mut v, 1);
        }
        let before = v.payload();
        let index = v.history_index.clone();
        drop(v);
        fs::write(dir.join(".other.tmp"), b"preserve").unwrap();
        let out = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "history_tests::interrupted_history_write"])
            .env("PASS_TEST_CUT_DIR", &dir)
            .env("PASS_TEST_CUT", stage)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(77),
            "{stage}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let mut v = Vault::open(dir.clone()).unwrap();
        assert!(dir.join(".other.tmp").is_file());
        assert!(!fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".pass-")));
        assert_eq!(
            fs::read_dir(dir.join("history")).unwrap().count(),
            v.history_index.live_payload_ids().len()
        );
        if matches!(stage, "committed" | "collecting") {
            let after = v.payload();
            assert_eq!(after.accounts[0].note, "edit-2");
            run_local_command(&mut v, "undo_last_operation", json!({})).unwrap();
            assert_eq!(v.payload(), before);
            run_local_command(&mut v, "redo_last_operation", json!({})).unwrap();
            assert_eq!(v.payload(), after);
        } else {
            assert_eq!(v.payload(), before);
            assert_eq!(v.history_index, index);
        }
        drop(v);
        fs::remove_dir_all(dir).unwrap();
    }
}
