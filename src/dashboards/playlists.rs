//! Playlists: an ordered list of dashboards or tags to rotate through.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found, title};
use crate::{AppState, access, error::Error, session::Session};

const MISSING: &str = "Playlist not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/playlists", get(list).post(create))
        .route("/api/playlists/{uid}", get(one).put(update).delete(remove))
        .route("/api/playlists/{uid}/items", get(items))
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Item {
    r#type: String,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// How long it stays, when not as long as the playlist says. A bare number counts seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interval: Option<String>,
    /// Only used to sort on the way in, the stored list is the order.
    #[serde(default, skip_serializing)]
    order: i64,
}

#[derive(Deserialize)]
pub(crate) struct Playlist {
    name: String,
    interval: String,
    #[serde(default)]
    items: Vec<Item>,
}

/// Seconds one dashboard of a playlist stays: `500ms`, `30s`, `5m`, `1h` or a bare number of seconds.
pub(crate) fn item_time(text: &str) -> Option<u64> {
    if let Ok(seconds) = text.parse() {
        return Some(seconds).filter(|s| *s > 0);
    }
    text.ends_with(['s', 'm', 'h'])
        .then(|| crate::data::query::duration(text))?
        .map(|time| time.as_secs().max(1))
}

impl Playlist {
    fn checked(mut self) -> Result<Self, Error> {
        self.name = title(&self.name)?.to_owned();
        let count = self.interval.strip_suffix(['s', 'm', 'h']);
        if !count.is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n > 0)) {
            return Err(bad("interval must look like 30s, 5m or 1h"));
        }
        for own in self.items.iter().filter_map(|item| item.interval.as_deref()) {
            if !own.is_empty() && item_time(own).is_none() {
                return Err(bad("the time of a dashboard must look like 30s, 5m or 1h"));
            }
        }
        self.items.sort_by_key(|item| item.order);
        Ok(self)
    }
}

/// Editors change every playlist, others the ones a custom role gives them. A new one has no `uid` yet.
pub(crate) async fn may_write(me: &Session, pool: &PgPool, uid: &str) -> Result<(), Error> {
    if me.require_editor().is_ok()
        || access::granted(me, pool, "playlists:write", &format!("playlists:uid:{uid}")).await?
    {
        return Ok(());
    }
    me.require_editor()
}

async fn load(pool: &PgPool, org_id: i64, uid: &str) -> Result<Value, Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('id', id, 'uid', uid, 'name', name, 'interval', play_interval, 'items', items)
         FROM playlist WHERE org_id = $1 AND uid = $2",
    )
    .bind(org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found(MISSING))
}

#[derive(Deserialize)]
pub(crate) struct Search {
    #[serde(default)]
    query: String,
    limit: Option<u32>,
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(q): Query<Search>,
) -> Result<Json<Value>, Error> {
    let playlists = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(item), '[]') FROM (
             SELECT jsonb_build_object('id', id, 'uid', uid, 'name', name, 'interval', play_interval) AS item
             FROM playlist WHERE org_id = $1 AND strpos(lower(name), lower($2)) > 0
             ORDER BY lower(name), id LIMIT $3) s",
    )
    .bind(me.org_id)
    .bind(q.query)
    .bind(i64::from(q.limit.unwrap_or(1000).min(1000)))
    .fetch_one(&pool)
    .await?;
    Ok(Json(playlists))
}

pub(crate) async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    Ok(Json(load(&pool, me.org_id, &uid).await?))
}

async fn items(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    Ok(Json(load(&pool, me.org_id, &uid).await?["items"].take()))
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Playlist>,
) -> Result<Json<Value>, Error> {
    may_write(&me, &pool, "").await?;
    let new = new.checked()?;
    let uid: String = sqlx::query_scalar(
        "INSERT INTO playlist (org_id, name, play_interval, items) VALUES ($1, $2, $3, $4) RETURNING uid",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.interval)
    .bind(json!(new.items))
    .fetch_one(&pool)
    .await?;
    Ok(Json(load(&pool, me.org_id, &uid).await?))
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Playlist>,
) -> Result<Json<Value>, Error> {
    may_write(&me, &pool, &uid).await?;
    let new = new.checked()?;
    sqlx::query("UPDATE playlist SET name = $3, play_interval = $4, items = $5 WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .bind(&new.name)
        .bind(&new.interval)
        .bind(json!(new.items))
        .execute(&pool)
        .await?;
    Ok(Json(load(&pool, me.org_id, &uid).await?))
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    may_write(&me, &pool, &uid).await?;
    let deleted = sqlx::query("DELETE FROM playlist WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .execute(&pool)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    Ok(Json(json!({ "message": "Playlist deleted" })))
}
