//! Preferences of one member, and of the org as the fallback.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found, permissions};
use crate::{AppState, error::Error, session::Session};

/// The `account_id` under which the org's own preferences are stored.
const ORG: i64 = 0;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/user/preferences", get(mine).put(put_mine).patch(patch_mine))
        .route("/api/org/preferences", get(shown_org).put(put_org).patch(patch_org))
        .route("/api/teams/{id}/preferences", get(team).put(put_team).patch(patch_team))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preferences {
    #[serde(rename = "homeDashboardUID", skip_serializing_if = "Option::is_none")]
    home_dashboard_uid: Option<String>,
    #[serde(rename = "homeURL", skip_serializing_if = "Option::is_none")]
    home_url: Option<String>,
    /// The older way to name the home dashboard, stored as its uid.
    #[serde(skip_serializing)]
    home_dashboard_id: Option<i64>,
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
    me: &Session,
    account_id: i64,
    mut new: Preferences,
    merge: bool,
) -> Result<Json<Value>, Error> {
    if let Some(id) = new
        .home_dashboard_id
        .filter(|id| *id > 0 && new.home_dashboard_uid.is_none())
    {
        new.home_dashboard_uid = sqlx::query_scalar("SELECT uid FROM dashboard WHERE org_id = $1 AND id = $2")
            .bind(me.org_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    }
    if !matches!(new.theme.as_deref(), None | Some("" | "light" | "dark" | "system")) {
        return Err(bad("Unknown theme"));
    }
    // Other programs store languages there is no catalogue of, which then show English.
    if new
        .language
        .as_deref()
        .is_some_and(|tag| tag.len() > 16 || !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    {
        return Err(bad("Unknown language"));
    }
    if let Some(uid) = new.home_dashboard_uid.as_deref().filter(|uid| !uid.is_empty()) {
        permissions::dashboard(pool, me, uid, permissions::VIEW).await?;
    }
    sqlx::query(
        "INSERT INTO preference (org_id, account_id, data) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, account_id) DO UPDATE
         SET data = CASE WHEN $4 THEN preference.data || excluded.data ELSE excluded.data END",
    )
    .bind(me.org_id)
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

pub(crate) async fn mine(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, me.org_id, me.account_id).await
}

async fn put_mine(me: Session, State(pool): State<PgPool>, Json(new): Json<Preferences>) -> Result<Json<Value>, Error> {
    write(&pool, &me, me.account_id, new, false).await
}

pub(crate) async fn patch_mine(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    write(&pool, &me, me.account_id, new, true).await
}

pub(crate) async fn org(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, me.org_id, ORG).await
}

/// The page of the org's preferences is its Admins'. Inside, every page takes them as its defaults.
async fn shown_org(me: Session, pool: State<PgPool>) -> Result<Json<Value>, Error> {
    require_org_admin(&me)?;
    org(me, pool).await
}

async fn put_org(me: Session, State(pool): State<PgPool>, Json(new): Json<Preferences>) -> Result<Json<Value>, Error> {
    require_org_admin(&me)?;
    write(&pool, &me, ORG, new, false).await
}

pub(crate) async fn patch_org(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    require_org_admin(&me)?;
    write(&pool, &me, ORG, new, true).await
}

/// The session's standing in a team of this org: none, member (0) or team admin (4).
async fn standing(pool: &PgPool, me: &Session, team: i64) -> Result<Option<i32>, Error> {
    sqlx::query_scalar(
        "SELECT m.permission FROM team t
         LEFT JOIN team_member m ON m.team_id = t.id AND m.account_id = $3
         WHERE t.org_id = $1 AND t.id = $2",
    )
    .bind(me.org_id)
    .bind(team)
    .bind(me.account_id)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found("Team not found"))
}

/// Team preferences share the table, under the negated team id.
pub(crate) async fn team(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    if standing(&pool, &me, id).await?.is_none() {
        require_org_admin(&me)?;
    }
    read(&pool, me.org_id, -id).await
}

async fn put_team(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    write_team(&pool, &me, id, new, false).await
}

pub(crate) async fn patch_team(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(new): Json<Preferences>,
) -> Result<Json<Value>, Error> {
    write_team(&pool, &me, id, new, true).await
}

async fn write_team(pool: &PgPool, me: &Session, id: i64, new: Preferences, merge: bool) -> Result<Json<Value>, Error> {
    let team_admin = standing(pool, me, id).await? == Some(4) && me.require_editor().is_ok();
    if !team_admin {
        require_org_admin(me)?;
    }
    write(pool, me, -id, new, merge).await
}
