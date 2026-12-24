//! Snapshots (a frozen copy of a dashboard) and short URLs. Both stay inside the org.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found};
use crate::{AppState, error::Error, session::Session};

const NO_SNAPSHOT: &str = "Snapshot not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/snapshots", post(create))
        .route("/api/snapshots/{key}", get(one).delete(remove))
        .route("/api/snapshots-delete/{key}", get(remove_by_delete_key))
        .route("/api/dashboard/snapshots", get(list))
        .route("/api/snapshot/shared-options", get(options))
        .route("/api/short-urls", post(shorten))
        .route("/goto/{uid}", get(follow))
}

#[derive(Deserialize)]
struct NewSnapshot {
    dashboard: Value,
    #[serde(default)]
    name: String,
    /// Seconds from now, 0 keeps it.
    #[serde(default)]
    expires: u32,
    #[serde(default)]
    external: bool,
}

/// The org a snapshot request acts in: the caller's, who must be an editor, or with
/// `snapshots.public_mode` the first one for a caller nobody knows.
async fn snapshot_org(pool: &PgPool, me: Result<Session, Error>) -> Result<i64, Error> {
    let public = crate::platform::stored(pool, "snapshots.public_mode").await.as_deref() == Some("true");
    match me {
        Ok(me) => {
            me.require_editor()?;
            Ok(me.org_id)
        }
        Err(_) if public => Ok(sqlx::query_scalar("SELECT min(id) FROM org").fetch_one(pool).await?),
        Err(error) => Err(error),
    }
}

async fn create(
    me: Result<Session, Error>,
    State(pool): State<PgPool>,
    Json(new): Json<NewSnapshot>,
) -> Result<Json<Value>, Error> {
    let org_id = snapshot_org(&pool, me).await?;
    if new.external || !new.dashboard.is_object() {
        return Err(bad("Send a dashboard object, external snapshots are not supported"));
    }
    let (id, key, delete_key): (i64, String, String) = sqlx::query_as(
        "INSERT INTO snapshot (org_id, name, data, expires_at)
         VALUES ($1, $2, $3, CASE WHEN $4 > 0 THEN now() + make_interval(secs => $4) END)
         RETURNING id, key, delete_key",
    )
    .bind(org_id)
    .bind(new.name)
    .bind(new.dashboard)
    .bind(f64::from(new.expires))
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({
        "id": id, "key": key, "deleteKey": delete_key,
        "url": format!("/dashboard/snapshot/{key}"),
        "deleteUrl": format!("/api/snapshots-delete/{delete_key}"),
    })))
}

pub(crate) async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path(key): Path<String>,
) -> Result<Json<Value>, Error> {
    let found = sqlx::query_scalar(
        "SELECT jsonb_build_object('dashboard', data, 'meta', jsonb_strip_nulls(jsonb_build_object(
             'isSnapshot', true, 'type', 'snapshot', 'created', created_at, 'expires', expires_at)))
         FROM snapshot WHERE org_id = $1 AND key = $2 AND (expires_at IS NULL OR expires_at > now())
         AND NOT EXISTS (SELECT 1 FROM dashboard d WHERE d.org_id = snapshot.org_id
             AND d.uid = snapshot.data ->> 'uid' AND access_level(d.id, d.folder_id, $3, $4) = 0)",
    )
    .bind(me.org_id)
    .bind(key)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(NO_SNAPSHOT))?;
    Ok(Json(found))
}

#[derive(Deserialize)]
pub(crate) struct Search {
    #[serde(default)]
    query: String,
    limit: Option<u32>,
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(q): Query<Search>,
) -> Result<Json<Value>, Error> {
    let snapshots = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(item), '[]') FROM (
             SELECT jsonb_strip_nulls(jsonb_build_object('key', key, 'name', name, 'external', false,
                 'created', created_at, 'updated', created_at, 'expires', expires_at)) AS item
             FROM snapshot WHERE org_id = $1 AND strpos(lower(name), lower($2)) > 0
                 AND (expires_at IS NULL OR expires_at > now())
                 AND NOT EXISTS (SELECT 1 FROM dashboard d WHERE d.org_id = snapshot.org_id
             AND d.uid = snapshot.data ->> 'uid' AND access_level(d.id, d.folder_id, $4, $5) = 0)
             ORDER BY id DESC LIMIT $3) s",
    )
    .bind(me.org_id)
    .bind(q.query)
    .bind(i64::from(q.limit.unwrap_or(1000).min(1000)))
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Json(snapshots))
}

async fn delete(pool: &PgPool, sql: &'static str, org_id: i64, key: String) -> Result<Json<Value>, Error> {
    if sqlx::query(sql)
        .bind(org_id)
        .bind(key)
        .execute(pool)
        .await?
        .rows_affected()
        == 0
    {
        return Err(not_found(NO_SNAPSHOT));
    }
    Ok(Json(json!({ "message": "Snapshot deleted" })))
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(key): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let sql = "DELETE FROM snapshot WHERE org_id = $1 AND key = $2";
    delete(&pool, sql, me.org_id, key).await
}

async fn remove_by_delete_key(
    me: Result<Session, Error>,
    State(pool): State<PgPool>,
    Path(key): Path<String>,
) -> Result<Json<Value>, Error> {
    let org_id = snapshot_org(&pool, me).await?;
    let sql = "DELETE FROM snapshot WHERE org_id = $1 AND delete_key = $2";
    delete(&pool, sql, org_id, key).await
}

async fn options(_me: Session) -> Json<Value> {
    Json(json!({ "externalEnabled": false, "externalSnapshotName": "", "externalSnapshotURL": "" }))
}

#[derive(Deserialize)]
pub(crate) struct NewShortUrl {
    path: String,
}

/// Only a path inside Zenith, so a short URL can never send someone to another site.
fn is_local(path: &str) -> bool {
    let route = path.split(['?', '#']).next().unwrap_or_default();
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !route.contains(':')
        && !route.split('/').any(|part| part == "..")
        && !path.chars().any(|c| c == '\\' || c.is_control())
}

pub(crate) async fn shorten(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewShortUrl>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    if !is_local(&new.path) {
        return Err(bad("path must be a relative path inside Zenith"));
    }
    let uid: String = sqlx::query_scalar("INSERT INTO short_url (org_id, path) VALUES ($1, $2) RETURNING uid")
        .bind(me.org_id)
        .bind(new.path)
        .fetch_one(&pool)
        .await?;
    Ok(Json(json!({ "uid": uid, "url": format!("/goto/{uid}") })))
}

/// Removes links nobody ever followed, once older than `short_links.expire_time` days.
pub async fn expire(pool: &PgPool) -> Result<(), sqlx::Error> {
    let days = crate::platform::stored(pool, "short_links.expire_time").await;
    if let Some(days) = days.and_then(|n| n.parse::<i32>().ok()).filter(|days| *days > 0) {
        sqlx::query("DELETE FROM short_url WHERE seen_at IS NULL AND created_at < now() - make_interval(days => $1)")
            .bind(days)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// The redirect is relative so it keeps the prefix Orbit serves Zenith under.
async fn follow(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<impl IntoResponse, Error> {
    let path: String =
        sqlx::query_scalar("UPDATE short_url SET seen_at = now() WHERE org_id = $1 AND uid = $2 RETURNING path")
            .bind(me.org_id)
            .bind(uid)
            .fetch_optional(&pool)
            .await?
            .ok_or(not_found("Short URL not found"))?;
    Ok((StatusCode::FOUND, [(header::LOCATION, format!("../{path}"))]))
}
