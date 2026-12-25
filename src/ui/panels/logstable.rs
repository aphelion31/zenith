//! Log lines as a table: time, severity, chosen labels as columns and the line.
//! Dependencies: frame, askama. Main: `draw`. Side effects: None.

use std::fmt::Write as _;

use askama::Template;
use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::{Panel, severity};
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
    cells: Vec<&'a str>,
    line: &'a str,
    labels: &'a Labels,
}

#[derive(Template)]
#[template(path = "panel_logstable.html")]
struct View<'a> {
    link: bool,
    overflow: bool,
    id: &'a str,
    title: &'a str,
    columns: Vec<&'a str>,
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
        for (ms, line) in times.iter().zip(text) {
            let (Some(ms), Some(line)) = (*ms, line.as_deref()) else {
                continue;
            };
            let (severity, level) = severity(line);
            rows.push(Row {
                ms,
                t: ms / 1000,
                at: clock(ms / 1000, true),
                severity,
                level: level.class(),
                cells: columns
                    .iter()
                    .map(|c| labels.get(*c).map_or("", String::as_str))
                    .collect(),
                line,
                labels,
            });
        }
    }
    // The newest lines are kept, whichever way they are then shown.
    rows.sort_by_key(|r| std::cmp::Reverse(r.ms));
    let cut = rows.len() > MAX_ROWS;
    rows.truncate(MAX_ROWS);
    if options["sortOrder"] == "Ascending" {
        rows.reverse();
    }
    let download = (options["allowDownload"] == true).then(|| file(&rows));
    View {
        download,
        id: panel.id,
        title: panel.title,
        columns,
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
