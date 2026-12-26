//! Pictures of the dashboards a pull request changes, posted on it as one comment.
//! Dependencies: hosts (GitHub API), ui::render_board, storage.
//! Main functions: asked, post. Side effects: uploads pictures and comments on the pull request.

use std::sync::Arc;

use serde_json::Value;
use sqlx::PgPool;

use super::{Repository, hosts, provisioning::files::classic};
use crate::{
    session::Session,
    storage::Storage,
    ui::{Wanted, render_board},
};

/// Pictures drawn for one pull request.
const MOST: usize = 5;

/// The number and head of a pull request that wants pictures. A fork is never drawn: its queries
/// would run here and their results would be posted for its author to read.
pub(super) fn asked(body: &Value, base: &str) -> Option<(i64, String)> {
    if !matches!(body["action"].as_str(), Some("opened" | "synchronize" | "reopened")) {
        return None;
    }
    let request = &body["pull_request"];
    let home = request["base"]["repo"]["full_name"].as_str()?;
    if request["head"]["repo"]["full_name"].as_str() != Some(home) || request["base"]["ref"] != base {
        return None;
    }
    let head = request["head"]["sha"].as_str()?;
    let plain = !head.is_empty() && head.bytes().all(|b| b.is_ascii_hexdigit());
    Some((request["number"].as_i64()?, plain.then(|| head.to_owned())?))
}

/// Draws the changed dashboards with what a Viewer of the org may query.
pub(super) async fn post(
    pool: &PgPool,
    images: Arc<Storage>,
    sync: &Repository,
    token: &str,
    number: i64,
    head: &str,
) -> Result<(), String> {
    let viewer = Session {
        account_id: 0,
        email: String::new(),
        name: String::new(),
        is_admin: false,
        org_id: sync.org_id,
        org_role: "Viewer".into(),
    };
    let folder = sync.path.trim_matches('/');
    let mut parts = Vec::new();
    for file in hosts::changed(&sync.url, token, number).await? {
        let below = folder.is_empty() || file.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'));
        if !below || !file.ends_with(".json") || file.ends_with("_folder.json") || !hosts::inside(&file) {
            continue;
        }
        if parts.len() == MOST {
            break;
        }
        let text = hosts::content(&sync.url, token, &file, head).await?;
        let Ok(body) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let board = classic(&body);
        let Some(uid) = board["uid"].as_str().map(str::to_owned) else {
            continue;
        };
        let wanted = Wanted {
            width: 1000,
            height: 500,
            scale: 1,
            dark: false,
            stacked: false,
            pairs: Vec::new(),
            history: false,
        };
        // One that cannot be drawn leaves the others theirs.
        let png = match render_board(pool, &viewer, board, &uid, None, &wanted).await {
            Ok(png) => png,
            Err(error) => {
                tracing::warn!(%error, %file, "no preview of a dashboard");
                continue;
            }
        };
        let url = images.upload(png).await.map_err(|error| error.to_string())?;
        let shown = file.replace(['`', '\n', '\r'], "");
        parts.push(format!("`{shown}`\n\n![preview]({url})"));
    }
    if parts.is_empty() {
        return Ok(());
    }
    let text = format!("Zenith preview of {head}\n\n{}", parts.join("\n\n"));
    hosts::comment(&sync.url, token, number, &text).await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::{Json, Router, body::Bytes, extract::Extension, extract::Path, extract::State, http::HeaderMap};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use hmac::{Hmac, Mac as _};
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_pull_request_from_the_repository_itself_is_drawn() {
        let request = |action: &str, from: &str, into: &str| {
            json!({ "action": action, "pull_request": { "number": 7,
                "head": { "sha": "abc123", "repo": { "full_name": from } },
                "base": { "ref": into, "repo": { "full_name": "o/r" } } } })
        };
        assert_eq!(
            asked(&request("opened", "o/r", "main"), "main"),
            Some((7, "abc123".into()))
        );
        assert_eq!(asked(&request("opened", "stranger/r", "main"), "main"), None);
        assert_eq!(asked(&request("closed", "o/r", "main"), "main"), None);
        assert_eq!(asked(&request("opened", "o/r", "other"), "main"), None);
    }

    #[sqlx::test]
    async fn a_pull_request_gets_pictures_of_its_dashboards(pool: PgPool) {
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let kept = said.clone();
        let api = Router::new().fallback(move |request: axum::extract::Request| {
            let kept = kept.clone();
            async move {
                use axum::response::IntoResponse as _;
                let path = request.uri().path().to_owned();
                match path.rsplit_once("/repos/o/r/").map(|(_, rest)| rest) {
                    Some("pulls/7/files") => Json(json!([
                        { "filename": "boards/a.json", "status": "modified" },
                        { "filename": "elsewhere/b.json", "status": "added" },
                        { "filename": "boards/gone.json", "status": "removed" }
                    ]))
                    .into_response(),
                    Some("contents/boards/a.json") => {
                        let board = json!({ "uid": "a", "title": "A", "panels": [{ "id": 1, "type": "text",
                            "gridPos": { "x": 0, "y": 0, "w": 12, "h": 4 }, "options": { "content": "hi" } }] });
                        Json(json!({ "content": STANDARD.encode(board.to_string()) })).into_response()
                    }
                    Some("issues/7/comments") => {
                        let body = axum::body::to_bytes(request.into_body(), 1 << 16).await.unwrap();
                        kept.lock().unwrap().push(String::from_utf8(body.to_vec()).unwrap());
                        Json(json!({})).into_response()
                    }
                    _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/o/r", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await });

        let me = crate::provision::system(&pool, 1).await.unwrap();
        let new = crate::git_sync::New {
            url,
            token: "t".into(),
            path: "boards".into(),
            folder: String::new(),
            interval_minutes: 5,
            kind: "github".into(),
            branch: "main".into(),
        };
        crate::git_sync::add(&pool, &me, new).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            r#"UPDATE git_sync SET spec = '{"github":{"generateDashboardPreviews":true}}' RETURNING id"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let secret = crate::sso::Secret::new(crate::sso::tests::SECRET).unwrap();
        let body = json!({ "action": "opened", "pull_request": { "number": 7,
            "head": { "sha": "abc123", "repo": { "full_name": "o/r" } },
            "base": { "ref": "main", "repo": { "full_name": "o/r" } } } })
        .to_string();
        let mut mac =
            <Hmac<sha2::Sha256>>::new_from_slice(crate::git_sync::webhook_secret(&secret, id).as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let mut headers = HeaderMap::new();
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        headers.insert("x-hub-signature-256", signature.parse().unwrap());
        headers.insert("x-github-event", "pull_request".parse().unwrap());
        let dir = std::env::temp_dir().join(format!("zenith-preview-{}", std::process::id()));
        let images = Arc::new(Storage::Local {
            dir: dir.clone(),
            root: "https://z.test".into(),
            keep: None,
        });
        let status = crate::git_sync::hook(
            State(pool.clone()),
            State(secret),
            None,
            Path(id),
            Some(Extension(images)),
            headers,
            Bytes::from(body),
        )
        .await
        .unwrap();
        assert_eq!(status, axum::http::StatusCode::ACCEPTED);
        for _ in 0..100 {
            if !said.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let comments = said.lock().unwrap().clone();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(comments.len(), 1, "{comments:?}");
        assert!(comments[0].contains("boards/a.json"), "{comments:?}");
        assert!(comments[0].contains("https://z.test/"), "{comments:?}");
        assert!(
            !comments[0].contains("elsewhere") && !comments[0].contains("gone"),
            "{comments:?}"
        );
    }
}
