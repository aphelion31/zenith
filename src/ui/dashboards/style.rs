//! The look of a panel in the editor: ready-made styles, taking the look of another panel and
//! suggesting how to show what the queries answer.
//! Dependencies: data::query. Main: `preset`, `copy`, `recommended`.
//! Side effects: `recommended` runs the queries of the panel.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    access,
    data::query::{Range, run_for},
    frame::Values,
    session::Session,
};

const TIME: &[(&str, &str)] = &[
    ("lines", "Lines"),
    ("area", "Filled area"),
    ("bars", "Bars"),
    ("points", "Points"),
];
const STAT: &[(&str, &str)] = &[
    ("plain", "Number only"),
    ("trend", "Number with a trend"),
    ("tinted", "Tinted background"),
];

/// Every kind a suggestion can name.
pub(super) const SUGGESTED: [(&str, &str); 4] = [
    ("timeseries", "Time series"),
    ("stat", "Stat"),
    ("barchart", "Bar chart"),
    ("table", "Table"),
];

pub(super) fn presets(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "timeseries" => TIME,
        "stat" => STAT,
        _ => &[],
    }
}

/// Writes a ready-made style over the settings it is about, the others stay.
pub(super) fn preset(panel: &mut Value, name: &str) {
    let drawn = |panel: &mut Value, style: &str, fill: u64, points: &str| {
        let custom = &mut panel["fieldConfig"]["defaults"]["custom"];
        custom["drawStyle"] = json!(style);
        custom["fillOpacity"] = json!(fill);
        custom["showPoints"] = json!(points);
    };
    match (panel["type"].as_str().unwrap_or("timeseries"), name) {
        ("timeseries", "lines") => drawn(panel, "line", 0, "never"),
        ("timeseries", "area") => drawn(panel, "line", 30, "never"),
        ("timeseries", "bars") => drawn(panel, "bars", 80, "never"),
        ("timeseries", "points") => drawn(panel, "points", 0, "always"),
        ("stat", "plain") => {
            panel["options"]["graphMode"] = json!("none");
            panel["options"]["colorMode"] = json!("value");
        }
        ("stat", "trend") => panel["options"]["graphMode"] = json!("area"),
        ("stat", "tinted") => panel["options"]["colorMode"] = json!("background"),
        _ => {}
    }
}

/// Gives a panel the look of another one of its kind.
pub(super) fn copy(panel: &mut Value, other: &Value) {
    for key in ["options", "fieldConfig"] {
        match other.get(key) {
            Some(value) => panel[key] = value.clone(),
            None => drop(panel.as_object_mut().and_then(|map| map.remove(key))),
        }
    }
}

/// The kinds that suit the shape of the results.
fn suited(time: bool, numbers: bool, words: bool) -> Vec<(&'static str, &'static str)> {
    let wanted: &[&str] = match (time, numbers, words) {
        (true, true, _) => &["timeseries", "stat", "table"],
        (false, true, true) => &["barchart", "table"],
        (false, true, false) => &["stat", "table"],
        _ => &["table"],
    };
    let named = |kind: &&str| SUGGESTED.iter().find(|s| s.0 == *kind).copied();
    wanted.iter().filter_map(named).collect()
}

pub(super) async fn recommended(
    pool: &PgPool,
    me: &Session,
    panel: &Value,
    range: Range,
) -> Vec<(&'static str, &'static str)> {
    let default = super::default_source(pool, me.org_id).await.ok().flatten();
    let (queries, _) = super::queries(panel, default.as_deref(), range);
    let allowed = access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await;
    if allowed.is_err() {
        return Vec::new();
    }
    let Ok(results) = run_for(pool, me, queries, range).await else {
        return Vec::new();
    };
    let (mut time, mut numbers, mut words) = (false, false, false);
    for frame in results.into_values().filter_map(Result::ok).flatten() {
        for field in &frame.fields {
            match field.values {
                Values::Time(_) => time = true,
                Values::Number(_) => numbers = true,
                Values::Text(_) => words = true,
                _ => {}
            }
        }
    }
    suited(time, numbers, words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_changes_only_what_it_is_about() {
        let mut panel = json!({ "type": "timeseries", "fieldConfig": { "defaults": { "unit": "ms" } } });
        preset(&mut panel, "bars");
        assert_eq!(panel["fieldConfig"]["defaults"]["custom"]["drawStyle"], "bars");
        assert_eq!(panel["fieldConfig"]["defaults"]["unit"], "ms");
        let mut other = json!({ "type": "timeseries", "title": "Other", "options": { "a": 1 } });
        copy(&mut other, &panel);
        assert_eq!(other["fieldConfig"], panel["fieldConfig"]);
        assert!(other["options"].is_null() && other["title"] == "Other");
    }

    #[test]
    fn suggestions_follow_the_shape_of_the_results() {
        let kinds = |found: Vec<(&'static str, &'static str)>| found.into_iter().map(|s| s.0).collect::<Vec<_>>();
        assert_eq!(kinds(suited(true, true, false)), ["timeseries", "stat", "table"]);
        assert_eq!(kinds(suited(false, true, true)), ["barchart", "table"]);
        assert_eq!(kinds(suited(false, false, true)), ["table"]);
    }
}
