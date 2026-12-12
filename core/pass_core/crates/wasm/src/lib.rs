//! 共享合并引擎的有界缓冲区接口。调用方只使用句柄，不传入任意原始指针。

use pass_merge::v2::{self, Folder, Passkey, PasswordAccount, SyncPayload};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;

const MAX_BUFFER: usize = 32 * 1024 * 1024;
const MAX_TOTAL: usize = 64 * 1024 * 1024;
const MAX_HANDLES: usize = 16;

#[derive(Default)]
struct Buffers {
    next: u32,
    values: BTreeMap<u32, Box<[u8]>>,
}

thread_local! { static BUFFERS: RefCell<Buffers> = RefCell::new(Buffers::default()); }

fn insert(bytes: Vec<u8>) -> u32 {
    BUFFERS.with(|state| {
        let mut state = state.borrow_mut();
        let total: usize = state.values.values().map(|value| value.len()).sum();
        if bytes.len() > MAX_BUFFER
            || total + bytes.len() > MAX_TOTAL
            || state.values.len() >= MAX_HANDLES
        {
            return 0;
        }
        let Some(next) = state.next.checked_add(1) else {
            return 0;
        };
        state.next = next;
        state.values.insert(next, bytes.into_boxed_slice());
        next
    })
}

#[no_mangle]
pub extern "C" fn pass_alloc(len: u32) -> u32 {
    if len as usize > MAX_BUFFER {
        return 0;
    }
    insert(vec![0; len as usize])
}

#[no_mangle]
pub extern "C" fn pass_ptr(handle: u32) -> u32 {
    BUFFERS.with(|state| {
        state
            .borrow()
            .values
            .get(&handle)
            .map_or(0, |value| value.as_ptr() as usize as u32)
    })
}

#[no_mangle]
pub extern "C" fn pass_len(handle: u32) -> u32 {
    BUFFERS.with(|state| {
        state
            .borrow()
            .values
            .get(&handle)
            .map_or(0, |value| value.len() as u32)
    })
}

#[no_mangle]
pub extern "C" fn pass_free(handle: u32) {
    BUFFERS.with(|state| {
        if let Some(mut value) = state.borrow_mut().values.remove(&handle) {
            value.fill(0);
        }
    });
}

fn field<T: serde::de::DeserializeOwned>(value: &Value, name: &str) -> Result<T, String> {
    serde_json::from_value(value.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|_| format!("合并参数 {name} 格式无效"))
}

fn dispatch(value: Value) -> Result<Value, String> {
    let result = match value.get("op").and_then(Value::as_str).unwrap_or("") {
        "merge" => serde_json::to_value(v2::merge_sync_payloads(
            field::<SyncPayload>(&value, "local")?,
            field::<SyncPayload>(&value, "remote")?,
        )),
        "accounts" => serde_json::to_value(v2::merge_account_collections(
            field::<Vec<PasswordAccount>>(&value, "local")?,
            field::<Vec<PasswordAccount>>(&value, "remote")?,
        )),
        "folders" => serde_json::to_value(v2::merge_folder_collections(
            field::<Vec<Folder>>(&value, "local")?,
            field::<Vec<Folder>>(&value, "remote")?,
        )),
        "passkeys" => serde_json::to_value(v2::merge_passkey_collections(
            field::<Vec<Passkey>>(&value, "local")?,
            field::<Vec<Passkey>>(&value, "remote")?,
        )),
        "reconcile" => {
            let accounts: Vec<PasswordAccount> = field(&value, "accounts")?;
            let folders: Vec<Folder> = field(&value, "folders")?;
            serde_json::to_value(v2::reconcile_account_folders(accounts, &folders, 0))
        }
        "safety" => {
            let local: SyncPayload = field(&value, "local")?;
            let remote: Option<SyncPayload> = value
                .get("remote")
                .filter(|v| !v.is_null())
                .map(|value| {
                    serde_json::from_value(value.clone())
                        .map_err(|_| "远端合并参数无效".to_string())
                })
                .transpose()?;
            let merged: SyncPayload = field(&value, "merged")?;
            let mode = value.get("mode").and_then(Value::as_str).unwrap_or("merge");
            let report = v2::evaluate_sync_safety(&local, remote.as_ref(), &merged, mode);
            return Ok(json!({"safe":report.safe,"reasons":report.reasons}));
        }
        _ => return Err("未知合并操作".into()),
    };
    result.map_err(|_| "合并结果序列化失败".into())
}

#[no_mangle]
pub extern "C" fn pass_call(handle: u32) -> u32 {
    let input = BUFFERS.with(|state| {
        let state = state.borrow();
        state
            .values
            .get(&handle)
            .ok_or_else(|| "无效合并缓冲区".to_string())
            .and_then(|bytes| {
                serde_json::from_slice(bytes).map_err(|_| "合并 JSON 输入无效".into())
            })
    });
    let output = match input.and_then(dispatch) {
        Ok(result) => json!({"ok":true,"result":result}),
        Err(error) => json!({"ok":false,"error":error}),
    };
    insert(serde_json::to_vec(&output).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_input_invalid_handles_and_limits_are_rejected() {
        assert_eq!(pass_alloc(MAX_BUFFER as u32 + 1), 0);
        let output = pass_call(u32::MAX);
        assert_ne!(output, 0);
        assert!(pass_len(output) > 0);
        pass_free(output);
        pass_free(output);
        assert_eq!(pass_len(output), 0);
        assert!(dispatch(json!({"op":"unknown"})).is_err());
    }
}
