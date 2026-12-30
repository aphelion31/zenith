//! The transformations that reshape or compute whole frames: extractFields, fieldLookup,
//! joinByLabels, partitionByValues, prepareTimeSeries, regression, spatial, timeSeriesTable,
//! heatmap. Dependencies: regex, serde_json, data::places. Side effects: None.

use std::collections::BTreeMap;

use regex::Regex;
use serde_json::{Value, json};

use super::{cell, cells, display, find, height, like, mixed, reducer, text_of};
use crate::data::places;
use crate::frame::{Field, Frame, Labels, Values};

const MAX_COLUMNS: usize = 200;
const MAX_SERIES: usize = 2000;
const MAX_HEAT: usize = 100_000;

fn columns(names: Vec<String>, cells: Vec<Vec<Value>>) -> Vec<Field> {
    names
        .into_iter()
        .zip(cells)
        .map(|(name, cells)| Field::new(name, mixed(&cells)))
        .collect()
}

fn numbers(values: impl IntoIterator<Item = Option<f64>>) -> Values {
    Values::Number(values.into_iter().map(|v| v.filter(|v| v.is_finite())).collect())
}

fn readings(field: &Field) -> Vec<Option<f64>> {
    match &field.values {
        Values::Number(values) => values.clone(),
        Values::Time(values) => values.iter().map(|v| v.map(|v| v as f64)).collect(),
        Values::Bool(values) => values.iter().map(|v| v.map(|v| f64::from(u8::from(v)))).collect(),
        Values::Text(values) => values.iter().map(|v| v.as_deref()?.trim().parse().ok()).collect(),
        Values::Json(values) | Values::Nested(values) => values.iter().map(Value::as_f64).collect(),
    }
}

fn time_field(frame: &Frame) -> Option<&Field> {
    frame.fields.iter().find(|f| matches!(f.values, Values::Time(_)))
}

fn taken_at(field: &Field, rows: &[usize]) -> Field {
    let values: Vec<Value> = rows.iter().map(|&row| cell(field, row)).collect();
    like(field, &values)
}

// ---- extractFields

/// `a=1, b:"two words"` and the like.
fn pairs(text: &str) -> Option<Vec<(String, Value)>> {
    let pair = Regex::new(r#"([^\s=:,;&{}"']+|"[^"]*"|'[^']*')\s*[=:]\s*("[^"]*"|'[^']*'|[^\s,;&{}]*)"#).ok()?;
    let bare = |s: &str| s.trim_matches(['"', '\'']).to_owned();
    let found: Vec<(String, Value)> = pair
        .captures_iter(text)
        .map(|c| (bare(&c[1]), Value::String(bare(&c[2]))))
        .collect();
    (!found.is_empty()).then_some(found)
}

/// The value at `a.b[0].c`.
fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split(['.', '[', ']'])
        .filter(|part| !part.is_empty())
        .try_fold(value, |value, part| match value {
            Value::Array(list) => list.get(part.parse::<usize>().ok()?),
            _ => value.get(part.trim_matches(['"', '\''])),
        })
}

fn object(value: Value) -> Vec<(String, Value)> {
    match value {
        Value::Object(map) => map.into_iter().collect(),
        Value::Array(list) => list.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
        _ => Vec::new(),
    }
}

fn parse(text: &str, options: &Value, pattern: Option<&Regex>) -> Vec<(String, Value)> {
    let json = || {
        serde_json::from_str::<Value>(text)
            .ok()
            .filter(|v| v.is_object() || v.is_array())
            .map(object)
    };
    let split = || {
        let mark = options["delimiter"].as_str().filter(|d| !d.is_empty()).unwrap_or(",");
        let parts = text.trim().split(mark).map(str::trim).filter(|p| !p.is_empty());
        parts.map(|p| (p.to_owned(), json!(1.0))).collect()
    };
    let groups = || {
        let pattern = pattern?;
        let found = pattern.captures(text)?;
        let names = pattern.capture_names().flatten();
        Some(
            names
                .filter_map(|n| Some((n.to_owned(), json!(found.name(n)?.as_str()))))
                .collect(),
        )
    };
    match options["format"].as_str().unwrap_or("auto") {
        "json" => json().unwrap_or_default(),
        "kvp" => pairs(text).unwrap_or_default(),
        "delimiter" => split(),
        "regexp" => groups().unwrap_or_default(),
        _ => json().or_else(|| pairs(text)).unwrap_or_else(split),
    }
}

pub(super) fn extract_fields(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let Some(source) = options["source"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(frames);
    };
    let pattern = match options["regExp"].as_str().filter(|p| !p.is_empty()) {
        // JavaScript writes a named group `(?<name>`, which the engine here reads too.
        Some(text) => Some(crate::data::matchers::pattern(text)?),
        None => None,
    };
    let paths: Vec<(&str, &str)> = options["jsonPaths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let path = p["path"].as_str().filter(|p| !p.is_empty())?;
            Some((path, p["alias"].as_str().filter(|a| !a.is_empty()).unwrap_or(path)))
        })
        .collect();
    frames
        .into_iter()
        .map(|mut frame| {
            let Some(field) = find(&frame, source) else {
                return Ok(frame);
            };
            let rows = height(&frame);
            let (mut names, mut found): (Vec<String>, Vec<Vec<Value>>) = (Vec::new(), Vec::new());
            for row in 0..rows {
                let parsed = match cell(field, row) {
                    Value::Null => continue,
                    Value::String(text) => parse(&text, options, pattern.as_ref()),
                    other => object(other),
                };
                let parsed = if options["format"] == "json" && !paths.is_empty() {
                    let whole = Value::Object(parsed.into_iter().collect());
                    let pick = |path: &str| at(&whole, path).cloned().unwrap_or(json!("Not Found"));
                    paths
                        .iter()
                        .map(|(path, alias)| ((*alias).to_owned(), pick(path)))
                        .collect()
                } else {
                    parsed
                };
                for (name, value) in parsed {
                    let i = match names.iter().position(|n| *n == name) {
                        Some(i) => i,
                        None if names.len() >= MAX_COLUMNS => {
                            return Err("The field holds too many different keys".into());
                        }
                        None => {
                            names.push(name);
                            found.push(vec![Value::Null; rows]);
                            names.len() - 1
                        }
                    };
                    found[i][row] = value;
                }
            }
            let time = (options["keepTime"] == true)
                .then(|| time_field(&frame).cloned())
                .flatten();
            let mut out = match options["replace"] == true {
                true => Vec::new(),
                false => std::mem::take(&mut frame.fields),
            };
            if let Some(time) = time
                && !out.iter().any(|f| f.name == time.name)
            {
                out.insert(0, time);
            }
            for mut field in columns(names, found) {
                let name = field.name.clone();
                let mut n = 1;
                while out.iter().any(|f| f.name == field.name) {
                    field.name = format!("{name} {n}");
                    n += 1;
                }
                out.push(field);
            }
            frame.fields = out;
            Ok(frame)
        })
        .collect()
}

// ---- fieldLookup

/// After the chosen field come the columns of the place it names: a country, a state or an airport.
pub(super) fn field_lookup(mut frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let list = places::listed(&options["gazetteer"])?;
    let Some(wanted) = options["lookupField"].as_str() else {
        return Ok(frames);
    };
    for frame in &mut frames {
        let mut out = Vec::new();
        for field in std::mem::take(&mut frame.fields) {
            let chosen = field.name == wanted || display(&frame.name, &field) == wanted;
            let found: Option<Vec<_>> = chosen.then(|| {
                let named = |cell: &Value| text_of(cell).and_then(|text| list.find(&text));
                cells(&field).iter().map(named).collect()
            });
            out.push(field);
            for (i, name) in list.columns().into_iter().enumerate() {
                let Some(found) = &found else { break };
                let column: Vec<Value> = found
                    .iter()
                    .map(|place| place.as_ref().map_or(Value::Null, |place| place.cells[i].clone()))
                    .collect();
                out.push(Field::new(name, mixed(&column)));
            }
        }
        frame.fields = out;
    }
    Ok(frames)
}

// ---- joinByLabels

/// The labels that name a row, and the readings of each of its columns.
type Row = (Vec<String>, BTreeMap<usize, Vec<Value>>);

/// Labelled series as a table: the other labels name the row, the `value` label names the column.
pub(super) fn join_by_labels(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    if frames.is_empty() {
        return Ok(frames);
    }
    let value = options["value"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("No value label is set")?;
    let fields = || {
        let fields = frames.iter().flat_map(|f| &f.fields);
        fields.filter(|f| !f.labels.is_empty() && !matches!(f.values, Values::Time(_)))
    };
    let mut labels: Vec<&str> = Vec::new();
    for field in fields() {
        for name in field.labels.keys() {
            if !labels.contains(&name.as_str()) {
                labels.push(name);
            }
        }
    }
    if !labels.contains(&value) {
        return Err(format!("No result has the label '{value}'"));
    }
    let listed: Vec<&str> = options["join"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut join = if listed.is_empty() { labels } else { listed };
    join.retain(|name| *name != value);

    let mut names: Vec<String> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    for field in fields() {
        let Some(name) = field.labels.get(value) else {
            continue;
        };
        let column = names.iter().position(|n| n == name).unwrap_or_else(|| {
            names.push(name.clone());
            names.len() - 1
        });
        let key: Vec<String> = join
            .iter()
            .map(|l| field.labels.get(*l).cloned().unwrap_or_default())
            .collect();
        let row = rows.iter().position(|r| r.0 == key).unwrap_or_else(|| {
            rows.push((key, BTreeMap::new()));
            rows.len() - 1
        });
        rows[row].1.entry(column).or_default().extend(cells(field));
        if names.len() > MAX_COLUMNS || rows.len() > super::MAX_CELLS / MAX_COLUMNS {
            return Err("Joining by labels gives too large a table".into());
        }
    }
    let mut out = vec![Vec::new(); join.len() + names.len()];
    for (key, values) in &rows {
        // A series with several readings takes several rows.
        let depth = values.values().map(Vec::len).max().unwrap_or(0);
        for at in 0..depth {
            for (i, part) in key.iter().enumerate() {
                out[i].push(json!(part));
            }
            for i in 0..names.len() {
                let cell = values.get(&i).and_then(|v| v.get(at)).cloned().unwrap_or_default();
                out[join.len() + i].push(cell);
            }
        }
        if out.first().map_or(0, Vec::len) * out.len() > super::MAX_CELLS {
            return Err("Joining by labels gives too large a table".into());
        }
    }
    let all: Vec<String> = join.iter().map(|j| (*j).to_owned()).chain(names).collect();
    let mut frame = Frame::new("", columns(all, out));
    frame.ref_id = "joinByLabels".into();
    Ok(vec![frame])
}

// ---- partitionByValues

/// The first result split into one series for each combination of the chosen fields.
pub(super) fn partition_by_values(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let wanted: Vec<&str> = options["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(frame) = frames.first() else {
        return Ok(frames);
    };
    let is_key = |field: &Field| {
        wanted
            .iter()
            .any(|w| field.name == *w || display(&frame.name, field) == *w)
    };
    let keys: Vec<&Field> = frame.fields.iter().filter(|f| is_key(f)).collect();
    if keys.is_empty() {
        return Ok(frames);
    }
    let mut groups: Vec<(Vec<String>, Vec<usize>)> = Vec::new();
    let mut index = BTreeMap::new();
    for row in 0..height(frame) {
        let key: Vec<String> = keys
            .iter()
            .map(|f| text_of(&cell(f, row)).unwrap_or_else(|| "null".into()))
            .collect();
        let at = *index.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[at].1.push(row);
        if groups.len() > MAX_SERIES {
            return Err("Partitioning gives too many series".into());
        }
    }
    let naming = &options["naming"];
    let as_labels = naming["asLabels"].as_bool().unwrap_or(true);
    Ok(groups
        .into_iter()
        .map(|(key, rows)| {
            let mut name = frame.name.clone();
            if !as_labels {
                let equals = naming["separator1"].as_str().unwrap_or("=");
                let between = naming["separator2"].as_str().unwrap_or(" ");
                let parts: Vec<String> = keys
                    .iter()
                    .zip(&key)
                    .map(|(f, v)| match naming["withNames"] == true {
                        true => format!("{}{equals}{v}", f.name),
                        false => v.clone(),
                    })
                    .collect();
                name = parts.join(between);
                if naming["append"] == true && !frame.name.is_empty() {
                    name = format!("{} {name}", frame.name);
                }
            }
            let fields = frame
                .fields
                .iter()
                .filter(|f| options["keepFields"] == true || !is_key(f))
                .map(|f| {
                    let mut out = taken_at(f, &rows);
                    if as_labels {
                        out.labels
                            .extend(keys.iter().zip(&key).map(|(k, v)| (k.name.clone(), v.clone())));
                    }
                    out
                })
                .collect();
            let mut part = Frame::new(name, fields);
            part.ref_id = frame.ref_id.clone();
            part
        })
        .collect())
}

// ---- prepareTimeSeries

/// One (time, value) frame for each value field and combination of the text fields.
fn multi(frames: &[Frame]) -> Result<Vec<Frame>, String> {
    let mut out = Vec::new();
    for frame in frames {
        let Some(time) = time_field(frame) else {
            continue;
        };
        let words: Vec<&Field> = frame
            .fields
            .iter()
            .filter(|f| matches!(f.values, Values::Text(_)))
            .collect();
        let times = cells(time);
        let mut groups: Vec<(Labels, Vec<usize>)> = Vec::new();
        let mut index = BTreeMap::new();
        for (row, at) in times.iter().enumerate() {
            if at.is_null() {
                continue;
            }
            let labels: Labels = words
                .iter()
                .map(|f| (f.name.clone(), text_of(&cell(f, row)).unwrap_or_default()))
                .collect();
            let i = *index.entry(labels.clone()).or_insert_with(|| {
                groups.push((labels, Vec::new()));
                groups.len() - 1
            });
            groups[i].1.push(row);
        }
        for field in frame
            .fields
            .iter()
            .filter(|f| matches!(f.values, Values::Number(_) | Values::Bool(_)))
        {
            for (labels, rows) in &groups {
                let mut value = taken_at(field, rows);
                value.labels.extend(labels.clone());
                let mut series = Frame::new(frame.name.clone(), vec![taken_at(time, rows), value]);
                series.ref_id = frame.ref_id.clone();
                out.push(series);
                if out.len() > MAX_SERIES {
                    return Err("Preparing the series gives too many of them".into());
                }
            }
        }
    }
    Ok(out)
}

pub(super) fn prepare_time_series(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let series = multi(&frames)?;
    let format = options["format"].as_str().unwrap_or("multi");
    if series.is_empty() || matches!(format, "multi" | "many") {
        return Ok(series);
    }
    let times: Vec<Option<i64>> = series
        .iter()
        .flat_map(|f| match &f.fields[0].values {
            Values::Time(t) => t.clone(),
            _ => Vec::new(),
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if times.len().saturating_mul(series.len()) > super::MAX_CELLS {
        return Err("Preparing the series gives too large a table".into());
    }
    let at = |frame: &Frame| -> BTreeMap<Option<i64>, Value> {
        match &frame.fields[0].values {
            Values::Time(t) => t.iter().copied().zip(cells(&frame.fields[1])).collect(),
            _ => BTreeMap::new(),
        }
    };
    let mut out = Frame::new(
        "",
        vec![Field::new(
            series[0].fields[0].name.clone(),
            Values::Time(times.clone()),
        )],
    );
    out.ref_id = series[0].ref_id.clone();
    if format == "wide" {
        for one in &series {
            let held = at(one);
            let column: Vec<Value> = times.iter().map(|t| held.get(t).cloned().unwrap_or_default()).collect();
            out.fields.push(like(&one.fields[1], &column));
        }
        return Ok(vec![out]);
    }
    // Long: a row per time and labels, a column per label and per value name.
    let mut labels: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for one in &series {
        for name in one.fields[1].labels.keys() {
            if !labels.contains(name) {
                labels.push(name.clone());
            }
        }
        if !names.contains(&one.fields[1].name) {
            names.push(one.fields[1].name.clone());
        }
    }
    let mut rows: BTreeMap<(Option<i64>, Vec<String>), BTreeMap<usize, Value>> = BTreeMap::new();
    for one in &series {
        let field = &one.fields[1];
        let key: Vec<String> = labels
            .iter()
            .map(|l| field.labels.get(l).cloned().unwrap_or_default())
            .collect();
        let column = names.iter().position(|n| *n == field.name).unwrap_or(0);
        for (time, value) in at(one) {
            rows.entry((time, key.clone())).or_default().insert(column, value);
        }
    }
    out.fields = vec![Field::new(
        series[0].fields[0].name.clone(),
        Values::Time(rows.keys().map(|k| k.0).collect()),
    )];
    for (i, name) in labels.iter().enumerate() {
        let column = rows.keys().map(|k| Some(k.1[i].clone())).collect();
        out.fields.push(Field::new(name.clone(), Values::Text(column)));
    }
    for (i, name) in names.iter().enumerate() {
        let column: Vec<Value> = rows.values().map(|r| r.get(&i).cloned().unwrap_or_default()).collect();
        out.fields.push(Field::new(name.clone(), mixed(&column)));
    }
    Ok(vec![out])
}

// ---- regression

/// The coefficients of the least squares polynomial of `degree`, lowest power first.
fn fit(points: &[(f64, f64)], degree: usize) -> Option<Vec<f64>> {
    let n = degree + 1;
    if points.len() < n {
        return None;
    }
    let mut table = vec![vec![0.0; n + 1]; n];
    for &(x, y) in points {
        let powers: Vec<f64> = (0..n).map(|i| x.powi(i as i32)).collect();
        for row in 0..n {
            for column in 0..n {
                table[row][column] += powers[row] * powers[column];
            }
            table[row][n] += powers[row] * y;
        }
    }
    for i in 0..n {
        let pivot = (i..n).max_by(|&a, &b| table[a][i].abs().total_cmp(&table[b][i].abs()))?;
        table.swap(i, pivot);
        if table[i][i].abs() < 1e-12 {
            return None;
        }
        for row in 0..n {
            if row != i {
                let factor = table[row][i] / table[i][i];
                for column in i..=n {
                    table[row][column] -= factor * table[i][column];
                }
            }
        }
    }
    Some((0..n).map(|i| table[i][n] / table[i][i]).collect())
}

pub(super) fn regression(mut frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let (Some(x_name), Some(y_name)) = (options["xFieldName"].as_str(), options["yFieldName"].as_str()) else {
        return Ok(frames);
    };
    let Some(frame) = frames.iter().find(|f| find(f, y_name).is_some()) else {
        return Ok(frames);
    };
    let x = find(frame, x_name).ok_or("The X and Y fields must be in the same result")?;
    let Some(y) = find(frame, y_name) else {
        return Ok(frames);
    };
    let degree = match options["modelType"].as_str() {
        Some("polynomial") => options["degree"].as_u64().unwrap_or(2).clamp(1, 6) as usize,
        Some("linear") | None => 1,
        Some(other) => return Err(format!("Zenith has no '{other}' trend model")),
    };
    let count = options["predictionCount"].as_u64().unwrap_or(100).clamp(2, 10_000) as usize;
    let across = readings(x);
    let low = across.iter().copied().flatten().reduce(f64::min);
    let high = across.iter().copied().flatten().reduce(f64::max);
    let (Some(low), Some(high)) = (low, high) else {
        return Ok(frames);
    };
    // Centred and scaled, so that milliseconds do not swamp the powers.
    let middle = (low + high) / 2.0;
    let half = ((high - low) / 2.0).max(f64::EPSILON);
    let points: Vec<(f64, f64)> = across
        .iter()
        .zip(readings(y))
        .filter_map(|(x, y)| Some((((*x)? - middle) / half, y?)))
        .collect();
    let Some(curve) = fit(&points, degree) else {
        return Ok(frames);
    };
    let step = (high - low) / (count - 1) as f64;
    let at: Vec<f64> = (0..count)
        .map(|i| if i + 1 == count { high } else { low + step * i as f64 })
        .collect();
    let predicted = at.iter().map(|x| {
        let x = (x - middle) / half;
        Some(curve.iter().rev().fold(0.0, |sum, c| sum * x + c))
    });
    let along = match x.values {
        Values::Time(_) => Values::Time(at.iter().map(|x| Some(x.round() as i64)).collect()),
        _ => numbers(at.iter().map(|x| Some(*x))),
    };
    let name = if degree == 1 {
        "Linear regression"
    } else {
        "Polynomial regression"
    };
    let mut trend = Frame::new(
        name,
        vec![
            Field::new(x.name.clone(), along),
            Field::new(format!("{} predicted", display(&frame.name, y)), numbers(predicted)),
        ],
    );
    trend.ref_id = "regression".into();
    frames.push(trend);
    Ok(frames)
}

// ---- spatial

/// Where the rows of a result are.
struct Located {
    /// What a line through all of them is called.
    name: String,
    /// Read from shapes the result holds, not from coordinates or names.
    drawn: bool,
    shapes: Vec<Option<Value>>,
}

/// The shape of each row, from the columns the location settings name or the usual ones.
fn located(frame: &Frame, source: &Value) -> Result<Option<Located>, String> {
    let column = |part: &str, usual: &[&str]| {
        let chosen = source[part].as_str().filter(|c| !c.is_empty());
        frame.fields.iter().find(|f| match chosen {
            Some(chosen) => f.name == chosen,
            None => usual.iter().any(|u| f.name.eq_ignore_ascii_case(u)),
        })
    };
    let texts = |f: &Field| cells(f).iter().map(text_of).collect::<Vec<_>>();
    let mode = source["mode"].as_str().unwrap_or("auto");
    if (mode == "auto" || source["wkt"].is_string())
        && let Some(field) = column("wkt", &["wkt", "geometry", "line"])
    {
        let found: Vec<_> = texts(field).iter().map(|t| places::shape(t.as_deref()?)).collect();
        if found.iter().any(Option::is_some) {
            return Ok(Some(Located {
                name: field.name.clone(),
                drawn: true,
                shapes: found,
            }));
        }
    }
    let points = |name: &str, found: Vec<Option<(f64, f64)>>| {
        Ok(Some(Located {
            name: name.to_owned(),
            drawn: false,
            shapes: found.into_iter().map(|at| at.map(places::point)).collect(),
        }))
    };
    if matches!(mode, "auto" | "coords")
        && let (Some(lat), Some(lon)) = (
            column("latitude", &["latitude", "lat"]),
            column("longitude", &["longitude", "lon", "lng"]),
        )
    {
        let at = readings(lat).into_iter().zip(readings(lon)).map(|(a, b)| a.zip(b));
        return points("Line", at.collect());
    }
    if matches!(mode, "auto" | "geohash")
        && let Some(hash) = column("geohash", &["geohash"])
    {
        let at = texts(hash).iter().map(|h| places::geohash(h.as_deref()?)).collect();
        return points(&hash.name, at);
    }
    if matches!(mode, "auto" | "lookup")
        && let Some(code) = column("lookup", &["country", "country_code"])
    {
        let list = places::listed(&source["gazetteer"])?;
        let at = texts(code).iter().map(|c| Some(list.find(c.as_deref()?)?.at)).collect();
        return points("Geometry", at);
    }
    Ok(None)
}

/// Prepares coordinates, computes headings, distances and areas, and draws lines through the rows
/// or from each row to a second place. Shapes travel as well-known text, which maps read.
pub(super) fn spatial(mut frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let action = options["action"].as_str().unwrap_or("prepare");
    let calc = options["calculate"]["calc"].as_str().unwrap_or("heading");
    let op = options["modify"]["op"].as_str().unwrap_or_default();
    for frame in &mut frames {
        let Some(Located { name, drawn, shapes }) = located(frame, &options["source"])? else {
            continue;
        };
        let at: Vec<Option<(f64, f64)>> = shapes.iter().map(|s| places::centre(s.as_ref()?)).collect();
        match (action, op) {
            ("modify", "asLine") => {
                let line = places::written(&places::line(at.into_iter().flatten()));
                frame.fields = vec![Field::new(name, Values::Text(vec![Some(line)]))];
                continue;
            }
            ("modify", "lineBuilder") => {
                let Some(target) = located(frame, &options["modify"]["target"])? else {
                    continue;
                };
                let lines = at.into_iter().zip(target.shapes).map(|(from, to)| {
                    let to = places::centre(&to?)?;
                    Some(places::written(&places::line([from?, to])))
                });
                let lines = Values::Text(lines.collect());
                frame.fields.insert(0, Field::new("Geometry", lines));
                continue;
            }
            ("modify", _) => continue,
            _ => {}
        }
        let has = |name: &str| frame.fields.iter().any(|f| f.name.eq_ignore_ascii_case(name));
        if !drawn && !has("latitude") && !has("lat") {
            frame
                .fields
                .push(Field::new("latitude", numbers(at.iter().map(|p| p.map(|p| p.0)))));
            frame
                .fields
                .push(Field::new("longitude", numbers(at.iter().map(|p| p.map(|p| p.1)))));
        }
        if action == "calculate" {
            let measured =
                |by: fn(&Value) -> f64| -> Vec<Option<f64>> { shapes.iter().map(|s| s.as_ref().map(by)).collect() };
            let found = match calc {
                "distance" => measured(places::length),
                "area" => measured(places::area),
                _ => headings(&at),
            };
            let name = options["calculate"]["field"].as_str().unwrap_or(calc);
            frame.fields.push(Field::new(name, numbers(found)));
        }
    }
    Ok(frames)
}

/// Degrees from each place to the next one, the last place keeps those before it.
fn headings(at: &[Option<(f64, f64)>]) -> Vec<Option<f64>> {
    if at.len() == 1 {
        return vec![Some(0.0)];
    }
    let mut heading = vec![None; at.len()];
    for i in 1..at.len() {
        if let (Some(from), Some(to)) = (at[i - 1], at[i]) {
            let degrees = (to.1 - from.1).atan2(to.0 - from.0).to_degrees();
            let degrees = Some(degrees.rem_euclid(360.0));
            heading[i - 1] = degrees;
            heading[i] = degrees;
        }
    }
    heading
}

// ---- timeSeriesTable

/// One table per query: a row per series with its labels and a trend cell.
pub(super) fn time_series_table(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let mut queries: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for frame in &frames {
        let series = time_field(frame).is_some() && frame.fields.iter().any(|f| matches!(f.values, Values::Number(_)));
        if !series {
            out.push(frame.clone());
        } else if !queries.contains(&frame.ref_id) {
            queries.push(frame.ref_id.clone());
        }
    }
    for query in queries {
        let own = &options[&query];
        let stat = own["stat"].as_str().unwrap_or("lastNotNull");
        let mine = || frames.iter().filter(|f| f.ref_id == query);
        let values = || {
            mine().flat_map(|f| {
                f.fields
                    .iter()
                    .filter(|v| matches!(v.values, Values::Number(_)))
                    .map(move |v| (f, v))
            })
        };
        let mut labels: Vec<&String> = Vec::new();
        for (_, field) in values() {
            for name in field.labels.keys() {
                if !labels.contains(&name) {
                    labels.push(name);
                }
            }
        }
        let mut words: Vec<Vec<Option<String>>> = vec![Vec::new(); labels.len()];
        let mut trends = Vec::new();
        for (frame, field) in values() {
            let time = match own["timeField"].as_str().filter(|t| !t.is_empty()) {
                Some(name) => find(frame, name),
                None => time_field(frame),
            };
            let Some(time) = time else {
                continue;
            };
            // The value comes first, a sparkline reads the first column of numbers.
            let inner = Frame::new(frame.name.clone(), vec![field.clone(), time.clone()]);
            let mut trend = inner.to_json(&query);
            trend["value"] = reducer(stat, &cells(field))?;
            trends.push(trend);
            for (i, label) in labels.iter().enumerate() {
                words[i].push(Some(field.labels.get(*label).cloned().unwrap_or_default()));
            }
        }
        let mut fields: Vec<Field> = labels
            .iter()
            .zip(words)
            .map(|(name, v)| Field::new((*name).clone(), Values::Text(v)))
            .collect();
        fields.push(Field::new(format!("Trend #{query}"), Values::Nested(trends)));
        let mut table = Frame::new("", fields);
        table.ref_id = query;
        out.push(table);
    }
    Ok(out)
}

// ---- heatmap

/// The widest round step that is not wider than `approx`.
fn round_step(approx: f64, time: bool) -> f64 {
    if time {
        const STEPS: [f64; 33] = [
            1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1e3, 5e3, 1e4, 1.5e4, 2e4, 3e4, 6e4, 3e5, 6e5, 9e5,
            1.2e6, 1.8e6, 3.6e6, 7.2e6, 1.08e7, 1.44e7, 2.16e7, 2.88e7, 4.32e7, 8.64e7, 1.728e8, 6.048e8, 2.592e9,
            3.1536e10,
        ];
        return STEPS.iter().rev().copied().find(|s| *s <= approx).unwrap_or(1.0);
    }
    if !(approx.is_finite() && approx > 0.0) {
        return 1.0;
    }
    let ten = 10f64.powf(approx.log10().floor());
    [5.0, 2.5, 2.0, 1.0]
        .iter()
        .map(|m| m * ten)
        .find(|s| *s <= approx)
        .unwrap_or(ten)
}

/// A duration such as `30s` or `5m` in milliseconds, or a plain number.
fn size(value: &Value, time: bool) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    let text = value.as_str()?.trim();
    if !time {
        return text.parse().ok();
    }
    let at = text.find(|c: char| c.is_alphabetic()).unwrap_or(text.len());
    let unit = match &text[at..] {
        "" | "ms" => 1.0,
        "s" => 1e3,
        "m" => 6e4,
        "h" => 3.6e6,
        "d" => 8.64e7,
        "w" => 6.048e8,
        _ => return None,
    };
    Some(text[..at].parse::<f64>().ok()? * unit)
}

/// (lowest bucket, step, number of buckets) across `values`.
fn axis(values: &[f64], settings: &Value, time: bool, usual: f64) -> (f64, f64, usize) {
    let low = values.iter().copied().fold(f64::INFINITY, f64::min);
    let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let given = size(&settings["value"], time && settings["mode"] == "size").filter(|v| *v > 0.0);
    let step = match given {
        Some(step) if settings["mode"] == "size" => step,
        given => round_step((high - low) / (given.unwrap_or(usual) - 1.0).max(1.0), time),
    };
    let first = (low / step).floor() * step;
    let count = (((high / step).floor() * step - first) / step).round() as usize;
    (first, step, count.saturating_add(1))
}

/// Counts the readings of all series into time and value buckets.
pub(super) fn heatmap(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let scale = &options["yBuckets"]["scale"];
    // On a logarithmic scale the value buckets split each power of the base.
    let base = (scale["type"] == "log").then(|| scale["log"].as_f64().filter(|b| *b > 1.0).unwrap_or(2.0));
    let mut points = Vec::new();
    let mut name = None;
    for frame in &frames {
        let Some(time) = time_field(frame) else {
            continue;
        };
        let times = readings(time);
        for field in frame.fields.iter().filter(|f| matches!(f.values, Values::Number(_))) {
            name.get_or_insert_with(|| display(&frame.name, field).to_owned());
            for (x, y) in times.iter().zip(readings(field)) {
                if let (Some(x), Some(y)) = (*x, y)
                    && y.is_finite()
                    && (base.is_none() || y > 0.0)
                {
                    points.push((x, base.map_or(y, |b| y.log(b))));
                }
            }
        }
    }
    let Some(name) = name.filter(|_| !points.is_empty()) else {
        return Err("A heatmap needs series with times and numbers".into());
    };
    let across: Vec<f64> = points.iter().map(|p| p.0).collect();
    let up: Vec<f64> = points.iter().map(|p| p.1).collect();
    let (x0, x_step, x_count) = axis(&across, &options["xBuckets"], true, 20.0);
    let (y0, y_step, y_count) = match base {
        Some(_) => {
            let step = 1.0
                / size(&options["yBuckets"]["value"], false)
                    .filter(|v| *v >= 1.0)
                    .unwrap_or(1.0);
            let low = up.iter().copied().fold(f64::INFINITY, f64::min);
            let high = up.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let first = (low / step).floor() * step;
            (first, step, ((high / step).floor() - (low / step).floor()) as usize + 1)
        }
        None => axis(&up, &options["yBuckets"], false, 10.0),
    };
    if x_count.saturating_mul(y_count) > MAX_HEAT {
        return Err("The heatmap would have too many cells".into());
    }
    let mut counts = vec![0.0; x_count * y_count];
    for (x, y) in points {
        let i = (((x / x_step).floor() * x_step - x0) / x_step).round() as usize;
        let j = (((y / y_step).floor() * y_step - y0) / y_step).round() as usize;
        counts[i.min(x_count - 1) * y_count + j.min(y_count - 1)] += 1.0;
    }
    let cells = || (0..x_count).flat_map(|i| (0..y_count).map(move |j| (i, j)));
    let times = cells().map(|(i, _)| Some((x0 + i as f64 * x_step) as i64)).collect();
    let lows = cells().map(|(_, j)| {
        let y = y0 + j as f64 * y_step;
        Some(base.map_or(y, |b| b.powf(y)))
    });
    let mut out = Frame::new(
        name,
        vec![
            Field::new("xMin", Values::Time(times)),
            Field::new("yMin", numbers(lows)),
            Field::new("Count", numbers(counts.into_iter().map(Some))),
        ],
    );
    out.ref_id = frames.first().map(|f| f.ref_id.clone()).unwrap_or_default();
    let mut all = vec![out];
    if options["keepOriginalData"] == true {
        all.extend(frames);
    }
    Ok(all)
}
