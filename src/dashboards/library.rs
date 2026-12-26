//! Library panels and variables: one definition shared by many dashboards.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, chosen_uid, not_found, permissions, stale, title};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "No library element with that uid or name";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/library-elements", get(list).post(create))
        .route("/api/library-elements/{uid}", get(one).patch(update).delete(remove))
        .route("/api/library-elements/{uid}/connections/", get(connections))
        .route("/api/library-elements/name/{name}", get(by_name))
}

fn taken() -> Error {
    Error::new(StatusCode::CONFLICT, "The uid or name is already taken")
}

#[derive(Default)]
struct Filter<'a> {
    uid: Option<&'a str>,
    name: Option<&'a str>,
    search: &'a str,
    kind: Option<i32>,
    /// Panel types, any of them.
    types: Option<Vec<String>>,
    /// Folder ids, 0 is the top level.
    folder_ids: Option<Vec<i64>>,
    exclude: Option<&'a str>,
    folders: Option<Vec<String>>,
    descending: bool,
    limit: i64,
    offset: i64,
}

/// Matching elements of one org as JSON, and how many match without paging.
async fn find(pool: &PgPool, me: &Session, filter: Filter<'_>) -> Result<(Value, i64), Error> {
    let found = sqlx::query_as(
        "WITH hit AS (
             SELECT e.*, f.uid AS folder_uid, f.title AS folder_name
             FROM library_element e LEFT JOIN folder f ON f.id = e.folder_id
             WHERE e.org_id = $1
                 AND access_level(NULL, e.folder_id, $11, $12) > 0
                 AND ($2::text IS NULL OR e.uid = $2)
                 AND ($3::text IS NULL OR e.name = $3)
                 AND strpos(lower(e.name), lower($4)) > 0
                 AND ($5::int IS NULL OR e.kind = $5)
                 AND ($6::text IS NULL OR e.uid <> $6)
                 AND ($7::text[] IS NULL OR coalesce(f.uid, 'general') = ANY($7))
                 AND ($13::text[] IS NULL OR e.model ->> 'type' = ANY($13))
                 AND ($14::bigint[] IS NULL OR coalesce(e.folder_id, 0) = ANY($14))
         )
         SELECT coalesce(jsonb_agg(item), '[]'), (SELECT count(*) FROM hit) FROM (
             SELECT jsonb_build_object(
                 'id', e.id, 'orgId', e.org_id, 'uid', e.uid, 'name', e.name, 'kind', e.kind,
                 'type', coalesce(e.model ->> 'type', ''), 'description', coalesce(e.model ->> 'description', ''),
                 'model', e.model, 'version', e.version, 'schemaVersion', 0,
                 'folderId', coalesce(e.folder_id, 0), 'folderUid', coalesce(e.folder_uid, ''),
                 'meta', jsonb_build_object(
                     'folderName', coalesce(e.folder_name, ''), 'folderUid', coalesce(e.folder_uid, ''),
                     'connectedDashboards', (SELECT count(*) FROM dashboard d
                         WHERE d.org_id = e.org_id AND uses_library_element(d.data, e.uid)
                             AND access_level(d.id, d.folder_id, $11, $12) > 0),
                     'created', e.created_at, 'updated', e.updated_at,
                     'createdBy', jsonb_build_object('id', c.id, 'name', c.name,
                         'avatarUrl', '/avatar/' || md5(c.email)),
                     'updatedBy', jsonb_build_object('id', u.id, 'name', u.name,
                         'avatarUrl', '/avatar/' || md5(u.email)))) AS item
             FROM hit e
             JOIN account c ON c.id = e.created_by
             JOIN account u ON u.id = e.updated_by
             ORDER BY CASE WHEN $8 THEN lower(e.name) END DESC, lower(e.name), e.id
             LIMIT $9 OFFSET $10) s",
    )
    .bind(me.org_id)
    .bind(filter.uid)
    .bind(filter.name)
    .bind(filter.search)
    .bind(filter.kind)
    .bind(filter.exclude)
    .bind(filter.folders)
    .bind(filter.descending)
    .bind(filter.limit)
    .bind(filter.offset)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(filter.types)
    .bind(filter.folder_ids)
    .fetch_one(pool)
    .await?;
    Ok(found)
}

async fn load(pool: &PgPool, me: &Session, uid: &str) -> Result<Json<Value>, Error> {
    let filter = Filter {
        uid: Some(uid),
        limit: 1,
        ..Filter::default()
    };
    let (mut found, total) = find(pool, me, filter).await?;
    if total == 0 {
        return Err(not_found(MISSING));
    }
    Ok(Json(json!({ "result": found[0].take() })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Search {
    search_string: Option<String>,
    kind: Option<i32>,
    sort_direction: Option<String>,
    exclude_uid: Option<String>,
    #[serde(rename = "folderFilterUIDs")]
    folder_filter_uids: Option<String>,
    /// The older form of `folderFilterUIDs`, by id.
    folder_filter: Option<String>,
    type_filter: Option<String>,
    per_page: Option<u32>,
    page: Option<u32>,
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(q): Query<Search>,
) -> Result<Json<Value>, Error> {
    let per_page = i64::from(q.per_page.unwrap_or(100).clamp(1, 1000));
    let page = i64::from(q.page.unwrap_or(1).max(1));
    let folders = q.folder_filter_uids.filter(|list| !list.is_empty());
    let filter = Filter {
        search: q.search_string.as_deref().unwrap_or_default(),
        kind: q.kind,
        types: q
            .type_filter
            .filter(|list| !list.is_empty())
            .map(|list| list.split(',').map(str::to_owned).collect()),
        folder_ids: q
            .folder_filter
            .filter(|list| !list.is_empty())
            .map(|list| list.split(',').filter_map(|id| id.parse().ok()).collect()),
        exclude: q.exclude_uid.as_deref(),
        folders: folders.map(|list| list.split(',').map(str::to_owned).collect()),
        descending: q.sort_direction.as_deref() == Some("alpha-desc"),
        limit: per_page,
        offset: (page - 1) * per_page,
        ..Filter::default()
    };
    let (elements, total) = find(&pool, &me, filter).await?;
    Ok(Json(
        json!({ "result": { "totalCount": total, "page": page, "perPage": per_page, "elements": elements } }),
    ))
}

pub(crate) async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    load(&pool, &me, &uid).await
}

async fn by_name(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    let filter = Filter {
        name: Some(&name),
        limit: 1000,
        ..Filter::default()
    };
    let (found, total) = find(&pool, &me, filter).await?;
    if total == 0 {
        return Err(not_found(MISSING));
    }
    Ok(Json(json!({ "result": found })))
}

/// None keeps the current folder, an empty uid or "general" is the top level.
async fn target(conn: &mut PgConnection, me: &Session, uid: &str) -> Result<Option<i64>, Error> {
    if uid.is_empty() || uid == "general" {
        return Ok(None);
    }
    Ok(Some(permissions::folder(conn, me, uid, permissions::EDIT).await?))
}

/// The element must be visible and its folder writable.
async fn editable(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let level: Option<i32> = sqlx::query_scalar(
        "SELECT access_level(NULL, folder_id, $3, $4) FROM library_element WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?;
    permissions::need(level.unwrap_or(0), permissions::EDIT, MISSING)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewElement {
    uid: Option<String>,
    name: String,
    kind: i32,
    model: Value,
    #[serde(default)]
    folder_uid: String,
}

/// What a dashboard panel keeps of its own when it takes its definition from a library panel.
const PLACE: [&str; 9] = [
    "id",
    "gridPos",
    "libraryPanel",
    "tab",
    "conditionalRendering",
    "repeat",
    "repeatDirection",
    "maxPerRow",
    "panels",
];

/// Draws every linked panel of `dashboard` from the shared definition the viewer may see, the ones
/// folded into rows too. One that is gone or closed to them stays as the dashboard has it.
pub(crate) async fn expand(pool: &PgPool, me: &Session, dashboard: &mut Value) -> Result<(), sqlx::Error> {
    let Some(panels) = dashboard["panels"].as_array_mut() else {
        return Ok(());
    };
    let mut waiting: Vec<&mut Value> = panels.iter_mut().collect();
    while let Some(panel) = waiting.pop() {
        if let Some(uid) = panel["libraryPanel"]["uid"].as_str() {
            let model: Option<Value> = sqlx::query_scalar(
                "SELECT model FROM library_element
                 WHERE org_id = $1 AND uid = $2 AND kind = 1 AND access_level(NULL, folder_id, $3, $4) > 0",
            )
            .bind(me.org_id)
            .bind(uid)
            .bind(me.account_id)
            .bind(&me.org_role)
            .fetch_optional(pool)
            .await?;
            if let Some(Value::Object(mut model)) = model {
                for key in PLACE {
                    match panel.get_mut(key) {
                        Some(own) => drop(model.insert(key.to_owned(), own.take())),
                        None => drop(model.remove(key)),
                    }
                }
                // The shared title wins, the dashboard's stands in for a definition without one.
                if model.get("title").and_then(Value::as_str).is_none_or(str::is_empty) {
                    model.insert("title".to_owned(), panel["title"].take());
                }
                *panel = Value::Object(model);
            }
        } else if let Some(inside) = panel["panels"].as_array_mut() {
            waiting.extend(inside.iter_mut());
        }
    }
    Ok(())
}

/// `expand` for someone who came by a public link: what any Viewer of the org may see.
pub(crate) async fn expand_for_visitor(pool: &PgPool, org_id: i64, dashboard: &mut Value) -> Result<(), sqlx::Error> {
    let visitor = Session {
        account_id: 0,
        email: String::new(),
        name: String::new(),
        is_admin: false,
        org_id,
        org_role: "Viewer".to_owned(),
    };
    expand(pool, &visitor, dashboard).await
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewElement>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    if !matches!(new.kind, 1 | 2) || !new.model.is_object() {
        return Err(bad("kind must be 1 or 2 and model an object"));
    }
    let name = title(&new.name)?;
    let uid = chosen_uid(new.uid.as_deref())?;
    let folder = target(&mut *pool.acquire().await?, &me, &new.folder_uid).await?;
    let uid: String = sqlx::query_scalar(
        "INSERT INTO library_element (org_id, uid, folder_id, name, kind, model, created_by, updated_by)
         VALUES ($1, coalesce($2, replace(gen_random_uuid()::text, '-', '')), $3, $4, $5, $6, $7, $7)
         ON CONFLICT DO NOTHING RETURNING uid",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(folder)
    .bind(name)
    .bind(new.kind)
    .bind(new.model)
    .bind(me.account_id)
    .fetch_optional(&pool)
    .await?
    .ok_or(taken())?;
    load(&pool, &me, &uid).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Patch {
    version: i32,
    name: Option<String>,
    model: Option<Value>,
    folder_uid: Option<String>,
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(mut patch): Json<Patch>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let name = patch.name.as_deref().map(title).transpose()?;
    if patch.model.as_ref().is_some_and(|model| !model.is_object()) {
        return Err(bad("model must be an object"));
    }
    if let Some(model) = patch.model.as_mut().and_then(Value::as_object_mut) {
        model.remove("__zenith_v2");
    }
    editable(&pool, &me, &uid).await?;
    crate::data::lbac::require_unlimited_mailed(&pool, &me, &uid).await?;
    let folder = match &patch.folder_uid {
        Some(folder) => target(&mut *pool.acquire().await?, &me, folder).await?,
        None => None,
    };
    let changed = sqlx::query(
        "UPDATE library_element SET name = coalesce($3, name), model = coalesce($4, model),
             folder_id = CASE WHEN $5 THEN $6 ELSE folder_id END,
             version = version + 1, updated_by = $7, updated_at = now()
         WHERE org_id = $1 AND uid = $2 AND version = $8",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(name)
    .bind(patch.model)
    .bind(patch.folder_uid.is_some())
    .bind(folder)
    .bind(me.account_id)
    .bind(patch.version)
    .execute(&pool)
    .await
    .map_err(|error| {
        if error.as_database_error().is_some_and(|db| db.is_unique_violation()) {
            taken()
        } else {
            error.into()
        }
    })?;
    if changed.rows_affected() == 0 {
        return Err(stale());
    }
    load(&pool, &me, &uid).await
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    editable(&pool, &me, &uid).await?;
    let deleted = sqlx::query(
        "DELETE FROM library_element e WHERE e.org_id = $1 AND e.uid = $2 AND NOT EXISTS (
             SELECT 1 FROM dashboard d WHERE d.org_id = $1 AND uses_library_element(d.data, $2))",
    )
    .bind(me.org_id)
    .bind(&uid)
    .execute(&pool)
    .await?;
    if deleted.rows_affected() == 0 {
        let _ = load(&pool, &me, &uid).await?;
        return Err(Error::new(StatusCode::FORBIDDEN, "Dashboards still use this element"));
    }
    Ok(Json(json!({ "message": "Library element deleted" })))
}

pub(crate) async fn connections(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let _ = load(&pool, &me, &uid).await?;
    let found: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object(
             'id', d.id, 'kind', 1, 'elementId', e.id, 'connectionId', d.id, 'connectionUid', d.uid,
             'created', d.created_at, 'createdBy', jsonb_build_object('id', c.id, 'name', c.name,
                 'avatarUrl', '/avatar/' || md5(c.email))) ORDER BY d.id), '[]')
         FROM library_element e JOIN dashboard d ON d.org_id = e.org_id JOIN account c ON c.id = d.created_by
         WHERE e.org_id = $1 AND e.uid = $2 AND uses_library_element(d.data, e.uid)
             AND access_level(d.id, d.folder_id, $3, $4) > 0",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "result": found })))
}
