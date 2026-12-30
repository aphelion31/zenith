//! Dashboards an org keeps to start new ones from. Editors keep and remove them.
//! Dependencies: the dashboard table. Main: keep, list, take, remove. Side effects: Writes templates.

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{PgPool, types::Json};

use super::{permissions, require_dashboard};
use crate::{error::Error, session::Session};

const MOST: i64 = 100;
const MISSING: Error = Error::new(StatusCode::NOT_FOUND, "Template not found");

/// Keeps a dashboard the account may edit under `name`, replacing a template of that name. What
/// names this one dashboard is left out.
pub async fn keep(pool: &PgPool, me: &Session, uid: &str, name: &str) -> Result<(), Error> {
    me.require_editor()?;
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 190 {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A template needs a name of at most 190 characters",
        ));
    }
    let id = require_dashboard(pool, me, uid, permissions::EDIT).await?;
    let full: bool = sqlx::query_scalar(
        "SELECT count(*) >= $3 AND NOT bool_or(name = $2) FROM dashboard_template WHERE org_id = $1",
    )
    .bind(me.org_id)
    .bind(name)
    .bind(MOST)
    .fetch_one(pool)
    .await?;
    if full {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "This org keeps 100 templates already",
        ));
    }
    sqlx::query(
        "INSERT INTO dashboard_template (org_id, name, data)
         SELECT org_id, $3, data - 'id' - 'uid' - 'version' - 'title' FROM dashboard WHERE org_id = $1 AND id = $2
         ON CONFLICT (org_id, name) DO UPDATE SET data = excluded.data",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list(pool: &PgPool, org_id: i64) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as("SELECT id, name FROM dashboard_template WHERE org_id = $1 ORDER BY name")
        .bind(org_id)
        .fetch_all(pool)
        .await
}

/// The dashboard a template holds, to be saved under a title of its own.
pub async fn take(pool: &PgPool, me: &Session, id: i64) -> Result<Value, Error> {
    me.require_editor()?;
    let found: Option<Json<Value>> =
        sqlx::query_scalar("SELECT data FROM dashboard_template WHERE org_id = $1 AND id = $2")
            .bind(me.org_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(found.ok_or(MISSING)?.0)
}

pub async fn remove(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    me.require_editor()?;
    let done = sqlx::query("DELETE FROM dashboard_template WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::access::testing::{root, viewer};

    #[sqlx::test]
    async fn a_dashboard_is_kept_as_a_template_without_its_identity(pool: PgPool) {
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board", "tags": ["ops"], "panels": [] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let id = viewer(&pool).await;
        let mut me = crate::provision::system(&pool, 1).await.unwrap();
        keep(&pool, &me, "d1", " Service ").await.unwrap();
        keep(&pool, &me, "d1", "Service").await.unwrap();
        let found = list(&pool, 1).await.unwrap();
        assert_eq!(found.len(), 1);
        let data = take(&pool, &me, found[0].0).await.unwrap();
        assert_eq!(data["tags"], json!(["ops"]));
        assert!(data.get("uid").is_none() && data.get("title").is_none(), "{data}");
        me.account_id = id;
        me.org_role = "Viewer".into();
        assert!(keep(&pool, &me, "d1", "x").await.is_err());
        assert!(remove(&pool, &me, found[0].0).await.is_err());
        me.org_id = 999;
        me.org_role = "Admin".into();
        assert!(take(&pool, &me, found[0].0).await.is_err());
    }
}
