//! Shared variables: find the same variable defined in several dashboards and keep one copy of it
//! as a library element the dashboards link to.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{not_found, permissions, store};
use crate::{AppState, error::Error, session::Session};

/// Dashboards rewritten by one promotion.
const BATCH: usize = 200;
const MISSING: &str = "No such group of variables";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboards/variables/shared-clusters", get(clusters))
        .route(
            "/api/dashboards/variables/shared-clusters/occurrences",
            get(occurrences),
        )
        .route("/api/dashboards/variables/shared-clusters/rescan", post(rescan))
        .route("/api/dashboards/variables/promote", post(promote))
}

/// The variables defined alike in several dashboards: (id, name, titles of the dashboards).
pub(crate) async fn repeated(pool: &PgPool, me: &Session) -> Result<Vec<(String, String, String)>, Error> {
    let (found, _) = scan(pool, me).await?;
    Ok(found
        .into_iter()
        .map(|(id, cluster)| {
            let name = cluster.spec["name"].as_str().unwrap_or_default().to_owned();
            let titles: Vec<&str> = cluster.dashboards.iter().map(|d| d.title.as_str()).collect();
            (id, name, titles.join(", "))
        })
        .collect())
}

/// Makes one shared variable of a group and links its dashboards to it.
pub(crate) async fn share(me: Session, pool: PgPool, cluster_id: String) -> Result<(), Error> {
    let new = Promotion {
        cluster_id,
        dashboard_uids: Vec::new(),
        folder_uid: None,
    };
    let _ = promote(me, State(pool), Json(new)).await?;
    Ok(())
}

/// A definition without the parts that follow what someone last picked.
fn definition(entry: &Value) -> Value {
    let mut spec = entry.clone();
    if let Some(map) = spec.as_object_mut() {
        map.remove("current");
        map.remove("options");
    }
    spec
}

fn fingerprint(spec: &Value) -> String {
    hex::encode(&Sha256::digest(spec.to_string())[..16])
}

#[derive(Clone, sqlx::FromRow)]
struct Seen {
    uid: String,
    title: String,
    folder_uid: Option<String>,
    level: i32,
    variables: Value,
}

struct Cluster {
    spec: Value,
    dashboards: Vec<Seen>,
}

impl Cluster {
    /// The folder all its dashboards share, if they do.
    fn folder(&self) -> Option<&str> {
        let first = self.dashboards.first()?.folder_uid.as_deref()?;
        let same = self.dashboards.iter().all(|d| d.folder_uid.as_deref() == Some(first));
        same.then_some(first)
    }
}

/// Unlinked definitions found in at least two dashboards the session can see.
// ponytail: read on every call, keep a stored scan if orgs grow to many thousand dashboards.
async fn scan(pool: &PgPool, me: &Session) -> Result<(BTreeMap<String, Cluster>, usize), Error> {
    let rows: Vec<Seen> = sqlx::query_as(
        "SELECT d.uid, d.title, f.uid AS folder_uid, access_level(d.id, d.folder_id, $2, $3) AS level,
             coalesce(d.data #> '{templating,list}', '[]') AS variables
         FROM dashboard d LEFT JOIN folder f
             ON f.id = d.folder_id AND access_level(NULL, f.id, $2, $3) > 0
         WHERE d.org_id = $1 AND access_level(d.id, d.folder_id, $2, $3) > 0 ORDER BY d.uid",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    let total = rows.len();
    let mut found: BTreeMap<String, Cluster> = BTreeMap::new();
    for seen in rows {
        for entry in seen.variables.as_array().into_iter().flatten() {
            if !entry["name"].is_string() || entry.get("libraryVariable").is_some() {
                continue;
            }
            let spec = definition(entry);
            let cluster = found.entry(fingerprint(&spec)).or_insert_with(|| Cluster {
                spec,
                dashboards: Vec::new(),
            });
            if cluster.dashboards.last().is_none_or(|last| last.uid != seen.uid) {
                cluster.dashboards.push(seen.clone());
            }
        }
    }
    found.retain(|_, cluster| cluster.dashboards.len() > 1);
    Ok((found, total))
}

async fn report(pool: &PgPool, me: &Session) -> Result<Json<Value>, Error> {
    let (found, dashboards) = scan(pool, me).await?;
    let writer = me.require_editor().is_ok();
    let list: Vec<Value> = found
        .iter()
        .map(|(id, cluster)| {
            let name = &cluster.spec["name"];
            let clash = found.values().filter(|other| &other.spec["name"] == name).count() > 1;
            json!({
                "id": id, "fingerprint": id, "name": name, "kind": cluster.spec["type"],
                "spec": cluster.spec, "count": cluster.dashboards.len(),
                "scope": if cluster.folder().is_some() { "folder" } else { "global" },
                "folderUID": cluster.folder().unwrap_or_default(),
                "nameConflict": clash, "promoted": false,
                "conflictReason": if clash { "Another definition uses this name" } else { "" },
                "noWritableDashboards": !writer || cluster.dashboards.iter().all(|d| d.level < permissions::EDIT),
            })
        })
        .collect();
    let now = chrono::Utc::now();
    Ok(Json(json!({
        "totalClusters": list.len(), "clusters": list, "dashboards": dashboards, "startedAt": now, "scannedAt": now,
        "status": "ready", "progress": 100, "truncated": false, "error": "",
    })))
}

async fn clusters(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    report(&pool, &me).await
}

/// The result is always computed fresh, so there is nothing to start.
async fn rescan(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    report(&pool, &me).await
}

#[derive(Deserialize)]
struct Which {
    id: String,
}

async fn occurrences(
    me: Session,
    State(pool): State<PgPool>,
    Query(which): Query<Which>,
) -> Result<Json<Value>, Error> {
    let (mut found, _) = scan(&pool, &me).await?;
    let cluster = found.remove(&which.id).ok_or(not_found(MISSING))?;
    let writer = me.require_editor().is_ok();
    let list: Vec<Value> = cluster
        .dashboards
        .iter()
        .map(|d| {
            let writable = writer && d.level >= permissions::EDIT;
            json!({
                "dashboardUID": d.uid, "title": d.title, "folderUID": d.folder_uid, "writable": writable,
                "storedVersion": "v1", "markedReadOnly": false, "skipReason": if writable { "" } else { "no edit permission" },
            })
        })
        .collect();
    Ok(Json(json!({ "id": which.id, "occurrences": list })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Promotion {
    cluster_id: String,
    #[serde(default, rename = "dashboardUIDs")]
    dashboard_uids: Vec<String>,
    #[serde(rename = "folderUID")]
    folder_uid: Option<String>,
}

/// The library element holding this definition, created if it does not exist yet.
async fn element(pool: &PgPool, me: &Session, uid: &str, spec: &Value, folder: &str) -> Result<&'static str, Error> {
    let mut conn = pool.acquire().await?;
    let folder = match folder {
        "" => None,
        folder => Some(permissions::folder(&mut conn, me, folder, permissions::EDIT).await?),
    };
    let made = sqlx::query(
        "INSERT INTO library_element (org_id, uid, folder_id, name, kind, model, created_by, updated_by)
         VALUES ($1, $2, $3, $4, 2, $5, $6, $6) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(folder)
    .bind(spec["name"].as_str().unwrap_or_default())
    .bind(spec)
    .bind(me.account_id)
    .execute(&mut *conn)
    .await?;
    if made.rows_affected() == 1 {
        return Ok("created");
    }
    let usable: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM library_element
         WHERE org_id = $1 AND uid = $2 AND access_level(NULL, folder_id, $3, $4) > 0)",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&mut *conn)
    .await?;
    if !usable {
        return Err(Error::new(
            axum::http::StatusCode::CONFLICT,
            "A shared variable with this name already exists there",
        ));
    }
    Ok("reused")
}

async fn promote(me: Session, State(pool): State<PgPool>, Json(new): Json<Promotion>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let (mut found, _) = scan(&pool, &me).await?;
    let cluster = found.remove(&new.cluster_id).ok_or(not_found(MISSING))?;
    let folder = new.folder_uid.as_deref().or(cluster.folder()).unwrap_or_default();
    // A variable of the whole org is an Admin's, one of a folder its editors'.
    if folder.is_empty() {
        me.require_org_admin()?;
    }
    let uid = format!("v-{}", new.cluster_id);
    let action = element(&pool, &me, &uid, &cluster.spec, folder).await?;

    let wanted: Vec<&Seen> = cluster
        .dashboards
        .iter()
        .filter(|d| new.dashboard_uids.is_empty() || new.dashboard_uids.contains(&d.uid))
        .collect();
    let mut results = Vec::new();
    for seen in wanted.iter().take(BATCH) {
        let (status, reason) = if seen.level < permissions::EDIT {
            ("skipped", "no edit permission")
        } else if store::link_variable(&pool, &me, &seen.uid, &uid, |entry| {
            fingerprint(&definition(entry)) == new.cluster_id
        })
        .await
        .is_ok()
        {
            ("updated", "")
        } else {
            ("failed", "the dashboard could not be saved")
        };
        results.push(json!({ "dashboardUID": seen.uid, "status": status, "skipReason": reason }));
    }
    Ok(Json(json!({
        "clusterId": new.cluster_id, "variableName": cluster.spec["name"], "variableAction": action,
        "folderUID": folder, "scope": if folder.is_empty() { "global" } else { "folder" },
        "remaining": wanted.len().saturating_sub(BATCH), "results": results,
    })))
}
