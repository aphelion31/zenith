//! Annotations of a dashboard: which queries are on and what they found in the time range.
//! Dependencies: dashboards::annotations (API handler), data::query for data source queries.
//! Main functions: load. Side effects: Queries data sources.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Query, State},
};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{chart::Event, options::Level, variables::Variables};
use crate::{
    access,
    dashboards::annotations,
    data::query::{Range, run_queries},
    frame::Values,
    session::Session,
};

const MAX_QUERIES: usize = 10;
const MAX_EVENTS: usize = 100;

pub struct Toggle {
    pub name: String,
    /// The `ann-<n>` address parameter.
    pub key: String,
    pub on: bool,
    pub error: Option<String>,
}

/// Events kept by the annotations API.
async fn stored(pool: &PgPool, me: &Session, uid: &str, entry: &Value, range: Range) -> Result<Vec<Event>, String> {
    let mut wanted = vec![
        ("from".to_owned(), range.from.to_string()),
        ("to".to_owned(), range.to.to_string()),
        ("limit".to_owned(), MAX_EVENTS.to_string()),
    ];
    let target = &entry["target"];
    let by_tags = entry["type"] == "tags" || target["type"] == "tags";
    if by_tags {
        let tags = if target["tags"].is_array() {
            &target["tags"]
        } else {
            &entry["tags"]
        };
        let tags = tags.as_array().into_iter().flatten().filter_map(Value::as_str);
        wanted.extend(tags.map(|tag| ("tags".to_owned(), tag.to_owned())));
        wanted.push(("matchAny".into(), (target["matchAny"] == true).to_string()));
    } else {
        wanted.push(("dashboardUID".into(), uid.to_owned()));
    }
    let Json(found) = annotations::list(me.clone(), State(pool.clone()), Query(wanted))
        .await
        .map_err(|e| e.to_string())?;
    let found = found.as_array().into_iter().flatten();
    Ok(found
        .filter_map(|item| {
            let from = item["time"].as_i64()?;
            Some(Event {
                from: from / 1000,
                to: item["timeEnd"].as_i64().filter(|to| *to > from).map(|to| to / 1000),
                text: item["text"].as_str().unwrap_or_default().to_owned(),
                level: "",
                filter: None,
                // A tag query may bring notes of other dashboards, whose panel ids mean nothing here.
                panel: if by_tags {
                    0
                } else {
                    item["panelId"].as_i64().unwrap_or(0)
                },
            })
        })
        .collect())
}

/// Events from a data source: a time column, and optionally `timeend` and `text`.
async fn queried(
    pool: &PgPool,
    me: &Session,
    entry: &Value,
    vars: &Variables,
    name: &str,
    range: Range,
) -> Result<Vec<Event>, String> {
    let mut query = entry["target"].as_object().cloned().unwrap_or_default();
    for key in ["rawSql", "rawQuery", "expr", "query"] {
        if !query.contains_key(key) && entry[key].is_string() {
            query.insert(key.into(), entry[key].clone());
        }
    }
    query.insert("refId".into(), json!("A"));
    query.insert("format".into(), json!("table"));
    // Filled like a panel, so that values are written the way this source needs them.
    let mut filled = vars.apply(&json!({ "datasource": entry["datasource"], "targets": [query] }));
    let mut query = filled["targets"][0].take();
    query["datasource"] = filled["datasource"].take();
    let queries = vec![query];
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries)
        .await
        .map_err(|e| e.to_string())?;
    let mut results = run_queries(pool, me.org_id, queries, range)
        .await
        .map_err(|e| e.to_string())?;
    let frames = results.remove("A").unwrap_or_else(|| Ok(Vec::new()))?;
    let mut events = Vec::new();
    for frame in frames {
        let field = |wanted: &str| {
            let mut fields = frame.fields.iter();
            fields.find(|f| f.name.eq_ignore_ascii_case(wanted)).map(|f| &f.values)
        };
        let times = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        });
        for (i, from) in times.into_iter().flatten().enumerate() {
            let Some(from) = *from else { continue };
            let to = match field("timeend").or_else(|| field("time_end")) {
                Some(Values::Time(t)) => t.get(i).copied().flatten(),
                _ => None,
            };
            let text = match field("text").or_else(|| field("line")) {
                Some(Values::Text(t)) => t.get(i).cloned().flatten(),
                _ => None,
            };
            events.push(Event {
                from: from / 1000,
                to: to.filter(|to| *to > from).map(|to| to / 1000),
                text: text.unwrap_or_else(|| name.to_owned()),
                panel: 0,
                level: "",
                filter: None,
            });
            if events.len() == MAX_EVENTS {
                return Ok(events);
            }
        }
    }
    Ok(events)
}

/// One annotation query: its switch, and its events when it is on.
#[allow(clippy::too_many_arguments)]
async fn one(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    entry: &Value,
    vars: &Variables,
    range: Range,
    key: String,
    chosen: &HashMap<String, String>,
) -> (Option<Toggle>, Vec<Event>) {
    let filled = vars.apply(entry);
    let name = filled["name"].as_str().unwrap_or("Annotations").to_owned();
    let on = chosen.get(&key).map_or(entry["enable"] != false, |state| state == "on");
    let (mut events, mut error) = (Vec::new(), None);
    if on {
        let source = filled["datasource"]["type"].as_str();
        let own = entry["builtIn"].as_i64() == Some(1)
            || filled["datasource"].is_null()
            || matches!(source, Some("grafana" | "datasource"))
            || filled["datasource"] == "-- Grafana --";
        let found = if own {
            stored(pool, me, uid, &filled, range).await
        } else {
            queried(pool, me, entry, vars, &name, range).await
        };
        match found {
            Ok(found) => events = found,
            Err(message) => error = Some(message),
        }
    }
    let level = Level::of(entry["iconColor"].as_str().unwrap_or_default(), Level::Plain).class();
    let filter = entry["filter"]["ids"].as_array().map(|ids| {
        let ids = ids.iter().filter_map(Value::as_i64).collect();
        (entry["filter"]["exclude"] == true, ids)
    });
    for event in &mut events {
        event.level = level;
        event.filter.clone_from(&filter);
    }
    // Hidden queries still run, they only have no switch.
    let shown = entry["hide"] != true || error.is_some();
    (shown.then_some(Toggle { name, key, on, error }), events)
}

/// Every annotation query of the board with its switch, and the events of those that are on. The
/// queries run together, the switches keep the order of the dashboard.
pub async fn load(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    board: &Value,
    vars: &Variables,
    range: Range,
    chosen: &HashMap<String, String>,
) -> (Vec<Toggle>, Vec<Event>) {
    // A dashboard that says nothing still shows the notes written on it.
    let implied = [json!({ "name": "Notes", "builtIn": 1, "enable": true })];
    let list = board["annotations"]["list"].as_array();
    let list = list.filter(|l| !l.is_empty()).map_or(&implied[..], Vec::as_slice);
    let queries = list
        .iter()
        .take(MAX_QUERIES)
        .enumerate()
        .map(|(i, entry)| one(pool, me, uid, entry, vars, range, format!("ann-{i}"), chosen));
    let (toggles, events): (Vec<_>, Vec<_>) = join_all(queries).await.into_iter().unzip();
    let mut events: Vec<Event> = events.into_iter().flatten().collect();
    events.sort_by_key(|e| e.from);
    (toggles.into_iter().flatten().collect(), events)
}
