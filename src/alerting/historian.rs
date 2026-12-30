//! Read delivery attempts visible to the caller.
use crate::{AppState, apis, error::Error, session::Session};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt as _;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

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
    let found: Option<Option<Value>> = sqlx::query_scalar("WITH seen AS (SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')) SELECT (SELECT jsonb_agg(x) FROM jsonb_array_elements(h.alerts) x WHERE ($3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY['alert.rules:read'])) OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen)) FROM notification_history h WHERE h.org_id = $1 AND h.id = $4 AND ($5::timestamptz IS NULL OR h.at >= $5) AND ($6::timestamptz IS NULL OR h.at <= $6) AND (($3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY['alert.rules:read'])) OR NOT EXISTS (SELECT 1 FROM jsonb_array_elements(h.alerts) x WHERE NOT coalesce(split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen), false)))")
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
    group_by: Option<GroupBy>,
}

/// What counts are told apart by.
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct GroupBy {
    receiver: bool,
    integration: bool,
    integration_index: bool,
    status: bool,
    outcome: bool,
    error: bool,
    #[serde(rename = "ruleUID")]
    rule_uid: bool,
}

/// The most groups and points of time one answer holds. Attempts themselves are not limited.
const MOST_POINTS: usize = 11_000;

/// The labels of a group, its count, and the count in each step of time.
type Group = (Map<String, Value>, i64, BTreeMap<i64, i64>);

/// Counted attempts of each group, with those of each step of time for `range_counts`.
#[derive(Default)]
struct Tally {
    groups: BTreeMap<String, Group>,
    points: usize,
}

impl Tally {
    fn add(&mut self, labels: Map<String, Value>, step: Option<i64>) -> Result<(), Error> {
        let key = Value::Object(labels.clone()).to_string();
        let points = &mut self.points;
        let group = self.groups.entry(key).or_insert_with(|| {
            *points += 1;
            (labels, 0, BTreeMap::new())
        });
        group.1 += 1;
        if let Some(step) = step {
            *group.2.entry(step).or_insert_with(|| {
                *points += 1;
                0
            }) += 1;
        }
        if self.points > MOST_POINTS {
            return Err(Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "The counts have too many groups or steps, narrow the time range or group by less",
            ));
        }
        Ok(())
    }

    /// The largest first, at most `most` of them.
    fn counts(self, most: Option<usize>) -> Vec<Value> {
        let mut groups: Vec<_> = self.groups.into_values().collect();
        // The sort is stable, so equal counts stay in the order of their labels.
        groups.sort_by_key(|group| std::cmp::Reverse(group.1));
        groups.truncate(most.unwrap_or(usize::MAX));
        groups
            .into_iter()
            .map(|(mut labels, count, steps)| {
                let values: Vec<Value> = steps
                    .into_iter()
                    .map(|(timestamp, count)| json!({ "timestamp": timestamp, "count": count }))
                    .collect();
                labels.insert("count".into(), count.into());
                labels.insert("values".into(), values.into());
                Value::Object(labels)
            })
            .collect()
    }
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
    let mut rows = sqlx::query_as::<_, Row>("WITH seen AS (SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')) SELECT h.id, h.at, h.receiver, COALESCE(h.integration_kind, c.kind, ''), h.status, a.alerts, h.error, h.group_labels, h.group_key, h.duration_ns, h.retry, h.integration_index FROM notification_history h LEFT JOIN contact_point c ON c.org_id = h.org_id AND c.uid = h.integration CROSS JOIN LATERAL (SELECT jsonb_agg(x) AS alerts FROM jsonb_array_elements(h.alerts) x WHERE (($3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY['alert.rules:read'])) OR split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen)) AND ($8::text IS NULL OR split_part(x ->> 'url', '/alerting/rules/', 2) = $8)) a WHERE h.org_id = $1 AND ($4::timestamptz IS NULL OR h.at >= $4) AND ($5::timestamptz IS NULL OR h.at <= $5) AND a.alerts IS NOT NULL AND ($6::text IS NULL OR h.receiver = $6) AND ($7::text IS NULL OR h.status = $7) AND ($9::text IS NULL OR (h.error = '') = ($9 = 'success')) AND (($3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY['alert.rules:read'])) OR NOT EXISTS (SELECT 1 FROM jsonb_array_elements(h.alerts) x WHERE NOT coalesce(split_part(x ->> 'url', '/alerting/rules/', 2) IN (SELECT uid FROM seen), false))) ORDER BY h.at DESC, h.id DESC")
        .bind(me.org_id).bind(me.account_id).bind(&me.org_role).bind(req.from).bind(req.to).bind(&req.receiver).bind(&req.status).bind(&req.rule_uid).bind(&req.outcome).fetch(&pool);
    let by = req.group_by.unwrap_or_default();
    let step = (kind == "range_counts").then(|| req.step.unwrap_or(60));
    let editor = me.require_editor().is_ok();
    let mut entries = Vec::new();
    let mut tally = Tally::default();
    // One row at a time, so that any number of attempts takes the same memory.
    while let Some((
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
    )) = rows.try_next().await?
    {
        let visible = alerts.as_array().ok_or(INVALID)?;
        if !group_matchers.is_empty() && group_labels.is_none() {
            continue;
        }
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
        let rules: BTreeSet<&str> = visible
            .iter()
            .filter_map(|a| a["url"].as_str()?.split_once("/alerting/rules/").map(|(_, uid)| uid))
            .collect();
        let outcome = if error.is_empty() { "success" } else { "error" };
        // Grouping by the error shows no more of it than an entry does.
        let error = if error.is_empty() || editor {
            error
        } else {
            "It did not arrive".into()
        };
        if kind == "entries" {
            let pipeline_time = at - chrono::Duration::nanoseconds(duration.unwrap_or_default());
            entries.push(json!({"uuid":id.to_string(),"timestamp":at,"pipelineTime":pipeline_time,"integrationIndex":integration_index.unwrap_or_default(),"receiver":receiver,"integration":integration,"status":status,"outcome":outcome,"error":error,"alertCount":visible.len(),"alerts":[],"ruleUIDs":rules,"groupLabels":group_labels.unwrap_or(json!({})),"groupKey":group_key.unwrap_or_default(),"duration":duration.unwrap_or_default(),"retry":retry.unwrap_or_default()}));
            if entries.len() == limit as usize {
                break;
            }
            continue;
        }
        let mut group = Map::new();
        for (wanted, name, value) in [
            (by.receiver, "receiver", json!(receiver)),
            (by.integration, "integration", json!(integration)),
            (
                by.integration_index,
                "integrationIndex",
                json!(integration_index.unwrap_or_default()),
            ),
            (by.status, "status", json!(status)),
            (by.outcome, "outcome", json!(outcome)),
            (by.error, "error", json!(error)),
        ] {
            if wanted {
                group.insert(name.into(), value);
            }
        }
        let step = step.map(|step| at.timestamp().div_euclid(step) * step);
        if by.rule_uid {
            // An attempt counts once for each rule it carried.
            for uid in rules {
                let mut group = group.clone();
                group.insert("ruleUID".into(), uid.into());
                tally.add(group, step)?;
            }
        } else {
            tally.add(group, step)?;
        }
    }
    // As upstream, range counts are only cut off when they are per rule.
    let most = (kind == "counts" || by.rule_uid).then_some(limit as usize);
    let mut counts = if kind == "entries" {
        Vec::new()
    } else {
        tally.counts(most)
    };
    if counts.is_empty() && kind != "entries" {
        counts.push(json!({ "count": 0, "values": [] }));
    }
    Ok(Json(json!({"entries":entries,"counts":counts})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    #[sqlx::test]
    async fn attempts_are_counted_by_what_is_asked_beyond_ten_thousand(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(call(&pool, "GET", "/api/user", admin, None).await.0, 200);
        sqlx::query(
            "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
             SELECT 1, now(), CASE WHEN n = 0 THEN 'dba' ELSE 'ops' END, 'hook', 'firing', jsonb_build_array(jsonb_build_object('labels', jsonb_build_object())), ''
             FROM generate_series(0, 10001) n",
        )
        .execute(&pool)
        .await
        .unwrap();
        let path = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/default/notification/query";
        let asked = json!({ "type": "counts", "groupBy": { "receiver": true, "outcome": true } });
        let (status, found) = call(&pool, "POST", path, admin, Some(asked)).await;
        assert_eq!(status, 200, "{found}");
        assert_eq!(
            found["counts"],
            json!([{ "receiver": "ops", "outcome": "success", "count": 10001, "values": [] },
                { "receiver": "dba", "outcome": "success", "count": 1, "values": [] }]),
        );
        let (status, found) = call(&pool, "POST", path, admin, Some(json!({ "outcome": "error" }))).await;
        assert_eq!((status, &found["entries"]), (200, &json!([])), "{found}");
    }
}
