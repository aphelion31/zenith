//! Limits on what an org may hold and how many orgs a user may join.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, types::Json as Db};

use super::{bad, not_found, require, rows};
use crate::{AppState, error::Error, session::Session};

const ORG_TARGETS: [&str; 7] = [
    "org_user",
    "service_account",
    "api_key",
    "team",
    "dashboard",
    "data_source",
    "alert_rule",
];
const USER_TARGETS: [&str; 1] = ["org_user"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/org/quotas", get(current))
        .route("/api/user/quotas", get(mine))
        .route("/api/orgs/{org_id}/quotas", get(of_org))
        .route("/api/orgs/{org_id}/quotas/{target}", put(set_org))
        .route("/api/admin/users/{id}/quotas", get(of_user))
        .route("/api/admin/users/{id}/quotas/{target}", put(set_user))
}

/// Refuses when one more `target` would pass the limit. Call with the org locked.
pub async fn check(tx: &mut PgConnection, kind: &str, subject: i64, target: &str) -> Result<(), Error> {
    let full: Option<bool> = sqlx::query_scalar(
        "SELECT max >= 0 AND quota_used(kind, $2, target) >= max FROM quota
         WHERE kind = $1 AND subject_id IN ($2, 0) AND target = $3 ORDER BY subject_id DESC LIMIT 1",
    )
    .bind(kind)
    .bind(subject)
    .bind(target)
    .fetch_optional(tx)
    .await?;
    if full == Some(true) {
        return Err(Error::new(StatusCode::FORBIDDEN, "Quota reached"));
    }
    Ok(())
}

async fn list(pool: &PgPool, kind: &str, subject: i64, targets: &[&str]) -> Result<Json<Value>, Error> {
    let Db(found) = sqlx::query_scalar(rows!(
        r#"SELECT t AS target, coalesce(q.max, d.max, -1) AS "limit", quota_used($1, $2, t) AS used,
           CASE WHEN $1 = 'org' THEN $2 END AS org_id, CASE WHEN $1 = 'user' THEN $2 END AS user_id
           FROM unnest($3::text[]) t
           LEFT JOIN quota q ON q.kind = $1 AND q.subject_id = $2 AND q.target = t
           LEFT JOIN quota d ON d.kind = $1 AND d.subject_id = 0 AND d.target = t"#
    ))
    .bind(kind)
    .bind(subject)
    .bind(targets)
    .fetch_one(pool)
    .await?;
    Ok(Json(found))
}

async fn current(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    require(&me, &pool, "org.quotas:read").await?;
    list(&pool, "org", me.org_id, &ORG_TARGETS).await
}

pub(crate) async fn mine(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    list(&pool, "user", me.account_id, &USER_TARGETS).await
}

pub(crate) async fn of_org(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    list(&pool, "org", org_id, &ORG_TARGETS).await
}

pub(crate) async fn of_user(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    list(&pool, "user", id, &USER_TARGETS).await
}

#[derive(Deserialize)]
pub(crate) struct Limit {
    limit: i64,
}

async fn set(pool: &PgPool, kind: &str, subject: i64, target: &str, limit: i64) -> Result<Json<Value>, Error> {
    let targets: &[&str] = if kind == "org" { &ORG_TARGETS } else { &USER_TARGETS };
    let exists: bool = sqlx::query_scalar(
        "SELECT CASE WHEN $1 = 'org' THEN EXISTS (SELECT 1 FROM org WHERE id = $2)
         ELSE EXISTS (SELECT 1 FROM account WHERE id = $2 AND NOT is_service) END",
    )
    .bind(kind)
    .bind(subject)
    .fetch_one(pool)
    .await?;
    if !exists || !targets.contains(&target) {
        return Err(not_found("Quota not found"));
    }
    if limit < -1 {
        return Err(bad("A limit is -1 or more"));
    }
    sqlx::query(
        "INSERT INTO quota (kind, subject_id, target, max) VALUES ($1, $2, $3, $4)
         ON CONFLICT (kind, subject_id, target) DO UPDATE SET max = excluded.max",
    )
    .bind(kind)
    .bind(subject)
    .bind(target)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(Json(json!({ "message": "Quota updated" })))
}

pub(crate) async fn set_org(
    me: Session,
    State(pool): State<PgPool>,
    Path((org_id, target)): Path<(i64, String)>,
    Json(body): Json<Limit>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set(&pool, "org", org_id, &target, body.limit).await
}

pub(crate) async fn set_user(
    me: Session,
    State(pool): State<PgPool>,
    Path((id, target)): Path<(i64, String)>,
    Json(body): Json<Limit>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set(&pool, "user", id, &target, body.limit).await
}
