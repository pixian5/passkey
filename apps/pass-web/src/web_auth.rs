//! 网页登录与租户身份：只保存密码派生值，浏览器使用可撤销的短期会话。
use axum::http::{header, HeaderMap};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use fs2::FileExt;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};
use uuid::Uuid;
use zeroize::Zeroizing;

const ITERATIONS: u32 = 310_000;
const SESSION_AGE_MS: i64 = 8 * 60 * 60 * 1000;
const SESSION_IDLE_MS: i64 = 30 * 60 * 1000;
const MAX_USERS: usize = 256;
const COOKIE: &str = "pass_session";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub username: String,
    salt: String,
    verifier: String,
    iterations: u32,
    #[serde(default)]
    disabled: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Users {
    users: Vec<User>,
}

struct Session {
    user: User,
    csrf: String,
    created: i64,
    touched: i64,
}

pub struct WebAuth {
    users: Vec<User>,
    sessions: Mutex<BTreeMap<String, Session>>,
    failures: Mutex<BTreeMap<String, (u32, i64)>>,
    verification_gate: Mutex<()>,
    pub secure_cookie: bool,
}

fn token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn fingerprint(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

pub fn create_user(path: &Path, username: &str, password: &str) -> Result<String, String> {
    if username.trim().is_empty() || username.len() > 128 || !(12..=4096).contains(&password.len())
    {
        return Err("用户名不能为空，登录密码至少需要 12 字节".into());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("用户配置文件名无效")?;
    crate::private_dir(parent)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // 配置独立文件锁覆盖读取、校验和原子替换，防止并行添加用户丢失更新。
    let lock_path = parent.join(format!(".{name}.lock"));
    let lock = options
        .open(&lock_path)
        .map_err(|e| format!("创建用户配置锁失败：{e}"))?;
    lock.try_lock_exclusive()
        .map_err(|_| "用户配置正被修改，请稍后重试")?;
    crate::private_file(&lock_path);
    let mut users: Users = if path.exists() {
        serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|_| "用户配置损坏")?
    } else {
        Users::default()
    };
    if users
        .users
        .iter()
        .any(|user| user.username == username.trim())
    {
        return Err("该用户已存在".into());
    }
    if users.users.len() >= MAX_USERS {
        return Err("登录用户数量已达上限".into());
    }
    let salt = token();
    let key = Zeroizing::new(crate::derive_web_lock_key(
        password,
        salt.as_bytes(),
        ITERATIONS,
    ));
    let id = Uuid::new_v4().to_string();
    users.users.push(User {
        id: id.clone(),
        username: username.trim().into(),
        salt,
        verifier: URL_SAFE_NO_PAD.encode(*key),
        iterations: ITERATIONS,
        disabled: false,
    });
    crate::write_private_atomic(
        parent,
        name,
        &serde_json::to_vec(&users).map_err(|e| e.to_string())?,
    )?;
    Ok(id)
}

impl WebAuth {
    pub fn load(path: &Path, secure_cookie: bool) -> Result<Self, String> {
        let users: Users =
            serde_json::from_slice(&fs::read(path).map_err(|e| format!("读取用户配置失败：{e}"))?)
                .map_err(|_| "用户配置格式无效")?;
        if users.users.is_empty() || users.users.len() > MAX_USERS {
            return Err("用户配置为空或超过数量上限，请检查登录用户".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        for user in &users.users {
            Uuid::parse_str(&user.id).map_err(|_| "租户标识无效")?;
            if !seen.insert(user.username.clone())
                || !ids.insert(user.id.clone())
                || user.username.trim().is_empty()
                || user.username.len() > 128
                || URL_SAFE_NO_PAD
                    .decode(&user.salt)
                    .map_or(true, |raw| raw.len() != 32)
                || URL_SAFE_NO_PAD
                    .decode(&user.verifier)
                    .map_or(true, |raw| raw.len() != 32)
                || !(ITERATIONS..=2_000_000).contains(&user.iterations)
            {
                return Err("用户配置重复或密码派生参数无效".into());
            }
        }
        Ok(Self {
            users: users.users,
            sessions: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(BTreeMap::new()),
            verification_gate: Mutex::new(()),
            secure_cookie,
        })
    }

    pub fn login(&self, username: &str, password: &str) -> Result<(String, String), String> {
        let _verification = self
            .verification_gate
            .try_lock()
            .map_err(|_| "登录验证队列不可用")?;
        let now = crate::now_ms();
        if password.len() > 4096 || username.len() > 128 {
            return Err("登录参数过长".into());
        }
        {
            let failures = self.failures.lock().map_err(|_| "登录状态不可用")?;
            if failures
                .get(username)
                .is_some_and(|(_, until)| *until > now)
            {
                return Err("尝试过于频繁，请稍后重试".into());
            }
        }
        let user = self
            .users
            .iter()
            .find(|user| user.username == username && !user.disabled);
        // 不存在的用户也计算同等成本的派生，避免按响应时间探测用户名。
        let key = Zeroizing::new(crate::derive_web_lock_key(
            password,
            user.map_or(b"unknown-user-salt".as_slice(), |user| user.salt.as_bytes()),
            user.map_or(ITERATIONS, |user| user.iterations),
        ));
        let valid = user.is_some_and(|user| {
            crate::constant_time_equal(
                URL_SAFE_NO_PAD.encode(*key).as_bytes(),
                user.verifier.as_bytes(),
            )
        });
        if !valid {
            let mut failures = self.failures.lock().map_err(|_| "登录状态不可用")?;
            failures.retain(|_, (_, until)| *until >= now - 300_000);
            if failures.len() >= 1024 && !failures.contains_key(username) {
                return Err("尝试过于频繁，请稍后重试".into());
            }
            let state = failures.entry(username.into()).or_default();
            state.0 = state.0.saturating_add(1);
            state.1 = now
                + if state.0 > 3 {
                    (1000i64 << (state.0 - 4).min(6)).min(60_000)
                } else {
                    0
                };
            return Err("用户名或密码错误".into());
        }
        self.failures
            .lock()
            .map_err(|_| "登录状态不可用")?
            .remove(username);
        let session_token = token();
        let csrf = token();
        let mut sessions = self.sessions.lock().map_err(|_| "会话状态不可用")?;
        sessions.retain(|_, session| {
            now - session.created < SESSION_AGE_MS && now - session.touched < SESSION_IDLE_MS
        });
        if sessions.len() >= 512 {
            return Err("会话数量已达上限，请稍后重试".into());
        }
        sessions.insert(
            fingerprint(&session_token),
            Session {
                user: user.unwrap().clone(),
                csrf: csrf.clone(),
                created: now,
                touched: now,
            },
        );
        Ok((session_token, csrf))
    }

    fn cookie_value<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        headers
            .get(header::COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .find_map(|part| part.trim().strip_prefix(&format!("{COOKIE}=")))
    }

    pub fn resolve(&self, headers: &HeaderMap, mutation: bool) -> Result<(User, String), String> {
        let raw = self.cookie_value(headers).ok_or("登录已过期，请重新登录")?;
        let mut sessions = self.sessions.lock().map_err(|_| "会话状态不可用")?;
        let now = crate::now_ms();
        sessions.retain(|_, session| {
            now - session.created < SESSION_AGE_MS && now - session.touched < SESSION_IDLE_MS
        });
        let session = sessions
            .get_mut(&fingerprint(raw))
            .ok_or("登录已过期，请重新登录")?;
        if mutation
            && !headers
                .get("x-pass-csrf")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    crate::constant_time_equal(value.as_bytes(), session.csrf.as_bytes())
                })
        {
            return Err("会话校验失败，请刷新页面".into());
        }
        session.touched = now;
        Ok((session.user.clone(), session.csrf.clone()))
    }

    pub fn logout(&self, headers: &HeaderMap) {
        if let Some(raw) = self.cookie_value(headers) {
            if let Ok(mut sessions) = self.sessions.lock() {
                sessions.remove(&fingerprint(raw));
            }
        }
    }

    pub fn cookie(&self, token: &str) -> String {
        format!(
            "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
            if token.is_empty() {
                0
            } else {
                SESSION_AGE_MS / 1000
            },
            if self.secure_cookie { "; Secure" } else { "" }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_logout_csrf_and_disabled_users_are_enforced() {
        let user = User {
            id: Uuid::new_v4().to_string(),
            username: "synthetic".into(),
            salt: token(),
            verifier: String::new(),
            iterations: ITERATIONS,
            disabled: false,
        };
        let auth = WebAuth {
            users: vec![user.clone()],
            sessions: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(BTreeMap::new()),
            verification_gate: Mutex::new(()),
            secure_cookie: true,
        };
        let raw = token();
        let csrf = token();
        auth.sessions.lock().unwrap().insert(
            fingerprint(&raw),
            Session {
                user,
                csrf: csrf.clone(),
                created: crate::now_ms(),
                touched: crate::now_ms(),
            },
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("{COOKIE}={raw}").parse().unwrap());
        assert!(auth.resolve(&headers, true).is_err());
        headers.insert("x-pass-csrf", csrf.parse().unwrap());
        assert!(auth.resolve(&headers, true).is_ok());
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&fingerprint(&raw))
            .unwrap()
            .touched = crate::now_ms() - SESSION_IDLE_MS - 1;
        assert!(auth.resolve(&headers, true).is_err());
        assert!(auth
            .cookie("synthetic")
            .contains("HttpOnly; SameSite=Strict"));
        assert!(auth.cookie("synthetic").ends_with("; Secure"));
        assert!(auth.cookie("").contains("Max-Age=0"));
    }
}
