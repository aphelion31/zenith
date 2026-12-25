//! The transformations part of the panel editor: one box per step, stored the way dashboard JSON
//! writes them. Each option has a box, the ones no box holds are typed as JSON.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::super::query_fields;
use super::transform_fields;

/// Ids `data::transform` knows, under Zenith's own names.
pub(super) const KINDS: [(&str, &str); 44] = [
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
    ("filterFields", "Keep or drop fields by a rule"),
    ("filterFrames", "Keep or drop results by a rule"),
    ("convertFrameType", "Turn series into exemplars"),
    ("ensureColumns", "Make one table of series"),
    ("configFromData", "Set field options from a query"),
    ("smoothing", "Smooth series"),
    ("extractFields", "Split a field into fields"),
    ("fieldLookup", "Look up places"),
    ("joinByLabels", "Make a table from labels"),
    ("partitionByValues", "Split rows into series"),
    ("prepareTimeSeries", "Reshape series"),
    ("regression", "Add a trend line"),
    ("rowsToFields", "Turn rows into fields"),
    ("spatial", "Work with coordinates"),
    ("timeSeriesTable", "Show each series as a row"),
    ("heatmap", "Count series into a heatmap"),
    ("append", "Append, changes nothing"),
];

#[derive(Default)]
pub(super) struct Step {
    pub(super) id: String,
    /// The options no box holds, as JSON.
    pub(super) options: String,
    pub(super) off: bool,
    /// The queries it is limited to, empty for all.
    pub(super) only: String,
    /// The name its results go by.
    pub(super) reference: String,
    pub(super) inputs: Vec<query_fields::Input>,
    /// The heading and boxes of each row of a listed option.
    pub(super) rows: Vec<(String, Vec<query_fields::Input>)>,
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
        .enumerate()
        .map(|(i, step)| {
            let id = step["id"].as_str().unwrap_or_default().to_owned();
            let mut shown = Step {
                off: step["disabled"] == true,
                only: only(&step["filter"]).unwrap_or_default().to_owned(),
                reference: step["refId"].as_str().unwrap_or_default().to_owned(),
                ..Step::default()
            };
            match &step["options"] {
                Value::Null => {}
                // Refused input is kept as it was typed.
                Value::String(typed) => shown.options.clone_from(typed),
                options => shown.options = options.to_string(),
            }
            if let Some(spec) = transform_fields::of(&id) {
                let options = &step["options"];
                let options = if options.is_object() {
                    options.clone()
                } else {
                    json!({})
                };
                let prefix = format!("t{i}.");
                shown.inputs = query_fields::inputs(spec.fields, &options, &prefix);
                shown.rows = transform_fields::rows(&spec, &options, &prefix);
                if step["options"].is_object() {
                    let rest = transform_fields::known(&spec, &options).1;
                    shown.options = match rest.as_object() {
                        Some(rest) if rest.is_empty() => String::new(),
                        _ => rest.to_string(),
                    };
                }
            }
            shown.id = id;
            shown
        })
        .collect();
    steps.push(Step::default());
    steps
}

/// The queries of a filter the box can show. Other filters are kept as they are.
fn only(filter: &Value) -> Option<&str> {
    match filter["id"].as_str() {
        Some("byRefId" | "byFrameRefID") => filter["options"].as_str(),
        _ => None,
    }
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
        // Options of another kind of step mean nothing to this one.
        let before = match &step["options"] {
            options if step["id"] == id.as_str() && options.is_object() => options.clone(),
            _ => json!({}),
        };
        step["id"] = json!(id);
        let typed = field(format!("transform_options{i}"));
        let typed_options = match typed {
            "" => Some(json!({})),
            typed => serde_json::from_str::<Value>(typed).ok().filter(Value::is_object),
        };
        step["options"] = match typed_options {
            Some(typed) => match transform_fields::of(id) {
                Some(spec) => {
                    // What the boxes hold stays, the JSON holds the rest, a changed box wins.
                    let mut options = transform_fields::known(&spec, &before).0;
                    transform_fields::merge(&mut options, typed);
                    transform_fields::apply(&spec, &before, &mut options, form, &format!("t{i}."));
                    options
                }
                None => typed,
            },
            None => {
                refused = Err("Transformation options must be a JSON object, such as {\"limitField\": 10}");
                json!(typed)
            }
        };
        if form.contains_key(&format!("transform_only{i}"))
            && let Some(map) = step.as_object_mut()
        {
            let wanted = field(format!("transform_only{i}"));
            if !wanted.is_empty() {
                map.insert("filter".into(), json!({ "id": "byRefId", "options": wanted }));
            } else if map.get("filter").is_some_and(|f| only(f).is_some()) {
                map.remove("filter");
            }
        }
        if form.contains_key(&format!("transform_ref{i}"))
            && let Some(map) = step.as_object_mut()
        {
            match field(format!("transform_ref{i}")) {
                "" => map.remove("refId"),
                name => map.insert("refId".into(), json!(name)),
            };
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(panel: &mut Value, pairs: &[(&str, &str)]) {
        let form = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        apply(panel, &form).unwrap();
    }

    #[test]
    fn steps_are_reordered_switched_off_and_deleted() {
        let mut panel = json!({ "transformations": [{ "id": "limit" }, { "id": "merge" }, { "id": "reduce" }] });
        let all = [
            ("transform0", "limit"),
            ("transform1", "merge"),
            ("transform2", "reduce"),
        ];
        let mut form = all.to_vec();
        form.extend([
            ("transform_order0", "3"),
            ("transform_off1", "on"),
            ("transform_off2", "on"),
        ]);
        saved(&mut panel, &form);
        let steps = steps(&panel);
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["merge", "reduce", "limit", ""]);
        assert!(steps[0].off && steps[1].off && !steps[2].off);
        saved(
            &mut panel,
            &[("transform0", "merge"), ("transform1", ""), ("transform2", "limit")],
        );
        assert_eq!(panel["transformations"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_step_is_limited_to_queries_and_names_its_results() {
        let mut panel = json!({});
        let form = [
            ("transform0", "limit"),
            ("transform_only0", "A|B"),
            ("transform_ref0", "T"),
        ];
        saved(&mut panel, &form);
        let step = &panel["transformations"][0];
        assert_eq!(step["filter"], json!({ "id": "byRefId", "options": "A|B" }));
        assert_eq!(step["refId"], "T");
        assert_eq!(steps(&panel)[0].only, "A|B");
        saved(
            &mut panel,
            &[("transform0", "limit"), ("transform_only0", ""), ("transform_ref0", "")],
        );
        assert!(panel["transformations"][0]["filter"].is_null() && panel["transformations"][0]["refId"].is_null());
        // A filter the box cannot show is not dropped by saving an empty box.
        panel["transformations"][0]["filter"] = json!({ "id": "byName", "options": "x" });
        saved(&mut panel, &[("transform0", "limit"), ("transform_only0", "")]);
        assert_eq!(panel["transformations"][0]["filter"]["id"], "byName");
    }
}
