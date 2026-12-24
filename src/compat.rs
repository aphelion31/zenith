//! Checks whether the metrics a dashboard asks for exist in a Prometheus data source, so that one
//! full of empty panels is found before it is used.
//! Dependencies: data (list, lookup), ui::matcher (the metrics of a query).
//! Main functions: router, check. Side effects: asks the data source for its metric names.

use std::collections::{BTreeSet, HashSet};

use axum::{Extension, Json, Router, extract::State, http::StatusCode, routing::post};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    AppState,
    data::{self, Key, lookup},
    error::Error,
    session::Session,
    ui::matcher,
};

pub fn router() -> Router<AppState> {
    Router::new().route("/api/dashboards/compatibility", post(answer))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asked {
    dashboard_json: Value,
    datasource_mappings: Vec<Mapping>,
}

#[derive(Deserialize)]
struct Mapping {
    uid: String,
}

/// One query of a panel.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    pub panel_title: String,
    #[serde(rename = "panelID")]
    pub panel_id: i64,
    pub query_ref_id: String,
    pub total_metrics: usize,
    pub found_metrics: usize,
    pub missing_metrics: Vec<String>,
    pub compatibility_score: f64,
    #[serde(skip)]
    metrics: BTreeSet<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub uid: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    pub total_queries: usize,
    /// Queries that name at least one metric.
    pub checked_queries: usize,
    pub total_metrics: usize,
    pub found_metrics: usize,
    pub missing_metrics: Vec<String>,
    pub query_breakdown: Vec<Query>,
    pub compatibility_score: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    compatibility_score: f64,
    datasource_results: Vec<Report>,
    last_checked: String,
    message: String,
}

/// Percent of `total` that was found. A dashboard that asks for nothing misses nothing.
fn score(found: usize, total: usize) -> f64 {
    if total == 0 {
        return 100.0;
    }
    found as f64 / total as f64 * 100.0
}

/// Every panel, those folded into a row too.
fn panels(board: &Value) -> impl Iterator<Item = &Value> {
    let top = board["panels"].as_array().into_iter().flatten();
    top.flat_map(|panel| std::iter::once(panel).chain(panel["panels"].as_array().into_iter().flatten()))
}

/// The queries of the board that `uid` would answer. A query meant for another of the `kinds`
/// (uid and type of every source) is not among them, one with a variable or a source that is not
/// here is, since that is what a dashboard from elsewhere has.
fn queries(board: &Value, uid: &str, kinds: &[(String, String)], names: &HashSet<String>) -> Vec<Query> {
    let mut found = Vec::new();
    for panel in panels(board) {
        for target in panel["targets"].as_array().into_iter().flatten() {
            let Some(expr) = target["expr"].as_str().filter(|expr| !expr.trim().is_empty()) else {
                continue;
            };
            let source = [&target["datasource"], &panel["datasource"]]
                .into_iter()
                .find(|source| !source.is_null())
                .unwrap_or(&Value::Null);
            let named = source["uid"].as_str().or(source.as_str()).unwrap_or_default();
            let kind = kinds.iter().find(|k| k.0 == named).map(|k| k.1.as_str());
            let elsewhere = kind.is_some() && named != uid;
            if elsewhere || !matches!(source["type"].as_str(), None | Some("prometheus")) {
                continue;
            }
            let metrics = matcher::metrics(expr);
            let missing: Vec<String> = metrics.iter().filter(|m| !names.contains(*m)).cloned().collect();
            let present = metrics.len() - missing.len();
            found.push(Query {
                panel_title: panel["title"].as_str().unwrap_or_default().to_owned(),
                panel_id: panel["id"].as_i64().unwrap_or_default(),
                query_ref_id: target["refId"].as_str().unwrap_or_default().to_owned(),
                total_metrics: metrics.len(),
                found_metrics: present,
                missing_metrics: missing,
                compatibility_score: score(present, metrics.len()),
                metrics,
            });
        }
    }
    found
}

/// Holds the board against one Prometheus source this account may query.
pub async fn check(pool: &PgPool, key: Key, me: &Session, board: &Value, uid: &str) -> Result<Report, Error> {
    let Json(sources) = data::list(me.clone(), State(pool.clone()), Extension(key)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let sources = sources.as_array().map(Vec::as_slice).unwrap_or_default();
    let source = sources
        .iter()
        .find(|s| s["uid"] == uid && s["type"] == "prometheus")
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Prometheus data source not found"))?;
    let kinds: Vec<(String, String)> = sources.iter().map(|s| (text(&s["uid"]), text(&s["type"]))).collect();
    let answer = lookup(pool, me.org_id, uid, "api/v1/label/__name__/values")
        .await
        .map_err(|problem| {
            tracing::warn!(problem, "metric names were not read");
            Error::new(StatusCode::BAD_GATEWAY, "The data source did not list its metrics")
        })?;
    let names = answer["data"].as_array().into_iter().flatten();
    let names: HashSet<String> = names.filter_map(Value::as_str).map(str::to_owned).collect();
    let breakdown = queries(board, uid, &kinds, &names);
    let asked: BTreeSet<&String> = breakdown.iter().flat_map(|q| &q.metrics).collect();
    let total = asked.len();
    let missing: Vec<String> = asked.into_iter().filter(|m| !names.contains(*m)).cloned().collect();
    let present = total - missing.len();
    Ok(Report {
        uid: uid.to_owned(),
        kind: "prometheus",
        name: text(&source["name"]),
        total_queries: breakdown.len(),
        checked_queries: breakdown.iter().filter(|q| q.total_metrics > 0).count(),
        total_metrics: total,
        found_metrics: present,
        missing_metrics: missing,
        query_breakdown: breakdown,
        compatibility_score: score(present, total),
    })
}

async fn answer(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Json(asked): Json<Asked>,
) -> Result<Json<Answer>, Error> {
    if asked.datasource_mappings.is_empty() || asked.datasource_mappings.len() > 10 {
        return Err(Error::new(StatusCode::BAD_REQUEST, "Name one to ten data sources"));
    }
    if !asked.dashboard_json["panels"].is_array() {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "The dashboard has no list of panels",
        ));
    }
    let mut results = Vec::new();
    for mapping in &asked.datasource_mappings {
        results.push(check(&pool, key.clone(), &me, &asked.dashboard_json, &mapping.uid).await?);
    }
    let sum = |of: fn(&Report) -> usize| results.iter().map(of).sum::<usize>();
    let (found, total) = (sum(|r| r.found_metrics), sum(|r| r.total_metrics));
    Ok(Json(Answer {
        compatibility_score: score(found, total),
        last_checked: Utc::now().to_rfc3339(),
        message: match total - found {
            0 => "Every metric was found".into(),
            1 => "1 metric is missing".into(),
            missing => format!("{missing} metrics are missing"),
        },
        datasource_results: results,
    }))
}
