//! Server-side expressions on query results: math, reduce, resample and threshold.
//!
//! They work on series (times and numbers) and on single numbers, both carrying labels.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use super::{
    limits,
    query::{Outcome, Range, duration},
    sqlexpr,
};
use crate::frame::{Field, Frame, Labels, Values};

const MAX_TEXT: usize = 1000;
const MAX_DEPTH: usize = 50;
const MAX_POINTS: usize = 1_000_000;
const MAX_SERIES: usize = 1000;

#[derive(Clone)]
struct Item {
    labels: Labels,
    /// `None` for a single number, which then has exactly one value.
    times: Option<Vec<i64>>,
    values: Vec<Option<f64>>,
}

/// Every numeric column of every frame. Tables without a time column give one number per row,
/// labelled by the text columns.
fn items(frames: &[Frame]) -> Vec<Item> {
    let mut items = Vec::new();
    // Exemplars are single observations, not series to compute or alert on.
    for frame in frames.iter().filter(|frame| !frame.exemplar) {
        if frame.prometheus_vector {
            if let [time, value] = frame.fields.as_slice()
                && matches!(&time.values, Values::Time(times) if times.len() == 1)
                && let Values::Number(values) = &value.values
                && values.len() == 1
            {
                items.push(Item {
                    labels: value.labels.clone(),
                    times: None,
                    values: values.clone(),
                });
            }
            continue;
        }
        let times = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(times) => Some(times),
            _ => None,
        });
        for field in &frame.fields {
            let Values::Number(values) = &field.values else {
                continue;
            };
            match times {
                Some(times) => {
                    let points = times.iter().zip(values).filter_map(|(t, v)| Some(((*t)?, *v)));
                    let (times, values) = points.unzip();
                    items.push(Item {
                        labels: field.labels.clone(),
                        times: Some(times),
                        values,
                    });
                }
                None => {
                    for (row, value) in values.iter().enumerate() {
                        let mut labels = field.labels.clone();
                        for other in &frame.fields {
                            if let Values::Text(text) = &other.values {
                                labels.insert(other.name.clone(), text[row].clone().unwrap_or_default());
                            }
                        }
                        items.push(Item {
                            labels,
                            times: None,
                            values: vec![*value],
                        });
                    }
                }
            }
        }
    }
    items
}

fn frames(items: Vec<Item>) -> Vec<Frame> {
    items
        .into_iter()
        .map(|item| {
            let mut value = Field::new("Value", Values::Number(item.values));
            value.labels = item.labels;
            let mut fields = vec![value];
            if let Some(times) = item.times {
                let times = times.into_iter().map(Some).collect();
                fields.insert(0, Field::new("Time", Values::Time(times)));
            }
            Frame::new("", fields)
        })
        .collect()
}

// Math.

#[derive(Debug)]
enum Node {
    Number(f64),
    Variable(String),
    Unary(&'static str, Box<Node>),
    Call(String, Option<Box<Node>>),
    Binary(&'static str, Box<Node>, Box<Node>),
}

/// Longer operators come first, so `**` is not read as two `*`.
const OPERATORS: [(&str, u8); 14] = [
    ("||", 1),
    ("&&", 2),
    ("==", 3),
    ("!=", 3),
    (">=", 4),
    ("<=", 4),
    ("**", 7),
    (">", 4),
    ("<", 4),
    ("+", 5),
    ("-", 5),
    ("*", 6),
    ("/", 6),
    ("%", 6),
];

struct Parser<'a> {
    rest: &'a str,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn eat(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        let found = self.rest.strip_prefix(token);
        self.rest = found.unwrap_or(self.rest);
        found.is_some()
    }

    fn expect(&mut self, token: &str) -> Result<(), String> {
        if self.eat(token) {
            return Ok(());
        }
        Err(format!("Expected '{token}' at '{}'", self.rest))
    }

    fn word(&mut self, wanted: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest;
        let end = rest.find(|c| !wanted(c)).unwrap_or(rest.len());
        self.rest = &rest[end..];
        &rest[..end]
    }

    fn binary(&mut self, min: u8) -> Result<Node, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("Expression is nested too deeply".into());
        }
        let mut left = self.unary()?;
        loop {
            self.rest = self.rest.trim_start();
            let Some((op, power)) = OPERATORS.iter().find(|(op, _)| self.rest.starts_with(op)) else {
                break;
            };
            if *power < min {
                break;
            }
            self.rest = &self.rest[op.len()..];
            // `**` groups to the right, everything else to the left.
            let right = self.binary(if *op == "**" { *power } else { power + 1 })?;
            left = Node::Binary(op, Box::new(left), Box::new(right));
        }
        self.depth -= 1;
        Ok(left)
    }

    fn unary(&mut self) -> Result<Node, String> {
        for op in ["-", "!"] {
            if self.eat(op) {
                // Binds looser than `**`, so -2 ** 2 is -4.
                return Ok(Node::Unary(op, Box::new(self.binary(7)?)));
            }
        }
        if self.eat("(") {
            let inner = self.binary(0)?;
            self.expect(")")?;
            return Ok(inner);
        }
        if self.eat("$") {
            let braced = self.eat("{");
            let name = if braced {
                self.word(|c| c != '}')
            } else {
                self.word(|c| c.is_alphanumeric() || c == '_')
            };
            if braced {
                self.expect("}")?;
            }
            return Ok(Node::Variable(name.to_owned()));
        }
        if self.rest.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            let text = self.word(|c| c.is_ascii_digit() || c == '.');
            return text
                .parse()
                .map(Node::Number)
                .map_err(|_| format!("'{text}' is not a number"));
        }
        let name = self.word(|c| c.is_ascii_alphabetic() || c == '_');
        if name.is_empty() {
            return Err(format!("Unexpected input at '{}'", self.rest));
        }
        self.expect("(")?;
        if self.eat(")") {
            return Ok(Node::Call(name.to_owned(), None));
        }
        let argument = self.binary(0)?;
        self.expect(")")?;
        Ok(Node::Call(name.to_owned(), Some(Box::new(argument))))
    }
}

fn parse(text: &str) -> Result<Node, String> {
    if text.len() > MAX_TEXT {
        return Err("Expression is too long".into());
    }
    let mut parser = Parser { rest: text, depth: 0 };
    let node = parser.binary(0)?;
    if !parser.rest.trim().is_empty() {
        return Err(format!("Unexpected input at '{}'", parser.rest));
    }
    Ok(node)
}

fn variables<'a>(node: &'a Node, out: &mut Vec<&'a str>) {
    match node {
        Node::Variable(name) => out.push(name),
        Node::Unary(_, a) | Node::Call(_, Some(a)) => variables(a, out),
        Node::Binary(_, a, b) => {
            variables(a, out);
            variables(b, out);
        }
        Node::Number(_) | Node::Call(_, None) => {}
    }
}

/// A scalar is a constant of the expression. It has no labels and matches every item.
enum Operand {
    Scalar(Option<f64>),
    Items(Vec<Item>),
}

fn map(operand: Operand, f: impl Fn(Option<f64>) -> Option<f64>) -> Operand {
    match operand {
        Operand::Scalar(v) => Operand::Scalar(f(v)),
        Operand::Items(mut items) => {
            for item in &mut items {
                item.values = item.values.iter().map(|v| f(*v)).collect();
            }
            Operand::Items(items)
        }
    }
}

fn truth(value: bool) -> f64 {
    f64::from(u8::from(value))
}

fn apply(op: &str, a: Option<f64>, b: Option<f64>) -> Option<f64> {
    let (a, b) = (a?, b?);
    Some(match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => a / b,
        "%" => a % b,
        "**" => a.powf(b),
        "==" => truth(a == b),
        "!=" => truth(a != b),
        ">" => truth(a > b),
        ">=" => truth(a >= b),
        "<" => truth(a < b),
        "<=" => truth(a <= b),
        "&&" => truth(a != 0.0 && b != 0.0),
        _ => truth(a != 0.0 || b != 0.0),
    })
}

/// Items match when the labels of one are contained in the other. Series match on equal times.
fn join(op: &str, left: &[Item], right: &[Item]) -> Result<Vec<Item>, String> {
    let subset = |a: &Labels, b: &Labels| a.iter().all(|(k, v)| b.get(k) == Some(v));
    let mut out = Vec::new();
    let mut points = 0;
    let (limit, mut memory) = (limits().math_memory, 0_usize);
    for a in left {
        for b in right {
            let labels = if subset(&a.labels, &b.labels) {
                &b.labels
            } else if subset(&b.labels, &a.labels) {
                &a.labels
            } else {
                continue;
            };
            // Known before anything is built, so queries whose labels stopped matching cannot
            // fill the memory with pairs.
            let name_bytes: usize = labels.iter().map(|(k, v)| k.len() + v.len()).sum();
            memory += a.values.len().max(b.values.len()) * size_of::<(i64, Option<f64>)>() + name_bytes;
            if limit > 0 && memory > limit {
                return Err(format!(
                    "Combining {} and {} series needs more than {limit} bytes, check that their labels match",
                    left.len(),
                    right.len()
                ));
            }
            let (times, values) = match (&a.times, &b.times) {
                (Some(at), Some(bt)) => {
                    let other: HashMap<i64, Option<f64>> = bt.iter().copied().zip(b.values.iter().copied()).collect();
                    let matched = at.iter().zip(&a.values);
                    let (times, values) = matched
                        .filter_map(|(t, v)| Some((*t, apply(op, *v, *other.get(t)?))))
                        .unzip();
                    (Some(times), values)
                }
                (Some(at), None) => (
                    Some(at.clone()),
                    a.values.iter().map(|v| apply(op, *v, b.values[0])).collect(),
                ),
                (None, Some(bt)) => (
                    Some(bt.clone()),
                    b.values.iter().map(|v| apply(op, a.values[0], *v)).collect(),
                ),
                (None, None) => (None, vec![apply(op, a.values[0], b.values[0])]),
            };
            let values: Vec<Option<f64>> = values;
            points += values.len();
            if out.len() == MAX_SERIES || points > MAX_POINTS {
                return Err("The expression result is too large".into());
            }
            out.push(Item {
                labels: labels.clone(),
                times,
                values,
            });
        }
    }
    Ok(out)
}

fn math(node: &Node, results: &BTreeMap<String, Outcome>) -> Result<Operand, String> {
    Ok(match node {
        Node::Number(v) => Operand::Scalar(Some(*v)),
        Node::Variable(name) => Operand::Items(input(results, name)?),
        Node::Unary(op, a) => {
            let negate = *op == "-";
            map(math(a, results)?, |v| {
                v.map(|v| if negate { -v } else { truth(v == 0.0) })
            })
        }
        Node::Call(name, None) => Operand::Scalar(match name.as_str() {
            "nan" => Some(f64::NAN),
            "inf" => Some(f64::INFINITY),
            "infn" => Some(f64::NEG_INFINITY),
            "null" => None,
            _ => return Err(format!("Unknown function {name}()")),
        }),
        Node::Call(name, Some(a)) => {
            let f: fn(Option<f64>) -> Option<f64> = match name.as_str() {
                "abs" => |v| v.map(f64::abs),
                "log" => |v| v.map(f64::ln),
                "round" => |v| v.map(f64::round),
                "ceil" => |v| v.map(f64::ceil),
                "floor" => |v| v.map(f64::floor),
                "is_nan" => |v| Some(truth(v.is_some_and(f64::is_nan))),
                "is_inf" => |v| Some(truth(v.is_some_and(f64::is_infinite))),
                "is_null" => |v| Some(truth(v.is_none())),
                "is_number" => |v| Some(truth(v.is_some_and(f64::is_finite))),
                _ => return Err(format!("Unknown function {name}()")),
            };
            map(math(a, results)?, f)
        }
        Node::Binary(op, a, b) => match (math(a, results)?, math(b, results)?) {
            (Operand::Scalar(a), Operand::Scalar(b)) => Operand::Scalar(apply(op, a, b)),
            (items, Operand::Scalar(b)) => map(items, |a| apply(op, a, b)),
            (Operand::Scalar(a), items) => map(items, |b| apply(op, a, b)),
            (Operand::Items(a), Operand::Items(b)) => Operand::Items(join(op, &a, &b)?),
        },
    })
}

// Reduce, resample, threshold.

fn aggregate(name: &str, values: &[Option<f64>]) -> Result<Option<f64>, String> {
    let known: Option<Vec<f64>> = values.iter().copied().collect();
    Ok(match name {
        "count" => Some(values.len() as f64),
        "last" => values.last().copied().flatten(),
        // Anything else is unknown as soon as one value is.
        "sum" => known.map(|v| v.iter().sum()),
        "mean" => known
            .filter(|v| !v.is_empty())
            .map(|v| v.iter().sum::<f64>() / v.len() as f64),
        "min" => known.and_then(|v| v.into_iter().reduce(f64::min)),
        "max" => known.and_then(|v| v.into_iter().reduce(f64::max)),
        "median" => known.filter(|v| !v.is_empty()).map(|mut v| {
            v.sort_by(f64::total_cmp);
            (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.0
        }),
        other => return Err(format!("Unknown reducer '{other}'")),
    })
}

fn reduce(query: &Value, items: Vec<Item>) -> Result<Vec<Item>, String> {
    let reducer = query["reducer"].as_str().unwrap_or_default();
    let mode = query["settings"]["mode"].as_str().unwrap_or_default();
    let replacement = query["settings"]["replaceWithValue"].as_f64().unwrap_or(0.0);
    items
        .into_iter()
        .map(|item| {
            if item.times.is_none() {
                return Err("Reduce needs time series".into());
            }
            let finite = |v: &Option<f64>| v.is_some_and(f64::is_finite);
            let values: Vec<Option<f64>> = match mode {
                "dropNN" => item.values.into_iter().filter(finite).collect(),
                "replaceNN" => {
                    let replace = |v| if finite(&v) { v } else { Some(replacement) };
                    item.values.into_iter().map(replace).collect()
                }
                _ => item.values,
            };
            Ok(Item {
                labels: item.labels,
                times: None,
                values: vec![aggregate(reducer, &values)?],
            })
        })
        .collect()
}

/// One point every `window` across the query range, each summarising the window that ends there.
fn resample(query: &Value, items: Vec<Item>, range: Range) -> Result<Vec<Item>, String> {
    let window = query["window"]
        .as_str()
        .and_then(duration)
        .map(|d| d.as_millis() as i64)
        .filter(|ms| *ms > 0)
        .ok_or("Resample needs a window such as 10s")?;
    let count = (range.to - range.from) / window + 1;
    if count as u128 * items.len().max(1) as u128 > MAX_POINTS as u128 {
        return Err("The resample window is too small for this range".into());
    }
    let downsampler = query["downsampler"].as_str().unwrap_or("mean");
    let upsampler = query["upsampler"].as_str().unwrap_or("fillna");
    items
        .into_iter()
        .map(|item| {
            let times = item.times.ok_or("Resample needs time series")?;
            let mut points: Vec<(i64, Option<f64>)> = times.into_iter().zip(item.values).collect();
            points.sort_by_key(|p| p.0);
            let (mut start, mut end) = (0, 0);
            let mut out = (Vec::new(), Vec::new());
            for i in 0..count {
                let at = range.from + i * window;
                while start < points.len() && points[start].0 <= at - window {
                    start += 1;
                }
                while end < points.len() && points[end].0 <= at {
                    end += 1;
                }
                let inside: Vec<Option<f64>> = points[start..end].iter().filter_map(|p| p.1.map(Some)).collect();
                let value = if inside.is_empty() {
                    match upsampler {
                        "pad" => points[..end].last().and_then(|p| p.1),
                        "backfilling" => points.get(end).and_then(|p| p.1),
                        _ => None,
                    }
                } else {
                    aggregate(downsampler, &inside)?
                };
                out.0.push(at);
                out.1.push(value);
            }
            Ok(Item {
                labels: item.labels,
                times: Some(out.0),
                values: out.1,
            })
        })
        .collect()
}

/// 1 where the condition holds, 0 where it does not. With an `unloadEvaluator`, a series named in
/// `loadedDimensions` is already firing and stays 1 until that one is met.
fn threshold(query: &Value, items: Vec<Item>) -> Result<Vec<Item>, String> {
    let condition = &query["conditions"][0];
    let start = evaluation(&condition["evaluator"])?;
    let stop = match &condition["unloadEvaluator"] {
        Value::Null => None,
        unload => Some(evaluation(unload)?),
    };
    let loaded: Vec<Labels> = serde_json::from_value(query["loadedDimensions"].clone()).unwrap_or_default();
    let judge = |item: Item| {
        let stop = stop.as_ref().filter(|_| loaded.contains(&item.labels));
        let test = |v: f64| stop.map_or_else(|| start(v), |stop| !stop(v));
        let Operand::Items(mut judged) = map(Operand::Items(vec![item]), |v| v.map(|v| truth(test(v)))) else {
            unreachable!("map keeps the shape of its operand");
        };
        judged.remove(0)
    };
    Ok(items.into_iter().map(judge).collect())
}

fn evaluation(evaluator: &Value) -> Result<Box<dyn Fn(f64) -> bool>, String> {
    let param = |i: usize| {
        evaluator["params"][i]
            .as_f64()
            .ok_or_else(|| "Threshold is missing a value".to_owned())
    };
    let kind = evaluator["type"].as_str().unwrap_or_default();
    let a = param(0)?;
    let b = if kind.contains("range") { param(1)? } else { a };
    let (low, high) = (a.min(b), a.max(b));
    let test: Box<dyn Fn(f64) -> bool> = match kind {
        "gt" => Box::new(move |v| v > a),
        "lt" => Box::new(move |v| v < a),
        "gte" => Box::new(move |v| v >= a),
        "lte" => Box::new(move |v| v <= a),
        "eq" => Box::new(move |v| v == a),
        "ne" => Box::new(move |v| v != a),
        "within_range" => Box::new(move |v| v > low && v < high),
        "outside_range" => Box::new(move |v| v < low || v > high),
        "within_range_included" => Box::new(move |v| v >= low && v <= high),
        "outside_range_included" => Box::new(move |v| v <= low || v >= high),
        other => return Err(format!("Unknown threshold type '{other}'")),
    };
    Ok(test)
}

// Classic conditions: the single expression of old alert rules.

fn condition(condition: &Value, items: &[Item]) -> Result<Option<bool>, String> {
    let evaluator = &condition["evaluator"];
    let how = condition["reducer"]["type"].as_str().unwrap_or("avg");
    let test = evaluator["type"].as_str().unwrap_or_default();
    let mut reduced = Vec::new();
    for item in items {
        // Unlike the reduce step, unknown values are skipped.
        let known: Vec<f64> = item
            .values
            .iter()
            .flatten()
            .copied()
            .filter(|v| v.is_finite())
            .collect();
        let change = |percent: bool, absolute: bool| {
            let (first, last) = (*known.first()?, *known.last()?);
            let mut diff = last - first;
            if percent {
                diff = diff / first.abs() * 100.0;
            }
            Some(if absolute { diff.abs() } else { diff })
        };
        let values: Vec<Option<f64>> = known.iter().copied().map(Some).collect();
        reduced.push(match how {
            "avg" => aggregate("mean", &values)?,
            "last" => known.last().copied(),
            "count_non_null" => (!known.is_empty()).then_some(known.len() as f64),
            "diff" => change(false, false),
            "diff_abs" => change(false, true),
            "percent_diff" => change(true, false),
            "percent_diff_abs" => change(true, true),
            _ if known.is_empty() => None,
            other => aggregate(other, &values)?,
        });
    }
    if test == "no_value" {
        return Ok(Some(reduced.iter().all(Option::is_none)));
    }
    let mut known = Vec::new();
    for value in reduced.iter().flatten() {
        let item = Item {
            labels: Labels::new(),
            times: None,
            values: vec![Some(*value)],
        };
        let query = serde_json::json!({ "conditions": [{ "evaluator": evaluator }] });
        known.push(threshold(&query, vec![item])?[0].values[0] == Some(1.0));
    }
    Ok((!known.is_empty()).then(|| known.contains(&true)))
}

/// Conditions are joined from left to right. The result is 1, 0 or unknown when data is missing.
fn classic(query: &Value, results: &BTreeMap<String, Outcome>) -> Result<Vec<Item>, String> {
    let mut total: Option<Option<bool>> = None;
    for part in query["conditions"].as_array().into_iter().flatten() {
        let name = part["query"]["params"][0]
            .as_str()
            .ok_or("A condition names no query")?;
        let found = condition(part, &input(results, name)?)?;
        total = Some(match total {
            None => found,
            Some(before) if part["operator"]["type"] == "or" => match (before, found) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            Some(before) => match (before, found) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
        });
    }
    let total = total.ok_or("There are no conditions")?;
    Ok(vec![Item {
        labels: Labels::new(),
        times: None,
        values: vec![total.map(truth)],
    }])
}

// Evaluation order.

fn input(results: &BTreeMap<String, Outcome>, name: &str) -> Result<Vec<Item>, String> {
    match results.get(name) {
        Some(Ok(frames)) => Ok(items(frames)),
        Some(Err(_)) => Err(format!("Query {name} failed")),
        None => Err(format!("There is no query {name}")),
    }
}

/// The other query an expression other than math reads.
fn source_of(query: &Value) -> &str {
    let name = query["expression"].as_str().unwrap_or_default().trim();
    name.trim_start_matches('$').trim_matches(['{', '}'])
}

fn run(query: &Value, node: Option<&Node>, results: &BTreeMap<String, Outcome>, range: Range) -> Outcome {
    if let Some(node) = node {
        return Ok(match math(node, results)? {
            Operand::Items(items) => frames(items),
            Operand::Scalar(value) => frames(vec![Item {
                labels: Labels::new(),
                times: None,
                values: vec![value],
            }]),
        });
    }
    if query["type"] == "classic_conditions" {
        return Ok(frames(classic(query, results)?));
    }
    let items = input(results, source_of(query))?;
    let items = match query["type"].as_str() {
        Some("reduce") => reduce(query, items)?,
        Some("resample") => resample(query, items, range)?,
        Some("threshold") => threshold(query, items)?,
        other => return Err(format!("Unknown expression type '{}'", other.unwrap_or_default())),
    };
    Ok(frames(items))
}

/// The words of a SQL expression, those naming a query are the tables it reads.
fn words(query: &Value) -> impl Iterator<Item = &str> {
    let text = query["expression"].as_str().unwrap_or_default();
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
}

async fn sql_expression(query: &Value, results: &BTreeMap<String, Outcome>) -> Outcome {
    let mut inputs: Vec<(&str, &[Frame])> = Vec::new();
    for word in words(query) {
        let Some((name, outcome)) = results.get_key_value(word) else {
            continue;
        };
        if inputs.iter().any(|(seen, _)| seen.eq_ignore_ascii_case(name)) {
            continue;
        }
        match outcome {
            Ok(frames) => inputs.push((name, frames)),
            Err(_) => return Err(format!("Query {name} failed")),
        }
    }
    let statement = query["expression"].as_str().unwrap_or_default();
    sqlexpr::run(statement, &inputs).await
}

/// Runs every expression after the queries and expressions it reads, each over its own window.
pub async fn evaluate(expressions: BTreeMap<String, (Value, Range)>, results: &mut BTreeMap<String, Outcome>) {
    let mut pending = Vec::new();
    for (ref_id, (query, range)) in expressions {
        let node = if query["type"] == "math" {
            match parse(query["expression"].as_str().unwrap_or_default()) {
                Ok(node) => Some(node),
                Err(error) => {
                    results.insert(ref_id, Err(error));
                    continue;
                }
            }
        } else {
            None
        };
        pending.push((ref_id, query, range, node));
    }
    loop {
        let ready = pending.iter().position(|(id, query, _, node)| {
            let mut needs = Vec::new();
            match node {
                Some(node) => variables(node, &mut needs),
                None if query["type"] == "classic_conditions" => {
                    let conditions = query["conditions"].as_array().into_iter().flatten();
                    needs.extend(conditions.filter_map(|c| c["query"]["params"][0].as_str()));
                }
                None => needs.push(source_of(query)),
            }
            if query["type"] == "sql" {
                needs = words(query).collect();
            }
            // A name that is no query at all does not block, running it reports the mistake.
            needs
                .iter()
                .all(|name| *id == *name || !pending.iter().any(|(other, ..)| other == name))
        });
        let Some(ready) = ready else { break };
        let (ref_id, query, range, node) = pending.remove(ready);
        let outcome = if query["type"] == "sql" {
            sql_expression(&query, results).await
        } else {
            run(&query, node.as_ref(), results, range)
        };
        results.insert(ref_id, outcome);
    }
    for (ref_id, ..) in pending {
        results.insert(ref_id, Err("Expressions depend on each other".into()));
    }
}
