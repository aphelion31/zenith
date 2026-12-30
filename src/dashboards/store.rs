//! Dashboards stored as JSON, saved with an optimistic version check and kept as history.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};

use super::{bad, chosen_uid, folders, not_found, permissions, schema_v2, stale, title, trash};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "Dashboard not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboards/db", post(save))
        .route("/api/dashboards/import", post(import))
        .route("/api/dashboards/interpolate", post(interpolate))
        .route("/api/dashboards/home", get(home))
        .route("/api/dashboards/uid/{uid}", get(one).delete(remove))
        .route("/api/dashboards/uid/{uid}/versions", get(versions))
        .route("/api/dashboards/uid/{uid}/versions/{version}", get(version))
        .route("/api/dashboards/uid/{uid}/versions/{version}/diff/{other}", get(diff))
        .route("/api/dashboards/uid/{uid}/restore", post(restore))
}

/// The folder a save names by uid or id. None is the top level.
pub(crate) async fn folder_id(
    conn: &mut PgConnection,
    org_id: i64,
    uid: Option<&str>,
    id: Option<i64>,
) -> Result<Option<i64>, Error> {
    if let Some(uid) = uid.filter(|uid| !uid.is_empty() && *uid != "general") {
        let found: Option<i64> = sqlx::query_scalar("SELECT id FROM folder WHERE org_id = $1 AND uid = $2")
            .bind(org_id)
            .bind(uid)
            .fetch_optional(conn)
            .await?;
        return Ok(Some(found.ok_or(not_found("Folder not found"))?));
    }
    let Some(id) = id.filter(|id| *id > 0) else {
        return Ok(None);
    };
    let found: Option<i64> = sqlx::query_scalar("SELECT id FROM folder WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(Some(found.ok_or(not_found("Folder not found"))?))
}

fn slug(title: &str) -> String {
    let lower = title.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        "dashboard".into()
    } else {
        words.join("-")
    }
}

/// History length per dashboard, from `ZENITH_DASHBOARD_VERSIONS_TO_KEEP`.
pub(super) fn versions_to_keep(setting: Option<&str>) -> i32 {
    setting
        .and_then(|value| value.parse::<i32>().ok())
        .map_or(20, |n| n.max(1))
}

struct Draft {
    data: Value,
    folder: Option<i64>,
    message: String,
    overwrite: bool,
    restored_from: Option<i32>,
}

/// Creates or updates a dashboard. An update needs the stored version unless `overwrite` is set.
async fn write(pool: &PgPool, me: &Session, mut draft: Draft) -> Result<Value, Error> {
    let v2 = schema_v2::kept(&draft.data);
    draft.data = schema_v2::classic(draft.data);
    let data = draft.data.as_object_mut().ok_or(bad("dashboard must be an object"))?;
    let name = title(data.get("title").and_then(Value::as_str).unwrap_or_default())?.to_owned();
    let uid = chosen_uid(data.get("uid").and_then(Value::as_str))?.map(str::to_owned);
    let expected = data.get("version").and_then(Value::as_i64);
    if let Some(uid) = &uid {
        crate::data::lbac::require_unlimited_mailed(pool, me, uid).await?;
    }
    let mut tags: Vec<String> = data
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tag| tag.as_str().map(str::to_owned))
        .collect();
    tags.sort();
    tags.dedup();

    if let Some(uid) = &uid {
        unlocked(pool, me, uid).await?;
    }

    let mut tx = pool.begin().await?;
    let existing: Option<(i64, i32, Option<i64>, i32)> = sqlx::query_as(
        "SELECT id, version, folder_id, access_level(id, folder_id, $3, $4)
         FROM dashboard WHERE org_id = $1 AND uid = $2 FOR UPDATE",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(&mut *tx)
    .await?;
    let (id, parent, uid) = match (existing, uid) {
        (Some((id, stored, folder, level)), Some(uid)) => {
            permissions::need(level, permissions::EDIT, MISSING)?;
            if draft.folder != folder {
                permissions::destination(&mut tx, me, draft.folder).await?;
            }
            if !draft.overwrite && expected != Some(i64::from(stored)) {
                return Err(stale());
            }
            (id, stored, uid)
        }
        (_, uid) => {
            permissions::destination(&mut tx, me, draft.folder).await?;
            let (id, uid): (i64, String) = sqlx::query_as(
                "SELECT nextval('dashboard_id_seq'), coalesce($1, replace(gen_random_uuid()::text, '-', ''))",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
            (id, 0, uid)
        }
    };
    let version = parent + 1;
    let slug = slug(&name);
    data.insert("id".into(), json!(id));
    data.insert("uid".into(), json!(uid));
    data.insert("version".into(), json!(version));
    // Restoring a version brings back the version 2 document it was saved as.
    let sql = if parent == 0 {
        "INSERT INTO dashboard
             (id, org_id, uid, folder_id, title, slug, tags, data, version, created_by, updated_by, v2)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, coalesce($11,
             (SELECT v2 FROM dashboard_version WHERE dashboard_id = $1 AND version = $12)))
         ON CONFLICT DO NOTHING"
    } else {
        "UPDATE dashboard SET folder_id = $4, title = $5, slug = $6, tags = $7, data = $8,
             version = $9, updated_by = $10, updated_at = now(), v2 = coalesce($11,
                 (SELECT v2 FROM dashboard_version WHERE dashboard_id = $1 AND version = $12))
         WHERE id = $1 AND org_id = $2 AND uid = $3"
    };
    let written = sqlx::query(sql)
        .bind(id)
        .bind(me.org_id)
        .bind(&uid)
        .bind(draft.folder)
        .bind(&name)
        .bind(&slug)
        .bind(&tags)
        .bind(&draft.data)
        .bind(version)
        .bind(me.account_id)
        .bind(&v2)
        .bind(draft.restored_from)
        .execute(&mut *tx)
        .await?;
    // Someone else created the same uid in the meantime.
    if written.rows_affected() == 0 {
        return Err(stale());
    }
    sqlx::query(
        "INSERT INTO dashboard_version
             (dashboard_id, version, parent_version, restored_from, message, data, created_by, v2)
         SELECT $1, $2, $3, $4, $5, $6, $7, v2 FROM dashboard WHERE id = $1",
    )
    .bind(id)
    .bind(version)
    .bind(parent)
    .bind(draft.restored_from)
    .bind(&draft.message)
    .bind(&draft.data)
    .bind(me.account_id)
    .execute(&mut *tx)
    .await?;
    let keep = versions_to_keep(std::env::var("ZENITH_DASHBOARD_VERSIONS_TO_KEEP").ok().as_deref());
    sqlx::query("DELETE FROM dashboard_version WHERE dashboard_id = $1 AND version <= $2")
        .bind(id)
        .bind(version.saturating_sub(keep))
        .execute(&mut *tx)
        .await?;
    let folder_uid: Option<String> = sqlx::query_scalar("SELECT uid FROM folder WHERE id = $1")
        .bind(draft.folder)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(json!({
        "id": id, "uid": uid, "url": format!("/d/{uid}/{slug}"), "status": "success",
        "version": version, "slug": slug, "folderUid": folder_uid.unwrap_or_default(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Save {
    pub dashboard: Value,
    pub folder_uid: Option<String>,
    pub folder_id: Option<i64>,
    pub message: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
}

pub async fn save(me: Session, State(pool): State<PgPool>, Json(save): Json<Save>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let mut conn = pool.acquire().await?;
    let folder = folder_id(&mut conn, me.org_id, save.folder_uid.as_deref(), save.folder_id).await?;
    drop(conn);
    let draft = Draft {
        data: save.dashboard,
        folder,
        message: save.message.unwrap_or_default(),
        overwrite: save.overwrite,
        restored_from: None,
    };
    Ok(Json(write(&pool, &me, draft).await?))
}

/// Refuses to change a dashboard whose provider keeps it to its file. Provisioning itself acts as a
/// disabled service account, which nobody can sign in as.
async fn unlocked(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let locked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM provisioned WHERE org_id = $1 AND kind = 'dashboards' AND uid = $2 AND locked)
         AND NOT EXISTS (SELECT 1 FROM account WHERE id = $3 AND is_service AND is_disabled)",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .fetch_one(pool)
    .await?;
    if locked {
        return Err(bad("This dashboard comes from a provisioning file, change it there"));
    }
    Ok(())
}

/// Deletes a dashboard whose file is gone. One that is gone already is no problem.
pub async fn provision_removal(me: Session, pool: PgPool, uid: &str) -> Result<(), Error> {
    match remove(me, State(pool), Path(uid.to_owned())).await {
        Err(error) if error.status() != axum::http::StatusCode::NOT_FOUND => Err(error),
        _ => Ok(()),
    }
}

/// Saves a dashboard from a file, replacing the stored one, in the folder named by the provider.
pub async fn provision(
    me: Session,
    pool: PgPool,
    dashboard: Value,
    folder: Option<&str>,
    folder_uid: Option<&str>,
) -> Result<(), Error> {
    let folder_uid = match folder {
        Some(title) => Some(folders::ensure(&me, &pool, title, folder_uid).await?),
        None => folder_uid.map(str::to_owned),
    };
    let new = Save {
        dashboard,
        folder_uid,
        folder_id: None,
        message: Some("Provisioned from a file".into()),
        overwrite: true,
    };
    let _ = save(me, State(pool), Json(new)).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Input {
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Import {
    dashboard: Value,
    folder_uid: Option<String>,
    folder_id: Option<i64>,
    #[serde(default)]
    inputs: Vec<Input>,
    #[serde(default)]
    overwrite: bool,
}

/// Replaces every `${NAME}` in the strings of an exported dashboard.
fn fill(value: &mut Value, inputs: &[Input]) {
    match value {
        Value::String(text) => {
            for input in inputs {
                *text = text.replace(&format!("${{{}}}", input.name), &input.value);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| fill(item, inputs)),
        Value::Object(map) => map.values_mut().for_each(|item| fill(item, inputs)),
        _ => {}
    }
}

/// The filled dashboard, without saving it.
async fn interpolate(_me: Session, Json(mut new): Json<Import>) -> Json<Value> {
    fill(&mut new.dashboard, &new.inputs);
    Json(new.dashboard)
}

pub(crate) async fn import(
    me: Session,
    State(pool): State<PgPool>,
    Json(mut new): Json<Import>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    // A version 2 document is left as it is, to be kept.
    if schema_v2::kept(&new.dashboard).is_none() {
        new.dashboard = schema_v2::classic(new.dashboard);
        if let Some(map) = new.dashboard.as_object_mut() {
            map.remove("id");
            map.remove("version");
        }
    }
    fill(&mut new.dashboard, &new.inputs);
    // The dashboard may be anything at all, which `write` refuses.
    let name = schema_v2::classic(new.dashboard.clone())
        .get("title")
        .cloned()
        .unwrap_or_default();
    let mut conn = pool.acquire().await?;
    let folder = folder_id(&mut conn, me.org_id, new.folder_uid.as_deref(), new.folder_id).await?;
    drop(conn);
    let draft = Draft {
        data: new.dashboard,
        folder,
        message: String::new(),
        overwrite: new.overwrite,
        restored_from: None,
    };
    let saved = write(&pool, &me, draft).await?;
    Ok(Json(json!({
        "imported": true, "title": name, "uid": saved["uid"], "dashboardId": saved["id"],
        "slug": saved["slug"], "folderUid": saved["folderUid"], "revision": saved["version"],
        "importedUrl": saved["url"],
    })))
}

async fn home(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    Ok(Json(match home_of(&pool, &me).await? {
        Some(url) => json!({ "redirectUri": url }),
        // No dashboard at all, so nothing in it may be changed.
        None => json!({ "dashboard": { "title": "Home", "panels": [] }, "meta": meta(json!({ "isHome": true })) }),
    }))
}

/// How the contract writes a time that never came.
const NEVER: &str = "0001-01-01T00:00:00Z";

/// What is said about a dashboard nobody here may change, with what is known of it in `own`.
pub(super) fn meta(own: Value) -> Value {
    let none = json!({ "canAdd": false, "canEdit": false, "canDelete": false });
    let mut meta = json!({
        "type": "db", "slug": "", "url": "", "version": 0, "canSave": false, "canEdit": false,
        "canAdmin": false, "canDelete": false, "canStar": false, "isFolder": false, "isSnapshot": false,
        "hasAcl": false, "folderId": 0, "folderUid": "", "folderTitle": "", "folderUrl": "",
        "created": NEVER, "updated": NEVER, "expires": NEVER, "createdBy": "", "updatedBy": "",
        "apiVersion": "v1", "provisioned": false, "provisionedExternalId": "",
        "publicDashboardEnabled": false, "annotationsPermissions": { "dashboard": none, "organization": none },
    });
    if let (Some(meta), Value::Object(own)) = (meta.as_object_mut(), own) {
        meta.extend(own);
    }
    meta
}

/// The address of the dashboard this account starts on, if one is chosen and may be seen.
pub(crate) async fn home_of(pool: &PgPool, me: &Session) -> Result<Option<String>, Error> {
    // Own choice first, then a team's, then the org's. Team preferences use the negated team id.
    let url = sqlx::query_scalar(
        "SELECT '/d/' || d.uid || '/' || d.slug FROM preference p
         JOIN dashboard d ON d.org_id = p.org_id AND d.uid = p.data ->> 'homeDashboardUID'
         WHERE p.org_id = $1 AND access_level(d.id, d.folder_id, $2, $3) > 0
             AND (p.account_id IN (0, $2) OR -p.account_id IN
                 (SELECT team_id FROM team_member WHERE org_id = $1 AND account_id = $2))
         ORDER BY CASE WHEN p.account_id = $2 THEN 0 WHEN p.account_id < 0 THEN 1 ELSE 2 END,
             p.account_id DESC LIMIT 1",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?;
    match url {
        Some(url) => Ok(Some(url)),
        None => default_home(pool, me).await,
    }
}

/// The dashboard of the file named by `dashboards.default_home_dashboard_path`, kept in each org
/// under one uid and written again when the file changes. A file that cannot be used is logged.
async fn default_home(pool: &PgPool, me: &Session) -> Result<Option<String>, Error> {
    const UID: &str = "default-home";
    let Some(path) = crate::platform::stored(pool, "dashboards.default_home_dashboard_path").await else {
        return Ok(None);
    };
    let read = std::fs::read(&path).map_err(|error| error.to_string());
    let file = read.and_then(|text| {
        let mark = hex::encode(Sha256::digest(&text));
        let data: Value = serde_json::from_slice(&text).map_err(|error| error.to_string())?;
        Ok((mark, data))
    });
    let (mark, mut data) = match file {
        Ok((mark, data)) if data.is_object() => (mark, data),
        Ok(_) => {
            tracing::warn!(path, "the default home dashboard is not a JSON object");
            return Ok(None);
        }
        Err(error) => {
            tracing::warn!(path, error, "the default home dashboard was not read");
            return Ok(None);
        }
    };
    let kept: Option<String> =
        sqlx::query_scalar("SELECT data ->> 'zenithSource' FROM dashboard WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(UID)
            .fetch_optional(pool)
            .await?
            .flatten();
    if kept.as_ref() != Some(&mark) {
        data["uid"] = json!(UID);
        data["id"] = Value::Null;
        data["zenithSource"] = json!(mark);
        let writer = match crate::provision::system(pool, me.org_id).await {
            Ok(writer) => writer,
            Err(error) => {
                tracing::warn!(%error, "the default home dashboard was not written");
                return Ok(None);
            }
        };
        let request = Save {
            dashboard: data,
            folder_uid: None,
            folder_id: None,
            message: None,
            overwrite: true,
        };
        if let Err(error) = save(writer, State(pool.clone()), Json(request)).await {
            tracing::warn!(%error, path, "the default home dashboard was not written");
            return Ok(None);
        }
    }
    let url = sqlx::query_scalar(
        "SELECT '/d/' || uid || '/' || slug FROM dashboard
         WHERE org_id = $1 AND uid = $2 AND access_level(id, folder_id, $3, $4) > 0",
    )
    .bind(me.org_id)
    .bind(UID)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?;
    Ok(url)
}

/// Puts the current shared definition over each linked variable the viewer may see.
async fn resolve_variables(pool: &PgPool, me: &Session, dashboard: &mut Value) -> Result<(), Error> {
    let Some(list) = dashboard.pointer_mut("/templating/list").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for entry in list {
        let Some(uid) = entry["libraryVariable"]["uid"].as_str().map(str::to_owned) else {
            continue;
        };
        let model: Option<Value> = sqlx::query_scalar(
            "SELECT model FROM library_element
             WHERE org_id = $1 AND uid = $2 AND access_level(NULL, folder_id, $3, $4) > 0",
        )
        .bind(me.org_id)
        .bind(&uid)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_optional(pool)
        .await?;
        if let Some(mut model) = model.filter(Value::is_object) {
            model.as_object_mut().unwrap().remove("__zenith_v2");
            model["libraryVariable"] = json!({ "uid": uid });
            if model.get("current").is_none() && entry.get("current").is_some() {
                model["current"] = entry["current"].take();
            }
            *entry = model;
        }
    }
    Ok(())
}

/// Links the variables `matches` picks to a library element, as a new version of the dashboard.
pub(super) async fn link_variable(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    element: &str,
    matches: impl Fn(&Value) -> bool,
) -> Result<(), Error> {
    let (mut data, folder): (Value, Option<i64>) =
        sqlx::query_as("SELECT data, folder_id FROM dashboard WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(uid)
            .fetch_optional(pool)
            .await?
            .ok_or(not_found(MISSING))?;
    let list = data.pointer_mut("/templating/list").and_then(Value::as_array_mut);
    for entry in list.into_iter().flatten().filter(|entry| matches(entry)) {
        entry["libraryVariable"] = json!({ "uid": element });
    }
    let draft = Draft {
        data,
        folder,
        message: "Linked a shared variable".into(),
        overwrite: false,
        restored_from: None,
    };
    write(pool, me, draft).await.map(drop)
}

pub async fn one(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let (mut found, level): (Value, i32) = sqlx::query_as(
        "SELECT jsonb_build_object('dashboard', d.data, 'meta', jsonb_strip_nulls(jsonb_build_object(
             'type', 'db', 'slug', d.slug, 'url', '/d/' || d.uid || '/' || d.slug, 'version', d.version,
             'created', d.created_at, 'updated', d.updated_at, 'createdBy', c.email, 'updatedBy', u.email,
             'folderId', coalesce(f.id, 0), 'folderUid', f.uid, 'folderTitle', f.title,
             'folderUrl', '/dashboards/f/' || f.uid,
             'publicDashboardEnabled', coalesce(p.is_enabled, false),
             'isFolder', false, 'isSnapshot', false,
             'isStarred', EXISTS (SELECT 1 FROM star s WHERE s.dashboard_id = d.id AND s.account_id = $3),
             'hasAcl', EXISTS (SELECT 1 FROM dashboard_acl a WHERE a.dashboard_id = d.id),
             'apiVersion', 'v1',
             'provisioned', EXISTS (SELECT 1 FROM provisioned m
                 WHERE m.org_id = d.org_id AND m.kind = 'dashboards' AND m.uid = d.uid),
             'provisionedExternalId', coalesce((SELECT m.source FROM provisioned m
                 WHERE m.org_id = d.org_id AND m.kind = 'dashboards' AND m.uid = d.uid), '')))),
             access_level(d.id, d.folder_id, $3, $4)
         FROM dashboard d
         JOIN account c ON c.id = d.created_by
         JOIN account u ON u.id = d.updated_by
         LEFT JOIN folder f ON f.id = d.folder_id AND access_level(NULL, f.id, $3, $4) > 0
         LEFT JOIN public_dashboard p ON p.dashboard_id = d.id
         WHERE d.org_id = $1 AND d.uid = $2",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    permissions::need(level, permissions::VIEW, MISSING)?;
    resolve_variables(&pool, &me, &mut found["dashboard"]).await?;
    let can_write = level >= permissions::EDIT && me.require_editor().is_ok();
    for key in ["canSave", "canEdit", "canDelete"] {
        found["meta"][key] = json!(can_write);
    }
    found["meta"]["canAdmin"] = json!(level >= permissions::ADMIN);
    found["meta"]["canStar"] = json!(true);
    found["meta"]["expires"] = json!(NEVER);
    // Who may write annotations: those of the board go by it, those of the org by the role.
    let org = me.require_editor().is_ok();
    found["meta"]["annotationsPermissions"] = json!({
        "dashboard": { "canAdd": can_write, "canEdit": can_write, "canDelete": can_write },
        "organization": { "canAdd": org, "canEdit": org, "canDelete": org },
    });
    Ok(Json(found))
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let id = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    unlocked(&pool, &me, &uid).await?;
    let mut tx = pool.begin().await?;
    trash::keep(&mut tx, &[id], me.account_id).await?;
    let name: String = sqlx::query_scalar("DELETE FROM dashboard WHERE org_id = $1 AND id = $2 RETURNING title")
        .bind(me.org_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(not_found(MISSING))?;
    tx.commit().await?;
    Ok(Json(
        json!({ "id": id, "uid": uid, "title": name, "message": "Dashboard deleted" }),
    ))
}

#[derive(Deserialize)]
pub(crate) struct Page {
    limit: Option<u32>,
    start: Option<u32>,
    /// Where the page before ended, in place of `start`.
    #[serde(rename = "continueToken")]
    continue_token: Option<String>,
}

async fn versions(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Query(q): Query<Page>,
) -> Result<Json<Value>, Error> {
    list_versions(&pool, &me, &uid, q, true).await.map(Json)
}

/// The versions of a dashboard, newest first, `whole` with the dashboard as each one had it.
pub(crate) async fn list_versions(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    q: Page,
    whole: bool,
) -> Result<Value, Error> {
    let id = permissions::dashboard(pool, me, uid, permissions::VIEW).await?;
    let limit = i64::from(q.limit.unwrap_or(1000).clamp(1, 1000));
    let start = q.continue_token.and_then(|token| token.parse().ok()).or(q.start);
    let start = i64::from(start.unwrap_or(0));
    let versions: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(item), '[]') FROM (
             SELECT jsonb_build_object('id', v.version, 'dashboardId', v.dashboard_id, 'uid', $2,
                 'version', v.version, 'parentVersion', v.parent_version,
                 'restoredFrom', coalesce(v.restored_from, 0), 'message', v.message,
                 'created', v.created_at, 'createdBy', a.email)
                 || CASE WHEN $5 THEN jsonb_build_object('data', v.data) ELSE '{}' END AS item
             FROM dashboard_version v JOIN account a ON a.id = v.created_by
             WHERE v.dashboard_id = $1 ORDER BY v.version DESC LIMIT $3 OFFSET $4) s",
    )
    .bind(id)
    .bind(uid)
    .bind(limit)
    .bind(start)
    .bind(whole)
    .fetch_one(pool)
    .await?;
    let more: bool = sqlx::query_scalar("SELECT count(*) > $2 FROM dashboard_version WHERE dashboard_id = $1")
        .bind(id)
        .bind(start + limit)
        .fetch_one(pool)
        .await?;
    let token = if more {
        (start + limit).to_string()
    } else {
        String::new()
    };
    Ok(json!({ "continueToken": token, "versions": versions }))
}

/// One stored version of a dashboard the session may see.
async fn stored(pool: &PgPool, me: &Session, uid: &str, version: i32) -> Result<Value, Error> {
    permissions::dashboard(pool, me, uid, permissions::VIEW).await?;
    sqlx::query_scalar(
        "SELECT jsonb_build_object('id', v.version, 'dashboardId', d.id, 'uid', d.uid,
             'version', v.version, 'parentVersion', v.parent_version,
             'restoredFrom', coalesce(v.restored_from, 0), 'message', v.message,
             'created', v.created_at, 'createdBy', a.email, 'data', v.data)
         FROM dashboard_version v
         JOIN dashboard d ON d.id = v.dashboard_id
         JOIN account a ON a.id = v.created_by
         WHERE d.org_id = $1 AND d.uid = $2 AND v.version = $3",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(version)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found("No such version of this dashboard"))
}

async fn version(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, version)): Path<(String, i32)>,
) -> Result<Json<Value>, Error> {
    Ok(Json(stored(&pool, &me, &uid, version).await?))
}

/// Appends one entry per differing value, addressed by JSON pointer. A missing side is null.
fn compare(path: &str, from: &Value, to: &Value, changes: &mut Vec<Value>) {
    let child = |key: &str| format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
    match (from, to) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: Map<String, Value> = a.iter().chain(b).map(|(k, _)| (k.clone(), Value::Null)).collect();
            for key in keys.keys() {
                let at = |map: &Map<String, Value>| map.get(key).cloned().unwrap_or_default();
                compare(&child(key), &at(a), &at(b), changes);
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for i in 0..a.len().max(b.len()) {
                let at = |list: &[Value]| list.get(i).cloned().unwrap_or_default();
                compare(&child(&i.to_string()), &at(a), &at(b), changes);
            }
        }
        _ if from != to => changes.push(json!({ "path": path, "from": from, "to": to })),
        _ => {}
    }
}

pub(crate) async fn diff(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, from, to)): Path<(String, i32, i32)>,
) -> Result<Json<Value>, Error> {
    let mut from = stored(&pool, &me, &uid, from).await?["data"].take();
    let mut to = stored(&pool, &me, &uid, to).await?["data"].take();
    for side in [&mut from, &mut to] {
        if let Some(map) = side.as_object_mut() {
            map.remove("version");
        }
    }
    let mut changes = Vec::new();
    compare("", &from, &to, &mut changes);
    Ok(Json(json!({ "changes": changes })))
}

#[derive(Deserialize)]
pub(crate) struct Restore {
    version: i32,
}

/// Restoring saves the old content as a new version, in the folder the dashboard is in now.
pub(crate) async fn restore(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(restore): Json<Restore>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    let mut data = stored(&pool, &me, &uid, restore.version).await?["data"].take();
    let (folder, current): (Option<i64>, i32) =
        sqlx::query_as("SELECT folder_id, version FROM dashboard WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(&uid)
            .fetch_optional(&pool)
            .await?
            .ok_or(not_found(MISSING))?;
    data["version"] = json!(current);
    let draft = Draft {
        data,
        folder,
        message: format!("Restored from version {}", restore.version),
        overwrite: false,
        restored_from: Some(restore.version),
    };
    Ok(Json(write(&pool, &me, draft).await?))
}
