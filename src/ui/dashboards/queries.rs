//! The queries of a panel as the editor form shows and writes them: one source for all of them, a
//! source each ("mixed"), another panel's ("dashboard") or the built-in one ("grafana").

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{Source, panels, query_fields, text};

pub(in crate::ui) const MIXED: &str = "-- Mixed --";
pub(in crate::ui) const DASHBOARD: &str = "-- Dashboard --";
pub(in crate::ui) const GRAFANA: &str = "-- Grafana --";

/// The kind of the three sources every dashboard may name without adding them.
const BUILT_IN: &str = "datasource";

/// The query types the built-in source answers. Empty adds none.
const GRAFANA_TYPES: [(&str, &str); 6] = [
    ("randomWalk", "Random walk"),
    ("measurements", "Live measurements of a channel"),
    ("search", "Search dashboards and folders"),
    ("annotations", "Annotations"),
    ("timeRegions", "Time regions"),
    ("snapshot", "Saved snapshot"),
];

/// Every source the panel can name: the stored ones, the dashboard's source variables as
/// `${name}`, and the built-in ones.
pub(in crate::ui) fn choices(board: &Value, mut sources: Vec<Source>) -> Vec<Source> {
    let entry = |uid: String, name: String, kind: String| Source {
        uid,
        name,
        kind,
        usable: true,
    };
    for variable in board["templating"]["list"].as_array().into_iter().flatten() {
        let (name, kind) = (text(&variable["name"]), text(&variable["query"]));
        if variable["type"] == "datasource" && !name.is_empty() {
            let uid = format!("${{{name}}}");
            sources.push(entry(uid.clone(), uid, kind));
        }
    }
    for (uid, name) in [
        (GRAFANA, "Built-in"),
        (MIXED, "Mixed, a source for each query"),
        (DASHBOARD, "Another panel of this dashboard"),
    ] {
        sources.push(entry(uid.into(), name.into(), BUILT_IN.into()));
    }
    sources
}

/// The uid a panel or query names, which old dashboards store as plain text.
pub(in crate::ui) fn uid_of(holder: &Value) -> String {
    let source = &holder["datasource"];
    source.as_str().map_or_else(|| text(&source["uid"]), str::to_owned)
}

fn is_expression(target: &Value) -> bool {
    target["datasource"]["type"] == "__expr__" || matches!(uid_of(target).as_str(), "__expr__" | "-100")
}

/// The first letter no query is named by.
fn free(taken: &[&Value]) -> String {
    let used = |name: &str| taken.iter().any(|t| t["refId"] == name);
    let found = ('A'..='Z').map(String::from).find(|r| !used(r));
    found.unwrap_or_else(|| format!("Q{}", taken.len()))
}

/// Writes the query boxes of the form into the panel.
pub(in crate::ui) fn apply(panel: &mut Value, form: &HashMap<String, String>, sources: &[Source]) {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let chosen = sources.iter().find(|s| s.usable && s.uid == field("source"));
    // Each box carries the query it was drawn from, so that a preview can move, copy, rename or
    // add queries and the save after it still finds what belongs to each.
    let carried: Vec<Value> = (0..)
        .map_while(|i| serde_json::from_str(form.get(&format!("base{i}"))?).ok())
        .collect();
    let old = if carried.is_empty() {
        panel["targets"].as_array().cloned().unwrap_or_default()
    } else {
        carried
    };
    let previous = uid_of(panel);
    let adding = field("action") == "add";
    if let Some(source) = chosen {
        panel["datasource"] = json!({ "type": source.kind, "uid": source.uid });
    }
    if chosen.is_some_and(|s| s.uid == DASHBOARD) {
        borrow(panel, form, &old);
        return;
    }
    // A form without query boxes, such as a text panel's, leaves the queries as they are.
    if !form.contains_key("query0") && !form.contains_key("sqlnew") {
        return;
    }
    let mixed = chosen.is_some_and(|s| s.uid == MIXED);
    // Each query that stays, with its place and, for two in one place, which goes first.
    let mut kept: Vec<((usize, u8), Value)> = Vec::new();
    for i in 0.. {
        let Some(typed) = form.get(&format!("query{i}")).map(|v| v.trim()) else {
            break;
        };
        let existing = old.get(i);
        // A query without its own source used the panel's.
        let own = existing
            .map(uid_of)
            .filter(|uid| !uid.is_empty())
            .unwrap_or_else(|| previous.clone());
        let source = if mixed {
            let named = form.get(&format!("ds{i}")).map_or(own.as_str(), |v| v.trim());
            sources
                .iter()
                .find(|s| s.usable && s.uid == named && s.kind != BUILT_IN || s.uid == named && s.uid == GRAFANA)
        } else {
            chosen
        };
        let target = if let Some(expression) = existing.filter(|t| is_expression(t)) {
            let mut expression = expression.clone();
            if expression["type"] == "sql" {
                if typed.is_empty() {
                    continue;
                }
                expression["expression"] = json!(typed);
            }
            Some(expression)
        } else {
            match source {
                Some(source) => {
                    let taken: Vec<&Value> = old.iter().chain(kept.iter().map(|k| &k.1)).collect();
                    let request = Request {
                        source,
                        typed,
                        existing,
                        // Another language cannot read what the old source's boxes held.
                        changed: mixed && existing.is_some() && !own.is_empty() && own != source.uid,
                        only: i == 0 && old.is_empty() && !mixed,
                        adding: adding && existing.is_none(),
                        refid: free(&taken),
                        table: panel["type"] == "table",
                    };
                    request.target(form, &format!("q{i}."))
                }
                // A source that cannot be chosen here keeps its query.
                None => existing.cloned(),
            }
        };
        let Some(mut target) = target else {
            continue;
        };
        if existing.is_none() {
            kept.push(((usize::MAX, 1), target));
            continue;
        }
        if !field(&format!("remove{i}")).is_empty() {
            continue;
        }
        if form.contains_key(&format!("has_hide{i}")) {
            let hide = form.contains_key(&format!("hide{i}"));
            if let Some(map) = target.as_object_mut() {
                if hide {
                    map.insert("hide".into(), json!(true));
                } else if map.get("hide") == Some(&json!(true)) {
                    map.remove("hide");
                }
            }
        }
        let name = field(&format!("ref{i}"));
        let taken = old.iter().enumerate().any(|(j, t)| j != i && t["refId"] == name);
        if !name.is_empty() && !taken && !kept.iter().any(|k| k.1["refId"] == name) {
            target["refId"] = json!(name);
        }
        let place = field(&format!("order{i}")).parse().unwrap_or(i + 1);
        let rank = match place.cmp(&(i + 1)) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Equal => 1,
            std::cmp::Ordering::Greater => 2,
        };
        let copy = !field(&format!("copy{i}")).is_empty();
        kept.push(((place, rank), target.clone()));
        if copy {
            let taken: Vec<&Value> = old.iter().chain(kept.iter().map(|k| &k.1)).collect();
            target["refId"] = json!(free(&taken));
            kept.push(((place, rank), target));
        }
    }
    kept.sort_by_key(|k| k.0);
    let mut targets: Vec<Value> = kept.into_iter().map(|k| k.1).collect();
    if let Some(typed) = form.get("sqlnew").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        let reference = json!({ "type": "__expr__", "uid": "__expr__" });
        let refid = free(&targets.iter().collect::<Vec<_>>());
        targets.push(json!({ "refId": refid, "datasource": reference, "type": "sql", "expression": typed }));
    }
    panel["targets"] = Value::Array(targets);
}

/// One query box of a source that can be asked.
struct Request<'a> {
    source: &'a Source,
    typed: &'a str,
    existing: Option<&'a Value>,
    changed: bool,
    /// The empty box of a panel without queries.
    only: bool,
    /// The button that adds an empty query was pressed.
    adding: bool,
    refid: String,
    table: bool,
}

impl Request<'_> {
    /// The query the box stands for, `None` when it says nothing.
    fn target(self, form: &HashMap<String, String>, prefix: &str) -> Option<Value> {
        let Self {
            source,
            typed,
            existing,
            ..
        } = self;
        let reference = json!({ "type": source.kind, "uid": source.uid });
        let fresh = || match (self.changed, existing) {
            (false, Some(existing)) => existing.clone(),
            (true, Some(existing)) if existing["hide"] == true => json!({ "refId": existing["refId"], "hide": true }),
            (true, Some(existing)) => json!({ "refId": existing["refId"] }),
            (_, None) => json!({ "refId": self.refid }),
        };
        if source.uid == GRAFANA {
            let asked = form
                .get(&format!("{prefix}queryType"))
                .map(|v| v.trim())
                .unwrap_or_default();
            if asked.is_empty() && existing.is_none() && !self.adding {
                return None;
            }
            let mut target = fresh();
            target["datasource"] = reference;
            if !asked.is_empty() {
                target["queryType"] = json!(asked);
            } else if !GRAFANA_TYPES.iter().any(|t| target["queryType"] == t.0) {
                target["queryType"] = json!(GRAFANA_TYPES[0].0);
            }
            query_fields::apply(query_fields::fields(GRAFANA), &mut target, form, prefix);
            return Some(target);
        }
        let Some((&(key, ..), rest)) = query_fields::fields(&source.kind).split_first() else {
            // Zenith has no boxes for this kind, so its query stays as it is.
            return existing
                .map(|_| fresh())
                .or_else(|| self.adding.then(fresh))
                .map(|mut target| {
                    target["datasource"] = reference;
                    target
                });
        };
        let testdata = key == "stringInput";
        // A query in a language is its text: clearing that removes it, whatever else is set.
        let said = !matches!(key, "expr" | "rawSql") && query_fields::said(rest, form, prefix);
        let stands = self.adding || (testdata && (existing.is_some() || self.only));
        if typed.is_empty() && !said && !stands {
            return None;
        }
        let mut target = fresh();
        let before = text(query_fields::get(&target, key));
        target["datasource"] = reference;
        let value = if typed.is_empty() && !testdata {
            Value::Null
        } else {
            json!(typed)
        };
        query_fields::set(&mut target, key, value);
        query_fields::apply(rest, &mut target, form, prefix);
        query_fields::finish(&source.kind, &mut target);
        // A chosen scenario stays. The two that follow from the box follow it when it changes.
        let follows = ["random_walk", "csv_metric_values"]
            .iter()
            .any(|s| target["scenarioId"] == *s);
        if testdata && (target["scenarioId"].is_null() || (follows && before.trim() != typed)) {
            target["scenarioId"] = json!(if typed.is_empty() {
                "random_walk"
            } else {
                "csv_metric_values"
            });
        }
        if key == "rawSql" {
            target["format"] = json!(if self.table { "table" } else { "time_series" });
        }
        Some(target)
    }
}

/// A panel on another panel's queries holds one query naming it.
fn borrow(panel: &mut Value, form: &HashMap<String, String>, old: &[Value]) {
    let mut target = old
        .first()
        .filter(|t| uid_of(t) == DASHBOARD || !t["panelId"].is_null())
        .cloned()
        .unwrap_or_else(|| json!({ "refId": "A" }));
    target["datasource"] = panel["datasource"].clone();
    if let Some(id) = form.get("borrow").and_then(|v| v.parse::<u64>().ok()) {
        target["panelId"] = json!(id);
    }
    if form.contains_key("has_borrow_transforms") {
        let with = form.contains_key("borrow_transforms");
        if with || target["withTransforms"].is_boolean() {
            target["withTransforms"] = json!(with);
        }
    }
    panel["targets"] = json!([target]);
}

/// The panels of a dashboard another one can borrow from, as (id, title).
pub(super) fn lenders(board: &Value, panel: &Value) -> Vec<(u64, String)> {
    panels(board)
        .into_iter()
        .filter(|p| p["type"] != "row" && p["id"] != panel["id"] && uid_of(p) != DASHBOARD)
        .filter_map(|p| {
            let id = p["id"].as_u64()?;
            let title = text(&p["title"]);
            Some((id, if title.is_empty() { format!("Panel {id}") } else { title }))
        })
        .collect()
}

/// Gives a panel the queries of the one it borrows from, for the preview.
pub(in crate::ui) fn borrowed(board: &Value, panel: &Value) -> Value {
    let mut all: Vec<Value> = panels(board)
        .into_iter()
        .filter(|p| p["id"] != panel["id"])
        .cloned()
        .collect();
    all.push(panel.clone());
    let mut drawn = json!({ "panels": all });
    crate::data::query::borrow_panels(&mut drawn);
    let last = drawn["panels"].as_array_mut().and_then(Vec::pop);
    last.unwrap_or_default()
}

/// One query box, with the other boxes its data source kind has.
pub(in crate::ui) struct QueryBox {
    pub text: String,
    pub sql: bool,
    pub expression: bool,
    /// What the main box holds, as its hint.
    pub hint: &'static str,
    pub inputs: Vec<query_fields::Input>,
    pub open: bool,
    /// The empty box that adds a query.
    pub new: bool,
    /// The query as it is, carried by the form.
    pub base: String,
    pub refid: String,
    pub hidden: bool,
    /// The source of this query, for a mixed panel.
    pub source: String,
    /// The built-in source: its query types and the chosen one, in place of the text box.
    pub grafana: Vec<(String, String)>,
    pub query_type: String,
}

impl QueryBox {
    fn of(kind: &str, uid: &str, target: &Value, number: usize, new: bool) -> Self {
        let mut out = Self {
            text: String::new(),
            sql: false,
            expression: false,
            hint: "",
            inputs: Vec::new(),
            open: false,
            new,
            base: target.to_string(),
            refid: text(&target["refId"]),
            hidden: target["hide"] == true,
            source: uid.to_owned(),
            grafana: Vec::new(),
            query_type: text(&target["queryType"]),
        };
        if is_expression(target) {
            out.expression = true;
            out.sql = target["type"] == "sql";
            if out.sql {
                out.text = text(&target["expression"]);
            }
            return out;
        }
        if uid == GRAFANA {
            let own = |(value, label): (&str, &str)| (value.to_owned(), label.to_owned());
            if new {
                out.grafana.push(own(("", "None")));
            }
            out.grafana.extend(GRAFANA_TYPES.map(own));
            let stored = &out.query_type;
            if !stored.is_empty() && !out.grafana.iter().any(|t| t.0 == *stored) {
                out.grafana.push((stored.clone(), format!("{stored} (kept as it is)")));
            }
            out.inputs = query_fields::inputs(query_fields::fields(GRAFANA), target, &format!("q{number}."));
            out.open = !matches!(out.query_type.as_str(), "" | "randomWalk");
            return out;
        }
        let Some((&(path, hint, _), rest)) = query_fields::fields(kind).split_first() else {
            return out;
        };
        out.inputs = query_fields::inputs(rest, target, &format!("q{number}."));
        let filled = out
            .inputs
            .iter()
            .any(|x| !matches!(x.shape, "tick" | "choice") && !x.value.is_empty());
        let textual = matches!(kind, "prometheus" | "loki") || matches!(path, "rawSql" | "stringInput");
        out.text = text(query_fields::get(target, path));
        out.hint = hint;
        out.open = filled || !textual;
        out
    }
}

/// The boxes of the stored queries, then an empty one to add another.
pub(in crate::ui) fn boxes(panel: &Value, source: &str, sources: &[Source]) -> Vec<QueryBox> {
    if source == DASHBOARD {
        return Vec::new();
    }
    let targets = panel["targets"].as_array().map(Vec::as_slice).unwrap_or_default();
    let of = |target: &Value, number, new| {
        let own = uid_of(target);
        let uid = match source {
            MIXED if !own.is_empty() => own,
            MIXED => sources
                .iter()
                .find(|s| s.usable && s.kind != BUILT_IN)
                .map_or_else(|| GRAFANA.to_owned(), |s| s.uid.clone()),
            all => all.to_owned(),
        };
        let kind = sources.iter().find(|s| s.uid == uid).map_or("", |s| s.kind.as_str());
        QueryBox::of(kind, &uid, target, number, new)
    };
    let mut boxes: Vec<QueryBox> = targets.iter().enumerate().map(|(i, t)| of(t, i, false)).collect();
    boxes.push(of(&json!({}), targets.len(), true));
    boxes
}

/// What a mixed panel can ask per query, with the query's own source even when it cannot be chosen.
pub(in crate::ui) fn per_query<'a>(sources: &'a [Source], chosen: &'a str) -> Vec<(&'a str, String)> {
    let mut out: Vec<(&str, String)> = sources
        .iter()
        .filter(|s| s.usable && (s.kind != BUILT_IN || s.uid == GRAFANA))
        .map(|s| (s.uid.as_str(), s.name.clone()))
        .collect();
    if !out.iter().any(|s| s.0 == chosen) {
        out.push((chosen, format!("{chosen} (kept as it is)")));
    }
    out
}
