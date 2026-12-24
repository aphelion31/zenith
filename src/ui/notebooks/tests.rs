//! Notebooks through the full router, forms posted without script.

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

#[sqlx::test]
async fn a_notebook_holds_text_and_queries_and_only_editors_change_it(pool: PgPool) {
    let source = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.0,
        200
    );
    assert_eq!(send(&pool, "user", "/notebooks", Some("title=No")).await.0, 403);
    let (status, to, _) = send(&pool, "superadmin", "/notebooks", Some("title=Incident")).await;
    assert_eq!(status, 303);
    let path = to.split('?').next().unwrap().to_owned();

    let form = "title=Incident&version=1&kind-0=text&text-0=%23+Notes%0A%3Cscript%3E\
                &kind-1=query&source-1=demo&view-1=table&text-1=4%2C5%2C6&action=done";
    assert_eq!(send(&pool, "user", &path, Some(form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "user", &path, None).await;
    assert!(html.contains("<h1>Notes</h1>") && !html.contains("<script>"), "{html}");
    assert!(html.contains("<table"), "{html}");

    // The first version is gone, so the same form is refused and keeps what was typed.
    let (status, _, html) = send(&pool, "superadmin", &path, Some(form)).await;
    assert!(status == 412 && html.contains("4,5,6"), "{html}");
    let form = "title=Incident&version=2&kind-0=text&text-0=a&action=delete";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 400);
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    assert_eq!(send(&pool, "superadmin", &path, None).await.0, 404);
}
