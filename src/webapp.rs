//! Purpose: The built files of the frontend, read from the folder `ZENITH_FRONTEND` under `/public/`.
//! Caller: main::app.
//! Dependencies: None.
//! Main functions: router. Side effects: Reads files of that folder.

use std::path::{Component, Path, PathBuf};

use axum::{
    Router,
    extract::Path as Asked,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};

use crate::AppState;

/// Nothing is served when no folder is named, as when only the classic pages are wanted.
pub fn router() -> Router<AppState> {
    served(std::env::var_os("ZENITH_FRONTEND").map(PathBuf::from))
}

fn served<S: Clone + Send + Sync + 'static>(folder: Option<PathBuf>) -> Router<S> {
    let Some(folder) = folder else {
        return Router::new();
    };
    Router::new().route(
        "/public/{*file}",
        get(move |Asked(file): Asked<String>, asked: HeaderMap| file_in(folder.clone(), file, asked)),
    )
}

pub(crate) fn kind(file: &Path) -> &'static str {
    match file.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "html" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "md" | "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The file as the build compressed it, when the browser takes that and the build made one.
async fn packed(path: &Path, asked: &HeaderMap) -> Option<(Vec<u8>, &'static str)> {
    let taken = asked
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let taken: Vec<&str> = taken
        .split(',')
        .map(|v| v.split(';').next().unwrap_or_default().trim())
        .collect();
    for (coding, suffix) in [("br", ".br"), ("gzip", ".gz")] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        if taken.contains(&coding)
            && let Ok(bytes) = tokio::fs::read(name).await
        {
            return Some((bytes, coding));
        }
    }
    None
}

async fn file_in(folder: PathBuf, file: String, asked: HeaderMap) -> Response {
    // Only names below the folder: no `..`, no root.
    let below = Path::new(&file).components().all(|c| matches!(c, Component::Normal(_)));
    let path = folder.join(&file);
    if !below {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (bytes, coding) = match packed(&path, &asked).await {
        Some((bytes, coding)) => (bytes, Some(coding)),
        None => match tokio::fs::read(&path).await {
            Ok(bytes) => (bytes, None),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    // Built bundles carry their content in their name, the rest may change with the next image.
    let kept = match file.starts_with("build/") && !file.ends_with(".json") {
        true => "public, max-age=31536000, immutable",
        false => "no-cache",
    };
    let headers = [
        (header::CONTENT_TYPE, kind(&path)),
        (header::CACHE_CONTROL, kept),
        (header::VARY, "accept-encoding"),
    ];
    let mut response = (headers, bytes).into_response();
    if let Some(coding) = coding {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
    }
    response
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    use super::*;

    #[tokio::test]
    async fn built_files_are_served_and_nothing_outside_their_folder() {
        let root = std::env::temp_dir().join(format!("zenith-webapp-{}", std::process::id()));
        std::fs::create_dir_all(root.join("web/build")).unwrap();
        std::fs::write(root.join("web/build/app.1.js"), "1").unwrap();
        std::fs::write(root.join("web/build/app.1.js.br"), "packed").unwrap();
        std::fs::write(root.join("secret"), "s").unwrap();
        let asked = async |path: &str| {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let found = served::<()>(Some(root.join("web"))).oneshot(request).await.unwrap();
            let header = |name| found.headers().get(name).map(|v| v.to_str().unwrap().to_owned());
            (
                found.status().as_u16(),
                header(header::CONTENT_TYPE),
                header(header::CACHE_CONTROL),
            )
        };
        let (status, kind, kept) = asked("/public/build/app.1.js").await;
        assert_eq!(status, 200);
        assert_eq!(kind.as_deref(), Some("text/javascript; charset=utf-8"));
        assert!(kept.unwrap().contains("immutable"));
        for (accepted, coding) in [("gzip, br;q=0.9", Some("br")), ("gzip", None)] {
            let request = Request::get("/public/build/app.1.js").header(header::ACCEPT_ENCODING, accepted);
            let request = request.body(Body::empty()).unwrap();
            let found = served::<()>(Some(root.join("web"))).oneshot(request).await.unwrap();
            let sent = found
                .headers()
                .get(header::CONTENT_ENCODING)
                .map(|v| v.to_str().unwrap());
            assert_eq!(sent, coding, "{accepted}");
        }
        for outside in ["/public/..%2Fsecret", "/public/%2Fetc%2Fhosts", "/public/none"] {
            assert_eq!(asked(outside).await.0, 404, "{outside}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
