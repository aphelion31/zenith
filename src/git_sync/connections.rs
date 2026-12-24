//! Saved connections: a token kept once and used by repositories as `$connection:<name>`.
//! A connection has an address, and its token is only sent to repositories below it.
//! Dependencies: git_sync (limits), data (the key that seals), table git_connection.
//! Main functions: resolve, rotate, list, create, remove. Side effects: none outside the database.

use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, limits, owner};
use crate::{
    data::{Key, Secrets},
    error::Error,
    session::Session,
};

/// How a repository names a connection in place of a token.
pub(super) const REFERENCE: &str = "$connection:";

fn sealed_for(org_id: i64, name: &str) -> String {
    format!("git-connection:{org_id}:{name}")
}

/// The token of `typed`: itself, or the token of the connection it names, for a repository at `url`.
pub(super) async fn resolve(pool: &PgPool, org_id: i64, typed: String, url: &str) -> Result<String, String> {
    let Some(name) = typed.strip_prefix(REFERENCE) else {
        return Ok(typed);
    };
    let found: Option<(String, Vec<u8>)> =
        sqlx::query_as("SELECT url, token FROM git_connection WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await
            .map_err(|_| "The database did not answer")?;
    let (address, sealed) = found.ok_or("There is no connection of that name")?;
    // Compared after parsing, so that `..` cannot leave the address.
    let under = reqwest::Url::parse(url).is_ok_and(|url| url.as_str().starts_with(&format!("{address}/")));
    if !under {
        return Err("The connection is for another address".into());
    }
    let mut secrets = Key::from_env()
        .open(&sealed_for(org_id, name), &sealed)
        .map_err(|_| "The stored token cannot be read")?;
    Ok(secrets.remove("token").unwrap_or_default())
}

/// Names, types and addresses, never tokens.
pub(super) async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT name, kind, url FROM git_connection WHERE org_id = $1 ORDER BY name")
            .bind(me.org_id)
            .fetch_all(&pool)
            .await?;
    let rows = rows
        .into_iter()
        .map(|(name, kind, url)| json!({ "name": name, "type": kind, "url": url }));
    Ok(Json(rows.collect()))
}

#[derive(Deserialize)]
pub(super) struct New {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    url: String,
    token: String,
}

pub(super) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<New>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let types = limits(&pool).await?.connection_types;
    if new.kind != "github" || !types.split(['|', ',']).any(|allowed| allowed.trim() == new.kind) {
        return Err(bad("This server does not allow that type of connection"));
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if new.name.is_empty() || new.name.len() > 100 || !new.name.chars().all(plain) || new.token.is_empty() {
        return Err(bad(
            "Give a name of letters, digits, dots, dashes or underscores, and a token",
        ));
    }
    let url = reqwest::Url::parse(&new.url).map_err(|_| bad("Give the address the token is for"))?;
    let url = url.as_str().trim_end_matches('/');
    let secrets = Secrets::from([("token".to_owned(), new.token)]);
    let sealed = Key::from_env().seal(&sealed_for(me.org_id, &new.name), &secrets)?;
    let done = sqlx::query(
        "INSERT INTO git_connection (org_id, name, kind, url, token) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.kind)
    .bind(url)
    .bind(sealed)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(axum::http::StatusCode::CONFLICT, "That name is taken"));
    }
    Ok(Json(json!({ "name": new.name })))
}

pub(super) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let tokens: Vec<Vec<u8>> = sqlx::query_scalar("SELECT token FROM git_sync WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    let reference = format!("{REFERENCE}{name}");
    let key = Key::from_env();
    for token in tokens {
        if key.open(&owner(me.org_id), &token)?.get("token") == Some(&reference) {
            return Err(Error::new(axum::http::StatusCode::CONFLICT, "The connection is in use"));
        }
    }
    let done = sqlx::query("DELETE FROM git_connection WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(axum::http::StatusCode::NOT_FOUND, "Connection not found"));
    }
    Ok(Json(json!({ "message": "Connection deleted" })))
}

/// Seals the tokens of connections and repositories again, for `zenith rotate-key`.
pub(crate) async fn rotate(tx: &mut PgConnection, current: &Key, next: &Key) -> Result<usize, Error> {
    let connections: Vec<(i64, String, Vec<u8>)> =
        sqlx::query_as("SELECT org_id, name, token FROM git_connection FOR UPDATE")
            .fetch_all(&mut *tx)
            .await?;
    for (org_id, name, sealed) in &connections {
        let owner = sealed_for(*org_id, name);
        let sealed = next.seal(&owner, &current.open(&owner, sealed)?)?;
        sqlx::query("UPDATE git_connection SET token = $3 WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    let repositories: Vec<(i64, i64, Vec<u8>)> = sqlx::query_as("SELECT id, org_id, token FROM git_sync FOR UPDATE")
        .fetch_all(&mut *tx)
        .await?;
    for (id, org_id, sealed) in &repositories {
        let owner = owner(*org_id);
        let sealed = next.seal(&owner, &current.open(&owner, sealed)?)?;
        sqlx::query("UPDATE git_sync SET token = $2 WHERE id = $1")
            .bind(id)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    Ok(connections.len() + repositories.len())
}
