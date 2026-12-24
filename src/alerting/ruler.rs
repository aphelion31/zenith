//! Rules that a Mimir or Loki source keeps and evaluates itself, in the shape of the ruler API.
//! Dependencies: data (ruler requests), session.
//! Side effects: changes rule groups in data sources.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, data, data::ruler, error::Error, session::Session};

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "The data source has no such rule group");
const UNREADABLE: Error = Error::new(
    StatusCode::BAD_GATEWAY,
    "The data source sent rules that cannot be read",
);
const NOT_KEPT: Error = Error::new(
    StatusCode::BAD_REQUEST,
    "This data source does not let its rules be changed",
);

type Namespaces = BTreeMap<String, Vec<Value>>;
type Answer = Result<(StatusCode, Json<Value>), Error>;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/prometheus/{uid}/api/v1/rules", get(evaluated))
        .route("/api/ruler/{uid}/api/v1/rules", get(all))
        .route(
            "/api/ruler/{uid}/api/v1/rules/{namespace}",
            get(namespace).post(save).delete(remove_namespace),
        )
        .route(
            "/api/ruler/{uid}/api/v1/rules/{namespace}/{group}",
            get(group).delete(remove_group),
        )
}

async fn evaluated(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let groups = data::ruler_groups(&pool, &me, &uid).await?;
    Ok(Json(json!({ "status": "success", "data": { "groups": groups } })))
}

async fn read(pool: &PgPool, me: &Session, uid: &str, parts: &[&str]) -> Result<Namespaces, Error> {
    let Some(text) = ruler::request(pool, me, uid, Method::GET, parts, None).await? else {
        return Ok(Namespaces::new());
    };
    serde_yaml_ng::from_str(&text).map_err(|_| UNREADABLE)
}

async fn all(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Namespaces>, Error> {
    read(&pool, &me, &uid, &[]).await.map(Json)
}

async fn namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
) -> Result<Json<Namespaces>, Error> {
    read(&pool, &me, &uid, &[&namespace]).await.map(Json)
}

/// One group as the source wrote it.
pub async fn group_text(pool: &PgPool, me: &Session, uid: &str, namespace: &str, group: &str) -> Result<String, Error> {
    let found = ruler::request(pool, me, uid, Method::GET, &[namespace, group], None).await?;
    found.ok_or(NOT_FOUND)
}

async fn group(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace, group)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    let text = group_text(&pool, &me, &uid, &namespace, &group).await?;
    serde_yaml_ng::from_str(&text).map(Json).map_err(|_| UNREADABLE)
}

/// Creates the group, or replaces the one of the same name.
pub async fn write(pool: &PgPool, me: &Session, uid: &str, namespace: &str, group: &Value) -> Result<(), Error> {
    let complete = group["name"].as_str().is_some_and(|name| !name.is_empty())
        && group["rules"].as_array().is_some_and(|rules| !rules.is_empty());
    if !complete {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A rule group needs a name and at least one rule",
        ));
    }
    let body = serde_yaml_ng::to_string(group).map_err(|_| NOT_KEPT)?;
    let done = ruler::request(pool, me, uid, Method::POST, &[namespace], Some(body)).await?;
    done.map(drop).ok_or(NOT_KEPT)
}

/// Deletes a group, or with no group the whole namespace.
pub async fn delete(pool: &PgPool, me: &Session, uid: &str, parts: &[&str]) -> Result<(), Error> {
    let done = ruler::request(pool, me, uid, Method::DELETE, parts, None).await?;
    done.map(drop).ok_or(NOT_FOUND)
}

fn accepted() -> (StatusCode, Json<Value>) {
    (StatusCode::ACCEPTED, Json(json!({ "status": "success" })))
}

async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
    Json(group): Json<Value>,
) -> Answer {
    write(&pool, &me, &uid, &namespace, &group).await?;
    Ok(accepted())
}

async fn remove_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
) -> Answer {
    delete(&pool, &me, &uid, &[&namespace]).await?;
    Ok(accepted())
}

async fn remove_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace, group)): Path<(String, String, String)>,
) -> Answer {
    delete(&pool, &me, &uid, &[&namespace, &group]).await?;
    Ok(accepted())
}
