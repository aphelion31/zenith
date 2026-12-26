//! Shared variable resources backed by the existing library elements.
use super::{BAD, NOT_FOUND, namespace, within};
use crate::{
    AppState,
    dashboards::{permissions, schema_v2},
    error::Error,
    session::Session,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

const API: &str = "dashboard.grafana.app/v2beta1";
const PATH: &str = "/apis/dashboard.grafana.app/v2beta1/namespaces/{namespace}/variables";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(list).post(create))
        .route(&format!("{PATH}/{{name}}"), get(one).patch(update).delete(remove))
}

#[derive(sqlx::FromRow)]
struct Row {
    uid: String,
    name: String,
    folder: Option<String>,
    model: Value,
    version: i32,
}

fn resource(row: &Row, org: i64) -> Value {
    let name = match &row.folder {
        Some(folder) => format!("{}--{folder}", row.name),
        None => row.name.clone(),
    };
    let mut annotations = json!({});
    if let Some(folder) = &row.folder {
        annotations["grafana.app/folder"] = json!(folder);
    }
    json!({"apiVersion": API, "kind":"Variable", "metadata":{"name":name, "uid":row.uid,
        "namespace":namespace(org), "resourceVersion":row.version.to_string(), "labels":annotations, "annotations":annotations},
        "spec":row.model.get("__zenith_v2").cloned().unwrap_or_else(|| schema_v2::variable_out(&row.model))})
}

fn stored_spec(spec: &Value) -> Value {
    let mut model = schema_v2::variable(spec);
    model["__zenith_v2"] = spec.clone();
    model
}

async fn rows(pool: &PgPool, me: &Session) -> Result<Vec<Row>, Error> {
    Ok(sqlx::query_as::<_, Row>(
        "SELECT e.uid, e.name, f.uid AS folder, e.model, e.version FROM library_element e
        LEFT JOIN folder f ON f.id = e.folder_id WHERE e.org_id = $1 AND e.kind = 2
        AND access_level(NULL, e.folder_id, $2, $3) > 0 ORDER BY e.name, e.uid",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?)
}

#[derive(Deserialize)]
struct Paging {
    limit: Option<usize>,
    #[serde(rename = "continue")]
    next: Option<usize>,
    #[serde(rename = "labelSelector")]
    label: Option<String>,
}
async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path(ns): Path<String>,
    Query(page): Query<Paging>,
) -> Result<Json<Value>, Error> {
    within(&me, &ns)?;
    let mut all = rows(&pool, &me).await?;
    if let Some(selector) = page.label.as_deref() {
        if selector == "!grafana.app/folder" {
            all.retain(|row| row.folder.is_none());
        } else if let Some(folder) = selector.strip_prefix("grafana.app/folder=") {
            all.retain(|row| row.folder.as_deref() == Some(folder));
        } else {
            return Err(BAD);
        }
    }
    let offset = page.next.unwrap_or(0).min(all.len());
    let end = offset
        .saturating_add(page.limit.unwrap_or(500).clamp(1, 500))
        .min(all.len());
    let items: Vec<Value> = all[offset..end].iter().map(|row| resource(row, me.org_id)).collect();
    Ok(Json(
        json!({"apiVersion":API,"kind":"VariableList","metadata":{"continue":if end < all.len() { end.to_string() } else { String::new() }},"items":items}),
    ))
}
async fn find(pool: &PgPool, me: &Session, name: &str) -> Result<Row, Error> {
    rows(pool, me)
        .await?
        .into_iter()
        .find(|row| resource(row, me.org_id)["metadata"]["name"] == name)
        .ok_or(NOT_FOUND)
}
async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &ns)?;
    Ok(Json(resource(&find(&pool, &me, &name).await?, me.org_id)))
}
fn checked(body: &Value) -> Result<(&str, &Value), Error> {
    let spec = &body["spec"];
    let kind = spec["kind"].as_str().ok_or(BAD)?;
    if ![
        "QueryVariable",
        "TextVariable",
        "ConstantVariable",
        "DatasourceVariable",
        "IntervalVariable",
        "CustomVariable",
        "GroupByVariable",
        "AdhocVariable",
        "SwitchVariable",
    ]
    .contains(&kind)
    {
        return Err(BAD);
    }
    let name = spec["spec"]["name"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 200
                && !s.starts_with("__")
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .ok_or(BAD)?;
    Ok((name, spec))
}
async fn folder(pool: &PgPool, me: &Session, uid: Option<&str>) -> Result<Option<i64>, Error> {
    match uid.filter(|s| !s.is_empty() && *s != "general") {
        None => {
            me.require_org_admin()?;
            Ok(None)
        }
        Some(uid) => {
            me.require_editor()?;
            Ok(Some(
                permissions::folder(&mut *pool.acquire().await?, me, uid, permissions::EDIT).await?,
            ))
        }
    }
}
async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(ns): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &ns)?;
    let (name, spec) = checked(&body)?;
    let scope = body
        .pointer("/metadata/annotations/grafana.app~1folder")
        .and_then(Value::as_str);
    let id = folder(&pool, &me, scope).await?;
    let expected = match scope.filter(|s| !s.is_empty() && *s != "general") {
        Some(scope) => format!("{name}--{scope}"),
        None => name.to_owned(),
    };
    if body["metadata"]["name"]
        .as_str()
        .is_some_and(|n| !n.is_empty() && n != expected)
    {
        return Err(BAD);
    }
    let uid: String = sqlx::query_scalar(
        "INSERT INTO library_element (org_id,uid,folder_id,name,kind,model,created_by,updated_by)
        VALUES ($1,replace(gen_random_uuid()::text,'-',''),$2,$3,2,$4,$5,$5) ON CONFLICT DO NOTHING RETURNING uid",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(name)
    .bind(stored_spec(spec))
    .bind(me.account_id)
    .fetch_optional(&pool)
    .await?
    .ok_or(Error::new(StatusCode::CONFLICT, "Variable already exists"))?;
    let row = rows(&pool, &me)
        .await?
        .into_iter()
        .find(|r| r.uid == uid)
        .ok_or(NOT_FOUND)?;
    Ok((StatusCode::CREATED, Json(resource(&row, me.org_id))))
}
async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path((ns, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &ns)?;
    let row = find(&pool, &me, &name).await?;
    folder(&pool, &me, row.folder.as_deref()).await?;
    let (new_name, spec) = checked(&body)?;
    if new_name != row.name {
        return Err(BAD);
    }
    let updated = sqlx::query("UPDATE library_element SET model=$3, version=version+1, updated_by=$4, updated_at=now() WHERE org_id=$1 AND uid=$2 AND version=$5")
        .bind(me.org_id).bind(&row.uid).bind(stored_spec(spec)).bind(me.account_id).bind(row.version).execute(&pool).await?;
    if updated.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "Variable changed"));
    }
    Ok(Json(resource(&find(&pool, &me, &name).await?, me.org_id)))
}
async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &ns)?;
    let row = find(&pool, &me, &name).await?;
    folder(&pool, &me, row.folder.as_deref()).await?;
    let deleted = sqlx::query("DELETE FROM library_element e WHERE e.org_id=$1 AND e.uid=$2 AND NOT EXISTS
        (SELECT 1 FROM dashboard d WHERE d.org_id=$1 AND jsonb_path_exists(d.data, '$.**.libraryVariable.uid ? (@ == $uid)', jsonb_build_object('uid', $2::text)))")
        .bind(me.org_id).bind(&row.uid).execute(&pool).await?;
    if deleted.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "Variable is used by a dashboard"));
    }
    Ok(Json(json!({"status":"Success"})))
}
