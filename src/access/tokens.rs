//! Service accounts and the tokens they sign in with.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, types::Json as Db};

use super::{
    Search, avatar, bad, conflict, delete_account, lock_org, name, not_found, org_role, paged, quotas, require, rows,
};
use crate::{AppState, error::Error, session, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/serviceaccounts", post(create))
        .route("/api/serviceaccounts/search", get(search))
        .route("/api/serviceaccounts/{id}", get(one).patch(update).delete(remove))
        .route("/api/serviceaccounts/{id}/tokens", get(tokens).post(create_token))
        .route("/api/serviceaccounts/{id}/tokens/{token_id}", delete(revoke))
}

macro_rules! accounts {
    ($filter:literal) => {
        concat!(
            r#"SELECT a.id, a.id::text AS uid, m.org_id AS "orgId", a.name, a.email AS login, m.role,
               a.is_disabled AS "isDisabled", false AS "isExternal", "#,
            avatar!("a.email"),
            r#",
               (SELECT count(*) FROM service_token t WHERE t.account_id = a.id) AS tokens
               FROM account a JOIN org_member m ON m.account_id = a.id
               WHERE a.is_service AND "#,
            $filter
        )
    };
}

async fn load(pool: &PgPool, org_id: i64, id: i64) -> Result<Value, Error> {
    let found: Option<Db<Value>> = sqlx::query_scalar(concat!(
        "SELECT row_to_json(q) FROM (",
        accounts!("m.org_id = $1 AND a.id = $2"),
        ") q"
    ))
    .bind(org_id)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(found.ok_or(not_found("Service account not found"))?.0)
}

fn rank(role: &str) -> u8 {
    match role {
        "Admin" => 3,
        "Editor" => 2,
        _ => 1,
    }
}

/// The service account, if the session may manage it: an org Admin, or someone given Edit on it
/// whose own role is at least the account's, so that a token never raises anyone.
pub(crate) async fn managed(pool: &PgPool, me: &Session, id: i64) -> Result<Value, Error> {
    let account = load(pool, me.org_id, id).await?;
    if me.org_role == "Admin" {
        return Ok(account);
    }
    let level: i32 = sqlx::query_scalar("SELECT resource_level($1, 'serviceaccounts', $2, $3, $4)")
        .bind(me.org_id)
        .bind(id)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_one(pool)
        .await?;
    if level < 2 || rank(&me.org_role) < rank(account["role"].as_str().unwrap_or("Admin")) {
        me.require_org_admin()?;
    }
    Ok(account)
}

#[derive(Deserialize)]
pub(crate) struct Filter {
    #[serde(rename = "Disabled", alias = "disabled")]
    disabled: Option<bool>,
    /// Only accounts that hold a token which no longer works.
    #[serde(default, rename = "expiredTokens")]
    expired_tokens: bool,
}

pub(crate) async fn search(
    me: Session,
    State(pool): State<PgPool>,
    Query(find): Query<Search>,
    Query(filter): Query<Filter>,
) -> Result<Json<Value>, Error> {
    require(&me, &pool, "serviceaccounts:read").await?;
    let Db(found) = sqlx::query_scalar(paged!(
        "serviceAccounts",
        accounts!(
            "m.org_id = $3 AND strpos(lower(a.name), lower($4)) > 0
             AND ($5::boolean IS NULL OR a.is_disabled = $5)
             AND (NOT $6 OR EXISTS (SELECT 1 FROM service_token t
                 WHERE t.account_id = a.id AND t.org_id = m.org_id AND t.expires_at < now()))"
        )
    ))
    .bind(find.page())
    .bind(find.size())
    .bind(me.org_id)
    .bind(find.text())
    .bind(filter.disabled)
    .bind(filter.expired_tokens)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn one(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    if require(&me, &pool, "serviceaccounts:read").await.is_err() {
        return Ok(Json(managed(&pool, &me, id).await?));
    }
    Ok(Json(load(&pool, me.org_id, id).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Form {
    name: Option<String>,
    role: Option<String>,
    is_disabled: Option<bool>,
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let name = name(form.name.as_deref().unwrap_or_default())?;
    let role = org_role(form.role.as_deref().unwrap_or("Viewer"))?;
    // No "@", so a login can never collide with the email in an Orbit ticket.
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, me.org_id).await?;
    quotas::check(&mut tx, "org", me.org_id, "service_account").await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO account (email, name, is_admin, current_org_id, is_service, is_disabled)
         VALUES ($1, $2, false, $3, true, $4) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(format!("sa-{}-{slug}", me.org_id))
    .bind(name)
    .bind(me.org_id)
    .bind(form.is_disabled.unwrap_or(false))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(conflict("A service account with that name exists"))?;
    sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, $3)")
        .bind(me.org_id)
        .bind(id)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(load(&pool, me.org_id, id).await?))
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    managed(&pool, &me, id).await?;
    let new_name = form.name.as_deref().map(name).transpose()?;
    let role = form.role.as_deref().map(org_role).transpose()?;
    if role.is_some_and(|role| rank(role) > rank(&me.org_role)) {
        me.require_org_admin()?;
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE account SET name = coalesce($2, name), is_disabled = coalesce($3, is_disabled) WHERE id = $1")
        .bind(id)
        .bind(new_name)
        .bind(form.is_disabled)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE org_member SET role = coalesce($3, role) WHERE org_id = $1 AND account_id = $2")
        .bind(me.org_id)
        .bind(id)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let account = load(&pool, me.org_id, id).await?;
    Ok(Json(
        json!({ "message": "Service account updated", "serviceaccount": account }),
    ))
}

pub(crate) async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    managed(&pool, &me, id).await?;
    let mut tx = pool.begin().await?;
    delete_account(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "Service account deleted" })))
}

pub(crate) async fn tokens(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    if require(&me, &pool, "serviceaccounts:read").await.is_err() {
        managed(&pool, &me, id).await?;
    }
    load(&pool, me.org_id, id).await?;
    let Db(found) = sqlx::query_scalar(rows!(
        r#"SELECT id, name, created_at AS created, expires_at AS expiration, last_used_at AS "lastUsedAt",
           coalesce(expires_at <= now(), false) AS "hasExpired", false AS "isRevoked",
           coalesce(greatest(extract(epoch FROM expires_at - now()), 0), 0) AS "secondsUntilExpiration"
           FROM service_token WHERE org_id = $1 AND account_id = $2 ORDER BY id"#
    ))
    .bind(me.org_id)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewToken {
    name: String,
    seconds_to_live: Option<i64>,
}

async fn insert_token(
    tx: &mut PgConnection,
    org_id: i64,
    account_id: i64,
    name: &str,
    ttl: i64,
    key: &str,
) -> Result<i64, Error> {
    sqlx::query_scalar(
        "INSERT INTO service_token (org_id, account_id, name, token_hash, expires_at)
         VALUES ($1, $2, $3, $4, CASE WHEN $5 > 0 THEN now() + make_interval(secs => $5) END)
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(org_id)
    .bind(account_id)
    .bind(name)
    .bind(session::token_hash(key))
    .bind(ttl as f64)
    .fetch_optional(tx)
    .await?
    .ok_or(conflict("A token with that name exists"))
}

/// The key is in this reply only: the database keeps its hash.
pub(crate) async fn create_token(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(new): Json<NewToken>,
) -> Result<Json<Value>, Error> {
    managed(&pool, &me, id).await?;
    let name = name(&new.name)?;
    let ttl = new.seconds_to_live.unwrap_or(0);
    // A hundred years keeps the timestamp in range.
    if !(0..=3_155_760_000).contains(&ttl) {
        return Err(bad("secondsToLive is out of range"));
    }
    let longest: Option<i64> = sqlx::query_scalar(
        "SELECT value::bigint * 86400 FROM server_setting
         WHERE key = 'service_accounts.token_expiration_day_limit'",
    )
    .fetch_optional(&pool)
    .await?;
    if longest.is_some_and(|longest| ttl == 0 || ttl > longest) {
        return Err(bad("secondsToLive is required and must fit the server's limit"));
    }
    let key = session::new_token()?;
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, me.org_id).await?;
    quotas::check(&mut tx, "org", me.org_id, "api_key").await?;
    let token_id = insert_token(&mut tx, me.org_id, id, name, ttl, &key).await?;
    tx.commit().await?;
    Ok(Json(json!({ "id": token_id, "name": name, "key": key })))
}

pub(crate) async fn revoke(
    me: Session,
    State(pool): State<PgPool>,
    Path((id, token_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, Error> {
    managed(&pool, &me, id).await?;
    let gone = sqlx::query("DELETE FROM service_token WHERE org_id = $1 AND account_id = $2 AND id = $3")
        .bind(me.org_id)
        .bind(id)
        .bind(token_id)
        .execute(&pool)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(not_found("Token not found"));
    }
    Ok(Json(json!({ "message": "Token revoked" })))
}
