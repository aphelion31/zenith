//! Shapes and texts placed by hand, each able to show a value from the data.
//! Dependencies: options. Main: `draw`. Side effects: None.

use askama::Template;
use serde_json::Value;

use super::Panel;
use crate::{
    frame::Values,
    ui::{options::Options, table::image_source},
};

const MAX_ELEMENTS: usize = 100;
const MAX_SIDE: f64 = 4000.0;

struct Element {
    name: String,
    round: bool,
    /// Boxes and ovals have an outline, a plain text does not.
    shape: bool,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    text: String,
    level: &'static str,
    words: String,
    /// The picture of an image or icon element the browser may load.
    image: Option<String>,
    /// Names of the elements it points to.
    to: Vec<String>,
}

#[derive(Template)]
#[template(path = "panel_canvas.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    problem: &'a str,
    width: f64,
    height: f64,
    elements: Vec<Element>,
    /// Lines between the middles of connected elements, as (x1, y1, x2, y2).
    links: Vec<(f64, f64, f64, f64)>,
    cut: bool,
}

/// The newest value of the column or series with this name.
fn latest(panel: &Panel, name: &str) -> Option<String> {
    panel.frames.iter().find_map(|(_, frame)| {
        let field = frame
            .fields
            .iter()
            .find(|f| !matches!(f.values, Values::Time(_)) && (f.name == name || frame.name == name))?;
        match &field.values {
            Values::Number(v) => v.iter().rev().flatten().find(|v| v.is_finite()).map(|v| v.to_string()),
            Values::Text(v) => v.iter().rev().flatten().next().cloned(),
            Values::Bool(v) => v.iter().rev().flatten().next().map(ToString::to_string),
            Values::Time(_) | Values::Nested(_) => None,
        }
    })
}

fn element(panel: &Panel, options: &Options, item: &Value) -> Element {
    let kind = item["type"].as_str().unwrap_or_default();
    let config = &item["config"]["text"];
    let place = &item["placement"];
    let side = |key: &str, default: f64| place[key].as_f64().unwrap_or(default).clamp(0.0, MAX_SIDE);
    let field = config["field"].as_str().filter(|_| config["mode"] == "field");
    let raw = match field {
        Some(field) => latest(panel, field),
        None => config["fixed"].as_str().map(str::to_owned),
    };
    let value = field.and(raw.as_deref()).and_then(|v| v.parse::<f64>().ok());
    let (mut level, words) = value.map(|v| options.level(v)).unwrap_or_default();
    let text = match field.and_then(|_| options.map(raw.as_deref())) {
        Some(mapped) => {
            level = mapped.1;
            mapped.0
        }
        None if field.is_some() => value
            .map(|v| options.number(v))
            .or(raw)
            .unwrap_or_else(|| "No data".into()),
        None => raw.unwrap_or_default(),
    };
    let pictured = matches!(kind, "image" | "icon");
    let path = item["config"]["path"]["fixed"].as_str().filter(|_| pictured);
    let image = path.and_then(|path| image_source(path, panel.page.root.as_deref()));
    let text = match (path, &image) {
        (Some(_), None) => "Picture from another site".into(),
        _ => text,
    };
    Element {
        image,
        name: item["name"].as_str().unwrap_or(kind).to_owned(),
        round: matches!(kind, "ellipse" | "server"),
        shape: kind != "text" && !pictured,
        x: side("left", 0.0),
        y: side("top", 0.0),
        width: side("width", 120.0),
        height: side("height", 48.0),
        level: level.class(),
        text,
        words,
        to: item["connections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["targetName"].as_str().map(str::to_owned))
            .collect(),
    }
}

/// Every element with the corner of the frames around it, outer ones first.
fn flatten<'a>(list: &'a Value, at: (f64, f64), depth: usize, out: &mut Vec<(&'a Value, (f64, f64))>) {
    for item in list.as_array().into_iter().flatten() {
        if out.len() > MAX_ELEMENTS {
            return;
        }
        out.push((item, at));
        let side = |key: &str| item["placement"][key].as_f64().unwrap_or(0.0).clamp(0.0, MAX_SIDE);
        if depth < 5 {
            let inner = (at.0 + side("left"), at.1 + side("top"));
            flatten(&item["elements"], inner, depth + 1, out);
        }
    }
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = Options::read(panel.json);
    let stored = &panel.json["options"]["root"]["elements"];
    let problem = if stored.is_string() {
        "The elements are not valid JSON. Fix them in the panel."
    } else {
        "No elements yet. Add them in the panel."
    };
    let mut all = Vec::new();
    flatten(stored, (0.0, 0.0), 0, &mut all);
    let elements: Vec<Element> = all
        .iter()
        .take(MAX_ELEMENTS)
        .map(|(item, (left, top))| {
            let mut found = element(panel, &options, item);
            found.x += left;
            found.y += top;
            found
        })
        .collect();
    let middle = |e: &Element| (e.x + e.width / 2.0, e.y + e.height / 2.0);
    let links = elements
        .iter()
        .flat_map(|e| e.to.iter().map(move |name| (e, name)))
        .filter_map(|(e, name)| {
            let (a, b) = (middle(e), middle(elements.iter().find(|t| t.name == *name)?));
            Some((a.0, a.1, b.0, b.1))
        })
        .take(MAX_ELEMENTS)
        .collect();
    View {
        links,
        id: panel.id,
        title: panel.title,
        problem,
        width: elements.iter().map(|e| e.x + e.width).fold(1.0, f64::max) + 1.0,
        height: elements.iter().map(|e| e.y + e.height).fold(1.0, f64::max) + 1.0,
        elements,
        cut: all.len() > MAX_ELEMENTS,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ui::panels::xychart::tests::{column, drawn};

    #[test]
    fn pictures_of_this_server_are_drawn_and_others_named() {
        let element = |url: &str| json!({ "type": "image", "config": { "path": { "fixed": url } } });
        let elements = json!([element("data:image/png;base64,AA=="), element("https://x.test/a.png")]);
        let html = drawn(draw, json!({ "root": { "elements": elements } }), vec![]);
        assert_eq!(html.matches("<image").count(), 1);
        assert!(
            html.contains("Picture from another site") && !html.contains("x.test"),
            "{html}"
        );
    }

    #[test]
    fn frames_place_their_elements_inside_themselves() {
        let elements = json!([{ "type": "frame", "placement": { "left": 100, "top": 50 }, "elements": [
            { "type": "text", "placement": { "left": 10, "top": 5, "width": 20, "height": 10 } }] }]);
        let html = drawn(draw, json!({ "root": { "elements": elements } }), vec![]);
        assert!(
            html.contains("x=\"120\" y=\"60\"") && html.contains("data-zoom"),
            "{html}"
        );
    }

    #[test]
    fn places_elements_and_fills_them_from_the_data() {
        let elements = json!([
            { "type": "text", "name": "Head", "config": { "text": { "mode": "fixed", "fixed": "<Pumps>" } },
              "placement": { "left": 0, "top": 0, "width": 100, "height": 20 },
              "connections": [{ "targetName": "Flow" }, { "targetName": "Nobody" }] },
            { "type": "ellipse", "name": "Flow", "config": { "text": { "mode": "field", "field": "flow" } },
              "placement": { "left": 100, "top": 40, "width": 80, "height": 40 } },
            { "type": "rectangle", "name": "Gone", "config": { "text": { "mode": "field", "field": "no" } } },
        ]);
        let html = drawn(
            draw,
            json!({ "root": { "elements": elements } }),
            vec![column("flow", &[1.0, 7.5])],
        );
        assert!(html.contains("viewBox=\"0 0 181 81\""), "{html}");
        assert!(html.contains(">7.5</text>") && html.contains("No data") && html.contains("&#60;Pumps&#62;"));
        assert_eq!(html.matches("<ellipse").count(), 1);
        assert_eq!(html.matches("<line").count(), 1);
        assert!(drawn(draw, json!({}), vec![]).contains("No elements yet"));
        let many = vec![json!({ "type": "text" }); MAX_ELEMENTS + 1];
        assert!(drawn(draw, json!({ "root": { "elements": many } }), vec![]).contains("first 100 elements"));
        assert!(drawn(draw, json!({ "root": { "elements": "[{" } }), vec![]).contains("not valid JSON"));
    }
}
