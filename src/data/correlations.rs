//! Correlations between the data sources of an org.

use aes_gcm::{
    Aes256Gcm,
    aead::{AeadCore as _, OsRng},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{bad, find_uid, need};
use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/datasources/correlations", get(listed))
        .route("/api/datasources/uid/{uid}/correlations", get(list).post(create))
        .route(
            "/api/datasources/uid/{uid}/correlations/{correlation}",
            delete(remove).get(one).patch(update),
        )
}

#[derive(sqlx::FromRow)]
struct Correlation {
    org_id: i64,
    uid: String,
    source_uid: String,
    target_uid: Option<String>,
    label: String,
    description: String,
    kind: String,
    provisioned: bool,
    config: Value,
}

impl Correlation {
    fn view(&self) -> Value {
        let mut view = json!({
            "uid": self.uid,
            "orgId": self.org_id,
            "sourceUID": self.source_uid,
            "label": self.label,
            "description": self.description,
            "type": self.kind,
            "provisioned": self.provisioned,
            "config": self.config,
        });
        if let Some(target) = &self.target_uid {
            view["targetUID"] = json!(target);
        }
        view
    }
}

#[derive(Deserialize)]
pub(crate) struct Create {
    #[serde(rename = "targetUID")]
    target_uid: Option<String>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    provisioned: bool,
    #[serde(default)]
    config: Map<String, Value>,
}

#[derive(Deserialize)]
pub(crate) struct Update {
    label: Option<String>,
    description: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    config: Map<String, Value>,
}

#[derive(Deserialize)]
pub(crate) struct Page {
    limit: Option<i64>,
    page: Option<i64>,
    #[serde(rename = "sourceUID")]
    source_uid: Option<String>,
}

fn check_kind(kind: &str, target: Option<&str>) -> Result<(), Error> {
    match kind {
        "external" => Ok(()),
        "query" if target.is_some() => Ok(()),
        "query" => Err(bad("A query correlation needs a targetUID")),
        _ => Err(bad("Correlation type must be query or external")),
    }
}

async fn find(pool: &PgPool, org_id: i64, source: &str, uid: &str) -> Result<Correlation, Error> {
    sqlx::query_as("SELECT * FROM correlation WHERE org_id = $1 AND source_uid = $2 AND uid = $3")
        .bind(org_id)
        .bind(source)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Correlation not found"))
}

async fn page(pool: &PgPool, org_id: i64, page: Page) -> Result<Json<Value>, Error> {
    let limit = page.limit.unwrap_or(100).clamp(1, 1000);
    let offset = page.page.unwrap_or(1).clamp(1, 1_000_000).saturating_sub(1) * limit;
    let rows: Vec<Correlation> = sqlx::query_as(
        "SELECT * FROM correlation WHERE org_id = $1 AND ($2::text IS NULL OR source_uid = $2)
         ORDER BY label, uid LIMIT $3 OFFSET $4",
    )
    .bind(org_id)
    .bind(page.source_uid)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok(Json(rows.iter().map(Correlation::view).collect()))
}

pub(crate) async fn list_all(
    me: Session,
    State(pool): State<PgPool>,
    Query(query): Query<Page>,
) -> Result<Json<Value>, Error> {
    page(&pool, me.org_id, query).await
}

/// Every correlation as the frontend reads it: one page of them and how many there are.
async fn listed(me: Session, State(pool): State<PgPool>, Query(query): Query<Page>) -> Result<Json<Value>, Error> {
    let number = query.page.unwrap_or(1).clamp(1, 1_000_000);
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM correlation WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_one(&pool)
        .await?;
    let Json(found) = page(&pool, me.org_id, query).await?;
    Ok(Json(
        serde_json::json!({ "correlations": found, "page": number, "limit": limit, "totalCount": total }),
    ))
}

async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path(source): Path<String>,
    Query(mut query): Query<Page>,
) -> Result<Json<Value>, Error> {
    find_uid(&pool, me.org_id, &source).await?;
    query.source_uid = Some(source);
    page(&pool, me.org_id, query).await
}

async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((source, uid)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    Ok(Json(find(&pool, me.org_id, &source, &uid).await?.view()))
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(source): Path<String>,
    Json(new): Json<Create>,
) -> Result<Json<Value>, Error> {
    // Correlations are part of their source, and changed by who may change it.
    let from = find_uid(&pool, me.org_id, &source).await?;
    need(&pool, &me, &from, 2).await?;
    let kind = match new.kind.as_str() {
        "" => new.config.get("type").and_then(Value::as_str).unwrap_or("query"),
        kind => kind,
    }
    .to_owned();
    let target = new.target_uid.filter(|uid| !uid.is_empty());
    check_kind(&kind, target.as_deref())?;
    if let Some(target) = &target {
        find_uid(&pool, me.org_id, target).await?;
    }
    let row: Correlation = sqlx::query_as(
        "INSERT INTO correlation
             (org_id, uid, source_uid, target_uid, label, description, kind, provisioned, config)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *",
    )
    .bind(me.org_id)
    .bind(hex::encode(&Aes256Gcm::generate_nonce(&mut OsRng)[..8]))
    .bind(&source)
    .bind(target)
    .bind(new.label)
    .bind(new.description)
    .bind(kind)
    .bind(new.provisioned)
    .bind(Value::Object(new.config))
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "message": "Correlation added", "result": row.view() })))
}

fn editable(row: &Correlation) -> Result<(), Error> {
    if row.provisioned {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "A provisioned correlation cannot be changed here",
        ));
    }
    Ok(())
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path((source, uid)): Path<(String, String)>,
    Json(change): Json<Update>,
) -> Result<Json<Value>, Error> {
    let old = find(&pool, me.org_id, &source, &uid).await?;
    need(&pool, &me, &find_uid(&pool, me.org_id, &source).await?, 2).await?;
    editable(&old)?;
    let kind = change.kind.unwrap_or(old.kind);
    check_kind(&kind, old.target_uid.as_deref())?;
    let mut config = old.config.as_object().cloned().unwrap_or_default();
    config.extend(change.config);
    let row: Correlation = sqlx::query_as(
        "UPDATE correlation SET label = $3, description = $4, kind = $5, config = $6
         WHERE org_id = $1 AND uid = $2 RETURNING *",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(change.label.unwrap_or(old.label))
    .bind(change.description.unwrap_or(old.description))
    .bind(kind)
    .bind(Value::Object(config))
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "message": "Correlation saved", "result": row.view() })))
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((source, uid)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    let row = find(&pool, me.org_id, &source, &uid).await?;
    need(&pool, &me, &find_uid(&pool, me.org_id, &source).await?, 2).await?;
    editable(&row)?;
    sqlx::query("DELETE FROM correlation WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Correlation removed" })))
}
