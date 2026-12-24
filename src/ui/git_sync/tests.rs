//! The repository page, reading an archive served on the loopback address.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

/// GET, or POST of a form when `form` is given. Returns status, `location` and body.
async fn send(pool: &PgPool, role: &str, path: &str, form: Option<&str>) -> (u16, String, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let mut req = Request::builder()
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    if form.is_some() {
        req = req
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let req = req.body(Body::from(form.unwrap_or_default().to_owned())).unwrap();
    let res = crate::app(state).oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (
        status,
        location.unwrap_or_default(),
        String::from_utf8_lossy(&body).into_owned(),
    )
}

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
        html.contains("Saved 0, unchanged 1") && html.contains("has no uid"),
        "{html}"
    );
    assert!(!html.contains("s3cret"));
    let found = call(&pool, "GET", "/api/dashboards/uid/from-git", ADMIN, None).await.1;
    assert_eq!(found["meta"]["folderTitle"], "Synced");
    assert_eq!(found["meta"]["version"], 1);
    let gone = call(&pool, "GET", "/api/dashboards/uid/elsewhere", ADMIN, None).await;
    assert_eq!(gone.0, 404);

    assert_eq!(send(&pool, "superadmin", page, Some("action=remove&id=1")).await.0, 303);
}
