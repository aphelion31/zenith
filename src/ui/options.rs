//! What a panel says about its numbers: the reducer, thresholds, value mappings and bounds.
//! Dependencies: serde_json, regex. Main: `Options::read`. Side effects: None.

use regex::Regex;
use serde_json::Value;

use super::chart::number;

/// How urgent a value is. Always shown with words too, never by colour alone.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Level {
    #[default]
    Plain,
    Ok,
    Warn,
    Bad,
}

impl Level {
    pub fn class(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Ok => "level-ok",
            Self::Warn => "level-warn",
            Self::Bad => "level-bad",
        }
    }

    /// Dashboard JSON names colours, Zenith reads them as urgency.
    pub fn of(color: &str, fallback: Self) -> Self {
        let color = color.to_ascii_lowercase();
        let has = |part: &str| color.contains(part);
        if has("red") {
            Self::Bad
        } else if has("orange") || has("yellow") {
            Self::Warn
        } else if has("green") {
            Self::Ok
        } else if has("blue") || has("purple") || has("text") || has("transparent") {
            Self::Plain
        } else {
            fallback
        }
    }
}

#[derive(Debug)]
pub struct Step {
    /// `None` is the base step, below every other one.
    pub from: Option<f64>,
    pub level: Level,
}

#[derive(Default)]
pub struct Options {
    calc: String,
    pub steps: Vec<Step>,
    percentage: bool,
    /// Whether a chart over time draws the threshold lines.
    pub lines: bool,
    mappings: Vec<Value>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    decimals: Option<usize>,
}

impl Options {
    pub fn read(panel: &Value) -> Self {
        let defaults = &panel["fieldConfig"]["defaults"];
        let steps = defaults["thresholds"]["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, step)| {
                let fallback = [Level::Ok, Level::Warn, Level::Bad][i.min(2)];
                Step {
                    from: step["value"].as_f64(),
                    level: Level::of(step["color"].as_str().unwrap_or_default(), fallback),
                }
            })
            .collect();
        Self {
            calc: panel["options"]["reduceOptions"]["calcs"][0]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            steps,
            percentage: defaults["thresholds"]["mode"] == "percentage",
            lines: defaults["custom"]["thresholdsStyle"]["mode"]
                .as_str()
                .is_some_and(|m| m != "off"),
            mappings: defaults["mappings"].as_array().cloned().unwrap_or_default(),
            min: defaults["min"].as_f64(),
            max: defaults["max"].as_f64(),
            decimals: defaults["decimals"].as_u64().map(|d| d.min(12) as usize),
        }
    }

    /// A value as the panel writes it.
    pub fn number(&self, value: f64) -> String {
        match self.decimals {
            Some(decimals) => format!("{value:.decimals$}"),
            None => number(value),
        }
    }

    /// Whether the panel chose a reducer other than the plain latest value.
    pub fn named_calc(&self) -> bool {
        matches!(self.calc.as_str(), "lastNotNull")
    }

    /// The name of the reducer, when it is not simply the latest value.
    pub fn calc_label(&self) -> Option<&'static str> {
        Some(match self.calc.as_str() {
            "first" | "firstNotNull" => "First",
            "min" => "Lowest",
            "max" => "Highest",
            "mean" => "Mean",
            "median" => "Median",
            "sum" => "Sum",
            "count" => "Count",
            "range" => "Range",
            "diff" | "delta" => "Change",
            _ => return None,
        })
    }

    /// One number for a series, `None` when it has nothing to say.
    pub fn reduce(&self, values: &[Option<f64>]) -> Option<f64> {
        let known: Vec<f64> = values.iter().copied().flatten().collect();
        let (first, last) = (*known.first()?, *known.last()?);
        let low = known.iter().copied().fold(f64::INFINITY, f64::min);
        let high = known.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let sum: f64 = known.iter().sum();
        Some(match self.calc.as_str() {
            "last" => return values.last().copied().flatten(),
            "first" => return values.first().copied().flatten(),
            "firstNotNull" => first,
            "min" => low,
            "max" => high,
            "mean" => sum / known.len() as f64,
            "median" => {
                let mut sorted = known.clone();
                sorted.sort_by(f64::total_cmp);
                let middle = sorted.len() / 2;
                if sorted.len().is_multiple_of(2) {
                    (sorted[middle - 1] + sorted[middle]) / 2.0
                } else {
                    sorted[middle]
                }
            }
            "sum" => sum,
            "count" => known.len() as f64,
            "range" => high - low,
            "diff" | "delta" => last - first,
            _ => last,
        })
    }

    /// The threshold value of a step in the units of the data.
    pub fn bound(&self, step: &Step) -> Option<f64> {
        let value = step.from?;
        if !self.percentage {
            return Some(value);
        }
        let (min, max) = (self.min.unwrap_or(0.0), self.max.unwrap_or(100.0));
        Some(min + (max - min) * value / 100.0)
    }

    /// The level of a value, with the words that go with it.
    pub fn level(&self, value: f64) -> (Level, String) {
        // With only a base step there is nothing to compare against.
        if self.steps.len() < 2 {
            return (Level::Plain, String::new());
        }
        let mut found = (Level::Plain, String::new());
        for (i, step) in self.steps.iter().enumerate() {
            match self.bound(step) {
                None => {
                    let next = self.steps.get(i + 1).and_then(|s| self.bound(s));
                    found = (step.level, next.map(|n| format!("below {n}")).unwrap_or_default());
                }
                Some(bound) if value >= bound => found = (step.level, format!("at or above {bound}")),
                Some(_) => {}
            }
        }
        found
    }

    /// The text a value mapping gives, with its level. `None` value is a missing reading.
    pub fn map(&self, value: Option<&str>) -> Option<(String, Level)> {
        let number = value.and_then(|v| v.parse::<f64>().ok());
        let shown = |result: &Value| {
            let level = Level::of(result["color"].as_str().unwrap_or_default(), Level::Plain);
            let text = result["text"].as_str().or(value).unwrap_or("No data");
            (text.to_owned(), level)
        };
        for mapping in &self.mappings {
            let options = &mapping["options"];
            let hit = match mapping["type"].as_str().unwrap_or_default() {
                "value" => value.and_then(|v| options.get(v)).map(shown),
                "range" => number
                    .filter(|n| {
                        options["from"].as_f64().is_none_or(|from| *n >= from)
                            && options["to"].as_f64().is_none_or(|to| *n <= to)
                    })
                    .map(|_| shown(&options["result"])),
                "regex" => value
                    .filter(|v| {
                        let pattern = options["pattern"].as_str().unwrap_or_default();
                        let pattern = pattern
                            .strip_prefix('/')
                            .and_then(|p| p.rsplit_once('/'))
                            .map_or(pattern, |p| p.0);
                        Regex::new(pattern).is_ok_and(|p| p.is_match(v))
                    })
                    .map(|_| shown(&options["result"])),
                "special" => {
                    let wanted = options["match"].as_str().unwrap_or_default();
                    let matched = match wanted {
                        "null" => value.is_none(),
                        "nan" => number.is_some_and(f64::is_nan),
                        "null+nan" => value.is_none() || number.is_some_and(f64::is_nan),
                        "empty" => value == Some(""),
                        "true" => value == Some("true"),
                        "false" => value == Some("false"),
                        _ => false,
                    };
                    matched.then(|| shown(&options["result"]))
                }
                _ => None,
            };
            if hit.is_some() {
                return hit;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn options(defaults: Value, calc: &str) -> Options {
        Options::read(
            &json!({ "fieldConfig": { "defaults": defaults }, "options": { "reduceOptions": { "calcs": [calc] } } }),
        )
    }

    #[test]
    fn reducers_skip_missing_values() {
        let values = [Some(4.0), None, Some(10.0), Some(1.0), None];
        for (calc, expected) in [
            ("", Some(1.0)),
            ("lastNotNull", Some(1.0)),
            ("last", None),
            ("first", Some(4.0)),
            ("min", Some(1.0)),
            ("max", Some(10.0)),
            ("mean", Some(5.0)),
            ("median", Some(4.0)),
            ("sum", Some(15.0)),
            ("count", Some(3.0)),
            ("range", Some(9.0)),
            ("diff", Some(-3.0)),
        ] {
            assert_eq!(options(json!({}), calc).reduce(&values), expected, "{calc}");
        }
        assert_eq!(options(json!({}), "max").reduce(&[None]), None);
    }

    #[test]
    fn thresholds_give_a_level_and_words() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "#EAB839", "value": 50 }, { "color": "dark-red", "value": 80 }]);
        let set = options(json!({ "thresholds": { "steps": steps } }), "");
        assert_eq!(set.level(10.0), (Level::Ok, "below 50".into()));
        assert_eq!(set.level(50.0), (Level::Warn, "at or above 50".into()));
        assert_eq!(set.level(99.0), (Level::Bad, "at or above 80".into()));
        let percent = options(
            json!({ "max": 200, "thresholds": { "mode": "percentage", "steps": steps } }),
            "",
        );
        assert_eq!(percent.level(120.0).0, Level::Warn);
        assert_eq!(options(json!({}), "").level(1.0).0, Level::Plain);
    }

    #[test]
    fn mappings_replace_values() {
        let set = options(
            json!({ "mappings": [
                { "type": "value", "options": { "1": { "text": "Up", "color": "green" } } },
                { "type": "range", "options": { "from": 5, "to": 9, "result": { "text": "Busy", "color": "orange" } } },
                { "type": "special", "options": { "match": "null", "result": { "text": "Silent" } } },
                { "type": "regex", "options": { "pattern": "/^err/", "result": { "text": "Failed", "color": "red" } } },
            ]}),
            "",
        );
        assert_eq!(set.map(Some("1")), Some(("Up".into(), Level::Ok)));
        assert_eq!(set.map(Some("7")), Some(("Busy".into(), Level::Warn)));
        assert_eq!(set.map(None), Some(("Silent".into(), Level::Plain)));
        assert_eq!(set.map(Some("error 2")), Some(("Failed".into(), Level::Bad)));
        assert_eq!(set.map(Some("2")), None);
    }
}
