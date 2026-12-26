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

use super::{bad, chosen_uid, not_found, permissions, stale, title, trash};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "Folder not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/folders", get(list).post(create))
        .route("/api/folders/{uid}", get(one).put(update).delete(remove))
        .route("/api/folders/{uid}/counts", get(counts))
        .route("/api/folders/{uid}/move", post(relocate))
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
    let (mut folder, level): (Value, i32) = sqlx::query_as(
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
             'parentUid', p.uid, 'ownerTeamId', f.owner_team_id, 'managedBy', CASE WHEN EXISTS (SELECT 1 FROM git_sync g
                 WHERE g.org_id = f.org_id AND g.folder = f.title) THEN 'repo' END,
             'hasAcl', EXISTS (SELECT 1 FROM dashboard_acl a WHERE a.folder_id = f.id),
             'parents', (SELECT coalesce(jsonb_agg(
                 jsonb_build_object('id', id, 'uid', uid, 'title', title) ORDER BY depth DESC), '[]')
                 FROM up WHERE access_level(NULL, id, $3, $4) > 0))),
             access_level(NULL, f.id, $3, $4)
         FROM folder f
         LEFT JOIN folder p ON p.id = f.parent_id AND access_level(NULL, p.id, $3, $4) > 0
         JOIN account c ON c.id = f.created_by
         JOIN account u ON u.id = f.updated_by
         WHERE f.org_id = $1 AND f.uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found(MISSING))?;
    permissions::need(level, permissions::VIEW, MISSING)?;
    let can_write = level >= permissions::EDIT && me.require_editor().is_ok();
    for key in ["canSave", "canEdit", "canDelete"] {
        folder[key] = json!(can_write);
    }
    folder["canAdmin"] = json!(level >= permissions::ADMIN);
    Ok(Json(folder))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    parent_uid: Option<String>,
    limit: Option<u32>,
    page: Option<u32>,
    /// `Edit` leaves the folders one may write to.
    permission: Option<String>,
    /// The folders a team owns, wherever they are: its id, or `mine` for the caller's teams.
    owner_team: Option<String>,
}

async fn list(me: Session, State(pool): State<PgPool>, Query(q): Query<Page>) -> Result<Json<Value>, Error> {
    let limit = i64::from(q.limit.unwrap_or(1000).min(5000));
    let offset = i64::from(q.page.unwrap_or(1).saturating_sub(1)) * limit;
    let folders = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(hit), '[]') FROM (
             SELECT jsonb_strip_nulls(jsonb_build_object(
                 'id', f.id, 'uid', f.uid, 'title', f.title, 'parentUid', p.uid,
                 'ownerTeamId', f.owner_team_id, 'managedBy',
                 CASE WHEN EXISTS (SELECT 1 FROM git_sync g
                     WHERE g.org_id = f.org_id AND g.folder = f.title) THEN 'repo' END)) AS hit
             FROM folder f LEFT JOIN folder p
                 ON p.id = f.parent_id AND access_level(NULL, p.id, $5, $6) > 0
             WHERE f.org_id = $1 AND ($8::text IS NOT NULL OR p.uid IS NOT DISTINCT FROM $2)
                 AND ($8::text IS NULL OR f.owner_team_id::text = $8 OR $8 = 'mine' AND EXISTS
                     (SELECT 1 FROM team_member m WHERE m.team_id = f.owner_team_id AND m.account_id = $5))
                 AND access_level(NULL, f.id, $5, $6) >= $7
             ORDER BY lower(f.title), f.id LIMIT $3 OFFSET $4) s",
    )
    .bind(me.org_id)
    .bind(q.parent_uid.filter(|uid| !uid.is_empty()))
    .bind(limit)
    .bind(offset)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(if q.permission.as_deref() == Some("Edit") {
        permissions::EDIT
    } else {
        permissions::VIEW
    })
    .bind(q.owner_team.filter(|team| !team.is_empty()))
    .fetch_one(&pool)
    .await?;
    Ok(Json(folders))
}

pub async fn one(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewFolder {
    uid: Option<String>,
    title: String,
    description: Option<String>,
    parent_uid: Option<String>,
    /// The team that looks after it.
    owner_team_id: Option<i64>,
}

/// An org admin names any team of the org, others only a team they are in. 0 names none.
async fn owner(conn: &mut PgConnection, me: &Session, team: i64) -> Result<Option<i64>, Error> {
    if team == 0 {
        return Ok(None);
    }
    let admin = me.require_org_admin().is_ok();
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT t.id FROM team t WHERE t.org_id = $1 AND t.id = $2 AND ($3 OR EXISTS
             (SELECT 1 FROM team_member m WHERE m.team_id = t.id AND m.account_id = $4))",
    )
    .bind(me.org_id)
    .bind(team)
    .bind(admin)
    .bind(me.account_id)
    .fetch_optional(conn)
    .await?;
    found.map(Some).ok_or(bad("No such team for you to name as owner"))
}

/// The uid of the folder with this uid, or else this top-level title. Creates it when missing.
pub async fn ensure(me: &Session, pool: &PgPool, name: &str, uid: Option<&str>) -> Result<String, Error> {
    ensure_under(me, pool, name, uid, None).await
}

/// `ensure` for a folder inside the folder with the uid `parent`.
pub async fn ensure_under(
    me: &Session,
    pool: &PgPool,
    name: &str,
    uid: Option<&str>,
    parent: Option<&str>,
) -> Result<String, Error> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT uid FROM folder WHERE org_id = $1
         AND (uid = $2 OR ($2::text IS NULL AND title = $3 AND parent_id IS NOT DISTINCT FROM
             (SELECT p.id FROM folder p WHERE p.org_id = $1 AND p.uid = $4))) ORDER BY id LIMIT 1",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(name)
    .bind(parent)
    .fetch_optional(pool)
    .await?;
    if let Some(found) = found {
        return Ok(found);
    }
    sqlx::query_scalar(
        "INSERT INTO folder (org_id, uid, title, description, created_by, updated_by, parent_id)
         VALUES ($1, coalesce($2, replace(gen_random_uuid()::text, '-', '')), $3, '', $4, $4,
             (SELECT p.id FROM folder p WHERE p.org_id = $1 AND p.uid = $5)) RETURNING uid",
    )
    .bind(me.org_id)
    .bind(chosen_uid(uid)?)
    .bind(title(name)?)
    .bind(me.account_id)
    .bind(parent)
    .fetch_one(pool)
    .await
    .map_err(Error::from)
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewFolder>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let name = title(&new.title)?;
    let uid = chosen_uid(new.uid.as_deref())?;
    let mut tx = pool.begin().await?;
    let parent = match new.parent_uid.as_deref().filter(|uid| !uid.is_empty()) {
        Some(parent) => Some(permissions::folder(&mut tx, &me, parent, permissions::EDIT).await?),
        None => None,
    };
    let team = owner(&mut tx, &me, new.owner_team_id.unwrap_or(0)).await?;
    let uid: String = sqlx::query_scalar(
        "INSERT INTO folder (org_id, uid, parent_id, title, description, created_by, updated_by, owner_team_id)
         VALUES ($1, coalesce($2, replace(gen_random_uuid()::text, '-', '')), $3, $4, $5, $6, $6, $7)
         ON CONFLICT DO NOTHING RETURNING uid",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(parent)
    .bind(name)
    .bind(new.description.unwrap_or_default())
    .bind(me.account_id)
    .bind(team)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::new(StatusCode::CONFLICT, "Folder uid is already taken"))?;
    tx.commit().await?;
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
pub(crate) struct Change {
    title: Option<String>,
    description: Option<String>,
    version: Option<i32>,
    #[serde(default)]
    overwrite: bool,
    /// The new owner, 0 for none. Left out keeps the one there is.
    #[serde(rename = "ownerTeamId")]
    owner_team_id: Option<i64>,
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let name = change.title.as_deref().map(title).transpose()?;
    let mut conn = pool.acquire().await?;
    permissions::folder(&mut conn, &me, &uid, permissions::EDIT).await?;
    let team = match change.owner_team_id {
        Some(team) => owner(&mut conn, &me, team).await?,
        None => None,
    };
    drop(conn);
    let changed = sqlx::query(
        "UPDATE folder SET title = coalesce($3, title), description = coalesce($4, description),
             version = version + 1, updated_by = $5, updated_at = now(),
             owner_team_id = CASE WHEN $8 THEN $9 ELSE owner_team_id END
         WHERE org_id = $1 AND uid = $2 AND ($6 OR version = $7)",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(name)
    .bind(change.description)
    .bind(me.account_id)
    .bind(change.overwrite)
    .bind(change.version)
    .bind(change.owner_team_id.is_some())
    .bind(team)
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(stale());
    }
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Move {
    parent_uid: Option<String>,
}

pub(crate) async fn relocate(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(to): Json<Move>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let mut tx = pool.begin().await?;
    lock_tree(&mut tx, me.org_id).await?;
    permissions::folder(&mut tx, &me, &uid, permissions::EDIT).await?;
    let ids = subtree(&mut tx, me.org_id, &uid).await?;
    let parent = match to.parent_uid.as_deref().filter(|uid| !uid.is_empty()) {
        Some(parent) => Some(permissions::folder(&mut tx, &me, parent, permissions::EDIT).await?),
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

pub(crate) async fn counts(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let mut conn = pool.acquire().await?;
    permissions::folder(&mut conn, &me, &uid, permissions::VIEW).await?;
    let ids = subtree(&mut conn, me.org_id, &uid).await?;
    let (folders, dashboards, panels, rules): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM folder WHERE org_id = $1 AND id = ANY($2)
                    AND access_level(NULL, id, $3, $4) > 0),
                (SELECT count(*) FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2)
                    AND access_level(id, folder_id, $3, $4) > 0),
                (SELECT count(*) FROM library_element WHERE org_id = $1 AND folder_id = ANY($2)
                    AND access_level(NULL, folder_id, $3, $4) > 0),
                (SELECT count(*) FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
                    WHERE r.org_id = $1 AND f.id = ANY($2) AND access_level(NULL, f.id, $3, $4) > 0)",
    )
    .bind(me.org_id)
    .bind(&ids)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Json(
        json!({ "folder": folders - 1, "dashboard": dashboards, "librarypanel": panels, "alertrule": rules }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Removal {
    #[serde(default)]
    force_delete_dashboards: bool,
    #[serde(default)]
    force_delete_rules: bool,
}

/// Empty subfolders go with their parent. Dashboards and library panels only go with
/// `forceDeleteDashboards=true`, and a panel still used elsewhere blocks even that. Alert rules only
/// go with `forceDeleteRules=true`.
pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Query(q): Query<Removal>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    permissions::require_removal(&pool, &me, &uid).await?;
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
    let holds_rules: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
             WHERE f.org_id = $1 AND f.id = ANY($2))",
    )
    .bind(me.org_id)
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    if holds_rules && !q.force_delete_rules {
        return Err(bad(
            "The folder still holds alert rules. Move them or pass forceDeleteRules=true",
        ));
    }
    let held: Vec<i64> = sqlx::query_scalar("SELECT id FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2)")
        .bind(me.org_id)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    trash::keep(&mut tx, &held, me.account_id).await?;
    for sql in [
        "DELETE FROM alert_rule WHERE org_id = $1
         AND folder_uid IN (SELECT uid FROM folder WHERE org_id = $1 AND id = ANY($2))",
        "DELETE FROM library_element WHERE org_id = $1 AND folder_id = ANY($2)",
        "DELETE FROM dashboard WHERE org_id = $1 AND folder_id = ANY($2)",
        "DELETE FROM folder WHERE org_id = $1 AND id = ANY($2)",
    ] {
        sqlx::query(sql).bind(me.org_id).bind(&ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Folder deleted" })))
}
