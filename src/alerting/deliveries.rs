//! What was sent to the contact points, and whether it arrived.
//! Dependencies: notification, session. Main functions: record, router.
//! Side effects: writes and prunes notification_history.

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    loki,
    notification::{Notification, Status},
    settings::Settings,
};
use crate::{AppState, error::Error, session::Session};

/// The most entries one request lists.
pub const LIMIT: i64 = 200;

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v1/notifications/history", get(list))
}

/// Stores one attempt and drops the entries that are too old. A contact point that is gone, or that
/// does not want to hear of resolved alerts, was sent nothing, so nothing is stored for it.
pub struct Attempt<'a> {
    pub group_key: &'a str,
    pub duration_ns: i64,
    pub retry: bool,
}

pub async fn record(
    pool: &PgPool,
    org_id: i64,
    integration: &str,
    note: &Notification,
    now: DateTime<Utc>,
    error: &str,
    attempt: Attempt<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error, group_labels, group_key, duration_ns, retry, integration_index, integration_kind)
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
             (SELECT count(*) FROM contact_point prior WHERE prior.org_id = contact_point.org_id AND prior.name = contact_point.name AND prior.id < contact_point.id), contact_point.kind
         FROM contact_point
         WHERE org_id = $1 AND uid = $4 AND NOT (disable_resolve AND $5 = 'resolved')
         AND NOT EXISTS (SELECT 1 FROM server_setting
             WHERE key = 'unified_alerting.notification_history.enabled' AND value = 'false')",
    )
    .bind(org_id)
    .bind(now)
    .bind(&note.receiver)
    .bind(integration)
    .bind(if note.status == Status::Firing {
        "firing"
    } else {
        "resolved"
    })
    .bind(sqlx::types::Json(&note.alerts))
    .bind(error)
    .bind(sqlx::types::Json(&note.group_labels))
    .bind(attempt.group_key)
    .bind(attempt.duration_ns)
    .bind(attempt.retry)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM notification_history WHERE at < $1 - interval '30 days'")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sends one attempt to the Loki of the notification history, when one is configured.
pub async fn push(
    pool: &PgPool,
    org_id: i64,
    integration: &str,
    note: &Notification,
    now: DateTime<Utc>,
    error: &str,
) -> Result<(), String> {
    const PREFIX: &str = "unified_alerting.notification_history";
    let settings = Settings::load(pool).await.map_err(|error| error.to_string())?;
    let off = settings.is("unified_alerting.notification_history.enabled", "false");
    if off
        || settings
            .text("unified_alerting.notification_history.loki_remote_url")
            .is_empty()
    {
        return Ok(());
    }
    let line = json!({
        "schemaVersion": 1, "receiver": note.receiver, "integration": integration,
        "status": note.status, "groupLabels": note.group_labels, "alerts": note.alerts, "error": error,
    });
    let stream = json!({ "from": "notify-history", "orgID": org_id.to_string() });
    let at = now.timestamp_nanos_opt().unwrap_or_default();
    loki::push_stream(&settings, PREFIX, &stream, &[(at, line)]).await
}

/// Newest first. `receiver`, `outcome` (`sent` or `failed`) and `rule` narrow the list. Only the alerts of
/// rules in folders the caller may see are listed, admins also see those of deleted rules.
pub async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    let one = |name: &str| {
        let found = params.iter().find(|(key, value)| key == name && !value.is_empty());
        found.map(|(_, value)| value.as_str())
    };
    type Row = (DateTime<Utc>, String, String, Value, String);
    let rows: Vec<Row> = sqlx::query_as(
        "WITH seen AS (
             SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
             WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')
         )
         SELECT h.at, h.receiver, h.status, a.alerts, h.error
         FROM notification_history h
         CROSS JOIN LATERAL (
             SELECT jsonb_agg(x) AS alerts FROM jsonb_array_elements(h.alerts) x
             WHERE ($3 = 'Admin' OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen))
               AND ($7::text IS NULL OR split_part(x ->> 'url', '/alerting/rules/', 2) = $7)
         ) a
         WHERE h.org_id = $1 AND a.alerts IS NOT NULL
         AND ($4::text IS NULL OR h.receiver = $4)
         AND ($5::text IS NULL OR (h.error = '') = ($5 = 'sent'))
         ORDER BY h.at DESC, h.id DESC LIMIT $6",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(one("receiver"))
    .bind(one("outcome"))
    .bind(LIMIT)
    .bind(one("rule"))
    .fetch_all(&pool)
    .await?;
    // What a contact point answered can name its address, which is for those who may edit it.
    let editor = me.require_editor().is_ok();
    let entry = |(at, receiver, status, alerts, error): Row| {
        let error = match error {
            error if error.is_empty() || editor => error,
            _ => "It did not arrive".into(),
        };
        json!({ "at": at, "receiver": receiver, "status": status, "alerts": alerts, "error": error })
    };
    Ok(Json(rows.into_iter().map(entry).collect()))
}
