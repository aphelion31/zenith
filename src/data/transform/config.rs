//! `configFromData`: field options read from the result of another query, written as the overrides
//! a panel already applies. Main functions: overrides. Side effects: none.

use serde_json::{Map, Value, json};

use super::{cell, cells, display, height, reducer, text_of};
use crate::frame::{Field, Frame, Values};

/// The applyTo id for a query that names the field each row is for.
const BY_ROW: &str = "dynamic_field_name";
const MAX_NAMED: usize = 1000;

/// Takes the config query out of `frames` and returns what it sets, as panel overrides.
pub(super) fn overrides(frames: &mut Vec<Frame>, options: &Value) -> Result<Vec<Value>, String> {
    let wanted = options["configRefId"].as_str().unwrap_or("config");
    let Some(at) = frames.iter().position(|frame| frame.ref_id == wanted) else {
        return Ok(Vec::new());
    };
    let apply_to = &options["applyTo"];
    let by_row = apply_to["id"] == BY_ROW;
    // With nothing but the config query there is nothing to set, it stays visible.
    if frames.len() == 1 {
        return Ok(Vec::new());
    }
    let config = frames.remove(at);
    let mappings = options["mappings"].as_array().map(Vec::as_slice).unwrap_or_default();

    if by_row {
        let Some(column) = apply_to["options"].as_str() else {
            return Ok(Vec::new());
        };
        let names = config
            .fields
            .iter()
            .find(|field| display(&config.name, field) == column);
        let Some(Field {
            values: Values::Text(names),
            ..
        }) = names
        else {
            return Err(format!("The config query has no text field '{column}'"));
        };
        if names.len() > MAX_NAMED {
            return Err("The config query names too many fields".into());
        }
        let mut found = Vec::new();
        for (row, name) in names.iter().enumerate() {
            let Some(name) = name else { continue };
            if names[..row].iter().flatten().any(|other| other == name) {
                return Err(format!("The config query names '{name}' twice"));
            }
            let mut set = Set::default();
            for field in &config.fields {
                let own = display(&config.name, field);
                if own != column {
                    set.add(mapping(mappings, own), own, cell(field, row));
                }
            }
            found.extend(set.over(json!({ "id": "byName", "options": name })));
        }
        return Ok(found);
    }

    let mut set = Set::default();
    for field in &config.fields {
        let own = display(&config.name, field);
        let mapped = mapping(mappings, own);
        let key = handler(mapped, own);
        let all = key.starts_with("mappings.");
        let how = mapped["reducerId"].as_str();
        let value = match how {
            Some("allValues") => Value::Array(cells(field)),
            None if all => Value::Array(cells(field)),
            how => {
                let how = how.unwrap_or("lastNotNull");
                // The reducers count numbers, so the first and last word are picked here.
                let mut known = cells(field).into_iter().filter(|v| !v.is_null());
                match (&field.values, how) {
                    _ if height(&config) == 0 => Value::Null,
                    (Values::Text(_), "lastNotNull" | "last") => known.next_back().unwrap_or_default(),
                    (Values::Text(_), "firstNotNull" | "first") => known.next().unwrap_or_default(),
                    _ => reducer(how, &cells(field))?,
                }
            }
        };
        set.add(mapped, own, value);
    }
    let matcher = if apply_to["id"].is_string() {
        apply_to.clone()
    } else {
        json!({ "id": "byType", "options": "number" })
    };
    Ok(set.over(matcher).into_iter().collect())
}

fn mapping<'a>(mappings: &'a [Value], name: &str) -> &'a Value {
    mappings.iter().find(|m| m["fieldName"] == name).unwrap_or(&Value::Null)
}

/// What a config field sets: the chosen key, else its own name.
fn handler<'a>(mapping: &'a Value, name: &'a str) -> &'a str {
    mapping["handlerKey"]
        .as_str()
        .filter(|key| !key.is_empty())
        .unwrap_or(name)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}

/// The options collected from the config fields.
#[derive(Default)]
struct Set {
    plain: Map<String, Value>,
    steps: Vec<(f64, String)>,
    values: Vec<Value>,
    colors: Vec<Value>,
    texts: Vec<Value>,
}

impl Set {
    fn add(&mut self, mapping: &Value, name: &str, value: Value) {
        if value.is_null() {
            return;
        }
        let key = handler(mapping, name).to_ascii_lowercase();
        let list = || value.as_array().cloned().unwrap_or_else(|| vec![value.clone()]);
        match key.as_str() {
            "min" | "max" => {
                if let Some(n) = number(&value) {
                    self.plain.insert(key.clone(), json!(n));
                }
            }
            "decimals" => {
                if let Some(n) = number(&value).filter(|n| *n >= 0.0) {
                    self.plain.insert(key.clone(), json!(n.min(15.0) as u64));
                }
            }
            "unit" => {
                self.plain.insert(key.clone(), json!(text_of(&value)));
            }
            "displayname" => {
                self.plain.insert("displayName".into(), json!(text_of(&value)));
            }
            "color" => {
                let color = json!({ "mode": "fixed", "fixedColor": text_of(&value) });
                self.plain.insert(key.clone(), color);
            }
            "threshold1" => {
                if let Some(n) = number(&value) {
                    let color = mapping["handlerArguments"]["threshold"]["color"]
                        .as_str()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("red");
                    self.steps.push((n, color.to_owned()));
                }
            }
            "mappings.value" => self.values = list(),
            "mappings.color" => self.colors = list(),
            "mappings.text" => self.texts = list(),
            _ => {}
        }
    }

    /// One override for the fields `matcher` picks, `None` when nothing was set.
    fn over(mut self, matcher: Value) -> Option<Value> {
        if !self.steps.is_empty() {
            self.steps.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut steps = vec![json!({ "value": null, "color": "green" })];
            steps.extend(self.steps.iter().map(|(v, c)| json!({ "value": v, "color": c })));
            let thresholds = json!({ "mode": "absolute", "steps": steps });
            self.plain.insert("thresholds".into(), thresholds);
        }
        let shown: Map<String, Value> = self
            .values
            .iter()
            .enumerate()
            .filter_map(|(i, value)| {
                let mut to = Map::new();
                if let Some(text) = self.texts.get(i).and_then(text_of) {
                    to.insert("text".into(), Value::String(text));
                }
                if let Some(color) = self.colors.get(i).and_then(text_of) {
                    to.insert("color".into(), Value::String(color));
                }
                Some((text_of(value)?, Value::Object(to)))
            })
            .collect();
        if !shown.is_empty() {
            self.plain
                .insert("mappings".into(), json!([{ "type": "value", "options": shown }]));
        }
        let properties: Vec<Value> = self
            .plain
            .into_iter()
            .map(|(id, value)| json!({ "id": id, "value": value }))
            .collect();
        (!properties.is_empty()).then(|| json!({ "matcher": matcher, "properties": properties }))
    }
}
