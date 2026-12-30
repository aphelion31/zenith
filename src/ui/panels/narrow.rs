//! The labels a chart shows as ad hoc filters of the dashboard: plain links that add a filter, its
//! opposite or a split by the label to the address. Main function: list. Side effects: none.

use std::collections::BTreeSet;

use askama::Template;

use super::super::{dashboards::encode, table::Page};
use crate::frame::{Frame, Values};

const KINDS: [&str; 7] = [
    "timeseries",
    "graph",
    "barchart",
    "piechart",
    "state-timeline",
    "status-history",
    "histogram",
];
const MAX_FILTERS: usize = 100;

#[derive(Template)]
#[template(
    source = r#"<details class="narrow"><summary>Filter the dashboard by a value</summary><ul>{% for (typed, only, without) in links %}<li><a class="link" href="{{ only }}">Only {{ typed }}</a> <a class="link" href="{{ without }}">Without {{ typed }}</a></li>{% endfor %}{% for (label, url) in splits %}<li><a class="link" href="{{ url }}">Split by {{ label }}</a></li>{% endfor %}</ul></details>"#,
    ext = "html"
)]
struct View {
    /// (label=value, the address with only it, the address without it)
    links: Vec<(String, String, String)>,
    /// (label, the address split by it), when the variable groups.
    splits: Vec<(String, String)>,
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
/// that reaches the panel's data source, `groups` whether it can also split by a label.
pub fn list(
    kind: &str,
    (variable, groups): (&str, bool),
    page: &Page,
    frames: &[(String, Frame)],
) -> askama::Result<String> {
    if !KINDS.contains(&kind) {
        return Ok(String::new());
    }
    let parameter = format!("var-{variable}");
    let kept: String = page
        .query
        .iter()
        .map(|(k, v)| format!("{}={}&", encode(k), encode(v)))
        .collect();
    let added = |typed: &str| format!("?{kept}{}={}", encode(&parameter), encode(typed));
    let found: Vec<(&str, &str)> = found(frames)
        .into_iter()
        // What the address could not say back as a filter is left out.
        .filter(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .take(MAX_FILTERS)
        .collect();
    let links: Vec<(String, String, String)> = found
        .iter()
        .map(|(name, value)| {
            let typed = format!("{name}={value}");
            let (only, without) = (added(&typed), added(&format!("{name}!={value}")));
            (typed, only, without)
        })
        .collect();
    let labels: BTreeSet<&str> = found.iter().filter(|_| groups).map(|(name, _)| *name).collect();
    let splits = labels
        .into_iter()
        .map(|name| (name.to_owned(), added(&format!("by {name}"))))
        .collect();
    if links.is_empty() {
        return Ok(String::new());
    }
    View { links, splits }.render()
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
        let html = list("timeseries", ("f", true), &page, &frames).unwrap();
        assert!(html.contains("Only job=api"), "{html}");
        assert!(
            html.contains("var-f=env%3Dprod") && html.contains("var-f=job%3Dapi"),
            "{html}"
        );
        assert!(
            html.contains("Without job=api") && html.contains("var-f=job%21%3Dapi"),
            "{html}"
        );
        assert!(
            html.contains("Split by job") && html.contains("var-f=by%20job"),
            "{html}"
        );
        let html = list("barchart", ("f", false), &page, &frames).unwrap();
        assert!(!html.contains("Split by"), "{html}");
        assert_eq!(list("gauge", ("f", true), &page, &frames).unwrap(), "");
    }
}
