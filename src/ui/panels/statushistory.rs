//! One cell per reading: how each series stood at every sample, with the state as text.
//! Dependencies: options. Main: `draw`. Side effects: None.

use std::collections::{BTreeMap, BTreeSet};

use askama::Template;

use super::{Panel, field_name};
use crate::{
    frame::{Frame, Values},
    ui::{chart::clock, options::Options},
};

const MAX_ROWS: usize = 50;
/// The latest readings are shown, older ones are cut.
const MAX_COLUMNS: usize = 60;

struct Cell {
    state: String,
    level: &'static str,
    shade: usize,
}

#[derive(Template)]
#[template(path = "panel_statushistory.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    /// (Unix seconds, text) of each column.
    times: Vec<(i64, String)>,
    /// Rows of each page, the first one open.
    pages: Vec<Vec<(String, Vec<Option<Cell>>)>>,
    values: bool,
    /// Size of the colour box within its cell, its outline and strength.
    width: String,
    height: String,
    line: u64,
    opacity: f64,
    cut: bool,
    more_rows: bool,
}

/// The moments of the columns that are drawn, in milliseconds.
pub(in crate::ui) fn times(frames: &[(String, Frame)]) -> Vec<i64> {
    let all: BTreeSet<i64> = frames
        .iter()
        .flat_map(|(_, frame)| &frame.fields)
        .filter_map(|field| match &field.values {
            Values::Time(t) => Some(t),
            _ => None,
        })
        .flat_map(|t| t.iter().flatten().copied())
        .collect();
    all.into_iter().rev().take(MAX_COLUMNS).rev().collect()
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = Options::read(panel.json);
    let mut series: Vec<(String, BTreeMap<i64, String>)> = Vec::new();
    for (_, frame) in panel.frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        }) else {
            continue;
        };
        for field in &frame.fields {
            let states: Vec<Option<String>> = match &field.values {
                Values::Number(v) => v
                    .iter()
                    .map(|v| v.filter(|v| v.is_finite()).map(|v| v.to_string()))
                    .collect(),
                Values::Text(v) => v.clone(),
                Values::Bool(v) => v.iter().map(|v| v.map(|v| v.to_string())).collect(),
                Values::Time(_) | Values::Nested(_) => continue,
            };
            let known = times.iter().zip(states).filter_map(|(t, s)| Some(((*t)?, s?)));
            series.push((field_name(frame, field), known.collect()));
        }
    }
    let more_rows = series.len() > MAX_ROWS;
    series.truncate(MAX_ROWS);
    let all: BTreeSet<i64> = series.iter().flat_map(|s| s.1.keys().copied()).collect();
    let cut = all.len() > MAX_COLUMNS;
    let times: Vec<i64> = all.into_iter().rev().take(MAX_COLUMNS).rev().collect();
    let mut shades: Vec<String> = Vec::new();
    let mut rows: Vec<(String, Vec<Option<Cell>>)> = series
        .into_iter()
        .map(|(name, states)| {
            let cells = times
                .iter()
                .map(|t| {
                    let raw = states.get(t).map(String::as_str);
                    let mapped = options.map(raw);
                    let level = match &mapped {
                        Some(mapped) => mapped.1,
                        None => raw?.parse().ok().map(|v| options.level(v).0).unwrap_or_default(),
                    };
                    let written = |r: &str| r.parse().map_or_else(|_| r.to_owned(), |v| options.number(v));
                    let state = mapped.map(|m| m.0).or_else(|| raw.map(written))?;
                    if !shades.contains(&state) {
                        shades.push(state.clone());
                    }
                    let shade = shades.iter().position(|s| *s == state).unwrap_or_default() % 4;
                    Some(Cell {
                        state,
                        level: level.class(),
                        shade,
                    })
                })
                .collect();
            (name, cells)
        })
        .collect();
    let custom = &panel.json["options"];
    let share = |name: &str| format!("{:.0}%", custom[name].as_f64().unwrap_or(0.9).clamp(0.1, 1.0) * 100.0);
    let per_page = custom["perPage"]
        .as_u64()
        .filter(|n| *n > 0)
        .map_or(MAX_ROWS, |n| n as usize);
    let mut pages = Vec::new();
    while !rows.is_empty() {
        let rest = rows.split_off(per_page.min(rows.len()));
        pages.push(std::mem::replace(&mut rows, rest));
    }
    View {
        id: panel.id,
        title: panel.title,
        times: times.iter().map(|t| (t / 1000, clock(t / 1000, false))).collect(),
        pages,
        width: share("colWidth"),
        height: share("rowHeight"),
        line: custom["lineWidth"].as_u64().unwrap_or(0).min(10),
        opacity: custom["fillOpacity"]
            .as_f64()
            .map_or(1.0, |v| (v / 100.0).clamp(0.1, 1.0)),
        values: panel.json["options"]["showValue"] != "never",
        cut,
        more_rows,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        frame::Field,
        ui::panels::xychart::tests::{column, drawn},
    };

    fn fields() -> Vec<Field> {
        vec![
            Field::new("time", Values::Time(vec![Some(0), Some(60_000), Some(120_000)])),
            column("api", &[1.0, 1.0, 0.0]),
        ]
    }

    #[test]
    fn sizes_boxes_and_splits_rows_into_pages() {
        let mut two = fields();
        two.push(column("web", &[1.0, 1.0, 1.0]));
        let options = json!({ "perPage": 1, "colWidth": 0.5, "lineWidth": 2, "fillOpacity": 40 });
        let html = drawn(draw, options, two);
        assert_eq!(html.matches("<table class=\"history\">").count(), 2);
        assert!(
            html.contains("width=\"50%\"") && html.contains("stroke-width=\"2\"") && html.contains("opacity=\"0.4\"")
        );
        assert!(html.contains("Series 2 to 2"), "{html}");
    }

    #[test]
    fn keeps_every_reading_and_can_leave_the_text_to_the_screen_reader() {
        let html = drawn(draw, Value::Null, fields());
        assert_eq!(html.matches("<td").count(), 3);
        assert!(
            html.contains("<th scope=\"row\" translate=\"no\">api</th>") && !html.contains("sr-only\">1<"),
            "{html}"
        );
        let html = drawn(draw, json!({ "showValue": "never" }), fields());
        assert_eq!(html.matches("<span class=\"sr-only\">1</span>").count(), 2);
        assert!(drawn(draw, Value::Null, Vec::new()).contains("No data for this period"));
        let mut many = fields();
        many.extend((0..MAX_ROWS).map(|i| column(&format!("s{i}"), &[1.0, 1.0, 1.0])));
        assert!(drawn(draw, Value::Null, many).contains("first 50 series"));
    }
}
