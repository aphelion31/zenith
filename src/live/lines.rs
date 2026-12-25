//! Line protocol pushed to a stream, as one data frame per measurement, the way live panels read
//! it: a `labels` and a `time` column, then one column per field. `wide` keeps one row per
//! measurement and time, with the tags on each field.
//! Dependencies: none. Main function: frames. Side effects: None.

use std::collections::BTreeMap;

use serde_json::{Value, json};

struct Metric {
    name: String,
    tags: BTreeMap<String, String>,
    fields: BTreeMap<String, Value>,
    time: i64,
}

/// Splits at every `at` that is neither escaped nor inside quotes, keeping both as written.
fn split(text: &str, at: char) -> Vec<&str> {
    let (mut parts, mut start, mut quoted, mut escaped) = (Vec::new(), 0, false, false);
    let mut value = false;
    for (place, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            // Only a quote that opens or closes a field value holds separators together.
            '"' if quoted || value => quoted = !quoted,
            c if c == at && !quoted => {
                parts.push(&text[start..place]);
                start = place + c.len_utf8();
            }
            _ => {}
        }
        value = c == '=' && !escaped;
    }
    parts.push(&text[start..]);
    parts
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next) if c == '\\' && matches!(next, ',' | '=' | ' ' | '"' | '\\') => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

fn pair(text: &str) -> Option<(String, &str)> {
    let name = split(text, '=')[0];
    let value = text.get(name.len() + 1..)?;
    (!name.is_empty() && !value.is_empty()).then(|| (unescape(name), value))
}

fn value(text: &str) -> Option<Value> {
    if let Some(quoted) = text.strip_prefix('"') {
        return quoted.strip_suffix('"').map(|inner| unescape(inner).into());
    }
    match text {
        "t" | "T" | "true" | "True" | "TRUE" => Some(true.into()),
        "f" | "F" | "false" | "False" | "FALSE" => Some(false.into()),
        // Every number is a float, so that a column keeps its type.
        _ => text
            .strip_suffix(['i', 'u'])
            .unwrap_or(text)
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(Value::from),
    }
}

/// One line: `name,tag=a field=1,other="b" 1700000000000000000`. None when it is not that.
fn metric(line: &str, now: i64) -> Option<Metric> {
    let mut parts = split(line, ' ').into_iter().filter(|part| !part.is_empty());
    let (head, body, time) = (parts.next()?, parts.next()?, parts.next());
    if parts.next().is_some() {
        return None;
    }
    let mut head = split(head, ',').into_iter();
    let name = unescape(head.next()?);
    let tags = head
        .map(|tag| pair(tag).map(|(name, tag)| (name, unescape(tag))))
        .collect::<Option<_>>()?;
    let fields = split(body, ',')
        .into_iter()
        .map(|field| pair(field).and_then(|(name, text)| Some((name, value(text)?))))
        .collect::<Option<_>>()?;
    let time = match time {
        Some(nanos) => nanos.parse::<i64>().ok()? / 1_000_000,
        None => now,
    };
    Some(Metric {
        name,
        tags,
        fields,
        time,
    })
}

struct Column {
    name: String,
    kind: &'static str,
    labels: Option<BTreeMap<String, String>>,
    values: Vec<Value>,
}

impl Column {
    fn new(name: &str, first: &Value, rows: usize) -> Self {
        let kind = match first {
            Value::Bool(_) => "boolean",
            Value::String(text) if text != "NaN" => "string",
            _ => "number",
        };
        Self {
            name: name.to_owned(),
            kind,
            labels: None,
            values: vec![Value::Null; rows],
        }
    }

    /// A value of another type than the column holds is left empty, unless the column is text.
    fn put(&mut self, value: &Value) {
        self.values.push(match (self.kind, value) {
            ("number", Value::Number(_)) | ("boolean", Value::Bool(_)) | ("string", Value::String(_)) => value.clone(),
            ("string", other) => other.to_string().into(),
            _ => Value::Null,
        });
    }

    fn schema(&self) -> Value {
        let frame = match self.kind {
            "number" => "float64",
            "boolean" => "bool",
            "time" => "time.Time",
            _ => "string",
        };
        let nullable = !matches!(self.name.as_str(), "time" | "labels");
        let mut schema = json!({ "name": self.name, "type": self.kind,
                                 "typeInfo": { "frame": frame, "nullable": nullable } });
        if let Some(labels) = &self.labels {
            schema["labels"] = json!(labels);
        }
        schema
    }
}

fn frame(name: &str, columns: Vec<Column>) -> Value {
    let schema: Vec<Value> = columns.iter().map(Column::schema).collect();
    let values: Vec<&Vec<Value>> = columns.iter().map(|column| &column.values).collect();
    json!({ "schema": { "name": name, "fields": schema }, "data": { "values": values } })
}

fn fixed(name: &str, kind: &'static str) -> Column {
    Column {
        name: name.to_owned(),
        kind,
        labels: None,
        values: Vec::new(),
    }
}

fn labels_column(name: &str, metrics: &[&Metric]) -> Value {
    let mut columns = vec![fixed("labels", "string"), fixed("time", "time")];
    for (row, metric) in metrics.iter().enumerate() {
        let labels: Vec<String> = metric.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
        columns[0].values.push(labels.join(", ").into());
        columns[1].values.push(metric.time.into());
        for (field, value) in &metric.fields {
            let at = columns.iter().skip(2).position(|column| column.name == *field);
            let at = at.map_or_else(
                || {
                    columns.push(Column::new(field, value, row));
                    columns.len() - 1
                },
                |at| at + 2,
            );
            columns[at].put(value);
        }
        for column in columns.iter_mut().skip(2) {
            column.values.resize(row + 1, Value::Null);
        }
    }
    frame(name, columns)
}

fn wide(name: &str, metrics: &[&Metric]) -> Value {
    let mut columns = vec![fixed("time", "time")];
    columns[0].values.push(metrics[0].time.into());
    for metric in metrics {
        for (field, value) in &metric.fields {
            let mut column = Column::new(field, value, 0);
            column.labels = Some(metric.tags.clone());
            column.put(value);
            columns.push(column);
        }
    }
    frame(name, columns)
}

/// The frames of a body, by measurement in the order they appear. None when a line is not line
/// protocol.
pub(super) fn frames(body: &str, now: i64, as_wide: bool) -> Option<Vec<(String, Value)>> {
    let lines = body.lines().map(str::trim);
    let metrics: Vec<Metric> = lines
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| metric(line, now))
        .collect::<Option<_>>()?;
    let mut groups: Vec<(&str, i64, Vec<&Metric>)> = Vec::new();
    for metric in &metrics {
        let time = if as_wide { metric.time } else { 0 };
        match groups.iter_mut().find(|g| g.0 == metric.name && g.1 == time) {
            Some(group) => group.2.push(metric),
            None => groups.push((&metric.name, time, vec![metric])),
        }
    }
    let made = groups.into_iter().map(|(name, _, metrics)| {
        let build = if as_wide { wide } else { labels_column };
        (name.to_owned(), build(name, &metrics))
    });
    Some(made.collect()).filter(|_| !metrics.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measurement_becomes_a_frame_with_labels() {
        let body = "# a comment\ncpu,host=a,core=0 idle=90,up=t 1700000000000000000\n\
                    cpu,host=b idle=80i,note=\"a, b=c \\\"d\\\"\" 1700000001000000000\nmem free=1";
        let found = frames(body, 5, false).unwrap();
        assert_eq!(found[0].0, "cpu");
        let cpu = &found[0].1;
        let names: Vec<&Value> = cpu["schema"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["name"])
            .collect();
        assert_eq!(names, ["labels", "time", "idle", "up", "note"]);
        assert_eq!(
            cpu["data"]["values"],
            json!([
                ["core=0, host=a", "host=b"],
                [1_700_000_000_000_i64, 1_700_000_001_000_i64],
                [90.0, 80.0],
                [true, null],
                [null, "a, b=c \"d\""]
            ])
        );
        assert_eq!(found[1].1["data"]["values"], json!([[""], [5], [1.0]]));
    }

    #[test]
    fn wide_frames_keep_the_tags_on_the_fields() {
        let body = "cpu,core=0 idle=90 1000000000\ncpu,core=1 idle=80 1000000000";
        let found = frames(body, 0, true).unwrap();
        assert_eq!(found[0].1["schema"]["fields"][2]["labels"]["core"], "1");
        assert_eq!(found[0].1["data"]["values"], json!([[1000], [90.0], [80.0]]));
    }

    #[test]
    fn other_text_is_no_line_protocol() {
        for body in ["", "hello", "a b c d", "cpu idle=ninety"] {
            assert!(frames(body, 0, false).is_none(), "{body}");
        }
    }
}
