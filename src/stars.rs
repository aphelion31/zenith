//! Stars on folders, data sources and dashboards, for the person who set them.
//! Dependencies: dashboards (stars of dashboards, folder access), data (source access).
//! Main functions: router, starred. Side effects: changes the item_star and star tables.

use std::collections::HashSet;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState,
    dashboards::{folders, search},
    data::{self, Key},
    error::Error,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/stars", get(list))
        .route("/api/stars/{kind}/{uid}", put(star).delete(unstar))
}

/// The uids of the folders or data sources this person starred.
pub async fn starred(pool: &PgPool, me: &Session, kind: &str) -> Result<HashSet<String>, sqlx::Error> {
    let found: Vec<String> =
        sqlx::query_scalar("SELECT uid FROM item_star WHERE org_id = $1 AND account_id = $2 AND kind = $3")
            .bind(me.org_id)
            .bind(me.account_id)
            .bind(kind)
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().collect())
}

/// Every star by kind.
async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let found: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_object_agg(kind, uids), '{}') FROM (
             SELECT kind, jsonb_agg(uid ORDER BY uid) AS uids FROM (
                 SELECT kind, uid FROM item_star WHERE org_id = $1 AND account_id = $2
                 UNION ALL SELECT 'dashboard', d.uid FROM star s JOIN dashboard d ON d.id = s.dashboard_id
                     WHERE d.org_id = $1 AND s.account_id = $2) all_stars
             GROUP BY kind) by_kind",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

/// Refuses what this person cannot see, as if it did not exist.
async fn visible(pool: &PgPool, me: &Session, kind: &str, uid: &str) -> Result<(), Error> {
    let missing = || Error::new(StatusCode::NOT_FOUND, "Nothing here to star");
    match kind {
        "folder" => folders::one(me.clone(), State(pool.clone()), Path(uid.to_owned()))
            .await
            .map(drop),
        "datasource" => {
            let key = Extension(Key::from_env());
            let Json(found) = data::list(me.clone(), State(pool.clone()), key).await?;
            let mut found = found.as_array().into_iter().flatten();
            found.any(|s| s["uid"] == uid).then_some(()).ok_or_else(missing)
        }
        _ => Err(missing()),
    }
}

async fn star(
    me: Session,
    State(pool): State<PgPool>,
    Path((kind, uid)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    if kind == "dashboard" {
        return search::star(me, State(pool), Path(uid)).await;
    }
    visible(&pool, &me, &kind, &uid).await?;
    sqlx::query("INSERT INTO item_star (org_id, account_id, kind, uid) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(kind)
        .bind(uid)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Starred" })))
}

/// A star outlives access to the thing, so taking it off asks for none.
async fn unstar(
    me: Session,
    State(pool): State<PgPool>,
    Path((kind, uid)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    if kind == "dashboard" {
        return search::unstar(me, State(pool), Path(uid)).await;
    }
    sqlx::query("DELETE FROM item_star WHERE org_id = $1 AND account_id = $2 AND kind = $3 AND uid = $4")
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(kind)
        .bind(uid)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Star removed" })))
}
