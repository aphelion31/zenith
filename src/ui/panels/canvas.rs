//! Shapes and texts placed by hand, each able to show a value from the data.
//! Dependencies: options. Main: `draw`, `editor`, `edit`. Side effects: None.

use std::collections::HashMap;

use askama::Template;
use serde_json::{Value, json};

use super::{
    Panel,
    canvas_style::{self, Dress, Line, dress, place},
    standard_look::look,
};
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
    link: Option<(String, String, bool)>,
    dress: Dress,
    tip: bool,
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
    links: Vec<Line>,
    /// The corner the view starts at.
    from: (f64, f64),
    zoom: bool,
    name: &'a str,
    /// The address of the editor of this panel, when editing from the panel is on.
    edit: Option<String>,
    cut: bool,
}

/// The newest value of the column or series with this name.
pub(super) fn latest(panel: &Panel, name: &str) -> Option<String> {
    panel.frames.iter().find_map(|(_, frame)| {
        let field = frame
            .fields
            .iter()
            .find(|f| !matches!(f.values, Values::Time(_)) && (f.name == name || frame.name == name))?;
        match &field.values {
            Values::Number(v) => v.iter().rev().flatten().find(|v| v.is_finite()).map(|v| v.to_string()),
            Values::Text(v) => v.iter().rev().flatten().next().cloned(),
            Values::Bool(v) => v.iter().rev().flatten().next().map(ToString::to_string),
            Values::Time(_) | Values::Json(_) | Values::Nested(_) => None,
        }
    })
}

fn element(panel: &Panel, options: &Options, item: &Value, board: (f64, f64)) -> Element {
    let kind = item["type"].as_str().unwrap_or_default();
    let config = &item["config"]["text"];
    let field = config["field"].as_str().filter(|_| config["mode"] == "field");
    let raw = match field {
        Some(field) => latest(panel, field),
        None => config["fixed"].as_str().map(str::to_owned),
    };
    let value = field.and(raw.as_deref()).and_then(|v| v.parse::<f64>().ok());
    let dressed = field.map(|field| look(panel, options, field, value, 0));
    let mut class = dressed.as_ref().map_or("", |d| d.class);
    let mut words = dressed.as_ref().map_or_else(String::new, |d| d.words.clone());
    if let Some(title) = dressed.as_ref().and_then(|d| d.title.as_deref()) {
        words = format!("{title} {words}").trim_end().to_owned();
    }
    let text = match field.and_then(|_| options.map(raw.as_deref())) {
        Some(mapped) => {
            class = mapped.1.class();
            mapped.0
        }
        None if field.is_some() => value
            .map(|v| options.number(v))
            .or(raw)
            .or_else(|| options.no_value.clone())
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
    let at = place(item, board, MAX_SIDE);
    Element {
        image,
        name: item["name"].as_str().unwrap_or(kind).to_owned(),
        round: matches!(kind, "ellipse" | "server"),
        shape: kind != "text" && !pictured,
        x: at.0,
        y: at.1,
        width: at.2,
        height: at.3,
        dress: dress(panel, options, item, at),
        tip: true,
        level: class,
        link: dressed.and_then(|d| d.link),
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
    let options = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    let stored = &panel.json["options"]["root"]["elements"];
    let problem = if stored.is_string() {
        "The elements are not valid JSON. Fix them in the panel."
    } else {
        "No elements yet. Add them in the panel."
    };
    let mut all = Vec::new();
    flatten(stored, (0.0, 0.0), 0, &mut all);
    let settings = &panel.json["options"];
    let grid = |key: &str, unit: f64, default: f64| {
        panel.json["gridPos"][key]
            .as_f64()
            .map_or(default, |n| (n * unit).clamp(1.0, MAX_SIDE))
    };
    let board = (grid("w", 48.0, 576.0), grid("h", 36.0, 288.0));
    let tooltips = settings["tooltip"]["mode"] != "none";
    let elements: Vec<Element> = all
        .iter()
        .take(MAX_ELEMENTS)
        .map(|(item, (left, top))| {
            let mut moved = (*item).clone();
            // Inside a frame the place is told from the corner of the frame.
            for (key, by) in [("left", left), ("top", top)] {
                if *by != 0.0 {
                    moved["placement"][key] = json!(moved["placement"][key].as_f64().unwrap_or(0.0) + by);
                }
            }
            let mut found = element(panel, &options, &moved, board);
            let one_click = settings["tooltip"]["disableForOneClick"] == true && found.link.is_some();
            found.tip = tooltips && !one_click;
            found
        })
        .collect();
    let rect = |e: &Element| (e.x, e.y, e.width, e.height);
    let links = elements
        .iter()
        .zip(&all)
        .flat_map(|(e, (item, _))| {
            let list = item["connections"].as_array().into_iter().flatten();
            list.map(move |c| (e, c))
        })
        .filter_map(|(e, c)| {
            let to = elements.iter().find(|t| c["targetName"] == t.name.as_str())?;
            Some(canvas_style::link(panel, &options, c, rect(e), rect(to)))
        })
        .take(MAX_ELEMENTS)
        .collect();
    let lowest = |of: fn(&Element) -> f64| elements.iter().map(of).fold(f64::INFINITY, f64::min);
    // Zoomed to what is there, the empty room before the first element is left out.
    let from = match settings["zoomToContent"] == true && !elements.is_empty() {
        true => (lowest(|e| e.x), lowest(|e| e.y)),
        false => (0.0, 0.0),
    };
    let edit = (settings["inlineEditing"] == true)
        .then(|| {
            let uid = panel.json["__page"]["uid"].as_str().unwrap_or_default();
            let id = panel.json["id"].as_u64().unwrap_or(0);
            let root = panel.page.root.as_deref()?;
            Some(format!("{root}/d/{uid}/panel/{id}"))
        })
        .flatten();
    View {
        links,
        from,
        zoom: settings["panZoom"] == true,
        name: settings["root"]["name"].as_str().unwrap_or_default(),
        edit,
        id: panel.id,
        title: panel.title,
        problem,
        width: elements.iter().map(|e| e.x + e.width - from.0).fold(1.0, f64::max) + 1.0,
        height: elements.iter().map(|e| e.y + e.height - from.1).fold(1.0, f64::max) + 1.0,
        elements,
        cut: all.len() > MAX_ELEMENTS,
    }
    .render()
}

const KINDS: [&str; 8] = [
    "rectangle",
    "ellipse",
    "text",
    "metric-value",
    "server",
    "image",
    "icon",
    "frame",
];

/// One element as the editor's boxes hold it.
struct Boxes {
    new: bool,
    kind: String,
    /// The kinds to choose from, with the stored one even when it is not among the usual.
    kinds: Vec<String>,
    name: String,
    text: String,
    field: String,
    path: String,
    left: f64,
    top: f64,
    width: f64,
    height: f64,
    to: String,
    style: Vec<(&'static str, &'static str, String)>,
}

#[derive(Template)]
#[template(path = "panel_canvas_editor.html")]
struct Editor {
    settings: Vec<(&'static str, &'static str, String)>,
    elements: Vec<Boxes>,
    width: f64,
    height: f64,
}

fn word(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn targets(item: &Value) -> impl Iterator<Item = &str> {
    let list = item["connections"].as_array().into_iter().flatten();
    list.filter_map(|c| c["targetName"].as_str())
}

fn boxes(item: &Value, new: bool) -> Boxes {
    let side = |key: &str, default: f64| item["placement"][key].as_f64().unwrap_or(default);
    let kind = word(&item["type"]);
    let mut kinds: Vec<String> = KINDS.map(str::to_owned).into();
    if !kind.is_empty() && !kinds.contains(&kind) {
        kinds.push(kind.clone());
    }
    let text = &item["config"]["text"];
    Boxes {
        new,
        kind,
        kinds,
        name: word(&item["name"]),
        text: word(&text["fixed"]),
        field: match text["mode"] == "field" {
            true => word(&text["field"]),
            false => String::new(),
        },
        path: word(&item["config"]["path"]["fixed"]),
        left: side("left", 0.0),
        top: side("top", 0.0),
        width: side("width", 120.0),
        height: side("height", 48.0),
        to: targets(item).collect::<Vec<_>>().join(", "),
        style: canvas_style::boxes(item),
    }
}

/// The boxes of the elements, with an empty set to add one.
pub fn editor(panel: &Value) -> askama::Result<String> {
    let stored = panel["options"]["root"]["elements"].as_array();
    let stored = stored.map_or(&[][..], Vec::as_slice);
    let mut elements: Vec<Boxes> = stored.iter().take(MAX_ELEMENTS).map(|e| boxes(e, false)).collect();
    let extent = |of: fn(&Boxes) -> f64| elements.iter().map(of).fold(0.0, f64::max).min(MAX_SIDE);
    // Room to drag into beyond the last element.
    let width = extent(|e| e.left + e.width).max(360.0) + 120.0;
    let height = extent(|e| e.top + e.height).max(200.0) + 120.0;
    if elements.len() < MAX_ELEMENTS {
        elements.push(boxes(&Value::Null, true));
    }
    Editor {
        settings: canvas_style::settings(&panel["options"]),
        elements,
        width,
        height,
    }
    .render()
}

/// Puts what was typed for one element into it. What has no box stays as it was.
fn write(item: &mut Value, typed: impl Fn(&str) -> String) {
    if !item.is_object() {
        *item = json!({});
    }
    item["type"] = json!(typed("type"));
    item["name"] = json!(typed("name"));
    for side in ["left", "top", "width", "height"] {
        if let Ok(n) = typed(side).parse::<f64>() {
            item["placement"][side] = json!(n.clamp(0.0, MAX_SIDE));
        }
    }
    let (text, field) = (typed("text"), typed("field"));
    if !field.is_empty() {
        item["config"]["text"]["mode"] = json!("field");
        item["config"]["text"]["field"] = json!(field);
    } else if !text.is_empty() || !item["config"]["text"].is_null() {
        item["config"]["text"]["mode"] = json!("fixed");
    }
    if !text.is_empty() || !item["config"]["text"]["fixed"].is_null() {
        item["config"]["text"]["fixed"] = json!(text);
    }
    let path = typed("path");
    if !path.is_empty() || !item["config"]["path"].is_null() {
        item["config"]["path"]["fixed"] = json!(path);
    }
    let to = typed("to");
    let kept: Vec<Value> = to
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let mut old = item["connections"].as_array().into_iter().flatten();
            old.find(|c| c["targetName"] == name)
                .cloned()
                .unwrap_or_else(|| json!({ "targetName": name }))
        })
        .collect();
    if !kept.is_empty() || !item["connections"].is_null() {
        item["connections"] = Value::Array(kept);
    }
}

/// Writes the editor's boxes into the elements the panel draws.
pub fn edit(panel: &mut Value, form: &HashMap<String, String>) {
    if !form.contains_key("o.el.0.type") {
        return;
    }
    if !panel["options"].is_object() {
        panel["options"] = json!({});
    }
    canvas_style::apply_settings(&mut panel["options"], |path| {
        form.get(&format!("o.set.{path}")).map(|v| v.trim().to_owned())
    });
    let stored = panel["options"]["root"]["elements"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // (order, element)
    let mut list: Vec<(i64, Value)> = Vec::new();
    let mut renamed = Vec::new();
    for at in 0..MAX_ELEMENTS {
        let typed = |key: &str| {
            let value = form.get(&format!("o.el.{at}.{key}"));
            value.map_or_else(String::new, |v| v.trim().to_owned())
        };
        let old = stored.get(at);
        if !form.contains_key(&format!("o.el.{at}.type")) {
            break;
        }
        // The empty set at the end, left alone.
        if typed("type").is_empty() || !typed("remove").is_empty() {
            continue;
        }
        let mut item = old.cloned().unwrap_or_else(|| json!({}));
        write(&mut item, typed);
        canvas_style::apply(&mut item, |path| {
            form.get(&format!("o.el.{at}.p.{path}")).map(|v| v.trim().to_owned())
        });
        if let Some(was) = old.and_then(|o| o["name"].as_str())
            && !was.is_empty()
            && item["name"] != was
        {
            renamed.push((was.to_owned(), item["name"].clone()));
        }
        let order = typed("order").parse().unwrap_or(i64::MAX);
        if !typed("copy").is_empty() {
            let mut copy = item.clone();
            copy["name"] = json!(format!("{} copy", typed("name")));
            for side in ["left", "top"] {
                copy["placement"][side] = json!(copy["placement"][side].as_f64().unwrap_or(0.0) + 20.0);
            }
            list.push((order, item));
            list.push((order, copy));
        } else {
            list.push((order, item));
        }
    }
    // Nothing typed into a panel without a list: text that did not parse stays to be fixed.
    if list.is_empty() && stored.is_empty() {
        return;
    }
    list.sort_by_key(|e| e.0);
    // Elements the editor did not show stay.
    list.extend(stored.into_iter().skip(MAX_ELEMENTS).map(|e| (i64::MAX, e)));
    // Connections follow a renamed element.
    for (_, item) in &mut list {
        for link in item["connections"].as_array_mut().into_iter().flatten() {
            if let Some((_, new)) = renamed.iter().find(|r| link["targetName"] == r.0.as_str()) {
                link["targetName"] = new.clone();
            }
        }
    }
    if !panel["options"]["root"].is_object() {
        panel["options"]["root"] = json!({});
    }
    panel["options"]["root"]["elements"] = list.into_iter().map(|e| e.1).collect();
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
    fn the_editor_moves_copies_orders_removes_and_follows_renames() {
        let mut panel = json!({ "type": "canvas", "options": { "root": { "elements": [
            { "type": "rectangle", "name": "a", "background": 1, "connections": [{ "targetName": "b", "color": 2 }] },
            { "type": "ellipse", "name": "b" }, { "type": "text", "name": "c" }] } } });
        let html = editor(&panel).unwrap();
        assert!(html.contains("name=\"o.el.3.type\"") && html.contains("data-canvas-editor"));
        let sent: HashMap<String, String> = [
            ("o.el.0.type", "rectangle"),
            ("o.el.0.name", "a"),
            ("o.el.0.to", "b"),
            ("o.el.0.left", "30"),
            ("o.el.0.order", "2"),
            ("o.el.1.type", "ellipse"),
            ("o.el.1.name", "db"),
            ("o.el.1.order", "1"),
            ("o.el.1.copy", "on"),
            ("o.el.2.type", "text"),
            ("o.el.2.remove", "on"),
            ("o.el.3.type", ""),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        edit(&mut panel, &sent);
        let list = &panel["options"]["root"]["elements"];
        let names: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert_eq!(names, ["db", "db copy", "a"]);
        assert_eq!(list[2]["placement"]["left"], 30.0);
        assert_eq!(list[2]["background"], 1);
        assert_eq!(list[2]["connections"], json!([{ "targetName": "db", "color": 2 }]));
    }

    #[test]
    fn frames_place_their_elements_inside_themselves() {
        let elements = json!([{ "type": "frame", "placement": { "left": 100, "top": 50 }, "elements": [
            { "type": "text", "placement": { "left": 10, "top": 5, "width": 20, "height": 10 } }] }]);
        let html = drawn(draw, json!({ "root": { "elements": elements } }), vec![]);
        assert!(
            html.contains("x=\"120\" y=\"60\"") && !html.contains("data-zoom"),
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
        assert_eq!(html.matches("class=\"link-line\"").count(), 1);
        assert!(drawn(draw, json!({}), vec![]).contains("No elements yet"));
        let many = vec![json!({ "type": "text" }); MAX_ELEMENTS + 1];
        assert!(drawn(draw, json!({ "root": { "elements": many } }), vec![]).contains("first 100 elements"));
        assert!(drawn(draw, json!({ "root": { "elements": "[{" } }), vec![]).contains("not valid JSON"));
    }
}
