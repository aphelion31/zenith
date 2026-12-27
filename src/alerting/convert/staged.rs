//! An import that was not promoted yet: what the frontend shows of it, and taking all of it back.
//! Read from the marks in `alert_provenance`, so no copy of the file and its passwords is kept.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::alertmanager;
use crate::{
    alerting::{alertmanager_sync, inhibitions, policies, templates},
    error::Error,
    session::Session,
};

async fn marked(pool: &PgPool, org_id: i64, identifier: &str, kind: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT key FROM alert_provenance
         WHERE org_id = $1 AND source = $2 AND kind = $3 AND provenance = 'converted_prometheus' ORDER BY key",
    )
    .bind(org_id)
    .bind(identifier)
    .bind(kind)
    .fetch_all(pool)
    .await
}

/// The import the pages offer to promote or revert, as an `extra_config` entry. Its configuration only
/// names things and their kinds.
pub(crate) async fn summary(pool: &PgPool, org_id: i64) -> Result<Option<Value>, Error> {
    let identifier: Option<String> = sqlx::query_scalar(
        "SELECT source FROM alert_provenance
         WHERE org_id = $1 AND kind = 'route' AND provenance = 'converted_prometheus' ORDER BY source LIMIT 1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await?;
    let Some(identifier) = identifier else {
        return Ok(None);
    };
    let points: Vec<(String, String)> =
        sqlx::query_as("SELECT name, kind FROM contact_point WHERE org_id = $1 AND uid = ANY($2) ORDER BY name")
            .bind(org_id)
            .bind(marked(pool, org_id, &identifier, "contact").await?)
            .fetch_all(pool)
            .await?;
    let mut receivers: Vec<(String, Map<String, Value>)> = Vec::new();
    for (name, kind) in points {
        if receivers.last().is_none_or(|(last, _)| *last != name) {
            receivers.push((name, Map::new()));
        }
        if let (Some(key), Some((_, configs))) = (alertmanager::configs_of(&kind), receivers.last_mut())
            && let Some(list) = configs.entry(key).or_insert_with(|| json!([])).as_array_mut()
        {
            list.push(json!({}));
        }
    }
    let receivers: Vec<Value> = receivers
        .into_iter()
        .map(|(name, mut configs)| {
            configs.insert("name".into(), name.into());
            Value::Object(configs)
        })
        .collect();
    let timings: Vec<Value> = marked(pool, org_id, &identifier, "mute")
        .await?
        .into_iter()
        .map(|name| json!({ "name": name, "time_intervals": [] }))
        .collect();
    let mut config = json!({ "receivers": receivers, "time_intervals": timings });
    let tree = policies::load(pool, org_id).await?;
    let mut held = Vec::new();
    let mut picked_by = String::new();
    for (label, value) in routes(pool, org_id, &identifier).await? {
        picked_by.clone_from(&label);
        let picked = tree.routes.iter().find(|route| {
            let first = route.object_matchers.first();
            first.is_some_and(|(of, _, wanted)| *of == label && *wanted == value)
        });
        if let Some(route) = picked {
            config["route"] = json!(route);
        }
        let rules: Vec<Value> = sqlx::query_scalar(
            "SELECT spec FROM inhibition_rule WHERE org_id = $1 AND imported_from = $2 ORDER BY name",
        )
        .bind(org_id)
        .bind(&value)
        .fetch_all(pool)
        .await?;
        held.extend(rules);
    }
    // The matcher that ties a rule to the imported policy was added by the import, not by the file.
    let side = |matchers: &Value| -> Vec<String> {
        matchers
            .as_array()
            .into_iter()
            .flatten()
            .filter(|one| one["label"] != *picked_by)
            .map(|one| {
                let text = |key: &str| one[key].as_str().unwrap_or_default();
                format!("{}{}{}", text("label"), text("type"), json!(text("value")))
            })
            .collect()
    };
    config["inhibit_rules"] = held
        .iter()
        .map(|rule| {
            json!({ "source_matchers": side(&rule["source_matchers"]),
                "target_matchers": side(&rule["target_matchers"]), "equal": rule["equal"] })
        })
        .collect();
    let names = marked(pool, org_id, &identifier, "template").await?;
    let files: Map<String, Value> = templates::library(pool, org_id)
        .await?
        .into_iter()
        .filter(|(name, _)| names.contains(name))
        .map(|(name, body)| (name, body.into()))
        .collect();
    // JSON is YAML too.
    Ok(Some(json!({
        "identifier": identifier, "alertmanager_config": config.to_string(), "template_files": files,
    })))
}

/// The `label=value` pairs of the routes an import brought.
async fn routes(pool: &PgPool, org_id: i64, identifier: &str) -> Result<Vec<(String, String)>, sqlx::Error> {
    let keys = marked(pool, org_id, identifier, "route").await?;
    let pairs = keys.iter().filter_map(|key| key.split_once('='));
    Ok(pairs
        .map(|(label, value)| (label.to_owned(), value.to_owned()))
        .collect())
}

/// `DELETE /api/convert/api/v1/alerts`: takes away everything an import brought and was not promoted.
pub(super) async fn revert(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Value>), Error> {
    crate::access::require(&me, &pool, "alert.notifications:write").await?;
    let identifier = super::text(&headers, "x-grafana-alerting-config-identifier");
    let routes = routes(&pool, me.org_id, identifier).await?;
    if routes.is_empty() {
        return Err(Error::new(
            StatusCode::NOT_FOUND,
            "No imported configuration with this name",
        ));
    }
    let points = marked(&pool, me.org_id, identifier, "contact").await?;
    let timings = marked(&pool, me.org_id, identifier, "mute").await?;
    // The route goes first, so nothing sends to what is taken away after it.
    let picked: Vec<(&str, &str)> = routes
        .iter()
        .map(|(label, value)| (label.as_str(), value.as_str()))
        .collect();
    alertmanager_sync::remove(&pool, &me, &picked, &points, &timings).await?;
    for (_, value) in &routes {
        inhibitions::replace(&pool, me.org_id, value, &[]).await?;
    }
    for name in marked(&pool, me.org_id, identifier, "template").await? {
        let expected = Query(templates::Expected::default());
        templates::remove(me.clone(), State(pool.clone()), Path(name), expected).await?;
    }
    sqlx::query(
        "DELETE FROM alert_provenance WHERE org_id = $1 AND source = $2 AND provenance = 'converted_prometheus'",
    )
    .bind(me.org_id)
    .bind(identifier)
    .execute(&pool)
    .await?;
    Ok(super::success())
}
