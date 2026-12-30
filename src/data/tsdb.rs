//! Graphite (render API) and OpenTSDB (HTTP API).

use serde_json::{Map, Value, json};

use super::{
    DataSource, Secrets,
    http::{self, alias},
    query::{Outcome, Range},
};
use crate::frame::{Field, Frame, Labels, Values};

fn series(name: String, labels: Labels, points: impl Iterator<Item = (Option<i64>, Option<f64>)>) -> Frame {
    let (times, values) = points.unzip();
    let mut value = Field::new("Value", Values::Number(values));
    value.labels = labels;
    Frame::new(name, vec![Field::new("Time", Values::Time(times)), value])
}

pub async fn graphite(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    // Graphite events: by their tags, or for annotation queries written that way.
    if query["fromAnnotations"] == true && query["queryType"] == "tags" {
        return events(source, secrets, query, range).await;
    }
    let target = query["targetFull"]
        .as_str()
        .or(query["target"].as_str())
        .ok_or("Query has no target")?;
    let points = query["maxDataPoints"].as_u64().unwrap_or(1000);
    let form = [
        ("target", target.to_owned()),
        ("from", (range.from / 1000).to_string()),
        ("until", (range.to / 1000).to_string()),
        ("format", "json".into()),
        ("maxDataPoints", points.to_string()),
    ];
    let (client, base) = http::client(source).await?;
    let data = http::json(source, secrets, client.post(format!("{base}/render")).form(&form)).await?;
    let all = data.as_array().ok_or("Graphite did not answer with series")?;
    Ok(all
        .iter()
        .map(|one| {
            let target = one["target"].as_str().unwrap_or_default();
            let labels = one["tags"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, value)| {
                    let value = match value {
                        // Metrictank puts the whole series key here, only its metric is the name.
                        _ if name == "name" => target.split(';').next()?.to_owned(),
                        Value::String(text) => text.clone(),
                        Value::Number(number) => number.to_string(),
                        _ => return None,
                    };
                    Some((name.clone(), value))
                })
                .collect();
            let points = one["datapoints"].as_array().into_iter().flatten();
            let points = points.map(|p| (p[1].as_i64().map(|secs| secs * 1000), p[0].as_f64()));
            series(target.to_owned(), labels, points)
        })
        .collect())
}

/// The events Graphite holds under all the given tags, one row each.
async fn events(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let tags = match &query["tags"] {
        Value::String(one) => one.clone(),
        many => {
            let many = many.as_array().into_iter().flatten().filter_map(Value::as_str);
            many.collect::<Vec<_>>().join(" ")
        }
    };
    let asked = [
        ("from", (range.from / 1000).to_string()),
        ("until", (range.to / 1000).to_string()),
        ("tags", tags),
    ];
    let (client, base) = http::client(source).await?;
    let request = client.get(format!("{base}/events/get_data")).query(&asked);
    let data = http::json(source, secrets, request).await?;
    let all = data.as_array().ok_or("Graphite did not answer with events")?;
    let times = all
        .iter()
        .map(|e| e["when"].as_f64().map(|secs| (secs * 1000.0) as i64));
    let text = |key: &str| {
        let cells = all.iter().map(|event| match &event[key] {
            Value::Array(all) => Some(all.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")),
            other => other.as_str().map(str::to_owned),
        });
        Field::new(key, Values::Text(cells.collect()))
    };
    let time = Field::new("time", Values::Time(times.collect()));
    let fields = vec![time, text("what"), text("tags"), text("data")];
    Ok(vec![Frame::new("events", fields)])
}

/// The filters typed in the form, one `tag=type(filter)` a line, as OpenTSDB writes them.
fn filters(written: &str) -> Result<Value, String> {
    let lines = written.lines().map(str::trim).filter(|l| !l.is_empty());
    let all: Result<Vec<Value>, String> = lines
        .map(|line| {
            let bad = || format!("'{line}' is not tag=type(filter)");
            let (tagk, rest) = line.split_once('=').ok_or_else(bad)?;
            let (kind, filter) = rest.strip_suffix(')').and_then(|r| r.split_once('(')).ok_or_else(bad)?;
            Ok(json!({ "tagk": tagk.trim(), "type": kind.trim(), "filter": filter, "groupBy": true }))
        })
        .collect();
    Ok(Value::Array(all?))
}

pub async fn graphite_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let (client, base) = http::client(source).await?;
    let request = client
        .get(format!("{base}/render"))
        .query(&[("target", "constantLine(1)"), ("format", "json")]);
    http::json(source, secrets, request).await.map(drop)
}

/// The request of `/api/query`, as far as the server's `tsdbVersion` and `tsdbResolution` allow.
fn body(source: &DataSource, query: &Value, range: Range) -> Result<Value, String> {
    let number = |name: &str| {
        let value = &source.json_data[name];
        value.as_u64().or_else(|| value.as_str()?.trim().parse().ok())
    };
    let mut asked = sub_query(query)?;
    if let Some(written) = query["filters"].as_str() {
        asked["filters"] = filters(written)?;
    }
    // Version 1 means 2.1 and older, which know neither filters nor explicit tags.
    if number("tsdbVersion") == Some(1)
        && let Some(asked) = asked.as_object_mut()
    {
        asked.remove("filters");
        asked.remove("explicitTags");
    }
    let mut body = json!({ "start": range.from, "end": range.to, "queries": [asked] });
    // Resolution 2 keeps milliseconds.
    if number("tsdbResolution") == Some(2) {
        body["msResolution"] = json!(true);
    }
    Ok(body)
}

/// One sub query of `/api/query`, from the fields of the dashboard query editor.
fn sub_query(query: &Value) -> Result<Value, String> {
    let text = |key: &str| query[key].as_str().filter(|v| !v.is_empty());
    let mut out = Map::new();
    out.insert("metric".into(), json!(text("metric").ok_or("Query has no metric")?));
    out.insert("aggregator".into(), json!(text("aggregator").unwrap_or("sum")));
    if query["disableDownsampling"] != true {
        let interval = match text("downsampleInterval") {
            Some(interval) => interval.to_owned(),
            None => format!("{}ms", query["intervalMs"].as_u64().unwrap_or(60_000).max(1000)),
        };
        let aggregator = text("downsampleAggregator").unwrap_or("avg");
        let fill = text("downsampleFillPolicy")
            .filter(|f| *f != "none")
            .map_or_else(String::new, |f| format!("-{f}"));
        out.insert("downsample".into(), json!(format!("{interval}-{aggregator}{fill}")));
    }
    if query["shouldComputeRate"] == true {
        out.insert("rate".into(), json!(true));
        if query["isCounter"] == true {
            let mut options = json!({ "counter": true });
            for (from, to) in [("counterMax", "counterMax"), ("counterResetValue", "resetValue")] {
                let number = query[from].as_u64().or_else(|| query[from].as_str()?.parse().ok());
                if let Some(number) = number {
                    options[to] = json!(number);
                }
            }
            out.insert("rateOptions".into(), options);
        }
    }
    for key in ["tags", "filters", "explicitTags"] {
        if !query[key].is_null() {
            out.insert(key.into(), query[key].clone());
        }
    }
    Ok(Value::Object(out))
}

pub async fn opentsdb(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let body = body(source, query, range)?;
    let (client, base) = http::client(source).await?;
    let data = http::json(source, secrets, client.post(format!("{base}/api/query")).json(&body)).await?;
    let all = data.as_array().ok_or("OpenTSDB did not answer with series")?;
    Ok(all
        .iter()
        .map(|one| {
            let labels: Labels = one["tags"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect();
            let metric = one["metric"].as_str().unwrap_or_default();
            let name = alias(query["alias"].as_str(), metric, "", &labels)
                .unwrap_or_else(|| format!("{metric}{}", http::label_text(&labels)));
            let mut points: Vec<(i64, Option<f64>)> = one["dps"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(time, value)| {
                    let time: i64 = time.parse().ok()?;
                    // Seconds unless millisecond resolution was stored.
                    let time = if time < 100_000_000_000 { time * 1000 } else { time };
                    Some((time, value.as_f64()))
                })
                .collect();
            points.sort_by_key(|p| p.0);
            series(name, labels, points.into_iter().map(|(t, v)| (Some(t), v)))
        })
        .collect())
}

pub async fn opentsdb_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let (client, base) = http::client(source).await?;
    let request = client
        .get(format!("{base}/api/suggest"))
        .query(&[("type", "metrics"), ("max", "1")]);
    http::json(source, secrets, request).await.map(drop)
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn old_servers_get_no_filters_and_resolution_two_keeps_milliseconds() {
        let source = DataSource::with_settings("opentsdb", json!({ "tsdbVersion": "1", "tsdbResolution": "2" }));
        let query = json!({ "metric": "cpu", "filters": [{ "type": "literal_or" }] });
        let sent = body(&source, &query, Range { from: 0, to: 1 }).unwrap();
        assert!(
            sent["queries"][0]["filters"].is_null() && sent["msResolution"] == true,
            "{sent}"
        );
    }
}
