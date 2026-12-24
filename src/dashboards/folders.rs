//! Nested folders. Deleting one never removes dashboards unless the request says so.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, chosen_uid, not_found, stale, title};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "Folder not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/folders", get(list).post(create))
        .route("/api/folders/{uid}", get(one).put(update).delete(remove))
        .route("/api/folders/{uid}/counts", get(counts))
        .route("/api/folders/{uid}/move", post(relocate))
}

/// The row id of a folder in this org.
pub(super) async fn id_of(conn: &mut PgConnection, org_id: i64, uid: &str) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT id FROM folder WHERE org_id = $1 AND uid = $2")
        .bind(org_id)
        .bind(uid)
        .fetch_optional(conn)
        .await?
        .ok_or(not_found(MISSING))
}

/// The folder and everything below it.
async fn subtree(conn: &mut PgConnection, org_id: i64, uid: &str) -> Result<Vec<i64>, Error> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "WITH RECURSIVE tree AS (
             SELECT id FROM folder WHERE org_id = $1 AND uid = $2
             UNION SELECT f.id FROM folder f JOIN tree t ON f.parent_id = t.id
         ) SELECT id FROM tree",
    )
    .bind(org_id)
    .bind(uid)
    .fetch_all(conn)
    .await?;
    if ids.is_empty() {
        return Err(not_found(MISSING));
    }
    Ok(ids)
}

/// Serializes changes to the folder tree of one org, so two moves cannot form a loop.
async fn lock_tree(conn: &mut PgConnection, org_id: i64) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(200, $1::int)")
        .bind(org_id)
        .execute(conn)
        .await?;
    Ok(())
}

async fn load(pool: &PgPool, me: &Session, uid: &str) -> Result<Json<Value>, Error> {
    let mut folder: Value = sqlx::query_scalar(
        "WITH RECURSIVE up AS (
             SELECT p.id, p.uid, p.title, p.parent_id, 1 AS depth
             FROM folder f JOIN folder p ON p.id = f.parent_id WHERE f.org_id = $1 AND f.uid = $2
             UNION ALL
             SELECT p.id, p.uid, p.title, p.parent_id, up.depth + 1 FROM folder p JOIN up ON p.id = up.parent_id
         )
         SELECT jsonb_strip_nulls(jsonb_build_object(
             'id', f.id, 'uid', f.uid, 'orgId', f.org_id, 'title', f.title, 'description', f.description,
             'version', f.version, 'url', '/dashboards/f/' || f.uid,
             'created', f.created_at, 'updated', f.updated_at, 'createdBy', c.email, 'updatedBy', u.email,
             'parentUid', p.uid,
             'parents', (SELECT coalesce(jsonb_agg(
                 jsonb_build_object('id', id, 'uid', uid, 'title', title) ORDER BY depth DESC), '[]') FROM up)))
         FROM folder f
         LEFT JOIN folder p ON p.id = f.parent_id
         JOIN account c ON c.id = f.created_by
         JOIN account u ON u.id = f.updated_by
         WHERE f.org_id = $1 AND f.uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found(MISSING))?;
    let can_write = me.require_editor().is_ok();
    for key in ["canSave", "canEdit", "canDelete"] {
        folder[key] = json!(can_write);
    }
    Ok(Json(folder))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    parent_uid: Option<String>,
    limit: Option<u32>,
    page: Option<u32>,
}

async fn list(me: Session, State(pool): State<PgPool>, Query(q): Query<Page>) -> Result<Json<Value>, Error> {
    let limit = i64::from(q.limit.unwrap_or(1000).min(5000));
    let offset = i64::from(q.page.unwrap_or(1).saturating_sub(1)) * limit;
    let folders = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(hit), '[]') FROM (
             SELECT jsonb_strip_nulls(jsonb_build_object(
                 'id', f.id, 'uid', f.uid, 'title', f.title, 'parentUid', p.uid)) AS hit
             FROM folder f LEFT JOIN folder p ON p.id = f.parent_id
             WHERE f.org_id = $1 AND p.uid IS NOT DISTINCT FROM $2
             ORDER BY lower(f.title), f.id LIMIT $3 OFFSET $4) s",
    )
    .bind(me.org_id)
    .bind(q.parent_uid.filter(|uid| !uid.is_empty()))
    .bind(limit)
    .bind(offset)
    .fetch_one(&pool)
    .await?;
    Ok(Json(folders))
}

async fn one(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewFolder {
    uid: Option<String>,
    title: String,
    description: Option<String>,
    parent_uid: Option<String>,
}

async fn create(me: Session, State(pool): State<PgPool>, Json(new): Json<NewFolder>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let name = title(&new.title)?;
    let uid = chosen_uid(new.uid.as_deref())?;
    let mut tx = pool.begin().await?;
    let parent = match new.parent_uid.as_deref().filter(|uid| !uid.is_empty()) {
        Some(parent) => Some(id_of(&mut tx, me.org_id, parent).await?),
        None => None,
    };
    let uid: String = sqlx::query_scalar(
        "INSERT INTO folder (org_id, uid, parent_id, title, description, created_by, updated_by)
         VALUES ($1, coalesce($2, replace(gen_random_uuid()::text, '-', '')), $3, $4, $5, $6, $6)
         ON CONFLICT DO NOTHING RETURNING uid",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(parent)
    .bind(name)
    .bind(new.description.unwrap_or_default())
    .bind(me.account_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::new(StatusCode::CONFLICT, "Folder uid is already taken"))?;
    tx.commit().await?;
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
struct Change {
    title: Option<String>,
    description: Option<String>,
    version: Option<i32>,
    #[serde(default)]
    overwrite: bool,
}

async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let name = change.title.as_deref().map(title).transpose()?;
    let changed = sqlx::query(
        "UPDATE folder SET title = coalesce($3, title), description = coalesce($4, description),
             version = version + 1, updated_by = $5, updated_at = now()
         WHERE org_id = $1 AND uid = $2 AND ($6 OR version = $7)",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(name)
    .bind(change.description)
    .bind(me.account_id)
    .bind(change.overwrite)
    .bind(change.version)
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        id_of(&mut *pool.acquire().await?, me.org_id, &uid).await?;
        return Err(stale());
    }
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Move {
    parent_uid: Option<String>,
}

async fn relocate(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(to): Json<Move>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let mut tx = pool.begin().await?;
    lock_tree(&mut tx, me.org_id).await?;
    let ids = subtree(&mut tx, me.org_id, &uid).await?;
    let parent = match to.parent_uid.as_deref().filter(|uid| !uid.is_empty()) {
        Some(parent) => Some(id_of(&mut tx, me.org_id, parent).await?),
        None => None,
    };
    if parent.is_some_and(|parent| ids.contains(&parent)) {
        return Err(bad("A folder cannot move into itself"));
    }
    sqlx::query(
        "UPDATE folder SET parent_id = $3, version = version + 1, updated_by = $4, updated_at = now()
         WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(parent)
    .bind(me.account_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    load(&pool, &me, &uid).await
}

async fn counts(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let mut conn = pool.acquire().await?;
    let ids = subtree(&mut conn, me.org_id, &uid).await?;
    let (dashboards, panels): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2)),
                (SELECT count(*) FROM library_element WHERE org_id = $1 AND folder_id = ANY($2))",
    )
    .bind(me.org_id)
    .bind(&ids)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Json(
        json!({ "folder": ids.len() - 1, "dashboard": dashboards, "librarypanel": panels }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Removal {
    #[serde(default)]
    force_delete_dashboards: bool,
}

/// Empty subfolders go with their parent. Dashboards and library panels only go with
/// `forceDeleteDashboards=true`, and a panel still used elsewhere blocks even that.
async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Query(q): Query<Removal>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let mut tx = pool.begin().await?;
    lock_tree(&mut tx, me.org_id).await?;
    let ids = subtree(&mut tx, me.org_id, &uid).await?;
    let (holds_content, used_elsewhere): (bool, bool) = sqlx::query_as(
        "SELECT
             EXISTS (SELECT 1 FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2))
             OR EXISTS (SELECT 1 FROM library_element WHERE org_id = $1 AND folder_id = ANY($2)),
             EXISTS (SELECT 1 FROM library_element e JOIN dashboard d ON d.org_id = e.org_id
                 WHERE e.org_id = $1 AND e.folder_id = ANY($2)
                 AND (d.folder_id IS NULL OR d.folder_id <> ALL($2))
                 AND uses_library_element(d.data, e.uid))",
    )
    .bind(me.org_id)
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    if used_elsewhere {
        return Err(bad("A library panel in this folder is used by a dashboard outside it"));
    }
    if holds_content && !q.force_delete_dashboards {
        return Err(bad(
            "The folder is not empty. Move its content or pass forceDeleteDashboards=true",
        ));
    }
    for sql in [
        "DELETE FROM library_element WHERE org_id = $1 AND folder_id = ANY($2)",
        "DELETE FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2)",
        "DELETE FROM folder WHERE org_id = $1 AND id = ANY($2)",
    ] {
        sqlx::query(sql).bind(me.org_id).bind(&ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Folder deleted" })))
}
