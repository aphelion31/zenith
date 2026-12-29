//! Uploads through the full router.

use axum::{
    body::Body,
    http::{HeaderMap, Request, header},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::*;
use crate::sso;

async fn send(pool: &PgPool, role: &str, path: &str, file: Option<(&str, &[u8])>) -> (u16, HeaderMap, Vec<u8>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let mut request = Request::builder()
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    let mut body = Vec::new();
    if let Some((name, bytes)) = file {
        request = request
            .method("POST")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=XyZ");
        let head = format!("--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n");
        body = [head.as_bytes(), bytes, b"\r\n--XyZ--\r\n"].concat();
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let response = crate::app(state)
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
    (status, headers, body.to_vec())
}

const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"x()\"><script>x()</script>\
<a href=\"javascript:x()\"/><rect width=\"4\" fill=\"url(https://evil.example/a)\"/><use href=\"#r\"/></svg>";

#[test]
fn the_bytes_say_what_a_file_is_and_svg_loses_what_acts() {
    let (kind, kept) = checked(SVG, false).unwrap();
    assert_eq!(kind, "image/svg+xml");
    assert_eq!(
        String::from_utf8(kept).unwrap(),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"4\"></rect><use href=\"#r\"></use></svg>"
    );
    assert_eq!(checked(SVG, true).unwrap().1, SVG);
    assert!(checked(b"<html><script>x()</script></html>", true).is_none());
    assert!(cleaned("<!DOCTYPE svg [<!ENTITY a \"b\">]><svg/>").is_none());
    assert!(checked(b"\x00\x01binary", false).is_none());
    assert_eq!(checked(b"{\"a\":1}", false).unwrap().0, "application/json");
    let named = b"--b\r\nContent-Disposition: form-data; filename=\"../../etc/pass\"\r\n\r\nhi\r\n--b--\r\n";
    assert_eq!(
        part("multipart/form-data; boundary=b", named),
        Some(("pass".into(), &b"hi"[..]))
    );
}

#[sqlx::test]
async fn admins_upload_and_the_org_reads_what_cannot_run(pool: PgPool) {
    let png: &[u8] = b"\x89PNG\r\n\x1a\nrest";
    assert_eq!(send(&pool, "user", "/files", Some(("a.png", png))).await.0, 403);
    assert_eq!(
        send(&pool, "superadmin", "/files", Some(("a.png", b"\x00no"))).await.0,
        400
    );
    let big = vec![b'a'; MAX_FILE + 1];
    assert_eq!(send(&pool, "superadmin", "/files", Some(("a.txt", &big))).await.0, 400);
    assert_eq!(send(&pool, "superadmin", "/files", Some(("<b>.png", png))).await.0, 303);
    assert_eq!(
        send(&pool, "superadmin", "/files", Some(("again.png", png))).await.0,
        303
    );

    let uid: String = sqlx::query_scalar("SELECT uid FROM file")
        .fetch_one(&pool)
        .await
        .unwrap();
    let meta: i64 = sqlx::query_scalar("SELECT count(*) FROM file_meta")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(meta, 2);
    let (status, headers, body) = send(&pool, "user", &format!("/files/{uid}"), None).await;
    assert_eq!((status, body.as_slice()), (200, png));
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["content-security-policy"],
        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
    );
    let (_, _, html) = send(&pool, "user", "/files", None).await;
    let html = String::from_utf8(html).unwrap();
    assert!(
        html.contains(&uid) && !html.contains("<b>.png") && !html.contains("Upload"),
        "{html}"
    );
    let form = "<input name=\"p\"><!--picker:p--><b>";
    let filled = pickers(&pool, 1, "/z", form, false).await;
    for part in [
        format!("name=\"p.pick\" value=\"/files/{uid}\""),
        format!("src=\"/z/files/{uid}\""),
        "</details><b>".to_owned(),
    ] {
        assert!(filled.contains(&part), "missing {part} in {filled}");
    }
    assert!(!filled.contains("<b>.png") && pickers(&pool, 2, "/z", form, true).await == form);
    let mut sent = HashMap::from([
        ("p".to_owned(), "typed".to_owned()),
        ("p.pick".to_owned(), "/files/x".to_owned()),
        ("q".to_owned(), "kept".to_owned()),
        ("q.pick".to_owned(), String::new()),
    ]);
    picked(&mut sent);
    assert_eq!((sent["p"].as_str(), sent["q"].as_str()), ("/files/x", "kept"));

    // A page without a session, or a drawn picture, holds the bytes.
    let drawn = format!("<image href=\"/tools/files/{uid}\"/><p>/files/{uid}</p>");
    let filled = inline(&pool, 1, drawn.clone(), false).await;
    assert!(filled.starts_with("<image href=\"data:image/png;base64,"), "{filled}");
    assert!(filled.ends_with(&format!("<p>/files/{uid}</p>")), "{filled}");
    assert_eq!(inline(&pool, 2, drawn.clone(), false).await, drawn);
    let elsewhere = format!("<image href=\"https://a.example/files/{uid}\"/>");
    assert_eq!(inline(&pool, 1, elsewhere.clone(), false).await, elsewhere);

    // The limit of the server counts every file.
    let limit = sqlx::query("INSERT INTO quota (kind, subject_id, target, max) VALUES ('global', 0, 'file', 1)");
    limit.execute(&pool).await.unwrap();
    assert_eq!(
        send(&pool, "superadmin", "/files", Some(("b.txt", b"two"))).await.0,
        403
    );

    let path = format!("/files/{uid}/delete");
    assert_eq!(send(&pool, "user", &path, Some(("x", b"x"))).await.0, 403);
    assert_eq!(send(&pool, "superadmin", &path, Some(("x", b"x"))).await.0, 303);
    assert_eq!(send(&pool, "superadmin", &format!("/files/{uid}"), None).await.0, 404);
}

/// The routes the dashboard frontend uploads and reads through.
#[sqlx::test]
async fn the_storage_api_stores_checked_files_up_to_the_quota(pool: PgPool) {
    let upload = "/api/storage/upload";
    assert_eq!(send(&pool, "user", upload, Some(("a.svg", SVG))).await.0, 403);
    let (status, _, body) = send(&pool, "superadmin", upload, Some(("a.svg", SVG))).await;
    assert_eq!(status, 200);
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let read = format!("/api/storage/read/{}", body["path"].as_str().unwrap());
    let (status, _, kept) = send(&pool, "user", &read, None).await;
    assert_eq!(status, 200);
    assert!(!String::from_utf8(kept).unwrap().contains("script"));
    let meta: i64 = sqlx::query_scalar("SELECT count(*) FROM file_meta")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(meta > 0);

    // The setting keeps what was sent.
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('storage.allow_unsanitized_svg_upload', 'true')")
        .execute(&pool)
        .await
        .unwrap();
    let other = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>y()</script></svg>";
    let (status, _, body) = send(&pool, "superadmin", upload, Some(("b.svg", other))).await;
    assert_eq!(status, 200);
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let read = format!("/api/storage/read/{}", body["path"].as_str().unwrap());
    assert_eq!(send(&pool, "user", &read, None).await.2, other);

    sqlx::query("INSERT INTO quota (kind, subject_id, target, max) VALUES ('global', 0, 'file', 2)")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        send(&pool, "superadmin", upload, Some(("c.txt", b"three"))).await.0,
        403
    );
}
