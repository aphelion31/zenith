//! Helpers shared by the access tests. `user` is a Viewer of the first org, `superadmin` is the root.

use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

pub const ROOT: Option<&str> = Some("superadmin");
pub const USER: Option<&str> = Some("user");

pub async fn send(pool: &PgPool, method: &str, path: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let res = crate::app(state)
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

pub async fn bearer(pool: &PgPool, method: &str, path: &str, token: &str) -> (u16, Value) {
    send(pool, method, path, &[("authorization", &format!("Bearer {token}"))]).await
}

/// Calls as the superadmin and expects success.
pub async fn root(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let body = (!body.is_null()).then_some(body);
    let (status, reply) = call(pool, method, path, ROOT, body).await;
    assert_eq!(status, 200, "{method} {path}: {reply}");
    reply
}

/// Signs `user@example.com` in once and returns the account id.
pub async fn viewer(pool: &PgPool) -> i64 {
    call(pool, "GET", "/api/user", USER, None).await.1["id"]
        .as_i64()
        .unwrap()
}

/// Creates a second org, moves the superadmin into it and returns its id. `user` stays in org 1.
pub async fn other_org(pool: &PgPool) -> i64 {
    let id = root(pool, "POST", "/api/orgs", json!({ "name": "Other" })).await["orgId"]
        .as_i64()
        .unwrap();
    root(pool, "POST", &format!("/api/user/using/{id}"), Value::Null).await;
    id
}

pub async fn status(pool: &PgPool, method: &str, path: &str, who: Option<&str>, body: Value) -> u16 {
    let body = (!body.is_null()).then_some(body);
    call(pool, method, path, who, body).await.0
}
