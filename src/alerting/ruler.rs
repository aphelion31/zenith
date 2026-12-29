//! Rules that a Mimir or Loki source keeps and evaluates itself, in the shape of the ruler API.
//! Dependencies: data (ruler requests), session.
//! Side effects: changes rule groups in data sources.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, data, data::ruler, error::Error, session::Session};

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "The data source has no such rule group");
const UNREADABLE: Error = Error::new(
    StatusCode::BAD_GATEWAY,
    "The data source sent rules that cannot be read",
);
const NOT_KEPT: Error = Error::new(
    StatusCode::BAD_REQUEST,
    "This data source does not let its rules be changed",
);

type Namespaces = BTreeMap<String, Vec<Value>>;
type Answer = Result<(StatusCode, Json<Value>), Error>;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/rule/test/grafana", axum::routing::post(grafana_preview))
        .route("/api/v1/eval", axum::routing::post(grafana_eval))
        .route("/api/v1/rule/backtest", axum::routing::post(grafana_backtest))
        // The frontend ends it with a slash, which keeps a group named `export` reachable.
        .route(
            "/api/ruler/grafana/api/v1/rules/{namespace}/export/",
            axum::routing::post(grafana_export),
        )
        .route("/api/ruler/grafana/api/v1/rule/{uid}", get(grafana_rule))
        .route("/api/ruler/grafana/api/v1/rule/{uid}/versions", get(grafana_versions))
        .route("/api/ruler/grafana/api/v1/rules", get(grafana_all))
        // The page of deleted rules asks with the trailing slash.
        .route("/api/ruler/grafana/api/v1/rules/", get(grafana_all))
        .route(
            "/api/ruler/grafana/api/v1/trash/rule/guid/{guid}",
            axum::routing::delete(forget),
        )
        .route(
            "/api/ruler/grafana/api/v1/rules/{namespace}",
            get(grafana_namespace).post(grafana_save).patch(grafana_pause),
        )
        .route(
            "/api/ruler/grafana/api/v1/rules/{namespace}/{group}",
            get(grafana_group).delete(grafana_delete),
        )
        .route("/api/prometheus/{uid}/api/v1/rules", get(evaluated))
        .route("/api/ruler/{uid}/api/v1/rules", get(all))
        .route(
            "/api/ruler/{uid}/api/v1/rules/{namespace}",
            get(namespace).post(save).delete(remove_namespace),
        )
        .route(
            "/api/ruler/{uid}/api/v1/rules/{namespace}/{group}",
            get(group).delete(remove_group),
        )
}

async fn grafana_rule(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let Json(rule) = super::rules::read(me, State(pool), Path(uid)).await?;
    Ok(Json(grafana_view(rule)?))
}

async fn grafana_preview(
    me: Session,
    State(pool): State<PgPool>,
    Json(payload): Json<Value>,
) -> Result<Json<Vec<Value>>, Error> {
    // Refused before the body is read, unless a custom role gives a rule action somewhere.
    if me.require_editor().is_err()
        && !crate::access::basic::named(&pool, &me, "alert.rules:create").await?
        && !crate::access::basic::named(&pool, &me, "alert.rules:write").await?
    {
        return me.require_editor().map(|()| Json(Vec::new()));
    }
    let bad = || Error::new(StatusCode::BAD_REQUEST, "The preview rule could not be read");
    let folder = payload["folderUid"]
        .as_str()
        .filter(|folder| !folder.is_empty())
        .ok_or_else(bad)?;
    super::rules::require_folder(&pool, &me, folder, super::rules::Verb::Write).await?;
    let item = &payload["rule"];
    let mut definition = item["grafana_alert"].as_object().cloned().ok_or_else(bad)?;
    if let Some(value) = definition.remove("no_data_state") {
        definition.insert("noDataState".into(), value);
    }
    definition.insert("folderUID".into(), json!(folder));
    definition.insert("ruleGroup".into(), json!("preview"));
    if definition.get("title").is_none_or(Value::is_null) {
        definition.insert("title".into(), json!(""));
    }
    for key in ["for", "labels", "annotations"] {
        if let Some(value) = item.get(key) {
            definition.insert(key.into(), value.clone());
        }
    }
    let rule: super::rules::Rule = serde_json::from_value(Value::Object(definition)).map_err(|_| bad())?;
    super::rules::require_sources(&pool, &me, &rule).await?;
    let now = chrono::Utc::now();
    let (seen, queries) = super::evaluator::observe(&pool, me.org_id, &rule, now, super::evaluator::TIMEOUT).await;
    let folder_title = sqlx::query_scalar::<_, String>("SELECT title FROM folder WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(folder)
        .fetch_optional(&pool)
        .await?
        .ok_or_else(bad)?;
    // Every instance is answered, a quiet one as already ended. A firing one lasts four times the
    // default evaluation interval.
    let lasts = now + chrono::Duration::seconds(240);
    let alerts = super::evaluator::fresh(&seen, &rule.policy(), now.timestamp())
        .map(|(series, state, value)| {
            let values = json!(super::evaluator::about(&queries, &series));
            let (mut labels, mut annotations) = rule.texts(&folder_title, &series, &values);
            let read: BTreeMap<&String, &Value> = values
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, found)| (name, &found["Value"]))
                .collect();
            if !read.is_empty() {
                annotations.insert("__values__".into(), json!(read).to_string());
                annotations.insert("__value_string__".into(), super::rules::summary(&values));
            }
            annotations.insert("__orgId__".into(), me.org_id.to_string());
            annotations.insert("__alert_rule_namespace_uid__".into(), folder.to_owned());
            // Why there is no value, and whether the rule reports that as an alert of its own.
            let missing = match (&seen, value) {
                (Err(error), _) => {
                    annotations.insert("Error".into(), error.clone());
                    Some((
                        "Error",
                        "DatasourceError",
                        rule.exec_err_state == super::rules::OnError::Error,
                    ))
                }
                (Ok(_), None) => Some((
                    "NoData",
                    "DatasourceNoData",
                    rule.no_data_state == super::rules::OnNoData::NoData,
                )),
                (Ok(_), Some(_)) => None,
            };
            if let Some((reason, name, own)) = missing {
                if own && state.fired().is_some() {
                    if let Some(title) = labels.insert("alertname".into(), name.into()) {
                        labels.insert("rulename".into(), title);
                    }
                } else {
                    annotations.insert("grafana_state_reason".into(), reason.into());
                }
            }
            let ends = if state == super::state::State::Normal {
                now
            } else {
                lasts
            };
            json!({ "labels": labels, "annotations": annotations, "startsAt": now, "endsAt": ends, "generatorURL": "" })
        })
        .collect();
    Ok(Json(alerts))
}

fn grafana_view(rule: super::rules::Rule) -> Result<Value, Error> {
    let mut definition = serde_json::to_value(&rule).map_err(|_| UNREADABLE)?;
    if let Some(fields) = definition.as_object_mut() {
        for (from, to) in [
            ("folderUID", "namespace_uid"),
            ("ruleGroup", "rule_group"),
            ("noDataState", "no_data_state"),
            ("execErrState", "exec_err_state"),
            ("isPaused", "is_paused"),
        ] {
            if let Some(value) = fields.remove(from) {
                fields.insert(to.into(), value);
            }
        }
        for key in ["for", "keep_firing_for", "labels", "annotations"] {
            fields.remove(key);
        }
    }
    Ok(json!({
        "grafana_alert": definition,
        "for": rule.pending,
        "keep_firing_for": rule.keep_firing,
        "labels": rule.labels,
        "annotations": rule.annotations,
    }))
}

async fn grafana_versions(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Vec<Value>>, Error> {
    let Json(found) = super::versions::of_rule(me, State(pool), Path(uid)).await?;
    let mut versions = Vec::new();
    for version in found.as_array().into_iter().flatten() {
        let rule = serde_json::from_value(version["rule"].clone()).map_err(|_| UNREADABLE)?;
        let mut view = grafana_view(rule)?;
        view["grafana_alert"]["version"] = version["id"].clone();
        view["grafana_alert"]["updated"] = version["at"].clone();
        versions.push(view);
    }
    Ok(Json(versions))
}

async fn grafana_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, group)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, Error> {
    let group = if group == "QUERY_GROUP" {
        params.get("group").cloned().unwrap_or(group)
    } else {
        group
    };
    let Json(found) = super::groups::read(me, State(pool), Path((namespace, group))).await?;
    let rules = found
        .rules
        .into_iter()
        .map(grafana_view)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(
        json!({ "name": found.title, "interval": format!("{}s", found.interval), "rules": rules }),
    ))
}

async fn grafana_list(pool: PgPool, me: Session, namespace: Option<String>) -> Result<Json<Namespaces>, Error> {
    let Json(rules) = super::rules::list(me.clone(), State(pool.clone())).await?;
    let mut groups = BTreeMap::<String, Vec<Value>>::new();
    for rule in rules {
        if namespace.as_ref().is_some_and(|name| *name != rule.folder_uid) {
            continue;
        }
        let entries = groups.entry(rule.folder_uid.clone()).or_default();
        if !entries.iter().any(|entry| entry["name"] == rule.rule_group) {
            let Json(group) = grafana_group(
                me.clone(),
                State(pool.clone()),
                Path((rule.folder_uid, rule.rule_group)),
                Query(BTreeMap::new()),
            )
            .await?;
            entries.push(group);
        }
    }
    Ok(Json(groups))
}

async fn grafana_all(
    me: Session,
    State(pool): State<PgPool>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<Namespaces>, Error> {
    if query.get("deleted").is_some_and(|deleted| deleted == "true") {
        return grafana_deleted(pool, me).await;
    }
    grafana_list(pool, me, None).await
}

/// The deleted rules as one unnamed group, each with the `guid` it is forgotten by.
async fn grafana_deleted(pool: PgPool, me: Session) -> Result<Json<Namespaces>, Error> {
    me.require_org_admin()?;
    let Json(found) = super::versions::deleted(me, State(pool)).await?;
    let mut rules = Vec::new();
    for version in found.as_array().into_iter().flatten() {
        let rule = serde_json::from_value(version["rule"].clone()).map_err(|_| UNREADABLE)?;
        let mut view = grafana_view(rule)?;
        view["grafana_alert"]["guid"] = json!(version["id"].to_string());
        view["grafana_alert"]["updated"] = version["at"].clone();
        rules.push(view);
    }
    if rules.is_empty() {
        return Ok(Json(Namespaces::new()));
    }
    Ok(Json(BTreeMap::from([(
        String::new(),
        vec![json!({ "name": "", "rules": rules })],
    )])))
}

/// Forgets a deleted rule for good, with all its versions.
async fn forget(me: Session, State(pool): State<PgPool>, Path(guid): Path<String>) -> Result<StatusCode, Error> {
    me.require_org_admin()?;
    // Read after the role, so that nobody else learns what a guid looks like.
    let guid: i64 = guid.parse().unwrap_or_default();
    let forgotten = sqlx::query(
        "DELETE FROM alert_rule_version v USING alert_rule_version one
         WHERE one.id = $2 AND one.org_id = $1 AND one.deleted
           AND v.org_id = one.org_id AND v.rule_uid = one.rule_uid
           AND NOT EXISTS (SELECT 1 FROM alert_rule r WHERE r.org_id = v.org_id AND r.uid = v.rule_uid)",
    )
    .bind(me.org_id)
    .bind(guid)
    .execute(&pool)
    .await?;
    if forgotten.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Deleted rule not found"));
    }
    Ok(StatusCode::OK)
}

async fn grafana_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
) -> Result<Json<Namespaces>, Error> {
    super::rules::require_folder(&pool, &me, &namespace, super::rules::Verb::Read).await?;
    grafana_list(pool, me, Some(namespace)).await
}

#[derive(serde::Deserialize)]
struct Pause {
    is_paused: Option<bool>,
}

/// Pauses or resumes every rule of one folder. A group with a provisioned rule is left alone as a
/// whole, and its rules are counted as skipped.
async fn grafana_pause(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(pause): Json<Pause>,
) -> Answer {
    super::rules::require_folder(&pool, &me, &namespace, super::rules::Verb::Write).await?;
    let paused = pause
        .is_paused
        .ok_or_else(|| Error::new(StatusCode::BAD_REQUEST, "missing request body"))?;
    let (updated, skipped): (i64, i64) = sqlx::query_as(
        "WITH held AS (
             SELECT uid, bool_or(EXISTS (SELECT 1 FROM alert_provenance p
                 WHERE p.org_id = r.org_id AND p.kind = 'rule' AND p.key = r.uid))
                 OVER (PARTITION BY rule_group) AS locked
             FROM alert_rule r WHERE r.org_id = $1 AND r.folder_uid = $2
         ), changed AS (
             UPDATE alert_rule SET is_paused = $3, updated_at = now(),
                 spec = jsonb_set(spec, '{isPaused}', to_jsonb($3))
             WHERE org_id = $1 AND uid IN (SELECT uid FROM held WHERE NOT locked)
         )
         SELECT count(*) FILTER (WHERE NOT locked), count(*) FILTER (WHERE locked) FROM held",
    )
    .bind(me.org_id)
    .bind(&namespace)
    .bind(paused)
    .fetch_one(&pool)
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "message": match updated + skipped {
                0 => "no rules to update in namespace",
                _ => "rules updated successfully",
            },
            "updated": updated,
            "skipped": skipped,
        })),
    ))
}

/// The rules of a submitted group, with what the frontend leaves out taken from the stored rule.
/// A `copy` is not going to be saved, so provisioned rules may be in it.
async fn posted(
    pool: &PgPool,
    org_id: i64,
    namespace: &str,
    payload: &Value,
    copy: bool,
) -> Result<(String, i32, Vec<super::rules::Rule>), Error> {
    let bad = || Error::new(StatusCode::BAD_REQUEST, "The rule group could not be read");
    let name = payload["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(bad)?;
    let interval = payload["interval"]
        .as_str()
        .and_then(super::rules::seconds)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(bad)?;
    let mut rules = Vec::new();
    for item in payload["rules"].as_array().ok_or_else(bad)? {
        let mut definition = item["grafana_alert"].as_object().cloned().ok_or_else(bad)?;
        if let Some(uid) = definition
            .get("uid")
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
        {
            if !copy {
                super::provenance::unlocked(pool, org_id, "rule", uid).await?;
            }
            // A copy takes over only from the folder the caller was checked for.
            let old: Option<Value> = sqlx::query_scalar(
                "SELECT spec FROM alert_rule WHERE org_id = $1 AND uid = $2 AND (folder_uid = $3 OR NOT $4)",
            )
            .bind(org_id)
            .bind(uid)
            .bind(namespace)
            .bind(copy)
            .fetch_optional(pool)
            .await?;
            if let Some(old) = old {
                if definition.get("title").is_none_or(|value| value.as_str() == Some(""))
                    && let Some(value) = old.get("title")
                {
                    definition.insert("title".into(), value.clone());
                }
                if definition
                    .get("condition")
                    .is_none_or(|value| value.as_str() == Some(""))
                    || definition
                        .get("data")
                        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
                {
                    for key in ["condition", "data"] {
                        if let Some(value) = old.get(key) {
                            definition.insert(key.into(), value.clone());
                        }
                    }
                }
                if !definition.contains_key("metadata")
                    && let Some(value) = old.get("metadata")
                {
                    definition.insert("metadata".into(), value.clone());
                } else if let Some(metadata) = definition.get_mut("metadata").and_then(Value::as_object_mut)
                    && !metadata.contains_key("editor_settings")
                    && let Some(value) = old.get("metadata").and_then(|metadata| metadata.get("editor_settings"))
                {
                    metadata.insert("editor_settings".into(), value.clone());
                }
                for (incoming, stored) in [
                    ("is_paused", "isPaused"),
                    ("missing_series_evals_to_resolve", "missingSeriesEvalsToResolve"),
                    ("no_data_state", "noDataState"),
                    ("exec_err_state", "execErrState"),
                ] {
                    if !definition.contains_key(incoming)
                        && !definition.contains_key(stored)
                        && let Some(value) = old.get(stored)
                    {
                        definition.insert(stored.into(), value.clone());
                    }
                }
                for key in ["for", "keep_firing_for"] {
                    if item.get(key).is_none()
                        && let Some(value) = old.get(key)
                    {
                        definition.insert(key.into(), value.clone());
                    }
                }
            }
        }
        if definition.get("missing_series_evals_to_resolve") == Some(&json!(0)) {
            definition.remove("missing_series_evals_to_resolve");
        }
        for (from, to) in [
            ("no_data_state", "noDataState"),
            ("exec_err_state", "execErrState"),
            ("is_paused", "isPaused"),
        ] {
            if let Some(value) = definition.remove(from) {
                definition.insert(to.into(), value);
            }
        }
        for key in ["for", "keep_firing_for", "labels", "annotations"] {
            if let Some(value) = item.get(key) {
                definition.insert(key.into(), value.clone());
            }
        }
        rules.push(serde_json::from_value(Value::Object(definition)).map_err(|_| bad())?);
    }
    Ok((name.to_owned(), interval, rules))
}

/// The group as it would be saved, as a provisioning file.
async fn grafana_export(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
    Json(payload): Json<Value>,
) -> Result<axum::response::Response, Error> {
    super::rules::require_folder(&pool, &me, &namespace, super::rules::Verb::Read).await?;
    let (name, interval, mut rules) = posted(&pool, me.org_id, &namespace, &payload, true).await?;
    for rule in &mut rules {
        rule.folder_uid.clone_from(&namespace);
        rule.rule_group.clone_from(&name);
    }
    let folder: String = sqlx::query_scalar("SELECT title FROM folder WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&namespace)
        .fetch_one(&pool)
        .await?;
    let format = params.get("format").map(String::as_str).unwrap_or_default();
    super::export::unsaved(&rules, &folder, interval, format)
}

#[derive(serde::Deserialize)]
struct Span {
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
    interval: String,
}

/// What a rule that is being edited would have done, as the state history the frontend draws.
async fn grafana_backtest(
    me: Session,
    State(pool): State<PgPool>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, Error> {
    // Refused before the body is read, as for the rule preview.
    if me.require_editor().is_err()
        && !crate::access::basic::named(&pool, &me, "alert.rules:create").await?
        && !crate::access::basic::named(&pool, &me, "alert.rules:write").await?
    {
        me.require_editor()?;
    }
    let bad = || Error::new(StatusCode::BAD_REQUEST, "The rule to test could not be read");
    let span: Span = serde_json::from_value(payload.clone()).map_err(|_| bad())?;
    let every = super::rules::seconds(&span.interval)
        .filter(|every| *every > 0 && every % 10 == 0)
        .ok_or_else(bad)?;
    let range = (span.to - span.from).num_seconds();
    if range <= 0 {
        return Err(Error::new(StatusCode::BAD_REQUEST, "The testing range is not valid"));
    }
    let folder = payload["namespace_uid"].as_str().unwrap_or_default();
    let folder_title = if folder.is_empty() {
        // Only a folder can give someone who is no editor the right to write rules.
        me.require_editor()?;
        "Backtesting".to_owned()
    } else {
        super::rules::require_folder(&pool, &me, folder, super::rules::Verb::Write).await?;
        sqlx::query_scalar("SELECT title FROM folder WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(folder)
            .fetch_one(&pool)
            .await?
    };
    let mut definition = payload.as_object().cloned().ok_or_else(bad)?;
    definition.retain(|_, value| !value.is_null());
    for (from, to) in [("no_data_state", "noDataState"), ("exec_err_state", "execErrState")] {
        if let Some(value) = definition.remove(from) {
            definition.insert(to.into(), value);
        }
    }
    definition.insert("folderUID".into(), json!(folder));
    definition.entry("ruleGroup").or_insert_with(|| json!("backtest"));
    let rule: super::rules::Rule = serde_json::from_value(Value::Object(definition)).map_err(|_| bad())?;
    super::rules::require_sources(&pool, &me, &rule).await?;
    let (changes, problem) = super::evaluator::backtest(&pool, me.org_id, &rule, span.to, range, every).await;
    if changes.is_empty() && !problem.is_empty() {
        return Err(Error::owned(StatusCode::BAD_REQUEST, problem));
    }
    let named = |state: &str| state.replace("Firing", "Alerting");
    let rows = changes
        .into_iter()
        .map(|(at, series, before, after, values)| {
            let (labels, _) = rule.texts(&folder_title, &series, &json!(values));
            let values: BTreeMap<String, Value> = values
                .into_iter()
                .map(|(name, mut found)| (name, found["Value"].take()))
                .collect();
            let line = json!({ "schemaVersion": 1, "previous": named(before), "current": named(after),
                "values": values, "condition": rule.condition, "ruleTitle": rule.title, "ruleUID": rule.uid,
                "labels": labels });
            let stream = json!({ "orgID": me.org_id.to_string(), "group": rule.rule_group, "folderUID": folder });
            (at, stream, line)
        })
        .collect();
    let mut frame = super::status::history_table(rows);
    if !problem.is_empty() {
        frame.0["schema"]["meta"] = json!({ "notices": [{ "severity": "warning", "text": problem }] });
    }
    Ok(frame)
}

#[derive(serde::Deserialize)]
struct Evaluation {
    data: Vec<super::rules::Query>,
}

/// Runs the queries and expressions of a rule that is being edited.
async fn grafana_eval(
    me: Session,
    State(pool): State<PgPool>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<Value>,
) -> Result<axum::response::Response, Error> {
    // Refused before the body is read, as for the rule preview.
    if me.require_editor().is_err()
        && !crate::access::basic::named(&pool, &me, "alert.rules:create").await?
        && !crate::access::basic::named(&pool, &me, "alert.rules:write").await?
    {
        me.require_editor()?;
    }
    let bad = || Error::new(StatusCode::BAD_REQUEST, "The queries could not be read");
    let asked: Evaluation = serde_json::from_value(payload).map_err(|_| bad())?;
    let now = chrono::Utc::now().timestamp_millis();
    let longest = asked.data.iter().map(|query| query.relative_time_range.from).max();
    let request = json!({
        "queries": asked.data.iter().map(|query| query.request(now)).collect::<Vec<_>>(),
        "from": (now - i64::from(longest.unwrap_or(0)) * 1000).to_string(),
        "to": now.to_string(),
    });
    let request = serde_json::from_value(request).map_err(|_| bad())?;
    let mut response = crate::data::query::handle(me, State(pool), headers, Json(request)).await?;
    // A failed query is told beside the results of the others.
    if response.status() == StatusCode::BAD_REQUEST {
        *response.status_mut() = StatusCode::OK;
    }
    Ok(response)
}

async fn grafana_save(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(payload): Json<Value>,
) -> Result<StatusCode, Error> {
    super::rules::require_folder(&pool, &me, &namespace, super::rules::Verb::Replace).await?;
    if let Some(name) = payload["name"].as_str() {
        super::provenance::unlocked_group(&pool, me.org_id, &namespace, name).await?;
    }
    let (name, interval, rules) = posted(&pool, me.org_id, &namespace, &payload, false).await?;
    let group = super::groups::Group {
        title: name.clone(),
        folder_uid: namespace.clone(),
        interval,
        rules,
    };
    let _ = super::groups::save(me, State(pool), Path((namespace, name)), Json(group)).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn grafana_delete(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, group)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<StatusCode, Error> {
    let group = if group == "QUERY_GROUP" {
        params.get("group").cloned().unwrap_or(group)
    } else {
        group
    };
    super::rules::require_folder(&pool, &me, &namespace, super::rules::Verb::Delete).await?;
    super::provenance::unlocked_group(&pool, me.org_id, &namespace, &group).await?;
    super::groups::remove(me, State(pool), Path((namespace, group))).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn evaluated(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let groups = data::ruler_groups(&pool, &me, &uid).await?;
    Ok(Json(json!({ "status": "success", "data": { "groups": groups } })))
}

async fn read(pool: &PgPool, me: &Session, uid: &str, parts: &[&str]) -> Result<Namespaces, Error> {
    let Some(text) = ruler::request(pool, me, uid, Method::GET, parts, None).await? else {
        return Ok(Namespaces::new());
    };
    serde_yaml_ng::from_str(&text).map_err(|_| UNREADABLE)
}

async fn all(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Namespaces>, Error> {
    read(&pool, &me, &uid, &[]).await.map(Json)
}

async fn namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
) -> Result<Json<Namespaces>, Error> {
    read(&pool, &me, &uid, &[&namespace]).await.map(Json)
}

/// One group as the source wrote it.
pub async fn group_text(pool: &PgPool, me: &Session, uid: &str, namespace: &str, group: &str) -> Result<String, Error> {
    let found = ruler::request(pool, me, uid, Method::GET, &[namespace, group], None).await?;
    found.ok_or(NOT_FOUND)
}

async fn group(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace, group)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    let text = group_text(&pool, &me, &uid, &namespace, &group).await?;
    serde_yaml_ng::from_str(&text).map(Json).map_err(|_| UNREADABLE)
}

/// Creates the group, or replaces the one of the same name.
pub async fn write(pool: &PgPool, me: &Session, uid: &str, namespace: &str, group: &Value) -> Result<(), Error> {
    let complete = group["name"].as_str().is_some_and(|name| !name.is_empty())
        && group["rules"].as_array().is_some_and(|rules| !rules.is_empty());
    if !complete {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A rule group needs a name and at least one rule",
        ));
    }
    let body = serde_yaml_ng::to_string(group).map_err(|_| NOT_KEPT)?;
    let done = ruler::request(pool, me, uid, Method::POST, &[namespace], Some(body)).await?;
    done.map(drop).ok_or(NOT_KEPT)
}

/// Deletes a group, or with no group the whole namespace.
pub async fn delete(pool: &PgPool, me: &Session, uid: &str, parts: &[&str]) -> Result<(), Error> {
    let done = ruler::request(pool, me, uid, Method::DELETE, parts, None).await?;
    done.map(drop).ok_or(NOT_FOUND)
}

fn accepted() -> (StatusCode, Json<Value>) {
    (StatusCode::ACCEPTED, Json(json!({ "status": "success" })))
}

async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
    Json(group): Json<Value>,
) -> Answer {
    write(&pool, &me, &uid, &namespace, &group).await?;
    Ok(accepted())
}

async fn remove_namespace(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace)): Path<(String, String)>,
) -> Answer {
    delete(&pool, &me, &uid, &[&namespace]).await?;
    Ok(accepted())
}

async fn remove_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, namespace, group)): Path<(String, String, String)>,
) -> Answer {
    delete(&pool, &me, &uid, &[&namespace, &group]).await?;
    Ok(accepted())
}

#[cfg(test)]
mod frontend_tests {
    use crate::tests::call;
    use serde_json::json;
    use sqlx::PgPool;

    #[sqlx::test]
    async fn grafana_ruler_returns_a_rule_in_frontend_shape(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({"name": "Test", "uid": "x", "type": "testdata"});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        let folder = json!({"uid":"infra", "title":"Infra"});
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let rule = json!({"uid":"r", "title":"Disk", "folderUID":"infra", "ruleGroup":"g", "condition":"A", "for":"5m", "labels":{"team":"ops"}, "data":[{"refId":"A", "datasourceUid":"x"}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                .await
                .0,
            201
        );
        sqlx::query("DELETE FROM alert_provenance WHERE org_id = 1 AND kind = 'rule' AND key = 'r'")
            .execute(&pool)
            .await
            .unwrap();
        let path = "/api/ruler/grafana/api/v1/rule/r";
        let (status, body) = call(&pool, "GET", path, admin, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["grafana_alert"]["uid"], "r");
        assert_eq!(body["grafana_alert"]["namespace_uid"], "infra");
        assert_eq!(body["grafana_alert"]["rule_group"], "g");
        assert_eq!(body["for"], "5m");
        assert_eq!(body["labels"]["team"], "ops");
        let (status, group) = call(
            &pool,
            "GET",
            "/api/ruler/grafana/api/v1/rules/infra/g?subtype=mimir",
            admin,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(group["name"], "g");
        assert_eq!(group["rules"][0]["grafana_alert"]["uid"], "r");
        for path in [
            "/api/ruler/grafana/api/v1/rules?subtype=mimir",
            "/api/ruler/grafana/api/v1/rules/infra?subtype=mimir",
        ] {
            let (status, body) = call(&pool, "GET", path, admin, None).await;
            assert_eq!(status, 200, "{path}");
            assert_eq!(body["infra"][0]["name"], "g");
            assert_eq!(body["infra"][0]["rules"][0]["grafana_alert"]["uid"], "r");
        }
        let path = "/api/ruler/grafana/api/v1/rules/infra?subtype=mimir";
        let payload = json!({ "name": "g", "interval": "1m", "rules": [body] });
        assert_eq!(
            call(&pool, "POST", path, Some("user"), Some(payload.clone())).await.0,
            403
        );
        let (status, _) = call(&pool, "POST", path, admin, Some(payload)).await;
        assert_eq!(status, 202);
        let (status, versions) = call(&pool, "GET", "/api/ruler/grafana/api/v1/rule/r/versions", admin, None).await;
        assert_eq!(status, 200);
        assert_eq!(versions[0]["grafana_alert"]["uid"], "r");
        assert!(versions[0]["grafana_alert"]["version"].is_number());
        assert!(versions[0]["grafana_alert"]["updated"].is_string());
        let group_path = "/api/ruler/grafana/api/v1/rules/infra/g?subtype=mimir";
        assert_eq!(call(&pool, "DELETE", group_path, Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "DELETE", group_path, admin, None).await.0, 202);
        assert_eq!(call(&pool, "GET", group_path, admin, None).await.0, 404);
        assert_eq!(
            call(&pool, "GET", "/api/ruler/grafana/api/v1/rule/missing", admin, None)
                .await
                .0,
            404
        );
    }

    #[sqlx::test]
    async fn frontend_partial_update_keeps_query_title_and_editor_settings(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let original = json!({"name":"g", "interval":"60s", "rules":[{"grafana_alert":{"uid":"r", "title":"Old", "condition":"A", "data":[{"refId":"A"}], "metadata":{"editor_settings":{"simplified_query_and_expressions_section":true}}}}]});
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/ruler/grafana/api/v1/rules/infra",
                admin,
                Some(original)
            )
            .await
            .0,
            202
        );
        let patch = json!({"name":"g", "interval":"60s", "rules":[{"grafana_alert":{"uid":"r", "title":"", "condition":"", "data":[]}}]});
        let (status, body) = call(
            &pool,
            "POST",
            "/api/ruler/grafana/api/v1/rules/infra",
            admin,
            Some(patch),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        let (_, rule) = call(&pool, "GET", "/api/ruler/grafana/api/v1/rule/r", admin, None).await;
        assert_eq!(rule["grafana_alert"]["title"], "Old");
        assert_eq!(rule["grafana_alert"]["condition"], "A");
        assert_eq!(rule["grafana_alert"]["data"][0]["refId"], "A");
        assert_eq!(
            rule["grafana_alert"]["metadata"]["editor_settings"]["simplified_query_and_expressions_section"],
            true
        );
    }

    #[sqlx::test]
    async fn frontend_partial_update_keeps_optional_rule_settings(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let original = json!({"uid":"r", "title":"Old", "folderUID":"infra", "ruleGroup":"g", "condition":"A", "data":[{"refId":"A"}], "isPaused":true, "missingSeriesEvalsToResolve":4, "noDataState":"OK", "execErrState":"OK", "for":"5m", "keepFiringFor":"2m"});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(original))
                .await
                .0,
            201
        );
        sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = $3")
            .bind(1_i64)
            .bind("rule")
            .bind("r")
            .execute(&pool)
            .await
            .unwrap();
        let payload = json!({"name":"g", "interval":"60s", "rules":[{"grafana_alert":{"uid":"r", "title":"New", "condition":"A", "data":[{"refId":"A"}]}}]});
        let (status, body) = call(
            &pool,
            "POST",
            "/api/ruler/grafana/api/v1/rules/infra",
            admin,
            Some(payload),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        let (_, rule) = call(&pool, "GET", "/api/v1/provisioning/alert-rules/r", admin, None).await;
        assert_eq!(rule["isPaused"], true);
        assert_eq!(rule["missingSeriesEvalsToResolve"], 4);
        assert_eq!(rule["for"], "5m");
        assert_eq!(rule["keep_firing_for"], "2m");
        assert_eq!(rule["noDataState"], "OK");
        assert_eq!(rule["execErrState"], "OK");
    }

    #[sqlx::test]
    async fn frontend_renames_rule_with_reset_missing_series(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let original = json!({"uid":"r", "title":"Old", "folderUID":"infra", "ruleGroup":"g", "condition":"A", "data":[{"refId":"A"}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(original))
                .await
                .0,
            201
        );
        sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = $3")
            .bind(1_i64)
            .bind("rule")
            .bind("r")
            .execute(&pool)
            .await
            .unwrap();
        let payload = json!({"name":"g", "interval":"60s", "rules":[{"grafana_alert":{"uid":"r", "title":"New", "condition":"A", "data":[{"refId":"A"}], "no_data_state":"NoData", "exec_err_state":"Error", "is_paused":false, "missing_series_evals_to_resolve":0}, "for":"0s", "keep_firing_for":"0s", "annotations":{}, "labels":{}}]});
        let (status, body) = call(
            &pool,
            "POST",
            "/api/ruler/grafana/api/v1/rules/infra?subtype=cortex",
            admin,
            Some(payload),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        let (_, rule) = call(&pool, "GET", "/api/v1/provisioning/alert-rules/r", admin, None).await;
        assert_eq!(rule["title"], "New");
        assert!(rule.get("missingSeriesEvalsToResolve").is_none());
    }

    #[sqlx::test]
    async fn grafana_save_rejects_rule_from_folder_without_edit_access(pool: PgPool) {
        let admin = Some("superadmin");
        let user = Some("user");
        for (uid, title) in [("open", "Open"), ("closed", "Closed")] {
            assert_eq!(
                call(
                    &pool,
                    "POST",
                    "/api/folders",
                    admin,
                    Some(json!({"uid": uid, "title": title}))
                )
                .await
                .0,
                200
            );
        }
        let permissions = json!({"items": [{"role": "Viewer", "permission": 2}]});
        assert_eq!(
            call(&pool, "POST", "/api/folders/open/permissions", admin, Some(permissions))
                .await
                .0,
            200
        );
        let rule = json!({"uid":"other", "title":"Other", "folderUID":"closed", "ruleGroup":"original", "condition":"A", "for":"0s", "data":[{"refId":"A"}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                .await
                .0,
            201
        );
        sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = $3")
            .bind(1_i64)
            .bind("rule")
            .bind("other")
            .execute(&pool)
            .await
            .unwrap();
        let payload = json!({"name":"target", "interval":"1m", "rules":[{"grafana_alert":{"uid":"other", "title":"Taken", "condition":"A", "data":[{"refId":"A"}]}, "for":"0s"}]});
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/ruler/grafana/api/v1/rules/open",
                user,
                Some(payload)
            )
            .await
            .0,
            403
        );
        let (status, original) = call(&pool, "GET", "/api/v1/provisioning/alert-rules/other", admin, None).await;
        assert_eq!(status, 200);
        assert_eq!(original["folderUID"], "closed");
        assert_eq!(original["title"], "Other");
    }

    #[sqlx::test]
    async fn grafana_group_name_can_contain_slash(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let rule = json!({"uid":"slash", "title":"Slash", "folderUID":"infra", "ruleGroup":"team/disk", "condition":"A", "for":"5m", "data":[{"refId":"A"}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                .await
                .0,
            201
        );
        let (status, group) = call(
            &pool,
            "GET",
            "/api/ruler/grafana/api/v1/rules/infra/QUERY_GROUP?group=team%2Fdisk",
            admin,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(group["name"], "team/disk");
    }

    #[sqlx::test]
    async fn the_pages_list_change_and_delete_rules_a_data_source_keeps(pool: PgPool) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = got.clone();
        let app =
            axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                log.lock().unwrap().push(format!("{method} {} {body}", uri.path()));
                async move {
                    match uri.path() {
                        "/config/v1/rules" => "ns:\n- name: g\n  rules:\n  - alert: Down\n    expr: up == 0\n",
                        _ => "name: g\ninterval: 1m\nrules:\n- alert: Down\n  expr: up == 0\n",
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let admin = Some("superadmin");
        let source = json!({"name": "M", "uid": "m", "type": "prometheus", "access": "proxy", "url": url});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );

        let base = "/api/ruler/m/api/v1/rules";
        let (status, found) = call(&pool, "GET", base, admin, None).await;
        assert_eq!(status, 200, "{found}");
        assert_eq!(found["ns"][0]["rules"][0]["alert"], "Down", "{found}");
        let (status, found) = call(&pool, "GET", &format!("{base}/ns/g"), admin, None).await;
        assert_eq!((status, &found["interval"]), (200, &json!("1m")), "{found}");
        let group = json!({"name":"g", "interval":"5m", "rules":[{"alert":"Down", "expr":"up == 0"}]});
        let (status, reply) = call(&pool, "POST", &format!("{base}/ns"), admin, Some(group)).await;
        assert_eq!(status, 202, "{reply}");
        assert_eq!(call(&pool, "DELETE", &format!("{base}/ns/g"), admin, None).await.0, 202);
        let got = got.lock().unwrap();
        assert!(
            got.iter()
                .any(|one| one.starts_with("POST /config/v1/rules/ns") && one.contains("5m")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|one| one.starts_with("DELETE /config/v1/rules/ns/g")),
            "{got:?}"
        );
    }

    /// The pages keep rules by posting whole groups: create, edit, pause, move and delete.
    #[sqlx::test]
    async fn the_pages_keep_rules_through_group_saves(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({"name": "Prom", "uid": "p", "type": "prometheus", "access": "proxy",
            "url": "http://127.0.0.1:9"});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        let folder = json!({"uid":"infra", "title":"Infra"});
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let data = json!([
            {"refId":"A", "datasourceUid":"p", "relativeTimeRange":{"from":600,"to":0}, "model":{"refId":"A", "expr":"up"}},
            {"refId":"C", "datasourceUid":"__expr__", "model":{"refId":"C", "type":"threshold", "expression":"A",
                "conditions":[{"evaluator":{"type":"gt", "params":[5]}, "unloadEvaluator":{"type":"lt", "params":[3]}}]}}]);
        let alert = json!({"for":"5m", "labels":{"team":"ops"},
            "annotations":{"summary":"Load is high", "__dashboardUid__":"d", "__panelId__":"2"},
            "grafana_alert":{"title":"Load", "condition":"C", "data": data}});
        let recording = json!({"grafana_alert":{"title":"Load total", "condition":"", "data": data,
            "record":{"metric":"load:total", "from":"A", "target_datasource_uid":"p"}}});

        let path = "/api/ruler/grafana/api/v1/rules/infra";
        let group = async |interval: &str, rules: Vec<serde_json::Value>| {
            let body = json!({"name":"g", "interval": interval, "rules": rules});
            let (status, reply) = call(&pool, "POST", path, admin, Some(body)).await;
            assert_eq!(status, 202, "{reply}");
            let (status, found) = call(&pool, "GET", &format!("{path}/g"), admin, None).await;
            assert_eq!(status, 200, "{found}");
            found
        };
        let made = group("1m", vec![alert, recording]).await;
        let (alert, recording) = (made["rules"][0].clone(), made["rules"][1].clone());
        assert_eq!(alert["labels"]["team"], "ops", "{made}");
        assert_eq!(alert["annotations"]["__panelId__"], "2", "{made}");
        assert_eq!(
            alert["grafana_alert"]["data"][1]["model"]["conditions"][0]["unloadEvaluator"]["params"],
            json!([3])
        );
        assert_eq!(recording["grafana_alert"]["record"]["metric"], "load:total", "{made}");

        let mut renamed = recording.clone();
        renamed["grafana_alert"]["title"] = json!("Load sum");
        let mut paused = alert.clone();
        paused["grafana_alert"]["is_paused"] = json!(true);
        let changed = group("5m", vec![paused, renamed]).await;
        assert_eq!(changed["interval"], "300s", "{changed}");
        assert_eq!(changed["rules"][0]["grafana_alert"]["is_paused"], true, "{changed}");
        assert_eq!(
            changed["rules"][1]["grafana_alert"]["uid"],
            recording["grafana_alert"]["uid"]
        );
        assert_eq!(
            changed["rules"][1]["grafana_alert"]["record"]["metric"], "load:total",
            "{changed}"
        );

        // Leaving a rule out of its group deletes it.
        let left = group("5m", vec![changed["rules"][0].clone()]).await;
        assert_eq!(left["rules"].as_array().map(Vec::len), Some(1), "{left}");
        assert_eq!(left["rules"][0]["grafana_alert"]["title"], "Load", "{left}");
    }

    #[sqlx::test]
    async fn the_editor_runs_its_queries_and_downloads_the_unsaved_group(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({"name": "Test", "uid": "x", "type": "testdata"});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        let folder = json!({"uid":"infra", "title":"Infra"});
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let data = json!([
            {"refId":"A", "datasourceUid":"x", "relativeTimeRange":{"from":600,"to":0},
                "model":{"refId":"A", "scenarioId":"csv_metric_values", "stringInput":"1,3"}},
            {"refId":"B", "datasourceUid":"__expr__",
                "model":{"refId":"B", "type":"reduce", "expression":"A", "reducer":"last"}}]);
        let asked = json!({"data": data, "condition": "B"});
        let (status, found) = call(&pool, "POST", "/api/v1/eval", admin, Some(asked.clone())).await;
        assert_eq!(status, 200, "{found}");
        let values = &found["results"]["B"]["frames"][0]["data"]["values"];
        assert_eq!(
            values.as_array().and_then(|all| all.last()),
            Some(&json!([3.0])),
            "{found}"
        );
        assert_eq!(
            call(&pool, "POST", "/api/v1/eval", Some("user"), Some(asked)).await.0,
            403
        );
        // One failed query is told beside the others.
        let broken = json!({"data": [{"refId":"A", "datasourceUid":"x",
            "model":{"refId":"A", "scenarioId":"server_error_500"}}], "condition": "A"});
        let (status, found) = call(&pool, "POST", "/api/v1/eval", admin, Some(broken)).await;
        assert_eq!(status, 200, "{found}");
        assert!(found["results"]["A"]["error"].is_string(), "{found}");

        let group = json!({"name":"disk", "interval":"1m", "rules":[{"for":"5m", "labels":{"team":"ops"},
            "grafana_alert":{"title":"Disk full", "condition":"B", "data": data}}]});
        let path = "/api/ruler/grafana/api/v1/rules/infra/export/?format=json";
        let (status, file) = call(&pool, "POST", path, admin, Some(group)).await;
        assert_eq!(status, 200, "{file}");
        let rule = &file["groups"][0]["rules"][0];
        assert_eq!(
            (&rule["title"], &rule["labels"]["team"]),
            (&json!("Disk full"), &json!("ops")),
            "{file}"
        );
        let (status, saved) = call(&pool, "GET", "/api/v1/provisioning/alert-rules", admin, None).await;
        assert_eq!((status, saved), (200, json!([])));
    }

    #[sqlx::test]
    async fn the_editor_backtests_a_rule_over_past_times(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({"name": "Test", "uid": "x", "type": "testdata"});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        let folder = json!({"uid":"infra", "title":"Infra"});
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        // What the backtest panel of the frontend sends.
        let asked = json!({"from":"2026-12-24T07:00:00.000Z", "to":"2026-12-24T07:10:00.000Z", "interval":"1m",
            "condition":"B", "title":"Disk", "no_data_state":"NoData", "exec_err_state":"Error", "for":"2m",
            "labels":{"team":"ops"}, "namespace_uid":"infra", "rule_group":"g",
            "data":[{"refId":"A", "datasourceUid":"x", "relativeTimeRange":{"from":600,"to":0},
                    "model":{"scenarioId":"csv_metric_values", "stringInput":"3"}},
                {"refId":"B", "datasourceUid":"__expr__", "model":{"type":"reduce", "expression":"A", "reducer":"last"}}]});
        let path = "/api/v1/rule/backtest";
        let (status, frame) = call(&pool, "POST", path, admin, Some(asked.clone())).await;
        assert_eq!(status, 200, "{frame}");
        let names: Vec<&serde_json::Value> = frame["schema"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| &field["name"])
            .collect();
        assert_eq!(names, ["time", "line", "labels"], "{frame}");
        let times = &frame["data"]["values"][0];
        let lines = &frame["data"]["values"][1];
        assert_eq!(times[0], 1_798_095_600_000_i64, "{frame}");
        assert_eq!(
            (&lines[0]["previous"], &lines[0]["current"]),
            (&json!("Normal"), &json!("Pending")),
            "{frame}"
        );
        assert_eq!(times[1], 1_798_095_720_000_i64, "{frame}");
        assert_eq!(lines[1]["current"], "Alerting", "{frame}");
        assert_eq!(
            lines[1]["labels"],
            json!({"alertname":"Disk", "grafana_folder":"Infra", "team":"ops"}),
            "{frame}"
        );
        assert_eq!(lines[1]["values"], json!({"A":3.0, "B":3.0}), "{frame}");
        assert_eq!(times.as_array().map(Vec::len), Some(2), "{frame}");
        assert_eq!(
            call(&pool, "POST", path, Some("user"), Some(asked.clone())).await.0,
            403
        );
        let mut backwards = asked;
        backwards["to"] = json!("2026-12-24T06:00:00.000Z");
        assert_eq!(call(&pool, "POST", path, admin, Some(backwards)).await.0, 400);
        let (_, saved) = call(&pool, "GET", "/api/v1/provisioning/alert-rules", admin, None).await;
        assert_eq!(saved, json!([]));
    }

    #[sqlx::test]
    async fn frontend_previews_rule_without_saving(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({"name": "Test", "uid": "x", "type": "testdata"});
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let payload = json!({"folderUid":"infra", "folderTitle":"Infra", "rule": {
            "grafana_alert": {"uid":"N/A", "title":"Preview", "condition":"B", "no_data_state":"Alerting",
                "data":[{"refId":"A", "datasourceUid":"x", "relativeTimeRange":{"from":600,"to":0},
                "model":{"scenarioId":"csv_metric_values","stringInput":"1"}},
                {"refId":"B", "datasourceUid":"__expr__", "model":{"type":"reduce", "expression":"A", "reducer":"last"}}]},
            "for":"0s", "labels":{"team":"ops", "seen":"at {{ $values.A.Value }}"}, "annotations":{"summary":"value {{ $values.A.Value }}"}
        }});
        let (status, out) = call(&pool, "POST", "/api/v1/rule/test/grafana", admin, Some(payload.clone())).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out[0]["annotations"]["summary"], "value 1");
        assert_eq!(out[0]["labels"]["seen"], "at 1", "{out}");
        assert_eq!(out[0]["annotations"]["__values__"], r#"{"A":1.0,"B":1.0}"#, "{out}");
        assert_eq!(out[0]["labels"]["alertname"], "Preview", "{out}");
        let preview = async |scenario: &str, data: &str, pending: &str| {
            let mut asked = payload.clone();
            asked["rule"]["for"] = json!(pending);
            asked["rule"]["grafana_alert"]["no_data_state"] = json!("NoData");
            asked["rule"]["grafana_alert"]["exec_err_state"] = json!("Error");
            asked["rule"]["grafana_alert"]["data"][0]["model"] = json!({"scenarioId": scenario, "stringInput": data});
            let (status, out) = call(&pool, "POST", "/api/v1/rule/test/grafana", admin, Some(asked)).await;
            assert_eq!(status, 200, "{out}");
            assert_eq!(out.as_array().map(Vec::len), Some(1), "{out}");
            out[0].clone()
        };
        // An instance that does not breach is answered too, already ended.
        let quiet = preview("csv_metric_values", "0", "0s").await;
        assert_eq!(quiet["labels"]["alertname"], "Preview", "{quiet}");
        assert_eq!(quiet["startsAt"], quiet["endsAt"], "{quiet}");
        let firing = preview("csv_metric_values", "1", "0s").await;
        assert_ne!(firing["startsAt"], firing["endsAt"], "{firing}");
        let empty = preview("no_data_points", "", "0s").await;
        assert_eq!(empty["labels"]["alertname"], "DatasourceNoData", "{empty}");
        assert_eq!(empty["labels"]["rulename"], "Preview", "{empty}");
        // Waiting out the pending period, it keeps its own name and says why.
        let waiting = preview("no_data_points", "", "5m").await;
        assert_eq!(waiting["labels"]["alertname"], "Preview", "{waiting}");
        assert_eq!(waiting["annotations"]["grafana_state_reason"], "NoData", "{waiting}");
        let failed = preview("server_error_500", "", "0s").await;
        assert_eq!(failed["labels"]["alertname"], "DatasourceError", "{failed}");
        assert!(failed["annotations"]["Error"].is_string(), "{failed}");
        let mut unnamed = payload.clone();
        unnamed["rule"]["grafana_alert"]
            .as_object_mut()
            .unwrap()
            .remove("title");
        assert_eq!(
            call(&pool, "POST", "/api/v1/rule/test/grafana", admin, Some(unnamed))
                .await
                .0,
            200
        );
        let (status, saved) = call(&pool, "GET", "/api/v1/provisioning/alert-rules", admin, None).await;
        assert_eq!(status, 200);
        assert!(saved.as_array().unwrap().is_empty());
    }

    #[sqlx::test]
    async fn a_folder_is_paused_and_resumed_without_its_provisioned_rules(pool: PgPool) {
        let admin = Some("superadmin");
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let namespace = "/api/ruler/grafana/api/v1/rules/infra";
        let group = json!({ "name": "own", "interval": "1m", "rules": [{ "for": "0s", "grafana_alert": {
            "title": "own", "condition": "A", "data": [{ "refId": "A", "datasourceUid": "x" }] } }] });
        let (status, body) = call(&pool, "POST", namespace, admin, Some(group)).await;
        assert!(status < 300, "{status} {body}");
        let fixed = json!({ "uid": "fixed", "title": "fixed", "folderUID": "infra", "ruleGroup": "file",
            "condition": "A", "data": [{ "refId": "A", "datasourceUid": "x" }] });
        let provisioning = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", provisioning, admin, Some(fixed)).await.0, 201);

        // A plain rule that shares its group is left alone with it.
        let mixed = json!({ "uid": "mixed", "title": "mixed", "folderUID": "infra", "ruleGroup": "file",
            "condition": "A", "data": [{ "refId": "A", "datasourceUid": "x" }] });
        assert_eq!(call(&pool, "POST", provisioning, admin, Some(mixed)).await.0, 201);
        sqlx::query("DELETE FROM alert_provenance WHERE key = 'mixed'")
            .execute(&pool)
            .await
            .unwrap();
        let empty = json!({ "uid": "empty", "title": "Empty" });
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(empty)).await.0, 200);
        let none = "/api/ruler/grafana/api/v1/rules/empty";
        let (status, reply) = call(&pool, "PATCH", none, admin, Some(json!({ "is_paused": true }))).await;
        assert_eq!(status, 202, "{reply}");
        assert_eq!(
            reply,
            json!({ "message": "no rules to update in namespace", "updated": 0, "skipped": 0 })
        );
        assert_eq!(call(&pool, "PATCH", namespace, admin, Some(json!({}))).await.0, 400);

        for paused in [true, false] {
            let body = json!({ "is_paused": paused });
            assert_eq!(
                call(&pool, "PATCH", namespace, Some("user"), Some(body.clone()))
                    .await
                    .0,
                403
            );
            let (status, reply) = call(&pool, "PATCH", namespace, admin, Some(body)).await;
            assert_eq!(status, 202, "{reply}");
            assert_eq!(
                reply,
                json!({ "message": "rules updated successfully", "updated": 1, "skipped": 2 })
            );
            let found: Vec<(String, bool, bool)> = sqlx::query_as(
                "SELECT title, is_paused, (spec ->> 'isPaused')::boolean IS TRUE FROM alert_rule ORDER BY title",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(
                found,
                [
                    ("fixed".into(), false, false),
                    ("mixed".into(), false, false),
                    ("own".into(), paused, paused)
                ]
            );
        }
    }

    #[sqlx::test]
    async fn every_version_of_a_rule_has_a_number_to_compare_by(pool: PgPool) {
        let admin = Some("superadmin");
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let mut rule = json!({ "uid": "r", "title": "one", "folderUID": "infra", "ruleGroup": "g",
            "condition": "A", "data": [{ "refId": "A", "datasourceUid": "x" }] });
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", rules, admin, Some(rule.clone())).await.0, 201);
        for title in ["two", "three"] {
            rule["title"] = json!(title);
            let one = format!("{rules}/r");
            assert_eq!(call(&pool, "PUT", &one, admin, Some(rule.clone())).await.0, 200);
        }
        let (status, found) = call(&pool, "GET", "/api/ruler/grafana/api/v1/rule/r/versions", admin, None).await;
        assert_eq!(status, 200, "{found}");
        let found = found.as_array().unwrap();
        let titles: Vec<&str> = found
            .iter()
            .filter_map(|v| v["grafana_alert"]["title"].as_str())
            .collect();
        assert_eq!(titles, ["three", "two", "one"]);
        // The page picks any two by these numbers, so each has its own.
        let numbers: std::collections::BTreeSet<i64> = found
            .iter()
            .filter_map(|v| v["grafana_alert"]["version"].as_i64())
            .collect();
        assert_eq!(numbers.len(), 3);
    }
}
