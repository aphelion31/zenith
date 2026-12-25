//! The heatmap: cells of time by series, or readings counted by value, and every option that shapes
//! them. Dependencies: the number helpers of `ui::panels`, `ui::options`. Main: `build`, `heatmap`.
//! Side effects: none.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::{MAX_BINS, MAX_COLUMNS, MAX_ITEMS, Panel, buckets, clock, number, series_labels, values};
use crate::ui::{
    chart::{Exemplar, Series},
    options::{Jump, Options, tone},
};

/// A row name and its cells of (strength or none, text).
pub(super) type HeatRow = (String, Vec<(Option<usize>, String)>);

/// The values a row covers. A bucket named by its upper bound has both ends equal.
type Bounds = Option<(f64, f64)>;

pub(in crate::ui) struct Heat {
    /// Pixel height of each row when the panel scales them by their bounds, else empty.
    pub(super) heights: Vec<u32>,
    pub(in crate::ui) times: Vec<(i64, String)>,
    pub(in crate::ui) rows: Vec<HeatRow>,
    /// (strength, what it stands for), darkest last.
    pub(in crate::ui) legend: Vec<(usize, String)>,
    /// What each row covers, in the order of `rows`.
    bounds: Vec<Bounds>,
}

impl Heat {
    pub(super) fn height(&self, row: &usize) -> Option<u32> {
        self.heights.get(*row).copied()
    }

    pub(super) fn has_holes(&self) -> bool {
        self.rows.iter().flat_map(|r| &r.1).any(|cell| cell.0.is_none())
    }
}

/// One observation, and the cell it falls in when it has one.
pub(super) struct Mark {
    /// (row, column) of the heatmap.
    pub(super) at: Option<(usize, usize)>,
    pub(super) time: i64,
    pub(super) clock: String,
    pub(super) text: String,
    pub(super) link: Option<String>,
}

impl Mark {
    pub(super) fn falls_in(&self, row: &usize, column: &usize) -> bool {
        self.at == Some((*row, *column))
    }
}

pub(super) const MAX_MARKS: usize = 100;

/// Places observations on a heatmap. Counted rows hold a range, bucket rows an upper bound.
fn marks(heat: &Heat, observed: Vec<Exemplar>) -> Vec<Mark> {
    let row = |value: f64| {
        let counted = heat.bounds.iter().enumerate().filter_map(|(i, b)| Some((i, (*b)?)));
        counted
            .clone()
            .find(|(_, (low, high))| low < high && value >= *low && value < *high)
            .or_else(|| {
                counted
                    .filter(|(_, (low, high))| low == high && *high >= value)
                    .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            })
            .map(|found| found.0)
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

/// The edges of steps whose bounds grow by `base`: negative values mirror the positive ones and one
/// step around zero holds what lies closer to it than any other. `near` is that step's edge, on a
/// scale that is linear around zero.
fn powers(series: &[Series], base: f64, near: Option<f64>) -> Vec<(f64, f64)> {
    let sizes = || values(series).map(f64::abs).filter(|v| *v > 0.0 && *v < 1e300);
    let Some(low) = sizes().reduce(f64::min) else {
        return Vec::new();
    };
    let high = sizes().fold(low, f64::max);
    let start = near.unwrap_or_else(|| base.powi(low.log(base).floor() as i32));
    let steps = (((high / start).log(base).floor() as i64) + 1).clamp(0, MAX_BINS as i64) as i32;
    let up = || (0..steps).map(move |e| (start * base.powi(e), start * base.powi(e + 1)));
    let negative = values(series).any(|v| v < 0.0);
    let mut edges: Vec<(f64, f64)> = Vec::new();
    if negative {
        edges.extend(up().rev().map(|(a, b)| (-b, -a)));
    }
    if near.is_some() || negative || values(series).any(|v| v == 0.0) {
        edges.push((if negative { -start } else { 0.0 }, start));
    }
    if values(series).any(|v| v > 0.0) {
        edges.extend(up());
    }
    edges
}

/// The class that gives a heatmap the hue its scheme is named after.
pub(super) fn scheme(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    ["blue", "green", "orange", "red", "purple", "grey"]
        .into_iter()
        .zip(["hue-2", "hue-ok", "hue-3", "hue-bad", "", "hue-4"])
        .find(|(word, _)| name.contains(word))
        .map_or("", |found| found.1)
}

/// How values turn into strengths of colour.
#[derive(Clone, Copy)]
struct Scale {
    /// Below 1 the low values spread over more strengths, above 1 the high ones.
    power: f64,
    /// Strengths chosen by the panel, else the usual four or five.
    steps: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
}

/// Strengths the style sheet can draw for a chosen number of steps.
const SHADES: usize = 16;

impl Scale {
    fn plain(power: f64) -> Self {
        Self {
            power,
            steps: None,
            min: None,
            max: None,
        }
    }

    fn read(color: &Value) -> Self {
        let linear = color["scale"] == "linear";
        Self {
            power: match linear {
                true => 1.0,
                false => color["exponent"].as_f64().map_or(1.0, |e| e.clamp(0.1, 10.0)),
            },
            steps: color["steps"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| (n as usize).clamp(2, SHADES)),
            min: color["min"].as_f64(),
            max: color["max"].as_f64(),
        }
    }

    /// The class of step `at` of `count`.
    fn class(&self, at: usize, count: usize) -> usize {
        match self.steps {
            Some(_) => at * (SHADES - 1) / (count - 1),
            None => at,
        }
    }
}

/// How neighbouring times are taken together into the columns of a counted heatmap.
fn grouped(times: &[i64], buckets: &Value) -> Vec<Vec<i64>> {
    let value = buckets["value"].as_str().unwrap_or_default();
    let count = buckets["mode"] == "count";
    let per_column = match value.parse::<usize>() {
        Ok(wanted) if count && wanted > 0 => times.len().div_ceil(wanted),
        _ => 1,
    };
    // Times are seconds.
    let width = (!count).then(|| duration(value)).flatten();
    let mut columns: Vec<Vec<i64>> = match width {
        Some(width) => {
            let first = times.first().copied().unwrap_or_default();
            let mut found: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
            for t in times {
                found.entry((t - first) / width).or_default().push(*t);
            }
            found.into_values().collect()
        }
        None => times.chunks(per_column.max(1)).map(<[i64]>::to_vec).collect(),
    };
    if columns.len() > MAX_COLUMNS {
        let join = columns.len().div_ceil(MAX_COLUMNS);
        columns = columns.chunks(join).map(|c| c.concat()).collect();
    }
    columns
}

/// Seconds of `30s`, `5m`, `1h`, `2d` or a bare number of milliseconds.
fn duration(text: &str) -> Option<i64> {
    let split = text.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(text.len());
    let (amount, unit) = text.split_at(split);
    let amount: f64 = amount.trim().parse().ok()?;
    let scale = match unit {
        "" | "ms" => 0.001,
        "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86_400.0,
        _ => return None,
    };
    let seconds = (amount * scale) as i64;
    (seconds > 0).then_some(seconds)
}

/// The value steps a calculated heatmap counts into, lowest first.
fn steps(series: &[Series], buckets_by: &Value) -> Vec<(f64, f64)> {
    let scale = &buckets_by["scale"];
    let base = scale["log"].as_f64().filter(|b| *b > 1.0).unwrap_or(2.0);
    let value = buckets_by["value"].as_str().and_then(|v| v.parse::<f64>().ok());
    match scale["type"].as_str() {
        Some("log") => powers(series, base, None),
        Some("symlog") => {
            let near = scale["linearThreshold"].as_f64().filter(|t| *t > 0.0);
            powers(series, base, Some(near.unwrap_or(1.0)))
        }
        _ => {
            let count = (buckets_by["mode"] == "count")
                .then_some(value)
                .flatten()
                .map(|v| v as usize);
            let size = value.filter(|_| count.is_none());
            buckets(series, size, 0.0, count)
                .iter()
                .map(|b| (b.start, b.start + b.size))
                .collect()
        }
    }
}

/// How many readings of all series fall in each step of value (rows) at each time (columns).
fn counted(series: &[Series], calculation: &Value, scale: Scale, write: &dyn Fn(f64) -> String) -> Heat {
    let edges = steps(series, &calculation["yBuckets"]);
    let times: Vec<i64> = series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let columns = grouped(&times, &calculation["xBuckets"]);
    let column_of: BTreeMap<i64, usize> = columns
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.iter().map(move |t| (*t, i)))
        .collect();
    let mut counts = vec![vec![0usize; columns.len()]; edges.len()];
    for (t, v) in series.iter().flat_map(|s| &s.points) {
        let Some(v) = v.filter(|v| v.is_finite()) else { continue };
        let row = edges.iter().rposition(|e| v >= e.0).unwrap_or_default();
        if let Some(cell) = counts
            .get_mut(row)
            .zip(column_of.get(t))
            .and_then(|(r, c)| r.get_mut(*c))
        {
            *cell += 1;
        }
    }
    let most = counts.iter().flatten().copied().max().unwrap_or(0).max(1) as f64;
    let low = scale.min.unwrap_or(0.0);
    let top = scale.max.unwrap_or(most).max(low + 1.0);
    let levels = scale.steps.unwrap_or(4);
    let strength = |n: usize| {
        let share = ((n as f64 - low) / (top - low)).clamp(0.0, 1.0);
        (share.powf(scale.power) * levels as f64)
            .ceil()
            .clamp(1.0, levels as f64) as usize
    };
    // Chosen steps start at the faintest shade, the four usual ones leave shade 0 out.
    let class = |s: usize| match scale.steps {
        Some(_) => scale.class(s - 1, levels),
        None => s,
    };
    let bounds: Vec<Bounds> = edges.iter().rev().map(|e| Some(*e)).collect();
    let rows = edges
        .iter()
        .zip(counts)
        // The highest values on top.
        .rev()
        .map(|(edge, row)| {
            let cells = row
                .into_iter()
                .map(|n| ((n > 0).then(|| class(strength(n))), format!("{n} readings")));
            (format!("{} to {}", write(edge.0), write(edge.1)), cells.collect())
        })
        .collect();
    // The counts each strength covers, none for a strength no count can have.
    let legend = (1..=levels)
        .map(|s| {
            let upto =
                |s: usize| (low + (s as f64 / levels as f64).powf(1.0 / scale.power) * (top - low)).floor() as usize;
            (class(s), upto(s - 1) + 1, upto(s))
        })
        .filter(|(_, from, to)| from <= to)
        .map(|(s, from, to)| (s, format!("{from} to {to} readings")))
        .collect();
    Heat {
        heights: Vec::new(),
        times: columns.iter().map(|c| (c[0], clock(c[0], false))).collect(),
        rows,
        legend,
        bounds,
    }
}

/// The upper bound a bucket series is named by.
fn upper(name: &str) -> Option<f64> {
    let bound = series_labels(name).find(|l| l.0 == "le").map_or(name, |l| l.1);
    bound.trim_matches('"').parse().ok()
}

/// One row per series, one column per time, neighbouring times averaged when there are too many.
pub(in crate::ui) fn heatmap(series: &[Series], power: f64) -> Heat {
    written(series, Scale::plain(power), &number)
}

fn written(series: &[Series], scale: Scale, write: &dyn Fn(f64) -> String) -> Heat {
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
    let low = scale.min.unwrap_or_else(|| known().fold(f64::INFINITY, f64::min));
    let high = scale.max.unwrap_or_else(|| known().fold(f64::NEG_INFINITY, f64::max));
    let levels = scale.steps.unwrap_or(5);
    let strength = |v: f64| {
        let step = if high > low {
            let share = ((v - low) / (high - low)).clamp(0.0, 1.0);
            (share.powf(scale.power) * (levels as f64 - 0.001)) as usize
        } else {
            levels / 2
        };
        scale.class(step, levels)
    };
    let legend = match known().next() {
        Some(_) => (0..levels)
            .map(|s| {
                let at = |n: usize| low + (high - low) * (n as f64 / levels as f64).powf(1.0 / scale.power);
                (
                    scale.class(s, levels),
                    format!("{} to {}", write(at(s)), write(at(s + 1))),
                )
            })
            .collect(),
        None => Vec::new(),
    };
    Heat {
        heights: Vec::new(),
        legend,
        times: columns.iter().map(|c| (c[0], clock(c[0], false))).collect(),
        bounds: series.iter().map(|s| upper(&s.name).map(|b| (b, b))).collect(),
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

/// The series with the values the panel filters out turned into holes: `le` hides what is at or
/// below it, `ge` what is at or above it.
pub(super) fn kept(series: &[Series], filter: &Value) -> Vec<Series> {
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
pub(super) fn heights(bounds: &[Bounds], scale: &Value) -> Vec<u32> {
    let kind = scale["type"].as_str().unwrap_or_default();
    if !matches!(kind, "linear" | "log" | "symlog") {
        return Vec::new();
    }
    let base = scale["log"].as_f64().filter(|b| *b > 1.0).unwrap_or(10.0);
    let near = scale["linearThreshold"].as_f64().filter(|t| *t > 0.0).unwrap_or(1.0);
    let at = |bound: f64| match kind {
        "log" => bound.max(f64::MIN_POSITIVE).log(base),
        "symlog" => bound.signum() * (bound.abs() / near).ln_1p() / base.ln(),
        _ => bound,
    };
    let Some(bounds) = bounds.iter().map(|b| b.map(|b| b.1)).collect::<Option<Vec<f64>>>() else {
        return Vec::new();
    };
    let spans: Vec<f64> = bounds
        .iter()
        .enumerate()
        .map(|(i, &high)| {
            let low = match i {
                0 if kind == "log" => high / base,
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

/// A heatmap with everything its options ask for around the cells.
#[derive(Default)]
pub(super) struct Drawn {
    pub(super) heat: Option<Heat>,
    pub(super) marks: Vec<Mark>,
    /// More observations came than are marked.
    pub(super) cut: bool,
    /// Classes of the table.
    pub(super) class: String,
    /// Prefix of the class of a cell's strength.
    pub(super) shade: &'static str,
    /// The names stand after the cells.
    pub(super) names_right: bool,
    pub(super) axis_label: String,
    pub(super) legend_right: bool,
    pub(super) legend_width: Option<u64>,
    /// Data links of each row.
    pub(super) links: Vec<Vec<Jump>>,
}

impl Drawn {
    pub(super) fn links_of(&self, row: &usize) -> &[Jump] {
        self.links.get(*row).map_or(&[], Vec::as_slice)
    }
}

pub(super) fn build(panel: &Panel) -> Drawn {
    let json = panel.json;
    let chosen = &json["options"];
    let defaults = &json["fieldConfig"]["defaults"];
    let calculated = chosen["calculate"] == true;
    let kept = kept(panel.series, &chosen["filterValues"]);
    let scale = Scale::read(&chosen["color"]);
    let axis = &chosen["yAxis"];
    // Counted rows are named by values of the y axis, bucket rows hold values in their cells.
    let written_as = |unit: Option<&str>, decimals: Option<u64>| {
        let unit = unit.filter(|u| !u.is_empty());
        (unit.is_some() || decimals.is_some())
            .then(|| Options::read(&json!({ "fieldConfig": { "defaults": { "unit": unit, "decimals": decimals } } })))
    };
    let axis_written = written_as(axis["unit"].as_str(), axis["decimals"].as_u64());
    let on_axis = |v: f64| axis_written.as_ref().map_or_else(|| number(v), |w| w.number(v));
    let cell_values = &chosen["cellValues"];
    let cells_written = written_as(
        cell_values["unit"].as_str().or(defaults["unit"].as_str()),
        cell_values["decimals"].as_u64(),
    );
    let mut heat = match calculated {
        true => counted(&kept, &chosen["calculation"], scale, &on_axis),
        false => written(&kept, scale, &|v| {
            cells_written.as_ref().map_or_else(|| number(v), |w| w.number(v))
        }),
    };
    if !calculated {
        heat.heights = heights(&heat.bounds, &chosen["rowsFrame"]["yBucketScale"]);
        if axis_written.is_some() {
            for (row, bound) in heat.rows.iter_mut().zip(&heat.bounds) {
                if let Some((_, high)) = bound {
                    row.0 = on_axis(*high);
                }
            }
        }
        if let Some(name) = chosen["rowsFrame"]["value"].as_str().filter(|n| !n.is_empty()) {
            for cell in heat.rows.iter_mut().flat_map(|r| &mut r.1) {
                cell.1 = format!("{name}: {}", cell.1);
            }
        }
    }

    // The ends of the y axis drop the rows outside them.
    let (min, max) = (axis["min"].as_f64(), axis["max"].as_f64());
    let inside: Vec<bool> = heat
        .bounds
        .iter()
        .map(|b| b.is_none_or(|(low, high)| min.is_none_or(|min| high >= min) && max.is_none_or(|max| low <= max)))
        .collect();
    let mut keep = inside.iter().copied();
    heat.rows.retain(|_| keep.next() != Some(false));
    let mut keep = inside.iter().copied();
    heat.bounds.retain(|_| keep.next() != Some(false));
    let mut keep = inside.iter().copied();
    heat.heights.retain(|_| keep.next() != Some(false));
    if axis["reverse"] == true {
        heat.rows.reverse();
        heat.bounds.reverse();
        heat.heights.reverse();
    }

    let top = match scale.steps {
        Some(_) => SHADES - 1,
        None => 4,
    };
    if chosen["color"]["reverse"] == true {
        let turn = |s: usize| top.saturating_sub(s);
        for cell in heat.rows.iter_mut().flat_map(|r| &mut r.1) {
            cell.0 = cell.0.map(turn);
        }
        heat.legend.iter_mut().for_each(|l| l.0 = turn(l.0));
    }

    let observed = crate::ui::dashboards::observed(panel.frames, panel.page.root.as_deref());
    let cut = observed.len() > MAX_MARKS;
    let marks = marks(&heat, observed);

    let options = Options::read(json).with(panel.frames, panel.page.root.as_deref());
    let links = panel
        .series
        .iter()
        .take(MAX_ITEMS)
        .filter(|_| options.linked() && !calculated)
        .map(|s| options.jumps(&s.name, &s.name, &s.name, &[]))
        .collect();

    let color = &chosen["color"];
    let mut class = String::new();
    if color["mode"] == "opacity" {
        class.push_str(" filled ");
        class.push_str(tone(color["fill"].as_str().unwrap_or("dark-orange")));
    } else {
        let hue = scheme(color["scheme"].as_str().unwrap_or_default());
        if !hue.is_empty() {
            class.push(' ');
            class.push_str(hue);
        }
    }
    let placement = axis["axisPlacement"].as_str().unwrap_or_default();
    for (on, name) in [
        (placement == "hidden", " names-hidden"),
        (chosen["rowsFrame"]["layout"] == "le", " rows-le"),
        (chosen["rowsFrame"]["layout"] == "ge", " rows-ge"),
        (chosen["rowsFrame"]["layout"] == "unknown", " rows-middle"),
    ] {
        if on {
            class.push_str(name);
        }
    }
    let legend = &chosen["legend"];
    let legend_right = legend["placement"] == "right";

    Drawn {
        heat: Some(heat).filter(|h| !h.times.is_empty()),
        marks,
        cut,
        class,
        shade: if scale.steps.is_some() { "heat-q" } else { "heat-" },
        names_right: placement == "right",
        axis_label: axis["axisLabel"].as_str().unwrap_or_default().to_owned(),
        legend_right,
        legend_width: legend["width"]
            .as_u64()
            .filter(|w| legend_right && *w > 0)
            .map(|w| w.clamp(80, 800)),
        links,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let found = marks(&heat, vec![seen(last, 0.5), seen(last, 7.0)]);
        assert_eq!(found[0].at, Some((0, 1)));
        assert_eq!(found[1].at, Some((1, 1)));
    }

    #[test]
    fn bucket_rows_are_as_tall_as_their_range() {
        let bounds = [1.0, 3.0, f64::INFINITY].map(|b| Some((b, b)));
        assert_eq!(heights(&bounds, &json!({ "type": "linear" })), [48, 96, 96]);
        assert!(heights(&bounds, &Value::Null).is_empty());
        assert_eq!(
            kept(&[series("a", &[0.0, 5.0, 9.0])], &json!({ "le": 0 }))[0].points[0].1,
            None
        );
    }

    #[test]
    fn log_steps_mirror_negative_values_around_zero() {
        let edges = powers(&[series("a", &[-4.0, 0.0, 2.0])], 2.0, None);
        assert_eq!(edges, [(-8.0, -4.0), (-4.0, -2.0), (-2.0, 2.0), (2.0, 4.0), (4.0, 8.0)]);
    }

    #[test]
    fn columns_follow_the_wanted_size_or_number() {
        let times = [0, 60, 120, 180];
        assert_eq!(grouped(&times, &json!({ "value": "2m" })).len(), 2);
        assert_eq!(grouped(&times, &json!({ "mode": "count", "value": "1" })).len(), 1);
        assert_eq!(grouped(&times, &Value::Null).len(), 4);
    }
}
