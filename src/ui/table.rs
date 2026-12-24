//! The table panel: cell types, sorting, filtering, footer and result picking, all by plain links
//! and forms. Dependencies: askama (templates/rows.html), options, frame. Main: `draw`, `cells`.
//! Side effects: None.

use std::cmp::Ordering;

use askama::Template;
use chrono::Utc;
use serde_json::Value;

use super::{
    chart::clock,
    dashboards::encode,
    links,
    options::{self, Level, Options},
    units,
};
use crate::frame::{Field, Frame, Values};

const MAX_ROWS: usize = 500;

/// Whether a parameter of the address says how a table is shown. Its name counts panels from the
/// top of the page, so it means nothing on a page with other panels.
pub fn owns(key: &str) -> bool {
    ["sort-", "find-", "frame-"].iter().any(|p| key.starts_with(p))
}

/// What the address of the page says, so that sorting and filtering survive a reload.
#[derive(Default)]
pub struct Page {
    pub query: Vec<(String, String)>,
    /// Turns "/path" into an address of this server, unknown outside the dashboard page.
    pub root: Option<String>,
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
    /// (address, title, new tab)
    links: Vec<(String, String, bool)>,
}

fn length(values: &Values) -> usize {
    match values {
        Values::Time(v) => v.len(),
        Values::Number(v) => v.len(),
        Values::Text(v) => v.len(),
        Values::Bool(v) => v.len(),
        Values::Nested(v) => v.len(),
    }
}

fn raw(values: &Values, i: usize) -> Option<String> {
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
        Values::Nested(v) => v.get(i).map(|v| v.to_string()),
    }
}

fn cell(field: &Field, own: &Options, i: usize, span: (f64, f64)) -> Cell {
    let mut cell = Cell {
        t: None,
        text: None,
        level: "",
        number: None,
        fill: None,
        links: Vec::new(),
    };
    let Some(value) = raw(&field.values, i) else {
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
    cell.level = level.class();
    if own.column.kind.contains("gauge") {
        let (low, high) = (own.min.unwrap_or(span.0.min(0.0)), own.max.unwrap_or(span.1));
        cell.fill = number
            .filter(|_| high > low)
            .map(|n| format!("{:.2}%", ((n - low) / (high - low) * 100.0).clamp(0.0, 100.0)));
    }
    cell
}

/// One column: its own options and every one of its cells.
fn column<'a>(frame: &'a Frame, field: &'a Field, options: &'a Options, rows: usize) -> (Options, Vec<Cell>) {
    let kind = match field.values {
        Values::Time(_) => "time",
        Values::Number(_) => "number",
        Values::Bool(_) => "boolean",
        _ => "string",
    };
    let own = options.field(&field.name, kind, &frame.ref_id).into_owned();
    let numbers = || match &field.values {
        Values::Number(v) => v.iter().copied().flatten().filter(|v| v.is_finite()).collect(),
        _ => Vec::new(),
    };
    let low = numbers().into_iter().fold(f64::INFINITY, f64::min);
    let high = numbers().into_iter().fold(f64::NEG_INFINITY, f64::max);
    let cells = (0..rows).map(|i| cell(field, &own, i, (low, high))).collect();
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

/// A link of a data cell with the values of its row written into it.
fn data_link(
    link: &Value,
    frame: &Frame,
    field: &Field,
    text: &str,
    i: usize,
    page: &Page,
) -> Option<(String, String, bool)> {
    let value = raw(&field.values, i).unwrap_or_default();
    let fill = |template: &str, escape: &dyn Fn(&str) -> String| {
        let mut out = template
            .replace("${__value.raw}", &escape(&value))
            .replace("${__value.text}", &escape(text))
            .replace("${__field.name}", &escape(&field.name));
        for other in &frame.fields {
            let found = escape(&raw(&other.values, i).unwrap_or_default());
            out = out
                .replace(&format!("${{__data.fields.{}}}", other.name), &found)
                .replace(&format!("${{__data.fields[\"{}\"]}}", other.name), &found);
        }
        out
    };
    // Values are encoded, so a row can fill an address in but never change where it leads.
    let url = fill(link["url"].as_str()?, &|v| encode(v));
    let root = |path: &str| format!("{}{path}", page.root.as_deref().unwrap_or_default());
    if url.starts_with('/') && page.root.is_none() {
        return None;
    }
    let url = links::safe(&url, &root)?;
    let title = link["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Link");
    Some((url, fill(title, &str::to_owned), link["targetBlank"] == true))
}

struct Head {
    name: String,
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
}

/// The address of the page with `key` set to `value`, or without it.
fn link_to(page: &Page, key: &str, value: Option<&str>) -> String {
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
    let Some((_, frame)) = frames.get(wanted) else {
        return Ok(String::new());
    };

    let count = rows_in(frame);
    let columns: Vec<(&Field, Options, Vec<Cell>)> = frame
        .fields
        .iter()
        .map(|field| {
            let (own, cells) = column(frame, field, options, count);
            (field, own, cells)
        })
        .filter(|c| !c.1.column.hidden)
        .collect();

    // Which rows stay, then in which order.
    let filters: Vec<Option<(String, String)>> = columns
        .iter()
        .enumerate()
        .map(|(c, (_, own, _))| {
            let key = format!("find-{id}-{c}");
            let typed = param(&key).unwrap_or_default().to_owned();
            own.column.filterable.then_some((key, typed))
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
    let shown_name = |field: &Field, own: &Options| own.name.clone().unwrap_or_else(|| field.name.clone());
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
                    let text = match *calc {
                        "count" => value.to_string(),
                        _ => own.number(value),
                    };
                    Some(format!("{label} {text}"))
                })
                .collect();
            Head {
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

    let total = kept.len();
    kept.truncate(MAX_ROWS);
    let mut columns: Vec<(&Field, Options, Vec<Option<Cell>>)> = columns
        .into_iter()
        .map(|(f, own, cells)| (f, own, cells.into_iter().map(Some).collect()))
        .collect();
    let rows = kept
        .iter()
        .map(|&i| {
            columns
                .iter_mut()
                .filter_map(|(field, own, cells)| {
                    let mut cell = cells[i].take()?;
                    let text = cell.text.clone().unwrap_or_default();
                    cell.links = own
                        .column
                        .links
                        .iter()
                        .filter(|_| cell.text.is_some())
                        .filter_map(|l| data_link(l, frame, field, &text, i, page))
                        .collect();
                    Some(cell)
                })
                .collect()
        })
        .collect();

    let filtered = heads.iter().any(|h| h.filter.is_some());
    let hidden = page
        .query
        .iter()
        .filter(|(k, _)| !k.starts_with(&format!("find-{id}-")))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    View {
        id,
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
        cut: (total > MAX_ROWS).then_some(total),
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
}
