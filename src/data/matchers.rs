//! Which fields and frames a `{ "id", "options" }` matcher of a dashboard speaks about. One place
//! for panel overrides and transformations.
//! Dependencies: regex, serde_json. Main functions: field, frame, needs_data. Side effects: None.

use regex::Regex;
use serde_json::Value;

use super::reducers;

/// A field as a matcher sees it. What a caller does not have stays at its default, and a matcher
/// that needs it then matches nothing.
#[derive(Default)]
pub struct Subject<'a> {
    /// The name as written and the name as shown.
    pub names: [&'a str; 2],
    /// `time`, `number`, `string`, `boolean` or `frame`.
    pub kind: &'a str,
    pub ref_id: &'a str,
    /// The readings, for `byValue`.
    pub values: &'a [Option<f64>],
    /// First field of its frame, and first time field of its frame.
    pub first: bool,
    pub first_time: bool,
}

/// A pattern written bare or between slashes, with `i` for any case.
pub fn pattern(text: &str) -> Result<Regex, String> {
    let (body, flags) = text
        .strip_prefix('/')
        .and_then(|rest| rest.rsplit_once('/'))
        .unwrap_or((text, ""));
    let body = match flags.contains('i') {
        true => format!("(?i){body}"),
        false => body.to_owned(),
    };
    Regex::new(&body).map_err(|_| format!("'{text}' is not a regular expression"))
}

fn listed(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str)
}

fn children(options: &Value) -> impl Iterator<Item = &Value> {
    options.as_array().into_iter().flatten()
}

/// Whether deciding about a field takes more than its name, type and query.
pub fn needs_data(matcher: &Value) -> bool {
    let options = &matcher["options"];
    match matcher["id"].as_str().unwrap_or_default() {
        "byValue" | "first" | "firstTimeField" => true,
        "allMatch" | "anyMatch" => children(options).any(needs_data),
        "invertMatch" => needs_data(options),
        _ => false,
    }
}

pub fn field(matcher: &Value, subject: &Subject) -> Result<bool, String> {
    let options = &matcher["options"];
    let named = |wanted: &str| subject.names.contains(&wanted);
    Ok(match matcher["id"].as_str().unwrap_or("byName") {
        "byName" => options.as_str().is_some_and(named),
        "byNames" => listed(&options["names"]).any(named) != (options["mode"] == "exclude"),
        "byRegexp" => {
            let text = options.as_str().or_else(|| options["pattern"].as_str());
            pattern(text.unwrap_or_default())?.is_match(subject.names[1])
        }
        "byRegexpOrNames" => {
            let text = options["pattern"].as_str().filter(|text| !text.is_empty());
            listed(&options["names"]).any(named)
                || match text {
                    Some(text) => pattern(text)?.is_match(subject.names[1]),
                    None => false,
                }
        }
        "byType" => options.as_str() == Some(subject.kind),
        // Written as a list, or as a comma separated line in the editor.
        "byTypes" => match options.as_str() {
            Some(line) => line.split(',').any(|kind| kind.trim() == subject.kind),
            None => listed(options).any(|kind| kind == subject.kind),
        },
        "numeric" => subject.kind == "number",
        "time" => subject.kind == "time",
        "first" => subject.first,
        "firstTimeField" => subject.first_time,
        "byFrameRefID" => options.as_str() == Some(subject.ref_id),
        "byValue" => by_value(options, subject.values),
        "alwaysMatch" => true,
        "neverMatch" => false,
        "invertMatch" => !field(options, subject)?,
        "allMatch" => {
            for child in children(options) {
                if !field(child, subject)? {
                    return Ok(false);
                }
            }
            true
        }
        "anyMatch" => {
            for child in children(options) {
                if field(child, subject)? {
                    return Ok(true);
                }
            }
            false
        }
        other => return Err(format!("Zenith has no '{other}' matcher")),
    })
}

/// `{ reducer, op, value }`: the field reduced to one number and compared.
fn by_value(options: &Value, values: &[Option<f64>]) -> bool {
    let reducer = options["reducer"].as_str().unwrap_or_default();
    let Some(Some(found)) = reducers::apply(reducer, values) else {
        return false;
    };
    if matches!(reducer, "allIsNull" | "allIsZero") {
        return found == 1.0;
    }
    let Some(against) = options["value"]
        .as_f64()
        .or_else(|| options["value"].as_str()?.trim().parse().ok())
    else {
        return false;
    };
    match options["op"].as_str().unwrap_or("eq") {
        "eq" => found == against,
        "neq" => found != against,
        "gt" => found > against,
        "gte" => found >= against,
        "lt" => found < against,
        "lte" => found <= against,
        _ => false,
    }
}

/// A matcher on a whole frame. `index` counts the frames of the result from 0.
pub fn frame(matcher: &Value, name: &str, ref_id: &str, index: usize) -> Result<bool, String> {
    let options = &matcher["options"];
    Ok(match matcher["id"].as_str().unwrap_or_default() {
        "byName" => pattern(options.as_str().unwrap_or_default())?.is_match(name),
        // `/.../`, `A|B`, or one name as it is.
        "byRefId" | "byFrameRefID" => {
            let wanted = options.as_str().unwrap_or_default();
            if wanted.starts_with('/') {
                pattern(wanted)?.is_match(ref_id)
            } else {
                wanted.split('|').any(|one| one == ref_id)
            }
        }
        "byIndex" => options
            .as_u64()
            .or_else(|| options.as_str()?.trim().parse().ok())
            .is_some_and(|wanted| wanted == index as u64),
        "alwaysMatch" => true,
        "neverMatch" => false,
        "invertMatch" => !frame(options, name, ref_id, index)?,
        "allMatch" => {
            for child in children(options) {
                if !frame(child, name, ref_id, index)? {
                    return Ok(false);
                }
            }
            true
        }
        "anyMatch" => {
            for child in children(options) {
                if frame(child, name, ref_id, index)? {
                    return Ok(true);
                }
            }
            false
        }
        other => return Err(format!("Zenith has no '{other}' matcher")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row of the list against three fields `time`, `cpu` (1, 3) and `host`, or against the
    /// frames `web`/A and `db`/B.
    #[test]
    fn every_matcher_of_the_list_picks_what_it_says() {
        let fields = [
            ("time", "time", vec![Some(1000.0), Some(2000.0)]),
            ("cpu", "number", vec![Some(1.0), Some(3.0)]),
            ("host", "string", vec![None, None]),
        ];
        let frames = [("web", "A"), ("db", "B")];
        let mut seen = 0;
        for line in include_str!("../../docs/parity/matchers.tsv").lines() {
            let columns: Vec<&str> = line.split('\t').collect();
            // Value matchers are run through filterByValue in the transformation tests.
            if line.starts_with('#') || columns[1] == "value" || columns[2] != "done" {
                continue;
            }
            let matcher: Value = serde_json::from_str(columns[3]).unwrap_or_else(|_| panic!("{line}"));
            let picked: Vec<&str> = match columns[1] {
                "frame" => frames
                    .iter()
                    .enumerate()
                    .filter(|(i, (name, ref_id))| frame(&matcher, name, ref_id, *i).unwrap())
                    .map(|(_, f)| f.0)
                    .collect(),
                _ => fields
                    .iter()
                    .enumerate()
                    .filter(|(i, (name, kind, values))| {
                        let subject = Subject {
                            names: [name, name],
                            kind,
                            ref_id: "A",
                            values,
                            first: *i == 0,
                            first_time: *kind == "time",
                        };
                        field(&matcher, &subject).unwrap()
                    })
                    .map(|(_, f)| f.0)
                    .collect(),
            };
            assert_eq!(picked.join(","), columns[4], "{line}");
            seen += 1;
        }
        assert!(seen > 20);
    }
}
