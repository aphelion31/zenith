//! Saved views: named sets of variables, filters and time range of one dashboard, one's own or
//! shared with everyone who may see it. Dependencies: dashboards::permissions.
//! Main functions: router, list. Side effects: Saves views.

use std::collections::HashMap;

use axum::{
    Extension, Form, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::post,
};
use sqlx::PgPool;

use super::{Base, open, problem};
use crate::{AppState, dashboards::permissions, error::Error, session::Session};

/// Views one person keeps on one dashboard.
const MAX: i64 = 50;
/// Bytes of the stored address query.
const MAX_QUERY: usize = 4000;

pub fn router() -> Router<AppState> {
    Router::new().route("/d/{uid}/views", post(change))
}

pub struct View {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub shared: bool,
    /// Whether this person may remove it.
    pub own: bool,
}

/// The views of the dashboard this person may open, their own first.
pub async fn list(pool: &PgPool, me: &Session, uid: &str, path: &str) -> Result<Vec<View>, sqlx::Error> {
    let found: Vec<(i64, String, String, bool, bool)> = sqlx::query_as(
        "SELECT v.id, v.name, v.query, v.shared, v.account_id = $3
         FROM saved_view v JOIN dashboard d ON d.id = v.dashboard_id
         WHERE d.org_id = $1 AND d.uid = $2 AND (v.shared OR v.account_id = $3)
         ORDER BY v.account_id <> $3, lower(v.name), v.id LIMIT 200",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .fetch_all(pool)
    .await?;
    let admin = me.org_role == "Admin";
    Ok(found
        .into_iter()
        .map(|(id, name, query, shared, own)| View {
            id,
            name,
            url: format!("{path}?{query}"),
            shared,
            own: own || (admin && shared),
        })
        .collect())
}

/// Only what chooses a view is kept, so a saved address can do nothing else.
fn kept(query: &str) -> bool {
    let chooses = |key: &str| {
        matches!(key, "from" | "to" | "refresh" | "dtab") || key.starts_with("var-") || key.starts_with("row-")
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._~%/:=&$+".contains(c);
    query.len() <= MAX_QUERY
        && query.chars().all(plain)
        && query
            .split('&')
            .filter(|part| !part.is_empty())
            .all(|part| chooses(part.split('=').next().unwrap_or_default()))
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (_, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let done = async {
        let id = permissions::dashboard(&pool, &me, &uid, permissions::VIEW).await?;
        if let Ok(gone) = field("delete").parse::<i64>() {
            sqlx::query(
                "DELETE FROM saved_view WHERE id = $1 AND dashboard_id = $2
                     AND (account_id = $3 OR (shared AND $4))",
            )
            .bind(gone)
            .bind(id)
            .bind(me.account_id)
            .bind(me.org_role == "Admin")
            .execute(&pool)
            .await?;
            return Ok::<_, Error>(());
        }
        let name = field("name");
        let query = field("query");
        if name.is_empty() || name.len() > 100 || !kept(query) {
            return Err(Error::new(StatusCode::BAD_REQUEST, "This view cannot be saved"));
        }
        let shared = form.contains_key("shared");
        if shared {
            me.require_editor()?;
        }
        let used: i64 =
            sqlx::query_scalar("SELECT count(*) FROM saved_view WHERE dashboard_id = $1 AND account_id = $2")
                .bind(id)
                .bind(me.account_id)
                .fetch_one(&pool)
                .await?;
        if used >= MAX {
            return Err(Error::new(StatusCode::FORBIDDEN, "Remove a view before saving another"));
        }
        // The same name again replaces the view.
        sqlx::query(
            "INSERT INTO saved_view (dashboard_id, account_id, name, query, shared) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (dashboard_id, account_id, name)
             DO UPDATE SET query = excluded.query, shared = excluded.shared",
        )
        .bind(id)
        .bind(me.account_id)
        .bind(name)
        .bind(query)
        .bind(shared)
        .execute(&pool)
        .await?;
        Ok(())
    };
    match done.await {
        Ok(()) => {
            let query = field("query");
            let back = if kept(query) { query } else { "" };
            Redirect::to(&base.url(&format!("/d/{}?{back}", super::dashboards::encode(&uid)))).into_response()
        }
        Err(error) => problem(base, error.status()),
    }
}
