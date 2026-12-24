//! Charts as server-rendered SVG: line, bar, stat and table from one series type.
//! Dependencies: askama (templates/chart.html). Main: `Chart::render`. Side effects: None.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use askama::Template;

use super::options::{Level, Options};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Line,
    Bar,
    Stat,
    Table,
}

/// Points are (Unix seconds, value). `None` (or NaN, infinity) is a gap and is drawn as one.
pub struct Series {
    pub name: String,
    pub points: Vec<(i64, Option<f64>)>,
}

/// A note on a moment or a span, drawn over line charts and listed under them.
#[derive(Clone)]
pub struct Event {
    /// Unix seconds.
    pub from: i64,
    pub to: Option<i64>,
    pub text: String,
    /// The panel it was written on, 0 for every panel.
    pub panel: i64,
    /// Class of the colour the annotation query asks for.
    pub level: &'static str,
    /// (all but these, panel ids) when the query is limited to some panels.
    pub filter: Option<(bool, Vec<i64>)>,
}

impl Event {
    pub fn shows_on(&self, panel: Option<i64>) -> bool {
        let written_there = self.panel == 0 || Some(self.panel) == panel;
        let wanted = self.filter.as_ref();
        written_there && wanted.is_none_or(|(exclude, ids)| panel.is_some_and(|p| ids.contains(&p)) != *exclude)
    }
}

pub struct Chart {
    /// Unique on the page, it prefixes element ids.
    pub id: String,
    pub title: String,
    pub unit: String,
    pub kind: Kind,
    pub series: Vec<Series>,
    pub options: Options,
}

const TICK_GAPS: f64 = 4.0;
/// Past this many points a marker on every point hides the line.
const MAX_MARKED: usize = 40;
/// Larger magnitudes are treated as missing, so axis arithmetic cannot overflow.
const LIMIT: f64 = 1e300;
/// Series styles repeat after this many, the legend and table still name each one.
const STYLES: usize = 4;

#[derive(Template)]
#[template(path = "chart.html")]
struct View<'a> {
    id: String,
    title: &'a str,
    unit: &'a str,
    stat: bool,
    plot: Option<Plot>,
    stats: Vec<Stat<'a>>,
    table: Option<Table<'a>>,
    folded: bool,
    /// (Unix seconds, time, text, level class) of the annotations.
    events: Vec<(i64, String, &'a str, &'static str)>,
    summary: String,
    dated: bool,
}

#[derive(Default)]
struct Plot {
    bar: bool,
    y: Vec<Tick>,
    x: Vec<Tick>,
    lines: Vec<(usize, String)>,
    marks: Vec<Mark>,
    bars: Vec<Bar>,
    /// (height, level class, label) of threshold lines.
    limits: Vec<(String, &'static str, String)>,
    /// Left edge and width in percent of the plot.
    gaps: Vec<(String, String)>,
    /// (left, width of a span, text, level class) of annotations.
    events: Vec<(String, Option<String>, String, &'static str)>,
}

struct Tick {
    at: String,
    /// Unix seconds of a time tick, for the browser to show in its own zone.
    t: Option<i64>,
    label: String,
    anchor: &'static str,
}

struct Mark {
    style: usize,
    x: String,
    y: String,
}

struct Bar {
    style: usize,
    x: String,
    y: String,
    width: String,
    height: String,
}

struct Stat<'a> {
    name: &'a str,
    value: Option<String>,
    level: &'static str,
    words: String,
    calc: Option<&'static str>,
    t: Option<i64>,
    at: String,
}

struct Table<'a> {
    names: Vec<(usize, &'a str)>,
    rows: Vec<(i64, String, Vec<Option<String>>)>,
}

impl Chart {
    /// HTML for the chart, safe to insert with `|safe`: every text in it is escaped.
    pub fn render(&self) -> askama::Result<String> {
        self.render_with(&[])
    }

    /// The chart with annotations on it.
    pub fn render_with(&self, events: &[Event]) -> askama::Result<String> {
        let data: Vec<BTreeMap<i64, Option<f64>>> = self
            .series
            .iter()
            .map(|s| {
                let known = |v: &f64| v.is_finite() && v.abs() < LIMIT;
                s.points.iter().map(|&(t, v)| (t, v.filter(known))).collect()
            })
            .collect();
        let times: Vec<i64> = data
            .iter()
            .flat_map(|d| d.keys().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let empty = data.iter().all(|d| d.values().all(Option::is_none));
        let dated = times.first().map(|t| t.div_euclid(86_400)) != times.last().map(|t| t.div_euclid(86_400));
        let stat = self.kind == Kind::Stat;
        let drawn = matches!(self.kind, Kind::Line | Kind::Bar);

        let stats = self
            .series
            .iter()
            .zip(&data)
            .filter(|_| stat)
            .map(|(s, d)| {
                let values: Vec<Option<f64>> = d.values().copied().collect();
                let (value, level, words) = reading(&self.options, &values);
                let at = self
                    .options
                    .calc_label()
                    .is_none()
                    .then(|| d.last_key_value())
                    .flatten()
                    .map(|l| *l.0);
                Stat {
                    name: &s.name,
                    value,
                    level: level.class(),
                    words,
                    calc: self.options.calc_label(),
                    t: at,
                    at: at.map(|t| format!("{} UTC", clock(t, true))).unwrap_or_default(),
                }
            })
            .collect();
        let table = (!stat && !times.is_empty()).then(|| Table {
            names: self
                .series
                .iter()
                .enumerate()
                .map(|(i, s)| (i % STYLES, s.name.as_str()))
                .collect(),
            rows: times
                .iter()
                .map(|t| {
                    let cells = data.iter().map(|d| d.get(t).copied().flatten().map(number));
                    (*t, clock(*t, dated), cells.collect())
                })
                .collect(),
        });
        let id = self
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let mut plot = (drawn && !empty).then(|| plot(self.kind == Kind::Bar, &data, &times, dated, &self.options));
        // Bars sit in equal slots rather than on a time scale, so their notes are only listed.
        if let (Some(plot), Some(&first), Some(&last)) = (plot.as_mut(), times.first(), times.last())
            && self.kind == Kind::Line
            && first < last
        {
            let at = |t: i64| (t.clamp(first, last) - first) as f64 / (last - first) as f64 * 100.0;
            let inside = events
                .iter()
                .filter(|e| e.from <= last && e.to.unwrap_or(e.from) >= first);
            plot.events = inside
                .map(|e| {
                    let (left, right) = (at(e.from), at(e.to.unwrap_or(e.from)));
                    let width = e.to.map(|_| pct(right - left));
                    (pct(left), width, e.text.clone(), e.level)
                })
                .collect();
        }
        View {
            id,
            events: events
                .iter()
                .filter(|_| drawn)
                .map(|e| (e.from, format!("{} UTC", clock(e.from, true)), e.text.as_str(), e.level))
                .collect(),
            title: &self.title,
            unit: &self.unit,
            stat,
            plot,
            stats,
            table: table.filter(|_| !empty || self.kind == Kind::Table),
            folded: drawn,
            summary: self.summary(&data),
            dated,
        }
        .render()
    }

    /// What a reader who cannot see the drawing needs: range, latest value and gaps per series.
    fn summary(&self, data: &[BTreeMap<i64, Option<f64>>]) -> String {
        let unit = &self.unit;
        let parts: Vec<String> = self
            .series
            .iter()
            .zip(data)
            .map(|(s, d)| {
                let known: Vec<f64> = d.values().flatten().copied().collect();
                if known.is_empty() {
                    return format!("{}: no data", s.name);
                }
                let low = number(known.iter().copied().fold(f64::INFINITY, f64::min));
                let high = number(known.iter().copied().fold(f64::NEG_INFINITY, f64::max));
                let latest = d.values().next_back().copied().flatten();
                let latest = latest.map_or("missing".into(), |v| format!("{} {unit}", number(v)));
                let gaps = d
                    .values()
                    .map(Option::is_none)
                    .fold((0, false), |(n, was), is| (n + usize::from(is && !was), is));
                let gaps = match gaps.0 {
                    0 => String::new(),
                    1 => ", 1 gap without data".into(),
                    n => format!(", {n} gaps without data"),
                };
                format!(
                    "{}: lowest {low} {unit}, highest {high} {unit}, latest {latest}{gaps}",
                    s.name
                )
            })
            .collect();
        parts.join(". ")
    }
}

fn plot(bar: bool, data: &[BTreeMap<i64, Option<f64>>], times: &[i64], dated: bool, options: &Options) -> Plot {
    let known = || data.iter().flat_map(|d| d.values().flatten().copied());
    let mut low = known().fold(f64::INFINITY, f64::min);
    let mut high = known().fold(f64::NEG_INFINITY, f64::max);
    if bar {
        (low, high) = (low.min(0.0), high.max(0.0));
    }
    let limits: Vec<(f64, Level)> = options
        .steps
        .iter()
        .filter(|_| options.lines)
        .filter_map(|s| Some((options.bound(s).filter(|v| v.abs() < LIMIT)?, s.level)))
        .collect();
    for (bound, _) in &limits {
        (low, high) = (low.min(*bound), high.max(*bound));
    }
    low = options.min.filter(|v| v.abs() < LIMIT).map_or(low, |min| min.min(low));
    high = options
        .max
        .filter(|v| v.abs() < LIMIT)
        .map_or(high, |max| max.max(high));
    if high - low <= high.abs().max(low.abs()) * 1e-9 {
        let pad = if high == 0.0 { 1.0 } else { high.abs() * 0.1 };
        (low, high) = (if bar { low } else { low - pad }, high + pad);
    }
    let step = nice((high - low) / TICK_GAPS);
    let (low, high) = ((low / step).floor() * step, (high / step).ceil() * step);
    // Percent from the top of the plot.
    let y = |v: f64| (high - v) / (high - low) * 100.0;

    let slots = times.len() as f64;
    let (first, last) = (times[0], times[times.len() - 1]);
    // Bars sit in equal slots, lines are placed by time.
    let x = |i: usize| {
        if bar {
            (i as f64 + 0.5) / slots * 100.0
        } else if first == last {
            50.0
        } else {
            (times[i] - first) as f64 / (last - first) as f64 * 100.0
        }
    };

    let mut plot = Plot { bar, ..Plot::default() };
    plot.limits = limits
        .iter()
        .map(|&(v, level)| (pct(y(v)), level.class(), number(v)))
        .collect();
    for n in 0..=((high - low) / step).round() as usize {
        let v = low + step * n as f64;
        plot.y.push(Tick {
            at: pct(y(v)),
            t: None,
            label: tick(v, step),
            anchor: "end",
        });
    }
    let mut ticks = vec![(0, "start"), (times.len() / 2, "middle"), (times.len() - 1, "end")];
    ticks.dedup_by_key(|t| t.0);
    if ticks.len() == 1 || bar {
        ticks.iter_mut().for_each(|t| t.1 = "middle");
    }
    for (i, anchor) in ticks {
        plot.x.push(Tick {
            at: pct(x(i)),
            t: Some(times[i]),
            label: clock(times[i], dated),
            anchor,
        });
    }
    for (i, t) in times.iter().enumerate() {
        if data.iter().all(|d| d.get(t).copied().flatten().is_none()) {
            let (left, right) = if bar {
                (i as f64 / slots * 100.0, (i as f64 + 1.0) / slots * 100.0)
            } else {
                let left = if i == 0 { x(i) } else { (x(i - 1) + x(i)) / 2.0 };
                let right = if i + 1 == times.len() {
                    x(i)
                } else {
                    (x(i) + x(i + 1)) / 2.0
                };
                (left, right)
            };
            plot.gaps.push((pct(left), pct(right - left)));
        }
    }
    let width = 80.0 / slots / data.len() as f64;
    for (s, series) in data.iter().enumerate() {
        let style = s % STYLES;
        if bar {
            for (i, t) in times.iter().enumerate() {
                let Some(v) = series.get(t).copied().flatten() else {
                    continue;
                };
                plot.bars.push(Bar {
                    style,
                    x: pct(x(i) - 40.0 / slots + width * s as f64),
                    y: pct(y(v.max(0.0))),
                    width: pct(width),
                    height: pct((y(v.min(0.0)) - y(v.max(0.0))).abs()),
                });
            }
            continue;
        }
        let points: Vec<Option<(f64, f64)>> = series
            .iter()
            .map(|(t, v)| v.map(|v| (x(times.binary_search(t).unwrap_or_default()), y(v))))
            .collect();
        let mut path = String::new();
        let mut pen_down = false;
        for (i, point) in points.iter().enumerate() {
            let Some((px, py)) = *point else {
                pen_down = false;
                continue;
            };
            let command = if pen_down { 'L' } else { 'M' };
            let _ = write!(path, "{command}{:.1} {:.1}", px * 10.0, py * 10.0);
            pen_down = true;
            // A lone point has no line segment, so without a marker it would vanish.
            let alone = (i == 0 || points[i - 1].is_none()) && points.get(i + 1).copied().flatten().is_none();
            if alone || points.len() <= MAX_MARKED {
                plot.marks.push(Mark {
                    style,
                    x: pct(px),
                    y: pct(py),
                });
            }
        }
        plot.lines.push((style, path));
    }
    plot
}

fn pct(v: f64) -> String {
    format!("{v:.2}%")
}

/// The smallest of 1, 2 or 5 times a power of ten that is at least `raw`.
fn nice(raw: f64) -> f64 {
    let base = 10f64.powf(raw.log10().floor());
    let factor = [1.0, 2.0, 5.0].into_iter().find(|f| f * base >= raw);
    factor.unwrap_or(10.0) * base
}

fn scaled(v: f64) -> (f64, &'static str) {
    match v.abs() {
        a if a >= 1e15 => (v, ""),
        a if a >= 1e12 => (v / 1e12, "T"),
        a if a >= 1e9 => (v / 1e9, "G"),
        a if a >= 1e6 => (v / 1e6, "M"),
        a if a >= 1e4 => (v / 1e3, "k"),
        _ => (v, ""),
    }
}

fn trimmed(v: f64, decimals: usize) -> String {
    if v.abs() >= 1e15 || (v != 0.0 && v.abs() < 1e-6) {
        return format!("{v:e}");
    }
    let mut text = format!("{v:.decimals$}");
    if text.contains('.') {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    if text == "-0" { "0".into() } else { text }
}

/// What a stat shows for a series: the text, how urgent it is and the threshold in words.
pub fn reading(options: &Options, values: &[Option<f64>]) -> (Option<String>, Level, String) {
    // The latest reading stands even when it is missing, unless the panel asks otherwise.
    let value = match options.calc_label() {
        None if !options.named_calc() => values.last().copied().flatten(),
        _ => options.reduce(values),
    };
    let (level, words) = value.map(|v| options.level(v)).unwrap_or_default();
    let mapped = options.map(value.map(|v| v.to_string()).as_deref());
    let level = mapped
        .as_ref()
        .map_or(level, |m| if m.1 == Level::Plain { level } else { m.1 });
    let text = mapped.map(|m| m.0).or_else(|| value.map(|v| options.number(v)));
    (text, level, words)
}

/// A measured value: up to two decimals, more for small numbers.
pub fn number(v: f64) -> String {
    let decimals = if v == 0.0 || v.abs() >= 1.0 {
        2
    } else {
        (2.0 - v.abs().log10().floor()).min(12.0) as usize
    };
    trimmed(v, decimals)
}

fn tick(v: f64, step: f64) -> String {
    // Rounding noise around zero.
    let v = if v.abs() < step / 1e6 { 0.0 } else { v };
    let (v, suffix) = scaled(v);
    format!("{}{suffix}", trimmed(v, 9))
}

/// UTC time of day, with the day and month in front when `dated`.
// ponytail: UTC only, take the viewer's zone when preferences exist.
pub fn clock(t: i64, dated: bool) -> String {
    let secs = t.rem_euclid(86_400);
    let time = format!("{:02}:{:02}", secs / 3600, secs / 60 % 60);
    if !dated {
        return time;
    }
    // Civil date from days since 1970 (Howard Hinnant's algorithm, years starting in March).
    let z = t.div_euclid(86_400) + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = [
        "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec", "Jan", "Feb",
    ][mp as usize];
    format!("{day} {month} {time}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-24 00:00:00 UTC.
    const T0: i64 = 1_798_070_400;

    fn chart(kind: Kind, values: &[Option<f64>]) -> Chart {
        Chart {
            id: "c1".into(),
            title: "Response time".into(),
            unit: "ms".into(),
            kind,
            options: Options::default(),
            series: vec![Series {
                name: "api".into(),
                points: values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (T0 + 60 * i as i64, *v))
                    .collect(),
            }],
        }
    }

    #[test]
    fn line_has_ticks_unit_legend_and_a_text_alternative() {
        let html = chart(Kind::Line, &[Some(10.0), Some(90.0), Some(40.0)])
            .render()
            .unwrap();
        for part in [
            "role=\"img\"",
            "<title",
            "<desc",
            "api: lowest 10 ms, highest 90 ms, latest 40 ms",
            "Unit: ms",
            ">0</text>",
            ">100</text>",
            ">00:00</text>",
            ">00:02</text>",
            "class=\"legend\"",
            "<table",
            "UTC",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("style="), "the CSP forbids inline style");
    }

    #[test]
    fn a_missing_value_breaks_the_line_and_is_marked() {
        let html = chart(
            Kind::Line,
            &[Some(1.0), Some(2.0), None, Some(3.0), Some(f64::NAN), Some(4.0)],
        )
        .render()
        .unwrap();
        let path = html.split(" d=\"").nth(1).unwrap().split('"').next().unwrap();
        assert_eq!(path.matches('M').count(), 3, "{path}");
        assert_eq!(html.matches("class=\"gap\"").count(), 2);
        assert!(html.contains("2 gaps without data"));
        assert!(html.contains("No data</td>"));
        assert!(!html.contains("NaN"));
    }

    #[test]
    fn bars_start_at_zero_and_skip_missing_values() {
        let html = chart(Kind::Bar, &[Some(5.0), None, Some(8.0)]).render().unwrap();
        assert_eq!(html.matches("<rect class=\"bar ").count(), 2);
        assert!(html.contains(">0</text>"));
    }

    #[test]
    fn stat_shows_the_latest_value_or_says_there_is_none() {
        let html = chart(Kind::Stat, &[Some(5.0), Some(1234.5)]).render().unwrap();
        assert!(html.contains("1234.5") && html.contains("24 Dec 00:01 UTC"));
        let html = chart(Kind::Stat, &[Some(5.0), None]).render().unwrap();
        assert!(html.contains("No data") && !html.contains(">5<"));
    }

    #[test]
    fn table_is_shown_directly() {
        let html = chart(Kind::Table, &[Some(5.0)]).render().unwrap();
        assert!(html.contains("<table") && !html.contains("<svg") && !html.contains("<details"));
    }

    #[test]
    fn empty_and_all_missing_series_say_so() {
        for values in [&[][..], &[None, None][..]] {
            let html = chart(Kind::Line, values).render().unwrap();
            assert!(
                html.contains("No data for this period") && !html.contains("<svg"),
                "{html}"
            );
        }
    }

    #[test]
    fn flat_and_extreme_values_still_render() {
        for v in [0.0, 5.0, -5.0, 1e-9, 1e12, 1e308] {
            let html = chart(Kind::Line, &[Some(v), Some(v)]).render().unwrap();
            assert!(!html.contains("NaN") && !html.contains("inf%"), "{v}: {html}");
        }
    }

    #[test]
    fn names_are_escaped() {
        let mut c = chart(Kind::Line, &[Some(1.0)]);
        c.title = "<script>x</script>".into();
        c.series[0].name = "\"><img>".into();
        c.id = "a\"b)".into();
        let html = c.render().unwrap();
        assert!(!html.contains("<script>") && !html.contains("<img>") && !html.contains("a\"b)"));
    }

    #[test]
    fn stat_applies_reducer_thresholds_and_mappings() {
        let mut c = chart(Kind::Stat, &[Some(90.0), Some(10.0)]);
        c.options = Options::read(&serde_json::json!({
            "options": { "reduceOptions": { "calcs": ["max"] } },
            "fieldConfig": { "defaults": { "thresholds": { "steps": [
                { "color": "green", "value": null }, { "color": "red", "value": 80 }] } } },
        }));
        let html = c.render().unwrap();
        for part in [">90</strong>", "Highest", "at or above 80", "level-bad"] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn threshold_lines_are_drawn_when_the_panel_asks() {
        let mut c = chart(Kind::Line, &[Some(1.0), Some(2.0)]);
        c.options = Options::read(&serde_json::json!({ "fieldConfig": { "defaults": {
            "custom": { "thresholdsStyle": { "mode": "line" } },
            "thresholds": { "steps": [{ "color": "green", "value": null }, { "color": "red", "value": 50 }] } } } }));
        let html = c.render().unwrap();
        assert!(
            html.contains("class=\"threshold level-bad\"") && html.contains("Threshold 50"),
            "{html}"
        );
    }
}
