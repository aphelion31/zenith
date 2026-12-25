//! Pyroscope, over the JSON form of its querier API.
//! Dependencies: data::http. Main: `health`, `query`. Side effects: outbound requests.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::{
    DataSource, Secrets,
    http::{self, label_text},
    query::{Outcome, Range, duration},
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

/// What the points of the series carry beside their value, as one table by time.
fn marks(data: &Value, list: &str, name: &str, columns: &[&str]) -> Option<Frame> {
    let series = data["series"].as_array().into_iter().flatten();
    let found: Vec<&Value> = series
        .flat_map(|one| {
            let points = one["points"].as_array().into_iter().flatten();
            let under_points = points.flat_map(|p| p[list].as_array().into_iter().flatten());
            under_points.chain(one[list].as_array().into_iter().flatten())
        })
        .collect();
    if found.is_empty() {
        return None;
    }
    let times = found.iter().map(|m| Some(number(&m["timestamp"]) as i64)).collect();
    let mut fields = vec![Field::new("time", Values::Time(times))];
    fields.extend(columns.iter().map(|column| {
        let cells = found.iter().map(|m| &m[*column]);
        let values = match *column {
            "value" if name == "exemplar" => Values::Number(cells.map(|c| Some(number(c))).collect()),
            _ => Values::Text(cells.map(|c| c.as_str().map(str::to_owned)).collect()),
        };
        Field::new(*column, values)
    }));
    let mut frame = Frame::new(name, fields);
    frame.exemplar = name == "exemplar";
    Some(frame)
}

/// Most rows of a heatmap, as many series as a panel draws.
const MAX_ROWS: usize = 20;
/// Most columns asked for, as many as the heatmap panel draws.
const MAX_SLOTS: i64 = 60;

/// The lower edge of a heatmap row, in the unit the profile type ends its name with.
fn bound(value: f64, unit: &str) -> String {
    let (step, units): (f64, &[&str]) = match unit {
        "nanoseconds" => (1000.0, &["ns", "µs", "ms", "s"]),
        "bytes" => (1024.0, &["B", "KiB", "MiB", "GiB"]),
        _ => (f64::INFINITY, &[""]),
    };
    let (mut value, mut at) = (value, 0);
    while value.abs() >= step && at + 1 < units.len() {
        value /= step;
        at += 1;
    }
    let short = format!("{value:.2}");
    let short = short.trim_end_matches('0').trim_end_matches('.');
    format!("from {short} {}", units[at]).trim_end().to_owned()
}

/// A heatmap as one series of counts per row of values, the highest row first. Several series of
/// the answer are added up, and neighbouring rows are joined when there are too many.
fn heat(data: &Value, unit: &str, step: f64) -> Vec<Frame> {
    let series = data["series"].as_array().into_iter().flatten();
    let slots = series.flat_map(|s| s["slots"].as_array().into_iter().flatten());
    let cells: Vec<(i64, f64, f64)> = slots
        .flat_map(|slot| {
            // A slot is named by its right edge.
            let time = number(&slot["timestamp"]) as i64 - (step * 1000.0) as i64;
            let lows = slot["yMin"].as_array().into_iter().flatten().map(number);
            let counts = slot["counts"].as_array().into_iter().flatten().map(number);
            lows.zip(counts).map(move |(low, count)| (time, low, count))
        })
        .collect();
    let mut lows: Vec<f64> = cells.iter().map(|c| c.1).collect();
    lows.sort_by(f64::total_cmp);
    lows.dedup();
    let times: BTreeSet<i64> = cells.iter().map(|c| c.0).collect();
    let joined = lows.len().div_ceil(MAX_ROWS).max(1);
    let mut rows = vec![BTreeMap::new(); lows.len().div_ceil(joined)];
    for &(time, low, count) in &cells {
        let at = lows.partition_point(|known| known.total_cmp(&low).is_lt()) / joined;
        if let Some(row) = rows.get_mut(at) {
            *row.entry(time).or_insert(0.0) += count;
        }
    }
    let frame = |(at, counts): (usize, BTreeMap<i64, f64>)| {
        let values = times.iter().map(|t| counts.get(t).copied().filter(|n| *n > 0.0));
        Frame::new(
            bound(lows[at * joined], unit),
            vec![
                Field::new("Time", Values::Time(times.iter().map(|t| Some(*t)).collect())),
                Field::new("Value", Values::Number(values.collect())),
            ],
        )
    };
    rows.into_iter().enumerate().rev().map(frame).collect()
}

/// No finer than the `minStep` of the source, such as 15s.
fn step_secs(source: &DataSource, query: &Value, range: Range) -> i64 {
    let least = source.json_data["minStep"].as_str().and_then(duration);
    let least = least.map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    http::step_secs(query, range).max(least)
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
    if kind == "heatmap" {
        let mut body = base;
        let slot = (range.to - range.from) / (MAX_SLOTS * 1000) + 1;
        let step = step_secs(source, query, range).max(slot) as f64;
        body["step"] = json!(step);
        body["queryType"] = json!(match query["heatmapType"].as_str() {
            Some("span") => "HEATMAP_QUERY_TYPE_SPAN",
            _ => "HEATMAP_QUERY_TYPE_INDIVIDUAL",
        });
        body["exemplarType"] = json!("EXEMPLAR_TYPE_NONE");
        let data = call(source, secrets, "SelectHeatmap", &body).await?;
        // The sample unit is the third part of `name:type:unit:period type:period unit`.
        let unit = profile.split(':').nth(2).unwrap_or_default();
        return Ok(heat(&data, unit, step));
    }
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
        body["step"] = json!(step_secs(source, query, range));
        if let Some(limit) = query["limit"].as_u64() {
            body["limit"] = json!(limit);
        }
        // Single profiles behind the points, drawn over the chart.
        let exemplars = query["exemplars"] == true;
        if exemplars {
            body["exemplarType"] = json!("EXEMPLAR_TYPE_INDIVIDUAL");
        }
        let data = call(source, secrets, "SelectSeries", &body).await?;
        frames.extend(series(&data));
        if exemplars {
            frames.extend(marks(&data, "exemplars", "exemplar", &["value", "profileId"]));
        }
        if query["annotations"] == true {
            frames.extend(marks(&data, "annotations", "annotations", &["key", "value"]));
        }
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heatmap_rows_are_counted_joined_and_named_by_their_lower_edge() {
        let slot =
            |at: &str, lows: Vec<f64>, counts: Vec<u32>| json!({ "timestamp": at, "yMin": lows, "counts": counts });
        let data = json!({ "series": [
            { "slots": [slot("20000", vec![0.0, 1500000.0], vec![2, 0])] },
            { "slots": [slot("20000", vec![0.0], vec![3]), slot("30000", vec![1500000.0], vec![4])] },
        ] });
        let frames = heat(&data, "nanoseconds", 10.0);
        let names: Vec<&str> = frames.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["from 1.5 ms", "from 0 ns"]);
        let column = |f: &Frame| match (&f.fields[0].values, &f.fields[1].values) {
            (Values::Time(t), Values::Number(v)) => (t.clone(), v.clone()),
            _ => panic!("not a series"),
        };
        let times = vec![Some(10000), Some(20000)];
        assert_eq!(column(&frames[0]), (times.clone(), vec![None, Some(4.0)]));
        assert_eq!(column(&frames[1]), (times, vec![Some(5.0), None]));

        let lows: Vec<f64> = (0..50).map(f64::from).collect();
        let data = json!({ "series": [{ "slots": [slot("20000", lows, vec![1; 50])] }] });
        let frames = heat(&data, "count", 10.0);
        assert_eq!((frames.len(), frames[16].name.as_str()), (17, "from 0"));
        assert!(heat(&json!({}), "bytes", 10.0).is_empty());
        assert_eq!(bound(2048.0, "bytes"), "from 2 KiB");
    }
}
