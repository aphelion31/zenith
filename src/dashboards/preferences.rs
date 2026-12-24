//! Preferences of one member, and of the org as the fallback.

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, store};
use crate::{AppState, error::Error, session::Session};

/// The `account_id` under which the org's own preferences are stored.
const ORG: i64 = 0;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/user/preferences", get(mine).put(put_mine).patch(patch_mine))
        .route("/api/org/preferences", get(org).put(put_org).patch(patch_org))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Preferences {
    #[serde(rename = "homeDashboardUID", skip_serializing_if = "Option::is_none")]
    home_dashboard_uid: Option<String>,
    #[serde(rename = "homeURL", skip_serializing_if = "Option::is_none")]
    home_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    theme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    week_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    navbar: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_history: Option<Value>,
}

async fn read(pool: &PgPool, org_id: i64, account_id: i64) -> Result<Json<Value>, Error> {
    let data: Option<Value> = sqlx::query_scalar("SELECT data FROM preference WHERE org_id = $1 AND account_id = $2")
        .bind(org_id)
        .bind(account_id)
        .fetch_optional(pool)
        .await?;
    Ok(Json(data.unwrap_or_else(|| json!({}))))
}

/// PUT replaces the stored fields, PATCH (`merge`) only overwrites the ones sent.
async fn write(
    pool: &PgPool,
    org_id: i64,
    account_id: i64,
    new: Preferences,
    merge: bool,
) -> Result<Json<Value>, Error> {
    if !matches!(new.theme.as_deref(), None | Some("" | "light" | "dark" | "system")) {
        return Err(bad("Unknown theme"));
    }
    if let Some(uid) = new.home_dashboard_uid.as_deref().filter(|uid| !uid.is_empty()) {
        store::id_of(pool, org_id, uid).await?;
    }
    sqlx::query(
        "INSERT INTO preference (org_id, account_id, data) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, account_id) DO UPDATE
         SET data = CASE WHEN $4 THEN preference.data || excluded.data ELSE excluded.data END",
    )
    .bind(org_id)
    .bind(account_id)
    .bind(json!(new))
    .bind(merge)
    .execute(pool)
    .await?;
    Ok(Json(json!({ "message": "Preferences saved" })))
}

fn require_org_admin(me: &Session) -> Result<(), Error> {
    if me.org_role == "Admin" {
        return Ok(());
    }
    Err(Error::new(StatusCode::FORBIDDEN, "Only an org Admin can do this"))
}

async fn mine(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, me.org_id, me.account_id).await
}

async fn put_mine(me: Session, State(pool): State<PgPool>, Json(new): Json<Preferences>) -> Result<Json<Value>, Error> {
    write(&pool, me.org_id, me.account_id, new, false).await
}

async fn patch_mine(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    write(&pool, me.org_id, me.account_id, new, true).await
}

async fn org(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, me.org_id, ORG).await
}

async fn put_org(me: Session, State(pool): State<PgPool>, Json(new): Json<Preferences>) -> Result<Json<Value>, Error> {
    require_org_admin(&me)?;
    write(&pool, me.org_id, ORG, new, false).await
}

async fn patch_org(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    require_org_admin(&me)?;
    write(&pool, me.org_id, ORG, new, true).await
}
