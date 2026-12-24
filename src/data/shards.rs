//! Splitting a Loki query by `__stream_shard__`, the label Loki gives the parts of a large stream.
//! Only queries whose parts can be put together again are split: log queries, and sums of counts
//! and rates.

use serde_json::{Value, json};

const LABEL: &str = "__stream_shard__";
const PARTS: usize = 4;

/// Where the group opening at the start of `text` closes. Quoted text does not count.
fn closing(text: &str) -> Option<usize> {
    let (mut depth, mut quote, mut escaped) = (0, None, false);
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (Some(_), _) if escaped => escaped = false,
            (Some('"'), '\\') => escaped = true,
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The content of a group that is all of `text`.
fn group(text: &str) -> Option<&str> {
    let text = text.trim();
    let whole = text.starts_with('(') && closing(text) == Some(text.len() - 1);
    whole.then(|| text[1..text.len() - 1].trim())
}

/// `sum` or `sum by (..)` of a count or a rate, nothing around it.
fn additive_sum(expr: &str) -> bool {
    let Some(mut rest) = expr.trim().strip_prefix("sum") else {
        return false;
    };
    rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix("by").or_else(|| rest.strip_prefix("without")) {
        let after = after.trim_start();
        let Some(end) = closing(after).filter(|_| after.starts_with('(')) else {
            return false;
        };
        rest = &after[end + 1..];
    }
    group(rest).is_some_and(|inner| {
        ["count_over_time", "rate", "bytes_over_time", "bytes_rate"]
            .iter()
            .any(|name| inner.strip_prefix(name).and_then(group).is_some())
    })
}

/// The one stream selector of a query that may be split.
pub(super) fn selector(expr: &str) -> Option<&str> {
    let logs = expr.trim_start().starts_with('{');
    if !(logs || additive_sum(expr)) || expr.matches('{').count() != 1 || expr.contains(LABEL) {
        return None;
    }
    let start = expr.find('{')?;
    let end = start + expr[start..].find('}')?;
    Some(&expr[start..=end])
}

/// The queries that together answer `expr`: a few groups of shards, and the streams without one.
pub(super) fn queries(expr: &str, shards: &Value) -> Vec<String> {
    let found: Vec<&str> = shards
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|shard| !shard.is_empty() && shard.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let Some((head, tail)) = expr.split_once('{').filter(|_| !found.is_empty()) else {
        return vec![expr.to_owned()];
    };
    let comma = if tail.trim_start().starts_with('}') { "" } else { ", " };
    let with = |matcher: String| format!("{head}{{{matcher}{comma}{tail}");
    found
        .chunks(found.len().div_ceil(PARTS))
        .map(|part| with(format!("{LABEL}=~\"{}\"", part.join("|"))))
        .chain([with(format!("{LABEL}=\"\""))])
        .collect()
}

/// Adds the series of one part to those of the parts before it, point by point.
pub(super) fn add(total: &mut Value, mut data: Value) {
    let Some(known) = total["result"].as_array_mut() else {
        *total = data;
        return;
    };
    for item in data["result"].as_array_mut().into_iter().flat_map(std::mem::take) {
        let Some(other) = known.iter_mut().find(|other| other["metric"] == item["metric"]) else {
            known.push(item);
            continue;
        };
        let Some(values) = other["values"].as_array_mut() else {
            continue;
        };
        let at = |point: &Value| point[0].as_f64().unwrap_or_default();
        let number = |point: &Value| {
            point[1]
                .as_str()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or_default()
        };
        for point in item["values"].as_array().into_iter().flatten() {
            match values.binary_search_by(|have| at(have).total_cmp(&at(point))) {
                Ok(i) => values[i] = json!([point[0], (number(&values[i]) + number(point)).to_string()]),
                Err(i) => values.insert(i, point.clone()),
            }
        }
    }
}

/// Keeps the newest (or oldest) `limit` lines of all streams, as one query would have.
pub(super) fn trim(data: &mut Value, limit: u64, newest: bool) {
    let time = |pair: &Value| {
        pair[0]
            .as_str()
            .and_then(|t| t.parse::<u128>().ok())
            .unwrap_or_default()
    };
    let streams = data["result"].as_array().into_iter().flatten();
    let mut times: Vec<u128> = streams
        .flat_map(|s| s["values"].as_array().into_iter().flatten().map(time))
        .collect();
    let Some(last) = usize::try_from(limit).ok().and_then(|l| l.checked_sub(1)) else {
        return;
    };
    if last + 1 >= times.len() {
        return;
    }
    times.sort_unstable();
    if newest {
        times.reverse();
    }
    let cut = times[last];
    for stream in data["result"].as_array_mut().into_iter().flatten() {
        if let Some(values) = stream["values"].as_array_mut() {
            values.retain(|pair| if newest { time(pair) >= cut } else { time(pair) <= cut });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_queries_that_add_up_are_split() {
        assert_eq!(selector(r#"{a="1"} |= "x""#), Some(r#"{a="1"}"#));
        assert!(selector(r#"sum by (b) (rate({a="1"} |= "(" [5m]))"#).is_some());
        for expr in [
            r#"avg(rate({a="1"}[5m]))"#,
            r#"sum(rate({a="1"}[5m])) / 2"#,
            r#"sum(avg_over_time({a="1"} | unwrap b [5m]))"#,
            r#"rate({a="1"}[5m])"#,
        ] {
            assert_eq!(selector(expr), None, "{expr}");
        }
        let found = queries(r#"{a="1"}"#, &json!(["1", "2"]));
        assert_eq!(found[0], r#"{__stream_shard__=~"1", a="1"}"#);
        assert_eq!(found[2], r#"{__stream_shard__="", a="1"}"#);
    }

    #[test]
    fn parts_are_added_and_trimmed() {
        let part = |t: u32, v: &str| json!({ "result": [{ "metric": {}, "values": [[t, v]] }] });
        let mut total = Value::Null;
        add(&mut total, part(2, "1"));
        add(&mut total, part(1, "4"));
        add(&mut total, part(2, "2"));
        assert_eq!(total["result"][0]["values"], json!([[1, "4"], [2, "3"]]));
        let mut logs = json!({ "result": [{ "values": [["3", "c"], ["1", "a"]] }, { "values": [["2", "b"]] }] });
        trim(&mut logs, 2, true);
        assert_eq!(logs["result"][0]["values"], json!([["3", "c"]]));
        assert_eq!(logs["result"][1]["values"], json!([["2", "b"]]));
    }
}
