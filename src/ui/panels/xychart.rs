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
    ui::{chart::number, options::Options},
};
use askama::Template as _;

const MAX_SERIES: usize = 8;
const MAX_POINTS: usize = 1000;

struct Line {
    x: String,
    name: String,
    /// Sorted by x for lines, in the order of the data for points.
    points: Vec<(f64, f64)>,
}

/// The (x column, y columns) asked for of one frame.
fn columns(frame: &Frame, options: &Value) -> Vec<(usize, usize)> {
    let numeric = |i: &usize| numbers(&frame.fields[*i]).is_some();
    let all: Vec<usize> = (0..frame.fields.len()).filter(numeric).collect();
    let named = |name: &Value| {
        all.iter()
            .copied()
            .find(|i| Some(frame.fields[*i].name.as_str()) == name.as_str())
    };
    if options["mapping"] == "manual" {
        let series = options["series"].as_array().into_iter().flatten();
        return series
            .filter_map(|s| {
                Some((
                    named(&s["x"]["matcher"]["options"])?,
                    named(&s["y"]["matcher"]["options"])?,
                ))
            })
            .collect();
    }
    let Some(x) = named(&options["xField"]).or_else(|| all.first().copied()) else {
        return Vec::new();
    };
    all.iter().copied().filter(|i| *i != x).map(|y| (x, y)).collect()
}

/// The series to draw, and whether any series or point had to be left out.
fn series(panel: &Panel, sorted: bool) -> (Vec<Line>, bool) {
    let mut out = Vec::new();
    let mut cut = false;
    for (_, frame) in panel.frames {
        for (x, y) in columns(frame, &panel.json["options"]) {
            let (Some(xs), Some(ys)) = (numbers(&frame.fields[x]), numbers(&frame.fields[y])) else {
                continue;
            };
            if out.len() == MAX_SERIES {
                return (out, true);
            }
            let mut points: Vec<(f64, f64)> = xs.iter().zip(ys).filter_map(|(x, y)| Some(((*x)?, y?))).collect();
            cut |= points.len() > MAX_POINTS;
            points.truncate(MAX_POINTS);
            if sorted {
                points.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
            let name = &frame.fields[y].name;
            out.push(Line {
                x: frame.fields[x].name.clone(),
                name: if panel.frames.len() > 1 && !frame.name.is_empty() {
                    format!("{} {name}", frame.name)
                } else {
                    name.clone()
                },
                points,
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
    let (Some(x), Some(y)) = (Scale::of(points().map(|p| p.0)), Scale::of(points().map(|p| p.1))) else {
        plot.note = "No two number columns to draw against each other".into();
        return plot.render();
    };
    if cut {
        plot.note = "Some are left out: at most 8 series of 1000 points are drawn.".into();
    }
    let written = Options::read(panel.json);
    plot.y_axis(&y, &|v| written.number(v));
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
        plot.legend.push((style, line.name.clone()));
        let mut path = String::new();
        for (i, (px, py)) in line.points.iter().enumerate() {
            let (left, top) = (x.at(*px), 100.0 - y.at(*py));
            if lines {
                let command = if i == 0 { 'M' } else { 'L' };
                let _ = write!(path, "{command}{:.1} {:.1}", left * 10.0, top * 10.0);
            }
            if let Some(r) = marks {
                plot.marks.push((style, pct(left), pct(top), r));
            }
            plot.rows.push(vec![line.name.clone(), number(*px), own.number(*py)]);
        }
        if lines {
            plot.paths.push((style, path));
        }
    }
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
    fn draws_points_or_lines_against_the_chosen_column() {
        let fields = || vec![column("load", &[3.0, 1.0, 2.0]), column("ms", &[30.0, 10.0, 20.0])];
        let html = drawn(draw, json!({}), fields());
        assert_eq!(html.matches("<circle").count(), 3);
        assert!(
            !html.contains("<path class=\"line") && html.contains("<th scope=\"col\">load</th>"),
            "{html}"
        );
        let html = drawn(draw, json!({ "show": "lines", "xField": "ms" }), fields());
        assert!(html.contains("<path class=\"line") && !html.contains("<circle"));
        assert!(html.contains("<th scope=\"col\">ms</th>"));
        let manual = json!({ "mapping": "manual", "series": [
            { "x": { "matcher": { "options": "ms" } }, "y": { "matcher": { "options": "load" } } }] });
        assert!(drawn(draw, manual, fields()).contains("<td>load</td><td>30</td><td>3</td>"));
        assert!(drawn(draw, json!({}), vec![column("only", &[1.0])]).contains("No two number columns"));
        let long = vec![column("x", &[1.0; 1001]), column("y", &[2.0; 1001])];
        assert!(drawn(draw, json!({}), long).contains("Some are left out"));
    }
}
