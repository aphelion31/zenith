//! Deleted dashboards under `/apis`: the list of the browse page, one as a resource, and bringing
//! it back.
//! Dependencies: dashboards::trash, PostgreSQL. Main functions: query, listed, restore.
//! Side effects: `restore` writes what `dashboards::trash` writes.

use axum::{
    Json,
    extract::{Path, State},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, spec, stamp, within};
use crate::{
    dashboards::{store, trash},
    error::Error,
    session::Session,
};

#[derive(sqlx::FromRow)]
struct Gone {
    uid: String,
    title: String,
    folder: Option<String>,
    deleted_by: Option<i64>,
    deleted_at: DateTime<Utc>,
    data: Value,
    v2: Option<Value>,
    version: i32,
    created_by: i64,
    created_at: DateTime<Utc>,
}

/// The newest deletion of each uid this session may restore, of `uid` alone when one is named.
/// Who sees what is as in `/api/dashboards/trash`.
async fn gone(pool: &PgPool, me: &Session, uid: Option<&str>) -> Result<Vec<Gone>, Error> {
    me.require_editor()?;
    Ok(sqlx::query_as(
        "SELECT DISTINCT ON (t.uid) t.uid, t.title, f.uid AS folder, t.deleted_by, t.deleted_at,
             t.dashboard -> 'data' AS data, nullif(t.dashboard -> 'v2', 'null') AS v2,
             (t.dashboard ->> 'version')::int AS version,
             (t.dashboard ->> 'created_by')::bigint AS created_by,
             (t.dashboard ->> 'created_at')::timestamptz AS created_at
         FROM deleted_dashboard t
         LEFT JOIN folder f ON f.org_id = t.org_id AND f.id = (t.dashboard ->> 'folder_id')::bigint
         WHERE t.org_id = $1 AND ($3 = 'Admin' OR t.deleted_by = $2)
             AND t.deleted_at > now() - interval '30 days' AND ($4::text IS NULL OR t.uid = $4)
             AND NOT EXISTS (SELECT 1 FROM dashboard d WHERE d.org_id = t.org_id AND d.uid = t.uid)
         ORDER BY t.uid, t.deleted_at DESC",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(uid)
    .fetch_all(pool)
    .await?)
}

/// The deleted dashboards as resources, which the frontend reads before it restores one.
pub(super) async fn listed(
    pool: &PgPool,
    me: &Session,
    version: &str,
    namespace: &str,
    uid: Option<&str>,
) -> Result<Vec<Value>, Error> {
    let mut items = Vec::new();
    for one in gone(pool, me, uid).await? {
        let spec = match one.v2 {
            Some(kept) if version == "v2" => kept,
            _ => spec(version, one.data)?,
        };
        items.push(json!({
            "apiVersion": format!("dashboard.grafana.app/{version}"),
            "kind": "Dashboard",
            "metadata": {
                "name": one.uid,
                "namespace": namespace,
                "generation": one.version,
                "resourceVersion": one.version.to_string(),
                "creationTimestamp": stamp(one.created_at),
                "deletionTimestamp": stamp(one.deleted_at),
                "annotations": {
                    "grafana.app/createdBy": format!("user:{}", one.created_by),
                    "grafana.app/folder": one.folder.unwrap_or_default(),
                },
            },
            "spec": spec,
        }));
    }
    Ok(items)
}

#[derive(Deserialize)]
pub(super) struct Query {
    #[serde(rename = "where")]
    filter: Option<Value>,
    #[serde(default)]
    sort: Vec<Order>,
    limit: Option<usize>,
    #[serde(rename = "continue")]
    token: Option<String>,
}

#[derive(Deserialize)]
struct Order {
    field: String,
    #[serde(default)]
    direction: String,
}

/// Whether a deleted dashboard is one the query asks for. A leaf of another kind is refused.
fn matches(node: &Value, one: &Gone) -> Result<bool, Error> {
    if let Some(all) = node["and"].as_array() {
        for part in all {
            if !matches(part, one)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if let Some(text) = node["text"]["value"].as_str() {
        return Ok(one.title.to_lowercase().contains(&text.to_lowercase()));
    }
    let wanted = node["filter"]["values"].as_array();
    match (node["filter"]["field"].as_str(), wanted) {
        (Some("tags"), Some(wanted)) => Ok(one.data["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| wanted.contains(tag)))),
        _ => Err(BAD),
    }
}

/// The search of the Recently deleted page.
pub(super) async fn query(
    me: Session,
    State(pool): State<PgPool>,
    Path((_, namespace)): Path<(String, String)>,
    Json(query): Json<Query>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let mut found = Vec::new();
    for one in gone(&pool, &me, None).await? {
        if query.filter.as_ref().map_or(Ok(true), |node| matches(node, &one))? {
            found.push(one);
        }
    }
    let order = query.sort.first();
    let field = order.map_or("deletion_time", |order| order.field.as_str());
    match field {
        "title" => found.sort_by_key(|one| one.title.to_lowercase()),
        "deleted_by" => found.sort_by_key(|one| one.deleted_by),
        _ => found.sort_by_key(|one| one.deleted_at),
    }
    // Newest first when nothing is asked.
    if order.is_none_or(|order| order.direction == "desc") {
        found.reverse();
    }
    let total = found.len();
    let start = query.token.and_then(|token| token.parse().ok()).unwrap_or(0_usize);
    let end = start.saturating_add(query.limit.unwrap_or(500).clamp(1, 500));
    let items: Vec<Value> = found
        .into_iter()
        .skip(start)
        .take(end - start)
        .map(|one| {
            let mut fields = json!({
                "title": one.title,
                "tags": if one.data["tags"].is_array() { one.data["tags"].clone() } else { json!([]) },
                "deletion_time": one.deleted_at.timestamp_millis(),
            });
            if let Some(folder) = one.folder {
                fields["folder"] = json!(folder);
            }
            if let Some(account) = one.deleted_by {
                fields["deleted_by"] = json!(format!("user:{account}"));
            }
            json!({ "resource": { "group": "dashboard.grafana.app", "resource": "dashboards",
                                   "kind": "Dashboard", "name": one.uid }, "fields": fields })
        })
        .collect();
    let mut metadata = json!({ "totalHits": total, "totalHitsRelation": "eq" });
    if end < total {
        metadata["continue"] = json!(end.to_string());
    }
    Ok(Json(
        json!({ "apiVersion": "search.grafana.app/v0alpha1", "kind": "TrashResults",
                    "metadata": metadata, "items": items }),
    ))
}

/// The frontend restores by creating what it read from the trash, with an empty resource version.
/// That brings the deleted dashboard back with its history, in the folder chosen. Says false when
/// the request is not such a restore.
pub(super) async fn restore(pool: &PgPool, me: &Session, name: &str, body: &Value) -> Result<bool, Error> {
    let metadata = &body["metadata"];
    if metadata["resourceVersion"] != "" || gone(pool, me, Some(name)).await?.is_empty() {
        return Ok(false);
    }
    let folder = metadata["annotations"]["grafana.app/folder"]
        .as_str()
        .unwrap_or_default();
    let mut conn = pool.acquire().await?;
    let folder = store::folder_id(&mut conn, me.org_id, Some(folder), None).await?;
    drop(conn);
    trash::put_back(me, pool, name, Some(folder)).await?;
    Ok(true)
}
