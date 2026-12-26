//! Log lines as a table: time, severity, chosen labels as columns and the line.
//! Dependencies: frame, askama. Main: `draw`. Side effects: None.

use std::fmt::Write as _;

use askama::Template;
use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::{Panel, link_to, severity};
use crate::ui::options::{Jump, Level, Options};
use crate::{
    frame::{Labels, Values},
    ui::chart::clock,
};

const MAX_ROWS: usize = 500;
const MAX_COLUMNS: usize = 8;

struct Row<'a> {
    /// Milliseconds.
    ms: i64,
    t: i64,
    at: String,
    severity: &'static str,
    level: &'static str,
    cells: Vec<Cell>,
    /// The row the panel links to.
    linked: bool,
    line: &'a str,
    labels: Labels,
}

/// A label shown as its column's field options say.
struct Cell {
    text: String,
    class: &'static str,
    links: Vec<Jump>,
    /// The address that shows only the rows with this value.
    only: Option<String>,
}

/// `all` are the column's numbers, for a colour or scale taken from the whole column.
fn cell(options: &Options, column: &str, value: Option<&str>, all: &[Option<f64>]) -> Cell {
    let number = value.and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    let own = options.field(column, if number.is_some() { "number" } else { "string" }, "");
    let own = own.of_series(all);
    let mapped = own.map(value);
    let class = match mapped.as_ref().filter(|m| m.1 != Level::Plain) {
        Some(m) => m.1.class(),
        None => match own.by_series() {
            true => own.paint_series(column, all, 0),
            false => own.paint(column, number, 0),
        }
        .unwrap_or_else(|| number.map_or("", |n| own.level(n).0.class())),
    };
    let text = match (mapped, number, value) {
        (Some(m), ..) => m.0,
        (None, Some(n), _) => own.number(n),
        (None, None, Some(v)) => v.to_owned(),
        (None, None, None) => own.no_value.clone().unwrap_or_default(),
    };
    let links = match value {
        Some(value) => own.jumps(column, value, &text, &[]),
        None => Vec::new(),
    };
    Cell {
        text,
        class,
        links,
        only: None,
    }
}

#[derive(Template)]
#[template(path = "panel_logstable.html")]
struct View<'a> {
    link: bool,
    overflow: bool,
    id: &'a str,
    title: &'a str,
    heads: Vec<String>,
    details_width: Option<u64>,
    rows: Vec<Row<'a>>,
    wrap: bool,
    details: bool,
    cut: bool,
    /// Labels asked for as columns that do not fit.
    left_out: usize,
    /// The shown lines as a file, when the panel allows it.
    download: Option<String>,
}

/// The rows as tab separated text in a `data:` address, so nothing has to be fetched again.
fn file(rows: &[Row]) -> String {
    let mut text = String::from("time\tseverity\tline\tlabels\n");
    for row in rows {
        let labels: Vec<String> = row.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let flat = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}",
            row.at,
            row.severity,
            flat(row.line),
            flat(&labels.join(", "))
        );
    }
    format!(
        "data:text/tab-separated-values;charset=utf-8;base64,{}",
        STANDARD.encode(text)
    )
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = &panel.json["options"];
    let columns: Vec<&str> = options["displayedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c.as_str())
        .collect();
    let left_out = columns.len().saturating_sub(MAX_COLUMNS);
    let columns: Vec<&str> = columns.into_iter().take(MAX_COLUMNS).collect();
    let chosen = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    let permalink = options["permalinkedLogId"].as_str().filter(|id| !id.is_empty());
    let numbers: Vec<Vec<Option<f64>>> = columns
        .iter()
        .map(|c| {
            let labelled = panel.frames.iter().flat_map(|(_, f)| &f.fields);
            let of_lines = panel.frames.iter().flat_map(|(_, f)| {
                let rows = f.fields.first().map_or(0, |first| first.values.len());
                (0..rows).flat_map(move |row| super::row_labels(f, row))
            });
            labelled
                .filter_map(|f| f.labels.get(*c).cloned())
                .chain(of_lines.filter(|p| p.0 == *c).map(|p| p.1))
                .map(|v| v.parse().ok())
                .collect()
        })
        .collect();
    let narrow_key = format!("label-{}", panel.id);
    let narrowed = panel
        .page
        .query
        .iter()
        .find(|p| p.0 == narrow_key)
        .and_then(|p| p.1.split_once('='));
    let mut rows = Vec::new();
    for (_, frame) in panel.frames {
        let times = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        });
        let text = frame.fields.iter().find_map(|f| match &f.values {
            Values::Text(v) => Some((v, &f.labels)),
            _ => None,
        });
        let (Some(times), Some((text, labels))) = (times, text) else {
            continue;
        };
        let ids = frame.fields.iter().find_map(|f| match &f.values {
            Values::Text(v) if f.name == "id" => Some(v),
            _ => None,
        });
        for (at, (ms, line)) in times.iter().zip(text).enumerate() {
            let (Some(ms), Some(line)) = (*ms, line.as_deref()) else {
                continue;
            };
            let (severity, level) = severity(line);
            let mut labels = labels.clone();
            labels.extend(super::row_labels(frame, at));
            rows.push(Row {
                ms,
                t: ms / 1000,
                at: clock(ms / 1000, true),
                severity,
                level: level.class(),
                cells: columns
                    .iter()
                    .zip(&numbers)
                    .map(|(c, all)| {
                        let value = labels.get(*c).map(String::as_str);
                        let mut cell = cell(&chosen, c, value, all);
                        if let Some(value) = value.filter(|_| chosen.field(c, "string", "").column.narrow) {
                            cell.only = Some(link_to(panel.page, &narrow_key, Some(&format!("{c}={value}"))));
                        }
                        cell
                    })
                    .collect(),
                linked: permalink.is_some() && ids.and_then(|v| v.get(at)?.as_deref()) == permalink,
                line,
                labels,
            });
        }
    }
    if let Some((key, value)) = narrowed {
        rows.retain(|r| r.labels.get(key).is_some_and(|v| v == value));
    }
    // The newest lines are kept, whichever way they are then shown.
    rows.sort_by_key(|r| std::cmp::Reverse(r.ms));
    let cut = rows.len() > MAX_ROWS;
    rows.truncate(MAX_ROWS);
    if options["sortOrder"] == "Ascending" {
        rows.reverse();
    }
    let download = (options["allowDownload"] == true || options["showControls"] == true).then(|| file(&rows));
    let heads = columns.iter().map(|c| chosen.field(c, "string", "").title(c)).collect();
    View {
        download,
        id: panel.id,
        title: panel.title,
        heads,
        details_width: options["logDetailsWidth"].as_u64().filter(|w| (1..=2000).contains(w)),
        rows,
        wrap: options["wrapText"].as_bool().unwrap_or(false),
        link: options["showCopyLogLink"] != false,
        overflow: options["hoverOverflow"] == true,
        details: options["enableLogDetails"].as_bool().unwrap_or(true),
        cut,
        left_out,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::frame::{Field, Frame};

    fn drawn(options: Value) -> String {
        let mut line = Field::new(
            "line",
            Values::Text(vec![Some("fine <b>".into()), Some("ERROR boom".into())]),
        );
        line.labels.insert("app".into(), "api".into());
        let time = Field::new("time", Values::Time(vec![Some(1000), Some(2000)]));
        let frames = [("A".to_owned(), Frame::new("", vec![time, line]))];
        let json = json!({ "type": "logstable", "options": options });
        draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Logs",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 3000),
        })
        .unwrap()
    }

    #[test]
    fn chosen_labels_are_columns_and_the_order_can_turn() {
        let html = drawn(json!({ "displayedFields": ["app"] }));
        assert!(
            html.contains("<th scope=\"col\" translate=\"no\">app</th>") && html.contains("<td>api</td>"),
            "{html}"
        );
        assert!(html.contains(">Error<") && !html.contains("<b>"));
        assert!(html.find("boom").unwrap() < html.find("fine").unwrap());
        let html = drawn(json!({ "sortOrder": "Ascending", "enableLogDetails": false }));
        assert!(html.find("boom").unwrap() > html.find("fine").unwrap());
        assert!(!html.contains("<details") && !html.contains("Only the newest"));
        let many = json!({ "displayedFields": ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] });
        assert!(drawn(many).contains("Label columns left out: 2"));
        assert!(drawn(json!({})).contains("href=\"#p-l2000\""));
        assert!(!drawn(json!({})).contains("download="));
        assert!(drawn(json!({ "allowDownload": true })).contains("data:text/tab-separated-values"));
    }
}
