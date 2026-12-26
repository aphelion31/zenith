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
            Self::Nested(v) => v.len(),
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
    /// Prometheus instant vector, interpreted as a number by server-side expressions.
    pub prometheus_vector: bool,
}

impl Frame {
    pub fn new(name: impl Into<String>, fields: Vec<Field>) -> Self {
        Self {
            ref_id: String::new(),
            name: name.into(),
            fields,
            notice: None,
            exemplar: false,
            prometheus_vector: false,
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
                Values::Nested(v) => json!(v),
            })
            .collect();
        let mut schema = json!({ "refId": ref_id, "name": self.name, "fields": fields });
        if let Some(text) = &self.notice {
            schema["meta"] = json!({ "notices": [{ "severity": "warning", "text": text }] });
        }
        if self.exemplar {
            schema["meta"]["custom"] = json!({ "resultType": "exemplar" });
        }
        json!({ "schema": schema, "data": { "values": values } })
    }
}
