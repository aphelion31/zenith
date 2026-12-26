//! Past states of the notification settings: listing them and putting one back.
//! Dependencies: session. Side effects: rewrites contact points, policies, timings and templates.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, error::Error, session::Session};

const PATH: &str = "/api/alertmanager/grafana/config/history";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(list))
        .route(&format!("{PATH}/{{id}}/_activate"), post(activate))
}

/// One saved state, without its content, which holds sealed secrets.
#[derive(sqlx::FromRow)]
pub struct Saved {
    pub id: i64,
    pub saved_at: DateTime<Utc>,
    pub contact_points: i32,
    pub trees: i32,
    pub mute_timings: i32,
    pub templates: i32,
}

pub async fn saved(pool: &PgPool, org_id: i64) -> Result<Vec<Saved>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, saved_at, jsonb_array_length(config -> 'contact_points') AS contact_points,
             jsonb_array_length(config -> 'policy_trees') AS trees,
             jsonb_array_length(config -> 'mute_timings') AS mute_timings,
             jsonb_array_length(config -> 'templates') AS templates
         FROM alert_configuration_history WHERE org_id = $1 ORDER BY id DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
}

/// Puts the settings of an org back to a saved state, which is itself saved as a new one. Refused
/// when a rule names a contact point or tree the state does not have.
pub async fn restore(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    me.require_org_admin()?;
    let mut tx = pool.begin().await?;
    let config: Value =
        sqlx::query_scalar("SELECT config FROM alert_configuration_history WHERE org_id = $1 AND id = $2")
            .bind(me.org_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::new(
                StatusCode::NOT_FOUND,
                "There is no saved state with this id",
            ))?;
    for (table, key) in [
        ("contact_point", "contact_points"),
        ("notification_policy", "policy"),
        ("policy_tree", "policy_trees"),
        ("mute_timing", "mute_timings"),
        ("notification_template", "templates"),
    ] {
        // Table names come from the list above.
        let delete = format!("DELETE FROM {table} WHERE org_id = $1");
        sqlx::query(&delete).bind(me.org_id).execute(&mut *tx).await?;
        let insert = format!("INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1)");
        sqlx::query(&insert).bind(&config[key]).execute(&mut *tx).await?;
    }
    let lost: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule r WHERE r.org_id = $1 AND (
             (r.spec -> 'notification_settings' ->> 'receiver' IS NOT NULL AND NOT EXISTS (SELECT 1
                 FROM contact_point c WHERE c.org_id = $1 AND c.name = r.spec -> 'notification_settings' ->> 'receiver'))
             OR (r.spec -> 'notification_settings' ->> 'policy' IS NOT NULL AND NOT EXISTS (SELECT 1
                 FROM policy_tree t WHERE t.org_id = $1 AND t.name = r.spec -> 'notification_settings' ->> 'policy'))))",
    )
    .bind(me.org_id)
    .fetch_one(&mut *tx)
    .await?;
    if lost {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "Alert rules use a contact point or policy tree that this state does not have",
        ));
    }
    tx.commit().await?;
    Ok(())
}

async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let found: Vec<(i64, DateTime<Utc>, Value)> = sqlx::query_as(
        "SELECT id, saved_at, config FROM alert_configuration_history WHERE org_id = $1 ORDER BY id DESC",
    )
    .bind(me.org_id)
    .fetch_all(&pool)
    .await?;
    let found = found.into_iter().map(|(id, at, config)| shown(id, at, &config));
    Ok(Json(found.collect()))
}

/// A saved state as the frontend compares two of them. Only named fields are copied, so the sealed
/// credentials of the state stay where they are.
fn shown(id: i64, at: DateTime<Utc>, config: &Value) -> Value {
    let rows = |key: &str| config[key].as_array().cloned().unwrap_or_default();
    let receivers: Vec<Value> = rows("contact_points")
        .iter()
        .map(|one| {
            json!({ "name": one["name"], "grafana_managed_receiver_configs": [{
                "uid": one["uid"], "name": one["name"], "type": one["kind"],
                "disableResolveMessage": one["disable_resolve"], "settings": one["settings"] }] })
        })
        .collect();
    let timings: Vec<Value> = rows("mute_timings")
        .iter()
        .map(|one| json!({ "name": one["name"], "time_intervals": one["intervals"] }))
        .collect();
    let files: serde_json::Map<String, Value> = rows("templates")
        .iter()
        .filter_map(|one| Some((one["name"].as_str()?.to_owned(), one["body"].clone())))
        .collect();
    json!({
        "id": id, "last_applied": at, "template_files": files,
        "alertmanager_config": {
            "route": config["policy"][0]["tree"], "receivers": receivers, "mute_time_intervals": timings,
        },
    })
}

async fn activate(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<(StatusCode, Json<Value>), Error> {
    restore(&pool, &me, id).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "message": "configuration activated" })),
    ))
}
