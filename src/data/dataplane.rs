//! The wire form of Loki, Prometheus and Graphite answers, as the query editors of the frontend read them:
//! the query that ran, display names, steps, and log lines as one table. Zenith keeps its own shape
//! inside, only the query API answers with this one, so nothing that reads frames has to change.

use std::collections::HashMap;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{http, query::Range};
use crate::frame::{Frame, Labels, Values};

/// The level a stream says it has.
const SEVERITY: [&str; 3] = ["level", "detected_level", "severity"];

/// The wire form of a frame, `None` when it is not a frame of log lines.
pub(super) fn logs(frame: &Frame, ref_id: &str) -> Option<Value> {
    let (time, line) = match frame.fields.as_slice() {
        [time, line] => (time, line),
        // The id below holds the time, so the column with the time in full is left out.
        [time, line, exact] if exact.name == "tsNs" => (time, line),
        _ => return None,
    };
    let (Values::Time(times), Values::Text(lines)) = (&time.values, &line.values) else {
        return None;
    };
    let labels = json!(line.labels).to_string();
    let severity = SEVERITY.iter().find_map(|name| line.labels.get(*name));
    // The same line of the same stream keeps its id from one query to the next.
    let ids: Vec<String> = times
        .iter()
        .zip(lines)
        .enumerate()
        .map(|(i, (time, body))| {
            let mut hash = Sha256::new();
            hash.update(&labels);
            hash.update(body.as_deref().unwrap_or_default());
            let time = time.unwrap_or_default();
            // Twins at one instant are told apart by their place.
            let twins = (0..i)
                .rev()
                .take_while(|j| times[*j] == Some(time))
                .filter(|j| lines[*j] == *body)
                .count();
            format!("{time}_{}_{twins}", &hex::encode(hash.finalize())[..16])
        })
        .collect();
    let column = |name: &str, kind: &str| json!({ "name": name, "type": kind, "labels": {} });
    let each = |value: Value| vec![value; times.len()];
    Some(json!({
        "schema": {
            "refId": ref_id,
            "name": frame.name,
            "meta": { "type": "log-lines" },
            "fields": [
                column("timestamp", "time"),
                column("body", "string"),
                column("severity", "string"),
                column("id", "string"),
                column("labels", "other"),
            ],
        },
        "data": { "values": [times, lines, each(json!(severity)), ids, each(json!(line.labels))] },
    }))
}

/// What the answer of one Loki or Prometheus query says about the query itself.
pub(super) struct Shape {
    loki: bool,
    graphite: bool,
    /// Loki log lines in the "log lines" form (`jsonData.logsDataplane`).
    dataplane: bool,
    query: Value,
    expr: String,
    step: i64,
}

impl Shape {
    pub(super) fn new(kind: &str, json_data: &Value, query: &Value, range: Range) -> Self {
        let loki = kind == "loki";
        let step = match loki {
            true => http::loki_step(query, range),
            false => http::prometheus_step(query, range),
        };
        let written = query["expr"].as_str().unwrap_or_default();
        Self {
            loki,
            graphite: kind == "graphite",
            dataplane: loki && json_data["logsDataplane"] == true,
            query: query.clone(),
            expr: http::interpolate(json_data, written, step, range),
            step,
        }
    }

    fn instant(&self) -> bool {
        match self.loki {
            true => self.query["queryType"] == "instant",
            false => self.query["instant"] == true && self.query["range"] != true,
        }
    }

    /// The frames of this query as `/api/ds/query` answers them.
    pub(super) fn frames(&self, frames: &[Frame], ref_id: &str) -> Vec<Value> {
        if self.graphite {
            return frames.iter().map(|frame| graphite(frame, ref_id)).collect();
        }
        let lines = |f: &Frame| f.fields.get(2).is_some_and(|field| field.name == "tsNs");
        let logs =
            self.loki && frames.iter().all(lines) && (!frames.is_empty() || self.expr.trim_start().starts_with('{'));
        let mut out = match logs {
            true if !self.dataplane => vec![self.log_table(frames, ref_id)],
            true => frames
                .iter()
                .map(|frame| self::logs(frame, ref_id).unwrap_or_else(|| frame.to_json(ref_id)))
                .collect(),
            false => frames.iter().map(|frame| self.series(frame, ref_id)).collect(),
        };
        // The frontend reads the executed query of every answer, so there is always a frame.
        if out.is_empty() {
            out.push(json!({ "schema": { "refId": ref_id, "name": "", "fields": [] }, "data": { "values": [] } }));
        }
        let executed = match logs || self.instant() {
            true => format!("Expr: {}", self.expr),
            false => format!("Expr: {}\nStep: {}", self.expr, go_duration(self.step)),
        };
        for frame in &mut out {
            frame["schema"]["meta"]["executedQueryString"] = json!(executed);
        }
        out
    }

    /// One series, table or exemplar frame.
    fn series(&self, frame: &Frame, ref_id: &str) -> Value {
        let mut out = frame.to_json(ref_id);
        entities(frame, &mut out);
        if frame.exemplar {
            return out;
        }
        let format = self.query["format"].as_str().filter(|_| !self.loki);
        if format == Some("table") {
            // One column per label and the value last, which the frontend reads as a long frame.
            out["schema"]["meta"]["type"] = json!("numeric-long");
            return out;
        }
        let [time, value] = frame.fields.as_slice() else {
            return out;
        };
        if !matches!((&time.values, &value.values), (Values::Time(_), Values::Number(_))) {
            return out;
        }
        let meta = &mut out["schema"]["meta"];
        meta["type"] = json!(if self.instant() {
            "numeric-multi"
        } else {
            "timeseries-multi"
        });
        if !self.loki {
            meta["custom"]["resultType"] = json!(if self.instant() { "vector" } else { "matrix" });
            meta["custom"]["calculatedMinStep"] = json!(self.step * 1000);
        }
        // The counts stay as they are, the frontend takes the bounds apart.
        if format == Some("heatmap") {
            out["schema"]["meta"]["preferredVisualisationType"] = json!("heatmap");
        }
        if !self.instant() {
            out["schema"]["fields"][0]["config"]["interval"] = json!(self.step * 1000);
        }
        let display = match self.loki {
            true => Some(frame.name.clone()),
            false => display_name(
                self.query["legendFormat"].as_str().unwrap_or_default(),
                &value.labels,
                &self.expr,
            ),
        };
        if let Some(display) = display {
            out["schema"]["fields"][1]["config"]["displayNameFromDS"] = json!(display);
        }
        if !self.loki {
            if let Some(metric) = value.labels.get("__name__") {
                out["schema"]["fields"][1]["name"] = json!(metric);
            }
            // Upstream's frames have no name, the frontend names heatmap rows after their bound.
            if let Some(schema) = out["schema"].as_object_mut() {
                schema.remove("name");
            }
        }
        out
    }

    /// The lines of all streams as one table: labels, time, line, exact time and id.
    fn log_table(&self, frames: &[Frame], ref_id: &str) -> Value {
        let (mut labels, mut times, mut lines, mut exact, mut types, mut ids) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut twins: HashMap<String, usize> = HashMap::new();
        let (mut typed, mut read) = (false, None);
        for frame in frames {
            let [time, line, nanos, rest @ ..] = frame.fields.as_slice() else {
                continue;
            };
            let (Values::Time(at), Values::Text(text), Values::Text(full)) =
                (&time.values, &line.values, &nanos.values)
            else {
                continue;
            };
            let stream = json!(line.labels);
            // With categorized labels a line brings its metadata and parsed fields along.
            let mut cells = None;
            if let Some(field) = rest.first()
                && let Values::Text(found) = &field.values
            {
                typed = true;
                read = read.or_else(|| field.labels.get("bytesRead")?.parse::<u64>().ok());
                cells = Some(found);
            }
            for (row, ((time, text), full)) in at.iter().zip(text).zip(full).enumerate() {
                let cell = cells.and_then(|cells| cells.get(row)?.as_deref());
                let (own, kinds) = categorized(&stream, cell);
                let mut hash = Sha256::new();
                hash.update(text.as_deref().unwrap_or_default());
                hash.update("_");
                hash.update(own.to_string());
                let full = full.as_deref().unwrap_or_default();
                let id = format!("{full}_{}", &hex::encode(hash.finalize())[..8]);
                let seen = twins.entry(id.clone()).or_default();
                ids.push(if *seen == 0 { id } else { format!("{id}_{seen}") });
                *seen += 1;
                labels.push(own);
                types.push(kinds);
                times.push(*time);
                lines.push(text.clone());
                exact.push(full.to_owned());
            }
        }
        let json_column =
            |name: &str| json!({ "name": name, "type": "other", "typeInfo": { "frame": "json.RawMessage" } });
        let mut fields = vec![
            json_column("labels"),
            json!({ "name": "Time", "type": "time" }),
            json!({ "name": "Line", "type": "string" }),
            json!({ "name": "tsNs", "type": "string" }),
        ];
        let mut values = vec![json!(labels), json!(times), json!(lines), json!(exact)];
        if typed {
            let mut column = json_column("labelTypes");
            column["config"] = json!({ "custom": { "hidden": true } });
            fields.push(column);
            values.push(json!(types));
        }
        fields.push(json!({ "name": "id", "type": "string" }));
        values.push(json!(ids));
        let mut meta = json!({ "custom": { "frameType": "LabeledTimeValues" } });
        if let Some(read) = read {
            meta["stats"] =
                json!([{ "displayName": "Summary: total bytes processed", "unit": "decbytes", "value": read }]);
        }
        if let Some(text) = frames.iter().find_map(|frame| frame.notice.as_ref()) {
            meta["notices"] = json!([{ "severity": "warning", "text": text }]);
        }
        json!({ "schema": { "refId": ref_id, "name": "", "meta": meta, "fields": fields }, "data": { "values": values } })
    }
}

/// A line's labels with what Loki sent along, and where each came from: indexed (`I`), structured
/// metadata (`S`) or parsed by the query (`P`).
fn categorized(stream: &Value, cell: Option<&str>) -> (Value, Value) {
    let mut labels = stream.as_object().cloned().unwrap_or_default();
    let mut kinds: serde_json::Map<String, Value> = labels.keys().map(|k| (k.clone(), json!("I"))).collect();
    let sent: Value = cell
        .and_then(|cell| serde_json::from_str(cell).ok())
        .unwrap_or_default();
    for (part, kind) in [("structuredMetadata", "S"), ("parsed", "P")] {
        for (key, value) in sent[part].as_object().into_iter().flatten() {
            labels.insert(key.clone(), value.clone());
            kinds.insert(key.clone(), json!(kind));
        }
    }
    (labels.into(), kinds.into())
}

/// A Graphite series: `time` and `value`, shown under the target.
fn graphite(frame: &Frame, ref_id: &str) -> Value {
    let mut out = frame.to_json(ref_id);
    // Event frames keep their own columns.
    if !matches!(frame.fields.as_slice(), [time, value] if time.name == "Time" && value.name == "Value") {
        return out;
    }
    out["schema"]["name"] = json!("");
    out["schema"]["meta"]["type"] = json!("timeseries-multi");
    out["schema"]["fields"][0]["name"] = json!("time");
    out["schema"]["fields"][1]["name"] = json!("value");
    out["schema"]["fields"][1]["config"]["displayNameFromDS"] = json!(frame.name);
    out
}

/// JSON has no NaN or infinity, so they travel as null and `entities` says which rows were which.
fn entities(frame: &Frame, out: &mut Value) {
    let found: Vec<Value> = frame
        .fields
        .iter()
        .map(|field| {
            let Values::Number(cells) = &field.values else {
                return Value::Null;
            };
            let mut rows = serde_json::Map::new();
            for (row, number) in cells.iter().enumerate() {
                let name = match number {
                    Some(n) if n.is_nan() => "NaN",
                    Some(n) if *n == f64::INFINITY => "Inf",
                    Some(n) if *n == f64::NEG_INFINITY => "NegInf",
                    _ => continue,
                };
                if let Some(list) = rows.entry(name).or_insert_with(|| json!([])).as_array_mut() {
                    list.push(row.into());
                }
            }
            if rows.is_empty() { Value::Null } else { rows.into() }
        })
        .collect();
    if found.iter().any(|field| !field.is_null()) {
        out["data"]["entities"] = json!(found);
    }
}

/// The name a Prometheus series is shown under, `None` to leave it to the frontend.
fn display_name(legend: &str, labels: &Labels, expr: &str) -> Option<String> {
    let name = match legend {
        "__auto" if !labels.is_empty() => String::new(),
        "" | "__auto" => {
            let metric = labels.get("__name__").cloned().unwrap_or_default();
            match labels.keys().any(|key| key != "__name__") {
                true => format!("{metric}{}", http::label_text(labels)),
                false if metric.is_empty() => "{}".to_owned(),
                false => metric,
            }
        }
        _ => http::series_name(legend, labels),
    };
    match name.as_str() {
        "" => None,
        "{}" => Some(expr.to_owned()),
        _ => Some(name),
    }
}

/// Seconds as Go writes a duration: `15s`, `1m0s`, `1h0m0s`.
fn go_duration(secs: i64) -> String {
    let (hours, minutes, secs) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (hours, minutes) {
        (0, 0) => format!("{secs}s"),
        (0, _) => format!("{minutes}m{secs}s"),
        _ => format!("{hours}h{minutes}m{secs}s"),
    }
}
