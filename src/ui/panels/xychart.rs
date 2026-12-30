//! Number columns drawn against another number column, as points, lines or both.
//! Dependencies: plot. Main: `draw`, `render`. Side effects: None.

use std::fmt::Write as _;

use serde_json::Value;

use super::{
    Panel, pct,
    plot::{Plot, Scale, Tick, numbers},
};
use crate::{
    frame::Frame,
    ui::{
        chart::number,
        options::{Options, matches_field},
        shared::Tooltip,
    },
};
use askama::Template as _;

const MAX_SERIES: usize = 8;
const MAX_POINTS: usize = 1000;

pub(super) struct Line {
    pub(super) x: String,
    pub(super) name: String,
    /// Sorted by x for lines, in the order of the data for points.
    pub(super) points: Vec<(f64, f64)>,
    /// The value that sizes each point, in the order of `points`.
    pub(super) sizes: Vec<Option<f64>>,
    /// The value that colours each point, when a column is named for it.
    colors: Vec<Option<f64>>,
    /// Where along the bottom a reading is missing.
    pub(super) missing: Vec<f64>,
}

/// The first pair of a manual mapping.
fn pair(options: &Value) -> Option<&Value> {
    (options["mapping"] == "manual").then(|| &options["series"][0])
}

/// The first number column a matcher of the pair takes, by name when it names no kind.
fn matched(frame: &Frame, ref_id: &str, matcher: &Value) -> Option<usize> {
    if matcher["options"].is_null() {
        return None;
    }
    let mut matcher = matcher.clone();
    if matcher["id"].as_str().is_none_or(str::is_empty) {
        matcher["id"] = "byName".into();
    }
    frame
        .fields
        .iter()
        .position(|f| numbers(f).is_some() && matches_field(&matcher, &f.name, "number", ref_id))
}

/// The (x column, y columns) asked for of one frame.
fn columns(frame: &Frame, ref_id: &str, options: &Value) -> Vec<(usize, usize)> {
    let numeric = |i: &usize| numbers(&frame.fields[*i]).is_some();
    let all: Vec<usize> = (0..frame.fields.len()).filter(numeric).collect();
    if options["mapping"] == "manual" {
        let series = options["series"].as_array().into_iter().flatten();
        return series
            .filter_map(|s| {
                Some((
                    matched(frame, ref_id, &s["x"]["matcher"])?,
                    matched(frame, ref_id, &s["y"]["matcher"])?,
                ))
            })
            .collect();
    }
    let named = |name: &Value| {
        all.iter()
            .copied()
            .find(|i| Some(frame.fields[*i].name.as_str()) == name.as_str())
    };
    let Some(x) = named(&options["xField"]).or_else(|| all.first().copied()) else {
        return Vec::new();
    };
    all.iter().copied().filter(|i| *i != x).map(|y| (x, y)).collect()
}

/// The column that sizes the points, when the panel names one.
fn size_column(frame: &Frame, ref_id: &str, options: &Value) -> Option<usize> {
    let named = options["sizeField"].as_str().filter(|n| !n.is_empty());
    match named {
        Some(name) => frame.fields.iter().position(|f| f.name == name),
        None => matched(frame, ref_id, &pair(options)?["size"]["matcher"]),
    }
}

/// Whether the manual mapping takes this frame: by its place or its query.
fn takes(options: &Value, index: usize, ref_id: &str) -> bool {
    let Some(matcher) = pair(options).map(|p| &p["frame"]["matcher"]) else {
        return true;
    };
    let wanted = &matcher["options"];
    match matcher["id"].as_str() {
        Some("byIndex") => wanted
            .as_u64()
            .or_else(|| wanted.as_str()?.parse().ok())
            .is_none_or(|n| n == index as u64),
        Some("byRefId" | "byFrameRefID") => wanted.as_str().is_none_or(|w| w == ref_id),
        _ => true,
    }
}

/// An option of the panel, else the same one in the field settings.
fn setting<'a>(panel: &'a Panel, name: &str) -> &'a Value {
    let own = &panel.json["options"][name];
    if own.is_null() {
        &panel.json["fieldConfig"]["defaults"]["custom"][name]
    } else {
        own
    }
}

pub(super) fn series(panel: &Panel, sorted: bool) -> (Vec<Line>, bool) {
    let mut out = Vec::new();
    let mut cut = false;
    let options = &panel.json["options"];
    for (index, (ref_id, frame)) in panel.frames.iter().enumerate() {
        if !takes(options, index, ref_id) {
            continue;
        }
        for (x, y) in columns(frame, ref_id, options) {
            let (Some(xs), Some(ys)) = (numbers(&frame.fields[x]), numbers(&frame.fields[y])) else {
                continue;
            };
            if out.len() == MAX_SERIES {
                return (out, true);
            }
            let read = |column: Option<usize>| column.and_then(|i| numbers(&frame.fields[i]));
            let by = read(size_column(frame, ref_id, options));
            let tinted = read(pair(options).and_then(|p| matched(frame, ref_id, &p["color"]["matcher"])));
            let at =
                |column: &Option<Vec<Option<f64>>>, i: usize| column.as_ref().and_then(|c| c.get(i).copied().flatten());
            let mut rows: Vec<(f64, f64, Option<f64>, Option<f64>)> = xs
                .iter()
                .zip(&ys)
                .enumerate()
                .filter_map(|(i, (x, y))| Some(((*x)?, (*y)?, at(&by, i), at(&tinted, i))))
                .collect();
            let missing = xs
                .iter()
                .zip(&ys)
                .filter_map(|(x, y)| x.filter(|_| y.is_none()))
                .collect();
            cut |= rows.len() > MAX_POINTS;
            rows.truncate(MAX_POINTS);
            if sorted {
                rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
            let points = rows.iter().map(|r| (r.0, r.1)).collect();
            let name = &frame.fields[y].name;
            let fixed = pair(options)
                .and_then(|p| p["name"]["fixed"].as_str())
                .filter(|n| !n.is_empty());
            out.push(Line {
                x: frame.fields[x].name.clone(),
                name: match fixed {
                    Some(fixed) => fixed.to_owned(),
                    None if panel.frames.len() > 1 && !frame.name.is_empty() => format!("{} {name}", frame.name),
                    None => name.clone(),
                },
                points,
                sizes: rows.iter().map(|r| r.2).collect(),
                colors: rows.iter().map(|r| r.3).collect(),
                missing,
            });
        }
    }
    (out, cut)
}

/// `lines` joins the points, `marks` is the radius of the points when they are drawn.
pub fn render(panel: &Panel, lines: bool, marks: Option<f64>) -> askama::Result<String> {
    let (series, cut) = series(panel, lines);
    let points = || series.iter().flat_map(|s| &s.points);
    let mut plot = Plot {
        id: panel.id.to_owned(),
        title: panel.title.to_owned(),
        unit: panel.unit.to_owned(),
        ..Plot::default()
    };
    let (Some(x), Some(y)) = (
        Scale::of(points().map(|p| p.0)),
        Scale::bounded(points().map(|p| p.1), panel.json),
    ) else {
        plot.note = "No two number columns to draw against each other".into();
        return plot.render();
    };
    if cut {
        plot.note = "Some are left out: at most 8 series of 1000 points are drawn.".into();
    }
    let written = Options::read(panel.json);
    let known = series.iter().flat_map(|s| s.points.iter().map(|p| p.1));
    let written = written.spanned(known);
    plot.y_axis(&y, &|v| written.number(v));
    let dash = match setting(panel, "lineStyle")["fill"].as_str() {
        Some("dash") => "ls-dash",
        Some("dot") => "ls-dot",
        Some("solid") => "ls-solid",
        _ => "",
    };
    let own_dash = setting(panel, "lineStyle")["dash"]
        .as_array()
        .filter(|_| dash == "ls-dash" || dash == "ls-dot");
    plot.dash = own_dash.map(|parts| {
        let parts: Vec<String> = parts.iter().filter_map(Value::as_f64).map(|n| n.to_string()).collect();
        parts.join(" ")
    });
    plot.mark_fill = setting(panel, "fillOpacity")
        .as_f64()
        .map(|o| format!("{:.2}", o.clamp(0.0, 100.0) / 100.0));
    plot.mark_stroke = setting(panel, "pointStrokeWidth").as_u64().map(|w| w.min(20));
    let width = setting(panel, "lineWidth")
        .as_u64()
        .map(|w| format!("lw-{}", w.clamp(1, 6)));
    plot.line_class = format!("{dash} {}", width.unwrap_or_default()).trim().to_owned();
    plot.shape = match setting(panel, "pointShape").as_str() {
        Some("circle") => Some(0),
        Some("square") => Some(1),
        Some("triangle") => Some(2),
        Some("diamond") => Some(3),
        _ => None,
    };
    // Radius between the smallest and largest point size, by the size column.
    let sizes = || series.iter().flat_map(|s| s.sizes.iter().flatten().copied());
    let low = sizes().fold(f64::INFINITY, f64::min);
    let high = sizes().fold(f64::NEG_INFINITY, f64::max);
    let size = setting(panel, "pointSize");
    let smallest = size["min"].as_f64().unwrap_or(4.0).clamp(2.0, 40.0) / 2.0;
    let largest = size["max"].as_f64().unwrap_or(24.0).clamp(2.0, 60.0) / 2.0;
    let ticks = x.ticks(&number);
    let last = ticks.len() - 1;
    plot.x = ticks
        .into_iter()
        .enumerate()
        .map(|(i, (at, label))| Tick {
            at: pct(at),
            label,
            anchor: match i {
                0 => "start",
                i if i == last => "end",
                _ => "middle",
            },
        })
        .collect();
    let along = series[0].x.clone();
    plot.desc = format!("{} against {along}. The data table lists every point.", series.len());
    plot.heads = vec!["Series".into(), along, "Value".into()];
    for (n, line) in series.iter().enumerate() {
        let style = n % 4;
        let own = written.field(&line.name, "number", "");
        let title = own.title(&line.name);
        let values: Vec<Option<f64>> = line.points.iter().map(|p| Some(p.1)).collect();
        let series_tone = own.paint_series(&line.name, &values, n);
        // A colour column spreads its own values over the four series colours.
        let known = || line.colors.iter().flatten().copied();
        let lowest = known().fold(f64::INFINITY, f64::min);
        let spread = known().fold(f64::NEG_INFINITY, f64::max) - lowest;
        plot.legend.push((style, title.clone(), Vec::new()));
        let mut path = String::new();
        for (i, (px, py)) in line.points.iter().enumerate() {
            let (left, top) = (x.at(*px), 100.0 - y.at(*py));
            if lines {
                let command = if i == 0 { 'M' } else { 'L' };
                let _ = write!(path, "{command}{:.1} {:.1}", left * 10.0, top * 10.0);
            }
            if let Some(r) = marks {
                let r = line.sizes[i].map_or(r, |v| {
                    let share = if high > low { (v - low) / (high - low) } else { 0.5 };
                    smallest + (largest - smallest).max(0.0) * share
                });
                // A colour column decides for each point, else the series has one colour.
                let tone = match line.colors[i] {
                    Some(v) => {
                        let share = (v - lowest) / spread.max(f64::MIN_POSITIVE);
                        ["tone-0", "tone-1", "tone-2", "tone-3"][(share * 3.999).clamp(0.0, 3.0) as usize]
                    }
                    // Without a colour of its own, the thresholds decide.
                    None => series_tone.unwrap_or_else(|| own.level(*py).0.class()),
                };
                plot.marks.push((style, tone, pct(left), pct(top), r));
            }
            let value = own.number(*py);
            let mut text = format!("{}: {}\n{title}: {value}", line.x, number(*px));
            if let Some(size) = line.sizes[i] {
                let _ = write!(text, "\nSize: {}", number(size));
            }
            let link = own.jumps(&line.name, &py.to_string(), &value, &[]).into_iter().next();
            let text = Tooltip::read(panel.json).fit(&text);
            plot.spots.push((pct(left), pct(top), text, link.map(|l| l.url)));
            plot.rows.push(vec![title.clone(), number(*px), value]);
        }
        if lines {
            plot.paths.push((style, series_tone.unwrap_or_default(), path));
        }
        // What the panel says of a missing reading is listed with the points.
        if let Some(said) = own.missing() {
            plot.rows.extend(
                line.missing
                    .iter()
                    .map(|x| vec![title.clone(), number(*x), said.clone()]),
            );
        }
    }
    let values: Vec<Vec<Option<f64>>> = series
        .iter()
        .map(|line| line.points.iter().map(|p| Some(p.1)).collect())
        .collect();
    plot.shared(panel.json, &values);
    plot.render()
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = &panel.json["options"];
    let custom = &panel.json["fieldConfig"]["defaults"]["custom"];
    let show = options["show"].as_str().or(custom["show"].as_str()).unwrap_or("points");
    let size = options["pointSize"]["fixed"]
        .as_f64()
        .or(custom["pointSize"]["fixed"].as_f64())
        .unwrap_or(7.0);
    let marks = show.contains("points").then(|| (size / 2.0).clamp(1.0, 12.0));
    render(panel, show.contains("lines"), marks)
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::json;

    use super::*;
    use crate::frame::{Field, Values};

    pub fn drawn(draw: fn(&Panel) -> askama::Result<String>, options: Value, fields: Vec<Field>) -> String {
        let frames = [("A".to_owned(), Frame::new("", fields))];
        let json = json!({ "options": options });
        let html = draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "<T>",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 100_000),
        })
        .unwrap();
        assert!(
            !html.contains("style=\"") && !html.contains("<T>") && !html.contains("NaN"),
            "{html}"
        );
        html
    }

    pub fn column(name: &str, values: &[f64]) -> Field {
        Field::new(name, Values::Number(values.iter().copied().map(Some).collect()))
    }

    #[test]
    fn styles_lines_and_sizes_points_by_a_column() {
        let fields = || {
            vec![
                column("x", &[1.0, 2.0]),
                column("y", &[1.0, 2.0]),
                column("n", &[0.0, 10.0]),
            ]
        };
        let options = json!({ "show": "points+lines", "sizeField": "n", "pointSize": { "min": 4, "max": 20 },
            "lineStyle": { "fill": "dot" }, "lineWidth": 4, "pointShape": "square" });
        let html = drawn(draw, options, fields());
        assert!(html.contains("ls-dot lw-4"), "{html}");
        assert!(
            html.contains("width=\"4\"") && html.contains("width=\"20\"") && !html.contains("<circle"),
            "{html}"
        );
    }

    #[test]
    fn draws_points_or_lines_against_the_chosen_column() {
        let fields = || vec![column("load", &[3.0, 1.0, 2.0]), column("ms", &[30.0, 10.0, 20.0])];
        let html = drawn(draw, json!({}), fields());
        assert_eq!(html.matches("<circle").count(), 3);
        assert!(
            !html.contains("<path class=\"line") && html.contains("<th scope=\"col\" translate=\"no\">load</th>"),
            "{html}"
        );
        let html = drawn(draw, json!({ "show": "lines", "xField": "ms" }), fields());
        assert!(html.contains("<path class=\"line") && !html.contains("<circle"));
        assert!(html.contains("<th scope=\"col\" translate=\"no\">ms</th>"));
        let manual = json!({ "mapping": "manual", "series": [
            { "x": { "matcher": { "options": "ms" } }, "y": { "matcher": { "options": "load" } } }] });
        assert!(drawn(draw, manual, fields()).contains("<td>load</td><td>30</td><td>3</td>"));
        assert!(drawn(draw, json!({}), vec![column("only", &[1.0])]).contains("No two number columns"));
        let long = vec![column("x", &[1.0; 1001]), column("y", &[2.0; 1001])];
        assert!(drawn(draw, json!({}), long).contains("Some are left out"));
    }
}
