//! Defaults for new dashboards and panels, set for the org, a folder or one person. The nearer
//! one wins field by field: person, then folder, then org.
//! Dependencies: dashboards::permissions. Main functions: router, new_dashboard, new_panel.
//! Side effects: Database.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, permissions};
use crate::{AppState, error::Error, session::Session};

/// Bytes of one tier.
const MAX: usize = 8192;
/// What a tier may set. `dashboard` fields are those of a dashboard, `panels` those of a panel.
const DASHBOARD: [&str; 3] = ["time", "refresh", "graphTooltip"];
const PANELS: [&str; 2] = ["options", "fieldConfig"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboard-defaults/org", get(read_org).put(write_org))
        .route("/api/dashboard-defaults/user", get(read_user).put(write_user))
        .route(
            "/api/dashboard-defaults/folder/{uid}",
            get(read_folder).put(write_folder),
        )
}

async fn read(pool: &PgPool, me: &Session, tier: &str) -> Result<Json<Value>, Error> {
    let spec: Option<Value> = sqlx::query_scalar("SELECT spec FROM dashboard_default WHERE org_id = $1 AND tier = $2")
        .bind(me.org_id)
        .bind(tier)
        .fetch_optional(pool)
        .await?;
    Ok(Json(spec.unwrap_or_else(|| json!({}))))
}

fn checked(spec: &Value) -> Result<(), Error> {
    let only = |part: &str, known: &[&str]| match &spec[part] {
        Value::Null => true,
        Value::Object(map) => map.keys().all(|k| known.contains(&k.as_str())),
        _ => false,
    };
    let parts = spec
        .as_object()
        .is_some_and(|m| m.keys().all(|k| k == "dashboard" || k == "panels"));
    if !parts || !only("dashboard", &DASHBOARD) || !only("panels", &PANELS) || spec.to_string().len() > MAX {
        return Err(bad(
            "Set dashboard.time, refresh or graphTooltip, and panels.options or fieldConfig",
        ));
    }
    Ok(())
}

async fn write(pool: &PgPool, me: &Session, tier: &str, spec: &Value) -> Result<Json<Value>, Error> {
    checked(spec)?;
    sqlx::query(
        "INSERT INTO dashboard_default (org_id, tier, spec) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, tier) DO UPDATE SET spec = excluded.spec",
    )
    .bind(me.org_id)
    .bind(tier)
    .bind(spec)
    .execute(pool)
    .await?;
    Ok(Json(json!({ "message": "Defaults saved" })))
}

fn org_admin(me: &Session) -> Result<(), Error> {
    if me.org_role == "Admin" {
        return Ok(());
    }
    Err(Error::new(StatusCode::FORBIDDEN, "Only an org Admin can do this"))
}

fn person(me: &Session) -> String {
    format!("user/{}", me.account_id)
}

async fn read_org(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, &me, "org").await
}

async fn write_org(me: Session, State(pool): State<PgPool>, Json(spec): Json<Value>) -> Result<Json<Value>, Error> {
    org_admin(&me)?;
    write(&pool, &me, "org", &spec).await
}

async fn read_user(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    read(&pool, &me, &person(&me)).await
}

async fn write_user(me: Session, State(pool): State<PgPool>, Json(spec): Json<Value>) -> Result<Json<Value>, Error> {
    write(&pool, &me, &person(&me), &spec).await
}

async fn read_folder(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let mut conn = pool.acquire().await?;
    permissions::folder(&mut conn, &me, &uid, permissions::VIEW).await?;
    read(&pool, &me, &format!("folder/{uid}")).await
}

async fn write_folder(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(spec): Json<Value>,
) -> Result<Json<Value>, Error> {
    let mut conn = pool.acquire().await?;
    permissions::folder(&mut conn, &me, &uid, permissions::EDIT).await?;
    write(&pool, &me, &format!("folder/{uid}"), &spec).await
}

/// Puts `over` on top of `base`, object by object.
fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (base, over) => *base = over.clone(),
    }
}

/// The defaults that hold for this person in this folder.
async fn effective(pool: &PgPool, me: &Session, folder: Option<&str>) -> Result<Value, sqlx::Error> {
    let tiers = [
        "org".to_owned(),
        folder.map_or_else(String::new, |uid| format!("folder/{uid}")),
        person(me),
    ];
    let mut out = json!({});
    for tier in &tiers {
        let spec: Option<Value> =
            sqlx::query_scalar("SELECT spec FROM dashboard_default WHERE org_id = $1 AND tier = $2")
                .bind(me.org_id)
                .bind(tier)
                .fetch_optional(pool)
                .await?;
        if let Some(spec) = spec {
            merge(&mut out, &spec);
        }
    }
    Ok(out)
}

/// Fills a dashboard that is about to be made.
pub async fn new_dashboard(
    pool: &PgPool,
    me: &Session,
    folder: Option<&str>,
    dashboard: &mut Value,
) -> Result<(), sqlx::Error> {
    let defaults = effective(pool, me, folder).await?;
    if defaults["dashboard"].is_object() {
        merge(dashboard, &defaults["dashboard"]);
    }
    Ok(())
}

/// Fills a panel that is about to be edited for the first time.
pub async fn new_panel(
    pool: &PgPool,
    me: &Session,
    folder: Option<&str>,
    panel: &mut Value,
) -> Result<(), sqlx::Error> {
    let defaults = effective(pool, me, folder).await?;
    if defaults["panels"].is_object() {
        merge(panel, &defaults["panels"]);
    }
    Ok(())
}
