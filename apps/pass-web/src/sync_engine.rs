//! 同步预览、条件写入、容量和补偿状态。
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncMode {
    Merge,
    RemoteOverwriteLocal,
    LocalOverwriteRemote,
}

impl SyncMode {
    pub(super) fn parse(value: &str) -> Self {
        match value.trim() {
            "remoteOverwriteLocal" => Self::RemoteOverwriteLocal,
            "localOverwriteRemote" => Self::LocalOverwriteRemote,
            _ => Self::Merge,
        }
    }
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::RemoteOverwriteLocal => "remoteOverwriteLocal",
            Self::LocalOverwriteRemote => "localOverwriteRemote",
        }
    }
}

pub(super) type SyncReport = SyncOperationReport;

#[derive(Debug, Clone)]
pub(super) struct SyncRetryContext {
    pub(super) mode: SyncMode,
    pub(super) idempotency_key: String,
    pub(super) sync_session_id: String,
    pub(super) operation_id: String,
    pub(super) reconcile_remote: bool,
}

pub(super) fn new_sync_trace_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4())
}

pub(super) fn sync_outbox_payload_sha256(payload: &SyncPayload) -> String {
    serde_json::to_vec(payload)
        .map(Sha256::digest)
        .unwrap_or_default()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn sync_outbox_retry_delay_ms(attempts: u32) -> i64 {
    let exponent = attempts.saturating_sub(1).min(8);
    SYNC_OUTBOX_BASE_DELAY_MS
        .saturating_mul(1_i64 << exponent)
        .min(SYNC_OUTBOX_MAX_DELAY_MS)
}

pub(super) fn sync_outbox_source_key(kind: &str, raw: &str) -> Result<String, String> {
    let mut url = Url::parse(raw.trim()).map_err(|_| "同步目标 URL 无效".to_string())?;
    let default_port = match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    if url.port().is_some() && url.port() == default_port {
        let _ = url.set_port(None);
    }
    let normalized = url.to_string().trim_end_matches('/').to_string();
    if kind.trim().is_empty() || normalized.is_empty() {
        return Err("同步目标无效".into());
    }
    Ok(format!("{}|{}", kind.trim(), normalized))
}

pub(super) fn new_sync_retry_context(mode: SyncMode) -> SyncRetryContext {
    SyncRetryContext {
        mode,
        idempotency_key: format!("pass-web-{}", Uuid::new_v4()),
        sync_session_id: new_sync_trace_id("sync"),
        operation_id: new_sync_trace_id("op"),
        reconcile_remote: false,
    }
}

pub(super) fn sync_outbox_context_or_wait(
    v: &mut Vault,
    source_key: &str,
    payload: &SyncPayload,
    force: bool,
    mode: SyncMode,
) -> Result<Result<SyncRetryContext, SyncOutboxItem>, String> {
    let hash = sync_outbox_payload_sha256(payload);
    let Some(item) = v.data.sync_outbox.iter_mut().find(|item| {
        item.source_key == source_key
            && item.payload_sha256 == hash
            && SyncMode::parse(&item.mode) == mode
    }) else {
        return Ok(Ok(new_sync_retry_context(mode)));
    };
    if force && item.status == "paused" {
        item.status = "pendingRetry".into();
        item.attempts = 0;
        item.next_retry_at_ms = 0;
    }
    if !force && (item.status == "paused" || item.next_retry_at_ms > now_ms()) {
        return Ok(Err(item.clone()));
    }
    Ok(Ok(SyncRetryContext {
        mode,
        // outbox 重试先核对远端，再以新幂等键提交重新计算的请求体。
        idempotency_key: format!("pass-web-{}", Uuid::new_v4()),
        sync_session_id: item.sync_session_id.clone(),
        operation_id: item.operation_id.clone(),
        reconcile_remote: true,
    }))
}

pub(super) fn record_sync_outbox_failure(
    v: &mut Vault,
    source_key: &str,
    payload: &SyncPayload,
    context: &SyncRetryContext,
    expected_etag: Option<String>,
    error: &str,
) {
    let hash = sync_outbox_payload_sha256(payload);
    let now = now_ms();
    let previous = v.data.sync_outbox.iter().find(|item| {
        item.source_key == source_key
            && item.payload_sha256 == hash
            && SyncMode::parse(&item.mode) == context.mode
    });
    let attempts = previous
        .map(|item| item.attempts.saturating_add(1))
        .unwrap_or(1)
        .min(SYNC_OUTBOX_MAX_ATTEMPTS);
    let item = SyncOutboxItem {
        source_key: source_key.into(),
        payload: payload.clone(),
        mode: context.mode.as_str().into(),
        payload_sha256: hash,
        expected_etag: expected_etag
            .or_else(|| previous.and_then(|item| item.expected_etag.clone())),
        expected_revision: previous.and_then(|item| item.expected_revision),
        idempotency_key: context.idempotency_key.clone(),
        sync_session_id: context.sync_session_id.clone(),
        operation_id: context.operation_id.clone(),
        created_at_ms: previous.map(|item| item.created_at_ms).unwrap_or(now),
        attempts,
        next_retry_at_ms: now.saturating_add(sync_outbox_retry_delay_ms(attempts)),
        last_error: error.into(),
        status: if attempts >= SYNC_OUTBOX_MAX_ATTEMPTS || !classify_sync_error(error).1 {
            "paused"
        } else {
            "pendingRetry"
        }
        .into(),
    };
    v.data
        .sync_outbox
        .retain(|item| item.source_key != source_key);
    v.data.sync_outbox.push(item);
}

pub(super) fn clear_sync_outbox(v: &mut Vault, source_key: &str) {
    v.data
        .sync_outbox
        .retain(|item| item.source_key != source_key);
}

pub(super) fn sync_mode_for_request(
    v: &Vault,
    source_key: &str,
    local: &SyncPayload,
    requested: SyncMode,
    resume: bool,
) -> SyncMode {
    if resume {
        let hash = sync_outbox_payload_sha256(local);
        if let Some(item) = v
            .data
            .sync_outbox
            .iter()
            .find(|item| item.source_key == source_key && item.payload_sha256 == hash)
        {
            return SyncMode::parse(&item.mode);
        }
    }
    requested
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pending_sync_failure(
    v: &mut Vault,
    source_key: &str,
    source: &str,
    mode: SyncMode,
    context: &SyncRetryContext,
    payload: &SyncPayload,
    local_count: usize,
    remote_count: usize,
    etag: Option<String>,
    error: String,
    stage: &str,
) -> Value {
    let (code, retryable) = classify_sync_error(&error);
    record_sync_outbox_failure(v, source_key, payload, context, etag.clone(), &error);
    json!({"report": SyncReport {
        message: format!("本地已保留合并结果，远端同步待补偿：{error}"),
        reasons: vec![error],
        local_accounts: local_count,
        remote_accounts: remote_count,
        merged_accounts: visible_accounts(payload),
        applied: true,
        pending_retry: true,
        retryable,
        stage: stage.into(),
        code: Some(code.into()),
        etag,
        ..sync_report_base(
            mode,
            false,
            source,
            true,
            &context.sync_session_id,
            &context.operation_id,
        )
    }})
}

pub(super) fn sync_report_base(
    mode: SyncMode,
    dry_run: bool,
    source: &str,
    safe: bool,
    sync_session_id: &str,
    operation_id: &str,
) -> SyncReport {
    SyncReport {
        dry_run,
        mode: mode.as_str().into(),
        safe,
        safety: if safe {
            SyncSafetyStatus::Passed
        } else {
            SyncSafetyStatus::Blocked
        },
        source: source.into(),
        sync_session_id: sync_session_id.into(),
        operation_id: operation_id.into(),
        remote_pulled: true,
        ..Default::default()
    }
}

pub(super) fn classify_sync_error(error: &str) -> (&'static str, bool) {
    let text = error.to_ascii_uppercase();
    if text.contains("PRECONDITION_FAILED")
        || text.contains("HTTP 412")
        || text.contains("HTTP 428")
    {
        ("ETAG_CONFLICT", true)
    } else if text.contains("HTTP 429") || text.contains("RATE_LIMIT") {
        ("RATE_LIMITED", true)
    } else if text.contains("HTTP 503") || text.contains("SERVER_BUSY") {
        ("SERVER_BUSY", true)
    } else if text.contains("HTTP 401") || text.contains("AUTH_REQUIRED") {
        ("AUTH_REQUIRED", false)
    } else if text.contains("HTTP 403") || text.contains("AUTH_FORBIDDEN") {
        ("AUTH_FORBIDDEN", false)
    } else if text.contains("HTTP 413") || text.contains("SYNC_PAYLOAD_TOO_LARGE") {
        ("PAYLOAD_TOO_LARGE", false)
    } else if text.contains("解密") || text.contains("密钥") {
        ("DECRYPT_FAILED", false)
    } else if text.contains("SCHEMA") || text.contains("JSON") || text.contains("PAYLOAD") {
        ("INVALID_SCHEMA", false)
    } else if text.contains("ETAG") {
        ("NO_ETAG", false)
    } else {
        ("REMOTE_UNAVAILABLE", true)
    }
}

#[derive(Debug, Clone)]
pub(super) struct FetchResult {
    pub(super) body: Option<Vec<u8>>,
    pub(super) etag: Option<String>,
    pub(super) max_body_bytes: Option<usize>,
}

pub(super) fn advertised_sync_max_body_bytes(headers: &ReqwestHeaderMap) -> usize {
    headers
        .get("X-Sync-Max-Body-Bytes")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_SYNC_SERVER_MAX_BODY_BYTES)
}

pub(super) fn visible_accounts(payload: &SyncPayload) -> usize {
    payload
        .accounts
        .iter()
        .filter(|a| !a.is_permanently_deleted)
        .count()
}

pub(super) fn canonicalize_sync_aliases(
    mut payload: SyncPayload,
    device_name: &str,
) -> SyncPayload {
    let device = if device_name.trim().is_empty() {
        "pass-web-sync"
    } else {
        device_name
    };
    let _ = sync_alias_groups(&mut payload.accounts, now_ms(), device);
    payload
}

pub(super) fn visible_folders(payload: &SyncPayload) -> usize {
    payload
        .folders
        .iter()
        .filter(|f| !f.is_permanently_deleted)
        .count()
}

pub(super) fn visible_passkeys(payload: &SyncPayload) -> usize {
    payload
        .passkeys
        .iter()
        .filter(|p| !p.is_permanently_deleted)
        .count()
}

pub(super) fn decode_sync_key(raw: &str) -> Result<[u8; 32], String> {
    let text = raw.trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .or_else(|_| STANDARD.decode(text))
        .map_err(|_| "同步加密密钥无效，必须是 256 位密钥或留空".to_string())?;
    if bytes.len() != 32 {
        return Err("同步加密密钥无效，必须是 256 位密钥或留空".into());
    }
    let mut key = [0; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

pub(super) fn encrypt_sync_document(doc: &Value, key_text: &str) -> Result<Vec<u8>, String> {
    if key_text.trim().is_empty() {
        return serde_json::to_vec(doc).map_err(|e| e.to_string());
    }
    let key = decode_sync_key(key_text)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let plaintext = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            aes_gcm::aead::Payload {
                msg: &plaintext,
                aad: b"pass.sync.encrypted.v1",
            },
        )
        .map_err(|_| "同步加密失败".to_string())?;
    let digest = Sha256::digest(key);
    let key_id = digest
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    serde_json::to_vec(&json!({
        "schema": "pass.sync.encrypted.v1",
        "exportedAtMs": doc.get("exportedAtMs").and_then(Value::as_i64).unwrap_or(0),
        "keyId": format!("k1-{key_id}"),
        "cipher": "AES-256-GCM",
        "nonceBase64": STANDARD.encode(nonce),
        "ciphertextBase64": STANDARD.encode(encrypted),
    }))
    .map_err(|e| e.to_string())
}

/// 仅在成功解密后用于收敛判定；旧密钥解开的内容不代表新密钥已写入。
pub(super) fn sync_wire_matches_key(body: Option<&[u8]>, key_text: &str) -> bool {
    let Some(body) = body else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
    if key_text.trim().is_empty() {
        return (schema == "pass.sync.bundle.v2" || schema.is_empty())
            && value.get("cipher").is_none();
    }
    let Ok(key) = decode_sync_key(key_text) else {
        return false;
    };
    let digest = Sha256::digest(key);
    let expected = format!(
        "k1-{}",
        digest
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    schema == "pass.sync.encrypted.v1"
        && value.get("keyId").and_then(Value::as_str) == Some(expected.as_str())
}

#[cfg(test)]
pub(super) fn decrypt_sync_document(raw: &[u8], key_text: &str) -> Result<Value, String> {
    decrypt_sync_document_with_fallback(raw, key_text, "")
}

pub(super) fn decrypt_sync_document_with_fallback(
    raw: &[u8],
    key_text: &str,
    fallback_key_text: &str,
) -> Result<Value, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|e| format!("同步响应不是 JSON：{e}"))?;
    let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema == "pass.sync.bundle.v2" || (schema.is_empty() && value.get("cipher").is_none()) {
        if !key_text.trim().is_empty() {
            return Err("同步密钥已配置，拒绝未加密同步包".into());
        }
        return Ok(value);
    }
    if schema != "pass.sync.encrypted.v1" {
        return Err("不支持的同步包格式".into());
    }
    let keys: Vec<&str> = [key_text, fallback_key_text]
        .into_iter()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    if keys.is_empty() {
        return Err("该同步包为加密信封，但当前未配置同步加密密钥".into());
    }
    let declared_key_id = value.get("keyId").and_then(Value::as_str).unwrap_or("");
    let nonce = STANDARD
        .decode(
            value
                .get("nonceBase64")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
        .map_err(|_| "同步 nonce 无效".to_string())?;
    let ciphertext = STANDARD
        .decode(
            value
                .get("ciphertextBase64")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
        .map_err(|_| "同步密文无效".to_string())?;
    if nonce.len() != 12 {
        return Err("同步 nonce 长度无效".into());
    }
    for candidate in keys {
        let Ok(key) = decode_sync_key(candidate) else {
            continue;
        };
        let digest = Sha256::digest(key);
        let candidate_key_id = format!(
            "k1-{}",
            digest
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        if !declared_key_id.is_empty() && declared_key_id != candidate_key_id {
            continue;
        }
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
        if let Ok(plain) = cipher.decrypt(
            Nonce::from_slice(&nonce),
            aes_gcm::aead::Payload {
                msg: &ciphertext,
                aad: b"pass.sync.encrypted.v1",
            },
        ) {
            return serde_json::from_slice(&plain).map_err(|e| format!("解密后不是合法 JSON：{e}"));
        }
    }
    Err("同步包解密失败，请确认同步密钥一致".into())
}

pub(super) fn sync_base_url(raw: &str) -> Result<String, String> {
    let base = raw.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("同步服务器 URL 不能为空".into());
    }
    let parsed = Url::parse(base).map_err(|_| "同步服务器 URL 无效".to_string())?;
    let local = matches!(parsed.host(), Some(url::Host::Domain(h)) if h.eq_ignore_ascii_case("localhost"))
        || matches!(parsed.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(parsed.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback());
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("同步服务器 URL 不应包含账号、密码、查询串或锚点".into());
    }
    if !parsed.path().is_empty() && parsed.path() != "/" {
        return Err("同步服务器 URL 不应包含路径".into());
    }
    if parsed.scheme() != "https" && !(local && parsed.scheme() == "http") {
        return Err("同步端点必须使用 HTTPS（本机 localhost 可使用 HTTP）".into());
    }
    Ok(base.to_string())
}

pub(super) fn http_client() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))
}

pub(super) fn auth_headers(token: &str) -> Result<ReqwestHeaderMap, String> {
    let mut headers = ReqwestHeaderMap::new();
    if !token.trim().is_empty() {
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", token.trim()))
                .map_err(|_| "Bearer Token 含非法字符".to_string())?,
        );
    }
    Ok(headers)
}

pub(super) fn self_hosted_get(base: &str, token: &str) -> Result<FetchResult, String> {
    let url = format!("{}/v2/sync/state", sync_base_url(base)?);
    let response = http_client()?
        .get(url)
        .headers(auth_headers(token)?)
        .send()
        .map_err(|e| format!("拉取同步状态失败：{e}"))?;
    // 旧版服务器未返回上限时按协议默认 8 MiB 预检，避免超限包进入自动重试。
    let max_body_bytes = Some(advertised_sync_max_body_bytes(response.headers()));
    if response.status() == ReqwestStatusCode::NOT_FOUND {
        return Ok(FetchResult {
            body: None,
            etag: None,
            max_body_bytes,
        });
    }
    if !response.status().is_success() {
        return Err(format!(
            "拉取同步状态失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .map_err(|e| format!("读取同步响应失败：{e}"))?
        .to_vec();
    Ok(FetchResult {
        body: (!body.is_empty()).then_some(body),
        etag,
        max_body_bytes,
    })
}

pub(super) fn self_hosted_put(
    base: &str,
    token: &str,
    body: &[u8],
    etag: Option<&str>,
    max_body_bytes: Option<usize>,
    idempotency_key: &str,
) -> Result<String, String> {
    eprintln!(
        "sync_upload bytes={} limit={:?}",
        body.len(),
        max_body_bytes
    );
    if let Some(limit) = max_body_bytes.filter(|limit| body.len() > *limit) {
        return Err(format!(
            "SYNC_PAYLOAD_TOO_LARGE: 同步包 {} 字节超过服务器请求上限 {} 字节；本地数据已保留，请提高 PASS_SYNC_MAX_BODY_BYTES 后手动重试",
            body.len(), limit
        ));
    }
    let url = format!("{}/v2/sync/state", sync_base_url(base)?);
    let mut headers = auth_headers(token)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    // 先让服务器按 Content-Length 判断上限，超限时不要发送完整密文载荷。
    headers.insert("Expect", HeaderValue::from_static("100-continue"));
    headers.insert(
        "Idempotency-Key",
        HeaderValue::from_str(idempotency_key.trim())
            .map_err(|_| "Idempotency-Key 非法".to_string())?,
    );
    headers.insert(
        "X-Sync-Operation-Id",
        HeaderValue::from_str(idempotency_key.trim())
            .map_err(|_| "同步操作标识非法".to_string())?,
    );
    headers.insert(
        "X-Sync-Client-Version",
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    if let Some(tag) = etag.filter(|v| !v.trim().is_empty()) {
        headers.insert(
            IF_MATCH,
            HeaderValue::from_str(tag.trim()).map_err(|_| "ETag 非法".to_string())?,
        );
    }
    let response = http_client()?
        .put(url)
        .headers(headers)
        .body(body.to_vec())
        .send()
        .map_err(|e| format!("推送同步状态失败：{e}"))?;
    if response.status() == ReqwestStatusCode::PRECONDITION_FAILED
        || response.status() == ReqwestStatusCode::PRECONDITION_REQUIRED
    {
        return Err("PRECONDITION_FAILED".into());
    }
    if !response.status().is_success() {
        if response.status() == ReqwestStatusCode::PAYLOAD_TOO_LARGE {
            return Err(format!("SYNC_PAYLOAD_TOO_LARGE: 同步包 {} 字节超过服务器请求上限；本地数据已保留，请提高 PASS_SYNC_MAX_BODY_BYTES 后手动重试", body.len()));
        }
        return Err(format!(
            "推送同步状态失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    let response_headers = response.headers().clone();
    let receipt: Value = response
        .json()
        .map_err(|e| format!("同步提交回执不是有效 JSON：{e}"))?;
    let etag = response_headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let scope = response_headers
        .get("X-Sync-Scope")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let payload_sha256 = response_headers
        .get("X-Payload-Sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let revision = response_headers
        .get("X-Sync-Revision")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    let idempotency_header = response_headers
        .get("X-Sync-Idempotency-Key")
        .and_then(|v| v.to_str().ok());
    let valid = receipt.get("ok").and_then(Value::as_bool) == Some(true)
        && receipt.get("committed").and_then(Value::as_bool) == Some(true)
        && !scope.is_empty()
        && receipt.get("scope").and_then(Value::as_str) == Some(scope)
        && !etag.is_empty()
        && receipt.get("etag").and_then(Value::as_str) == Some(etag)
        && !payload_sha256.is_empty()
        && receipt.get("payloadSha256").and_then(Value::as_str) == Some(payload_sha256)
        && receipt
            .get("revision")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            == revision
        && idempotency_header == Some(idempotency_key)
        && receipt.get("idempotencyKey").and_then(Value::as_str) == Some(idempotency_key);
    if !valid {
        return Err("服务器未返回可验证的同步提交回执".into());
    }
    Ok(etag.to_string())
}

pub(super) fn self_hosted_versions(base: &str, token: &str) -> Result<Vec<Value>, String> {
    let url = format!("{}/v2/sync/versions", sync_base_url(base)?);
    let response = http_client()?
        .get(url)
        .headers(auth_headers(token)?)
        .send()
        .map_err(|e| format!("读取服务器快照失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "读取服务器快照失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    let value: Value = response
        .json()
        .map_err(|e| format!("解析服务器快照失败：{e}"))?;
    Ok(value
        .as_array()
        .or_else(|| value.get("versions").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("versionId"))
                .and_then(|id| match id {
                    Value::String(value) => Some(value.clone()),
                    Value::Number(value) => Some(value.to_string()),
                    _ => None,
                })?;
            Some(json!({
                "id": id,
                "exportedAtMs": item.get("exportedAtMs").and_then(Value::as_i64).unwrap_or(0),
                "savedAtMs": item.get("savedAtMs").and_then(Value::as_i64).unwrap_or(0),
                "payloadSha256": item.get("payloadSha256").and_then(Value::as_str).unwrap_or("")
            }))
        })
        .collect())
}

pub(super) fn self_hosted_restore_version(
    base: &str,
    token: &str,
    version_id: &str,
    key: &str,
    previous_key: &str,
) -> Result<SyncPayload, String> {
    if !version_id.chars().all(|c| c.is_ascii_digit()) {
        return Err("服务器快照编号无效".into());
    }
    let current = self_hosted_get(base, token)?;
    let etag = current
        .etag
        .ok_or_else(|| "服务器当前状态没有 ETag，无法安全恢复".to_string())?;
    let url = format!(
        "{}/v2/sync/versions/{version_id}/restore",
        sync_base_url(base)?
    );
    let mut headers = auth_headers(token)?;
    headers.insert(
        IF_MATCH,
        HeaderValue::from_str(&etag).map_err(|_| "ETag 非法".to_string())?,
    );
    let idempotency_key = format!("pass-web-restore-{}", Uuid::new_v4());
    headers.insert(
        "Idempotency-Key",
        HeaderValue::from_str(&idempotency_key).map_err(|_| "Idempotency-Key 非法".to_string())?,
    );
    let response = http_client()?
        .post(url)
        .headers(headers)
        .send()
        .map_err(|e| format!("恢复服务器快照失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "恢复服务器快照失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    let response_headers = response.headers().clone();
    let receipt: Value = response
        .json()
        .map_err(|e| format!("恢复提交回执不是有效 JSON：{e}"))?;
    let scope = response_headers
        .get("X-Sync-Scope")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let receipt_etag = response_headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let payload_sha256 = response_headers
        .get("X-Payload-Sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let revision = response_headers
        .get("X-Sync-Revision")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    if receipt.get("ok").and_then(Value::as_bool) != Some(true)
        || receipt.get("committed").and_then(Value::as_bool) != Some(true)
        || receipt.get("scope").and_then(Value::as_str) != Some(scope)
        || receipt.get("etag").and_then(Value::as_str) != Some(receipt_etag)
        || receipt.get("payloadSha256").and_then(Value::as_str) != Some(payload_sha256)
        || receipt
            .get("revision")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            != revision
        || receipt.get("idempotencyKey").and_then(Value::as_str) != Some(idempotency_key.as_str())
        || response_headers
            .get("X-Sync-Idempotency-Key")
            .and_then(|v| v.to_str().ok())
            != Some(idempotency_key.as_str())
    {
        return Err("服务器未返回可验证的恢复提交回执".into());
    }
    let restored = self_hosted_get(base, token)?
        .body
        .ok_or_else(|| "服务器恢复后没有返回同步数据".to_string())?;
    extract_payload(decrypt_sync_document_with_fallback(
        &restored,
        key,
        previous_key,
    )?)
}

pub(super) fn webdav_resource_url(base: &str, remote_path: &str) -> Result<String, String> {
    let path = remote_path.trim().trim_start_matches('/');
    if path.is_empty()
        || path.contains('?')
        || path.contains('#')
        || path.contains("://")
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("WebDAV 远端路径无效".into());
    }
    let mut parsed = Url::parse(base.trim()).map_err(|_| "WebDAV 地址无效".to_string())?;
    let local = matches!(parsed.host(), Some(url::Host::Domain(h)) if h.eq_ignore_ascii_case("localhost"))
        || matches!(parsed.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(parsed.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback());
    if parsed.username() != ""
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("WebDAV 地址不应包含账号、密码、查询串或锚点".into());
    }
    if parsed.scheme() != "https" && !(local && parsed.scheme() == "http") {
        return Err("WebDAV 必须使用 HTTPS（本机 localhost 可使用 HTTP）".into());
    }
    let mut joined = parsed.path().trim_end_matches('/').to_string();
    joined.push('/');
    joined.push_str(path);
    parsed.set_path(&joined);
    Ok(parsed.to_string())
}

pub(super) fn webdav_headers(username: &str, password: &str) -> Result<ReqwestHeaderMap, String> {
    let mut headers = ReqwestHeaderMap::new();
    if !username.trim().is_empty() || !password.is_empty() {
        let value = STANDARD.encode(format!("{}:{}", username.trim(), password));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {value}"))
                .map_err(|_| "WebDAV 凭据含非法字符".to_string())?,
        );
    }
    Ok(headers)
}

pub(super) fn require_webdav_etag_for_existing(
    body: &Option<Vec<u8>>,
    etag: &Option<String>,
) -> Result<(), String> {
    if body.as_ref().is_some_and(|value| !value.is_empty())
        && etag.as_ref().is_none_or(|value| value.trim().is_empty())
    {
        return Err(
            "WebDAV 远端已有同步包但未返回 ETag，无法安全做条件写入。请改用支持 ETag 的 WebDAV，或改用自建服务器作为主源。"
                .into(),
        );
    }
    Ok(())
}

pub(super) fn webdav_get(
    base: &str,
    path: &str,
    username: &str,
    password: &str,
) -> Result<FetchResult, String> {
    let response = http_client()?
        .get(webdav_resource_url(base, path)?)
        .headers(webdav_headers(username, password)?)
        .send()
        .map_err(|e| format!("拉取 WebDAV 同步包失败：{e}"))?;
    if response.status() == ReqwestStatusCode::NOT_FOUND {
        return Ok(FetchResult {
            body: None,
            etag: None,
            max_body_bytes: None,
        });
    }
    if !response.status().is_success() {
        return Err(format!(
            "拉取 WebDAV 同步包失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .map_err(|e| format!("读取 WebDAV 响应失败：{e}"))?
        .to_vec();
    let result = FetchResult {
        body: (!body.is_empty()).then_some(body),
        etag,
        max_body_bytes: None,
    };
    require_webdav_etag_for_existing(&result.body, &result.etag)?;
    Ok(result)
}

pub(super) fn webdav_put(
    base: &str,
    path: &str,
    username: &str,
    password: &str,
    body: &[u8],
    etag: Option<&str>,
) -> Result<String, String> {
    let mut headers = webdav_headers(username, password)?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(tag) = etag.filter(|value| !value.trim().is_empty()) {
        headers.insert(
            IF_MATCH,
            HeaderValue::from_str(tag.trim()).map_err(|_| "WebDAV ETag 非法".to_string())?,
        );
    } else {
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
    }
    let response = http_client()?
        .put(webdav_resource_url(base, path)?)
        .headers(headers)
        .body(body.to_vec())
        .send()
        .map_err(|e| format!("写入 WebDAV 同步包失败：{e}"))?;
    if response.status() == ReqwestStatusCode::PRECONDITION_FAILED
        || response.status() == ReqwestStatusCode::PRECONDITION_REQUIRED
    {
        return Err("PRECONDITION_FAILED".into());
    }
    if !response.status().is_success() {
        return Err(format!(
            "写入 WebDAV 同步包失败 HTTP {}：{}",
            response.status().as_u16(),
            response.text().unwrap_or_default()
        ));
    }
    Ok(response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string())
}

pub(super) fn run_webdav_sync(
    v: &mut Vault,
    mode: SyncMode,
    dry_run: bool,
    force_outbox_retry: bool,
    resume_outbox: bool,
) -> Result<Value, String> {
    let sync_session_id = new_sync_trace_id("sync");
    let operation_id = new_sync_trace_id("op");
    let prefs = v.data.ui_prefs.clone();
    if !prefs
        .get("webdavEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err("WebDAV 同步未启用".into());
    }
    let base = prefs
        .get("webdavBaseUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = prefs
        .get("webdavRemotePath")
        .and_then(Value::as_str)
        .unwrap_or("pass-sync-bundle-v2.json");
    let username = prefs
        .get("webdavUsername")
        .and_then(Value::as_str)
        .unwrap_or("");
    let password = prefs
        .get("webdavPassword")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key = v
        .data
        .sync_settings
        .get("encryptionKey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let previous_key = prefs
        .get("previousEncryptionKey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let local = canonicalize_sync_aliases(v.payload(), &v.data.device_name);
    let source_key = sync_outbox_source_key("webdav", &webdav_resource_url(base, path)?)?;
    let mode = sync_mode_for_request(v, &source_key, &local, mode, resume_outbox && !dry_run);
    let fetched = webdav_get(base, path, username, password)?;
    let mut remote = parse_remote_sync_payload(
        fetched.body.as_deref(),
        &key,
        &previous_key,
        &v.data.device_name,
    )?;
    let remote_for_mode = remote.clone().unwrap_or_default();
    let merged = match mode {
        SyncMode::Merge => pass_merge::v2::merge_sync_payloads(local.clone(), remote_for_mode),
        SyncMode::RemoteOverwriteLocal => remote_for_mode,
        SyncMode::LocalOverwriteRemote => local.clone(),
    };
    let merged = canonicalize_sync_aliases(merged, &v.data.device_name);
    let safety = evaluate_sync_safety(&local, remote.as_ref(), &merged, mode.as_str());
    let local_count = visible_accounts(&local);
    let remote_count = remote.as_ref().map(visible_accounts).unwrap_or(0);
    let merged_count = visible_accounts(&merged);
    let report = SyncReport {
        ok: safety.safe,
        message: if safety.safe {
            format!("WebDAV 预览：本地 {local_count} → 合并 {merged_count}（远端 {remote_count}）")
        } else {
            format!(
                "WebDAV 同步停止：安全检查未通过（{}）",
                safety.reasons.join("、")
            )
        },
        reasons: safety.reasons,
        local_accounts: local_count,
        remote_accounts: remote_count,
        merged_accounts: merged_count,
        stage: if safety.safe {
            "completed"
        } else {
            "safetyChecking"
        }
        .into(),
        code: (!safety.safe).then(|| "SAFETY_BLOCKED".into()),
        etag: fetched.etag.clone(),
        ..sync_report_base(
            mode,
            dry_run,
            "webdav",
            safety.safe,
            &sync_session_id,
            &operation_id,
        )
    };
    if dry_run || !report.safe {
        return Ok(json!({"report": report, "localPayload": local, "payload": merged}));
    }
    let mut to_store = if mode == SyncMode::LocalOverwriteRemote {
        local.clone()
    } else {
        merged.clone()
    };
    let retry_context = match sync_outbox_context_or_wait(
        v,
        &source_key,
        &to_store,
        force_outbox_retry,
        mode,
    )? {
        Ok(context) => context,
        Err(item) => {
            let paused = item.status == "paused";
            return Ok(json!({"report": SyncReport {
                message: if paused {
                    "同步补偿任务已暂停，请点击“立即重试补偿任务”恢复".into()
                } else {
                    format!("同步补偿任务仍在退避，约 {} 秒后自动重试", (item.next_retry_at_ms.saturating_sub(now_ms()) + 999) / 1000)
                },
                local_accounts: local_count,
                merged_accounts: visible_accounts(&to_store),
                applied: true,
                pending_retry: true,
                retryable: !paused,
                stage: if paused { "paused" } else { "waitingRetry" }.into(),
                code: Some(if paused { "RETRY_PAUSED" } else { "RETRY_BACKOFF" }.into()),
                ..sync_report_base(mode, false, "webdav", true, &item.sync_session_id, &item.operation_id)
            }}));
        }
    };
    if retry_context.reconcile_remote
        && sync_wire_matches_key(fetched.body.as_deref(), &key)
        && remote.as_ref() == Some(&to_store)
    {
        if local != to_store {
            v.begin("WebDAV 补偿确认远端后写入本地");
            v.apply_payload(to_store.clone());
            let previous_persist = v.persist_enabled;
            v.persist_enabled = true;
            let save_result = v.save();
            v.persist_enabled = previous_persist;
            save_result
                .map_err(|error| format!("WebDAV 已在远端提交，但本地确认写入失败：{error}"))?;
        }
        clear_sync_outbox(v, &source_key);
        return Ok(json!({"report": SyncReport {
            ok: true,
            message: "WebDAV 远端已包含补偿任务的合并结果，已确认同步完成".into(),
            local_accounts: local_count,
            remote_accounts: remote_count,
            merged_accounts: visible_accounts(&to_store),
            applied: true,
            pushed: true,
            stage: "completed".into(),
            etag: fetched.etag,
            ..sync_report_base(mode, false, "webdav", true, &retry_context.sync_session_id, &retry_context.operation_id)
        }}));
    }
    let mut wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), &key)?;
    let mut current_etag = fetched.etag;
    let mut remote_count = remote.as_ref().map(visible_accounts).unwrap_or(0);
    // Local-first: persist merged vault before remote PUT to avoid
    // remote-updated/local-stale split-brain on local save failure.
    let mut local_applied = false;
    for _attempt in 0..5 {
        if !local_applied || _attempt > 0 {
            if !local_applied {
                v.begin("WebDAV 同步写入本地前自动备份");
            }
            v.apply_payload(to_store.clone());
            // 队列与上传内容必须记录实际落盘后的排序，避免重启后摘要失配而丢失原模式。
            let stored = v.payload();
            if stored != to_store {
                to_store = stored;
                wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), &key)?;
            }
            let previous_persist = v.persist_enabled;
            v.persist_enabled = true;
            let save_result = v.save();
            v.persist_enabled = previous_persist;
            save_result
                .map_err(|error| format!("WebDAV 合并结果写入本地失败，未推送远端：{error}"))?;
            local_applied = true;
        }
        match webdav_put(
            base,
            path,
            username,
            password,
            &wire,
            current_etag.as_deref(),
        ) {
            Ok(new_etag) => {
                clear_sync_outbox(v, &source_key);
                return Ok(json!({"report": SyncReport {
                    ok: true,
                    message: format!("WebDAV 同步完成：账号 {}→{}", local_count, visible_accounts(&to_store)),
                    local_accounts: local_count,
                    remote_accounts: remote_count,
                    merged_accounts: visible_accounts(&to_store),
                    applied: true,
                    pushed: true,
                    stage: "completed".into(),
                    etag: Some(new_etag),
                    ..sync_report_base(mode, false, "webdav", true, &retry_context.sync_session_id, &retry_context.operation_id)
                }}));
            }
            Err(error) if error == "PRECONDITION_FAILED" && _attempt < 4 => {
                let latest = match webdav_get(base, path, username, password) {
                    Ok(latest) => latest,
                    Err(error) => {
                        return Ok(pending_sync_failure(
                            v,
                            &source_key,
                            "webdav",
                            mode,
                            &retry_context,
                            &to_store,
                            local_count,
                            remote_count,
                            current_etag.clone(),
                            error,
                            "pullingRemote",
                        ));
                    }
                };
                current_etag = latest.etag.clone();
                remote = match parse_remote_sync_payload(
                    latest.body.as_deref(),
                    &key,
                    &previous_key,
                    &v.data.device_name,
                ) {
                    Ok(remote) => remote,
                    Err(error) => {
                        return Ok(pending_sync_failure(
                            v,
                            &source_key,
                            "webdav",
                            mode,
                            &retry_context,
                            &to_store,
                            local_count,
                            remote_count,
                            current_etag.clone(),
                            error,
                            "pullingRemote",
                        ));
                    }
                };
                let remote_for_mode = remote.clone().unwrap_or_default();
                let merged = match mode {
                    SyncMode::Merge => {
                        pass_merge::v2::merge_sync_payloads(to_store.clone(), remote_for_mode)
                    }
                    SyncMode::RemoteOverwriteLocal => remote_for_mode,
                    SyncMode::LocalOverwriteRemote => local.clone(),
                };
                let safety =
                    evaluate_sync_safety(&to_store, remote.as_ref(), &merged, mode.as_str());
                if !safety.safe {
                    return Ok(json!({"report": SyncReport {
                        message: format!("WebDAV 同步停止：安全检查未通过（{}）", safety.reasons.join("、")),
                        reasons: safety.reasons,
                        local_accounts: visible_accounts(&local),
                        remote_accounts: remote.as_ref().map(visible_accounts).unwrap_or(0),
                        merged_accounts: visible_accounts(&merged),
                        applied: local_applied,
                        stage: "safetyChecking".into(),
                        code: Some("SAFETY_BLOCKED".into()),
                        etag: current_etag.clone(),
                        ..sync_report_base(mode, false, "webdav", false, &sync_session_id, &operation_id)
                    }}));
                }
                to_store = if mode == SyncMode::LocalOverwriteRemote {
                    local.clone()
                } else {
                    canonicalize_sync_aliases(merged, &v.data.device_name)
                };
                remote_count = remote.as_ref().map(visible_accounts).unwrap_or(0);
                wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), &key)?;
            }
            Err(error) => {
                if let Ok(probe) = webdav_get(base, path, username, password) {
                    if let Ok(Some(remote)) = parse_remote_sync_payload(
                        probe.body.as_deref(),
                        &key,
                        &previous_key,
                        &v.data.device_name,
                    ) {
                        if sync_wire_matches_key(probe.body.as_deref(), &key) && remote == to_store
                        {
                            clear_sync_outbox(v, &source_key);
                            return Ok(json!({"report": SyncReport {
                                ok: true,
                                message: "WebDAV 远端已提交本次合并结果，已通过回读确认".into(),
                                local_accounts: local_count,
                                remote_accounts: remote_count,
                                merged_accounts: visible_accounts(&to_store),
                                applied: true,
                                pushed: true,
                                stage: "completed".into(),
                                etag: probe.etag,
                                ..sync_report_base(mode, false, "webdav", true, &retry_context.sync_session_id, &retry_context.operation_id)
                            }}));
                        }
                    }
                }
                return Ok(pending_sync_failure(
                    v,
                    &source_key,
                    "webdav",
                    mode,
                    &retry_context,
                    &to_store,
                    local_count,
                    remote_count,
                    current_etag.clone(),
                    error,
                    "pushingRemote",
                ));
            }
        }
    }
    record_sync_outbox_failure(
        v,
        &source_key,
        &to_store,
        &retry_context,
        current_etag.clone(),
        "PRECONDITION_FAILED",
    );
    Ok(json!({"report": SyncReport {
        message: "本地已更新为合并结果，但 WebDAV 同步冲突重试次数已用尽，请重试同步".into(),
        reasons: vec!["PRECONDITION_FAILED".into()],
        local_accounts: local_count,
        remote_accounts: remote_count,
        merged_accounts: visible_accounts(&to_store),
        applied: local_applied,
        pending_retry: true,
        retryable: true,
        stage: "pushingRemote".into(),
        code: Some("ETAG_CONFLICT".into()),
        etag: current_etag.clone(),
        ..sync_report_base(mode, false, "webdav", true, &retry_context.sync_session_id, &retry_context.operation_id)
    }}))
}

pub(super) fn run_self_hosted_sync(
    v: &mut Vault,
    mode: SyncMode,
    dry_run: bool,
    force_outbox_retry: bool,
    resume_outbox: bool,
) -> Result<Value, String> {
    let sync_session_id = new_sync_trace_id("sync");
    let operation_id = new_sync_trace_id("op");
    let settings = v.data.sync_settings.clone();
    if !settings
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err("同步未启用".into());
    }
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
        .unwrap_or("")
        .to_string();
    let local = canonicalize_sync_aliases(v.payload(), &v.data.device_name);
    let source_key = sync_outbox_source_key("server", base)?;
    let mode = sync_mode_for_request(v, &source_key, &local, mode, resume_outbox && !dry_run);
    let fetched = self_hosted_get(base, token)?;
    let mut remote = parse_remote_sync_payload(
        fetched.body.as_deref(),
        key,
        &previous_key,
        &v.data.device_name,
    )?;
    let remote_for_mode = remote.clone().unwrap_or_default();
    let merged = match mode {
        SyncMode::Merge => pass_merge::v2::merge_sync_payloads(local.clone(), remote_for_mode),
        SyncMode::RemoteOverwriteLocal => remote_for_mode,
        SyncMode::LocalOverwriteRemote => local.clone(),
    };
    let merged = canonicalize_sync_aliases(merged, &v.data.device_name);
    let safety = evaluate_sync_safety(&local, remote.as_ref(), &merged, mode.as_str());
    let local_count = visible_accounts(&local);
    let remote_count = remote.as_ref().map(visible_accounts).unwrap_or(0);
    let merged_count = visible_accounts(&merged);
    let report = SyncReport {
        ok: safety.safe,
        message: if safety.safe {
            format!("同步预览：本地 {local_count} → 合并 {merged_count}（远端 {remote_count}）")
        } else {
            format!("同步停止：安全检查未通过（{}）", safety.reasons.join("、"))
        },
        reasons: safety.reasons,
        local_accounts: local_count,
        remote_accounts: remote_count,
        merged_accounts: merged_count,
        stage: if safety.safe {
            "completed"
        } else {
            "safetyChecking"
        }
        .into(),
        code: (!safety.safe).then(|| "SAFETY_BLOCKED".into()),
        etag: fetched.etag.clone(),
        max_body_bytes: fetched.max_body_bytes,
        payload_bytes: if dry_run && safety.safe {
            Some(encrypt_sync_document(&sync_bundle_document(v, &merged), key)?.len())
        } else {
            None
        },
        ..sync_report_base(
            mode,
            dry_run,
            "selfHosted",
            safety.safe,
            &sync_session_id,
            &operation_id,
        )
    };
    if dry_run || !report.safe {
        return Ok(json!({
            "report": report,
            "localPayload": local,
            "payload": merged
        }));
    }
    let mut to_store = if mode == SyncMode::LocalOverwriteRemote {
        local.clone()
    } else {
        merged.clone()
    };
    let device = v.data.device_name.clone();
    for account in &mut to_store.accounts {
        if account.last_operated_device_name.trim().is_empty() {
            account.last_operated_device_name = device.clone();
        }
    }
    let _ = sync_alias_groups(&mut to_store.accounts, now_ms(), &device);
    let retry_context = match sync_outbox_context_or_wait(
        v,
        &source_key,
        &to_store,
        force_outbox_retry,
        mode,
    )? {
        Ok(context) => context,
        Err(item) => {
            let paused = item.status == "paused";
            return Ok(json!({"report": SyncReport {
                message: if paused {
                    "同步补偿任务已暂停，请点击“立即重试补偿任务”恢复".into()
                } else {
                    format!("同步补偿任务仍在退避，约 {} 秒后自动重试", (item.next_retry_at_ms.saturating_sub(now_ms()) + 999) / 1000)
                },
                local_accounts: local_count,
                merged_accounts: visible_accounts(&to_store),
                applied: true,
                pending_retry: true,
                retryable: !paused,
                stage: if paused { "paused" } else { "waitingRetry" }.into(),
                code: Some(if paused { "RETRY_PAUSED" } else { "RETRY_BACKOFF" }.into()),
                ..sync_report_base(mode, false, "selfHosted", true, &item.sync_session_id, &item.operation_id)
            }}));
        }
    };
    if retry_context.reconcile_remote
        && sync_wire_matches_key(fetched.body.as_deref(), key)
        && remote.as_ref() == Some(&to_store)
    {
        if local != to_store {
            v.begin("补偿确认远端后写入本地");
            v.apply_payload(to_store.clone());
            let previous_persist = v.persist_enabled;
            v.persist_enabled = true;
            let save_result = v.save();
            v.persist_enabled = previous_persist;
            save_result.map_err(|error| format!("远端已提交，但本地确认写入失败：{error}"))?;
        }
        clear_sync_outbox(v, &source_key);
        return Ok(json!({"report": SyncReport {
            ok: true,
            message: "远端已包含补偿任务的合并结果，已确认同步完成".into(),
            local_accounts: local_count,
            remote_accounts: remote_count,
            merged_accounts: visible_accounts(&to_store),
            applied: true,
            pushed: true,
            stage: "completed".into(),
            etag: fetched.etag,
            ..sync_report_base(mode, false, "selfHosted", true, &retry_context.sync_session_id, &retry_context.operation_id)
        }}));
    }
    let mut wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), key)?;
    let mut attempt = 0;
    let mut current_etag = fetched.etag;
    let mut remote_max_body_bytes = fetched.max_body_bytes;
    let mut local_applied = false;
    loop {
        attempt += 1;
        if !local_applied || attempt > 1 {
            if !local_applied {
                v.begin("同步写入本地前自动备份");
            }
            v.apply_payload(to_store.clone());
            // 与 WebDAV 一致，保持落盘、上传和补偿队列使用同一个完整候选。
            let stored = v.payload();
            if stored != to_store {
                to_store = stored;
                wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), key)?;
            }
            let previous_persist = v.persist_enabled;
            v.persist_enabled = true;
            let save_result = v.save();
            v.persist_enabled = previous_persist;
            save_result.map_err(|error| format!("合并结果写入本地失败，未推送远端：{error}"))?;
            local_applied = true;
        }
        match self_hosted_put(
            base,
            token,
            &wire,
            current_etag.as_deref(),
            remote_max_body_bytes,
            &retry_context.idempotency_key,
        ) {
            Ok(new_etag) => {
                clear_sync_outbox(v, &source_key);
                return Ok(json!({
                    "report": SyncReport {
                        ok: true,
                        message: format!("同步完成：账号 {local_count}→{}", visible_accounts(&to_store)),
                        local_accounts: local_count,
                        remote_accounts: remote_count,
                        merged_accounts: visible_accounts(&to_store),
                        applied: true,
                        pushed: true,
                        stage: "completed".into(),
                        etag: Some(new_etag),
                        payload_bytes: Some(wire.len()),
                        max_body_bytes: remote_max_body_bytes,
                        ..sync_report_base(mode, false, "selfHosted", true, &retry_context.sync_session_id, &retry_context.operation_id)
                    }
                }));
            }
            Err(error) if error == "PRECONDITION_FAILED" && attempt < 5 => {
                let latest = match self_hosted_get(base, token) {
                    Ok(latest) => latest,
                    Err(error) => {
                        return Ok(pending_sync_failure(
                            v,
                            &source_key,
                            "selfHosted",
                            mode,
                            &retry_context,
                            &to_store,
                            local_count,
                            remote_count,
                            current_etag.clone(),
                            error,
                            "pullingRemote",
                        ));
                    }
                };
                current_etag = latest.etag.clone();
                remote_max_body_bytes = latest.max_body_bytes.or(remote_max_body_bytes);
                remote = match parse_remote_sync_payload(
                    latest.body.as_deref(),
                    key,
                    &previous_key,
                    &v.data.device_name,
                ) {
                    Ok(remote) => remote,
                    Err(error) => {
                        return Ok(pending_sync_failure(
                            v,
                            &source_key,
                            "selfHosted",
                            mode,
                            &retry_context,
                            &to_store,
                            local_count,
                            remote_count,
                            current_etag.clone(),
                            error,
                            "pullingRemote",
                        ));
                    }
                };
                let remote_for_mode = remote.clone().unwrap_or_default();
                let merged = match mode {
                    SyncMode::Merge => {
                        pass_merge::v2::merge_sync_payloads(to_store.clone(), remote_for_mode)
                    }
                    SyncMode::RemoteOverwriteLocal => remote_for_mode,
                    SyncMode::LocalOverwriteRemote => local.clone(),
                };
                let safety =
                    evaluate_sync_safety(&to_store, remote.as_ref(), &merged, mode.as_str());
                if !safety.safe {
                    return Ok(json!({"report": SyncReport {
                        message: format!("同步停止：安全检查未通过（{}）", safety.reasons.join("、")),
                        reasons: safety.reasons,
                        local_accounts: visible_accounts(&local),
                        remote_accounts: remote.as_ref().map(visible_accounts).unwrap_or(0),
                        merged_accounts: visible_accounts(&merged),
                        applied: local_applied,
                        stage: "safetyChecking".into(),
                        code: Some("SAFETY_BLOCKED".into()),
                        etag: current_etag.clone(),
                        ..sync_report_base(mode, false, "selfHosted", false, &sync_session_id, &operation_id)
                    }}));
                }
                to_store = if mode == SyncMode::LocalOverwriteRemote {
                    local.clone()
                } else {
                    canonicalize_sync_aliases(merged, &v.data.device_name)
                };
                let device = v.data.device_name.clone();
                for account in &mut to_store.accounts {
                    if account.last_operated_device_name.trim().is_empty() {
                        account.last_operated_device_name = device.clone();
                    }
                }
                let _ = sync_alias_groups(&mut to_store.accounts, now_ms(), &device);
                wire = encrypt_sync_document(&sync_bundle_document(v, &to_store), key)?;
            }
            Err(error) => {
                // 容量拒绝一定未提交，避免无效回读导致大库重复传输。
                let probe = if classify_sync_error(&error).0 == "PAYLOAD_TOO_LARGE" {
                    None
                } else {
                    self_hosted_get(base, token).ok()
                };
                if let Some(probe) = probe {
                    if let Ok(Some(remote)) = parse_remote_sync_payload(
                        probe.body.as_deref(),
                        key,
                        &previous_key,
                        &v.data.device_name,
                    ) {
                        if sync_wire_matches_key(probe.body.as_deref(), key) && remote == to_store {
                            clear_sync_outbox(v, &source_key);
                            return Ok(json!({"report": SyncReport {
                                ok: true,
                                message: "远端已提交本次合并结果，已通过回读确认".into(),
                                local_accounts: local_count,
                                remote_accounts: remote_count,
                                merged_accounts: visible_accounts(&to_store),
                                applied: true,
                                pushed: true,
                                stage: "completed".into(),
                                etag: probe.etag,
                                ..sync_report_base(mode, false, "selfHosted", true, &retry_context.sync_session_id, &retry_context.operation_id)
                            }}));
                        }
                    }
                }
                let mut failure = pending_sync_failure(
                    v,
                    &source_key,
                    "selfHosted",
                    mode,
                    &retry_context,
                    &to_store,
                    local_count,
                    remote_count,
                    current_etag.clone(),
                    error,
                    "pushingRemote",
                );
                failure["report"]["payloadBytes"] = json!(wire.len());
                failure["report"]["maxBodyBytes"] = json!(remote_max_body_bytes);
                return Ok(failure);
            }
        }
    }
}
