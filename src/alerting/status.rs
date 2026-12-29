//! What the rules are up to: their state and alerts, the alerts being notified, and the history.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Query as Params, State as Shared},
    http::StatusCode,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    inhibitions, loki,
    notifier::{self, Active, Group},
    policies,
    routing::{Labels, Matcher},
    rules::{Rule, seconds},
    settings::Settings,
    silences,
    state::State,
};
use crate::{AppState, error::Error, session::Session};

const DEFAULT_HISTORY: i64 = 5000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/prometheus/grafana/api/v1/rules", get(rules))
        .route("/api/prometheus/grafana/api/v1/alerts", get(alerts))
        .route("/api/alertmanager/grafana/api/v2/alerts", get(notified))
        .route("/api/alertmanager/grafana/api/v2/alerts/groups", get(notified_groups))
        .route("/api/v1/rules/history", get(history))
}

/// Query parameters, some of which can be repeated.
type Pairs = Params<Vec<(String, String)>>;

fn all<'a>(params: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    let found = params.iter().filter(|(key, value)| key == name && !value.is_empty());
    found.map(|(_, value)| value.as_str()).collect()
}

fn one<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    all(params, name).first().copied()
}

fn rule_matcher(text: &str) -> Option<Matcher> {
    if !text.trim_start().starts_with('{') {
        return Matcher::parse(text);
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        name: String,
        value: String,
        #[serde(default)]
        is_regex: bool,
        #[serde(default)]
        is_equal: bool,
    }
    let input: Input = serde_json::from_str(text).ok()?;
    if input.name.trim().is_empty() {
        return None;
    }
    let operator = match (input.is_equal, input.is_regex) {
        (true, false) => "=",
        (false, false) => "!=",
        (true, true) => "=~",
        (false, true) => "!~",
    };
    Matcher::new(&input.name, operator, &input.value)
}

#[derive(Deserialize)]
struct Instance {
    labels: Labels,
    state: State,
    value: Option<f64>,
    reason: String,
    queries: Value,
}

impl Instance {
    /// Why the alert has no value, in one word.
    fn trouble(&self) -> Option<&'static str> {
        match self.reason.as_str() {
            "" => None,
            "No data" => Some("NoData"),
            _ => Some("Error"),
        }
    }

    fn view(&self, rule: &Rule, folder: &str) -> Value {
        let (labels, annotations) = rule.texts(folder, &self.labels, &self.queries);
        let mut state = shown(self.state.name()).to_owned();
        if let Some(trouble) = self.trouble() {
            state = format!("{state} ({trouble})");
        }
        let since = self.state.since().and_then(|at| DateTime::from_timestamp(at, 0));
        json!({
            "labels": labels, "annotations": annotations, "state": state, "activeAt": since,
            "value": self.value.map_or_else(String::new, |value| value.to_string()),
        })
    }
}

/// The state names of the public API.
fn shown(state: &str) -> &str {
    if state == "Firing" { "Alerting" } else { state }
}

#[derive(sqlx::FromRow)]
struct Row {
    uid: String,
    folder_uid: String,
    folder: String,
    folder_path: String,
    /// The server leaves the `grafana_folder` label out.
    #[sqlx(default)]
    off_label: bool,
    rule_group: String,
    interval_seconds: i32,
    evaluated_at: Option<DateTime<Utc>>,
    error: String,
    took_seconds: f64,
    spec: sqlx::types::Json<Rule>,
    instances: sqlx::types::Json<Vec<Instance>>,
}

/// The rules in the folders the caller may see.
async fn load(pool: &PgPool, me: &Session) -> Result<Vec<Row>, sqlx::Error> {
    let settings = Settings::load(pool).await?;
    let mut rows: Vec<Row> = sqlx::query_as(
        "SELECT r.uid, r.folder_uid, f.title AS folder,
             (WITH RECURSIVE up AS (
                 SELECT g.parent_id, g.title AS path FROM folder g WHERE g.id = f.id
                 UNION ALL SELECT p.parent_id, p.title || '/' || up.path FROM folder p JOIN up ON p.id = up.parent_id
             ) SELECT path FROM up WHERE parent_id IS NULL) AS folder_path,
             r.rule_group, r.interval_seconds, r.evaluated_at,
             r.error, r.took_seconds, r.spec,
             coalesce((SELECT jsonb_agg(to_jsonb(i) ORDER BY i.key) FROM alert_instance i
                 WHERE i.org_id = r.org_id AND i.rule_uid = r.uid), '[]') AS instances
         FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')
         ORDER BY (
             WITH RECURSIVE up AS (
                 SELECT g.parent_id, g.title AS path FROM folder g WHERE g.id = f.id
                 UNION ALL SELECT p.parent_id, p.title || '/' || up.path FROM folder p JOIN up ON p.id = up.parent_id
             ) SELECT path FROM up WHERE parent_id IS NULL
         ), f.uid, r.rule_group, r.position, r.title",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    for row in &mut rows {
        if settings.folder_label(&row.folder).is_empty() {
            row.off_label = true;
        }
    }
    Ok(rows)
}

impl Row {
    /// What goes into the `grafana_folder` label.
    fn folder_label(&self) -> &str {
        if self.off_label { "" } else { &self.folder }
    }

    /// `firing` beats `pending` beats `inactive`. A recording rule raises no alerts.
    fn state(&self) -> &'static str {
        if self.spec.record.is_some() {
            return "recording";
        }
        let any = |test: fn(&State) -> bool| self.instances.iter().any(|one| test(&one.state));
        if any(|state| state.fired().is_some()) {
            "firing"
        } else if any(|state| matches!(state, State::Pending { .. })) {
            "pending"
        } else {
            "inactive"
        }
    }

    fn health(&self) -> &'static str {
        if self.evaluated_at.is_none() {
            "unknown"
        } else if !self.error.is_empty() {
            "error"
        } else if self.instances.iter().any(|one| one.trouble() == Some("NoData")) {
            "nodata"
        } else {
            "ok"
        }
    }

    fn view(&self) -> Value {
        let rule = &self.spec.0;
        let state = rule.record.is_none().then(|| self.state());
        let kind = if rule.record.is_some() { "recording" } else { "alerting" };
        let mut totals = BTreeMap::new();
        for one in self.instances.iter() {
            *totals.entry(shown(one.state.name()).to_lowercase()).or_insert(0) += 1;
        }
        let alerts: Vec<Value> = self
            .instances
            .iter()
            .map(|one| one.view(rule, self.folder_label()))
            .collect();
        json!({
            "uid": self.uid, "name": rule.title, "folderUid": self.folder_uid, "type": kind,
            "state": state, "health": self.health(), "lastError": self.error,
            "query": json!(rule.data).to_string(), "isPaused": rule.is_paused,
            "duration": seconds(&rule.pending), "keepFiringFor": seconds(&rule.keep_firing),
            "labels": rule.labels, "annotations": rule.annotations,
            "lastEvaluation": self.evaluated_at, "evaluationTime": self.took_seconds, "alerts": alerts, "totals": totals,
        })
    }

    fn wanted(&self, params: &[(String, String)]) -> bool {
        let among = |name: &str, value: &str| {
            let wanted = all(params, name);
            wanted.is_empty() || wanted.contains(&value)
        };
        let noted = |param: &str, annotation: &str| {
            let has = self.spec.annotations.get(annotation).map(String::as_str);
            one(params, param).is_none_or(|wanted| has == Some(wanted))
        };
        let search = |param: &str, value: &str| {
            one(params, param).is_none_or(|wanted| value.to_lowercase().contains(&wanted.to_lowercase()))
        };
        let kind = if self.spec.record.is_some() {
            "recording"
        } else {
            "alerting"
        };
        let sources = all(params, "datasource_uid");
        among("folder_uid", &self.folder_uid)
            && among("rule_group", &self.rule_group)
            && among("rule_uid", &self.uid)
            && among("rule_name", &self.spec.title)
            && among("state", self.state())
            && among("rule_type", kind)
            && among("health", self.health())
            && one(params, "receiver_name").is_none_or(|wanted| {
                self.spec
                    .notification_settings
                    .as_ref()
                    .is_some_and(|settings| settings.receiver == wanted)
            })
            && (sources.is_empty()
                || self
                    .spec
                    .data
                    .iter()
                    .any(|query| sources.contains(&query.datasource_uid.as_str())))
            && search("search.rule_name", &self.spec.title)
            && search("search.rule_group", &self.rule_group)
            && search("search.folder", &self.folder_path)
            && noted("dashboard_uid", "__dashboardUid__")
            && noted("panel_id", "__panelId__")
    }
}

/// Rules with their state, by group.
pub async fn rules(me: Session, Shared(pool): Shared<PgPool>, Params(params): Pairs) -> Result<Json<Value>, Error> {
    if one(&params, "metadata_only") == Some("true")
        && (!all(&params, "state").is_empty() || !all(&params, "health").is_empty())
    {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Metadata cannot be combined with state or health filters",
        ));
    }
    let mut rows = load(&pool, &me).await?;
    let matchers: Option<Vec<Matcher>> = all(&params, "rule_matcher").into_iter().map(rule_matcher).collect();
    let matchers = matchers.ok_or_else(|| Error::new(StatusCode::BAD_REQUEST, "A rule matcher is invalid"))?;
    let instance_matchers: Option<Vec<Matcher>> = all(&params, "matcher").into_iter().map(rule_matcher).collect();
    let instance_matchers =
        instance_matchers.ok_or_else(|| Error::new(StatusCode::BAD_REQUEST, "An alert matcher is invalid"))?;
    rows.retain(|row| row.wanted(&params) && matchers.iter().all(|matcher| matcher.accepts(&row.spec.labels)));
    let limit = |name| one(&params, name).and_then(|v| v.parse::<usize>().ok());
    let group_limit = limit("group_limit")
        .or_else(|| limit("max_groups"))
        .unwrap_or(usize::MAX);
    let rule_limit = limit("rule_limit").unwrap_or(usize::MAX);
    if group_limit == 0 || rule_limit == 0 {
        return Ok(Json(json!({ "status": "success", "data": { "groups": [] } })));
    }
    let alert_limit = if one(&params, "exclude_alerts") == Some("true") {
        0
    } else {
        limit("limit_alerts").unwrap_or(usize::MAX)
    };
    let cursor = one(&params, "group_next_token")
        .and_then(|token| URL_SAFE.decode(token).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let mut totals: BTreeMap<&str, u32> = BTreeMap::new();
    let mut groups = Vec::new();
    let mut next = None;
    let mut count = 0;
    let mut seeking = cursor.is_some();
    for group in rows.chunk_by(|a, b| (&a.folder_uid, &a.rule_group) == (&b.folder_uid, &b.rule_group)) {
        let key = format!("{}/{}", group[0].folder_uid, group[0].rule_group);
        if seeking {
            if cursor.as_deref() != Some(key.as_str()) {
                continue;
            }
            seeking = false;
        }
        if groups.len() >= group_limit || count >= rule_limit {
            next = Some(URL_SAFE.encode(key));
            break;
        }
        count += group.len();
        for row in group {
            *totals.entry(row.state()).or_default() += 1;
        }
        let views: Vec<Value> = group
            .iter()
            .map(|row| {
                let mut value = row.view();
                let mut filtered_totals: BTreeMap<String, u32> = BTreeMap::new();
                if let Some(alerts) = value["alerts"].as_array_mut() {
                    if !instance_matchers.is_empty() {
                        alerts.retain(|alert| {
                            let labels = serde_json::from_value::<Labels>(alert["labels"].clone()).unwrap_or_default();
                            instance_matchers.iter().all(|matcher| matcher.accepts(&labels))
                        });
                    }
                    for alert in alerts.iter() {
                        if let Some(state) = alert["state"].as_str() {
                            *filtered_totals.entry(state.to_lowercase()).or_default() += 1;
                        }
                    }
                    alerts.truncate(alert_limit);
                }
                value["totalsFiltered"] = json!(filtered_totals);
                value
            })
            .collect();
        groups.push(json!({
            "name": group[0].rule_group, "file": group[0].folder, "folderUid": group[0].folder_uid,
            "interval": group[0].interval_seconds,
            "evaluationTime": group.iter().map(|row| row.took_seconds).sum::<f64>(),
            "lastEvaluation": group.iter().filter_map(|row| row.evaluated_at).max(),
            "rules": views,
        }));
    }
    let mut data = json!({ "groups": groups });
    if group_limit == usize::MAX && rule_limit == usize::MAX {
        data["totals"] = json!(totals);
    }
    if let Some(next) = next {
        data["groupNextToken"] = json!(next);
    }
    Ok(Json(json!({ "status": "success", "data": data })))
}

/// Every alert that is pending or fires.
async fn alerts(me: Session, Shared(pool): Shared<PgPool>) -> Result<Json<Value>, Error> {
    let rows = load(&pool, &me).await?;
    let found: Vec<Value> = rows
        .iter()
        .flat_map(|row| row.instances.iter().map(move |one| (row, one)))
        .filter(|(_, one)| one.state != State::Normal)
        .map(|(row, one)| one.view(&row.spec, row.folder_label()))
        .collect();
    Ok(Json(json!({ "status": "success", "data": { "alerts": found } })))
}

/// The alerts that fire now, with the silences that hold them back, narrowed by the parameters
/// `filter` (matchers like `team="db"`), `active` and `silenced`.
async fn firing(pool: &PgPool, me: &Session, params: &[(String, String)]) -> Result<Vec<Active>, Error> {
    let broken = Error::new(
        StatusCode::BAD_REQUEST,
        "A filter looks like team=\"db\", with =, !=, =~ or !~",
    );
    let matchers: Option<Vec<Matcher>> = all(params, "filter").into_iter().map(Matcher::parse).collect();
    let matchers = matchers.ok_or(broken)?;
    let mut alerts = notifier::active(pool, Some(me))
        .await?
        .remove(&me.org_id)
        .unwrap_or_default();
    silences::apply(pool, me.org_id, Utc::now(), &mut alerts).await?;
    inhibitions::apply(pool, me.org_id, &mut alerts).await?;
    alerts.retain(|one| {
        let kind = if one.silences.is_empty() { "active" } else { "silenced" };
        self::one(params, kind) != Some("false") && matchers.iter().all(|matcher| matcher.accepts(&one.alert.labels))
    });
    Ok(alerts)
}

/// The groups those alerts are sent in.
async fn grouped<'a>(pool: &PgPool, me: &Session, alerts: &'a [Active]) -> Result<Vec<Group<'a>>, Error> {
    let tree = policies::load(pool, me.org_id).await?;
    let tree = tree
        .compile()
        .map_err(|problem| Error::new(StatusCode::INTERNAL_SERVER_ERROR, problem))?;
    let named = policies::compiled(pool, me.org_id).await?;
    // One group per contact point here, however many integrations it has.
    let groups = notifier::grouped(alerts, &tree, &named, |receiver| vec![receiver.to_owned()], |_| false);
    Ok(groups.into_values().collect())
}

fn notified_view(one: &Active, groups: &[Group]) -> Value {
    let alert = &one.alert;
    let mut receivers: Vec<&str> = groups
        .iter()
        .filter(|group| group.alerts.contains_key(alert.fingerprint.as_str()))
        .map(|group| group.receiver.as_str())
        .collect();
    receivers.sort_unstable();
    receivers.dedup();
    json!({
        "labels": alert.labels, "annotations": alert.annotations, "fingerprint": alert.fingerprint,
        "startsAt": alert.starts_at, "updatedAt": alert.starts_at, "endsAt": Value::Null, "generatorURL": alert.url,
        "receivers": receivers.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "status": {
            "state": if one.silences.is_empty() && one.inhibitions.is_empty() { "active" } else { "suppressed" },
            "silencedBy": one.silences, "inhibitedBy": one.inhibitions,
        },
    })
}

pub async fn notified(
    me: Session,
    Shared(pool): Shared<PgPool>,
    Params(params): Pairs,
) -> Result<Json<Vec<Value>>, Error> {
    let alerts = firing(&pool, &me, &params).await?;
    let groups = grouped(&pool, &me, &alerts).await?;
    Ok(Json(alerts.iter().map(|one| notified_view(one, &groups)).collect()))
}

pub async fn notified_groups(
    me: Session,
    Shared(pool): Shared<PgPool>,
    Params(params): Pairs,
) -> Result<Json<Vec<Value>>, Error> {
    let alerts = firing(&pool, &me, &params).await?;
    let groups = grouped(&pool, &me, &alerts).await?;
    let view = |group: &Group| {
        let alerts: Vec<Value> = group.alerts.values().map(|one| notified_view(one, &groups)).collect();
        json!({ "labels": group.labels, "receiver": { "name": group.receiver }, "alerts": alerts })
    };
    Ok(Json(groups.iter().map(view).collect()))
}

/// Changes of state, newest first, as a table of time, change and labels. Times are Unix seconds.
pub async fn history(me: Session, Shared(pool): Shared<PgPool>, Params(params): Pairs) -> Result<Json<Value>, Error> {
    let number = |name: &str| one(&params, name).and_then(|value| value.parse::<f64>().ok());
    let labels: Map<String, Value> = params
        .iter()
        .filter_map(|(name, value)| Some((name.strip_prefix("labels_")?.to_owned(), json!(value))))
        .collect();
    let limit = number("limit").map_or(DEFAULT_HISTORY, |limit| (limit as i64).clamp(1, DEFAULT_HISTORY));
    let settings = Settings::load(&pool).await?;
    if loki::reads(&settings) {
        let wanted = loki::Wanted {
            from: number("from"),
            to: number("to"),
            rule: one(&params, "ruleUID"),
            dashboard: one(&params, "dashboardUID"),
            panel: one(&params, "panelID"),
            previous: one(&params, "previous"),
            current: one(&params, "current"),
            labels,
            limit,
        };
        let rows = loki::read(&pool, &settings, &me, &wanted).await.map_err(|error| {
            tracing::warn!(%error, "state history could not be read from Loki");
            Error::new(StatusCode::BAD_GATEWAY, "The history could not be read from Loki")
        })?;
        return Ok(history_table(rows));
    }
    // Without its rule nobody knows whose folder an entry was in, so only admins still see it.
    let rows: Vec<(DateTime<Utc>, Value, Value)> = sqlx::query_as(
        "SELECT h.at, h.labels, jsonb_build_object('schemaVersion', 1,
             'previous', replace(h.previous, 'Firing', 'Alerting'),
             'current', replace(h.current, 'Firing', 'Alerting'),
             'value', h.value, 'error', nullif(h.reason, ''), 'labels', h.labels,
             'ruleUID', h.rule_uid, 'ruleTitle', r.title, 'condition', r.spec ->> 'condition',
             'dashboardUID', r.spec -> 'annotations' ->> '__dashboardUid__',
             'panelID', r.spec -> 'annotations' ->> '__panelId__')
         FROM alert_history h
         LEFT JOIN alert_rule r ON r.org_id = h.org_id AND r.uid = h.rule_uid
         LEFT JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE h.org_id = $1
         AND CASE WHEN f.id IS NULL THEN $3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY['alert.rules:read']) ELSE may_rules(f.id, $2, $3, 'alert.rules:read') END
         AND ($4::float8 IS NULL OR h.at >= to_timestamp($4)) AND ($5::float8 IS NULL OR h.at <= to_timestamp($5))
         AND ($6::text IS NULL OR h.rule_uid = $6)
         AND ($7::text IS NULL OR r.spec -> 'annotations' ->> '__dashboardUid__' = $7)
         AND ($8::text IS NULL OR r.spec -> 'annotations' ->> '__panelId__' = $8)
         AND ($9::text IS NULL OR replace(h.previous, 'Firing', 'Alerting') = $9)
         AND ($10::text IS NULL OR replace(h.current, 'Firing', 'Alerting') = $10)
         AND h.labels @> $11
         ORDER BY h.at DESC, h.id DESC LIMIT $12",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(number("from"))
    .bind(number("to"))
    .bind(one(&params, "ruleUID"))
    .bind(one(&params, "dashboardUID"))
    .bind(one(&params, "panelID"))
    .bind(one(&params, "previous"))
    .bind(one(&params, "current"))
    .bind(Value::Object(labels))
    .bind(limit)
    .fetch_all(&pool)
    .await?;
    Ok(history_table(rows))
}

/// Time, line and labels as the columns of a table.
pub(super) fn history_table(rows: Vec<(DateTime<Utc>, Value, Value)>) -> Json<Value> {
    let (mut times, mut series, mut lines) = (Vec::new(), Vec::new(), Vec::new());
    for (at, labels, line) in rows {
        times.push(at.timestamp_millis());
        series.push(labels);
        lines.push(line);
    }
    Json(json!({
        "schema": { "name": "states", "fields": [
            { "name": "time", "type": "time" }, { "name": "line", "type": "other" }, { "name": "labels", "type": "other" },
        ] },
        "data": { "values": [times, lines, series] },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");
    const USER: Option<&str> = Some("user");
    const RULES: &str = "/api/prometheus/grafana/api/v1/rules";
    const ALERTS: &str = "/api/alertmanager/grafana/api/v2/alerts";
    const HISTORY: &str = "/api/v1/rules/history";

    async fn get(pool: &PgPool, path: &str, who: Option<&str>) -> Value {
        let (status, body) = call(pool, "GET", path, who, None).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn send(pool: &PgPool, method: &str, path: &str, body: Value) {
        let (status, reply) = call(pool, method, path, ADMIN, Some(body)).await;
        assert!((200..300).contains(&status), "{path}: {status} {reply}");
    }

    /// The rule `full` fires for host a and is calm for host b, `lag` was never evaluated.
    async fn setup(pool: &PgPool) {
        send(
            pool,
            "POST",
            "/api/folders",
            json!({ "uid": "infra", "title": "Infra" }),
        )
        .await;
        for (uid, title) in [("full", "Disk full"), ("lag", "Replica lag")] {
            let rule = json!({
                "uid": uid, "folderUID": "infra", "ruleGroup": "disk", "title": title, "condition": "C",
                "data": [{ "refId": "C" }], "noDataState": "OK", "execErrState": "OK", "for": "5m",
                "labels": { "team": "ops" }, "annotations": {
                    "summary": "{{ $labels.host }} is at {{ $values.B.Value }}", "__dashboardUid__": uid
                }
            });
            send(pool, "POST", "/api/v1/provisioning/alert-rules", rule).await;
        }
        for (host, state, value) in [
            ("a", json!({ "state": "Firing", "since": 1_798_092_000 }), 1.0),
            ("b", json!({ "state": "Normal" }), 0.0),
        ] {
            let labels = json!({ "host": host });
            sqlx::query(
                "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries)
                 SELECT org_id, uid, $1, $2, $3, $4, '', 0, $5 FROM alert_rule WHERE uid = 'full'",
            )
            .bind(host)
            .bind(&labels)
            .bind(state)
            .bind(value)
            .bind(json!({ "B": { "Labels": labels, "Value": 97 } }))
            .execute(pool)
            .await
            .unwrap();
        }
        for sql in [
            "UPDATE alert_rule SET evaluated_at = now() WHERE uid = 'full'",
            "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, value, reason)
             SELECT org_id, uid, to_timestamp(1798092000), '{\"host\": \"a\"}', 'Normal', 'Firing', 1, '' FROM alert_rule
             WHERE uid = 'full'",
            "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, value, reason)
             SELECT org_id, 'gone', to_timestamp(1798091000), '{}', 'Firing', 'Normal', 0, '' FROM alert_rule
             WHERE uid = 'full'",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
    }

    async fn hide(pool: &PgPool) {
        let items = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
        send(pool, "POST", "/api/folders/infra/permissions", items).await;
    }

    #[sqlx::test]
    async fn frontend_rule_list_limits_alerts_and_pages_groups(pool: PgPool) {
        setup(&pool).await;
        let rule = json!({
            "uid": "other", "folderUID": "infra", "ruleGroup": "memory", "title": "Memory",
            "condition": "C", "data": [{ "refId": "C" }], "for": "5m"
        });
        send(&pool, "POST", "/api/v1/provisioning/alert-rules", rule).await;
        let first = get(&pool, &format!("{RULES}?group_limit=1&limit_alerts=1"), USER).await;
        assert_eq!(first["data"]["groups"].as_array().unwrap().len(), 1);
        assert_eq!(
            first["data"]["groups"][0]["rules"][0]["alerts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let token = first["data"]["groupNextToken"].as_str().unwrap();
        assert!(first["data"].get("totals").is_none());
        let next = get(&pool, &format!("{RULES}?group_limit=1&group_next_token={token}"), USER).await;
        assert_eq!(next["data"]["groups"].as_array().unwrap().len(), 1);
        assert_ne!(first["data"]["groups"][0]["name"], next["data"]["groups"][0]["name"]);
        let by_rule = get(&pool, &format!("{RULES}?rule_limit=1"), USER).await;
        assert_eq!(by_rule["data"]["groups"][0]["rules"].as_array().unwrap().len(), 2);
        assert!(by_rule["data"]["groupNextToken"].is_string());
        assert!(by_rule["data"].get("totals").is_none());
        let excluded = get(&pool, &format!("{RULES}?exclude_alerts=true"), USER).await;
        assert!(
            excluded["data"]["groups"][0]["rules"][0]["alerts"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test]
    async fn frontend_rule_list_searches_names_and_filters_rule_type(pool: PgPool) {
        setup(&pool).await;
        let found = get(
            &pool,
            &format!("{RULES}?search.rule_name=replica&search.folder=INFRA&rule_type=alerting"),
            USER,
        )
        .await;
        let rules = found["data"]["groups"][0]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["name"], "Replica lag");
        let found = get(&pool, &format!("{RULES}?rule_type=recording"), USER).await;
        assert!(found["data"]["groups"].as_array().unwrap().is_empty());
    }

    #[sqlx::test]
    async fn frontend_rule_list_filters_health_and_datasource(pool: PgPool) {
        setup(&pool).await;
        let found = get(&pool, &format!("{RULES}?health=ok"), USER).await;
        let rules = found["data"]["groups"][0]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["name"], "Disk full");
        let found = get(&pool, &format!("{RULES}?datasource_uid=absent"), USER).await;
        assert!(found["data"]["groups"].as_array().unwrap().is_empty());
    }

    #[sqlx::test]
    async fn panel_counts_pending_instances_without_matchers(pool: PgPool) {
        setup(&pool).await;
        sqlx::query("UPDATE alert_instance SET state = $1 WHERE rule_uid = $2 AND labels ->> 'host' = $3")
            .bind(json!({"state": "Pending", "since": 1_798_092_000}))
            .bind("full")
            .bind("a")
            .execute(&pool)
            .await
            .unwrap();
        let found = get(&pool, &format!("{RULES}?limit_alerts=0"), USER).await;
        let rule = &found["data"]["groups"][0]["rules"][0];
        assert_eq!(rule["state"], "pending");
        assert_eq!(rule["totalsFiltered"]["pending"], 1);
        assert_eq!(rule["alerts"], json!([]));
        let found = get(&pool, RULES, USER).await;
        assert_eq!(found["data"]["groups"][0]["rules"][0]["alerts"][0]["state"], "Pending");
    }

    #[sqlx::test]
    async fn frontend_rule_list_filters_alert_instances(pool: PgPool) {
        setup(&pool).await;
        let query = "matcher=%7B%22name%22%3A%22host%22%2C%22value%22%3A%22a%22%2C%22isEqual%22%3Atrue%7D";
        let found = get(&pool, &format!("{RULES}?{query}&limit_alerts=0"), USER).await;
        let rule = &found["data"]["groups"][0]["rules"][0];
        assert_eq!(rule["alerts"], json!([]));
        assert_eq!(rule["totals"], json!({"alerting": 1, "normal": 1}));
        assert_eq!(rule["totalsFiltered"], json!({"alerting": 1}));
    }

    #[sqlx::test]
    async fn frontend_search_folder_matches_parent_path(pool: PgPool) {
        setup(&pool).await;
        send(
            &pool,
            "POST",
            "/api/folders",
            json!({"uid":"parent", "title":"Platform"}),
        )
        .await;
        send(
            &pool,
            "POST",
            "/api/folders",
            json!({"uid":"child", "title":"Database", "parentUid":"parent"}),
        )
        .await;
        let rule = json!({"uid":"nested", "folderUID":"child", "ruleGroup":"g", "title":"Nested", "condition":"A", "data":[{"refId":"A"}]});
        send(&pool, "POST", "/api/v1/provisioning/alert-rules", rule).await;
        let found = get(&pool, &format!("{RULES}?search.folder=Platform%2FDatabase"), USER).await;
        assert_eq!(found["data"]["groups"][0]["rules"][0]["uid"], "nested");
    }

    #[sqlx::test]
    async fn frontend_rule_list_filters_receiver(pool: PgPool) {
        setup(&pool).await;
        sqlx::query("UPDATE alert_rule SET spec = jsonb_set(spec, '{notification_settings}', $1) WHERE uid = $2")
            .bind(json!({"receiver": "webhook-a"}))
            .bind("full")
            .execute(&pool)
            .await
            .unwrap();
        let found = get(&pool, &format!("{RULES}?receiver_name=webhook-a"), USER).await;
        let rules = found["data"]["groups"][0]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["name"], "Disk full");
        let found = get(&pool, &format!("{RULES}?receiver_name=unknown"), USER).await;
        assert!(found["data"]["groups"].as_array().unwrap().is_empty());
    }

    #[sqlx::test]
    async fn frontend_rule_list_metadata_and_zero_limits(pool: PgPool) {
        setup(&pool).await;
        for query in ["metadata_only=true&state=firing", "metadata_only=true&health=ok"] {
            let (status, _) = call(&pool, "GET", &format!("{RULES}?{query}"), USER, None).await;
            assert_eq!(status, 400, "{query}");
        }
        for query in ["group_limit=0", "rule_limit=0"] {
            let found = get(&pool, &format!("{RULES}?{query}"), USER).await;
            assert!(found["data"]["groups"].as_array().unwrap().is_empty());
            assert!(found["data"].get("groupNextToken").is_none());
        }
    }

    #[sqlx::test]
    async fn frontend_rule_list_filters_rule_label_matchers(pool: PgPool) {
        setup(&pool).await;
        let found = get(&pool, &format!("{RULES}?rule_matcher=team%3D%22other%22"), USER).await;
        assert!(found["data"]["groups"].as_array().unwrap().is_empty());
        let found = get(&pool, &format!("{RULES}?rule_matcher=team%3D%22ops%22"), USER).await;
        assert_eq!(found["data"]["groups"][0]["rules"].as_array().unwrap().len(), 2);
        let query = "rule_matcher=%7B%22name%22%3A%22team%22%2C%22value%22%3A%22ops%22%2C%22isRegex%22%3Afalse%2C%22isEqual%22%3Atrue%7D";
        let found = get(&pool, &format!("{RULES}?{query}"), USER).await;
        assert_eq!(found["data"]["groups"][0]["rules"].as_array().unwrap().len(), 2);
    }

    #[sqlx::test]
    async fn rules_show_their_state_and_alerts(pool: PgPool) {
        setup(&pool).await;
        let found = get(&pool, RULES, USER).await;
        let group = &found["data"]["groups"][0];
        assert_eq!((&group["name"], &group["file"]), (&json!("disk"), &json!("Infra")));
        let (full, lag) = (&group["rules"][0], &group["rules"][1]);
        assert_eq!((&full["state"], &full["health"]), (&json!("firing"), &json!("ok")));
        assert_eq!((&lag["state"], &lag["health"]), (&json!("inactive"), &json!("unknown")));
        assert_eq!(full["totals"], json!({ "alerting": 1, "normal": 1 }));
        assert_eq!(full["alerts"][0]["state"], "Alerting");
        assert_eq!(full["alerts"][0]["annotations"]["summary"], "a is at 97");
        assert_eq!(full["alerts"][0]["labels"]["team"], "ops");
        assert_eq!(found["data"]["totals"], json!({ "firing": 1, "inactive": 1 }));

        for (query, names) in [
            ("state=firing", vec!["Disk full"]),
            ("state=firing&state=inactive", vec!["Disk full", "Replica lag"]),
            ("dashboard_uid=lag", vec!["Replica lag"]),
            ("rule_group=other", vec![]),
        ] {
            let found = get(&pool, &format!("{RULES}?{query}"), USER).await;
            let rules = found["data"]["groups"][0]["rules"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let titles: Vec<&str> = rules.iter().filter_map(|rule| rule["name"].as_str()).collect();
            assert_eq!(titles, names, "{query}");
        }
        let alerts = get(&pool, "/api/prometheus/grafana/api/v1/alerts", USER).await;
        assert_eq!(alerts["data"]["alerts"].as_array().unwrap().len(), 1);

        hide(&pool).await;
        assert_eq!(get(&pool, RULES, USER).await["data"]["groups"], json!([]));
    }

    #[sqlx::test]
    async fn firing_alerts_show_their_silence_and_contact_point(pool: PgPool) {
        setup(&pool).await;
        let found = get(&pool, ALERTS, USER).await;
        assert_eq!(found[0]["status"]["state"], "active");
        assert_eq!(found[0]["receivers"], json!([{ "name": "empty" }]));
        let groups = get(&pool, &format!("{ALERTS}/groups"), USER).await;
        assert_eq!(
            groups[0]["labels"],
            json!({ "alertname": "Disk full", "grafana_folder": "Infra" })
        );
        assert_eq!(groups[0]["alerts"][0]["fingerprint"], found[0]["fingerprint"]);

        let silence = json!({
            "matchers": [{ "name": "host", "value": "a", "isRegex": false }], "comment": "busy",
            "startsAt": "2026-01-01T00:00:00Z", "endsAt": "2999-01-01T00:00:00Z"
        });
        send(&pool, "POST", "/api/alertmanager/grafana/api/v2/silences", silence).await;
        let found = get(&pool, ALERTS, USER).await;
        assert_eq!(found[0]["status"]["state"], "suppressed");
        assert_eq!(found[0]["status"]["silencedBy"].as_array().unwrap().len(), 1);
        for (query, count) in [
            ("silenced=false", 0),
            ("active=false", 1),
            ("filter=host%3D%22a%22", 1),
            ("filter=host!~%22a%7Cb%22", 0),
        ] {
            let found = get(&pool, &format!("{ALERTS}?{query}"), USER).await;
            assert_eq!(found.as_array().unwrap().len(), count, "{query}");
        }
        let broken = format!("{ALERTS}?filter=host");
        assert_eq!(call(&pool, "GET", &broken, USER, None).await.0, 400);
        hide(&pool).await;
        assert_eq!(get(&pool, ALERTS, USER).await, json!([]));
    }

    #[sqlx::test]
    async fn the_history_can_be_searched(pool: PgPool) {
        setup(&pool).await;
        let count = async |query: &str, who| {
            let found = get(&pool, &format!("{HISTORY}?{query}"), who).await;
            found["data"]["values"][0].as_array().unwrap().len()
        };
        let found = get(&pool, HISTORY, ADMIN).await;
        assert_eq!(
            found["data"]["values"][0],
            json!([1_798_092_000_000_i64, 1_798_091_000_000_i64])
        );
        let line = &found["data"]["values"][1][0];
        assert_eq!(
            (&line["previous"], &line["current"], &line["ruleTitle"]),
            (&json!("Normal"), &json!("Alerting"), &json!("Disk full"))
        );
        for (query, wanted) in [
            ("ruleUID=full", 1),
            ("labels_host=a", 1),
            ("labels_host=b", 0),
            ("current=Alerting", 1),
            ("dashboardUID=full", 1),
            ("from=1798091500", 1),
            ("to=1798091500", 1),
            ("limit=1", 1),
        ] {
            assert_eq!(count(query, ADMIN).await, wanted, "{query}");
        }
        assert_eq!(count("", USER).await, 1, "a deleted rule is for admins only");
        hide(&pool).await;
        assert_eq!(count("", USER).await, 0);
    }
}
