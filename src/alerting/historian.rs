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
    Router::new()
        .route(&format!("{BASE}/notifications/queryalerts"), post(alerts))
        .route(&format!("{BASE}/notification/query"), post(query))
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
    let found: Option<Option<Value>> = sqlx::query_scalar("WITH seen AS (SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid WHERE r.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0) SELECT (SELECT jsonb_agg(x) FROM jsonb_array_elements(h.alerts) x WHERE $3 = 'Admin' OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen)) FROM notification_history h WHERE h.org_id = $1 AND h.id = $4 AND ($5::timestamptz IS NULL OR h.at >= $5) AND ($6::timestamptz IS NULL OR h.at <= $6) AND ($3 = 'Admin' OR NOT EXISTS (SELECT 1 FROM jsonb_array_elements(h.alerts) x WHERE NOT coalesce(split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen), false)))")
        .bind(me.org_id).bind(me.account_id).bind(&me.org_role).bind(id).bind(req.from).bind(req.to).fetch_optional(&pool).await?;
    let values = found.flatten().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    Ok(Json(
        json!({"alerts": values.into_iter().take(limit as usize).collect::<Vec<_>>() }),
    ))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Query {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: Option<i64>,
    status: Option<String>,
    outcome: Option<String>,
    receiver: Option<String>,
    #[serde(rename = "ruleUID")]
    rule_uid: Option<String>,
    group_labels: Option<Vec<Matcher>>,
    labels: Option<Vec<Matcher>>,
    #[serde(rename = "type")]
    kind: Option<String>,
    step: Option<i64>,
    group_by: Option<Value>,
}

#[derive(Deserialize)]
struct Matcher {
    label: String,
    #[serde(rename = "type")]
    operator: String,
    value: String,
}

type Row = (
    i64,
    DateTime<Utc>,
    String,
    String,
    String,
    Value,
    String,
    Option<Value>,
    Option<String>,
    Option<i64>,
    Option<bool>,
    Option<i64>,
);

async fn query(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(req): Json<Query>,
) -> Result<Json<Value>, Error> {
    apis::within(&me, &namespace)?;
    let limit = req.limit.unwrap_or(100);
    let kind = req.kind.as_deref().unwrap_or("entries");
    if !(1..=1000).contains(&limit)
        || matches!((req.from, req.to), (Some(a), Some(b)) if a > b)
        || !["entries", "counts", "range_counts"].contains(&kind)
        || req
            .status
            .as_deref()
            .is_some_and(|s| !["firing", "resolved"].contains(&s))
        || req
            .outcome
            .as_deref()
            .is_some_and(|s| !["success", "error"].contains(&s))
        || req.group_by.is_some()
        || req.step.is_some_and(|s| s <= 0 || s > 86400)
    {
        return Err(INVALID);
    }
    let compile = |items: Option<Vec<Matcher>>| -> Result<Vec<super::routing::Matcher>, Error> {
        items
            .unwrap_or_default()
            .into_iter()
            .map(|m| super::routing::Matcher::new(&m.label, &m.operator, &m.value).ok_or(INVALID))
            .collect()
    };
    let group_matchers = compile(req.group_labels)?;
    let label_matchers = compile(req.labels)?;
    let rows: Vec<Row> = sqlx::query_as("WITH seen AS (SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid WHERE r.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0) SELECT h.id, h.at, h.receiver, COALESCE(h.integration_kind, c.kind, ''), h.status, a.alerts, h.error, h.group_labels, h.group_key, h.duration_ns, h.retry, h.integration_index FROM notification_history h LEFT JOIN contact_point c ON c.org_id = h.org_id AND c.uid = h.integration CROSS JOIN LATERAL (SELECT jsonb_agg(x) AS alerts FROM jsonb_array_elements(h.alerts) x WHERE ($3 = 'Admin' OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen)) AND ($8::text IS NULL OR split_part(x ->> 'url', '/alerting/rules/', 2) = $8)) a WHERE h.org_id = $1 AND ($4::timestamptz IS NULL OR h.at >= $4) AND ($5::timestamptz IS NULL OR h.at <= $5) AND a.alerts IS NOT NULL AND ($6::text IS NULL OR h.receiver = $6) AND ($7::text IS NULL OR h.status = $7) AND ($9::text IS NULL OR (h.error = '') = ($9 = 'success')) AND ($3 = 'Admin' OR NOT EXISTS (SELECT 1 FROM jsonb_array_elements(h.alerts) x WHERE NOT coalesce(split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen), false))) ORDER BY h.at DESC, h.id DESC LIMIT 10001")
        .bind(me.org_id).bind(me.account_id).bind(&me.org_role).bind(req.from).bind(req.to).bind(&req.receiver).bind(&req.status).bind(&req.rule_uid).bind(&req.outcome).fetch_all(&pool).await?;
    if rows.len() > 10000 {
        return Err(Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Notification history query exceeds 10000 attempts; narrow the time range",
        ));
    }
    if kind == "entries"
        && rows
            .iter()
            .any(|row| row.7.is_none() || row.8.is_none() || row.9.is_none() || row.10.is_none() || row.11.is_none())
    {
        return Err(Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Older notification attempts lack delivery metadata; narrow the time range",
        ));
    }
    if !group_matchers.is_empty() && rows.iter().any(|row| row.7.is_none()) {
        return Err(Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Older notification attempts do not contain group labels",
        ));
    }
    let mut entries = Vec::new();
    let mut buckets = std::collections::BTreeMap::<i64, i64>::new();
    let mut count = 0;
    for (
        id,
        at,
        receiver,
        integration,
        status,
        alerts,
        error,
        group_labels,
        group_key,
        duration,
        retry,
        integration_index,
    ) in rows
    {
        let visible = alerts.as_array().ok_or(INVALID)?;
        let labels: super::routing::Labels =
            serde_json::from_value(group_labels.clone().unwrap_or(json!({}))).map_err(|_| INVALID)?;
        if !group_matchers.iter().all(|m| m.accepts(&labels)) {
            continue;
        }
        if !label_matchers.is_empty()
            && !visible.iter().any(|a| {
                serde_json::from_value(a["labels"].clone())
                    .ok()
                    .is_some_and(|labels| label_matchers.iter().all(|m| m.accepts(&labels)))
            })
        {
            continue;
        }
        count += 1;
        if kind == "range_counts" {
            let step = req.step.unwrap_or(60);
            *buckets.entry(at.timestamp().div_euclid(step) * step).or_default() += 1;
        }
        if kind == "entries" && entries.len() < limit as usize {
            let rules: Vec<&str> = visible
                .iter()
                .filter_map(|a| a["url"].as_str()?.split_once("/alerting/rules/").map(|(_, uid)| uid))
                .collect();
            let outcome = if error.is_empty() { "success" } else { "error" };
            let error = if error.is_empty() || me.require_editor().is_ok() {
                error
            } else {
                "It did not arrive".into()
            };
            let pipeline_time = at - chrono::Duration::nanoseconds(duration.unwrap_or_default());
            entries.push(json!({"uuid":id.to_string(),"timestamp":at,"pipelineTime":pipeline_time,"integrationIndex":integration_index,"receiver":receiver,"integration":integration,"status":status,"outcome":outcome,"error":error,"alertCount":visible.len(),"alerts":[],"ruleUIDs":rules,"groupLabels":group_labels,"groupKey":group_key,"duration":duration,"retry":retry}));
        }
    }
    let counts = match kind {
        "counts" => vec![json!({"count": count, "values": []})],
        "range_counts" => vec![
            json!({"count": count, "values": buckets.into_iter().map(|(timestamp,count)| json!({"timestamp":timestamp,"count":count})).collect::<Vec<_>>()}),
        ],
        _ => vec![],
    };
    Ok(Json(json!({"entries":entries,"counts":counts})))
}
