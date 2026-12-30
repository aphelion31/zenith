//! The drawing the numeric panels share: axes, paths, marks, boxes and the table under them.
//! Dependencies: askama (templates/panel_plot.html), ui::chart. Main: `Plot`, `Scale`. Side effects: None.

use askama::Template;
use serde_json::Value;

use super::pct;
use crate::{
    frame::{Field, Values},
    ui::{
        chart::{gutter, nice, unwarp, warp},
        options::{self, Options},
        shared::{Axis, Hide, Legend, Note, Tooltip},
    },
};

/// A linear axis rounded out to whole steps.
pub struct Scale {
    low: f64,
    high: f64,
    step: f64,
    /// Linear, or a logarithm in which `low`, `high` and `step` are exponents.
    kind: options::Scale,
}

impl Scale {
    /// `of`, with the bounds the panel sets: soft ones widen, `min` and `max` replace.
    pub fn bounded(values: impl Iterator<Item = f64>, json: &Value) -> Option<Self> {
        let axis = Axis::read(json);
        let field = &json["fieldConfig"]["defaults"];
        let (min, max) = (field["min"].as_f64(), field["max"].as_f64());
        let extra = [axis.soft_min, axis.soft_max, min, max].into_iter().flatten();
        let kind = options::Style::read(json).scale;
        if kind != options::Scale::Linear {
            let known = |v: &f64| v.is_finite() && (!matches!(kind, options::Scale::Log(_)) || *v > 0.0);
            let mut scale = Self::of(values.chain(extra).filter(known).map(|v| warp(kind, v)))?;
            (scale.low, scale.high, scale.step) = (scale.low.floor(), scale.high.ceil(), 1.0);
            if scale.high <= scale.low {
                scale.high = scale.low + 1.0;
            }
            scale.kind = kind;
            return Some(scale);
        }
        let mut scale = Self::of(values.chain(extra))?;
        if axis.centered_zero {
            let reach = scale.low.abs().max(scale.high.abs());
            (scale.low, scale.high) = (-reach, reach);
            scale.step = nice(reach / 2.0);
        }
        scale.low = min.unwrap_or(scale.low);
        scale.high = max.unwrap_or(scale.high);
        if scale.high <= scale.low {
            scale.high = scale.low + scale.step;
        }
        Some(scale)
    }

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
            kind: options::Scale::Linear,
        })
    }

    /// Percent of the way from the low end.
    pub fn at(&self, v: f64) -> f64 {
        let v = match self.kind {
            // Zero and less sit at the foot of a logarithm.
            options::Scale::Log(_) if v <= 0.0 => self.low,
            kind => warp(kind, v),
        };
        (v - self.low) / (self.high - self.low) * 100.0
    }

    /// (position from the low end in percent, label).
    pub fn ticks(&self, write: &dyn Fn(f64) -> String) -> Vec<(f64, String)> {
        let count = (((self.high - self.low) / self.step).round() as usize).min(20);
        (0..=count)
            .map(|i| {
                let v = self.low + self.step * i as f64;
                let v = if v.abs() < self.step / 1e6 { 0.0 } else { v };
                (
                    (v - self.low) / (self.high - self.low) * 100.0,
                    write(unwarp(self.kind, v)),
                )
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

/// (style, name, the values asked for) of one series in the legend.
pub type Entry = (usize, String, Vec<String>);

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
    /// (style, tone class, path in a 1000 by 1000 box).
    pub paths: Vec<(usize, &'static str, String)>,
    /// (style, tone class, x, y, radius).
    pub marks: Vec<(usize, &'static str, String, String, f64)>,
    /// The dash of every line, in pixels.
    pub dash: Option<String>,
    /// Opacity of the inside of a point, and the width of its outline.
    pub mark_fill: Option<String>,
    pub mark_stroke: Option<u64>,
    /// Extra classes of every line: its dash and width.
    pub line_class: String,
    /// One point shape for every series, instead of one per series.
    pub shape: Option<usize>,
    /// (style, name, the values asked for).
    pub legend: Vec<Entry>,
    /// What `shared` reads: see `ui::shared`.
    pub axis: Axis,
    pub how: Legend,
    pub calcs: Vec<&'static str>,
    pub left_out: usize,
    /// (left, top, text) of the points that answer the pointer.
    pub spots: Vec<(String, String, String, Option<String>)>,
    /// (left, width, text) of the columns that do.
    pub hovers: Vec<(String, String, String)>,
    pub note: String,
    /// Events marked across the drawing, for one over time.
    pub events: Vec<Note>,
    pub heads: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Plot {
    /// Applies the options every kind shares to a filled drawing. `values` are the readings of
    /// each legend entry, in its order.
    pub fn shared(&mut self, json: &Value, values: &[Vec<Option<f64>>]) {
        let options = Options::read(json);
        let hide = Hide::read(json);
        self.axis = Axis::read(json);
        self.how = Legend::read(json);
        if Tooltip::read(json).off || hide.tooltip {
            self.spots.clear();
            self.hovers.clear();
        }
        if hide.viz {
            self.boxes.clear();
            self.segments.clear();
            self.paths.clear();
            self.marks.clear();
        }
        if self.how.hidden || hide.legend {
            self.legend.clear();
            return;
        }
        let mut listed: Vec<(usize, Entry)> = std::mem::take(&mut self.legend).into_iter().enumerate().collect();
        let of = |i: usize| values.get(i).cloned().unwrap_or_default();
        self.left_out = self.how.arrange(&mut listed, |e| e.1.1.clone(), |e| of(e.0));
        let calcs: Vec<&str> = self.how.calcs.iter().map(String::as_str).collect();
        self.calcs = calcs.iter().map(|c| options::label(c).unwrap_or("Latest")).collect();
        self.legend = listed
            .into_iter()
            .map(|(i, mut entry)| {
                let readings = of(i);
                entry.2 = calcs
                    .iter()
                    .map(|c| options::reduce(c, &readings).map_or_else(|| "No data".into(), |v| options.number(v)))
                    .collect();
                entry
            })
            .collect();
    }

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
