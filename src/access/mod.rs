//! Who may do what: service accounts, org members, users, teams, roles and quotas.

pub(crate) mod basic;
pub(crate) mod leaks;
pub(crate) mod members;
pub(crate) mod quotas;
pub(crate) mod resources;
pub mod rights;
pub(crate) mod roles;
pub(crate) mod teams;
pub(crate) mod tokens;

pub use members::set_role;
pub use resources::{require_sources, source_level};

use axum::{Router, http::StatusCode};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};

use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(members::router())
        .merge(quotas::router())
        .merge(resources::router())
        .merge(roles::router())
        .merge(teams::router())
        .merge(tokens::router())
}

/// Wraps a query so that it returns its rows as one JSON array.
macro_rules! rows {
    ($($sql:expr),+) => {
        concat!("SELECT coalesce(json_agg(q), '[]') FROM (", $($sql),+, ") q")
    };
}

/// Like `rows!`, one page at a time. `$1` is the page and `$2` its size.
macro_rules! paged {
    ($key:literal, $sql:expr) => {
        concat!(
            "WITH q AS (",
            $sql,
            ") SELECT json_build_object('page', $1::bigint, 'perPage', $2::bigint,
             'totalCount', (SELECT count(*) FROM q), '",
            $key,
            "',
             (SELECT coalesce(json_agg(p), '[]') FROM
              (SELECT * FROM q ORDER BY name, id LIMIT $2 OFFSET ($1 - 1) * $2) p))"
        )
    };
}
/// The address of the picture drawn for this email, see `avatar`.
macro_rules! avatar {
    ($email:literal) => {
        concat!("'/avatar/' || md5(", $email, ") AS \"avatarUrl\"")
    };
}
pub(crate) use {avatar, paged, rows};

#[derive(Deserialize)]
pub(crate) struct Search {
    query: Option<String>,
    page: Option<i64>,
    perpage: Option<i64>,
}

impl Search {
    fn text(&self) -> &str {
        self.query.as_deref().unwrap_or_default()
    }

    fn page(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, 1_000_000)
    }

    fn size(&self) -> i64 {
        self.perpage.unwrap_or(1000).clamp(1, 1000)
    }
}

const fn not_found(message: &'static str) -> Error {
    Error::new(StatusCode::NOT_FOUND, message)
}

const fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

const fn conflict(message: &'static str) -> Error {
    Error::new(StatusCode::CONFLICT, message)
}

/// A unique violation becomes a conflict, anything else stays a database error.
fn taken(error: sqlx::Error) -> Error {
    match error.as_database_error() {
        Some(db) if db.is_unique_violation() => conflict("That name is already taken"),
        _ => error.into(),
    }
}

fn name(value: &str) -> Result<&str, Error> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 190 {
        return Err(bad("A name must be 1 to 190 characters"));
    }
    Ok(value)
}

fn org_role(value: &str) -> Result<&str, Error> {
    match value {
        "Viewer" | "Editor" | "Admin" => Ok(value),
        _ => Err(bad("Role must be Viewer, Editor or Admin")),
    }
}

/// Serialises changes that count rows of one org, such as the last Admin and quotas.
async fn lock_org(tx: &mut PgConnection, org_id: i64) -> Result<(), Error> {
    sqlx::query("SELECT 1 FROM org WHERE id = $1 FOR UPDATE")
        .bind(org_id)
        .fetch_optional(tx)
        .await?
        .map(drop)
        .ok_or(not_found("Org not found"))
}

/// Deletes an account for good as far as access goes. The row stays, hidden, because dashboards and
/// folders name it as their author: no membership, no token, and the login is free again.
async fn delete_account(tx: &mut PgConnection, id: i64) -> Result<(), Error> {
    sqlx::query("DELETE FROM org_member WHERE account_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE account SET email = 'deleted-' || id, is_admin = false, is_disabled = true, is_service = true
         WHERE id = $1",
    )
    .bind(id)
    .execute(tx)
    .await?;
    Ok(())
}

/// Lets an org Admin through, and anyone holding `action` through a custom role.
// ponytail: only reads honour custom roles here, so a role can never be used to gain more access.
pub(crate) async fn require(me: &Session, pool: &PgPool, action: &str) -> Result<(), Error> {
    if me.require_org_admin().is_ok() || granted(me, pool, action, "").await? {
        return Ok(());
    }
    me.require_org_admin()
}

/// An Editor, or whoever a custom role gives `action` to.
pub(crate) async fn editor_or(me: &Session, pool: &PgPool, action: &str) -> Result<(), Error> {
    if me.require_editor().is_ok() || granted(me, pool, action, "").await? {
        return Ok(());
    }
    me.require_editor()
}

/// Whether a custom role of the session, or of one of its teams, allows `action` on everything or on `scope`.
pub async fn granted(me: &Session, pool: &PgPool, action: &str, scope: &str) -> Result<bool, Error> {
    let granted = sqlx::query_scalar("SELECT role_allows($1, $2, $3, $4)")
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(action)
        .bind(scope)
        .fetch_one(pool)
        .await?;
    Ok(granted)
}

#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
