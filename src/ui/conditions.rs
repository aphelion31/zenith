//! Show and hide rules of panels, rows and tabs, and the time range a panel asks for itself.
//! Dependencies: ui::variables, data::query. Main functions: Rule::read, panel_range. Side effects: None.

use regex::Regex;
use serde_json::Value;

use super::variables::Variables;
use crate::data::query::{Range, duration};

/// A rule with everything but the data already decided.
pub struct Rule {
    show: bool,
    all: bool,
    /// What the variable and time range items said.
    known: Vec<bool>,
    /// For each data item, whether it wants data.
    data: Vec<bool>,
}

impl Rule {
    /// `conditionalRendering` of a panel, row or tab. `None` when it has none.
    pub fn read(group: &Value, vars: &Variables, range: Range) -> Option<Self> {
        let spec = &group["spec"];
        let mut rule = Self {
            show: spec["visibility"] != "hide",
            all: spec["condition"] != "or",
            known: Vec::new(),
            data: Vec::new(),
        };
        for item in spec["items"].as_array()? {
            let spec = &item["spec"];
            match item["kind"].as_str() {
                Some("ConditionalRenderingData") => rule.data.extend(spec["value"].as_bool()),
                Some("ConditionalRenderingVariable") => rule.known.extend(variable(spec, vars)),
                Some("ConditionalRenderingTimeRangeSize") => {
                    let most = spec["value"].as_str().and_then(duration);
                    let length = u128::try_from(range.to - range.from).unwrap_or_default();
                    rule.known.extend(most.map(|most| length <= most.as_millis()));
                }
                _ => {}
            }
        }
        Some(rule)
    }

    /// Whether the answer depends on what the queries return.
    pub fn waits_for_data(&self) -> bool {
        !self.data.is_empty()
    }

    /// An item that cannot be judged is left out, and a rule with nothing left shows.
    pub fn shows(&self, has_data: Option<bool>) -> bool {
        let data = self.data.iter().filter_map(|wanted| Some(has_data? == *wanted));
        let mut results = self.known.iter().copied().chain(data).peekable();
        if results.peek().is_none() {
            return true;
        }
        let met = if self.all {
            results.all(|r| r)
        } else {
            results.any(|r| r)
        };
        met == self.show
    }
}

fn variable(spec: &Value, vars: &Variables) -> Option<bool> {
    let (values, all) = vars.picked(spec["variable"].as_str()?)?;
    let wanted = spec["value"].as_str().unwrap_or_default();
    let operator = spec["operator"].as_str().unwrap_or("equals");
    let hit = match operator {
        "equals" | "notEquals" => values.contains(&wanted) || (all && wanted.eq_ignore_ascii_case("all")),
        "matches" | "notMatches" => {
            let pattern = Regex::new(wanted).ok()?;
            values.iter().any(|value| pattern.is_match(value))
        }
        _ => return None,
    };
    Some(hit != operator.starts_with("not"))
}

/// The range a panel queries: the dashboard's, unless the panel has `timeFrom` (a length that
/// ends now, only while the dashboard shows the present) or `timeShift` (moved into the past).
/// The second value says so on the panel.
pub fn panel_range(panel: &Value, mut range: Range, now: i64) -> (Range, Option<String>) {
    let asked = |key: &str| {
        let text = panel[key].as_str()?.trim();
        let text = text.strip_prefix("now-").unwrap_or(text);
        let ms = i64::try_from(duration(text)?.as_millis()).ok()?;
        Some((text, ms))
    };
    let mut said = Vec::new();
    if let Some((text, ms)) = asked("timeFrom")
        && now - range.to < 60_000
    {
        range.from = range.to.saturating_sub(ms).max(0);
        said.push(format!("Last {text}"));
    }
    if let Some((text, ms)) = asked("timeShift") {
        let ms = ms.min(range.from);
        (range.from, range.to) = (range.from - ms, range.to - ms);
        said.push(format!("Shifted {text} earlier"));
    }
    let said = (!said.is_empty() && panel["hideTimeOverride"] != true).then(|| said.join(", "));
    (range, said)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_panel_moves_its_own_time_range() {
        let now = 2_000_000_000;
        let found = |panel: Value, now: i64| {
            let range = Range {
                from: 1_000_000_000,
                to: 2_000_000_000,
            };
            let (range, said) = panel_range(&panel, range, now);
            (range.from, range.to, said)
        };
        assert_eq!(found(json!({}), now), (1_000_000_000, now, None));
        let last = found(json!({ "timeFrom": "now-1m" }), now);
        assert_eq!(last, (now - 60_000, now, Some("Last 1m".into())));
        // A dashboard that shows the past keeps its own range.
        let past = found(json!({ "timeFrom": "1m" }), now + 3_600_000);
        assert_eq!(past, (1_000_000_000, now, None));
        let shifted = found(json!({ "timeShift": "1m", "hideTimeOverride": true }), now);
        assert_eq!(shifted, (999_940_000, 1_999_940_000, None));
        assert_eq!(found(json!({ "timeShift": "soon" }), now), (1_000_000_000, now, None));
    }
}
