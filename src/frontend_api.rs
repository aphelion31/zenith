//! Small addresses the dashboard frontend asks for that have no other home. People sign in
//! through Orbit, so there are no sessions of Zenith's own to list or renew.
//! Dependencies: session. Main: router. Side effects: Reads dashboards.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, error::Error, session::Session};

/// Ids one request may ask about.
const MAX_IDS: usize = 500;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/login/ping", get(ping))
        .route("/api/user/auth-tokens", get(sessions))
        .route("/api/user/auth-tokens/rotate", post(renew))
        .route("/api/frontend-metrics", post(measured))
        .route("/api/dashboards/ids/{ids}", get(uids))
}

async fn ping(_: Session) -> Json<Value> {
    Json(json!({ "message": "Logged in" }))
}

async fn sessions(_: Session) -> Json<Value> {
    Json(json!([]))
}

async fn renew(_: Session) -> Json<Value> {
    Json(json!({}))
}

/// The browser's own timings are not kept.
async fn measured(_: Session) -> Json<Value> {
    Json(json!({}))
}

/// The uids of the dashboards with these ids that the caller may see, for the recently viewed list.
async fn uids(me: Session, State(pool): State<PgPool>, Path(ids): Path<String>) -> Result<Json<Vec<String>>, Error> {
    let ids: Vec<i64> = ids.split(',').take(MAX_IDS).filter_map(|id| id.parse().ok()).collect();
    let found = sqlx::query_scalar(
        "SELECT uid FROM dashboard WHERE org_id = $1 AND id = ANY($2)
         AND access_level(id, folder_id, $3, $4) > 0 ORDER BY array_position($2, id)",
    )
    .bind(me.org_id)
    .bind(&ids)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(&pool)
    .await?;
    Ok(Json(found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::testing::*, tests::call};

    #[sqlx::test]
    async fn the_frontend_finds_its_small_addresses(pool: PgPool) {
        viewer(&pool).await;
        let body = json!({ "dashboard": { "uid": "d1", "title": "One" } });
        let id = root(&pool, "POST", "/api/dashboards/db", body).await["id"]
            .as_i64()
            .unwrap();
        let (status, found) = call(&pool, "GET", &format!("/api/dashboards/ids/{id},999,x"), USER, None).await;
        assert_eq!((status, found), (200, json!(["d1"])));
        for (method, path) in [
            ("GET", "/api/login/ping"),
            ("GET", "/api/user/auth-tokens"),
            ("POST", "/api/user/auth-tokens/rotate"),
            ("POST", "/api/frontend-metrics"),
        ] {
            assert_eq!(status_of(&pool, method, path).await, 200, "{path}");
        }
    }

    async fn status_of(pool: &PgPool, method: &str, path: &str) -> u16 {
        status(pool, method, path, USER, Value::Null).await
    }
}
