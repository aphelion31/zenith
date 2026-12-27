//! Imports Prometheus and Mimir rule groups as alert and recording rules, and lists and deletes them
//! the way the Mimir ruler API does. A namespace is a folder, named by its title.

use std::collections::{BTreeMap, HashSet};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};

use super::{
    policies, provenance,
    rules::{self, Rule},
    settings::Settings,
};
use crate::{
    AppState,
    dashboards::permissions::{self, EDIT},
    error::Error,
    session::Session,
};

const PREFIXES: [&str; 2] = ["/api/convert/prometheus/config/v1/rules", "/api/convert/api/prom/rules"];
const MAX_BODY: usize = 1 << 20;
/// Seconds a query reads back from its evaluation time. Instant queries only need its end.
const WINDOW: i64 = 600;
const DEFAULT_OFFSET: i64 = 60;
/// Every sample an alert expression returns is an alert, whatever its value.
const ANY_SAMPLE: &str = "is_number($A) || is_nan($A) || is_inf($A) || is_null($A)";

/// Imports an Alertmanager configuration, as `mimirtool alertmanager load` sends it.
async fn import_alertmanager(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), Error> {
    crate::access::require(&me, &pool, "alert.notifications:write").await?;
    let sent = document(&pool, &body).await?;
    let Some(config) = sent["alertmanager_config"].as_str() else {
        return Err(refuse("The body needs alertmanager_config"));
    };
    // With template files the importer reads the whole body, which holds both.
    let whole = sent["template_files"]
        .as_object()
        .is_some_and(|files| !files.is_empty())
        .then(|| sent.to_string());
    let config = whole.as_deref().unwrap_or(config);
    // One label pair picks the imported policy, by default the name of the configuration.
    let matcher = text(&headers, "x-grafana-alerting-merge-matchers");
    let (label, value) = match matcher.split_once('=') {
        Some(pair) => pair,
        None => (
            "__grafana_managed_route__",
            text(&headers, "x-grafana-alerting-config-identifier"),
        ),
    };
    let identifier = text(&headers, "x-grafana-alerting-config-identifier");
    // The preview of a promote sends the summary back, which is already in place.
    if text(&headers, "x-grafana-alerting-dry-run") == "true"
        && text(&headers, "x-grafana-alerting-promote") == "true"
        && staged::summary(&pool, me.org_id)
            .await?
            .is_some_and(|staged| staged["identifier"] == identifier)
    {
        return Ok(success());
    }
    if text(&headers, "x-grafana-alerting-dry-run") == "true" {
        alertmanager::check(&me, &pool, config, label.trim(), value.trim()).await?;
    } else {
        let (org_id, value) = (me.org_id, value.trim());
        let (points, timings, templates) = alertmanager::import(me, pool.clone(), config, label.trim(), value).await?;
        // Until it is promoted, what came with the import is read only on the pages.
        if text(&headers, "x-grafana-alerting-promote") != "true" {
            let identifier = match text(&headers, "x-grafana-alerting-config-identifier") {
                "" => value,
                identifier => identifier,
            };
            provenance::mark(&pool, org_id, "contact", &points, "converted_prometheus", identifier).await?;
            provenance::mark(&pool, org_id, "mute", &timings, "converted_prometheus", identifier).await?;
            provenance::mark(
                &pool,
                org_id,
                "template",
                &templates,
                "converted_prometheus",
                identifier,
            )
            .await?;
            let route = [format!("{}={value}", label.trim())];
            provenance::mark(&pool, org_id, "route", &route, "converted_prometheus", identifier).await?;
        }
    }
    Ok(success())
}

/// Makes what an earlier import brought an ordinary part of the configuration.
async fn promote(
    me: Session,
    State(pool): State<PgPool>,
    Path(identifier): Path<String>,
) -> Result<(StatusCode, Json<Value>), Error> {
    crate::access::require(&me, &pool, "alert.notifications:write").await?;
    let done = sqlx::query(
        "DELETE FROM alert_provenance WHERE org_id = $1 AND source = $2 AND provenance = 'converted_prometheus'",
    )
    .bind(me.org_id)
    .bind(identifier)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(
            StatusCode::NOT_FOUND,
            "No imported configuration with this name",
        ));
    }
    Ok(success())
}

pub fn router() -> Router<AppState> {
    let base = Router::new()
        .route(
            "/api/convert/api/v1/alerts",
            post(import_alertmanager).delete(staged::revert),
        )
        .route("/api/convert/api/v1/alerts/{identifier}/promote", post(promote));
    PREFIXES.iter().fold(base, |router, prefix| {
        router
            .route(prefix, get(list_all).post(import_all))
            .route(
                &format!("{prefix}/{{namespace}}"),
                get(list_namespace).post(import_namespace).delete(delete_namespace),
            )
            .route(
                &format!("{prefix}/{{namespace}}/{{group}}"),
                get(read_group).delete(delete_group),
            )
    })
}

/// Unknown fields are refused, so that nothing of a file is dropped without a word.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Group {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    query_offset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
    rules: Vec<PromRule>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PromRule {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    record: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    alert: String,
    expr: String,
    #[serde(default, rename = "for", skip_serializing_if = "String::is_empty")]
    pending: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    keep_firing_for: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<String, String>,
}

/// What the request headers say about every imported rule.
struct Options {
    source: String,
    target: String,
    pause_alerts: bool,
    pause_recordings: bool,
    notify: Option<Value>,
    query_offset: i64,
    /// Added to every imported rule, over the labels of the file.
    extra_labels: BTreeMap<String, String>,
    exec_err_state: &'static str,
}

fn refuse(problem: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, problem)
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| refuse("The body is not a Prometheus rule group"))
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    let value = headers.get(name).and_then(|value| value.to_str().ok());
    value.unwrap_or_default().trim()
}

async fn setting(pool: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM server_setting WHERE key = $1")
        .bind(format!("unified_alerting.prometheus_conversion.{key}"))
        .fetch_optional(pool)
        .await
}

/// The YAML or JSON of a request, within the size limit.
async fn document(pool: &PgPool, body: &Bytes) -> Result<Value, Error> {
    let limit = setting(pool, "max_request_body_bytes").await?;
    let limit = limit.and_then(|bytes| bytes.parse().ok()).unwrap_or(MAX_BODY);
    if body.len() > limit {
        return Err(Error::new(StatusCode::PAYLOAD_TOO_LARGE, "The rule file is too large"));
    }
    serde_yaml_ng::from_slice(body).map_err(|_| refuse("The body is neither YAML nor JSON"))
}

/// One group, or a rule file with its `groups` list.
fn groups(mut document: Value) -> Result<Vec<Group>, Error> {
    if let Some(groups) = document.get_mut("groups") {
        return parse(groups.take());
    }
    if document.is_array() {
        return parse(document);
    }
    Ok(vec![parse(document)?])
}

async fn options(pool: &PgPool, me: &Session, headers: &HeaderMap) -> Result<Options, Error> {
    let mut source = text(headers, "x-grafana-alerting-datasource-uid").to_owned();
    if source.is_empty() {
        source = setting(pool, "default_datasource_uid")
            .await?
            .ok_or_else(|| refuse("Name the data source in X-Grafana-Alerting-Datasource-Uid"))?;
    }
    let mut target = text(headers, "x-grafana-alerting-target-datasource-uid").to_owned();
    if target.is_empty() {
        target.clone_from(&source);
    }
    for (uid, kinds) in [(&source, &["prometheus", "loki"][..]), (&target, &["prometheus"][..])] {
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM data_source WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(uid)
            .fetch_optional(pool)
            .await?;
        if !kind.is_some_and(|kind| kinds.contains(&kind.as_str())) {
            return Err(refuse(
                "Rules read from a Prometheus or Loki data source and record into a Prometheus one",
            ));
        }
    }
    let flag = |name| match text(headers, name) {
        "" | "false" => Ok(false),
        "true" => Ok(true),
        _ => Err(refuse("The paused headers are true or false")),
    };
    let notify = match text(headers, "x-grafana-alerting-notification-settings") {
        "" => None,
        given => {
            let policy: policies::Policy = serde_json::from_str(given)
                .map_err(|_| refuse("X-Grafana-Alerting-Notification-Settings is a JSON object"))?;
            Some(json!(policy))
        }
    };
    let mut extra_labels = BTreeMap::new();
    for pair in text(headers, "x-grafana-alerting-extra-labels").split(',') {
        if pair.trim().is_empty() {
            continue;
        }
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| refuse("X-Grafana-Alerting-Extra-Labels is name=value pairs split by commas"))?;
        extra_labels.insert(name.trim().to_owned(), value.trim().to_owned());
    }
    let exec_err_state = match text(headers, "x-grafana-alerting-exec-err-state") {
        "" | "Error" => "Error",
        "OK" => "OK",
        "Alerting" => "Alerting",
        "KeepLast" => "KeepLast",
        _ => {
            return Err(refuse(
                "X-Grafana-Alerting-Exec-Err-State is OK, Alerting, Error or KeepLast",
            ));
        }
    };
    let offset = setting(pool, "rule_query_offset").await?;
    Ok(Options {
        source,
        target,
        pause_alerts: flag("x-grafana-alerting-alert-rules-paused")?,
        pause_recordings: flag("x-grafana-alerting-recording-rules-paused")?,
        notify,
        extra_labels,
        exec_err_state,
        query_offset: offset
            .and_then(|offset| rules::seconds(&offset))
            .unwrap_or(DEFAULT_OFFSET),
    })
}

/// Prometheus means the sample by `$value`, Zenith means a summary of every query by it.
fn templates(texts: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let convert = |text: &str| {
        let mut parts = text.split("$value");
        let mut out = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            // `$values` and longer names stay.
            let longer = part.starts_with(|c: char| c.is_alphanumeric() || c == '_');
            out += if longer { "$value" } else { "$values.A.Value" };
            out += part;
        }
        out
    };
    texts.iter().map(|(name, text)| (name.clone(), convert(text))).collect()
}

/// The Zenith rule for one Prometheus rule. `title` is unique in its folder, the folder is set later.
fn rule(group: &Group, from: &PromRule, title: &str, options: &Options) -> Result<Rule, Error> {
    let recording = !from.record.is_empty();
    if recording == !from.alert.is_empty() {
        return Err(refuse("Every rule has either alert or record"));
    }
    if recording && !(from.pending.is_empty() && from.keep_firing_for.is_empty() && from.annotations.is_empty()) {
        return Err(refuse("A recording rule has no for, keep_firing_for or annotations"));
    }
    let offset = match &group.query_offset {
        Some(offset) => rules::seconds(offset).ok_or_else(|| refuse("query_offset is a duration such as 1m"))?,
        None => options.query_offset,
    };
    let mut labels = group.labels.clone();
    labels.extend(from.labels.clone());
    labels.extend(options.extra_labels.clone());
    let mut data = vec![json!({
        "refId": "A",
        "datasourceUid": options.source,
        "relativeTimeRange": { "from": offset + WINDOW, "to": offset },
        "model": { "expr": from.expr, "instant": true, "range": false },
    })];
    let mut spec = json!({
        "title": title,
        "ruleGroup": group.name,
        "for": from.pending,
        "keep_firing_for": from.keep_firing_for,
        "noDataState": "OK",
        "execErrState": options.exec_err_state,
    });
    if recording {
        spec["isPaused"] = json!(options.pause_recordings);
        spec["record"] = json!({ "metric": from.record, "from": "A", "target_datasource_uid": options.target });
    } else {
        data.push(json!({
            "refId": "B",
            "datasourceUid": "__expr__",
            "model": { "type": "math", "expression": ANY_SAMPLE },
        }));
        spec["isPaused"] = json!(options.pause_alerts);
        spec["condition"] = json!("B");
        if let Some(notify) = &options.notify {
            spec["notification_settings"] = notify.clone();
        }
        if title != from.alert {
            labels.insert("alertname".into(), from.alert.clone());
        }
    }
    spec["labels"] = json!(templates(&labels));
    spec["annotations"] = json!(templates(&from.annotations));
    spec["data"] = json!(data);
    serde_json::from_value(spec).map_err(|_| refuse("A rule of the file cannot be read"))
}

/// The folder a namespace names below `parent`, if there is one.
async fn folder(
    conn: &mut PgConnection,
    org_id: i64,
    parent: Option<i64>,
    title: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT uid FROM folder WHERE org_id = $1 AND parent_id IS NOT DISTINCT FROM $2 AND title = $3
         ORDER BY id LIMIT 1",
    )
    .bind(org_id)
    .bind(parent)
    .bind(title)
    .fetch_optional(conn)
    .await
}

/// Writes the groups of the namespaces, replacing what was imported under the same names.
/// Everything is checked and written in one transaction, so a refused file changes nothing.
async fn import(
    pool: &PgPool,
    me: &Session,
    headers: &HeaderMap,
    namespaces: Vec<(String, Vec<Group>)>,
) -> Result<(StatusCode, Json<Value>), Error> {
    me.require_editor()?;
    let options = options(pool, me, headers).await?;
    let mut tx = pool.begin().await?;
    let parent = match text(headers, "x-grafana-alerting-folder-uid") {
        "" => None,
        uid => Some(permissions::folder(&mut tx, me, uid, EDIT).await?),
    };
    for (namespace, groups) in namespaces {
        if namespace.trim().is_empty() {
            return Err(refuse("A namespace needs a name"));
        }
        let uid = match folder(&mut tx, me.org_id, parent, &namespace).await? {
            Some(uid) => {
                permissions::folder(&mut tx, me, &uid, EDIT).await?;
                uid
            }
            None => {
                sqlx::query_scalar(
                    "INSERT INTO folder (org_id, uid, parent_id, title, description, created_by, updated_by)
                     VALUES ($1, replace(gen_random_uuid()::text, '-', ''), $2, $3, '', $4, $4) RETURNING uid",
                )
                .bind(me.org_id)
                .bind(parent)
                .bind(&namespace)
                .bind(me.account_id)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        for group in groups {
            save(pool, &mut tx, me, &uid, &group, &options).await?;
        }
    }
    tx.commit().await.map_err(rules::refused)?;
    Ok(success())
}

async fn save(
    pool: &PgPool,
    tx: &mut PgConnection,
    me: &Session,
    folder_uid: &str,
    group: &Group,
    options: &Options,
) -> Result<(), Error> {
    if group.name.trim().is_empty() || group.rules.is_empty() {
        return Err(refuse("A group needs a name and at least one rule"));
    }
    let interval = match &group.interval {
        Some(interval) => rules::seconds(interval),
        None => Some(60),
    };
    let least = Settings::load(pool).await?.min_interval();
    if group.interval.is_some() && interval.is_some_and(|seconds| seconds < least) {
        return Err(refuse("The interval is below the smallest one this server allows"));
    }
    let interval = interval
        .map(|seconds| seconds.max(least))
        .filter(|seconds| *seconds > 0 && seconds % 10 == 0)
        .and_then(|seconds| i32::try_from(seconds).ok())
        .ok_or_else(|| refuse("The interval must be a multiple of 10 seconds"))?;
    let by_hand: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule
         WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3 AND prometheus IS NULL)",
    )
    .bind(me.org_id)
    .bind(folder_uid)
    .bind(&group.name)
    .fetch_one(&mut *tx)
    .await?;
    if by_hand {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "The group holds rules that were not imported",
        ));
    }
    sqlx::query("DELETE FROM alert_rule WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3")
        .bind(me.org_id)
        .bind(folder_uid)
        .bind(&group.name)
        .execute(&mut *tx)
        .await?;
    let taken: Vec<String> = sqlx::query_scalar("SELECT title FROM alert_rule WHERE org_id = $1 AND folder_uid = $2")
        .bind(me.org_id)
        .bind(folder_uid)
        .fetch_all(&mut *tx)
        .await?;
    let mut taken: HashSet<String> = taken.into_iter().collect();
    for (position, from) in (0_i32..).zip(&group.rules) {
        let name = if from.alert.is_empty() {
            &from.record
        } else {
            &from.alert
        };
        // Prometheus lets rules share a name, a folder does not.
        let mut title = name.clone();
        let mut number = 1;
        while !taken.insert(title.clone()) {
            number += 1;
            title = format!("{name} ({number})");
        }
        let mut rule = rule(group, from, &title, options)?;
        rule.folder_uid = folder_uid.to_owned();
        rule.admit(pool, me.org_id).await?;
        rules::require_savable(pool, me, &rule).await?;
        // The same rule keeps its uid, and so its state, when the file is imported again.
        let identity = json!([me.org_id, folder_uid, group.name, title]).to_string();
        let uid = hex::encode(&Sha256::digest(identity)[..20]);
        let original = json!({
            "interval": group.interval,
            "query_offset": group.query_offset,
            "limit": group.limit,
            "labels": group.labels,
            "rule": from,
        });
        sqlx::query(
            "INSERT INTO alert_rule
                 (org_id, uid, folder_uid, rule_group, title, is_paused, spec, interval_seconds, position, prometheus)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(me.org_id)
        .bind(uid)
        .bind(folder_uid)
        .bind(&group.name)
        .bind(&title)
        .bind(rule.is_paused)
        .bind(sqlx::types::Json(&rule))
        .bind(interval)
        .bind(position)
        .bind(original)
        .execute(&mut *tx)
        .await
        .map_err(rules::refused)?;
    }
    Ok(())
}

fn success() -> (StatusCode, Json<Value>) {
    (StatusCode::ACCEPTED, Json(json!({ "status": "success" })))
}

pub async fn import_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), Error> {
    let groups = groups(document(&pool, &body).await?)?;
    import(&pool, &me, &headers, vec![(namespace, groups)]).await
}

/// A group as the rules endpoint of a ruler lists it, in the form of a rule file.
fn listed(group: &Value) -> Result<Group, Error> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let seconds = |value: &Value| match value.as_f64() {
        Some(seconds) if seconds >= 1.0 => format!("{}s", seconds as u64),
        _ => String::new(),
    };
    let rules: Vec<Value> = group["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|rule| {
            let kind = if rule["type"] == "recording" { "record" } else { "alert" };
            let mut out = json!({
                "expr": text(&rule["query"]),
                "for": seconds(&rule["duration"]),
                "keep_firing_for": seconds(&rule["keepFiringFor"]),
            });
            out[kind] = json!(text(&rule["name"]));
            for name in ["labels", "annotations"] {
                if rule[name].is_object() {
                    out[name] = rule[name].clone();
                }
            }
            out
        })
        .collect();
    let mut out = json!({ "name": text(&group["name"]), "rules": rules });
    let interval = seconds(&group["interval"]);
    if !interval.is_empty() {
        out["interval"] = json!(interval);
    }
    if let Some(limit @ 1..) = group["limit"].as_u64() {
        out["limit"] = json!(limit);
    }
    parse(out)
}

/// Imports the rules a data source evaluates itself, the one the headers name. Each rule file
/// becomes a folder.
pub async fn import_from_source(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Value>), Error> {
    me.require_editor()?;
    let uid = text(&headers, "x-grafana-alerting-datasource-uid");
    let namespaces = own_rules(&pool, &me, uid).await?;
    import(&pool, &me, &headers, namespaces.into_iter().collect()).await
}

/// The rules a data source keeps itself, by namespace.
async fn own_rules(pool: &PgPool, me: &Session, uid: &str) -> Result<BTreeMap<String, Vec<Group>>, Error> {
    let found = crate::data::ruler_groups(pool, me, uid).await?;
    let mut namespaces: BTreeMap<String, Vec<Group>> = BTreeMap::new();
    for group in found.as_array().into_iter().flatten() {
        let file = group["file"].as_str().unwrap_or_default();
        let file = file.rsplit('/').next().unwrap_or_default();
        let name = [".yaml", ".yml"]
            .iter()
            .find_map(|end| file.strip_suffix(end))
            .unwrap_or(file);
        namespaces.entry(name.to_owned()).or_default().push(listed(group)?);
    }
    if namespaces.is_empty() {
        return Err(refuse("The data source has no rule of its own"));
    }
    Ok(namespaces)
}

/// Makes the namespaces below `parent` equal to the rules of the data source: imports them and
/// removes the imported groups it no longer has. A source without any rule removes nothing.
pub(super) async fn mirror(pool: &PgPool, me: &Session, source: &str, parent: &str) -> Result<(), Error> {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-grafana-alerting-datasource-uid", source),
        ("x-grafana-alerting-folder-uid", parent),
    ] {
        let value = value.parse().map_err(|_| refuse("A uid has no control characters"))?;
        headers.insert(name, value);
    }
    let namespaces = own_rules(pool, me, source).await?;
    let (folders, groups): (Vec<String>, Vec<String>) = namespaces
        .iter()
        .flat_map(|(folder, groups)| groups.iter().map(|group| (folder.clone(), group.name.clone())))
        .unzip();
    import(pool, me, &headers, namespaces.into_iter().collect())
        .await
        .map(drop)?;
    sqlx::query(
        "DELETE FROM alert_rule r USING folder f, folder p
         WHERE r.org_id = $1 AND r.prometheus IS NOT NULL AND f.org_id = $1 AND f.uid = r.folder_uid
         AND p.id = f.parent_id AND p.uid = $2
         AND NOT EXISTS (SELECT 1 FROM unnest($3::text[], $4::text[]) kept (folder, rule_group)
             WHERE kept.folder = f.title AND kept.rule_group = r.rule_group)",
    )
    .bind(me.org_id)
    .bind(parent)
    .bind(folders)
    .bind(groups)
    .execute(pool)
    .await?;
    Ok(())
}

/// The body maps each namespace to its groups.
async fn import_all(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), Error> {
    let namespaces: BTreeMap<String, Value> = parse(document(&pool, &body).await?)?;
    let namespaces = namespaces
        .into_iter()
        .map(|(namespace, document)| Ok((namespace, groups(document)?)))
        .collect::<Result<_, Error>>()?;
    import(&pool, &me, &headers, namespaces).await
}

type Namespaces = BTreeMap<String, Vec<Group>>;

/// The imported groups the caller may see.
async fn stored(
    pool: &PgPool,
    me: &Session,
    namespace: Option<&str>,
    group: Option<&str>,
) -> Result<Namespaces, Error> {
    let rows: Vec<(String, String, Value)> = sqlx::query_as(
        "SELECT f.title, r.rule_group, r.prometheus
         FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND r.prometheus IS NOT NULL AND may_rules(f.id, $2, $3, 'alert.rules:read')
           AND ($4::text IS NULL OR f.title = $4) AND ($5::text IS NULL OR r.rule_group = $5)
         ORDER BY f.title, f.id, r.rule_group, r.position",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(namespace)
    .bind(group)
    .fetch_all(pool)
    .await?;
    let mut found = Namespaces::new();
    for (title, name, mut original) in rows {
        let rule: PromRule = parse(original["rule"].take())?;
        let groups = found.entry(title).or_default();
        match groups.last_mut().filter(|last| last.name == name) {
            Some(last) => last.rules.push(rule),
            None => {
                if let Some(fields) = original.as_object_mut() {
                    fields.retain(|_, value| !value.is_null());
                    fields.insert("name".into(), json!(name));
                    fields.insert("rules".into(), json!([]));
                }
                let mut group: Group = parse(original)?;
                group.rules.push(rule);
                groups.push(group);
            }
        }
    }
    Ok(found)
}

fn yaml(value: &impl Serialize) -> Result<Response, Error> {
    let body = serde_yaml_ng::to_string(value)
        .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The rules could not be written"))?;
    Ok(([(header::CONTENT_TYPE, "application/yaml")], body).into_response())
}

const NO_SUCH_RULES: Error = Error::new(StatusCode::NOT_FOUND, "No imported rules under this name");

async fn list_all(me: Session, State(pool): State<PgPool>) -> Result<Response, Error> {
    yaml(&stored(&pool, &me, None, None).await?)
}

async fn list_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
) -> Result<Response, Error> {
    let found = stored(&pool, &me, Some(&namespace), None).await?;
    if found.is_empty() {
        return Err(NO_SUCH_RULES);
    }
    yaml(&found)
}

async fn read_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, group)): Path<(String, String)>,
) -> Result<Response, Error> {
    let found = stored(&pool, &me, Some(&namespace), Some(&group)).await?;
    let group = found.into_values().flatten().next().ok_or(NO_SUCH_RULES)?;
    yaml(&group)
}

/// Removes imported rules only. Rules made by hand in the same folder stay.
async fn delete(
    pool: &PgPool,
    me: &Session,
    namespace: &str,
    group: Option<&str>,
) -> Result<(StatusCode, Json<Value>), Error> {
    me.require_editor()?;
    let folders: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT f.uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND r.prometheus IS NOT NULL AND may_rules(f.id, $2, $3, 'alert.rules:read')
           AND f.title = $4 AND ($5::text IS NULL OR r.rule_group = $5)",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(namespace)
    .bind(group)
    .fetch_all(pool)
    .await?;
    if folders.is_empty() {
        return Err(NO_SUCH_RULES);
    }
    for folder in &folders {
        rules::require_folder(pool, me, folder, rules::Verb::Delete).await?;
    }
    sqlx::query(
        "DELETE FROM alert_rule WHERE org_id = $1 AND prometheus IS NOT NULL AND folder_uid = ANY($2)
         AND ($3::text IS NULL OR rule_group = $3)",
    )
    .bind(me.org_id)
    .bind(folders)
    .bind(group)
    .execute(pool)
    .await?;
    Ok(success())
}

async fn delete_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
) -> Result<(StatusCode, Json<Value>), Error> {
    delete(&pool, &me, &namespace, None).await
}

async fn delete_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, group)): Path<(String, String)>,
) -> Result<(StatusCode, Json<Value>), Error> {
    delete(&pool, &me, &namespace, Some(&group)).await
}

pub mod alertmanager;
pub(crate) mod staged;
#[cfg(test)]
pub(crate) mod tests;
