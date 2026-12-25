//! Panel types beyond the plain chart: gauge, bar gauge, pie, histogram, heatmap, state timeline and
//! logs. All server-rendered, each with its numbers as text.
//! Dependencies: askama (templates/panels.html), options, frame. Main: draw. Side effects: None.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use askama::Template;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

use super::chart::Exemplar;
use super::dashboards::encode;
use super::table::{Page, link_to};
use super::{
    chart::{Chart, Kind, Series, clock, number, sparkline},
    follow::Followed,
    options::{self, Jump, Level, Look, Options, Stack, field_name, tone},
};
use crate::frame::{Frame, Values};

pub(in crate::ui) mod actions;
mod alertlist;
mod annolist;
mod candlestick;
mod canvas;
mod canvas_style;
mod columns;
mod dashlist;
mod debug;
pub(in crate::ui) mod fields;
mod flamegraph;
pub(in crate::ui) mod geolayers;
pub(in crate::ui) mod geomap;
mod geomap_style;
mod listing;
mod live;
mod logstable;
pub mod narrow;
mod news;
mod nodegraph;
mod plot;
pub(in crate::ui) mod standard;
mod standard_look;
mod statushistory;
mod textrows;
pub(in crate::ui) mod tiles;
mod traces;

pub(in crate::ui) use columns::{number as cell_number, text as cell_text};
pub(in crate::ui) use nodegraph::draw as node_graph;
mod trend;
mod vector;
mod xychart;

pub(super) use candlestick::times as candle_times;
pub use fields::{apply as apply_options, form as option_boxes};
pub use listing::Listing;
pub(super) use statushistory::times as reading_times;

/// The panel types that list what Zenith holds instead of drawing query results.
pub const LISTS: [&str; 5] = ["alertlist", "annolist", "dashlist", "news", "live"];

pub async fn list(kind: &str, l: &Listing<'_>) -> Result<String, crate::error::Error> {
    match kind {
        "alertlist" => alertlist::draw(l).await,
        "annolist" => annolist::draw(l).await,
        "news" => news::draw(l).await,
        "live" => live::draw(l).await,
        _ => dashlist::draw(l).await,
    }
}

const MAX_ITEMS: usize = 50;
const MAX_COLUMNS: usize = 60;
const MAX_BINS: usize = 30;
const MAX_LINES: usize = 500;

/// One series reduced to a number.
pub(super) struct Item<'a> {
    pub(super) name: Cow<'a, str>,
    pub(super) value: Option<f64>,
    pub(super) text: String,
    pub(super) level: &'static str,
    pub(super) words: String,
    pub(super) links: Vec<Jump>,
    /// Line and filled area of the period, when the panel asks for it.
    pub(super) spark: Option<(String, String)>,
    /// The scale bounds of its own field, from an override or from data.
    bounds: (Option<f64>, Option<f64>),
}

fn item<'a>(series: &'a Series, options: &Options, index: usize) -> Item<'a> {
    let options = options.field(&series.name, "number", "");
    let values: Vec<Option<f64>> = series.points.iter().map(|p| p.1.filter(|v| v.is_finite())).collect();
    let options = options.of_series(&values);
    let value = options.reduce(&values);
    let (level, words) = value.map(|v| options.level(v)).unwrap_or_default();
    let mapped = options.map(value.map(|v| v.to_string()).as_deref());
    // A mapping colour wins over the scheme, the scheme over the thresholds.
    let class = match mapped.as_ref().filter(|m| m.1 != Level::Plain) {
        Some(mapped) => mapped.1.class(),
        None => match options.by_series() {
            true => options.paint_series(&series.name, &values, index),
            false => options.paint(&series.name, value, index),
        }
        .unwrap_or(level.class()),
    };
    let text = mapped.map_or_else(
        || {
            value.map_or_else(
                || options.no_value.clone().unwrap_or_else(|| "No data".into()),
                |v| options.number(v),
            )
        },
        |m| m.0,
    );
    let raw = value.map(|v| v.to_string()).unwrap_or_default();
    Item {
        bounds: (options.min, options.max),
        spark: (options.look.trend && series.row_of.is_none())
            .then(|| sparkline(&values))
            .flatten(),
        links: options.jumps(&series.name, &raw, &text, &[]),
        name: match &options.name {
            Some(_) => Cow::Owned(options.title(&series.name)),
            None => Cow::Borrowed(series.name.as_str()),
        },
        value,
        text,
        level: class,
        words,
    }
}

/// A picked text field, shown as it is or as its mapping says.
fn word<'a>(name: &str, word: &str, options: &Options, index: usize) -> Item<'a> {
    let own = options.field(name, "string", "");
    let mapped = own.map(Some(word));
    let class = match mapped.as_ref().filter(|m| m.1 != Level::Plain) {
        Some(mapped) => mapped.1.class(),
        None => own.paint(name, None, index).unwrap_or_default(),
    };
    let text = mapped.map_or_else(|| word.to_owned(), |m| m.0);
    Item {
        bounds: (None, None),
        spark: None,
        links: own.jumps(name, word, &text, &[]),
        name: Cow::Owned(own.title(name)),
        value: None,
        text,
        level: class,
        words: String::new(),
    }
}

/// Every value of every series, for bounds the panel does not set.
fn values(series: &[Series]) -> impl Iterator<Item = f64> {
    series.iter().flat_map(|s| s.points.iter().filter_map(|p| p.1))
}

/// The items of a panel: one per series, or one per reading when it lists all values.
fn items<'a>(series: &'a [Series], options: &Options) -> Vec<Item<'a>> {
    let unset = if options.look.all_values {
        super::chart::ALL_VALUES
    } else {
        MAX_ITEMS
    };
    let limit = options.look.limit.unwrap_or(unset).min(MAX_ITEMS);
    let texts = options.texts().iter().enumerate();
    let texts = texts.map(|(i, (name, text))| word(name, text, options, i));
    let series = series
        .iter()
        .filter(|s| options.picks(s.column()) && !options.field(&s.name, "number", "").hidden);
    if !options.look.all_values {
        let numbers = series.enumerate().map(|(i, s)| item(s, options, i));
        return numbers.chain(texts).take(limit).collect();
    }
    let mut out: Vec<Item> = series
        .flat_map(|s| s.points.iter().map(move |point| (s, *point)))
        .take(limit)
        .enumerate()
        .map(|(i, (s, point))| {
            let one = Series {
                row_of: s.row_of.clone(),
                // The only value of a series goes by its name, further ones by their time too.
                name: match s.points.len() {
                    1 => s.name.clone(),
                    _ => format!("{} {}", s.name, clock(point.0, true)),
                },
                points: vec![point],
            };
            let read = item(&one, options, i);
            Item {
                name: Cow::Owned(read.name.into_owned()),
                value: read.value,
                text: read.text,
                level: read.level,
                words: read.words,
                links: read.links,
                spark: read.spark,
                bounds: read.bounds,
            }
        })
        .collect();
    out.extend(texts.take(limit.saturating_sub(out.len())));
    out
}

/// Position of `value` between `min` and `max` in percent.
fn within(value: f64, min: f64, max: f64) -> f64 {
    ((value - min) / (max - min) * 100.0).clamp(0.0, 100.0)
}

fn pct(value: f64) -> String {
    format!("{value:.2}%")
}

/// The scale of gauges: the configured bounds, else 0 to 100, widened to hold every value.
fn bounds(items: &[Item], options: &Options) -> (f64, f64) {
    let values = || items.iter().filter_map(|i| i.value);
    let min = options.min.unwrap_or_else(|| values().fold(0.0, f64::min));
    let max = options.max.unwrap_or_else(|| values().fold(100.0, f64::max));
    if max > min { (min, max) } else { (min, min + 1.0) }
}

pub(super) struct Bar<'a> {
    /// How full the meter is, as a number of 100.
    pub(super) share: f64,
    pub(super) item: Item<'a>,
    pub(super) fill: String,
    /// Bottom edge to top of an upright bar.
    pub(super) rise: String,
    /// (left, width, level class) of each threshold band.
    pub(super) bands: Vec<(String, String, &'static str)>,
    /// Where each threshold begins, written under a gauge.
    pub(super) limits: Vec<String>,
    /// The filled part of a round gauge and its threshold bands.
    pub(super) arc: String,
    pub(super) arc_bands: Vec<(String, &'static str)>,
    /// The mark where the fill of a round gauge ends.
    pub(super) dot: Option<(String, String)>,
    /// Dashes that cut the round gauge into pieces.
    pub(super) cuts: Option<String>,
    /// (offset, level class, opacity) of the colours a gradient runs through.
    pub(super) stops: Vec<(String, &'static str, &'static str)>,
}

/// Part of a half circle, from `from` to `to` in percent of the way from left to right.
fn arc(radius: f64, from: f64, to: f64) -> String {
    if to - from <= 0.0 {
        return String::new();
    }
    let point = |percent: f64| {
        let angle = std::f64::consts::PI * (1.0 - percent / 100.0);
        format!("{:.4} {:.4}", radius * angle.cos(), -radius * angle.sin())
    };
    format!("M{} A{radius} {radius} 0 0 1 {}", point(from), point(to))
}

pub(super) fn bars<'a>(series: &'a [Series], options: &Options) -> (Vec<Bar<'a>>, String, String) {
    let options = &*options.spanned(values(series));
    let items = items(series, options);
    let (min, max) = bounds(&items, options);
    let span = move |item: &Item| {
        let (low, high) = (item.bounds.0.unwrap_or(min), item.bounds.1.unwrap_or(max));
        (low, if high > low { high } else { low + 1.0 })
    };
    // The scale written under the panel is that of its values when they all share one.
    let shared = items.first().map(span).filter(|s| items.iter().all(|i| span(i) == *s));
    let (min, max) = shared.unwrap_or((min, max));
    let limits: Vec<String> = options
        .steps
        .iter()
        .filter(|_| options.look.band_labels)
        .filter_map(|s| options.bound(s).map(|v| options.number(v)))
        .collect();
    let bands: Vec<(String, String, &'static str)> = options
        .steps
        .iter()
        .enumerate()
        .filter(|_| options.steps.len() > 1 && options.look.bands)
        .map(|(i, step)| {
            let left = options.bound(step).map_or(0.0, |v| within(v, min, max));
            let next = options.steps.get(i + 1).and_then(|s| options.bound(s));
            let right = next.map_or(100.0, |v| within(v, min, max));
            (pct(left), pct((right - left).max(0.0)), step.level.class())
        })
        .collect();
    let mut stops: Vec<(String, &'static str, &'static str)> = options
        .steps
        .iter()
        .filter(|_| options.steps.len() > 1)
        .map(|step| {
            let at = options.bound(step).map_or(0.0, |v| within(v, min, max));
            (pct(at), step.level.class(), "1")
        })
        .collect();
    if stops.is_empty() {
        stops = vec![("0%".into(), "", "0.35"), ("100%".into(), "", "1")];
    }
    let percent = |text: &str| text.trim_end_matches('%').parse::<f64>().unwrap_or_default();
    let arc_bands: Vec<(String, &'static str)> = bands
        .iter()
        .map(|(left, width, level)| (arc(1.2, percent(left), percent(left) + percent(width)), *level))
        .collect();
    let bars = items
        .into_iter()
        .map(|item| {
            // A field may have a scale of its own.
            let (min, max) = span(&item);
            // A field with its own scale is measured against its own readings.
            let own = series.iter().find(|s| s.name == item.name).map(|s| {
                let values: Vec<Option<f64>> = s.points.iter().map(|p| p.1.filter(|v| v.is_finite())).collect();
                (options.field(&s.name, "number", ""), values)
            });
            let scaled = own.as_ref().map(|(field, values)| field.of_series(values));
            let (min, max) = match &scaled {
                Some(Cow::Owned(own)) => (own.min.unwrap_or(min), own.max.unwrap_or(max)),
                _ => (min, max),
            };
            Bar {
                arc: {
                    let at = item.value.map(|v| within(v, min, max));
                    let from = options.look.neutral.map_or(0.0, |n| within(n, min, max));
                    at.map_or_else(String::new, |at| arc(1.0, from.min(at), from.max(at)))
                },
                dot: item.value.filter(|_| options.look.marker).map(|v| {
                    let angle = std::f64::consts::PI * (1.0 - within(v, min, max) / 100.0);
                    (format!("{:.4}", angle.cos()), format!("{:.4}", -angle.sin()))
                }),
                cuts: options.look.pieces.map(|(count, spacing)| {
                    let piece = 100.0 / f64::from(count);
                    let gap = piece * spacing * 0.5;
                    format!("{gap:.3} {:.3}", piece - gap)
                }),
                arc_bands: arc_bands.clone(),
                stops: stops.clone(),
                share: item.value.map_or(0.0, |v| within(v, min, max)),
                fill: pct(item.value.map_or(0.0, |v| within(v, min, max))),
                rise: pct(100.0 - item.value.map_or(0.0, |v| within(v, min, max))),
                limits: limits.clone(),
                bands: bands.clone(),
                item,
            }
        })
        .collect();
    (bars, options.number(min), options.number(max))
}

pub(super) struct Slice<'a> {
    pub(super) name: Cow<'a, str>,
    pub(super) text: String,
    pub(super) share: String,
    pub(super) path: String,
    pub(super) style: usize,
    /// The class of the colour scheme, over the colour of the style.
    pub(super) tone: &'static str,
    pub(super) links: Vec<Jump>,
    /// Text on the slice with its place, empty without labels.
    pub(super) label: (String, String, String),
    /// The place of its series, which decides the colour in a picture.
    pub(super) index: usize,
    /// What hovering the slice says, empty when the tooltip is off.
    pub(super) tip: String,
    /// Kept out of the legend.
    pub(super) unlisted: bool,
    value: Option<f64>,
}

/// Shares of the positive values, clockwise from the top. A missing value the panel has words for
/// stays in the list without a slice.
pub(super) fn slices<'a>(series: &'a [Series], options: &Options, donut: bool) -> Vec<Slice<'a>> {
    let options = &*options.spanned(values(series));
    let all = items(series, options);
    let total: f64 = all.iter().filter_map(|i| i.value).filter(|v| *v > 0.0).sum();
    let hidden = |name: &str| options.field(name, "number", "").style.hide;
    // Zeros have no slice, a tooltip of all series still names them.
    let mut rows: Vec<(Option<f64>, String)> = all
        .iter()
        .filter(|i| i.value.is_some_and(|v| v >= 0.0) && !hidden(&i.name).tooltip)
        .map(|i| {
            let share = i.value.unwrap_or_default() / total.max(f64::MIN_POSITIVE) * 100.0;
            (i.value, format!("{}: {} ({share:.1}%)", i.name, i.text))
        })
        .collect();
    let tooltip = &options.style.tooltip;
    tooltip.arrange(&mut rows);
    let every = options.look.tip_all.then(|| {
        let lines: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
        tooltip.fit(&lines.join("\n"))
    });
    let mut items: Vec<(usize, Item)> = all
        .into_iter()
        .filter(|i| match i.value {
            Some(v) => v > 0.0,
            None => i.text != "No data",
        })
        .enumerate()
        .collect();
    // Largest first unless the panel says otherwise, the colour stays with the series.
    let by = |i: &(usize, Item)| i.1.value.unwrap_or(f64::NEG_INFINITY);
    match options.look.slice_order.as_str() {
        "none" => {}
        "asc" => items.sort_by(|a, b| by(a).total_cmp(&by(b))),
        _ => items.sort_by(|a, b| by(b).total_cmp(&by(a))),
    }
    let inner = if donut { 0.55 } else { 0.0 };
    let point = |turn: f64, radius: f64| {
        let angle = turn * std::f64::consts::TAU;
        format!("{:.4} {:.4}", radius * angle.sin(), -radius * angle.cos())
    };
    let mut start = 0.0;
    items
        .into_iter()
        .map(|(i, item)| {
            let hide = hidden(&item.name);
            // Without a scheme the slices keep the series colours, thresholds do not repaint them.
            let tone = options.paint(&item.name, item.value, i).map_or("", |_| item.level);
            // A full circle cannot be one arc, so a lone slice stops just short of it.
            let part = (item.value.unwrap_or_default() / total.max(f64::MIN_POSITIVE)).min(0.99999);
            let (end, large) = (start + part, u8::from(part > 0.5));
            let mut path = format!(
                "M{} A1 1 0 {large} 1 {} L{} A{inner} {inner} 0 {large} 0 {}Z",
                point(start, 1.0),
                point(end, 1.0),
                point(end, inner),
                point(start, inner),
            );
            if item.value.is_none() {
                path.clear();
            }
            let share = format!("{:.1}%", part * 100.0);
            let words: Vec<&str> = options
                .look
                .slice_labels
                .iter()
                .filter_map(|wanted| match wanted.as_str() {
                    "name" => Some(item.name.as_ref()),
                    "value" => Some(item.text.as_str()),
                    "percent" => Some(share.as_str()),
                    _ => None,
                })
                .collect();
            let middle = (start + part / 2.0) * std::f64::consts::TAU;
            let radius = if donut { 0.78 } else { 0.65 };
            let label = (
                format!("{:.3}", radius * middle.sin()),
                format!("{:.3}", -radius * middle.cos()),
                // A sliver has no room for words, the legend still names it.
                if part < 0.05 { String::new() } else { words.join(" ") },
            );
            start = end;
            let tip = match &every {
                _ if tooltip.off || hide.tooltip => String::new(),
                Some(every) => every.clone(),
                None => tooltip.fit(&format!("{}: {} ({share})", item.name, item.text)),
            };
            Slice {
                index: i,
                tip,
                unlisted: hide.legend,
                value: item.value,
                label,
                tone,
                links: item.links,
                name: item.name,
                text: item.text,
                share,
                path,
                style: i % 4,
            }
        })
        .collect()
}

/// One entry of a bar gauge legend: level class, name and the value of each reducer.
type Key = (&'static str, String, Vec<String>);

/// The entries of a bar gauge legend, with the reducers it asks for.
fn bar_keys(bars: &[Bar], series: &[Series], options: &Options) -> (Vec<&'static str>, Vec<Key>) {
    let legend = &options.style.legend;
    let readings = |i: &usize| -> Vec<Option<f64>> {
        let name = bars[*i].item.name.as_ref();
        match series
            .iter()
            .find(|s| options.field(&s.name, "number", "").title(&s.name) == name)
        {
            Some(s) => s.points.iter().map(|p| p.1).collect(),
            None => vec![bars[*i].item.value],
        }
    };
    let mut order: Vec<usize> = (0..bars.len()).collect();
    legend.arrange(&mut order, |i| bars[*i].item.name.to_string(), readings);
    let heads = legend
        .calcs
        .iter()
        .map(|c| options::label(c).unwrap_or("Latest"))
        .collect();
    let keys = order
        .iter()
        .map(|i| {
            let item = &bars[*i].item;
            let values = readings(i);
            let cells = legend
                .calcs
                .iter()
                .map(|c| options::reduce(c, &values).map_or_else(String::new, |v| options.number(v)))
                .collect();
            (item.level, item.name.to_string(), cells)
        })
        .collect();
    (heads, keys)
}

/// Most series a histogram counts apart.
const MAX_SPLIT: usize = 10;

pub(super) struct Part {
    pub(super) style: usize,
    pub(super) x: String,
    pub(super) y: String,
    pub(super) width: String,
    pub(super) height: String,
    pub(super) count: usize,
}

/// The series of a histogram counted apart, over the same steps: names, and per step its bars.
fn split(series: &[Series], bins: &[Bin], stacked: bool) -> (Vec<String>, Vec<Vec<Part>>) {
    let series = &series[..series.len().min(MAX_SPLIT)];
    let Some(first) = bins.first() else {
        return (Vec::new(), Vec::new());
    };
    let mut counts = vec![vec![0usize; series.len()]; bins.len()];
    for (s, one) in series.iter().enumerate() {
        for v in one.points.iter().filter_map(|p| p.1) {
            if v.is_finite() && v.abs() < 1e300 {
                counts[(((v - first.start) / first.size) as usize).min(bins.len() - 1)][s] += 1;
            }
        }
    }
    let top = counts
        .iter()
        .map(|row| match stacked {
            true => row.iter().sum(),
            false => row.iter().copied().max().unwrap_or(0),
        })
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let slot = 100.0 / bins.len() as f64;
    let parts = counts
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut under = 0.0;
            row.into_iter()
                .enumerate()
                .map(|(s, count)| {
                    let height = count as f64 / top * 100.0;
                    let width = slot * 0.92 / if stacked { 1.0 } else { series.len() as f64 };
                    let left = slot * i as f64 + if stacked { 0.0 } else { width * s as f64 };
                    let y = 100.0 - height - under;
                    if stacked {
                        under += height;
                    }
                    Part {
                        style: s % 4,
                        x: pct(left),
                        y: pct(y),
                        width: pct(width),
                        height: pct(height),
                        count,
                    }
                })
                .collect()
        })
        .collect();
    (series.iter().map(|s| s.name.clone()).collect(), parts)
}

pub(super) struct Bin {
    /// Where the step begins and how wide it is.
    start: f64,
    size: f64,
    /// The bars of each series, when they are counted apart.
    pub(super) parts: Vec<Part>,
    pub(super) from: String,
    pub(super) to: String,
    pub(super) count: usize,
    pub(super) x: String,
    pub(super) y: String,
    pub(super) width: String,
    pub(super) height: String,
}

/// How often values of all series fall into equal steps.
pub(super) fn histogram(series: &[Series], size: Option<f64>) -> Vec<Bin> {
    buckets(series, size, 0.0, None)
}

/// `histogram` with the start of the steps shifted and a wanted number of them.
fn buckets(series: &[Series], size: Option<f64>, offset: f64, count: Option<usize>) -> Vec<Bin> {
    let values: Vec<f64> = series
        .iter()
        .flat_map(|s| s.points.iter().filter_map(|p| p.1))
        .filter(|v| v.is_finite() && v.abs() < 1e300)
        .collect();
    let Some(low) = values.iter().copied().reduce(f64::min) else {
        return Vec::new();
    };
    let high = values.iter().copied().fold(low, f64::max);
    let wanted = count.map_or_else(|| (values.len() as f64).sqrt().ceil(), |c| c as f64);
    let wanted = wanted.clamp(1.0, MAX_BINS as f64);
    let size = size.filter(|s| *s > 0.0).unwrap_or((high - low) / wanted);
    let size = if size > 0.0 { size } else { 1.0 };
    let offset = if offset.is_finite() { offset % size } else { 0.0 };
    let start = ((low - offset) / size).floor() * size + offset;
    let count = (((high - start) / size).floor() as usize + 1).min(MAX_BINS * 4);
    let mut counts = vec![0usize; count];
    for v in &values {
        counts[(((v - start) / size) as usize).min(count - 1)] += 1;
    }
    let top = counts.iter().copied().max().unwrap_or(1).max(1) as f64;
    counts
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            let height = n as f64 / top * 100.0;
            Bin {
                start: start + size * i as f64,
                size,
                parts: Vec::new(),
                from: number(start + size * i as f64),
                to: number(start + size * (i + 1) as f64),
                count: n,
                x: pct(i as f64 / count as f64 * 100.0),
                y: pct(100.0 - height),
                width: pct(100.0 / count as f64 * 0.92),
                height: pct(height),
            }
        })
        .collect()
}

/// A row name and its cells of (strength 0 to 4 or none, text).
pub(super) type HeatRow = (String, Vec<(Option<usize>, String)>);

pub(super) struct Heat {
    /// Pixel height of each row when the panel scales them by their bounds, else empty.
    pub(super) heights: Vec<u32>,
    pub(super) times: Vec<(i64, String)>,
    pub(super) rows: Vec<HeatRow>,
    /// (strength, what it stands for), darkest last.
    pub(super) legend: Vec<(usize, String)>,
}

/// The series with the values the panel filters out turned into holes: `le` hides what is at or
/// below it, `ge` what is at or above it.
fn kept(series: &[Series], filter: &Value) -> Vec<Series> {
    let (le, ge) = (filter["le"].as_f64(), filter["ge"].as_f64());
    series
        .iter()
        .map(|s| Series {
            row_of: None,
            name: s.name.clone(),
            points: s
                .points
                .iter()
                .map(|&(t, v)| {
                    (
                        t,
                        v.filter(|v| le.is_none_or(|le| *v > le) && ge.is_none_or(|ge| *v < ge)),
                    )
                })
                .collect(),
        })
        .collect()
}

/// The height of each bucket row in proportion to the range it covers, on the scale asked for.
/// Series that are not named by an upper bound leave the rows even.
fn bucket_heights(names: &[String], scale: &Value) -> Vec<u32> {
    let log = scale["type"] == "log";
    if !log && scale["type"] != "linear" {
        return Vec::new();
    }
    let at = |bound: f64| {
        if log {
            bound.max(f64::MIN_POSITIVE).log10()
        } else {
            bound
        }
    };
    let bounds: Option<Vec<f64>> = names
        .iter()
        .map(|n| {
            let bound = series_labels(n).find(|l| l.0 == "le").map_or(n.as_str(), |l| l.1);
            bound.trim_matches('"').parse::<f64>().ok()
        })
        .collect();
    let Some(bounds) = bounds else { return Vec::new() };
    let spans: Vec<f64> = bounds
        .iter()
        .enumerate()
        .map(|(i, &high)| {
            let low = match i {
                0 if log => high / 10.0,
                0 => 0.0,
                _ => bounds[i - 1],
            };
            let span = at(high) - at(low);
            if span.is_finite() { span.abs() } else { 0.0 }
        })
        .collect();
    let widest = spans.iter().copied().fold(0.0, f64::max);
    if widest <= 0.0 {
        return Vec::new();
    }
    // The open last bucket is as tall as the one before it.
    let last = spans.len().saturating_sub(2);
    (0..spans.len())
        .map(|i| {
            let span = if bounds[i].is_infinite() { spans[last] } else { spans[i] };
            (span / widest * 96.0).round().max(8.0) as u32
        })
        .collect()
}

impl Heat {
    fn height(&self, row: &usize) -> Option<u32> {
        self.heights.get(*row).copied()
    }

    fn has_holes(&self) -> bool {
        self.rows.iter().flat_map(|r| &r.1).any(|cell| cell.0.is_none())
    }
}

/// One observation, and the cell it falls in when it has one.
pub(super) struct Mark {
    /// (row, column) of the heatmap.
    at: Option<(usize, usize)>,
    time: i64,
    clock: String,
    text: String,
    link: Option<String>,
}

impl Mark {
    fn falls_in(&self, row: &usize, column: &usize) -> bool {
        self.at == Some((*row, *column))
    }
}

const MAX_MARKS: usize = 100;

/// Places observations on a heatmap. A counted one has its value `steps`, otherwise each series is
/// a bucket named by its upper bound.
fn marks(heat: &Heat, series: &[Series], steps: Option<&[(f64, f64)]>, observed: Vec<Exemplar>) -> Vec<Mark> {
    let bounds: Vec<(f64, usize)> = series
        .iter()
        .take(MAX_ITEMS)
        .enumerate()
        .filter_map(|(row, s)| {
            let bound = s
                .name
                .split(", ")
                .find_map(|l| l.strip_prefix("le="))
                .unwrap_or(&s.name);
            Some((bound.trim_matches('"').parse().ok()?, row))
        })
        .collect();
    let row = |value: f64| match steps {
        Some(steps) => steps
            .iter()
            .rposition(|step| value >= step.0)
            .map(|at| steps.len() - 1 - at),
        None => bounds
            .iter()
            .filter(|b| b.0 >= value)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|b| b.1),
    };
    observed
        .into_iter()
        .take(MAX_MARKS)
        .map(|e| {
            let column = heat.times.iter().rposition(|t| t.0 <= e.at);
            Mark {
                at: row(e.value).zip(column),
                time: e.at,
                clock: clock(e.at, false),
                text: e.text,
                link: e.link,
            }
        })
        .collect()
}

/// The edges of steps whose bounds are powers of `base`: negative values mirror the positive ones
/// and one step around zero holds what lies closer to it than any other.
fn powers(series: &[Series], base: f64) -> Vec<(f64, f64)> {
    let sizes = || values(series).map(f64::abs).filter(|v| *v > 0.0 && *v < 1e300);
    let Some(low) = sizes().reduce(f64::min) else {
        return Vec::new();
    };
    let high = sizes().fold(low, f64::max);
    let from = low.log(base).floor() as i32;
    let to = (high.log(base).floor() as i32 + 1).min(from + MAX_BINS as i32);
    let up = || (from..to).map(|e| (base.powi(e), base.powi(e + 1)));
    let negative = values(series).any(|v| v < 0.0);
    let mut edges: Vec<(f64, f64)> = Vec::new();
    if negative {
        edges.extend(up().rev().map(|(a, b)| (-b, -a)));
    }
    if negative || values(series).any(|v| v == 0.0) {
        let near = base.powi(from);
        edges.push((if negative { -near } else { 0.0 }, near));
    }
    if values(series).any(|v| v > 0.0) {
        edges.extend(up());
    }
    edges
}

/// The class that gives a heatmap the hue its scheme is named after.
fn scheme(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    ["blue", "green", "orange", "red", "purple", "grey"]
        .into_iter()
        .zip(["hue-2", "hue-ok", "hue-3", "hue-bad", "", "hue-4"])
        .find(|(word, _)| name.contains(word))
        .map_or("", |found| found.1)
}

/// How many readings of all series fall in each step of value (rows) at each time (columns).
/// The value steps a calculated heatmap counts into, lowest first.
fn steps(series: &[Series], size: Option<f64>, log: Option<f64>) -> Vec<(f64, f64)> {
    match log {
        Some(base) => powers(series, base),
        None => buckets(series, size, 0.0, None)
            .iter()
            .map(|b| (b.start, b.start + b.size))
            .collect(),
    }
}

fn counted(series: &[Series], size: Option<f64>, log: Option<f64>, power: f64) -> Heat {
    let edges = steps(series, size, log);
    let times: Vec<i64> = series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let per_column = times.len().div_ceil(MAX_COLUMNS).max(1);
    let columns: Vec<&[i64]> = times.chunks(per_column).collect();
    let mut counts = vec![vec![0usize; columns.len()]; edges.len()];
    for (t, v) in series.iter().flat_map(|s| &s.points) {
        let Some(v) = v.filter(|v| v.is_finite()) else { continue };
        let column = times.binary_search(t).unwrap_or_default() / per_column;
        let row = edges.iter().rposition(|e| v >= e.0).unwrap_or_default();
        if let Some(cell) = counts.get_mut(row).and_then(|r| r.get_mut(column)) {
            *cell += 1;
        }
    }
    let top = counts.iter().flatten().copied().max().unwrap_or(0).max(1);
    let rows = edges
        .iter()
        .zip(counts)
        // The highest values on top.
        .rev()
        .map(|(edge, row)| {
            let cells = row.into_iter().map(|n| {
                let strength = ((n as f64 / top as f64).powf(power) * 4.0).ceil().clamp(1.0, 4.0) as usize;
                ((n > 0).then_some(strength), format!("{n} readings"))
            });
            (format!("{} to {}", number(edge.0), number(edge.1)), cells.collect())
        })
        .collect();
    // The counts each strength covers, none for a strength no count can have.
    let legend = (1..=4)
        .map(|s| {
            let upto = |s: usize| ((s as f64 / 4.0).powf(1.0 / power) * top as f64).floor() as usize;
            (s, upto(s - 1) + 1, upto(s))
        })
        .filter(|(_, low, high)| low <= high)
        .map(|(s, low, high)| (s, format!("{low} to {high} readings")))
        .collect();
    Heat {
        heights: Vec::new(),
        times: columns.iter().map(|c| (c[0], clock(c[0], false))).collect(),
        rows,
        legend,
    }
}

/// One row per series, one column per time, neighbouring times averaged when there are too many.
pub(super) fn heatmap(series: &[Series], power: f64) -> Heat {
    heatmap_written(series, power, &number)
}

fn heatmap_written(series: &[Series], power: f64, write: &dyn Fn(f64) -> String) -> Heat {
    let times: Vec<i64> = series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let per_column = times.len().div_ceil(MAX_COLUMNS).max(1);
    let columns: Vec<&[i64]> = times.chunks(per_column).collect();
    let cells: Vec<Vec<Option<f64>>> = series
        .iter()
        .take(MAX_ITEMS)
        .map(|s| {
            let points: BTreeMap<i64, f64> = s
                .points
                .iter()
                .filter_map(|p| Some((p.0, p.1.filter(|v| v.is_finite())?)))
                .collect();
            columns
                .iter()
                .map(|column| {
                    let known: Vec<f64> = column.iter().filter_map(|t| points.get(t).copied()).collect();
                    (!known.is_empty()).then(|| known.iter().sum::<f64>() / known.len() as f64)
                })
                .collect()
        })
        .collect();
    let known = || cells.iter().flatten().flatten().copied();
    let low = known().fold(f64::INFINITY, f64::min);
    let high = known().fold(f64::NEG_INFINITY, f64::max);
    let strength = |v: f64| {
        if high > low {
            (((v - low) / (high - low)).powf(power) * 4.999) as usize
        } else {
            2
        }
    };
    let legend = match known().next() {
        Some(_) => (0..5)
            .map(|s| {
                let at = |n: usize| low + (high - low) * (n as f64 / 5.0).powf(1.0 / power);
                (s, format!("{} to {}", write(at(s)), write(at(s + 1))))
            })
            .collect(),
        None => Vec::new(),
    };
    Heat {
        heights: Vec::new(),
        legend,
        times: columns.iter().map(|c| (c[0], clock(c[0], false))).collect(),
        rows: series
            .iter()
            .zip(cells)
            .map(|(s, row)| {
                let row = row
                    .into_iter()
                    .map(|c| (c.map(strength), c.map_or_else(|| "No data".into(), write)));
                (s.name.clone(), row.collect())
            })
            .collect(),
    }
}

pub(super) struct Span {
    pub(super) state: String,
    pub(super) level: &'static str,
    /// Tells neighbouring states apart without relying on colour.
    pub(super) shade: usize,
    pub(super) from: i64,
    pub(super) to: i64,
    pub(super) from_text: String,
    pub(super) to_text: String,
    pub(super) x: String,
    pub(super) width: String,
    pub(super) links: Vec<Jump>,
}

pub(super) struct Track {
    pub(super) name: String,
    pub(super) spans: Vec<Span>,
}

/// Runs of the same state per field, until the next change or the end of the range.
pub(super) fn timeline(frames: &[(String, Frame)], options: &Options, (from, to): (i64, i64)) -> Vec<Track> {
    let mut tracks = Vec::new();
    // Shared, so that a state looks the same on every row.
    let mut shades: Vec<String> = Vec::new();
    for (_, frame) in frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        }) else {
            continue;
        };
        for field in &frame.fields {
            let states: Vec<Option<String>> = match &field.values {
                Values::Number(v) => v
                    .iter()
                    .map(|v| v.filter(|v| v.is_finite()).map(|v| v.to_string()))
                    .collect(),
                Values::Text(v) => v.clone(),
                Values::Bool(v) => v.iter().map(|v| v.map(|v| v.to_string())).collect(),
                Values::Time(_) | Values::Nested(_) => continue,
            };
            let name = field_name(frame, field);
            let numbers = frames.iter().flat_map(|f| &f.1.fields).flat_map(|f| match &f.values {
                Values::Number(v) => v.as_slice(),
                _ => &[],
            });
            let own = options.field(&name, "number", &frame.ref_id);
            let own = own.spanned(numbers.filter_map(|v| *v));
            let mut runs: Vec<(Option<String>, i64)> = Vec::new();
            let mut before: Option<i64> = None;
            for (t, state) in times.iter().zip(states) {
                let Some(t) = t else { continue };
                // A silence longer than the panel allows is a hole, not more of the last state.
                if let Some(end) = before
                    .zip(options.look.gap_after)
                    .and_then(|(b, gap)| (*t - b > gap).then_some(b + gap))
                {
                    runs.push((None, end));
                }
                before = Some(*t);
                if !options.look.merge || runs.last().is_none_or(|run| run.0 != state) {
                    runs.push((state, *t));
                }
            }
            let spans = (0..runs.len())
                .filter_map(|i| {
                    let (raw, start) = (&runs[i].0, runs[i].1);
                    let end = runs.get(i + 1).map_or(to.max(start), |next| next.1);
                    let mapped = own.map(raw.as_deref());
                    // A missing reading stays a hole unless a mapping names it.
                    let state = match &mapped {
                        Some(mapped) => mapped.0.clone(),
                        None => raw.clone()?,
                    };
                    let number = raw.as_deref().and_then(|v| v.parse().ok());
                    let level = match &mapped {
                        Some(mapped) => mapped.1.class(),
                        None => own
                            .paint(&name, number, tracks.len())
                            .unwrap_or_else(|| number.map(|v| own.level(v).0).unwrap_or_default().class()),
                    };
                    let links = own.jumps(&name, raw.as_deref().unwrap_or_default(), &state, &[]);
                    if !shades.contains(&state) {
                        shades.push(state.clone());
                    }
                    let shade = shades.iter().position(|s| *s == state).unwrap_or_default() % 4;
                    let span = (to - from).max(1) as f64;
                    let left = within(start as f64, from as f64, from as f64 + span);
                    let right = within(end as f64, from as f64, from as f64 + span);
                    Some(Span {
                        state,
                        level,
                        links,
                        shade,
                        from: start / 1000,
                        to: end / 1000,
                        from_text: clock(start / 1000, true),
                        to_text: clock(end / 1000, true),
                        x: pct(left),
                        width: pct(right - left),
                    })
                })
                .collect();
            tracks.push(Track {
                name: own.title(&name),
                spans,
            });
            if tracks.len() == MAX_ITEMS {
                return tracks;
            }
        }
    }
    tracks
}

pub(super) struct Line {
    pub(super) t: i64,
    pub(super) at: String,
    /// How many equal neighbouring lines this one stands for.
    pub(super) times: usize,
    /// The word found in the line, so urgency does not rest on colour.
    pub(super) severity: &'static str,
    pub(super) level: &'static str,
    pub(super) text: String,
    pub(super) labels: String,
    /// Milliseconds, for the address of the line.
    pub(super) ms: i64,
    /// Nanoseconds, when the source says them.
    pub(super) ns: Option<i64>,
    /// The time in full, when the panel asks for nanoseconds.
    exact: Option<String>,
    /// The values shown in place of the line, when fields are chosen.
    fields: Vec<String>,
    /// The address of the lines around this one, when the panel offers it.
    context: String,
    /// The line cut into (class, words) when it is highlighted.
    tokens: Vec<(&'static str, String)>,
    pub(super) pairs: Vec<(String, String)>,
    /// (heading when a new group starts, label, value, address that shows only lines with it)
    filters: Vec<(&'static str, String, String, String)>,
    /// Where it was found: which result, which row.
    pub(in crate::ui) from: (usize, usize),
    /// What its source reads out of it or links to.
    followed: Vec<Followed>,
}

/// The word for how bad a line says it is, with its level.
fn severity(line: &str) -> (&'static str, Level) {
    let lower = line.to_lowercase();
    if ["error", "fatal", "panic"].iter().any(|w| lower.contains(w)) {
        ("Error", Level::Bad)
    } else if lower.contains("warn") {
        ("Warning", Level::Warn)
    } else {
        ("", Level::Plain)
    }
}

/// The log lines a panel draws, newest first.
pub(super) fn lines(frames: &[(String, Frame)]) -> Vec<Line> {
    let mut out = all_lines(frames);
    out.truncate(MAX_LINES);
    out
}

/// Every line the queries returned, newest first: the first text column of every frame that has
/// a time.
pub(super) fn all_lines(frames: &[(String, Frame)]) -> Vec<Line> {
    let mut out = Vec::new();
    for (at, (_, frame)) in frames.iter().enumerate() {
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
        let pairs: Vec<(String, String)> = labels.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let exact = frame.fields.iter().find_map(|f| match &f.values {
            Values::Text(v) if f.name == "tsNs" => Some(v),
            _ => None,
        });
        for (row, (t, line)) in times.iter().zip(text).enumerate() {
            let (Some(t), Some(line)) = (t, line) else { continue };
            // OpenTelemetry says how bad a line is in a label, the words of the line come second.
            let said = ["severity_text", "detected_level", "level"]
                .iter()
                .find_map(|k| pairs.iter().find(|p| p.0 == *k));
            let (severity, level) = severity(said.map_or(line.as_str(), |p| p.1.as_str()));
            out.push(Line {
                times: 1,
                t: *t,
                at: clock(t / 1000, true),
                severity,
                level: level.class(),
                text: line.clone(),
                labels: labels.join(", "),
                ms: *t,
                ns: exact.and_then(|v| v.get(row)?.as_deref()?.parse().ok()),
                exact: None,
                fields: Vec::new(),
                context: String::new(),
                tokens: Vec::new(),
                pairs: pairs.clone(),
                filters: Vec::new(),
                from: (at, row),
                followed: Vec::new(),
            });
        }
    }
    out.sort_by_key(|l| std::cmp::Reverse(l.t));
    out.iter_mut().for_each(|l| l.t /= 1000);
    out
}

/// The moments written under cells that run along time, and whether they need their day.
fn along(from: i64, to: i64) -> (Vec<(i64, String)>, bool) {
    let dated = from.div_euclid(86_400) != to.div_euclid(86_400);
    let moments = [from, from + (to - from) / 2, to].map(|t| (t, clock(t, dated)));
    (moments.into(), dated)
}

#[derive(Template)]
#[template(path = "panels.html")]
struct View<'a> {
    kind: &'a str,
    id: &'a str,
    title: &'a str,
    unit: &'a str,
    bars: Vec<Bar<'a>>,
    look: &'a Look,
    /// Classes of the gauge list or the pie.
    layout: String,
    legend: PieLegend,
    min: String,
    max: String,
    slices: Vec<Slice<'a>>,
    /// The slices the legend lists, in its order.
    listed: Vec<usize>,
    /// The legend of a bar gauge: (level class, name, value of each reducer).
    keys: Vec<Key>,
    key_heads: Vec<&'static str>,
    bins: Vec<Bin>,
    /// Names of the series a histogram counts apart.
    split: Vec<String>,
    /// Whether a pointer on a slice reads its values.
    tips: bool,
    /// Opacity of the bars of a histogram.
    fill: Option<String>,
    heat: Option<Heat>,
    exemplar_tone: &'static str,
    /// Widest and tallest tooltip, and whether it draws the column of values.
    tip: (Option<u64>, Option<u64>, bool),
    axis_width: Option<u64>,
    marks: Vec<Mark>,
    /// Class of the hue of a heatmap.
    scheme: &'static str,
    /// Class of the space between heatmap cells, and whether its scale is written under it.
    gap: &'static str,
    scale_shown: bool,
    /// The first, middle and last moment of cells that run along time, and whether days differ.
    times: Vec<(i64, String)>,
    dated: bool,
    tracks: Vec<Track>,
    /// Each state once: name, level class, shade.
    states: Vec<(String, &'static str, usize)>,
    logs: Option<Logs>,
    /// What the panel asked for that is only approximated.
    note: Option<&'a str>,
    /// Pie slices shade from the middle out.
    fade: bool,
    /// State names stand above their bars.
    above: bool,
    round: bool,
}

/// The names a bar chart puts along its axis: the first text column of a result without times.
fn category_column(frame: &Frame) -> Option<(&str, &[Option<String>])> {
    if frame.fields.iter().any(|f| matches!(f.values, Values::Time(_))) {
        return None;
    }
    frame.fields.iter().find_map(|f| match &f.values {
        Values::Text(names) => Some((f.name.as_str(), names.as_slice())),
        _ => None,
    })
}

/// (name of the column, its names) when a bar chart has names to stand on instead of times.
fn axis_names<'a>(json: &Value, frames: &'a [(String, Frame)]) -> Option<(&'a str, &'a [Option<String>])> {
    let frame = &frames.first()?.1;
    match json["options"]["xField"].as_str() {
        Some(wanted) => frame.fields.iter().find_map(|f| match &f.values {
            Values::Text(names) if f.name == wanted => Some((f.name.as_str(), names.as_slice())),
            _ => None,
        }),
        None => category_column(frame),
    }
}

pub fn has_categories(json: &Value, frames: &[(String, Frame)]) -> bool {
    axis_names(json, frames).is_some()
}

/// Bars by category, from the first result.
pub fn categories(
    id: &str,
    title: &str,
    unit: &str,
    json: &Value,
    frames: &[(String, Frame)],
    mut options: Options,
) -> askama::Result<String> {
    let (axis, names) = axis_names(json, frames).unwrap_or(("", &[]));
    let by = json["options"]["colorByField"].as_str().unwrap_or_default();
    let series: Vec<Series> = frames
        .iter()
        .take(1)
        .flat_map(|f| &f.1.fields)
        .filter(|f| f.name != axis && f.name != by)
        .filter_map(|f| match &f.values {
            Values::Number(values) => Some(Series {
                row_of: None,
                name: f.name.clone(),
                points: (0..).zip(values.iter().copied().take(MAX_COLUMNS)).collect(),
            }),
            _ => None,
        })
        .take(MAX_ITEMS)
        .collect();
    let mut series = series;
    transformed(json, &mut series);
    // Bar charts keep stacking in their own options.
    options.style.stack = match json["options"]["stacking"].as_str() {
        Some("normal") => Stack::Normal,
        Some("percent") => Stack::Percent,
        _ => options.style.stack,
    };
    let mut names: Vec<String> = names
        .iter()
        .take(MAX_COLUMNS)
        .map(|n| n.clone().unwrap_or_else(|| "No name".into()))
        .collect();
    let colored = frames
        .first()
        .and_then(|f| f.1.fields.iter().find(|f| !by.is_empty() && f.name == by));
    let colors = colored
        .map(|field| by_field(field, &options, &mut names))
        .unwrap_or_default();
    if json["options"]["orientation"] == "horizontal" {
        return BarRows::new(id, title, unit, &names, &series, &colors, &options).render();
    }
    let chart = Chart {
        id: id.into(),
        title: title.into(),
        unit: unit.into(),
        kind: Kind::Bar,
        series,
        options,
    };
    chart.render_categories(&names, &colors)
}

/// The class of each category by the value of another field, which also joins its name, so that
/// the colour is never the only sign.
fn by_field(field: &crate::frame::Field, options: &Options, names: &mut [String]) -> Vec<&'static str> {
    const TONES: [&str; 4] = ["tone-0", "tone-1", "tone-2", "tone-3"];
    let own = options.field(&field.name, "number", "");
    let mut seen: Vec<String> = Vec::new();
    names
        .iter_mut()
        .enumerate()
        .map(|(i, name)| {
            let (raw, number) = match &field.values {
                Values::Number(v) => {
                    let v = v.get(i).copied().flatten();
                    (v.map(|v| v.to_string()), v)
                }
                Values::Text(v) => (v.get(i).cloned().flatten(), None),
                Values::Bool(v) => (v.get(i).copied().flatten().map(|v| v.to_string()), None),
                _ => (None, None),
            };
            let Some(raw) = raw else { return "" };
            let mapped = own.map(Some(&raw));
            let text = match (&mapped, number) {
                (Some(mapped), _) => mapped.0.clone(),
                (None, Some(number)) => own.number(number),
                (None, None) => raw.clone(),
            };
            let _ = write!(name, " ({text})");
            match (mapped.filter(|m| m.1 != Level::Plain), number) {
                (Some(mapped), _) => mapped.1.class(),
                (None, Some(number)) => own.level(number).0.class(),
                (None, None) => {
                    if !seen.contains(&raw) {
                        seen.push(raw.clone());
                    }
                    TONES[seen.iter().position(|s| *s == raw).unwrap_or_default() % TONES.len()]
                }
            }
        })
        .collect()
}

pub(super) struct Segment {
    style: usize,
    tone: &'static str,
    name: String,
    text: String,
    x: String,
    width: String,
}

/// Horizontal bars by category: one meter per series, or one of stacked parts.
#[derive(Template)]
#[template(path = "panel_barrows.html")]
struct BarRows<'a> {
    id: &'a str,
    title: &'a str,
    unit: &'a str,
    /// (category, its meters, each a list of segments)
    rows: Vec<(String, Vec<Vec<Segment>>)>,
}

impl<'a> BarRows<'a> {
    fn new(
        id: &'a str,
        title: &'a str,
        unit: &'a str,
        names: &[String],
        series: &[Series],
        colors: &[&'static str],
        options: &Options,
    ) -> Self {
        let value = |s: &Series, i: usize| s.points.get(i).and_then(|p| p.1).filter(|v| v.is_finite());
        let total = |i: usize| series.iter().filter_map(|s| value(s, i)).map(f64::abs).sum::<f64>();
        let stack = options.style.stack;
        let most = (0..names.len())
            .map(|i| match stack {
                Stack::None => series
                    .iter()
                    .filter_map(|s| value(s, i))
                    .map(f64::abs)
                    .fold(0.0, f64::max),
                _ => total(i),
            })
            .fold(0.0, f64::max);
        let rows = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let scale = match stack {
                    Stack::Percent => total(i),
                    _ => most,
                };
                let mut under = 0.0;
                let segments = series.iter().enumerate().map(|(s, one)| {
                    let own = options.field(&one.name, "number", "");
                    let v = value(one, i);
                    let width = v.map_or(0.0, f64::abs) / scale.max(f64::MIN_POSITIVE) * 100.0;
                    let x = if stack == Stack::None { 0.0 } else { under };
                    under += width;
                    Segment {
                        style: s % 4,
                        tone: colors.get(i).copied().unwrap_or_default(),
                        name: own.title(&one.name),
                        text: v.map_or_else(|| "No data".into(), |v| own.number(v)),
                        x: pct(x),
                        width: pct(width),
                    }
                });
                let meters = match stack {
                    Stack::None => segments.map(|s| vec![s]).collect(),
                    _ => vec![segments.collect()],
                };
                (name.clone(), meters)
            })
            .collect();
        Self { id, title, unit, rows }
    }
}

struct PieLegend {
    hidden: bool,
    table: bool,
    right: bool,
    value: bool,
    percent: bool,
    overflow: &'static str,
    width: Option<u32>,
}

fn layout(options: &Options) -> String {
    let look = &options.look;
    let classes = [
        (look.stacked == Some(false), " upright"),
        (look.centered, " centered"),
        (look.name_left, " name-left"),
        (look.background, " tinted"),
    ];
    classes.iter().filter(|c| c.0).map(|c| c.1).collect()
}

/// What the page shows of the log lines: searched, ordered and folded as asked.
struct Logs {
    /// Searching, linking and filtering lines.
    interactive: bool,
    /// (field name, chosen, address that turns it on or off).
    selector: Vec<(String, bool, String)>,
    columns: bool,
    sidebar: bool,
    infinite: bool,
    level: bool,
    small: bool,
    lines: Vec<Line>,
    find: String,
    /// The parameter the search box sends, and the ones it has to keep.
    name: String,
    hidden: Vec<(String, String)>,
    time: bool,
    wrap: bool,
    labels: bool,
    details: bool,
    /// (label=value, address without it) of the chosen label filter.
    chosen: Option<(String, String)>,
    /// Labels every shown line has, written once.
    common: Vec<(String, String)>,
    /// The shown lines as a file, when the panel allows it.
    download: Option<String>,
    /// (at the start of the list, at its end): addresses that show the lines beyond each end.
    more: Option<(Jump, Jump)>,
}

/// The times just before and just after the shown lines, as long as the range is. A range that
/// reaches now stays open, so newer lines keep coming.
// ponytail: a window with more lines than the query's limit keeps its newest, so reading towards
// newer lines can skip some. A cursor per source would be needed to avoid it.
fn beyond(page: &Page, (from, to): (i64, i64), lines: &[Line], now: i64) -> (String, String) {
    let oldest = lines.iter().map(|l| l.ms).min().unwrap_or(from);
    let newest = lines.iter().map(|l| l.ms).max().unwrap_or(to);
    let width = (to - from).max(1);
    let address = |from: i64, to: String| {
        let kept = page.query.iter().filter(|(k, _)| k != "from" && k != "to");
        let mut query: Vec<String> = kept.map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect();
        query.push(format!("from={from}"));
        query.push(format!("to={to}"));
        format!("?{}", query.join("&"))
    };
    let later = newest.saturating_add(width);
    let later = if later >= now {
        "now".to_owned()
    } else {
        later.to_string()
    };
    (
        address((oldest - width).max(0), oldest.to_string()),
        address(newest, later),
    )
}

/// The part of an OpenTelemetry record a label belongs to.
fn group(label: &str) -> &'static str {
    let resource = [
        "service_",
        "k8s_",
        "host_",
        "deployment_",
        "cloud_",
        "container_",
        "telemetry_",
        "process_",
    ];
    if matches!(label, "trace_id" | "span_id" | "trace_flags") {
        "Trace"
    } else if resource.iter().any(|start| label.starts_with(start)) {
        "Resource"
    } else {
        "Attributes"
    }
}

/// The labels all lines share.
fn shared_labels(lines: &[Line]) -> Vec<(String, String)> {
    let mut common = lines.first().map(|l| l.pairs.clone()).unwrap_or_default();
    for line in lines {
        common.retain(|pair| line.pairs.contains(pair));
    }
    common
}

/// The lines as tab separated text in a `data:` address, so nothing has to be fetched again.
fn download(lines: &[Line]) -> String {
    let mut text = String::from("time\tseverity\tline\tlabels\n");
    let flat = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    for line in lines {
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}",
            line.at,
            line.severity,
            flat(&line.text),
            flat(&line.labels)
        );
    }
    format!(
        "data:text/tab-separated-values;charset=utf-8;base64,{}",
        STANDARD.encode(text)
    )
}

/// A line without what differs between repeats of it.
pub(super) fn signature(text: &str, strategy: &str) -> String {
    match strategy {
        "exact" => text.into(),
        "numbers" => text.chars().filter(|c| !c.is_ascii_digit()).collect(),
        _ => text.chars().filter(|c| !c.is_alphanumeric()).collect(),
    }
}

/// An OpenTelemetry record on one line: thread, exception, body, then the attributes that are
/// neither the resource nor the fields of the record. `None` for a line of another kind.
fn otel_line(body: &str, pairs: &[(String, String)], with_attributes: bool) -> Option<String> {
    pairs.iter().find(|p| p.0 == "severity_number")?;
    const LEAD: [&str; 3] = ["thread_name", "exception_type", "exception_message"];
    let resource = [
        "aws",
        "cloud",
        "cloudfoundry",
        "container",
        "deployment",
        "faas",
        "gcp",
        "host",
        "k8s",
        "os",
        "process",
        "service",
        "telemetry",
        "cluster",
        "namespace",
        "pod",
    ];
    let record = [
        "flags",
        "observed_timestamp",
        "severity_number",
        "severity_text",
        "span_id",
        "trace_id",
        "detected_level",
    ];
    let led = LEAD
        .iter()
        .filter_map(|name| pairs.iter().find(|p| p.0 == *name).map(|p| p.1.clone()));
    let attributes = pairs
        .iter()
        .filter(|(k, v)| {
            if !with_attributes {
                return false;
            }
            let name = k.replace('.', "_");
            let of_resource = resource.iter().any(|r| {
                name.strip_prefix(r).is_some_and(|rest| {
                    rest.starts_with('_') || rest.is_empty() && matches!(*r, "cluster" | "namespace" | "pod")
                })
            });
            !v.is_empty() && !of_resource && !record.contains(&name.as_str()) && !LEAD.contains(&k.as_str())
        })
        .map(|(k, v)| format!("{k}={v}"));
    Some(
        led.chain([body.to_owned()])
            .chain(attributes)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// A time to the nanosecond.
fn to_the_nanosecond(ns: i64) -> String {
    let (secs, rest) = (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
    format!("{}:{:02}.{rest:09} UTC", clock(secs, true), secs.rem_euclid(60))
}

/// Cuts a line so that numbers, quoted words and the names of `name=value` pairs can stand out.
pub(super) fn highlighted(line: &str) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let (class, end) = if first == '"' {
            ("tok-str", rest[1..].find('"').map_or(rest.len(), |at| at + 2))
        } else if first.is_alphanumeric() || first == '_' {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.')))
                .unwrap_or(rest.len());
            let class = if rest[end..].starts_with('=') {
                "tok-key"
            } else if first.is_ascii_digit() {
                "tok-num"
            } else {
                ""
            };
            (class, end)
        } else {
            ("", first.len_utf8())
        };
        match out.last_mut() {
            Some(last) if last.0 == class && class.is_empty() => last.1.push_str(&rest[..end]),
            _ => out.push((class, rest[..end].to_owned())),
        }
        rest = &rest[end..];
    }
    out
}

/// The `name=value` labels a series is named by.
fn series_labels(name: &str) -> impl Iterator<Item = (&str, &str)> {
    super::options::bare(name)
        .split(", ")
        .filter_map(|pair| pair.split_once('='))
}

/// The legend filter by labels: keeps the series the page asks for and returns the links that
/// choose them. Values of one label widen the choice, another label narrows it.
pub fn faceted(id: &str, panel: &Value, page: &Page, series: &mut Vec<Series>) -> Option<String> {
    if panel["options"]["legend"]["enableFacetedFilter"] != true {
        return None;
    }
    let key = format!("facet-{id}");
    let chosen: Vec<(&str, &str)> = page
        .query
        .iter()
        .find(|p| p.0 == key)
        .map(|p| p.1.split(',').filter_map(|pair| pair.split_once('=')).collect())
        .unwrap_or_default();
    let mut all: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (name, value) in series.iter().flat_map(|s| series_labels(&s.name)) {
        all.entry(name).or_default().insert(value);
    }
    let mut out = String::from("<details class=\"facets\"><summary>Filter by label</summary>");
    for (name, values) in all.iter().take(MAX_ITEMS) {
        let _ = write!(out, "<p><span class=\"muted\">{}</span>", escaped(name));
        for value in values.iter().take(MAX_ITEMS) {
            let on = chosen.contains(&(*name, *value));
            let mut next: Vec<(&str, &str)> = chosen.iter().copied().filter(|c| *c != (*name, *value)).collect();
            if !on {
                next.push((name, value));
            }
            let next: Vec<String> = next.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let _ = write!(
                out,
                " <a class=\"link\" href=\"{}\">{}{}</a>",
                escaped(&link_to(page, &key, Some(&next.join(",")))),
                if on { "Only: " } else { "" },
                escaped(value)
            );
        }
        out.push_str("</p>");
    }
    out.push_str("</details>");
    series.retain(|s| {
        chosen.iter().all(|wanted| {
            chosen
                .iter()
                .filter(|c| c.0 == wanted.0)
                .any(|c| series_labels(&s.name).any(|label| label == *c))
        })
    });
    Some(out)
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The series as `custom.transform` draws them: turned below zero, or their first value held.
pub fn transformed(panel: &Value, series: &mut [Series]) {
    let options = Options::read(panel);
    for s in series {
        let own = options.field(&s.name, "number", "");
        match own.style.transform {
            "negative-Y" => s.points.iter_mut().for_each(|p| p.1 = p.1.map(|v| -v)),
            "constant" => {
                let first = s.points.iter().find_map(|p| p.1);
                s.points.iter_mut().for_each(|p| p.1 = first);
            }
            _ => {}
        }
    }
}

/// Points every line at Explore, which shows what came before and after it.
fn offer_context(panel: &Panel, lines: &mut [Line]) {
    let target = &panel.json["targets"][0];
    let uid = target["datasource"]["uid"]
        .as_str()
        .or_else(|| panel.json["datasource"]["uid"].as_str());
    // Explore reads an empty source as the default one.
    let uid = uid.unwrap_or_default();
    let Some(root) = panel.page.root.as_deref() else {
        return;
    };
    let query = target["expr"]
        .as_str()
        .or_else(|| target["query"].as_str())
        .unwrap_or_default();
    let (from, to) = panel.range;
    for line in lines {
        line.context = format!(
            "{root}/explore?source={}&q={}&view=logs&from={from}&to={to}&l.context={}",
            encode(uid),
            encode(query),
            line.ms
        );
    }
}

fn logs(panel: &Panel) -> Logs {
    let options = &panel.json["options"];
    let name = format!("find-{}", panel.id);
    let find = panel
        .page
        .query
        .iter()
        .find(|p| p.0 == name)
        .map(|p| p.1.clone())
        .unwrap_or_default();
    let hidden = panel.page.query.iter().filter(|p| p.0 != name).cloned().collect();
    let label_key = format!("label-{}", panel.id);
    let label = panel
        .page
        .query
        .iter()
        .find(|p| p.0 == label_key)
        .and_then(|p| p.1.split_once('='));
    let mut found = lines(panel.frames);
    // Only a page with an address of its own can be asked for another time.
    let more = (panel.page.root.is_some() || !panel.page.query.is_empty()).then(|| {
        let now = chrono::Utc::now().timestamp_millis();
        let (older, newer) = beyond(panel.page, panel.range, &found, now);
        let jump = |title: &str, url: String| Jump {
            url,
            title: title.to_owned(),
            new_tab: false,
            one_click: false,
        };
        let (older, newer) = (jump("Older lines", older), jump("Newer lines", newer));
        match options["sortOrder"] == "Ascending" {
            true => (older, newer),
            false => (newer, older),
        }
    });
    if let Some((key, value)) = label {
        found.retain(|l| l.pairs.iter().any(|p| p.0 == key && p.1 == value));
    }
    let wanted = find.to_lowercase();
    found.retain(|l| l.text.to_lowercase().contains(&wanted) || l.labels.to_lowercase().contains(&wanted));
    if options["sortOrder"] == "Ascending" {
        found.reverse();
    }
    let strategy = options["dedupStrategy"].as_str().unwrap_or("none");
    if strategy != "none" {
        found.dedup_by(|next, kept| {
            let same = signature(&next.text, strategy) == signature(&kept.text, strategy);
            kept.times += usize::from(same);
            same
        });
    }
    let download = (options["allowDownload"] == true || options["showControls"] == true).then(|| download(&found));
    let details = options["enableLogDetails"] != false;
    let common = match options["showCommonLabels"] == true {
        true => shared_labels(&found),
        false => Vec::new(),
    };
    for line in &mut found {
        line.pairs.retain(|p| !common.contains(p));
        line.labels = line
            .pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        if details {
            let (ref_id, frame) = &panel.frames[line.from.0];
            line.followed = panel.page.follow.row(ref_id, frame, line.from.1);
            line.filters = line
                .pairs
                .iter()
                .map(|(k, v)| {
                    let address = link_to(panel.page, &label_key, Some(&format!("{k}={v}")));
                    (group(k), k.clone(), v.clone(), address)
                })
                .collect();
            line.filters.sort_by_key(|f| f.0);
            let mut last = "";
            for filter in &mut line.filters {
                let new = filter.0 != last;
                last = filter.0;
                if !new {
                    filter.0 = "";
                }
            }
            // Without OpenTelemetry names there is one list and no heading.
            if line.filters.iter().filter(|f| !f.0.is_empty()).count() < 2 {
                line.filters.iter_mut().for_each(|f| f.0 = "");
            }
        }
    }
    if options["otelFormatting"] == true {
        for line in &mut found {
            if let Some(text) = otel_line(&line.text, &line.pairs, options["showLogAttributes"] != false) {
                line.text = text;
            }
        }
    }
    if options["prettifyLogMessage"] == true {
        for line in &mut found {
            if let Ok(json) = serde_json::from_str::<Value>(&line.text)
                && let Ok(pretty) = serde_json::to_string_pretty(&json)
            {
                line.text = pretty;
            }
        }
    }
    // Fields chosen on the page come before those the panel stores.
    let field_key = format!("field-{}", panel.id);
    let chosen_fields: Vec<String> = match panel.page.query.iter().find(|p| p.0 == field_key) {
        Some((_, typed)) => typed.split(',').filter(|f| !f.is_empty()).map(str::to_owned).collect(),
        None => options["displayedFields"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().map(str::to_owned))
            .collect(),
    };
    let mut selector = Vec::new();
    if options["showFieldSelector"] == true {
        let names: BTreeSet<&str> = found
            .iter()
            .flat_map(|l| l.pairs.iter().map(|p| p.0.as_str()))
            .collect();
        selector = names
            .into_iter()
            .take(MAX_ITEMS * 4)
            .map(|name| {
                let on = chosen_fields.iter().any(|f| f == name);
                let mut next: Vec<&str> = chosen_fields
                    .iter()
                    .map(String::as_str)
                    .filter(|f| *f != name)
                    .collect();
                if !on {
                    next.push(name);
                }
                (
                    name.to_owned(),
                    on,
                    link_to(panel.page, &field_key, Some(&next.join(","))),
                )
            })
            .collect();
    }
    if options["showLogContextToggle"] == true {
        offer_context(panel, &mut found);
    }
    let exact = options["timestampResolution"] == "ns";
    let highlight = options["syntaxHighlighting"] == true;
    for line in &mut found {
        line.exact = line.ns.filter(|_| exact).map(to_the_nanosecond);
        line.fields = chosen_fields
            .iter()
            .filter_map(|name| match name.as_str() {
                "___LOG_LINE_BODY___" => Some(line.text.clone()),
                name => line
                    .pairs
                    .iter()
                    .find(|p| p.0 == name)
                    .map(|p| format!("{name}={}", p.1)),
            })
            .collect();
        if highlight && line.fields.is_empty() {
            line.tokens = highlighted(&line.text);
        }
    }
    Logs {
        interactive: options["noInteractions"] != true,
        selector,
        columns: options["unwrappedColumns"] == true && options["wrapLogMessage"] == false,
        sidebar: options["detailsMode"] == "sidebar",
        infinite: options["enableInfiniteScrolling"] == true,
        lines: found,
        find,
        name,
        hidden,
        time: options["showTime"] != false,
        level: options["showLevel"] != false,
        small: options["fontSize"] == "small",
        wrap: options["wrapLogMessage"] != false,
        labels: options["showLabels"] != false,
        details,
        chosen: label.map(|(k, v)| (format!("{k}={v}"), link_to(panel.page, &label_key, None))),
        common,
        download,
        more,
    }
}

pub struct Panel<'a> {
    /// The address of the page, for searching.
    pub page: &'a Page,
    pub id: &'a str,
    pub title: &'a str,
    pub unit: &'a str,
    /// The panel JSON, for its options.
    pub json: &'a Value,
    pub series: &'a [Series],
    pub frames: &'a [(String, Frame)],
    /// Milliseconds.
    pub range: (i64, i64),
}

/// The panel types drawn here.
pub const KINDS: [&str; 7] = [
    "gauge",
    "bargauge",
    "piechart",
    "histogram",
    "heatmap",
    "state-timeline",
    "logs",
];

/// Drawn on the page only, the PNG renderer says it cannot draw them.
const PAGE_ONLY: [&str; 11] = [
    "logstable",
    "debug",
    "status-history",
    "trend",
    "candlestick",
    "xychart",
    "traces",
    "flamegraph",
    "nodeGraph",
    "canvas",
    "geomap",
];

/// Whether `draw` knows the kind.
pub fn draws(kind: &str) -> bool {
    KINDS.contains(&kind) || PAGE_ONLY.contains(&kind)
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let kind = panel.json["type"].as_str().unwrap_or_default();
    match kind {
        "text" => return textrows::draw(panel),
        "logstable" => return logstable::draw(panel),
        "debug" => return debug::draw(panel),
        "status-history" => return statushistory::draw(panel),
        "trend" => return trend::draw(panel),
        "candlestick" => return candlestick::draw(panel),
        "xychart" => return xychart::draw(panel),
        "traces" => return traces::draw(panel),
        "flamegraph" => return flamegraph::draw(panel),
        "nodeGraph" => return nodegraph::draw(panel),
        "canvas" => return canvas::draw(panel),
        "geomap" => return geomap::draw(panel),
        _ => {}
    }
    let options = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    let mut view = View {
        kind,
        id: panel.id,
        title: panel.title,
        unit: panel.unit,
        bars: Vec::new(),
        look: &options.look,
        layout: layout(&options),
        legend: PieLegend {
            hidden: options.style.legend.hidden,
            overflow: options.style.legend.overflow,
            width: options.style.legend.width,
            table: options.style.legend.table,
            right: options.style.legend.right
                || kind != "bargauge" && panel.json["options"]["legend"]["placement"] != "bottom",
            value: options.look.legend_values.is_empty() || options.look.legend_values.iter().any(|v| v == "value"),
            percent: options.look.legend_values.is_empty() || options.look.legend_values.iter().any(|v| v == "percent"),
        },
        min: String::new(),
        max: String::new(),
        slices: Vec::new(),
        listed: Vec::new(),
        keys: Vec::new(),
        key_heads: Vec::new(),
        bins: Vec::new(),
        split: Vec::new(),
        tips: !options.style.tooltip.off,
        fill: None,
        heat: None,
        exemplar_tone: panel.json["options"]["exemplars"]["color"].as_str().map_or("", tone),
        tip: (None, None, false),
        axis_width: None,
        marks: Vec::new(),
        scheme: "",
        gap: "",
        scale_shown: false,
        times: Vec::new(),
        dated: false,
        tracks: Vec::new(),
        states: Vec::new(),
        logs: None,
        note: options.color_note.as_deref(),
        fade: options.style.fade,
        round: panel.json["options"]["cellRadius"].as_u64().is_some_and(|r| r > 0),
        above: panel.json["options"]["namePlacement"] == "top",
    };
    match kind {
        "gauge" | "bargauge" => {
            (view.bars, view.min, view.max) = bars(panel.series, &options);
            if kind == "bargauge" && options.look.bar_legend && !options.style.legend.hidden {
                (view.key_heads, view.keys) = bar_keys(&view.bars, panel.series, &options);
            }
        }
        "piechart" => {
            view.slices = slices(panel.series, &options, panel.json["options"]["pieType"] == "donut");
            view.listed = (0..view.slices.len()).filter(|i| !view.slices[*i].unlisted).collect();
            let slices = &view.slices;
            let legend = &options.style.legend;
            legend.arrange(
                &mut view.listed,
                |i| slices[*i].name.to_string(),
                |i| vec![slices[*i].value],
            );
        }
        "histogram" => {
            let chosen = &panel.json["options"];
            let number = |key: &str| chosen[key].as_f64();
            view.bins = buckets(
                panel.series,
                number("bucketSize"),
                number("bucketOffset").unwrap_or_default(),
                chosen["bucketCount"].as_u64().map(|c| c as usize),
            );
            view.fill = (options.style.fill > 0).then(|| format!("{:.2}", f64::from(options.style.fill) / 100.0));
            if chosen["combine"] != true && panel.series.len() > 1 {
                let stacked = options.style.stack != Stack::None;
                let (names, parts) = split(panel.series, &view.bins, stacked);
                view.split = names;
                view.bins
                    .iter_mut()
                    .zip(parts)
                    .for_each(|(bin, parts)| bin.parts = parts);
                if panel.series.len() > MAX_SPLIT {
                    view.note = Some("Only the first 10 series are counted apart.");
                }
            }
        }
        "heatmap" => {
            let chosen = &panel.json["options"];
            let by_value = &chosen["calculation"]["yBuckets"];
            let scale = &by_value["scale"];
            let log = (scale["type"] == "log").then(|| scale["log"].as_f64().filter(|b| *b > 1.0).unwrap_or(2.0));
            let size = by_value["value"].as_str().and_then(|v| v.parse().ok());
            let calculated = chosen["calculate"] == true;
            let kept = kept(panel.series, &chosen["filterValues"]);
            // Below 1 the low values spread over more strengths, above 1 the high ones.
            let power = chosen["color"]["exponent"].as_f64().map_or(1.0, |e| e.clamp(0.1, 10.0));
            let heat = match calculated {
                true => counted(&kept, size, log, power),
                false => {
                    let values = &chosen["cellValues"];
                    let unit = values["unit"].as_str().filter(|u| !u.is_empty());
                    let decimals = values["decimals"].as_u64();
                    match unit.is_some() || decimals.is_some() {
                        true => {
                            let written = Options::read(&serde_json::json!({ "fieldConfig": { "defaults": {
                                "unit": unit, "decimals": decimals } } }));
                            heatmap_written(&kept, power, &|v| written.number(v))
                        }
                        false => heatmap(&kept, power),
                    }
                }
            };
            let edges = calculated.then(|| steps(&kept, size, log));
            let observed = super::dashboards::observed(panel.frames, panel.page.root.as_deref());
            if observed.len() > MAX_MARKS {
                view.note = Some("Only the first 100 exemplars are shown.");
            }
            view.marks = marks(&heat, panel.series, edges.as_deref(), observed);
            let tooltip = &chosen["tooltip"];
            view.tip = (
                tooltip["maxWidth"].as_u64().map(|n| n.clamp(80, 800)),
                tooltip["maxHeight"].as_u64().map(|n| n.clamp(40, 800)),
                tooltip["yHistogram"] == true,
            );
            view.axis_width = chosen["yAxis"]["axisWidth"].as_u64().map(|n| n.clamp(5, 600));
            view.scheme = scheme(chosen["color"]["scheme"].as_str().unwrap_or_default());
            view.gap = match chosen["cellGap"].as_u64() {
                Some(0) => "gap-0",
                Some(2..=3) => "gap-2",
                Some(4..) => "gap-4",
                _ => "",
            };
            view.scale_shown = chosen["legend"]["show"] != false;
            view.tips = chosen["tooltip"]["mode"] != "none";
            let mut heat = heat;
            if !calculated {
                let names: Vec<String> = heat.rows.iter().map(|r| r.0.clone()).collect();
                heat.heights = bucket_heights(&names, &chosen["rowsFrame"]["yBucketScale"]);
            }
            if chosen["color"]["reverse"] == true {
                let turn = |s: usize| 4usize.saturating_sub(s);
                for cell in heat.rows.iter_mut().flat_map(|r| &mut r.1) {
                    cell.0 = cell.0.map(turn);
                }
                heat.legend.iter_mut().for_each(|l| l.0 = turn(l.0));
            }
            view.heat = Some(heat).filter(|h| !h.times.is_empty());
            if let Some(heat) = &view.heat {
                let at = |i: usize| heat.times[i].0;
                (view.times, view.dated) = along(at(0), at(heat.times.len() - 1));
            }
        }
        "state-timeline" => {
            view.tracks = timeline(panel.frames, &options, panel.range);
            (view.times, view.dated) = along(panel.range.0 / 1000, panel.range.1 / 1000);
            for s in view.tracks.iter().flat_map(|t| &t.spans) {
                if !view.states.iter().any(|known| known.0 == s.state) {
                    view.states.push((s.state.clone(), s.level, s.shade));
                }
            }
        }
        "logs" => view.logs = Some(logs(panel)),
        _ => {}
    }
    view.render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Field;
    use serde_json::json;

    fn series(name: &str, values: &[f64]) -> Series {
        Series {
            row_of: None,
            name: name.into(),
            points: values
                .iter()
                .enumerate()
                .map(|(i, v)| (60 * i as i64, Some(*v)))
                .collect(),
        }
    }

    fn render(json: Value, series: &[Series], frames: &[(String, Frame)]) -> String {
        let page = Page::default();
        let panel = Panel {
            page: &page,
            id: "p",
            title: "<T>",
            unit: "ms",
            json: &json,
            series,
            frames,
            range: (0, 180_000),
        };
        let html = draw(&panel).unwrap();
        assert!(
            !html.contains("style=") && !html.contains("<T>") && !html.contains("NaN"),
            "{html}"
        );
        html
    }

    #[test]
    fn single_values_take_scheme_field_selection_names_and_links() {
        let frames = vec![(
            "A".to_owned(),
            Frame::new("r", vec![Field::new("state", Values::Text(vec![Some("ok<b>".into())]))]),
        )];
        let json = json!({ "type": "bargauge",
            "options": { "reduceOptions": { "fields": "/^(state|api)$/" } },
            "fieldConfig": { "defaults": { "color": { "mode": "palette-classic" },
                "displayName": "[${__field.name}]",
                "links": [{ "title": "Open", "url": "https://x.test/?v=${__value.raw}" }] } } });
        let html = render(json.clone(), &[series("api", &[7.0]), series("db", &[9.0])], &frames);
        for part in [
            "[api]",
            "[state]",
            "fill tone-0",
            "href=\"https://x.test/?v=7\"",
            "v=ok%3Cb%3E",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("[db]"), "{html}");
        let mut pie = json;
        pie["type"] = "piechart".into();
        let html = render(pie, &[series("api", &[7.0])], &frames);
        assert!(html.contains("s0 tone-0") && html.contains("?v=7"), "{html}");
    }

    #[test]
    fn gauges_show_value_scale_and_threshold_words() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "red", "value": 80 }]);
        for kind in ["gauge", "bargauge"] {
            let json = json!({ "type": kind, "fieldConfig": { "defaults": { "thresholds": { "steps": steps } } } });
            let html = render(json, &[series("api", &[10.0, 90.0])], &[]);
            let filled = match kind {
                "gauge" => "A1 1 0 0 1 0.9511 -0.3090",
                _ => "width=\"90.00%\"",
            };
            for part in ["api", ">90<", "at or above 80", "level-bad", filled] {
                assert!(html.contains(part), "{kind} missing {part} in {html}");
            }
        }
    }

    #[test]
    fn bar_gauges_take_gradients_sizes_and_sparklines() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "red", "value": 80 }]);
        let json = json!({ "type": "bargauge", "fieldConfig": { "defaults": { "thresholds": { "steps": steps } } },
            "options": { "displayMode": "gradient", "minVizHeight": 40, "sparkline": true } });
        let html = render(json, &[series("api", &[10.0, 90.0])], &[]);
        for part in [
            "<linearGradient id=\"p-g0\"",
            "offset=\"80.00%\"",
            "url(#p-g0)",
            "height=\"40\"",
            "class=\"spark",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn histograms_count_series_apart_unless_combined() {
        let data = [series("a", &[1.0, 1.0]), series("b", &[1.0])];
        let mut json =
            json!({ "type": "histogram", "fieldConfig": { "defaults": { "custom": { "fillOpacity": 50 } } } });
        let html = render(json.clone(), &data, &[]);
        assert!(
            html.contains("bar s1") && html.contains(">b</th>") && html.contains("fill-opacity=\"0.50\""),
            "{html}"
        );
        json["options"] = json!({ "combine": true });
        let html = render(json, &data, &[]);
        assert!(!html.contains("bar s1") && html.contains(">3</td>"), "{html}");
    }

    #[test]
    fn bar_charts_lie_flat_turn_names_and_colour_by_a_field() {
        let frames = vec![(
            "A".into(),
            Frame::new(
                "r",
                vec![
                    Field::new("region", Values::Text(vec![Some("eu".into()), Some("us".into())])),
                    Field::new("load", Values::Number(vec![Some(2.0), Some(4.0)])),
                    Field::new("tier", Values::Text(vec![Some("gold".into()), Some("tin".into())])),
                ],
            ),
        )];
        let draw = |json: Value| categories("p0", "t", "", &json, &frames, Options::read(&json)).unwrap();
        let flat = draw(json!({ "options": { "orientation": "horizontal", "colorByField": "tier" } }));
        for part in ["eu (gold)", "us (tin)", "tone-1", "width=\"50.00%\""] {
            assert!(flat.contains(part), "missing {part} in {flat}");
        }
        let turned = draw(json!({ "options": { "xTickLabelRotation": -45, "barWidth": 0.5, "groupWidth": 0.6 } }));
        assert!(
            turned.contains("rotate(-45)") && turned.contains("width=\"15.00%\""),
            "{turned}"
        );
    }

    #[test]
    fn log_lines_have_details_label_filters_common_labels_and_a_file() {
        let line = |app: &str, text: &str| {
            let mut field = Field::new("line", Values::Text(vec![Some(text.into())]));
            field.labels.insert("app".into(), app.into());
            field.labels.insert("env".into(), "prod".into());
            let time = Field::new("time", Values::Time(vec![Some(1000)]));
            ("A".to_owned(), Frame::new("", vec![time, field]))
        };
        let frames = [line("api", "one"), line("db", "two")];
        let json = json!({ "type": "logs", "options": { "showCommonLabels": true, "allowDownload": true } });
        let html = render(json.clone(), &[], &frames);
        for part in [
            "Common labels",
            "env=prod",
            "label-p=app%3Dapi",
            "data:text/tab-separated",
            "id=\"p-l1000\"",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("label-p=env"), "{html}");
        let page = Page {
            query: vec![("label-p".into(), "app=db".into())],
            ..Page::default()
        };
        let panel = Panel {
            page: &page,
            id: "p",
            title: "t",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 2000),
        };
        let html = draw(&panel).unwrap();
        assert!(
            html.contains(">two<") && !html.contains(">one<") && html.contains("Show all labels"),
            "{html}"
        );
    }

    #[test]
    fn log_steps_mirror_negative_values_around_zero() {
        let edges = powers(&[series("a", &[-4.0, 0.0, 2.0])], 2.0);
        assert_eq!(edges, [(-8.0, -4.0), (-4.0, -2.0), (-2.0, 2.0), (2.0, 4.0), (4.0, 8.0)]);
    }

    #[test]
    fn heat_values_can_be_filtered_and_long_silences_are_holes() {
        let found = kept(&[series("a", &[0.0, 5.0, 9.0])], &json!({ "le": 0, "ge": 9 }));
        let values: Vec<Option<f64>> = found[0].points.iter().map(|p| p.1).collect();
        assert_eq!(values, [None, Some(5.0), None]);
        let frame = Frame::new(
            "up",
            vec![
                Field::new("time", Values::Time(vec![Some(0), Some(600_000)])),
                Field::new("value", Values::Number(vec![Some(1.0), Some(1.0)])),
            ],
        );
        let options = Options::read(&json!({ "options": { "insertNulls": 60_000 } }));
        let tracks = timeline(&[("A".into(), frame)], &options, (0, 700_000));
        assert_eq!(tracks[0].spans.len(), 2);
        assert_eq!(tracks[0].spans[0].to, 60);
    }

    #[test]
    fn open_telemetry_lines_follow_their_template() {
        let pairs: Vec<(String, String)> = [
            ("severity_number", "17"),
            ("thread_name", "main"),
            ("service_name", "shop"),
            ("k8s.pod.name", "p-1"),
            ("user", "ada"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        assert_eq!(otel_line("boom", &pairs, true).as_deref(), Some("main boom user=ada"));
        assert_eq!(otel_line("boom", &[], true), None);
    }

    #[test]
    fn open_telemetry_labels_give_severity_and_grouped_details() {
        let mut line = Field::new("line", Values::Text(vec![Some("hello".into())]));
        for (k, v) in [
            ("severity_text", "ERROR"),
            ("service_name", "api"),
            ("trace_id", "ab12"),
        ] {
            line.labels.insert(k.into(), v.into());
        }
        let time = Field::new("time", Values::Time(vec![Some(1000)]));
        let frames = [("A".to_owned(), Frame::new("", vec![time, line]))];
        let html = render(json!({ "type": "logs" }), &[], &frames);
        for part in [">Error<", ">Trace<", ">Resource<", ">Attributes<"] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn exemplars_land_in_the_bucket_and_time_they_belong_to() {
        let data = [series("le=1", &[2.0, 2.0]), series("le=+Inf", &[3.0, 4.0])];
        let seen = |at, value| Exemplar {
            at,
            value,
            text: "x".into(),
            link: None,
        };
        let heat = heatmap(&data, 1.0);
        let last = heat.times[1].0;
        let found = marks(&heat, &data, None, vec![seen(last, 0.5), seen(last, 7.0)]);
        assert_eq!(found[0].at, Some((0, 1)));
        assert_eq!(found[1].at, Some((1, 1)));
        let steps = [(0.0, 5.0), (5.0, 10.0)];
        let found = marks(&heat, &data, Some(&steps), vec![seen(last, 7.0)]);
        assert_eq!(found[0].at, Some((0, 1)));
    }

    #[test]
    fn heatmaps_take_log_steps_gaps_and_a_scale() {
        let data = [series("a", &[1.0, 3.0, 9.0, 0.0])];
        let json = json!({ "type": "heatmap", "options": { "calculate": true, "cellGap": 4,
            "calculation": { "yBuckets": { "scale": { "type": "log", "log": 2 } } },
            "tooltip": { "mode": "none" } } });
        let html = render(json, &data, &[]);
        for part in ["8 to 16", "1 to 2", "gap-4", "heat-key"] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("title="), "{html}");
        let json = json!({ "type": "heatmap", "options": { "legend": { "show": false } } });
        assert!(!render(json, &data, &[]).contains("heat-key"));
    }

    #[test]
    fn state_spans_take_height_fill_line_and_alignment() {
        let frame = Frame::new(
            "up",
            vec![
                Field::new("time", Values::Time(vec![Some(0)])),
                Field::new("value", Values::Number(vec![Some(1.0)])),
            ],
        );
        let json = json!({ "type": "state-timeline", "options": { "rowHeight": 0.5, "alignValue": "center",
            "showValue": "always" }, "fieldConfig": { "defaults": { "custom": { "fillOpacity": 60, "lineWidth": 3 } } } });
        let html = render(json, &[], &[("A".into(), frame)]);
        for part in [
            "height=\"14\"",
            "opacity=\"0.60\"",
            "stroke-width=\"3\"",
            "text-anchor=\"middle\"",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn pie_slices_answer_a_pointer() {
        let html = render(json!({ "type": "piechart" }), &[series("a", &[1.0])], &[]);
        assert!(html.contains("<title>a: 1 (100.0%)</title>"), "{html}");
    }

    #[test]
    fn pie_shares_add_up_and_skip_what_has_none() {
        let data = [series("a", &[1.0]), series("b", &[3.0]), series("c", &[0.0])];
        let html = render(json!({ "type": "piechart" }), &data, &[]);
        assert!(html.contains("25.0%") && html.contains("75.0%") && !html.contains(">c<"));
        assert_eq!(html.matches("<path").count(), 2);
        let hide = json!({ "matcher": { "id": "byName", "options": "b" },
            "properties": [{ "id": "custom.hideFrom.viz", "value": true }] });
        let json = json!({ "type": "piechart", "fieldConfig": { "overrides": [hide] } });
        assert_eq!(render(json, &data, &[]).matches("<path").count(), 1);
        assert_eq!(
            render(json!({ "type": "piechart" }), &data[..1], &[])
                .matches("<path")
                .count(),
            1
        );
    }

    #[test]
    fn histogram_counts_every_value_once() {
        let bins = histogram(&[series("a", &[1.0, 1.0, 2.0, 9.0])], Some(5.0));
        assert_eq!(bins.iter().map(|b| b.count).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(histogram(&[series("a", &[4.0, 4.0])], None).len(), 1);
        assert!(histogram(&[], None).is_empty());
    }

    #[test]
    fn heatmap_has_a_cell_per_series_and_time_with_its_value() {
        let data = [series("a", &[0.0, 10.0]), series("b", &[5.0])];
        let html = render(json!({ "type": "heatmap" }), &data, &[]);
        let (cells, _) = html.split_once("heat-key").unwrap();
        assert_eq!(cells.matches("<td").count(), 4);
        assert!(html.contains("heat-4") && html.contains("heat-0") && html.contains("</i>No data</li>"));
        for t in [0, 30, 60] {
            assert!(html.contains(&format!("<span data-t=\"{t}\">00:0")), "{t}: {html}");
        }
        let full = render(json!({ "type": "heatmap" }), &data[..1], &[]);
        assert!(!full.contains("</i>No data</li>"));
    }

    #[test]
    fn state_timeline_merges_runs_and_names_them() {
        let frame = Frame::new(
            "up",
            vec![
                Field::new("time", Values::Time(vec![Some(0), Some(60_000), Some(120_000)])),
                Field::new("value", Values::Number(vec![Some(1.0), Some(1.0), Some(0.0)])),
            ],
        );
        let json = json!({ "type": "state-timeline", "fieldConfig": { "defaults": { "mappings": [
            { "type": "value", "options": { "1": { "text": "Up" }, "0": { "text": "Down", "color": "red" } } }] } } });
        let html = render(json, &[], &[("A".into(), frame)]);
        assert_eq!(html.matches("<title>").count(), 2);
        assert!(
            html.contains("<span data-t=\"90\">00:01</span><span data-t=\"180\">00:03</span>"),
            "{html}"
        );
        assert!(
            html.contains("Up") && html.contains("Down") && html.contains("width=\"66.67%\""),
            "{html}"
        );
        // One legend entry per state.
        assert_eq!(html.matches("<li><svg").count(), 2, "{html}");
    }

    #[test]
    fn a_state_keeps_its_shade_on_every_row() {
        let frame = |name: &str, values: [f64; 2]| {
            let fields = vec![
                Field::new("time", Values::Time(vec![Some(0), Some(60_000)])),
                Field::new("value", Values::Number(values.map(Some).to_vec())),
            ];
            ("A".to_owned(), Frame::new(name, fields))
        };
        let frames = [frame("a", [1.0, 2.0]), frame("b", [2.0, 1.0])];
        let tracks = timeline(&frames, &Options::read(&Value::Null), (0, 120_000));
        assert_eq!(tracks[0].spans[0].shade, tracks[1].spans[1].shade);
        assert_eq!(tracks[0].spans[1].shade, tracks[1].spans[0].shade);
    }

    #[test]
    fn logs_are_newest_first_escaped_and_marked() {
        let frame = Frame::new(
            "",
            vec![
                Field::new("time", Values::Time(vec![Some(1000), Some(2000)])),
                Field::new(
                    "line",
                    Values::Text(vec![Some("fine <b>".into()), Some("ERROR boom".into())]),
                ),
            ],
        );
        let html = render(json!({ "type": "logs" }), &[], &[("A".into(), frame)]);
        assert!(html.find("boom").unwrap() < html.find("fine").unwrap());
        assert!(html.contains(">Error<") && !html.contains("<b>"));
    }

    #[test]
    fn every_kind_says_when_there_is_nothing() {
        for kind in KINDS {
            assert!(
                render(json!({ "type": kind }), &[], &[]).contains("No data for this period"),
                "{kind}"
            );
        }
    }

    #[test]
    fn single_values_follow_their_display_options() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "red", "value": 80 }]);
        let json = json!({ "type": "bargauge",
            "fieldConfig": { "defaults": { "thresholds": { "steps": steps } } },
            "options": { "orientation": "vertical", "displayMode": "lcd", "showUnfilled": false,
                "text": { "valueSize": 60 }, "reduceOptions": { "values": true, "limit": 2 } } });
        let html = render(json, &[series("api", &[10.0, 90.0, 30.0])], &[]);
        for part in [
            "gauges bargauge upright",
            "-cells)",
            "size-xl",
            ">10<",
            ">90<",
            "y=\"10.00%\"",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains(">30<") && !html.contains("class=\"track\""));
        let json = json!({ "type": "gauge", "fieldConfig": { "defaults": { "thresholds": { "steps": steps } } },
            "options": { "showThresholdMarkers": false, "showThresholdLabels": true } });
        let html = render(json, &[series("api", &[10.0])], &[]);
        assert!(
            html.contains("Thresholds at 80") && !html.contains("class=\"band"),
            "{html}"
        );
    }

    #[test]
    fn pie_writes_the_labels_and_legend_asked_for() {
        let data = [series("a", &[1.0]), series("b", &[3.0])];
        let json = json!({ "type": "piechart", "options": { "displayLabels": ["name", "percent"],
            "legend": { "displayMode": "table", "placement": "bottom", "values": ["percent"] } } });
        let html = render(json, &data, &[]);
        assert!(html.contains(">b 75.0%</text>") && html.contains("pie below"), "{html}");
        assert!(html.contains("Share</th>") && !html.contains("Value</th>"));
        let json = json!({ "type": "piechart", "options": { "legend": { "showLegend": false } } });
        assert!(render(json, &data, &[]).contains("<ol class=\"sr-only\""));
    }

    #[test]
    fn bar_charts_without_times_stand_on_their_names() {
        let names = Values::Text(vec![Some("eu".into()), Some("us".into())]);
        let load = Values::Number(vec![Some(3.0), Some(5.0)]);
        let frames = vec![(
            "A".into(),
            Frame::new("r", vec![Field::new("region", names), Field::new("load", load)]),
        )];
        let html = categories("p0", "t", "", &json!({}), &frames, Options::default()).unwrap();
        assert!(html.contains(">eu</text>") && html.matches("<rect class=\"bar ").count() == 2);
        assert!(!has_categories(&json!({}), &[]));
    }

    #[test]
    fn histogram_and_heatmap_take_their_buckets() {
        let data = [series("a", &[1.0, 6.0, 11.0])];
        let bins = buckets(&data, Some(10.0), 5.0, None);
        assert_eq!((bins[0].from.as_str(), bins.len()), ("-5", 2));
        let json = json!({ "type": "heatmap", "options": { "calculate": true, "color": { "scheme": "Oranges" },
            "calculation": { "yBuckets": { "value": "5" } } } });
        let html = render(json, &data, &[]);
        assert!(
            html.contains("heat hue-3") && html.contains("10 to 15") && html.contains("1 readings"),
            "{html}"
        );
    }

    #[test]
    fn logs_are_searched_ordered_and_folded() {
        let time = Values::Time(vec![Some(1000), Some(2000), Some(3000)]);
        let text = Values::Text(vec![
            Some("retry 1".into()),
            Some("retry 2".into()),
            Some("done".into()),
        ]);
        let frames = vec![(
            "A".into(),
            Frame::new("l", vec![Field::new("time", time), Field::new("line", text)]),
        )];
        let json = json!({ "type": "logs", "options": { "sortOrder": "Ascending", "dedupStrategy": "numbers",
            "wrapLogMessage": false, "showTime": false } });
        let html = render(json.clone(), &[], &frames);
        assert!(
            html.contains("2 times") && html.contains("logs nowrap") && !html.contains("data-t="),
            "{html}"
        );
        assert!(html.find("retry").unwrap() < html.find("done").unwrap());
        let page = Page {
            query: vec![("find-p".into(), "DONE".into())],
            ..Page::default()
        };
        let panel = Panel {
            page: &page,
            id: "p",
            title: "t",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 1),
        };
        let html = draw(&panel).unwrap();
        assert!(!html.contains("retry") && html.contains("value=\"DONE\""));
    }

    #[test]
    fn a_round_gauge_takes_its_shape_from_the_panel() {
        let json = json!({ "type": "gauge", "options": { "barShape": "rounded", "barWidthFactor": 0.4,
            "endpointMarker": "point", "neutral": 50, "segmentCount": 4 },
            "fieldConfig": { "defaults": { "min": 0, "max": 100 } } });
        let html = render(json, &[series("a", &[80.0])], &[]);
        for part in ["arc rounded w2", "class=\"endpoint\"", "class=\"cuts\""] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn log_lines_are_highlighted_and_timed_to_the_nanosecond() {
        let found = highlighted("status=500 \"no db\" done");
        let marked: Vec<(&str, &str)> = found
            .iter()
            .filter(|t| !t.0.is_empty())
            .map(|t| (t.0, t.1.as_str()))
            .collect();
        assert_eq!(
            marked,
            [("tok-key", "status"), ("tok-num", "500"), ("tok-str", "\"no db\"")]
        );
        assert!(to_the_nanosecond(61_000_000_007).ends_with(":01.000000007 UTC"));
    }

    #[test]
    fn the_legend_filters_series_by_their_labels() {
        let panel = json!({ "options": { "legend": { "enableFacetedFilter": true } } });
        let page = Page {
            query: vec![("facet-p".into(), "job=a,job=b,env=prod".into())],
            ..Page::default()
        };
        let mut data = vec![
            series("job=a, env=prod", &[1.0]),
            series("job=b, env=dev", &[1.0]),
            series("job=c, env=prod", &[1.0]),
        ];
        let html = faceted("p", &panel, &page, &mut data).unwrap();
        assert_eq!(
            data.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["job=a, env=prod"]
        );
        assert!(html.contains("Only: prod") && html.contains(">c</a>"), "{html}");
    }

    #[test]
    fn bucket_rows_are_as_tall_as_their_range() {
        let names = ["le=1", "le=3", "le=+Inf"].map(str::to_owned);
        assert_eq!(bucket_heights(&names, &json!({ "type": "linear" })), [48, 96, 96]);
        assert!(bucket_heights(&names, &Value::Null).is_empty());
    }

    #[test]
    fn series_can_be_turned_below_zero_or_held() {
        let mut data = [series("a", &[2.0, 3.0]), series("b", &[4.0, 5.0])];
        let json = json!({ "fieldConfig": { "defaults": { "custom": { "transform": "negative-Y" } },
            "overrides": [{ "matcher": { "id": "byName", "options": "b" },
                "properties": [{ "id": "custom.transform", "value": "constant" }] }] } });
        transformed(&json, &mut data);
        assert_eq!(data[0].points[1].1, Some(-3.0));
        assert_eq!(data[1].points[1].1, Some(4.0));
    }

    #[test]
    fn a_whole_ring_gauge_and_heat_values_in_their_unit() {
        let json = json!({ "type": "gauge", "options": { "shape": "circle", "effects": { "barGlow": true } } });
        let html = render(json, &[series("a", &[50.0])], &[]);
        assert!(
            html.contains("stroke-dasharray=\"50 100\"") && html.contains("bar-glow"),
            "{html}"
        );
        let json = json!({ "type": "heatmap", "options": { "cellValues": { "unit": "ms" } } });
        let html = render(json, &[series("a", &[5.0])], &[]);
        assert!(html.contains("5 ms"), "{html}");
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;

    #[test]
    fn logs_link_to_the_times_around_the_shown_lines() {
        let page = Page {
            query: vec![("q".into(), "{a=\"b\"}".into()), ("from".into(), "now-1h".into())],
            ..Page::default()
        };
        let (older, newer) = beyond(&page, (1000, 5000), &[], 1_000_000);
        assert!(
            older.ends_with("&from=0&to=1000") && older.starts_with("?q="),
            "{older}"
        );
        assert!(
            newer.ends_with("&from=5000&to=9000") && !newer.contains("now-1h"),
            "{newer}"
        );
        assert!(beyond(&page, (1000, 5000), &[], 6000).1.ends_with("to=now"));
    }
}
