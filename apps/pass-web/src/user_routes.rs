//! 用户创建、登录及会话管理。
use super::*;

pub(super) async fn session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(auth) = state.auth else {
        return Json(json!({"enabled":false})).into_response();
    };
    match auth.resolve(&headers, false) {
        Ok((user, csrf)) => Json(json!({"enabled":true,"authenticated":true,
            "username":user.username,"csrf":csrf}))
        .into_response(),
        Err(_) => Json(json!({"enabled":true,"authenticated":false})).into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct LoginInput {
    username: String,
    password: String,
}

pub(super) async fn login(
    State(state): State<AppState>,
    Json(input): Json<LoginInput>,
) -> Response {
    let Some(auth) = state.auth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cookie_auth = auth.clone();
    match tokio::task::spawn_blocking(move || auth.login(&input.username, &input.password)).await {
        Ok(Ok((token, csrf))) => (
            [(header::SET_COOKIE, cookie_auth.cookie(&token))],
            Json(json!({"ok":true,"csrf":csrf})),
        )
            .into_response(),
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"登录失败，请核对用户名和密码，频繁尝试请稍后重试"})),
        )
            .into_response(),
    }
}

pub(super) async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(auth) = state.auth else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if auth.resolve(&headers, true).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    auth.logout(&headers);
    (
        [(header::SET_COOKIE, auth.cookie(""))],
        Json(json!({"ok":true})),
    )
        .into_response()
}

pub(super) fn add_user(path: &FsPath, username: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Read;
    let mut password = Zeroizing::new(String::new());
    std::io::stdin().take(4097).read_to_string(&mut password)?;
    let password = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .unwrap_or(&password);
    let id = web_auth::create_user(path, username, password)?;
    println!("WEB_USER_CREATED {id}");
    Ok(())
}
