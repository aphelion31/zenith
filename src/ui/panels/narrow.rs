//! Values of a state timeline, status history or histogram as ad hoc filters of the dashboard:
//! plain links that add one to the address. Main function: list. Side effects: none.

use std::collections::BTreeSet;

use askama::Template;

use super::super::{dashboards::encode, table::Page};
use crate::frame::{Frame, Values};

const KINDS: [&str; 3] = ["state-timeline", "status-history", "histogram"];
const MAX_FILTERS: usize = 100;

#[derive(Template)]
#[template(
    source = r#"<details class="narrow"><summary>Filter the dashboard by a value</summary><ul>{% for (typed, url) in links %}<li><a class="link" href="{{ url }}">Only {{ typed }}</a></li>{% endfor %}</ul></details>"#,
    ext = "html"
)]
struct View {
    links: Vec<(String, String)>,
}

/// The names and values the series of a panel carry: their labels, and the words of text fields
/// that have none.
fn found(frames: &[(String, Frame)]) -> BTreeSet<(&str, &str)> {
    let mut found = BTreeSet::new();
    for field in frames.iter().flat_map(|(_, frame)| &frame.fields) {
        let labels = field.labels.iter().filter(|(name, _)| *name != "__name__");
        found.extend(labels.map(|(name, value)| (name.as_str(), value.as_str())));
        if let Values::Text(words) = &field.values
            && field.labels.is_empty()
        {
            found.extend(words.iter().flatten().map(|word| (field.name.as_str(), word.as_str())));
        }
        if found.len() > MAX_FILTERS {
            break;
        }
    }
    found
}

/// The links of one panel, empty for other panel types. `variable` is the ad hoc filter variable
/// that reaches the panel's data source.
pub fn list(kind: &str, variable: &str, page: &Page, frames: &[(String, Frame)]) -> askama::Result<String> {
    if !KINDS.contains(&kind) {
        return Ok(String::new());
    }
    let parameter = format!("var-{variable}");
    let kept: String = page
        .query
        .iter()
        .map(|(k, v)| format!("{}={}&", encode(k), encode(v)))
        .collect();
    let links: Vec<(String, String)> = found(frames)
        .into_iter()
        // What the address could not say back as a filter is left out.
        .filter(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .take(MAX_FILTERS)
        .map(|(name, value)| {
            let typed = format!("{name}={value}");
            let url = format!("?{kept}{}={}", encode(&parameter), encode(&typed));
            (typed, url)
        })
        .collect();
    if links.is_empty() {
        return Ok(String::new());
    }
    View { links }.render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Field;

    #[test]
    fn a_series_label_adds_a_filter_and_keeps_the_address() {
        let mut up = Field::new("Value", Values::Number(vec![Some(1.0)]));
        up.labels.insert("job".into(), "api".into());
        let frames = vec![("A".to_owned(), Frame::new("", vec![up]))];
        let page = Page {
            query: vec![("var-f".into(), "env=prod".into())],
            ..Page::default()
        };
        let html = list("state-timeline", "f", &page, &frames).unwrap();
        assert!(html.contains("Only job=api"), "{html}");
        assert!(
            html.contains("var-f=env%3Dprod") && html.contains("var-f=job%3Dapi"),
            "{html}"
        );
        assert_eq!(list("gauge", "f", &page, &frames).unwrap(), "");
    }
}
