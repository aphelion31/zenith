//! One rule: what it checks and what it raised, and the editor that creates and changes it.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Base, Moment, Shell, Status, every, groups, items, may_edit, moment, open, page, pairs, problem, status_of, text,
};
use crate::{
    alerting::{
        contact_points, evaluator, export, groups as rule_groups,
        rules::{self, Rule, seconds},
    },
    dashboards::{permissions::EDIT, search},
    error::Error,
    session::Session,
    ui::{
        dashboards::{Source, query_key, sources},
        folders, query_fields,
    },
};

const EXPRESSION: &str = "__expr__";
const INTERVALS: [(&str, &str); 7] = [
    ("10", "10 seconds"),
    ("30", "30 seconds"),
    ("60", "1 minute"),
    ("300", "5 minutes"),
    ("600", "10 minutes"),
    ("900", "15 minutes"),
    ("3600", "1 hour"),
];
const KINDS: [(&str, &str); 4] = [
    ("reduce", "Reduce a series to one number"),
    ("threshold", "Compare with a threshold"),
    ("math", "Math formula"),
    ("resample", "Resample a series"),
];
const REDUCERS: [(&str, &str); 7] = [
    ("last", "Last value"),
    ("mean", "Average"),
    ("min", "Lowest"),
    ("max", "Highest"),
    ("sum", "Sum"),
    ("count", "Count"),
    ("median", "Median"),
];
const TESTS: [(&str, &str); 10] = [
    ("gt", "above"),
    ("gte", "at or above"),
    ("lt", "below"),
    ("lte", "at or below"),
    ("eq", "equal to"),
    ("ne", "not equal to"),
    ("within_range", "between, without the ends"),
    ("within_range_included", "between, with the ends"),
    ("outside_range", "outside, without the ends"),
    ("outside_range_included", "outside, with the ends"),
];
const NO_DATA: [(&str, &str); 4] = [
    ("NoData", "Alert, and say there is no data"),
    ("Alerting", "Alert"),
    ("OK", "Stay normal"),
    ("KeepLast", "Keep the last state"),
];
const FAILED: [(&str, &str); 4] = [
    ("Error", "Alert, and say the query failed"),
    ("Alerting", "Alert"),
    ("OK", "Stay normal"),
    ("KeepLast", "Keep the last state"),
];
/// Annotations with a field of their own.
const NOTES: [&str; 3] = ["summary", "description", "runbook_url"];
/// The settings of a rule's own contact point: (name, label).
const TIMING: [(&str, &str); 6] = [
    ("group_by", "Group alerts by these labels, separated by commas"),
    ("group_wait", "Wait before the first message of a group, such as 30s"),
    ("group_interval", "Wait before the next message of a group, such as 5m"),
    ("repeat_interval", "Repeat a message still firing after, such as 4h"),
    (
        "mute_time_intervals",
        "Silent during these mute timings, separated by commas",
    ),
    (
        "active_time_intervals",
        "Only sent during these time intervals, separated by commas",
    ),
];

type Choices = Vec<(String, String)>;

/// The choices, plus the stored one when the form does not know it, so saving cannot change it.
fn choices(known: &[(&str, &str)], current: &str) -> Choices {
    let mut all: Choices = known.iter().map(|(v, l)| ((*v).into(), (*l).into())).collect();
    if !current.is_empty() && !all.iter().any(|(v, _)| v == current) {
        all.push((current.into(), format!("{current} (kept as it is)")));
    }
    all
}

/// Every folder the caller may see, as the search API lists them.
pub(super) async fn found_folders(pool: &PgPool, me: &Session) -> Result<Json<Value>, Error> {
    let wanted = vec![("type".to_owned(), "dash-folder".to_owned())];
    search::search(me.clone(), State(pool.clone()), Query(wanted)).await
}

fn duration(seconds: u32) -> String {
    every(i64::from(seconds))
}

fn is_profiles(kind: &str) -> bool {
    matches!(kind, "pyroscope" | "grafana-pyroscope-datasource" | "parca")
}

#[derive(Clone, Default)]
struct Step {
    name: String,
    source: String,
    window: String,
    /// How long before now the window ends, empty for now. `None` when the form did not say.
    until: Option<String>,
    text: String,
    kind: String,
    reducer: String,
    test: String,
    value: String,
    value2: String,
    /// The recovery threshold, empty for none.
    unload: String,
    unload2: String,
    /// The stored query, for the boxes of its data source.
    model: Value,
    /// Those boxes as typed, by field path.
    more: std::collections::HashMap<String, String>,
}

/// The test a recovery threshold starts from: the mirror of the threshold's own.
fn mirrored(test: &str) -> &'static str {
    match test {
        "gt" => "lt",
        "lt" => "gt",
        "gte" => "lte",
        "lte" => "gte",
        "eq" => "ne",
        "ne" => "eq",
        "within_range" => "outside_range",
        "outside_range" => "within_range",
        "within_range_included" => "outside_range_included",
        _ => "within_range_included",
    }
}

impl Step {
    fn expression(name: &str, kind: &str, input: &str) -> Self {
        Self {
            name: name.into(),
            source: EXPRESSION.into(),
            kind: kind.into(),
            text: input.into(),
            reducer: "last".into(),
            test: "gt".into(),
            value: "0".into(),
            ..Self::default()
        }
    }

    fn of(query: &rules::Query, sources: &[Source]) -> Self {
        let model = &query.model;
        let mut step = Self {
            name: query.ref_id.clone(),
            source: query.datasource_uid.clone(),
            model: model.clone(),
            ..Self::default()
        };
        if step.source == EXPRESSION || step.source == "-100" {
            let evaluator = &model["conditions"][0]["evaluator"];
            let number = |i: usize| evaluator["params"][i].as_f64().map(|v| v.to_string());
            let unload = &model["conditions"][0]["unloadEvaluator"]["params"];
            let held = |i: usize| unload[i].as_f64().map(|v| v.to_string()).unwrap_or_default();
            step.unload = held(0);
            step.unload2 = held(1);
            step.source = EXPRESSION.into();
            step.kind = text(&model["type"]);
            step.text = text(&model["expression"]);
            step.window = text(&model["window"]);
            step.reducer = text(&model["reducer"]);
            step.test = text(&evaluator["type"]);
            step.value = number(0).unwrap_or_default();
            step.value2 = number(1).unwrap_or_default();
        } else {
            step.window = duration(query.relative_time_range.from);
            let to = query.relative_time_range.to;
            step.until = Some(if to == 0 { String::new() } else { duration(to) });
            let kind = sources.iter().find(|s| s.uid == step.source);
            if let Some(key) = kind.and_then(|s| query_key(&s.kind)) {
                step.text = text(query_fields::get(model, key));
            }
        }
        step
    }

    /// The API form of this step. What the form does not show is taken from the query it replaces.
    fn query(&self, old: Option<&rules::Query>, sources: &[Source]) -> Result<Value, String> {
        let name = &self.name;
        let old = old.filter(|q| q.datasource_uid == self.source || self.source == EXPRESSION);
        let mut model = match old.map(|q| &q.model) {
            Some(Value::Object(model)) => Value::Object(model.clone()),
            _ => json!({}),
        };
        let (mut from, mut to) = (0, 0);
        if self.source == EXPRESSION {
            if KINDS.iter().any(|(kind, _)| *kind == self.kind) {
                model["type"] = json!(self.kind);
                model["expression"] = json!(self.text);
            }
            match self.kind.as_str() {
                "reduce" => model["reducer"] = json!(self.reducer),
                "resample" => model["window"] = json!(self.window),
                "threshold" => {
                    let number = |v: &str| {
                        v.parse::<f64>()
                            .map_err(|_| format!("{name}: the threshold needs a number"))
                    };
                    let bounds = |first: &str, second: &str| {
                        let mut params = vec![number(first)?];
                        if self.test.contains("range") {
                            params.push(number(second)?);
                        }
                        Ok::<_, String>(params)
                    };
                    let params = bounds(&self.value, &self.value2)?;
                    // Only the first condition is on the form, everything else in the list stays.
                    let mut conditions = model["conditions"].as_array().cloned().unwrap_or_default();
                    if !conditions.first().is_some_and(Value::is_object) {
                        conditions = vec![json!({})];
                    }
                    let first = &mut conditions[0];
                    let same = first["evaluator"]["type"] == self.test.as_str();
                    if !first["evaluator"].is_object() {
                        first["evaluator"] = json!({});
                    }
                    first["evaluator"]["type"] = json!(self.test);
                    first["evaluator"]["params"] = json!(params);
                    if self.unload.is_empty() {
                        if let Some(first) = first.as_object_mut() {
                            first.remove("unloadEvaluator");
                        }
                    } else {
                        let params = bounds(&self.unload, &self.unload2)?;
                        if !(same && first["unloadEvaluator"].is_object()) {
                            first["unloadEvaluator"] = json!({ "type": mirrored(&self.test) });
                        }
                        first["unloadEvaluator"]["params"] = json!(params);
                    }
                    model["conditions"] = json!(conditions);
                }
                _ => {}
            }
        } else {
            to = match self.until.as_deref() {
                None => old.map_or(0, |q| q.relative_time_range.to),
                Some("") => 0,
                Some(typed) => seconds(typed)
                    .and_then(|s| u32::try_from(s).ok())
                    .ok_or_else(|| format!("{name}: the end of the window looks like 1m or 1h"))?,
            };
            from = seconds(&self.window)
                .and_then(|s| u32::try_from(s).ok())
                .filter(|s| *s > to)
                .ok_or_else(|| format!("{name}: look back looks like 10m or 1h"))?;
            let kind = sources.iter().find(|s| s.uid == self.source).map(|s| s.kind.as_str());
            let fields = kind.map(query_fields::fields).unwrap_or_default();
            if let Some((&(key, ..), rest)) = fields.split_first() {
                let value = match self.text.is_empty() && key != "stringInput" {
                    true => Value::Null,
                    false => json!(self.text),
                };
                query_fields::set(&mut model, key, value);
                query_fields::apply(rest, &mut model, &self.more, "");
                query_fields::finish(kind.unwrap_or_default(), &mut model);
                if kind.is_some_and(is_profiles) {
                    // The type and the labels may be typed as one, as a query of the server is written.
                    if let Some(at) = self.text.find('{') {
                        model["profileTypeId"] = json!(self.text[..at].trim());
                        model["labelSelector"] = json!(&self.text[at..]);
                    }
                    // A rule records numbers over time, never the flame graph.
                    model["queryType"] = json!("metrics");
                }
                // Another scenario, set through the API, stays until the numbers change.
                let changed = old.is_none_or(|q| text(&q.model["stringInput"]) != self.text);
                if key == "stringInput" && (model["scenarioId"].is_null() || changed) {
                    let scenario = if self.text.is_empty() {
                        "random_walk"
                    } else {
                        "csv_metric_values"
                    };
                    model["scenarioId"] = json!(scenario);
                }
                if key == "rawSql" && model["format"].is_null() {
                    model["format"] = json!("time_series");
                }
            }
        }
        Ok(json!({
            "refId": name, "datasourceUid": self.source, "model": model,
            "queryType": old.map(|q| q.query_type.as_str()).unwrap_or_default(),
            "relativeTimeRange": { "from": from, "to": to },
        }))
    }

    /// What the step does, for reading.
    fn words(&self, sources: &[Source]) -> (String, String) {
        let label = |all: &[(&str, &str)], value: &str| {
            let found = all.iter().find(|(v, _)| *v == value);
            found.map_or_else(|| value.to_owned(), |(_, l)| (*l).to_owned())
        };
        if self.source != EXPRESSION {
            let source = sources.iter().find(|s| s.uid == self.source);
            let source = source.map_or_else(|| self.source.clone(), |s| s.name.clone());
            return (format!("{source}, last {}", self.window), self.text.clone());
        }
        match self.kind.as_str() {
            "reduce" => (label(&REDUCERS, &self.reducer), format!("of {}", self.text)),
            "resample" => (format!("Resample every {}", self.window), format!("of {}", self.text)),
            "threshold" => {
                let mut bound = self.value.clone();
                if self.test.contains("range") {
                    bound = format!("{bound} and {}", self.value2);
                }
                let mut what = format!("{} is {} {bound}", self.text, label(&TESTS, &self.test));
                if !self.unload.is_empty() {
                    let mut bound = self.unload.clone();
                    if self.test.contains("range") {
                        bound = format!("{bound} and {}", self.unload2);
                    }
                    what = format!("{what}, recovery threshold {bound}");
                }
                ("Threshold".into(), what)
            }
            kind => (label(&KINDS, kind), self.text.clone()),
        }
    }
}

#[derive(Default)]
struct Draft {
    title: String,
    folder: String,
    group: String,
    /// Seconds, empty keeps what the group has.
    every: String,
    steps: Vec<Step>,
    condition: String,
    pending: String,
    keep_firing: String,
    missing_evals: String,
    no_data: String,
    failed: String,
    labels: String,
    summary: String,
    description: String,
    runbook_url: String,
    annotations: String,
    receiver: String,
    tree: String,
    /// How the rule's own contact point is told, by setting, as far as the form says.
    timing: HashMap<&'static str, String>,
    /// The dashboard panel the rule belongs to, `None` when the form did not say.
    dashboard: Option<String>,
    panel: Option<String>,
    paused: bool,
    /// A metric name makes this a recording rule.
    metric: String,
    target: String,
}

/// The boxes `f{i}.` of step `i`, by field path.
fn more_of(form: &HashMap<String, String>, i: usize) -> HashMap<String, String> {
    let (own, mark) = (format!("f{i}."), format!("has_f{i}."));
    form.iter()
        .filter_map(|(name, value)| {
            let path = match name.strip_prefix(&mark) {
                Some(path) => format!("has_{path}"),
                None => name.strip_prefix(&own)?.to_owned(),
            };
            Some((path, value.clone()))
        })
        .collect()
}

fn step_inputs(step: &Step, sources: &[Source], i: usize) -> Vec<query_fields::Input> {
    let kind = sources
        .iter()
        .find(|s| s.uid == step.source)
        .map_or("", |s| s.kind.as_str());
    let rest = query_fields::fields(kind).get(1..).unwrap_or_default();
    // What was typed lies over what is stored, so a refused save keeps it.
    let mut model = step.model.clone();
    query_fields::apply(rest, &mut model, &step.more, "");
    query_fields::inputs(rest, &model, &format!("f{i}."))
}

fn lines<'a>(map: impl Iterator<Item = (&'a String, &'a String)>) -> String {
    map.map(|(k, v)| format!("{k}={v}\n")).collect()
}

fn parse_lines(typed: &str, what: &str) -> Result<BTreeMap<String, String>, String> {
    typed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match line.split_once('=') {
            Some((name, value)) if !name.trim().is_empty() => Ok((name.trim().to_owned(), value.trim().to_owned())),
            _ => Err(format!("{what} go one per line, as name=value")),
        })
        .collect()
}

impl Draft {
    fn blank(folder: String, sources: &[Source]) -> Self {
        let source = sources.iter().find(|s| s.usable);
        let source = source.map(|s| s.uid.clone()).unwrap_or_default();
        Self {
            folder,
            condition: "C".into(),
            pending: "5m".into(),
            no_data: "NoData".into(),
            failed: "Error".into(),
            steps: vec![
                Step {
                    name: "A".into(),
                    source,
                    window: "10m".into(),
                    ..Step::default()
                },
                Step::expression("B", "reduce", "A"),
                Step::expression("C", "threshold", "B"),
            ],
            ..Self::default()
        }
    }

    fn of(rule: &Rule, sources: &[Source]) -> Self {
        let note = |name: &str| rule.annotations.get(name).cloned().unwrap_or_default();
        let value = |v: serde_json::Result<Value>| v.map(|v| text(&v)).unwrap_or_default();
        let own = rule
            .notification_settings
            .as_ref()
            .and_then(|own| serde_json::to_value(own).ok());
        let timing = TIMING
            .iter()
            .filter_map(|&(key, _)| {
                let held = &own.as_ref()?[key];
                let held = match held.as_array() {
                    Some(list) => list.iter().map(text).collect::<Vec<_>>().join(", "),
                    None => held.as_str()?.to_owned(),
                };
                Some((key, held))
            })
            .collect();
        Self {
            timing,
            dashboard: Some(note("__dashboardUid__")),
            panel: Some(note("__panelId__")),
            paused: rule.is_paused,
            title: rule.title.clone(),
            folder: rule.folder_uid.clone(),
            group: rule.rule_group.clone(),
            every: String::new(),
            steps: rule.data.iter().map(|q| Step::of(q, sources)).collect(),
            condition: rule.result().to_owned(),
            metric: rule.record.as_ref().map(|r| r.metric.clone()).unwrap_or_default(),
            target: rule
                .record
                .as_ref()
                .map(|r| r.target_datasource_uid.clone())
                .unwrap_or_default(),
            pending: rule.pending.clone(),
            keep_firing: rule.keep_firing.clone(),
            missing_evals: rule
                .missing_series_evals_to_resolve
                .map(|count| count.to_string())
                .unwrap_or_default(),
            no_data: value(serde_json::to_value(rule.no_data_state)),
            failed: value(serde_json::to_value(rule.exec_err_state)),
            labels: lines(rule.labels.iter()),
            summary: note("summary"),
            description: note("description"),
            runbook_url: note("runbook_url"),
            // Names with two underscores belong to Zenith, they are kept without being shown.
            annotations: lines(
                rule.annotations
                    .iter()
                    .filter(|(k, _)| !NOTES.contains(&k.as_str()) && !k.starts_with("__")),
            ),
            receiver: rule
                .notification_settings
                .as_ref()
                .and_then(|own| serde_json::to_value(own).ok())
                .map(|own| text(&own["receiver"]))
                .unwrap_or_default(),
            tree: rule
                .notification_settings
                .as_ref()
                .and_then(|own| serde_json::to_value(own).ok())
                .map(|own| text(&own["policy"]))
                .unwrap_or_default(),
        }
    }

    fn posted(form: &HashMap<String, String>) -> Self {
        // A browser sends the lines of a box with a carriage return each.
        let field = |name: &str| {
            let typed = form.get(name).map(|v| v.trim().replace("\r\n", "\n"));
            typed.unwrap_or_default()
        };
        let asked = |name: &str| form.contains_key(name).then(|| field(name));
        let steps = (0..)
            .map_while(|i| {
                form.contains_key(&format!("source{i}")).then(|| {
                    let of = |name: &str| field(&format!("{name}{i}"));
                    Step {
                        name: of("name"),
                        source: of("source"),
                        window: of("window"),
                        until: form.contains_key(&format!("until{i}")).then(|| of("until")),
                        text: of("text"),
                        kind: of("kind"),
                        reducer: of("reducer"),
                        test: of("test"),
                        value: of("value"),
                        value2: of("value2"),
                        unload: of("unload"),
                        unload2: of("unload2"),
                        model: Value::Null,
                        more: more_of(form, i),
                    }
                })
            })
            // A box left on "not used" is how a query is removed.
            .filter(|step| !step.source.is_empty())
            .collect();
        Self {
            title: field("title"),
            folder: field("folder"),
            group: field("group"),
            every: field("every"),
            steps,
            condition: field("condition"),
            pending: field("pending"),
            keep_firing: field("keep_firing"),
            missing_evals: field("missing_evals"),
            no_data: field("no_data"),
            failed: field("failed"),
            labels: field("labels"),
            summary: field("summary"),
            description: field("description"),
            runbook_url: field("runbook_url"),
            annotations: field("annotations"),
            receiver: field("receiver"),
            tree: field("tree"),
            timing: TIMING.iter().filter_map(|&(key, _)| Some((key, asked(key)?))).collect(),
            dashboard: asked("dashboard_uid"),
            panel: asked("panel_id"),
            paused: form.contains_key("paused"),
            metric: field("metric"),
            target: field("target"),
        }
    }

    /// The rule these fields describe, keeping from `old` whatever the form does not show.
    fn rule(&self, old: Option<&Rule>, sources: &[Source]) -> Result<Rule, String> {
        let data: Vec<Value> = self
            .steps
            .iter()
            .map(|step| {
                let before = old.and_then(|r| r.data.iter().find(|q| q.ref_id == step.name));
                step.query(before, sources)
            })
            .collect::<Result<_, _>>()?;
        // A box nobody touched keeps the stored map, also values of several lines.
        let unless_same = |typed: &str, stored: BTreeMap<String, String>, what: &str| {
            let shown = lines(stored.iter()).replace("\r\n", "\n");
            if typed.trim() == shown.trim() {
                Ok(stored)
            } else {
                parse_lines(typed, what)
            }
        };
        let others = old
            .into_iter()
            .flat_map(|r| &r.annotations)
            .filter(|(k, _)| !NOTES.contains(&k.as_str()) && !k.starts_with("__"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut annotations = unless_same(&self.annotations, others, "Annotations")?;
        for (name, value) in NOTES.iter().zip([&self.summary, &self.description, &self.runbook_url]) {
            if !value.is_empty() {
                annotations.insert((*name).into(), value.clone());
            }
        }
        for (name, value) in old.into_iter().flat_map(|r| &r.annotations) {
            if name.starts_with("__") {
                annotations.entry(name.clone()).or_insert_with(|| value.clone());
            }
        }
        for (name, typed) in [("__dashboardUid__", &self.dashboard), ("__panelId__", &self.panel)] {
            match typed.as_deref() {
                Some("") => drop(annotations.remove(name)),
                Some(typed) => drop(annotations.insert(name.into(), typed.into())),
                None => {}
            }
        }
        let own = old.and_then(|r| r.notification_settings.as_ref());
        let own = own.and_then(|own| serde_json::to_value(own).ok());
        let notify = match own {
            Some(own) if self.receiver.is_empty() && own["policy"] == self.tree.as_str() => own,
            _ if self.receiver.is_empty() && !self.tree.is_empty() => json!({ "policy": self.tree }),
            _ if self.receiver.is_empty() => Value::Null,
            Some(own) if own["receiver"] == self.receiver.as_str() => own,
            _ => json!({ "receiver": self.receiver }),
        };
        let mut notify = notify;
        if let Some(settings) = notify.as_object_mut().filter(|_| !self.receiver.is_empty()) {
            for (&key, typed) in &self.timing {
                let list = matches!(key, "group_by" | "mute_time_intervals" | "active_time_intervals");
                let words: Vec<&str> = typed.split(',').map(str::trim).filter(|w| !w.is_empty()).collect();
                if typed.is_empty() {
                    settings.remove(key);
                } else {
                    settings.insert(key.into(), if list { json!(words) } else { json!(typed) });
                }
            }
        }
        // Starting from the stored rule keeps every field the form does not show.
        let mut rule = old
            .and_then(|r| serde_json::to_value(r).ok())
            .unwrap_or_else(|| json!({}));
        let typed = json!({
            "title": self.title, "folderUID": self.folder, "ruleGroup": self.group,
            "condition": self.condition, "data": data,
            "noDataState": self.no_data, "execErrState": self.failed,
            "for": self.pending, "keep_firing_for": self.keep_firing,
            "missingSeriesEvalsToResolve": self.missing_evals.parse::<i32>().ok(),
            "labels": unless_same(&self.labels, old.map(|r| r.labels.clone()).unwrap_or_default(), "Labels")?,
            "annotations": annotations,
            "notification_settings": notify,
            "record": match self.metric.as_str() {
                "" => Value::Null,
                metric => json!({ "metric": metric, "from": self.condition, "target_datasource_uid": self.target }),
            },
        });
        for (name, value) in typed.as_object().into_iter().flatten() {
            rule[name] = value.clone();
        }
        if old.is_none() && self.paused {
            rule["isPaused"] = json!(true);
        }
        serde_json::from_value(rule).map_err(|_| "Pick what happens with no data and with a failed query".into())
    }
}

// ---- one rule

struct Reading {
    state: String,
    labels: String,
    value: String,
    since: Option<Moment>,
}

#[derive(Template)]
#[template(path = "alerting_rule.html")]
struct View {
    shell: Shell,
    uid: String,
    title: String,
    status: Status,
    paused: bool,
    can_edit: bool,
    /// (term, description)
    facts: Vec<(&'static str, String)>,
    /// (name, what it is, query text, is the condition)
    steps: Vec<(String, String, String, bool)>,
    labels: Vec<(String, String)>,
    annotations: Vec<(String, String)>,
    alerts: Vec<Reading>,
}

fn labels_line(labels: &Value) -> String {
    let all: Vec<String> = pairs(labels).iter().map(|(k, v)| format!("{k}={v}")).collect();
    all.join(", ")
}

pub(super) async fn view(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = async {
        let Json(rule) = rules::read(me.clone(), State(pool.clone()), Path(uid.clone())).await?;
        let groups = groups(&pool, &me, Some(&uid)).await?;
        let sources = sources(&pool, &me).await?;
        Ok::<_, Error>((rule, groups, sources))
    };
    let (rule, found, sources) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let Some(group) = found.first() else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    let state = &group["rules"][0];
    let draft = Draft::of(&rule, &sources);
    let label = |all: &[(&str, &str)], value: &str| {
        let found = all.iter().find(|(v, _)| *v == value);
        found.map_or_else(|| value.to_owned(), |(_, l)| (*l).to_owned())
    };
    let or = |value: &str, none: &str| if value.is_empty() { none } else { value }.to_owned();
    let facts = vec![
        ("Folder", text(&group["file"])),
        ("Group", rule.rule_group.clone()),
        ("Checked every", every(group["interval"].as_i64().unwrap_or(60))),
        ("Waits before firing", or(&rule.pending, "no wait")),
        ("Keeps firing after recovery", or(&rule.keep_firing, "no")),
        ("With no data", label(&NO_DATA, &draft.no_data)),
        ("When the query fails", label(&FAILED, &draft.failed)),
        (
            "Notifies",
            match (draft.receiver.as_str(), draft.tree.as_str()) {
                ("", "") => "as the notification policies say".to_owned(),
                ("", tree) => format!("as the policy tree {tree} says"),
                (receiver, _) => receiver.to_owned(),
            },
        ),
    ];
    let mut facts = facts;
    if !draft.metric.is_empty() {
        facts.push(("Records the metric", draft.metric.clone()));
    }
    let steps = draft
        .steps
        .iter()
        .map(|step| {
            let (what, query) = step.words(&sources);
            (step.name.clone(), what, query, step.name == rule.result())
        })
        .collect();
    let alerts = items(&state["alerts"])
        .map(|alert| Reading {
            state: text(&alert["state"]),
            labels: labels_line(&alert["labels"]),
            value: text(&alert["value"]),
            since: moment(&alert["activeAt"]),
        })
        .collect();
    let can_edit = may_edit(&pool, &me, &rule.folder_uid).await;
    page(
        StatusCode::OK,
        &View {
            shell,
            uid,
            status: status_of(state),
            paused: rule.is_paused,
            can_edit,
            facts,
            steps,
            labels: rule.labels.into_iter().collect(),
            annotations: rule
                .annotations
                .into_iter()
                .filter(|(k, _)| !k.starts_with("__"))
                .collect(),
            title: rule.title,
            alerts,
        },
    )
}

// ---- editor

struct Sample {
    query: String,
    labels: String,
    value: String,
    alerts: bool,
    rendered: Vec<(String, String)>,
}

struct Preview {
    error: String,
    samples: Vec<Sample>,
    /// Set for a test against past data: (time, series, from, to).
    history: Option<Vec<(Moment, String, &'static str, &'static str)>>,
}

struct Box_ {
    step: Step,
    sources: Choices,
    kinds: Choices,
    reducers: Choices,
    tests: Choices,
    /// The other boxes of the step's data source.
    inputs: Vec<query_fields::Input>,
}

#[derive(Template)]
#[template(path = "alerting_editor.html")]
struct Editor {
    shell: Shell,
    action: String,
    back: String,
    new: bool,
    draft: Draft,
    boxes: Vec<Box_>,
    folders: Vec<folders::Choice>,
    groups: Vec<String>,
    intervals: [(&'static str, &'static str); 7],
    no_data: Choices,
    failed: Choices,
    receivers: Choices,
    /// (name, label, what is typed) of the settings of the rule's own contact point.
    timing: [(&'static str, &'static str, String); 6],
    trees: Choices,
    targets: Choices,
    error: String,
    preview: Option<Preview>,
}

/// What every editor request needs. Refused unless the caller may change the rule, or for a new one,
/// some folder.
struct Desk {
    shell: Shell,
    me: Session,
    old: Option<Rule>,
    sources: Vec<Source>,
    folders: Vec<folders::Choice>,
}

async fn desk(base: &Base, pool: &PgPool, me: Result<Session, Error>, uid: Option<String>) -> Result<Desk, StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    let fail = |e: Error| e.status();
    let old = match uid {
        Some(uid) => {
            let Json(rule) = rules::read(me.clone(), State(pool.clone()), Path(uid))
                .await
                .map_err(fail)?;
            rules::require_folder(pool, &me, &rule.folder_uid, EDIT)
                .await
                .map_err(fail)?;
            Some(rule)
        }
        None => None,
    };
    let folders = folders::choices(pool, &me).await.map_err(fail)?;
    if old.is_none() && !folders.iter().any(|f| f.editable) && me.require_editor().is_err() {
        return Err(StatusCode::FORBIDDEN);
    }
    let sources = sources(pool, &me).await.map_err(fail)?;
    Ok(Desk {
        shell,
        me,
        old,
        sources,
        folders,
    })
}

async fn editor(
    base: &Base,
    pool: &PgPool,
    desk: Desk,
    mut draft: Draft,
    error: String,
    preview: Option<Preview>,
    status: StatusCode,
) -> Response {
    let found = async {
        let groups = groups(pool, &desk.me, None).await?;
        let filter = contact_points::Filter { name: None };
        let Json(points) = contact_points::list(desk.me.clone(), State(pool.clone()), Query(filter)).await?;
        Ok::<_, Error>((groups, points))
    };
    let (found, points) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base.clone(), error.status()),
    };
    let mut names: Vec<String> = found.iter().map(|g| text(&g["name"])).collect();
    names.sort();
    names.dedup();
    let mut receivers: Vec<String> = items(&points).map(|p| text(&p["name"])).collect();
    receivers.sort();
    receivers.dedup();
    let receivers: Vec<(&str, &str)> = std::iter::once(("", "Follow the notification policies"))
        .chain(receivers.iter().map(|name| (name.as_str(), name.as_str())))
        .collect();
    let receivers = choices(&receivers, &draft.receiver);
    let trees = match crate::alerting::policies::named(pool, desk.me.org_id).await {
        Ok(found) => found,
        Err(error) => return problem(base.clone(), Error::from(error).status()),
    };
    let trees: Vec<(&str, &str)> = std::iter::once(("", "Default"))
        .chain(trees.iter().map(|(name, _)| (name.as_str(), name.as_str())))
        .collect();
    let trees = choices(&trees, &draft.tree);

    let mut targets = vec![("", "The default for recorded metrics")];
    let closed: Vec<String> = match sqlx::query_scalar(
        "SELECT uid FROM data_source WHERE org_id = $1 AND COALESCE(json_data ->> 'allowAsRecordingRulesTarget',
             (SELECT value FROM server_setting
              WHERE key = 'datasources.default_allow_recording_rules_target_alerts_ui_toggle'), 'true') = 'false'",
    )
    .bind(desk.me.org_id)
    .fetch_all(pool)
    .await
    {
        Ok(closed) => closed,
        Err(error) => return problem(base.clone(), Error::from(error).status()),
    };
    let prometheus = desk
        .sources
        .iter()
        .filter(|s| s.usable && s.kind == "prometheus")
        .filter(|s| s.uid == draft.target || !closed.contains(&s.uid));
    targets.extend(prometheus.map(|s| (s.uid.as_str(), s.name.as_str())));
    let targets = choices(&targets, &draft.target);
    let mut sources: Vec<(&str, String)> = vec![("", "Not used".into()), (EXPRESSION, "Expression".into())];
    sources.extend(
        desk.sources
            .iter()
            .filter(|s| s.usable)
            .map(|s| (s.uid.as_str(), format!("{} ({})", s.name, s.kind))),
    );
    let sources: Vec<(&str, &str)> = sources.iter().map(|(v, l)| (*v, l.as_str())).collect();
    // One box per step, then an unused one to add another.
    let used: Vec<String> = draft.steps.iter().map(|s| s.name.clone()).collect();
    let free = ('A'..='Z').map(String::from).find(|n| !used.contains(n));
    let mut steps = std::mem::take(&mut draft.steps);
    if let Some(name) = free {
        let mut spare = Step::expression(&name, "threshold", "");
        spare.source = String::new();
        steps.push(spare);
    }
    let boxes = steps
        .into_iter()
        .enumerate()
        .map(|(i, step)| Box_ {
            inputs: step_inputs(&step, &desk.sources, i),
            sources: choices(&sources, &step.source),
            kinds: choices(&KINDS, &step.kind),
            reducers: choices(&REDUCERS, &step.reducer),
            tests: choices(&TESTS, &step.test),
            step,
        })
        .collect();
    let back = match &desk.old {
        Some(rule) => base.url(&format!("/alerting/rules/{}", super::encode(&rule.uid))),
        None => base.url("/alerting"),
    };
    let action = match desk.old {
        Some(_) => format!("{back}/edit"),
        None => base.url("/alerting/new"),
    };
    page(
        status,
        &Editor {
            shell: desk.shell,
            action,
            back,
            new: desk.old.is_none(),
            no_data: choices(&NO_DATA, &draft.no_data),
            failed: choices(&FAILED, &draft.failed),
            timing: TIMING.map(|(key, label)| (key, label, draft.timing.get(key).cloned().unwrap_or_default())),
            draft,
            boxes,
            folders: desk.folders,
            groups: names,
            intervals: INTERVALS,
            receivers,
            trees,
            targets,
            error,
            preview,
        },
    )
}

/// The panel with this id, also inside a collapsed row.
fn find_panel<'a>(panels: &'a Value, id: &str) -> Option<&'a Value> {
    items(panels).find_map(|panel| {
        if panel["id"].as_u64().is_some_and(|found| found.to_string() == id) {
            Some(panel)
        } else {
            find_panel(&panel["panels"], id)
        }
    })
}

/// Fills the form with the first query of a dashboard panel, and remembers where it came from.
async fn from_panel(pool: &PgPool, desk: &Desk, draft: &mut Draft, uid: &str, id: &str) -> Result<(), Error> {
    let path = Path(uid.to_owned());
    let Json(found) = crate::dashboards::store::one(desk.me.clone(), State(pool.clone()), path).await?;
    let Some(panel) = find_panel(&found["dashboard"]["panels"], id) else {
        return Ok(());
    };
    draft.title = text(&panel["title"]);
    draft.group = text(&found["dashboard"]["title"]);
    draft.annotations = format!("__dashboardUid__={uid}\n__panelId__={id}\n");
    let folder = text(&found["meta"]["folderUid"]);
    if desk.folders.iter().any(|f| f.uid == folder && f.editable) {
        draft.folder = folder;
    }
    let query = &panel["targets"][0];
    let named = |value: &Value| {
        let uid = value["datasource"]["uid"].as_str()?;
        desk.sources.iter().find(|s| s.usable && s.uid == uid)
    };
    // A data source picked by a variable is left for the editor to choose.
    let source = named(query).or_else(|| named(panel));
    if let (Some(source), Some(step)) = (source, draft.steps.first_mut()) {
        step.source = source.uid.clone();
        step.text = query_key(&source.kind)
            .map(|key| text(query_fields::get(query, key)))
            .unwrap_or_default();
        step.model = query.clone();
    }
    Ok(())
}

pub(super) async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let desk = match desk(&base, &pool, me, None).await {
        Ok(desk) => desk,
        Err(status) => return problem(base, status),
    };
    let first = desk.folders.iter().find(|f| f.editable);
    let folder = first.map(|f| f.uid.clone()).unwrap_or_default();
    let mut draft = Draft::blank(folder, &desk.sources);
    if let (Some(uid), Some(id)) = (params.get("dashboard"), params.get("panel"))
        && let Err(error) = from_panel(&pool, &desk, &mut draft, uid, id).await
    {
        return problem(base, error.status());
    }
    editor(&base, &pool, desk, draft, String::new(), None, StatusCode::OK).await
}

pub(super) async fn edit_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let desk = match desk(&base, &pool, me, Some(uid)).await {
        Ok(desk) => desk,
        Err(status) => return problem(base, status),
    };
    let draft = match &desk.old {
        Some(rule) => Draft::of(rule, &desk.sources),
        None => return problem(base, StatusCode::NOT_FOUND),
    };
    editor(&base, &pool, desk, draft, String::new(), None, StatusCode::OK).await
}

pub(super) async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, None, form).await
}

pub(super) async fn edit(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, Some(uid), form).await
}

async fn try_out(pool: &PgPool, org_id: i64, rule: &Rule, folder: &str) -> Preview {
    let (seen, queries) = evaluator::observe(pool, org_id, rule, Utc::now(), evaluator::TIMEOUT).await;
    let samples = queries
        .iter()
        .flat_map(|(name, series)| series.iter().map(move |one| (name, one)))
        .map(|(name, (labels, value))| Sample {
            query: name.clone(),
            labels: labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", "),
            value: value.map_or_else(|| "no value".into(), |v| v.to_string()),
            alerts: rule.record.is_none() && *name == rule.condition && value.is_some_and(|v| v != 0.0),
            rendered: if rule.record.is_none() && *name == rule.condition {
                let values = json!(evaluator::about(&queries, labels));
                let (labels, annotations) = rule.texts(folder, labels, &values);
                labels
                    .into_iter()
                    .chain(annotations.into_iter().filter(|(key, _)| !key.starts_with("__")))
                    .collect()
            } else {
                Vec::new()
            },
        })
        .collect();
    Preview {
        error: seen.err().unwrap_or_default(),
        samples,
        history: None,
    }
}

/// What the rule would have done over the last `range` seconds.
async fn look_back(pool: &PgPool, org_id: i64, rule: &Rule, range: i64, every: i64) -> Preview {
    let (changes, error) = evaluator::backtest(pool, org_id, rule, Utc::now(), range, every).await;
    let history = changes
        .into_iter()
        .map(|(at, labels, before, after)| {
            let t = at.timestamp();
            let moment = Moment {
                t,
                text: format!("{} UTC", super::clock(t, true)),
            };
            let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
            (moment, labels.join(", "), before, after)
        })
        .collect();
    Preview {
        error,
        samples: Vec::new(),
        history: Some(history),
    }
}

/// Writes the rule, then the interval of its group when one was picked.
async fn save(pool: &PgPool, me: Session, old: Option<&Rule>, rule: Rule, every: &str) -> Result<String, Error> {
    let place = (rule.folder_uid.clone(), rule.rule_group.clone());
    if let Some(old) = old {
        crate::alerting::provenance::unlocked(pool, me.org_id, "rule", &old.uid).await?;
    }
    // The interval belongs to the whole group.
    if every.parse::<u32>().is_ok() {
        crate::alerting::provenance::unlocked_group(pool, me.org_id, &place.0, &place.1).await?;
    }
    let uid = match old {
        Some(old) => {
            let path = Path(old.uid.clone());
            rules::update(me.clone(), State(pool.clone()), path, Json(rule))
                .await?
                .0
                .uid
        }
        None => {
            rules::create(me.clone(), State(pool.clone()), Json(rule))
                .await?
                .1
                .0
                .uid
        }
    };
    if let Err(error) = set_interval(pool, me.clone(), place, every).await {
        // A new rule must not stay behind a form that says it failed: saving again would collide.
        if old.is_none() {
            rules::remove(me, State(pool.clone()), Path(uid)).await?;
        }
        return Err(error);
    }
    Ok(uid)
}

async fn set_interval(pool: &PgPool, me: Session, place: (String, String), every: &str) -> Result<(), Error> {
    let Ok(wanted) = every.parse() else { return Ok(()) };
    let Json(mut group) = rule_groups::read(me.clone(), State(pool.clone()), Path(place.clone())).await?;
    if group.interval != wanted {
        group.interval = wanted;
        let _ = rule_groups::save(me, State(pool.clone()), Path(place), Json(group)).await?;
    }
    Ok(())
}

async fn submit(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: Option<String>,
    form: HashMap<String, String>,
) -> Response {
    let desk = match desk(&base, &pool, me, uid).await {
        Ok(desk) => desk,
        Err(status) => return problem(base, status),
    };
    let mut draft = Draft::posted(&form);
    let new_folder = form.get("new_folder").map(|title| title.trim()).unwrap_or_default();
    if !new_folder.is_empty() && form.get("action").is_none_or(|a| a == "save") {
        let made = async {
            desk.me.require_editor()?;
            crate::dashboards::folders::ensure(&desk.me, &pool, new_folder, None).await
        };
        match made.await {
            Ok(uid) => draft.folder = uid,
            Err(error) => {
                let status = error.status();
                return editor(&base, &pool, desk, draft, error.to_string(), None, status).await;
            }
        }
    }
    let rule = match draft.rule(desk.old.as_ref(), &desk.sources) {
        Ok(rule) => rule,
        Err(problem) => return editor(&base, &pool, desk, draft, problem, None, StatusCode::BAD_REQUEST).await,
    };
    // The file of what the form holds, without saving it.
    if let Some(format @ ("yaml" | "hcl")) = form.get("action").map(String::as_str) {
        let folder = desk.folders.iter().find(|f| f.uid == draft.folder);
        let folder = folder.map(|f| f.title.as_str()).unwrap_or_default();
        let interval = draft.every.parse().unwrap_or(60);
        return export::unsaved(&rule, folder, interval, format).unwrap_or_else(|error| problem(base, error.status()));
    }
    let action = form.get("action").map(String::as_str);
    if let Some("preview" | "backtest") = action {
        // Running queries needs the same rights as saving them.
        let allowed = async {
            rules::require_folder(&pool, &desk.me, &rule.folder_uid, EDIT).await?;
            rules::require_sources(&pool, &desk.me, &rule).await
        };
        if let Err(error) = allowed.await {
            let status = error.status();
            return editor(&base, &pool, desk, draft, error.to_string(), None, status).await;
        }
        let preview = if action == Some("backtest") {
            let range = form.get("range").and_then(|range| range.parse().ok());
            let range = range.unwrap_or(3600).clamp(60, 7 * 86_400);
            let every = draft.every.parse().unwrap_or(60);
            look_back(&pool, desk.me.org_id, &rule, range, every).await
        } else {
            let folder = desk.folders.iter().find(|f| f.uid == rule.folder_uid);
            try_out(
                &pool,
                desk.me.org_id,
                &rule,
                folder.map(|f| f.title.as_str()).unwrap_or_default(),
            )
            .await
        };
        return editor(&base, &pool, desk, draft, String::new(), Some(preview), StatusCode::OK).await;
    }
    match save(&pool, desk.me.clone(), desk.old.as_ref(), rule, &draft.every).await {
        Ok(uid) => Redirect::to(&base.url(&format!("/alerting/rules/{}", super::encode(&uid)))).into_response(),
        Err(error) => {
            let status = error.status();
            editor(&base, &pool, desk, draft, error.to_string(), None, status).await
        }
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn a_profile_query_is_written_as_its_type_and_selector() {
        let sources = [Source {
            uid: "p".into(),
            name: "P".into(),
            kind: "pyroscope".into(),
            usable: true,
        }];
        let step = Step {
            name: "A".into(),
            source: "p".into(),
            window: "10m".into(),
            text: r#"cpu:nanoseconds{service_name="api"}"#.into(),
            ..Step::default()
        };
        let model = &step.query(None, &sources).unwrap()["model"];
        assert_eq!(model["profileTypeId"], "cpu:nanoseconds");
        assert_eq!(model["labelSelector"], r#"{service_name="api"}"#);
        assert_eq!(model["queryType"], "metrics");
    }
}
