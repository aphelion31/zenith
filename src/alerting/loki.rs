//! State history in Loki, next to the copy PostgreSQL always keeps. With Loki as the primary the
//! history is read from there.

use crate::data::egress::Outgoing as _;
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

/// The settings of the state history server. Other histories have their own under another prefix.
const STATE: &str = "unified_alerting.state_history";

/// A request to `path` of the server that `{prefix}.loki_*` names, with its tenant and login.
/// `direction` is `read` or `write`, which may have an address of their own.
pub async fn request(
    settings: &Settings,
    prefix: &str,
    direction: &str,
    method: reqwest::Method,
    path: &str,
) -> Result<reqwest::RequestBuilder, String> {
    let key = |name: &str| settings.text(&format!("{prefix}.loki_{name}"));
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
        // Secrets are never stored with the settings, so this one stays in the environment.
        let name = format!(
            "ZENITH_{}_LOKI_BASIC_AUTH_PASSWORD",
            prefix.replace('.', "_").to_uppercase()
        );
        request = request.basic_auth(key("basic_auth_username"), std::env::var(name).ok());
    }
    Ok(request)
}

async fn answer(request: reqwest::RequestBuilder) -> Result<Vec<u8>, String> {
    let failed = |error: reqwest::Error| error.without_url().to_string();
    let response = request.send_cleaned().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Loki answered {}", status.as_u16()));
    }
    Ok(response.bytes().await.map_err(failed)?.to_vec())
}

/// Writes one stream of lines, each with its time in nanoseconds.
pub async fn push_stream(
    settings: &Settings,
    prefix: &str,
    labels: &Value,
    lines: &[(i64, Value)],
) -> Result<(), String> {
    let values: Vec<Value> = lines
        .iter()
        .map(|(at, line)| json!([at.to_string(), line.to_string()]))
        .collect();
    let body = json!({ "streams": [{ "stream": labels, "values": values }] });
    let request = request(settings, prefix, "write", reqwest::Method::POST, "/loki/api/v1/push").await?;
    answer(request.json(&body)).await.map(drop)
}

/// The JSON lines a query matches between two times in nanoseconds, the end not included, in no
/// particular order. Lines that are not JSON are left out.
pub async fn query_range(
    settings: &Settings,
    prefix: &str,
    query: &str,
    from: i64,
    to: i64,
    limit: i64,
) -> Result<Vec<(i64, Value)>, String> {
    let request = request(
        settings,
        prefix,
        "read",
        reqwest::Method::GET,
        "/loki/api/v1/query_range",
    )
    .await?
    .query(&[
        ("query", query.to_owned()),
        ("start", from.to_string()),
        ("end", to.to_string()),
        ("limit", limit.to_string()),
        ("direction", "backward".to_owned()),
    ]);
    let reply: Value =
        serde_json::from_slice(&answer(request).await?).map_err(|_| "Loki did not answer with JSON".to_owned())?;
    let streams = reply["data"]["result"].as_array().into_iter().flatten();
    let entries = streams.flat_map(|stream| stream["values"].as_array().into_iter().flatten());
    Ok(entries
        .filter_map(|entry| {
            let at = entry[0].as_str()?.parse().ok()?;
            Some((at, serde_json::from_str(entry[1].as_str()?).ok()?))
        })
        .collect())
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
    let at = now.timestamp_nanos_opt().unwrap_or_default();
    let lines: Vec<(i64, Value)> = changes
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
            (at, line)
        })
        .collect();
    let stream = json!({ "from": "state-history", "orgID": org_id.to_string(), "ruleUID": uid,
        "group": rule.rule_group, "folderUID": rule.folder_uid });
    push_stream(settings, STATE, &stream, &lines).await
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
         WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')",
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
    let nanos = |seconds: i64| seconds.saturating_mul(1_000_000_000);
    // The end is exclusive.
    let entries = query_range(settings, STATE, &query, nanos(from), nanos(to + 1), PAGE).await?;

    let mut found: BTreeMap<(i64, usize), Value> = BTreeMap::new();
    for (number, (at, line)) in entries.into_iter().enumerate() {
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
