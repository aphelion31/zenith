//! The log lines of Explore: volume, controls, fields, context and live tail. Everything is in the
//! address (`l.*`), so a view can be shared and works without script.
//! Dependencies: data (run_for), ui::panels (lines of the frames), ui::explore (the query asked).
//! Main functions: shown, sample, tail. Side effects: Queries the data source.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse as _, Response},
};
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Asked, Source, encode, narrowed, sources};
use crate::{
    access,
    data::query::{Range, run_for},
    error::Error,
    frame::{Frame, Values},
    scopes::{self, Scope},
    session::Session,
    ui::{Base, chart::clock, open, panels, problem},
};

/// Most lines listed, the rest is reached by narrowing the range.
const MOST: usize = 1000;
/// Bars of the volume drawing.
const BARS: i64 = 40;

/// (value, word, class). The class only repeats in colour what the word says.
const LEVELS: [(&str, &str, &str); 7] = [
    ("critical", "Critical", "lv-critical"),
    ("error", "Error", "lv-error"),
    ("warning", "Warning", "lv-warning"),
    ("info", "Info", "lv-info"),
    ("debug", "Debug", "lv-debug"),
    ("trace", "Trace", "lv-trace"),
    ("unknown", "Unknown", "lv-unknown"),
];

fn named(word: &str) -> usize {
    match word.to_ascii_lowercase().as_str() {
        "emerg" | "emergency" | "fatal" | "alert" | "crit" | "critical" | "0" | "1" | "2" => 0,
        "err" | "eror" | "error" | "3" => 1,
        "warn" | "warning" | "4" => 2,
        "info" | "information" | "informational" | "notice" | "5" | "6" => 3,
        "dbug" | "debug" | "7" => 4,
        "trace" => 5,
        _ => 6,
    }
}

/// The level a line states: its label, else `level=x` or `"level":"x"` in its text.
fn level_of(pairs: &[(String, String)], text: &str) -> usize {
    let label = ["level", "detected_level", "severity_text", "severity"]
        .iter()
        .find_map(|k| pairs.iter().find(|p| p.0 == *k));
    if let Some((_, value)) = label {
        return named(value);
    }
    let rest = ["level=", "\"level\":", "severity="]
        .iter()
        .find_map(|mark| text.split_once(mark).map(|p| p.1));
    named(
        rest.map(|r| r.trim_start_matches([' ', '"']))
            .and_then(|r| r.split(|c: char| !c.is_ascii_alphanumeric()).next())
            .unwrap_or_default(),
    )
}

/// The names the controls of the left and of the right pane have in the address.
const PREFIXES: [&str; 2] = ["l.", "r."];

/// The `l.*` parameters of the address, `r.*` for the right pane.
#[derive(Clone, Default)]
pub(super) struct Controls {
    own: BTreeMap<String, String>,
    /// Those of the other pane, which every link carries along.
    other: BTreeMap<String, String>,
    pane: usize,
}

impl Controls {
    pub(super) fn read(params: &HashMap<String, String>, pane: usize) -> Self {
        let pane = pane.min(1);
        let of = |pane: usize| {
            params
                .iter()
                .filter_map(|(k, v)| Some((k.strip_prefix(PREFIXES[pane])?.to_owned(), v.clone())))
                .filter(|(_, v)| !v.is_empty())
                .collect()
        };
        Self {
            own: of(pane),
            other: of(1 - pane),
            pane,
        }
    }

    fn prefix(&self) -> &'static str {
        PREFIXES[self.pane]
    }

    /// The start of the ids of this pane, which differ from those of the pane beside it.
    fn ids(&self) -> &'static str {
        ["", "right-"][self.pane]
    }

    fn get(&self, key: &str) -> &str {
        self.own.get(key).map_or("", String::as_str)
    }

    fn with(&self, key: &str, value: &str) -> Self {
        let mut next = self.clone();
        if value.is_empty() {
            next.own.remove(key);
        } else {
            next.own.insert(key.to_owned(), value.to_owned());
        }
        next
    }

    fn pairs(&self) -> impl Iterator<Item = (String, &String)> {
        let own = self
            .own
            .iter()
            .map(move |(k, v)| (format!("{}{k}", PREFIXES[self.pane]), v));
        own.chain(
            self.other
                .iter()
                .map(move |(k, v)| (format!("{}{k}", PREFIXES[1 - self.pane]), v)),
        )
    }

    /// What goes after an Explore address to keep the controls.
    pub(super) fn suffix(&self) -> String {
        self.pairs()
            .map(|(k, v)| format!("&{}={}", encode(&k), encode(v)))
            .collect()
    }

    fn address(&self, base: &Base, asked: &Asked) -> String {
        format!("{}{}", asked.address(base), self.suffix())
    }
}

/// Runs the query as the download does: the same source permission and team label rules.
async fn fetch(pool: &PgPool, me: &Session, queries: Vec<Value>, range: Range) -> Result<Vec<(String, Frame)>, String> {
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries)
        .await
        .map_err(|error| error.to_string())?;
    let mut frames = Vec::new();
    for (ref_id, outcome) in run_for(pool, me, queries, range)
        .await
        .map_err(|error| error.to_string())?
    {
        frames.extend(outcome?.into_iter().map(|frame| (ref_id.clone(), frame)));
    }
    Ok(frames)
}

fn queries(asked: &Asked, source: &Source, scopes: &[Scope]) -> Vec<Value> {
    let panel = narrowed(asked, source, scopes);
    panel["targets"].as_array().cloned().unwrap_or_default()
}

/// The `{...}` a LogQL text begins its streams with.
fn selector(expr: &str) -> Option<&str> {
    let start = expr.find('{')?;
    let mut quoted = None;
    let mut chars = expr[start..].char_indices();
    while let Some((at, c)) = chars.next() {
        match (quoted, c) {
            (Some('"'), '\\') => {
                chars.next();
            }
            (Some(q), c) if c == q => quoted = None,
            (None, '"' | '`') => quoted = Some(c),
            (None, '}') => return Some(&expr[start..=start + at]),
            _ => {}
        }
    }
    None
}

/// A metric selector such as `up{job="a"}` asked of a log source keeps its labels.
pub(super) fn as_selector(query: &str) -> Option<String> {
    let (name, _) = query.trim().split_once('{')?;
    let metric = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
    metric.then(|| selector(query).map(str::to_owned)).flatten()
}

/// The words the query searches for, to be marked in the lines.
fn searched(kind: &str, query: &str) -> Option<Regex> {
    let mut found = Vec::new();
    match kind {
        "loki" | "testdata" | "grafana-testdata-datasource" => {
            let filter = Regex::new(r#"\|([=~])\s*(?:"((?:[^"\\]|\\.)*)"|`([^`]*)`)"#).ok()?;
            for hit in filter.captures_iter(query) {
                let text = hit.get(2).or(hit.get(3))?.as_str().replace("\\\"", "\"");
                match &hit[1] {
                    "~" => found.push(format!("(?:{text})")),
                    _ => found.push(regex::escape(&text)),
                }
            }
        }
        "elasticsearch" | "grafana-opensearch-datasource" => {
            let words = query.split_whitespace();
            let plain = words.filter(|w| !matches!(*w, "AND" | "OR" | "NOT" | "*"));
            for word in plain {
                let value = word.rsplit(':').next().unwrap_or(word);
                let value = value.trim_matches(['"', '(', ')', '*']);
                if !value.is_empty() {
                    found.push(regex::escape(value));
                }
            }
        }
        _ => {}
    }
    found.retain(|f| !f.is_empty());
    if found.is_empty() {
        return None;
    }
    Regex::new(&found.join("|")).ok()
}

/// The line cut into (class, words). `mark` is what the query searched for.
fn pieces(text: &str, mark: Option<&Regex>, highlight: bool) -> Vec<(&'static str, String)> {
    let plain = |part: &str, out: &mut Vec<(&'static str, String)>| {
        if part.is_empty() {
        } else if highlight {
            out.extend(panels::highlighted(part));
        } else {
            out.push(("", part.to_owned()));
        }
    };
    let mut out = Vec::new();
    let mut last = 0;
    for hit in mark.into_iter().flat_map(|m| m.find_iter(text)) {
        if hit.is_empty() {
            continue;
        }
        plain(&text[last..hit.start()], &mut out);
        out.push(("mark", hit.as_str().to_owned()));
        last = hit.end();
    }
    plain(&text[last..], &mut out);
    out
}

/// The query with `clause` added, or without it when it is already there.
fn toggled(kind: &str, query: &str, key: &str, value: &str, keep: bool) -> Option<(String, bool)> {
    let quoted = serde_json::to_string(value).ok()?;
    let simple = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let (clause, joined) = match kind {
        "loki" if key.chars().all(simple) => {
            let clause = format!(" | {key}{}{quoted}", if keep { "=" } else { "!=" });
            let joined = format!("{query}{clause}");
            (clause, joined)
        }
        "elasticsearch" | "grafana-opensearch-datasource" if key.chars().all(|c| simple(c) || c == '.') => {
            let clause = format!("{}{key}:{quoted}", if keep { "" } else { "NOT " });
            let joined = match query {
                "" | "*" => clause.clone(),
                _ => format!("{query} AND {clause}"),
            };
            (clause, joined)
        }
        _ => return None,
    };
    let there = match kind {
        "loki" => query.contains(&clause),
        _ => query == clause || query.ends_with(&format!(" AND {clause}")) || query.contains(&format!("{clause} AND ")),
    };
    if !there {
        return Some((joined, false));
    }
    let without = query
        .replacen(&format!("{clause} AND "), "", 1)
        .replacen(&format!(" AND {clause}"), "", 1)
        .replacen(&clause, "", 1);
    Some((without, true))
}

struct Detail {
    key: String,
    value: String,
    /// (label, address, on)
    filters: Vec<(&'static str, String, bool)>,
    /// The kind of field it is, when the source says, and whether it is the first of its kind.
    group: &'static str,
    starts: bool,
    /// Shows the field in the list, or stops showing it.
    choose: (String, bool),
    stats: String,
}

struct Row {
    ms: i64,
    time: String,
    level: (&'static str, &'static str),
    pieces: Vec<(&'static str, String)>,
    times: usize,
    labels: Vec<(String, String)>,
    details: Vec<Detail>,
    link: String,
    context: String,
    marked: bool,
    fresh: bool,
}

struct Line {
    /// The kind of each label the source sorted out; the others belong to the stream.
    kinds: BTreeMap<String, &'static str>,
    ms: i64,
    ns: Option<i64>,
    pairs: Vec<(String, String)>,
    text: String,
    level: usize,
    times: usize,
}

/// (name, value, kind) of what Loki attached to one line.
fn typed(frame: &Frame, row: usize) -> Vec<(String, String, &'static str)> {
    let Some(Values::Text(types)) = frame.fields.iter().find(|f| f.name == "labelTypes").map(|f| &f.values) else {
        return Vec::new();
    };
    let found: Value = types
        .get(row)
        .and_then(Option::as_deref)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    [
        ("structuredMetadata", "Structured metadata"),
        ("parsed", "Parsed fields"),
    ]
    .into_iter()
    .flat_map(|(key, kind)| {
        let map = found[key].as_object().into_iter().flatten();
        map.filter_map(move |(k, v)| Some((k.clone(), v.as_str()?.to_owned(), kind)))
    })
    .collect()
}

/// The other columns of a search document, which has no labels.
fn columns(frame: &Frame, row: usize) -> Vec<(String, String)> {
    if !frame.fields.iter().any(|f| f.name == "_index") {
        return Vec::new();
    }
    // The first text column is the line itself.
    let line = frame.fields.iter().position(|f| matches!(f.values, Values::Text(_)));
    let others = frame.fields.iter().enumerate().filter(|(at, _)| Some(*at) != line);
    others
        .filter_map(|(_, field)| {
            let value = match &field.values {
                Values::Text(v) => v.get(row)?.clone()?,
                Values::Number(v) => (*v.get(row)?)?.to_string(),
                _ => return None,
            };
            Some((field.name.clone(), value))
        })
        .collect()
}

/// How many bytes the source says it read for the lines.
fn bytes_read(frames: &[(String, Frame)]) -> Option<String> {
    let fields = frames.iter().flat_map(|f| &f.1.fields);
    let counts = fields.filter_map(|f| f.labels.get("bytesRead")?.parse::<f64>().ok());
    let total = counts.reduce(|a, b| a + b)?;
    let mut size = (total, "B");
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        if size.0 < 1024.0 {
            break;
        }
        size = (size.0 / 1024.0, unit);
    }
    Some(format!("{} {}", crate::ui::chart::number(size.0), size.1))
}

fn lines(frames: &[(String, Frame)]) -> Vec<Line> {
    panels::all_lines(frames)
        .into_iter()
        .map(|line| {
            let mut pairs = line.pairs;
            let mut kinds = BTreeMap::new();
            let (frame, row) = line.from;
            pairs.extend(columns(&frames[frame].1, row));
            for (key, value, kind) in typed(&frames[frame].1, row) {
                pairs.retain(|p| p.0 != key);
                kinds.insert(key.clone(), kind);
                pairs.push((key, value));
            }
            Line {
                ms: line.ms,
                ns: line.ns,
                level: level_of(&pairs, &line.text),
                pairs,
                kinds,
                text: line.text,
                times: 1,
            }
        })
        .collect()
}

fn stamp(format: &str, ms: i64, ns: Option<i64>) -> String {
    let at = match (format, ns) {
        ("ns", Some(ns)) => chrono::DateTime::from_timestamp_nanos(ns),
        _ => chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default(),
    };
    match format {
        "off" => String::new(),
        "ns" => at.format("%Y-%m-%d %H:%M:%S%.9f").to_string(),
        _ => at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
    }
}

/// The text of a line with its escaped breaks turned into lines and its JSON laid out, if asked.
fn laid_out(line: &str, unescape: bool, json: bool) -> String {
    let mut text = line.to_owned();
    if unescape {
        text = text
            .replace("\\r\\n", "\n")
            .replace("\\n", "\n")
            .replace("\\r", "\n")
            .replace("\\t", "\t");
    }
    if json
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Ok(pretty) = serde_json::to_string_pretty(&value)
    {
        text = pretty;
    }
    text
}

/// Neighbouring lines that are the same by `strategy` become one, which counts them.
fn fold(lines: &mut Vec<Line>, strategy: &str) {
    if strategy.is_empty() {
        return;
    }
    lines.dedup_by(|next, kept| {
        let same = panels::signature(&next.text, strategy) == panels::signature(&kept.text, strategy);
        kept.times += usize::from(same);
        same
    });
}

/// Turns lines into what the list shows.
struct Look<'a> {
    base: &'a Base,
    asked: &'a Asked,
    source: &'a Source,
    controls: &'a Controls,
    mark: Option<Regex>,
    range: Range,
}

impl Look<'_> {
    fn row(&self, line: &Line) -> Row {
        let c = self.controls;
        let chosen: Vec<&str> = c.get("fields").split(',').filter(|f| !f.is_empty()).collect();
        let text = match chosen.is_empty() {
            true => laid_out(&line.text, c.get("unescape") == "1", c.get("wrap") == "json"),
            false => chosen
                .iter()
                .filter_map(|f| line.pairs.iter().find(|p| p.0 == *f))
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" "),
        };
        let here = |controls: Controls| controls.address(self.base, self.asked);
        let kind = |key: &str| match line.kinds.get(key) {
            Some(kind) => kind,
            None if line.kinds.is_empty() => "",
            None => "Indexed labels",
        };
        let mut ordered: Vec<&(String, String)> = line.pairs.iter().collect();
        ordered.sort_by_key(|p| kind(&p.0));
        let mut last = "";
        let details = ordered
            .into_iter()
            .map(|(key, value)| {
                let filters = [(true, "Filter for"), (false, "Filter out")]
                    .into_iter()
                    .filter_map(|(keep, label)| {
                        let (query, on) = toggled(&self.source.kind, &self.asked.query, key, value, keep)?;
                        let asked = self.asked.with_query(&query);
                        Some((label, c.address(self.base, &asked), on))
                    })
                    .collect();
                let on = chosen.contains(&key.as_str());
                let mut next: Vec<&str> = chosen.iter().copied().filter(|f| *f != key).collect();
                if !on {
                    next.push(key);
                }
                let group = kind(key);
                let starts = group != last;
                last = group;
                Detail {
                    group,
                    starts,
                    key: key.clone(),
                    value: value.clone(),
                    filters,
                    choose: (here(c.with("fields", &next.join(","))), on),
                    stats: here(c.with("stats", key)),
                }
            })
            .collect();
        // The link holds the times themselves, "now" would move away from the line.
        let fixed = Asked {
            from: self.range.from.to_string(),
            to: self.range.to.to_string(),
            ..self.asked.clone()
        };
        let ms = line.ms.to_string();
        let plain = c.with("context", "").with("live", "");
        Row {
            ms: line.ms,
            time: stamp(c.get("time"), line.ms, line.ns),
            level: (LEVELS[line.level].1, LEVELS[line.level].2),
            pieces: pieces(&text, self.mark.as_ref(), c.get("highlight") != "off"),
            times: line.times,
            labels: match c.get("labels") {
                "1" => line.pairs.clone(),
                _ => Vec::new(),
            },
            details,
            link: format!(
                "{}#{}log-{ms}",
                plain.with("line", &ms).address(self.base, &fixed),
                c.ids()
            ),
            context: plain.with("context", &ms).address(self.base, &fixed),
            marked: c.get("line") == ms,
            fresh: false,
        }
    }
}

struct Bar {
    x: usize,
    /// (y, height, class, count) of the stacked parts.
    parts: Vec<(f64, f64, &'static str, u64)>,
    from: String,
    counts: Vec<u64>,
}

struct Volume {
    /// (word, class, lines)
    levels: Vec<(&'static str, &'static str, u64)>,
    bars: Vec<Bar>,
    /// Counted from the listed lines only, the source has no count of its own.
    counted: bool,
}

/// `points` are (time, level, how many).
fn volume(points: impl Iterator<Item = (i64, usize, u64)>, range: Range, counted: bool) -> Option<Volume> {
    let width = ((range.to - range.from) / BARS).max(1);
    let mut bins = vec![[0u64; 7]; BARS as usize];
    for (ms, level, count) in points {
        let at = ((ms - range.from) / width).clamp(0, BARS - 1) as usize;
        bins[at][level] += count;
    }
    let most = bins.iter().map(|b| b.iter().sum::<u64>()).max().filter(|m| *m > 0)?;
    let used: Vec<usize> = (0..7).filter(|l| bins.iter().any(|b| b[*l] > 0)).collect();
    let dated = range.to - range.from > 86_400_000;
    let bars = bins
        .iter()
        .enumerate()
        .map(|(i, bin)| {
            let mut y = 100.0;
            let parts = used
                .iter()
                .filter(|l| bin[**l] > 0)
                .map(|l| {
                    let height = bin[*l] as f64 * 100.0 / most as f64;
                    y -= height;
                    (y, height, LEVELS[*l].2, bin[*l])
                })
                .collect();
            Bar {
                x: i * 10,
                parts,
                from: clock((range.from + width * i as i64) / 1000, dated),
                counts: used.iter().map(|l| bin[*l]).collect(),
            }
        })
        .collect();
    let levels = used
        .iter()
        .map(|l| (LEVELS[*l].1, LEVELS[*l].2, bins.iter().map(|b| b[*l]).sum()))
        .collect();
    Some(Volume { levels, bars, counted })
}

/// The counts over the whole range, from the sources that can count.
async fn counted_by_source(
    pool: &PgPool,
    me: &Session,
    source: &Source,
    mut query: Value,
    range: Range,
) -> Option<Volume> {
    let step = ((range.to - range.from) / BARS / 1000).max(1);
    match source.kind.as_str() {
        "loki" => {
            let expr = query["expr"].as_str()?.trim();
            if !expr.starts_with('{') {
                return None;
            }
            query["expr"] = json!(format!(
                "sum by (level, detected_level) (count_over_time({expr} [{step}s]))"
            ));
        }
        "elasticsearch" | "grafana-opensearch-datasource" => {
            query["metrics"] = json!([{ "type": "count", "id": "1" }]);
            query["bucketAggs"] =
                json!([{ "type": "date_histogram", "id": "2", "settings": { "interval": format!("{step}s") } }]);
        }
        _ => return None,
    }
    query["intervalMs"] = json!(step * 1000);
    // A source that cannot count leaves the lines to be counted.
    let frames = fetch(pool, me, vec![query], range).await.ok()?;
    let mut points = Vec::new();
    for (_, frame) in &frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        }) else {
            continue;
        };
        for field in &frame.fields {
            let Values::Number(values) = &field.values else {
                continue;
            };
            let level = ["level", "detected_level"]
                .iter()
                .find_map(|k| field.labels.get(*k))
                .map_or(6, |v| named(v));
            let pairs = times.iter().zip(values);
            points.extend(pairs.filter_map(|(t, v)| Some(((*t)?, level, (*v)?.max(0.0) as u64))));
        }
    }
    volume(points.into_iter(), range, false)
}

/// What all listed lines carry alike.
fn common(lines: &[Line]) -> Vec<(String, String)> {
    let Some(first) = lines.first() else {
        return Vec::new();
    };
    let shared = first.pairs.iter().filter(|p| lines.iter().all(|l| l.pairs.contains(p)));
    shared.cloned().collect()
}

struct Stat {
    value: String,
    count: usize,
    share: String,
}

fn stats(lines: &[Line], key: &str) -> (usize, Vec<Stat>) {
    let mut counts = BTreeMap::<&str, usize>::new();
    for line in lines {
        if let Some((_, value)) = line.pairs.iter().find(|p| p.0 == key) {
            *counts.entry(value).or_default() += 1;
        }
    }
    let total: usize = counts.values().sum();
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    let stats = counts.into_iter().take(10).map(|(value, count)| Stat {
        value: value.to_owned(),
        count,
        share: format!("{:.1}%", count as f64 * 100.0 / total as f64),
    });
    (total, stats.collect())
}

struct Choice {
    name: &'static str,
    label: &'static str,
    value: String,
    options: Vec<(&'static str, &'static str)>,
}

fn choices(c: &Controls) -> Vec<Choice> {
    let choice = |name, label, options: &[(&'static str, &'static str)]| Choice {
        name,
        label,
        value: c.get(name).to_owned(),
        options: options.to_vec(),
    };
    let mut levels = vec![("", "All levels")];
    levels.extend(LEVELS.map(|l| (l.0, l.1)));
    vec![
        choice("order", "Order", &[("", "Newest first"), ("asc", "Oldest first")]),
        choice(
            "dedup",
            "Fold repeated lines",
            &[
                ("", "No"),
                ("exact", "Same text"),
                ("numbers", "Same apart from numbers"),
                ("signature", "Same punctuation"),
            ],
        ),
        Choice {
            name: "level",
            label: "Level",
            value: c.get("level").to_owned(),
            options: levels,
        },
        choice(
            "time",
            "Times",
            &[
                ("", "To the millisecond"),
                ("ns", "To the nanosecond"),
                ("off", "Hidden"),
            ],
        ),
        choice(
            "wrap",
            "Long lines",
            &[("", "Wrap"), ("off", "One row each"), ("json", "Wrap and lay out JSON")],
        ),
        choice("highlight", "Highlighting", &[("", "On"), ("off", "Off")]),
        choice("font", "Letters", &[("", "Small"), ("large", "Large")]),
        choice(
            "details",
            "Details of a line",
            &[("", "Under it"), ("side", "At the side")],
        ),
        choice("labels", "Labels beside each line", &[("", "Hidden"), ("1", "Shown")]),
    ]
}

/// A context time window: label, address, current.
type Window = (&'static str, String, bool);

#[derive(Template)]
#[template(path = "explore_logs.html")]
struct View<'a> {
    prefix: &'static str,
    action: String,
    /// The query of the address, kept by the controls form.
    hidden: Vec<(String, String)>,
    choices: Vec<Choice>,
    find: &'a str,
    /// (address, currently replaced), only when lines hold escaped breaks.
    unescape: Option<(String, bool)>,
    volume: Option<Volume>,
    received: usize,
    read: Option<String>,
    common: Vec<(String, String)>,
    rows: Vec<Row>,
    wrap: bool,
    large: bool,
    side: bool,
    /// (address of older lines, address of newer lines)
    more: Option<(String, String)>,
    ascending: bool,
    /// (field, lines that have it, values, address that closes them)
    stats: Option<(String, usize, Vec<Stat>, String)>,
    chosen: Option<(String, String)>,
    /// (address of all lines, address of the context as its own query, [(label, address, current)])
    context: Option<(String, String, Vec<Window>)>,
    /// (first poll, address that stops)
    live: Option<(String, String)>,
    live_address: String,
}

/// The log view of a query: the html, and what went wrong.
#[allow(clippy::too_many_arguments)]
pub(super) async fn shown(
    base: &Base,
    pool: &PgPool,
    me: &Session,
    asked: &Asked,
    source: &Source,
    scopes: &[Scope],
    range: Range,
    controls: &Controls,
) -> (String, Vec<String>) {
    let c = controls;
    let now = chrono::Utc::now().timestamp_millis();
    let mut errors = Vec::new();
    let live = (c.get("live") == "1").then(|| {
        (
            tail_address(base, asked, c, now - 10_000),
            c.with("live", "").address(base, asked),
        )
    });
    let context = c.get("context").parse::<i64>().ok().filter(|ms| *ms >= 0);
    let minutes = c.get("window").parse::<i64>().ok().filter(|m| (1..=1440).contains(m));
    let width = minutes.unwrap_or(5) * 60_000;
    let (run, window) = match context {
        Some(ms) => {
            let mut around = asked.clone();
            // All lines of the same streams, whatever the query filtered out.
            if source.kind == "loki"
                && let Some(streams) = selector(&asked.query)
            {
                around = around.with_query(streams);
            }
            let window = Range {
                from: (ms - width).max(0),
                to: ms.saturating_add(width),
            };
            (around, window)
        }
        None => (asked.clone(), range),
    };
    let mut asked_queries = queries(&run, source, scopes);
    if source.kind == "loki" {
        asked_queries.iter_mut().for_each(|q| q["labelTypes"] = json!(true));
    }
    let frames = match live {
        Some(_) => Vec::new(),
        None => fetch(pool, me, asked_queries.clone(), window)
            .await
            .unwrap_or_else(|error| {
                errors.push(error);
                Vec::new()
            }),
    };
    let mut found = lines(&frames);
    let received = found.len();
    let read = bytes_read(&frames);
    let mut volume_shown = None;
    if live.is_none() && context.is_none() && errors.is_empty() {
        if let Some(query) = asked_queries.first() {
            volume_shown = counted_by_source(pool, me, source, query.clone(), window).await;
        }
        if volume_shown.is_none() {
            volume_shown = volume(found.iter().map(|l| (l.ms, l.level, 1)), window, true);
        }
    }
    let common = common(&found);
    let escaped = found
        .iter()
        .any(|l| l.text.contains("\\n") || l.text.contains("\\t") || l.text.contains("\\r"));
    let unescape = escaped.then(|| {
        let on = c.get("unescape") == "1";
        (c.with("unescape", if on { "" } else { "1" }).address(base, asked), on)
    });
    let find = c.get("find").to_lowercase();
    let level = LEVELS.iter().position(|l| l.0 == c.get("level"));
    found.retain(|l| level.is_none_or(|wanted| l.level == wanted));
    if !find.is_empty() {
        found.retain(|l| l.text.to_lowercase().contains(&find));
    }
    let stats = Some(c.get("stats")).filter(|k| !k.is_empty()).map(|key| {
        let (total, values) = stats(&found, key);
        (key.to_owned(), total, values, c.with("stats", "").address(base, asked))
    });
    let ascending = c.get("order") == "asc";
    // Older and newer lines, each a range that ends or begins where the listed ones do.
    let more = (context.is_none() && live.is_none() && !found.is_empty()).then(|| {
        let oldest = found.iter().map(|l| l.ms).min().unwrap_or(range.from);
        let newest = found.iter().map(|l| l.ms).max().unwrap_or(range.to);
        let span = (range.to - range.from).max(1);
        let to = |from: i64, to: i64| {
            let next = Asked {
                from: from.max(0).to_string(),
                to: to.to_string(),
                ..asked.clone()
            };
            c.with("line", "").address(base, &next)
        };
        (
            to(oldest - span, oldest - 1),
            to(newest + 1, newest.saturating_add(span).min(now).max(newest + 1)),
        )
    });
    if ascending || context.is_some() {
        found.reverse();
    }
    fold(&mut found, c.get("dedup"));
    // Around a line the lines on both sides are wanted, not only the newest.
    if let Some(ms) = context {
        let at = found.iter().position(|l| l.ms >= ms).unwrap_or(found.len());
        found = found.into_iter().skip(at.saturating_sub(100)).take(201).collect();
    }
    found.truncate(MOST);
    let look = Look {
        base,
        asked,
        source,
        controls: c,
        mark: searched(&source.kind, &asked.query),
        range: window,
    };
    let mut rows: Vec<Row> = found.iter().map(|l| look.row(l)).collect();
    // The line the context is around, or the nearest one when its time is not in the answer.
    if let Some(ms) = context
        && let Some(row) = rows.iter_mut().min_by_key(|r| r.ms.abs_diff(ms))
    {
        row.marked = true;
    }
    let context = context.map(|ms| {
        let windows = [
            (1, "1 minute each side"),
            (5, "5 minutes each side"),
            (30, "30 minutes each side"),
            (360, "6 hours each side"),
        ]
        .map(|(m, label)| {
            let address = c.with("window", &m.to_string()).address(base, asked);
            (label, address, m == width / 60_000)
        });
        let alone = Asked {
            from: (ms - width).max(0).to_string(),
            to: ms.saturating_add(width).to_string(),
            ..run.clone()
        };
        let back = c.with("context", "").with("window", "");
        (back.address(base, asked), alone.address(base), windows.to_vec())
    });
    // The form of the controls keeps the whole page, its own selects replace theirs.
    let typed: Vec<String> = choices(c)
        .iter()
        .map(|one| one.name)
        .chain(["find"])
        .map(|n| format!("{}{n}", c.prefix()))
        .collect();
    let mut hidden = asked.pairs();
    hidden.extend(
        c.pairs()
            .filter(|(name, _)| !typed.contains(name))
            .map(|(k, v)| (k, v.clone())),
    );
    let view = View {
        prefix: c.prefix(),
        action: base.url("/explore"),
        hidden,
        choices: choices(c),
        find: c.get("find"),
        unescape,
        volume: volume_shown,
        received,
        read,
        common,
        rows,
        wrap: c.get("wrap") != "off",
        large: c.get("font") == "large",
        side: c.get("details") == "side",
        more,
        ascending,
        stats,
        chosen: (!c.get("fields").is_empty())
            .then(|| (c.get("fields").to_owned(), c.with("fields", "").address(base, asked))),
        context,
        live_address: c.with("live", "1").with("context", "").address(base, asked),
        live,
    };
    let html = view.render().unwrap_or_else(|error| {
        tracing::error!(%error, "template error");
        errors.push("The lines could not be drawn".to_owned());
        String::new()
    });
    (html, errors)
}

#[derive(Template)]
#[template(path = "explore_sample.html")]
struct Sample {
    rows: Vec<Row>,
}

/// Lines behind a metric query of Loki: those of its first stream selector.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sample(
    base: &Base,
    pool: &PgPool,
    me: &Session,
    asked: &Asked,
    source: &Source,
    scopes: &[Scope],
    range: Range,
    controls: &Controls,
) -> Option<String> {
    if source.kind != "loki" || asked.query.trim_start().starts_with('{') {
        return None;
    }
    let mut logs = asked.with_query(selector(&asked.query)?);
    "logs".clone_into(&mut logs.view);
    let mut queries = queries(&logs, source, scopes);
    queries.first_mut()?["maxLines"] = json!(10);
    let found = lines(&fetch(pool, me, queries, range).await.ok()?);
    let look = Look {
        base,
        asked: &logs,
        source,
        controls,
        mark: None,
        range,
    };
    let rows = found.iter().take(10).map(|l| look.row(l)).collect();
    Sample { rows }.render().ok()
}

fn tail_address(base: &Base, asked: &Asked, controls: &Controls, since: i64) -> String {
    let filled = asked.address(base);
    let filled = filled.replacen("/explore?", "/explore/tail?", 1);
    format!("{filled}{}&pane={}&since={since}", controls.suffix(), controls.pane)
}

#[derive(Template)]
#[template(path = "explore_tail.html")]
struct Tail {
    rows: Vec<Row>,
    /// The next poll, none after an error.
    next: Option<String>,
    error: String,
}

/// The lines that came in since the last poll.
pub(super) async fn tail(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (_, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let all = match sources(&me, &pool).await {
        Ok(all) => all,
        Err(error) => return problem(base, error.status()),
    };
    let asked = Asked::read(&params, &all);
    let Some(source) = all.iter().find(|s| s.uid == asked.source) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    let now = chrono::Utc::now().timestamp_millis();
    // Never further back than a minute, a page left asleep does not fetch hours.
    let since = params.get("since").and_then(|s| s.parse::<i64>().ok());
    let since = since.unwrap_or(now).clamp(now - 60_000, now);
    let scopes = match scopes::list(&pool, me.org_id).await {
        Ok(scopes) => scopes,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let range = Range { from: since, to: now };
    let pane = params.get("pane").is_some_and(|p| p == "1");
    let controls = Controls::read(&params, usize::from(pane));
    let found = fetch(&pool, &me, queries(&asked, source, &scopes), range).await;
    let error = found.as_ref().err().cloned().unwrap_or_default();
    let mut found = lines(&found.unwrap_or_default());
    found.retain(|l| l.ms > since);
    found.reverse();
    found.truncate(MOST);
    let newest = found.last().map_or(since, |l| l.ms);
    let look = Look {
        base: &base,
        asked: &asked,
        source,
        controls: &controls,
        mark: searched(&source.kind, &asked.query),
        range,
    };
    let rows = found
        .iter()
        .map(|l| Row {
            fresh: true,
            ..look.row(l)
        })
        .collect();
    let next = error.is_empty().then(|| tail_address(&base, &asked, &controls, newest));
    match (Tail { rows, next, error }).render() {
        // The ids of the right pane are its own, as on the page.
        Ok(html) => Html(super::apart(html, usize::from(pane))).into_response(),
        Err(_) => problem(base, StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_selectors_and_filters_are_read() {
        assert_eq!(level_of(&[], "level=warn x"), 2);
        assert_eq!(level_of(&[], r#"{"level":"fatal"}"#), 0);
        assert_eq!(level_of(&[("level".into(), "dbug".into())], "level=error"), 4);
        assert_eq!(level_of(&[], "no word"), 6);
        assert_eq!(selector(r#"rate({a="}"} |= "x" [1m])"#), Some(r#"{a="}"}"#));
        assert_eq!(as_selector(r#"up{job="a"}"#).as_deref(), Some(r#"{job="a"}"#));
        assert_eq!(as_selector(r#"{job="a"}"#), None);
        assert_eq!(as_selector(r#"rate({job="a"}[1m])"#), None);
        let (added, on) = toggled("loki", "{a=\"1\"}", "host", "w", true).unwrap();
        assert_eq!((added.as_str(), on), ("{a=\"1\"} | host=\"w\"", false));
        assert_eq!(toggled("loki", &added, "host", "w", true).unwrap().0, "{a=\"1\"}");
        let (added, _) = toggled("elasticsearch", "boom", "host", "w", false).unwrap();
        assert_eq!(added, "boom AND NOT host:\"w\"");
        assert_eq!(toggled("elasticsearch", &added, "host", "w", false).unwrap().0, "boom");
        assert!(toggled("testdata", "", "host", "w", true).is_none());
        let mark = searched("loki", r#"{a="1"} |= "disk""#);
        assert_eq!(pieces("a disk b", mark.as_ref(), false)[1], ("mark", "disk".to_owned()));
    }

    #[test]
    fn lines_are_folded_unescaped_and_laid_out() {
        let line = |text: &str| Line {
            kinds: BTreeMap::new(),
            ms: 0,
            ns: None,
            pairs: Vec::new(),
            text: text.into(),
            level: 6,
            times: 1,
        };
        let folded = |strategy: &str| {
            let mut lines = vec![line("took 1ms"), line("took 1ms"), line("took 2ms"), line("x: 3ms")];
            fold(&mut lines, strategy);
            lines.iter().map(|l| l.times).collect::<Vec<_>>()
        };
        assert_eq!(folded(""), [1, 1, 1, 1]);
        assert_eq!(folded("exact"), [2, 1, 1]);
        assert_eq!(folded("numbers"), [3, 1]);
        assert_eq!(folded("signature"), [3, 1]);
        assert_eq!(laid_out(r"a\nb\tc", true, false), "a\nb\tc");
        assert_eq!(laid_out(r"a\nb", false, false), r"a\nb");
        assert_eq!(laid_out(r#"{"a":1}"#, false, true), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn volume_stacks_counts_by_level() {
        let range = Range { from: 0, to: 40_000 };
        let drawn = volume([(0, 1, 3), (100, 3, 1), (39_999, 3, 2)].into_iter(), range, true).unwrap();
        assert_eq!(drawn.levels, [("Error", "lv-error", 3), ("Info", "lv-info", 3)]);
        assert_eq!(drawn.bars[0].parts[0], (25.0, 75.0, "lv-error", 3));
        assert!(volume(std::iter::empty(), range, true).is_none());
    }
}
