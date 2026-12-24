//! State history in Loki, next to the copy PostgreSQL always keeps. With Loki as the primary the
//! history is read from there.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{rules::Rule, settings::Settings};
use crate::{data::http, session::Session};

const DEFAULT_QUERY_SECONDS: i64 = 721 * 3600;
const DEFAULT_QUERY_BYTES: i64 = 65_536;
const PAGE: i64 = 5000;

fn uses(settings: &Settings) -> bool {
    let secondary = settings.text("unified_alerting.state_history.secondaries");
    reads(settings)
        || (settings.is("unified_alerting.state_history.backend", "multiple")
            && secondary.split(',').any(|name| name.trim() == "loki"))
}

/// Whether the history is read from Loki.
pub fn reads(settings: &Settings) -> bool {
    settings.is("unified_alerting.state_history.backend", "loki")
        || (settings.is("unified_alerting.state_history.backend", "multiple")
            && settings.is("unified_alerting.state_history.primary", "loki"))
}

/// A request to `path` of the server for this direction, with its tenant and login.
async fn request(
    settings: &Settings,
    direction: &str,
    method: reqwest::Method,
    path: &str,
) -> Result<reqwest::RequestBuilder, String> {
    let key = |name: &str| settings.text(&format!("unified_alerting.state_history.loki_{name}"));
    let mut base = key(&format!("remote_{direction}_url"));
    if base.is_empty() {
        base = key("remote_url");
    }
    if base.is_empty() {
        return Err("No Loki address is configured".into());
    }
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut request = http::guarded_client(&url).await?.request(method, &url);
    if !key("tenant_id").is_empty() {
        request = request.header("x-scope-orgid", key("tenant_id"));
    }
    if !key("basic_auth_username").is_empty() {
        request = request.basic_auth(key("basic_auth_username"), Some(key("basic_auth_password")));
    }
    Ok(request)
}

async fn answer(request: reqwest::RequestBuilder) -> Result<Vec<u8>, String> {
    let failed = |error: reqwest::Error| error.without_url().to_string();
    let response = request.send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Loki answered {}", status.as_u16()));
    }
    Ok(response.bytes().await.map_err(failed)?.to_vec())
}

fn named(state: &Value) -> Value {
    state.as_str().map(|state| state.replace("Firing", "Alerting")).into()
}

/// Sends the changes of one evaluation. `changes` are the rows written to PostgreSQL.
pub async fn push(
    settings: &Settings,
    org_id: i64,
    uid: &str,
    rule: &Rule,
    changes: &[Value],
    now: DateTime<Utc>,
) -> Result<(), String> {
    if !uses(settings) || changes.is_empty() {
        return Ok(());
    }
    let at = now.timestamp_nanos_opt().unwrap_or_default().to_string();
    let values: Vec<Value> = changes
        .iter()
        .map(|change| {
            let line = json!({
                "schemaVersion": 1,
                "previous": named(&change["previous"]),
                "current": named(&change["current"]),
                "value": change["value"],
                "error": change["reason"].as_str().filter(|reason| !reason.is_empty()),
                "labels": change["labels"],
                "ruleUID": uid,
                "ruleTitle": rule.title,
                "condition": rule.condition,
                "dashboardUID": rule.annotations.get("__dashboardUid__"),
                "panelID": rule.annotations.get("__panelId__"),
            });
            json!([at, line.to_string()])
        })
        .collect();
    let stream = json!({ "from": "state-history", "orgID": org_id.to_string(), "ruleUID": uid,
        "group": rule.rule_group, "folderUID": rule.folder_uid });
    let body = json!({ "streams": [{ "stream": stream, "values": values }] });
    let request = request(settings, "write", reqwest::Method::POST, "/loki/api/v1/push").await?;
    answer(request.json(&body)).await.map(drop)
}

/// What to look for. Times are Unix seconds.
#[derive(Default)]
pub struct Wanted<'a> {
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub rule: Option<&'a str>,
    pub dashboard: Option<&'a str>,
    pub panel: Option<&'a str>,
    pub previous: Option<&'a str>,
    pub current: Option<&'a str>,
    pub labels: Map<String, Value>,
    pub limit: i64,
}

impl Wanted<'_> {
    fn matches(&self, line: &Value) -> bool {
        let is = |wanted: Option<&str>, field: &str| wanted.is_none_or(|wanted| line[field] == wanted);
        is(self.dashboard, "dashboardUID")
            && is(self.panel, "panelID")
            && is(self.previous, "previous")
            && is(self.current, "current")
            && self.labels.iter().all(|(name, value)| &line["labels"][name] == value)
    }
}

/// The history as time, labels and line, newest first, of the rules the caller may see.
pub async fn read(
    pool: &PgPool,
    settings: &Settings,
    me: &Session,
    wanted: &Wanted<'_>,
) -> Result<Vec<(DateTime<Utc>, Value, Value)>, String> {
    let visible: Vec<String> = sqlx::query_scalar(
        "SELECT r.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let visible: HashSet<String> = visible.into_iter().collect();
    let admin = me.org_role == "Admin";

    let mut query = format!("{{orgID=\"{}\",from=\"state-history\"", me.org_id);
    if let Some(rule) = wanted.rule {
        query += &format!(",ruleUID={}", Value::from(rule));
    }
    query.push('}');
    let largest = settings.number("unified_alerting.state_history.loki_max_query_size");
    if i64::try_from(query.len()).unwrap_or(i64::MAX) > largest.unwrap_or(DEFAULT_QUERY_BYTES) {
        return Err("The query is longer than this server allows".into());
    }
    let longest = settings
        .seconds("unified_alerting.state_history.loki_max_query_length")
        .unwrap_or(DEFAULT_QUERY_SECONDS);
    let to = wanted.to.map_or_else(|| Utc::now().timestamp(), |to| to as i64);
    let from = wanted.from.map_or(to - longest, |from| (from as i64).max(to - longest));
    let nanos = |seconds: i64| seconds.saturating_mul(1_000_000_000).to_string();
    let request = request(settings, "read", reqwest::Method::GET, "/loki/api/v1/query_range")
        .await?
        .query(&[
            ("query", query),
            ("start", nanos(from)),
            // The end is exclusive.
            ("end", nanos(to + 1)),
            ("limit", PAGE.to_string()),
            ("direction", "backward".to_owned()),
        ]);
    let reply: Value =
        serde_json::from_slice(&answer(request).await?).map_err(|_| "Loki did not answer with JSON".to_owned())?;

    let mut found: BTreeMap<(i64, usize), Value> = BTreeMap::new();
    let streams = reply["data"]["result"].as_array().into_iter().flatten();
    let entries = streams.flat_map(|stream| stream["values"].as_array().into_iter().flatten());
    for (number, entry) in entries.enumerate() {
        let at = entry[0].as_str().and_then(|at| at.parse::<i64>().ok());
        let line: Option<Value> = entry[1].as_str().and_then(|line| serde_json::from_str(line).ok());
        let (Some(at), Some(line)) = (at, line) else {
            continue;
        };
        let seen = admin || line["ruleUID"].as_str().is_some_and(|uid| visible.contains(uid));
        if seen && wanted.matches(&line) {
            found.insert((at, number), line);
        }
    }
    Ok(found
        .into_iter()
        .rev()
        .take(usize::try_from(wanted.limit).unwrap_or(0))
        .map(|((at, _), line)| (DateTime::from_timestamp_nanos(at), line["labels"].clone(), line))
        .collect())
}

#[cfg(test)]
mod tests;
