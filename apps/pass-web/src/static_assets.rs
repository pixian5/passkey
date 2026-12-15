//! 版本化静态资源及前端路由。
use super::*;

pub(super) async fn static_file(State(state): State<AppState>, uri: Uri) -> Response {
    static_response(&state.static_dir, uri.path())
}

// 版本放在目录里，浏览器解析相对导入时会自动保留它，覆盖间接依赖。
pub(super) const ASSET_PREFIX: &str = concat!("/assets/", env!("CARGO_PKG_VERSION"), "/");

pub(super) fn static_response(root: &FsPath, request_path: &str) -> Response {
    let missing = || (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    let versioned = request_path.starts_with("/assets/");
    let rel = if versioned {
        // 避免用新版内容填充旧版缓存，缺失资源也不能回退成首页。
        match request_path.strip_prefix(ASSET_PREFIX) {
            Some(rel) if rel.starts_with("src/") || rel.starts_with("vendor/") => rel,
            _ => return missing(),
        }
    } else {
        request_path.trim_start_matches('/')
    };
    if rel.contains("..") || rel.contains(['\\', ':']) {
        return missing();
    }
    let mut path = root.join(rel);
    if !path.is_file() {
        if versioned || rel.starts_with("src/") || rel.starts_with("vendor/") {
            return missing();
        }
        path = root.join("index.html");
    }
    match fs::read(&path) {
        Ok(mut bytes) => {
            let mime = match path.extension().and_then(|x| x.to_str()).unwrap_or("") {
                "html" => {
                    // 只改网页服务返回的入口，桌面端和扩展继续使用原始构建文件。
                    let Ok(html) = String::from_utf8(bytes) else {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    };
                    let mut html = html;
                    for attribute in ["href", "src"] {
                        for directory in ["src", "vendor"] {
                            let prefix = format!("{attribute}=\"/");
                            html = html.replace(
                                &format!("{prefix}{directory}/"),
                                &format!("{attribute}=\"{ASSET_PREFIX}{directory}/"),
                            );
                        }
                    }
                    bytes = html.into_bytes();
                    "text/html; charset=utf-8"
                }
                "js" => "text/javascript; charset=utf-8",
                "css" => "text/css; charset=utf-8",
                "json" => "application/json",
                _ => "application/octet-stream",
            };
            // 首页和旧地址每次取最新内容，只有当前版本的静态文件允许长期复用。
            let cache = if versioned && !mime.starts_with("text/html") {
                "public, max-age=31536000, immutable"
            } else {
                "no-store"
            };
            Response::builder()
                .header(header::CACHE_CONTROL, cache)
                .header(header::CONTENT_TYPE, mime)
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => missing(),
    }
}
