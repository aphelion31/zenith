//! Tracing back ends: Tempo, Jaeger and Zipkin. A single trace becomes one row per span, a search
//! becomes a table of traces.

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use super::{
    DataSource, Secrets,
    http::{self, label_text},
    query::{Outcome, Range, duration},
};
use crate::frame::{Field, Frame, Labels, Values};

#[derive(Default)]
pub(super) struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub parent_id: String,
    pub name: String,
    pub service: String,
    pub start_ms: f64,
    pub duration_ms: f64,
    pub service_tags: Vec<Value>,
    pub tags: Vec<Value>,
    pub logs: Vec<Value>,
    /// Other spans this one points at, as `{traceID, spanID}`.
    pub references: Vec<Value>,
}

fn pair(key: &str, value: Value) -> Value {
    json!({ "key": key, "value": value })
}

/// Lists are sent as JSON text.
pub(super) fn trace_frame(spans: &[Span]) -> Frame {
    let text = |name: &str, get: fn(&Span) -> String| {
        Field::new(name, Values::Text(spans.iter().map(|s| Some(get(s))).collect()))
    };
    let list = |items: &Vec<Value>| Value::from(items.clone()).to_string();
    Frame::new(
        "Trace",
        vec![
            text("traceID", |s| s.trace_id.clone()),
            text("spanID", |s| s.span_id.clone()),
            text("parentSpanID", |s| s.parent_id.clone()),
            text("operationName", |s| s.name.clone()),
            text("serviceName", |s| s.service.clone()),
            Field::new(
                "serviceTags",
                Values::Text(spans.iter().map(|s| Some(list(&s.service_tags))).collect()),
            ),
            Field::new(
                "startTime",
                Values::Number(spans.iter().map(|s| Some(s.start_ms)).collect()),
            ),
            Field::new(
                "duration",
                Values::Number(spans.iter().map(|s| Some(s.duration_ms)).collect()),
            ),
            Field::new(
                "tags",
                Values::Text(spans.iter().map(|s| Some(list(&s.tags))).collect()),
            ),
            Field::new(
                "logs",
                Values::Text(spans.iter().map(|s| Some(list(&s.logs))).collect()),
            ),
            Field::new(
                "references",
                Values::Text(spans.iter().map(|s| Some(list(&s.references))).collect()),
            ),
        ],
    )
}

struct Summary {
    trace_id: String,
    name: String,
    start_ms: Option<i64>,
    duration_ms: f64,
}

fn search_frame(found: Vec<Summary>) -> Frame {
    Frame::new(
        "Traces",
        vec![
            Field::new(
                "traceID",
                Values::Text(found.iter().map(|t| Some(t.trace_id.clone())).collect()),
            ),
            Field::new(
                "traceName",
                Values::Text(found.iter().map(|t| Some(t.name.clone())).collect()),
            ),
            Field::new("startTime", Values::Time(found.iter().map(|t| t.start_ms).collect())),
            Field::new(
                "duration",
                Values::Number(found.iter().map(|t| Some(t.duration_ms)).collect()),
            ),
        ],
    )
}

/// Only hex digits, so an id cannot change the request path.
fn trace_id(text: &str) -> Result<&str, String> {
    let id = text.trim();
    if (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(format!("'{id}' is not a trace id"))
    }
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn string(value: &Value) -> String {
    value.as_str().map_or_else(
        || {
            if value.is_null() {
                String::new()
            } else {
                value.to_string()
            }
        },
        str::to_owned,
    )
}

async fn get(source: &DataSource, secrets: &Secrets, path: &str, params: &[(&str, String)]) -> Result<Value, String> {
    let (client, base) = http::client(source).await?;
    let request = client.get(format!("{base}{path}")).query(params);
    http::json(source, secrets, request).await
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let (client, base) = http::client(source).await?;
    let path = match source.kind.as_str() {
        // Tempo answers this one with plain text.
        "tempo" => "/api/echo",
        "jaeger" => "/api/services",
        _ => "/api/v2/services",
    };
    http::fetch(source, secrets, client.get(format!("{base}{path}")))
        .await
        .map(drop)
}

// Jaeger.

fn jaeger_spans(trace: &Value) -> Vec<Span> {
    items(&trace["spans"])
        .map(|span| {
            let process = &trace["processes"][span["processID"].as_str().unwrap_or_default()];
            let parent = items(&span["references"]).find(|r| r["refType"] == "CHILD_OF");
            Span {
                references: items(&span["references"])
                    .filter(|r| r["refType"] != "CHILD_OF")
                    .map(|r| json!({ "traceID": r["traceID"], "spanID": r["spanID"] }))
                    .collect(),
                trace_id: string(&trace["traceID"]),
                span_id: string(&span["spanID"]),
                parent_id: parent.map_or_else(String::new, |r| string(&r["spanID"])),
                name: string(&span["operationName"]),
                service: string(&process["serviceName"]),
                start_ms: span["startTime"].as_f64().unwrap_or(0.0) / 1000.0,
                duration_ms: span["duration"].as_f64().unwrap_or(0.0) / 1000.0,
                service_tags: items(&process["tags"])
                    .map(|t| pair(&string(&t["key"]), t["value"].clone()))
                    .collect(),
                tags: items(&span["tags"])
                    .map(|t| pair(&string(&t["key"]), t["value"].clone()))
                    .collect(),
                logs: items(&span["logs"])
                    .map(|log| json!({ "timestamp": log["timestamp"].as_f64().unwrap_or(0.0) / 1000.0, "fields": log["fields"] }))
                    .collect(),
            }
        })
        .collect()
}

/// `error=true http.method="GET"` as the JSON object Jaeger expects.
fn logfmt(text: &str) -> String {
    let mut tags = Map::new();
    let mut rest = text.trim_start();
    while let Some((key, after)) = rest.split_once('=') {
        let (value, tail) = match after.strip_prefix('"').and_then(|a| a.split_once('"')) {
            Some(quoted) => quoted,
            None => after.split_once(' ').unwrap_or((after, "")),
        };
        tags.insert(key.trim().to_owned(), json!(value));
        rest = tail.trim_start();
    }
    Value::Object(tags).to_string()
}

pub async fn jaeger(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let micros = |ms: i64| (ms * 1000).to_string();
    let text = |key: &str| query[key].as_str().filter(|v| !v.is_empty() && *v != "All");
    match query["queryType"].as_str() {
        Some("upload") => uploaded(query, |data| jaeger_spans(&data["data"][0])),
        Some("search") => {
            let mut params = vec![
                ("service", text("service").ok_or("Choose a service")?.to_owned()),
                ("start", micros(range.from)),
                ("end", micros(range.to)),
                ("limit", query["limit"].as_u64().unwrap_or(20).min(1500).to_string()),
            ];
            for key in ["operation", "minDuration", "maxDuration"] {
                if let Some(value) = text(key) {
                    params.push((key, value.to_owned()));
                }
            }
            if let Some(tags) = text("tags") {
                params.push(("tags", logfmt(tags)));
            }
            let data = get(source, secrets, "/api/traces", &params).await?;
            let found = items(&data["data"])
                .map(|trace| {
                    let spans = jaeger_spans(trace);
                    let root = spans.iter().min_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
                    Summary {
                        trace_id: string(&trace["traceID"]),
                        name: root.map_or_else(String::new, |s| format!("{}: {}", s.service, s.name)),
                        start_ms: root.map(|s| s.start_ms as i64),
                        duration_ms: root.map_or(0.0, |s| s.duration_ms),
                    }
                })
                .collect();
            Ok(vec![search_frame(found)])
        }
        Some("dependencyGraph") => {
            let params = [
                ("endTs", range.to.to_string()),
                ("lookback", (range.to - range.from).to_string()),
            ];
            let data = get(source, secrets, "/api/dependencies", &params).await?;
            let column = |key: &str| Values::Text(items(&data["data"]).map(|d| Some(string(&d[key]))).collect());
            let calls = items(&data["data"]).map(|d| d["callCount"].as_f64()).collect();
            Ok(vec![Frame::new(
                "Dependencies",
                vec![
                    Field::new("parent", column("parent")),
                    Field::new("child", column("child")),
                    Field::new("callCount", Values::Number(calls)),
                ],
            )])
        }
        _ => {
            let id = trace_id(query["query"].as_str().unwrap_or_default())?;
            // A store that is asked for a time does not have to look through all of it.
            let within = match source.json_data["traceIdTimeParams"]["enabled"] == true {
                true => vec![("start", micros(range.from)), ("end", micros(range.to))],
                false => Vec::new(),
            };
            let data = get(source, secrets, &format!("/api/traces/{id}"), &within).await?;
            Ok(vec![trace_frame(&jaeger_spans(&data["data"][0]))])
        }
    }
}

// Zipkin.

pub async fn zipkin(source: &DataSource, secrets: &Secrets, query: &Value) -> Outcome {
    if query["queryType"] == "upload" {
        return uploaded(query, zipkin_spans);
    }
    let id = trace_id(query["query"].as_str().unwrap_or_default())?;
    let data = get(source, secrets, &format!("/api/v2/trace/{id}"), &[]).await?;
    Ok(vec![trace_frame(&zipkin_spans(&data))])
}

fn zipkin_spans(data: &Value) -> Vec<Span> {
    items(data)
        .map(|span| {
            let endpoint = &span["localEndpoint"];
            let mut tags: Vec<Value> = span["tags"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| pair(k, v.clone()))
                .collect();
            if let Some(kind) = span["kind"].as_str() {
                tags.push(pair("kind", json!(kind)));
            }
            Span {
                trace_id: string(&span["traceId"]),
                span_id: string(&span["id"]),
                parent_id: string(&span["parentId"]),
                name: string(&span["name"]),
                service: string(&endpoint["serviceName"]),
                start_ms: span["timestamp"].as_f64().unwrap_or(0.0) / 1000.0,
                duration_ms: span["duration"].as_f64().unwrap_or(0.0) / 1000.0,
                service_tags: ["ipv4", "ipv6", "port"]
                    .iter()
                    .filter(|k| !endpoint[**k].is_null())
                    .map(|k| pair(k, endpoint[*k].clone()))
                    .collect(),
                tags,
                logs: items(&span["annotations"])
                    .map(|a| {
                        let at = a["timestamp"].as_f64().unwrap_or(0.0) / 1000.0;
                        json!({ "timestamp": at, "fields": [pair("annotation", a["value"].clone())] })
                    })
                    .collect(),
                references: Vec::new(),
            }
        })
        .collect()
}

/// The trace of a file the reader has: its text stands where the trace id would.
fn uploaded(query: &Value, spans: impl Fn(&Value) -> Vec<Span>) -> Outcome {
    let text = query["query"].as_str().unwrap_or_default();
    let data: Value = serde_json::from_str(text).map_err(|_| "The trace file is not valid JSON")?;
    let found = spans(&data);
    if found.is_empty() {
        return Err("The file holds no spans".into());
    }
    Ok(vec![trace_frame(&found)])
}

// Tempo.

/// OTLP attributes: `{ "key": .., "value": { "stringValue": .. } }`.
fn attributes(list: &Value) -> Vec<Value> {
    items(list)
        .map(|a| {
            let value = a["value"].as_object().and_then(|v| v.values().next());
            pair(&string(&a["key"]), value.cloned().unwrap_or_default())
        })
        .collect()
}

/// Ids are base64 in OTLP JSON, everything else spells them in hex.
fn hex_id(value: &Value) -> String {
    let text = string(value);
    let is_hex = matches!(text.len(), 16 | 32) && text.bytes().all(|b| b.is_ascii_hexdigit());
    match STANDARD.decode(&text) {
        Ok(bytes) if !is_hex => hex::encode(bytes),
        _ => text,
    }
}

fn nanos_ms(value: &Value) -> f64 {
    let nanos = value.as_f64().or_else(|| value.as_str()?.parse().ok());
    nanos.unwrap_or(0.0) / 1e6
}

fn otlp_spans(data: &Value) -> Vec<Span> {
    let trace = if data["trace"].is_object() {
        &data["trace"]
    } else {
        data
    };
    let batches = if trace["batches"].is_array() {
        &trace["batches"]
    } else {
        &trace["resourceSpans"]
    };
    let mut spans = Vec::new();
    for batch in items(batches) {
        let resource = attributes(&batch["resource"]["attributes"]);
        let service = resource
            .iter()
            .find(|a| a["key"] == "service.name")
            .map_or_else(String::new, |a| string(&a["value"]));
        for scope in items(&batch["scopeSpans"]) {
            for span in items(&scope["spans"]) {
                let start = nanos_ms(&span["startTimeUnixNano"]);
                spans.push(Span {
                    references: items(&span["links"])
                        .map(|l| json!({ "traceID": hex_id(&l["traceId"]), "spanID": hex_id(&l["spanId"]) }))
                        .collect(),
                    trace_id: hex_id(&span["traceId"]),
                    span_id: hex_id(&span["spanId"]),
                    parent_id: hex_id(&span["parentSpanId"]),
                    name: string(&span["name"]),
                    service: service.clone(),
                    start_ms: start,
                    duration_ms: nanos_ms(&span["endTimeUnixNano"]) - start,
                    service_tags: resource.clone(),
                    tags: attributes(&span["attributes"]),
                    logs: items(&span["events"])
                        .map(|e| {
                            let mut fields = attributes(&e["attributes"]);
                            fields.push(pair("event", e["name"].clone()));
                            json!({ "timestamp": nanos_ms(&e["timeUnixNano"]), "fields": fields })
                        })
                        .collect(),
                });
            }
        }
    }
    spans
}

/// The TraceQL behind the search form.
fn traceql(filters: &Value) -> Result<String, String> {
    let mut parts = Vec::new();
    // The form keeps conditions as written text, one a line.
    for line in filters.as_str().unwrap_or_default().lines().map(str::trim) {
        if !line.is_empty() {
            parts.push(line.to_owned());
        }
    }
    for filter in items(filters) {
        let Some(tag) = filter["tag"].as_str().filter(|t| !t.is_empty()) else {
            continue;
        };
        let values: Vec<String> = match &filter["value"] {
            Value::Array(all) => all.iter().map(string).collect(),
            Value::Null => continue,
            one => vec![string(one)],
        };
        if values.iter().all(String::is_empty) {
            continue;
        }
        let operator = filter["operator"].as_str().unwrap_or("=");
        if !["=", "!=", ">", "<", ">=", "<=", "=~", "!~"].contains(&operator) {
            return Err(format!("Unknown operator '{operator}'"));
        }
        let scope = filter["scope"].as_str().unwrap_or("unscoped");
        let name = match scope {
            "span" | "resource" => format!("{scope}.{tag}"),
            "intrinsic" => tag.to_owned(),
            _ if matches!(tag, "name" | "status" | "duration" | "kind") => tag.to_owned(),
            _ => format!(".{tag}"),
        };
        // Numbers, durations and the status and kind words are written bare.
        let bare = matches!(tag, "status" | "duration" | "kind")
            || matches!(
                filter["valueType"].as_str(),
                Some("int" | "float" | "bool" | "boolean" | "duration" | "keyword")
            );
        let written: Vec<String> = values
            .iter()
            .map(|v| {
                if bare && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
                    v.clone()
                } else {
                    Value::from(v.as_str()).to_string()
                }
            })
            .map(|v| format!("{name}{operator}{v}"))
            .collect();
        parts.push(match written.len() {
            1 => written[0].clone(),
            _ => format!("({})", written.join(" || ")),
        });
    }
    Ok(format!("{{{}}}", parts.join(" && ")))
}

/// Which services call which, read from the metrics Tempo writes to the linked Prometheus source.
pub(super) async fn service_map(prometheus: &DataSource, secrets: &Secrets, asked: &Value, range: Range) -> Outcome {
    // `{client="api"}`, or several of them, of which any may match.
    let written = match &asked["serviceMapQuery"] {
        Value::String(one) => vec![one.clone()],
        many => items(many).map(string).collect(),
    };
    let mut selectors: Vec<String> = written.into_iter().filter(|s| !s.trim().is_empty()).collect();
    if selectors.is_empty() {
        selectors.push(String::new());
    }
    let namespaces = asked["serviceMapIncludeNamespace"] == true;
    let by = match namespaces {
        true => "client, client_service_namespace, server, server_service_namespace",
        false => "client, server",
    };
    let native = asked["serviceMapUseNativeHistograms"] == true;
    let seconds = ((range.to - range.from) / 1000).max(1);
    let mut sums: [BTreeMap<(String, String), f64>; 3] = Default::default();
    let metrics = ["request_total", "request_failed_total", "request_server_seconds_sum"];
    for (metric, found) in metrics.into_iter().zip(&mut sums) {
        let each: Vec<String> = selectors
            .iter()
            .map(|selector| {
                let name = format!("traces_service_graph_{metric}");
                // A native histogram keeps its sum inside the one series.
                match name.strip_suffix("_seconds_sum").filter(|_| native) {
                    Some(histogram) => {
                        format!("histogram_sum(increase({histogram}_seconds{selector}[{seconds}s]))")
                    }
                    None => format!("increase({name}{selector}[{seconds}s])"),
                }
            })
            .collect();
        let expr = format!("sum by ({by}) ({})", each.join(" or "));
        let query = json!({ "expr": expr, "instant": true });
        for frame in http::prometheus(prometheus, secrets, &query, range).await? {
            let Some(field) = frame.fields.iter().find(|field| !field.labels.is_empty()) else {
                continue;
            };
            let Values::Number(values) = &field.values else {
                continue;
            };
            let end = |name: &str| {
                let service = field.labels.get(name).cloned().unwrap_or_default();
                match field.labels.get(&format!("{name}_service_namespace")) {
                    Some(space) if namespaces && !space.is_empty() => format!("{space}/{service}"),
                    _ => service,
                }
            };
            if let Some(Some(value)) = values.last() {
                found.insert((end("client"), end("server")), *value);
            }
        }
    }
    let [total, failed, spent] = sums;
    // Incoming requests, failures and time of each service.
    let mut services: BTreeMap<&str, [f64; 3]> = BTreeMap::new();
    let mut edges = Vec::new();
    for (pair, &requests) in total.iter().filter(|(_, requests)| **requests > 0.0) {
        let time = spent.get(pair).copied().unwrap_or_default();
        services.entry(&pair.0).or_default();
        let into = services.entry(&pair.1).or_default();
        into[0] += requests;
        into[1] += failed.get(pair).copied().unwrap_or_default();
        into[2] += time;
        edges.push((pair, time * 1000.0 / requests, requests / seconds as f64));
    }
    let text = |name: &str, values: Vec<String>| Field::new(name, Values::Text(values.into_iter().map(Some).collect()));
    let number =
        |name: &str, values: Vec<f64>| Field::new(name, Values::Number(values.into_iter().map(Some).collect()));
    let each = |of: fn(&[f64; 3]) -> f64| services.values().map(of).collect::<Vec<_>>();
    let names: Vec<String> = services.keys().map(|name| (*name).to_owned()).collect();
    let nodes = vec![
        text("id", names.clone()),
        text("title", names),
        number(
            "mainstat",
            each(|s| if s[0] > 0.0 { s[2] * 1000.0 / s[0] } else { 0.0 }),
        ),
        number(
            "secondarystat",
            services.values().map(|s| s[0] / seconds as f64).collect(),
        ),
        number("arc__failed", each(|s| if s[0] > 0.0 { s[1] / s[0] } else { 0.0 })),
        number("arc__ok", each(|s| if s[0] > 0.0 { 1.0 - s[1] / s[0] } else { 1.0 })),
    ];
    let edges = vec![
        text("id", edges.iter().map(|e| format!("{}_{}", e.0.0, e.0.1)).collect()),
        text("source", edges.iter().map(|e| e.0.0.clone()).collect()),
        text("target", edges.iter().map(|e| e.0.1.clone()).collect()),
        number("mainstat", edges.iter().map(|e| e.1).collect()),
        number("secondarystat", edges.iter().map(|e| e.2).collect()),
    ];
    Ok(vec![Frame::new("nodes", nodes), Frame::new("edges", edges)])
}

pub async fn tempo(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let kind = query["queryType"].as_str().unwrap_or("traceql");
    if kind == "upload" {
        return uploaded(query, otlp_spans);
    }
    let text = query["query"].as_str().unwrap_or_default().trim();
    let bounds = [
        ("start", (range.from / 1000).to_string()),
        ("end", (range.to / 1000).to_string()),
    ];
    // The search of old dashboards, without TraceQL.
    let plain = |key: &str| query[key].as_str().filter(|v| !v.is_empty());
    if kind == "nativeSearch" && query["filters"].is_null() {
        let mut tags: Vec<String> = Vec::new();
        for (key, tag) in [("serviceName", "service.name"), ("spanName", "name")] {
            tags.extend(plain(key).map(|v| format!("{tag}=\"{v}\"")));
        }
        tags.extend(plain("search").map(str::to_owned));
        let mut params = vec![
            ("tags", tags.join(" ")),
            ("limit", query["limit"].as_u64().unwrap_or(20).min(1000).to_string()),
        ];
        for key in ["minDuration", "maxDuration"] {
            params.extend(plain(key).map(|v| (key, v.to_owned())));
        }
        params.extend(bounds);
        let data = get(source, secrets, "/api/search", &params).await?;
        return Ok(vec![search_frame(summaries(&data))]);
    }
    let statement = match kind {
        "traceqlSearch" | "nativeSearch" => traceql(&query["filters"])?,
        "traceql" | "traceId" => text.to_owned(),
        other => return Err(format!("Tempo query type '{other}' is not supported yet")),
    };
    // A bare id in the query box opens that trace.
    if kind == "traceId" || (!statement.is_empty() && statement.bytes().all(|b| b.is_ascii_hexdigit())) {
        let id = trace_id(&statement)?;
        let set = &source.json_data["traceQuery"];
        // Either sign means the same here: further from the middle of the range.
        let shift = |key: &str| {
            let size = set[key].as_str().unwrap_or_default().trim().trim_start_matches('-');
            duration(size).map_or(1800, |d| d.as_secs() as i64)
        };
        let within = match set["timeShiftEnabled"] == true {
            true => vec![
                ("start", (range.from / 1000 - shift("spanStartTimeShift")).to_string()),
                ("end", (range.to / 1000 + shift("spanEndTimeShift")).to_string()),
            ],
            false => Vec::new(),
        };
        let data = get(source, secrets, &format!("/api/traces/{id}"), &within).await?;
        let mut spans = otlp_spans(&data);
        if let Some(most) = query["maxSpans"].as_u64().filter(|most| *most > 0) {
            spans.truncate(usize::try_from(most).unwrap_or(usize::MAX));
        }
        return Ok(vec![trace_frame(&spans)]);
    }
    let metrics = ["rate(", "_over_time("].iter().any(|f| statement.contains(f));
    if metrics {
        let step = duration(query["step"].as_str().unwrap_or_default())
            .map_or(http::step_secs(query, range), |d| d.as_secs() as i64);
        let mut params = vec![("q", statement), ("step", format!("{}s", step.max(1)))];
        params.extend(bounds);
        if let Some(most) = query["exemplars"].as_u64() {
            params.push(("exemplars", most.min(1000).to_string()));
        }
        // An instant query answers one value for each series over the whole range.
        let instant = query["metricsQueryType"] == "instant";
        let path = if instant {
            "/api/metrics/query"
        } else {
            "/api/metrics/query_range"
        };
        let data = get(source, secrets, path, &params).await?;
        return Ok(items(&data["series"])
            .map(|series| {
                let labels: Labels = attributes(&series["labels"])
                    .iter()
                    .map(|a| (string(&a["key"]), string(&a["value"])))
                    .collect();
                let single = json!([{ "timestampMs": range.to, "value": series["value"] }]);
                let samples = if instant { &single } else { &series["samples"] };
                let times = items(samples)
                    .map(|s| {
                        s["timestampMs"]
                            .as_i64()
                            .or_else(|| s["timestampMs"].as_str()?.parse().ok())
                    })
                    .collect();
                // A zero value is left out of the JSON.
                let values = items(samples)
                    .map(|s| Some(s["value"].as_f64().unwrap_or(0.0)))
                    .collect();
                let name = label_text(&labels);
                let mut value = Field::new("Value", Values::Number(values));
                value.labels = labels;
                Frame::new(name, vec![Field::new("Time", Values::Time(times)), value])
            })
            .collect());
    }
    let mut params = vec![
        ("q", if statement.is_empty() { "{}".into() } else { statement }),
        ("limit", query["limit"].as_u64().unwrap_or(20).min(1000).to_string()),
        ("spss", query["spss"].as_u64().unwrap_or(3).min(100).to_string()),
    ];
    params.extend(bounds);
    let groups: Vec<String> = match &query["groupBy"] {
        Value::Array(all) => all
            .iter()
            .filter_map(|g| {
                let tag = g.as_str().or_else(|| g["tag"].as_str()).filter(|t| !t.is_empty())?;
                Some(match g["scope"].as_str() {
                    Some(scope @ ("span" | "resource")) => format!("{scope}.{tag}"),
                    _ => tag.to_owned(),
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    // Grouped searches are counted by Tempo instead of listed.
    if kind == "traceqlSearch" && !groups.is_empty() {
        params.push(("groupBy", groups.join(",")));
        let data = get(source, secrets, "/api/metrics/summary", &params).await?;
        return Ok(vec![summary_frame(&data, &groups)]);
    }
    let data = get(source, secrets, "/api/search", &params).await?;
    if query["tableType"] == "spans" {
        return Ok(vec![span_rows(&data)]);
    }
    Ok(vec![search_frame(summaries(&data))])
}

fn summaries(data: &Value) -> Vec<Summary> {
    items(&data["traces"])
        .map(|t| Summary {
            trace_id: string(&t["traceID"]),
            name: format!("{}: {}", string(&t["rootServiceName"]), string(&t["rootTraceName"])),
            start_ms: Some(nanos_ms(&t["startTimeUnixNano"]) as i64),
            duration_ms: t["durationMs"].as_f64().unwrap_or(0.0),
        })
        .collect()
}

/// One row for each span the search matched.
fn span_rows(data: &Value) -> Frame {
    let (mut traces, mut spans, mut names, mut times, mut lengths) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for trace in items(&data["traces"]) {
        let sets = items(&trace["spanSets"]).chain(trace.get("spanSet"));
        for span in sets.flat_map(|set| items(&set["spans"])) {
            traces.push(Some(string(&trace["traceID"])));
            spans.push(Some(string(&span["spanID"])));
            names.push(Some(string(&span["name"])));
            times.push(Some(nanos_ms(&span["startTimeUnixNano"]) as i64));
            lengths.push(Some(nanos_ms(&span["durationNanos"])));
        }
    }
    Frame::new(
        "Spans",
        vec![
            Field::new("traceID", Values::Text(traces)),
            Field::new("spanID", Values::Text(spans)),
            Field::new("name", Values::Text(names)),
            Field::new("startTime", Values::Time(times)),
            Field::new("duration", Values::Number(lengths)),
        ],
    )
}

/// What `/api/metrics/summary` counted for each group.
fn summary_frame(data: &Value, groups: &[String]) -> Frame {
    let rows: Vec<&Value> = items(&data["summaries"]).collect();
    let mut fields: Vec<Field> = groups
        .iter()
        .enumerate()
        .map(|(at, group)| {
            let cells = rows.iter().map(|row| {
                let value = &row["series"][at]["value"];
                value["value"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| Some(string(value)))
            });
            Field::new(group, Values::Text(cells.collect()))
        })
        .collect();
    for key in ["spanCount", "errorSpanCount", "p50", "p90", "p95", "p99"] {
        let cells = rows.iter().map(|row| {
            let cell = &row[key];
            cell.as_f64().or_else(|| cell.as_str()?.parse().ok())
        });
        fields.push(Field::new(key, Values::Number(cells.collect())));
    }
    Frame::new("Summary", fields)
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    #[test]
    fn trace_files_of_three_kinds_are_read() {
        let of = |text: Value| json!({ "query": text.to_string() });
        let jaeger_file = json!({ "data": [{ "traceID": "a", "processes": {}, "spans": [{ "spanID": "b" }] }] });
        assert!(uploaded(&of(jaeger_file), |d| jaeger_spans(&d["data"][0])).is_ok());
        let zipkin_file = json!([{ "traceId": "a", "id": "b" }]);
        assert!(uploaded(&of(zipkin_file), zipkin_spans).is_ok());
        let otlp = json!({ "batches": [{ "scopeSpans": [{ "spans": [{ "spanId": "b" }] }] }] });
        assert!(uploaded(&of(otlp), otlp_spans).is_ok());
        assert!(uploaded(&of(json!({})), otlp_spans).is_err());
        assert!(uploaded(&json!({ "query": "{" }), otlp_spans).is_err());
    }
}
