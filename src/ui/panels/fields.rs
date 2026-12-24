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

/// (path below `options`, or from the panel when it starts with `fieldConfig.`, label, input).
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
        "timeseries" => &[
            (
                "fieldConfig.defaults.custom.drawStyle",
                "Draw as",
                Input::Choice(&[("line", "Lines"), ("bars", "Bars"), ("points", "Points")]),
            ),
            (
                "fieldConfig.defaults.custom.lineInterpolation",
                "Line shape",
                Input::Choice(&[
                    ("linear", "Straight"),
                    ("smooth", "Smooth"),
                    ("stepBefore", "Step before"),
                    ("stepAfter", "Step after"),
                ]),
            ),
            ("fieldConfig.defaults.custom.lineWidth", "Line width", Input::Number),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill, 0 to 100",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.showPoints",
                "Points",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
            (
                "fieldConfig.defaults.custom.spanNulls",
                "Join over missing values",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.stacking.mode",
                "Stacking",
                Input::Choice(&[("none", "Off"), ("normal", "Added up"), ("percent", "Share of 100")]),
            ),
            (
                "fieldConfig.defaults.custom.scaleDistribution.type",
                "Scale",
                Input::Choice(&[
                    ("linear", "Linear"),
                    ("log", "Logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.axisSoftMin",
                "Scale reaches at least down to",
                Input::Decimal,
            ),
            (
                "fieldConfig.defaults.custom.axisSoftMax",
                "Scale reaches at least up to",
                Input::Decimal,
            ),
            (
                "fieldConfig.defaults.custom.axisPlacement",
                "Axis",
                Input::Choice(&[("auto", "Left"), ("right", "Right"), ("hidden", "Hidden")]),
            ),
            ("fieldConfig.defaults.custom.axisLabel", "Axis label", Input::Text),
            (
                "fieldConfig.defaults.custom.thresholdsStyle.mode",
                "Thresholds",
                Input::Choice(&[
                    ("off", "Not drawn"),
                    ("line", "Lines"),
                    ("area", "Areas"),
                    ("line+area", "Lines and areas"),
                ]),
            ),
            (
                "legend.displayMode",
                "Legend",
                Input::Choice(&[("list", "List"), ("table", "Table"), ("hidden", "Hidden")]),
            ),
            (
                "legend.placement",
                "Legend place",
                Input::Choice(&[("bottom", "Below"), ("right", "Right")]),
            ),
            ("legend.calcs", "Legend values, such as min, max, mean", Input::List),
            (
                "tooltip.mode",
                "Values on hover",
                Input::Choice(&[("multi", "Shown"), ("none", "Off")]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "barchart" => &[
            (
                "stacking",
                "Stacking",
                Input::Choice(&[("none", "Off"), ("normal", "Added up"), ("percent", "Share of 100")]),
            ),
            (
                "showValue",
                "Values written on the drawing",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
            (
                "legend.displayMode",
                "Legend",
                Input::Choice(&[("list", "List"), ("table", "Table"), ("hidden", "Hidden")]),
            ),
            (
                "legend.placement",
                "Legend place",
                Input::Choice(&[("bottom", "Below"), ("right", "Right")]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "stat" => &[
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                ]),
            ),
            (
                "graphMode",
                "Trend line",
                Input::Choice(&[("area", "Shown"), ("none", "Off")]),
            ),
            (
                "colorMode",
                "Colour",
                Input::Choice(&[
                    ("value", "The value"),
                    ("background", "The background"),
                    ("none", "None"),
                ]),
            ),
            (
                "justifyMode",
                "Alignment",
                Input::Choice(&[("auto", "Start"), ("center", "Centre")]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            (
                "textMode",
                "Text",
                Input::Choice(&[
                    ("auto", "Name and value"),
                    ("value", "Value"),
                    ("name", "Name"),
                    ("none", "Nothing"),
                ]),
            ),
            ("showPercentChange", "Show the change in percent", Input::Flag(false)),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "gauge" => &[
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                ]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            ("showThresholdMarkers", "Show threshold bands", Input::Flag(true)),
            ("showThresholdLabels", "Write threshold values", Input::Flag(false)),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "bargauge" => &[
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                ]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            (
                "displayMode",
                "Bar",
                Input::Choice(&[("basic", "Solid"), ("lcd", "Cells")]),
            ),
            ("showUnfilled", "Show the unfilled part", Input::Flag(true)),
            (
                "namePlacement",
                "Name",
                Input::Choice(&[("auto", "Above"), ("left", "Left"), ("hidden", "Hidden")]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "piechart" => &[
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                ]),
            ),
            ("pieType", "Shape", Input::Choice(&[("pie", "Pie"), ("donut", "Donut")])),
            ("displayLabels", "Words on slices: name, value, percent", Input::List),
            (
                "legend.displayMode",
                "Legend",
                Input::Choice(&[("list", "List"), ("table", "Table"), ("hidden", "Hidden")]),
            ),
            (
                "legend.placement",
                "Legend place",
                Input::Choice(&[("bottom", "Below"), ("right", "Right")]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "table" => &[
            ("showHeader", "Show the header", Input::Flag(true)),
            (
                "fieldConfig.defaults.custom.filterable",
                "Filter boxes",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.type",
                "Cells",
                Input::Choice(&[
                    ("auto", "Text"),
                    ("color-background", "Coloured background"),
                    ("gauge", "Bar"),
                    ("json-view", "JSON"),
                ]),
            ),
            (
                "cellHeight",
                "Row height",
                Input::Choice(&[("sm", "Small"), ("md", "Medium"), ("lg", "Large")]),
            ),
            ("footer.show", "Footer", Input::Flag(false)),
            ("footer.reducer", "Footer values, such as sum, mean", Input::List),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "histogram" => &[
            ("bucketSize", "Step size", Input::Decimal),
            ("bucketOffset", "Steps start at", Input::Decimal),
            ("bucketCount", "Number of steps", Input::Number),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
        ],
        "heatmap" => &[
            ("calculate", "Count readings by value", Input::Flag(false)),
            (
                "color.scheme",
                "Hue",
                Input::Choice(&[
                    ("", "Plum"),
                    ("Blues", "Teal"),
                    ("Greens", "Green"),
                    ("Oranges", "Amber"),
                    ("Reds", "Red"),
                    ("Greys", "Grey"),
                ]),
            ),
        ],
        "state-timeline" => &[
            ("mergeValues", "Join equal states", Input::Flag(true)),
            (
                "showValue",
                "Values written on the drawing",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
        ],
        "logs" => &[
            ("showTime", "Show the time", Input::Flag(true)),
            ("showLabels", "Show labels", Input::Flag(true)),
            ("wrapLogMessage", "Wrap long lines", Input::Flag(true)),
            ("prettifyLogMessage", "Lay out JSON lines", Input::Flag(false)),
            (
                "sortOrder",
                "Order",
                Input::Choice(&[("Descending", "Newest first"), ("Ascending", "Oldest first")]),
            ),
            (
                "dedupStrategy",
                "Fold repeated lines",
                Input::Choice(&[
                    ("none", "No"),
                    ("exact", "Same text"),
                    ("numbers", "Same apart from numbers"),
                    ("signature", "Same punctuation"),
                ]),
            ),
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

/// The keys that lead from the panel to a spec's value, a number picks from a list.
fn keys(path: &str) -> impl Iterator<Item = &str> {
    let root = (!path.starts_with("fieldConfig.")).then_some("options");
    root.into_iter().chain(path.split('.'))
}

fn get<'a>(panel: &'a Value, path: &str) -> &'a Value {
    keys(path).fold(panel, |v, key| match key.parse::<usize>() {
        Ok(at) => &v[at],
        Err(_) => &v[key],
    })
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
        // A box left at its default adds nothing to a panel that never had the setting.
        let default = match input {
            // A cleared checkbox is an answer, so it is always written.
            Input::Flag(_) => false,
            Input::Choice(choices) => typed.is_empty() || choices.first().is_some_and(|c| c.0 == typed),
            _ => typed.is_empty(),
        };
        if default && get(panel, path).is_null() {
            continue;
        }
        let value = match input {
            Input::Flag(_) => json!(!typed.is_empty()),
            Input::Number => typed.parse::<u64>().map_or(Value::Null, |n| json!(n)),
            Input::Decimal => typed.parse::<f64>().map_or(Value::Null, |n| json!(n)),
            Input::List => json!(
                typed
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
            ),
            Input::Choice(_) => typed.parse::<u64>().map_or_else(|_| json!(typed), |n| json!(n)),
            Input::Text => json!(typed),
            Input::Json if typed.is_empty() => Value::Null,
            Input::Json => serde_json::from_str(typed).unwrap_or_else(|_| json!(typed)),
        };
        let mut slot = &mut *panel;
        for key in keys(path) {
            slot = match key.parse::<usize>() {
                Ok(at) => {
                    if !slot.as_array().is_some_and(|list| list.len() > at) {
                        *slot = Value::Array(vec![Value::Null; at + 1]);
                    }
                    &mut slot[at]
                }
                Err(_) => {
                    if !slot.is_object() {
                        *slot = json!({});
                    }
                    &mut slot[key]
                }
            };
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
        assert!(form(&json!({ "type": "text" })).unwrap().is_empty());
    }

    #[test]
    fn drawing_options_are_offered_and_written_where_panels_keep_them() {
        let mut panel = json!({ "type": "timeseries" });
        assert!(
            form(&panel)
                .unwrap()
                .contains("o.fieldConfig.defaults.custom.stacking.mode")
        );
        let sent: HashMap<String, String> = [
            ("o-kind", "timeseries"),
            ("o.fieldConfig.defaults.custom.stacking.mode", "percent"),
            ("o.fieldConfig.defaults.custom.drawStyle", "line"),
            ("o.fieldConfig.defaults.min", "-1.5"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        apply(&mut panel, &sent);
        assert_eq!(
            panel["fieldConfig"]["defaults"],
            json!({ "custom": { "spanNulls": false, "stacking": { "mode": "percent" } }, "min": -1.5 })
        );
        let mut stat = json!({ "type": "stat" });
        let sent: HashMap<String, String> = [("o-kind", "stat"), ("o.reduceOptions.calcs.0", "max")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        apply(&mut stat, &sent);
        assert_eq!(stat["options"]["reduceOptions"]["calcs"], json!(["max"]));
    }
}
