//! What the built-in source answers besides made-up numbers: the last messages of a live channel,
//! time regions and a search of dashboards and folders.
//! Main functions: measurements, regions, found. Side effects: None.

use chrono::{Datelike as _, NaiveTime, TimeDelta, TimeZone as _};
use serde_json::Value;

use super::query::Range;
use crate::frame::{Field, Frame, Values};

/// The last messages of a channel as columns: the time each arrived and every value named in them.
pub fn measurements(org_id: i64, query: &Value) -> Result<Vec<Frame>, String> {
    let channel = query["channel"].as_str().unwrap_or_default();
    if channel.is_empty() {
        return Err("Name a channel, such as stream/boiler".into());
    }
    let mut rows: Vec<(i64, Vec<(String, Value)>)> = Vec::new();
    for (at, message) in crate::live::recent(org_id, channel) {
        rows.extend(values_of(at, &message));
    }
    // `buffer` keeps only the newest messages.
    if let Some(most) = query["buffer"].as_u64().filter(|n| *n > 0) {
        let cut = rows.len().saturating_sub(usize::try_from(most).unwrap_or(usize::MAX));
        rows.drain(..cut);
    }
    let wanted: Vec<&str> = query["filter"]["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut names: Vec<&str> = Vec::new();
    for name in rows.iter().flat_map(|row| row.1.iter().map(|v| v.0.as_str())) {
        if !names.contains(&name) && (wanted.is_empty() || wanted.contains(&name)) {
            names.push(name);
        }
    }
    let mut fields = vec![Field::new(
        "time",
        Values::Time(rows.iter().map(|row| Some(row.0)).collect()),
    )];
    for name in names {
        let cells: Vec<Option<&Value>> = rows
            .iter()
            .map(|row| row.1.iter().find(|v| v.0 == name).map(|v| &v.1))
            .collect();
        let values = if cells.iter().flatten().all(|v| v.is_number()) {
            Values::Number(cells.iter().map(|v| v.and_then(Value::as_f64)).collect())
        } else {
            let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            Values::Text(cells.iter().map(|v| v.map(text)).collect())
        };
        fields.push(Field::new(name, values));
    }
    Ok(vec![Frame::new(channel, fields)])
}

/// The rows one message holds: an object is one, a list one each, text is read as line protocol.
fn values_of(at: i64, message: &Value) -> Vec<(i64, Vec<(String, Value)>)> {
    match message {
        Value::Array(list) => list.iter().flat_map(|item| values_of(at, item)).collect(),
        // A frame made from line protocol: one row for each of its own.
        Value::Object(map) if map.contains_key("schema") => rows_of(at, message),
        Value::Object(map) => vec![(at, map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())],
        // ponytail: no escapes or quoted spaces, a sender who needs them sends JSON.
        Value::String(lines) => lines
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let (_, fields) = (parts.next()?, parts.next()?);
                let stamp = parts.next().and_then(|n| n.parse::<i64>().ok());
                let values = fields.split(',').filter_map(|pair| {
                    let (name, value) = pair.split_once('=')?;
                    let number = value.trim_end_matches(['i', 'u']).parse::<f64>().ok();
                    let value = number.map_or_else(|| value.trim_matches('"').into(), Value::from);
                    Some((name.to_owned(), value))
                });
                Some((stamp.map_or(at, |ns| ns / 1_000_000), values.collect()))
            })
            .collect(),
        other => vec![(at, vec![("value".to_owned(), other.clone())])],
    }
}

fn rows_of(at: i64, frame: &Value) -> Vec<(i64, Vec<(String, Value)>)> {
    let fields = frame["schema"]["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let columns = &frame["data"]["values"];
    let rows = columns[0].as_array().map_or(0, Vec::len);
    (0..rows)
        .map(|row| {
            let (mut time, mut values) = (at, Vec::new());
            for (number, field) in fields.iter().enumerate() {
                let cell = columns[number][row].clone();
                match field["name"].as_str() {
                    Some("time") => time = cell.as_i64().unwrap_or(at),
                    Some(name) if !cell.is_null() => values.push((name.to_owned(), cell)),
                    _ => {}
                }
            }
            (time, values)
        })
        .collect()
}

/// The spans of the range that fall in a weekly time region, as `time` and `timeEnd`.
pub fn regions(query: &Value, range: Range) -> Result<Vec<Frame>, String> {
    let region = &query["timeRegion"];
    let zone: chrono_tz::Tz = match query["timezone"].as_str().unwrap_or_default() {
        "" | "utc" | "browser" => chrono_tz::UTC,
        named => named.parse().map_err(|_| format!("Unknown time zone {named}"))?,
    };
    let clock = |key: &str| match region[key].as_str().unwrap_or_default() {
        "" => Ok(None),
        typed => NaiveTime::parse_from_str(typed, "%H:%M")
            .map(Some)
            .map_err(|_| format!("'{typed}' is not a time such as 08:30")),
    };
    let day = |key: &str| region[key].as_u64().filter(|d| (1..=7).contains(d));
    let (from, to) = (clock("from")?, clock("to")?);
    let (first, last) = (day("fromDayOfWeek"), day("toDayOfWeek"));
    let date = |ms: i64| zone.timestamp_millis_opt(ms).single().map(|t| t.date_naive());
    let (Some(mut at), Some(end)) = (date(range.from), date(range.to)) else {
        return Err("Time range is not valid".into());
    };
    // A region that started before the range may still reach into it.
    at -= TimeDelta::days(7);
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    let midnight = NaiveTime::MIN;
    let late = NaiveTime::from_hms_opt(23, 59, 59).unwrap_or(midnight);
    while at <= end && starts.len() < 1000 {
        let weekday = u64::from(at.weekday().number_from_monday());
        if first.is_none_or(|d| d == weekday) {
            let start = at.and_time(from.unwrap_or(midnight));
            let stop = match last {
                Some(last) => {
                    let ahead = (last + 7 - weekday) % 7;
                    let stop = (at + TimeDelta::days(ahead as i64)).and_time(to.unwrap_or(late));
                    if stop < start { stop + TimeDelta::days(7) } else { stop }
                }
                None => {
                    let stop = at.and_time(to.unwrap_or(late));
                    if stop < start { stop + TimeDelta::days(1) } else { stop }
                }
            };
            let millis = |t| zone.from_local_datetime(&t).earliest().map(|t| t.timestamp_millis());
            if let (Some(start), Some(stop)) = (millis(start), millis(stop))
                && stop >= range.from
                && start <= range.to
            {
                starts.push(Some(start));
                ends.push(Some(stop));
            }
        }
        at += TimeDelta::days(1);
    }
    let fields = vec![
        Field::new("time", Values::Time(starts)),
        Field::new("timeEnd", Values::Time(ends)),
    ];
    Ok(vec![Frame::new("timeRegions", fields)])
}

/// What a search answered as a table.
pub fn found(items: &Value) -> Vec<Frame> {
    let items = items.as_array().map(Vec::as_slice).unwrap_or_default();
    let column = |name: &str, key: &str| {
        let text = |item: &Value| match &item[key] {
            Value::Array(list) => Some(list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
            value => value.as_str().map(str::to_owned),
        };
        Field::new(name, Values::Text(items.iter().map(text).collect()))
    };
    let fields = vec![
        column("name", "title"),
        column("kind", "type"),
        column("folder", "folderTitle"),
        column("tags", "tags"),
        column("uid", "uid"),
        column("url", "url"),
    ];
    vec![Frame::new("search", fields)]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn messages_become_columns_and_regions_fall_on_their_days() {
        crate::live::remember(9, "stream/boiler", &json!({ "heat": 70, "state": "on" }));
        crate::live::remember(9, "stream/boiler", &json!("boiler,room=a heat=71i 1700000000000000000"));
        let frames = measurements(9, &json!({ "channel": "stream/boiler" })).unwrap();
        let names: Vec<&str> = frames[0].fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["time", "heat", "state"]);
        assert!(matches!(&frames[0].fields[1].values, Values::Number(n) if n == &[Some(70.0), Some(71.0)]));
        assert!(
            measurements(8, &json!({ "channel": "stream/boiler" })).unwrap()[0]
                .fields
                .len()
                == 1
        );
        // Monday 2026-01-05 00:00 UTC, one week.
        let range = Range {
            from: 1_767_571_200_000,
            to: 1_767_571_200_000 + 7 * 86_400_000 - 1,
        };
        let query = json!({ "timeRegion": { "fromDayOfWeek": 2, "from": "08:00", "to": "17:00" } });
        let frames = regions(&query, range).unwrap();
        assert!(matches!(&frames[0].fields[0].values, Values::Time(t) if t == &[Some(1_767_686_400_000)]));
    }
}
