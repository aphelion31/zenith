//! Search alerting resources for the rule list.
use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, within};
use crate::{
    alerting::{rules, status},
    error::Error,
    session::Session,
};

pub struct SearchError(Error, Option<String>);

impl IntoResponse for SearchError {
    fn into_response(self) -> Response {
        match self.1 {
            Some(field) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
                "kind":"Status", "apiVersion":"v1", "status":"Failure", "reason":"Invalid", "code":422,
                "message":format!("SearchQuery.search.grafana.app is invalid: {field}: Invalid value"),
                "details":{"group":"search.grafana.app", "kind":"SearchQuery", "causes":[{"reason":"FieldValueInvalid", "field":field, "message":"Invalid value"}]}
            }))).into_response(),
            None => self.0.into_response(),
        }
    }
}

async fn checked_search(
    me: Session,
    pool: PgPool,
    namespace: String,
    query: Value,
    recording: bool,
) -> Result<Json<Value>, SearchError> {
    within(&me, &namespace).map_err(|e| SearchError(e, None))?;
    for (key, expected) in [("apiVersion", "search.grafana.app/v0alpha1"), ("kind", "SearchQuery")] {
        if query.get(key).and_then(Value::as_str) != Some(expected) {
            return Err(SearchError(BAD, Some(key.to_owned())));
        }
    }
    if let Some(node) = query.get("where") {
        let leaves: Vec<(&Value, String)> = match node.get("and").and_then(Value::as_array) {
            Some(children) => children
                .iter()
                .enumerate()
                .map(|(i, child)| (child, format!("where.and[{i}]")))
                .collect(),
            None => vec![(node, "where".to_owned())],
        };
        for (leaf, path) in leaves {
            if let Some(filter) = leaf.get("filter") {
                let field = filter["field"].as_str().unwrap_or("");
                let bad_field = ![
                    "name",
                    "type",
                    "notificationType",
                    "folder",
                    "datasourceUIDs",
                    "labels",
                    "paused",
                    "dashboardUID",
                    "panelID",
                    "receiver",
                    "routingTree",
                    "state",
                    "health",
                    "metric",
                    "targetDatasourceUID",
                ]
                .contains(&field);
                if bad_field {
                    return Err(SearchError(BAD, Some(format!("{path}.filter.field"))));
                }
                let op = filter["operator"].as_str().unwrap_or("");
                if op != "In" && !(op == "NotIn" && ["labels", "state", "health"].contains(&field)) {
                    return Err(SearchError(BAD, Some(format!("{path}.filter.operator"))));
                }
                if filter["values"].as_array().is_none_or(|values| values.is_empty()) {
                    return Err(SearchError(BAD, Some(format!("{path}.filter.values"))));
                }
                if let Some(values) = filter["values"].as_array() {
                    for (index, value) in values.iter().enumerate() {
                        let Some(value) = value.as_str() else { continue };
                        let invalid = value.is_empty()
                            || value.contains('*')
                            || match field {
                                "paused" => ![
                                    "true", "false", "1", "0", "TRUE", "FALSE", "True", "False", "T", "F", "t", "f",
                                ]
                                .contains(&value),
                                "panelID" => value.parse::<i64>().map_or(true, |id| id == 0),
                                "type" => !["alertrule", "recordingrule"].contains(&value),
                                "notificationType" => !["SimplifiedRouting", "NamedRoutingTree"].contains(&value),
                                "labels" => value.starts_with('!') || value.contains("!="),
                                "datasourceUIDs" => {
                                    !value
                                        .bytes()
                                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                                        || ["__expr__", "-100", "__ml__"].contains(&value)
                                }
                                _ => false,
                            };
                        if invalid {
                            return Err(SearchError(BAD, Some(format!("{path}.filter.values[{index}]"))));
                        }
                    }
                }
            }
            if let Some(text) = leaf.get("text")
                && text["value"]
                    .as_str()
                    .is_none_or(|value| value.trim().is_empty() || value.contains(['*', '%']))
            {
                return Err(SearchError(BAD, Some(format!("{path}.text.value"))));
            }
            if let Some(regex) = leaf.get("regex") {
                if regex["field"].as_str() != Some("labels") {
                    return Err(SearchError(BAD, Some(format!("{path}.regex.field"))));
                }
                if matches_where(leaf, &json!({}), 1).is_err() {
                    return Err(SearchError(BAD, Some(format!("{path}.regex.pattern"))));
                }
            }
        }
        if let Some(and) = node.get("and").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            for (index, child) in and.iter().enumerate() {
                let field = child.pointer("/filter/field").and_then(Value::as_str);
                let duplicate = field.is_some_and(|field| field != "labels" && !seen.insert(field));
                let text = child.get("text").is_some() && !seen.insert("\0text");
                if duplicate || text {
                    let suffix = if duplicate { "filter.field" } else { "text" };
                    return Err(SearchError(BAD, Some(format!("where.and[{index}].{suffix}"))));
                }
            }
        }
        if matches_where(node, &json!({}), 0).is_err() {
            return Err(SearchError(
                BAD,
                Some(
                    if node.get("filter").is_some() {
                        "where.filter.field"
                    } else {
                        "where"
                    }
                    .to_owned(),
                ),
            ));
        }
    }
    search(me, pool, namespace, query, recording).await.map_err(|e| {
        let invalid = e.status() == StatusCode::BAD_REQUEST;
        SearchError(e, invalid.then_some("query".to_owned()))
    })
}

pub async fn alerts(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(query): Json<Value>,
) -> Result<Json<Value>, SearchError> {
    checked_search(me, pool, namespace, query, false).await
}

pub async fn recordings(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(query): Json<Value>,
) -> Result<Json<Value>, SearchError> {
    checked_search(me, pool, namespace, query, true).await
}

async fn search(
    me: Session,
    pool: PgPool,
    namespace: String,
    query: Value,
    recording: bool,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let obj = query.as_object().ok_or(BAD)?;
    if obj.keys().any(|key| {
        ![
            "apiVersion",
            "kind",
            "where",
            "sort",
            "fields",
            "limit",
            "continue",
            "labelSelector",
        ]
        .contains(&key.as_str())
    }) {
        return Err(BAD);
    }
    let selector = obj.get("labelSelector").filter(|value| !value.is_null());
    if let Some(selector) = selector {
        matches_group(selector, "")?;
    }
    let sort = obj.get("sort").map(|value| value.as_array().ok_or(BAD)).transpose()?;
    if sort.is_some_and(|sort| {
        sort.iter().any(|item| {
            let Some(item) = item.as_object() else { return true };
            item.keys().any(|key| key != "field" && key != "direction")
                || !matches!(item.get("field").and_then(Value::as_str), Some("name" | "title"))
                || !matches!(item.get("direction").and_then(Value::as_str), Some("asc" | "desc"))
        })
    }) {
        return Err(BAD);
    }
    let size = match obj.get("limit") {
        None => 100,
        Some(v) => {
            let n = v.as_u64().ok_or(BAD)?;
            if n == 0 { 100 } else { n.min(500) as usize }
        }
    };
    let offset = match obj.get("continue") {
        None | Some(Value::Null) => 0,
        Some(token) => {
            let token = token.as_str().ok_or(BAD)?;
            let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| BAD)?;
            let value = std::str::from_utf8(&bytes)
                .map_err(|_| BAD)?
                .parse::<usize>()
                .map_err(|_| BAD)?;
            if value == 0 {
                return Err(BAD);
            }
            value
        }
    };
    let fields = obj.get("fields").map(|v| v.as_array().ok_or(BAD)).transpose()?;
    if fields.is_some_and(|fields| {
        fields.iter().any(|v| {
            !v.as_str().is_some_and(|name| {
                [
                    "type",
                    "for",
                    "keepFiringFor",
                    "title",
                    "folder",
                    "paused",
                    "state",
                    "health",
                    "lastError",
                    "annotations",
                    "labels",
                    "datasourceUIDs",
                    "dashboardUID",
                    "panelID",
                    "receiver",
                    "routingTree",
                    "interval",
                    "totalsHealthy",
                    "totalsFiring",
                    "totalsPending",
                    "totalsRecovering",
                    "totalsNoData",
                    "totalsError",
                    "notificationType",
                    "metric",
                    "targetDatasourceUID",
                ]
                .contains(&name)
            })
        })
    }) {
        return Err(BAD);
    }
    let Json(found) = rules::list(me.clone(), State(pool.clone())).await?;
    let Json(states) = status::rules(me, State(pool), Query(vec![])).await?;
    let mut by_uid = HashMap::new();
    let mut intervals = HashMap::new();
    for group in states["data"]["groups"].as_array().into_iter().flatten() {
        for row in group["rules"].as_array().into_iter().flatten() {
            if let Some(uid) = row["uid"].as_str() {
                by_uid.insert(uid.to_owned(), row.clone());
                if let Some(interval) = group["interval"].as_i64() {
                    intervals.insert(uid.to_owned(), interval);
                }
            }
        }
    }
    let mut hits = Vec::new();
    for rule in found.into_iter().filter(|rule| rule.record.is_some() == recording) {
        if let Some(selector) = selector
            && !matches_group(selector, &rule.rule_group)?
        {
            continue;
        }
        let state = by_uid.get(&rule.uid).cloned().unwrap_or_default();
        let labels: Vec<String> = rule
            .labels
            .iter()
            .flat_map(|(k, v)| [k.clone(), format!("{k}={v}")])
            .collect();
        let mut seen = HashSet::new();
        let datasource_uids: Vec<_> = rule
            .data
            .iter()
            .map(|q| &q.datasource_uid)
            .filter(|uid| {
                !uid.is_empty() && !["__expr__", "-100", "__ml__"].contains(&uid.as_str()) && seen.insert(*uid)
            })
            .collect();
        let mut data = json!({"title":rule.title,"folder":rule.folder_uid,"paused":rule.is_paused,"labels":labels,
            "annotations":serde_json::to_string(&rule.annotations).map_err(|_| BAD)?,
            "datasourceUIDs":datasource_uids,
            "dashboardUID":rule.annotations.get("__dashboardUid__"), "panelID":rule.annotations.get("__panelId__")});
        data["name"] = json!(rule.uid);
        data["type"] = json!(if recording { "recordingrule" } else { "alertrule" });
        if rules::seconds(&rule.pending).is_some_and(|seconds| seconds > 0) {
            data["for"] = json!(rule.pending);
        }
        if rules::seconds(&rule.keep_firing).is_some_and(|seconds| seconds > 0) {
            data["keepFiringFor"] = json!(rule.keep_firing);
        }
        if let Some(interval) = intervals.get(&rule.uid) {
            data["interval"] = json!(format!("{interval}s"));
        }
        if let Some(record) = &rule.record {
            data["metric"] = json!(record.metric);
            data["targetDatasourceUID"] = json!(record.target_datasource_uid);
        }
        if let Some(settings) = &rule.notification_settings {
            data["receiver"] = json!(settings.receiver);
            data["routingTree"] = json!(settings.policy);
            data["notificationType"] = json!(if settings.policy.is_empty() {
                "SimplifiedRouting"
            } else {
                "NamedRoutingTree"
            });
        }
        if rule.is_paused {
            data["health"] = json!("Paused");
        } else if !state["lastEvaluation"].is_null() {
            data["health"] = json!(match state["health"].as_str().unwrap_or("") {
                "ok" if recording => "Recording",
                "ok" => "OK",
                "error" => "Error",
                "nodata" => "NoData",
                _ => "Unknown",
            });
            if !recording {
                data["state"] = json!(match state["state"].as_str().unwrap_or("") {
                    "firing"
                        if state["totals"]["alerting"].as_u64().unwrap_or(0) == 0
                            && state["totals"]["recovering"].as_u64().unwrap_or(0) > 0 =>
                        "Recovering",
                    "firing" => "Firing",
                    "pending" => "Pending",
                    _ => "Healthy",
                });
                let mut counts = [0_u64; 6];
                for alert in state["alerts"].as_array().into_iter().flatten() {
                    let name = alert["state"].as_str().unwrap_or("");
                    let index = if name.contains("(NoData)") {
                        4
                    } else if name.contains("(Error)") {
                        5
                    } else {
                        match name {
                            "Normal" => 0,
                            "Alerting" => 1,
                            "Pending" => 2,
                            "Recovering" => 3,
                            _ => continue,
                        }
                    };
                    counts[index] += 1;
                }
                for (name, count) in [
                    "totalsHealthy",
                    "totalsFiring",
                    "totalsPending",
                    "totalsRecovering",
                    "totalsNoData",
                    "totalsError",
                ]
                .into_iter()
                .zip(counts)
                {
                    if count > 0 {
                        data[name] = json!(count);
                    }
                }
            }
            data["lastError"] = state["lastError"].clone();
        }
        if let Some(map) = data.as_object_mut() {
            map.retain(|_, value| !value.is_null() && value.as_str() != Some(""));
        }
        if let Some(where_) = obj.get("where")
            && !matches_where(where_, &data, 0)?
        {
            continue;
        }
        let selected = match fields {
            Some(fields) if !fields.is_empty() => fields
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|name| data.get(name).map(|v| (name.to_owned(), v.clone())))
                .collect(),
            _ => ["title", "folder"]
                .into_iter()
                .filter_map(|name| data.get(name).map(|v| (name.to_owned(), v.clone())))
                .collect(),
        };
        hits.push((rule.title, rule.uid, Value::Object(selected)));
    }
    hits.sort_by(|a, b| {
        if let Some(sort) = sort {
            for item in sort {
                let order = if item["field"] == "name" {
                    a.1.cmp(&b.1)
                } else {
                    a.0.to_lowercase().cmp(&b.0.to_lowercase())
                };
                if !order.is_eq() {
                    return if item["direction"] == "desc" {
                        order.reverse()
                    } else {
                        order
                    };
                }
            }
            if !sort.is_empty() {
                return a.1.cmp(&b.1);
            }
        }
        a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.1.cmp(&b.1))
    });
    let total = hits.len();
    let items: Vec<Value> = hits.into_iter().skip(offset).take(size).map(|(_,uid,fields)| json!({"resource":{"group":"rules.alerting.grafana.app","resource":if recording {"recordingrules"} else {"alertrules"},"kind":if recording {"RecordingRule"} else {"AlertRule"},"name":uid},"fields":fields})).collect();
    let mut metadata = json!({"totalHits":total,"totalHitsRelation":"eq"});
    if offset.saturating_add(items.len()) < total && !items.is_empty() {
        metadata["continue"] = json!(URL_SAFE_NO_PAD.encode((offset + items.len()).to_string()));
    }
    Ok(Json(
        json!({"apiVersion":"search.grafana.app/v0alpha1","kind":"SearchResults","metadata":metadata,"items":items}),
    ))
}

fn valid_selector_value(value: &str) -> bool {
    value.len() <= 63
        && (value.is_empty()
            || (value.as_bytes()[0].is_ascii_alphanumeric()
                && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || [b'-', b'_', b'.'].contains(&c))))
}

fn matches_group(selector: &Value, group: &str) -> Result<bool, Error> {
    let selector = selector.as_object().ok_or(BAD)?;
    if selector
        .keys()
        .any(|key| key != "matchLabels" && key != "matchExpressions")
    {
        return Err(BAD);
    }
    let mut selected = true;
    let mut seen = false;
    if let Some(labels) = selector.get("matchLabels") {
        for (key, value) in labels.as_object().ok_or(BAD)? {
            if key != "grafana.com/group" {
                return Err(BAD);
            }
            let value = value.as_str().filter(|value| valid_selector_value(value)).ok_or(BAD)?;
            selected &= value == group;
            seen = true;
        }
    }
    if let Some(expressions) = selector.get("matchExpressions") {
        for expression in expressions.as_array().ok_or(BAD)? {
            let object = expression.as_object().ok_or(BAD)?;
            if seen
                || object
                    .keys()
                    .any(|key| !["key", "operator", "values"].contains(&key.as_str()))
                || expression["key"] != "grafana.com/group"
            {
                return Err(BAD);
            }
            let values = expression["values"].as_array().ok_or(BAD)?;
            if values.is_empty()
                || values
                    .iter()
                    .any(|value| value.as_str().is_none_or(|value| !valid_selector_value(value)))
            {
                return Err(BAD);
            }
            let found = values.iter().any(|value| value.as_str() == Some(group));
            selected &= match expression["operator"].as_str() {
                Some("In") => found,
                Some("NotIn") => !found,
                _ => return Err(BAD),
            };
            seen = true;
        }
    }
    Ok(selected)
}

fn matches_where(node: &Value, data: &Value, depth: usize) -> Result<bool, Error> {
    if depth > 1 {
        return Err(BAD);
    }
    let object = node.as_object().ok_or(BAD)?;
    if object.len() != 1 {
        return Err(BAD);
    }
    if let Some(and) = object.get("and") {
        let mut result = true;
        let children = and.as_array().ok_or(BAD)?;
        if children.is_empty() {
            return Err(BAD);
        }
        for child in children {
            result &= matches_where(child, data, depth + 1)?;
        }
        return Ok(result);
    }
    if let Some(text) = object.get("text") {
        let text = text.as_object().ok_or(BAD)?;
        if text.keys().any(|k| k != "value") {
            return Err(BAD);
        }
        let value = text.get("value").and_then(Value::as_str).ok_or(BAD)?;
        if value.trim().is_empty() || value.contains(['*', '%']) {
            return Err(BAD);
        }
        let title = data["title"].as_str().unwrap_or("").to_lowercase();
        let query = value.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        let long: Vec<_> = words.iter().copied().filter(|word| word.len() >= 3).collect();
        return Ok(if long.is_empty() { &words } else { &long }
            .iter()
            .all(|word| title.contains(word)));
    }
    if let Some(regex) = object.get("regex") {
        let regex = regex.as_object().ok_or(BAD)?;
        if regex
            .keys()
            .any(|k| !["field", "pattern", "negate"].contains(&k.as_str()))
            || regex.get("field").and_then(Value::as_str) != Some("labels")
        {
            return Err(BAD);
        }
        let pattern = regex.get("pattern").and_then(Value::as_str).ok_or(BAD)?;
        let (key, pattern) = pattern.split_once('=').filter(|(key, _)| !key.is_empty()).ok_or(BAD)?;
        let compiled = regex::RegexBuilder::new(&format!("^(?:{pattern})$"))
            .size_limit(1 << 20)
            .build()
            .map_err(|_| BAD)?;
        let negate = regex
            .get("negate")
            .map(|v| v.as_bool().ok_or(BAD))
            .transpose()?
            .unwrap_or(false);
        let value = data["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(|label| label.strip_prefix(key).and_then(|tail| tail.strip_prefix('=')))
            .unwrap_or("");
        let hit = compiled.is_match(value);
        return Ok(hit != negate);
    }
    if let Some(filter) = object.get("filter") {
        let filter = filter.as_object().ok_or(BAD)?;
        if filter
            .keys()
            .any(|k| !["field", "operator", "values"].contains(&k.as_str()))
        {
            return Err(BAD);
        }
        let field = filter.get("field").and_then(Value::as_str).ok_or(BAD)?;
        let op = filter.get("operator").and_then(Value::as_str).ok_or(BAD)?;
        let values = filter.get("values").and_then(Value::as_array).ok_or(BAD)?;
        if values.is_empty()
            || values.iter().any(|v| !v.is_string())
            || ([
                "labels",
                "type",
                "paused",
                "dashboardUID",
                "panelID",
                "receiver",
                "notificationType",
                "routingTree",
                "metric",
                "targetDatasourceUID",
            ]
            .contains(&field)
                && values.len() != 1)
        {
            return Err(BAD);
        }
        let value = &data[field];
        if field == "labels" {
            let wanted = values[0].as_str().ok_or(BAD)?;
            let labels = value.as_array();
            let contains =
                |term: &str| labels.is_some_and(|items| items.iter().any(|item| item.as_str() == Some(term)));
            let hit = if let Some((key, expected)) = wanted.split_once("!=") {
                !contains(&format!("{key}={expected}"))
            } else if let Some(key) = wanted.strip_prefix('!') {
                !contains(key)
            } else {
                contains(wanted)
            };
            return Ok(if op == "NotIn" { !hit } else { hit });
        }
        let hit = values.iter().filter_map(Value::as_str).any(|wanted| match value {
            Value::Array(v) => v.iter().any(|one| one.as_str() == Some(wanted)),
            Value::Bool(v) if field == "paused" => match wanted {
                "1" | "t" | "T" | "TRUE" | "True" => *v,
                "0" | "f" | "F" | "FALSE" | "False" => !*v,
                _ => wanted == v.to_string(),
            },
            Value::String(v) if field == "panelID" => wanted.parse::<i64>().ok() == v.parse::<i64>().ok(),
            Value::String(v) => v == wanted,
            _ => false,
        });
        return Ok(if op == "NotIn" { !hit } else { hit });
    }
    Err(BAD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    #[test]
    fn label_regex_matches_complete_values_and_missing_labels() {
        let data = json!({"labels":["team", "team=ops"]});
        let node = |pattern: &str, negate| json!({"regex":{"field":"labels", "pattern":pattern, "negate":negate}});
        assert!(matches_where(&node("team=ops", false), &data, 0).unwrap());
        assert!(!matches_where(&node("team=op", false), &data, 0).unwrap());
        assert!(matches_where(&node("missing=.*", false), &data, 0).unwrap());
        assert!(!matches_where(&node("missing=.*", true), &data, 0).unwrap());
    }

    #[test]
    fn search_text_matches_words_and_label_negations() {
        let data = json!({"title":"Critical disk storage", "labels":["team", "team=ops"]});
        assert!(matches_where(&json!({"text":{"value":"storage disk"}}), &data, 0).unwrap());
        assert!(matches_where(&json!({"text":{"value":"disk a"}}), &data, 0).unwrap());
        assert!(
            matches_where(
                &json!({"filter":{"field":"labels","operator":"In","values":["team!=dev"]}}),
                &data,
                0
            )
            .unwrap()
        );
        assert!(
            matches_where(
                &json!({"filter":{"field":"labels","operator":"In","values":["!missing"]}}),
                &data,
                0
            )
            .unwrap()
        );
        assert!(
            matches_where(
                &json!({"filter":{"field":"labels","operator":"In","values":["team", "other"]}}),
                &data,
                0
            )
            .is_err()
        );
    }

    #[sqlx::test]
    async fn search_reports_recovering_instance_counts(pool: PgPool) {
        let admin = Some("superadmin");
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        let rule = json!({"uid":"recover", "title":"Recover", "folderUID":"search", "ruleGroup":"g", "condition":"A", "data":[{"refId":"A"}]});
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"search","title":"Search"}))
            )
            .await
            .0,
            200
        );
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                .await
                .0,
            201
        );
        sqlx::query("UPDATE alert_rule SET evaluated_at = now() WHERE uid = $1")
            .bind("recover")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries) SELECT org_id, uid, $1, $2, $3, $4, '', 0, $5 FROM alert_rule WHERE uid = $6")
            .bind("host").bind(json!({})).bind(json!({"state":"Recovering", "fired":100, "since":200})).bind(1.0_f64).bind(json!({})).bind("recover").execute(&pool).await.unwrap();
        let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "fields":["state","totalsRecovering","totalsFiring"], "where":{"filter":{"field":"state","operator":"In","values":["Recovering"]}}});
        let (code, result) = call(&pool, "POST", path, admin, Some(query)).await;
        assert_eq!(code, 200, "{result}");
        assert_eq!(result["metadata"]["totalHits"], 1, "{result}");
        assert_eq!(result["items"][0]["fields"]["totalsRecovering"], 1, "{result}");
    }

    #[sqlx::test]
    async fn search_rejects_duplicate_filter_fields(pool: PgPool) {
        let admin = Some("superadmin");
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        let duplicate = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "where":{"and":[{"filter":{"field":"folder","operator":"In","values":["search"]}}, {"filter":{"field":"folder","operator":"In","values":["search"]}}]}});
        let (code, result) = call(&pool, "POST", path, admin, Some(duplicate)).await;
        assert_eq!(code, 422, "{result}");
        assert_eq!(result["details"]["causes"][0]["field"], "where.and[1].filter.field");
    }

    #[sqlx::test]
    async fn search_rejects_invalid_filter_values_with_field_paths(pool: PgPool) {
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        for (field, value) in [
            ("paused", "maybe"),
            ("panelID", "0"),
            ("type", "unknown"),
            ("labels", "team!=ops"),
            ("folder", "*"),
        ] {
            let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "where":{"filter":{"field":field,"operator":"In","values":[value]}}});
            let (code, result) = call(&pool, "POST", path, Some("superadmin"), Some(query)).await;
            assert_eq!(code, 422, "{field}: {result}");
            assert_eq!(result["details"]["causes"][0]["field"], "where.filter.values[0]");
        }
    }

    #[sqlx::test]
    async fn invalid_search_status_identifies_the_query_kind(pool: PgPool) {
        let query =
            json!({"apiVersion":"search.grafana.app/v0alpha1","kind":"SearchQuery", "where":{"text":{"value":"*"}}});
        let (code, body) = call(
            &pool,
            "POST",
            "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules",
            Some("superadmin"),
            Some(query),
        )
        .await;
        assert_eq!(code, 422, "{body}");
        assert_eq!(body["details"]["group"], "search.grafana.app");
        assert_eq!(body["details"]["kind"], "SearchQuery");
        assert!(body["message"].as_str().unwrap().contains("where.text.value"));
    }

    #[sqlx::test]
    async fn search_reports_specific_validation_paths(pool: PgPool) {
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        for (node, field) in [
            (
                json!({"filter":{"field":"folder","operator":"NotIn","values":["x"]}}),
                "where.filter.operator",
            ),
            (
                json!({"filter":{"field":"folder","operator":"In","values":[]}}),
                "where.filter.values",
            ),
            (json!({"text":{"value":"*"}}), "where.text.value"),
            (
                json!({"regex":{"field":"labels","pattern":"broken"}}),
                "where.regex.pattern",
            ),
            (
                json!({"and":[{"filter":{"field":"bogus","operator":"In","values":["x"]}}]}),
                "where.and[0].filter.field",
            ),
        ] {
            let query = json!({"apiVersion":"search.grafana.app/v0alpha1","kind":"SearchQuery","where":node});
            let (code, body) = call(&pool, "POST", path, Some("superadmin"), Some(query)).await;
            assert_eq!(code, 422, "{body}");
            assert_eq!(body["details"]["causes"][0]["field"], field, "{body}");
        }
    }

    #[sqlx::test]
    async fn search_rejects_invalid_group_selector_values(pool: PgPool) {
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        for selector in [
            json!({"matchLabels":{"grafana.com/group":"bad*name"}}),
            json!({"matchExpressions":[{"key":"grafana.com/group","operator":"In","values":["bad value"]}]}),
        ] {
            let query =
                json!({"apiVersion":"search.grafana.app/v0alpha1","kind":"SearchQuery","labelSelector":selector});
            let (status, result) = call(&pool, "POST", path, Some("superadmin"), Some(query)).await;
            assert_eq!(status, 422, "{result}");
        }
    }

    #[sqlx::test]
    async fn search_selects_rule_group_metadata(pool: PgPool) {
        let admin = Some("superadmin");
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"folder","title":"Folder"}))
            )
            .await
            .0,
            200
        );
        for (uid, group) in [("one", "first"), ("two", "second")] {
            let rule = json!({"uid":uid, "title":uid, "folderUID":"folder", "ruleGroup":group, "condition":"A", "data":[{"refId":"A"}]});
            assert_eq!(
                call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                    .await
                    .0,
                201
            );
        }
        let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "labelSelector":{"matchLabels":{"grafana.com/group":"first"}}});
        let (code, result) = call(&pool, "POST", path, admin, Some(query)).await;
        assert_eq!(code, 200, "{result}");
        assert_eq!(result["metadata"]["totalHits"], 1, "{result}");
        assert_eq!(result["items"][0]["resource"]["name"], "one");
        let expression = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "labelSelector":{"matchExpressions":[{"key":"grafana.com/group","operator":"NotIn","values":["first"]}]}});
        let (code, result) = call(&pool, "POST", path, admin, Some(expression)).await;
        assert_eq!(code, 200, "{result}");
        assert_eq!(result["items"][0]["resource"]["name"], "two");
        let invalid = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "labelSelector":{"matchLabels":{"other":"first"}}});
        assert_eq!(call(&pool, "POST", path, admin, Some(invalid)).await.0, 422);
    }

    #[sqlx::test]
    async fn search_filters_pages_and_respects_folder_access(pool: PgPool) {
        let admin = Some("superadmin");
        for folder in ["open", "closed"] {
            assert_eq!(
                call(
                    &pool,
                    "POST",
                    "/api/folders",
                    admin,
                    Some(json!({"uid":folder,"title":folder}))
                )
                .await
                .0,
                200
            );
        }
        for (uid, title, folder) in [("a", "Alpha", "open"), ("b", "Beta", "open"), ("c", "Secret", "closed")] {
            let rule = json!({"uid":uid,"title":title,"folderUID":folder,"ruleGroup":"g","condition":"A", "labels":{"team":"ops"},"data":[{"refId":"A"}]});
            assert_eq!(
                call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                    .await
                    .0,
                201
            );
        }
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders/closed/permissions",
                admin,
                Some(json!({"items":[]}))
            )
            .await
            .0,
            200
        );
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
        let filtered = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "where":{"and":[{"filter":{"field":"name", "operator":"In", "values":["b"]}}, {"filter":{"field":"type", "operator":"In", "values":["alertrule"]}}]}});
        let (code, filtered) = call(&pool, "POST", path, Some("user"), Some(filtered)).await;
        assert_eq!(code, 200, "{filtered}");
        assert_eq!(filtered["metadata"]["totalHits"], 1);
        assert_eq!(filtered["items"][0]["resource"]["name"], "b");
        let default_query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "fields":[], "sort":[{"field":"name", "direction":"desc"}]});
        let (code, defaults) = call(&pool, "POST", path, Some("user"), Some(default_query)).await;
        assert_eq!(code, 200, "{defaults}");
        assert_eq!(defaults["items"][0]["resource"]["name"], "b");
        assert_eq!(defaults["items"][0]["fields"]["title"], "Beta");
        assert_eq!(defaults["items"][0]["fields"]["folder"], "open");
        let projection = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "fields":["type", "for", "keepFiringFor", "datasourceUIDs", "lastError"]});
        let (code, projected) = call(&pool, "POST", path, Some("user"), Some(projection)).await;
        assert_eq!(code, 200, "{projected}");
        assert_eq!(projected["items"][0]["fields"]["type"], "alertrule");
        assert!(projected["items"][0]["fields"].get("lastError").is_none());
        assert!(projected["items"][0]["fields"].get("for").is_none());
        let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "fields":["title","folder","labels","interval"],"limit":1,"sort":[{"field":"title","direction":"asc"}],
            "where":{"filter":{"field":"labels","operator":"In","values":["team=ops"]}}});
        let (status, first) = call(&pool, "POST", path, Some("user"), Some(query.clone())).await;
        assert_eq!(status, 200, "{first}");
        assert_eq!(first["metadata"]["totalHits"], 2);
        assert_eq!(first["items"][0]["resource"]["name"], "a");
        assert_eq!(first["items"][0]["fields"]["interval"], "60s");
        let mut next = query.clone();
        next["continue"] = first["metadata"]["continue"].clone();
        let second = call(&pool, "POST", path, Some("user"), Some(next)).await.1;
        assert_eq!(second["items"][0]["resource"]["name"], "b");
        assert!(second["metadata"].get("continue").is_none());
        let invalid = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "where":{"filter":{"field":"unknown","operator":"In","values":["x"]}}});
        let (status, body) = call(&pool, "POST", path, Some("user"), Some(invalid)).await;
        assert_eq!(status, 422);
        assert_eq!(body["details"]["causes"][0]["field"], "where.filter.field");
        assert_eq!(
            call(&pool, "POST", &path.replace("default", "org-2"), admin, Some(query))
                .await
                .0,
            403
        );
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/datasources",
                admin,
                Some(json!({"uid":"target", "name":"Target", "type":"prometheus", "url":"http://localhost:9090"}))
            )
            .await
            .0,
            200
        );
        let record = json!({"uid":"rec", "title":"Record", "folderUID":"open", "ruleGroup":"g",
            "data":[{"refId":"A", "datasourceUid":"__expr__"}, {"refId":"B", "datasourceUid":"target"}, {"refId":"C", "datasourceUid":"target"}], "record":{"metric":"load:sum", "from":"A", "targetDatasourceUid":"target"}});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(record))
                .await
                .0,
            201
        );
        let path = path.replace("searchAlertRules", "searchRecordingRules");
        let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "fields":["title","metric","targetDatasourceUID","datasourceUIDs"],
            "where":{"filter":{"field":"metric","operator":"In","values":["load:sum"]}}});
        let (status, result) = call(&pool, "POST", &path, Some("user"), Some(query)).await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["items"][0]["fields"]["metric"], "load:sum");
        assert_eq!(result["items"][0]["fields"]["datasourceUIDs"], json!(["target"]));
    }
}
