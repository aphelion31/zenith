//! Transformations of query results: pure functions from frames to frames, configured the way
//! dashboard JSON writes them (`{ "id": ..., "options": ..., "disabled": ... }`).

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use chrono::DateTime;
use regex::Regex;
use serde_json::{Value, json};

use super::{matchers, reducers};
use crate::frame::{Field, Frame, Labels, Values};

mod config;
mod more;
mod smoothing;

const MAX_STEPS: usize = 20;
const MAX_CELLS: usize = 1_000_000;

#[cfg(test)]
pub fn apply(frames: Vec<Frame>, transformations: &[Value]) -> Result<Vec<Frame>, String> {
    apply_with(frames, transformations, &mut Vec::new())
}

/// `apply` that also collects the field options `configFromData` reads from a query, as panel
/// overrides.
pub fn apply_with(
    mut frames: Vec<Frame>,
    transformations: &[Value],
    overrides: &mut Vec<Value>,
) -> Result<Vec<Frame>, String> {
    if transformations.len() > MAX_STEPS {
        return Err("Too many transformations".into());
    }
    for step in transformations.iter().filter(|step| step["disabled"] != true) {
        // Exemplars pass every step untouched, else a join or a reduce would mix them into the data.
        let (marks, rest): (Vec<Frame>, Vec<Frame>) = frames.into_iter().partition(|frame| frame.exemplar);
        let (id, options) = (step["id"].as_str().unwrap_or_default(), &step["options"]);
        // A step may be limited to some results, the others pass as they are.
        let (rest, aside) = match step["filter"]["id"].is_string() {
            true => limited(rest, &step["filter"])?,
            false => (rest, Vec::new()),
        };
        frames = if id == "configFromData" {
            let mut rest = rest;
            overrides.extend(config::overrides(&mut rest, options)?);
            rest
        } else if id == "rowsToFields" {
            let (rest, named) = config::rows_to_fields(rest, options)?;
            overrides.extend(named);
            rest
        } else {
            one(rest, id, options)?
        };
        // A named step's results can be picked out by later steps and overrides.
        if let Some(name) = step["refId"].as_str().filter(|n| !n.is_empty()) {
            frames.iter_mut().for_each(|frame| name.clone_into(&mut frame.ref_id));
        }
        frames.extend(aside);
        frames.extend(marks);
    }
    Ok(frames)
}

/// The frames a matcher takes, and the rest.
fn limited(frames: Vec<Frame>, matcher: &Value) -> Result<(Vec<Frame>, Vec<Frame>), String> {
    let (mut taken, mut left) = (Vec::new(), Vec::new());
    for (i, frame) in frames.into_iter().enumerate() {
        match matchers::frame(matcher, &frame.name, &frame.ref_id, i)? {
            true => taken.push(frame),
            false => left.push(frame),
        }
    }
    Ok((taken, left))
}

fn one(mut frames: Vec<Frame>, id: &str, options: &Value) -> Result<Vec<Frame>, String> {
    match id {
        "noop" => {}
        "smoothing" => {
            let copies = smoothing::smoothed(&frames, options);
            frames.extend(copies);
        }
        "convertFrameType" => {
            // Its one target: series become exemplars, points drawn over a chart.
            if options["targetType"] == "exemplar" {
                for frame in &mut frames {
                    frame.name = "exemplar".into();
                    frame.exemplar = true;
                }
            }
        }
        "ensureColumns" => {
            // Series that all call their time column the same become one table.
            let mut times = frames.iter().map(|frame| {
                let time = frame
                    .fields
                    .iter()
                    .find(|field| matches!(field.values, Values::Time(_)));
                time.map(|field| field.name.clone())
            });
            let first = times.next().flatten();
            if let Some(name) = first.clone()
                && frames.len() > 1
                && times.all(|other| other == first)
            {
                frames = join(frames, &json!({ "byField": name }));
            }
        }
        "filterFields" => {
            let (include, exclude) = (&options["include"], &options["exclude"]);
            for frame in &mut frames {
                let yes = (!include.is_null()).then(|| picked(include, frame)).transpose()?;
                let no = (!exclude.is_null()).then(|| picked(exclude, frame)).transpose()?;
                let mut i = 0;
                frame.fields.retain(|_| {
                    let kept = yes.as_ref().is_none_or(|m| m[i]) && !no.as_ref().is_some_and(|m| m[i]);
                    i += 1;
                    kept
                });
            }
            frames.retain(|frame| !frame.fields.is_empty());
        }
        "filterFrames" => {
            let (include, exclude) = (&options["include"], &options["exclude"]);
            let mut kept = Vec::new();
            for (i, frame) in frames.into_iter().enumerate() {
                let test = |m: &Value| matchers::frame(m, &frame.name, &frame.ref_id, i);
                let out = !exclude.is_null() && test(exclude)?;
                let asked = include.is_null() || test(include)?;
                if !out && asked {
                    kept.push(frame);
                }
            }
            frames = kept;
        }
        "filterFieldsByName" | "filterByName" => {
            let include = Names::new(&options["include"])?;
            let exclude = Names::new(&options["exclude"])?;
            for frame in &mut frames {
                let name = frame.name.clone();
                frame.fields.retain(|field| {
                    let shown = display(&name, field);
                    include.as_ref().is_none_or(|n| n.has(&field.name, shown))
                        && !exclude.as_ref().is_some_and(|n| n.has(&field.name, shown))
                });
            }
            frames.retain(|frame| !frame.fields.is_empty());
        }
        "filterByRefId" => {
            let pattern = |key: &str| {
                let text = options[key].as_str();
                text.map(|text| regex(&format!("^(?:{text})$"))).transpose()
            };
            let (include, exclude) = (pattern("include")?, pattern("exclude")?);
            frames.retain(|frame| {
                include.as_ref().is_none_or(|r| r.is_match(&frame.ref_id))
                    && !exclude.as_ref().is_some_and(|r| r.is_match(&frame.ref_id))
            });
        }
        "filterByValue" => frames = filter_by_value(frames, options)?,
        "organize" | "order" | "rename" => {
            for frame in &mut frames {
                organize(frame, options);
            }
        }
        "renameByRegex" => {
            let pattern = regex(options["regex"].as_str().unwrap_or_default())?;
            // Dashboards write `$1ores` for group 1 followed by "ores", which needs braces here.
            let with = options["renamePattern"].as_str().unwrap_or_default();
            let with = regex(r"\$(\d+)")?.replace_all(with, "$${${1}}").into_owned();
            for frame in &mut frames {
                frame.name = pattern.replace(&frame.name, &with).into_owned();
                for field in &mut frame.fields {
                    field.name = pattern.replace(&field.name, &with).into_owned();
                }
            }
        }
        "sortBy" => {
            let sorts = options["sort"].as_array().cloned().unwrap_or_default();
            for frame in &mut frames {
                let mut rows: Vec<usize> = (0..height(frame)).collect();
                rows.sort_by(|a, b| {
                    sorts.iter().fold(Ordering::Equal, |order, sort| {
                        order.then_with(|| {
                            let Some(field) = find(frame, sort["field"].as_str().unwrap_or_default()) else {
                                return Ordering::Equal;
                            };
                            let found = compare(&cell(field, *a), &cell(field, *b));
                            if sort["desc"] == true { found.reverse() } else { found }
                        })
                    })
                });
                *frame = pick(frame, &rows);
            }
        }
        "limit" => {
            let limit = &options["limitField"];
            let limit = limit.as_i64().or_else(|| limit.as_str()?.parse().ok()).unwrap_or(10);
            let keep = usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX);
            for frame in &mut frames {
                let height = height(frame);
                let kept = keep.min(height);
                let start = if limit < 0 { height - kept } else { 0 };
                *frame = pick(frame, &(start..start + kept).collect::<Vec<_>>());
            }
        }
        "groupBy" => {
            frames = frames
                .into_iter()
                .map(|frame| group_by(frame, options))
                .collect::<Result<_, _>>()?;
        }
        "groupToNestedTable" => {
            frames = frames
                .into_iter()
                .map(|frame| nest(frame, options))
                .collect::<Result<_, _>>()?;
        }
        "reduce" => frames = reduce(frames, options)?,
        "histogram" => frames = histogram(frames, options)?,
        "joinByField" | "seriesToColumns" | "joinDataFrames" => frames = join(frames, options),
        "merge" => frames = merge(frames),
        "concatenate" | "concat" => frames = concatenate(frames, options),
        "seriesToRows" => frames = series_to_rows(frames),
        "labelsToFields" => {
            for frame in &mut frames {
                labels_to_fields(frame, options);
            }
        }
        "groupingToMatrix" => {
            frames = frames
                .into_iter()
                .map(|frame| matrix(frame, options))
                .collect::<Result<_, _>>()?;
        }
        "transpose" => {
            frames = frames
                .into_iter()
                .map(|frame| transpose(frame, options))
                .collect::<Result<_, _>>()?;
        }
        "calculateField" => {
            for frame in &mut frames {
                calculate(frame, options)?;
            }
        }
        "convertFieldType" => {
            for conversion in options["conversions"].as_array().into_iter().flatten() {
                let target = conversion["targetField"].as_str().unwrap_or_default();
                let to = conversion["destinationType"].as_str().unwrap_or_default();
                for frame in &mut frames {
                    for field in &mut frame.fields {
                        if field.name == target {
                            field.values = convert(&field.values, to)?;
                        }
                    }
                }
            }
        }
        "formatString" => format_string(&mut frames, options)?,
        "formatTime" => format_time(&mut frames, options),
        "extractFields" => frames = more::extract_fields(frames, options)?,
        "fieldLookup" => frames = more::field_lookup(frames, options)?,
        "joinByLabels" => frames = more::join_by_labels(frames, options)?,
        "partitionByValues" => frames = more::partition_by_values(frames, options)?,
        "prepareTimeSeries" => frames = more::prepare_time_series(frames, options)?,
        "regression" => frames = more::regression(frames, options)?,
        "spatial" => frames = more::spatial(frames, options)?,
        "timeSeriesTable" => frames = more::time_series_table(frames, options)?,
        "heatmap" => frames = more::heatmap(frames, options)?,
        // Listed by the public contract, and leaves the results as they are there too.
        "append" => {}
        other => return Err(format!("Transformation '{other}' is not supported")),
    }
    Ok(frames)
}

// Cells and columns. A cell is a JSON value, the column says what kind it is.

fn kind(values: &Values) -> &'static str {
    match values {
        Values::Time(_) => "time",
        Values::Number(_) => "number",
        Values::Text(_) => "string",
        Values::Bool(_) => "boolean",
        Values::Json(_) => "other",
        Values::Nested(_) => "frame",
    }
}

/// Which fields of a frame a matcher takes.
fn picked(matcher: &Value, frame: &Frame) -> Result<Vec<bool>, String> {
    let time = frame.fields.iter().position(|f| matches!(f.values, Values::Time(_)));
    let fields = frame.fields.iter().enumerate();
    fields
        .map(|(i, field)| {
            let readings: Vec<Option<f64>> = match matchers::needs_data(matcher) {
                true => cells(field).iter().map(Value::as_f64).collect(),
                false => Vec::new(),
            };
            let subject = matchers::Subject {
                names: [&field.name, display(&frame.name, field)],
                kind: kind(&field.values),
                ref_id: &frame.ref_id,
                values: &readings,
                first: i == 0,
                first_time: time == Some(i),
            };
            matchers::field(matcher, &subject)
        })
        .collect()
}

fn height(frame: &Frame) -> usize {
    frame.fields.first().map_or(0, |field| field.values.len())
}

fn cell(field: &Field, row: usize) -> Value {
    match &field.values {
        Values::Time(v) => json!(v.get(row).copied().flatten()),
        Values::Number(v) => json!(v.get(row).copied().flatten()),
        Values::Text(v) => json!(v.get(row).cloned().flatten()),
        Values::Bool(v) => json!(v.get(row).copied().flatten()),
        Values::Json(v) | Values::Nested(v) => v.get(row).cloned().unwrap_or_default(),
    }
}

fn cells(field: &Field) -> Vec<Value> {
    (0..field.values.len()).map(|row| cell(field, row)).collect()
}

fn values_like(like: &Values, cells: &[Value]) -> Values {
    match like {
        Values::Time(_) => Values::Time(cells.iter().map(Value::as_i64).collect()),
        Values::Number(_) => numbers(cells),
        Values::Text(_) => Values::Text(cells.iter().map(|c| c.as_str().map(str::to_owned)).collect()),
        Values::Bool(_) => Values::Bool(cells.iter().map(Value::as_bool).collect()),
        Values::Json(_) => Values::Json(cells.to_vec()),
        Values::Nested(_) => Values::Nested(cells.to_vec()),
    }
}

fn numbers(cells: &[Value]) -> Values {
    Values::Number(cells.iter().map(Value::as_f64).collect())
}

/// Numbers if every known cell is one, text otherwise.
fn mixed(cells: &[Value]) -> Values {
    if cells.iter().all(|c| c.is_number() || c.is_null()) {
        return numbers(cells);
    }
    Values::Text(cells.iter().map(text_of).collect())
}

fn text_of(cell: &Value) -> Option<String> {
    match cell {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        // Whole numbers read better without ".0".
        Value::Number(n) => Some(match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{f:.0}"),
            _ => n.to_string(),
        }),
        other => Some(other.to_string()),
    }
}

fn like(field: &Field, cells: &[Value]) -> Field {
    Field {
        name: field.name.clone(),
        labels: field.labels.clone(),
        values: values_like(&field.values, cells),
    }
}

/// The given rows of a frame, in the given order.
fn pick(frame: &Frame, rows: &[usize]) -> Frame {
    let fields = frame
        .fields
        .iter()
        .map(|field| like(field, &rows.iter().map(|row| cell(field, *row)).collect::<Vec<_>>()))
        .collect();
    with_fields(frame, fields)
}

fn with_fields(frame: &Frame, fields: Vec<Field>) -> Frame {
    Frame {
        ref_id: frame.ref_id.clone(),
        name: frame.name.clone(),
        notice: frame.notice.clone(),
        logs: false,
        channel: None,
        exemplar: frame.exemplar,
        instant_vector: frame.instant_vector,
        fields,
    }
}

/// A series keeps its name on the frame, the column itself is just "Value".
fn display<'a>(frame_name: &'a str, field: &'a Field) -> &'a str {
    if field.name.eq_ignore_ascii_case("value") && !frame_name.is_empty() {
        frame_name
    } else {
        &field.name
    }
}

fn find<'a>(frame: &'a Frame, name: &str) -> Option<&'a Field> {
    let by_name = frame.fields.iter().find(|field| field.name == name);
    by_name.or_else(|| frame.fields.iter().find(|field| display(&frame.name, field) == name))
}

fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64().partial_cmp(&b.as_f64()).unwrap_or(Ordering::Equal),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        // Unknown values go last.
        _ => a.is_null().cmp(&b.is_null()),
    }
}

fn regex(pattern: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|_| format!("'{pattern}' is not a valid regular expression"))
}

fn reducer(name: &str, cells: &[Value]) -> Result<Value, String> {
    // These keep the cells themselves, which need not be numbers.
    let unique = || {
        let mut out: Vec<&Value> = Vec::new();
        for cell in cells {
            if !out.contains(&cell) {
                out.push(cell);
            }
        }
        out
    };
    Ok(match name {
        "first" => cells.first().cloned().unwrap_or_default(),
        "last" => cells.last().cloned().unwrap_or_default(),
        "firstNotNull" => cells.iter().find(|c| !c.is_null()).cloned().unwrap_or_default(),
        "lastNotNull" => cells.iter().rev().find(|c| !c.is_null()).cloned().unwrap_or_default(),
        "count" => json!(cells.len() as f64),
        "allValues" => json!(cells),
        "uniqueValues" => json!(unique()),
        "distinctCount" => json!(unique().iter().filter(|c| !c.is_null()).count() as f64),
        "changeCount" => {
            let known: Vec<&Value> = cells.iter().filter(|c| !c.is_null()).collect();
            json!(known.windows(2).filter(|w| w[0] != w[1]).count() as f64)
        }
        "allIsNull" => json!(cells.iter().all(Value::is_null)),
        "allIsZero" => {
            let known = || cells.iter().filter(|c| !c.is_null());
            json!(known().next().is_some() && known().all(|c| c.as_f64() == Some(0.0)))
        }
        _ => {
            let values: Vec<Option<f64>> = cells.iter().map(Value::as_f64).collect();
            let found = reducers::apply(name, &values).ok_or_else(|| format!("Unknown reducer '{name}'"))?;
            // A sum over nothing is zero.
            json!(found.or_else(|| (name == "sum").then_some(0.0)))
        }
    })
}

// The transformations that need more than a few lines.

struct Names {
    names: Vec<String>,
    pattern: Option<Regex>,
}

impl Names {
    fn new(matcher: &Value) -> Result<Option<Self>, String> {
        let names: Vec<String> = matcher["names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str().map(str::to_owned))
            .collect();
        let pattern = matcher["pattern"].as_str().filter(|p| !p.is_empty());
        let pattern = pattern.map(regex).transpose()?;
        let empty = names.is_empty() && pattern.is_none();
        Ok((!empty).then_some(Self { names, pattern }))
    }

    fn has(&self, name: &str, shown: &str) -> bool {
        self.names.iter().any(|n| n == name || n == shown) || self.pattern.as_ref().is_some_and(|p| p.is_match(shown))
    }
}

fn organize(frame: &mut Frame, options: &Value) {
    frame.fields.retain(|f| options["excludeByName"][&f.name] != true);
    frame
        .fields
        .sort_by_key(|f| options["indexByName"][&f.name].as_i64().unwrap_or(i64::MAX));
    for field in &mut frame.fields {
        if let Some(name) = options["renameByName"][&field.name].as_str().filter(|n| !n.is_empty()) {
            field.name = name.to_owned();
        }
    }
}

fn matches(cell: &Value, id: &str, options: &Value, pattern: Option<&Regex>) -> Result<bool, String> {
    // Options are typed in a form, so numbers may arrive as text.
    let number = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok());
    let value = number(cell);
    let against = number(&options["value"]);
    let compare = |test: fn(f64, f64) -> bool| value.zip(against).is_some_and(|(a, b)| test(a, b));
    let equal = || compare(|a, b| a == b) || text_of(cell) == text_of(&options["value"]);
    Ok(match id {
        "greater" => compare(|a, b| a > b),
        "greaterOrEqual" => compare(|a, b| a >= b),
        "lower" => compare(|a, b| a < b),
        "lowerOrEqual" => compare(|a, b| a <= b),
        "equal" => equal(),
        "notEqual" => !equal(),
        "isNull" => cell.is_null(),
        "isNotNull" => !cell.is_null(),
        "between" => value
            .zip(number(&options["from"]).zip(number(&options["to"])))
            .is_some_and(|(v, (from, to))| v > from && v < to),
        "regex" => text_of(cell).is_some_and(|t| pattern.is_some_and(|p| p.is_match(&t))),
        "substring" | "notSubstring" => {
            let part = text_of(&options["value"]).unwrap_or_default().to_lowercase();
            let held = text_of(cell).is_some_and(|t| t.to_lowercase().contains(&part));
            held == (id == "substring")
        }
        // Written as a list, or as a comma separated line in the editor.
        "inSet" => {
            let text = text_of(cell);
            match options["values"].as_str() {
                Some(line) => line.split(',').any(|v| text.as_deref() == Some(v.trim())),
                None => options["values"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|v| text_of(v) == text)),
            }
        }
        other => return Err(format!("Unknown value filter '{other}'")),
    })
}

fn filter_by_value(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let filters = options["filters"].as_array().cloned().unwrap_or_default();
    if filters.is_empty() {
        return Ok(frames);
    }
    let patterns = filters
        .iter()
        .map(|f| match f["config"]["id"] == "regex" {
            true => regex(f["config"]["options"]["value"].as_str().unwrap_or_default()).map(Some),
            false => Ok(None),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let all = options["match"] == "all";
    let include = options["type"] != "exclude";
    frames
        .into_iter()
        .map(|frame| {
            let mut rows = Vec::new();
            for row in 0..height(&frame) {
                let mut found = all;
                for (filter, pattern) in filters.iter().zip(&patterns) {
                    let name = filter["fieldName"].as_str().unwrap_or_default();
                    let hit = match find(&frame, name) {
                        Some(field) => matches(
                            &cell(field, row),
                            filter["config"]["id"].as_str().unwrap_or_default(),
                            &filter["config"]["options"],
                            pattern.as_ref(),
                        )?,
                        None => false,
                    };
                    found = if all { found && hit } else { found || hit };
                }
                if found == include {
                    rows.push(row);
                }
            }
            Ok(pick(&frame, &rows))
        })
        .collect()
}

/// Rows with the same key, in order of first appearance.
fn groups(keys: impl Iterator<Item = String>) -> Vec<Vec<usize>> {
    let mut index = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (row, key) in keys.enumerate() {
        let at = *index.entry(key).or_insert(groups.len());
        if at == groups.len() {
            groups.push(Vec::new());
        }
        groups[at].push(row);
    }
    groups
}

fn group_by(frame: Frame, options: &Value) -> Result<Frame, String> {
    let operation = |field: &Field| options["fields"][&field.name]["operation"].as_str();
    let by: Vec<&Field> = frame
        .fields
        .iter()
        .filter(|f| operation(f) == Some("groupby"))
        .collect();
    if by.is_empty() {
        return Ok(frame);
    }
    let rows = groups((0..height(&frame)).map(|row| {
        let key: Vec<Value> = by.iter().map(|field| cell(field, row)).collect();
        json!(key).to_string()
    }));
    let mut fields: Vec<Field> = by
        .iter()
        .map(|field| like(field, &rows.iter().map(|g| cell(field, g[0])).collect::<Vec<_>>()))
        .collect();
    for field in frame.fields.iter().filter(|f| operation(f) == Some("aggregate")) {
        let aggregations = options["fields"][&field.name]["aggregations"].as_array();
        for name in aggregations.into_iter().flatten().filter_map(Value::as_str) {
            let results = rows
                .iter()
                .map(|g| reducer(name, &g.iter().map(|row| cell(field, *row)).collect::<Vec<_>>()))
                .collect::<Result<Vec<_>, _>>()?;
            fields.push(Field::new(format!("{} ({name})", field.name), mixed(&results)));
        }
    }
    Ok(with_fields(&frame, fields))
}

/// Like `groupBy`, with the other columns of each group as a table inside its row.
fn nest(frame: Frame, options: &Value) -> Result<Frame, String> {
    let operation = |field: &Field| options["fields"][&field.name]["operation"].as_str();
    let by: Vec<&Field> = frame
        .fields
        .iter()
        .filter(|f| operation(f) == Some("groupby"))
        .collect();
    if by.is_empty() {
        return Ok(frame);
    }
    let kept: Vec<&Field> = frame
        .fields
        .iter()
        .filter(|f| !matches!(operation(f), Some("groupby" | "aggregate")))
        .collect();
    let rows = groups((0..height(&frame)).map(|row| {
        let key: Vec<Value> = by.iter().map(|field| cell(field, row)).collect();
        json!(key).to_string()
    }));
    let tables = rows
        .iter()
        .map(|group| {
            let fields = kept
                .iter()
                .map(|field| like(field, &group.iter().map(|row| cell(field, *row)).collect::<Vec<_>>()))
                .collect();
            json!([with_fields(&frame, fields).to_json(&frame.ref_id)])
        })
        .collect();
    let mut out = group_by(frame, options)?;
    out.fields.push(Field::new("__nestedFrames", Values::Nested(tables)));
    Ok(out)
}

fn reduce(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let reducers: Vec<&str> = options["reducers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let numeric = |field: &&Field| matches!(field.values, Values::Number(_));
    if options["mode"] == "reduceFields" {
        return frames
            .into_iter()
            .map(|frame| {
                let mut fields = Vec::new();
                for field in &frame.fields {
                    let time = matches!(field.values, Values::Time(_)) && options["includeTimeField"] == true;
                    if time {
                        let last = reducer("lastNotNull", &cells(field))?;
                        fields.push(like(field, &[last]));
                    } else if numeric(&field) {
                        for name in &reducers {
                            let value = reducer(name, &cells(field))?;
                            let mut out = like(field, std::slice::from_ref(&value));
                            // Yes, no and lists do not fit a column of numbers.
                            if value.is_boolean() || value.is_array() {
                                out.values = mixed(&[value]);
                            }
                            if reducers.len() > 1 {
                                out.name = format!("{} ({name})", field.name);
                            }
                            fields.push(out);
                        }
                    }
                }
                Ok(with_fields(&frame, fields))
            })
            .collect();
    }
    let mut names = Vec::new();
    let mut results: Vec<Vec<Value>> = vec![Vec::new(); reducers.len()];
    for frame in &frames {
        for field in frame.fields.iter().filter(numeric) {
            names.push(json!(display(&frame.name, field)));
            for (i, name) in reducers.iter().enumerate() {
                results[i].push(reducer(name, &cells(field))?);
            }
        }
    }
    let mut fields = vec![Field::new("Field", mixed(&names))];
    fields.extend(
        reducers
            .iter()
            .zip(&results)
            .map(|(name, v)| Field::new(*name, mixed(v))),
    );
    let mut table = Frame::new("", fields);
    table.ref_id = frames.first().map(|f| f.ref_id.clone()).unwrap_or_default();
    Ok(vec![table])
}

/// 1, 2 or 5 times a power of ten, about thirty buckets across the data.
fn bucket_size(span: f64) -> f64 {
    let raw = span / 30.0;
    if !(raw.is_finite() && raw > 0.0) {
        return 1.0;
    }
    let power = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .iter()
        .map(|step| step * power)
        .find(|size| *size >= raw)
        .unwrap_or(power)
}

fn histogram(frames: Vec<Frame>, options: &Value) -> Result<Vec<Frame>, String> {
    let series: Vec<(String, Vec<f64>)> = frames
        .iter()
        .flat_map(|frame| frame.fields.iter().map(move |field| (frame, field)))
        .filter_map(|(frame, field)| match &field.values {
            Values::Number(values) => {
                let finite = values.iter().flatten().copied().filter(|v| v.is_finite());
                Some((display(&frame.name, field).to_owned(), finite.collect()))
            }
            _ => None,
        })
        .collect();
    let all = || series.iter().flat_map(|(_, values)| values.iter().copied());
    let Some((min, max)) = all().reduce(f64::min).zip(all().reduce(f64::max)) else {
        return Ok(vec![]);
    };
    let size = options["bucketSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or_else(|| bucket_size(max - min));
    let offset = options["bucketOffset"].as_f64().unwrap_or(0.0);
    let bucket = |v: f64| ((v - offset) / size).floor();
    let first = bucket(min);
    let count = bucket(max) - first + 1.0;
    let combine = options["combine"] == true;
    let columns = if combine { 1 } else { series.len() };
    if !(count.is_finite() && count * (columns + 2) as f64 <= MAX_CELLS as f64) {
        return Err("The bucket size is too small for this data".into());
    }
    let count = count as usize;
    let mut counts = vec![vec![0.0; count]; columns];
    for (i, (_, values)) in series.iter().enumerate() {
        for v in values {
            counts[if combine { 0 } else { i }][(bucket(*v) - first) as usize] += 1.0;
        }
    }
    let edge = |add: f64| {
        let edges = (0..count).map(|i| Some(offset + (first + i as f64 + add) * size));
        Values::Number(edges.collect())
    };
    let mut fields = vec![Field::new("xMin", edge(0.0)), Field::new("xMax", edge(1.0))];
    fields.extend(counts.into_iter().enumerate().map(|(i, values)| {
        let name = if combine { "count" } else { &series[i].0 };
        Field::new(name, Values::Number(values.into_iter().map(Some).collect()))
    }));
    let mut out = Frame::new("", fields);
    out.ref_id = frames.first().map(|f| f.ref_id.clone()).unwrap_or_default();
    Ok(vec![out])
}

/// One table with a row per key value, the other columns of every frame side by side.
// ponytail: a key that repeats inside one frame keeps its first row.
/// A frame to join: its key column and the rows of each key.
type Keyed<'a> = (&'a Frame, usize, HashMap<String, Vec<usize>>);

fn join(frames: Vec<Frame>, options: &Value) -> Vec<Frame> {
    let by = options["byField"].as_str().filter(|name| !name.is_empty());
    let key_of = |frame: &Frame| {
        frame.fields.iter().position(|field| match by {
            Some(name) => field.name == name,
            None => matches!(field.values, Values::Time(_)),
        })
    };
    let joined: Vec<Keyed> = frames
        .iter()
        .filter_map(|frame| {
            let key = key_of(frame)?;
            let mut rows = HashMap::new();
            for row in 0..height(frame) {
                let found: &mut Vec<usize> = rows.entry(cell(&frame.fields[key], row).to_string()).or_default();
                found.push(row);
            }
            Some((frame, key, rows))
        })
        .collect();
    let Some((head, head_key, _)) = joined.first() else {
        return frames;
    };
    let mut keys: Vec<Value> = joined
        .iter()
        .flat_map(|(frame, key, _)| cells(&frame.fields[*key]))
        .collect();
    keys.sort_by(compare);
    keys.dedup_by_key(|key| key.to_string());
    if options["mode"] == "inner" {
        keys.retain(|key| joined.iter().all(|(.., rows)| rows.contains_key(&key.to_string())));
    }
    // One output row per key: the key and the row taken from each frame.
    let tabular = options["mode"] == "outerTabular";
    let mut lines: Vec<(Value, Vec<Option<usize>>)> = Vec::new();
    for key in keys {
        let text = key.to_string();
        let mut combined = vec![Vec::new()];
        for (.., rows) in &joined {
            let found: Vec<Option<usize>> = match rows.get(&text) {
                // A table keeps every row of a repeated value, a series only the first.
                Some(found) => found
                    .iter()
                    .take(if tabular { found.len() } else { 1 })
                    .map(|r| Some(*r))
                    .collect(),
                None => vec![None],
            };
            combined = combined
                .iter()
                .flat_map(|line: &Vec<Option<usize>>| found.iter().map(move |row| [line.as_slice(), &[*row]].concat()))
                .take(MAX_CELLS.saturating_sub(lines.len()))
                .collect();
        }
        lines.extend(combined.into_iter().map(|line| (key.clone(), line)));
    }
    let keys: Vec<Value> = lines.iter().map(|line| line.0.clone()).collect();
    let mut fields = vec![like(&head.fields[*head_key], &keys)];
    for (n, (frame, key, _)) in joined.iter().enumerate() {
        for (i, field) in frame.fields.iter().enumerate() {
            if i == *key {
                continue;
            }
            let values: Vec<Value> = lines
                .iter()
                .map(|(_, line)| line[n].map_or(Value::Null, |row| cell(field, row)))
                .collect();
            let mut out = like(field, &values);
            out.name = display(&frame.name, field).to_owned();
            fields.push(out);
        }
    }
    let mut out = Frame::new("", fields);
    out.ref_id = head.ref_id.clone();
    vec![out]
}

/// One table with the union of all columns. Rows agreeing on the columns every frame has are
/// folded into one.
fn merge(frames: Vec<Frame>) -> Vec<Frame> {
    if frames.len() < 2 {
        return frames;
    }
    let shared: Vec<&str> = frames[0]
        .fields
        .iter()
        .map(|f| f.name.as_str())
        .filter(|name| frames.iter().all(|frame| frame.fields.iter().any(|f| f.name == *name)))
        .collect();
    let mut columns: Vec<&Field> = Vec::new();
    for field in frames.iter().flat_map(|f| &f.fields) {
        if !columns.iter().any(|c| c.name == field.name) {
            columns.push(field);
        }
    }
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    for frame in &frames {
        // A row is only folded into rows of earlier frames.
        let mut used = HashSet::new();
        for row in 0..height(frame) {
            let mut new = vec![Value::Null; columns.len()];
            for field in &frame.fields {
                if let Some(at) = columns.iter().position(|c| c.name == field.name) {
                    new[at] = cell(field, row);
                }
            }
            let key: Vec<Option<Value>> = shared
                .iter()
                .map(|name| find(frame, name).map(|f| cell(f, row)))
                .collect();
            let candidates = by_key.entry(json!(key).to_string()).or_default();
            let fits = |at: &usize| {
                !used.contains(at)
                    && rows[*at]
                        .iter()
                        .zip(&new)
                        .all(|(a, b)| a.is_null() || b.is_null() || a == b)
            };
            match candidates.iter().copied().find(|at| !shared.is_empty() && fits(at)) {
                Some(at) => {
                    used.insert(at);
                    for (old, value) in rows[at].iter_mut().zip(new) {
                        if old.is_null() {
                            *old = value;
                        }
                    }
                }
                None => {
                    used.insert(rows.len());
                    candidates.push(rows.len());
                    rows.push(new);
                }
            }
        }
    }
    let fields = columns
        .iter()
        .enumerate()
        .map(|(i, column)| like(column, &rows.iter().map(|row| row[i].clone()).collect::<Vec<_>>()))
        .collect();
    let mut out = Frame::new("", fields);
    out.ref_id = frames[0].ref_id.clone();
    vec![out]
}

fn concatenate(frames: Vec<Frame>, options: &Value) -> Vec<Frame> {
    let mode = options["frameNameMode"].as_str().unwrap_or("field");
    let label = options["frameNameLabel"].as_str().unwrap_or("frame");
    let longest = frames.iter().map(height).max().unwrap_or(0);
    let mut fields = Vec::new();
    for frame in &frames {
        for field in &frame.fields {
            // `cell` answers null past the end, which pads the shorter columns.
            let mut out = like(field, &(0..longest).map(|row| cell(field, row)).collect::<Vec<_>>());
            if !frame.name.is_empty() {
                match mode {
                    "field" => out.name = format!("{} {}", frame.name, field.name),
                    "label" => drop(out.labels.insert(label.to_owned(), frame.name.clone())),
                    _ => {}
                }
            }
            fields.push(out);
        }
    }
    let mut out = Frame::new("", fields);
    out.ref_id = frames.first().map(|f| f.ref_id.clone()).unwrap_or_default();
    vec![out]
}

fn series_to_rows(frames: Vec<Frame>) -> Vec<Frame> {
    let mut rows: Vec<(Option<i64>, String, Option<f64>)> = Vec::new();
    for frame in &frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(times) => Some(times),
            _ => None,
        }) else {
            continue;
        };
        for field in &frame.fields {
            if let Values::Number(values) = &field.values {
                let name = display(&frame.name, field);
                rows.extend(times.iter().zip(values).map(|(t, v)| (*t, name.to_owned(), *v)));
            }
        }
    }
    // Newest first.
    rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let mut out = Frame::new(
        "",
        vec![
            Field::new("Time", Values::Time(rows.iter().map(|r| r.0).collect())),
            Field::new("Metric", Values::Text(rows.iter().map(|r| Some(r.1.clone())).collect())),
            Field::new("Value", Values::Number(rows.iter().map(|r| r.2).collect())),
        ],
    );
    out.ref_id = frames.first().map(|f| f.ref_id.clone()).unwrap_or_default();
    vec![out]
}

fn labels_to_fields(frame: &mut Frame, options: &Value) {
    let mut labels = Labels::new();
    for field in &mut frame.fields {
        labels.append(&mut field.labels);
    }
    if labels.is_empty() {
        return;
    }
    if options["mode"] == "rows" {
        let (names, values): (Vec<_>, Vec<_>) = labels.into_iter().map(|(k, v)| (Some(k), Some(v))).unzip();
        frame.fields = vec![
            Field::new("label", Values::Text(names)),
            Field::new("value", Values::Text(values)),
        ];
        return;
    }
    if let Some(value) = options["valueLabel"].as_str().and_then(|key| labels.remove(key)) {
        for field in &mut frame.fields {
            if matches!(field.values, Values::Number(_)) {
                field.name.clone_from(&value);
            }
        }
    }
    let height = height(frame);
    let at = frame
        .fields
        .iter()
        .position(|f| !matches!(f.values, Values::Time(_)))
        .unwrap_or(frame.fields.len());
    let columns = labels
        .into_iter()
        .map(|(name, value)| Field::new(name, Values::Text(vec![Some(value); height])));
    frame.fields.splice(at..at, columns);
}

fn matrix(frame: Frame, options: &Value) -> Result<Frame, String> {
    let column = options["columnField"].as_str().unwrap_or("Time");
    let row = options["rowField"].as_str().unwrap_or("Time");
    let value = options["valueField"].as_str().unwrap_or("Value");
    let (Some(columns), Some(rows), Some(values)) = (find(&frame, column), find(&frame, row), find(&frame, value))
    else {
        return Ok(frame);
    };
    let distinct = |field: &Field| {
        let all = cells(field);
        let groups = groups(all.iter().map(Value::to_string));
        groups.iter().map(|g| all[g[0]].clone()).collect::<Vec<_>>()
    };
    let (column_keys, row_keys) = (distinct(columns), distinct(rows));
    if column_keys.len().saturating_mul(row_keys.len()) > MAX_CELLS {
        return Err("The matrix is too large".into());
    }
    let found: HashMap<(String, String), Value> = (0..height(&frame))
        .map(|i| {
            let key = (cell(rows, i).to_string(), cell(columns, i).to_string());
            (key, cell(values, i))
        })
        .collect();
    let mut first = like(rows, &row_keys);
    first.name = format!("{row}\\{column}");
    let mut fields = vec![first];
    for column_key in &column_keys {
        let cells: Vec<Value> = row_keys
            .iter()
            .map(|r| {
                let key = (r.to_string(), column_key.to_string());
                found.get(&key).cloned().unwrap_or_default()
            })
            .collect();
        let name = text_of(column_key).unwrap_or_default();
        fields.push(Field::new(name, values_like(&values.values, &cells)));
    }
    Ok(with_fields(&frame, fields))
}

fn transpose(frame: Frame, options: &Value) -> Result<Frame, String> {
    let height = height(&frame);
    if height.saturating_mul(frame.fields.len()) > MAX_CELLS {
        return Err("The table is too large to transpose".into());
    }
    let Some((head, rest)) = frame.fields.split_first() else {
        return Ok(frame);
    };
    let name = options["firstFieldName"].as_str().unwrap_or("Field");
    let names = rest.iter().map(|f| Some(f.name.clone())).collect();
    let mut fields = vec![Field::new(name, Values::Text(names))];
    for row in 0..height {
        let title = text_of(&cell(head, row)).unwrap_or_default();
        let values: Vec<Value> = rest.iter().map(|field| cell(field, row)).collect();
        fields.push(Field::new(title, mixed(&values)));
    }
    Ok(with_fields(&frame, fields))
}

/// An operand of a binary calculation: a column, or else a constant.
fn operand(frame: &Frame, spec: &Value) -> Result<Vec<Option<f64>>, String> {
    let text = [&spec["fixed"], &spec["matcher"]["options"], spec]
        .into_iter()
        .find_map(text_of_scalar)
        .ok_or("Calculation is missing a side")?;
    if let Some(field) = find(frame, &text) {
        return Ok(cells(field).iter().map(Value::as_f64).collect());
    }
    let constant: f64 = text.parse().map_err(|_| format!("There is no field '{text}'"))?;
    Ok(vec![Some(constant); height(frame)])
}

fn text_of_scalar(value: &Value) -> Option<String> {
    (value.is_string() || value.is_number()).then(|| text_of(value))?
}

fn calculate(frame: &mut Frame, options: &Value) -> Result<(), String> {
    let height = height(frame);
    let (name, values): (String, Vec<Option<f64>>) = match options["mode"].as_str().unwrap_or("reduceRow") {
        "reduceRow" => {
            let how = options["reduce"]["reducer"].as_str().unwrap_or("sum");
            let include = options["reduce"]["include"].as_array();
            let chosen: Vec<&Field> = frame
                .fields
                .iter()
                .filter(|f| matches!(f.values, Values::Number(_)))
                .filter(|f| include.is_none_or(|names| names.iter().any(|n| n == &json!(f.name))))
                .collect();
            let values = (0..height)
                .map(|row| {
                    let cells: Vec<Value> = chosen.iter().map(|field| cell(field, row)).collect();
                    reducer(how, &cells).map(|v| v.as_f64())
                })
                .collect::<Result<_, _>>()?;
            (how.to_owned(), values)
        }
        "binary" => {
            let binary = &options["binary"];
            let operator = binary["operator"].as_str().unwrap_or("+");
            let apply: fn(f64, f64) -> f64 = match operator {
                "+" => |a, b| a + b,
                "-" => |a, b| a - b,
                "*" => |a, b| a * b,
                "/" => |a, b| a / b,
                "%" => |a, b| a % b,
                "**" => f64::powf,
                other => return Err(format!("Unknown operator '{other}'")),
            };
            let left = operand(frame, &binary["left"])?;
            let right = operand(frame, &binary["right"])?;
            let values = left.iter().zip(&right).map(|(a, b)| Some(apply((*a)?, (*b)?)));
            (format!("calculated {operator}"), values.collect())
        }
        "unary" => {
            let operator = options["unary"]["operator"].as_str().unwrap_or("abs");
            let apply: fn(f64) -> f64 = match operator {
                "abs" => f64::abs,
                "exp" => f64::exp,
                "ln" => f64::ln,
                "floor" => f64::floor,
                "ceil" => f64::ceil,
                other => return Err(format!("Unknown operator '{other}'")),
            };
            let input = operand(frame, &options["unary"]["fieldName"])?;
            (operator.to_owned(), input.into_iter().map(|v| v.map(apply)).collect())
        }
        "index" => ("row".to_owned(), (0..height).map(|i| Some(i as f64)).collect()),
        other => return Err(format!("Calculation mode '{other}' is not supported")),
    };
    let name = options["alias"]
        .as_str()
        .filter(|a| !a.is_empty())
        .map_or(name, str::to_owned);
    if options["replaceFields"] == true {
        frame.fields.retain(|f| matches!(f.values, Values::Time(_)));
    }
    frame.fields.push(Field::new(name, Values::Number(values)));
    Ok(())
}

fn convert(values: &Values, to: &str) -> Result<Values, String> {
    let cells: Vec<Value> = match values {
        Values::Time(v) => v.iter().map(|c| json!(c)).collect(),
        Values::Number(v) => v.iter().map(|c| json!(c)).collect(),
        Values::Text(v) => v.iter().map(|c| json!(c)).collect(),
        Values::Bool(v) => v.iter().map(|c| json!(c)).collect(),
        Values::Json(v) | Values::Nested(v) => v.clone(),
    };
    let number = |c: &Value| match c {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse().ok(),
        other => other.as_f64(),
    };
    Ok(match to {
        "number" => Values::Number(cells.iter().map(number).collect()),
        "string" => Values::Text(cells.iter().map(text_of).collect()),
        "boolean" => Values::Bool(
            cells
                .iter()
                .map(|c| match c.as_str() {
                    Some(s) => s.trim().parse().ok(),
                    None => number(c).map(|n| n != 0.0),
                })
                .collect(),
        ),
        "time" => Values::Time(
            cells
                .iter()
                .map(|c| {
                    let date = c.as_str().and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok());
                    date.map(|d| d.timestamp_millis())
                        .or_else(|| number(c).map(|n| n as i64))
                })
                .collect(),
        ),
        other => return Err(format!("Cannot convert to '{other}'")),
    })
}

fn title(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect()
    })
}

fn format_string(frames: &mut [Frame], options: &Value) -> Result<(), String> {
    let target = options["stringField"].as_str().unwrap_or_default();
    let format = options["outputFormat"].as_str().unwrap_or_default();
    let start = options["substringStart"].as_u64().unwrap_or(0) as usize;
    let end = options["substringEnd"].as_u64().map_or(usize::MAX, |e| e as usize);
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let apply: Box<dyn Fn(&str) -> String> = match format {
        "Upper Case" => Box::new(str::to_uppercase),
        "Lower Case" => Box::new(str::to_lowercase),
        "Sentence Case" => Box::new(title),
        "Title Case" => Box::new(|s: &str| s.split(' ').map(title).collect::<Vec<_>>().join(" ")),
        "Pascal Case" => Box::new(move |s: &str| words(s).iter().map(|w| title(w)).collect()),
        "Camel Case" => Box::new(move |s: &str| {
            let words = words(s);
            let rest = words.iter().skip(1).map(|w| title(w)).collect::<String>();
            words.first().cloned().unwrap_or_default() + &rest
        }),
        "Snake Case" => Box::new(move |s: &str| words(s).join("_")),
        "Kebab Case" => Box::new(move |s: &str| words(s).join("-")),
        "Trim" => Box::new(|s: &str| s.trim().to_owned()),
        "Substring" => Box::new(move |s: &str| s.chars().take(end).skip(start).collect()),
        other => return Err(format!("Unknown string format '{other}'")),
    };
    for field in frames.iter_mut().flat_map(|f| &mut f.fields) {
        if field.name == target
            && let Values::Text(all) = &mut field.values
        {
            for text in all.iter_mut().flatten() {
                *text = apply(text);
            }
        }
    }
    Ok(())
}

/// `YYYY-MM-DD HH:mm:ss.SSS` style patterns, in UTC.
fn format_time(frames: &mut [Frame], options: &Value) {
    let target = options["timeField"].as_str().unwrap_or_default();
    let pattern = options["outputFormat"]
        .as_str()
        .filter(|p| !p.is_empty())
        .unwrap_or("YYYY-MM-DD HH:mm:ss");
    let pattern = [
        ("%", "%%"),
        ("YYYY", "%Y"),
        ("YY", "%y"),
        ("MMMM", "%B"),
        ("MMM", "%b"),
        ("MM", "%m"),
        ("DD", "%d"),
        ("HH", "%H"),
        ("mm", "%M"),
        ("ss", "%S"),
        ("SSS", "%3f"),
    ]
    .iter()
    .fold(pattern.to_owned(), |p, (from, to)| p.replace(from, to));
    for field in frames.iter_mut().flat_map(|f| &mut f.fields) {
        if field.name != target {
            continue;
        }
        if let Values::Time(times) = &field.values {
            let text = times
                .iter()
                .map(|t| DateTime::from_timestamp_millis((*t)?).map(|d| d.format(&pattern).to_string()))
                .collect();
            field.values = Values::Text(text);
        }
    }
}

#[cfg(test)]
#[path = "transform_tests.rs"]
mod tests;
