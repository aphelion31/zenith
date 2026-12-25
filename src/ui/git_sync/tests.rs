//! The repository page, reading an archive served on the loopback address.

use std::sync::{Arc, Mutex};

use serde_json::json;
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

/// A `.tar.gz` as a repository host makes it: one top folder, then the files.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, text) in files {
        let mut header = [0u8; 512];
        let name = format!("repo-main/{name}");
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..136].copy_from_slice(format!("{:011o}\0", text.len()).as_bytes());
        header[156] = b'0';
        tar.extend_from_slice(&header);
        tar.extend_from_slice(text.as_bytes());
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &tar).unwrap();
    gz.finish().unwrap()
}

#[sqlx::test]
async fn a_repository_is_read_and_read_again_without_new_versions(pool: PgPool) {
    let body = archive(&[
        ("boards/a.json", r#"{"uid":"from-git","title":"From Git"}"#),
        ("boards/b.json", r#"{"title":"No uid"}"#),
        ("other/c.json", r#"{"uid":"elsewhere","title":"Elsewhere"}"#),
    ]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let host = axum::Router::new().fallback(move || std::future::ready(body.clone()));
    tokio::spawn(async move { axum::serve(listener, host).await });

    let page = "/admin/git-sync";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let form = format!("url={url}&path=boards&folder=Synced&minutes=5&token=s3cret");
    assert_eq!(send(&pool, "user", page, Some(&form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", page, Some(&form)).await.0, 303);
    let refused = "url=http%3A%2F%2Fexample.com%2Fa.tar.gz&minutes=5";
    assert_eq!(send(&pool, "superadmin", page, Some(refused)).await.0, 400);

    for _ in 0..2 {
        assert_eq!(send(&pool, "superadmin", page, Some("action=sync&id=1")).await.0, 303);
    }
    let (_, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(
        html.contains("Saved 0, unchanged 1, removed 0") && html.contains("has no uid"),
        "{html}"
    );
    assert!(!html.contains("s3cret"));
    let found = call(&pool, "GET", "/api/dashboards/uid/from-git", ADMIN, None).await.1;
    assert_eq!(found["meta"]["folderTitle"], "Synced");
    assert_eq!(found["meta"]["version"], 1);
    let gone = call(&pool, "GET", "/api/dashboards/uid/elsewhere", ADMIN, None).await;
    assert_eq!(gone.0, 404);
    let listed = call(&pool, "GET", "/api/git-sync", ADMIN, None).await.1;
    assert!(
        listed[0]["url"] == url && !listed.to_string().contains("s3cret"),
        "{listed}"
    );
    assert!(listed[0].get("token").is_none(), "{listed}");
    let change = json!({ "path": "boards", "folder": "Synced", "interval_minutes": 10 });
    assert_eq!(call(&pool, "PUT", "/api/git-sync/1", ADMIN, Some(change)).await.0, 200);

    assert_eq!(send(&pool, "superadmin", page, Some("action=remove&id=1")).await.0, 303);
}

/// Serves what `body` holds, so that a test can change the repository.
async fn host(body: Arc<Mutex<Vec<u8>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let host = axum::Router::new().fallback(move || std::future::ready(body.lock().unwrap().clone()));
    tokio::spawn(async move { axum::serve(listener, host).await });
    url
}

#[sqlx::test]
async fn a_removed_file_removes_only_the_dashboard_it_made(pool: PgPool) {
    let old = json!({ "dashboard": { "uid": "old", "title": "Made here" } });
    assert_eq!(call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(old)).await.0, 200);
    let body = Arc::new(Mutex::new(archive(&[
        ("a.json", r#"{"uid":"new","title":"New"}"#),
        ("b.json", r#"{"uid":"old","title":"Taken over"}"#),
    ])));
    let url = host(body.clone()).await;
    let page = "/admin/git-sync";
    let form = format!("url={url}&minutes=5");
    assert_eq!(send(&pool, "superadmin", page, Some(&form)).await.0, 303);
    let sync = Some("action=sync&id=1");
    assert_eq!(send(&pool, "superadmin", page, sync).await.0, 303);

    // A broken file could be any of them, so nothing goes.
    *body.lock().unwrap() = archive(&[("a.json", "{")]);
    assert_eq!(send(&pool, "superadmin", page, sync).await.0, 303);
    let new = "/api/dashboards/uid/new";
    assert_eq!(call(&pool, "GET", new, ADMIN, None).await.0, 200);

    *body.lock().unwrap() = archive(&[]);
    assert_eq!(send(&pool, "superadmin", page, sync).await.0, 303);
    assert_eq!(call(&pool, "GET", new, ADMIN, None).await.0, 404);
    assert_eq!(call(&pool, "GET", "/api/dashboards/uid/old", ADMIN, None).await.0, 200);
}

#[sqlx::test]
async fn a_redirect_is_not_followed(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let host =
        axum::Router::new().fallback(|| async { axum::response::Redirect::temporary("http://10.0.0.1/main.tar.gz") });
    tokio::spawn(async move { axum::serve(listener, host).await });
    let page = "/admin/git-sync";
    let form = format!("url={url}&minutes=5");
    assert_eq!(send(&pool, "superadmin", page, Some(&form)).await.0, 303);
    assert_eq!(send(&pool, "superadmin", page, Some("action=sync&id=1")).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(html.contains("answered 307"), "{html}");
}

#[sqlx::test]
async fn the_server_settings_limit_what_may_be_added(pool: PgPool) {
    for (key, value) in [
        ("provisioning.allowed_git_urls", "https://git.example/team"),
        ("provisioning.max_repositories", "1"),
        ("provisioning.min_sync_interval", "2m"),
    ] {
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
            .bind(key)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
    }
    let add = async |url: &str, minutes: u32| {
        let form = format!("url={url}&minutes={minutes}");
        send(&pool, "superadmin", "/admin/git-sync", Some(&form)).await.0
    };
    assert_eq!(add("https://git.example/team-b/a.tar.gz", 5).await, 400);
    assert_eq!(add("https://git.example/team/../b/a.tar.gz", 5).await, 400);
    assert_eq!(add("https://git.example/team/a.tar.gz", 1).await, 400);
    assert_eq!(add("https://git.example/team/a.tar.gz", 5).await, 303);
    assert_eq!(add("https://git.example/team/b.tar.gz", 5).await, 400);
}
