//! How canvas elements and their connections look, and the boxes that say so in the editor.
//! Dependencies: canvas options. Main: `dress`, `link`, `boxes`, `apply`. Side effects: None.

use std::fmt::Write as _;

use serde_json::{Value, json};

use super::{Panel, canvas::latest, standard_look::look};
use crate::ui::{options::Options, table::image_source};

/// A colour as SVG takes it. Names of the palette and plain codes only, so nothing else gets in.
pub(super) fn colour(value: &str) -> Option<String> {
    if let Some(hex) = value.strip_prefix('#') {
        let known = matches!(hex.len(), 3 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
        return known.then(|| value.to_owned());
    }
    if value == "transparent" {
        return Some("none".into());
    }
    if value == "text" {
        return Some("currentColor".into());
    }
    let (shade, name) = ["super-light-", "semi-dark-", "light-", "dark-"]
        .iter()
        .find_map(|p| value.strip_prefix(p).map(|rest| (*p, rest)))
        .unwrap_or(("", value));
    let base = match name {
        "red" => "#d44a5c",
        "orange" => "#e8812d",
        "yellow" => "#d8b21c",
        "green" => "#4c9a5a",
        "blue" => "#4a7fd4",
        "purple" => "#9a5fc4",
        "white" => "#ffffff",
        "black" => "#000000",
        _ => return None,
    };
    let mix = match shade {
        "super-light-" => Some((255.0, 0.6)),
        "light-" => Some((255.0, 0.3)),
        "semi-dark-" => Some((0.0, 0.15)),
        "dark-" => Some((0.0, 0.3)),
        _ => None,
    };
    let Some((to, part)) = mix else {
        return Some(base.into());
    };
    let mut out = String::from("#");
    for at in [1, 3, 5] {
        let channel = f64::from(u8::from_str_radix(&base[at..at + 2], 16).unwrap_or(0));
        let _ = write!(out, "{:02x}", (channel + (to - channel) * part).round() as u8);
    }
    Some(out)
}

/// The colour a `{ fixed, field }` setting asks for: the one of the field's value, else the fixed.
fn setting(panel: &Panel, options: &Options, value: &Value) -> Option<String> {
    if let Some(field) = value["field"].as_str().filter(|f| !f.is_empty()) {
        let number = latest(panel, field).and_then(|v| v.parse::<f64>().ok());
        let class = look(panel, options, field, number, 0).class;
        let name = match class {
            "level-bad" => "red",
            "level-warn" => "orange",
            "level-ok" => "green",
            _ => "blue",
        };
        return colour(name);
    }
    value["fixed"].as_str().and_then(colour)
}

/// The number a `{ fixed, field, min, max, mode }` setting stands for.
fn size(panel: &Panel, value: &Value) -> Option<f64> {
    let Some(field) = value["field"].as_str().filter(|f| !f.is_empty()) else {
        return value["fixed"].as_f64();
    };
    let found = latest(panel, field)?.parse::<f64>().ok()?;
    let (low, high) = (
        value["min"].as_f64().unwrap_or(1.0),
        value["max"].as_f64().unwrap_or(10.0),
    );
    // The field's value out of a hundred, placed between the smallest and the largest.
    let part = (found / 100.0).clamp(0.0, 1.0);
    let part = if value["mode"] == "quad" { part.sqrt() } else { part };
    Some(low + (high - low).max(0.0) * part)
}

/// Where an element goes on a board of this size, following how it is held to the edges.
pub(super) fn place(item: &Value, board: (f64, f64), most: f64) -> (f64, f64, f64, f64) {
    let at = &item["placement"];
    let side = |key: &str, default: f64| at[key].as_f64().unwrap_or(default).clamp(-most, most);
    let one = |held: Option<&str>, start: &str, end: &str, long: &str, full: f64, default: f64| {
        let (from, to, length) = (side(start, 0.0), side(end, 0.0), side(long, default).max(0.0));
        match held {
            Some("right" | "bottom") => (full - to - length, length),
            Some("leftright" | "topbottom") => (from, (full - from - to).max(0.0)),
            Some("center") => ((full - length) / 2.0 + from, length),
            // Parts of a hundred of the board.
            Some("scale") => (full * from / 100.0, (full * (100.0 - from - to) / 100.0).max(0.0)),
            _ => (from, length),
        }
    };
    let held = |key: &str| item["constraint"][key].as_str();
    let (x, width) = one(held("horizontal"), "left", "right", "width", board.0, 120.0);
    let (y, height) = one(held("vertical"), "top", "bottom", "height", board.1, 48.0);
    (x, y, width, height)
}

/// The corners of the shapes that are not a box or an oval.
fn corners(kind: &str, (x, y, w, h): (f64, f64, f64, f64)) -> Option<String> {
    let parts: &[(f64, f64)] = match kind {
        "triangle" => &[(0.5, 0.0), (1.0, 1.0), (0.0, 1.0)],
        "parallelogram" => &[(0.2, 0.0), (1.0, 0.0), (0.8, 1.0), (0.0, 1.0)],
        "cloud" => &[
            (0.25, 1.0),
            (0.0, 0.75),
            (0.1, 0.45),
            (0.3, 0.4),
            (0.4, 0.1),
            (0.65, 0.05),
            (0.75, 0.35),
            (0.95, 0.45),
            (1.0, 0.75),
            (0.8, 1.0),
        ],
        _ => return None,
    };
    let points: Vec<String> = parts
        .iter()
        .map(|(a, b)| format!("{},{}", x + w * a, y + h * b))
        .collect();
    Some(points.join(" "))
}

/// The drawing attributes of one element. What is empty is left to the style sheet.
#[derive(Default)]
pub(super) struct Dress {
    pub fill: String,
    pub stroke: String,
    pub stroke_width: Option<f64>,
    pub radius: f64,
    pub corners: Option<String>,
    pub rotate: f64,
    /// (address, how it fills the element).
    pub back: Option<(String, &'static str)>,
    pub ink: String,
    pub letters: Option<f64>,
    /// (x, y, anchor) of the text.
    pub text: (f64, f64, &'static str),
}

pub(super) fn dress(panel: &Panel, options: &Options, item: &Value, at: (f64, f64, f64, f64)) -> Dress {
    let (x, y, w, h) = at;
    let border = &item["border"];
    let back = &item["background"];
    let config = &item["config"];
    let image = &back["image"];
    let address = match image["mode"].as_str() {
        Some("field") => image["field"].as_str().and_then(|f| latest(panel, f)),
        _ => image["fixed"].as_str().map(str::to_owned),
    };
    let fits = match back["size"].as_str() {
        Some("cover") => "xMidYMid slice",
        Some("fill") => "none",
        Some("original") => "xMinYMin meet",
        Some("tile") => "xMinYMin slice",
        _ => "xMidYMid meet",
    };
    let (text_x, anchor) = match config["align"].as_str() {
        Some("left") => (x + 6.0, "start"),
        Some("right") => (x + w - 6.0, "end"),
        _ => (x + w / 2.0, "middle"),
    };
    let letters = config["size"].as_f64().filter(|s| *s > 0.0).map(|s| s.min(200.0));
    let half = letters.unwrap_or(14.0) / 2.0;
    let text_y = match config["valign"].as_str() {
        Some("top") => y + half + 4.0,
        Some("bottom") => y + h - half - 4.0,
        _ => y + h / 2.0,
    };
    Dress {
        fill: setting(panel, options, &back["color"]).unwrap_or_default(),
        stroke: setting(panel, options, &border["color"]).unwrap_or_default(),
        stroke_width: border["width"].as_f64().map(|n| n.clamp(0.0, 100.0)),
        radius: border["radius"].as_f64().unwrap_or(0.0).clamp(0.0, 500.0),
        corners: corners(item["type"].as_str().unwrap_or_default(), at),
        rotate: item["placement"]["rotation"].as_f64().unwrap_or(0.0) % 360.0,
        back: address
            .and_then(|a| image_source(&a, panel.page.root.as_deref()))
            .map(|a| (a, fits)),
        ink: setting(panel, options, &config["color"]).unwrap_or_default(),
        letters,
        text: (text_x, text_y, anchor),
    }
}

/// One connection, ready to draw.
pub(super) struct Line {
    pub path: String,
    pub stroke: String,
    pub width: Option<f64>,
    pub start: bool,
    pub end: bool,
}

/// The line from the element at `from` to the one at `to`, as the connection asks.
pub(super) fn link(
    panel: &Panel,
    options: &Options,
    link: &Value,
    from: (f64, f64, f64, f64),
    to: (f64, f64, f64, f64),
) -> Line {
    // An end is a point of the element, -1 to 1 from its middle, upwards positive.
    let end = |(x, y, w, h): (f64, f64, f64, f64), at: &Value| {
        let part = |key: &str| at[key].as_f64().unwrap_or(0.0).clamp(-10.0, 10.0);
        (x + w / 2.0 + part("x") * w / 2.0, y + h / 2.0 - part("y") * h / 2.0)
    };
    let (a, b) = (end(from, &link["source"]), end(to, &link["target"]));
    // Bends are parts of the way between the ends the line was first drawn between.
    let old = |found: &Value, rect, now| if found.is_object() { end(rect, found) } else { now };
    let (first, last) = (
        old(&link["sourceOriginal"], from, a),
        old(&link["targetOriginal"], to, b),
    );
    let mut path = format!("M{} {}", a.0, a.1);
    if link["path"] != "straight" {
        for bend in link["vertices"].as_array().into_iter().flatten().take(50) {
            let part = |key: &str| bend[key].as_f64().unwrap_or(0.0).clamp(-10.0, 10.0);
            let _ = write!(
                path,
                " L{} {}",
                first.0 + (last.0 - first.0) * part("x"),
                first.1 + (last.1 - first.1) * part("y")
            );
        }
    }
    let _ = write!(path, " L{} {}", b.0, b.1);
    let direction = &link["direction"];
    let way = match direction["mode"].as_str() {
        Some("field") => {
            let value = direction["field"].as_str().and_then(|f| latest(panel, f));
            match value.and_then(|v| v.parse::<f64>().ok()) {
                Some(v) if v > 0.0 => "forward",
                Some(v) if v < 0.0 => "reverse",
                _ => "none",
            }
        }
        _ => direction["fixed"].as_str().unwrap_or("forward"),
    };
    Line {
        path,
        stroke: setting(panel, options, &link["color"]).unwrap_or_default(),
        width: size(panel, &link["size"]).map(|n| n.clamp(0.0, 100.0)),
        start: matches!(way, "reverse" | "both"),
        end: matches!(way, "forward" | "both"),
    }
}

/// (path inside an element, label of its box).
const BOXES: [(&str, &str); 51] = [
    ("background.color.fixed", "Background colour"),
    ("background.color.field", "Background colour from the column"),
    ("background.image.fixed", "Background picture address"),
    ("background.image.field", "Background picture from the column"),
    (
        "background.image.mode",
        "Background picture taken from: fixed, field or mapping",
    ),
    (
        "background.size",
        "Background picture size: contain, cover, fill, original or tile",
    ),
    ("border.color.fixed", "Border colour"),
    ("border.color.field", "Border colour from the column"),
    ("border.width", "Border width"),
    ("border.radius", "Corner radius"),
    ("config.color.fixed", "Text colour"),
    ("config.color.field", "Text colour from the column"),
    ("config.size", "Text size"),
    ("config.align", "Text across: left, center or right"),
    ("config.valign", "Text down: top, middle or bottom"),
    (
        "constraint.horizontal",
        "Held across: left, right, leftright, center or scale",
    ),
    (
        "constraint.vertical",
        "Held down: top, bottom, topbottom, center or scale",
    ),
    ("placement.right", "Distance from the right"),
    ("placement.bottom", "Distance from the bottom"),
    ("placement.rotation", "Turned by degrees"),
    ("connections.0.color.fixed", "First line: colour"),
    ("connections.0.color.field", "First line: colour from the column"),
    ("connections.0.size.fixed", "First line: width"),
    ("connections.0.size.field", "First line: width from the column"),
    ("connections.0.size.min", "First line: smallest width"),
    ("connections.0.size.max", "First line: largest width"),
    ("connections.0.size.mode", "First line: width grows linear or quad"),
    ("connections.0.direction.mode", "First line: arrows from fixed or field"),
    (
        "connections.0.direction.fixed",
        "First line: arrows forward, reverse, both or none",
    ),
    ("connections.0.direction.field", "First line: arrows from the column"),
    ("connections.0.path", "First line: shape, straight ignores the bends"),
    ("connections.0.source.x", "First line: start across, -1 to 1"),
    ("connections.0.source.y", "First line: start up, -1 to 1"),
    ("connections.0.target.x", "First line: end across, -1 to 1"),
    ("connections.0.target.y", "First line: end up, -1 to 1"),
    ("connections.0.sourceOriginal.x", "First line: first start across"),
    ("connections.0.sourceOriginal.y", "First line: first start up"),
    ("connections.0.targetOriginal.x", "First line: first end across"),
    ("connections.0.targetOriginal.y", "First line: first end up"),
    ("connections.0.vertices.0.x", "First line: first bend along"),
    ("connections.0.vertices.0.y", "First line: first bend aside"),
    ("connections.0.vertices.1.x", "First line: second bend along"),
    ("connections.0.vertices.1.y", "First line: second bend aside"),
    ("connections.0.vertices.2.x", "First line: third bend along"),
    ("connections.0.vertices.2.y", "First line: third bend aside"),
    ("connections.1.targetName", "Second line: to"),
    ("connections.1.color.fixed", "Second line: colour"),
    ("connections.1.size.fixed", "Second line: width"),
    ("connections.1.direction.fixed", "Second line: arrows"),
    ("connections.2.targetName", "Third line: to"),
    ("connections.2.color.fixed", "Third line: colour"),
];

/// The same for the options of the whole panel.
const SETTINGS: [(&str, &str); 6] = [
    ("panZoom", "Zoom and drag the picture: true or false"),
    ("zoomToContent", "Start at the first element: true or false"),
    ("inlineEditing", "Offer editing from the panel: true or false"),
    ("tooltip.mode", "Names under the pointer: single, multi or none"),
    (
        "tooltip.disableForOneClick",
        "No name under the pointer on linked elements: true or false",
    ),
    ("root.name", "Name of the whole canvas"),
];

fn at<'a>(value: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(value, |v, key| match key.parse::<usize>() {
        Ok(index) => &v[index],
        Err(_) => &v[key],
    })
}

/// (name, label, what is stored) of each box of one element.
pub(super) fn boxes(item: &Value) -> Vec<(&'static str, &'static str, String)> {
    stored(&BOXES, item)
}

/// The boxes of the panel's own options.
pub(super) fn settings(options: &Value) -> Vec<(&'static str, &'static str, String)> {
    stored(&SETTINGS, options)
}

fn stored(list: &[(&'static str, &'static str)], item: &Value) -> Vec<(&'static str, &'static str, String)> {
    list.iter()
        .map(|(path, label)| {
            let value = match at(item, path) {
                Value::Null => String::new(),
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            (*path, *label, value)
        })
        .collect()
}

/// Writes what the boxes hold. An empty box takes away what was stored and leaves the rest.
pub(super) fn apply(item: &mut Value, typed: impl Fn(&str) -> Option<String>) {
    write(&BOXES, item, typed);
}

pub(super) fn apply_settings(options: &mut Value, typed: impl Fn(&str) -> Option<String>) {
    write(&SETTINGS, options, typed);
}

fn write(list: &[(&str, &str)], item: &mut Value, typed: impl Fn(&str) -> Option<String>) {
    for &(path, _) in list {
        let Some(text) = typed(path) else { continue };
        let stored = !at(item, path).is_null();
        if text.is_empty() && !stored {
            continue;
        }
        let mut found = &mut *item;
        for key in path.split('.') {
            found = match key.parse::<usize>() {
                Ok(index) => {
                    if !found.is_array() {
                        *found = json!([]);
                    }
                    let list = found.as_array_mut().expect("made a list above");
                    while list.len() <= index {
                        list.push(json!({}));
                    }
                    &mut list[index]
                }
                Err(_) => {
                    if !found.is_object() {
                        *found = json!({});
                    }
                    &mut found[key]
                }
            };
        }
        *found = match text.parse::<f64>() {
            _ if text.is_empty() => Value::Null,
            Ok(number) if number.is_finite() && !path.ends_with("Name") && !path.ends_with("name") => json!(number),
            _ if text == "true" || text == "false" => json!(text == "true"),
            _ => json!(text),
        };
    }
}
