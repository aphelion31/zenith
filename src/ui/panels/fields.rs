//! The editor boxes of the panel kinds that live in this folder, and writing them back.
//! Dependencies: askama (templates/panel_fields.html). Main: `form`, `apply`. Side effects: None.

use std::collections::HashMap;

use askama::Template;
use serde_json::{Value, json};

enum Input {
    Flag(bool),
    Text,
    Number,
    /// A number that may have a sign and decimals.
    Decimal,
    /// Several words, separated by commas.
    List,
    /// Written as JSON. What does not parse is kept as text, so nothing typed is lost.
    Json,
    /// (stored value, label). The first is the default.
    Choice(&'static [(&'static str, &'static str)]),
}

/// (path below `options`, label, input).
type Spec = (&'static str, &'static str, Input);

fn specs(kind: &str) -> &'static [Spec] {
    match kind {
        "alertlist" => &[
            (
                "viewMode",
                "Show",
                Input::Choice(&[("list", "Rules"), ("stat", "Number of alerts")]),
            ),
            ("maxItems", "Most rules shown", Input::Number),
            (
                "sortOrder",
                "Order",
                Input::Choice(&[
                    ("1", "Name, A to Z"),
                    ("2", "Name, Z to A"),
                    ("3", "Most urgent first"),
                    ("4", "Oldest alert first"),
                    ("5", "Newest alert first"),
                ]),
            ),
            ("alertName", "Rule name contains", Input::Text),
            (
                "alertInstanceLabelFilter",
                "Alert labels, such as {team=\"db\"}",
                Input::Text,
            ),
            ("folder.uid", "Folder uid", Input::Text),
            ("datasource", "Data source name or uid", Input::Text),
            (
                "statColorMode",
                "Colour of the number",
                Input::Choice(&[
                    ("value", "The number"),
                    ("background", "The number and its box"),
                    ("none", "No colour"),
                ]),
            ),
            ("statThresholds", "Thresholds of the number, as JSON", Input::Json),
            (
                "statValueMappings",
                "Value mappings of the number, as JSON",
                Input::Json,
            ),
            ("dashboardAlerts", "Only alerts of this dashboard", Input::Flag(false)),
            (
                "groupMode",
                "Grouping",
                Input::Choice(&[("default", "By rule"), ("custom", "By labels")]),
            ),
            ("groupBy", "Labels to group by", Input::List),
            ("stateFilter.firing", "Firing", Input::Flag(true)),
            ("stateFilter.pending", "Pending", Input::Flag(true)),
            ("stateFilter.recovering", "Recovering", Input::Flag(false)),
            ("stateFilter.noData", "No data", Input::Flag(false)),
            ("stateFilter.error", "Error", Input::Flag(true)),
            ("stateFilter.normal", "Normal", Input::Flag(false)),
        ],
        "annolist" => &[
            ("limit", "Most annotations shown", Input::Number),
            ("tags", "Tags", Input::List),
            ("onlyFromThisDashboard", "Only from this dashboard", Input::Flag(false)),
            ("onlyInTimeRange", "Only in the time range", Input::Flag(false)),
            ("showUser", "Show who wrote it", Input::Flag(true)),
            ("showTime", "Show the time", Input::Flag(true)),
            ("showTags", "Show tags", Input::Flag(true)),
            ("navigateToPanel", "Link opens the panel alone", Input::Flag(true)),
            (
                "navigateBefore",
                "Link shows this long before, such as 10m",
                Input::Text,
            ),
            ("navigateAfter", "Link shows this long after", Input::Text),
        ],
        "dashlist" => &[
            ("showStarred", "Starred dashboards", Input::Flag(true)),
            ("showSearch", "Search results", Input::Flag(false)),
            ("showRecentlyViewed", "Recently viewed", Input::Flag(false)),
            ("showHeadings", "Headings", Input::Flag(true)),
            ("showFolderNames", "Folder names", Input::Flag(true)),
            ("maxItems", "Most dashboards shown", Input::Number),
            ("query", "Search for a title", Input::Text),
            ("tags", "Search tags", Input::List),
            ("folderUID", "Search in folder uid", Input::Text),
            ("keepTime", "Links keep the time range", Input::Flag(false)),
            ("includeVars", "Links keep variables", Input::Flag(false)),
        ],
        "news" => &[("feedUrl", "Feed address, RSS or Atom", Input::Text)],
        "logstable" => &[
            (
                "sortOrder",
                "Order",
                Input::Choice(&[("Descending", "Newest first"), ("Ascending", "Oldest first")]),
            ),
            ("displayedFields", "Labels shown as columns", Input::List),
            ("wrapText", "Wrap long lines", Input::Flag(false)),
            ("enableLogDetails", "Show all labels of a line", Input::Flag(true)),
            ("allowDownload", "Offer the lines as a file", Input::Flag(false)),
        ],
        "debug" => &[(
            "mode",
            "Show",
            Input::Choice(&[
                ("render", "Results"),
                ("State", "Panel JSON"),
                ("ThrowError", "A test error"),
            ]),
        )],
        "live" => &[
            (
                "channel.scope",
                "Channel kind",
                Input::Choice(&[("stream", "Stream"), ("dashboard", "Dashboard changes")]),
            ),
            ("channel.namespace", "Stream name", Input::Text),
            ("channel.path", "Dashboard uid", Input::Text),
            (
                "display",
                "Messages as",
                Input::Choice(&[
                    ("raw", "One line each"),
                    ("json", "Indented JSON"),
                    ("none", "Count only"),
                ]),
            ),
        ],
        "status-history" => &[
            (
                "showValue",
                "Text in cells",
                Input::Choice(&[("auto", "Shown"), ("never", "Hidden")]),
            ),
            ("rowHeight", "Box height, 0.1 to 1", Input::Decimal),
            ("colWidth", "Box width, 0.1 to 1", Input::Decimal),
            ("lineWidth", "Outline width", Input::Number),
            ("fillOpacity", "Fill strength, 10 to 100", Input::Number),
            ("perPage", "Series per page", Input::Number),
        ],
        "trend" => &[
            ("xField", "Column along the bottom", Input::Text),
            (
                "lineStyle.fill",
                "Line style",
                Input::Choice(&[
                    ("", "One per series"),
                    ("solid", "Solid"),
                    ("dash", "Dashed"),
                    ("dot", "Dotted"),
                ]),
            ),
            ("lineWidth", "Line width, 1 to 6", Input::Number),
        ],
        "xychart" => &[
            ("xField", "Column along the bottom", Input::Text),
            (
                "show",
                "Draw",
                Input::Choice(&[("points", "Points"), ("lines", "Lines"), ("points+lines", "Both")]),
            ),
            ("pointSize.fixed", "Point size", Input::Number),
            ("sizeField", "Column that sizes the points", Input::Text),
            ("pointSize.min", "Smallest point", Input::Number),
            ("pointSize.max", "Largest point", Input::Number),
            (
                "pointShape",
                "Point shape",
                Input::Choice(&[
                    ("", "One per series"),
                    ("circle", "Circle"),
                    ("square", "Square"),
                    ("triangle", "Triangle"),
                    ("diamond", "Diamond"),
                ]),
            ),
            (
                "lineStyle.fill",
                "Line style",
                Input::Choice(&[
                    ("", "One per series"),
                    ("solid", "Solid"),
                    ("dash", "Dashed"),
                    ("dot", "Dotted"),
                ]),
            ),
            ("lineWidth", "Line width, 1 to 6", Input::Number),
        ],
        "candlestick" => &[
            (
                "mode",
                "Show",
                Input::Choice(&[
                    ("candles+volume", "Prices and volume"),
                    ("candles", "Prices"),
                    ("volume", "Volume"),
                ]),
            ),
            (
                "candleStyle",
                "Style",
                Input::Choice(&[("candles", "Candles"), ("ohlcbars", "Bars with ticks")]),
            ),
            (
                "colorStrategy",
                "Rose or fell compared with",
                Input::Choice(&[("open-close", "The open"), ("close-close", "The close before")]),
            ),
            ("fields.open", "Open column", Input::Text),
            ("fields.high", "High column", Input::Text),
            ("fields.low", "Low column", Input::Text),
            ("fields.close", "Close column", Input::Text),
            ("fields.volume", "Volume column", Input::Text),
            (
                "colors.up",
                "Colour when rose",
                Input::Choice(&[
                    ("", "Green"),
                    ("blue", "Blue"),
                    ("purple", "Purple"),
                    ("orange", "Orange"),
                    ("red", "Red"),
                ]),
            ),
            (
                "colors.down",
                "Colour when fell",
                Input::Choice(&[
                    ("", "Red"),
                    ("orange", "Orange"),
                    ("purple", "Purple"),
                    ("blue", "Blue"),
                    ("green", "Green"),
                ]),
            ),
            (
                "includeAllFields",
                "Draw the other number columns as lines",
                Input::Flag(false),
            ),
        ],
        "canvas" => &[(
            "root.elements",
            "Elements as a JSON list, each with type, name, config.text and placement",
            Input::Json,
        )],
        "geomap" => &[
            ("view.lat", "Latitude in the middle", Input::Decimal),
            ("view.lon", "Longitude in the middle", Input::Decimal),
            ("view.zoom", "Zoom, 1 shows the world", Input::Decimal),
        ],
        _ => &[],
    }
}

struct Field {
    name: String,
    label: &'static str,
    /// `flag`, `choice`, `number` or `text`.
    control: &'static str,
    value: String,
    checked: bool,
    choices: &'static [(&'static str, &'static str)],
}

#[derive(Template)]
#[template(path = "panel_fields.html")]
struct View<'a> {
    kind: &'a str,
    fields: Vec<Field>,
}

fn get<'a>(panel: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(&panel["options"], |v, key| &v[key])
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(list) => list.iter().map(shown).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    }
}

/// The boxes for the panel's kind, empty for kinds handled elsewhere.
pub fn form(panel: &Value) -> askama::Result<String> {
    let kind = panel["type"].as_str().unwrap_or_default();
    let fields: Vec<Field> = specs(kind)
        .iter()
        .map(|(path, label, input)| {
            let stored = get(panel, path);
            let (control, checked, choices) = match input {
                Input::Flag(default) => ("flag", stored.as_bool().unwrap_or(*default), &[][..]),
                Input::Choice(choices) => ("choice", false, *choices),
                Input::Number => ("number", false, &[][..]),
                Input::Json => ("json", false, &[][..]),
                Input::Text | Input::List | Input::Decimal => ("text", false, &[][..]),
            };
            Field {
                name: format!("o.{path}"),
                label,
                control,
                value: match input {
                    Input::Json if !stored.is_null() && !stored.is_string() => {
                        serde_json::to_string_pretty(stored).unwrap_or_default()
                    }
                    _ => shown(stored),
                },
                checked,
                choices,
            }
        })
        .collect();
    if fields.is_empty() {
        return Ok(String::new());
    }
    View { kind, fields }.render()
}

/// Writes the boxes into `options`, only when they were drawn for the kind now chosen.
pub fn apply(panel: &mut Value, form: &HashMap<String, String>) {
    let kind = panel["type"].as_str().unwrap_or_default().to_owned();
    if form.get("o-kind") != Some(&kind) {
        return;
    }
    for (path, _, input) in specs(&kind) {
        let typed = form.get(&format!("o.{path}")).map(|v| v.trim()).unwrap_or_default();
        let value = match input {
            Input::Flag(_) => json!(!typed.is_empty()),
            Input::Number => typed.parse::<u64>().map_or(Value::Null, |n| json!(n)),
            Input::List => json!(
                typed
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
            ),
            Input::Choice(_) => typed.parse::<u64>().map_or_else(|_| json!(typed), |n| json!(n)),
            Input::Text => json!(typed),
            Input::Decimal => typed.parse::<f64>().map_or(Value::Null, |n| json!(n)),
            Input::Json if typed.is_empty() => Value::Null,
            Input::Json => serde_json::from_str(typed).unwrap_or_else(|_| json!(typed)),
        };
        let mut slot = &mut panel["options"];
        for key in path.split('.') {
            if !slot.is_object() {
                *slot = json!({});
            }
            slot = &mut slot[key];
        }
        *slot = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_form_shows_comes_back_unchanged() {
        let panel = json!({ "type": "alertlist", "options": {
            "sortOrder": 3, "folder": { "uid": "f" }, "groupBy": ["a", "b"], "stateFilter": { "firing": false } } });
        let html = form(&panel).unwrap();
        assert!(
            html.contains("name=\"o.folder.uid\"") && html.contains("value=\"a, b\""),
            "{html}"
        );
        let sent = [
            ("o-kind", "alertlist"),
            ("o.sortOrder", "3"),
            ("o.folder.uid", "f"),
            ("o.groupBy", "a, b"),
            ("o.stateFilter.pending", "on"),
        ];
        let sent = sent.map(|(k, v)| (k.to_owned(), v.to_owned())).into();
        let mut out = json!({ "type": "alertlist" });
        apply(&mut out, &sent);
        assert_eq!(out["options"]["sortOrder"], 3);
        assert_eq!(out["options"]["folder"]["uid"], "f");
        assert_eq!(out["options"]["groupBy"], json!(["a", "b"]));
        assert_eq!(out["options"]["stateFilter"]["pending"], true);
        assert_eq!(out["options"]["stateFilter"]["firing"], false);
    }

    #[test]
    fn boxes_of_another_kind_change_nothing() {
        let sent = [("o-kind".to_owned(), "dashlist".to_owned())].into();
        let mut panel = json!({ "type": "annolist", "options": { "limit": 5 } });
        apply(&mut panel, &sent);
        assert_eq!(panel["options"], json!({ "limit": 5 }));
        assert!(form(&json!({ "type": "timeseries" })).unwrap().is_empty());
    }
}
