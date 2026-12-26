//! Folders under `/apis/folder.grafana.app`, over the same rules as `/api/folders`.
//! Dependencies: dashboards::folders. Main functions: list, create, one, change, delete, access,
//! parents, counts, children. Side effects: what the `/api/folders` routes write.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, NOT_FOUND, stamp, within};
use crate::{dashboards::folders, error::Error, session::Session};

/// What an `/api/folders` handler takes, made from what the resource says.
fn asked<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| BAD)
}

/// One folder as a resource, refused as the `/api` route is.
async fn resource(pool: &PgPool, me: &Session, uid: &str) -> Result<Value, Error> {
    let Json(found) = folders::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let (version, created_by, updated_by, created_at, updated_at): (i32, i64, i64, DateTime<Utc>, DateTime<Utc>) =
        sqlx::query_as(
            "SELECT version, created_by, updated_by, created_at, updated_at FROM folder
             WHERE org_id = $1 AND uid = $2",
        )
        .bind(me.org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(NOT_FOUND)?;
    let mut annotations = json!({
        "grafana.app/createdBy": format!("user:{created_by}"),
        "grafana.app/updatedBy": format!("user:{updated_by}"),
        "grafana.app/updatedTimestamp": stamp(updated_at),
    });
    if let Some(parent) = found["parentUid"].as_str() {
        annotations["grafana.app/folder"] = json!(parent);
    }
    if !found["managedBy"].is_null() {
        annotations["grafana.app/managedBy"] = found["managedBy"].clone();
    }
    // The folder a repository reads into bears its name, one of its directories is listed.
    let repository: Option<(String, String)> = sqlx::query_as(
        "SELECT name, '' FROM git_sync WHERE org_id = $1 AND name = $2 AND folder <> ''
         UNION ALL SELECT coalesce(s.name, ''), m.path FROM git_sync_folder m
             JOIN git_sync s ON s.id = m.sync_id WHERE s.org_id = $1 AND m.uid = $2 LIMIT 1",
    )
    .bind(me.org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    if let Some((name, path)) = repository {
        annotations["grafana.app/managedBy"] = json!("repo");
        annotations["grafana.app/managerId"] = json!(name);
        annotations["grafana.app/sourcePath"] = json!(path);
    }
    let mut folder = json!({
        "apiVersion": "folder.grafana.app/v1beta1",
        "kind": "Folder",
        "metadata": {
            "name": uid,
            "namespace": super::namespace(me.org_id),
            "uid": uid,
            "generation": version,
            "resourceVersion": version.to_string(),
            "creationTimestamp": stamp(created_at),
            "annotations": annotations,
            "labels": { "grafana.app/deprecatedInternalID": found["id"].to_string() },
        },
        "spec": { "title": found["title"], "description": found["description"].as_str().unwrap_or_default() },
    });
    // The team that looks after it.
    if let Some(team) = found["ownerTeamId"].as_i64() {
        folder["metadata"]["ownerReferences"] = json!([{ "apiVersion": "iam.grafana.app/v0alpha1", "kind": "Team",
            "name": team.to_string(), "uid": team.to_string(), "controller": true, "blockOwnerDeletion": false }]);
    }
    Ok(folder)
}

/// The team a list of owner references names, 0 for none.
fn team(references: &Value) -> Result<i64, Error> {
    match references[0]["uid"].as_str() {
        Some(uid) => uid.parse().map_err(|_| BAD),
        None => Ok(0),
    }
}

/// The folders right below `parent`, or at the top.
async fn below(pool: &PgPool, me: &Session, parent: Option<&str>) -> Result<Json<Value>, Error> {
    let uids: Vec<String> = sqlx::query_scalar(
        "SELECT f.uid FROM folder f LEFT JOIN folder p
             ON p.id = f.parent_id AND access_level(NULL, p.id, $2, $3) > 0
         WHERE f.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0 AND p.uid IS NOT DISTINCT FROM $4
         ORDER BY lower(f.title), f.id LIMIT 1000",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(parent)
    .fetch_all(pool)
    .await?;
    let mut items = Vec::with_capacity(uids.len());
    for uid in uids {
        items.push(resource(pool, me, &uid).await?);
    }
    Ok(Json(
        json!({ "apiVersion": "folder.grafana.app/v1beta1", "kind": "FolderList",
                    "metadata": {}, "items": items }),
    ))
}

pub(super) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    below(&pool, &me, None).await
}

pub(super) async fn children(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    below(
        &pool,
        &me,
        Some(&name).filter(|name| *name != "general").map(String::as_str),
    )
    .await
}

pub(super) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    let new = asked(json!({
        "uid": body["metadata"]["name"],
        "title": body["spec"]["title"],
        "description": body["spec"]["description"],
        "parentUid": body["metadata"]["annotations"]["grafana.app/folder"],
        "ownerTeamId": team(&body["metadata"]["ownerReferences"])?,
    }))?;
    let Json(made) = folders::create(me.clone(), State(pool.clone()), Json(new)).await?;
    let uid = made["uid"].as_str().unwrap_or_default();
    Ok((StatusCode::CREATED, Json(resource(&pool, &me, uid).await?)))
}

pub(super) async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(resource(&pool, &me, &name).await?))
}

/// The frontend changes and removes an owner with a JSON patch. It is read here as the merge patch
/// that says the same, and a removed list is an empty one.
fn merged(body: Value) -> Result<Value, Error> {
    let Value::Array(steps) = body else {
        return Ok(body);
    };
    let mut made = json!({});
    for step in steps {
        let value = match step["op"].as_str() {
            Some("add" | "replace") => step["value"].clone(),
            Some("remove") if step["path"] == "/metadata/ownerReferences" => json!([]),
            _ => return Err(BAD),
        };
        let mut at = &mut made;
        for part in step["path"]
            .as_str()
            .and_then(|path| path.strip_prefix('/'))
            .ok_or(BAD)?
            .split('/')
        {
            if !at.is_object() {
                *at = json!({});
            }
            at = &mut at[part.replace("~1", "/").replace("~0", "~")];
        }
        *at = value;
    }
    Ok(made)
}

/// A merge patch, a JSON patch or a whole folder: the title, the description, the owner and the
/// folder it is in.
pub(super) async fn change(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let body = merged(body)?;
    let before = resource(&pool, &me, &name).await?;
    if let Some(parent) = body["metadata"]["annotations"]["grafana.app/folder"].as_str() {
        let held = before["metadata"]["annotations"]["grafana.app/folder"].as_str();
        let parent = Some(parent).filter(|uid| !uid.is_empty() && *uid != "general");
        if parent != held {
            let to = asked(json!({ "parentUid": parent }))?;
            let _ = folders::relocate(me.clone(), State(pool.clone()), Path(name.clone()), Json(to)).await?;
        }
    }
    let spec = &body["spec"];
    let owners = &body["metadata"]["ownerReferences"];
    if spec["title"].is_string() || spec["description"].is_string() || owners.is_array() {
        let mut change = json!({ "title": spec["title"], "description": spec["description"], "overwrite": true });
        if owners.is_array() {
            change["ownerTeamId"] = json!(team(owners)?);
        }
        let change = asked(change)?;
        let _ = folders::update(me.clone(), State(pool.clone()), Path(name.clone()), Json(change)).await?;
    }
    Ok(Json(resource(&pool, &me, &name).await?))
}

/// Deletes the folder with what is in it. A folder with alert rules is refused.
pub(super) async fn delete(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let how = asked(json!({ "forceDeleteDashboards": true }))?;
    let _ = folders::remove(me, State(pool), Path(name.clone()), Query(how)).await?;
    Ok(Json(json!({ "kind": "Status", "apiVersion": "v1", "status": "Success",
                    "details": { "name": name }, "message": "Folder deleted" })))
}

/// What the session may do in a folder, the top level (`general`) among them.
pub(super) async fn access(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let (save, admin) = if name == "general" || name == "sharedwithme" {
        let top = name == "general";
        (
            top && me.require_editor().is_ok(),
            top && me.require_org_admin().is_ok(),
        )
    } else {
        let Json(found) = folders::one(me.clone(), State(pool), Path(name)).await?;
        (found["canSave"] == true, found["canAdmin"] == true)
    };
    let mut allowed = vec![
        "folders:read",
        "dashboards:read",
        "annotations:read",
        "alert.rules:read",
    ];
    if save {
        allowed.extend([
            "folders:create",
            "folders:write",
            "folders:delete",
            "dashboards:create",
            "dashboards:write",
            "dashboards:delete",
            "annotations:create",
            "annotations:write",
            "annotations:delete",
            "alert.rules:create",
            "alert.rules:write",
            "alert.rules:delete",
        ]);
    }
    if admin {
        allowed.extend([
            "folders.permissions:read",
            "folders.permissions:write",
            "dashboards.permissions:read",
            "dashboards.permissions:write",
        ]);
    }
    let allowed: serde_json::Map<String, Value> = allowed.into_iter().map(|a| (a.into(), json!(true))).collect();
    Ok(Json(
        json!({ "apiVersion": "folder.grafana.app/v1beta1", "kind": "FolderAccessInfo",
                    "canSave": save, "canEdit": save, "canDelete": save, "canAdmin": admin,
                    "accessControl": allowed }),
    ))
}

/// The folders above one, the top one first, and then the folder itself.
pub(super) async fn parents(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let Json(found) = folders::one(me, State(pool), Path(name)).await?;
    let mut items: Vec<Value> = Vec::new();
    let mut parent = None;
    for one in found["parents"].as_array().into_iter().flatten().chain([&found]) {
        let mut item = json!({ "name": one["uid"], "title": one["title"] });
        if let Some(parent) = parent {
            item["parent"] = parent;
        }
        parent = Some(one["uid"].clone());
        items.push(item);
    }
    Ok(Json(
        json!({ "apiVersion": "folder.grafana.app/v1beta1", "kind": "FolderInfoList",
                    "metadata": {}, "items": items }),
    ))
}

pub(super) async fn counts(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let Json(found) = folders::counts(me, State(pool), Path(name)).await?;
    let counts: Vec<Value> = [
        ("folder.grafana.app", "folders", "folder"),
        ("dashboard.grafana.app", "dashboards", "dashboard"),
        ("dashboard.grafana.app", "librarypanels", "librarypanel"),
        ("rules.alerting.grafana.app", "alertrules", "alertrule"),
    ]
    .into_iter()
    .map(|(group, resource, held)| json!({ "group": group, "resource": resource, "count": found[held] }))
    .collect();
    Ok(Json(
        json!({ "apiVersion": "folder.grafana.app/v1beta1", "kind": "DescendantCounts",
                    "counts": counts }),
    ))
}
