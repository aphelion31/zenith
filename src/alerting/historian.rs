//! Read delivery attempts visible to the caller.
use crate::{AppState, apis, error::Error, session::Session};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

const INVALID: Error = Error::new(StatusCode::BAD_REQUEST, "Unsupported notification history query");
const BASE: &str = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/{namespace}";

pub fn router() -> Router<AppState> {
    Router::new().route(&format!("{BASE}/notifications/queryalerts"), post(alerts))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    uuid: String,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

async fn alerts(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(req): Json<Request>,
) -> Result<Json<Value>, Error> {
    apis::within(&me, &namespace)?;
    let id: i64 = req.uuid.parse().map_err(|_| INVALID)?;
    let limit = req.limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) || matches!((req.from, req.to), (Some(a), Some(b)) if a > b) {
        return Err(INVALID);
    }
    let found: Option<Option<Value>> = sqlx::query_scalar("WITH seen AS (SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid WHERE r.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0) SELECT (SELECT jsonb_agg(x) FROM jsonb_array_elements(h.alerts) x WHERE $3 = 'Admin' OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen)) FROM notification_history h WHERE h.org_id = $1 AND h.id = $4 AND ($5::timestamptz IS NULL OR h.at >= $5) AND ($6::timestamptz IS NULL OR h.at <= $6)")
        .bind(me.org_id).bind(me.account_id).bind(&me.org_role).bind(id).bind(req.from).bind(req.to).fetch_optional(&pool).await?;
    let values = found.flatten().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    Ok(Json(
        json!({"alerts": values.into_iter().take(limit as usize).collect::<Vec<_>>() }),
    ))
}
