//! The panel editor's standard options: thresholds, value mappings, colour, name, links, panel and
//! query options, and field overrides. A section is only written when its boxes changed, so what
//! the form cannot say stays as it is. Dependencies: askama (templates/panel_standard.html).
//! Main: `form`, `apply`. Side effects: None.

use std::collections::HashMap;

use askama::Template;
use serde_json::{Map, Value, json};

use super::fields;
use crate::ui::options;

type Choices<'a> = &'a [(&'a str, &'a str)];

const MODES: Choices<'static> = &[("absolute", "Values"), ("percentage", "Percent of the range")];
const MAPPINGS: Choices<'static> = &[
    ("value", "A value"),
    ("range", "A range"),
    ("regex", "A regular expression"),
    ("special", "Special: null, nan, null+nan, true, false, empty"),
];
const DIRECTIONS: Choices<'static> = &[("h", "Side by side"), ("v", "Below each other")];
const MATCHERS: Choices<'static> = &[
    ("byName", "Field with the name"),
    ("byNames", "Fields with the names, separated by commas"),
    ("byRegexp", "Fields matching the expression"),
    ("byType", "Fields of the type"),
    ("byFrameRefID", "Fields of the query"),
    ("byTypes", "Fields of the types, separated by commas"),
    ("numeric", "Fields with numbers"),
    ("time", "Time fields"),
    ("firstTimeField", "The first time field"),
    ("byValue", "Fields by a calculation, such as max gt 5"),
];
/// What an override can set here, the same as the defaults offer.
const PROPERTIES: Choices<'static> = &[
    ("", "Nothing"),
    ("displayName", "Display name"),
    ("unit", "Unit"),
    ("min", "Lowest"),
    ("max", "Highest"),
    ("decimals", "Decimals"),
    ("noValue", "Text for no value"),
    ("color", "Colour: mode, then the colour"),
    ("thresholds", "Thresholds: value and colour a line, base for the first"),
    ("mappings", "Mappings: kind match = text | colour"),
    ("links", "Data links: title | address | new"),
];

struct Input {
    name: String,
    label: &'static str,
    /// `line`, `text`, `tick` or `choice`.
    shape: &'static str,
    value: String,
    options: Vec<(String, String)>,
    /// Suggestions for a line.
    list: &'static str,
}

fn input(name: String, label: &'static str, shape: &'static str, value: String) -> Input {
    Input {
        name,
        label,
        shape,
        value,
        options: Vec::new(),
        list: "",
    }
}

fn line(name: String, label: &'static str, value: String) -> Input {
    input(name, label, "line", value)
}

fn tick(name: String, label: &'static str, on: bool) -> Input {
    input(name, label, "tick", if on { "true".into() } else { String::new() })
}

fn colour(name: String, value: String) -> Input {
    Input {
        list: "colour-list",
        ..line(name, "Colour", value)
    }
}

fn choice(name: String, label: &'static str, choices: Choices<'_>, value: String) -> Input {
    let mut options: Vec<(String, String)> = choices.iter().map(|&(v, l)| (v.into(), l.into())).collect();
    // A value the list does not know is offered as it is, so saving keeps it.
    if !options.iter().any(|o| o.0 == value) {
        options.push((value.clone(), value.clone()));
    }
    Input {
        options,
        ..input(name, label, "choice", value)
    }
}

struct Group {
    legend: String,
    inputs: Vec<Input>,
}

struct Section {
    title: &'static str,
    open: bool,
    groups: Vec<Group>,
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn number(typed: &str) -> Value {
    if let Ok(whole) = typed.parse::<i64>() {
        return json!(whole);
    }
    typed.parse::<f64>().map_or(Value::Null, |n| json!(n))
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Sets a key of an object, `null` and empty text remove it.
fn put(target: &mut Value, key: &str, value: Value) {
    if !target.is_object() {
        *target = json!({});
    }
    if let Some(map) = target.as_object_mut() {
        if value.is_null() || value == "" {
            map.remove(key);
        } else {
            map.insert(key.into(), value);
        }
    }
}

// ---- thresholds

/// (value, colour), the value empty for the base step.
fn steps(thresholds: &Value) -> Vec<(String, String)> {
    list(&thresholds["steps"])
        .iter()
        .map(|s| (text(&s["value"]), text(&s["color"])))
        .collect()
}

fn thresholds_of(mode: &str, rows: impl Iterator<Item = (String, String)>) -> Value {
    let mut steps: Vec<(Option<f64>, Value)> = rows
        .filter(|(value, color)| !value.is_empty() || !color.is_empty())
        .map(|(value, color)| {
            let value = number(&value);
            (value.as_f64(), json!({ "value": value, "color": color }))
        })
        .collect();
    // The base step, without a value, comes first.
    steps.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    json!({ "mode": mode, "steps": steps.into_iter().map(|s| s.1).collect::<Vec<_>>() })
}

// ---- value mappings

#[derive(Default, Clone)]
struct Mapping {
    kind: String,
    matched: String,
    from: String,
    to: String,
    text: String,
    color: String,
}

fn mappings(stored: &Value) -> Vec<Mapping> {
    let row = |kind: &str, matched: String, result: &Value| Mapping {
        kind: kind.into(),
        matched,
        text: text(&result["text"]),
        color: text(&result["color"]),
        ..Mapping::default()
    };
    let mut rows = Vec::new();
    for mapping in list(stored) {
        let options = &mapping["options"];
        match mapping["type"].as_str().unwrap_or_default() {
            "value" => {
                let mut all: Vec<(&String, &Value)> = options.as_object().into_iter().flatten().collect();
                all.sort_by_key(|(_, result)| result["index"].as_u64());
                rows.extend(all.into_iter().map(|(k, result)| row("value", k.clone(), result)));
            }
            "range" => rows.push(Mapping {
                from: text(&options["from"]),
                to: text(&options["to"]),
                ..row("range", String::new(), &options["result"])
            }),
            "regex" => rows.push(row("regex", text(&options["pattern"]), &options["result"])),
            kind => rows.push(row(kind, text(&options["match"]), &options["result"])),
        }
    }
    rows
}

fn mappings_of(rows: impl Iterator<Item = Mapping>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let rows = rows.filter(|r| {
        [&r.matched, &r.from, &r.to, &r.text, &r.color]
            .iter()
            .any(|v| !v.is_empty())
    });
    for (index, row) in rows.enumerate() {
        let mut result = json!({ "index": index });
        put(&mut result, "text", json!(row.text));
        put(&mut result, "color", json!(row.color));
        match row.kind.as_str() {
            "range" => out.push(json!({ "type": "range",
                "options": { "from": number(&row.from), "to": number(&row.to), "result": result } })),
            "regex" => out.push(json!({ "type": "regex",
                "options": { "pattern": row.matched, "result": result } })),
            "special" => out.push(json!({ "type": "special",
                "options": { "match": row.matched, "result": result } })),
            _ => {
                // Values that follow each other share one mapping.
                if out.last().is_none_or(|last| last["type"] != "value") {
                    out.push(json!({ "type": "value", "options": {} }));
                }
                if let Some(last) = out.last_mut() {
                    last["options"][row.matched.as_str()] = result;
                }
            }
        }
    }
    Value::Array(out)
}

// ---- links

/// (title, address, new tab)
fn links(stored: &Value) -> Vec<(String, String, bool)> {
    list(stored)
        .iter()
        .map(|l| (text(&l["title"]), text(&l["url"]), l["targetBlank"] == true))
        .collect()
}

/// Writes rows over the stored links, which keep what the boxes do not say.
fn links_of(old: &Value, rows: impl Iterator<Item = (usize, (String, String, bool))>) -> Value {
    let kept = rows.filter(|(_, (title, url, _))| !title.is_empty() || !url.is_empty());
    let links = kept.map(|(i, (title, url, new_tab))| {
        let mut link = list(old).get(i).cloned().unwrap_or_else(|| json!({}));
        put(&mut link, "title", json!(title));
        put(&mut link, "url", json!(url));
        put(
            &mut link,
            "targetBlank",
            if new_tab { json!(true) } else { Value::Null },
        );
        link
    });
    Value::Array(links.collect())
}

// ---- override properties as text

fn known(id: &str) -> bool {
    !id.is_empty() && PROPERTIES.iter().any(|p| p.0 == id)
}

fn property_text(id: &str, value: &Value) -> String {
    let joined = |lines: Vec<String>| lines.join("\n");
    match id {
        "color" => format!("{} {}", text(&value["mode"]), text(&value["fixedColor"]))
            .trim()
            .to_owned(),
        "thresholds" => {
            let mut lines: Vec<String> = steps(value)
                .into_iter()
                .map(|(at, color)| {
                    let at = if at.is_empty() { "base".into() } else { at };
                    format!("{at} {color}")
                })
                .collect();
            if value["mode"] == "percentage" {
                lines.insert(0, "percentage".into());
            }
            joined(lines)
        }
        "mappings" => joined(
            mappings(value)
                .into_iter()
                .map(|m| {
                    let matched = match m.kind.as_str() {
                        "range" => format!("{}..{}", m.from, m.to),
                        _ => m.matched,
                    };
                    let line = format!("{} {matched} = {} | {}", m.kind, m.text, m.color);
                    line.trim_end_matches([' ', '|']).to_owned()
                })
                .collect(),
        ),
        "links" => joined(
            links(value)
                .into_iter()
                .map(|(title, url, new)| format!("{title} | {url}{}", if new { " | new" } else { "" }))
                .collect(),
        ),
        _ => text(value),
    }
}

fn property_value(id: &str, typed: &str, old: &Value) -> Value {
    let lines = || typed.lines().map(str::trim).filter(|l| !l.is_empty());
    match id {
        "min" | "max" | "decimals" => number(typed),
        "color" => {
            let (mode, fixed) = typed.split_once(' ').unwrap_or((typed, ""));
            let mut color = json!({ "mode": mode });
            put(&mut color, "fixedColor", json!(fixed.trim()));
            color
        }
        "thresholds" => {
            let mode = match lines().any(|l| l == "percentage") {
                true => "percentage",
                false => "absolute",
            };
            let rows = lines().filter(|l| *l != "percentage").map(|line| {
                let (at, color) = line.split_once(' ').unwrap_or((line, ""));
                let at = if at == "base" { "" } else { at };
                (at.to_owned(), color.trim().to_owned())
            });
            thresholds_of(mode, rows)
        }
        "mappings" => mappings_of(lines().map(|line| {
            let (left, right) = line.split_once(" = ").unwrap_or((line, ""));
            let (kind, matched) = left.split_once(' ').unwrap_or((left, ""));
            let (shown, color) = right.rsplit_once(" | ").unwrap_or((right, ""));
            let (from, to) = match kind {
                "range" => matched.split_once("..").unwrap_or((matched, "")),
                _ => ("", ""),
            };
            Mapping {
                kind: kind.into(),
                matched: if kind == "range" { String::new() } else { matched.into() },
                from: from.into(),
                to: to.into(),
                text: shown.into(),
                color: color.into(),
            }
        })),
        "links" => links_of(
            old,
            lines().enumerate().map(|(i, line)| {
                let mut parts = line.split(" | ").map(str::trim);
                let title = parts.next().unwrap_or_default().to_owned();
                let url = parts.next().unwrap_or_default().to_owned();
                (i, (title, url, parts.next() == Some("new")))
            }),
        ),
        _ => json!(typed),
    }
}

fn matcher_text(matcher: &Value) -> String {
    match &matcher["options"] {
        options if matcher["id"] == "byNames" => {
            let names: Vec<String> = list(&options["names"]).iter().map(text).collect();
            names.join(", ")
        }
        options if matcher["id"] == "byTypes" && options.is_array() => {
            let types: Vec<String> = list(options).iter().map(text).collect();
            types.join(", ")
        }
        options if matcher["id"] == "byValue" && options.is_object() => {
            let parts = [&options["reducer"], &options["op"], &options["value"]].map(text);
            parts.join(" ").trim().to_owned()
        }
        options => text(options),
    }
}

fn matcher_of(id: &str, typed: &str) -> Value {
    let options = match id {
        "byNames" => {
            let names: Vec<&str> = typed.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
            json!({ "mode": "include", "names": names })
        }
        "byTypes" => json!(
            typed
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
        ),
        "byValue" if !typed.starts_with('{') => {
            let mut words = typed.split_whitespace();
            let (reducer, op) = (words.next(), words.next());
            json!({ "reducer": reducer, "op": op, "value": words.next().and_then(|v| v.parse::<f64>().ok()) })
        }
        _ if typed.starts_with(['{', '[']) => serde_json::from_str(typed).unwrap_or_else(|_| json!(typed)),
        _ => json!(typed),
    };
    json!({ "id": id, "options": options })
}

/// The properties of an override that have boxes: the ones every panel has and the drawing
/// settings of its kind.
fn editable<'a>(one: &'a Value, drawing: &[(&str, String)]) -> Vec<&'a Value> {
    let offered = |id: &str| known(id) || drawing.iter().any(|d| d.0 == id);
    list(&one["properties"])
        .iter()
        .filter(|p| p["id"].as_str().is_some_and(offered))
        .collect()
}

// ---- the form

fn sections(panel: &Value) -> Vec<Section> {
    let defaults = &panel["fieldConfig"]["defaults"];
    let group = |legend: String, inputs: Vec<Input>| Group { legend, inputs };

    let stored = steps(&defaults["thresholds"]);
    let mode = defaults["thresholds"]["mode"].as_str().unwrap_or("absolute");
    let mut thresholds = vec![group(
        "Read the values as".into(),
        vec![choice("std.th.mode".into(), "Mode", MODES, mode.into())],
    )];
    for i in 0..=stored.len() {
        let (value, color) = stored.get(i).cloned().unwrap_or_default();
        let legend = if i == stored.len() {
            "Another step".into()
        } else {
            format!("Step {}", i + 1)
        };
        thresholds.push(group(
            legend,
            vec![
                line(format!("std.th{i}.value"), "From value, empty for the base", value),
                colour(format!("std.th{i}.color"), color),
            ],
        ));
    }

    let stored = mappings(&defaults["mappings"]);
    let mapped: Vec<Group> = (0..=stored.len())
        .map(|i| {
            let row = stored.get(i).cloned().unwrap_or_else(|| Mapping {
                kind: "value".into(),
                ..Mapping::default()
            });
            let legend = if i == stored.len() {
                "Another mapping".into()
            } else {
                format!("Mapping {}", i + 1)
            };
            group(
                legend,
                vec![
                    choice(format!("std.map{i}.type"), "Match", MAPPINGS, row.kind),
                    line(
                        format!("std.map{i}.match"),
                        "Value, expression or special word",
                        row.matched,
                    ),
                    line(format!("std.map{i}.from"), "Range from", row.from),
                    line(format!("std.map{i}.to"), "Range to", row.to),
                    line(format!("std.map{i}.text"), "Show as", row.text),
                    colour(format!("std.map{i}.color"), row.color),
                ],
            )
        })
        .collect();

    let mut colors = vec![("", "Not set")];
    colors.extend_from_slice(options::SCHEMES);
    let kind = panel["type"].as_str().unwrap_or("timeseries");
    let drawing = fields::drawing(kind);
    let mut settable: Vec<(&str, &str)> = PROPERTIES.to_vec();
    settable.extend(drawing.iter().map(|(id, label)| (*id, label.as_str())));
    let display = vec![group(
        "Name and colour".into(),
        vec![
            line("std.displayName".into(), "Display name", text(&defaults["displayName"])),
            choice(
                "std.color.mode".into(),
                "Colour mode",
                &colors,
                text(&defaults["color"]["mode"]),
            ),
            colour("std.color.fixed".into(), text(&defaults["color"]["fixedColor"])),
        ],
    )];

    let link_rows = |stored: &Value, prefix: &str, what: &str| -> Vec<Group> {
        let stored = links(stored);
        (0..=stored.len())
            .map(|i| {
                let (title, url, new_tab) = stored.get(i).cloned().unwrap_or_default();
                let number = if i == stored.len() {
                    "new".into()
                } else {
                    (i + 1).to_string()
                };
                group(
                    format!("{what} {number}"),
                    vec![
                        line(format!("std.{prefix}{i}.title"), "Title", title),
                        line(format!("std.{prefix}{i}.url"), "Address", url),
                        tick(format!("std.{prefix}{i}.new"), "Open in a new tab", new_tab),
                    ],
                )
            })
            .collect()
    };
    let mut linked = link_rows(&defaults["links"], "dl", "Data link");
    linked.extend(link_rows(&panel["links"], "pl", "Panel link"));
    let stored = list(&defaults["actions"]);
    linked.extend((0..=stored.len()).map(|i| {
        let action = stored.get(i).unwrap_or(&Value::Null);
        let request = &action[action["type"].as_str().unwrap_or("fetch")];
        let legend = if i == stored.len() {
            "Another action".into()
        } else {
            format!("Action {}", i + 1)
        };
        let typed = |key: &str, label, value: &Value| line(format!("std.ac{i}.{key}"), label, text(value));
        group(
            legend,
            vec![
                typed("title", "Title", &action["title"]),
                typed("method", "Method", &request["method"]),
                typed("url", "Address", &request["url"]),
                typed("body", "Body", &request["body"]),
            ],
        )
    }));

    // The scale of their values has no other box on these two.
    let mut scale = Vec::new();
    if matches!(panel["type"].as_str(), Some("canvas" | "geomap")) {
        scale = vec![group(
            "Value scale".into(),
            vec![
                line("std.sc.min".into(), "Lowest value of the scale", text(&defaults["min"])),
                line(
                    "std.sc.max".into(),
                    "Highest value of the scale",
                    text(&defaults["max"]),
                ),
                line("std.sc.decimals".into(), "Decimals", text(&defaults["decimals"])),
                line(
                    "std.sc.noValue".into(),
                    "Words for a missing value",
                    text(&defaults["noValue"]),
                ),
                tick(
                    "std.sc.own".into(),
                    "Each column has its own scale",
                    defaults["fieldMinMax"] == true,
                ),
                choice(
                    "std.sc.seriesBy".into(),
                    "Colour follows",
                    &[
                        ("", "The value shown"),
                        ("min", "The smallest value"),
                        ("max", "The largest value"),
                    ],
                    text(&defaults["color"]["seriesBy"]),
                ),
            ],
        )];
    }

    let direction = panel["repeatDirection"].as_str().unwrap_or("h");
    let options = vec![
        group(
            "Panel".into(),
            vec![
                input(
                    "std.description".into(),
                    "Description",
                    "text",
                    text(&panel["description"]),
                ),
                tick("std.transparent".into(), "No background", panel["transparent"] == true),
                line(
                    "std.repeat".into(),
                    "Repeat for each value of the variable",
                    text(&panel["repeat"]),
                ),
                choice(
                    "std.repeatDirection".into(),
                    "Repeated panels",
                    DIRECTIONS,
                    direction.into(),
                ),
                line(
                    "std.maxPerRow".into(),
                    "Most panels in a row",
                    text(&panel["maxPerRow"]),
                ),
            ],
        ),
        group(
            "Query options".into(),
            vec![
                line(
                    "std.interval".into(),
                    "Smallest interval, such as 1m",
                    text(&panel["interval"]),
                ),
                line(
                    "std.maxDataPoints".into(),
                    "Most data points",
                    text(&panel["maxDataPoints"]),
                ),
            ],
        ),
    ];

    let stored = list(&panel["fieldConfig"]["overrides"]);
    let overrides = (0..=stored.len())
        .map(|i| {
            let one = stored.get(i).unwrap_or(&Value::Null);
            let id = one["matcher"]["id"].as_str().unwrap_or("byName");
            let mut inputs = vec![
                choice(format!("std.ov{i}.matcher"), "Applies to", MATCHERS, id.into()),
                line(format!("std.ov{i}.options"), "Matching", matcher_text(&one["matcher"])),
            ];
            let properties = editable(one, &drawing);
            for j in 0..=properties.len() {
                let property = properties.get(j).copied().unwrap_or(&Value::Null);
                let id = text(&property["id"]);
                let value = property_text(&id, &property["value"]);
                inputs.push(choice(format!("std.ov{i}.p{j}.id"), "Set", &settable, id));
                inputs.push(input(format!("std.ov{i}.p{j}.value"), "To", "text", value));
            }
            let legend = if i == stored.len() {
                "Another override".into()
            } else {
                format!("Override {}", i + 1)
            };
            group(legend, inputs)
        })
        .collect();

    let has = |value: &Value| !value.is_null();
    let section = |title, open, groups| Section { title, open, groups };
    vec![
        section("Thresholds", has(&defaults["thresholds"]), thresholds),
        section("Value mappings", has(&defaults["mappings"]), mapped),
        section("Name and colour", false, display),
        section(
            "Links",
            has(&panel["links"]) || has(&defaults["links"]) || has(&defaults["actions"]),
            linked,
        ),
        section("Panel and query options", false, options),
        section("Field overrides", !stored.is_empty(), overrides),
    ]
    .into_iter()
    .chain((!scale.is_empty()).then(|| section("Value scale", false, scale)))
    .collect()
}

#[derive(Template)]
#[template(path = "panel_standard.html")]
struct View {
    sections: Vec<Section>,
    units: &'static [&'static str],
}

/// Units offered as suggestions, any other can be typed.
const UNITS: &[&str] = &[
    "none",
    "short",
    "percent",
    "percentunit",
    "bytes",
    "decbytes",
    "bits",
    "decbits",
    "Bps",
    "binBps",
    "bps",
    "ns",
    "µs",
    "ms",
    "s",
    "m",
    "h",
    "d",
    "dtdurations",
    "dtdurationms",
    "clocks",
    "hertz",
    "reqps",
    "ops",
    "rps",
    "wps",
    "iops",
    "eps",
    "mps",
    "rowsps",
    "celsius",
    "fahrenheit",
    "kelvin",
    "watt",
    "kwatth",
    "joule",
    "volt",
    "amp",
    "lengthm",
    "massg",
    "velocityms",
    "dateTimeAsIso",
    "dateTimeFromNow",
    "currency:$",
    "suffix:",
];

pub(in crate::ui) fn form(panel: &Value) -> askama::Result<String> {
    let view = View {
        sections: sections(panel),
        units: UNITS,
    };
    view.render()
}

/// Writes back what changed in the boxes.
pub(in crate::ui) fn apply(panel: &mut Value, form: &HashMap<String, String>) {
    if !form.contains_key("std") {
        return;
    }
    let typed = |name: &str| {
        let value = form.get(name).map_or("", |v| v.trim());
        value.replace("\r\n", "\n")
    };
    let ticked = |name: &str| form.contains_key(name);
    // What the boxes showed, to leave alone whatever did not change.
    let shown: HashMap<String, String> = sections(panel)
        .into_iter()
        .flat_map(|s| s.groups)
        .flat_map(|g| g.inputs)
        .map(|i| (i.name, i.value.replace("\r\n", "\n").trim().to_owned()))
        .collect();
    let changed = |prefix: &str| {
        let mut was = shown.iter().filter(|(name, _)| name.starts_with(prefix));
        // An unticked box sends nothing, which reads as empty.
        let differs = was.any(|(name, value)| typed(name) != *value);
        let added = form
            .keys()
            .any(|name| name.starts_with(prefix) && !shown.contains_key(name) && !typed(name).is_empty());
        differs || added
    };
    // How many rows of a section the form sent.
    let rows = |prefix: &str, key: &str| {
        (0..)
            .take_while(|i| form.contains_key(&format!("{prefix}{i}.{key}")))
            .count()
    };

    if changed("std.th") {
        let steps = (0..rows("std.th", "value"))
            .map(|i| (typed(&format!("std.th{i}.value")), typed(&format!("std.th{i}.color"))));
        panel["fieldConfig"]["defaults"]["thresholds"] = thresholds_of(&typed("std.th.mode"), steps);
    }
    if changed("std.map") {
        let found = (0..rows("std.map", "type")).map(|i| {
            let get = |key: &str| typed(&format!("std.map{i}.{key}"));
            Mapping {
                kind: get("type"),
                matched: get("match"),
                from: get("from"),
                to: get("to"),
                text: get("text"),
                color: get("color"),
            }
        });
        panel["fieldConfig"]["defaults"]["mappings"] = mappings_of(found);
    }
    if changed("std.displayName") {
        let defaults = &mut panel["fieldConfig"]["defaults"];
        put(defaults, "displayName", json!(typed("std.displayName")));
    }
    if changed("std.color.") {
        let mode = typed("std.color.mode");
        let mut color = panel["fieldConfig"]["defaults"]["color"].clone();
        put(&mut color, "mode", json!(mode));
        put(&mut color, "fixedColor", json!(typed("std.color.fixed")));
        let color = if mode.is_empty() { Value::Null } else { color };
        put(&mut panel["fieldConfig"]["defaults"], "color", color);
    }
    for (prefix, data) in [("std.dl", true), ("std.pl", false)] {
        if !changed(prefix) {
            continue;
        }
        let old = match data {
            true => panel["fieldConfig"]["defaults"]["links"].clone(),
            false => panel["links"].clone(),
        };
        let found = (0..rows(prefix, "title")).map(|i| {
            let row = (
                typed(&format!("{prefix}{i}.title")),
                typed(&format!("{prefix}{i}.url")),
                ticked(&format!("{prefix}{i}.new")),
            );
            (i, row)
        });
        let written = links_of(&old, found);
        match data {
            true => panel["fieldConfig"]["defaults"]["links"] = written,
            false => panel["links"] = written,
        }
    }
    if changed("std.sc.") {
        let defaults = &mut panel["fieldConfig"]["defaults"];
        put(defaults, "min", number(&typed("std.sc.min")));
        put(defaults, "max", number(&typed("std.sc.max")));
        put(defaults, "decimals", number(&typed("std.sc.decimals")));
        put(defaults, "noValue", json!(typed("std.sc.noValue")));
        let own = if ticked("std.sc.own") { json!(true) } else { Value::Null };
        put(defaults, "fieldMinMax", own);
        let by = typed("std.sc.seriesBy");
        let mut color = defaults["color"].clone();
        put(&mut color, "seriesBy", json!(by));
        if !by.is_empty() || !defaults["color"].is_null() {
            put(defaults, "color", color);
        }
    }
    if changed("std.ac") {
        let old = list(&panel["fieldConfig"]["defaults"]["actions"]).to_vec();
        let written = (0..rows("std.ac", "title")).filter_map(|i| {
            let get = |key: &str| typed(&format!("std.ac{i}.{key}"));
            let (title, url) = (get("title"), get("url"));
            if title.is_empty() && url.is_empty() {
                return None;
            }
            let mut action = old.get(i).cloned().unwrap_or_else(|| json!({ "type": "fetch" }));
            let kind = action["type"].as_str().unwrap_or("fetch").to_owned();
            action["title"] = json!(title);
            let request = &mut action[kind.as_str()];
            put(request, "method", json!(get("method")));
            put(request, "url", json!(url));
            put(request, "body", json!(get("body")));
            Some(action)
        });
        panel["fieldConfig"]["defaults"]["actions"] = Value::Array(written.collect());
    }
    for (name, key) in [
        ("std.description", "description"),
        ("std.repeat", "repeat"),
        ("std.interval", "interval"),
    ] {
        if changed(name) {
            put(panel, key, json!(typed(name)));
        }
    }
    if changed("std.transparent") {
        let on = ticked("std.transparent");
        put(panel, "transparent", if on { json!(true) } else { Value::Null });
    }
    if changed("std.repeatDirection") {
        put(panel, "repeatDirection", json!(typed("std.repeatDirection")));
    }
    for (name, key) in [("std.maxPerRow", "maxPerRow"), ("std.maxDataPoints", "maxDataPoints")] {
        if changed(name) {
            put(panel, key, number(&typed(name)));
        }
    }
    if changed("std.ov") {
        let old: Vec<Value> = list(&panel["fieldConfig"]["overrides"]).to_vec();
        let kind = panel["type"].as_str().unwrap_or("timeseries").to_owned();
        let drawing = fields::drawing(&kind);
        let mut overrides = Vec::new();
        for i in 0..rows("std.ov", "matcher") {
            let one = old.get(i).cloned().unwrap_or(Value::Null);
            let (id, matched) = (
                typed(&format!("std.ov{i}.matcher")),
                typed(&format!("std.ov{i}.options")),
            );
            let was = editable(&one, &drawing);
            let mut sent = Vec::new();
            let mut properties = Vec::new();
            for j in 0.. {
                let Some(set) = form.get(&format!("std.ov{i}.p{j}.id")) else {
                    break;
                };
                let value = typed(&format!("std.ov{i}.p{j}.value"));
                if set.is_empty() {
                    continue;
                }
                sent.push(set.clone());
                let before = was.get(j).copied().filter(|p| p["id"] == set.as_str());
                // A property keeps what it is stored as while its box says the same.
                let stored = before.or_else(|| list(&one["properties"]).iter().find(|p| p["id"] == set.as_str()));
                if let Some(same) = stored.filter(|p| property_text(set, &p["value"]).trim() == value) {
                    properties.push(same.clone());
                } else if drawing.iter().any(|d| d.0 == set.as_str()) {
                    // What the setting cannot take leaves the stored value.
                    match fields::drawn_value(&kind, set, &value) {
                        Some(value) => properties.push(json!({ "id": set, "value": value })),
                        None => properties.extend(stored.cloned()),
                    }
                } else {
                    let old = stored.map_or(&Value::Null, |p| &p["value"]);
                    properties.push(json!({ "id": set, "value": property_value(set, &value, old) }));
                }
            }
            // Properties without boxes stay.
            let others = list(&one["properties"]).iter().filter(|p| {
                let id = p["id"].as_str().unwrap_or_default();
                !known(id) && !drawing.iter().any(|d| d.0 == id) && !sent.iter().any(|s| s == id)
            });
            properties.extend(others.cloned());
            if matched.is_empty() && properties.is_empty() {
                continue;
            }
            let same = one["matcher"]["id"] == id.as_str() && matcher_text(&one["matcher"]).trim() == matched;
            let matcher = if same {
                one["matcher"].clone()
            } else {
                matcher_of(&id, &matched)
            };
            let mut written = if one.is_object() {
                one.clone()
            } else {
                Value::Object(Map::new())
            };
            written["matcher"] = matcher;
            written["properties"] = Value::Array(properties);
            overrides.push(written);
        }
        panel["fieldConfig"]["overrides"] = Value::Array(overrides);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boxes of a panel as a browser sends them back.
    fn posted(panel: &Value) -> HashMap<String, String> {
        let inputs = sections(panel)
            .into_iter()
            .flat_map(|s| s.groups)
            .flat_map(|g| g.inputs);
        let sent = inputs.filter(|i| i.shape != "tick" || !i.value.is_empty());
        let mut form: HashMap<String, String> = sent.map(|i| (i.name, i.value.replace('\n', "\r\n"))).collect();
        form.insert("std".into(), "1".into());
        form
    }

    fn panel() -> Value {
        json!({ "description": "d", "transparent": true, "maxPerRow": 3,
            "links": [{ "title": "Docs", "url": "https://a.test", "type": "link" }],
            "fieldConfig": {
                "defaults": {
                    "color": { "mode": "fixed", "fixedColor": "red", "seriesBy": "last" },
                    "thresholds": { "mode": "absolute", "steps": [{ "color": "green", "value": null },
                        { "color": "red", "value": 80 }] },
                    "mappings": [{ "type": "value", "options": { "1": { "text": "Up", "index": 0, "icon": "x" } } }] },
                "overrides": [{ "matcher": { "id": "byName", "options": "a" }, "properties": [
                    { "id": "unit", "value": "ms" }, { "id": "custom.width", "value": 90 },
                    { "id": "links", "value": [{ "title": "t", "url": "u", "onClick": 1 }] }] }] } })
    }

    #[test]
    fn what_the_form_shows_comes_back_unchanged() {
        let mut after = panel();
        apply(&mut after, &posted(&panel()));
        assert_eq!(after, panel());
        let mut empty = json!({ "type": "stat" });
        apply(&mut empty, &posted(&json!({ "type": "stat" })));
        assert_eq!(empty, json!({ "type": "stat" }));
        assert!(form(&panel()).unwrap().contains("std.ov0.p0.id"));
    }

    #[test]
    fn changed_boxes_are_written_and_unknown_properties_stay() {
        let mut form = posted(&panel());
        for (name, value) in [
            ("std.th2.value", "90"),
            ("std.th2.color", "orange"),
            ("std.map1.type", "range"),
            ("std.map1.from", "2"),
            ("std.map1.to", "5"),
            ("std.map1.text", "Some"),
            ("std.ov0.p0.value", "s"),
            ("std.pl0.title", "Manual"),
            ("std.maxDataPoints", "50"),
        ] {
            form.insert(name.into(), value.into());
        }
        let mut after = panel();
        apply(&mut after, &form);
        let defaults = &after["fieldConfig"]["defaults"];
        assert_eq!(
            defaults["thresholds"]["steps"][2],
            json!({ "color": "orange", "value": 90 })
        );
        assert_eq!(defaults["mappings"][1]["options"]["from"], 2);
        assert_eq!(
            after["links"][0],
            json!({ "title": "Manual", "url": "https://a.test", "type": "link" })
        );
        assert_eq!(after["maxDataPoints"], 50);
        let properties = &after["fieldConfig"]["overrides"][0]["properties"];
        assert_eq!(properties[0], json!({ "id": "unit", "value": "s" }));
        assert_eq!(properties[1]["value"][0]["onClick"], 1);
        assert_eq!(properties[2], json!({ "id": "custom.width", "value": 90 }));
    }

    #[test]
    fn an_override_sets_the_drawing_of_one_series() {
        let mut after = json!({ "type": "timeseries" });
        let mut form = posted(&after);
        for (name, value) in [
            ("std.ov0.options", "api"),
            ("std.ov0.p0.id", "custom.lineWidth"),
            ("std.ov0.p0.value", "4"),
        ] {
            form.insert(name.into(), value.into());
        }
        apply(&mut after, &form);
        let properties = &after["fieldConfig"]["overrides"][0]["properties"];
        assert_eq!(properties[0], json!({ "id": "custom.lineWidth", "value": 4 }));
        let mut form = posted(&after);
        form.insert("std.ov0.p0.value".into(), "wide".into());
        apply(&mut after, &form);
        assert_eq!(after["fieldConfig"]["overrides"][0]["properties"][0]["value"], 4);
        assert_eq!(
            fields::drawn_value("timeseries", "custom.drawStyle", "bars"),
            Some(json!("bars"))
        );
        assert_eq!(fields::drawn_value("timeseries", "custom.drawStyle", "ovals"), None);
    }

    #[test]
    fn override_text_reads_back_as_the_same_values() {
        for (id, value) in [
            (
                "thresholds",
                json!({ "mode": "percentage", "steps": [{ "value": null, "color": "green" },
                { "value": 5, "color": "red" }] }),
            ),
            (
                "mappings",
                json!([{ "type": "value", "options": { "a b": { "index": 0, "text": "A", "color": "red" } } },
                { "type": "range", "options": { "from": 1, "to": 2, "result": { "index": 1, "text": "low" } } }]),
            ),
            ("color", json!({ "mode": "fixed", "fixedColor": "blue" })),
            ("links", json!([{ "title": "t", "url": "u", "targetBlank": true }])),
        ] {
            assert_eq!(
                property_value(id, &property_text(id, &value), &Value::Null),
                value,
                "{id}"
            );
        }
    }
}
