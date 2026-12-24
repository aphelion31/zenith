//! Pyroscope, over the JSON form of its querier API.

use serde_json::{Value, json};

use super::{
    DataSource, Secrets,
    http::{self, label_text},
    query::{Outcome, Range},
};
use crate::frame::{Field, Frame, Labels, Values};

async fn call(source: &DataSource, secrets: &Secrets, method: &str, body: &Value) -> Result<Value, String> {
    let (client, base) = http::client(source).await?;
    let request = client
        .post(format!("{base}/querier.v1.QuerierService/{method}"))
        .json(body);
    http::json(source, secrets, request).await
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    call(source, secrets, "ProfileTypes", &json!({})).await.map(drop)
}

/// 64 bit numbers are text in this JSON.
fn number(value: &Value) -> f64 {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).unwrap_or(0.0)
}

struct Bar {
    start: f64,
    total: f64,
    own: f64,
    name: usize,
}

/// A flame graph as rows in depth first order: the level, its total and own value and its name.
fn flame(graph: &Value) -> Frame {
    let levels: Vec<Vec<Bar>> = graph["levels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|level| {
            let values: Vec<f64> = level["values"].as_array().into_iter().flatten().map(number).collect();
            let mut end = 0.0;
            let (bars, _) = values.as_chunks::<4>();
            bars.iter()
                .map(|bar| {
                    // The first number is the gap after the bar to the left.
                    let start = end + bar[0];
                    end = start + bar[1];
                    Bar {
                        start,
                        total: bar[1],
                        own: bar[2],
                        name: bar[3] as usize,
                    }
                })
                .collect()
        })
        .collect();
    let mut rows: Vec<(usize, &Bar)> = Vec::new();
    let mut stack: Vec<(usize, &Bar)> = levels.first().into_iter().flatten().rev().map(|b| (0, b)).collect();
    while let Some((depth, bar)) = stack.pop() {
        rows.push((depth, bar));
        if let Some(below) = levels.get(depth + 1) {
            let first = below.partition_point(|child| child.start < bar.start);
            let inside = below[first..]
                .iter()
                .take_while(|child| child.start < bar.start + bar.total);
            let mut children: Vec<_> = inside.map(|child| (depth + 1, child)).collect();
            children.reverse();
            stack.extend(children);
        }
    }
    let column = |get: &dyn Fn(&(usize, &Bar)) -> f64| Values::Number(rows.iter().map(|r| Some(get(r))).collect());
    let names = rows
        .iter()
        .map(|(_, bar)| graph["names"][bar.name].as_str().map(str::to_owned))
        .collect();
    Frame::new(
        "Flame graph",
        vec![
            Field::new("level", column(&|r| r.0 as f64)),
            Field::new("value", column(&|r| r.1.total)),
            Field::new("self", column(&|r| r.1.own)),
            Field::new("label", Values::Text(names)),
        ],
    )
}

fn series(data: &Value) -> Vec<Frame> {
    data["series"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|one| {
            let labels: Labels = one["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| Some((l["name"].as_str()?.to_owned(), l["value"].as_str()?.to_owned())))
                .collect();
            let points = one["points"].as_array().into_iter().flatten();
            let (times, values) = points
                .map(|p| (Some(number(&p["timestamp"]) as i64), Some(number(&p["value"]))))
                .unzip();
            let name = label_text(&labels);
            let mut value = Field::new("Value", Values::Number(values));
            value.labels = labels;
            Frame::new(name, vec![Field::new("Time", Values::Time(times)), value])
        })
        .collect()
}

pub async fn query(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let profile = query["profileTypeId"].as_str().ok_or("Query has no profileTypeId")?;
    let selector = query["labelSelector"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("{}");
    let kind = query["queryType"].as_str().unwrap_or("both");
    let base = json!({
        "profileTypeID": profile,
        "labelSelector": selector,
        "start": range.from,
        "end": range.to,
    });
    let mut frames = Vec::new();
    if kind != "metrics" {
        let mut body = base.clone();
        body["maxNodes"] = json!(query["maxNodes"].as_u64().unwrap_or(16384));
        let spans = query["spanSelector"].as_array().filter(|s| !s.is_empty());
        let method = match spans {
            Some(spans) => {
                body["spanSelector"] = json!(spans);
                "SelectMergeSpanProfile"
            }
            None => "SelectMergeStacktraces",
        };
        frames.push(flame(&call(source, secrets, method, &body).await?["flamegraph"]));
    }
    if kind != "profile" {
        let mut body = base;
        body["groupBy"] = json!(query["groupBy"].as_array().cloned().unwrap_or_default());
        body["step"] = json!(http::step_secs(query, range));
        if let Some(limit) = query["limit"].as_u64() {
            body["limit"] = json!(limit);
        }
        frames.extend(series(&call(source, secrets, "SelectSeries", &body).await?));
    }
    Ok(frames)
}
