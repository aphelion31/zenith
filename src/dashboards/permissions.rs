//! Who may see and change which folder and dashboard.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, not_found};
use crate::{AppState, error::Error, session::Session};

pub const VIEW: i32 = 1;
pub const EDIT: i32 = 2;
pub const ADMIN: i32 = 4;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/folders/{uid}/permissions", get(folder_list).post(folder_set))
        .route(
            "/api/dashboards/uid/{uid}/permissions",
            get(dashboard_list).post(dashboard_set),
        )
}

/// What cannot be seen does not exist, what can be seen but not changed is refused.
pub fn need(level: i32, min: i32, missing: &'static str) -> Result<(), Error> {
    if level == 0 {
        return Err(not_found(missing));
    }
    if level < min {
        return Err(Error::new(StatusCode::FORBIDDEN, "Your permission here is too low"));
    }
    Ok(())
}

/// The row id of a dashboard of this org on which the session holds at least `min`.
pub async fn dashboard(pool: &PgPool, me: &Session, uid: &str, min: i32) -> Result<i64, Error> {
    let (id, level): (i64, i32) =
        sqlx::query_as("SELECT id, access_level(id, folder_id, $3, $4) FROM dashboard WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(uid)
            .bind(me.account_id)
            .bind(&me.org_role)
            .fetch_optional(pool)
            .await?
            .ok_or(not_found("Dashboard not found"))?;
    need(level, min, "Dashboard not found")?;
    Ok(id)
}

/// Like `dashboard`, for a folder.
pub async fn folder(conn: &mut PgConnection, me: &Session, uid: &str, min: i32) -> Result<i64, Error> {
    let (id, level): (i64, i32) =
        sqlx::query_as("SELECT id, access_level(NULL, id, $3, $4) FROM folder WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(uid)
            .bind(me.account_id)
            .bind(&me.org_role)
            .fetch_optional(conn)
            .await?
            .ok_or(not_found("Folder not found"))?;
    need(level, min, "Folder not found")?;
    Ok(id)
}

/// Checks a folder already resolved to its row id. None is the top level, open to the role.
pub async fn destination(conn: &mut PgConnection, me: &Session, id: Option<i64>) -> Result<(), Error> {
    let level: i32 = sqlx::query_scalar("SELECT access_level(NULL, $1, $2, $3)")
        .bind(id)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_one(conn)
        .await?;
    need(level, EDIT, "Folder not found")
}

/// Deleting a folder needs edit on all of it, including what a narrower list hides.
pub async fn require_removal(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let id = folder(&mut *pool.acquire().await?, me, uid, EDIT).await?;
    let blocked: bool = sqlx::query_scalar(
        "WITH RECURSIVE tree AS (
             SELECT id FROM folder WHERE id = $1
             UNION SELECT f.id FROM folder f JOIN tree t ON f.parent_id = t.id
         )
         SELECT EXISTS (SELECT 1 FROM tree WHERE access_level(NULL, id, $2, $3) < 2)
             OR EXISTS (SELECT 1 FROM dashboard d JOIN tree t ON d.folder_id = t.id
                 WHERE access_level(d.id, d.folder_id, $2, $3) < 2)",
    )
    .bind(id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(pool)
    .await?;
    if blocked {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Something in this folder is closed to you",
        ));
    }
    Ok(())
}

/// The folder or dashboard a permission list belongs to.
struct Node {
    uid: String,
    folder: Option<i64>,
    dashboard: Option<i64>,
}

async fn folder_node(pool: &PgPool, me: &Session, uid: String) -> Result<Node, Error> {
    let id = folder(&mut *pool.acquire().await?, me, &uid, ADMIN).await?;
    Ok(Node {
        uid,
        folder: Some(id),
        dashboard: None,
    })
}

async fn dashboard_node(pool: &PgPool, me: &Session, uid: String) -> Result<Node, Error> {
    let id = dashboard(pool, me, &uid, ADMIN).await?;
    let folder = sqlx::query_scalar("SELECT folder_id FROM dashboard WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(Node {
        uid,
        folder,
        dashboard: Some(id),
    })
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Grant {
    permission: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<i64>,
}

fn role_grant(role: &str, permission: i32) -> Grant {
    Grant {
        permission,
        role: Some(role.into()),
        team_id: None,
        user_id: None,
    }
}

async fn list(pool: &PgPool, me: &Session, node: Node) -> Result<Json<Value>, Error> {
    let mut items: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_strip_nulls(i || jsonb_build_object(
             'userLogin', a.email, 'userEmail', a.email, 'userUid', a.id::text,
             'userAvatarUrl', '/avatar/' || md5(a.email),
             'team', t.name, 'teamEmail', t.email, 'teamUid', t.id::text,
             'teamAvatarUrl', '/avatar/' || md5(coalesce(nullif(t.email, ''), t.name)),
             'inherited', CASE WHEN $2::bigint IS NULL THEN l.node_folder IS DISTINCT FROM $3
                 ELSE l.node_dashboard IS DISTINCT FROM $2 END))), '[]')
         FROM acl_of($2, $3) l
         CROSS JOIN jsonb_array_elements(l.items) i
         LEFT JOIN account a ON a.id = (i ->> 'userId')::bigint
         LEFT JOIN team t ON t.id = (i ->> 'teamId')::bigint AND t.org_id = $1",
    )
    .bind(me.org_id)
    .bind(node.dashboard)
    .bind(node.folder)
    .fetch_one(pool)
    .await?;
    let custom: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM acl_of($1, $2))")
        .bind(node.dashboard)
        .bind(node.folder)
        .fetch_one(pool)
        .await?;
    if !custom {
        items = json!([role_grant("Viewer", VIEW), role_grant("Editor", EDIT)]);
    }
    // What the list belongs to, and nobody: an item says who it is for on top of these.
    let place: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('userId', 0, 'userUid', '', 'userLogin', '', 'userEmail', '', 'userAvatarUrl', '',
             'teamId', 0, 'teamUid', '', 'team', '', 'teamEmail', '', 'teamAvatarUrl', '',
             'dashboardId', coalesce(d.id, 0), 'folderId', coalesce(f.id, 0), 'folderUid', coalesce(f.uid, ''),
             'title', coalesce(d.title, f.title), 'slug', coalesce(d.slug, ''),
             'url', coalesce('/d/' || d.uid || '/' || d.slug, '/dashboards/f/' || f.uid),
             'created', coalesce(d.created_at, f.created_at), 'updated', coalesce(d.updated_at, f.updated_at))
         FROM (SELECT) one LEFT JOIN dashboard d ON d.id = $1
         LEFT JOIN folder f ON f.id = $2",
    )
    .bind(node.dashboard)
    .bind(node.folder)
    .fetch_one(pool)
    .await?;
    for item in items.as_array_mut().into_iter().flatten() {
        let grant = std::mem::replace(item, place.clone());
        for (name, value) in grant.as_object().into_iter().flatten() {
            item[name] = value.clone();
        }
        item["permissionName"] = json!(match item["permission"].as_i64() {
            Some(4) => "Admin",
            Some(2) => "Edit",
            _ => "View",
        });
        if item["inherited"].is_null() {
            item["inherited"] = json!(false);
        }
        item["isFolder"] = json!(node.dashboard.is_none());
        item["uid"] = json!(node.uid);
    }
    Ok(Json(items))
}

#[derive(Deserialize)]
pub(crate) struct NewList {
    items: Vec<Grant>,
}

/// Replaces the list of one folder or dashboard. Sending exactly the role defaults removes it.
async fn set(pool: &PgPool, me: &Session, node: Node, new: NewList) -> Result<Json<Value>, Error> {
    for grant in &new.items {
        let holders = [grant.role.is_some(), grant.team_id.is_some(), grant.user_id.is_some()];
        let role_ok = matches!(grant.role.as_deref(), None | Some("Viewer" | "Editor" | "Admin"));
        if holders.iter().filter(|set| **set).count() != 1 || !role_ok || ![1, 2, 4].contains(&grant.permission) {
            return Err(bad(
                "Each item needs a role, teamId or userId and a permission of 1, 2 or 4",
            ));
        }
        let known: bool = sqlx::query_scalar(
            "SELECT ($2::bigint IS NULL OR EXISTS (SELECT 1 FROM team WHERE org_id = $1 AND id = $2))
                AND ($3::bigint IS NULL
                    OR EXISTS (SELECT 1 FROM org_member WHERE org_id = $1 AND account_id = $3))",
        )
        .bind(me.org_id)
        .bind(grant.team_id)
        .bind(grant.user_id)
        .fetch_one(pool)
        .await?;
        if !known {
            return Err(not_found("No such team or member in this org"));
        }
    }
    let defaults = new.items.len() == 2
        && new.items.contains(&role_grant("Viewer", VIEW))
        && new.items.contains(&role_grant("Editor", EDIT));
    let (folder, dashboard) = match node.dashboard {
        Some(id) => (None, Some(id)),
        None => (node.folder, None),
    };
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM dashboard_acl WHERE org_id = $1 AND (folder_id = $2 OR dashboard_id = $3)")
        .bind(me.org_id)
        .bind(folder)
        .bind(dashboard)
        .execute(&mut *tx)
        .await?;
    if !defaults {
        sqlx::query("INSERT INTO dashboard_acl (org_id, folder_id, dashboard_id, items) VALUES ($1, $2, $3, $4)")
            .bind(me.org_id)
            .bind(folder)
            .bind(dashboard)
            .bind(json!(new.items))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Permissions saved" })))
}

pub(crate) async fn folder_list(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let node = folder_node(&pool, &me, uid).await?;
    list(&pool, &me, node).await
}

pub(crate) async fn folder_set(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<NewList>,
) -> Result<Json<Value>, Error> {
    let node = folder_node(&pool, &me, uid).await?;
    me.require_editor()?;
    set(&pool, &me, node, new).await
}

pub(crate) async fn dashboard_list(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let node = dashboard_node(&pool, &me, uid).await?;
    list(&pool, &me, node).await
}

pub(crate) async fn dashboard_set(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<NewList>,
) -> Result<Json<Value>, Error> {
    let node = dashboard_node(&pool, &me, uid).await?;
    me.require_editor()?;
    set(&pool, &me, node, new).await
}
