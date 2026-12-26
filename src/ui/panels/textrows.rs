//! A text panel that writes its text once for every row of a result.
//! Dependencies: markdown. Main: `draw`. Side effects: None.

use serde_json::json;

use super::Panel;
use crate::{
    frame::{Field, Values},
    ui::{chart::clock, markdown},
};

/// Rows shown at most.
const MOST: usize = 100;

fn value(field: &Field, row: usize) -> String {
    match &field.values {
        Values::Time(v) => v.get(row).copied().flatten().map(|t| clock(t / 1000, true)),
        Values::Number(v) => v.get(row).copied().flatten().map(|n| n.to_string()),
        Values::Text(v) => v.get(row).cloned().flatten(),
        Values::Bool(v) => v.get(row).copied().flatten().map(|b| b.to_string()),
        Values::Json(v) => v.get(row).map(ToString::to_string),
        Values::Nested(_) => None,
    }
    .unwrap_or_default()
}

/// A value as text that stays text in the way the panel is read.
fn quoted(value: &str, mode: &str) -> String {
    match mode {
        "html" => ammonia::clean_text(value),
        "markdown" => value
            .chars()
            .flat_map(|c| [c.is_ascii_punctuation().then_some('\\'), Some(c)])
            .flatten()
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect(),
        _ => value.to_owned(),
    }
}

/// `template` with `${__data.fields.name}` replaced, each value once so that it is never read again.
fn filled(template: &str, fields: &[Field], row: usize, mode: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("${__data.fields.")
        && let Some((name, after)) = after.split_once('}')
    {
        out.push_str(before);
        match fields.iter().find(|f| f.name == name) {
            Some(field) => out.push_str(&quoted(&value(field, row), mode)),
            None => out.push_str(&format!("${{__data.fields.{name}}}")),
        }
        rest = after;
    }
    out + rest
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = &panel.json["options"];
    let mode = options["mode"].as_str().unwrap_or("markdown");
    let content = options["content"].as_str().unwrap_or_default();
    let index = options["frameIndex"].as_u64().unwrap_or(0) as usize;
    let Some((_, frame)) = panel.frames.get(index).or_else(|| panel.frames.first()) else {
        return Ok("<p class=\"muted\">No data</p>".into());
    };
    let rows = frame.fields.first().map_or(0, |f| match &f.values {
        Values::Time(v) => v.len(),
        Values::Number(v) => v.len(),
        Values::Text(v) => v.len(),
        Values::Bool(v) => v.len(),
        Values::Json(v) | Values::Nested(v) => v.len(),
    });
    let size = options["pageSize"].as_u64().filter(|n| *n > 0);
    let shown = rows.min(size.map_or(MOST, |n| (n as usize).min(MOST)));
    let mut out = String::new();
    for row in 0..shown {
        let mut one = panel.json.clone();
        one["options"]["content"] = json!(filled(content, &frame.fields, row, mode));
        let (raw, html) = markdown::panel(&one);
        match html {
            Some(html) => out.push_str(&format!("<div class=\"prose\">{html}</div>")),
            None => out.push_str(&format!("<pre><code>{}</code></pre>", ammonia::clean_text(raw))),
        }
    }
    if shown < rows {
        out.push_str(&format!(
            "<p class=\"muted\">Showing the first {shown} of {rows} rows</p>"
        ));
    }
    Ok(out)
}
