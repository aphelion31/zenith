//! Declared kinds through the full router.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_declared_kind_keeps_only_objects_that_fit_it(pool: PgPool) {
    let api = json!({ "name": "ops", "title": "Operations" });
    let (status, out) = call(&pool, "POST", "/api/custom/apis", ADMIN, Some(api)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let kind = json!({ "kind": "Runbook", "resource": "runbooks", "schema": {
        "type": "object", "required": ["url"], "properties": { "url": { "type": "string" } } } });
    let (status, out) = call(&pool, "POST", "/api/custom/apis/ops/kinds", ADMIN, Some(kind)).await;
    assert_eq!(status, StatusCode::OK, "{out}");

    let base = "/api/custom/apis/ops/runbooks";
    let bad = json!({ "name": "disk", "spec": {} });
    assert_eq!(
        call(&pool, "POST", base, ADMIN, Some(bad)).await.0,
        StatusCode::BAD_REQUEST
    );
    let good = json!({ "name": "disk", "spec": { "url": "/d" } });
    assert_eq!(
        call(&pool, "POST", base, ADMIN, Some(good.clone())).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&pool, "POST", base, ADMIN, Some(good)).await.0,
        StatusCode::CONFLICT
    );

    let one = format!("{base}/disk");
    let next = json!({ "spec": { "url": "/e" }, "version": 1 });
    assert_eq!(
        call(&pool, "PUT", &one, ADMIN, Some(next.clone())).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&pool, "PUT", &one, ADMIN, Some(next)).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    let (_, found) = call(&pool, "GET", base, ADMIN, None).await;
    assert_eq!(found["items"][0]["spec"]["url"], "/e", "{found}");

    // A kind with objects stays.
    let gone = "/api/custom/apis/ops/kinds/runbooks";
    assert_eq!(call(&pool, "DELETE", gone, ADMIN, None).await.0, StatusCode::CONFLICT);
    assert_eq!(call(&pool, "DELETE", &one, ADMIN, None).await.0, StatusCode::OK);
    assert_eq!(call(&pool, "DELETE", gone, ADMIN, None).await.0, StatusCode::OK);
    assert_eq!(call(&pool, "GET", base, ADMIN, None).await.0, StatusCode::NOT_FOUND);
}
