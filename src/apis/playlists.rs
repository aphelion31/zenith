//! `playlist.grafana.app`: playlists as resources, over the store of `src/dashboards/playlists.rs`.
//! Dependencies: dashboards::playlists, session. Main functions: router.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, namespace, within};
use crate::{AppState, dashboards::playlists, error::Error, session::Session};

const API: &str = "playlist.grafana.app/v1";
const PATH: &str = "/apis/playlist.grafana.app/v1/namespaces/{namespace}/playlists";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(list).post(create))
        .route(&format!("{PATH}/{{name}}"), get(one).put(replace).delete(remove))
}

fn resource(me: &Session, found: &Value) -> Value {
    json!({
        "apiVersion": API, "kind": "Playlist",
        "metadata": { "name": found["uid"], "uid": found["uid"], "namespace": namespace(me.org_id) },
        "spec": { "title": found["name"], "interval": found["interval"], "items": found["items"] },
    })
}

/// The body of a resource as the store reads it.
fn input<T: serde::de::DeserializeOwned>(body: &Value) -> Result<T, Error> {
    let spec = &body["spec"];
    let old = json!({ "name": spec["title"], "interval": spec["interval"], "items": spec["items"] });
    serde_json::from_value(old).map_err(|_| BAD)
}

async fn read(pool: &PgPool, me: &Session, uid: &str) -> Result<Value, Error> {
    let Json(found) = playlists::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    Ok(resource(me, &found))
}

async fn list(me: Session, State(pool): State<PgPool>, Path(namespace): Path<String>) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let all = serde_json::from_value(json!({ "query": "" })).map_err(|_| BAD)?;
    let Json(found) = playlists::list(me.clone(), State(pool.clone()), Query(all)).await?;
    let mut items = Vec::new();
    for uid in found.as_array().into_iter().flatten().filter_map(|p| p["uid"].as_str()) {
        items.push(read(&pool, &me, uid).await?);
    }
    Ok(Json(
        json!({ "apiVersion": API, "kind": "PlaylistList", "metadata": {}, "items": items }),
    ))
}

async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(read(&pool, &me, &name).await?))
}

/// The store names a new playlist itself, so `generateName` is not read.
async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    let Json(made) = playlists::create(me.clone(), State(pool), Json(input(&body)?)).await?;
    Ok((StatusCode::CREATED, Json(resource(&me, &made))))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let Json(kept) = playlists::update(me.clone(), State(pool), Path(name), Json(input(&body)?)).await?;
    Ok(Json(resource(&me, &kept)))
}

async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let _ = playlists::remove(me, State(pool), Path(name)).await?;
    Ok(Json(
        json!({ "apiVersion": "v1", "kind": "Status", "status": "Success" }),
    ))
}
