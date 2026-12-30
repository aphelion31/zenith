//! One dashboard or panel as a file for whoever has to find out why it misbehaves: the stored
//! panels, the queries as they are sent, how long they took and what failed. No rows of data,
//! no data source settings, and values under secret-sounding names are blanked.
//! Dependencies: ui::dashboards, ui::variables. Main functions: router. Side effects: Runs queries.

use std::{collections::HashMap, time::Instant};

use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Base,
    dashboards::{default_source, panels, queries, when, zone},
    panel_range, problem, variables,
};
use crate::{
    AppState, access,
    dashboards::{library, store},
    data::query::run_queries,
    error::Error,
    session::Session,
};

/// Panels one file runs.
const MAX_PANELS: usize = 50;
const SECRET: [&str; 6] = ["password", "token", "secret", "apikey", "api_key", "authorization"];

pub fn router() -> Router<AppState> {
    Router::new().route("/d/{uid}/diagnostics", get(download))
}

/// Blanks every value whose name sounds like a credential.
fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                let key = key.to_ascii_lowercase();
                if SECRET.iter().any(|word| key.contains(word)) {
                    *value = json!("[removed]");
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

async fn report(pool: &PgPool, me: &Session, uid: &str, pairs: &[(String, String)]) -> Result<Value, Error> {
    // Queries and their errors can name servers, so editors only.
    me.require_editor()?;
    let axum::Json(mut found) = store::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let mut board = found["dashboard"].take();
    library::expand(pool, me, &mut board).await?;
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    let zone = zone(pool, me, &board).await?;
    let now = chrono::Utc::now().timestamp_millis();
    let range = when(&params, &board, now, zone).range;
    let vars = variables::resolve(pool, me, &board, pairs, range).await?;
    let only = params.get("panel").and_then(|id| id.parse::<u64>().ok());
    let default = default_source(pool, me.org_id).await?;
    let mut out = Vec::new();
    let wanted = panels(&board)
        .into_iter()
        .filter(|p| p["type"] != "row" && only.is_none_or(|id| p["id"].as_u64() == Some(id)));
    for stored in wanted.take(MAX_PANELS) {
        let panel = vars.apply(stored);
        let (range, _) = panel_range(&panel, range, now);
        let (queries, _) = queries(&panel, default.as_deref(), range);
        let started = Instant::now();
        let ran = async {
            access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
            run_queries(pool, me.org_id, queries.clone(), range).await
        };
        let results = match ran.await {
            Ok(results) => results
                .into_iter()
                .map(|(ref_id, outcome)| match outcome {
                    Ok(frames) => json!({ "refId": ref_id, "frames": frames.len(),
                        "rows": frames.iter().filter_map(|f| f.fields.first()).map(|f| f.values.len()).sum::<usize>() }),
                    Err(error) => json!({ "refId": ref_id, "error": error }),
                })
                .collect(),
            Err(error) => vec![json!({ "error": error.to_string() })],
        };
        out.push(json!({
            "id": stored["id"], "title": stored["title"], "panel": stored, "queries": queries,
            "milliseconds": started.elapsed().as_millis() as u64, "results": results,
        }));
    }
    if only.is_some() && out.is_empty() {
        return Err(Error::new(StatusCode::NOT_FOUND, "No such panel"));
    }
    let mut report = json!({
        "zenith": env!("CARGO_PKG_VERSION"),
        "dashboard": { "uid": uid, "title": board["title"], "version": board["version"] },
        "range": { "from": range.from, "to": range.to },
        "address": pairs.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "panels": out,
    });
    redact(&mut report);
    Ok(report)
}

async fn download(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let done = match me {
        Ok(me) => report(&pool, &me, &uid, &pairs).await,
        Err(error) => Err(error),
    };
    match done {
        Ok(report) => {
            let headers = [(header::CONTENT_DISPOSITION, "attachment; filename=\"diagnostics.json\"")];
            (headers, axum::Json(report)).into_response()
        }
        Err(error) => problem(base, error.status()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_blanked_at_any_depth() {
        let mut value = json!({ "a": [{ "apiKey": "x", "Authorization": "y", "expr": "up" }] });
        redact(&mut value);
        assert_eq!(
            value,
            json!({ "a": [{ "apiKey": "[removed]", "Authorization": "[removed]", "expr": "up" }] })
        );
    }
}
