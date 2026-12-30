//! State timeline and status history: one row per field, a box per state or per reading, with the
//! legend, tooltip, row axis, annotations and time zones the panel asks for.
//! Dependencies: options, shared. Main: `draw`, `times`. Side effects: None.

use std::collections::BTreeSet;

use askama::Template;
use serde_json::Value;

use super::{MAX_ITEMS, Panel, Track, along, timeline};
use crate::{
    frame::{Frame, Values},
    ui::{
        chart::Event,
        options::{self, Options},
        shared::{Annotations, Axis, Hide, Legend, Note, Tooltip, zones},
    },
};

/// The latest readings of a status history are shown, older ones are cut.
const MAX_COLUMNS: usize = 60;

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

/// One state in the legend.
struct Entry {
    state: String,
    level: &'static str,
    shade: usize,
    values: Vec<Option<f64>>,
}

struct Shown {
    state: String,
    level: &'static str,
    shade: usize,
    /// (reducer, value) beside the name.
    calcs: Vec<(&'static str, String)>,
}

#[derive(Template)]
#[template(path = "panel_tracks.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    /// Rows of each page, the first one open.
    /// Each row with the tooltip of each of its spans.
    pages: Vec<Vec<(Track, Vec<String>)>>,
    height: u32,
    opacity: String,
    line: Option<f64>,
    align: &'static str,
    values: bool,
    above: bool,
    /// Classes of the list of rows.
    rows_class: String,
    names_hidden: bool,
    names_width: Option<u32>,
    axis_label: String,
    notes: Vec<Note>,
    times: Vec<(i64, String)>,
    dated: bool,
    /// (zone, the times of the axis written in it).
    zones: Vec<(String, Vec<String>)>,
    legend: Vec<Shown>,
    legend_hidden: bool,
    legend_table: bool,
    legend_right: bool,
    legend_overflow: &'static str,
    legend_width: Option<u32>,
    left_out: usize,
    cut: bool,
    more_rows: bool,
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let json = panel.json;
    let history = json["type"] == "status-history";
    let options = Options::read(json).with(panel.frames, panel.page.root.as_deref());
    let hide = Hide::read(json);
    let chosen = &json["options"];

    // A status history has one column per reading, a state timeline is laid out by time.
    let columns = history.then(|| times(panel.frames));
    let range = match &columns {
        Some(columns) => (
            columns.first().copied().unwrap_or_default(),
            columns.last().copied().unwrap_or_default(),
        ),
        None => panel.range,
    };
    let share = chosen["colWidth"].as_f64().unwrap_or(0.9).clamp(0.1, 1.0);
    let cells = columns.as_deref().map(|c| (c, share));
    let mut tracks = match hide.viz {
        true => Vec::new(),
        false => timeline(panel.frames, &options, range, cells),
    };
    let more_rows = tracks.len() == MAX_ITEMS;
    let cut = columns
        .as_ref()
        .is_some_and(|c| c.len() == MAX_COLUMNS && many(panel.frames));

    let mut entries: Vec<Entry> = Vec::new();
    for span in tracks.iter().flat_map(|t| &t.spans) {
        let value = span.number;
        match entries.iter_mut().find(|e| e.state == span.state) {
            Some(known) => known.values.push(value),
            None => entries.push(Entry {
                state: span.state.clone(),
                level: span.level,
                shade: span.shade,
                values: vec![value],
            }),
        }
    }
    let legend = Legend::read(json);
    if hide.legend {
        entries.clear();
    }
    let left_out = legend.arrange(&mut entries, |e| e.state.clone(), |e| e.values.clone());
    let shown = entries
        .into_iter()
        .map(|e| Shown {
            calcs: legend
                .calcs
                .iter()
                .map(|c| {
                    let found = options::reduce(c, &e.values).map(|v| match c.as_str() {
                        "count" => v.to_string(),
                        _ => options.number(v),
                    });
                    (
                        options::label(c).unwrap_or("Latest"),
                        found.unwrap_or_else(|| "none".into()),
                    )
                })
                .collect(),
            state: e.state,
            level: e.level,
            shade: e.shade,
        })
        .collect();

    let tooltip = Tooltip::read(json);
    let tip = |name: &str, state: &str, from: i64| {
        if tooltip.off || hide.tooltip {
            return String::new();
        }
        if tooltip.single {
            return tooltip.fit(state);
        }
        // Every row as it stood at that moment.
        let mut rows: Vec<(Option<f64>, String)> = tracks
            .iter()
            .filter_map(|t| {
                let at = t
                    .spans
                    .iter()
                    .find(|s| s.from <= from && (s.to > from || s.from == from))?;
                Some((at.number, format!("{}: {}", t.name, at.state)))
            })
            .collect();
        tooltip.arrange(&mut rows);
        let listed: Vec<String> = rows.into_iter().map(|r| r.1).collect();
        match listed.is_empty() {
            true => tooltip.fit(&format!("{name}: {state}")),
            false => tooltip.fit(&listed.join("\n")),
        }
    };
    let all_tips: Vec<Vec<String>> = tracks
        .iter()
        .map(|t| t.spans.iter().map(|s| tip(&t.name, &s.state, s.from)).collect())
        .collect();

    let per_page = chosen["perPage"]
        .as_u64()
        .filter(|n| *n > 0)
        .map_or(MAX_ITEMS, |n| n as usize);
    let mut pages = Vec::new();
    while !tracks.is_empty() {
        let rest = tracks.split_off(per_page.min(tracks.len()));
        pages.push(std::mem::replace(&mut tracks, rest));
    }
    let mut left = all_tips.into_iter();
    let pages = pages
        .into_iter()
        .map(|p| p.into_iter().map(|t| (t, left.next().unwrap_or_default())).collect())
        .collect();

    let axis = Axis::read(json);
    let mut rows_class = String::new();
    for (on, class) in [
        (axis.right, " names-right"),
        (axis.border, " axis-border"),
        (axis.colored, " names-colored"),
        (axis.grid == Some(true), " grid-lines"),
        (axis.grid == Some(false), " no-grid"),
        (chosen["namePlacement"] == "top", " above"),
    ] {
        if on {
            rows_class.push_str(class);
        }
    }

    let (from, to) = (range.0 / 1000, range.1 / 1000);
    let (times, dated) = along(from, to);
    let zones = zones(json)
        .into_iter()
        .map(|zone| {
            let written = |t: i64| {
                chrono::DateTime::from_timestamp(t, 0).map_or_else(String::new, |at| {
                    let at = at.with_timezone(&zone);
                    at.format(if dated { "%d %b %H:%M" } else { "%H:%M" }).to_string()
                })
            };
            (zone.name().to_owned(), times.iter().map(|t| written(t.0)).collect())
        })
        .collect();

    View {
        id: panel.id,
        title: panel.title,
        pages,
        height: options.look.row_height,
        opacity: options.look.span_opacity.clone(),
        line: options.look.span_line,
        align: options.look.span_align,
        values: match history {
            true => chosen["showValue"] != "never",
            false => options.look.show_values == Some(true),
        },
        above: chosen["namePlacement"] == "top",
        rows_class,
        names_hidden: axis.hidden,
        names_width: axis.width,
        axis_label: axis.label,
        notes: Annotations::read(json).place(&events(json), from, to),
        times,
        dated,
        zones,
        legend: shown,
        legend_hidden: legend.hidden,
        legend_table: legend.table,
        legend_right: legend.right,
        legend_overflow: legend.overflow,
        legend_width: legend.width.filter(|_| legend.right),
        left_out,
        cut,
        more_rows,
    }
    .render()
}

fn many(frames: &[(String, Frame)]) -> bool {
    frames.iter().flat_map(|f| &f.1.fields).any(|f| match &f.values {
        Values::Time(t) => t.len() > MAX_COLUMNS,
        _ => false,
    })
}

pub(super) fn events(json: &Value) -> Vec<Event> {
    let events = json["__events"].as_array().into_iter().flatten();
    events
        .filter_map(|e| {
            Some(Event {
                from: e[0].as_i64()?,
                to: e[1].as_i64(),
                text: e[2].as_str()?.to_owned(),
                panel: 0,
                level: "",
                filter: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{frame::Field, ui::panels::xychart::tests::column};

    fn fields() -> Vec<Field> {
        vec![
            Field::new("time", Values::Time(vec![Some(0), Some(60_000), Some(120_000)])),
            column("api", &[1.0, 1.0, 0.0]),
        ]
    }

    fn history(options: serde_json::Value, fields: Vec<Field>) -> String {
        let frames = [("A".to_owned(), crate::frame::Frame::new("", fields))];
        let json = json!({ "type": "status-history", "options": options });
        draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "<T>",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 100_000),
        })
        .unwrap()
    }

    #[test]
    fn sizes_boxes_and_splits_rows_into_pages() {
        let mut two = fields();
        two.push(column("web", &[1.0, 1.0, 1.0]));
        let options = json!({ "perPage": 1, "colWidth": 0.5 });
        let html = history(options, two);
        assert!(html.contains("Series 2 to 2"), "{html}");
        // Three columns, each box half of its third.
        assert!(html.contains("width=\"16.67%\""), "{html}");
    }

    #[test]
    fn keeps_every_reading_and_can_leave_the_text_off_the_drawing() {
        let html = history(Value::Null, fields());
        assert_eq!(html.matches("<rect class=\"state ").count(), 3 + 2, "{html}");
        assert_eq!(html.matches("<text").count(), 3);
        let html = history(json!({ "showValue": "never" }), fields());
        assert_eq!(html.matches("<text").count(), 0);
        assert!(history(Value::Null, Vec::new()).contains("No data for this period"));
    }
}
