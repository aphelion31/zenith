//! Explore: try queries on data sources, side by side if wanted, look back at earlier ones and
//! keep the good ones on a dashboard, in a notebook, under a title or as a short link.
//! Dependencies: history, dashboards::store and sharing, data::correlations (API handlers),
//! ui::dashboards (drawing a panel). Main functions: router.
//! Side effects: Running queries records them, the forms save dashboards, notebooks and links.

use std::collections::{BTreeMap, HashMap};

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
    dashboards::{self, PanelView, When, draw_paged, now_ms, queries, quick_ranges, when, zone},
    matcher, notebooks, open, page, panels, problem, saved_queries, table,
};
use crate::platform;
use crate::{
    AppState, access,
    dashboards::{preferences, search, sharing, store},
    data::{self, Key, correlations, lookup, query::run_for},
    error::Error,
    frame::Frame,
    history,
    scopes::{self, Scope},
    session::Session,
};

mod asked;
mod inspect;
mod logs;
mod stream;
pub(in crate::ui) mod traces;

pub(super) use asked::{Asked, text_of};
use asked::{offered, says};

/// (value, label, panel type)
pub(super) const VIEWS: [(&str, &str, &str); 5] = [
    ("chart", "Chart", "timeseries"),
    ("table", "Table", "table"),
    ("logs", "Log lines", "logs"),
    ("trace", "Trace", "traces"),
    ("flame", "Flame graph", "flamegraph"),
];

/// Months after January, as a fiscal year counts them.
const MONTHS: [(&str, &str); 12] = [
    ("0", "January"),
    ("1", "February"),
    ("2", "March"),
    ("3", "April"),
    ("4", "May"),
    ("5", "June"),
    ("6", "July"),
    ("7", "August"),
    ("8", "September"),
    ("9", "October"),
    ("10", "November"),
    ("11", "December"),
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
        .route("/explore/panel/{uid}/{panel}", get(of_panel))
        .route("/explore/download", get(download))
        .route("/explore/inspect", get(inspect::handle))
        .route("/d/{uid}/panel/{panel}/inspect", get(inspect::of_panel))
        .route("/explore/stream", get(stream::handle))
        .route("/explore/tail", get(logs::tail))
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

#[derive(Clone)]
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

/// The query form of one pane.
#[derive(Template)]
#[template(path = "explore_form.html")]
struct QueryForm<'a> {
    at: usize,
    /// Where the form goes: this page as it is now.
    action: &'a str,
    sources: Vec<dashboards::Source>,
    source: &'a str,
    queries: Vec<queries::QueryBox>,
    mixed: bool,
    query_help: &'static str,
    /// Where the columns of the other queries are asked for, and those queries.
    query_url: String,
    columns: String,
    view: &'a str,
    views: [(&'static str, &'static str, &'static str); 5],
    from: &'a str,
    to: &'a str,
    scope: &'a str,
    scopes: Vec<Scope>,
    zone: &'a str,
    fiscal: &'a str,
    months: [(&'static str, &'static str); 12],
    refresh: &'a str,
    steps: Vec<&'static str>,
    split: bool,
    linked: bool,
}

impl QueryForm<'_> {
    fn per_query<'a>(&'a self, chosen: &'a str) -> Vec<(&'a str, String)> {
        queries::per_query(&self.sources, chosen)
    }
}

/// What can be done with the queries of a pane once they ran.
#[derive(Template)]
#[template(path = "explore_keep.html")]
struct Keep<'a> {
    at: usize,
    address: &'a str,
    /// (name, text) of the queries that can be kept one by one.
    queries: Vec<(String, String)>,
    boards: &'a [(String, String)],
    notebooks: &'a [(String, String)],
    can_share: bool,
    /// Names of what this pane shows, for a link to the query of the pane beside it.
    fields: Vec<String>,
    beside: Option<String>,
}

struct Pane {
    at: usize,
    form: String,
    keep: String,
    names: Vec<String>,
    result: Option<PanelView>,
    /// It was run, but no query says anything yet.
    silent: bool,
    /// Where the first slice of a streamed Tempo search is.
    stream: Option<String>,
    /// (label, address, current)
    quick: Vec<(String, String, bool)>,
    /// (label, address) of the files of the shown log lines.
    downloads: Vec<(&'static str, String)>,
    /// Where the inspector of this run is.
    inspect: Option<String>,
    /// The zone its times are shown in, the browser's own when nobody named one.
    zone: Option<&'static str>,
    bad_time: bool,
}

#[derive(Template)]
#[template(path = "explore.html")]
struct Explore {
    shell: Shell,
    empty: bool,
    panes: Vec<Pane>,
    /// This page and how often it is asked for again.
    refresh: Option<(String, &'static str)>,
    /// The short link just made.
    short: Option<String>,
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
            let asked = Asked::rerun(entry["datasourceUid"].as_str()?, &entry["queries"], sources)?;
            Some(Past {
                uid: entry["uid"].as_str()?.to_owned(),
                source: asked.lead(sources)?.name,
                address: asked.address(base),
                query: said(&entry["queries"], &asked),
                starred: entry["starred"] == true,
            })
        })
        .collect())
}

/// The texts of the queries of one run.
fn said(queries: &Value, asked: &Asked) -> String {
    if asked.stored.is_empty() && queries.as_array().is_none_or(|list| list.len() < 2) {
        return asked.query.clone();
    }
    let texts: Vec<String> = asked.stored.iter().map(text_of).filter(|t| !t.is_empty()).collect();
    texts.join("; ")
}

/// What every pane of one page needs.
struct Common<'a> {
    base: &'a Base,
    me: &'a Session,
    pool: &'a PgPool,
    params: &'a HashMap<String, String>,
    sources: Vec<Source>,
    scopes: Vec<Scope>,
    ranges: Vec<(String, String, String)>,
    steps: Vec<&'static str>,
    /// Dashboards and notebooks the queries can go to.
    boards: Vec<(String, String)>,
    notebooks: Vec<(String, String)>,
    can_share: bool,
    downloads: bool,
}

/// The time of a pane, counted in its zone.
async fn timed(pool: &PgPool, me: &Session, asked: &Asked) -> Result<(When, Option<&'static str>), Error> {
    let mut board = json!({ "timezone": asked.around.zone });
    if let Ok(month) = asked.around.fiscal.parse::<u64>() {
        board["fiscalYearStartMonth"] = json!(month);
    }
    let said = HashMap::from([
        ("from".to_owned(), asked.from.clone()),
        ("to".to_owned(), asked.to.clone()),
        ("refresh".to_owned(), asked.around.refresh.clone()),
    ]);
    let zone = zone(pool, me, &board).await?;
    Ok((when(&said, &board, now_ms(), zone), zone.map(|zone| zone.name())))
}

/// Whether a Tempo search is shown as it comes in. A bare trace id is not a search, and metric
/// queries of TraceQL draw a chart, they are asked for in one piece.
async fn streams(pool: &PgPool, me: &Session, asked: &Asked, source: &Source) -> Result<bool, Error> {
    let query = &asked.query;
    let search = query.is_empty() || !query.bytes().all(|b| b.is_ascii_hexdigit());
    let metric = ["rate(", "_over_time("].iter().any(|f| query.contains(f));
    if source.kind != "tempo" || asked.stored.len() > 1 || !search || metric {
        return Ok(false);
    }
    let set: Option<bool> = sqlx::query_scalar(
        "SELECT coalesce(json_data->'streamingEnabled'->>'search' = 'true', false)
         FROM data_source WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(&source.uid)
    .fetch_optional(pool)
    .await?;
    Ok(set == Some(true))
}

/// The boxes of the right pane under ids of their own, since a label must find its own box.
fn apart(html: String, at: usize) -> String {
    if at == 0 {
        return html;
    }
    // Text people wrote has its quotes escaped, so only attributes match.
    [" id=\"", " data-copy=\"", " for=\"", " aria-describedby=\"", " list=\""]
        .into_iter()
        .fold(html, |html, mark| html.replace(mark, &format!("{mark}right-")))
}

fn drawn(template: &impl Template, at: usize) -> Result<String, Error> {
    let failed = |error| {
        tracing::error!(%error, "template error");
        Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The page could not be drawn")
    };
    Ok(apart(template.render().map_err(failed)?, at))
}

async fn pane(on: &Common<'_>, mut asked: Asked, at: usize) -> Result<(Pane, Asked), Error> {
    // A bare visit only shows the form, an address with a source runs it.
    let run = !asked.source.is_empty();
    if asked.lead(&on.sources).is_none() && asked.source != queries::MIXED {
        asked.source = on.sources.first().map(|s| s.uid.clone()).unwrap_or_default();
        if !run {
            asked.view.clear();
        }
        asked = asked.settled(&on.sources);
    }
    let controls = logs::Controls::read(on.params, at);
    if asked.lead(&on.sources).is_some_and(|s| s.kind == "loki")
        && let Some(kept) = logs::as_selector(&asked.query)
    {
        asked.query = kept;
    }
    let (time, zone) = timed(on.pool, on.me, &asked).await?;
    (asked.from, asked.to) = (time.from.clone(), time.to.clone());
    asked.scope = scopes::chosen(&on.scopes, [asked.scope.as_str()].into_iter())
        .pop()
        .unwrap_or_default();
    let source = asked.lead(&on.sources);
    let address = asked.address(on.base);

    let mut stream = None;
    let mut result = None;
    let mut silent = false;
    if let Some(source) = source.as_ref().filter(|_| run) {
        let mut panel = narrowed(&asked, source, &on.scopes);
        traces::ask(&mut panel, &asked, on.params, at);
        silent = panel["targets"].as_array().is_none_or(Vec::is_empty);
        if streams(on.pool, on.me, &asked, source).await? {
            stream = Some(stream::address(on.base, &asked, time.range, 0, 20));
        } else if !silent && asked.view == "logs" {
            let range = time.range;
            let (html, errors) =
                logs::shown(on.base, on.pool, on.me, &asked, source, &on.scopes, range, &controls).await;
            result = Some(PanelView::drawn(apart(html, at), errors));
        } else if !silent {
            let own = on.params.iter().filter(|(name, _)| table::owns(name));
            let page = table::Page {
                query: asked
                    .pairs()
                    .into_iter()
                    .chain(own.map(|(k, v)| (k.clone(), v.clone())))
                    .collect(),
                root: Some(on.base.url("")),
                ..table::Page::default()
            };
            let account = (on.me.account_id, on.me.org_role.clone());
            let id = if at == 0 { "explore" } else { "explore-right" };
            let (pool, org_id) = (on.pool.clone(), on.me.org_id);
            let mut view = draw_paged(pool, org_id, account, panel, time.range, id.into(), page).await;
            let lines = logs::sample(
                on.base, on.pool, on.me, &asked, source, &on.scopes, time.range, &controls,
            );
            if let Some(lines) = lines.await {
                view.html.push_str(&apart(lines, at));
            }
            result = Some(view);
        }
    }
    let downloads = match asked.view == "logs" && result.is_some() && on.downloads {
        true => [("txt", "Text"), ("json", "JSON"), ("csv", "CSV")]
            .map(|(format, label)| {
                let to = format!("/explore/download?format={format}&pane={at}&");
                (label, address.replacen("/explore?", &to, 1))
            })
            .to_vec(),
        false => Vec::new(),
    };
    let quick = on.ranges.iter().map(|(from, to, label)| {
        let mut next = asked.clone();
        next.over(from, to);
        let current = asked.from == *from && asked.to == *to;
        (
            label.clone(),
            format!("{}{}", next.address(on.base), controls.suffix()),
            current,
        )
    });
    let quick = quick.collect();

    let kind = source.as_ref().map_or("", |s| s.kind.as_str());
    let whole = source.as_ref().map(|s| asked.panel(s)).unwrap_or_default();
    let targets = whole["targets"].as_array().map(Vec::as_slice).unwrap_or_default();
    let plain = targets.iter().filter(|t| t["datasource"]["type"] != "__expr__");
    let mixed = asked.source == queries::MIXED;
    let offered = offered(&on.sources);
    let form = QueryForm {
        at,
        action: &address,
        source: &asked.source,
        queries: queries::boxes(&whole, &asked.source, &offered),
        sources: offered,
        mixed,
        query_help: match mixed {
            true => "Each query asks the source picked beside it.",
            false => language(kind).1,
        },
        query_url: on.base.url("/api/ds/query"),
        columns: Value::Array(plain.clone().cloned().collect()).to_string(),
        view: &asked.view,
        views: VIEWS,
        from: &asked.from,
        to: &asked.to,
        scope: &asked.scope,
        scopes: on.scopes.clone(),
        zone: &asked.around.zone,
        fiscal: &asked.around.fiscal,
        months: MONTHS,
        refresh: time.refresh,
        steps: on.steps.clone(),
        split: asked.around.other.is_some(),
        linked: asked.around.linked,
    };
    let form = drawn(&form, at)?;
    let ran = result.is_some() || stream.is_some();
    let beside = asked.around.other.as_ref().filter(|_| at == 0 && on.can_share);
    let keep = Keep {
        at,
        address: &address,
        queries: plain
            .filter(|t| says(t))
            .map(|t| (t["refId"].as_str().unwrap_or_default().to_owned(), text_of(t)))
            .collect(),
        boards: &on.boards,
        notebooks: &on.notebooks,
        can_share: on.can_share,
        fields: result.as_ref().map(|r| r.fields.clone()).unwrap_or_default(),
        beside: beside.and_then(|other| other.lead(&on.sources)).map(|s| s.name),
    };
    let keep = if ran { drawn(&keep, at)? } else { String::new() };
    let names = targets.iter().filter_map(|t| t["refId"].as_str()).map(str::to_owned);
    let pane = Pane {
        at,
        names: names.collect(),
        form,
        keep,
        result,
        silent,
        stream,
        quick,
        downloads,
        inspect: inspect::address(on.base, &asked, at, ran),
        zone,
        bad_time: time.bad,
    };
    Ok((pane, asked))
}

/// Dashboards an editor can add to.
async fn boards(me: &Session, pool: &PgPool) -> Result<Vec<(String, String)>, Error> {
    let wanted = vec![("type".to_owned(), "dash-db".to_owned())];
    let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let found = found.as_array().into_iter().flatten();
    Ok(found.map(|d| (text(&d["uid"]), text(&d["title"]))).collect())
}

async fn built(
    base: &Base,
    shell: Shell,
    me: &Session,
    pool: &PgPool,
    params: &HashMap<String, String>,
    refused: Option<&Error>,
) -> Result<Explore, Error> {
    let sources = sources(me, pool).await?;
    let asked = Asked::panes(params, &sources);
    let can_share = me.require_editor().is_ok();
    let keeps = can_share && asked.iter().any(|pane| !pane.source.is_empty());
    let on = Common {
        base,
        me,
        pool,
        params,
        scopes: scopes::list(pool, me.org_id).await?,
        ranges: quick_ranges(pool).await,
        steps: dashboards::steps(pool).await,
        boards: if keeps { boards(me, pool).await? } else { Vec::new() },
        notebooks: if keeps {
            notebooks::writable(pool, me).await?
        } else {
            Vec::new()
        },
        can_share,
        downloads: !hidden_downloads(pool).await,
        sources,
    };
    let mut panes = Vec::new();
    let mut refresh = None;
    if !on.sources.is_empty() {
        let drawing = asked.into_iter().enumerate().map(|(at, asked)| pane(&on, asked, at));
        for (pane, asked) in futures_util::future::try_join_all(drawing).await? {
            let every = on.steps.iter().find(|step| **step == asked.around.refresh);
            refresh = every.map(|every| (asked.address(base), *every));
            panes.push(pane);
        }
    }
    let only_starred = match params.get("starred") {
        Some(asked) => asked != "0",
        None => preferences::mine(me.clone(), State(pool.clone()))
            .await
            .is_ok_and(|Json(chosen)| chosen["queryHistory"]["homeTab"] == "starred"),
    };
    // Only a code, so that the address cannot put other words on the page.
    let short = params
        .get("short")
        .filter(|code| !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    Ok(Explore {
        shell,
        empty: on.sources.is_empty(),
        panes,
        refresh,
        short: short.map(|code| base.url(&format!("/goto/{code}"))),
        history: past(base, me, pool, &on.sources, only_starred).await?,
        only_starred,
        error: refused.map(ToString::to_string).unwrap_or_default(),
    })
}

async fn shown(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    params: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    match built(&base, shell, &me, &pool, &params, refused.as_ref()).await {
        Ok(view) => page(refused.map_or(StatusCode::OK, |e| e.status()), &view),
        Err(error) => problem(base, error.status()),
    }
}

/// The panel to run: without queries that are hidden or say nothing, the others narrowed by the
/// chosen scope. The form keeps every query as typed.
fn narrowed(asked: &Asked, source: &Source, scopes: &[Scope]) -> Value {
    let mut panel = asked.panel(source);
    let matchers = scopes::narrowing(scopes, std::slice::from_ref(&asked.scope)).join(",");
    if let Some(targets) = panel["targets"].as_array_mut() {
        // An expression may read a hidden query, so then drawing leaves those out.
        let read = targets.iter().any(|t| t["datasource"]["type"] == "__expr__");
        targets.retain(|t| (read || t["hide"] != true) && says(t));
        for target in targets.iter_mut().filter(|_| !matchers.is_empty()) {
            let loki = target["datasource"]["type"] == "loki";
            if let Some(expr) = target["expr"].as_str()
                && (loki || target["datasource"]["type"] == "prometheus")
            {
                target["expr"] = json!(matcher::matched(expr, &matchers, loki));
            }
        }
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
    let asked = Asked::read(&params, &all);
    let source = asked.lead(&all).ok_or_else(missing)?;
    let format = params.get("format").map(String::as_str).unwrap_or_default();
    let (time, _) = timed(&pool, &me, &asked).await?;
    let scopes = scopes::list(&pool, me.org_id).await?;
    let (queries, hidden) = queries(&narrowed(&asked, &source, &scopes), None, time.range);
    access::require_sources(&pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
    let mut frames = Vec::new();
    for (ref_id, outcome) in run_for(&pool, &me, queries, time.range).await? {
        if hidden.contains(&ref_id) {
            continue;
        }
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

/// Whether a posted form names a query itself. The forms of the page leave that to the address.
fn single(form: &HashMap<String, String>) -> bool {
    form.contains_key("source") && !form.contains_key("query0")
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

/// Adds the queries of a pane to a dashboard as one panel, or to a new one when none is named.
/// Returns where that dashboard is.
async fn to_board(
    me: Session,
    pool: PgPool,
    asked: &Asked,
    source: &Source,
    form: &HashMap<String, String>,
) -> Result<String, Error> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let board = field("dashboard").to_owned();
    let (mut dashboard, folder_uid) = if board.is_empty() {
        let title = field("board_title");
        if title.is_empty() {
            return Err(bad("A new dashboard needs a title"));
        }
        let time = json!({ "from": asked.from, "to": asked.to });
        (json!({ "title": title, "time": time }), None)
    } else {
        let Json(mut found) = store::one(me.clone(), State(pool.clone()), Path(board)).await?;
        let folder = found["meta"]["folderUid"].as_str().map(str::to_owned);
        (found["dashboard"].take(), folder)
    };
    let mut panel = asked.panel(source);
    let title = field("title");
    panel["title"] = json!(if title.is_empty() { "From Explore" } else { title });
    let mut panels = dashboard["panels"].as_array().cloned().unwrap_or_default();
    let number = |p: &Value, key: &str, default: u64| p["gridPos"][key].as_u64().unwrap_or(default);
    let id = panels.iter().filter_map(|p| p["id"].as_u64()).max().unwrap_or(0) + 1;
    let y = panels.iter().map(|p| number(p, "y", 0) + number(p, "h", 8)).max();
    panel["id"] = json!(id);
    panel["gridPos"] = json!({ "x": 0, "y": y.unwrap_or(0), "w": 12, "h": 8 });
    panels.push(panel);
    dashboard["panels"] = Value::Array(panels);
    let save = store::Save {
        dashboard,
        folder_uid,
        folder_id: None,
        message: None,
        overwrite: false,
    };
    let Json(saved) = store::save(me, State(pool), Json(save)).await?;
    Ok(format!("/d/{}", saved["uid"].as_str().unwrap_or_default()))
}

/// The queries of a pane one by one, each as an address of its own could say it.
pub(super) fn each(asked: &Asked, sources: &[Source]) -> Vec<(String, Asked)> {
    if asked.stored.is_empty() {
        return vec![("A".to_owned(), asked.clone())];
    }
    let targets = asked.stored.iter().filter(|t| says(t));
    targets
        .filter_map(|target| {
            let uid = queries::uid_of(target);
            let source = sources.iter().find(|s| s.uid == uid)?;
            let one = Asked {
                view: asked.view.clone(),
                ..Asked::again(source, target)
            };
            Some((target["refId"].as_str().unwrap_or_default().to_owned(), one))
        })
        .collect()
}

/// Makes values of the left pane lead to the query of the right one.
async fn correlate(
    me: Session,
    pool: PgPool,
    asked: &Asked,
    sources: &[Source],
    form: &HashMap<String, String>,
) -> Result<(), Error> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let missing = || bad("Split the page and put the query to open in the right pane");
    let other = asked.around.other.as_deref().ok_or_else(missing)?;
    let (from, to) = asked.lead(sources).zip(other.lead(sources)).ok_or_else(missing)?;
    let panel = other.panel(&to);
    let shown = panel["targets"].as_array().into_iter().flatten();
    let mut target = shown
        .filter(|t| t["hide"] != true)
        .find(|t| says(t))
        .cloned()
        .ok_or_else(missing)?;
    if let Some(target) = target.as_object_mut() {
        target.retain(|key, _| !["refId", "datasource"].contains(&key.as_str()));
    }
    if field("field").is_empty() || field("label").is_empty() {
        return Err(bad("Name the field to link from and the link"));
    }
    let new = input(json!({
        "targetUID": to.uid, "label": field("label"), "description": field("description"), "type": "query",
        "config": { "type": "query", "field": field("field"), "target": target },
    }))?;
    let _ = correlations::create(me, State(pool), Path(from.uid), Json(new)).await?;
    Ok(())
}

/// Does what the form asks and says where to go next. `address` is what the page said.
async fn done(
    base: &Base,
    me: Session,
    pool: PgPool,
    address: &HashMap<String, String>,
    form: &HashMap<String, String>,
) -> Result<String, Error> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let all = sources(&me, &pool).await?;
    let mut asked = if single(form) {
        Asked::read(form, &all)
    } else {
        let mut said = address.clone();
        said.insert("pane".to_owned(), field("pane").to_owned());
        Asked::read(&said, &all)
    };
    if form.contains_key("query0") {
        asked.apply(form, &all);
    }
    let lead = asked.lead(&all);
    let source = lead.ok_or(Error::new(StatusCode::NOT_FOUND, "Data source not found"));
    let state = State(pool.clone());
    let past = Path(field("uid").to_owned());
    match field("action") {
        "star" => drop(history::star(me, state, past).await?),
        "unstar" => drop(history::unstar(me, state, past).await?),
        "forget" => drop(history::remove(me, state, past).await?),
        // The form itself changed: another source, or an empty query to fill.
        "edit" | "add" => {}
        "split" => asked.split(&all),
        "close" => asked = asked.close(),
        "link" => {
            asked.around.linked = !asked.around.linked;
            let (from, to) = (asked.from.clone(), asked.to.clone());
            asked.over(&from, &to);
        }
        verb @ ("short" | "short_fixed") => {
            if verb == "short_fixed" {
                let fixed = |time: &When| (time.range.from.to_string(), time.range.to.to_string());
                let other = asked.around.other.as_ref().map(|other| Asked {
                    around: asked.around.clone(),
                    ..(**other).clone()
                });
                if let Some(other) = other {
                    let time = fixed(&timed(&pool, &me, &other).await?.0);
                    if let Some(kept) = &mut asked.around.other {
                        (kept.from, kept.to) = time;
                    }
                }
                (asked.from, asked.to) = fixed(&timed(&pool, &me, &asked).await?.0);
            }
            let next = asked.short(&all).path();
            let path = next.trim_start_matches('/').to_owned();
            let Json(made) = sharing::shorten(me, state, Json(sharing::NewShortUrl { path })).await?;
            let code = made["uid"].as_str().unwrap_or_default();
            return Ok(base.url(&format!("{next}&short={}", encode(code))));
        }
        "save" => {
            source?;
            let picked = each(&asked, &all);
            let named = picked.iter().find(|(name, _)| name == field("ref"));
            let (_, one) = named.or(picked.first()).ok_or(bad("There is no query to save"))?;
            saved_queries::save(&pool, &me, one, form).await?;
            return Ok(base.url("/explore/saved"));
        }
        "board" => return Ok(base.url(&to_board(me, pool, &asked, &source?, form).await?)),
        "notebook" => {
            source?;
            let picked: Vec<Asked> = each(&asked, &all).into_iter().map(|(_, one)| one).collect();
            let uid = notebooks::append(&pool, &me, field("notebook"), field("notebook_title"), &picked).await?;
            return Ok(base.url(&format!("/notebooks/{uid}")));
        }
        "correlate" => correlate(me, pool, &asked, &all, form).await?,
        _ => {
            let mut queries = asked.panel(&source?)["targets"].take();
            if let Some(queries) = queries.as_array_mut() {
                queries.retain(says);
            }
            if queries.as_array().is_some_and(|list| !list.is_empty()) {
                let new = input(json!({ "datasourceUid": asked.source, "queries": queries }))?;
                let _ = history::add(me, state, Json(new)).await?;
            }
        }
    }
    Ok(asked.short(&all).address(base))
}

async fn act(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(address): Query<HashMap<String, String>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match done(&base, me.clone(), pool.clone(), &address, &form).await {
        Ok(next) => Redirect::to(&next).into_response(),
        Err(error) => {
            let params = if single(&form) { form } else { address };
            shown(base, shell, me, pool, params, Some(error)).await
        }
    }
}

/// Opens the queries of a dashboard panel, with the variables and the time of the dashboard.
async fn of_panel(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path((uid, panel)): Path<(String, u64)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let opened = async {
        let me = me?;
        let (panel, time) = dashboards::panel_now(&pool, &me, &uid, panel, &pairs).await?;
        let sources = sources(&me, &pool).await?;
        // A panel that names no source asks the default one.
        let own = queries::uid_of(&panel);
        let default = sources.iter().find(|s| s.default).map(|s| s.uid.clone());
        let source = if own.is_empty() {
            default.unwrap_or_default()
        } else {
            own
        };
        let mut asked = Asked::rerun(&source, &panel["targets"], &sources)
            .ok_or(Error::new(StatusCode::NOT_FOUND, "Data source not found"))?;
        if let Some(view) = VIEWS.iter().find(|v| panel["type"] == v.2) {
            view.0.clone_into(&mut asked.view);
        }
        (asked.from, asked.to) = (time.from, time.to);
        Ok::<_, Error>(asked.address(&base))
    };
    match opened.await {
        Ok(address) => Redirect::to(&address).into_response(),
        Err(error) => problem(base, error.status()),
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
