//! How the layers of a map draw their marks and lines, as the `config` of each layer asks.
//! Dependencies: canvas colours, columns. Main: `Style`, `mark`, `symbol`. Side effects: None.

use std::fmt::Write as _;

use serde_json::Value;

use super::{Panel, canvas_style::colour, columns};
use crate::{
    frame::{Frame, Values},
    ui::{options::Options, table::image_source},
};

/// A number written as a number or as text, which is what a box sends.
pub(super) fn num(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}

pub(super) fn is(value: &Value, wanted: bool) -> bool {
    value.as_bool() == Some(wanted) || value.as_str() == Some(if wanted { "true" } else { "false" })
}

/// The row's value of the column a `{ field }` setting names.
fn of<'a>(frame: &Frame, setting: &'a Value) -> Option<&'a str> {
    let name = setting["field"].as_str().filter(|f| !f.is_empty())?;
    frame.fields.iter().any(|f| f.name == name).then_some(name)
}

/// The smallest and largest number of a column.
fn span(frame: &Frame, name: &str) -> (f64, f64) {
    let field = frame.fields.iter().find(|f| f.name == name);
    let Some(Values::Number(values)) = field.map(|f| &f.values) else {
        return (0.0, 1.0);
    };
    let found = values.iter().flatten().fold(None, |s, &v| {
        let (low, high) = s.unwrap_or((v, v));
        Some((f64::min(low, v), f64::max(high, v)))
    });
    found.unwrap_or((0.0, 1.0))
}

/// Where the row stands between the smallest and largest of the column, 0 to 1.
fn share(frame: &Frame, name: &str, row: usize) -> Option<f64> {
    let value = columns::number(frame, name, row)?;
    let (low, high) = span(frame, name);
    Some(if high > low {
        ((value - low) / (high - low)).clamp(0.0, 1.0)
    } else {
        1.0
    })
}

/// A size in pixels from `{ fixed, field, min, max }`.
fn scaled(frame: &Frame, row: usize, setting: &Value) -> Option<f64> {
    if let Some(name) = of(frame, setting) {
        let low = num(&setting["min"]).unwrap_or(2.0);
        let high = num(&setting["max"]).unwrap_or(15.0);
        return Some(low + (high - low).max(0.0) * share(frame, name, row)?.sqrt());
    }
    let fixed = num(&setting["fixed"])?;
    let low = num(&setting["min"]).unwrap_or(0.0);
    let high = num(&setting["max"]).unwrap_or(1000.0).max(low);
    Some(fixed.clamp(low, high))
}

/// The fill a `{ fixed, field }` colour asks for. A named column is coloured by its thresholds.
fn paint(frame: &Frame, row: usize, options: &Options, setting: &Value) -> Option<String> {
    if let Some(name) = of(frame, setting) {
        let value = columns::number(frame, name, row)?;
        let tone = match options.level(value).0.class() {
            "level-bad" => "red",
            "level-warn" => "orange",
            "level-ok" => "green",
            _ => "blue",
        };
        return colour(tone);
    }
    setting["fixed"].as_str().and_then(colour)
}

/// A shape drawn around (x, y) for the named symbols, none for a circle or a picture.
pub(super) fn symbol(name: &str, x: f64, y: f64, r: f64) -> Option<String> {
    let shape = name.rsplit('/').next().unwrap_or_default().trim_end_matches(".svg");
    let points: &[(f64, f64)] = match shape {
        "square" => &[(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)],
        "triangle" => &[(0.0, -1.0), (1.0, 1.0), (-1.0, 1.0)],
        "star" => &[
            (0.0, -1.0),
            (0.25, -0.3),
            (1.0, -0.3),
            (0.4, 0.15),
            (0.6, 1.0),
            (0.0, 0.5),
            (-0.6, 1.0),
            (-0.4, 0.15),
            (-1.0, -0.3),
            (-0.25, -0.3),
        ],
        "cross" | "x-mark" => &[
            (-0.3, -1.0),
            (0.3, -1.0),
            (0.3, -0.3),
            (1.0, -0.3),
            (1.0, 0.3),
            (0.3, 0.3),
            (0.3, 1.0),
            (-0.3, 1.0),
            (-0.3, 0.3),
            (-1.0, 0.3),
            (-1.0, -0.3),
            (-0.3, -0.3),
        ],
        "plane" => &[(0.0, -1.0), (1.0, 0.6), (0.0, 0.2), (-1.0, 0.6)],
        _ => return None,
    };
    let mut path = String::new();
    for (i, (a, b)) in points.iter().enumerate() {
        let letter = if i == 0 { 'M' } else { 'L' };
        let _ = write!(path, "{letter}{:.4} {:.4}", x + a * r, y + b * r);
    }
    path.push('Z');
    Some(path)
}

/// The words written at a mark.
pub(super) struct Label {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub anchor: &'static str,
    pub baseline: &'static str,
}

/// What a layer's `config.style` makes of one row. Lengths are in map units.
#[derive(Default)]
pub(super) struct Mark {
    pub fill: String,
    pub opacity: Option<f64>,
    pub radius: Option<f64>,
    pub path: String,
    /// The shift of the mark from its place, by the alignment.
    pub dx: f64,
    pub dy: f64,
    pub turn: f64,
    pub picture: Option<String>,
    pub label: Option<Label>,
}

/// `unit` is one pixel in map units, `(x, y)` the place.
pub(super) fn mark(
    panel: &Panel,
    frame: &Frame,
    row: usize,
    options: &Options,
    style: &Value,
    (x, y): (f64, f64),
    unit: f64,
) -> Mark {
    let radius = scaled(frame, row, &style["size"]).map(|px| px.clamp(0.0, 200.0) * unit);
    let r = radius.unwrap_or(4.0 * unit);
    let dx = match style["symbolAlign"]["horizontal"].as_str() {
        Some("left") => -r,
        Some("right") => r,
        _ => 0.0,
    };
    let dy = match style["symbolAlign"]["vertical"].as_str() {
        Some("top") => -r,
        Some("bottom") => r,
        _ => 0.0,
    };
    let named = style["symbol"]["fixed"].as_str().unwrap_or_default();
    let rotation = &style["rotation"];
    let turn = match of(frame, rotation) {
        Some(name) => {
            let value = columns::number(frame, name, row).unwrap_or(0.0);
            let low = num(&rotation["min"]).unwrap_or(-360.0);
            let high = num(&rotation["max"]).unwrap_or(360.0).max(low);
            match rotation["mode"].as_str() {
                Some("clamped") => value.clamp(low, high),
                _ => value % high.abs().max(1.0),
            }
        }
        None => num(&rotation["fixed"]).unwrap_or(0.0) % 360.0,
    };
    let words = match of(frame, &style["text"]) {
        Some(name) => columns::text(frame, name, row),
        None => style["text"]["fixed"].as_str().unwrap_or_default().to_owned(),
    };
    let config = &style["textConfig"];
    let shift = |key: &str| num(&config[key]).unwrap_or(0.0).clamp(-500.0, 500.0) * unit;
    let label = (!words.is_empty()).then(|| Label {
        text: words,
        x: x + shift("offsetX"),
        y: y + shift("offsetY"),
        size: num(&config["fontSize"]).unwrap_or(12.0).clamp(1.0, 100.0) * unit,
        anchor: match config["textAlign"].as_str() {
            Some("left") => "start",
            Some("right") => "end",
            _ => "middle",
        },
        baseline: match config["textBaseline"].as_str() {
            Some("top") => "hanging",
            Some("bottom") => "text-after-edge",
            _ => "middle",
        },
    });
    Mark {
        fill: paint(frame, row, options, &style["color"]).unwrap_or_default(),
        opacity: num(&style["opacity"]).map(|o| o.clamp(0.0, 1.0)),
        radius,
        path: symbol(named, x + dx, y + dy, r).unwrap_or_default(),
        dx,
        dy,
        turn,
        picture: Some(named)
            .filter(|path| path.starts_with("/files/"))
            .and_then(|path| image_source(path, panel.page.root.as_deref())),
        label,
    }
}

/// A line or outline of a layer, painted by its own attributes when `own`.
#[derive(Default)]
pub(super) struct Line {
    pub d: String,
    pub own: bool,
    pub color: String,
    pub width: f64,
    pub opacity: f64,
    /// The default class of a line nobody painted.
    pub class: String,
    /// Triangles that show which way the line runs.
    pub arrows: String,
}

pub(super) fn line(d: String, class: &str, style: &Value) -> Line {
    let color = style["color"]["fixed"].as_str().and_then(colour);
    let width = num(&style["lineWidth"]).or_else(|| num(&style["size"]["fixed"]));
    let opacity = num(&style["opacity"]);
    Line {
        d,
        own: color.is_some() || width.is_some() || opacity.is_some(),
        color: color.unwrap_or_else(|| "currentColor".into()),
        width: width.unwrap_or(1.5).clamp(0.0, 50.0),
        opacity: opacity.unwrap_or(1.0).clamp(0.0, 1.0),
        class: class.into(),
        arrows: String::new(),
    }
}

/// A head in the middle of each segment: 1 along the line, -1 against it, 2 both.
pub(super) fn arrows(segments: impl Iterator<Item = [(f64, f64); 2]>, way: f64, size: f64) -> String {
    let mut out = String::new();
    for [a, b] in segments {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx.hypot(dy);
        if length <= 0.0 {
            continue;
        }
        let signs: &[f64] = match way {
            1.0 => &[1.0],
            -1.0 => &[-1.0],
            2.0 => &[1.0, -1.0],
            _ => &[],
        };
        for sign in signs {
            let (ux, uy) = (sign * dx / length, sign * dy / length);
            let lead = if way == 2.0 { size } else { 0.0 };
            let (x, y) = ((a.0 + b.0) / 2.0 + ux * lead, (a.1 + b.1) / 2.0 + uy * lead);
            let (bx, by) = (x - ux * size, y - uy * size);
            let _ = write!(
                out,
                "M{x:.4} {y:.4}L{:.4} {:.4}L{:.4} {:.4}Z",
                bx - uy * size / 2.0,
                by + ux * size / 2.0,
                bx + uy * size / 2.0,
                by - ux * size / 2.0
            );
        }
    }
    out
}
