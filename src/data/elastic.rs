//! Elasticsearch and OpenSearch: the Lucene query editor model, turned into a `_search` request.

use std::collections::{BTreeMap, BTreeSet};

use chrono::DateTime;
use serde_json::{Map, Value, json};

use super::{
    DataSource, Secrets, cloud,
    http::{self, label_text},
    query::{Outcome, Range},
};
use crate::frame::{Field, Frame, Labels, Values};

const DOCUMENTS: [&str; 3] = ["logs", "raw_data", "raw_document"];
const PIPELINES: [&str; 6] = [
    "moving_avg",
    "moving_fn",
    "derivative",
    "cumulative_sum",
    "serial_diff",
    "bucket_script",
];
/// Pipelines that answer one value beside the innermost buckets instead of one in each.
const SIBLINGS: [&str; 4] = ["avg_bucket", "sum_bucket", "max_bucket", "min_bucket"];
const MAX_ROWS: usize = 10_000;

fn time_field(source: &DataSource) -> &str {
    let configured = source.json_data["timeField"].as_str().filter(|v| !v.is_empty());
    configured.unwrap_or("@timestamp")
}

/// `[logs-]YYYY.MM.DD` names one index per day, all of them are searched as `logs-*`.
fn index(source: &DataSource) -> String {
    let configured = source.json_data["index"].as_str().filter(|v| !v.is_empty());
    let configured = configured.unwrap_or(&source.db_name);
    let mut index = match configured.split_once('[').and_then(|(_, rest)| rest.split_once(']')) {
        Some((prefix, _)) => format!("{prefix}*"),
        None => configured.to_owned(),
    };
    index.retain(|c| !matches!(c, '/' | '?' | '#' | '%'));
    if index.is_empty() || index == "." || index == ".." {
        "*".into()
    } else {
        index
    }
}

async fn search(source: &DataSource, secrets: &Secrets, body: &Value) -> Result<Value, String> {
    let (client, base) = http::client(source).await?;
    let url = format!("{base}/{}/_search", index(source));
    let mut request = client.post(url).query(&[("ignore_unavailable", "true")]).json(body);
    let shards = &source.json_data["maxConcurrentShardRequests"];
    let shards = shards.as_u64().or_else(|| shards.as_str()?.trim().parse().ok());
    if let Some(shards) = shards.filter(|n| *n > 0) {
        request = request.query(&[("max_concurrent_shard_requests", shards)]);
    }
    if let Some(key) = secrets.get("apiKey") {
        request = request.header("authorization", format!("ApiKey {key}"));
    }
    http::json(source, secrets, request).await
}

/// An ES|QL query: the text goes to `_query`, the answer is a table. `$__index` is the index of
/// the data source.
async fn esql(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let text = query["query"].as_str().filter(|v| !v.trim().is_empty());
    let text = text
        .ok_or("Query has no query text")?
        .replace("$__index", &index(source));
    let time = time_field(source);
    let body = json!({
        "query": text,
        "filter": { "range": { time: { "gte": range.from, "lte": range.to, "format": "epoch_millis" } } },
    });
    let (client, base) = http::client(source).await?;
    let mut request = client.post(format!("{base}/_query")).json(&body);
    if let Some(key) = secrets.get("apiKey") {
        request = request.header("authorization", format!("ApiKey {key}"));
    }
    let data = http::json(source, secrets, request).await?;
    let columns: Vec<(String, &str)> = data["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|column| {
            let kind = match column["type"].as_str() {
                Some("date" | "date_nanos") => "time",
                Some(
                    "long" | "integer" | "short" | "byte" | "double" | "float" | "half_float" | "scaled_float"
                    | "unsigned_long" | "counter_long" | "counter_integer" | "counter_double",
                ) => "number",
                _ => "text",
            };
            (column["name"].as_str().unwrap_or_default().to_owned(), kind)
        })
        .collect();
    let rows = data["values"].as_array().into_iter().flatten();
    let rows = rows.map(|row| row.as_array().into_iter().flatten().collect());
    Ok(vec![cloud::table(&columns, rows)])
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    search(source, secrets, &json!({ "size": 0 })).await.map(drop)
}

/// Settings arrive from form fields, so numbers are often text.
fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn settings(node: &Value) -> Map<String, Value> {
    let mut settings = node["settings"].as_object().cloned().unwrap_or_default();
    settings.retain(|_, v| !v.is_null() && v != "");
    for value in settings.values_mut() {
        if let Some(parsed) = value.as_str().and_then(|s| s.parse::<i64>().ok()) {
            *value = json!(parsed);
        }
    }
    settings
}

fn kind(node: &Value) -> &str {
    node["type"].as_str().unwrap_or_default()
}

fn id(node: &Value) -> &str {
    node["id"].as_str().unwrap_or_default()
}

fn metric_aggregation(metric: &Value, metrics: &[Value]) -> Option<Value> {
    let mut body = settings(metric);
    let kind = kind(metric);
    if kind == "count" {
        return None;
    }
    if kind == "top_metrics" {
        let fields = body
            .get("metrics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let fields: Vec<Value> = fields.iter().map(|field| json!({ "field": field })).collect();
        let by = body.get("orderBy").and_then(Value::as_str).unwrap_or("@timestamp");
        let order = body.get("order").cloned().unwrap_or(json!("desc"));
        return Some(json!({ kind: { "size": 1, "metrics": fields, "sort": [{ by: order }] } }));
    }
    // A pipeline aggregation reads another metric by its id, a count by the bucket count.
    let path = |of: &str| match metrics.iter().find(|m| id(m) == of) {
        Some(m) if self::kind(m) == "count" => "_count".to_owned(),
        _ => of.to_owned(),
    };
    if kind == "bucket_script" {
        // A list in dashboard JSON, `name=id` pairs from the form.
        let listed = metric["pipelineVariables"].as_array().into_iter().flatten();
        let listed = listed.filter_map(|v| Some((v["name"].as_str()?, v["pipelineAgg"].as_str()?)));
        let typed = metric["pipelineVariables"].as_object().into_iter().flatten();
        let typed = typed.filter_map(|(name, of)| Some((name.as_str(), of.as_str()?)));
        let paths: Map<String, Value> = listed
            .chain(typed)
            .map(|(name, of)| (name.to_owned(), json!(path(of))))
            .collect();
        body.insert("buckets_path".into(), Value::Object(paths));
    } else if PIPELINES.contains(&kind) || SIBLINGS.contains(&kind) {
        let of = metric["field"].as_str().or(metric["pipelineAgg"].as_str());
        body.insert("buckets_path".into(), json!(path(of.unwrap_or_default())));
    } else if let Some(field) = metric["field"].as_str() {
        body.insert("field".into(), json!(field));
    }
    if kind == "percentiles"
        && let Some(percents) = body.get_mut("percents")
        && let Some(list) = percents.as_array()
    {
        *percents = list
            .iter()
            .filter_map(|p| p.as_f64().or_else(|| p.as_str()?.parse().ok()))
            .collect();
    }
    if kind == "moving_fn" {
        body.entry("window").or_insert(json!(5));
    }
    Some(json!({ kind: body }))
}

/// Weeks and longer have no fixed length, Elasticsearch takes them only as one calendar unit.
/// Several weeks are still a fixed number of days.
fn interval_setting(interval: &str) -> (&'static str, String) {
    let unit = interval.trim_start_matches(|c: char| c.is_ascii_digit());
    let count = &interval[..interval.len() - unit.len()];
    match unit {
        "w" if count != "1" => match count.parse::<u32>() {
            Ok(weeks) => ("fixed_interval", format!("{}d", u64::from(weeks) * 7)),
            Err(_) => ("calendar_interval", interval.to_owned()),
        },
        "w" | "M" | "q" | "y" => ("calendar_interval", interval.to_owned()),
        _ => ("fixed_interval", interval.to_owned()),
    }
}

fn bucket_aggregation(source: &DataSource, bucket: &Value, step: i64, range: Range) -> Result<Value, String> {
    let settings = settings(bucket);
    let get = |key: &str| settings.get(key).cloned();
    let field = bucket["field"].as_str().unwrap_or(time_field(source));
    let body = match kind(bucket) {
        "date_histogram" => {
            let interval = match get("interval").as_ref().and_then(Value::as_str) {
                Some(interval) if interval != "auto" => interval.to_owned(),
                _ => format!("{step}s"),
            };
            let mut body = json!({
                "field": field,
                "min_doc_count": get("min_doc_count").unwrap_or(json!(0)),
                "extended_bounds": { "min": range.from, "max": range.to },
                "format": "epoch_millis",
            });
            let (key, interval) = interval_setting(&interval);
            body[key] = json!(interval);
            for (from, to) in [("timeZone", "time_zone"), ("offset", "offset")] {
                if let Some(value) = get(from).filter(|v| v != "utc") {
                    body[to] = value;
                }
            }
            json!({ "date_histogram": body })
        }
        "histogram" => json!({ "histogram": {
            "field": field,
            "interval": get("interval").unwrap_or(json!(1000)),
            "min_doc_count": get("min_doc_count").unwrap_or(json!(0)),
        } }),
        "terms" => {
            let size = settings.get("size").and_then(number).filter(|s| *s > 0).unwrap_or(500);
            let mut body = json!({ "field": field, "size": size });
            let by = get("orderBy")
                .and_then(|v| v.as_str().map(str::to_owned))
                .or_else(|| get("orderBy").map(|v| v.to_string()));
            if let Some(by) = by {
                let by = if by == "_term" { "_key".to_owned() } else { by };
                body["order"] = json!({ by: get("order").unwrap_or(json!("desc")) });
            }
            for key in ["min_doc_count", "missing"] {
                if let Some(value) = get(key) {
                    body[key] = value;
                }
            }
            json!({ "terms": body })
        }
        "filters" => {
            let filters: Map<String, Value> = bucket["settings"]["filters"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    // A query alone, as the form lists them, is its own label.
                    let query = f["query"]
                        .as_str()
                        .or_else(|| f.as_str())
                        .filter(|q| !q.is_empty())
                        .unwrap_or("*");
                    let label = f["label"].as_str().filter(|l| !l.is_empty()).unwrap_or(query);
                    let query = json!({ "query_string": { "query": query, "analyze_wildcard": true } });
                    (label.to_owned(), query)
                })
                .collect();
            json!({ "filters": { "filters": filters } })
        }
        "geohash_grid" => json!({ "geohash_grid": {
            "field": field,
            "precision": get("precision").unwrap_or(json!(3)),
        } }),
        "nested" => json!({ "nested": { "path": field } }),
        other => return Err(format!("Unknown bucket aggregation '{other}'")),
    };
    Ok(body)
}

pub async fn query(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    if query["queryType"] == "esql" {
        return esql(source, secrets, query, range).await;
    }
    if query["editorType"] == "code" {
        return raw(source, secrets, query, range).await;
    }
    let metrics = query["metrics"].as_array().cloned().unwrap_or_default();
    let buckets = query["bucketAggs"].as_array().cloned().unwrap_or_default();
    let text = query["query"].as_str().filter(|q| !q.is_empty()).unwrap_or("*");
    let time = query["timeField"].as_str().filter(|v| !v.is_empty());
    let time = time.unwrap_or(time_field(source));
    let mut filters =
        vec![json!({ "range": { time: { "gte": range.from, "lte": range.to, "format": "epoch_millis" } } })];
    filters.push(json!({ "query_string": { "query": text, "analyze_wildcard": true } }));
    let mut body = json!({ "size": 0, "query": { "bool": { "filter": filters } } });

    if let Some(documents) = metrics.iter().find(|m| DOCUMENTS.contains(&kind(m))) {
        let size = ["limit", "size"]
            .iter()
            .find_map(|key| number(&documents["settings"][key]))
            .unwrap_or(500);
        body["size"] = json!(size.min(MAX_ROWS as u64));
        body["sort"] = json!([{ time: { "order": "desc", "unmapped_type": "boolean" } }]);
        let data = search(source, secrets, &body).await?;
        let mut found = hits(&data, time);
        if kind(documents) == "logs" {
            name_log_fields(source, &mut found);
        }
        return Ok(vec![found]);
    }

    let step = http::step_secs(query, range);
    let mut aggregations: Map<String, Value> = metrics
        .iter()
        .filter(|m| !SIBLINGS.contains(&kind(m)))
        .filter_map(|m| Some((id(m).to_owned(), metric_aggregation(m, &metrics)?)))
        .collect();
    for bucket in buckets.iter().rev() {
        let mut bucket = bucket.clone();
        if kind(&bucket) == "date_histogram" && bucket["field"].as_str().is_none_or(str::is_empty) {
            bucket["field"] = json!(time);
        }
        let mut node = bucket_aggregation(source, &bucket, step, range)?;
        if !aggregations.is_empty() {
            node["aggs"] = Value::Object(aggregations);
        }
        aggregations = Map::from_iter([(id(&bucket).to_owned(), node)]);
        // A sibling sits beside the innermost buckets and reads through them.
        if buckets.last().map(id) == Some(id(&bucket)) {
            for metric in metrics.iter().filter(|m| SIBLINGS.contains(&kind(m))) {
                if let Some(mut sibling) = metric_aggregation(metric, &metrics) {
                    let path = &mut sibling[kind(metric)]["buckets_path"];
                    *path = json!(format!("{}>{}", id(&bucket), path.as_str().unwrap_or_default()));
                    aggregations.insert(id(metric).to_owned(), sibling);
                }
            }
        }
    }
    if buckets.is_empty() {
        return Err("Query needs a bucket aggregation".into());
    }
    body["aggs"] = Value::Object(aggregations);
    let data = search(source, secrets, &body).await?;

    let columns: Vec<(String, &Value, String)> = metrics.iter().flat_map(columns).collect();
    let mut found = Found::default();
    walk(&data["aggregations"], &buckets, &columns, Labels::new(), &mut found)?;
    let trim = buckets.last().map(settings);
    let trim = trim.and_then(|s| s.get("trimEdges").and_then(number)).unwrap_or(0);
    found.trim(usize::try_from(trim).unwrap_or(usize::MAX));
    Ok(found.frames(&columns, query["alias"].as_str().filter(|a| !a.is_empty())))
}

/// A query written as Elasticsearch DSL, `$__from` and `$__to` being the range in milliseconds.
/// The names and kinds of its aggregations say how to read the answer.
async fn raw(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let text = query["rawDSLQuery"].as_str().filter(|v| !v.trim().is_empty());
    let text = text
        .or_else(|| query["query"].as_str())
        .ok_or("Query has no query text")?;
    let text = text
        .replace("$__from", &range.from.to_string())
        .replace("$__to", &range.to.to_string());
    let body: Value = serde_json::from_str(&text).map_err(|_| "The query is not valid JSON")?;
    let data = search(source, secrets, &body).await?;
    let (mut buckets, mut metrics) = (Vec::new(), Vec::new());
    let mut aggs = Some(&body).and_then(|b| b.get("aggs").or_else(|| b.get("aggregations")));
    while let Some(Value::Object(level)) = aggs.take() {
        for (name, node) in level {
            let Some((kind, settings)) = node
                .as_object()
                .into_iter()
                .flatten()
                .find(|(k, _)| !matches!(k.as_str(), "aggs" | "aggregations" | "meta"))
            else {
                continue;
            };
            let found = json!({ "id": name, "type": kind, "field": settings["field"] });
            if matches!(
                kind.as_str(),
                "date_histogram" | "histogram" | "terms" | "filters" | "geohash_grid" | "nested"
            ) {
                if aggs.is_none() {
                    buckets.push(found);
                    aggs = node.get("aggs").or_else(|| node.get("aggregations"));
                }
            } else {
                metrics.push(found);
            }
        }
    }
    if buckets.is_empty() {
        let time = query["timeField"].as_str().filter(|v| !v.is_empty());
        return Ok(vec![hits(&data, time.unwrap_or(time_field(source)))]);
    }
    if metrics.is_empty() {
        metrics.push(json!({ "id": "count", "type": "count" }));
    }
    let columns: Vec<(String, &Value, String)> = metrics.iter().flat_map(columns).collect();
    let mut found = Found::default();
    walk(&data["aggregations"], &buckets, &columns, Labels::new(), &mut found)?;
    Ok(found.frames(&columns, query["alias"].as_str().filter(|a| !a.is_empty())))
}

/// `{{metric}}`, `{{field}}`, `{{term name}}` and `{{name}}` stand for what the series is.
fn aliased(alias: &str, metric: &Value, labels: &Labels) -> String {
    let mut name = alias
        .replace("{{metric}}", kind(metric))
        .replace("{{field}}", metric["field"].as_str().unwrap_or_default());
    for (label, value) in labels {
        name = name
            .replace(&format!("{{{{term {label}}}}}"), value)
            .replace(&format!("{{{{{label}}}}}"), value);
    }
    name
}

/// The values one metric gives: a column name, the metric and where it sits in the bucket.
fn columns(metric: &Value) -> Vec<(String, &Value, String)> {
    let base = match metric["field"].as_str() {
        Some(field) if !PIPELINES.contains(&kind(metric)) && !SIBLINGS.contains(&kind(metric)) => {
            format!("{} {field}", kind(metric))
        }
        _ => kind(metric).to_owned(),
    };
    match kind(metric) {
        "count" => vec![(base, metric, "/doc_count".into())],
        "percentiles" => {
            let percents = metric["settings"]["percents"].as_array().cloned();
            let percents = percents.unwrap_or_else(|| vec![json!(25), json!(50), json!(75), json!(95), json!(99)]);
            percents
                .iter()
                .filter_map(|p| p.as_f64().or_else(|| p.as_str()?.parse().ok()))
                .map(|p| {
                    let path = format!("/{}/values/{p:.1}", id(metric));
                    (format!("p{p} {base}"), metric, path)
                })
                .collect()
        }
        "extended_stats" => {
            let wanted = metric["meta"].as_object();
            let chosen = wanted
                .into_iter()
                .flatten()
                .filter(|(_, on)| **on == true || **on == "true");
            chosen
                .map(|(stat, _)| {
                    let path = match stat.as_str() {
                        "std_deviation_bounds_upper" => "std_deviation_bounds/upper",
                        "std_deviation_bounds_lower" => "std_deviation_bounds/lower",
                        other => other,
                    };
                    (format!("{stat} {base}"), metric, format!("/{}/{path}", id(metric)))
                })
                .collect()
        }
        "top_metrics" => {
            let fields = metric["settings"]["metrics"].as_array().into_iter().flatten();
            fields
                .filter_map(Value::as_str)
                .map(|field| {
                    let path = format!("/{}/top/0/metrics/{field}", id(metric));
                    (format!("top {field}"), metric, path)
                })
                .collect()
        }
        _ => vec![(base, metric, format!("/{}/value", id(metric)))],
    }
}

/// Labels, the times and one value list per column.
type Series = (Labels, Vec<Option<i64>>, Vec<Vec<Option<f64>>>);

#[derive(Default)]
struct Found {
    /// Set when the last bucket level is a date histogram: the result is time series.
    series: Vec<Series>,
    rows: Vec<(Labels, Vec<Option<f64>>)>,
}

fn walk(
    node: &Value,
    buckets: &[Value],
    columns: &[(String, &Value, String)],
    labels: Labels,
    found: &mut Found,
) -> Result<(), String> {
    let Some((bucket, rest)) = buckets.split_first() else {
        return Ok(());
    };
    let here = &node[id(bucket)];
    if kind(bucket) == "nested" {
        return walk(here, rest, columns, labels, found);
    }
    // A sibling's one value stands beside the buckets and is the same for each of them.
    let values = |item: &Value| {
        columns
            .iter()
            .map(|(_, metric, path)| {
                let at = if SIBLINGS.contains(&kind(metric)) { node } else { item };
                at.pointer(path).and_then(Value::as_f64)
            })
            .collect::<Vec<_>>()
    };
    let items: Vec<(String, &Value)> = match &here["buckets"] {
        Value::Array(list) => list
            .iter()
            .map(|item| {
                let key = item["key_as_string"].as_str().map(str::to_owned);
                let key = key.unwrap_or_else(|| match &item["key"] {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                });
                (key, item)
            })
            .collect(),
        Value::Object(named) => named.iter().map(|(k, v)| (k.clone(), v)).collect(),
        _ => vec![],
    };
    if rest.is_empty() && kind(bucket) == "date_histogram" {
        let times = items.iter().map(|(_, item)| item["key"].as_i64()).collect();
        let by_column = (0..columns.len())
            .map(|i| items.iter().map(|(_, item)| values(item)[i]).collect())
            .collect();
        found.series.push((labels, times, by_column));
        if found.series.len() * columns.len() > MAX_ROWS {
            return Err("The query returns too many series".into());
        }
        return Ok(());
    }
    let field = bucket["field"].as_str().unwrap_or(kind(bucket));
    for (key, item) in items {
        let mut labels = labels.clone();
        labels.insert(field.to_owned(), key);
        if rest.is_empty() {
            found.rows.push((labels, values(item)));
            if found.rows.len() > MAX_ROWS {
                return Err("The query returns too many rows".into());
            }
        } else {
            walk(item, rest, columns, labels, found)?;
        }
    }
    Ok(())
}

impl Found {
    /// Drops `edges` points at both ends of every series, where the buckets are only partly filled.
    fn trim(&mut self, edges: usize) {
        for (_, times, by_column) in &mut self.series {
            let keep = edges.min(times.len() / 2)..times.len().saturating_sub(edges);
            let keep = keep.start..keep.end.max(keep.start);
            *times = times[keep.clone()].to_vec();
            for values in by_column {
                *values = values[keep.clone()].to_vec();
            }
        }
    }

    fn frames(self, columns: &[(String, &Value, String)], alias: Option<&str>) -> Vec<Frame> {
        let shown = |metric: &Value| metric["hide"] != true;
        if !self.rows.is_empty() {
            let keys: BTreeSet<&String> = self.rows.iter().flat_map(|(labels, _)| labels.keys()).collect();
            let mut fields: Vec<Field> = keys
                .into_iter()
                .map(|key| {
                    let cells = self.rows.iter().map(|(labels, _)| labels.get(key).cloned()).collect();
                    Field::new(key, Values::Text(cells))
                })
                .collect();
            for (i, (name, metric, _)) in columns.iter().enumerate() {
                if shown(metric) {
                    let cells = self.rows.iter().map(|(_, values)| values[i]).collect();
                    fields.push(Field::new(name, Values::Number(cells)));
                }
            }
            return vec![Frame::new("", fields)];
        }
        let mut frames = Vec::new();
        for (labels, times, by_column) in self.series {
            for ((name, metric, _), values) in columns.iter().zip(by_column) {
                if !shown(metric) {
                    continue;
                }
                let mut value = Field::new("Value", Values::Number(values));
                value.labels = labels.clone();
                let title = match alias {
                    Some(alias) => aliased(alias, metric, &labels),
                    None if labels.is_empty() => name.clone(),
                    None => format!("{name} {}", label_text(&labels)),
                };
                let time = Field::new("Time", Values::Time(times.clone()));
                frames.push(Frame::new(title, vec![time, value]));
            }
        }
        frames
    }
}

fn flatten(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let name = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten(&name, value, out);
            }
        }
        other => drop(out.insert(prefix.to_owned(), other.clone())),
    }
}

/// Documents as a table, one column per field of the sources.
/// `logMessageField` becomes the line, the first text after the time, and `logLevelField` the level.
fn name_log_fields(source: &DataSource, frame: &mut Frame) {
    let named = |name: &str| source.json_data[name].as_str().filter(|v| !v.is_empty());
    if let Some(level) = named("logLevelField")
        && let Some(at) = frame.fields.iter().position(|f| f.name == level)
    {
        frame.fields.retain(|f| f.name != "level" || f.name == level);
        let at = frame.fields.iter().position(|f| f.name == level).unwrap_or(at);
        frame.fields[at].name = "level".into();
    }
    // Without a configured field a `message` is the line, not whichever text sorts first.
    let message = named("logMessageField").unwrap_or("message");
    if let Some(at) = frame.fields.iter().position(|f| f.name == message) {
        let line = frame.fields.remove(at);
        let after_time = usize::from(!frame.fields.is_empty());
        frame.fields.insert(after_time, line);
    }
}

fn hits(data: &Value, time: &str) -> Frame {
    let rows: Vec<BTreeMap<String, Value>> = data["hits"]["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| {
            let mut row = BTreeMap::new();
            flatten("", &hit["_source"], &mut row);
            for key in ["_id", "_index"] {
                row.insert(key.to_owned(), hit[key].clone());
            }
            row
        })
        .collect();
    let names: BTreeSet<&String> = rows.iter().flat_map(BTreeMap::keys).collect();
    let mut fields: Vec<Field> = names
        .into_iter()
        .map(|name| {
            let cells: Vec<&Value> = rows.iter().map(|row| row.get(name).unwrap_or(&Value::Null)).collect();
            let values = if name == time {
                let millis = |v: &&Value| match v.as_str() {
                    Some(text) => DateTime::parse_from_rfc3339(text).ok().map(|t| t.timestamp_millis()),
                    None => v.as_i64(),
                };
                Values::Time(cells.iter().map(millis).collect())
            } else if cells.iter().all(|c| c.is_number() || c.is_null()) {
                Values::Number(cells.iter().map(|c| c.as_f64()).collect())
            } else {
                let text = |c: &&Value| match c {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    other => Some(other.to_string()),
                };
                Values::Text(cells.iter().map(text).collect())
            };
            Field::new(name, values)
        })
        .collect();
    // The time column comes first.
    fields.sort_by_key(|field| field.name != time);
    Frame::new("", fields)
}
