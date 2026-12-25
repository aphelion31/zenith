//! Answers of a data source kept in memory for a while, for the sources an admin turns it on for.
//! Only requests of signed-in users are served from it, so alert rules always ask the source.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{DataSource, caller, find_uid, lbac, limits, query::Range};
use crate::{AppState, error::Error, frame::Frame, session::Session};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_TTL_MS: i64 = 300_000;

#[derive(Clone)]
pub(super) enum Kept {
    Frames(Vec<Frame>),
    /// The series of a moving time range and the range they cover.
    Window(Vec<Frame>, Range),
    Resource(StatusCode, Option<HeaderValue>, Vec<u8>),
}

struct Entry {
    owner: String,
    until: Instant,
    bytes: usize,
    kept: Kept,
}

static STORE: LazyLock<Mutex<HashMap<String, Entry>>> = LazyLock::new(Mutex::default);

fn store() -> std::sync::MutexGuard<'static, HashMap<String, Entry>> {
    STORE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where the answer to one request is kept, and for how long.
pub(super) struct Slot {
    key: String,
    owner: String,
    pub ttl: Duration,
}

impl Slot {
    fn of(source: &DataSource, login: String, request: &str, ttl: Duration) -> Self {
        // A source told who asks may answer each user differently.
        let user = if limits().send_user_header {
            login
        } else {
            String::new()
        };
        let owner = source.owner();
        Self {
            // People under other label rules get other answers.
            key: format!(
                "{owner}\n{}\n{user}\n{:?}\n{request}",
                source.version,
                source.selectors.as_deref().unwrap_or_default(),
            ),
            owner,
            ttl,
        }
    }

    pub fn get(&self) -> Option<Kept> {
        let store = store();
        let entry = store.get(&self.key)?;
        (entry.until > Instant::now()).then(|| entry.kept.clone())
    }

    pub fn put(self, kept: Kept, bytes: usize) {
        // One large answer must not push out all the others.
        if bytes > MAX_BYTES / 8 {
            return;
        }
        let mut store = store();
        let now = Instant::now();
        store.retain(|key, entry| entry.until > now && *key != self.key);
        let mut used: usize = store.values().map(|entry| entry.bytes).sum();
        while used + bytes > MAX_BYTES {
            let Some(oldest) = store.iter().min_by_key(|e| e.1.until).map(|e| e.0.clone()) else {
                break;
            };
            used -= store.remove(&oldest).map_or(0, |entry| entry.bytes);
        }
        let entry = Entry {
            owner: self.owner,
            until: now + self.ttl,
            bytes,
            kept,
        };
        store.insert(self.key, entry);
    }
}

#[derive(sqlx::FromRow)]
struct Config {
    enabled: bool,
    use_default_ttl: bool,
    ttl_queries_ms: i64,
    ttl_resources_ms: i64,
}

/// The place for one request, if the source caches and someone is signed in. `request` must say
/// everything that changes the answer, apart from the source itself.
pub(super) async fn slot(
    pool: &PgPool,
    source: &DataSource,
    resource: bool,
    own_ttl_ms: Option<i64>,
    request: impl FnOnce(i64) -> String,
) -> Result<Option<Slot>, sqlx::Error> {
    let Some(login) = caller().login.get().cloned() else {
        return Ok(None);
    };
    let level = source.json_data["cacheLevel"].as_str().unwrap_or_default();
    if source.json_data["disableGrafanaCache"] == true || (resource && level == "None") {
        return Ok(None);
    }
    // Nobody was looked up for a source with label rules: nothing kept may answer.
    if lbac::ruled(source) && source.selectors.is_none() {
        return Ok(None);
    }
    let config: Option<Config> = sqlx::query_as("SELECT * FROM data_source_cache WHERE data_source_id = $1")
        .bind(source.id)
        .fetch_optional(pool)
        .await?;
    let Some(config) = config.filter(|config| config.enabled) else {
        return Ok(None);
    };
    let ttl = match (config.use_default_ttl, resource) {
        (true, _) => DEFAULT_TTL_MS,
        (false, false) => config.ttl_queries_ms,
        (false, true) => config.ttl_resources_ms,
    };
    // `cacheLevel` sets how long lookups such as label values are kept.
    let ttl = match (resource, level) {
        (true, "Low") => 60_000,
        (true, "Medium") => 600_000,
        (true, "High") => 3_600_000,
        _ => ttl,
    };
    // A panel may say how long its own answers are good for.
    let ttl = own_ttl_ms.unwrap_or(ttl);
    let ttl_ms = Duration::from_millis(ttl.unsigned_abs());
    Ok(Some(Slot::of(source, login, &request(ttl), ttl_ms)))
}

/// Where the points of a moving time range wait for the next, slightly later request.
pub(super) fn window(source: &DataSource, request: &str) -> Option<Slot> {
    let login = caller().login.get().cloned()?;
    if lbac::ruled(source) && source.selectors.is_none() {
        return None;
    }
    let request = format!("window\n{request}");
    Some(Slot::of(source, login, &request, Duration::from_secs(3600)))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/datasources/{uid}/cache", get(read).post(write))
        .route("/api/datasources/{uid}/cache/enable", post(enable))
        .route("/api/datasources/{uid}/cache/disable", post(disable))
        .route("/api/datasources/{uid}/cache/clean", post(clean))
}

async fn source(pool: &PgPool, me: &Session, uid: &str) -> Result<DataSource, Error> {
    me.require_org_admin()?;
    find_uid(pool, me.org_id, uid).await
}

async fn answer(pool: &PgPool, source: &DataSource, message: &str) -> Result<Json<Value>, Error> {
    let found: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('enabled', enabled, 'useDefaultTTL', use_default_ttl,
             'ttlQueriesMs', ttl_queries_ms, 'ttlResourcesMs', ttl_resources_ms,
             'created', created_at, 'updated', updated_at)
         FROM data_source_cache WHERE data_source_id = $1",
    )
    .bind(source.id)
    .fetch_optional(pool)
    .await?;
    let mut out = found.unwrap_or_else(|| {
        json!({ "enabled": false, "useDefaultTTL": true,
                "ttlQueriesMs": DEFAULT_TTL_MS, "ttlResourcesMs": DEFAULT_TTL_MS })
    });
    out["dataSourceID"] = source.id.into();
    out["dataSourceUID"] = source.uid.clone().into();
    out["defaultTTLMs"] = DEFAULT_TTL_MS.into();
    out["message"] = message.into();
    Ok(Json(out))
}

pub(crate) async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let source = source(&pool, &me, &uid).await?;
    answer(&pool, &source, "Data source cache settings loaded").await
}

#[derive(Deserialize, Default)]
pub(crate) struct Change {
    enabled: Option<bool>,
    #[serde(rename = "useDefaultTTL")]
    use_default_ttl: Option<bool>,
    #[serde(rename = "ttlQueriesMs")]
    ttl_queries_ms: Option<i64>,
    #[serde(rename = "ttlResourcesMs")]
    ttl_resources_ms: Option<i64>,
}

/// What is not named stays as it was. Stored answers are dropped.
async fn save(pool: &PgPool, source: &DataSource, change: Change, message: &str) -> Result<Json<Value>, Error> {
    if [change.ttl_queries_ms, change.ttl_resources_ms]
        .into_iter()
        .flatten()
        .any(|ttl| !(1..=86_400_000 * 31).contains(&ttl))
    {
        return Err(super::bad("A time to live is between a millisecond and 31 days"));
    }
    sqlx::query(
        "INSERT INTO data_source_cache AS c
             (data_source_id, enabled, use_default_ttl, ttl_queries_ms, ttl_resources_ms)
         VALUES ($1, coalesce($2, false), coalesce($3, true), coalesce($4, $6), coalesce($5, $6))
         ON CONFLICT (data_source_id) DO UPDATE SET enabled = coalesce($2, c.enabled),
             use_default_ttl = coalesce($3, c.use_default_ttl),
             ttl_queries_ms = coalesce($4, c.ttl_queries_ms),
             ttl_resources_ms = coalesce($5, c.ttl_resources_ms), updated_at = now()",
    )
    .bind(source.id)
    .bind(change.enabled)
    .bind(change.use_default_ttl)
    .bind(change.ttl_queries_ms)
    .bind(change.ttl_resources_ms)
    .bind(DEFAULT_TTL_MS)
    .execute(pool)
    .await?;
    forget(&source.owner());
    answer(pool, source, message).await
}

fn forget(owner: &str) {
    store().retain(|_, entry| entry.owner != owner);
}

pub(crate) async fn write(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    let source = source(&pool, &me, &uid).await?;
    save(&pool, &source, change, "Data source cache settings updated").await
}

async fn enable(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let source = source(&pool, &me, &uid).await?;
    let change = Change {
        enabled: Some(true),
        ..Change::default()
    };
    save(&pool, &source, change, "Data source cache enabled").await
}

async fn disable(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let source = source(&pool, &me, &uid).await?;
    let change = Change {
        enabled: Some(false),
        ..Change::default()
    };
    save(&pool, &source, change, "Data source cache disabled").await
}

pub(crate) async fn clean(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let source = source(&pool, &me, &uid).await?;
    forget(&source.owner());
    answer(&pool, &source, "Data source cache cleaned").await
}
