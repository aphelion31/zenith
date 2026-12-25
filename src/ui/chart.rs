//! Charts as server-rendered SVG: line, bar, stat and table from one series type.
//! Dependencies: askama (templates/chart.html). Main: `Chart::render`. Side effects: None.

use crate::data::reducers;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use askama::Template;

use super::options::{self, Draw, Interpolation, Jump, Level, Look, Options, Scale, Stack, Style};
use super::shared::Note;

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
    /// The column a series of a table without times was read from, a whole one or one of its rows.
    pub row_of: Option<String>,
    pub points: Vec<(i64, Option<f64>)>,
}

impl Series {
    /// The name the panel's choice of fields is matched against.
    pub fn column(&self) -> &str {
        self.row_of.as_deref().unwrap_or(&self.name)
    }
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

/// A single observation drawn over a line chart.
pub struct Exemplar {
    /// Unix seconds.
    pub at: i64,
    pub value: f64,
    pub text: String,
    pub link: Option<String>,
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
pub(crate) const STYLES: usize = 4;
/// What a number along the bottom is multiplied by to take the place of a time.
pub const ALONG: f64 = 1000.0;

/// The same with its date, for tooltips.
fn full(t: i64, style: &Style) -> String {
    match style.along {
        Some(_) => moment(t, true, style),
        None => format!("{} UTC", clock(t, true)),
    }
}

/// Candles under the series of a chart. They take equal slots, one per period.
#[derive(Clone, Default)]
pub struct Overlay {
    pub periods: Vec<Period>,
    /// Price bars with ticks for open and close, rather than candles.
    pub bars: bool,
    /// Whether prices are drawn. Without them volume has the axis to itself.
    pub prices: bool,
    pub volume: bool,
}

#[derive(Clone, Default)]
pub struct Period {
    /// Unix seconds.
    pub t: i64,
    /// Classes of its direction and colour.
    pub class: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: Option<f64>,
}

const PARTS: [&str; 5] = ["Open", "High", "Low", "Close", "Volume"];

impl Overlay {
    /// The readings the axis has to hold.
    fn reach(&self) -> Vec<f64> {
        match self.prices {
            true => self.periods.iter().flat_map(|p| [p.low, p.high]).collect(),
            false => self.periods.iter().filter_map(|p| p.volume).chain([0.0]).collect(),
        }
    }

    /// Open, high, low, close and volume of a period as written. A volume is a plain count.
    fn written(p: &Period, options: &Options) -> [Option<(f64, String)>; 5] {
        let price = |v: f64| Some((v, options.number(v)));
        [
            price(p.open),
            price(p.high),
            price(p.low),
            price(p.close),
            p.volume.map(|v| (v, number(v))),
        ]
    }

    /// Candle bodies and volume boxes, then wicks and ticks as (class, x1, y1, x2, y2).
    fn shapes(&self, y: impl Fn(f64) -> f64) -> (Vec<Candle>, Vec<Wick>) {
        let (mut boxes, mut lines) = (Vec::new(), Vec::new());
        let slot = 100.0 / self.periods.len().max(1) as f64;
        let top = self.periods.iter().filter_map(|p| p.volume).fold(0.0, f64::max);
        for (i, p) in self.periods.iter().enumerate() {
            let (left, middle) = (i as f64 * slot, (i as f64 + 0.5) * slot);
            let body = |x: f64, from: f64, height: f64, class: String| Candle {
                class,
                x: pct(x),
                y: pct(from),
                width: pct(slot * 0.6),
                height: pct(height),
            };
            if let Some(v) = p.volume.filter(|v| self.volume && *v > 0.0) {
                // Under the candles volume keeps to the bottom fifth.
                let from = if self.prices { 100.0 - v / top * 20.0 } else { y(v) };
                boxes.push(body(
                    left + slot * 0.2,
                    from,
                    100.0 - from,
                    format!("{} volume", p.class),
                ));
            }
            if !self.prices {
                continue;
            }
            let mut line = |x1: f64, y1: f64, x2: f64, y2: f64| {
                lines.push((p.class.clone(), pct(x1), pct(y1), pct(x2), pct(y2)));
            };
            if self.bars {
                line(middle, y(p.high), middle, y(p.low));
                line(left + slot * 0.2, y(p.open), middle, y(p.open));
                line(middle, y(p.close), left + slot * 0.8, y(p.close));
                continue;
            }
            let (upper, lower) = (y(p.open.max(p.close)), y(p.open.min(p.close)));
            // Two wicks, so none shows through a hollow body.
            line(middle, y(p.high), middle, upper);
            line(middle, lower, middle, y(p.low));
            boxes.push(body(
                left + slot * 0.2,
                upper,
                (lower - upper).max(0.5),
                p.class.clone(),
            ));
        }
        (boxes, lines)
    }
}

struct Candle {
    class: String,
    x: String,
    y: String,
    width: String,
    height: String,
}

type Wick = (String, String, String, String, String);

/// A place on the axis as it is written: a time in UTC, or the number standing there.
fn moment(t: i64, dated: bool, style: &Style) -> String {
    match style.along {
        Some(_) => number(t as f64 / ALONG),
        None => clock(t, dated),
    }
}
/// The radius the marks are drawn with in the template.
const MARK_SIZE: f64 = 7.0;
/// Most items a panel shows when it lists every reading.
const MAX_READINGS: usize = 50;
/// How many values a panel that shows all of them takes, unless it says.
pub(super) const ALL_VALUES: usize = 25;
/// Rows of the data table that carry data links.
const MAX_LINKED_ROWS: usize = 200;
/// Most category names written under the bars.
const MAX_NAMES: usize = 8;

#[derive(Template)]
#[template(path = "chart.html")]
struct View<'a> {
    id: String,
    title: &'a str,
    unit: &'a str,
    stat: bool,
    categorical: bool,
    /// The column along the bottom, when it is not time.
    along: Option<String>,
    /// Classes of the list of stats.
    layout: String,
    look: &'a Look,
    plot: Option<Plot>,
    stats: Vec<Stat>,
    /// What a panel with one value says when its queries return none.
    nothing: &'a str,
    table: Option<Table>,
    note: Option<&'a str>,
    folded: bool,
    /// (Unix seconds, time, text, level class) of the annotations.
    events: Vec<(i64, String, &'a str, &'static str)>,
    summary: String,
    dated: bool,
    /// Degrees the category names are turned.
    turn: i32,
    /// (name of each reducer in the legend, the values per series).
    legend: Option<Legend>,
}

struct Legend {
    table: bool,
    right: bool,
    overflow: &'static str,
    /// Pixels, set by the script.
    width: Option<u32>,
    left_out: usize,
    calcs: Vec<&'static str>,
    items: Vec<(usize, &'static str, String, Vec<Option<String>>)>,
}

#[derive(Default)]
struct Plot {
    /// The range the time axis covers, when it is more than the data.
    axis_time: Option<Axis>,
    /// Corner of the bars in pixels.
    radius: u32,
    /// First and last time of a timed line chart, in Unix seconds, for the shared crosshair.
    span: Option<String>,
    highlight: bool,
    bar: bool,
    y: Vec<Tick>,
    x: Vec<Tick>,
    lines: Vec<Path>,
    /// The filled areas under lines.
    areas: Vec<Path>,
    /// Ticks of a second axis on the right.
    y2: Vec<Tick>,
    /// (offset, level class) of the thresholds a graded line runs through.
    stops: Vec<(String, &'static str)>,
    /// (top, height, level class) of threshold bands.
    bands: Vec<(String, String, &'static str)>,
    /// (left, width, text) of the columns that show their values on hover.
    hovers: Vec<(String, String, String)>,
    axis: bool,
    right: bool,
    label: String,
    grid: bool,
    /// A line along the axis.
    border: bool,
    axis_width: Option<u32>,
    /// Classes that give the axis labels the colour of the first series.
    axis_tone: String,
    /// (left, top, text) of each value, when a tooltip shows one series at a time.
    spots: Vec<(String, String, String)>,
    /// (left, top, text) of the values written at points.
    values: Vec<(String, String, String)>,
    /// Bounds are fixed, so what lies outside them is cut off.
    clip: bool,
    fill: Option<String>,
    /// Width of the outline of bars.
    outline: Option<f64>,
    /// A light that fades down the bars.
    shine: bool,
    value_px: Option<u64>,
    /// Scale of the marks.
    scale: String,
    marks: Vec<Mark>,
    /// (left, top, text, trace link) of the observations.
    exemplars: Vec<(String, String, String, Option<String>)>,
    bars: Vec<Bar>,
    /// (height, level class, label) of threshold lines.
    limits: Vec<(String, &'static str, String)>,
    /// Left edge and width in percent of the plot.
    gaps: Vec<(String, String)>,
    events: Vec<Note>,
    candles: Vec<Candle>,
    wicks: Vec<Wick>,
    /// Time runs down and values go across.
    vertical: bool,
    /// Time axes in other zones: the name and its labels.
    zones: Vec<(String, Vec<Tick>)>,
    /// Whether arrow keys walk the readings.
    keys: bool,
}

struct Path {
    style: usize,
    tone: &'static str,
    d: String,
    width: Option<f64>,
    dash: Option<String>,
    /// Opacity of an area, for one not left to the style sheet.
    fill: Option<String>,
    fade: bool,
    graded: bool,
}

struct Tick {
    at: String,
    /// Unix seconds of a time tick, for the browser to show in its own zone.
    t: Option<i64>,
    label: String,
    anchor: &'static str,
}

/// `12.5%` as seen from the other end.
fn mirrored(share: &str) -> String {
    let share: f64 = share.trim_end_matches('%').parse().unwrap_or_default();
    format!("{:.2}%", 100.0 - share)
}

impl Plot {
    /// Turns the placed drawing on its side. Lines and areas are turned by the template.
    fn turn(&mut self) {
        self.vertical = true;
        for tick in &mut self.y {
            tick.at = mirrored(&tick.at);
            tick.anchor = "middle";
        }
        for mark in &mut self.marks {
            (mark.x, mark.y) = (mirrored(&mark.y), std::mem::take(&mut mark.x));
        }
        for (x, y, _) in self.spots.iter_mut().chain(&mut self.values) {
            (*x, *y) = (mirrored(y), std::mem::take(x));
        }
        for (x, y, ..) in &mut self.exemplars {
            (*x, *y) = (mirrored(y), std::mem::take(x));
        }
        for bar in &mut self.bars {
            let height: f64 = bar.height.trim_end_matches('%').parse().unwrap_or_default();
            let top: f64 = bar.y.trim_end_matches('%').parse().unwrap_or_default();
            let left = format!("{:.2}%", 100.0 - top - height);
            bar.y = std::mem::replace(&mut bar.x, left);
            std::mem::swap(&mut bar.width, &mut bar.height);
            bar.label = None;
        }
        for (limit, ..) in &mut self.limits {
            *limit = mirrored(limit);
        }
        for (top, height, _) in &mut self.bands {
            let tall: f64 = height.trim_end_matches('%').parse().unwrap_or_default();
            let from: f64 = top.trim_end_matches('%').parse().unwrap_or_default();
            *top = format!("{:.2}%", 100.0 - from - tall);
        }
    }
}

struct Mark {
    style: usize,
    shape: usize,
    tone: &'static str,
    x: String,
    y: String,
}

struct Bar {
    /// The time or category the bar stands for.
    row: usize,
    style: usize,
    tone: &'static str,
    x: String,
    y: String,
    width: String,
    height: String,
    /// The value written above the bar, with its middle.
    label: Option<(String, String)>,
}

struct Stat {
    name: String,
    links: Vec<Jump>,
    value: Option<String>,
    /// The panel's words for a missing value.
    no_value: Option<String>,
    level: &'static str,
    words: String,
    calc: Option<&'static str>,
    t: Option<i64>,
    at: String,
    /// Line and filled area of the period, in a 100 by 100 box.
    trend: Option<(String, String)>,
    change: Option<String>,
    change_level: &'static str,
}

/// A value of the data table with its data links.
type Linked = Option<(String, Vec<Jump>)>;

struct Table {
    names: Vec<(usize, &'static str, String)>,
    rows: Vec<(i64, String, Vec<Linked>)>,
}

impl Chart {
    /// HTML for the chart, safe to insert with `|safe`: every text in it is escaped.
    pub fn render(&self) -> askama::Result<String> {
        self.render_with(&[])
    }

    /// The chart with annotations on it.
    pub fn render_with(&self, events: &[Event]) -> askama::Result<String> {
        self.draw(events, &[], None, &[])
    }

    /// Annotations and exemplars on the chart.
    pub fn render_marked(&self, events: &[Event], exemplars: &[Exemplar]) -> askama::Result<String> {
        self.draw(events, exemplars, None, &[])
    }

    /// Bars over named categories instead of time: the time of a point is the index of its name.
    /// `colors` holds a class per category when the bars are coloured by a field.
    pub fn render_categories(&self, names: &[String], colors: &[&'static str]) -> askama::Result<String> {
        self.draw(&[], &[], Some(names), colors)
    }

    fn draw(
        &self,
        events: &[Event],
        exemplars: &[Exemplar],
        categories: Option<&[String]>,
        colors: &[&'static str],
    ) -> askama::Result<String> {
        let name_of = |t: i64| {
            categories.map(|c| {
                usize::try_from(t)
                    .ok()
                    .and_then(|i| c.get(i))
                    .cloned()
                    .unwrap_or_default()
            })
        };
        let data: Vec<BTreeMap<i64, Option<f64>>> = self
            .series
            .iter()
            .map(|s| {
                let known = |v: &f64| v.is_finite() && v.abs() < LIMIT;
                s.points.iter().map(|&(t, v)| (t, v.filter(known))).collect()
            })
            .collect();
        let overlay = self.options.style.overlay.as_ref();
        let times: Vec<i64> = data
            .iter()
            .flat_map(|d| d.keys().copied())
            .chain(overlay.into_iter().flat_map(|o| o.periods.iter().map(|p| p.t)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let empty = overlay.is_none() && data.iter().all(|d| d.values().all(Option::is_none));
        // Hidden fields leave the drawing, the data table keeps them.
        let hidden = |name: &str| self.options.field(name, "number", "").hidden;
        let mut shown = data.clone();
        for (s, d) in self.series.iter().zip(&mut shown) {
            if hidden(&s.name) {
                d.clear();
            }
        }
        let range = self.options.style.range;
        let first = range.map(|r| r.0).or(times.first().copied());
        let last = range.map(|r| r.1).or(times.last().copied());
        let dated = first.map(|t| t.div_euclid(86_400)) != last.map(|t| t.div_euclid(86_400));
        let stat = self.kind == Kind::Stat;
        let drawn = matches!(self.kind, Kind::Line | Kind::Bar);

        let known = data.iter().flat_map(|d| d.values().copied().flatten());
        let options = &*self.options.spanned(known);
        let look = &options.look;
        let readings: Vec<(String, BTreeMap<i64, Option<f64>>)> = match look.all_values {
            true => self
                .series
                .iter()
                .zip(&data)
                .filter(|(s, _)| options.picks(s.column()))
                .flat_map(|(s, d)| {
                    d.iter().map(|(t, v)| {
                        let name = match d.len() {
                            1 => s.name.clone(),
                            _ => format!("{} {}", s.name, moment(*t, dated, &self.options.style)),
                        };
                        (name, BTreeMap::from([(*t, *v)]))
                    })
                })
                .take(look.limit.unwrap_or(ALL_VALUES).min(MAX_READINGS))
                .collect(),
            false => self
                .series
                .iter()
                .zip(&data)
                .filter(|(s, _)| !stat || options.picks(s.column()))
                .map(|(s, d)| (s.name.clone(), d.clone()))
                .collect(),
        };
        let mut stats: Vec<Stat> = readings
            .iter()
            .filter(|(name, _)| stat && !hidden(name))
            .enumerate()
            .map(|(i, (name, d))| {
                let own = options.field(name, "number", "");
                let values: Vec<Option<f64>> = d.values().copied().collect();
                let own = own.of_series(&values);
                let (value, level, words) = reading(&own, &values);
                let at = own
                    .calc_label()
                    .is_none()
                    .then(|| d.last_key_value())
                    .flatten()
                    .map(|l| *l.0);
                let known: Vec<f64> = values.iter().copied().flatten().collect();
                let change = match (known.first(), known.last()) {
                    (Some(&first), Some(&last)) if look.change && first != 0.0 => {
                        let change = (last - first) / first.abs() * 100.0;
                        let sign = if change > 0.0 { "+" } else { "" };
                        Some(format!("{sign}{}%", number(change)))
                    }
                    _ => None,
                };
                let shown = picked(&own, &values);
                let raw = shown.map(|v| v.to_string()).unwrap_or_default();
                // A mapping colour wins over the scheme, the scheme over the thresholds.
                let mapped = own.map(shown.map(|v| v.to_string()).as_deref());
                let class = match mapped.filter(|m| m.1 != Level::Plain) {
                    Some(mapped) => mapped.1.class(),
                    None => match own.by_series() {
                        true => own.paint_series(name, &values, i),
                        false => own.paint(name, shown, i),
                    }
                    .unwrap_or(level.class()),
                };
                Stat {
                    links: own.jumps(name, &raw, value.as_deref().unwrap_or_default(), &[]),
                    // Rows of a table have no times to draw a trend over.
                    trend: (look.trend && !self.series.iter().any(|s| s.name == *name && s.row_of.is_some()))
                        .then(|| sparkline(&values))
                        .flatten(),
                    change_level: change.as_deref().map_or("", |c: &str| {
                        match (look.change_colors, c.starts_with('-')) {
                            ("same", _) => class,
                            ("standard", true) | ("inverted", false) => "level-bad",
                            _ => "level-ok",
                        }
                    }),
                    change,
                    name: own.title(name),
                    no_value: own.no_value.clone(),
                    value,
                    level: class,
                    words,
                    calc: own.calc_label(),
                    t: at,
                    at: at.map(|t| format!("{} UTC", clock(t, true))).unwrap_or_default(),
                }
            })
            .collect();
        if stat {
            for (i, (name, word)) in options.texts().iter().enumerate() {
                let own = options.field(name, "string", "");
                let mapped = own.map(Some(word));
                let class = match mapped.as_ref().filter(|m| m.1 != Level::Plain) {
                    Some(mapped) => mapped.1.class(),
                    None => own.paint(name, None, i).unwrap_or_default(),
                };
                let value = mapped.map_or_else(|| word.clone(), |m| m.0);
                stats.push(Stat {
                    links: own.jumps(name, word, &value, &[]),
                    name: own.title(name),
                    no_value: None,
                    value: Some(value),
                    level: class,
                    words: String::new(),
                    calc: None,
                    t: None,
                    at: String::new(),
                    trend: None,
                    change: None,
                    change_level: "",
                });
            }
        }
        let fields: Vec<_> = self
            .series
            .iter()
            .map(|s| options.field(&s.name, "number", ""))
            .collect();
        let titles: Vec<String> = self
            .series
            .iter()
            .zip(&fields)
            .map(|(s, own)| own.title(&s.name))
            .collect();
        // A line takes the colour of its latest reading.
        let tones: Vec<&'static str> = self
            .series
            .iter()
            .zip(&data)
            .zip(&fields)
            .enumerate()
            .map(|(i, ((s, d), own))| {
                let values: Vec<Option<f64>> = d.values().copied().collect();
                own.paint_series(&s.name, &values, i).unwrap_or_default()
            })
            .collect();
        let mut table = (!stat && !times.is_empty()).then(|| Table {
            names: titles
                .iter()
                .enumerate()
                .map(|(i, title)| (i % STYLES, tones[i], title.clone()))
                .collect(),
            rows: times
                .iter()
                .enumerate()
                .map(|(row, t)| {
                    let cells = data.iter().zip(&fields).zip(&self.series).map(|((d, own), s)| {
                        let Some(v) = d.get(t).copied().flatten() else {
                            return own.missing().map(|text| (text, Vec::new()));
                        };
                        Some({
                            let text = own.number(v);
                            // Links only on the first rows, a long table would double in size.
                            let links = match row < MAX_LINKED_ROWS {
                                true => own.jumps(&s.name, &v.to_string(), &text, &[]),
                                false => Vec::new(),
                            };
                            (text, links)
                        })
                    });
                    (
                        *t,
                        name_of(*t).unwrap_or_else(|| moment(*t, dated, &self.options.style)),
                        cells.collect(),
                    )
                })
                .collect(),
        });
        if let (Some(table), Some(overlay)) = (table.as_mut(), overlay) {
            table.names.splice(0..0, PARTS.map(|part| (0, "", part.to_owned())));
            for (row, period) in table.rows.iter_mut().zip(&overlay.periods) {
                let cells = Overlay::written(period, options).map(|c| c.map(|c| (c.1, Vec::new())));
                row.2.splice(0..0, cells);
            }
        }
        let id = self
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let bar = self.kind == Kind::Bar;
        let names: Vec<&str> = titles.iter().map(String::as_str).collect();
        let mut plot = (drawn && !empty).then(|| {
            plot(
                bar,
                &shown,
                &times,
                dated,
                options,
                (&fields, &tones, &names),
                exemplars,
            )
        });
        // One series drawn as bars puts every time in its own slot.
        let bar = plot.as_ref().map_or(bar, |p| p.bar);
        if let Some(plot) = plot
            .as_mut()
            .filter(|_| !options.style.tooltip.off && !options.style.tooltip.single)
        {
            plot.hovers = hovers(
                bar,
                &names,
                &shown,
                &times,
                &self.unit,
                &fields,
                &options.style,
                plot.axis_time,
            );
            if categories.is_some() {
                for (hover, t) in plot.hovers.iter_mut().zip(&times) {
                    let values = hover.2.split_once('\n').map_or("", |p| p.1);
                    hover.2 = format!("{}\n{values}", name_of(*t).unwrap_or_default());
                }
            }
        }
        if let (Some(plot), Some(overlay)) = (plot.as_mut(), overlay)
            && !options.style.tooltip.off
            && !options.style.hide.tooltip
        {
            let tooltip = &options.style.tooltip;
            let mut series = std::mem::take(&mut plot.hovers).into_iter();
            plot.hovers = overlay
                .periods
                .iter()
                .enumerate()
                .map(|(i, period)| {
                    let mut rows: Vec<(Option<f64>, String)> = PARTS
                        .iter()
                        .zip(Overlay::written(period, options))
                        .filter_map(|(part, c)| c.map(|(v, text)| (Some(v), format!("{part}: {text}"))))
                        .collect();
                    tooltip.arrange(&mut rows);
                    let mut text = full(period.t, &options.style);
                    rows.iter().for_each(|row| {
                        let _ = write!(text, "\n{}", row.1);
                    });
                    // What the other series read at this moment follows.
                    if let Some(hover) = series.next() {
                        let others = hover.2.split_once('\n').map_or("", |p| p.1);
                        let _ = write!(text, "\n{others}");
                    }
                    let (left, right) = column(true, &times, i, None);
                    (pct(left), pct(right - left), tooltip.fit(&text))
                })
                .collect();
        }
        let turn = categories.map_or(0, |_| options.style.turn);
        if let (Some(plot), Some(all)) = (plot.as_mut(), categories) {
            for bar in &mut plot.bars {
                if let Some(color) = colors.get(bar.row) {
                    bar.tone = color;
                }
            }
            // Few enough names to stay apart on a phone, the data table has them all.
            let most = if turn == 0 { MAX_NAMES } else { 3 * MAX_NAMES };
            let most = options
                .style
                .label_spacing
                .map_or(most, |room| most.min(600 / room).max(1));
            let every = all.len().div_ceil(most).max(1);
            plot.x = (0..all.len())
                .step_by(every)
                .map(|i| Tick {
                    at: pct(place(true, &times, i, None)),
                    t: None,
                    label: shorten(
                        &all[i],
                        options.style.label_length.unwrap_or(if turn == 0 {
                            40 / all.len().div_ceil(every).max(1)
                        } else {
                            12
                        }),
                    ),
                    anchor: "middle",
                })
                .collect();
        }
        // Bars sit in equal slots rather than on a time scale, so their notes are only listed.
        if let (Some(plot), Some(&first), Some(&last)) = (plot.as_mut(), times.first(), times.last())
            && (!bar || overlay.is_some())
            && first < last
        {
            // Candles sit in equal slots, so the ends of the axis are half a step further out.
            let half = overlay.map_or(0, |_| (last - first) / (2 * (times.len() as i64 - 1)));
            // The crosshair and alert marks take the drawing for time from end to end.
            let (first, last) = plot.axis_time.map_or((first, last), |a| (a.from, a.to));
            plot.span = (overlay.is_none() && options.style.along.is_none()).then(|| format!("{first} {last}"));
            plot.events = options.style.annotations.place(events, first - half, last + half);
            plot.zones = options
                .style
                .zones
                .iter()
                .map(|zone| {
                    let ticks = plot.x.iter().filter_map(|tick| {
                        let at = chrono::DateTime::from_timestamp(tick.t?, 0)?.with_timezone(zone);
                        Some(Tick {
                            at: tick.at.clone(),
                            t: None,
                            label: at.format(if dated { "%d %b %H:%M" } else { "%H:%M" }).to_string(),
                            anchor: tick.anchor,
                        })
                    });
                    (zone.name().to_owned(), ticks.collect())
                })
                .collect();
        }
        if let Some(plot) = plot.as_mut().filter(|_| options.style.vertical && !bar) {
            plot.turn();
        }
        let style = &options.style;
        let calcs: Vec<&str> = style.legend.calcs.iter().map(String::as_str).collect();
        let legend = (drawn && !style.legend.hidden && !empty).then(|| {
            let values = |i: &usize| data[*i].values().copied().collect::<Vec<_>>();
            let mut listed: Vec<usize> = (0..data.len())
                .filter(|i| !fields[*i].hidden && !fields[*i].style.hide.legend)
                .collect();
            let left_out = style.legend.arrange(&mut listed, |i| titles[*i].clone(), values);
            Legend {
                table: style.legend.table && !calcs.is_empty(),
                right: style.legend.right,
                overflow: style.legend.overflow,
                width: style.legend.width.filter(|_| style.legend.right),
                left_out,
                calcs: calcs.iter().map(|c| options::label(c).unwrap_or("Latest")).collect(),
                items: listed
                    .into_iter()
                    .map(|i| {
                        let values = values(&i);
                        let shown = calcs.iter().map(|c| {
                            options::reduce(c, &values).map(|v| match reducers::is_count(c) {
                                true => v.to_string(),
                                false => fields[i].number(v),
                            })
                        });
                        (i % STYLES, tones[i], titles[i].clone(), shown.collect())
                    })
                    .collect(),
            }
        });
        View {
            id,
            legend,
            events: events
                .iter()
                .filter(|_| drawn)
                .map(|e| (e.from, format!("{} UTC", clock(e.from, true)), e.text.as_str(), e.level))
                .collect(),
            title: &self.title,
            unit: &self.unit,
            stat,
            categorical: categories.is_some() || self.options.style.along.is_some(),
            along: self.options.style.along.clone(),
            layout: format!(
                "{}{}{}{}",
                if look.stacked == Some(true) { " stacked" } else { "" },
                if look.centered { " centered" } else { "" },
                if look.background { " tinted" } else { "" },
                if look.plain { " plain" } else { "" },
            ),
            look,
            plot,
            stats,
            nothing: self.options.no_value.as_deref().unwrap_or("No data for this period"),
            table: table.filter(|_| !empty || self.kind == Kind::Table),
            note: options.color_note.as_deref(),
            folded: drawn,
            summary: self.summary(&data, &titles),
            dated,
            turn,
        }
        .render()
    }

    /// What a reader who cannot see the drawing needs: range, latest value and gaps per series.
    fn summary(&self, data: &[BTreeMap<i64, Option<f64>>], titles: &[String]) -> String {
        let unit = &self.unit;
        let parts: Vec<String> = self
            .series
            .iter()
            .zip(data)
            .zip(titles)
            .map(|((s, d), title)| {
                let known: Vec<f64> = d.values().flatten().copied().collect();
                if known.is_empty() {
                    return format!("{title}: no data");
                }
                let own = self.options.field(&s.name, "number", "");
                let low = own.number(known.iter().copied().fold(f64::INFINITY, f64::min));
                let high = own.number(known.iter().copied().fold(f64::NEG_INFINITY, f64::max));
                let latest = d.values().next_back().copied().flatten();
                let latest = latest.map_or("missing".into(), |v| with_unit(own.number(v), unit));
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
                    "{title}: lowest {}, highest {}, latest {latest}{gaps}",
                    with_unit(low, unit),
                    with_unit(high, unit)
                )
            })
            .collect();
        parts.join(". ")
    }
}

/// The shape of a series in a 100 by 100 box, `None` with fewer than two readings to join.
pub(super) fn sparkline(values: &[Option<f64>]) -> Option<(String, String)> {
    let known = || values.iter().copied().flatten();
    let low = known().fold(f64::INFINITY, f64::min);
    let high = known().fold(f64::NEG_INFINITY, f64::max);
    let span = if high > low { high - low } else { 1.0 };
    let (mut line, mut filled) = (String::new(), String::new());
    let mut run: Vec<(f64, f64)> = Vec::new();
    for (i, value) in values.iter().copied().chain([None]).enumerate() {
        if let Some(v) = value {
            let x = i as f64 / (values.len().max(2) - 1) as f64 * 100.0;
            run.push((x, 95.0 - (v - low) / span * 90.0));
            continue;
        }
        if run.len() > 1 {
            let _ = write!(line, "M{:.1} {:.1}", run[0].0, run[0].1);
            trace(&mut line, &run, Interpolation::Linear);
            let base: Vec<(f64, f64)> = run.iter().map(|p| (p.0, 100.0)).collect();
            filled.push_str(&area(&run, &base, Interpolation::Linear));
        }
        run.clear();
    }
    (!line.is_empty()).then_some((line, filled))
}

fn shorten(name: &str, most: usize) -> String {
    let most = most.max(4);
    if name.chars().count() <= most {
        return name.into();
    }
    let start: String = name.chars().take(most - 2).collect();
    format!("{start}..")
}

/// A unit the caller gave apart from the options follows its number.
fn with_unit(value: String, unit: &str) -> String {
    match unit {
        "" => value,
        _ => format!("{value} {unit}"),
    }
}

/// Where each time sits, in percent from the left. Bars sit in equal slots, lines are placed by time.
/// A time axis that covers a chosen range rather than the data alone.
#[derive(Clone, Copy)]
struct Axis {
    from: i64,
    to: i64,
    /// The shortest time between two points, the room of one bar.
    step: i64,
}

impl Axis {
    fn of(range: (i64, i64), times: &[i64], bar: bool) -> Option<Self> {
        let (first, last) = (*times.first()?, *times.last()?);
        let (from, to) = (range.0.min(first), range.1.max(last));
        let between = times.windows(2).map(|w| w[1] - w[0]).min();
        let step = between.unwrap_or((to - from) / 20).max(1);
        // Half a bar of room keeps the outer bars inside.
        let room = if bar { step / 2 } else { 0 };
        (to > from).then_some(Self {
            from: from - room,
            to: to + room,
            step,
        })
    }

    fn at(self, t: i64) -> f64 {
        (t - self.from) as f64 / (self.to - self.from) as f64 * 100.0
    }
}

fn place(bar: bool, times: &[i64], i: usize, axis: Option<Axis>) -> f64 {
    if let Some(axis) = axis {
        return axis.at(times[i]);
    }
    let (first, last) = (times[0], times[times.len() - 1]);
    if bar {
        (i as f64 + 0.5) / times.len() as f64 * 100.0
    } else if first == last {
        50.0
    } else {
        (times[i] - first) as f64 / (last - first) as f64 * 100.0
    }
}

/// The stretch of the plot that belongs to one time: half way to each neighbour.
fn column(bar: bool, times: &[i64], i: usize, axis: Option<Axis>) -> (f64, f64) {
    let slots = times.len() as f64;
    let here = place(bar, times, i, axis);
    if let Some(axis) = axis.filter(|_| bar) {
        let half = axis.step as f64 / (axis.to - axis.from) as f64 * 50.0;
        return (here - half, here + half);
    }
    if bar && axis.is_none() {
        return (i as f64 / slots * 100.0, (i as f64 + 1.0) / slots * 100.0);
    }
    let left = if i == 0 {
        here
    } else {
        (place(bar, times, i - 1, axis) + here) / 2.0
    };
    let right = if i + 1 == times.len() {
        here
    } else {
        (here + place(bar, times, i + 1, axis)) / 2.0
    };
    (left, right)
}

/// What a pointer resting on a moment reads. Without script the whole column answers.
fn hovers(
    bar: bool,
    names: &[&str],
    data: &[BTreeMap<i64, Option<f64>>],
    times: &[i64],
    unit: &str,
    fields: &[std::borrow::Cow<'_, Options>],
    style: &Style,
    axis: Option<Axis>,
) -> Vec<(String, String, String)> {
    let tooltip = &style.tooltip;
    times
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mut rows: Vec<(Option<f64>, String)> = names
                .iter()
                .zip(data)
                .zip(fields)
                .filter(|((_, d), own)| !d.is_empty() && !own.style.hide.tooltip)
                .map(|((name, series), own)| {
                    let value = series.get(t).copied().flatten();
                    let written = value.map_or("No data".into(), |v| with_unit(own.number(v), unit));
                    (value, format!("{name}: {written}"))
                })
                .collect();
            tooltip.arrange(&mut rows);
            let mut text = full(*t, style);
            for (_, row) in rows {
                let _ = write!(text, "\n{row}");
            }
            let (left, right) = column(bar, times, i, axis);
            (pct(left), pct((right - left).max(0.5)), tooltip.fit(&text))
        })
        .collect()
}

/// (base, top) of every value once the series are piled on each other.
fn stacked(data: &[BTreeMap<i64, Option<f64>>], stack: Stack) -> Vec<BTreeMap<i64, Option<(f64, f64)>>> {
    let mut totals: BTreeMap<i64, f64> = BTreeMap::new();
    for series in data {
        for (t, v) in series {
            *totals.entry(*t).or_default() += v.map_or(0.0, f64::abs);
        }
    }
    // Positive and negative values pile up on their own side of zero.
    let mut above: BTreeMap<i64, f64> = BTreeMap::new();
    let mut below: BTreeMap<i64, f64> = BTreeMap::new();
    data.iter()
        .map(|series| {
            series
                .iter()
                .map(|(t, v)| {
                    let spot = v.map(|v| {
                        let v = match stack {
                            Stack::Percent if totals[t] > 0.0 => v / totals[t] * 100.0,
                            Stack::Percent => 0.0,
                            _ => v,
                        };
                        if stack == Stack::None {
                            return (0.0, v);
                        }
                        let side = if v < 0.0 { &mut below } else { &mut above };
                        let base = side.entry(*t).or_default();
                        let from = *base;
                        *base += v;
                        (from, *base)
                    });
                    (*t, spot)
                })
                .collect()
        })
        .collect()
}

/// Draws on from the first point through the others, in the 0 to 1000 box of the plot.
fn trace(path: &mut String, points: &[(f64, f64)], interpolation: Interpolation) {
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let _ = match interpolation {
            Interpolation::Linear => write!(path, "L{x1:.1} {y1:.1}"),
            // Control points level with their ends, so a curve never passes a reading.
            Interpolation::Smooth => {
                let middle = (x0 + x1) / 2.0;
                write!(path, "C{middle:.1} {y0:.1} {middle:.1} {y1:.1} {x1:.1} {y1:.1}")
            }
            Interpolation::StepBefore => write!(path, "L{x0:.1} {y1:.1}L{x1:.1} {y1:.1}"),
            Interpolation::StepAfter => write!(path, "L{x1:.1} {y0:.1}L{x1:.1} {y1:.1}"),
        };
    }
}

/// The area between a run of values and what lies under it.
fn area(top: &[(f64, f64)], base: &[(f64, f64)], interpolation: Interpolation) -> String {
    let mut path = format!("M{:.1} {:.1}", top[0].0, top[0].1);
    trace(&mut path, top, interpolation);
    let back: Vec<(f64, f64)> = base.iter().rev().copied().collect();
    let _ = write!(path, "L{:.1} {:.1}", back[0].0, back[0].1);
    // A step read backwards turns the other way round.
    let reversed = match interpolation {
        Interpolation::StepBefore => Interpolation::StepAfter,
        Interpolation::StepAfter => Interpolation::StepBefore,
        other => other,
    };
    trace(&mut path, &back, reversed);
    path.push('Z');
    path
}

/// A value as a distance on the axis.
pub(super) fn warp(scale: Scale, v: f64) -> f64 {
    match scale {
        Scale::Linear => v,
        Scale::Log(base) => v.log(base),
        Scale::SymLog(base, linear) => v.signum() * (1.0 + v.abs() / linear).log(base),
    }
}

pub(super) fn unwarp(scale: Scale, v: f64) -> f64 {
    match scale {
        Scale::Linear => v,
        Scale::Log(base) => base.powf(v),
        Scale::SymLog(base, linear) => v.signum() * linear * (base.powf(v.abs()) - 1.0),
    }
}

/// The values the axis runs over, and its tick marks.
fn axis(
    bar: bool,
    spots: impl Iterator<Item = f64>,
    limits: &[(f64, Level)],
    options: &Options,
) -> (f64, f64, Vec<f64>) {
    let style = &options.style;
    let scale = style.scale;
    // A logarithm has no place for zero or less.
    let drawable = |v: &f64| v.abs() < LIMIT && (!matches!(scale, Scale::Log(_)) || *v > 0.0);
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let extra = limits
        .iter()
        .map(|l| l.0)
        .chain(style.axis.soft_min)
        .chain(style.axis.soft_max);
    for v in spots.chain(extra).filter(drawable) {
        (low, high) = (low.min(v), high.max(v));
    }
    if bar && !matches!(scale, Scale::Log(_)) {
        (low, high) = (low.min(0.0), high.max(0.0));
    }
    let (min, max) = (options.min.filter(drawable), options.max.filter(drawable));
    (low, high) = (min.unwrap_or(low), max.unwrap_or(high));
    if !low.is_finite() || !high.is_finite() {
        (low, high) = if matches!(scale, Scale::Log(_)) {
            (1.0, 10.0)
        } else {
            (0.0, 1.0)
        };
    }
    if style.axis.centered_zero && scale == Scale::Linear {
        let reach = low.abs().max(high.abs());
        (low, high) = (-reach, reach);
    }
    if high - low <= high.abs().max(low.abs()) * 1e-9 {
        let pad = if high == 0.0 { 1.0 } else { high.abs() * 0.1 };
        (low, high) = (if bar { low.min(high - pad) } else { low - pad }, high + pad);
        if !drawable(&low) {
            low = high / 10.0;
        }
    }
    let (from, to) = (warp(scale, low), warp(scale, high));
    if scale != Scale::Linear {
        // Ticks on whole powers, widely spaced when there are many.
        let (from, to) = (from.floor(), to.ceil().max(from.floor() + 1.0));
        let every = ((to - from) / 8.0).ceil().max(1.0) as usize;
        let ticks = (0..=(to - from) as usize)
            .step_by(every)
            .map(|n| unwarp(scale, from + n as f64))
            .collect();
        return (unwarp(scale, from), unwarp(scale, to), ticks);
    }
    let step = nice((high - low) / TICK_GAPS);
    let low = min.unwrap_or((low / step).floor() * step);
    let high = max.unwrap_or((high / step).ceil() * step);
    let start = (low / step).ceil() * step;
    let count = ((high - start) / step + 1e-6).floor() as usize;
    let ticks = (0..=count.min(20)).map(|n| start + step * n as f64).collect();
    (low, high, ticks)
}

/// The scale of one side of the plot: its bounds, ticks and the way from a value to a height.
struct Side {
    low: f64,
    high: f64,
    ticks: Vec<f64>,
    scale: Scale,
}

impl Side {
    fn new(bar: bool, spots: &[BTreeMap<i64, Option<(f64, f64)>>], limits: &[(f64, Level)], options: &Options) -> Self {
        let stacked = options.style.stack != Stack::None;
        let ends = spots
            .iter()
            .flat_map(|d| d.values().flatten())
            .flat_map(|(base, top)| [Some(*top), stacked.then_some(*base)])
            .flatten();
        let (low, high, ticks) = axis(bar, ends, limits, options);
        Self {
            low,
            high,
            ticks,
            scale: options.style.scale,
        }
    }

    /// Percent from the top of the plot.
    fn y(&self, v: f64) -> f64 {
        let v = if matches!(self.scale, Scale::Log(_)) {
            v.max(self.low)
        } else {
            v
        };
        let (bottom, top) = (warp(self.scale, self.low), warp(self.scale, self.high));
        (top - warp(self.scale, v)) / (top - bottom) * 100.0
    }

    fn labels(&self, options: &Options, anchor: &'static str) -> Vec<Tick> {
        let step = self.ticks.windows(2).map(|w| w[1] - w[0]).next().unwrap_or(1.0);
        self.ticks
            .iter()
            .map(|&v| Tick {
                at: pct(self.y(v)),
                t: None,
                label: match self.scale {
                    _ if !matches!(options.unit.as_str(), "" | "none") => options.number(v),
                    Scale::Linear => tick(v, step),
                    _ => tick(v, v.abs().max(1e-9)),
                },
                anchor,
            })
            .collect()
    }
}

/// Width of an axis that holds these labels, at least the one most graphs share, so that stacked
/// graphs line up. The letters of the axis are all 0.6 em wide.
pub(super) fn gutter<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let longest = labels.map(|label| label.chars().count()).max().unwrap_or(0);
    format!("{:.2}em", (longest as f64 * 0.61).clamp(4.34, 14.0))
}

impl Plot {
    fn gutter(&self, ticks: &[Tick]) -> String {
        gutter(ticks.iter().map(|t| t.label.as_str()))
    }
}

fn plot(
    bar: bool,
    data: &[BTreeMap<i64, Option<f64>>],
    times: &[i64],
    dated: bool,
    options: &Options,
    (fields, tones, names): (&[std::borrow::Cow<'_, Options>], &[&'static str], &[&str]),
    exemplars: &[Exemplar],
) -> Plot {
    let style = &options.style;
    let own = |s: usize| fields.get(s).map_or(options, |f| &**f);
    let is_bar = |s: usize| bar || own(s).style.draw == Draw::Bars;
    // Series that ask for the right axis get their own scale, unless all of them sit there.
    let mut second: Vec<bool> = (0..data.len())
        .map(|s| !style.axis.right && own(s).style.axis.right && !data[s].is_empty())
        .collect();
    if (0..data.len()).all(|s| second[s] || data[s].is_empty()) {
        second.fill(false);
    }
    let bar = (0..data.len()).any(is_bar) || bar || style.draw == Draw::Bars;
    let side = |wanted: bool| -> Vec<BTreeMap<i64, Option<f64>>> {
        data.iter()
            .zip(&second)
            .map(|(d, on)| if *on == wanted { d.clone() } else { BTreeMap::new() })
            .collect()
    };
    let overlay = style.overlay.as_ref();
    let axis = style
        .range
        .filter(|_| overlay.is_none() && style.along.is_none())
        .and_then(|range| Axis::of(range, times, bar));
    // Candles give every time a slot of its own, the other series keep their shape.
    let slotted = axis.is_none() && (bar || overlay.is_some());
    // Each stacking group piles up on its own.
    let grouped = |wanted: bool| {
        let all = side(wanted);
        let mut out = vec![BTreeMap::new(); all.len()];
        let mut groups: Vec<&str> = (0..all.len()).map(|s| own(s).style.stack_group.as_str()).collect();
        groups.sort_unstable();
        groups.dedup();
        for group in groups {
            let members: Vec<_> = all
                .iter()
                .enumerate()
                .map(|(s, d)| {
                    if own(s).style.stack_group == group {
                        d.clone()
                    } else {
                        BTreeMap::new()
                    }
                })
                .collect();
            for (s, piled) in stacked(&members, style.stack).into_iter().enumerate() {
                if own(s).style.stack_group == group {
                    out[s] = piled;
                }
            }
        }
        out
    };
    let mut spots = grouped(false);
    let right = grouped(true);
    let right_options = second.iter().position(|on| *on).map(own);
    let limits: Vec<(f64, Level)> = options
        .steps
        .iter()
        .filter(|_| options.lines || style.threshold_area || fields.iter().any(|f| f.style.graded))
        .filter_map(|s| Some((options.bound(s).filter(|v| v.abs() < LIMIT)?, s.level)))
        .collect();
    let reach: Vec<(f64, Level)> = overlay
        .iter()
        .flat_map(|o| o.reach())
        .map(|v| (v, Level::Plain))
        .chain(limits.iter().copied())
        .collect();
    let left = Side::new(bar, &spots, &reach, options);
    let other = right_options.map(|o| Side::new(bar, &right, &[], o));
    let (low, high) = (left.low, left.high);
    for (mine, theirs) in spots.iter_mut().zip(right) {
        mine.extend(theirs);
    }
    let y = |v: f64| left.y(v);
    let inside = |v: f64| (-0.01..=100.01).contains(&v);

    let slots = match axis.filter(|_| bar) {
        Some(a) => (a.to - a.from) as f64 / a.step as f64,
        None => times.len() as f64,
    };
    let x = |i: usize| place(slotted, times, i, axis);
    let mut plot = Plot {
        axis_time: axis,
        span: None,
        bar,
        axis: !style.axis.hidden,
        right: style.axis.right,
        label: style.axis.label.clone(),
        grid: style.axis.grid != Some(false),
        border: style.axis.border,
        axis_width: style.axis.width,
        axis_tone: match (style.axis.colored, tones.first()) {
            (true, Some(tone)) => format!(" colored s0 {tone}"),
            _ => String::new(),
        },
        clip: options.min.is_some() || options.max.is_some(),
        fill: (style.fill > 0).then(|| format!("{:.2}", f64::from(style.fill) / 100.0)),
        radius: (options.style.bar_radius * 16.0).round() as u32,
        outline: style.width.filter(|w| *w > 0.0),
        shine: style.fade,
        value_px: style.value_px,
        highlight: options.style.full_highlight,
        scale: format!("{:.2}", style.point_size.map_or(1.0, |s| s / MARK_SIZE)),
        keys: !style.no_keys,
        ..Plot::default()
    };
    let ends = axis.map(|a| (a.from, a.to));
    let ends = ends.or_else(|| Some((*times.first()?, *times.last()?)));
    if let (false, Some((first, last))) = (bar, ends)
        && first < last
        && matches!(options.style.draw, Draw::Line | Draw::Points)
    {
        plot.exemplars = exemplars
            .iter()
            .filter(|e| (first..=last).contains(&e.at) && inside(y(e.value)))
            .map(|e| {
                let x = (e.at - first) as f64 / (last - first) as f64 * 100.0;
                (pct(x), pct(y(e.value)), e.text.clone(), e.link.clone())
            })
            .collect();
    }
    if options.lines {
        plot.limits = limits
            .iter()
            .filter(|l| inside(y(l.0)))
            .map(|&(v, level)| (pct(y(v)), level.class(), options.number(v)))
            .collect();
    }
    if style.threshold_area {
        for (i, &(from, level)) in limits.iter().enumerate() {
            let to = limits.get(i + 1).map_or(high, |l| l.0);
            let (upper, lower) = (y(to).clamp(0.0, 100.0), y(from).clamp(0.0, 100.0));
            if level != Level::Plain && lower > upper {
                plot.bands.push((pct(upper), pct(lower - upper), level.class()));
            }
        }
    }
    if let Some(overlay) = overlay.filter(|_| !style.hide.viz) {
        (plot.candles, plot.wicks) = overlay.shapes(y);
    }
    plot.y = left.labels(options, if style.axis.right { "start" } else { "end" });
    if let (Some(other), Some(options)) = (&other, right_options) {
        plot.y2 = other.labels(options, "start");
        plot.clip |= options.min.is_some() || options.max.is_some();
    }
    plot.stops = options
        .steps
        .iter()
        .map(|step| {
            let at = options.bound(step).map_or(0.0, |v| (100.0 - y(v)).clamp(0.0, 100.0));
            (pct(at), step.level.class())
        })
        .collect();
    let mut marked = vec![(0, "start"), (times.len() / 2, "middle"), (times.len() - 1, "end")];
    marked.dedup_by_key(|t| t.0);
    if marked.len() == 1 || slotted {
        marked.iter_mut().for_each(|t| t.1 = "middle");
    }
    // A chosen range is labelled at its ends and middle, data or none.
    let marked: Vec<(f64, i64, &str)> = match axis {
        Some(a) => [
            (a.from, "start"),
            (a.from + (a.to - a.from) / 2, "middle"),
            (a.to, "end"),
        ]
        .map(|(t, anchor)| (a.at(t), t, anchor))
        .into(),
        None => marked.into_iter().map(|(i, anchor)| (x(i), times[i], anchor)).collect(),
    };
    for (at, t, anchor) in marked {
        plot.x.push(Tick {
            at: pct(at),
            t: style.along.is_none().then_some(t),
            label: moment(t, dated, style),
            anchor,
        });
    }
    for (i, t) in times.iter().enumerate() {
        if overlay.is_none() && data.iter().all(|d| d.get(t).copied().flatten().is_none()) {
            let (left, right) = column(bar, times, i, axis);
            plot.gaps.push((pct(left), pct(right - left)));
        }
    }
    // Piled bars share one slot, side by side ones split it.
    let barred: Vec<usize> = (0..data.len()).filter(|s| is_bar(*s)).collect();
    let beside = if style.stack == Stack::None {
        barred.len().max(1)
    } else {
        1
    };
    let group = 100.0 * style.group_width;
    // Pixels are taken as those of a panel 600 wide.
    let widest = style.bar_max_width.map_or(f64::INFINITY, |w| w / 6.0);
    let width = (group / slots / beside as f64).min(widest);
    let spots_of = &spots;
    for (s, series) in spots.iter().enumerate() {
        let (scale, log_low) = match &other {
            Some(other) if second[s] => (other, other.low),
            _ => (&left, low),
        };
        let y = |v: f64| scale.y(v);
        let zero = y(if matches!(scale.scale, Scale::Log(_)) {
            log_low
        } else {
            0.0
        })
        .clamp(0.0, 100.0);
        let unit = own(s);
        let st = &unit.style;
        let kind = s % STYLES;
        let tone = tones.get(s).copied().unwrap_or_default();
        if is_bar(s) {
            for (i, t) in times.iter().enumerate() {
                let Some((base, value)) = series.get(t).copied().flatten() else {
                    continue;
                };
                let from = if style.stack == Stack::None {
                    zero
                } else {
                    y(base).clamp(0.0, 100.0)
                };
                let to = y(value).clamp(0.0, 100.0);
                let offset = match beside {
                    1 => 0,
                    _ => barred.iter().position(|b| *b == s).unwrap_or_default(),
                };
                let middle = x(i) + st.bar_alignment * group / 2.0 / slots;
                let left = middle - group / 2.0 / slots + width * offset as f64;
                let inset = width * (1.0 - style.bar_width) / 2.0;
                plot.bars.push(Bar {
                    row: i,
                    style: kind,
                    tone,
                    x: pct(left + inset),
                    y: pct(from.min(to)),
                    width: pct(width * style.bar_width),
                    height: pct((from - to).abs()),
                    label: options
                        .look
                        .show_values
                        .unwrap_or(times.len() * data.len() <= 12)
                        .then(|| {
                            let value = data[s].get(t).copied().flatten().unwrap_or_default();
                            (unit.number(value), pct(left + width / 2.0))
                        }),
                });
            }
            continue;
        }
        // Runs of values without a hole, as (place, top, base) in percent.
        let mut runs: Vec<Vec<(f64, f64, f64)>> = vec![Vec::new()];
        let mut before: Option<i64> = None;
        for (t, spot) in series {
            if let (Some(ms), Some(before)) = (st.insert_nulls, before)
                && (t - before).saturating_mul(1000) > ms
            {
                runs.push(Vec::new());
            }
            before = Some(*t);
            let i = times.binary_search(t).unwrap_or_default();
            let drawable = spot.filter(|s| !matches!(scale.scale, Scale::Log(_)) || s.1 > 0.0);
            match drawable {
                Some((base, value)) => {
                    let under = if style.stack == Stack::None { zero } else { y(base) };
                    if let Some(run) = runs.last_mut() {
                        run.push((x(i), y(value), under));
                    }
                }
                None if !st.span_gaps => runs.push(Vec::new()),
                None => {}
            }
        }
        let mut path = String::new();
        if options.style.tooltip.single && !options.style.tooltip.off && !unit.style.hide.tooltip {
            let name = names.get(s).copied().unwrap_or_default();
            for (t, spot) in series {
                let i = times.binary_search(t).unwrap_or_default();
                let value = data[s].get(t).copied().flatten();
                let zero = options.style.tooltip.hide_zeros && value == Some(0.0);
                if let (Some((_, top)), Some(value), false) = (spot, value, zero) {
                    let text = format!("{}\n{name}: {}", full(*t, &options.style), unit.number(value));
                    plot.spots
                        .push((pct(x(i)), pct(y(*top)), options.style.tooltip.fit(&text)));
                }
            }
        }
        for run in runs.iter().filter(|r| !r.is_empty()) {
            let line: Vec<(f64, f64)> = run.iter().map(|p| (p.0 * 10.0, p.1 * 10.0)).collect();
            if st.draw != Draw::Points {
                let _ = write!(path, "M{:.1} {:.1}", line[0].0, line[0].1);
                trace(&mut path, &line, st.interpolation);
                if st.fill > 0 && line.len() > 1 {
                    // Down to another series when the panel names one, else to the base line.
                    let other = (0..data.len()).find(|o| *o != s && names.get(*o) == Some(&st.fill_below_to.as_str()));
                    let base: Vec<(f64, f64)> = run
                        .iter()
                        .zip(line.iter())
                        .map(|(p, at)| {
                            let below = other.and_then(|o| {
                                let t = times.iter().enumerate().find(|(i, _)| (x(*i) - p.0).abs() < 1e-9)?.1;
                                spots_of[o].get(t).copied().flatten()
                            });
                            (at.0, below.map_or(p.2, |b| y(b.1)) * 10.0)
                        })
                        .collect();
                    plot.areas.push(Path {
                        style: kind,
                        tone: st.fill_color.unwrap_or(tone),
                        d: area(&line, &base, st.interpolation),
                        width: None,
                        dash: None,
                        fill: Some(format!("{:.2}", f64::from(st.fill) / 100.0)),
                        fade: st.fade,
                        graded: st.graded,
                    });
                }
            }
            // A lone point has no line segment, so without a marker it would vanish.
            let marked = match st.points {
                _ if st.draw == Draw::Points || run.len() == 1 => true,
                Some(wanted) => wanted,
                None => series.len() <= MAX_MARKED,
            };
            for &(px, py, _) in run.iter().filter(|p| marked && inside(p.1)) {
                plot.marks.push(Mark {
                    style: kind,
                    shape: st.point_symbol.unwrap_or(kind),
                    tone: st.point_color.unwrap_or(tone),
                    x: pct(px),
                    y: pct(py),
                });
            }
        }
        if st.point_values {
            for (px, py, _) in runs.iter().flatten().filter(|p| inside(p.1)) {
                let i = times.iter().enumerate().find(|(i, _)| (x(*i) - px).abs() < 1e-9);
                if let Some(value) = i.and_then(|(_, t)| data[s].get(t).copied().flatten()) {
                    plot.values.push((pct(*px), pct(*py), unit.number(value)));
                }
            }
        }
        if !path.is_empty() {
            plot.lines.push(Path {
                style: kind,
                tone: st.line_color.unwrap_or(tone),
                d: path,
                width: st.width,
                dash: st.dash.clone(),
                fill: None,
                fade: false,
                graded: st.graded,
            });
        }
    }
    plot
}

fn pct(v: f64) -> String {
    format!("{v:.2}%")
}

/// The smallest of 1, 2 or 5 times a power of ten that is at least `raw`.
pub(super) fn nice(raw: f64) -> f64 {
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

/// The number a stat shows: the latest reading stands even when it is missing, unless the panel
/// asks otherwise.
fn picked(options: &Options, values: &[Option<f64>]) -> Option<f64> {
    match options.calc_label() {
        None if !options.named_calc() => values.last().copied().flatten(),
        _ => options.reduce(values),
    }
}

/// What a stat shows for a series: the text, how urgent it is and the threshold in words.
pub fn reading(options: &Options, values: &[Option<f64>]) -> (Option<String>, Level, String) {
    let value = picked(options, values);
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
    use serde_json::json;

    use super::*;

    /// 2026-12-24 00:00:00 UTC.
    const T0: i64 = 1_798_070_400;

    #[test]
    fn the_time_axis_covers_the_chosen_range_when_data_starts_late() {
        let mut late = chart(Kind::Line, &[Some(1.0), Some(2.0), Some(3.0)]);
        late.options.style.range = Some((T0 - 480, T0 + 120));
        let html = late.render().unwrap();
        // The first of three minutes of data stands after eight of ten minutes.
        assert!(html.contains("M800.0 ") && !html.contains("M0.0 "), "{html}");
        assert!(
            html.contains(&format!("data-span=\"{} {}\"", T0 - 480, T0 + 120)),
            "{html}"
        );
        assert!(html.contains(&format!("data-t=\"{}\"", T0 - 480)), "{html}");
        // Bars keep the width of one step and stand where their time is.
        late.kind = Kind::Bar;
        let html = late.render().unwrap();
        assert!(
            html.contains(&format!("data-span=\"{} {}\"", T0 - 510, T0 + 150)),
            "{html}"
        );
    }

    fn chart(kind: Kind, values: &[Option<f64>]) -> Chart {
        Chart {
            id: "c1".into(),
            title: "Response time".into(),
            unit: "ms".into(),
            kind,
            options: Options::default(),
            series: vec![Series {
                row_of: None,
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
    fn a_series_override_takes_its_own_drawing_and_right_axis() {
        let mut c = chart(Kind::Line, &[Some(1.0), Some(2.0)]);
        c.series.push(Series {
            row_of: None,
            name: "errors".into(),
            points: vec![(T0, Some(500.0)), (T0 + 60, Some(900.0))],
        });
        c.options = Options::read(&json!({ "fieldConfig": {
            "defaults": { "custom": { "fillOpacity": 20, "gradientMode": "opacity" } },
            "overrides": [{ "matcher": { "id": "byName", "options": "errors" }, "properties": [
                { "id": "custom.axisPlacement", "value": "right" }, { "id": "custom.drawStyle", "value": "bars" },
                { "id": "custom.barAlignment", "value": 1 }] }] } }));
        let html = c.render().unwrap();
        for part in ["y-axis second", ">900<", "bar s1", "linearGradient", "url(#c1-f0)"] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        // Only the key of the legend, no line is drawn.
        assert_eq!(html.matches("line s1").count(), 1, "{html}");
    }

    #[test]
    fn series_take_scheme_names_and_links() {
        let mut c = chart(Kind::Line, &[Some(1.0), Some(2.0)]);
        c.options = Options::read(&json!({ "fieldConfig": { "defaults": {
            "color": { "mode": "fixed", "fixedColor": "red" }, "displayName": "${__series.name} latency",
            "links": [{ "title": "Trace", "url": "https://x.test/?at=${__value.raw}" }] } } }));
        let html = c.render().unwrap();
        for part in ["line s0 level-bad", "api latency", "href=\"https://x.test/?at=2\""] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        c.kind = Kind::Stat;
        let html = c.render().unwrap();
        for part in ["level-bad", "api latency", ">Trace</a>"] {
            assert!(html.contains(part), "missing {part} in {html}");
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
    fn a_hidden_field_stays_in_the_data_table_only() {
        let hide = json!({ "matcher": { "id": "byName", "options": "web" },
            "properties": [{ "id": "custom.hideFrom.viz", "value": true }] });
        for kind in [Kind::Line, Kind::Bar, Kind::Stat] {
            let mut c = chart(kind, &[Some(1.0), Some(2.0)]);
            c.series.push(Series {
                row_of: None,
                name: "web".into(),
                points: vec![(T0, Some(7000.0)), (T0 + 60, Some(8000.0))],
            });
            c.options = Options::read(&json!({ "fieldConfig": { "overrides": [hide] } }));
            let html = c.render().unwrap();
            assert!(!html.contains("web: 7000") && !html.contains("8000</strong>"), "{html}");
            assert!(!html.contains(">8000</text>"), "the scale ignores it: {html}");
            assert_eq!(html.contains("8000</td>"), kind != Kind::Stat, "{html}");
        }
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
        c.options = Options::read(&json!({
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
        c.options = Options::read(&json!({ "fieldConfig": { "defaults": {
            "custom": { "thresholdsStyle": { "mode": "line" } },
            "thresholds": { "steps": [{ "color": "green", "value": null }, { "color": "red", "value": 50 }] } } } }));
        let html = c.render().unwrap();
        assert!(
            html.contains("class=\"threshold level-bad\"") && html.contains("Threshold 50"),
            "{html}"
        );
    }

    fn styled(kind: Kind, custom: serde_json::Value, options: serde_json::Value) -> String {
        let mut c = chart(kind, &[Some(10.0), Some(30.0), None, Some(20.0)]);
        c.series.push(Series {
            row_of: None,
            name: "web".into(),
            points: (0..4).map(|i| (T0 + 60 * i, Some(30.0))).collect(),
        });
        c.options = Options::read(&json!({
            "fieldConfig": { "defaults": { "custom": custom } },
            "options": options,
        }));
        let html = c.render().unwrap();
        assert!(!html.contains("style=") && !html.contains("NaN"), "{html}");
        html
    }

    fn paths(html: &str, class: &str) -> Vec<String> {
        html.split(&format!("<path class=\"{class}"))
            .skip(1)
            .map(|p| p.split(" d=\"").nth(1).unwrap().split('"').next().unwrap().into())
            .collect()
    }

    #[test]
    fn stacked_series_pile_up_and_percent_fills_the_plot() {
        let html = styled(
            Kind::Line,
            json!({ "stacking": { "mode": "normal" }, "fillOpacity": 20 }),
            json!({}),
        );
        assert!(html.contains("fill-opacity=\"0.20\""), "{html}");
        // 30 on 30 reaches 60, the top of the axis.
        assert!(html.contains(">60</text>"), "{html}");
        // The table keeps the readings as they are.
        assert!(!html.contains(">60</td>"));
        let html = styled(Kind::Bar, json!({ "stacking": { "mode": "percent" } }), json!({}));
        assert!(html.contains(">100</text>"), "{html}");
        assert_eq!(html.matches("<rect class=\"bar ").count(), 7);
    }

    #[test]
    fn lines_bend_step_and_bridge_as_asked() {
        let html = styled(
            Kind::Line,
            json!({ "lineInterpolation": "smooth", "spanNulls": true }),
            json!({}),
        );
        let first = &paths(&html, "line s0")[0];
        assert!(first.contains('C') && first.matches('M').count() == 1, "{first}");
        let html = styled(
            Kind::Line,
            json!({ "lineInterpolation": "stepAfter", "lineWidth": 4, "lineStyle": { "fill": "dot" } }),
            json!({}),
        );
        assert!(html.contains("stroke-width=\"4\"") && html.contains("stroke-dasharray=\"2 6\""));
        assert!(paths(&html, "line s1")[0].starts_with("M0.0 "));
        assert_eq!(paths(&html, "line s0")[0].matches('L').count(), 2);
    }

    #[test]
    fn points_and_bars_are_draw_styles_of_a_time_series() {
        let html = styled(Kind::Line, json!({ "drawStyle": "points", "pointSize": 14 }), json!({}));
        assert!(!html.contains("<path class=\"line s0\" vector"), "{html}");
        assert_eq!(html.matches("transform=\"scale(2.00)\"").count(), 7);
        let html = styled(Kind::Line, json!({ "drawStyle": "bars" }), json!({}));
        assert_eq!(html.matches("<rect class=\"bar ").count(), 7);
        let html = styled(Kind::Line, json!({ "showPoints": "never" }), json!({}));
        // Only the reading that no line reaches keeps its mark.
        assert_eq!(html.matches("<svg class=\"mark ").count(), 1, "{html}");
    }

    #[test]
    fn axis_takes_scales_bounds_and_a_side() {
        let html = styled(
            Kind::Line,
            json!({ "scaleDistribution": { "type": "log", "log": 10 } }),
            json!({}),
        );
        assert!(html.contains(">10</text>") && html.contains(">100</text>"), "{html}");
        let html = styled(
            Kind::Line,
            json!({ "axisSoftMax": 400, "axisPlacement": "right", "axisLabel": "<Load>" }),
            json!({}),
        );
        assert!(html.contains(">400</text>") && html.contains("plot right"), "{html}");
        assert!(
            html.contains("&#60;Load&#62;") || html.contains("&lt;Load&gt;"),
            "{html}"
        );
        let html = styled(
            Kind::Line,
            json!({ "axisPlacement": "hidden", "axisCenteredZero": true }),
            json!({}),
        );
        assert!(html.contains("plot bare") && !html.contains("class=\"y-axis\""));
        let mut c = chart(Kind::Line, &[Some(10.0), Some(900.0)]);
        c.options = Options::read(&json!({ "fieldConfig": { "defaults": { "min": 0, "max": 100 } } }));
        let html = c.render().unwrap();
        assert!(
            html.contains(">100</text>") && html.contains("overflow=\"hidden\""),
            "{html}"
        );
        assert!(!html.contains(">1000</text>"));
    }

    #[test]
    fn legend_lists_values_or_hides() {
        let html = styled(Kind::Line, json!({}), json!({ "legend": { "calcs": ["max", "mean"] } }));
        assert!(
            html.contains("Highest 30</span>") && html.contains("Mean 20</span>"),
            "{html}"
        );
        let html = styled(
            Kind::Line,
            json!({}),
            json!({ "legend": { "displayMode": "table", "placement": "right", "calcs": ["sum"] } }),
        );
        assert!(html.contains("legend-table") && html.contains("<th scope=\"col\">Sum</th>"));
        assert!(
            html.contains("zchart legend-right") && html.contains("<td>60</td>"),
            "{html}"
        );
        let html = styled(Kind::Line, json!({}), json!({ "legend": { "showLegend": false } }));
        assert!(!html.contains("class=\"legend\""));
    }

    #[test]
    fn legend_values_use_tabular_numerals() {
        let css = include_str!("../../static/app.css");
        // The list legend, and the table legend which sits in a `.scroll` box.
        for selector in ["\n.legend {", "\n.scroll table {"] {
            let rule = css.split(selector).nth(1).and_then(|rest| rest.split('}').next());
            assert!(rule.is_some_and(|r| r.contains("tabular-nums")), "{selector}");
        }
    }

    #[test]
    fn a_column_tells_its_values_on_hover_unless_turned_off() {
        let html = styled(Kind::Line, json!({}), json!({}));
        assert_eq!(html.matches("class=\"hover\"").count(), 4);
        assert!(html.contains("24 Dec 00:02 UTC\napi: No data\nweb: 30 ms"), "{html}");
        let html = styled(Kind::Line, json!({}), json!({ "tooltip": { "mode": "none" } }));
        assert!(!html.contains("class=\"hover\""));
    }

    #[test]
    fn threshold_areas_are_shaded() {
        let mut c = chart(Kind::Line, &[Some(1.0), Some(100.0)]);
        c.options = Options::read(&json!({ "fieldConfig": { "defaults": {
            "custom": { "thresholdsStyle": { "mode": "area" } },
            "thresholds": { "steps": [{ "color": "green", "value": null }, { "color": "red", "value": 50 }] } } } }));
        let html = c.render().unwrap();
        assert!(
            html.contains("zone-band level-bad") && !html.contains("class=\"threshold"),
            "{html}"
        );
    }

    #[test]
    fn stats_take_a_trend_a_layout_and_a_text_mode() {
        let mut c = chart(Kind::Stat, &[Some(10.0), Some(30.0), Some(15.0)]);
        c.options = Options::read(&json!({ "options": {
            "graphMode": "area", "showPercentChange": true, "colorMode": "background",
            "justifyMode": "center", "orientation": "horizontal", "textMode": "value" } }));
        let html = c.render().unwrap();
        for part in [
            "class=\"spark ",
            "+50% over the period",
            "stats stacked centered tinted",
            "<dt class=\"sr-only\" translate=\"no\">api",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        c.options = Options::read(&json!({ "options": { "reduceOptions": { "values": true } } }));
        assert_eq!(c.render().unwrap().matches("<dt").count(), 3);
        assert!(sparkline(&[Some(1.0), None, Some(2.0)]).is_none());
    }

    #[test]
    fn one_reading_goes_by_the_title_of_its_panel() {
        let mut c = chart(Kind::Stat, &[Some(10.0)]);
        c.options = Options::read(&json!({ "options": {} }));
        assert!(
            c.render()
                .unwrap()
                .contains("<dt class=\"sr-only\" translate=\"no\">api")
        );
        c.options = Options::read(&json!({ "options": { "textMode": "value_and_name" } }));
        assert!(c.render().unwrap().contains("<dt class=\"\" translate=\"no\">api"));
    }

    #[test]
    fn an_axis_grows_with_its_labels() {
        assert_eq!(gutter(["0", "50"].into_iter()), "4.34em");
        assert_eq!(gutter(["100 req/s", "1000 req/s"].into_iter()), "6.10em");
        assert_eq!(gutter(["x".repeat(90).as_str()].into_iter()), "14.00em");
        let html = chart(Kind::Line, &[Some(1.0), Some(2.0)]).render().unwrap();
        assert!(html.contains("<svg class=\"y-axis\" width=\"4.34em\""), "{html}");
    }

    #[test]
    fn categories_stand_where_times_would() {
        let mut c = chart(Kind::Bar, &[]);
        c.series[0].points = vec![(0, Some(4.0)), (1, Some(9.0))];
        let names = ["<eu>".to_string(), "us".to_string()];
        let html = c.render_categories(&names, &[]).unwrap();
        assert_eq!(html.matches("<rect class=\"bar ").count(), 2);
        assert!(html.contains("Category</th>") && html.contains(">us</text>") && html.contains("us\napi: 9 ms"));
        assert!(html.contains("class=\"bar-value\"") && !html.contains("data-t=") && !html.contains("<eu>"));
    }

    #[test]
    fn a_hidden_series_stays_in_the_table_only() {
        let mut c = chart(Kind::Line, &[Some(1.0), Some(2.0)]);
        c.options = Options::read(&serde_json::json!({ "fieldConfig": { "overrides": [
            { "matcher": { "id": "byName", "options": "api" },
              "properties": [{ "id": "custom.hideFrom.viz", "value": true }] }] } }));
        let html = c.render().unwrap();
        assert!(!html.contains("<path class=\"line") && !html.contains("<li>"), "{html}");
        assert!(html.contains("<td>2</td>"));
    }

    #[test]
    fn a_timed_line_chart_says_what_times_it_spans() {
        let c = chart(Kind::Line, &[Some(1.0), Some(2.0)]);
        assert!(c.render().unwrap().contains("data-span=\""));
    }
}
