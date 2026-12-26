//! The table panel: cell types, sorting, filtering, footer and result picking, all by plain links
//! and forms. Dependencies: askama (templates/rows.html), options, frame. Main: `draw`, `cells`.
//! Side effects: None.

use crate::data::reducers;
use std::cmp::Ordering;

use askama::Template;
use chrono::Utc;
use serde_json::Value;

use super::{
    chart::{clock, sparkline},
    dashboards::encode,
    follow::Follow,
    markdown,
    options::{self, Jump, Level, Options},
    panels::highlighted,
    units,
};
use crate::frame::{Field, Frame, Values};

const MAX_ROWS: usize = 500;
const PAGE_ROWS: usize = 20;
/// Rows and columns of a table inside a cell, and points of a sparkline.
const NESTED_ROWS: usize = 20;
const NESTED_COLUMNS: usize = 8;
const SPARK_POINTS: usize = 200;

/// Whether a parameter of the address says how a table is shown. Its name counts panels from the
/// top of the page, so it means nothing on a page with other panels.
pub fn owns(key: &str) -> bool {
    ["sort-", "find-", "frame-", "page-", "label-", "cols-"]
        .iter()
        .any(|p| key.starts_with(p))
}

/// What the address of the page says, so that sorting and filtering survive a reload.
#[derive(Default)]
pub struct Page {
    pub query: Vec<(String, String)>,
    /// Turns "/path" into an address of this server, unknown outside the dashboard page.
    pub root: Option<String>,
    /// Where the results lead.
    pub follow: Follow,
}

pub(super) struct Cell {
    /// Unix seconds, for time cells.
    t: Option<i64>,
    pub(super) text: Option<String>,
    pub(super) level: &'static str,
    /// Orders the column: numbers and times by value, the rest by their text.
    number: Option<f64>,
    /// Width of the bar of a gauge cell.
    fill: Option<String>,
    links: Vec<Jump>,
    /// Line and filled area of a sparkline cell.
    spark: Option<(String, String)>,
    /// Address of an image cell the browser may load.
    image: Option<String>,
    nested: Option<Nested>,
    /// Styling another column asks for, as JSON of allowed properties. The script applies it.
    style: Option<String>,
    /// The whole value can be opened in a window.
    inspect: bool,
    extra: Extra,
}

/// What the cell kinds of `fieldConfig.defaults.custom.cellOptions` add to a cell.
#[derive(Default)]
struct Extra {
    /// More classes of the cell and of its meter.
    class: &'static str,
    meter: &'static str,
    /// The text is for screen readers only.
    silent: bool,
    /// Every link by its title, without the value.
    links_only: bool,
    alt: Option<String>,
    title: Option<String>,
    pills: Vec<String>,
    /// (class, words) of highlighted JSON.
    tokens: Vec<(&'static str, String)>,
    json: Option<String>,
    markdown: Option<String>,
    /// Width of a sparkline and opacity of its area.
    line: Option<f64>,
    area: Option<String>,
    /// What shows when the cell is pointed at, and on which side.
    tip: Option<(String, &'static str)>,
    /// Address that shows only the rows with this value.
    only: Option<String>,
    /// The level colours the whole row.
    row: bool,
    /// (form, title) of the panel's actions, whose forms stand under the panel.
    buttons: Vec<(String, String)>,
}

/// What the cell kind says about one cell with a value.
fn dress(cell: &mut Cell, own: &Options, value: &str) {
    let chosen = &own.column.custom["cellOptions"];
    let text = |key: &str| chosen[key].as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    let extra = &mut cell.extra;
    match own.column.kind.as_str() {
        "color-text" => extra.class = "ink",
        "color-background" => {
            extra.class = if chosen["mode"] == "basic" { "" } else { "shade" };
            extra.row = chosen["applyToRow"] == true;
        }
        "gauge" => {
            extra.meter = match chosen["mode"].as_str() {
                Some("basic") => "",
                Some("lcd") => "lcd",
                _ => "gradient",
            };
            match chosen["valueDisplayMode"].as_str() {
                Some("hidden") => extra.silent = true,
                Some("text") => extra.class = "neutral",
                _ => {}
            }
        }
        "sparkline" => {
            extra.silent = chosen["hideValue"] == true;
            extra.line = chosen["lineWidth"].as_f64().map(|w| w.clamp(0.0, 10.0));
            extra.area = chosen["fillOpacity"]
                .as_f64()
                .map(|f| format!("{:.2}", f.clamp(0.0, 100.0) / 100.0));
        }
        "data-links" => extra.links_only = true,
        "geo" => {
            if let Some(words) = serde_json::from_str::<Value>(value).ok().and_then(|v| well_known(&v)) {
                cell.text = Some(words);
            }
        }
        "image" => {
            extra.alt = text("alt");
            extra.title = text("title");
        }
        "json-view" => {
            let pretty = serde_json::from_str::<Value>(value)
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
                .unwrap_or_else(|| value.to_owned());
            if chosen["syntaxHighlighting"] == false {
                extra.json = Some(pretty);
            } else {
                extra.tokens = highlighted(&pretty);
            }
        }
        "pill" => {
            extra.pills = serde_json::from_str::<Vec<Value>>(value)
                .map(|list| list.iter().map(shown).collect())
                .unwrap_or_else(|_| value.split(',').map(|v| v.trim().to_owned()).collect());
        }
        "markdown" => {
            extra.markdown = Some(markdown::render(value));
            extra.class = if chosen["dynamicHeight"] == true { "" } else { "clipped" };
        }
        _ => {}
    }
}

/// A GeoJSON geometry as well-known text, such as `POINT (107.6 -6.9)`.
fn well_known(geometry: &Value) -> Option<String> {
    fn points(at: &Value) -> Option<String> {
        let list = at.as_array()?;
        if let Some(first) = list.first().and_then(Value::as_f64) {
            return Some(format!("{first} {}", list.get(1)?.as_f64()?));
        }
        let inner = list.iter().map(|v| {
            let text = points(v)?;
            Some(match v[0].is_array() {
                true => format!("({text})"),
                false => text,
            })
        });
        Some(inner.collect::<Option<Vec<_>>>()?.join(", "))
    }
    let kind = geometry["type"].as_str()?.to_ascii_uppercase();
    Some(format!("{kind} ({})", points(&geometry["coordinates"])?))
}

/// The styling a cell may take from data. Nothing that can load from elsewhere.
const STYLED: [&str; 6] = [
    "color",
    "backgroundColor",
    "fontWeight",
    "fontStyle",
    "textDecoration",
    "textAlign",
];

fn allowed_style(written: &str) -> Option<String> {
    let found: Value = serde_json::from_str(written).ok()?;
    let kept: serde_json::Map<String, Value> = STYLED
        .iter()
        .filter_map(|key| {
            let value = found[key].as_str().filter(|v| v.len() <= 40 && !v.contains('('));
            Some(((*key).to_owned(), Value::from(value?)))
        })
        .collect();
    (!kept.is_empty()).then(|| Value::Object(kept).to_string())
}

/// A table inside a cell.
pub(super) struct Nested {
    heads: Vec<String>,
    rows: Vec<Vec<String>>,
    cut: usize,
}

/// A JSON scalar as a cell shows it.
fn shown(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The columns of the first frame held by a nested value: (name, values).
fn frame_columns(value: &Value) -> Vec<(String, &[Value])> {
    let frame = value.get(0).unwrap_or(value);
    let fields = frame["schema"]["fields"].as_array().into_iter().flatten();
    fields
        .enumerate()
        .map(|(i, f)| {
            let values = frame["data"]["values"][i].as_array().map_or(&[][..], Vec::as_slice);
            (f["name"].as_str().unwrap_or_default().to_owned(), values)
        })
        .collect()
}

fn nested(value: &Value) -> Option<Nested> {
    let columns = frame_columns(value);
    let all = columns.iter().map(|c| c.1.len()).max()?;
    let columns = &columns[..columns.len().min(NESTED_COLUMNS)];
    let rows = (0..all.min(NESTED_ROWS))
        .map(|row| {
            columns
                .iter()
                .map(|c| c.1.get(row).map(shown).unwrap_or_default())
                .collect()
        })
        .collect();
    Some(Nested {
        heads: columns.iter().map(|c| c.0.clone()).collect(),
        rows,
        cut: all.saturating_sub(NESTED_ROWS),
    })
}

/// The readings of a sparkline cell: a list of numbers, or the first number column of a frame.
fn spark_values(value: &str) -> Vec<Option<f64>> {
    let Ok(value) = serde_json::from_str::<Value>(value) else {
        return Vec::new();
    };
    let numbers = |list: &[Value]| list.iter().map(Value::as_f64).collect::<Vec<_>>();
    let mut out = match value.as_array() {
        Some(list) if list.iter().all(|v| v.is_number() || v.is_null()) => numbers(list),
        _ => {
            let columns = frame_columns(&value);
            let found = columns
                .iter()
                .find(|c| c.0 != "time" && c.1.iter().any(Value::is_number));
            found.map(|c| numbers(c.1)).unwrap_or_default()
        }
    };
    out.drain(..out.len().saturating_sub(SPARK_POINTS));
    out
}

/// Images the content security policy lets the page load: its own and inline ones.
pub(super) fn image_source(value: &str, root: Option<&str>) -> Option<String> {
    if value.starts_with("data:image/") {
        return (value.len() <= 100_000).then(|| value.to_owned());
    }
    // Without an address of its own the page has the bytes of an uploaded file put into it.
    if root.is_none() && value.starts_with("/files/") {
        return Some(value.to_owned());
    }
    let own = value.starts_with('/') && !value.starts_with("//") && !value.contains('\\');
    root.filter(|_| own).map(|root| format!("{root}{value}"))
}

fn length(values: &Values) -> usize {
    match values {
        Values::Time(v) => v.len(),
        Values::Number(v) => v.len(),
        Values::Text(v) => v.len(),
        Values::Bool(v) => v.len(),
        Values::Json(v) | Values::Nested(v) => v.len(),
    }
}

pub(super) fn raw(values: &Values, i: usize) -> Option<String> {
    match values {
        Values::Time(v) => v.get(i).copied().flatten().map(|ms| ms.to_string()),
        Values::Number(v) => v
            .get(i)
            .copied()
            .flatten()
            .filter(|v| v.is_finite())
            .map(|v| v.to_string()),
        Values::Text(v) => v.get(i).cloned().flatten(),
        Values::Bool(v) => v.get(i).copied().flatten().map(|v| v.to_string()),
        Values::Json(v) | Values::Nested(v) => v.get(i).map(|v| v.to_string()),
    }
}

fn cell(field: &Field, own: &Options, i: usize, span: (f64, f64), numbers: &[Option<f64>]) -> Cell {
    let mut cell = Cell {
        t: None,
        text: None,
        level: "",
        number: None,
        fill: None,
        links: Vec::new(),
        spark: None,
        image: None,
        nested: None,
        style: None,
        inspect: false,
        extra: Extra::default(),
    };
    let Some(value) = raw(&field.values, i) else {
        // A mapping may have words for a missing value.
        if let Some((text, level)) = own.map(None) {
            cell.text = Some(text);
            cell.level = level.class();
        }
        return cell;
    };
    // Mappings and thresholds speak about numbers and states, not about times.
    if let Values::Time(v) = &field.values {
        let millis = v[i].unwrap_or_default();
        cell.number = Some(millis as f64);
        // A chosen date pattern stands as written, else the browser shows its own zone.
        cell.text = units::date(&own.unit, millis as f64, Utc::now());
        if cell.text.is_none() {
            cell.t = Some(millis / 1000);
            cell.text = Some(clock(millis / 1000, true));
        }
        return cell;
    }
    if own.column.kind.contains("sparkline") {
        let values = spark_values(&value);
        cell.number = values.iter().copied().flatten().next_back();
        cell.spark = sparkline(&values);
        cell.text = Some(match cell.number {
            Some(n) => own.number(n),
            None => "No readings".into(),
        });
        dress(&mut cell, own, &value);
        return cell;
    }
    // A trend carries its series and the one value that stands for it.
    if let Values::Nested(v) = &field.values
        && v[i].get("value").is_some()
    {
        cell.number = v[i]["value"].as_f64();
        cell.spark = sparkline(&spark_values(&v[i].to_string()));
        cell.text = Some(match cell.number {
            Some(n) => own.number(n),
            None => "No readings".into(),
        });
        return cell;
    }
    if let Values::Nested(v) = &field.values {
        cell.nested = nested(&v[i]);
        let rows = cell.nested.as_ref().map_or(0, |n| n.rows.len() + n.cut);
        cell.number = Some(rows as f64);
        cell.text = Some(format!("{rows} rows"));
        return cell;
    }
    let number = match &field.values {
        Values::Number(_) => value.parse::<f64>().ok(),
        _ => None,
    };
    cell.number = number;
    let mut level = Level::Plain;
    cell.text = Some(if let Some(mapped) = own.map(Some(&value)) {
        level = mapped.1;
        mapped.0
    } else if let Some(n) = number {
        level = own.level(n).0;
        own.number(n)
    } else {
        value
    });
    let painted = match level {
        Level::Plain => None,
        _ if own.map(raw(&field.values, i).as_deref()).is_some() => Some(level.class()),
        _ => None,
    };
    cell.level = painted
        .or_else(|| match own.by_series() {
            true => own.paint_series(&field.name, numbers, 0),
            false => own.paint(&field.name, number, 0),
        })
        .unwrap_or_else(|| level.class());
    if own.column.kind.contains("gauge") {
        let (low, high) = (own.min.unwrap_or(span.0.min(0.0)), own.max.unwrap_or(span.1));
        cell.fill = number
            .filter(|_| high > low)
            .map(|n| format!("{:.2}%", ((n - low) / (high - low) * 100.0).clamp(0.0, 100.0)));
    }
    if let Some(value) = raw(&field.values, i) {
        dress(&mut cell, own, &value);
    }
    cell
}

/// One column: its own options and every one of its cells.
fn column<'a>(frame: &'a Frame, field: &'a Field, options: &'a Options, rows: usize) -> (Options, Vec<Cell>) {
    // Bars of all columns share one scale unless each field has its own.
    let all = frame.fields.iter().flat_map(|f| match &f.values {
        Values::Number(v) => v.as_slice(),
        _ => &[],
    });
    let (least, most) = all
        .copied()
        .flatten()
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |s, v| (s.0.min(v), s.1.max(v)));
    let kind = match field.values {
        Values::Time(_) => "time",
        Values::Number(_) => "number",
        Values::Bool(_) => "boolean",
        _ => "string",
    };
    let own = options.field(&field.name, kind, &frame.ref_id);
    let numbers = || match &field.values {
        Values::Number(v) => v.iter().copied().flatten().filter(|v| v.is_finite()).collect(),
        _ => Vec::new(),
    };
    let own = own.spanned(numbers().into_iter()).into_owned();
    let low = numbers().into_iter().fold(f64::INFINITY, f64::min);
    let high = numbers().into_iter().fold(f64::NEG_INFINITY, f64::max);
    let span = if own.column.custom["fieldMinMax"] == true || own.by_series() {
        (low, high)
    } else {
        (least, most)
    };
    let values = match &field.values {
        Values::Number(v) => v.clone(),
        _ => Vec::new(),
    };
    let cells = (0..rows).map(|i| cell(field, &own, i, span, &values)).collect();
    (own, cells)
}

fn rows_in(frame: &Frame) -> usize {
    frame.fields.iter().map(|f| length(&f.values)).max().unwrap_or(0)
}

/// The rows of a table as they arrive, for the image of a panel.
pub(super) fn cells(frame: &Frame, options: &Options) -> Vec<Vec<Cell>> {
    let count = rows_in(frame).min(MAX_ROWS);
    let mut columns: Vec<_> = frame
        .fields
        .iter()
        .map(|f| column(frame, f, options, count).1.into_iter())
        .collect();
    (0..count)
        .map(|_| columns.iter_mut().filter_map(Iterator::next).collect())
        .collect()
}

/// The other values of a row, for the data links of one of its cells.
fn row_fields(frame: &Frame, i: usize) -> Vec<(String, String)> {
    frame
        .fields
        .iter()
        .flat_map(|field| {
            let value = raw(&field.values, i).unwrap_or_default();
            [
                (format!("__data.fields.{}", field.name), value.clone()),
                (format!("__data.fields[\"{}\"]", field.name), value),
            ]
        })
        .collect()
}

struct Head {
    name: String,
    /// The class of the type sign, and the panel's words for a missing value.
    sign: &'static str,
    missing: Option<String>,
    sortable: bool,
    hide_name: bool,
    wrap_name: bool,
    wrap: bool,
    min_width: Option<u64>,
    /// The address that sorts by this column, and how it is sorted now.
    sort: String,
    order: &'static str,
    width: Option<u64>,
    align: &'static str,
    /// (parameter, typed) of a filterable column.
    filter: Option<(String, String)>,
    kind: &'static str,
    footer: Vec<String>,
}

impl Head {
    fn numeric(&self) -> bool {
        self.align == "a-right"
    }
}

#[derive(Template)]
#[template(path = "rows.html")]
struct View<'a> {
    id: &'a str,
    heads: Vec<Head>,
    rows: Vec<Vec<Cell>>,
    /// (name, address, current) of each result of the queries.
    results: Vec<(String, String, bool)>,
    hidden: Vec<(&'a str, &'a str)>,
    filtered: bool,
    footer: bool,
    header: bool,
    height: &'static str,
    cut: Option<usize>,
    /// (page shown, pages, previous address, next address)
    pages: Option<(usize, usize, Option<String>, Option<String>)>,
    /// The first column stays in place while the others scroll.
    frozen: bool,
    notes: Vec<&'static str>,
    numbered: bool,
    /// Number of rows on the pages before this one.
    before: usize,
    zebra: bool,
    overflow: bool,
    row_height: Option<u64>,
    /// (name, shown, address that flips it) of the columns in the sidebar.
    sidebar: Vec<(String, bool, Option<String>)>,
}

/// The address of the page with `key` set to `value`, or without it.
pub(super) fn link_to(page: &Page, key: &str, value: Option<&str>) -> String {
    let pairs = page
        .query
        .iter()
        .filter(|(k, _)| k != key)
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .chain(value.map(|v| (key, v)));
    let query: Vec<String> = pairs.map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect();
    format!("?{}", query.join("&"))
}

fn order(a: &Cell, b: &Cell) -> Ordering {
    match (a.number, b.number) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        _ => {
            let text = |c: &Cell| c.text.as_deref().unwrap_or_default().to_lowercase();
            text(a).cmp(&text(b))
        }
    }
}

pub fn draw(
    id: &str,
    panel: &Value,
    frames: &[(String, Frame)],
    options: &Options,
    page: &Page,
) -> askama::Result<String> {
    let param = |key: &str| page.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let frame_key = format!("frame-{id}");
    let wanted = param(&frame_key)
        .and_then(|v| v.parse().ok())
        .or_else(|| panel["options"]["frameIndex"].as_u64().map(|n| n as usize))
        .filter(|n| *n < frames.len())
        .unwrap_or(0);
    let results = frames
        .iter()
        .enumerate()
        .filter(|_| frames.len() > 1)
        .map(|(i, (ref_id, frame))| {
            let name = if frame.name.is_empty() { ref_id } else { &frame.name };
            (
                name.clone(),
                link_to(page, &frame_key, Some(&i.to_string())),
                i == wanted,
            )
        })
        .collect();
    let Some((ref_id, frame)) = frames.get(wanted) else {
        return Ok(String::new());
    };

    let count = rows_in(frame);
    let columns: Vec<(&Field, Options, Vec<Cell>)> = frame
        .fields
        .iter()
        .map(|field| {
            let (own, cells) = column(frame, field, options, count);
            (field, own.with(&[], page.root.as_deref()), cells)
        })
        .filter(|c| !c.1.column.hidden)
        .collect();
    let off_key = format!("cols-{id}");
    let off: Vec<&str> = param(&off_key).map(|v| v.split(',').collect()).unwrap_or_default();
    let sidebar: Vec<(String, bool, Option<String>)> = match panel["options"]["showColumnsSidebar"] == true {
        true => columns
            .iter()
            .map(|(field, own, _)| {
                let on = !off.contains(&field.name.as_str());
                let mut next: Vec<&str> = off
                    .iter()
                    .copied()
                    .filter(|n| *n != field.name && !n.is_empty())
                    .collect();
                if on {
                    next.push(&field.name);
                }
                let url =
                    (own.column.custom["hideable"] != false).then(|| link_to(page, &off_key, Some(&next.join(","))));
                (own.title(&field.name), on, url)
            })
            .collect(),
        false => Vec::new(),
    };
    let columns: Vec<(&Field, Options, Vec<Cell>)> = columns
        .into_iter()
        .filter(|c| !off.contains(&c.0.name.as_str()))
        .collect();

    // Which rows stay, then in which order.
    let filters: Vec<Option<(String, String)>> = columns
        .iter()
        .enumerate()
        .map(|(c, (_, own, _))| {
            let key = format!("find-{id}-{c}");
            let typed = param(&key).unwrap_or_default().to_owned();
            (own.column.filterable || own.column.narrow && !typed.is_empty()).then_some((key, typed))
        })
        .collect();
    let mut kept: Vec<usize> = (0..count)
        .filter(|&i| {
            filters.iter().zip(&columns).all(|(filter, (_, _, cells))| {
                filter.as_ref().is_none_or(|(_, typed)| {
                    let text = cells[i].text.as_deref().unwrap_or_default().to_lowercase();
                    text.contains(&typed.to_lowercase())
                })
            })
        })
        .collect();
    let shown_name = |field: &Field, own: &Options| own.title(&field.name);
    let sort_key = format!("sort-{id}");
    let chosen = param(&sort_key).map(str::to_owned).or_else(|| {
        let by = &panel["options"]["sortBy"][0];
        let name = by["displayName"].as_str()?;
        let c = columns.iter().position(|(f, own, _)| shown_name(f, own) == name)?;
        Some(format!("{}{c}", if by["desc"] == true { "-" } else { "" }))
    });
    let sorted = chosen.and_then(|v| {
        let (down, number) = v.strip_prefix('-').map_or((false, v.as_str()), |n| (true, n));
        let c: usize = number.parse().ok()?;
        (c < columns.len()).then_some((c, down))
    });
    if let Some((c, down)) = sorted {
        let cells = &columns[c].2;
        kept.sort_by(|&a, &b| match (cells[a].text.is_some(), cells[b].text.is_some()) {
            // Missing values close the list in both directions.
            (true, true) if down => order(&cells[b], &cells[a]),
            (true, true) => order(&cells[a], &cells[b]),
            (a, b) => b.cmp(&a),
        });
    }

    let footer = &panel["options"]["footer"];
    let common: Vec<&str> = match footer["show"] == true {
        true if footer["countRows"] == true => vec!["count"],
        true => footer["reducer"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect(),
        false => Vec::new(),
    };
    let heads: Vec<Head> = columns
        .iter()
        .zip(filters)
        .enumerate()
        .map(|(c, ((field, own, cells), filter))| {
            let current = sorted.filter(|s| s.0 == c).map(|s| s.1);
            let next = if current == Some(false) {
                format!("-{c}")
            } else {
                c.to_string()
            };
            let reducers: Vec<&str> = match own.column.footer.is_empty() {
                true => common.clone(),
                false => own.column.footer.iter().map(String::as_str).collect(),
            };
            let values: Vec<Option<f64>> = kept.iter().map(|&i| cells[i].number).collect();
            let footer = reducers
                .iter()
                .filter(|_| matches!(field.values, Values::Number(_)))
                .filter_map(|calc| {
                    let value = options::reduce(calc, &values)?;
                    let label = options::label(calc).unwrap_or("Latest");
                    let text = match reducers::is_count(calc) {
                        true => value.to_string(),
                        false => own.number(value),
                    };
                    Some(format!("{label} {text}"))
                })
                .collect();
            let custom = &own.column.custom;
            Head {
                sign: match field.values {
                    _ if panel["options"]["showTypeIcons"] != true => "",
                    Values::Number(_) => "number",
                    Values::Time(_) => "time",
                    Values::Bool(_) => "flag",
                    Values::Nested(_) => "nested",
                    Values::Json(_) => "text",
                    Values::Text(_) => "text",
                },
                missing: own.no_value.clone(),
                sortable: custom["sortable"] != false,
                hide_name: custom["hideHeader"] == true,
                wrap_name: custom["wrapHeaderText"] == true,
                wrap: custom["wrapText"] == true,
                min_width: custom["minWidth"].as_u64().filter(|w| (1..=2000).contains(w)),
                name: shown_name(field, own),
                sort: link_to(page, &sort_key, Some(&next)),
                order: match current {
                    Some(false) => "ascending",
                    Some(true) => "descending",
                    None => "",
                },
                width: own.column.width,
                align: match own.column.align.as_str() {
                    "left" => "a-left",
                    "center" => "a-center",
                    "right" => "a-right",
                    _ if matches!(field.values, Values::Number(_)) => "a-right",
                    _ => "a-left",
                },
                filter,
                kind: match own.column.kind.as_str() {
                    "color-background" | "color-background-solid" => "tint",
                    "json-view" => "mono",
                    _ => "",
                },
                footer,
            }
        })
        .collect();

    let paged = panel["options"]["enablePagination"] == true || footer["enablePagination"] == true;
    let per_page = panel["options"]["pageSize"]
        .as_u64()
        .filter(|n| *n > 0)
        .map_or(PAGE_ROWS, |n| n.min(MAX_ROWS as u64) as usize);
    let pages = paged.then(|| {
        let key = format!("page-{id}");
        let count = kept.len().div_ceil(per_page).max(1);
        let asked: usize = param(&key).and_then(|v| v.parse().ok()).unwrap_or(1);
        let current = asked.clamp(1, count);
        let to = |n: usize| link_to(page, &key, Some(&n.to_string()));
        let previous = (current > 1).then(|| to(current - 1));
        let next = (current < count).then(|| to(current + 1));
        (current, count, previous, next)
    });
    let total = kept.len();
    let before = pages.as_ref().map_or(0, |p| (p.0 - 1) * per_page);
    if pages.is_some() {
        kept = kept.into_iter().skip(before).take(per_page).collect();
    }
    kept.truncate(MAX_ROWS);
    let mut columns: Vec<(&Field, Options, Vec<Option<Cell>>)> = columns
        .into_iter()
        .map(|(f, own, cells)| (f, own, cells.into_iter().map(Some).collect()))
        .collect();
    let rows = kept
        .iter()
        .map(|&i| {
            let followed = page.follow.row(ref_id, frame, i);
            columns
                .iter_mut()
                .filter_map(|(field, own, cells)| {
                    let mut cell = cells[i].take()?;
                    let text = cell.text.clone().unwrap_or_default();
                    if own.column.kind.contains("image") {
                        cell.image = cell.text.as_deref().and_then(|v| image_source(v, page.root.as_deref()));
                    }
                    if cell.text.is_some() && own.linked() {
                        let value = raw(&field.values, i).unwrap_or_default();
                        cell.links = own.jumps(&field.name, &value, &text, &row_fields(frame, i));
                    }
                    let here = followed.iter().filter(|f| f.field == field.name);
                    cell.links.extend(here.filter_map(|f| f.jump.clone()));
                    cell.inspect = own.column.inspect;
                    let custom = &own.column.custom;
                    let from = |name: &Value| frame.fields.iter().find(|f| Some(f.name.as_str()) == name.as_str());
                    if let Some(other) = from(&custom["tooltip"]["field"]).and_then(|f| raw(&f.values, i)) {
                        let side = match custom["tooltip"]["placement"].as_str() {
                            Some("top") => "top",
                            Some("bottom") => "bottom",
                            Some("left") => "left",
                            Some("right") => "right",
                            _ => "auto",
                        };
                        cell.extra.tip = Some((other, side));
                    }
                    if own.column.narrow && cell.text.is_some() {
                        let c = frame
                            .fields
                            .iter()
                            .position(|f| f.name == field.name)
                            .unwrap_or_default();
                        cell.extra.only = Some(link_to(page, &format!("find-{id}-{c}"), Some(&text)));
                    }
                    if own.column.kind == "actions" {
                        cell.extra.buttons = super::panels::actions::buttons(panel, "", "")
                            .into_iter()
                            .map(|b| (b.form, b.title))
                            .collect();
                    }
                    if !own.column.style_field.is_empty() {
                        let from = frame.fields.iter().find(|f| f.name == own.column.style_field);
                        cell.style = from.and_then(|f| raw(&f.values, i)).and_then(|v| allowed_style(&v));
                    }
                    Some(cell)
                })
                .collect()
        })
        .collect();

    let filtered = heads.iter().any(|h| h.filter.is_some());
    let numbered = panel["options"]["showRowNumbers"] == true;
    let hidden = page
        .query
        .iter()
        .filter(|(k, _)| !k.starts_with(&format!("find-{id}-")) && *k != format!("page-{id}"))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    View {
        id,
        numbered,
        before,
        zebra: panel["options"]["zebraStriping"] == true,
        overflow: panel["options"]["hoverOverflow"] == true,
        row_height: panel["options"]["maxRowHeight"]
            .as_u64()
            .filter(|h| (1..=2000).contains(h)),
        sidebar,
        footer: heads.iter().any(|h| !h.footer.is_empty()),
        heads,
        rows,
        results,
        hidden,
        filtered,
        header: panel["options"]["showHeader"] != false,
        height: match panel["options"]["cellHeight"].as_str() {
            Some("md") => "tall",
            Some("lg") => "taller",
            _ => "",
        },
        cut: (!paged && total > MAX_ROWS).then_some(total),
        pages,
        frozen: panel["options"]["frozenColumns"]["left"]
            .as_u64()
            .is_some_and(|n| n > 0),
        notes: panel["options"]["frozenColumns"]["left"]
            .as_u64()
            .filter(|n| *n > 1)
            .map(|_| "Only the first column stays in place.")
            .into_iter()
            .collect(),
    }
    .render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frames() -> Vec<(String, Frame)> {
        let text = |v: &[&str]| Values::Text(v.iter().map(|v| Some((*v).into())).collect());
        let first = Frame::new(
            "hosts",
            vec![
                Field::new("host", text(&["b&1", "a", "c"])),
                Field::new("load", Values::Number(vec![Some(20.0), None, Some(5.0)])),
            ],
        );
        let second = Frame::new("other", vec![Field::new("x", text(&["second"]))]);
        vec![("A".into(), first), ("B".into(), second)]
    }

    fn render(panel: Value, query: &[(&str, &str)]) -> String {
        let page = Page {
            query: query.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            root: Some("/z".into()),
            ..Page::default()
        };
        let html = draw("p0", &panel, &frames(), &Options::read(&panel), &page).unwrap();
        assert!(!html.contains("style="), "{html}");
        html
    }

    /// The first column, top to bottom.
    fn first(html: &str) -> Vec<String> {
        let body = html.split("<tbody>").nth(1).unwrap().split("</tbody>").next().unwrap();
        body.split("<tr>")
            .skip(1)
            .map(|row| {
                let cell = row.split("</td>").next().unwrap();
                cell.split('>').nth(1).unwrap().split('<').next().unwrap().trim().into()
            })
            .collect()
    }

    #[test]
    fn headers_sort_and_missing_values_stay_last() {
        let html = render(json!({}), &[("var-x", "1")]);
        assert!(
            html.contains("href=\"?var-x=1&#38;sort-p0=1\"") || html.contains("href=\"?var-x=1&amp;sort-p0=1\""),
            "{html}"
        );
        let sorted = first(&render(json!({}), &[("sort-p0", "1")]));
        assert!(
            sorted[0] == "c" && sorted[1].starts_with('b') && sorted[2] == "a",
            "{sorted:?}"
        );
        let down = render(
            json!({ "options": { "sortBy": [{ "displayName": "load", "desc": true }] } }),
            &[],
        );
        assert!(down.contains("aria-sort=\"descending\""));
        assert!(down.find(">20<").unwrap() < down.find(">5<").unwrap());
    }

    #[test]
    fn cells_draw_sparklines_images_and_nested_rows_and_pages() {
        let text = |v: &str| Values::Text(vec![Some(v.into())]);
        let inner = json!([{ "schema": { "fields": [{ "name": "pod" }] }, "data": { "values": [["a1", "a2"]] } }]);
        let frame = Frame::new(
            "r",
            vec![
                Field::new("trend", text("[1,3,2]")),
                Field::new("logo", text("/logo.png")),
                Field::new("far", text("https://x.test/a.png")),
                Field::new("__nestedFrames", Values::Nested(vec![inner])),
            ],
        );
        let kind = |name: &str, kind: &str| {
            json!({ "matcher": { "id": "byName", "options": name },
                "properties": [{ "id": "custom.cellOptions", "value": { "type": kind } }] })
        };
        let panel = json!({ "options": { "frozenColumns": { "left": 2 } }, "fieldConfig": { "overrides": [
            kind("trend", "sparkline"), kind("logo", "image"), kind("far", "image")] } });
        let page = Page {
            query: Vec::new(),
            root: Some("/z".into()),
            ..Page::default()
        };
        let html = draw("p0", &panel, &[("A".into(), frame)], &Options::read(&panel), &page).unwrap();
        for part in [
            "class=\"spark",
            "src=\"/z/logo.png\"",
            "2 rows",
            "<td>a2</td>",
            "frozen",
            "Only the first column",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("src=\"https"), "{html}");

        let numbers = (0..45).map(|n| Some(f64::from(n))).collect();
        let many = [(
            "A".to_owned(),
            Frame::new("n", vec![Field::new("n", Values::Number(numbers))]),
        )];
        let panel = json!({ "options": { "enablePagination": true } });
        let page = Page {
            query: vec![("page-p0".into(), "3".into())],
            ..Page::default()
        };
        let html = draw("p0", &panel, &many, &Options::read(&panel), &page).unwrap();
        assert!(
            html.contains(">44<") && !html.contains(">39<") && html.contains("Page 3 of 3"),
            "{html}"
        );
        assert!(html.contains("page-p0=2"));
    }

    #[test]
    fn filters_footer_and_result_picking() {
        let panel = json!({ "fieldConfig": { "defaults": { "custom": { "filterable": true } } },
            "options": { "footer": { "show": true, "reducer": ["sum"] } } });
        let html = render(panel.clone(), &[("find-p0-0", "C"), ("from", "now-1h")]);
        assert_eq!(first(&html), ["c"]);
        assert!(html.contains("Sum 5") && html.contains("name=\"find-p0-0\" value=\"C\""));
        assert!(html.contains("type=\"hidden\" name=\"from\""));
        let html = render(panel, &[("frame-p0", "1")]);
        assert!(html.contains("second") && html.contains("aria-current"));
    }

    #[test]
    fn columns_take_their_own_cells_names_widths_and_links() {
        let panel = json!({ "fieldConfig": { "overrides": [
            { "matcher": { "id": "byName", "options": "load" }, "properties": [
                { "id": "displayName", "value": "Load" }, { "id": "custom.width", "value": 90 },
                { "id": "custom.cellOptions", "value": { "type": "gauge" } }, { "id": "max", "value": 40 }] },
            { "matcher": { "id": "byName", "options": "host" }, "properties": [
                { "id": "links", "value": [{ "title": "Open ${__value.text}", "url": "/d/h?h=${__value.raw}" },
                    { "title": "bad", "url": "javascript:alert(1)" }] }] },
        ] } });
        let html = render(panel, &[]);
        for part in ["Load", "width=\"90\"", "width=\"50.00%\"", "href=\"/z/d/h?h=b%261\""] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("javascript:"));
        let hidden = json!({ "fieldConfig": { "defaults": { "custom": { "hidden": true } } } });
        assert!(!render(hidden, &[]).contains(">c</td>"));
    }

    #[test]
    fn cell_styles_from_data_keep_only_what_cannot_load_anything() {
        let kept = allowed_style(r#"{"color":"red","backgroundColor":"url(x)","position":"fixed"}"#);
        assert_eq!(kept.as_deref(), Some(r#"{"color":"red"}"#));
        assert_eq!(allowed_style("nonsense"), None);
    }
}
