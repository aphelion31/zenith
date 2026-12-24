//! The shared variable pages through the full router, forms posted without script.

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
async fn a_shared_variable_is_made_changed_and_deleted_without_script(pool: PgPool) {
    let list = "/dashboards/variables";
    let (status, _, html) = send(&pool, "user", list, None).await;
    assert!(status == 200 && html.contains("No shared variables yet"));
    let new = "/dashboards/variables/new";
    assert_eq!(send(&pool, "user", new, None).await.0, 403);
    let form = "name=env&type=custom&query=prod%2Ctest&multi=on";
    assert_eq!(send(&pool, "user", new, Some(form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", new, Some(form)).await.0, 303);
    let (status, _, html) = send(&pool, "superadmin", new, Some("name=a+b&type=custom")).await;
    assert!(status == 400 && html.contains("value=\"a b\""), "{html}");

    let found = call(&pool, "GET", "/api/library-elements?kind=2", ADMIN, None).await.1;
    let element = &found["result"]["elements"][0];
    assert_eq!(element["model"]["query"], "prod,test");
    let path = format!("/dashboards/variables/edit/{}", element["uid"].as_str().unwrap());
    let form = "name=env&type=custom&query=prod&version=1";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains(">prod</textarea>"), "{html}");
    assert_eq!(send(&pool, "superadmin", &path, Some("action=delete")).await.0, 400);
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
}
