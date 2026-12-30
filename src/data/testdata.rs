//! The built-in test source: made-up data of every shape Zenith can draw, without any server.
//! Scenario ids and option names are the ones dashboard JSON uses. Main function: run.
//! Side effects: none, `slow_query` waits.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, PoisonError},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::query::{Outcome, Range};
use crate::frame::{Field, Frame, Labels, Values};

const MAX_POINTS: usize = 10_000;
const MAX_SERIES: usize = 100;
const MAX_COLUMNS: usize = 100;
const MAX_WAIT: Duration = Duration::from_secs(30);

const FILES: [(&str, &str); 3] = [
    (
        "cities.csv",
        "city,country,users\nJakarta,Indonesia,4200\nSingapore,Singapore,1200\nTokyo,Japan,3000\nValletta,Malta,300\n",
    ),
    (
        "sales.csv",
        "month,orders,revenue\nJanuary,120,8400\nFebruary,135,9100\nMarch,162,11800\nApril,158,11200\n",
    ),
    (
        "servers.csv",
        "host,cpu,memory,up\nweb-1,41,62,true\nweb-2,38,58,true\ndb-1,73,81,true\nbatch-1,5,20,false\n",
    ),
];

const STATES: [&str; 51] = [
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "DC", "FL", "GA", "HI", "ID", "IL", "IN", "IA", "KS", "KY", "LA",
    "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH", "NJ", "NM", "NY", "NC", "ND", "OH", "OK", "OR",
    "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA", "WV", "WI", "WY",
];

/// The scenarios `run` answers, as the query editor lists them under `resources/scenarios`.
pub(super) fn scenarios() -> Value {
    let listed = "random_walk:Random Walk|random_walk_table:Random Walk Table|random_walk_with_error:Random Walk (with error)|\
        csv_content:CSV Content|csv_file:CSV File|csv_metric_values:CSV Metric Values|manual_entry:Manual Entry|\
        logs:Logs|trace:Trace|node_graph:Node Graph|flame_graph:Flame Graph|grafana_api:Grafana API|query_meta:Query Metadata|table_static:Table Static|\
        annotations:Annotations|exemplars:Exemplars|simulation:Simulation|streaming_client:Streaming Client|\
        live:Grafana Live|predictable_pulse:Predictable Pulse|predictable_csv_wave:Predictable CSV Wave|\
        exponential_heatmap_bucket_data:Exponential heatmap bucket data|\
        linear_heatmap_bucket_data:Linear heatmap bucket data|usa:USA generated data|arrow:Load Apache Arrow Data|\
        raw_frame:Raw Frames|variables-query:Variables Query|steps:Steps|slow_query:Slow Query|\
        flaky_query:Flaky Query|server_error_500:Server Error (500)|error_with_source:Error with source|\
        errors_and_notices:Errors and Notices|datapoints_outside_range:Datapoints Outside Range|\
        no_data_points:No Data Points";
    listed
        .split('|')
        .filter_map(|one| one.split_once(':'))
        .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
        .collect()
}

/// Answers one query of the test source.
pub(super) async fn run(query: &Value, range: Range) -> Outcome {
    let scenario = query["scenarioId"].as_str().filter(|id| !id.is_empty());
    match scenario.unwrap_or("random_walk") {
        "no_data_points" => Ok(vec![]),
        "random_walk" => Ok(walks(query, range)),
        "live" => Ok(live(query, range)),
        "streaming_client" => Ok(stream(query, range)),
        "simulation" => simulation(query, range, None),
        "random_walk_with_error" => {
            let mut frames = walks(query, range);
            if let Some(frame) = frames.first_mut() {
                frame.notice = Some("This is an error. It can include URLs http://grafana.com/".into());
            }
            Ok(frames)
        }
        "random_walk_table" => Ok(vec![walk_table(query, range)]),
        "csv_metric_values" => {
            let values = numbers(&text(query, "stringInput"))?;
            Ok(vec![named(query, 0, spread_times(range, values.len()), values)])
        }
        "server_error_500" => {
            let typed = text(query, "stringInput");
            if typed.is_empty() {
                return Err("Test data: internal server error".into());
            }
            let values = numbers(&typed)?;
            Ok(vec![named(query, 0, spread_times(range, values.len()), values)])
        }
        "slow_query" => {
            tokio::time::sleep(wait(&text(query, "stringInput"))?).await;
            Ok(walks(query, range))
        }
        "datapoints_outside_range" => Ok(vec![series(
            query,
            vec![Some(range.from - 3_600_000)],
            vec![Some(10.0)],
        )]),
        "steps" => Ok(vec![steps(query, range)]),
        "manual_entry" => Ok(vec![manual(query)?]),
        "csv_content" => Ok(vec![csv_frame(&text(query, "csvContent"))?]),
        "csv_file" => {
            let name = text(query, "csvFileName");
            let name = if name.is_empty() { FILES[0].0 } else { &name };
            let file = FILES.iter().find(|file| file.0 == name);
            let file = file.ok_or_else(|| format!("Test data has no file '{name}'"))?;
            Ok(vec![csv_frame(file.1)?])
        }
        "predictable_pulse" => Ok(vec![pulse(query, range)]),
        "predictable_csv_wave" => waves(query, range),
        "exponential_heatmap_bucket_data" => Ok(vec![heatmap(range, |i| 1u64 << i)]),
        "linear_heatmap_bucket_data" => Ok(vec![heatmap(range, |i| i as u64 * 10)]),
        "logs" => Ok(vec![logs(query, range)]),
        "node_graph" => node_graph(query),
        "flame_graph" => Ok(vec![flame_graph()]),
        "trace" => Ok(vec![trace(query, range)]),
        "annotations" => Ok(vec![annotations(query, range)]),
        "exemplars" => Ok(vec![exemplars(query, range)]),
        "usa" => Ok(usa(query, range)),
        "arrow" => arrow(&text(query, "stringInput")),
        "raw_frame" => raw_frames(&text(query, "rawFrameContent")),
        "table_static" => Ok(vec![static_table(range)]),
        "variables-query" => {
            let typed = text(query, "stringInput");
            let words = typed.split(',').map(str::trim).filter(|w| !w.is_empty());
            let words: Vec<_> = words.take(MAX_POINTS).map(|w| Some(w.to_owned())).collect();
            Ok(vec![Frame::new(
                "variables",
                vec![
                    Field::new("value", Values::Text(words.clone())),
                    Field::new("text", Values::Text(words)),
                ],
            )])
        }
        "error_with_source" => {
            let source = text(query, "errorSource");
            let source = if source.is_empty() { "plugin" } else { &source };
            Err(format!("This is a test error of the {source}"))
        }
        "errors_and_notices" => {
            let message = text(query, "errorMessage");
            let message = if message.is_empty() {
                "This is a test notice".into()
            } else {
                message
            };
            let mut frames = walks(query, range);
            if let Some(frame) = frames.first_mut() {
                frame.notice = Some(message);
            }
            Ok(frames)
        }
        "flaky_query" => {
            // A wait of about `queryDelay`, up to the given percentage shorter or longer.
            let base = text(query, "queryDelay");
            if !base.is_empty() {
                let by = number(query, "/queryDelayVariability").unwrap_or(0.0) / 100.0;
                let factor = 1.0 + (rand::random::<f64>() * 2.0 - 1.0) * by;
                tokio::time::sleep(wait(&base)?.mul_f64(factor.max(0.0)).min(MAX_WAIT)).await;
            }
            // In percent, as dashboards write it.
            let chance = number(query, "/errorProbability").unwrap_or(50.0);
            if rand::random::<f64>() * 100.0 < chance {
                let message = text(query, "errorMessage");
                let message = if message.is_empty() {
                    "This query fails now and then".into()
                } else {
                    message
                };
                let status = count(query, "/errorStatusCode", 400, 599);
                return Err(format!("{message} (status {status})"));
            }
            Ok(walks(query, range))
        }
        other => Err(format!("Unknown test scenario '{other}'")),
    }
}

fn text(query: &Value, key: &str) -> String {
    query[key].as_str().unwrap_or_default().trim().to_owned()
}

/// A number the editor may have written as text.
fn number(query: &Value, pointer: &str) -> Option<f64> {
    let value = query.pointer(pointer)?;
    let found = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok());
    found.filter(|n| n.is_finite())
}

fn count(query: &Value, pointer: &str, unset: usize, most: usize) -> usize {
    number(query, pointer).map_or(unset, |n| (n.max(0.0) as usize).min(most))
}

fn points(query: &Value) -> usize {
    count(query, "/maxDataPoints", 100, MAX_POINTS).max(1)
}

fn spread_times(range: Range, count: usize) -> Vec<Option<i64>> {
    let steps = count.saturating_sub(1).max(1) as i64;
    let span = range.to - range.from;
    (0..count as i64).map(|i| Some(range.from + span / steps * i)).collect()
}

/// `a=1, b="two"`, with `$seriesIndex` standing for the number of the series.
fn labels(written: &str, index: usize) -> Labels {
    let written = written.trim().trim_start_matches('{').trim_end_matches('}');
    written
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| {
            let value = value
                .trim()
                .trim_matches('"')
                .replace("$seriesIndex", &index.to_string());
            (name.trim().to_owned(), value)
        })
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

fn frame_name(query: &Value, index: usize) -> String {
    let alias = text(query, "alias");
    if !alias.is_empty() {
        return alias.replace("$seriesIndex", &index.to_string());
    }
    let ref_id = query["refId"].as_str().unwrap_or("A");
    match index {
        0 => format!("{ref_id}-series"),
        n => format!("{ref_id}-series{n}"),
    }
}

/// `Time` and `Value` columns in a frame that carries the name of the series.
fn series(query: &Value, times: Vec<Option<i64>>, values: Vec<Option<f64>>) -> Frame {
    let mut value = Field::new("Value", Values::Number(values));
    value.labels = labels(&text(query, "labels"), 0);
    let fields = vec![Field::new("Time", Values::Time(times)), value];
    Frame::new(frame_name(query, 0), fields)
}

/// A walk or typed values: the value column itself is named after the series.
fn named(query: &Value, index: usize, times: Vec<Option<i64>>, values: Vec<Option<f64>>) -> Frame {
    let mut value = Field::new(frame_name(query, index), Values::Number(values));
    value.labels = labels(&text(query, "labels"), index);
    Frame::new("", vec![Field::new("time", Values::Time(times)), value])
}

fn numbers(typed: &str) -> Result<Vec<Option<f64>>, String> {
    typed
        .split(',')
        .take(MAX_POINTS)
        .map(|item| match item.trim() {
            "null" => Ok(None),
            item => item.parse().map(Some).map_err(|_| format!("'{item}' is not a number")),
        })
        .collect()
}

/// One random walk: a start, steps of at most `spread`, noise on top, bounds and gaps.
fn walk(query: &Value, count: usize) -> Vec<Option<f64>> {
    let spread = number(query, "/spread").unwrap_or(1.0);
    let noise = number(query, "/noise").unwrap_or(0.0);
    let low = number(query, "/min");
    let high = number(query, "/max");
    let drop = number(query, "/dropPercent").unwrap_or(0.0) / 100.0;
    let mut level = number(query, "/startValue").unwrap_or_else(|| rand::random::<f64>() * 100.0);
    (0..count)
        .map(|_| {
            level += (rand::random::<f64>() - 0.5) * spread;
            level = low.map_or(level, |low| level.max(low));
            level = high.map_or(level, |high| level.min(high));
            let value = level + (rand::random::<f64>() - 0.5) * noise;
            (rand::random::<f64>() >= drop).then_some(value)
        })
        .collect()
}

fn walks(query: &Value, range: Range) -> Vec<Frame> {
    let count = points(query);
    let many = self::count(query, "/seriesCount", 1, MAX_SERIES).max(1);
    let each = count.min(MAX_POINTS * 2 / many).max(1);
    (0..many)
        .map(|index| named(query, index, spread_times(range, each), walk(query, each)))
        .collect()
}

/// One step further every second through the written list, with a flag for each step.
fn steps(query: &Value, range: Range) -> Frame {
    let written = query["csvContent"].as_str().unwrap_or("a\n,b\nc\n");
    let lines = written.lines().map(str::trim).filter(|l| !l.is_empty());
    let steps: Vec<&str> = lines.take(MAX_COLUMNS).collect();
    let at = (range.to / 1000).rem_euclid(steps.len().max(1) as i64) as usize;
    let alias = text(query, "alias");
    let name = if alias.is_empty() { "step" } else { &alias };
    let current = steps.get(at).map(|s| (*s).to_owned());
    let mut fields = vec![
        Field::new("time", Values::Time(vec![Some(range.to)])),
        Field::new("index", Values::Number(vec![Some(at as f64)])),
        Field::new(name, Values::Text(vec![current])),
    ];
    fields.extend(
        steps
            .iter()
            .enumerate()
            .map(|(i, step)| Field::new(format!("{name}-{step}"), Values::Bool(vec![Some(i <= at)]))),
    );
    Frame::new("", fields)
}

/// The named live channels, as walks with the pace and shape of each.
fn live(query: &Value, range: Range) -> Vec<Frame> {
    let channel = text(query, "channel");
    let step = match channel.as_str() {
        "" => return walks(query, range),
        c if c.contains("20Hz") => 50,
        c if c.contains("flakey") => 400,
        _ => 2000,
    };
    let mut plain = query.clone();
    if channel.contains("flakey") {
        plain["dropPercent"] = json!(20);
    }
    let labeled = channel.contains("labeled");
    if labeled {
        plain["labels"] = json!("hello=world");
    }
    let (times, values) = paced(&plain, range, step);
    let beside = |by: f64| Values::Number(values.iter().map(|v| v.map(|v| v + by)).collect());
    let (low, high) = (beside(-10.0), beside(10.0));
    let mut frame = series(&plain, times, values);
    frame.name = "testdata".into();
    if !labeled {
        frame.fields.extend([Field::new("Min", low), Field::new("Max", high)]);
    }
    vec![frame]
}

/// The newest readings of a walk with one point every `step` milliseconds.
fn paced(query: &Value, range: Range, step: i64) -> (Vec<Option<i64>>, Vec<Option<f64>>) {
    let most = points(query) as i64;
    let from = range.from.max(range.to - step * (most - 1));
    let times: Vec<Option<i64>> = aligned(Range { from, to: range.to }, step).map(Some).collect();
    let values = walk(query, times.len());
    (times, values)
}

/// What a client stream would have sent by now: a signal with bands around it, log lines or a trace.
fn stream(query: &Value, range: Range) -> Vec<Frame> {
    let stream = &query["stream"];
    match stream["type"].as_str().unwrap_or("signal") {
        "logs" => return vec![streamed_lines(query, range)],
        "traces" => return vec![trace(query, range)],
        _ => {}
    }
    // `speed` is the milliseconds between two readings.
    let speed = number(query, "/stream/speed").map_or(250, |ms| ms.max(10.0) as i64);
    let shaped = json!({
        "maxDataPoints": query["maxDataPoints"],
        "labels": query["labels"],
        "alias": query["alias"],
        "refId": query["refId"],
        "spread": stream["spread"],
        "noise": stream["noise"],
    });
    let (times, values) = paced(&shaped, range, speed);
    let bands = count(query, "/stream/bands", 0, 10);
    let noise = number(query, "/stream/noise").unwrap_or(0.0).abs().max(1.0);
    let alias = text(query, "alias");
    let name = if alias.is_empty() { "value" } else { &alias };
    let beside = |by: f64| Values::Number(values.iter().map(|v| v.map(|v| v + by)).collect());
    let mut value = Field::new(name, beside(0.0));
    value.labels = labels(&text(query, "labels"), 0);
    let mut fields = vec![Field::new("time", Values::Time(times)), value];
    for band in 1..=bands {
        let suffix = if bands > 1 { format!(" {band}") } else { String::new() };
        let gap = band as f64 * noise;
        fields.push(Field::new(format!("Min{suffix}"), beside(-gap)));
        fields.push(Field::new(format!("Max{suffix}"), beside(gap)));
    }
    vec![Frame::new("", fields)]
}

fn sim_key(query: &Value) -> (&str, f64) {
    let kind = query["sim"]["key"]["type"].as_str().unwrap_or("flight");
    let rate = number(query, "/sim/key/tick").unwrap_or(1.0).clamp(0.01, 100.0);
    (kind, rate)
}

/// What queries asked to have streamed, by org and channel: the query and when it was first asked.
/// The channel names only the kind and pace, the settings come from here.
static STREAMS: LazyLock<Mutex<Streams>> = LazyLock::new(Mutex::default);
type Streams = HashMap<(i64, String), (Value, i64)>;
const MAX_STREAMS: usize = 200;

/// Names the live channel on the frame of a simulation that asks for `sim.stream`.
pub(super) fn streamed(org_id: i64, uid: &str, query: &Value, range: Range, frames: &mut [Frame]) {
    if query["scenarioId"] != "simulation" || query["sim"]["stream"] != true {
        return;
    }
    let (kind, rate) = sim_key(query);
    let rate = format!("{rate:.2}");
    let rate = rate.trim_end_matches('0').trim_end_matches('.');
    let channel = format!("ds/{uid}/sim/{kind}/{rate}hz");
    let Some(frame) = frames.first_mut() else {
        return;
    };
    frame.channel = Some(channel.clone());
    let mut streams = STREAMS.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (org_id, channel);
    // ponytail: all are forgotten when full, a query that runs again is remembered again.
    if streams.len() >= MAX_STREAMS && !streams.contains_key(&key) {
        streams.clear();
    }
    let since = streams.get(&key).map_or(range.from, |kept| kept.1);
    streams.insert(key, (query.clone(), since));
}

/// The data source and the query of `ds/<uid>/sim/<type>/<pace>hz`.
pub(crate) fn sim_channel(channel: &str) -> Option<(&str, Value)> {
    let (uid, path) = channel.strip_prefix("ds/")?.split_once("/sim/")?;
    let (kind, rate) = path.split_once('/')?;
    let rate: f64 = rate.strip_suffix("hz")?.parse().ok()?;
    let known = matches!(kind, "sine" | "flight" | "tank") && (0.01..=100.0).contains(&rate);
    (known && !uid.contains('/')).then(|| (uid, json!({ "sim": { "key": { "type": kind, "tick": rate } } })))
}

/// The readings of a channel after `after` up to `to`, as a live frame. None when none is due.
pub(crate) fn sim_rows(org_id: i64, channel: &str, after: i64, to: i64) -> Option<Value> {
    let (_, plain) = sim_channel(channel)?;
    let kept = {
        let streams = STREAMS.lock().unwrap_or_else(PoisonError::into_inner);
        streams.get(&(org_id, channel.to_owned())).cloned()
    };
    let (query, since) = kept.unwrap_or((plain, after));
    let range = Range { from: after + 1, to };
    let frame = simulation(&query, range, Some(since)).ok()?.pop()?;
    let due = frame.fields.first().is_some_and(|field| field.values.len() > 0);
    // A live frame belongs to a channel, not to a query.
    due.then(|| frame.to_json(""))
}

/// Simulated signals, `sim.key.tick` readings a second: a sine wave, a circling flight, a tank.
/// `origin` is when the tank began to fill, the start of the range when unset.
fn simulation(query: &Value, range: Range, origin: Option<i64>) -> Outcome {
    let (kind, rate) = sim_key(query);
    let step = (1000.0 / rate) as i64;
    let most = points(query) as i64;
    let from = range.from.max(range.to - step * (most - 1));
    let origin = origin.unwrap_or(from);
    let times: Vec<i64> = aligned(Range { from, to: range.to }, step).collect();
    let config = &query["sim"]["config"];
    let set = |name: &str, unset: f64| {
        let value = &config[name];
        let typed = value.as_f64().or_else(|| value.as_str()?.parse().ok());
        typed.filter(|n: &f64| n.is_finite()).unwrap_or(unset)
    };
    let seconds = |t: i64| t as f64 / 1000.0;
    let turn = std::f64::consts::TAU;
    let column = |name: &str, of: &dyn Fn(i64) -> f64| {
        let values = times.iter().map(|&t| Some(of(t))).collect();
        Field::new(name, Values::Number(values))
    };
    let columns = match kind {
        "sine" => {
            let period = set("period", 10.0).max(0.001);
            let amplitude = set("amplitude", 10.0);
            let (offset, phase, noise) = (set("offset", 0.0), set("phase", 0.0), set("noise", 0.0));
            vec![column("value", &|t| {
                let at = seconds(t) / period + phase;
                offset + amplitude * (at * turn).sin() + noise * (rand::random::<f64>() - 0.5)
            })]
        }
        "flight" => {
            let (lat, lon) = (set("centerLat", 37.83), set("centerLng", -122.42));
            let radius = set("radius", 0.01);
            let period = set("period", 10.0).max(0.001);
            let at = |t: i64| seconds(t) / period * turn;
            vec![
                column("lat", &|t| lat + radius * at(t).sin()),
                column("lng", &|t| lon + radius * at(t).cos()),
                column("heading", &|t| (360.0 - at(t).to_degrees().rem_euclid(360.0)) % 360.0),
                column("altitude", &|_| set("altitude", 350.0)),
            ]
        }
        "tank" => {
            let size = set("tankCapacity", 1000.0).max(1.0);
            let drain = if config["drainOpen"] == true {
                set("drainRate", 0.5)
            } else {
                0.0
            };
            let fill = if config["pumpOn"] == false {
                0.0
            } else {
                set("fillRate", 1.0)
            };
            let level = |t: i64| (size / 2.0 + (fill - drain) * (t - origin) as f64 / 1000.0).clamp(0.0, size);
            vec![
                column("currentVolume", &level),
                column("percentFull", &|t| level(t) / size * 100.0),
            ]
        }
        other => return Err(format!("Unknown simulation '{other}'")),
    };
    let time = Field::new("time", Values::Time(times.iter().copied().map(Some).collect()));
    let fields = std::iter::once(time).chain(columns).collect();
    Ok(vec![Frame::new(kind, fields)])
}

fn walk_table(query: &Value, range: Range) -> Frame {
    let count = points(query);
    let value = walk(query, count);
    let beside = |by: f64| Values::Number(value.iter().map(|v| v.map(|v| v + by)).collect());
    let info = value
        .iter()
        .map(|v| v.map(|v| if v > 50.0 { "up" } else { "down" }.to_owned()));
    Frame::new(
        "table",
        vec![
            Field::new("Time", Values::Time(spread_times(range, count))),
            Field::new("Value", Values::Number(value.clone())),
            Field::new("Min", beside(-2.0)),
            Field::new("Max", beside(2.0)),
            Field::new("Info", Values::Text(info.collect())),
        ],
    )
}

fn wait(typed: &str) -> Result<Duration, String> {
    let typed = if typed.is_empty() { "5s" } else { typed };
    let (amount, unit) = typed.split_at(typed.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(typed.len()));
    let amount: u64 = amount
        .trim()
        .parse()
        .map_err(|_| format!("'{typed}' is not a time such as 5s"))?;
    let wait = match unit {
        "ms" => Duration::from_millis(amount),
        "" | "s" => Duration::from_secs(amount),
        "m" => Duration::from_secs(amount.saturating_mul(60)),
        _ => return Err(format!("'{typed}' is not a time such as 5s")),
    };
    Ok(wait.min(MAX_WAIT))
}

/// `points` as dashboard JSON writes them, `[value, time]`, or the box with `time,value` lines.
fn manual(query: &Value) -> Result<Frame, String> {
    let mut found: Vec<(i64, Option<f64>)> = Vec::new();
    for point in query["points"].as_array().into_iter().flatten().take(MAX_POINTS) {
        if let Some(time) = point[1].as_i64() {
            found.push((time, point[0].as_f64()));
        }
    }
    let typed = text(query, "pointsText");
    for line in typed.lines().map(str::trim).filter(|l| !l.is_empty()).take(MAX_POINTS) {
        let bad = || format!("'{line}' is not a time in milliseconds and a value");
        let (time, value) = line.split_once(',').ok_or_else(bad)?;
        let time = time.trim().parse().map_err(|_| bad())?;
        found.push((time, numbers(value)?.first().copied().flatten()));
    }
    found.sort_by_key(|p| p.0);
    let (times, values) = found.into_iter().map(|(t, v)| (Some(t), v)).unzip();
    Ok(series(query, times, values))
}

/// A column takes the narrowest type all its filled cells have. A header such as `a{foo=bar}`
/// also gives it labels.
fn column(header: &str, cells: &[String], index: usize) -> Field {
    let (name, labels) = labelled(header, index);
    let null = |cell: &str| cell.is_empty() || cell.eq_ignore_ascii_case("null");
    let filled = || cells.iter().filter(|c| !null(c));
    let truth = |cell: &str| match cell.to_ascii_lowercase().as_str() {
        "t" | "true" => Some(true),
        "f" | "false" => Some(false),
        _ => None,
    };
    let time = name.to_ascii_lowercase().contains("time") && filled().all(|c| moment(c).is_some());
    let values = if time {
        Values::Time(cells.iter().map(|c| moment(c)).collect())
    } else if filled().next().is_some() && filled().all(|c| c.parse::<f64>().is_ok()) {
        Values::Number(cells.iter().map(|c| c.parse().ok()).collect())
    } else if filled().next().is_some() && filled().all(|c| truth(c).is_some()) {
        Values::Bool(cells.iter().map(|c| truth(c)).collect())
    } else {
        Values::Text(
            cells
                .iter()
                .map(|c| (!c.eq_ignore_ascii_case("null")).then(|| c.clone()))
                .collect(),
        )
    };
    let mut field = Field::new(name, values);
    field.labels = labels;
    field
}

/// The name and labels of a header. `$seriesIndex` stands for the place of the column.
fn labelled(header: &str, index: usize) -> (&str, Labels) {
    let Some((name, written)) = header.strip_suffix('}').and_then(|h| h.split_once('{')) else {
        return (header, Labels::new());
    };
    let labels: Labels = written
        .split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let value = value.trim().trim_matches('"');
            let value = value.replace("$seriesIndex", &index.to_string());
            Some((key.trim().to_owned(), value))
        })
        .collect();
    match labels.is_empty() {
        true => (header, labels),
        false => (name, labels),
    }
}

/// Milliseconds, or a written date and time.
fn moment(cell: &str) -> Option<i64> {
    cell.parse()
        .ok()
        .or_else(|| Some(chrono::DateTime::parse_from_rfc3339(cell).ok()?.timestamp_millis()))
}

fn csv_frame(content: &str) -> Result<Frame, String> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(content.as_bytes());
    let bad = |error: csv::Error| format!("The CSV cannot be read: {error}");
    let names: Vec<String> = reader.headers().map_err(bad)?.iter().map(str::to_owned).collect();
    if names.len() > MAX_COLUMNS {
        return Err("The CSV has more than 100 columns".into());
    }
    let mut cells = vec![Vec::new(); names.len()];
    for row in reader.records().take(MAX_POINTS) {
        let row = row.map_err(bad)?;
        for (i, column) in cells.iter_mut().enumerate() {
            column.push(row.get(i).unwrap_or_default().to_owned());
        }
    }
    let fields = names
        .iter()
        .zip(&cells)
        .enumerate()
        .map(|(index, (name, cells))| column(name, cells, index))
        .collect();
    Ok(Frame::new("", fields))
}

/// The times of a signal with one reading every `step` milliseconds, aligned so that the same time
/// always has the same value.
fn aligned(range: Range, step: i64) -> impl Iterator<Item = i64> {
    let first = range.from.div_euclid(step) * step;
    let first = if first < range.from { first + step } else { first };
    (0..MAX_POINTS as i64)
        .map(move |i| first + i * step)
        .take_while(move |t| *t <= range.to)
}

fn step_of(query: &Value, pointer: &str, unset: f64) -> i64 {
    let seconds = number(query, pointer).filter(|s| *s > 0.0).unwrap_or(unset);
    ((seconds * 1000.0) as i64).max(1)
}

fn pulse(query: &Value, range: Range) -> Frame {
    let step = step_of(query, "/pulseWave/timeStep", 60.0);
    let on = count(query, "/pulseWave/onCount", 3, MAX_POINTS) as i64;
    let off = count(query, "/pulseWave/offCount", 3, MAX_POINTS) as i64;
    let high = number(query, "/pulseWave/onValue").unwrap_or(2.0);
    let low = number(query, "/pulseWave/offValue").unwrap_or(1.0);
    let cycle = (on + off).max(1);
    let (times, values) = aligned(range, step)
        .map(|t| {
            let value = if t.div_euclid(step).rem_euclid(cycle) < on {
                high
            } else {
                low
            };
            (Some(t), Some(value))
        })
        .unzip();
    series(query, times, values)
}

fn waves(query: &Value, range: Range) -> Outcome {
    let written = query["csvWave"].as_array().cloned().unwrap_or_default();
    let written = if written.is_empty() { vec![json!({})] } else { written };
    written
        .iter()
        .take(MAX_SERIES)
        .enumerate()
        .map(|(index, wave)| {
            let typed = text(wave, "valuesCSV");
            let values = numbers(if typed.is_empty() { "0,0,2,2,1,1" } else { &typed })?;
            let step = step_of(wave, "/timeStep", 60.0);
            let (times, values): (Vec<_>, Vec<_>) = aligned(range, step)
                .map(|t| {
                    let at = t.div_euclid(step).rem_euclid(values.len() as i64) as usize;
                    (Some(t), values[at])
                })
                .unzip();
            let mut value = Field::new("Value", Values::Number(values));
            value.labels = labels(&text(wave, "labels"), index);
            let name = text(wave, "name");
            let name = if name.is_empty() {
                frame_name(query, index)
            } else {
                name
            };
            Ok(Frame::new(name, vec![Field::new("Time", Values::Time(times)), value]))
        })
        .collect()
}

/// Ten buckets per time, each field named after the upper bound of its bucket.
fn heatmap(range: Range, bound: fn(u32) -> u64) -> Frame {
    let times = spread_times(range, 50);
    // The same range always draws the same picture.
    let buckets = (0..10).map(|i| {
        let mut pick = picker(range.from as u64 ^ u64::from(i));
        let values = times.iter().map(|_| Some(pick(100) as f64));
        Field::new(bound(i).to_string(), Values::Number(values.collect()))
    });
    let mut fields: Vec<Field> = buckets.collect();
    fields.insert(0, Field::new("time", Values::Time(times)));
    Frame::new("data", fields)
}

const LEVELS: [&str; 6] = ["info", "info", "info", "debug", "warning", "error"];
const MESSAGES: [&str; 6] = [
    "request finished path=/api/orders status=200",
    "user signed in method=password",
    "payment captured provider=card",
    "cache miss key=catalogue",
    "slow query took=1.8s table=orders",
    "upstream refused the connection service=mailer",
];

fn message(i: usize) -> String {
    let kind = i % LEVELS.len();
    format!("level={} {}", LEVELS[kind], MESSAGES[kind])
}

/// Lines as a client stream sends them.
fn streamed_lines(query: &Value, range: Range) -> Frame {
    let count = count(query, "/lines", 10, MAX_POINTS);
    let line = Field::new("line", Values::Text((0..count).map(|i| Some(message(i))).collect()));
    let time = Field::new("time", Values::Time(spread_times(range, count)));
    Frame::new("", vec![line, time])
}

/// Lines in a fixed order, newest last, so a picture of them is the same each time.
fn logs(query: &Value, range: Range) -> Frame {
    let count = count(query, "/lines", 10, MAX_POINTS);
    let level = query["levelColumn"] == true;
    let written = labels(&text(query, "labels"), 0);
    let rows = (0..count).map(|i| {
        let mut of = json!(written);
        of["container_id"] = json!("f36a9eaa6d34");
        of["hostname"] = json!(format!("srv-00{}", i % 2 + 1));
        let mut types = json!({ "container_id": "Indexed label", "hostname": "Parsed field" });
        if level {
            of["level"] = json!(LEVELS[i % LEVELS.len()]);
            types["level"] = json!("Metadata");
        }
        (of, types)
    });
    let (of, types): (Vec<Value>, Vec<Value>) = rows.unzip();
    let ids = (0..count).map(|i| Some(format!("{}_{i}", range.to)));
    let fields = vec![
        Field::new("labels", Values::Json(of)),
        Field::new("timestamp", Values::Time(spread_times(range, count))),
        Field::new("body", Values::Text((0..count).map(|i| Some(message(i))).collect())),
        Field::new("id", Values::Text(ids.collect())),
        Field::new("labelTypes", Values::Json(types)),
    ];
    let mut frame = Frame::new("", fields);
    frame.logs = true;
    frame
}

fn words<'a>(values: impl IntoIterator<Item = &'a str>) -> Values {
    Values::Text(values.into_iter().map(|v| Some(v.to_owned())).collect())
}

const SERVICES: [&str; 8] = [
    "gateway", "shop", "search", "orders", "payments", "mailer", "database", "cache",
];
/// (caller, callee, requests per second)
const CALLS: [(usize, usize, u32); 9] = [
    (0, 1, 320),
    (0, 2, 140),
    (1, 3, 96),
    (1, 7, 210),
    (2, 7, 130),
    (3, 4, 42),
    (3, 6, 96),
    (3, 5, 38),
    (4, 6, 42),
];

/// A repeatable stream of numbers below `below`, so that one seed always draws one graph.
fn picker(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(2_862_933_555_777_941_757).wrapping_add(3_037_000_493);
    move |below| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (state >> 33) as usize % below.max(1)
    }
}

const MAX_NODES: usize = 100;

fn node_graph(query: &Value) -> Result<Vec<Frame>, String> {
    let kind = query["nodes"]["type"].as_str().filter(|v| !v.is_empty());
    let seed = number(query, "/nodes/seed").unwrap_or(1.0) as u64;
    let mut pick = picker(seed);
    let fixed: Vec<(usize, usize)> = CALLS.iter().map(|c| (c.0, c.1)).collect();
    let (shown, calls) = match kind {
        None | Some("response_small") | Some("feature_showcase") => {
            let shown = count(query, "/nodes/count", SERVICES.len(), SERVICES.len()).max(1);
            (shown, fixed)
        }
        Some(kind @ ("random" | "random edges" | "response_medium")) => {
            let unset = if kind == "response_medium" { 30 } else { 10 };
            let shown = count(query, "/nodes/count", unset, MAX_NODES).max(1);
            // A tree, so that every node is reached, and for "random edges" links that may close a loop.
            let mut calls: Vec<(usize, usize)> = (1..shown).map(|i| (pick(i), i)).collect();
            if kind == "random edges" {
                calls.extend((0..shown / 2).map(|_| (pick(shown), pick(shown))));
                calls.retain(|c| c.0 != c.1);
                calls.sort_unstable();
                calls.dedup();
            }
            (shown, calls)
        }
        Some(other) => return Err(format!("Unknown node graph '{other}'")),
    };
    let ids: Vec<String> = (0..shown)
        .map(|i| {
            SERVICES
                .get(i)
                .map_or_else(|| format!("service-{}", i + 1), |s| (*s).to_owned())
        })
        .collect();
    let calls: Vec<_> = calls.iter().filter(|c| c.0 < shown && c.1 < shown).collect();
    let failing = |i: usize| if i % 4 == 0 { 0.08 } else { 0.01 };
    let share = |of: fn(f64) -> f64| Values::Number((0..shown).map(|i| Some(of(failing(i)))).collect());
    let mut nodes = vec![
        Field::new("id", words(ids.iter().map(String::as_str))),
        Field::new("title", words(ids.iter().map(String::as_str))),
        Field::new(
            "mainstat",
            Values::Number((0..shown).map(|i| Some((12 + i * 7) as f64)).collect()),
        ),
        Field::new("arc__ok", share(|f| 1.0 - f)),
        Field::new("arc__failed", share(|f| f)),
    ];
    if kind == Some("feature_showcase") {
        nodes.push(Field::new("subtitle", words(ids.iter().map(|_| "service"))));
        nodes.push(Field::new(
            "secondarystat",
            Values::Number((0..shown).map(|i| Some((100 - i * 3) as f64)).collect()),
        ));
    }
    let names: Vec<String> = calls.iter().map(|c| format!("{}-{}", ids[c.0], ids[c.1])).collect();
    let edges = Frame::new(
        "edges",
        vec![
            Field::new("id", words(names.iter().map(String::as_str))),
            Field::new("source", words(calls.iter().map(|c| ids[c.0].as_str()))),
            Field::new("target", words(calls.iter().map(|c| ids[c.1].as_str()))),
            Field::new(
                "mainstat",
                Values::Number(calls.iter().map(|c| Some((40 + c.1 * 9) as f64)).collect()),
            ),
        ],
    );
    Ok(vec![Frame::new("nodes", nodes), edges])
}

/// (level, total, self, function), callers before what they call.
const FLAMES: [(u32, f64, f64, &str); 10] = [
    (0, 1000.0, 0.0, "total"),
    (1, 700.0, 20.0, "handle_request"),
    (2, 430.0, 60.0, "load_orders"),
    (3, 370.0, 370.0, "query_database"),
    (2, 250.0, 40.0, "render_page"),
    (3, 130.0, 130.0, "format_prices"),
    (3, 80.0, 80.0, "escape_text"),
    (1, 300.0, 30.0, "background_jobs"),
    (2, 180.0, 180.0, "send_mail"),
    (2, 90.0, 90.0, "collect_metrics"),
];

fn flame_graph() -> Frame {
    let column = |of: fn(&(u32, f64, f64, &str)) -> f64| Values::Number(FLAMES.iter().map(|f| Some(of(f))).collect());
    Frame::new(
        "response",
        vec![
            Field::new("level", column(|f| f64::from(f.0))),
            Field::new("value", column(|f| f.1)),
            Field::new("self", column(|f| f.2)),
            Field::new("label", words(FLAMES.iter().map(|f| f.3))),
        ],
    )
}

/// (parent, service, operation, start and length as shares of the trace)
const SPANS: [(usize, &str, &str, f64, f64); 8] = [
    (0, "gateway", "GET /checkout", 0.0, 1.0),
    (0, "shop", "render checkout", 0.02, 0.95),
    (1, "orders", "load cart", 0.05, 0.3),
    (2, "database", "SELECT cart", 0.07, 0.22),
    (1, "payments", "authorise card", 0.38, 0.5),
    (4, "database", "INSERT payment", 0.72, 0.1),
    (1, "mailer", "queue receipt", 0.9, 0.05),
    (1, "cache", "store session", 0.96, 0.01),
];

fn trace(query: &Value, range: Range) -> Frame {
    let count = count(query, "/spanCount", SPANS.len(), 1000).max(1);
    let length = 840.0;
    let start = (range.to - 60_000) as f64;
    // Past the written spans, database reads repeat under the first order span.
    let span = |i: usize| SPANS.get(i).copied().unwrap_or(SPANS[3]);
    let id = |i: usize| format!("{:016x}", i + 1);
    let text = |of: &dyn Fn(usize) -> String| Values::Text((0..count).map(|i| Some(of(i))).collect());
    let amount = |of: &dyn Fn(usize) -> f64| Values::Number((0..count).map(|i| Some(of(i))).collect());
    Frame::new(
        "trace",
        vec![
            Field::new("traceID", text(&|_| "7f3a9c2e51d84b06a1c4e8f2b9d05a17".into())),
            Field::new("spanID", text(&id)),
            Field::new(
                "parentSpanID",
                text(&|i| if i == 0 { String::new() } else { id(span(i).0) }),
            ),
            Field::new("serviceName", text(&|i| span(i).1.into())),
            Field::new("operationName", text(&|i| span(i).2.into())),
            Field::new("startTime", amount(&|i| start + span(i).3 * length)),
            Field::new("duration", amount(&|i| span(i).4 * length)),
        ],
    )
}

fn annotations(query: &Value, range: Range) -> Frame {
    let count = count(query, "/lines", 4, 100);
    let times = spread_times(range, count);
    let titles = (0..count).map(|i| Some(format!("Deploy {}", i + 1)));
    Frame::new(
        "annotations",
        vec![
            Field::new("time", Values::Time(times)),
            Field::new("title", Values::Text(titles.collect())),
            Field::new("tags", words((0..count).map(|_| "deploy"))),
        ],
    )
}

fn exemplars(query: &Value, range: Range) -> Frame {
    let count = count(query, "/exemplarCount", 20, 100);
    let mut pick = picker(range.from as u64);
    let values = (0..count).map(|_| Some(pick(100_000) as f64 / 1000.0));
    let ids = (0..count).map(|i| Some(format!("{:032x}", i + 1)));
    let mut frame = Frame::new(
        "exemplar",
        vec![
            Field::new("Time", Values::Time(spread_times(range, count))),
            Field::new("Value", Values::Number(values.collect())),
            Field::new("traceID", Values::Text(ids.collect())),
        ],
    );
    // One column for each named label, with made-up values of the asked length.
    for wanted in query["exemplarLabels"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_COLUMNS)
    {
        let Some(name) = wanted.as_str().or_else(|| wanted["name"].as_str()) else {
            continue;
        };
        let length = wanted["length"].as_u64().unwrap_or(16).clamp(1, 64) as usize;
        let cells = (0..count).map(|i| Some(format!("{:0length$x}", i + 1)));
        let field = Field::new(name, Values::Text(cells.collect()));
        frame.fields.retain(|f| f.name != name);
        frame.fields.push(field);
    }
    frame.exemplar = true;
    frame
}

fn listed(value: &Value) -> Vec<String> {
    let list = value.as_array().into_iter().flatten().filter_map(Value::as_str);
    list.filter(|v| !v.is_empty()).map(str::to_owned).collect()
}

fn usa(query: &Value, range: Range) -> Vec<Frame> {
    let mut states = listed(&query["usa"]["states"]);
    if states.is_empty() {
        states = STATES.iter().map(|s| (*s).to_owned()).collect();
    }
    let mut measures = listed(&query["usa"]["fields"]);
    if measures.is_empty() {
        measures = vec!["foo".into(), "bar".into(), "baz".into()];
    }
    let period = wait_seconds(query["usa"]["period"].as_str().unwrap_or_default()).unwrap_or(600);
    let all = states.len() * measures.len();
    let most = (MAX_POINTS / all.max(1)).max(1);
    let times: Vec<Option<i64>> = aligned(range, period.saturating_mul(1000).max(1000))
        .take(most)
        .map(Some)
        .collect();
    let mode = query["usa"]["mode"].as_str().unwrap_or_default();
    let last = |measure: &str| {
        let values = states.iter().map(|_| walk(query, 1)[0]);
        Field::new(measure.to_owned(), Values::Number(values.collect()))
    };
    match mode {
        "values-as-fields" | "values-as-labeled-fields" => {
            return measures
                .iter()
                .map(|measure| {
                    let fields = states.iter().map(|state| {
                        let mut value = Field::new(state.clone(), Values::Number(walk(query, 1)));
                        if mode == "values-as-labeled-fields" {
                            value.name.clear();
                            value.labels.insert("state".into(), state.clone());
                        }
                        value
                    });
                    Frame::new(measure.clone(), fields.collect())
                })
                .collect();
        }
        // Without a mode the answer stays one series for each state, ready to chart.
        "values-as-rows" => {
            let mut fields = vec![Field::new("state", words(states.iter().map(String::as_str)))];
            fields.extend(measures.iter().map(|measure| last(measure)));
            return vec![Frame::new("", fields)];
        }
        _ => {}
    }
    let mut frames = Vec::new();
    for measure in &measures {
        for state in &states {
            if frames.len() == MAX_SERIES * 3 {
                return frames;
            }
            let mut value = Field::new("Value", Values::Number(walk(query, times.len())));
            value.labels.insert("state".into(), state.clone());
            let time = Field::new("Time", Values::Time(times.clone()));
            frames.push(Frame::new(measure.clone(), vec![time, value]));
        }
    }
    if mode == "timeseries-wide" && !frames.is_empty() {
        let mut fields = vec![frames[0].fields[0].clone()];
        fields.extend(frames.into_iter().map(|mut frame| {
            let mut value = frame.fields.swap_remove(1);
            value.name = frame.name;
            value
        }));
        return vec![Frame::new("", fields)];
    }
    frames
}

/// `90s`, `10m`, `2h` as seconds.
fn wait_seconds(typed: &str) -> Option<i64> {
    let unit = typed.chars().last()?;
    let amount: i64 = typed[..typed.len() - unit.len_utf8()].parse().ok()?;
    let by = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return None,
    };
    amount.checked_mul(by).filter(|s| *s > 0)
}

/// Frames kept inside a query, as the query API or a dashboard snapshot writes them.
pub(super) fn snapshot(stored: &Value) -> Outcome {
    let all = stored.as_array().ok_or("The query holds no snapshot")?;
    let written: Vec<Value> = all
        .iter()
        .map(|frame| match frame["schema"].is_object() {
            true => frame.clone(),
            false => {
                let fields = frame["fields"].as_array().map_or(&[][..], Vec::as_slice);
                json!({
                    "schema": { "name": frame["name"], "fields": fields },
                    "data": { "values": fields.iter().map(|f| f["values"].clone()).collect::<Vec<_>>() },
                })
            }
        })
        .collect();
    raw_frames(&Value::Array(written).to_string())
}

/// Frames as the query API writes them.
/// The table of an Arrow stream or file typed as base64.
fn arrow(typed: &str) -> Outcome {
    let bytes = STANDARD
        .decode(typed.split_whitespace().collect::<String>())
        .map_err(|_| "The Arrow data is not base64")?;
    let fields = super::arrow::Reader::default().read_all(&bytes, MAX_POINTS)?;
    Ok(vec![Frame::new("arrow", fields)])
}

fn raw_frames(content: &str) -> Outcome {
    let parsed: Value = serde_json::from_str(content).map_err(|_| "The frames are not valid JSON")?;
    let list = parsed.as_array().cloned().unwrap_or_else(|| vec![parsed]);
    list.iter()
        .take(MAX_SERIES)
        .map(|frame| {
            let fields = frame["schema"]["fields"]
                .as_array()
                .ok_or("A frame has no schema.fields")?;
            let fields = fields.iter().take(MAX_COLUMNS).enumerate().map(|(i, field)| {
                let cells = frame["data"]["values"][i].as_array().map_or(&[][..], Vec::as_slice);
                let cells = &cells[..cells.len().min(MAX_POINTS)];
                let values = match field["type"].as_str() {
                    Some("time") => Values::Time(cells.iter().map(Value::as_i64).collect()),
                    Some("number") => Values::Number(cells.iter().map(Value::as_f64).collect()),
                    Some("boolean") => Values::Bool(cells.iter().map(Value::as_bool).collect()),
                    _ => Values::Text(cells.iter().map(|c| c.as_str().map(str::to_owned)).collect()),
                };
                let mut found = Field::new(field["name"].as_str().unwrap_or_default(), values);
                found.labels = serde_json::from_value(field["labels"].clone()).unwrap_or_default();
                found
            });
            let name = frame["schema"]["name"].as_str().unwrap_or_default();
            Ok(Frame::new(name, fields.collect()))
        })
        .collect()
}

fn static_table(range: Range) -> Frame {
    let count = 10;
    Frame::new(
        "table",
        vec![
            Field::new("Time", Values::Time(spread_times(range, count))),
            Field::new("Message", words((0..count).map(|_| "This is a message"))),
            Field::new("Description", words((0..count).map(|_| "Description"))),
            Field::new("Value", Values::Number(vec![Some(23.1); count])),
        ],
    )
}

#[cfg(test)]
#[path = "testdata_tests.rs"]
mod tests;
