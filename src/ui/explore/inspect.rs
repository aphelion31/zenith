//! The inspector of a run: how long it took, what was sent and answered, its data as JSON,
//! tables and files, and what failed.
//! Dependencies: the pane's queries (super), data::query. Main: `address`, `handle`.
//! Side effects: Runs the queries of the pane again.

use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use askama::Template;
use axum::{
    Extension,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Asked, cell, encode, narrowed, sources, timed};
use crate::{
    access,
    dashboards::{library, store},
    data::{query::run_for, transform},
    error::Error,
    frame::{Frame, Values},
    scopes,
    session::Session,
    ui::{
        Base, Shell,
        dashboards::{borrowed, default_source, queries, store_panels, when, zone},
        open, page, panel_range, panels, problem, variables,
    },
};

const MAX_ROWS: usize = 1000;
/// Names under which a query or an address may carry a credential.
const SECRET: [&str; 10] = [
    "password",
    "passwd",
    "token",
    "secret",
    "apikey",
    "api_key",
    "authorization",
    "cookie",
    "credential",
    "signature",
];

pub(super) fn address(base: &Base, asked: &Asked, at: usize, ran: bool) -> Option<String> {
    let path = asked.path();
    let query = path.strip_prefix("/explore?")?;
    ran.then(|| base.url(&format!("/explore/inspect?pane={at}&{query}")))
}

/// Blanks the credentials inside one text: the query of an address and the name before its host.
fn scrub_text(text: &str) -> String {
    let words: Vec<String> = text
        .split(' ')
        .map(|word| {
            let Some(at) = word.find("://") else {
                return word.to_owned();
            };
            let (scheme, rest) = word.split_at(at + 3);
            let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
            let host = rest.split('/').next().unwrap_or_default();
            let rest = match host.rsplit_once('@') {
                Some((name, _)) => format!("[removed]@{}", &rest[name.len() + 1..]),
                None => rest.to_owned(),
            };
            // No value of the query is shown, any of them may be a key.
            let query = query.map_or_else(String::new, |query| {
                let names: Vec<String> = query
                    .split('&')
                    .map(|pair| format!("{}=[removed]", pair.split('=').next().unwrap_or_default()))
                    .collect();
                format!("?{}", names.join("&"))
            });
            format!("{scheme}{rest}{query}")
        })
        .collect();
    words.join(" ")
}

/// Blanks credentials at any depth: values under secret-sounding names, every header value and
/// the secrets inside addresses.
fn scrub(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                let key = key.to_ascii_lowercase();
                if SECRET.iter().any(|word| key.contains(word)) {
                    *value = json!("[removed]");
                } else if key.contains("header") || key.contains("body") || key == "params" {
                    hide(value);
                } else {
                    scrub(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::String(text) if text.contains("://") => *text = scrub_text(text),
        _ => {}
    }
}

/// Keeps the names of headers and parameters, never their values.
fn hide(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                match item {
                    // `[name, value]`, or `{ key, value }`.
                    Value::Array(pair) => pair.iter_mut().skip(1).for_each(|v| *v = json!("[removed]")),
                    Value::Object(map) => map
                        .iter_mut()
                        .filter(|(k, _)| !matches!(k.as_str(), "key" | "name"))
                        .for_each(|(_, v)| *v = json!("[removed]")),
                    other => *other = json!("[removed]"),
                }
            }
        }
        Value::Object(map) => map.values_mut().for_each(|v| *v = json!("[removed]")),
        Value::Null => {}
        other => *other = json!("[removed]"),
    }
}

/// One value of a column, for people or as stored.
fn shown(values: &Values, i: usize, formatted: bool, zone: chrono_tz::Tz) -> String {
    match values {
        Values::Time(v) => match v.get(i).copied().flatten() {
            Some(ms) if formatted => chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.with_timezone(&zone).format("%Y-%m-%d %H:%M:%S%.3f").to_string())
                .unwrap_or_default(),
            Some(ms) => ms.to_string(),
            None => String::new(),
        },
        Values::Number(v) => match v.get(i).copied().flatten() {
            Some(n) if formatted => crate::ui::chart::number(n),
            Some(n) => n.to_string(),
            None => String::new(),
        },
        Values::Text(v) => v.get(i).cloned().flatten().unwrap_or_default(),
        Values::Bool(v) => v.get(i).copied().flatten().map_or_else(String::new, |b| b.to_string()),
        Values::Json(v) | Values::Nested(v) => v.get(i).map_or_else(String::new, Value::to_string),
    }
}

struct Sheet {
    name: String,
    heads: Vec<String>,
    rows: Vec<Vec<String>>,
    /// Whether the column holds text, which a spreadsheet must not run.
    words: Vec<bool>,
}

fn head(frame: &Frame, field: &crate::frame::Field) -> String {
    if field.labels.is_empty() {
        return match frame.name.is_empty() || field.name != "Value" {
            true => field.name.clone(),
            false => frame.name.clone(),
        };
    }
    let labels: Vec<String> = field.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{} {{{}}}", field.name, labels.join(", "))
}

fn sheet(ref_id: &str, frame: &Frame, formatted: bool, zone: chrono_tz::Tz) -> Sheet {
    let count = frame.fields.iter().map(|f| f.values.len()).max().unwrap_or(0);
    Sheet {
        name: format!("{ref_id} {}", frame.name).trim().to_owned(),
        heads: frame.fields.iter().map(|f| head(frame, f)).collect(),
        rows: (0..count)
            .map(|i| {
                frame
                    .fields
                    .iter()
                    .map(|f| shown(&f.values, i, formatted, zone))
                    .collect()
            })
            .collect(),
        words: frame
            .fields
            .iter()
            .map(|f| matches!(f.values, Values::Text(_)))
            .collect(),
    }
}

/// Every series with a time column side by side, one row for each moment any of them has.
fn joined(frames: &[(String, Frame)], formatted: bool, zone: chrono_tz::Tz) -> Option<Sheet> {
    let mut heads = vec!["Time".to_owned()];
    let mut words = vec![false];
    let mut columns = Vec::new();
    for (ref_id, frame) in frames {
        let time = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(v) => Some(v),
            _ => None,
        });
        let Some(time) = time else { continue };
        for field in frame.fields.iter().filter(|f| !matches!(f.values, Values::Time(_))) {
            heads.push(format!("{ref_id} {}", head(frame, field)));
            words.push(matches!(field.values, Values::Text(_)));
            columns.push((time, &field.values));
        }
    }
    let mut rows: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for (at, (time, values)) in columns.iter().enumerate() {
        for (i, moment) in time.iter().enumerate() {
            let Some(moment) = moment else { continue };
            let row = rows
                .entry(*moment)
                .or_insert_with(|| vec![String::new(); columns.len()]);
            row[at] = shown(values, i, formatted, zone);
        }
    }
    let times = Values::Time(rows.keys().copied().map(Some).collect());
    let rows = rows
        .into_values()
        .enumerate()
        .map(|(i, mut row)| {
            row.insert(0, shown(&times, i, formatted, zone));
            row
        })
        .collect();
    (!columns.is_empty()).then(|| Sheet {
        name: "Joined by time".to_owned(),
        heads,
        rows,
        words,
    })
}

/// `excel` puts the mark in front that makes Excel read the file as UTF-8.
fn csv_of(sheet: &Sheet, excel: bool) -> Option<Vec<u8>> {
    let start = if excel {
        "\u{feff}".as_bytes().to_vec()
    } else {
        Vec::new()
    };
    let mut out = csv::Writer::from_writer(start);
    out.write_record(sheet.heads.iter().map(|h| cell(h))).ok()?;
    for row in &sheet.rows {
        let row = row.iter().zip(&sheet.words);
        out.write_record(row.map(|(text, words)| if *words { cell(text) } else { text.clone() }))
            .ok()?;
    }
    out.into_inner().ok()
}

struct SpanRow {
    trace: String,
    id: String,
    parent: String,
    name: String,
    service: String,
    start: f64,
    duration: f64,
    resource: Vec<Value>,
    tags: Vec<Value>,
    logs: Vec<Value>,
}

fn spans(frames: &[(String, Frame)]) -> Vec<SpanRow> {
    let mut out = Vec::new();
    for (_, frame) in frames {
        if !frame.fields.iter().any(|f| f.name == "spanID") {
            continue;
        }
        let count = frame.fields.first().map_or(0, |f| f.values.len());
        for i in 0..count {
            let text = |name: &str| panels::cell_text(frame, name, i);
            let number = |name: &str| panels::cell_number(frame, name, i).unwrap_or(0.0);
            let list = |name: &str| serde_json::from_str::<Vec<Value>>(&text(name)).unwrap_or_default();
            out.push(SpanRow {
                trace: text("traceID"),
                id: text("spanID"),
                parent: text("parentSpanID"),
                name: text("operationName"),
                service: text("serviceName"),
                start: number("startTime"),
                duration: number("duration"),
                resource: list("serviceTags"),
                tags: list("tags"),
                logs: list("logs"),
            });
        }
    }
    out
}

fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

fn micros(ms: f64) -> i64 {
    (ms * 1000.0).round() as i64
}

fn jaeger(spans: &[SpanRow]) -> Value {
    let mut services: Vec<&str> = Vec::new();
    let mut processes = serde_json::Map::new();
    let written: Vec<Value> = spans
        .iter()
        .map(|s| {
            let at = services.iter().position(|one| *one == s.service).unwrap_or_else(|| {
                services.push(&s.service);
                let process = json!({ "serviceName": s.service, "tags": s.resource });
                processes.insert(format!("p{}", services.len()), process);
                services.len() - 1
            });
            let references = match s.parent.is_empty() {
                true => json!([]),
                false => json!([{ "refType": "CHILD_OF", "traceID": s.trace, "spanID": s.parent }]),
            };
            let logs: Vec<Value> = s
                .logs
                .iter()
                .map(|l| json!({ "timestamp": micros(l["timestamp"].as_f64().unwrap_or(0.0)), "fields": l["fields"] }))
                .collect();
            json!({
                "traceID": s.trace, "spanID": s.id, "operationName": s.name, "references": references,
                "startTime": micros(s.start), "duration": micros(s.duration), "tags": s.tags,
                "logs": logs, "processID": format!("p{}", at + 1),
            })
        })
        .collect();
    let trace = spans.first().map_or("", |s| s.trace.as_str());
    json!({ "data": [{ "traceID": trace, "spans": written, "processes": processes }] })
}

fn zipkin(spans: &[SpanRow]) -> Value {
    let written = spans.iter().map(|s| {
        let tags: serde_json::Map<String, Value> = s
            .tags
            .iter()
            .map(|t| (plain(&t["key"]), json!(plain(&t["value"]))))
            .collect();
        let notes: Vec<Value> = s
            .logs
            .iter()
            .map(|l| {
                let fields = l["fields"].as_array().into_iter().flatten();
                let text: Vec<String> = fields
                    .map(|f| format!("{}={}", plain(&f["key"]), plain(&f["value"])))
                    .collect();
                json!({ "timestamp": micros(l["timestamp"].as_f64().unwrap_or(0.0)), "value": text.join(", ") })
            })
            .collect();
        let mut span = json!({
            "traceId": s.trace, "id": s.id, "name": s.name, "timestamp": micros(s.start),
            "duration": micros(s.duration), "localEndpoint": { "serviceName": s.service },
            "tags": tags, "annotations": notes,
        });
        if !s.parent.is_empty() {
            span["parentId"] = json!(s.parent);
        }
        span
    });
    Value::Array(written.collect())
}

fn attributes(list: &[Value]) -> Vec<Value> {
    list.iter()
        .map(|t| {
            let value = match &t["value"] {
                Value::Bool(v) => json!({ "boolValue": v }),
                Value::Number(v) if v.is_i64() => json!({ "intValue": v.to_string() }),
                Value::Number(v) => json!({ "doubleValue": v }),
                other => json!({ "stringValue": plain(other) }),
            };
            json!({ "key": plain(&t["key"]), "value": value })
        })
        .collect()
}

fn otlp(spans: &[SpanRow]) -> Value {
    let nanos = |ms: f64| (micros(ms) * 1000).to_string();
    let mut services: BTreeMap<&str, (Vec<Value>, Vec<Value>)> = BTreeMap::new();
    for s in spans {
        let events: Vec<Value> = s
            .logs
            .iter()
            .map(|l| {
                let fields = l["fields"].as_array().map(Vec::as_slice).unwrap_or_default();
                let name = fields.iter().find(|f| f["key"] == "event");
                json!({
                    "timeUnixNano": nanos(l["timestamp"].as_f64().unwrap_or(0.0)),
                    "name": name.map(|f| plain(&f["value"])).unwrap_or_default(),
                    "attributes": attributes(fields),
                })
            })
            .collect();
        let found = services.entry(&s.service).or_default();
        if found.0.is_empty() {
            let named = [json!({ "key": "service.name", "value": s.service })];
            let others = s.resource.iter().filter(|t| t["key"] != "service.name");
            found.0 = attributes(&named.into_iter().chain(others.cloned()).collect::<Vec<_>>());
        }
        found.1.push(json!({
            "traceId": s.trace, "spanId": s.id, "parentSpanId": s.parent, "name": s.name,
            "startTimeUnixNano": nanos(s.start), "endTimeUnixNano": nanos(s.start + s.duration),
            "attributes": attributes(&s.tags), "events": events,
        }));
    }
    let resources: Vec<Value> = services
        .into_values()
        .map(|(resource, spans)| json!({ "resource": { "attributes": resource }, "scopeSpans": [{ "spans": spans }] }))
        .collect();
    json!({ "resourceSpans": resources })
}

struct Ran {
    frames: Vec<(String, Frame)>,
    errors: Vec<(String, String)>,
    /// The request as sent, without credentials.
    request: Value,
    took: u128,
    zone: chrono_tz::Tz,
    /// Each query with the time it took, where they can run apart.
    times: Vec<(String, u128)>,
    notes: Vec<String>,
}

async fn run(pool: &PgPool, me: &Session, asked: &Asked) -> Result<Ran, Error> {
    let all = sources(me, pool).await?;
    let source = asked.lead(&all).ok_or(Error::new(StatusCode::NOT_FOUND, "Not found"))?;
    let (time, zone) = timed(pool, me, asked).await?;
    let scopes = scopes::list(pool, me.org_id).await?;
    let (queries, hidden) = queries(&narrowed(asked, &source, &scopes), None, time.range);
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
    let mut request = json!({ "from": time.range.from, "to": time.range.to, "queries": queries });
    scrub(&mut request);
    let started = Instant::now();
    // The same runner as the panel, so team label rules hold here too.
    let outcomes = run_for(pool, me, queries, time.range).await?;
    let took = started.elapsed().as_millis();
    let (mut frames, mut errors) = (Vec::new(), Vec::new());
    for (ref_id, outcome) in outcomes {
        if hidden.contains(&ref_id) {
            continue;
        }
        match outcome {
            Ok(found) => frames.extend(found.into_iter().map(|frame| (ref_id.clone(), frame))),
            Err(error) => errors.push((ref_id, scrub_text(&error))),
        }
    }
    let zone = zone.and_then(|z| z.parse().ok()).unwrap_or(chrono_tz::UTC);
    Ok(Ran {
        frames,
        errors,
        request,
        took,
        zone,
        times: Vec::new(),
        notes: Vec::new(),
    })
}

/// The queries of a saved panel as the dashboard sends them, then its first `through` steps.
async fn run_panel(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    id: u64,
    pairs: &[(String, String)],
    through: usize,
) -> Result<(Ran, usize), Error> {
    let missing = || Error::new(StatusCode::NOT_FOUND, "Not found");
    let axum::Json(mut found) = store::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let mut board = found["dashboard"].take();
    library::expand(pool, me, &mut board).await?;
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    let zone = zone(pool, me, &board).await?;
    let now = chrono::Utc::now().timestamp_millis();
    let range = when(&params, &board, now, zone).range;
    let vars = variables::resolve(pool, me, &board, pairs, range).await?;
    let stored = store_panels(&board).into_iter().find(|p| p["id"].as_u64() == Some(id));
    let panel = vars.apply(&borrowed(&board, stored.ok_or_else(missing)?));
    let (range, _) = panel_range(&panel, range, now);
    let default = default_source(pool, me.org_id).await?;
    let (queries, notes) = queries(&panel, default.as_deref(), range);
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
    let mut request = json!({ "from": range.from, "to": range.to, "queries": queries });
    scrub(&mut request);
    // An expression reads other queries, so then they go together.
    let together = queries.iter().any(|q| q["datasource"]["type"] == "__expr__");
    let batches: Vec<Vec<Value>> = match together {
        true => vec![queries],
        false => queries.into_iter().map(|q| vec![q]).collect(),
    };
    let started = Instant::now();
    let (mut frames, mut errors, mut times) = (Vec::new(), Vec::new(), Vec::new());
    for batch in batches {
        let one = Instant::now();
        for (ref_id, outcome) in run_for(pool, me, batch, range).await? {
            if !together {
                times.push((ref_id.clone(), one.elapsed().as_millis()));
            }
            match outcome {
                Ok(found) => frames.extend(found.into_iter().map(|mut frame| {
                    frame.ref_id.clone_from(&ref_id);
                    (ref_id.clone(), frame)
                })),
                Err(error) => errors.push((ref_id, scrub_text(&error))),
            }
        }
    }
    let steps = panel["transformations"].as_array().cloned().unwrap_or_default();
    let through = through.min(steps.len());
    if through > 0 {
        let taken: Vec<Frame> = frames.into_iter().map(|(_, frame)| frame).collect();
        frames = match transform::apply_with(taken, &steps[..through], &mut Vec::new()) {
            Ok(done) => done.into_iter().map(|f| (f.ref_id.clone(), f)).collect(),
            Err(error) => {
                errors.push((format!("{through}"), error));
                Vec::new()
            }
        };
    }
    let ran = Ran {
        frames,
        errors,
        request,
        took: started.elapsed().as_millis(),
        zone: zone.unwrap_or(chrono_tz::UTC),
        times,
        notes,
    };
    Ok((ran, steps.len()))
}

fn answer(frames: &[(String, Frame)]) -> Value {
    let list = frames
        .iter()
        .map(|(ref_id, frame)| crate::data::query::wire_frame(frame, ref_id));
    Value::Array(list.collect())
}

/// The frames as a panel reads them: columns by name.
fn panel_data(frames: &[(String, Frame)]) -> Value {
    let zone = chrono_tz::UTC;
    let list = frames.iter().map(|(ref_id, frame)| {
        let fields: Vec<Value> = frame
            .fields
            .iter()
            .map(|f| {
                let values: Vec<String> = (0..f.values.len()).map(|i| shown(&f.values, i, false, zone)).collect();
                json!({ "name": f.name, "labels": f.labels, "values": values })
            })
            .collect();
        json!({ "refId": ref_id, "name": frame.name, "fields": fields })
    });
    Value::Array(list.collect())
}

fn file(kind: &str, name: &str, body: Vec<u8>) -> Response {
    let headers = [
        (header::CONTENT_TYPE, kind.to_owned()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
    ];
    (headers, body).into_response()
}

fn download(ran: &Ran, params: &HashMap<String, String>, formatted: bool) -> Option<Response> {
    let spans = || Some(spans(&ran.frames)).filter(|s| !s.is_empty());
    let pretty = |value: &Value| serde_json::to_vec_pretty(value).ok();
    let (name, value) = match params.get("file")?.as_str() {
        "csv" => {
            let sheet = match params.get("frame")?.as_str() {
                "joined" => joined(&ran.frames, formatted, ran.zone)?,
                at => {
                    let (ref_id, frame) = ran.frames.get(at.parse::<usize>().ok()?)?;
                    sheet(ref_id, frame, formatted, ran.zone)
                }
            };
            let excel = params.get("excel").is_some_and(|v| v == "1");
            return Some(file("text/csv; charset=utf-8", "data.csv", csv_of(&sheet, excel)?));
        }
        "data" => ("data.json", panel_data(&ran.frames)),
        "frames" => ("frames.json", answer(&ran.frames)),
        "jaeger" => ("trace-jaeger.json", jaeger(&spans()?)),
        "zipkin" => ("trace-zipkin.json", zipkin(&spans()?)),
        "otlp" => ("trace-otlp.json", otlp(&spans()?)),
        _ => return None,
    };
    Some(file("application/json", name, pretty(&value)?))
}

struct Table {
    sheet: Sheet,
    /// Addresses of its CSV file and of the one for Excel.
    csv: String,
    excel: String,
    cut: bool,
}

#[derive(Template)]
#[template(path = "explore_inspect.html")]
struct Inspector {
    shell: Shell,
    of_panel: bool,
    times: Vec<(String, u128)>,
    notes: Vec<String>,
    /// (name, address) of one frame alone.
    frame_links: Vec<(String, String)>,
    /// (step, address) of the data after that many transformations.
    steps: Vec<(usize, String)>,
    back: String,
    took: u128,
    queries: usize,
    frames: usize,
    rows: usize,
    fields: usize,
    /// (query, frames, rows)
    per_query: Vec<(String, usize, usize)>,
    errors: Vec<(String, String)>,
    request: String,
    answer: String,
    data: String,
    tables: Vec<Table>,
    /// (label, address) of the switches of the view.
    switches: Vec<(&'static str, String)>,
    /// (label, address) of the files.
    files: Vec<(&'static str, String)>,
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub(super) async fn handle(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let all = match sources(&me, &pool).await {
        Ok(all) => all,
        Err(error) => return problem(base, error.status()),
    };
    let asked = Asked::read(&params, &all);
    let ran = match run(&pool, &me, &asked).await {
        Ok(ran) => ran,
        Err(error) => return problem(base, error.status()),
    };
    let route = base.url("/explore/inspect");
    let pairs: Vec<(String, String)> = params.clone().into_iter().collect();
    let formatted = params.get("raw").is_none_or(|v| v != "1");
    if params.contains_key("file") {
        return download(&ran, &params, formatted).unwrap_or_else(|| problem(base, StatusCode::NOT_FOUND));
    }
    let mut view = shown_run(shell, &ran, &pairs, &route);
    view.back = asked.address(&base);
    if asked.view == "logs" && !super::hidden_downloads(&pool).await {
        let path = asked.path().replacen("/explore?", "/explore/download?format=txt&", 1);
        view.files.push(("Log lines as text", base.url(&path)));
    }
    page(StatusCode::OK, &view)
}

/// The inspector of one saved panel.
pub(super) async fn of_panel(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path((uid, panel)): Path<(String, u64)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    // Queries and their errors can name servers, so editors only.
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    let through = params.get("through").and_then(|v| v.parse().ok()).unwrap_or(0);
    let (ran, count) = match run_panel(&pool, &me, &uid, panel, &pairs, through).await {
        Ok(ran) => ran,
        Err(error) => return problem(base, error.status()),
    };
    let formatted = params.get("raw").is_none_or(|v| v != "1");
    if params.contains_key("file") {
        return download(&ran, &params, formatted).unwrap_or_else(|| problem(base, StatusCode::NOT_FOUND));
    }
    let route = base.url(&format!("/d/{}/panel/{panel}/inspect", encode(&uid)));
    let mut view = shown_run(shell, &ran, &pairs, &route);
    view.back = base.url(&format!("/d/{}", encode(&uid)));
    view.of_panel = true;
    let kept: String = pairs
        .iter()
        .filter(|(name, _)| !["file", "frame", "excel", "show", "through"].contains(&name.as_str()))
        .map(|(name, value)| format!("{}={}&", encode(name), encode(value)))
        .collect();
    view.steps = (0..=count)
        .filter(|_| count > 0)
        .map(|step| (step, format!("{route}?{kept}through={step}")))
        .collect();
    page(StatusCode::OK, &view)
}

/// What a run shows. `route` is the address of the page, `pairs` what it was asked with.
fn shown_run(shell: Shell, ran: &Ran, pairs: &[(String, String)], route: &str) -> Inspector {
    let given = |wanted: &str| pairs.iter().find(|(n, _)| n == wanted).map(|(_, v)| v.as_str());
    let formatted = given("raw") != Some("1");
    let by_time = given("join") == Some("1");
    let own = ["file", "frame", "excel", "raw", "join"];
    let kept: Vec<String> = pairs
        .iter()
        .filter(|(name, _)| !own.contains(&name.as_str()) && name != "show")
        .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
        .collect();
    let at = |extra: &str| format!("{route}?{}{extra}", kept.join("&"));
    let raw = if formatted { "" } else { "&raw=1" };
    let join = if by_time { "&join=1" } else { "" };
    let switches = vec![
        match formatted {
            true => ("Show values as stored", at(&format!("&raw=1{join}"))),
            false => ("Show formatted values", at(join)),
        },
        match by_time {
            true => ("Show each frame apart", at(raw)),
            false => ("Join series by time", at(&format!("&join=1{raw}"))),
        },
    ];
    let table = |sheet: Sheet, frame: &str| {
        let csv = at(&format!("&file=csv&frame={frame}{raw}"));
        let mut sheet = sheet;
        let cut = sheet.rows.len() > MAX_ROWS;
        sheet.rows.truncate(MAX_ROWS);
        Table {
            excel: format!("{csv}&excel=1"),
            csv,
            cut,
            sheet,
        }
    };
    let joined_sheet = joined(&ran.frames, formatted, ran.zone).filter(|_| by_time);
    let only: Option<usize> = given("show").and_then(|v| v.parse().ok());
    let tables = match joined_sheet {
        Some(sheet) => vec![table(sheet, "joined")],
        None => ran
            .frames
            .iter()
            .enumerate()
            .filter(|(i, _)| only.is_none_or(|one| one == *i))
            .map(|(i, (ref_id, frame))| table(sheet(ref_id, frame, formatted, ran.zone), &i.to_string()))
            .collect(),
    };
    let count = |frame: &Frame| frame.fields.iter().map(|f| f.values.len()).max().unwrap_or(0);
    let mut per_query: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (ref_id, frame) in &ran.frames {
        let found = per_query.entry(ref_id).or_default();
        found.0 += 1;
        found.1 += count(frame);
    }
    let mut files = vec![
        ("Panel data as JSON", at("&file=data")),
        ("Data frames as JSON", at("&file=frames")),
    ];
    if !spans(&ran.frames).is_empty() {
        files.extend([
            ("Trace as Jaeger", at("&file=jaeger")),
            ("Trace as Zipkin", at("&file=zipkin")),
            ("Trace as OTLP", at("&file=otlp")),
        ]);
    }
    let data = panel_data(&ran.frames);
    let answer = answer(&ran.frames);
    let frame_links = ran.frames.iter().enumerate().filter(|_| ran.frames.len() > 1);
    let frame_links = frame_links
        .map(|(i, (ref_id, frame))| {
            let name = format!("{ref_id} {}", frame.name).trim().to_owned();
            (name, at(&format!("&show={i}{raw}")))
        })
        .collect();
    Inspector {
        shell,
        back: String::new(),
        of_panel: false,
        times: ran.times.clone(),
        notes: ran.notes.clone(),
        frame_links,
        steps: Vec::new(),
        took: ran.took,
        queries: ran.request["queries"].as_array().map_or(0, Vec::len),
        frames: ran.frames.len(),
        rows: ran.frames.iter().map(|f| count(&f.1)).sum(),
        fields: ran.frames.iter().map(|f| f.1.fields.len()).sum(),
        per_query: per_query.into_iter().map(|(k, v)| (k.to_owned(), v.0, v.1)).collect(),
        errors: ran.errors.clone(),
        request: pretty(&ran.request),
        answer: pretty(&answer),
        data: pretty(&data),
        tables,
        switches,
        files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_request_never_holds_a_credential() {
        let mut request = json!({ "queries": [{
            "url": "https://user:pw@example.com/a?key=abc123&x=1",
            "url_options": { "headers": [{ "key": "X-Custom", "value": "s3cret" }], "params": [["k", "v4lue"]] },
            "apiKey": "zzz", "Authorization": "Bearer t0k",
        }] });
        scrub(&mut request);
        let text = request.to_string();
        for secret in ["pw@", "abc123", "s3cret", "v4lue", "zzz", "t0k"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("X-Custom") && text.contains("example.com/a?key=[removed]"));
    }
}
