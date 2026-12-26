//! What a panel was given: its range, the shape of every result and its own JSON.
//! Dependencies: frame, askama. Main: `draw`. Side effects: None.

use askama::Template;

use super::Panel;
use crate::{
    frame::{Frame, Values},
    ui::chart::clock,
};

const MAX_FRAMES: usize = 20;
const MAX_SAMPLE: usize = 3;
const MAX_JSON: usize = 20_000;

struct Column<'a> {
    query: &'a str,
    frame: &'a str,
    name: &'a str,
    kind: &'static str,
    length: usize,
    sample: String,
}

#[derive(Template)]
#[template(path = "panel_debug.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    fails: bool,
    from: String,
    to: String,
    results: usize,
    columns: Vec<Column<'a>>,
    /// The panel JSON, when the whole of it is asked for.
    json: Option<String>,
    cut: bool,
    /// What the browser logs here: `events` or `cursor`, empty for neither.
    watch: &'a str,
    /// The counts the script keeps: (key, label).
    counters: Vec<(&'static str, &'static str)>,
}

fn sample<T>(values: &[Option<T>], show: impl Fn(&T) -> String) -> (usize, String) {
    let first: Vec<String> = values
        .iter()
        .take(MAX_SAMPLE)
        .map(|v| v.as_ref().map_or_else(|| "null".into(), &show))
        .collect();
    (values.len(), first.join(", "))
}

fn columns<'a>(query: &'a str, frame: &'a Frame) -> impl Iterator<Item = Column<'a>> {
    frame.fields.iter().map(move |field| {
        let (kind, (length, sample)) = match &field.values {
            Values::Time(v) => ("time", sample(v, ToString::to_string)),
            Values::Number(v) => ("number", sample(v, ToString::to_string)),
            Values::Text(v) => ("text", sample(v, |t| t.chars().take(40).collect())),
            Values::Bool(v) => ("true or false", sample(v, ToString::to_string)),
            Values::Json(v) => ("other", (v.len(), String::new())),
            Values::Nested(v) => ("results", (v.len(), String::new())),
        };
        Column {
            query,
            frame: &frame.name,
            name: &field.name,
            kind,
            length,
            sample,
        }
    })
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let mode = panel.json["options"]["mode"].as_str().unwrap_or("render");
    let mut cut = panel.frames.len() > MAX_FRAMES;
    let json = (mode == "State").then(|| {
        let mut own = panel.json.clone();
        if let Some(own) = own.as_object_mut() {
            own.remove("__page");
        }
        let text = serde_json::to_string_pretty(&own).unwrap_or_default();
        cut = text.chars().count() > MAX_JSON;
        text.chars().take(MAX_JSON).collect()
    });
    View {
        id: panel.id,
        title: panel.title,
        fails: mode == "ThrowError",
        from: clock(panel.range.0 / 1000, true),
        to: clock(panel.range.1 / 1000, true),
        results: panel.frames.len(),
        columns: panel
            .frames
            .iter()
            .take(MAX_FRAMES)
            .flat_map(|(query, frame)| columns(query, frame))
            .collect(),
        json,
        cut,
        counters: [
            ("render", "Renders"),
            ("dataChanged", "Data changed"),
            ("schemaChanged", "Columns changed"),
        ]
        .into_iter()
        .filter(|(key, _)| mode == "render" && panel.json["options"]["counters"][*key] != false)
        .collect(),
        watch: match mode {
            "events" | "cursor" => mode,
            _ => "",
        },
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::frame::Field;

    fn drawn(mode: Value) -> String {
        let frames = [(
            "A".to_owned(),
            Frame::new("up", vec![Field::new("value", Values::Number(vec![Some(1.5), None]))]),
        )];
        let json = json!({ "type": "debug", "options": { "mode": mode }, "__page": { "uid": "secretpage" } });
        draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Debug",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 60_000),
        })
        .unwrap()
    }

    #[test]
    fn shows_the_shape_of_results_the_panel_json_or_an_error() {
        let html = drawn(Value::Null);
        assert!(html.contains("number") && html.contains("1.5, null"), "{html}");
        let html = drawn(json!("State"));
        assert!(
            html.contains("&#34;debug&#34;") && !html.contains("secretpage"),
            "{html}"
        );
        assert!(drawn(json!("ThrowError")).contains("on purpose"));
        for mode in ["events", "cursor"] {
            assert!(drawn(json!(mode)).contains(&format!("data-debug=\"{mode}\"")));
        }
    }
}
