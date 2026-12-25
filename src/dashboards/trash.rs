//! Deleted dashboards: kept for 30 days, listed, restored or deleted for good.
//! Dependencies: permissions, PostgreSQL.
//! Main functions: router, keep, purge, run. Side effects: `run` removes old rows every hour.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, post},
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{not_found, permissions};
use crate::platform;
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "Deleted dashboard not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboards/trash", get(list))
        .route("/api/dashboards/trash/{uid}/restore", post(restore))
        .route("/api/dashboards/trash/{uid}", delete(remove))
}

/// Copies dashboards aside before the caller deletes them. Stars, public links and annotations go
/// with the dashboard and are not kept.
// ponytail: restoring fills columns added later with NULL, so a migration that adds a NOT NULL
// column to dashboard or dashboard_version must also backfill the JSON in deleted_dashboard.
pub(super) async fn keep(conn: &mut PgConnection, ids: &[i64], account_id: i64) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO deleted_dashboard (id, org_id, uid, title, deleted_by, dashboard, versions, acl)
         SELECT d.id, d.org_id, d.uid, d.title, $2, to_jsonb(d),
             (SELECT coalesce(jsonb_agg(to_jsonb(v)), '[]') FROM dashboard_version v WHERE v.dashboard_id = d.id),
             (SELECT a.items FROM dashboard_acl a WHERE a.dashboard_id = d.id)
         FROM dashboard d WHERE d.id = ANY($1)",
    )
    .bind(ids)
    .bind(account_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// An org Admin sees every deleted dashboard of the org, anyone else only what they deleted:
/// the lists that closed a dashboard to others no longer apply here.
pub(crate) async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let found: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('uid', t.uid, 'title', t.title,
             'deletedAt', to_char(t.deleted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'),
             'daysLeft', 30 - extract(day FROM now() - t.deleted_at)::int,
             'deletedBy', a.email) ORDER BY t.deleted_at DESC), '[]')
         FROM deleted_dashboard t LEFT JOIN account a ON a.id = t.deleted_by
         WHERE t.org_id = $1 AND ($3 = 'Admin' OR t.deleted_by = $2)
             AND t.deleted_at > now() - interval '30 days'",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

/// The newest deletion of a uid that this session may act on: (id, folder, folder is gone).
async fn find(conn: &mut PgConnection, me: &Session, uid: &str) -> Result<(i64, Option<i64>, bool), Error> {
    me.require_editor()?;
    sqlx::query_as(
        "SELECT t.id, f.id, f.id IS NULL AND t.dashboard ->> 'folder_id' IS NOT NULL
         FROM deleted_dashboard t
         LEFT JOIN folder f ON f.org_id = t.org_id AND f.id = (t.dashboard ->> 'folder_id')::bigint
         WHERE t.org_id = $1 AND t.uid = $2 AND ($4 = 'Admin' OR t.deleted_by = $3)
             AND t.deleted_at > now() - interval '30 days'
         ORDER BY t.deleted_at DESC LIMIT 1 FOR UPDATE OF t",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(conn)
    .await?
    .ok_or(not_found(MISSING))
}

pub(crate) async fn restore(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    put_back(&me, &pool, &uid, None).await?;
    Ok(Json(json!({ "uid": uid, "message": "Dashboard restored" })))
}

/// Restores into the folder it was in, or into the one `into` names: `Some(None)` is the top level.
pub(crate) async fn put_back(me: &Session, pool: &PgPool, uid: &str, into: Option<Option<i64>>) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let (id, mut folder, gone) = find(&mut tx, me, uid).await?;
    match into {
        Some(chosen) => folder = chosen,
        // Without its folder a dashboard lands at the top level, which more people can read.
        None if gone => me.require_org_admin()?,
        None => {}
    }
    permissions::destination(&mut tx, me, folder).await?;
    let written = sqlx::query(
        "INSERT INTO dashboard
         SELECT r.* FROM deleted_dashboard t, jsonb_populate_record(NULL::dashboard, t.dashboard ||
             jsonb_build_object('folder_id', $2::bigint, 'updated_by', $3::bigint, 'created_by',
                 coalesce((SELECT id FROM account WHERE id = (t.dashboard ->> 'created_by')::bigint), $3))) r
         WHERE t.id = $1
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(folder)
    .bind(me.account_id)
    .execute(&mut *tx)
    .await?;
    if written.rows_affected() == 0 {
        return Err(Error::new(
            axum::http::StatusCode::CONFLICT,
            "Another dashboard has this uid now",
        ));
    }
    for sql in [
        "INSERT INTO dashboard_version
         SELECT v.dashboard_id, v.version, v.parent_version, v.restored_from, v.message, v.data,
             coalesce((SELECT id FROM account a WHERE a.id = v.created_by), $2), v.created_at, v.v2
         FROM deleted_dashboard t, jsonb_populate_recordset(NULL::dashboard_version, t.versions) v
         WHERE t.id = $1",
        "INSERT INTO dashboard_acl (org_id, dashboard_id, items)
         SELECT org_id, id, acl FROM deleted_dashboard WHERE id = $1 AND acl IS NOT NULL AND $2 > 0",
    ] {
        sqlx::query(sql).bind(id).bind(me.account_id).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM deleted_dashboard WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let mut tx = pool.begin().await?;
    let (id, ..) = find(&mut tx, &me, &uid).await?;
    sqlx::query("DELETE FROM deleted_dashboard WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({ "uid": uid, "message": "Dashboard deleted for good" })))
}

/// Removes what was deleted more than 30 days ago.
async fn purge(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let batch = platform::stored(pool, "dashboard_cleanup.batch_size").await;
    let batch: i64 = batch.and_then(|n| n.parse().ok()).unwrap_or(100);
    let mut removed = 0;
    loop {
        let done = sqlx::query(
            "DELETE FROM deleted_dashboard WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM deleted_dashboard WHERE deleted_at <= now() - interval '30 days' LIMIT $1))",
        )
        .bind(batch)
        .execute(pool)
        .await?;
        removed += done.rows_affected();
        if done.rows_affected() == 0 {
            return Ok(removed);
        }
    }
}

pub async fn run(pool: PgPool) {
    loop {
        if let Err(error) = purge(&pool).await {
            tracing::warn!(%error, "removing old deleted dashboards");
        }
        if let Err(error) = super::sharing::expire(&pool).await {
            tracing::warn!(%error, "removing expired short links");
        }
        tokio::time::sleep(interval(&pool).await).await;
    }
}

/// The wait between two purges, an hour unless `dashboard_cleanup.interval` says otherwise.
async fn interval(pool: &PgPool) -> Duration {
    let every = platform::stored(pool, "dashboard_cleanup.interval").await;
    let every = every.and_then(|v| crate::alerting::duration(&v));
    Duration::from_secs(every.and_then(|s| u64::try_from(s).ok()).unwrap_or(3600))
}

#[cfg(test)]
mod tests;
