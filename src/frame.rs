//! The table shape every query returns: named, typed columns of equal length.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub type Labels = BTreeMap<String, String>;

#[derive(Clone, Debug)]
pub enum Values {
    /// Milliseconds since the Unix epoch.
    Time(Vec<Option<i64>>),
    /// NaN and infinity are sent as null, JSON has no spelling for them.
    Number(Vec<Option<f64>>),
    Text(Vec<Option<String>>),
    Bool(Vec<Option<bool>>),
    /// Any JSON in every row, such as the labels of a log line.
    Json(Vec<Value>),
    /// A list of frames in every row, each already in the wire format.
    Nested(Vec<Value>),
}

impl Values {
    pub fn len(&self) -> usize {
        match self {
            Self::Time(v) => v.len(),
            Self::Number(v) => v.len(),
            Self::Text(v) => v.len(),
            Self::Bool(v) => v.len(),
            Self::Json(v) | Self::Nested(v) => v.len(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub labels: Labels,
    pub values: Values,
}

impl Field {
    pub fn new(name: impl Into<String>, values: Values) -> Self {
        Self {
            name: name.into(),
            labels: Labels::new(),
            values,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// The query that produced the frame.
    pub ref_id: String,
    pub name: String,
    pub fields: Vec<Field>,
    /// A warning shown with the data, for example that rows were cut off.
    pub notice: Option<String>,
    /// The rows are exemplars, single observations drawn as points over a chart.
    pub exemplar: bool,
    /// Instant metric vector or scalar, interpreted as a number by server-side expressions.
    pub instant_vector: bool,
    /// The rows are log lines in the shape the logs view reads.
    pub logs: bool,
    /// The live channel that carries on where these rows end.
    pub channel: Option<String>,
}

impl Frame {
    pub fn new(name: impl Into<String>, fields: Vec<Field>) -> Self {
        Self {
            ref_id: String::new(),
            name: name.into(),
            fields,
            notice: None,
            exemplar: false,
            instant_vector: false,
            logs: false,
            channel: None,
        }
    }

    /// The wire format of the query API: a schema and one array of values per column.
    pub fn to_json(&self, ref_id: &str) -> Value {
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|field| {
                let kind = match field.values {
                    Values::Time(_) => "time",
                    Values::Number(_) => "number",
                    Values::Text(_) => "string",
                    Values::Bool(_) => "boolean",
                    Values::Json(_) => "other",
                    Values::Nested(_) => "nestedFrames",
                };
                json!({ "name": field.name, "type": kind, "labels": field.labels })
            })
            .collect();
        let values: Vec<Value> = self
            .fields
            .iter()
            .map(|field| match &field.values {
                Values::Time(v) => json!(v),
                Values::Number(v) => json!(v),
                Values::Text(v) => json!(v),
                Values::Bool(v) => json!(v),
                Values::Json(v) | Values::Nested(v) => json!(v),
            })
            .collect();
        let mut schema = json!({ "refId": ref_id, "name": self.name, "fields": fields });
        if let Some(text) = &self.notice {
            schema["meta"] = json!({ "notices": [{ "severity": "warning", "text": text }] });
        }
        if let Some(channel) = &self.channel {
            schema["meta"]["channel"] = json!(channel);
        }
        if self.exemplar {
            schema["meta"]["custom"] = json!({ "resultType": "exemplar" });
        }
        if self.logs {
            schema["meta"]["type"] = json!("log-lines");
            schema["meta"]["preferredVisualisationType"] = json!("logs");
        }
        json!({ "schema": schema, "data": { "values": values } })
    }
}
