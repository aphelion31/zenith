//! Explore: try one query on a data source, look back at earlier ones, keep the good ones.
//! Dependencies: history and dashboards::store (API handlers), ui::dashboards (drawing a panel).
//! Main functions: router. Side effects: Running a query records it, "add" saves a dashboard.

use std::collections::BTreeMap;
use std::{collections::HashMap, time::SystemTime};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Base, Shell,
    dashboards::{PanelView, draw_paged, queries, quick_ranges, when, zone},
    matcher, open, page, panels, problem, query_fields, saved_queries, table,
};
use crate::platform;
use crate::{
    AppState, access,
    dashboards::{preferences, search, store},
    data::{self, Key, lookup, query::run_for},
    error::Error,
    frame::Frame,
    history,
    scopes::{self, Scope},
    session::Session,
};

mod stream;

/// (value, label, panel type)
pub(super) const VIEWS: [(&str, &str, &str); 5] = [
    ("chart", "Chart", "timeseries"),
    ("table", "Table", "table"),
    ("logs", "Log lines", "logs"),
    ("trace", "Trace", "traces"),
    ("flame", "Flame graph", "flamegraph"),
];

/// How a query is shown when nobody chose: a trace as a trace, lines as lines.
fn view_of(kind: &str, query: &str) -> &'static str {
    let id = (16..=32).contains(&query.len()) && query.bytes().all(|b| b.is_ascii_hexdigit());
    match kind {
        "loki" => "logs",
        "tempo" | "jaeger" | "zipkin" if id => "trace",
        "tempo" | "jaeger" | "zipkin" => "table",
        "pyroscope" | "grafana-pyroscope-datasource" | "parca" => "flame",
        _ => "chart",
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/explore", get(explore).post(act))
        .route("/explore/metrics", get(metrics))
        .route("/explore/download", get(download))
        .route("/explore/stream", get(stream::handle))
}

/// The field of a query that holds its text, and what to type there.
fn language(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "postgres" | "grafana-postgresql-datasource" | "mysql" => ("rawSql", "SQL. Name the time column time."),
        "testdata" | "grafana-testdata-datasource" => ("stringInput", "Numbers separated by commas, null for a gap."),
        "prometheus" => ("expr", "PromQL."),
        "loki" => ("expr", "LogQL."),
        "influxdb" => ("query", "InfluxQL, Flux or SQL, as the source is set."),
        "elasticsearch" | "grafana-opensearch-datasource" => ("query", "A Lucene search."),
        "graphite" => ("target", "A target path."),
        "tempo" => ("query", "TraceQL or a trace id."),
        "jaeger" | "zipkin" => ("query", "A trace id."),
        "pyroscope" | "grafana-pyroscope-datasource" | "parca" => {
            ("profileTypeId", "A profile type, the labels below.")
        }
        "cloudwatch" => (
            "expression",
            "A Logs Insights query or metric math, or fill the boxes below.",
        ),
        "grafana-azure-monitor-datasource" => ("azureLogAnalytics.query", "A logs query, or fill the boxes below."),
        "stackdriver" => ("promQLQuery.expr", "PromQL, or fill the boxes below."),
        "opentsdb" => ("metric", "A metric name."),
        _ => ("expr", "A query in the language of the source."),
    }
}

pub(super) struct Source {
    pub(super) uid: String,
    pub(super) name: String,
    pub(super) kind: String,
    default: bool,
}

/// The sources this account may query, the default one first.
pub(super) async fn sources(me: &Session, pool: &PgPool) -> Result<Vec<Source>, Error> {
    let key = Extension(Key::from_env());
    let Json(found) = data::list(me.clone(), State(pool.clone()), key).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let mut sources: Vec<Source> = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| Source {
            uid: text(&s["uid"]),
            name: text(&s["name"]),
            kind: text(&s["type"]),
            default: s["isDefault"] == true,
        })
        .collect();
    sources.sort_by_key(|s| !s.default);
    Ok(sources)
}

/// What the form holds, from the address or from a posted form.
#[derive(Clone, Default)]
pub(super) struct Asked {
    pub(super) source: String,
    pub(super) query: String,
    pub(super) view: String,
    pub(super) from: String,
    pub(super) to: String,
    /// The uid of a scope that narrows the query, empty for none.
    pub(super) scope: String,
    /// The other boxes of the query, by field path, as the form sends them.
    pub(super) more: BTreeMap<String, String>,
}

impl Asked {
    fn read(params: &HashMap<String, String>) -> Self {
        let field = |name: &str, default: &str| {
            let given = params.get(name).map(|v| v.trim()).unwrap_or_default();
            if given.is_empty() { default } else { given }.to_owned()
        };
        Self {
            source: field("source", ""),
            query: field("q", ""),
            view: field("view", "chart"),
            from: field("from", "now-1h"),
            to: field("to", "now"),
            scope: field("scope", ""),
            more: params
                .iter()
                .filter_map(|(name, value)| {
                    let path = match name.strip_prefix("has_f.") {
                        Some(path) => format!("has_{path}"),
                        None => name.strip_prefix("f.")?.to_owned(),
                    };
                    Some((path, value.clone()))
                })
                .collect(),
        }
    }

    /// A stored query over the last hour.
    pub(super) fn of(source: &str, query: &str, view: &str) -> Self {
        Self {
            source: source.to_owned(),
            query: query.to_owned(),
            view: view.to_owned(),
            from: "now-1h".to_owned(),
            to: "now".to_owned(),
            scope: String::new(),
            more: BTreeMap::new(),
        }
    }

    /// A query as it was stored, over the last hour.
    pub(super) fn again(source: &Source, stored: &Value) -> Self {
        let fields = query_fields::fields(&source.kind);
        let key = query_fields::main(&source.kind).unwrap_or("expr");
        let query = query_fields::get(stored, key).as_str().unwrap_or_default();
        let mut asked = Self::of(&source.uid, query, view_of(&source.kind, query));
        let rest = fields.get(1..).unwrap_or_default();
        // Only what differs from an untouched box goes into the address.
        let untouched = query_fields::inputs(rest, &json!({}), "");
        for (now, was) in query_fields::inputs(rest, stored, "").into_iter().zip(untouched) {
            if now.value != was.value {
                if now.shape == "tick" {
                    asked.more.insert(format!("has_{}", now.name), "1".into());
                    if now.value != "true" {
                        continue;
                    }
                }
                asked.more.insert(now.name, now.value);
            }
        }
        asked
    }

    pub(super) fn address(&self, base: &Base) -> String {
        base.url(&self.path())
    }

    pub(super) fn path(&self) -> String {
        let pairs = [
            ("source", &self.source),
            ("q", &self.query),
            ("view", &self.view),
            ("from", &self.from),
            ("to", &self.to),
            ("scope", &self.scope),
        ];
        let given = pairs
            .iter()
            .filter(|(name, value)| *name != "scope" || !value.is_empty());
        let mut query: Vec<String> = given.map(|(k, v)| format!("{k}={}", encode(v))).collect();
        query.extend(
            self.hidden()
                .into_iter()
                .map(|(k, v)| format!("{}={}", encode(&k), encode(&v))),
        );
        format!("/explore?{}", query.join("&"))
    }

    /// The other boxes as form names and values.
    fn hidden(&self) -> Vec<(String, String)> {
        let named = |path: &str| match path.strip_prefix("has_") {
            Some(path) => format!("has_f.{path}"),
            None => format!("f.{path}"),
        };
        let given = self.more.iter().filter(|(_, value)| !value.is_empty());
        given.map(|(path, value)| (named(path), value.clone())).collect()
    }

    /// The target this query is, for a data source of this kind.
    fn target(&self, kind: &str) -> Value {
        let mut target = json!({});
        let Some((&(key, ..), rest)) = query_fields::fields(kind).split_first() else {
            target["expr"] = json!(self.query);
            return target;
        };
        if !self.query.is_empty() || key == "stringInput" {
            query_fields::set(&mut target, key, json!(self.query));
        }
        let form = self.more.clone().into_iter().collect();
        query_fields::apply(rest, &mut target, &form, "");
        query_fields::finish(kind, &mut target);
        target
    }

    /// The panel that shows this query, also what "add to a dashboard" stores.
    pub(super) fn panel(&self, source: &Source) -> Value {
        let kind = VIEWS.iter().find(|v| v.0 == self.view).map_or("timeseries", |v| v.2);
        let reference = json!({ "type": source.kind, "uid": source.uid });
        let key = query_fields::main(&source.kind).unwrap_or("expr");
        let mut target = self.target(&source.kind);
        target["refId"] = json!("A");
        target["datasource"] = reference.clone();
        match key {
            "rawSql" => target["format"] = json!(if kind == "timeseries" { "time_series" } else { "table" }),
            // Influx speaking SQL keeps its own main box.
            "stringInput" if target["scenarioId"].is_null() => {
                target["scenarioId"] = json!(if self.query.is_empty() {
                    "random_walk"
                } else {
                    "csv_metric_values"
                });
            }
            _ => {}
        }
        json!({ "type": kind, "title": "Result", "datasource": reference, "targets": [target] })
    }
}

pub(super) fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

struct Past {
    uid: String,
    source: String,
    query: String,
    address: String,
    starred: bool,
}

#[derive(Template)]
#[template(path = "explore.html")]
struct Explore {
    /// (label, address) of the files of the shown log lines.
    downloads: Vec<(&'static str, String)>,
    shell: Shell,
    sources: Vec<Source>,
    source: String,
    query: String,
    query_help: &'static str,
    /// The other boxes of the query, and the same as hidden fields of the other forms.
    inputs: Vec<query_fields::Input>,
    hidden: Vec<(String, String)>,
    view: String,
    views: [(&'static str, &'static str, &'static str); 5],
    from: String,
    to: String,
    scope: String,
    scopes: Vec<Scope>,
    /// (label, address, current)
    quick: Vec<(String, String, bool)>,
    result: Option<PanelView>,
    /// Where the first slice of a streamed Tempo search is.
    stream: Option<String>,
    boards: Vec<(String, String)>,
    can_share: bool,
    history: Vec<Past>,
    only_starred: bool,
    error: String,
}

async fn past(base: &Base, me: &Session, pool: &PgPool, sources: &[Source], starred: bool) -> Result<Vec<Past>, Error> {
    let mut wanted = vec![("limit".to_owned(), "20".to_owned())];
    if starred {
        wanted.push(("onlyStarred".to_owned(), "true".to_owned()));
    }
    let Json(found) = history::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    let entries = found["result"]["queryHistory"].as_array().into_iter().flatten();
    Ok(entries
        .filter_map(|entry| {
            let uid = entry["datasourceUid"].as_str()?;
            let source = sources.iter().find(|s| s.uid == uid)?;
            let asked = Asked::again(source, &entry["queries"][0]);
            Some(Past {
                uid: entry["uid"].as_str()?.to_owned(),
                source: source.name.clone(),
                address: asked.address(base),
                query: asked.query,
                starred: entry["starred"] == true,
            })
        })
        .collect())
}

async fn shown(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    params: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let sources = match sources(&me, &pool).await {
        Ok(sources) => sources,
        Err(error) => return problem(base, error.status()),
    };
    let mut asked = Asked::read(&params);
    // A bare visit only shows the form, an address with a source runs it.
    let run = !asked.source.is_empty();
    if !sources.iter().any(|s| s.uid == asked.source) {
        asked.source = sources
            .iter()
            .find(|s| s.default)
            .or(sources.first())
            .map(|s| s.uid.clone())
            .unwrap_or_default();
    }
    let source = sources.iter().find(|s| s.uid == asked.source);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let range = HashMap::from([
        ("from".to_owned(), asked.from.clone()),
        ("to".to_owned(), asked.to.clone()),
    ]);
    let fixed = match zone(&pool, &me, &Value::Null).await {
        Ok(fixed) => fixed,
        Err(error) => return problem(base, error.status()),
    };
    let time = when(&range, &json!({}), now, fixed);
    let mut error = refused.as_ref().map(ToString::to_string).unwrap_or_default();
    if time.bad {
        error = "That time range is not valid, showing the last 6 hours.".into();
    }
    (asked.from, asked.to) = (time.from, time.to);
    let scopes = match scopes::list(&pool, me.org_id).await {
        Ok(scopes) => scopes,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    if let Some(source) = source.filter(|_| !params.contains_key("view")) {
        view_of(&source.kind, &asked.query).clone_into(&mut asked.view);
    }
    asked.scope = scopes::chosen(&scopes, [asked.scope.as_str()].into_iter())
        .pop()
        .unwrap_or_default();
    // A Tempo source set to stream shows a search as it comes in. A bare trace id is not a search.
    let streamed = match source.filter(|s| run && s.kind == "tempo") {
        Some(source) if asked.query.is_empty() || !asked.query.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let set: Result<Option<bool>, sqlx::Error> = sqlx::query_scalar(
                "SELECT coalesce(json_data->'streamingEnabled'->>'search' = 'true', false)
                 FROM data_source WHERE org_id = $1 AND uid = $2",
            )
            .bind(me.org_id)
            .bind(&source.uid)
            .fetch_optional(&pool)
            .await;
            match set {
                Ok(set) => set == Some(true),
                Err(error) => return problem(base, Error::from(error).status()),
            }
        }
        _ => false,
    };
    // Metric queries of TraceQL draw a chart, they are asked for in one piece.
    let streamed = streamed && !["rate(", "_over_time("].iter().any(|f| asked.query.contains(f));
    let stream = streamed.then(|| stream::address(&base, &asked, time.range, 0, 20));
    let result = match source.filter(|_| run && !streamed) {
        Some(source) => {
            let panel = narrowed(&asked, source, &scopes);
            let account = (me.account_id, me.org_role.clone());
            let said = [
                ("source", &asked.source),
                ("q", &asked.query),
                ("view", &asked.view),
                ("from", &asked.from),
                ("to", &asked.to),
                ("scope", &asked.scope),
            ];
            let boxes = asked.more.iter().map(|(path, value)| {
                let name = match path.strip_prefix("has_") {
                    Some(path) => format!("has_f.{path}"),
                    None => format!("f.{path}"),
                };
                (name, value.clone())
            });
            let page = table::Page {
                query: said
                    .into_iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(k, v)| (k.to_owned(), v.clone()))
                    .chain(boxes)
                    .collect(),
                root: Some(base.url("")),
                ..table::Page::default()
            };
            Some(
                draw_paged(
                    pool.clone(),
                    me.org_id,
                    account,
                    panel,
                    time.range,
                    "explore".into(),
                    page,
                )
                .await,
            )
        }
        None => None,
    };
    let downloads = match asked.view == "logs" && result.is_some() && !hidden_downloads(&pool).await {
        true => {
            let address = asked.address(&base);
            [("txt", "Text"), ("json", "JSON"), ("csv", "CSV")]
                .map(|(format, label)| {
                    let to = format!("/explore/download?format={format}&");
                    (label, address.replacen("/explore?", &to, 1))
                })
                .to_vec()
        }
        false => Vec::new(),
    };
    let only_starred = match params.get("starred") {
        Some(asked) => asked != "0",
        None => preferences::mine(me.clone(), State(pool.clone()))
            .await
            .is_ok_and(|Json(chosen)| chosen["queryHistory"]["homeTab"] == "starred"),
    };
    let history = match past(&base, &me, &pool, &sources, only_starred).await {
        Ok(history) => history,
        Err(error) => return problem(base, error.status()),
    };
    let can_share = me.require_editor().is_ok();
    let mut boards = Vec::new();
    let ranges = quick_ranges(&pool).await;
    if run && can_share {
        let wanted = vec![("type".to_owned(), "dash-db".to_owned())];
        let Json(found) = match search::search(me.clone(), State(pool), Query(wanted)).await {
            Ok(found) => found,
            Err(error) => return problem(base, error.status()),
        };
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        boards = found
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| (text(&d["uid"]), text(&d["title"])))
            .collect();
    }
    let quick = ranges
        .into_iter()
        .map(|(from, to, label)| {
            let current = asked.from == from && asked.to == to;
            let range = Asked {
                from,
                to,
                ..asked.clone()
            };
            (label, range.address(&base), current)
        })
        .collect();
    let kind: &str = source.map_or("", |s| &s.kind);
    let query_help = language(kind).1;
    let rest = query_fields::fields(kind).get(1..).unwrap_or_default();
    let inputs = query_fields::inputs(rest, &asked.target(kind), "f.");
    let hidden = asked.hidden();
    let status = refused.map_or(StatusCode::OK, |e| e.status());
    let view = Explore {
        shell,
        query_help,
        source: asked.source,
        query: asked.query,
        inputs,
        hidden,
        view: asked.view,
        views: VIEWS,
        from: asked.from,
        to: asked.to,
        scope: asked.scope,
        scopes,
        quick,
        result,
        downloads,
        stream,
        boards,
        can_share,
        history,
        only_starred,
        error,
        sources,
    };
    page(status, &view)
}

/// The panel to run. The form keeps the query as typed, only what is sent is narrowed by the
/// chosen scope.
fn narrowed(asked: &Asked, source: &Source, scopes: &[Scope]) -> Value {
    let mut panel = asked.panel(source);
    let matchers = scopes::narrowing(scopes, std::slice::from_ref(&asked.scope)).join(",");
    if let Some(expr) = panel["targets"][0]["expr"].as_str()
        && !matchers.is_empty()
        && matches!(source.kind.as_str(), "prometheus" | "loki")
    {
        panel["targets"][0]["expr"] = json!(matcher::matched(expr, &matchers, source.kind == "loki"));
    }
    panel
}

async fn hidden_downloads(pool: &PgPool) -> bool {
    platform::stored(pool, "explore.hide_logs_download").await.as_deref() == Some("true")
}

/// A cell that a spreadsheet would run as a formula is kept as text.
fn cell(text: &str) -> String {
    match text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        true => format!("'{text}"),
        false => text.to_owned(),
    }
}

/// The log lines of one query as a file, as many as the query returns.
fn written(format: &str, frames: &[(String, Frame)]) -> Option<(&'static str, Vec<u8>)> {
    let lines = panels::all_lines(frames).into_iter().map(|line| {
        let time = chrono::DateTime::from_timestamp_millis(line.ms).unwrap_or_default();
        let time = time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let labels: BTreeMap<String, String> = line.pairs.into_iter().collect();
        (time, labels, line.text)
    });
    match format {
        "txt" => {
            let text: String = lines.map(|(time, _, line)| format!("{time}\t{line}\n")).collect();
            Some(("text/plain; charset=utf-8", text.into_bytes()))
        }
        "json" => {
            let list: Vec<Value> = lines
                .map(|(time, labels, line)| json!({ "time": time, "labels": labels, "line": line }))
                .collect();
            Some(("application/json", Value::Array(list).to_string().into_bytes()))
        }
        "csv" => {
            let mut out = csv::Writer::from_writer(Vec::new());
            out.write_record(["time", "labels", "line"]).ok()?;
            for (time, labels, line) in lines {
                let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
                out.write_record([time, cell(&labels.join(", ")), cell(&line)]).ok()?;
            }
            Some(("text/csv; charset=utf-8", out.into_inner().ok()?))
        }
        _ => None,
    }
}

async fn download(
    State(pool): State<PgPool>,
    me: Session,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, Error> {
    let missing = || Error::new(StatusCode::NOT_FOUND, "Not found");
    if hidden_downloads(&pool).await {
        return Err(Error::new(StatusCode::FORBIDDEN, "Log downloads are turned off"));
    }
    let all = sources(&me, &pool).await?;
    let asked = Asked::read(&params);
    let source = all.iter().find(|s| s.uid == asked.source).ok_or_else(missing)?;
    let format = params.get("format").map(String::as_str).unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let range = HashMap::from([
        ("from".to_owned(), asked.from.clone()),
        ("to".to_owned(), asked.to.clone()),
    ]);
    let fixed = zone(&pool, &me, &Value::Null).await?;
    let time = when(&range, &json!({}), now, fixed);
    let scopes = scopes::list(&pool, me.org_id).await?;
    let (queries, _) = queries(&narrowed(&asked, source, &scopes), None, time.range);
    access::require_sources(&pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
    let mut frames = Vec::new();
    for (ref_id, outcome) in run_for(&pool, &me, queries, time.range).await? {
        let found = outcome.map_err(|_| Error::new(StatusCode::BAD_GATEWAY, "The query failed"))?;
        frames.extend(found.into_iter().map(|frame| (ref_id.clone(), frame)));
    }
    let (kind, body) = written(format, &frames).ok_or_else(missing)?;
    let headers = [
        (header::CONTENT_TYPE, kind.to_owned()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"logs.{format}\""),
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
    ];
    Ok((headers, body).into_response())
}

async fn explore(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(mut params): Query<HashMap<String, String>>,
) -> Response {
    if let Some(back) = platform::stored(&pool, "explore.defaultTimeOffset").await {
        params.entry("from".into()).or_insert(format!("now-{back}"));
    }
    match open(&base, &pool, me, "explore").await {
        Ok((shell, me)) => shown(base, shell, me, pool, params, None).await,
        Err(status) => problem(base, status),
    }
}

fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

/// Does what the form asks and says where to go next.
async fn done(base: &Base, me: Session, pool: PgPool, form: &HashMap<String, String>) -> Result<String, Error> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let asked = Asked::read(form);
    let all = sources(&me, &pool).await?;
    let source = || {
        all.iter()
            .find(|s| s.uid == asked.source)
            .ok_or(Error::new(StatusCode::NOT_FOUND, "Data source not found"))
    };
    let pool = State(pool);
    let past = Path(field("uid").to_owned());
    match field("action") {
        "star" => {
            let _ = history::star(me, pool, past).await?;
        }
        "unstar" => {
            let _ = history::unstar(me, pool, past).await?;
        }
        "forget" => {
            let _ = history::remove(me, pool, past).await?;
        }
        "save" => {
            source()?;
            saved_queries::save(&pool, &me, &asked, form).await?;
            return Ok(base.url("/explore/saved"));
        }
        "add" => {
            let source = source()?;
            let board = field("dashboard").to_owned();
            let Json(found) = store::one(me.clone(), pool.clone(), Path(board.clone())).await?;
            let mut dashboard = found["dashboard"].clone();
            let mut panel = asked.panel(source);
            let title = field("title");
            panel["title"] = json!(if title.is_empty() { "From Explore" } else { title });
            let panels = dashboard["panels"].as_array().cloned().unwrap_or_default();
            let number = |p: &Value, a: &str, b: &str| p[a][b].as_u64();
            let id = panels.iter().filter_map(|p| p["id"].as_u64()).max().unwrap_or(0) + 1;
            let y = panels
                .iter()
                .map(|p| number(p, "gridPos", "y").unwrap_or(0) + number(p, "gridPos", "h").unwrap_or(8))
                .max()
                .unwrap_or(0);
            panel["id"] = json!(id);
            panel["gridPos"] = json!({ "x": 0, "y": y, "w": 12, "h": 8 });
            let mut panels = panels;
            panels.push(panel);
            dashboard["panels"] = Value::Array(panels);
            let save = store::Save {
                dashboard,
                folder_uid: found["meta"]["folderUid"].as_str().map(str::to_owned),
                folder_id: None,
                message: None,
                overwrite: false,
            };
            let _ = store::save(me, pool, Json(save)).await?;
            return Ok(base.url(&format!("/d/{board}")));
        }
        _ => {
            let source = source()?;
            let queries = asked.panel(source)["targets"].clone();
            let new = input(json!({ "datasourceUid": source.uid, "queries": queries }))?;
            let _ = history::add(me, pool, Json(new)).await?;
        }
    }
    Ok(asked.address(base))
}

async fn act(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match done(&base, me.clone(), pool.clone(), &form).await {
        Ok(next) => Redirect::to(&next).into_response(),
        Err(error) => shown(base, shell, me, pool, form, Some(error)).await,
    }
}

/// More names than anyone reads; the filter narrows them.
const SHOWN: usize = 500;

#[derive(Template)]
#[template(path = "explore_metrics.html")]
struct Metrics {
    shell: Shell,
    sources: Vec<Source>,
    source: String,
    filter: String,
    /// (name, address in Explore)
    names: Vec<(String, String)>,
    total: usize,
    error: String,
    scope: String,
    scopes: Vec<Scope>,
    /// (prefix, how many names begin with it, address, current), the most common first.
    prefixes: Vec<(String, usize, String, bool)>,
    /// (label, address, current)
    labels: Vec<(String, String, bool)>,
    prefix: String,
    label: String,
}

/// Prefixes and labels listed beside the names.
const SIDE: usize = 30;

/// The part of a metric name before its first underscore or colon, by convention what made it.
fn prefix_of(name: &str) -> &str {
    name.split(['_', ':']).next().unwrap_or(name)
}

/// The text values of the `data` list of a Prometheus answer.
fn texts(answer: &Value) -> impl Iterator<Item = &str> {
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

async fn metrics(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let mut sources = match sources(&me, &pool).await {
        Ok(sources) => sources,
        Err(error) => return problem(base, error.status()),
    };
    sources.retain(|s| s.kind == "prometheus");
    let field = |name: &str| params.get(name).map(|v| v.trim()).unwrap_or_default();
    // Only a source out of the permitted list is ever asked.
    let source = sources
        .iter()
        .find(|s| s.uid == field("source"))
        .or(sources.first())
        .map(|s| s.uid.clone())
        .unwrap_or_default();
    let filter = field("filter").to_owned();
    let wanted = filter.to_lowercase();
    let mut names = Vec::new();
    let mut labels = Vec::new();
    let mut error = String::new();
    // Only a well formed label name reaches the selector.
    let label = Some(field("label"))
        .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or_default()
        .to_owned();
    let scopes = match scopes::list(&pool, me.org_id).await {
        Ok(scopes) => scopes,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let scope = scopes::chosen(&scopes, [field("scope")].into_iter())
        .pop()
        .unwrap_or_default();
    if !source.is_empty() {
        let mut path = "api/v1/label/__name__/values".to_owned();
        let mut matchers = scopes::narrowing(&scopes, std::slice::from_ref(&scope));
        if !label.is_empty() {
            matchers.push(format!(r#"{label}!="""#));
        }
        let matchers = matchers.join(",");
        if !matchers.is_empty() {
            // Prometheus refuses a selector that would also match a series without labels.
            let selector = encode(&format!(r#"{{__name__=~".+",{matchers}}}"#));
            path = format!("{path}?match%5B%5D={selector}");
        }
        match lookup(&pool, me.org_id, &source, &path).await {
            Ok(answer) => names.extend(
                texts(&answer)
                    .filter(|name| name.to_lowercase().contains(&wanted))
                    .map(str::to_owned),
            ),
            Err(message) => error = message,
        }
        if let Ok(answer) = lookup(&pool, me.org_id, &source, "api/v1/labels").await {
            labels.extend(
                texts(&answer)
                    .filter(|l| *l != "__name__")
                    .take(SIDE)
                    .map(str::to_owned),
            );
        }
    }
    let prefix = field("prefix").to_owned();
    let here = |prefix: &str, label: &str| {
        let pairs = [
            ("source", source.as_str()),
            ("filter", &filter),
            ("scope", &scope),
            ("prefix", prefix),
            ("label", label),
        ];
        let query: Vec<String> = pairs
            .iter()
            .filter(|p| !p.1.is_empty())
            .map(|(name, value)| format!("{name}={}", encode(value)))
            .collect();
        base.url(&format!("/explore/metrics?{}", query.join("&")))
    };
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for name in &names {
        *counts.entry(prefix_of(name)).or_default() += 1;
    }
    let mut counts: Vec<(&str, usize)> = counts.into_iter().collect();
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    // Picking the current one again lets go of it.
    let prefixes = counts
        .into_iter()
        .take(SIDE)
        .map(|(one, count)| {
            let current = one == prefix;
            (
                one.to_owned(),
                count,
                here(if current { "" } else { one }, &label),
                current,
            )
        })
        .collect();
    let labels = labels
        .into_iter()
        .map(|one| {
            let current = one == label;
            let to = here(&prefix, if current { "" } else { &one });
            (one, to, current)
        })
        .collect();
    if !prefix.is_empty() {
        names.retain(|name| prefix_of(name) == prefix);
    }
    let total = names.len();
    let names = names
        .into_iter()
        .take(SHOWN)
        .map(|name| {
            let mut asked = Asked::of(&source, &name, "chart");
            asked.scope.clone_from(&scope);
            (name, asked.address(&base))
        })
        .collect();
    let view = Metrics {
        shell,
        sources,
        source,
        filter,
        names,
        total,
        error,
        scope,
        scopes,
        prefixes,
        labels,
        prefix,
        label,
    };
    page(StatusCode::OK, &view)
}

#[cfg(test)]
mod tests;
