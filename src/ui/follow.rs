//! Links from a result to a query somewhere else: correlations, fields read out of log lines and
//! the logs, metrics and profiles of a trace span.
//! Dependencies: explore (addresses), query_fields, matcher, fancy_regex (patterns with lookahead).
//! Main functions: load, derive, row, span. Side effects: None, `load` reads the database.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

use fancy_regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    dashboards::encode,
    explore::{self, Source},
    links, matcher,
    options::Jump,
    query_fields, table,
};
use crate::{
    data::query::{Range, duration, source_uid},
    error::Error,
    frame::{Field, Frame, Values},
    session::Session,
};

/// Steps a pattern may take on one value, so that a slow one costs a link and not the page.
const MAX_STEPS: usize = 100_000;

/// Names in a query that only a followed result can fill. Other `__` names belong to the source.
const OURS: [&str; 6] = ["__data.", "__value", "__field.", "__span.", "__trace.", "__tags"];

/// (tag of a span, label it is called in logs and profiles), when a source names no tags.
const TAGS: [(&str, &str); 6] = [
    ("cluster", "cluster"),
    ("hostname", "hostname"),
    ("namespace", "namespace"),
    ("pod", "pod"),
    ("service.name", "service_name"),
    ("service.namespace", "service_namespace"),
];

/// `${name}`, `${name["with.dots"]}`, `${name:format}`, `[[name]]` or `$name`.
static NAMED: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\$\{((?:[^}:\[]|\[[^\]]*\])+)(?::[^}]*)?\}|\[\[(\w+)(?::\w+)?\]\]|\$([A-Za-z_]\w*)")
        .expect("variable pattern compiles")
});

static LOGFMT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"([^\s=]+)=("(?:[^"\\]|\\.)*"|\S*)"#).expect("logfmt pattern compiles"));

/// `/pattern/i` or a bare pattern.
fn pattern(text: &str) -> Option<Regex> {
    let (body, flags) = text
        .strip_prefix('/')
        .and_then(|rest| rest.rsplit_once('/'))
        .unwrap_or((text, ""));
    let body = if flags.contains('i') {
        format!("(?i){body}")
    } else {
        body.to_owned()
    };
    RegexBuilder::new(&body).backtrack_limit(MAX_STEPS).build().ok()
}

/// What a row holds, by name.
#[derive(Clone, Default)]
struct Vars(HashMap<String, String>);

impl Vars {
    fn of(frame: &Frame, row: usize) -> Self {
        let mut found = HashMap::new();
        for field in &frame.fields {
            found.extend(field.labels.iter().map(|(k, v)| (k.clone(), v.clone())));
            if let Some(value) = table::raw(&field.values, row) {
                found.insert(field.name.clone(), value);
            }
        }
        Self(found)
    }

    fn set(&mut self, name: &str, value: impl Into<String>) {
        self.0.insert(name.to_owned(), value.into());
    }

    /// The value behind a name as a query writes it, `None` when there is nothing to put there.
    fn get(&self, name: &str) -> Option<&str> {
        let name = name.replace("[\"", ".").replace("\"]", "");
        let bare = ["__data.fields.", "__field.labels."]
            .iter()
            .find_map(|start| name.strip_prefix(start))
            .unwrap_or(&name);
        self.0.get(bare).map(String::as_str).filter(|v| !v.is_empty())
    }
}

/// `template` with every name replaced. `None` when one has no value: half a query is no link.
/// `write` gets the words of the template before the name, then the value.
fn filled(template: &str, vars: &Vars, write: impl Fn(&str, &str) -> String) -> Option<String> {
    let (mut out, mut said, mut last) = (String::new(), String::new(), 0);
    for found in NAMED.captures_iter(template) {
        let whole = found.get(0)?;
        let name = (1..=3).find_map(|i| found.get(i))?.as_str();
        said.push_str(&template[last..whole.start()]);
        out.push_str(&template[last..whole.start()]);
        last = whole.end();
        match vars.get(name) {
            Some(value) => out.push_str(&write(&said, value)),
            None if name.starts_with("__") && !OURS.iter().any(|ours| name.starts_with(ours)) => {
                out.push_str(whole.as_str());
            }
            None => return None,
        }
    }
    Some(out + &template[last..])
}

/// The quote still open at the end of `text`.
fn open_quote(text: &str) -> Option<char> {
    let (mut open, mut skip) = (None, false);
    for c in text.chars() {
        match open {
            _ if skip => skip = false,
            Some(quote) if c == '\\' && quote != '`' => skip = true,
            Some(quote) if c == quote => open = None,
            None if matches!(c, '"' | '\'' | '`') => open = Some(c),
            _ => {}
        }
    }
    open
}

/// A value that stays inside the quotes it is written in: log lines and spans hold what anyone
/// sent, and the query runs as whoever follows the link.
fn quoted(kind: &str, before: &str, value: &str) -> String {
    let mysql = kind == "mysql";
    let sql = mysql || matches!(kind, "postgres" | "grafana-postgresql-datasource" | "mssql");
    match open_quote(before) {
        None => value.to_owned(),
        Some('`') if !sql => value.replace('`', ""),
        Some(quote) if sql => {
            let value = if mysql {
                value.replace('\\', r"\\")
            } else {
                value.to_owned()
            };
            value.replace(quote, &format!("{quote}{quote}"))
        }
        Some(quote) => value
            .replace('\\', r"\\")
            .replace(quote, &format!("\\{quote}"))
            .replace('\n', r"\n"),
    }
}

/// Every text of a stored query, filled.
fn filled_query(query: &Value, vars: &Vars, kind: &str) -> Option<Value> {
    Some(match query {
        Value::String(text) => json!(filled(text, vars, |before, value| quoted(kind, before, value))?),
        Value::Array(list) => list
            .iter()
            .map(|v| filled_query(v, vars, kind))
            .collect::<Option<_>>()?,
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Some((k.clone(), filled_query(v, vars, kind)?)))
                .collect::<Option<_>>()?,
        ),
        other => other.clone(),
    })
}

/// More names out of one value.
struct Reading {
    field: String,
    /// The first group goes under this name when the pattern names none. `None` reads logfmt.
    pattern: Option<(Regex, String)>,
}

impl Reading {
    fn of(stored: &Value, field: &str) -> Option<Self> {
        let named = |key: &str| stored[key].as_str().filter(|v| !v.is_empty());
        let field = named("field").unwrap_or(field).to_owned();
        let pattern = match stored["type"].as_str()? {
            "logfmt" => None,
            "regex" => {
                let name = named("mapValue").unwrap_or(&field).to_owned();
                Some((pattern(named("expression")?)?, name))
            }
            _ => return None,
        };
        Some(Self { field, pattern })
    }

    fn read(&self, row: &Vars) -> Vec<(String, String)> {
        let Some(value) = row.get(&self.field) else {
            return Vec::new();
        };
        let Some((pattern, name)) = &self.pattern else {
            return LOGFMT
                .captures_iter(value)
                .map(|c| (c[1].to_owned(), c[2].trim_matches('"').replace("\\\"", "\"")))
                .collect();
        };
        let Ok(Some(found)) = pattern.captures(value) else {
            return Vec::new();
        };
        let named: Vec<(String, String)> = pattern
            .capture_names()
            .flatten()
            .filter_map(|group| Some((group.to_owned(), found.name(group)?.as_str().to_owned())))
            .collect();
        if !named.is_empty() {
            return named;
        }
        let first = found.get(1).or_else(|| found.get(0));
        first
            .map(|m| (name.clone(), m.as_str().to_owned()))
            .into_iter()
            .collect()
    }
}

struct Correlation {
    label: String,
    field: String,
    /// The source the query runs on, `None` for a web address.
    to: Option<String>,
    target: Value,
    readings: Vec<Reading>,
}

/// A field read out of every log line of a source.
struct Derived {
    name: String,
    pattern: Regex,
    /// The pattern names a label instead of reading the line.
    label: bool,
    stored: Value,
}

struct Rules {
    settings: Value,
    correlations: Vec<Correlation>,
    derived: Vec<Derived>,
}

/// Where the results of one panel lead.
#[derive(Clone, Default)]
pub struct Follow {
    root: Option<String>,
    range: (i64, i64),
    /// The rules of the source behind each query.
    rules: HashMap<String, Arc<Rules>>,
    /// The sources this person may query.
    targets: Arc<HashMap<String, Source>>,
}

/// One value of a row that is worth a line of its own, and where it leads.
pub(super) struct Followed {
    pub(super) field: String,
    pub(super) value: String,
    pub(super) jump: Option<Jump>,
}

/// What a panel needs to link its results. Without an address of its own a page only gets the
/// fields read out of lines, and links to other sites.
pub(super) async fn load(
    pool: &PgPool,
    me: &Session,
    queries: &[Value],
    range: Range,
    root: Option<&str>,
    exploring: bool,
) -> Result<Follow, Error> {
    let asked: Vec<(&str, &str)> = queries
        .iter()
        .filter_map(|q| Some((q["refId"].as_str()?, source_uid(q)?)))
        .collect();
    let uids: Vec<&str> = asked.iter().map(|a| a.1).collect();
    let sources: Vec<(String, Value)> =
        sqlx::query_as("SELECT uid, json_data FROM data_source WHERE org_id = $1 AND uid = ANY($2)")
            .bind(me.org_id)
            .bind(&uids)
            .fetch_all(pool)
            .await?;
    // Correlations belong to exploring, a dashboard shows only what its author put there.
    let stored: Vec<(String, Option<String>, String, String, Value)> = match exploring && root.is_some() {
        true => {
            sqlx::query_as(
                "SELECT source_uid, target_uid, label, kind, config FROM correlation
                 WHERE org_id = $1 AND source_uid = ANY($2) ORDER BY label, uid",
            )
            .bind(me.org_id)
            .bind(&uids)
            .fetch_all(pool)
            .await?
        }
        false => Vec::new(),
    };
    let mut linked = !stored.is_empty();
    let mut by_source = HashMap::new();
    for (uid, settings) in sources {
        let list = settings["derivedFields"].as_array().into_iter().flatten();
        let derived: Vec<Derived> = list
            .filter_map(|stored| {
                Some(Derived {
                    name: stored["name"].as_str().filter(|n| !n.is_empty())?.to_owned(),
                    pattern: pattern(stored["matcherRegex"].as_str().filter(|p| !p.is_empty())?)?,
                    label: stored["matcherType"] == "label",
                    stored: stored.clone(),
                })
            })
            .collect();
        let correlations = stored
            .iter()
            .filter(|c| c.0 == uid)
            .filter_map(|(_, to, label, kind, config)| {
                let field = config["field"].as_str().filter(|f| !f.is_empty())?;
                let readings = config["transformations"].as_array().into_iter().flatten();
                Some(Correlation {
                    label: if label.is_empty() { "Correlation" } else { label }.to_owned(),
                    field: field.to_owned(),
                    to: to.clone().filter(|_| kind != "external"),
                    target: config["target"].clone(),
                    readings: readings.filter_map(|r| Reading::of(r, field)).collect(),
                })
            });
        let traces = ["tracesToLogsV2", "tracesToLogs", "tracesToMetrics", "tracesToProfiles"];
        linked |= !derived.is_empty() || traces.iter().any(|key| settings[*key].is_object());
        let rules = Rules {
            correlations: correlations.collect(),
            derived,
            settings,
        };
        by_source.insert(uid, Arc::new(rules));
    }
    let targets = match linked && root.is_some() {
        true => explore::sources(me, pool).await?,
        false => Vec::new(),
    };
    Ok(Follow {
        root: root.map(str::to_owned),
        range: (range.from, range.to),
        rules: asked
            .iter()
            .filter_map(|(ref_id, uid)| Some(((*ref_id).to_owned(), by_source.get(*uid)?.clone())))
            .collect(),
        targets: Arc::new(targets.into_iter().map(|s| (s.uid.clone(), s)).collect()),
    })
}

/// Reads the fields a log source defines out of its lines, one more column for each that is found.
pub(super) fn derive(follow: &Follow, results: &mut BTreeMap<String, Result<Vec<Frame>, String>>) {
    for (ref_id, frames) in results {
        let (Some(rules), Ok(frames)) = (follow.rules.get(ref_id), frames) else {
            continue;
        };
        for frame in frames {
            let line = frame.fields.iter().find(|f| matches!(f.values, Values::Text(_)));
            let timed = frame.fields.iter().any(|f| matches!(f.values, Values::Time(_)));
            let Some((Values::Text(lines), labels)) = line.filter(|_| timed).map(|f| (&f.values, &f.labels)) else {
                continue;
            };
            let mut found = Vec::new();
            for derived in &rules.derived {
                if frame.fields.iter().any(|f| f.name == derived.name) {
                    continue;
                }
                let named = labels
                    .iter()
                    .find(|(k, _)| derived.label && derived.pattern.is_match(k).unwrap_or(false));
                let values: Vec<Option<String>> = lines
                    .iter()
                    .map(|line| match derived.label {
                        true => named.map(|(_, v)| v.clone()),
                        false => {
                            let caught = derived.pattern.captures(line.as_deref()?).ok()??;
                            caught.get(1).map(|m| m.as_str().to_owned())
                        }
                    })
                    .collect();
                if values.iter().any(Option::is_some) {
                    found.push(Field::new(&derived.name, Values::Text(values)));
                }
            }
            frame.fields.extend(found);
        }
    }
}

impl Follow {
    /// The rules of a result. One that joins several queries carries another id, it follows the
    /// rules of the only source there is.
    fn rules(&self, ref_id: &str) -> Option<&Rules> {
        let only = || self.rules.values().next().filter(|_| self.rules.len() == 1);
        self.rules.get(ref_id).or_else(only).map(Arc::as_ref)
    }

    pub(super) fn settings(&self, ref_id: &str) -> &Value {
        self.rules(ref_id).map_or(&Value::Null, |r| &r.settings)
    }

    /// The page that runs a query on another source.
    fn query(&self, to: &str, query: &Value, vars: &Vars, range: (i64, i64)) -> Option<String> {
        let source = self.targets.get(to)?;
        let query = filled_query(query, vars, &source.kind)?;
        let mut asked = explore::Asked::again(source, &query);
        (asked.from, asked.to) = (range.0.to_string(), range.1.to_string());
        Some(format!("{}{}", self.root.as_deref()?, asked.path()))
    }

    /// A web address, or a page of this server when it has one.
    fn address(&self, template: &str, vars: &Vars) -> Option<String> {
        // Values are encoded, so data can fill an address in but never change where it leads.
        let url = filled(template, vars, |_, value| encode(value))?;
        if url.starts_with('/') && self.root.is_none() {
            return None;
        }
        let root = |path: &str| format!("{}{path}", self.root.as_deref().unwrap_or_default());
        links::safe(&url, &root)
    }

    /// Where the values of one row lead.
    pub(super) fn row(&self, ref_id: &str, frame: &Frame, row: usize) -> Vec<Followed> {
        let Some(rules) = self.rules(ref_id) else {
            return Vec::new();
        };
        if rules.derived.is_empty() && rules.correlations.is_empty() {
            return Vec::new();
        }
        let vars = Vars::of(frame, row);
        let derived = rules.derived.iter().filter_map(|d| {
            let value = vars.get(&d.name)?.to_owned();
            let jump = self.derived(d, &value);
            Some(Followed {
                field: d.name.clone(),
                value,
                jump,
            })
        });
        let correlated = rules.correlations.iter().filter_map(|c| {
            let value = vars.get(&c.field)?.to_owned();
            let mut vars = vars.clone();
            for name in ["__value", "__value.raw", "__value.text"] {
                vars.set(name, value.as_str());
            }
            // Each reads what the row holds, not what another one made of it.
            let read: Vec<(String, String)> = c.readings.iter().flat_map(|r| r.read(&vars)).collect();
            vars.0.extend(read);
            let url = match &c.to {
                Some(to) => self.query(to, &c.target, &vars, self.range)?,
                None => self.address(c.target["url"].as_str()?, &vars)?,
            };
            let title = filled(&c.label, &vars, |_, v| v.to_owned()).unwrap_or_else(|| c.label.clone());
            let jump = Some(Jump {
                url,
                title,
                new_tab: c.to.is_none(),
                one_click: false,
            });
            Some(Followed {
                field: c.field.clone(),
                value,
                jump,
            })
        });
        derived.chain(correlated).collect()
    }

    fn derived(&self, derived: &Derived, value: &str) -> Option<Jump> {
        let said = |key: &str| derived.stored[key].as_str().filter(|v| !v.is_empty());
        let mut vars = Vars::default();
        vars.set("__value.raw", value);
        vars.set("__value.text", value);
        vars.set("__value", value);
        let (url, name) = match said("datasourceUid") {
            Some(uid) => {
                let source = self.targets.get(uid)?;
                let key = query_fields::main(&source.kind).unwrap_or("expr");
                let mut query = json!({});
                query_fields::set(&mut query, key, json!(said("url").unwrap_or("${__value.raw}")));
                (self.query(uid, &query, &vars, self.range)?, source.name.clone())
            }
            None => {
                let url = self.address(said("url")?, &vars)?;
                (url.clone(), url)
            }
        };
        Some(Jump {
            url,
            title: said("urlDisplayLabel").map_or(name, str::to_owned),
            new_tab: derived.stored["targetBlank"] == true,
            one_click: false,
        })
    }

    /// The logs, metrics and profiles around one span. `trace` is the name of the whole trace and
    /// how long it took, in milliseconds.
    pub(super) fn span(&self, ref_id: &str, frame: &Frame, row: usize, trace: (&str, f64)) -> Vec<Jump> {
        let Some(rules) = self.rules(ref_id).filter(|_| !self.targets.is_empty()) else {
            return Vec::new();
        };
        let mut jumps: Vec<Jump> = self
            .row(ref_id, frame, row)
            .into_iter()
            .filter_map(|f| f.jump)
            .collect();
        let mut vars = Vars::of(frame, row);
        let number = |vars: &Vars, name: &str| vars.get(name).and_then(|v| v.parse::<f64>().ok());
        let start = number(&vars, "startTime").unwrap_or_default();
        let took = number(&vars, "duration").unwrap_or_default();
        let micros = |ms: f64| ((ms * 1000.0).round() as i64).to_string();
        for (name, from) in [
            ("__span.traceId", "traceID"),
            ("__trace.traceId", "traceID"),
            ("__span.spanId", "spanID"),
            ("__span.name", "operationName"),
            ("__span.tags.service.name", "serviceName"),
        ] {
            let value = vars.get(from).unwrap_or_default().to_owned();
            vars.set(name, value);
        }
        for tags in ["serviceTags", "tags"] {
            let tags: Vec<Value> = vars
                .get(tags)
                .and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or_default();
            for tag in tags {
                let value = tag["value"]
                    .as_str()
                    .map_or_else(|| tag["value"].to_string(), str::to_owned);
                vars.set(
                    &format!("__span.tags.{}", tag["key"].as_str().unwrap_or_default()),
                    value,
                );
            }
        }
        vars.set("__span.duration", micros(took));
        vars.set("__trace.name", trace.0);
        vars.set("__trace.duration", micros(trace.1));
        let around = (start as i64, (start + took).ceil() as i64);

        let settings = &rules.settings;
        let logs = match settings["tracesToLogsV2"].is_object() {
            true => &settings["tracesToLogsV2"],
            false => &settings["tracesToLogs"],
        };
        jumps.extend(self.span_logs(logs, &vars, around));
        jumps.extend(self.span_metrics(&settings["tracesToMetrics"], &vars, around));
        jumps.extend(self.span_profiles(&settings["tracesToProfiles"], &vars, around));
        jumps
    }

    fn span_logs(&self, set: &Value, vars: &Vars, around: (i64, i64)) -> Option<Jump> {
        let kind = self.kind(set)?;
        let query = if set["customQuery"] == true {
            set["query"].as_str().filter(|q| !q.is_empty())?.to_owned()
        } else {
            let (mut query, also) = match kind {
                "loki" => ("{${__tags}}".to_owned(), " |= "),
                "elasticsearch" | "grafana-opensearch-datasource" => ("${__tags}".to_owned(), " AND "),
                _ => return None,
            };
            for (wanted, id) in [("filterByTraceID", "traceId"), ("filterBySpanID", "spanId")] {
                if set[wanted] == true {
                    query.push_str(&format!("{also}\"${{__span.{id}}}\""));
                }
            }
            query
        };
        self.span_query(
            set,
            "Logs for this span",
            main_query(kind, &query),
            vars,
            around,
            (0, &TAGS),
        )
    }

    fn span_metrics(&self, set: &Value, vars: &Vars, around: (i64, i64)) -> Vec<Jump> {
        let Some(kind) = self.kind(set) else {
            return Vec::new();
        };
        let usual = json!([{ "query":
            "histogram_quantile(0.5, sum by (le) (rate(traces_spanmetrics_latency_bucket{${__tags}}[5m])))" }]);
        let queries = set["queries"].as_array().filter(|q| !q.is_empty());
        let queries = queries.or(usual.as_array()).into_iter().flatten();
        queries
            .filter_map(|q| {
                let title = q["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .unwrap_or("Metrics for this span");
                let query = main_query(kind, q["query"].as_str().filter(|q| !q.is_empty())?);
                let usual = (120_000, &[("service.name", "service")][..]);
                self.span_query(set, title, query, vars, around, usual)
            })
            .collect()
    }

    fn span_profiles(&self, set: &Value, vars: &Vars, around: (i64, i64)) -> Option<Jump> {
        self.kind(set)?;
        let query = json!({
            "profileTypeId": set["profileTypeId"].as_str().unwrap_or("process_cpu:cpu:nanoseconds:cpu:nanoseconds"),
            "labelSelector": match set["query"].as_str().filter(|_| set["customQuery"] == true) {
                Some(query) if query.trim_start().starts_with('{') => query.to_owned(),
                Some(query) => format!("{{{query}}}"),
                None => "{${__tags}}".to_owned(),
            },
            "queryType": "profile",
            // A span without a profile of its own gets no link.
            "spanSelector": ["${__span.tags.pyroscope.profile.id}"],
        });
        self.span_query(set, "Profiles for this span", query, vars, around, (0, &TAGS))
    }

    /// The kind of the source these settings name, when it may be queried.
    fn kind(&self, set: &Value) -> Option<&str> {
        self.targets
            .get(set["datasourceUid"].as_str()?)
            .map(|s| s.kind.as_str())
    }

    /// `shift` is how far around the span to look when the settings do not say.
    fn span_query(
        &self,
        set: &Value,
        title: &str,
        query: Value,
        vars: &Vars,
        (start, end): (i64, i64),
        (shift, usual): (i64, &[(&str, &str)]),
    ) -> Option<Jump> {
        let mut vars = vars.clone();
        vars.set("__tags", tags(set, usual, &vars, self.kind(set)?));
        let from = start + shifted(&set["spanStartTimeShift"], -shift);
        let to = end + shifted(&set["spanEndTimeShift"], shift);
        Some(Jump {
            // A span shorter than a millisecond still needs a range to look in.
            url: self.query(set["datasourceUid"].as_str()?, &query, &vars, (from, to.max(from + 1)))?,
            title: title.to_owned(),
            new_tab: false,
            one_click: false,
        })
    }
}

/// A query of this kind of source that only has its main text.
fn main_query(kind: &str, text: &str) -> Value {
    let mut query = json!({});
    query_fields::set(&mut query, query_fields::main(kind).unwrap_or("expr"), json!(text));
    query
}

/// The tags a span has out of those the settings name, as matchers in the language of the source.
fn tags(set: &Value, usual: &[(&str, &str)], vars: &Vars, kind: &str) -> String {
    let search = matches!(kind, "elasticsearch" | "grafana-opensearch-datasource");
    let list = if set["mapTagNamesEnabled"] == true {
        &set["mappedTags"]
    } else {
        &set["tags"]
    };
    let mut named: Vec<(String, String)> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            let key = tag.as_str().or_else(|| tag["key"].as_str())?;
            let label = tag["value"].as_str().filter(|v| !v.is_empty());
            // Label names of metric and log stores have no dots.
            let plain = || key.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
            let label = label.map_or_else(|| if search { key.to_owned() } else { plain() }, str::to_owned);
            Some((key.to_owned(), label))
        })
        .collect();
    if named.is_empty() {
        named = usual.iter().map(|(k, l)| ((*k).to_owned(), (*l).to_owned())).collect();
    }
    let found = named.iter().filter_map(|(key, label)| {
        let value = vars.get(&format!("__span.tags.{key}"))?;
        Some(matcher::written(label, if search { ":" } else { "=" }, value))
    });
    found.collect::<Vec<_>>().join(if search { " AND " } else { ", " })
}

/// `-2m` or `5s` in milliseconds.
fn shifted(text: &Value, usual: i64) -> i64 {
    let text = text.as_str().map(str::trim).unwrap_or_default();
    let (sign, size) = match text.strip_prefix('-') {
        Some(size) => (-1, size),
        None => (1, text),
    };
    duration(size).map_or(usual, |d| sign * d.as_millis() as i64)
}

#[cfg(test)]
mod tests;
