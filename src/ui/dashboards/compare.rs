//! A time series panel beside an earlier period: the choice of how far back, the shift that makes
//! the old readings line up with the new ones, and what changed.
//! Dependencies: askama, options, chart. Main: `chosen`, `earlier`, `view`. Side effects: None.

use askama::Template;
use serde_json::{Value, json};

use crate::{
    data::query::Range,
    ui::{chart::Series, conditions, options::Level, table},
};

/// How far back, as the choice and its words.
const SPANS: [(&str, &str); 4] = [
    ("previous", "The period before"),
    ("1d", "A day before"),
    ("7d", "A week before"),
    ("30d", "A month before"),
];

#[derive(Template)]
#[template(path = "panel_compare.html")]
struct View<'a> {
    name: String,
    /// The rest of the address, which choosing keeps.
    kept: Vec<&'a (String, String)>,
    choices: Vec<(&'static str, &'static str, bool)>,
    /// (class, series, latest now, latest then, difference).
    changes: Vec<(String, String, String, String, String)>,
}

fn name(panel: &Value) -> String {
    format!("compare{}", panel["id"].as_u64().unwrap_or_default())
}

/// Whether the panel offers to compare.
pub fn offered(panel: &Value) -> bool {
    panel["options"]["timeCompare"]["timeCompare"] == true
}

/// How far back the reader or the panel asks to look.
pub fn chosen(panel: &Value, page: &table::Page) -> Option<String> {
    let name = name(panel);
    let asked = page.query.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
    asked
        .or_else(|| panel["timeCompare"].as_str().map(str::to_owned))
        .filter(|span| offered(panel) && !span.is_empty())
}

/// The range to ask again, and how many seconds its times move forward to line up.
pub fn earlier(span: &str, range: Range, now: i64) -> Option<(Range, i64)> {
    let back = match span {
        "previous" => format!("{}s", (range.to - range.from) / 1000),
        other => other.to_owned(),
    };
    let (moved, _) = conditions::panel_range(&json!({ "timeShift": back }), range, now);
    (moved.from < range.from).then_some((moved, (range.from - moved.from) / 1000))
}

/// The choice, and for each series how its latest reading differs from the earlier one.
pub fn view(
    panel: &Value,
    page: &table::Page,
    now: &[Series],
    before: &[Series],
    number: impl Fn(f64) -> String,
) -> askama::Result<String> {
    let name = name(panel);
    let span = chosen(panel, page).unwrap_or_default();
    let latest = |s: &Series| s.points.iter().rev().find_map(|p| p.1.filter(|v| v.is_finite()));
    let colour = panel["options"]["timeCompare"]["colorMode"]
        .as_str()
        .unwrap_or("standard");
    let changes = now
        .iter()
        .zip(before)
        .enumerate()
        .filter_map(|(i, (new, old))| {
            let (new_value, old_value) = (latest(new)?, latest(old)?);
            let change = new_value - old_value;
            let rose = match colour {
                "inverted" => -change,
                _ => change,
            };
            let class = match colour {
                "same_as_value" => format!("s{}", i % crate::ui::chart::STYLES),
                _ if rose > 0.0 => Level::Ok.class().to_owned(),
                _ if rose < 0.0 => Level::Bad.class().to_owned(),
                _ => String::new(),
            };
            let signed = format!("{}{}", if change > 0.0 { "+" } else { "" }, number(change));
            Some((class, new.name.clone(), number(new_value), number(old_value), signed))
        })
        .collect();
    View {
        kept: page.query.iter().filter(|(k, _)| *k != name).collect(),
        choices: SPANS.map(|(v, words)| (v, words, v == span)).into(),
        name,
        changes,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_back_one_period_and_says_what_changed() {
        let range = Range {
            from: 7_200_000,
            to: 10_800_000,
        };
        let (moved, forward) = earlier("previous", range, 0).unwrap();
        assert_eq!((moved.from, moved.to, forward), (3_600_000, 7_200_000, 3600));
        assert!(earlier("nonsense", range, 0).is_none());

        let panel = json!({ "id": 4, "options": { "timeCompare": { "timeCompare": true, "colorMode": "inverted" } } });
        let page = table::Page {
            query: vec![("compare4".into(), "1d".into())],
            root: None,
            ..table::Page::default()
        };
        let series = |v: f64| {
            vec![Series {
                row_of: None,
                name: "a".into(),
                points: vec![(1, Some(v))],
            }]
        };
        let html = view(&panel, &page, &series(5.0), &series(2.0), |v| v.to_string()).unwrap();
        assert!(html.contains("+3") && html.contains(Level::Bad.class()), "{html}");
    }
}
