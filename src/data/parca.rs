//! Parca, over its gRPC query service. A query is written as for Pyroscope: `profileTypeId`,
//! `labelSelector`, `queryType` (profile, metrics or both), `groupBy` and `limit`. The frames are
//! the same too, so flame graphs and time series draw them.

use serde_json::{Value, json};

use super::{
    DataSource, Secrets,
    grpc::{self, bytes_field, field, fields, int, int_field},
    http::{self, label_text},
    query::{Outcome, Range},
};
use crate::frame::{Field, Frame, Labels, Values};

const SERVICE: &str = "parca.query.v1alpha1.QueryService";

async fn call(source: &DataSource, secrets: &Secrets, method: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    let base = source.url.trim_end_matches('/');
    let client = http::grpc_client(source, base).await?;
    let request = client.post(format!("{base}/{SERVICE}/{method}"));
    let mut answers = grpc::call(source, secrets, request, message).await?;
    // A message without a single field arrives as an empty one, or not at all.
    Ok(answers.pop().unwrap_or_default())
}

/// `google.protobuf.Timestamp` and `Duration` are both seconds and nanoseconds.
fn time(ms: i64) -> Vec<u8> {
    let mut out = Vec::new();
    int_field(&mut out, 1, (ms / 1000) as u64);
    int_field(&mut out, 2, (ms % 1000) as u64 * 1_000_000);
    out
}

fn millis(message: &[u8]) -> i64 {
    (int(message, 1) as i64).saturating_mul(1000) + int(message, 2) as i64 / 1_000_000
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Names like `process_cpu:samples:count:cpu:nanoseconds:delta`.
async fn profile_types(source: &DataSource, secrets: &Secrets) -> Result<Vec<String>, String> {
    let answer = call(source, secrets, "ProfileTypes", &[]).await?;
    Ok(fields(&answer, 1)
        .into_iter()
        .map(|kind| {
            let mut name: Vec<String> = (1..=5).map(|n| text(field(kind, n))).collect();
            if int(kind, 6) != 0 {
                name.push("delta".into());
            }
            name.join(":")
        })
        .collect())
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    profile_types(source, secrets).await.map(drop)
}

/// What the editors ask for: `profileTypes`, `labelNames` or `labelValues` of one label.
pub(super) async fn resource(source: &DataSource, secrets: &Secrets, what: &str, label: &str) -> Result<Value, String> {
    let strings = |answer: Vec<u8>| json!(fields(&answer, 1).into_iter().map(text).collect::<Vec<_>>());
    match what {
        "profileTypes" => Ok(json!(profile_types(source, secrets).await?)),
        "labelNames" => Ok(strings(call(source, secrets, "Labels", &[]).await?)),
        "labelValues" => {
            let mut request = Vec::new();
            bytes_field(&mut request, 1, label.as_bytes());
            Ok(strings(call(source, secrets, "Values", &request).await?))
        }
        other => Err(format!("Parca has no resource '{other}'")),
    }
}

/// The tree of a flame graph table as rows in depth first order, like the Pyroscope frame.
fn flame(answer: &[u8]) -> Frame {
    let graph = field(answer, 5);
    let strings = fields(graph, 5);
    let locations = fields(graph, 6);
    let functions = fields(graph, 8);
    // Indices into the tables start at 1, 0 means none.
    fn at<'a>(table: &[&'a [u8]], index: u64) -> Option<&'a [u8]> {
        let index = usize::try_from(index).ok().and_then(|i| i.checked_sub(1));
        index.and_then(|i| table.get(i).copied())
    }
    let name = |meta: &[u8]| {
        let location = at(&locations, int(meta, 5))?;
        let lines = fields(location, 6);
        let line = lines.get(int(meta, 6) as usize);
        let function = line.and_then(|line| at(&functions, int(line, 3)));
        let named = function.and_then(|f| strings.get(int(f, 6) as usize)).map(|s| text(s));
        Some(
            named
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("0x{:x}", int(location, 2))),
        )
    };
    let root = field(graph, 1);
    let (mut levels, mut totals, mut own, mut labels) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    // A stack of its own: the tree may be deeper than the thread's.
    let mut stack = vec![(0u32, root, fields(root, 3))];
    while let Some((depth, node, children)) = stack.pop() {
        // The root keeps its value and children in other fields than the nodes below it.
        let cumulative = |node: &[u8], depth: u32| int(node, if depth == 0 { 1 } else { 2 }) as i64;
        let total = cumulative(node, depth);
        let below: i64 = children.iter().map(|child| cumulative(child, depth + 1)).sum();
        levels.push(Some(f64::from(depth)));
        totals.push(Some(total as f64));
        own.push(Some(total.saturating_sub(below) as f64));
        labels.push(Some(match depth {
            0 => "total".to_owned(),
            _ => name(field(node, 1)).unwrap_or_else(|| "unknown".into()),
        }));
        stack.extend(
            children
                .into_iter()
                .rev()
                .map(|child| (depth + 1, child, fields(child, 4))),
        );
    }
    Frame::new(
        "Flame graph",
        vec![
            Field::new("level", Values::Number(levels)),
            Field::new("value", Values::Number(totals)),
            Field::new("self", Values::Number(own)),
            Field::new("label", Values::Text(labels)),
        ],
    )
}

fn series(answer: &[u8]) -> Vec<Frame> {
    fields(answer, 1)
        .into_iter()
        .map(|one| {
            let labels: Labels = fields(field(one, 1), 1)
                .into_iter()
                .map(|label| (text(field(label, 1)), text(field(label, 2))))
                .collect();
            let (times, values) = fields(one, 2)
                .into_iter()
                .map(|sample| (Some(millis(field(sample, 1))), Some(int(sample, 2) as i64 as f64)))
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
        .filter(|s| *s != "{}")
        .unwrap_or_default();
    let selected = format!("{profile}{selector}");
    let kind = query["queryType"].as_str().unwrap_or("both");
    let mut frames = Vec::new();
    if kind != "metrics" {
        let mut merge = Vec::new();
        bytes_field(&mut merge, 1, selected.as_bytes());
        bytes_field(&mut merge, 2, &time(range.from));
        bytes_field(&mut merge, 3, &time(range.to));
        let mut request = Vec::new();
        // All profiles of the range merged, as a flame graph table.
        int_field(&mut request, 1, 2);
        bytes_field(&mut request, 3, &merge);
        int_field(&mut request, 5, 4);
        frames.push(flame(&call(source, secrets, "Query", &request).await?));
    }
    if kind != "profile" {
        let mut request = Vec::new();
        bytes_field(&mut request, 1, selected.as_bytes());
        bytes_field(&mut request, 2, &time(range.from));
        bytes_field(&mut request, 3, &time(range.to));
        int_field(&mut request, 4, query["limit"].as_u64().unwrap_or(100).min(1000));
        bytes_field(
            &mut request,
            5,
            &time(http::step_secs(query, range).saturating_mul(1000)),
        );
        for label in query["groupBy"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            bytes_field(&mut request, 6, label.as_bytes());
        }
        frames.extend(series(&call(source, secrets, "QueryRange", &request).await?));
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(parts: &[(u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (number, value) in parts {
            bytes_field(&mut out, *number, value);
        }
        out
    }

    #[test]
    fn a_flame_graph_tree_becomes_rows() {
        let mut function = Vec::new();
        int_field(&mut function, 6, 1);
        let mut line = Vec::new();
        int_field(&mut line, 3, 1);
        let location = message(&[(6, &line)]);
        let mut meta = Vec::new();
        int_field(&mut meta, 5, 1);
        let mut node = message(&[(1, &meta)]);
        int_field(&mut node, 2, 3);
        let mut root = message(&[(3, &node)]);
        int_field(&mut root, 1, 5);
        let graph = message(&[(1, &root), (5, b""), (5, b"main"), (6, &location), (8, &function)]);
        let frame = flame(&message(&[(5, &graph)]));
        let out = frame.to_json("A");
        assert_eq!(
            out["data"]["values"],
            json!([[0.0, 1.0], [5.0, 3.0], [2.0, 3.0], ["total", "main"]])
        );
        assert_eq!(millis(&time(1_700_000_000_123)), 1_700_000_000_123);
    }
}
