//! Message templates: stored per org, and a renderer for the `{{ }}` syntax that exported alerting
//! files use. Supported: fields, variables, `if`, `range`, `with`, `define`, `template`, `block`,
//! pipelines and the functions in `function`.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::settings::Settings;
use crate::{AppState, error::Error, session::Session};

const MAX_OUTPUT: usize = 64 << 10;
const MAX_STEPS: u32 = 100_000;
const MAX_DEPTH: u32 = 32;
const MAX_SOURCE: usize = 64 << 10;

/// Renders one text against `data`. Used for rule labels and annotations too, where `$labels`,
/// `$values` and `$value` mean the fields of those names.
pub fn render(text: &str, data: &Value) -> Result<String, String> {
    render_with(&[], text, data)
}

/// Like `render`, with the org's templates `(name, body)` available to `{{ template }}`.
pub fn render_with(library: &[(String, String)], text: &str, data: &Value) -> Result<String, String> {
    let mut defines = HashMap::new();
    for (name, body) in library {
        let nodes = parse(body, &mut defines)?;
        defines.entry(name.clone()).or_insert(nodes);
    }
    let nodes = parse(text, &mut defines)?;
    // Templates go through labels in alphabetical order.
    let mut data = data.clone();
    data.sort_all_objects();
    let mut run = Run {
        defines: &defines,
        out: String::new(),
        steps: 0,
        root: &data,
        vars: Vec::new(),
    };
    run.block(&nodes, &data, 0)?;
    Ok(run.out)
}

enum Term {
    Dot(Vec<String>),
    Var(String, Vec<String>),
    Literal(Value),
    Function(String),
    Group(Box<Pipeline>, Vec<String>),
}

struct Pipeline(Vec<Vec<Term>>);

enum Node {
    Text(String),
    Print(Pipeline),
    Set(String, bool, Pipeline),
    If(Vec<(Pipeline, Vec<Node>)>, Vec<Node>),
    With(Pipeline, Vec<Node>, Vec<Node>),
    Range(Vec<String>, Pipeline, Vec<Node>, Vec<Node>),
    Template(String, Option<Pipeline>),
}

enum Piece {
    Text(String),
    Action(String),
}

/// Splits text and actions, honouring the `{{-` and `-}}` space trimming.
fn pieces(source: &str) -> Result<Vec<Piece>, String> {
    let mut out = Vec::new();
    let mut rest = source;
    let mut trim = false;
    loop {
        let (text, action) = match rest.find("{{") {
            Some(at) => (&rest[..at], Some(&rest[at + 2..])),
            None => (rest, None),
        };
        let mut text = if trim { text.trim_start() } else { text };
        let Some(mut action) = action else {
            out.push(Piece::Text(text.to_owned()));
            return Ok(out);
        };
        if let Some(cut) = action.strip_prefix("- ") {
            action = cut;
            text = text.trim_end();
        }
        out.push(Piece::Text(text.to_owned()));
        // The closing braces may also appear inside a quoted string.
        let mut quote = None;
        let mut escaped = false;
        let end = action.char_indices().find_map(|(i, c)| {
            match quote {
                Some(open) if c == open && !escaped => quote = None,
                Some(_) => escaped = c == '\\' && !escaped,
                None if c == '"' || c == '`' => quote = Some(c),
                None if action[i..].starts_with("}}") => return Some(i),
                None => {}
            }
            None
        });
        let end = end.ok_or("An action is not closed with }}")?;
        let mut body = &action[..end];
        trim = body.ends_with(" -");
        if trim {
            body = &body[..body.len() - 2];
        }
        out.push(Piece::Action(body.trim().to_owned()));
        rest = &action[end + 2..];
    }
}

fn words(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '(' | ')' | '|' | ',' | '=' => out.push(c.to_string()),
            ':' if chars.next_if_eq(&'=').is_some() => out.push(":=".into()),
            '"' | '`' => {
                let mut word = String::from("\"");
                loop {
                    match chars.next().ok_or("A string is not closed")? {
                        end if end == c => break,
                        '\\' if c == '"' => word.push(match chars.next().ok_or("A string is not closed")? {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        }),
                        other => word.push(other),
                    }
                }
                out.push(word);
            }
            _ => {
                let mut word = c.to_string();
                while let Some(next) = chars.next_if(|n| !n.is_whitespace() && !"()|,=:".contains(*n)) {
                    word.push(next);
                }
                out.push(word);
            }
        }
    }
    Ok(out)
}

fn path(text: &str) -> Vec<String> {
    text.split('.').filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

fn pipeline(words: &[String], at: &mut usize, depth: u32) -> Result<Pipeline, String> {
    if depth > MAX_DEPTH {
        return Err("Brackets are nested too deeply".into());
    }
    let mut commands = vec![Vec::new()];
    while let Some(word) = words.get(*at) {
        let term = match word.as_str() {
            ")" => break,
            "|" => {
                commands.push(Vec::new());
                *at += 1;
                continue;
            }
            "(" => {
                *at += 1;
                let inner = pipeline(words, at, depth + 1)?;
                if words.get(*at).map(String::as_str) != Some(")") {
                    return Err("A bracket is not closed".into());
                }
                let fields = words.get(*at + 1).filter(|w| w.starts_with('.') && w.len() > 1);
                let fields = fields.map(|w| path(w)).unwrap_or_default();
                if !fields.is_empty() {
                    *at += 1;
                }
                Term::Group(Box::new(inner), fields)
            }
            "true" => Term::Literal(json!(true)),
            "false" => Term::Literal(json!(false)),
            "nil" => Term::Literal(Value::Null),
            word if word.starts_with('"') => Term::Literal(json!(word[1..])),
            word if word.starts_with('.') => Term::Dot(path(word)),
            word if word.starts_with('$') => {
                let mut parts = path(word);
                let name = parts.remove(0);
                Term::Var(name, parts)
            }
            word => match serde_json::from_str::<serde_json::Number>(word) {
                Ok(number) => Term::Literal(Value::Number(number)),
                Err(_) => Term::Function(word.to_owned()),
            },
        };
        commands.last_mut().ok_or("Empty pipeline")?.push(term);
        *at += 1;
    }
    if commands.iter().any(Vec::is_empty) {
        return Err("An action is missing a value".into());
    }
    Ok(Pipeline(commands))
}

fn expression(words: &[String]) -> Result<Pipeline, String> {
    let mut at = 0;
    let found = pipeline(words, &mut at, 0)?;
    if at != words.len() {
        return Err("There is a stray bracket".into());
    }
    Ok(found)
}

type Defines = HashMap<String, Vec<Node>>;

/// Parses nodes until `end` or `else`, returning the words of that closing action.
fn nodes(
    pieces: &mut std::vec::IntoIter<Piece>,
    defines: &mut Defines,
    depth: u32,
) -> Result<(Vec<Node>, Vec<String>), String> {
    if depth > MAX_DEPTH {
        return Err("Blocks are nested too deeply".into());
    }
    let mut out = Vec::new();
    while let Some(piece) = pieces.next() {
        let action = match piece {
            Piece::Text(text) => {
                out.push(Node::Text(text));
                continue;
            }
            Piece::Action(action) => action,
        };
        if action.starts_with("/*") {
            continue;
        }
        let words = words(&action)?;
        let Some(first) = words.first() else {
            return Err("An action is empty".into());
        };
        let name = |at: usize| {
            words
                .get(at)
                .and_then(|w| w.strip_prefix('"'))
                .map(str::to_owned)
                .ok_or("A template name must be quoted")
        };
        match first.as_str() {
            "end" | "else" => return Ok((out, words)),
            "if" => out.push(condition(pieces, defines, depth, &words[1..])?),
            "with" => {
                let test = expression(&words[1..])?;
                let (body, other) = body_and_else(pieces, defines, depth)?;
                out.push(Node::With(test, body, other));
            }
            "range" => {
                let declared = words.iter().position(|w| w == ":=");
                let vars = declared.map_or_else(Vec::new, |at| {
                    words[1..at]
                        .iter()
                        .filter(|w| *w != ",")
                        .map(|w| path(w).concat())
                        .collect()
                });
                let over = expression(&words[declared.map_or(1, |at| at + 1)..])?;
                let (body, other) = body_and_else(pieces, defines, depth)?;
                out.push(Node::Range(vars, over, body, other));
            }
            "define" => {
                let name = name(1)?;
                let (body, _) = nodes(pieces, defines, depth + 1)?;
                defines.insert(name, body);
            }
            "block" => {
                let name = name(1)?;
                let with = expression(&words[2..])?;
                let (body, _) = nodes(pieces, defines, depth + 1)?;
                defines.entry(name.clone()).or_insert(body);
                out.push(Node::Template(name, Some(with)));
            }
            "template" => {
                let with = (words.len() > 2).then(|| expression(&words[2..])).transpose()?;
                out.push(Node::Template(name(1)?, with));
            }
            first if first.starts_with('$') && matches!(words.get(1).map(String::as_str), Some(":=" | "=")) => {
                let declare = words[1] == ":=";
                out.push(Node::Set(path(first).concat(), declare, expression(&words[2..])?));
            }
            _ => out.push(Node::Print(expression(&words)?)),
        }
    }
    Ok((out, Vec::new()))
}

fn body_and_else(
    pieces: &mut std::vec::IntoIter<Piece>,
    defines: &mut Defines,
    depth: u32,
) -> Result<(Vec<Node>, Vec<Node>), String> {
    let (body, stop) = nodes(pieces, defines, depth + 1)?;
    match stop.first().map(String::as_str) {
        Some("end") => Ok((body, Vec::new())),
        Some("else") => {
            let (other, stop) = nodes(pieces, defines, depth + 1)?;
            if stop.first().map(String::as_str) != Some("end") {
                return Err("A block is missing its end".into());
            }
            Ok((body, other))
        }
        _ => Err("A block is missing its end".into()),
    }
}

fn condition(
    pieces: &mut std::vec::IntoIter<Piece>,
    defines: &mut Defines,
    depth: u32,
    first: &[String],
) -> Result<Node, String> {
    let mut branches = Vec::new();
    let mut test = expression(first)?;
    loop {
        let (body, stop) = nodes(pieces, defines, depth + 1)?;
        branches.push((test, body));
        match stop.first().map(String::as_str) {
            Some("end") => return Ok(Node::If(branches, Vec::new())),
            Some("else") if stop.get(1).map(String::as_str) == Some("if") => test = expression(&stop[2..])?,
            Some("else") => {
                let (other, stop) = nodes(pieces, defines, depth + 1)?;
                if stop.first().map(String::as_str) != Some("end") {
                    return Err("A block is missing its end".into());
                }
                return Ok(Node::If(branches, other));
            }
            _ => return Err("A block is missing its end".into()),
        }
    }
}

fn parse(source: &str, defines: &mut Defines) -> Result<Vec<Node>, String> {
    if source.len() > MAX_SOURCE {
        return Err("The template is too long".into());
    }
    let (found, stop) = nodes(&mut pieces(source)?.into_iter(), defines, 0)?;
    if !stop.is_empty() {
        return Err("There is an end or else without a block".into());
    }
    Ok(found)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => f.to_string(),
            _ => n.to_string(),
        },
        // A query result of a rule, `{{ $values.B }}` means its value.
        Value::Object(map) if map.len() == 2 && map.contains_key("Labels") && map.contains_key("Value") => {
            text(&map["Value"])
        }
        other => other.to_string(),
    }
}

/// One step of a field path. Lists of alerts and label maps have a few helpers of their own.
fn field(value: &Value, name: &str) -> Value {
    match value {
        Value::Object(map) => match map.get(name) {
            Some(found) => found.clone(),
            None => match name {
                "SortedPairs" => map.iter().map(|(n, v)| json!({ "Name": n, "Value": v })).collect(),
                "Names" => map.keys().cloned().collect(),
                "Values" => map.values().cloned().collect(),
                _ => Value::Null,
            },
        },
        Value::Array(list) if matches!(name, "Firing" | "Resolved") => list
            .iter()
            .filter(|alert| alert["Status"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(name)))
            .cloned()
            .collect(),
        _ => Value::Null,
    }
}

fn walk(value: &Value, path: &[String]) -> Value {
    path.iter().fold(value.clone(), |value, name| field(&value, name))
}

fn format(pattern: &str, args: &[Value]) -> String {
    let mut out = String::new();
    let mut args = args.iter();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut precision = None;
        if chars.next_if_eq(&'.').is_some() {
            let mut digits = String::new();
            while let Some(d) = chars.next_if(char::is_ascii_digit) {
                digits.push(d);
            }
            precision = digits.parse::<usize>().ok().map(|p| p.min(17));
        }
        let verb = chars.next();
        if verb == Some('%') {
            out.push('%');
            continue;
        }
        let value = args.next().cloned().unwrap_or_default();
        match (verb, precision, value.as_f64()) {
            (Some('f'), precision, Some(number)) => out += &format!("{number:.*}", precision.unwrap_or(6)),
            (Some('q'), ..) => out += &json!(text(&value)).to_string(),
            _ => out += &text(&value),
        }
    }
    out
}

fn function(name: &str, args: &[Value]) -> Result<Value, String> {
    let arg = |at: usize| args.get(at).ok_or_else(|| format!("{name} needs more arguments"));
    let string = |at: usize| arg(at).map(text);
    let number = |at: usize| arg(at).map(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0.0));
    let order = || -> Result<std::cmp::Ordering, String> {
        Ok(match (arg(0)?, arg(1)?) {
            (Value::String(a), Value::String(b)) => a.cmp(b),
            _ => number(0)?.total_cmp(&number(1)?),
        })
    };
    let same = |a: &Value, b: &Value| a == b || a.as_f64().is_some_and(|x| b.as_f64() == Some(x));
    Ok(match name {
        "eq" => json!(
            args.iter()
                .skip(1)
                .any(|other| args.first().is_some_and(|a| same(a, other)))
        ),
        "ne" => json!(!same(arg(0)?, arg(1)?)),
        "lt" => json!(order()?.is_lt()),
        "le" => json!(order()?.is_le()),
        "gt" => json!(order()?.is_gt()),
        "ge" => json!(order()?.is_ge()),
        "and" => args
            .iter()
            .find(|a| !truthy(a))
            .or(args.last())
            .cloned()
            .unwrap_or_default(),
        "or" => args
            .iter()
            .find(|a| truthy(a))
            .or(args.last())
            .cloned()
            .unwrap_or_default(),
        "not" => json!(!truthy(arg(0)?)),
        "len" => json!(match arg(0)? {
            Value::Array(a) => a.len(),
            Value::Object(o) => o.len(),
            other => text(other).chars().count(),
        }),
        "index" => args.iter().skip(1).try_fold(arg(0)?.clone(), |value, key| {
            Ok::<_, String>(match key.as_u64() {
                Some(at) => value.get(at as usize).cloned().unwrap_or_default(),
                None => field(&value, &text(key)),
            })
        })?,
        "print" => json!(args.iter().map(text).collect::<String>()),
        "println" => json!(args.iter().map(text).collect::<Vec<_>>().join(" ") + "\n"),
        "printf" => json!(format(&string(0)?, args.get(1..).unwrap_or_default())),
        "toUpper" => json!(string(0)?.to_uppercase()),
        "toLower" => json!(string(0)?.to_lowercase()),
        "title" => json!(
            string(0)?
                .split(' ')
                .map(|word| {
                    let mut chars = word.chars();
                    chars.next().map_or_else(String::new, |first| {
                        first.to_uppercase().collect::<String>() + chars.as_str()
                    })
                })
                .collect::<Vec<_>>()
                .join(" ")
        ),
        "trimSpace" => json!(string(0)?.trim()),
        "join" => json!(
            arg(1)?
                .as_array()
                .map(|list| list.iter().map(text).collect::<Vec<_>>().join(&text(&args[0])))
                .unwrap_or_default()
        ),
        "default" => {
            if args.len() > 1 && truthy(&args[1]) {
                args[1].clone()
            } else {
                arg(0)?.clone()
            }
        }
        "humanize" => {
            let mut value = number(0)?;
            let mut unit = "";
            for next in ["k", "M", "G", "T", "P"] {
                if value.abs() < 1000.0 {
                    break;
                }
                value /= 1000.0;
                unit = next;
            }
            json!(format!("{}{unit}", (value * 100.0).round() / 100.0))
        }
        _ => return Err(format!("There is no function called {name}")),
    })
}

struct Run<'a> {
    defines: &'a Defines,
    out: String,
    steps: u32,
    root: &'a Value,
    vars: Vec<(String, Value)>,
}

impl Run<'_> {
    fn write(&mut self, text: &str) -> Result<(), String> {
        if self.out.len() + text.len() > MAX_OUTPUT {
            return Err("The template produces too much text".into());
        }
        self.out.push_str(text);
        Ok(())
    }

    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err("The template takes too long".into());
        }
        Ok(())
    }

    fn variable(&self, name: &str) -> Result<Value, String> {
        if let Some((_, value)) = self.vars.iter().rev().find(|(known, _)| known == name) {
            return Ok(value.clone());
        }
        let field_name = match name {
            "$" => return Ok(self.root.clone()),
            "$labels" => "Labels",
            "$values" => "Values",
            "$value" => "Value",
            _ => return Err(format!("{name} is not defined")),
        };
        Ok(self.root.get(field_name).cloned().unwrap_or_default())
    }

    fn term(&mut self, term: &Term, dot: &Value) -> Result<Value, String> {
        Ok(match term {
            Term::Dot(path) => walk(dot, path),
            Term::Var(name, path) => walk(&self.variable(name)?, path),
            Term::Literal(value) => value.clone(),
            Term::Function(name) => function(name, &[])?,
            Term::Group(inner, path) => walk(&self.eval(inner, dot)?, path),
        })
    }

    fn eval(&mut self, pipeline: &Pipeline, dot: &Value) -> Result<Value, String> {
        let mut piped = None;
        for command in &pipeline.0 {
            self.step()?;
            piped = Some(match command.first() {
                Some(Term::Function(name)) => {
                    let mut args = Vec::new();
                    for term in &command[1..] {
                        args.push(self.term(term, dot)?);
                    }
                    args.extend(piped);
                    function(name, &args)?
                }
                Some(term) if command.len() == 1 && piped.is_none() => self.term(term, dot)?,
                _ => return Err("Only a function takes arguments".into()),
            });
        }
        Ok(piped.unwrap_or_default())
    }

    fn block(&mut self, nodes: &[Node], dot: &Value, depth: u32) -> Result<(), String> {
        let scope = self.vars.len();
        for node in nodes {
            self.step()?;
            match node {
                Node::Text(text) => self.write(text)?,
                Node::Print(pipeline) => {
                    let value = self.eval(pipeline, dot)?;
                    self.write(&text(&value))?;
                }
                Node::Set(name, declare, pipeline) => {
                    let value = self.eval(pipeline, dot)?;
                    let name = format!("${}", name.trim_start_matches('$'));
                    match self.vars.iter_mut().rev().find(|(known, _)| *known == name) {
                        Some(slot) if !declare => slot.1 = value,
                        _ => self.vars.push((name, value)),
                    }
                }
                Node::If(branches, other) => {
                    let mut chosen = other;
                    for (test, body) in branches {
                        if truthy(&self.eval(test, dot)?) {
                            chosen = body;
                            break;
                        }
                    }
                    self.block(chosen, dot, depth)?;
                }
                Node::With(test, body, other) => {
                    let value = self.eval(test, dot)?;
                    if truthy(&value) {
                        self.block(body, &value, depth)?;
                    } else {
                        self.block(other, dot, depth)?;
                    }
                }
                Node::Range(vars, over, body, other) => {
                    let items: Vec<(Value, Value)> = match self.eval(over, dot)? {
                        Value::Array(list) => list.into_iter().enumerate().map(|(i, v)| (json!(i), v)).collect(),
                        Value::Object(map) => map.into_iter().map(|(k, v)| (json!(k), v)).collect(),
                        _ => Vec::new(),
                    };
                    if items.is_empty() {
                        self.block(other, dot, depth)?;
                    }
                    for (key, value) in items {
                        self.step()?;
                        let mark = self.vars.len();
                        let named = |name: &String| format!("${}", name.trim_start_matches('$'));
                        match vars.as_slice() {
                            [one] => self.vars.push((named(one), value.clone())),
                            [first, second] => {
                                self.vars.push((named(first), key));
                                self.vars.push((named(second), value.clone()));
                            }
                            _ => {}
                        }
                        self.block(body, &value, depth)?;
                        self.vars.truncate(mark);
                    }
                }
                Node::Template(name, with) => {
                    if depth >= MAX_DEPTH {
                        return Err("Templates include each other too deeply".into());
                    }
                    let value = match with {
                        Some(pipeline) => self.eval(pipeline, dot)?,
                        None => Value::Null,
                    };
                    let defines = self.defines;
                    let body = defines
                        .get(name)
                        .ok_or_else(|| format!("There is no template called {name}"))?;
                    self.block(body, &value, depth + 1)?;
                }
            }
        }
        self.vars.truncate(scope);
        Ok(())
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v1/provisioning/templates", get(list)).route(
        "/api/v1/provisioning/templates/{name}",
        get(read).put(save).delete(remove),
    )
}

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "No template with this name");

pub async fn library(pool: &PgPool, org_id: i64) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT name, body FROM notification_template WHERE org_id = $1 ORDER BY name")
        .bind(org_id)
        .fetch_all(pool)
        .await
}

fn view(name: &str, body: &str) -> Value {
    let version = hex::encode(&Sha256::digest(body)[..8]);
    json!({ "name": name, "template": body, "version": version })
}

pub async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let found = library(&pool, me.org_id).await?;
    Ok(Json(found.iter().map(|(name, body)| view(name, body)).collect()))
}

async fn body_of(pool: &PgPool, org_id: i64, name: &str) -> Result<Option<String>, Error> {
    Ok(
        sqlx::query_scalar("SELECT body FROM notification_template WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await?,
    )
}

async fn read(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    let body = body_of(&pool, me.org_id, &name).await?.ok_or(NOT_FOUND)?;
    Ok(Json(view(&name, &body)))
}

#[derive(Deserialize)]
pub struct Content {
    template: String,
    #[serde(default)]
    version: String,
}

/// Whether an action that prints `.ExternalURL` is followed by a slash.
fn slash_after_external_url(template: &str) -> bool {
    template.split(".ExternalURL").skip(1).any(|rest| {
        let end = rest.trim_start().trim_start_matches('-').strip_prefix("}}");
        end.is_some_and(|after| after.starts_with('/'))
    })
}

pub async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Json(new): Json<Content>,
) -> Result<(StatusCode, Json<Value>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    if name.trim().is_empty() || parse(&new.template, &mut HashMap::new()).is_err() {
        return Err(Error::new(StatusCode::BAD_REQUEST, "The template cannot be parsed"));
    }
    let strict = Settings::load(&pool)
        .await?
        .is("unified_alerting.validate_template_external_url", "true");
    if strict && slash_after_external_url(&new.template) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "ExternalURL ends with a slash, do not add another one after it",
        ));
    }
    let old = body_of(&pool, me.org_id, &name).await?;
    if !new.version.is_empty() && old.is_none_or(|old| view(&name, &old)["version"] != new.version) {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "The template was changed by someone else",
        ));
    }
    sqlx::query(
        "INSERT INTO notification_template (org_id, name, body) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, name) DO UPDATE SET body = excluded.body",
    )
    .bind(me.org_id)
    .bind(&name)
    .bind(&new.template)
    .execute(&pool)
    .await?;
    Ok((StatusCode::ACCEPTED, Json(view(&name, &new.template))))
}

/// Writes the template of a provisioning file.
pub async fn provision(me: Session, pool: PgPool, name: &str, template: &str) -> anyhow::Result<()> {
    let new = Content {
        template: template.to_owned(),
        version: String::new(),
    };
    let _ = save(me, State(pool), Path(name.to_owned()), Json(new)).await?;
    Ok(())
}

/// `version`, when given, must be the one the template has now.
#[derive(Default, Deserialize)]
pub struct Expected {
    #[serde(default)]
    version: String,
}

pub async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(expected): Query<Expected>,
) -> Result<StatusCode, Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    if !expected.version.is_empty() {
        let old = body_of(&pool, me.org_id, &name).await?.ok_or(NOT_FOUND)?;
        if view(&name, &old)["version"] != expected.version {
            return Err(Error::new(
                StatusCode::CONFLICT,
                "The template was changed by someone else",
            ));
        }
    }
    let done = sqlx::query("DELETE FROM notification_template WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    #[test]
    fn the_template_language_covers_what_exported_files_use() {
        let data = json!({
            "Status": "firing",
            "Labels": { "host": "db1", "env": "prod" },
            "Value": 1234.5,
            "Alerts": [
                { "Status": "firing", "Labels": { "host": "db1" } },
                { "Status": "resolved", "Labels": { "host": "db2" } },
            ],
        });
        for (source, expected) in [
            ("plain", "plain"),
            ("{{ .Labels.host }}", "db1"),
            ("{{ $labels.env }}/{{ $value }}", "prod/1234.5"),
            ("{{ .Labels.missing }}", ""),
            ("a  {{- \"b\" -}}  c", "abc"),
            ("{{/* note */}}x", "x"),
            ("{{ if eq .Status \"firing\" }}up{{ else }}down{{ end }}", "up"),
            (
                "{{ if .Labels.none }}a{{ else if gt .Value 1000 }}b{{ else }}c{{ end }}",
                "b",
            ),
            ("{{ range .Alerts }}{{ .Labels.host }};{{ end }}", "db1;db2;"),
            ("{{ range .Alerts.Firing }}{{ .Labels.host }}{{ end }}", "db1"),
            ("{{ len .Alerts.Resolved }}", "1"),
            (
                "{{ range $k, $v := .Labels }}{{ $k }}={{ $v }} {{ end }}",
                "env=prod host=db1 ",
            ),
            ("{{ range .Labels.SortedPairs }}{{ .Name }}{{ end }}", "envhost"),
            ("{{ range .Nothing }}x{{ else }}none{{ end }}", "none"),
            ("{{ with .Labels }}{{ .host }} {{ $.Status }}{{ end }}", "db1 firing"),
            (
                "{{ $n := 0 }}{{ range .Alerts }}{{ $n = len $.Alerts }}{{ end }}{{ $n }}",
                "2",
            ),
            (
                "{{ .Status | toUpper }} {{ printf \"%.1f %s\" .Value .Labels.host }}",
                "FIRING 1234.5 db1",
            ),
            (
                "{{ define \"h\" }}[{{ .host }}]{{ end }}{{ template \"h\" .Labels }}",
                "[db1]",
            ),
            (
                "{{ (index .Alerts 1).Labels.host }} {{ index .Labels \"env\" }}",
                "db2 prod",
            ),
            (
                "{{ .Labels.Values | join \",\" }} {{ humanize .Value }}",
                "prod,db1 1.23k",
            ),
            ("{{ \"}}\" }}", "}}"),
        ] {
            assert_eq!(render(source, &data).as_deref(), Ok(expected), "{source}");
        }
        for broken in [
            "{{",
            "{{ end }}",
            "{{ if true }}",
            "{{ nope }}",
            "{{ $x }}",
            "{{ template \"missing\" }}",
            "{{ define \"a\" }}{{ template \"a\" }}{{ end }}{{ template \"a\" }}",
        ] {
            assert!(render(broken, &data).is_err(), "{broken}");
        }
    }

    #[sqlx::test]
    async fn templates_are_stored_per_org_and_versioned(pool: PgPool) {
        const ADMIN: Option<&str> = Some("superadmin");
        let base = "/api/v1/provisioning/templates";
        let one = format!("{base}/short");
        let body = Some(json!({ "template": "{{ define \"short\" }}x{{ end }}" }));
        let (status, saved) = call(&pool, "PUT", &one, ADMIN, body.clone()).await;
        assert_eq!(status, 202);
        assert_eq!(call(&pool, "GET", &one, Some("user"), None).await.1, saved);
        assert_eq!(call(&pool, "PUT", &one, Some("user"), body.clone()).await.0, 403);
        assert_eq!(call(&pool, "DELETE", &one, Some("user"), None).await.0, 403);
        let stale = json!({ "template": "y", "version": "old" });
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(stale)).await.0, 409);
        let broken = json!({ "template": "{{" });
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(broken)).await.0, 400);

        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", base, ADMIN, None).await.1, json!([]));
        assert_eq!(call(&pool, "GET", &one, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "DELETE", &one, ADMIN, None).await.0, 404);
    }
}
