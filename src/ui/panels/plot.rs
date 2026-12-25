//! The drawing the numeric panels share: axes, paths, marks, boxes and the table under them.
//! Dependencies: askama (templates/panel_plot.html), ui::chart. Main: `Plot`, `Scale`. Side effects: None.

use askama::Template;
use serde_json::Value;

use super::pct;
use crate::{
    frame::{Field, Values},
    ui::chart::{gutter, nice},
};

/// A linear axis rounded out to whole steps.
pub struct Scale {
    low: f64,
    high: f64,
    step: f64,
}

impl Scale {
    pub fn of(values: impl Iterator<Item = f64>) -> Option<Self> {
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for v in values.filter(|v| v.is_finite() && v.abs() < 1e300) {
            (low, high) = (low.min(v), high.max(v));
        }
        if low > high {
            return None;
        }
        if high - low <= high.abs().max(low.abs()) * 1e-9 {
            let pad = if high == 0.0 { 1.0 } else { high.abs() * 0.1 };
            (low, high) = (low - pad, high + pad);
        }
        let step = nice((high - low) / 4.0);
        Some(Self {
            low: (low / step).floor() * step,
            high: (high / step).ceil() * step,
            step,
        })
    }

    /// Percent of the way from the low end.
    pub fn at(&self, v: f64) -> f64 {
        (v - self.low) / (self.high - self.low) * 100.0
    }

    /// (position from the low end in percent, label).
    pub fn ticks(&self, write: &dyn Fn(f64) -> String) -> Vec<(f64, String)> {
        let count = (((self.high - self.low) / self.step).round() as usize).min(20);
        (0..=count)
            .map(|i| {
                let v = self.low + self.step * i as f64;
                let v = if v.abs() < self.step / 1e6 { 0.0 } else { v };
                (self.at(v), write(v))
            })
            .collect()
    }
}

/// The values of a number column, gaps and unusable numbers as `None`.
pub fn numbers(field: &Field) -> Option<Vec<Option<f64>>> {
    match &field.values {
        Values::Number(v) => Some(v.iter().map(|v| v.filter(|v| v.is_finite())).collect()),
        _ => None,
    }
}

pub struct Tick {
    pub at: String,
    pub label: String,
    pub anchor: &'static str,
}

pub struct Shape {
    pub class: String,
    pub x: String,
    pub y: String,
    pub width: String,
    pub height: String,
}

/// A class for a chosen colour, by the names dashboards use.
pub(super) fn tint(name: &Value) -> &'static str {
    let name = name.as_str().unwrap_or_default().to_lowercase();
    [
        ("green", " tint-ok"),
        ("red", " tint-bad"),
        ("orange", " tint-warn"),
        ("yellow", " tint-warn"),
        ("blue", " tint-1"),
        ("purple", " tint-4"),
    ]
    .iter()
    .find(|(word, _)| name.contains(word))
    .map_or("", |(_, class)| class)
}

#[derive(Template, Default)]
#[template(path = "panel_plot.html")]
pub struct Plot {
    pub id: String,
    pub title: String,
    pub unit: String,
    /// What the drawing shows, for those who cannot see it.
    pub desc: String,
    pub x: Vec<Tick>,
    pub y: Vec<Tick>,
    /// Boxes: candle bodies and volume bars.
    pub boxes: Vec<Shape>,
    /// (class, x1, y1, x2, y2).
    pub segments: Vec<(String, String, String, String, String)>,
    /// (style, path in a 1000 by 1000 box).
    pub paths: Vec<(usize, String)>,
    /// (style, x, y, radius).
    pub marks: Vec<(usize, String, String, f64)>,
    /// Extra classes of every line: its dash and width.
    pub line_class: String,
    /// One point shape for every series, instead of one per series.
    pub shape: Option<usize>,
    /// (style, name).
    pub legend: Vec<(usize, String)>,
    pub note: String,
    pub heads: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Plot {
    fn gutter(&self) -> String {
        gutter(self.y.iter().map(|t| t.label.as_str()))
    }

    pub fn y_axis(&mut self, scale: &Scale, write: &dyn Fn(f64) -> String) {
        self.y = scale
            .ticks(write)
            .into_iter()
            .map(|(at, label)| Tick {
                at: pct(100.0 - at),
                label,
                anchor: "end",
            })
            .collect();
    }
}
