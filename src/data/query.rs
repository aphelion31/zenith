//! `POST /api/ds/query`: run the data source queries, then the expressions built on them.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::{
    DataSource, Key, Secrets, bad, builtin,
    cache::{self, Kept},
    cloud, dataplane, elastic, expr, find_name, find_uid, http, influx, inherit, limits, parca, pyroscope, sql,
    testdata, traces, transform, tsdb,
};
use crate::{
    access,
    error::Error,
    frame::{Field, Frame, Values},
    session::Session,
};

const MAX_QUERIES: usize = 50;

pub type Outcome = Result<Vec<Frame>, String>;

/// Milliseconds since the Unix epoch.
#[derive(Clone, Copy)]
pub struct Range {
    pub from: i64,
    pub to: i64,
}

#[derive(Deserialize)]
pub struct Request {
    #[serde(default)]
    from: Value,
    #[serde(default)]
    to: Value,
    queries: Vec<Value>,
    /// Zenith extension: transformations applied to the frames of all queries, in order.
    #[serde(default)]
    transformations: Vec<Value>,
}

/// `90s`, `5m`, `2h`, `1d`, `1w`, `500ms`.
pub fn duration(text: &str) -> Option<Duration> {
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let count: u64 = text[..split].parse().ok()?;
    let unit_ms = match &text[split..] {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        "M" => 2_592_000_000,
        "y" => 31_536_000_000,
        _ => return None,
    };
    count.checked_mul(unit_ms).map(Duration::from_millis)
}

/// Epoch milliseconds, `now` or `now-<duration>`.
// ponytail: no calendar rounding (`now/d`), dashboards send epoch milliseconds.
pub fn instant(value: &Value, now: i64, default: i64) -> Option<i64> {
    let text = match value {
        Value::Null => return Some(default),
        Value::Number(n) => return n.as_i64(),
        Value::String(text) => text.as_str(),
        _ => return None,
    };
    match text.strip_prefix("now") {
        Some("") => Some(now),
        Some(rest) => {
            let ago = duration(rest.strip_prefix('-')?)?;
            now.checked_sub(i64::try_from(ago.as_millis()).ok()?)
        }
        None => text.parse().ok(),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Bounded so that later arithmetic on the range cannot overflow.
fn valid(range: &Range) -> bool {
    0 <= range.from && range.from <= range.to && range.to < 100_000_000_000_000
}

/// The window of one query: its own `timeRange`, else the shared one.
fn window(query: &Value, shared: Range, now: i64) -> Result<Range, Error> {
    let own = &query["timeRange"];
    if own.is_null() {
        return Ok(shared);
    }
    instant(&own["from"], now, shared.from)
        .zip(instant(&own["to"], now, shared.to))
        .map(|(from, to)| Range { from, to })
        .filter(valid)
        .ok_or(bad("Time range of a query is not valid"))
}

pub fn source_uid(query: &Value) -> Option<&str> {
    let source = &query["datasource"];
    source.as_str().or_else(|| source["uid"].as_str())
}

fn is_expression(query: &Value) -> bool {
    matches!(source_uid(query), Some("__expr__" | "-100")) || query["datasource"]["type"] == "__expr__"
}

/// The source every dashboard may name without adding it.
fn is_builtin(query: &Value) -> bool {
    let kind = query["datasource"]["type"].as_str();
    match source_uid(query) {
        Some("-- Grafana --") => true,
        Some("grafana") => matches!(kind, Some("grafana" | "datasource")),
        _ => false,
    }
}

/// A panel on the built-in "dashboard" source shows the queries of another panel of its board.
/// Writes those queries into it, with that panel's transformations first if asked to.
// ponytail: the other panel's queries run once per panel that shows them.
pub fn borrow_panels(board: &mut Value) {
    // Every way a dashboard is drawn comes through here.
    crate::dashboards::legacy::upgrade(board);
    fn walk<'a>(panels: &'a Value, found: &mut Vec<&'a Value>) {
        for panel in panels.as_array().into_iter().flatten() {
            found.push(panel);
            walk(&panel["panels"], found);
        }
    }
    fn rewrite(panels: &mut Value, all: &[Value]) {
        for panel in panels.as_array_mut().into_iter().flatten() {
            if panel["panels"].is_array() {
                rewrite(&mut panel["panels"], all);
            }
            let borrows = |query: &Value| source_uid(query) == Some("-- Dashboard --");
            let target = &panel["targets"][0];
            if !(borrows(target) || borrows(panel)) {
                continue;
            }
            let Some(other) = all.iter().find(|other| other["id"] == target["panelId"]) else {
                continue;
            };
            let targets = other["targets"].clone();
            let datasource = other["datasource"].clone();
            if target["withTransforms"] == true {
                let mut steps = other["transformations"].as_array().cloned().unwrap_or_default();
                steps.extend(panel["transformations"].as_array().cloned().unwrap_or_default());
                panel["transformations"] = steps.into();
            }
            panel["targets"] = targets;
            panel["datasource"] = datasource;
        }
    }
    let mut found = Vec::new();
    walk(&board["panels"], &mut found);
    let all: Vec<Value> = found.into_iter().cloned().collect();
    if let Some(panels) = board.get_mut("panels") {
        rewrite(panels, &all);
    }
}

/// Annotation queries of the built-in source, answered from the stored annotations.
async fn annotations(pool: &PgPool, me: &Session, query: &Value, range: Range) -> Outcome {
    let mut asked = vec![
        ("from".to_owned(), range.from.to_string()),
        ("to".to_owned(), range.to.to_string()),
        ("limit".to_owned(), query["limit"].as_u64().unwrap_or(100).to_string()),
        ("matchAny".to_owned(), (query["matchAny"] == true).to_string()),
    ];
    // Those of one dashboard are not narrowed by tags.
    let own = query["type"] == "dashboard";
    if let Some(uid) = query["dashboardUID"].as_str().filter(|_| own) {
        asked.push(("dashboardUID".into(), uid.into()));
    }
    let tags = query["tags"].as_array().filter(|_| !own).into_iter().flatten();
    asked.extend(tags.filter_map(Value::as_str).map(|tag| ("tags".into(), tag.into())));
    let Json(found) =
        crate::dashboards::annotations::list(person(me), State(pool.clone()), axum::extract::Query(asked))
            .await
            .map_err(|error| error.to_string())?;
    let found = found.as_array().cloned().unwrap_or_default();
    let times = |key: &str| Values::Time(found.iter().map(|item| item[key].as_i64()).collect());
    let texts = |key: &str| {
        let text = |item: &Value| match &item[key] {
            Value::String(text) => Some(text.clone()),
            Value::Array(list) => Some(list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")),
            _ => None,
        };
        Values::Text(found.iter().map(text).collect())
    };
    let fields = vec![
        Field::new("time", times("time")),
        Field::new("timeEnd", times("timeEnd")),
        Field::new("text", texts("text")),
        Field::new("tags", texts("tags")),
    ];
    Ok(vec![Frame::new("annotations", fields)])
}

/// A frame as `/api/ds/query` answers it.
pub(crate) fn wire_frame(frame: &Frame, ref_id: &str) -> Value {
    frame.to_json(ref_id)
}

/// Log lines as `/api/ds/query` answers a Loki source, for a live tail to push.
pub(crate) fn wire_lines(frames: &[Frame], query: &Value, range: Range) -> Option<Value> {
    let shape = dataplane::Shape::new("loki", &Value::Null, query, range);
    let ref_id = query["refId"].as_str().unwrap_or("A");
    shape.frames(frames, ref_id).into_iter().next()
}

/// The frames of one query as the answer carries them, `shape` for Loki and Prometheus.
fn wire(frames: &[Frame], ref_id: &str, shape: Option<&dataplane::Shape>) -> Vec<Value> {
    match shape {
        Some(shape) => shape.frames(frames, ref_id),
        None => frames.iter().map(|frame| frame.to_json(ref_id)).collect(),
    }
}

/// Each frame and each failed query on a line of its own.
fn lines(results: BTreeMap<String, Outcome>, shapes: &HashMap<String, dataplane::Shape>) -> Response {
    let mut body = String::new();
    for (ref_id, outcome) in results {
        match outcome {
            Ok(frames) => {
                for (i, frame) in wire(&frames, &ref_id, shapes.get(&ref_id)).into_iter().enumerate() {
                    let line = json!({ "refId": ref_id, "frameId": i.to_string(), "frame": frame });
                    body.push_str(&format!("{line}\n"));
                }
            }
            Err(error) => {
                let line = json!({ "refId": ref_id, "status": 400, "error": error });
                body.push_str(&format!("{line}\n"));
            }
        }
    }
    ([(header::CONTENT_TYPE, "text/jsonl")], body).into_response()
}

pub async fn handle(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    Json(mut request): Json<Request>,
) -> Result<Response, Error> {
    let now = now_ms();
    let range = instant(&request.from, now, now - 6 * 3_600_000)
        .zip(instant(&request.to, now, now))
        .map(|(from, to)| Range { from, to })
        .ok_or(bad("Time range is not valid"))?;
    access::require_sources(&pool, me.org_id, me.account_id, &me.org_role, &request.queries).await?;
    // Loki and Prometheus answers say what was asked, see `dataplane`.
    let asked: Vec<&str> = request.queries.iter().filter_map(source_uid).collect();
    let kinds: Vec<(String, String, Value)> = sqlx::query_as(
        "SELECT uid, kind, json_data FROM data_source WHERE org_id = $1 AND uid = ANY($2)
         AND kind IN ('loki', 'prometheus', 'graphite')",
    )
    .bind(me.org_id)
    .bind(&asked)
    .fetch_all(&pool)
    .await?;
    let shapes: HashMap<String, dataplane::Shape> = request
        .queries
        .iter()
        .filter_map(|query| {
            let uid = source_uid(query)?;
            let (_, kind, json_data) = kinds.iter().find(|(found, _, _)| found == uid)?;
            let range = window(query, range, now).ok()?;
            let ref_id = query["refId"].as_str().unwrap_or("A").to_owned();
            Some((ref_id, dataplane::Shape::new(kind, json_data, query, range)))
        })
        .collect();
    // The frontend takes the bounds of a heatmap apart itself, so it gets the counts as they are.
    // The shapes above keep the format that was asked for.
    for query in &mut request.queries {
        let found = source_uid(query).and_then(|uid| kinds.iter().find(|(found, _, _)| found == uid));
        let Some((_, kind, json_data)) = found else { continue };
        if kind == "prometheus" && query["format"] == "heatmap" {
            query["format"] = json!("time_series");
        }
        // The frontend tells indexed labels, structured metadata and parsed fields apart.
        if kind == "loki" && json_data["logsDataplane"] != true {
            query["labelTypes"] = json!(true);
        }
    }
    let mut results = run_for(&pool, &me, std::mem::take(&mut request.queries), range).await?;
    if !request.transformations.is_empty()
        && let Err(message) = transform_results(&mut results, &request.transformations)
    {
        return Ok((StatusCode::BAD_REQUEST, Json(json!({ "message": message }))).into_response());
    }
    let accept = headers.get(header::ACCEPT).and_then(|value| value.to_str().ok());
    if accept.is_some_and(|accept| accept.contains("text/jsonl")) {
        return Ok(lines(results, &shapes));
    }

    let mut status = StatusCode::OK;
    let body: serde_json::Map<String, Value> = results
        .into_iter()
        .map(|(ref_id, outcome)| {
            let value = match outcome {
                Ok(frames) => {
                    let frames = wire(&frames, &ref_id, shapes.get(&ref_id));
                    json!({ "status": 200, "frames": frames })
                }
                Err(error) => {
                    status = StatusCode::BAD_REQUEST;
                    json!({ "status": 400, "error": error, "errorSource": "downstream" })
                }
            };
            (ref_id, value)
        })
        .collect();
    Ok((status, Json(json!({ "results": body }))).into_response())
}

/// `run_queries` for a person: the built-in queries that depend on what they may see, their
/// annotations and search, are answered here.
pub(crate) async fn run_for(
    pool: &PgPool,
    me: &Session,
    queries: Vec<Value>,
    range: Range,
) -> Result<BTreeMap<String, Outcome>, Error> {
    let (mut answered, mut rest) = (Vec::new(), Vec::new());
    for query in queries {
        let kind = query["queryType"].as_str().filter(|_| is_builtin(&query));
        let ref_id = query["refId"].as_str().unwrap_or("A").to_owned();
        let scenario = query["scenarioId"].as_str().unwrap_or_default();
        if matches!(scenario, "query_meta" | "grafana_api")
            && let Some(uid) = source_uid(&query)
        {
            let source = match find_uid(pool, me.org_id, uid).await {
                Err(_) if query["datasource"].is_string() => find_name(pool, me.org_id, uid).await?,
                found => found?,
            };
            if matches!(source.kind.as_str(), "testdata" | "grafana-testdata-datasource") {
                access::require_sources(
                    pool,
                    me.org_id,
                    me.account_id,
                    &me.org_role,
                    std::slice::from_ref(&query),
                )
                .await?;
                let outcome = if scenario == "query_meta" {
                    Ok(vec![Frame::new(
                        "",
                        vec![
                            Field::new("keys", Values::Text(vec![Some("username".into())])),
                            Field::new("values", Values::Text(vec![Some(me.name.clone())])),
                        ],
                    )])
                } else {
                    testdata_api(pool, me, &query).await
                };
                answered.push((ref_id, outcome));
                continue;
            }
        }
        match kind {
            Some("annotations") => answered.push((ref_id, annotations(pool, me, &query, range).await)),
            Some("search") => answered.push((ref_id, search(pool, me, &query).await)),
            _ => rest.push(query),
        }
    }
    let mut results = run_queries(pool, me.org_id, rest, range).await?;
    results.extend(answered);
    Ok(results)
}

/// Grafana's test editor only offers these local read endpoints. Reuse their ACL-aware handlers.
async fn testdata_api(pool: &PgPool, me: &Session, query: &Value) -> Outcome {
    let path = query["stringInput"].as_str().unwrap_or_default();
    let result = match path {
        "datasources" => super::list(person(me), State(pool.clone()), axum::Extension(Key::from_env())).await,
        "search" => {
            crate::dashboards::search::search(person(me), State(pool.clone()), axum::extract::Query(vec![])).await
        }
        "annotations" => {
            crate::dashboards::annotations::list(person(me), State(pool.clone()), axum::extract::Query(vec![])).await
        }
        _ => return Err("The test source only supports local datasource, search and annotation APIs".into()),
    }
    .map_err(|error| error.to_string())?;
    let rows = result.0.as_array().cloned().unwrap_or_default();
    let names: std::collections::BTreeSet<String> = rows
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|row| row.keys().cloned())
        .collect();
    let fields = names
        .into_iter()
        .map(|name| {
            let cells = rows
                .iter()
                .map(|row| row.get(&name).cloned().unwrap_or(Value::Null))
                .collect();
            Field::new(name, Values::Json(cells))
        })
        .collect();
    Ok(vec![Frame::new("", fields)])
}

async fn search(pool: &PgPool, me: &Session, query: &Value) -> Outcome {
    let asked = &query["search"];
    let mut params = vec![(
        "query".to_owned(),
        asked["query"].as_str().unwrap_or_default().to_owned(),
    )];
    let tags = asked["tags"].as_array().into_iter().flatten();
    params.extend(tags.filter_map(Value::as_str).map(|tag| ("tag".into(), tag.into())));
    params.push(("limit".into(), query["limit"].as_u64().unwrap_or(100).to_string()));
    let found = crate::dashboards::search::search(person(me), State(pool.clone()), axum::extract::Query(params))
        .await
        .map_err(|error| error.to_string())?;
    Ok(builtin::found(&found.0))
}

fn person(me: &Session) -> Session {
    Session {
        account_id: me.account_id,
        org_id: me.org_id,
        org_role: me.org_role.clone(),
        is_admin: me.is_admin,
        email: me.email.clone(),
        name: me.name.clone(),
    }
}

/// Transformations may combine queries, so they see all frames at once. A combined frame is listed
/// under the query of its first input.
fn transform_results(results: &mut BTreeMap<String, Outcome>, steps: &[Value]) -> Result<Vec<Value>, String> {
    let mut frames = Vec::new();
    for (ref_id, outcome) in results.iter_mut() {
        if let Ok(found) = outcome {
            frames.extend(found.drain(..).map(|mut frame| {
                frame.ref_id.clone_from(ref_id);
                frame
            }));
        }
    }
    let mut overrides = Vec::new();
    for frame in transform::apply_with(frames, steps, &mut overrides)? {
        if let Ok(list) = results.entry(frame.ref_id.clone()).or_insert_with(|| Ok(Vec::new())) {
            list.push(frame);
        }
    }
    Ok(overrides)
}

/// What a stored panel shows of its results: hidden queries only feed expressions, then the panel's
/// transformations run. Returns the field options they read from the results.
pub(crate) fn finish_panel(
    results: &mut BTreeMap<String, Outcome>,
    hidden: &[String],
    panel: &Value,
) -> Result<Vec<Value>, String> {
    results.retain(|ref_id, _| !hidden.contains(ref_id));
    match panel["transformations"].as_array() {
        Some(steps) if !steps.is_empty() => transform_results(results, steps),
        _ => Ok(Vec::new()),
    }
}

/// Puts the options read from queries below the panel's own overrides, which win.
pub(crate) fn configure(panel: &mut Value, mut found: Vec<Value>) {
    if found.is_empty() || !panel.is_object() {
        return;
    }
    if !panel["fieldConfig"].is_object() {
        panel["fieldConfig"] = json!({});
    }
    let own = &mut panel["fieldConfig"]["overrides"];
    found.extend(own.as_array().into_iter().flatten().cloned());
    *own = Value::Array(found);
}

/// Runs data source queries and expressions for one org, keyed by refId. Each query is the JSON
/// object of the query API. The caller has already checked that it may read this org.
///
/// A query with a `timeRange` object (`from`, `to`, spelled like the request's) uses that window
/// instead of `range`.
///
/// The outer error refuses the whole request, for example a data source the org does not have.
/// A query that fails on its own carries its message in its `Outcome`.
pub async fn run_queries(
    pool: &PgPool,
    org_id: i64,
    queries: Vec<Value>,
    range: Range,
) -> Result<BTreeMap<String, Outcome>, Error> {
    if !valid(&range) {
        return Err(bad("Time range is not valid"));
    }
    if queries.len() > MAX_QUERIES {
        return Err(bad("Too many queries in one request"));
    }
    let key = Key::from_env();
    let now = now_ms();
    let mut expressions = BTreeMap::new();
    let mut running = tokio::task::JoinSet::new();
    let limits = limits();
    let slots = Arc::new(Semaphore::new(limits.concurrent_queries));
    let mut seen = std::collections::HashSet::new();
    let mut results: BTreeMap<String, Outcome> = BTreeMap::new();
    // The data source of each query, counted when all have answered.
    let mut asked = Vec::new();
    // CloudWatch metrics of one source, region and window are asked for in one call.
    let mut batches = BTreeMap::new();
    for query in queries {
        let ref_id = query["refId"].as_str().unwrap_or("A").to_owned();
        if !seen.insert(ref_id.clone()) {
            return Err(bad("Every query needs its own refId"));
        }
        let range = window(&query, range, now)?;
        if is_expression(&query) {
            if !limits.expressions {
                return Err(bad("Expressions are disabled on this server"));
            }
            expressions.insert(ref_id, (query, range));
            continue;
        }
        if is_builtin(&query) {
            let outcome = match query["queryType"].as_str() {
                None | Some("" | "randomWalk") => testdata::run(&query, range).await,
                Some("measurements") => builtin::measurements(org_id, &query),
                Some("timeRegions") => builtin::regions(&query, range),
                Some("snapshot") => testdata::snapshot(&query["snapshot"]),
                Some(other) => Err(format!("The built-in source does not answer {other} queries here")),
            };
            results.insert(ref_id, outcome);
            continue;
        }
        let uid = source_uid(&query).ok_or(bad("Query has no datasource uid"))?;
        let source = match find_uid(pool, org_id, uid).await {
            // Older dashboards name their data source rather than give its uid.
            Err(_) if query["datasource"].is_string() => find_name(pool, org_id, uid).await?,
            found => found?,
        };
        let secrets = key.open(&source.owner(), &source.secrets)?;
        asked.push((source.uid.clone(), ref_id.clone()));
        if source.kind == "cloudwatch"
            && let Some(alone) = cloud::metrics_query(&query)
        {
            let region = query["region"].as_str().filter(|r| *r != "default").unwrap_or_default();
            let own = alone.then(|| ref_id.clone());
            let key = (source.uid.clone(), region.to_owned(), range.from, range.to, own);
            let batch = batches.entry(key).or_insert_with(|| (source, secrets, Vec::new()));
            batch.2.push((ref_id, query));
            continue;
        }
        if source.kind == "tempo" && query["queryType"] == "serviceMap" {
            let outcome = match source.json_data["serviceMap"]["datasourceUid"].as_str() {
                Some(uid) => {
                    let linked = find_uid(pool, org_id, uid).await?;
                    let secrets = key.open(&linked.owner(), &linked.secrets)?;
                    traces::service_map(&linked, &secrets, &query, range).await
                }
                None => Err("The data source has no Prometheus source for its service map".into()),
            };
            results.insert(ref_id, outcome);
            continue;
        }
        // Times are rounded to the time to live, so that a moving window can be found again.
        let own = query["queryCachingTTL"].as_i64().filter(|ttl| *ttl > 0);
        let cached = cache::slot(pool, &source, false, own, |ttl| {
            format!("{query}\n{}\n{}", range.from / ttl, range.to / ttl)
        })
        .await?;
        if let Some(Kept::Frames(frames)) = cached.as_ref().and_then(cache::Slot::get) {
            results.insert(ref_id, Ok(frames));
            continue;
        }
        let slots = slots.clone();
        let limits_series = limits.series;
        running.spawn(inherit(async move {
            let _slot = slots.acquire_owned().await;
            let outcome = run(&source, &secrets, &query, range).await;
            let outcome = outcome.map(|frames| capped(frames, limits_series));
            if let (Some(slot), Ok(frames)) = (cached, &outcome) {
                let bytes = frames.iter().map(|frame| frame.to_json("A").to_string().len()).sum();
                slot.put(Kept::Frames(frames.clone()), bytes);
            }
            vec![(ref_id, outcome)]
        }));
    }
    for ((_, region, from, to, _), (source, secrets, queries)) in batches {
        let slots = slots.clone();
        running.spawn(inherit(async move {
            let _slot = slots.acquire_owned().await;
            cloud::cloudwatch_metrics(&source, &secrets, &region, queries, Range { from, to }).await
        }));
    }
    while let Some(done) = running.join_next().await {
        let done = done.map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "A query stopped unexpectedly"))?;
        for (ref_id, outcome) in done {
            results.insert(ref_id, outcome.map(|frames| capped(frames, limits.series)));
        }
    }
    count_use(pool, org_id, asked, &results).await;
    expr::evaluate(expressions, &mut results).await;
    Ok(results)
}

/// Adds the queries of one request to the counts of the day. A count that cannot be written must
/// not take the answer down with it.
async fn count_use(pool: &PgPool, org_id: i64, asked: Vec<(String, String)>, results: &BTreeMap<String, Outcome>) {
    if asked.is_empty() {
        return;
    }
    let (sources, failed): (Vec<String>, Vec<i64>) = asked
        .into_iter()
        .map(|(uid, ref_id)| (uid, i64::from(matches!(results.get(&ref_id), Some(Err(_))))))
        .unzip();
    let counted = sqlx::query(
        "INSERT INTO data_source_usage (org_id, source_uid, day, queries, errors)
         SELECT $1, uid, current_date, count(*), sum(failed)::bigint
         FROM unnest($2::text[], $3::bigint[]) AS asked (uid, failed) GROUP BY uid
         ON CONFLICT (org_id, source_uid, day) DO UPDATE SET queries = data_source_usage.queries + excluded.queries,
             errors = data_source_usage.errors + excluded.errors",
    )
    .bind(org_id)
    .bind(sources)
    .bind(failed)
    .execute(pool)
    .await;
    if let Err(error) = counted {
        tracing::warn!(%error, "could not count the use of the data sources");
    }
}

/// No more series of one query than the operator allows.
fn capped(mut frames: Vec<Frame>, max: usize) -> Vec<Frame> {
    if frames.len() > max {
        frames.truncate(max);
        if let Some(first) = frames.first_mut() {
            first.notice = Some(format!("Only the first {max} series are shown"));
        }
    }
    frames
}

async fn run(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    match source.kind.as_str() {
        "prometheus" => http::prometheus(source, secrets, query, range).await,
        "loki" => http::loki(source, secrets, query, range).await,
        "postgres" | "grafana-postgresql-datasource" | "mysql" => sql::query(source, secrets, query, range).await,
        "testdata" | "grafana-testdata-datasource" => testdata::run(query, range).await.map(|mut frames| {
            testdata::streamed(source.org_id, &source.uid, query, range, &mut frames);
            frames
        }),
        "influxdb" => influx::query(source, secrets, query, range).await,
        "elasticsearch" | "grafana-opensearch-datasource" => elastic::query(source, secrets, query, range).await,
        "graphite" => tsdb::graphite(source, secrets, query, range).await,
        "opentsdb" => tsdb::opentsdb(source, secrets, query, range).await,
        "tempo" => traces::tempo(source, secrets, query, range).await,
        "jaeger" => traces::jaeger(source, secrets, query, range).await,
        "zipkin" => traces::zipkin(source, secrets, query).await,
        "grafana-pyroscope-datasource" | "pyroscope" => pyroscope::query(source, secrets, query, range).await,
        "parca" => parca::query(source, secrets, query, range).await,
        "cloudwatch" => cloud::cloudwatch(source, secrets, query, range).await,
        "grafana-azure-monitor-datasource" => cloud::azure(source, secrets, query, range).await,
        "stackdriver" => cloud::google(source, secrets, query, range).await,
        other => Err(format!("Queries on {other} data sources are not supported yet")),
    }
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    match source.kind.as_str() {
        "prometheus" | "loki" => http::health(source, secrets).await,
        "postgres" | "grafana-postgresql-datasource" | "mysql" => sql::health(source, secrets).await,
        "testdata" | "grafana-testdata-datasource" => Ok(()),
        "influxdb" => influx::health(source, secrets).await,
        "elasticsearch" | "grafana-opensearch-datasource" => elastic::health(source, secrets).await,
        "graphite" => tsdb::graphite_health(source, secrets).await,
        "opentsdb" => tsdb::opentsdb_health(source, secrets).await,
        "tempo" | "jaeger" | "zipkin" => traces::health(source, secrets).await,
        "alertmanager" => http::alertmanager_health(source, secrets).await,
        "grafana-pyroscope-datasource" | "pyroscope" => pyroscope::health(source, secrets).await,
        "parca" => parca::health(source, secrets).await,
        "cloudwatch" => cloud::cloudwatch_health(source, secrets).await,
        "grafana-azure-monitor-datasource" => cloud::azure_health(source, secrets).await,
        "stackdriver" => cloud::google_health(source, secrets).await,
        other => Err(format!("Health checks for {other} data sources are not supported yet")),
    }
}
