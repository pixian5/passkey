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
    run_local_command(
        &mut v,
        "restore_local_snapshot",
        json!({"snapshotId":snap.id}),
    )
    .unwrap();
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
