//! The transformations part of the panel editor: one box per step, stored the way dashboard JSON
//! writes them. Options are typed as JSON.

use std::collections::HashMap;

use serde_json::{Value, json};

/// Ids `data::transform` knows, under Zenith's own names.
pub(super) const KINDS: [(&str, &str); 27] = [
    ("calculateField", "Add a calculated field"),
    ("concatenate", "Put all fields into one table"),
    ("convertFieldType", "Change the type of fields"),
    ("filterByRefId", "Keep results of some queries"),
    ("filterByValue", "Keep rows by value"),
    ("filterFieldsByName", "Keep fields by name"),
    ("formatString", "Change the case or cut text"),
    ("formatTime", "Write times as text"),
    ("groupBy", "Group rows and summarise"),
    ("groupToNestedTable", "Group rows into nested tables"),
    ("groupingToMatrix", "Turn rows into a grid"),
    ("histogram", "Count values into buckets"),
    ("joinByField", "Join tables on a field"),
    ("joinDataFrames", "Join tables on time"),
    ("labelsToFields", "Turn labels into fields"),
    ("limit", "Keep a number of rows"),
    ("merge", "Merge tables"),
    ("noop", "Do nothing"),
    ("organize", "Rename, hide and order fields"),
    ("reduce", "Summarise every field"),
    ("renameByRegex", "Rename with a regular expression"),
    ("seriesToRows", "Stack series as rows"),
    ("sortBy", "Sort rows"),
    ("transpose", "Swap rows and columns"),
    ("order", "Order fields"),
    ("rename", "Rename fields"),
    ("filterByName", "Keep fields by name, older form"),
];

#[derive(Default)]
pub(super) struct Step {
    pub(super) id: String,
    pub(super) options: String,
    pub(super) off: bool,
}

impl Step {
    /// A stored step of a kind this page has no name for.
    pub(super) fn unnamed(&self) -> bool {
        !self.id.is_empty() && !KINDS.iter().any(|kind| kind.0 == self.id)
    }
}

pub(super) fn steps(panel: &Value) -> Vec<Step> {
    let stored = panel["transformations"].as_array().into_iter().flatten();
    let mut steps: Vec<Step> = stored
        .map(|step| Step {
            id: step["id"].as_str().unwrap_or_default().to_owned(),
            options: match &step["options"] {
                Value::Null => String::new(),
                // Refused input is kept as it was typed.
                Value::String(typed) => typed.clone(),
                options => options.to_string(),
            },
            off: step["disabled"] == true,
        })
        .collect();
    steps.push(Step::default());
    steps
}

/// Writes the boxes into the panel, in the order of their numbers. A step set to none is removed.
/// A form without the boxes leaves the panel as it is.
pub(super) fn apply(panel: &mut Value, form: &HashMap<String, String>) -> Result<(), &'static str> {
    let field = |name: String| form.get(&name).map(|v| v.trim()).unwrap_or_default();
    if !form.contains_key("transform0") {
        return Ok(());
    }
    let old = panel["transformations"].as_array().cloned().unwrap_or_default();
    let mut steps = Vec::new();
    let mut refused = Ok(());
    for i in 0.. {
        let Some(id) = form.get(&format!("transform{i}")) else {
            break;
        };
        if id.is_empty() {
            continue;
        }
        // Keys the editor does not show, such as a filter, stay.
        let mut step = old.get(i).cloned().unwrap_or_else(|| json!({}));
        step["id"] = json!(id);
        let typed = field(format!("transform_options{i}"));
        step["options"] = if typed.is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(typed) {
                Ok(options) if options.is_object() => options,
                _ => {
                    refused = Err("Transformation options must be a JSON object, such as {\"limitField\": 10}");
                    json!(typed)
                }
            }
        };
        if form.contains_key(&format!("transform_off{i}")) {
            step["disabled"] = json!(true);
        } else if let Some(step) = step.as_object_mut() {
            step.remove("disabled");
        }
        let place = field(format!("transform_order{i}")).parse().unwrap_or(i + 1);
        steps.push((place, step));
    }
    steps.sort_by_key(|step| step.0);
    if !steps.is_empty() || !old.is_empty() {
        panel["transformations"] = steps.into_iter().map(|step| step.1).collect();
    }
    refused
}
