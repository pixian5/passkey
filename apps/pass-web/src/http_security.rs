//! HTTP 安全中间件、防 DNS Rebinding / CSRF 校验与主密码解锁退避限频。

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::sync::Mutex;
use url::Url;

pub const DEFAULT_WEB_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const UNLOCK_FREE_ATTEMPTS: u32 = 3;
const UNLOCK_BASE_COOLDOWN_MS: i64 = 1_000;
const UNLOCK_MAX_COOLDOWN_MS: i64 = 60_000;

const CSP_HEADER_VALUE: &str = "default-src 'self'; connect-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

#[derive(Clone, Debug, Default)]
pub struct HttpSecurityConfig {
    pub auth_enabled: bool,
    pub allowed_hosts: Vec<String>,
    pub allowed_origins: Vec<String>,
}

impl HttpSecurityConfig {
    pub fn from_env(auth_enabled: bool) -> Self {
        let allowed_hosts = parse_csv_env("PASS_WEB_ALLOWED_HOSTS");
        let allowed_origins = parse_csv_env("PASS_WEB_ALLOWED_ORIGINS");
        Self {
            auth_enabled,
            allowed_hosts,
            allowed_origins,
        }
    }
}

fn parse_csv_env(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

pub fn max_body_bytes_from_env() -> usize {
    std::env::var("PASS_WEB_MAX_BODY_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.max(64 * 1024))
        .unwrap_or(DEFAULT_WEB_MAX_BODY_BYTES)
}

pub fn extract_host_without_port(raw_host: &str) -> Option<String> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let ipv6 = &rest[..end];
        let after = &rest[end + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
        return Some(ipv6.to_ascii_lowercase());
    }
    if trimmed.matches(':').count() > 1 {
        return Some(trimmed.to_ascii_lowercase());
    }
    let host = trimmed.split(':').next().unwrap_or("").trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim()
            .trim_matches(['[', ']'])
            .to_ascii_lowercase()
            .as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn host_allowed_in_unauthenticated_mode(host: &str, allowed_hosts: &[String]) -> bool {
    is_loopback_host(host) || allowed_hosts.iter().any(|allowed| allowed == host)
}

pub fn validate_request_host_and_origin(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    config: &HttpSecurityConfig,
) -> Result<(), (StatusCode, &'static str)> {
    let raw_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let parsed_host = if raw_host.is_empty() {
        None
    } else {
        Some(
            extract_host_without_port(raw_host)
                .ok_or((StatusCode::BAD_REQUEST, "Host 请求头无效"))?,
        )
    };

    if let Some(host) = parsed_host.as_deref() {
        let allowed = if config.auth_enabled {
            config.allowed_hosts.is_empty()
                || host_allowed_in_unauthenticated_mode(host, &config.allowed_hosts)
        } else {
            host_allowed_in_unauthenticated_mode(host, &config.allowed_hosts)
        };
        if !allowed {
            return Err((
                StatusCode::FORBIDDEN,
                "请求 Host 不在允许列表中（防 DNS Rebinding）",
            ));
        }
    }

    let is_api_mutation =
        path.starts_with("/api/") && *method != Method::GET && *method != Method::HEAD;
    if config.auth_enabled
        && is_api_mutation
        && headers.contains_key(header::COOKIE)
        && !headers.contains_key(header::ORIGIN)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "带会话 Cookie 的写请求必须包含 Origin",
        ));
    }
    if path == "/api/session"
        && headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        return Err((StatusCode::FORBIDDEN, "拒绝跨站调用 Pass Web API"));
    }
    if !is_api_mutation {
        return Ok(());
    }

    if let Some(fetch_site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        if fetch_site.eq_ignore_ascii_case("cross-site") {
            let origin_explicitly_allowed = headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .map(|origin| {
                    let normalized = origin.trim().to_ascii_lowercase();
                    config
                        .allowed_origins
                        .iter()
                        .any(|item| item == &normalized)
                })
                .unwrap_or(false);
            if !origin_explicitly_allowed {
                return Err((StatusCode::FORBIDDEN, "拒绝跨站调用 Pass Web API"));
            }
        }
    }

    if let Some(raw_origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        let normalized_origin = raw_origin.trim().to_ascii_lowercase();
        if config
            .allowed_origins
            .iter()
            .any(|item| item == &normalized_origin)
        {
            return Ok(());
        }
        if config.auth_enabled && !config.allowed_origins.is_empty() {
            return Err((StatusCode::FORBIDDEN, "Origin 不在允许列表中"));
        }
        let parsed_origin = Url::parse(raw_origin.trim())
            .map_err(|_| (StatusCode::FORBIDDEN, "Origin 请求头无效"))?;
        let origin_host = parsed_origin
            .host_str()
            .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
            .ok_or((StatusCode::FORBIDDEN, "Origin 请求头缺少主机名"))?;
        if !config.auth_enabled
            && !host_allowed_in_unauthenticated_mode(&origin_host, &config.allowed_hosts)
        {
            return Err((
                StatusCode::FORBIDDEN,
                "拒绝非回环来源调用无令牌 Pass Web API",
            ));
        }
        if let Some(host) = parsed_host.as_deref() {
            if origin_host != host {
                return Err((StatusCode::FORBIDDEN, "Origin 与 Host 不一致，拒绝跨源调用"));
            }
            if let Some(request_port) = raw_host_port(raw_host) {
                let origin_port = parsed_origin.port_or_known_default();
                if origin_port != Some(request_port) {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "Origin 端口与 Host 不一致，拒绝跨源调用",
                    ));
                }
            }
        }
    }

    Ok(())
}

fn raw_host_port(raw_host: &str) -> Option<u16> {
    let trimmed = raw_host.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let after = &rest[end + 1..];
        return after.strip_prefix(':')?.parse::<u16>().ok();
    }
    if trimmed.matches(':').count() == 1 {
        return trimmed.split(':').nth(1)?.parse::<u16>().ok();
    }
    None
}

pub fn apply_security_headers(headers: &mut HeaderMap, is_api: bool) {
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER_VALUE),
    );
    if is_api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    }
}

pub async fn security_middleware(
    State(config): State<HttpSecurityConfig>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let is_api = path.starts_with("/api/");
    if let Err((status, message)) =
        validate_request_host_and_origin(request.method(), &path, request.headers(), &config)
    {
        let mut response = (status, Json(json!({ "error": message }))).into_response();
        apply_security_headers(response.headers_mut(), is_api);
        return response;
    }
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        response = (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error":"请求超过网页端大小限制，请减少导入内容或提高 PASS_WEB_MAX_BODY_BYTES 配置"
            })),
        )
            .into_response();
    }
    apply_security_headers(response.headers_mut(), is_api);
    response
}

#[derive(Default)]
struct ThrottleState {
    consecutive_failures: u32,
    locked_until_ms: i64,
}

#[derive(Default)]
pub struct UnlockThrottle {
    state: Mutex<ThrottleState>,
}

impl UnlockThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_allowed(&self, now_ms: i64) -> Result<(), String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "解锁限频状态锁失败".to_string())?;
        if guard.locked_until_ms > now_ms {
            let wait_secs = (guard.locked_until_ms - now_ms + 999) / 1000;
            return Err(format!(
                "主密码连续错误次数过多，请等待 {wait_secs} 秒后重试"
            ));
        }
        Ok(())
    }

    pub fn record_failure(&self, now_ms: i64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
            if guard.consecutive_failures > UNLOCK_FREE_ATTEMPTS {
                let shift = (guard.consecutive_failures - UNLOCK_FREE_ATTEMPTS - 1).min(6);
                let cooldown = UNLOCK_BASE_COOLDOWN_MS
                    .saturating_mul(1_i64 << shift)
                    .min(UNLOCK_MAX_COOLDOWN_MS);
                guard.locked_until_ms = now_ms.saturating_add(cooldown);
            }
        }
    }

    pub fn record_success(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.consecutive_failures = 0;
            guard.locked_until_ms = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthenticated_mode_rejects_dns_rebinding_host_and_cross_origin() {
        let config = HttpSecurityConfig::default();

        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:53335"));
        ok_headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:53335"),
        );
        assert!(validate_request_host_and_origin(
            &Method::POST,
            "/api/invoke/get_app_state",
            &ok_headers,
            &config,
        )
        .is_ok());

        let mut rebind_headers = HeaderMap::new();
        rebind_headers.insert(header::HOST, HeaderValue::from_static("evil.example:53335"));
        assert_eq!(
            validate_request_host_and_origin(&Method::GET, "/", &rebind_headers, &config,)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );

        let mut cross_origin = HeaderMap::new();
        cross_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:53335"));
        cross_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert_eq!(
            validate_request_host_and_origin(
                &Method::POST,
                "/api/invoke/get_app_state",
                &cross_origin,
                &config,
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );

        let mut cross_port = HeaderMap::new();
        cross_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:53335"));
        cross_port.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9999"),
        );
        assert_eq!(
            validate_request_host_and_origin(
                &Method::POST,
                "/api/invoke/get_app_state",
                &cross_port,
                &config,
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn authenticated_mode_allows_proxied_host_but_still_blocks_cross_origin_csrf() {
        let config = HttpSecurityConfig {
            auth_enabled: true,
            allowed_hosts: vec![],
            allowed_origins: vec![],
        };
        let mut same_origin = HeaderMap::new();
        same_origin.insert(header::HOST, HeaderValue::from_static("pass.example.com"));
        same_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://pass.example.com"),
        );
        assert!(validate_request_host_and_origin(
            &Method::POST,
            "/api/invoke/get_app_state",
            &same_origin,
            &config,
        )
        .is_ok());

        let mut csrf = HeaderMap::new();
        csrf.insert(header::HOST, HeaderValue::from_static("pass.example.com"));
        csrf.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://attacker.invalid"),
        );
        assert_eq!(
            validate_request_host_and_origin(
                &Method::POST,
                "/api/invoke/get_app_state",
                &csrf,
                &config,
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn authenticated_mode_enforces_configured_host_and_requires_origin_for_cookie_writes() {
        let config = HttpSecurityConfig {
            auth_enabled: true,
            allowed_hosts: vec!["pk.xbz.app".into()],
            allowed_origins: vec!["https://pk.xbz.app".into()],
        };
        let mut host = HeaderMap::new();
        host.insert(header::HOST, HeaderValue::from_static("attacker.invalid"));
        assert_eq!(
            validate_request_host_and_origin(&Method::GET, "/", &host, &config)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );

        let mut cookie_write = HeaderMap::new();
        cookie_write.insert(header::HOST, HeaderValue::from_static("pk.xbz.app"));
        cookie_write.insert(
            header::COOKIE,
            HeaderValue::from_static("pass_session=test"),
        );
        assert_eq!(
            validate_request_host_and_origin(&Method::POST, "/api/logout", &cookie_write, &config,)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );

        cookie_write.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://pk.xbz.app"),
        );
        assert!(validate_request_host_and_origin(
            &Method::POST,
            "/api/logout",
            &cookie_write,
            &config,
        )
        .is_ok());
    }

    #[test]
    fn security_headers_cover_static_and_api_no_store() {
        let mut static_headers = HeaderMap::new();
        apply_security_headers(&mut static_headers, false);
        assert_eq!(static_headers.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            static_headers.get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert!(static_headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert!(!static_headers.contains_key(header::CACHE_CONTROL));

        let mut api_headers = HeaderMap::new();
        apply_security_headers(&mut api_headers, true);
        assert_eq!(api_headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }

    #[test]
    fn unlock_throttle_allows_three_mistakes_then_backs_off_exponentially() {
        let throttle = UnlockThrottle::new();
        for i in 0..3 {
            assert!(throttle.check_allowed(10_000 + i).is_ok());
            throttle.record_failure(10_000 + i);
        }
        assert!(throttle.check_allowed(10_003).is_ok());
        throttle.record_failure(10_003); // 4th failure -> 1s cooldown
        assert!(throttle.check_allowed(10_500).is_err());
        assert!(throttle.check_allowed(11_003).is_ok());
        throttle.record_failure(11_003); // 5th failure -> 2s cooldown
        assert!(throttle.check_allowed(12_500).is_err());
        assert!(throttle.check_allowed(13_003).is_ok());
        throttle.record_success();
        assert!(throttle.check_allowed(13_004).is_ok());
    }
}
