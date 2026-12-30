//! What Explore is asked: the queries of a pane, how they are shown, and the pane beside it.
//! Everything stands in the address, so that any page can be opened again or sent to others.
//! Dependencies: ui::query_fields and dashboards::queries (the boxes of a query).
//! Main functions: Asked::read, Asked::panes, Asked::apply, Asked::path. Side effects: None.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use super::{Source, VIEWS, encode, view_of};
use crate::ui::{
    Base,
    dashboards::{self, queries},
    query_fields,
};

type Fields = HashMap<String, String>;

/// What stands around a pane: the one beside it and what both share.
#[derive(Clone, Default)]
pub(in crate::ui) struct Around {
    pub(super) other: Option<Box<Asked>>,
    /// This is the right one of two panes.
    pub(super) second: bool,
    /// Both panes show the same time.
    pub(super) linked: bool,
    /// The time zone and the first month of the fiscal year, empty for those of the account.
    pub(super) zone: String,
    pub(super) fiscal: String,
    /// How often the page asks again, empty for never.
    pub(super) refresh: String,
}

/// One pane of the page, from the address or from a posted form.
#[derive(Clone, Default)]
pub(in crate::ui) struct Asked {
    pub(in crate::ui) source: String,
    pub(in crate::ui) query: String,
    pub(in crate::ui) view: String,
    pub(in crate::ui) from: String,
    pub(in crate::ui) to: String,
    /// The uid of a scope that narrows the query, empty for none.
    pub(in crate::ui) scope: String,
    /// The other boxes of the query, by field path, as the form sends them.
    pub(in crate::ui) more: BTreeMap<String, String>,
    /// Every query of the pane as a panel stores it, when the boxes above cannot say it all.
    /// `query` is then the text of the first one.
    pub(in crate::ui) stored: Vec<Value>,
    pub(in crate::ui) around: Around,
}

/// The text of a stored query.
pub(in crate::ui) fn text_of(target: &Value) -> String {
    let kind = target["datasource"]["type"].as_str().unwrap_or_default();
    let key = query_fields::main(kind).unwrap_or("expr");
    query_fields::get(target, key).as_str().unwrap_or_default().to_owned()
}

/// Whether a query asks for anything. An empty text in a language is still being typed.
pub(super) fn says(target: &Value) -> bool {
    let kind = target["datasource"]["type"].as_str().unwrap_or_default();
    !matches!(query_fields::main(kind), Some("expr" | "rawSql")) || !text_of(target).trim().is_empty()
}

/// The sources the query boxes offer: each stored one, the built-in one, and one for each query.
pub(super) fn offered(sources: &[Source]) -> Vec<dashboards::Source> {
    let stored = sources.iter().map(|s| dashboards::Source {
        uid: s.uid.clone(),
        name: s.name.clone(),
        kind: s.kind.clone(),
        usable: true,
    });
    let mut all = queries::choices(&Value::Null, stored.collect());
    all.retain(|s| s.uid != queries::DASHBOARD);
    all
}

fn panel_kind(view: &str) -> &'static str {
    VIEWS.iter().find(|v| v.0 == view).map_or("timeseries", |v| v.2)
}

impl Asked {
    /// The pane a request is about: the left one unless `pane` says otherwise.
    pub(in crate::ui) fn read(params: &Fields, sources: &[Source]) -> Self {
        let mut panes = Self::panes(params, sources);
        let last = panes.len() - 1;
        panes.swap_remove(match params.get("pane").map(String::as_str) {
            Some("1") => last,
            _ => 0,
        })
    }

    /// The panes of an address, one or two. Addresses made by other tools hold them in `panes`,
    /// older ones in `left` and `right`.
    pub(super) fn panes(params: &Fields, sources: &[Source]) -> Vec<Self> {
        let json = |name: &str| -> Option<Value> { serde_json::from_str(params.get(name)?).ok() };
        let given: Vec<Value> = match json("panes") {
            Some(Value::Object(panes)) => panes.into_iter().map(|(_, pane)| pane).collect(),
            _ => ["left", "right"].into_iter().filter_map(json).collect(),
        };
        let given = given.iter().filter(|pane| pane.is_object()).take(2);
        let mut panes: Vec<Self> = given.map(|pane| Self::of_pane(pane).settled(sources)).collect();
        if panes.is_empty() {
            panes.push(Self::plain(params).settled(sources));
        }
        let text = |name: &str| params.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
        let shared = Around {
            linked: text("linked") == "1",
            zone: text("tz"),
            fiscal: text("fiscal"),
            refresh: text("refresh"),
            ..Around::default()
        };
        let alone = panes.clone();
        for (at, pane) in panes.iter_mut().enumerate() {
            pane.around = Around {
                other: alone.get(1 - at).cloned().map(Box::new),
                second: at == 1,
                ..shared.clone()
            };
        }
        panes
    }

    /// The short form of an address, or a form that names a single query.
    fn plain(params: &Fields) -> Self {
        let field = |name: &str, default: &str| {
            let given = params.get(name).map(|v| v.trim()).unwrap_or_default();
            if given.is_empty() { default } else { given }.to_owned()
        };
        Self {
            source: field("source", ""),
            query: field("q", ""),
            view: field("view", ""),
            from: field("from", "now-1h"),
            to: field("to", "now"),
            scope: field("scope", ""),
            more: params
                .iter()
                .filter_map(|(name, value)| {
                    let path = match name.strip_prefix("has_f.") {
                        Some(path) => format!("has_{path}"),
                        None => name.strip_prefix("f.")?.to_owned(),
                    };
                    Some((path, value.clone()))
                })
                .collect(),
            ..Self::default()
        }
    }

    /// One pane as `panes` holds it.
    fn of_pane(pane: &Value) -> Self {
        // Times stand there as text or as milliseconds.
        let text = |value: &Value, default: &str| match value {
            Value::String(text) if !text.is_empty() => text.clone(),
            Value::Number(number) => number.to_string(),
            _ => default.to_owned(),
        };
        let queries = pane["queries"].as_array().into_iter().flatten();
        Self {
            source: queries::uid_of(pane),
            view: text(&pane["view"], ""),
            from: text(&pane["range"]["from"], "now-1h"),
            to: text(&pane["range"]["to"], "now"),
            scope: text(&pane["scope"], ""),
            stored: queries.filter(|q| q.is_object()).take(50).cloned().collect(),
            ..Self::default()
        }
    }

    /// Fills in what the stored queries leave to the pane: their names, their source and the view.
    pub(super) fn settled(mut self, sources: &[Source]) -> Self {
        let by = |uid: &str| sources.iter().find(|s| s.uid == uid);
        // Other tools may write the name of a source where its uid belongs.
        let chosen = by(&self.source).or_else(|| sources.iter().find(|s| s.name == self.source));
        if let Some(source) = chosen {
            self.source.clone_from(&source.uid);
        }
        for (at, target) in self.stored.iter_mut().enumerate() {
            if !target["refId"].is_string() {
                target["refId"] = json!(char::from(b'A' + (at % 26) as u8).to_string());
            }
            let own = queries::uid_of(target);
            let source = if own.is_empty() { chosen } else { by(&own) };
            if let Some(source) = source {
                target["datasource"] = json!({ "type": source.kind, "uid": source.uid });
            }
        }
        if let Some(first) = self.stored.first() {
            self.query = text_of(first);
        }
        if self.view.is_empty() {
            let lead = self.lead(sources);
            view_of(lead.as_ref().map_or("", |s| &s.kind), &self.query).clone_into(&mut self.view);
        }
        self
    }

    /// The source the pane is about: the chosen one, or that of the first shown query when each
    /// has its own.
    pub(in crate::ui) fn lead(&self, sources: &[Source]) -> Option<Source> {
        let by = |uid: &str| match uid {
            queries::GRAFANA => Some(Source {
                uid: uid.to_owned(),
                name: "Built-in".to_owned(),
                kind: "datasource".to_owned(),
                default: false,
            }),
            _ => sources.iter().find(|s| s.uid == uid).cloned(),
        };
        let shown = self.stored.iter().filter(|t| t["hide"] != true);
        by(&self.source).or_else(|| shown.map(queries::uid_of).find_map(|uid| by(&uid)))
    }

    /// A stored query over the last hour.
    pub(in crate::ui) fn of(source: &str, query: &str, view: &str) -> Self {
        Self {
            source: source.to_owned(),
            query: query.to_owned(),
            view: view.to_owned(),
            from: "now-1h".to_owned(),
            to: "now".to_owned(),
            ..Self::default()
        }
    }

    /// A query as it was stored, over the last hour.
    pub(in crate::ui) fn again(source: &Source, stored: &Value) -> Self {
        let fields = query_fields::fields(&source.kind);
        let key = query_fields::main(&source.kind).unwrap_or("expr");
        let query = query_fields::get(stored, key).as_str().unwrap_or_default();
        let mut asked = Self::of(&source.uid, query, view_of(&source.kind, query));
        let rest = fields.get(1..).unwrap_or_default();
        // Only what differs from an untouched box goes into the address.
        let untouched = query_fields::inputs(rest, &json!({}), "");
        for (now, was) in query_fields::inputs(rest, stored, "").into_iter().zip(untouched) {
            if now.value != was.value {
                if now.shape == "tick" {
                    asked.more.insert(format!("has_{}", now.name), "1".into());
                    if now.value != "true" {
                        continue;
                    }
                }
                asked.more.insert(now.name, now.value);
            }
        }
        asked
    }

    /// All queries of one run, over the last hour. `None` when their source is gone or closed.
    pub(in crate::ui) fn rerun(source: &str, stored: &Value, sources: &[Source]) -> Option<Self> {
        let pane = json!({ "datasource": source, "queries": stored });
        let asked = Self::of_pane(&pane).settled(sources);
        asked.lead(sources).map(|_| asked.short(sources))
    }

    /// Without `stored` where the boxes of one query say the same, which keeps addresses readable.
    pub(super) fn short(mut self, sources: &[Source]) -> Self {
        let [only] = self.stored.as_slice() else {
            return self;
        };
        let Some(source) = self.lead(sources).filter(|s| s.uid == self.source) else {
            return self;
        };
        let again = Self {
            view: self.view.clone(),
            ..Self::again(&source, only)
        };
        if self.around.other.is_none() && again.panel(&source)["targets"][0] == *only {
            (self.query, self.more) = (again.query, again.more);
            self.stored.clear();
        }
        self
    }

    /// Takes over what the query form of this pane says.
    pub(super) fn apply(&mut self, form: &Fields, sources: &[Source]) {
        let text = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
        let before = self.lead(sources).map(|s| s.kind);
        let mut view = text("view");
        if !VIEWS.iter().any(|v| v.0 == view) {
            view.clone_from(&self.view);
        }
        let asked_view = view != self.view;
        let kind = if panel_kind(&view) == "timeseries" {
            "timeseries"
        } else {
            "table"
        };
        let mut panel = json!({ "type": kind, "datasource": { "uid": self.source }, "targets": self.stored });
        queries::apply(&mut panel, form, &offered(sources));
        self.source = queries::uid_of(&panel);
        self.stored = panel["targets"].as_array().cloned().unwrap_or_default();
        self.query.clear();
        self.more.clear();
        for (name, kept) in [("from", &mut self.from), ("to", &mut self.to)] {
            let given = text(name);
            if !given.is_empty() {
                *kept = given;
            }
        }
        self.scope = text("scope");
        self.around.zone = text("tz");
        self.around.fiscal = text("fiscal");
        self.around.refresh = text("refresh");
        // Another kind of source is shown its own way, unless the reader chose one just now.
        let same = self.lead(sources).map(|s| s.kind) == before;
        self.view = if same || asked_view { view } else { String::new() };
        *self = std::mem::take(self).settled(sources);
        let (from, to) = (self.from.clone(), self.to.clone());
        self.over(&from, &to);
    }

    /// Shows another time, in both panes when they are linked.
    pub(super) fn over(&mut self, from: &str, to: &str) {
        (self.from, self.to) = (from.to_owned(), to.to_owned());
        if let Some(other) = self.around.other.as_mut().filter(|_| self.around.linked) {
            (other.from, other.to) = (from.to_owned(), to.to_owned());
        }
    }

    /// Opens a second pane that asks the same.
    pub(super) fn split(&mut self, sources: &[Source]) {
        if self.stored.is_empty()
            && let Some(source) = self.lead(sources)
        {
            self.stored = self.panel(&source)["targets"].as_array().cloned().unwrap_or_default();
        }
        let copy = Self {
            around: Around::default(),
            ..self.clone()
        };
        self.around.other = Some(Box::new(copy));
        self.around.second = false;
    }

    /// Leaves only the pane beside this one.
    pub(super) fn close(self) -> Self {
        let Around { other, .. } = self.around.clone();
        let Some(other) = other else {
            return self;
        };
        Self {
            around: Around {
                other: None,
                second: false,
                linked: false,
                ..self.around
            },
            ..*other
        }
    }

    /// The same pane asking `query` instead, in the first query it holds.
    pub(super) fn with_query(&self, query: &str) -> Self {
        let mut next = self.clone();
        query.clone_into(&mut next.query);
        if let Some(target) = next.stored.first_mut() {
            let kind = target["datasource"]["type"].as_str().unwrap_or_default();
            let key = query_fields::main(kind).unwrap_or("expr");
            query_fields::set(target, key, serde_json::json!(query));
        }
        next
    }

    pub(in crate::ui) fn address(&self, base: &Base) -> String {
        base.url(&self.path())
    }

    pub(in crate::ui) fn path(&self) -> String {
        let query: Vec<String> = self
            .pairs()
            .into_iter()
            .map(|(name, value)| format!("{}={}", encode(&name), encode(&value)))
            .collect();
        format!("/explore?{}", query.join("&"))
    }

    /// What the address says, by name.
    pub(super) fn pairs(&self) -> Vec<(String, String)> {
        let own = |(name, value): (&str, &String)| (name.to_owned(), value.clone());
        let mut pairs: Vec<(String, String)> = if self.stored.is_empty() && self.around.other.is_none() {
            let said = [
                ("source", &self.source),
                ("q", &self.query),
                ("view", &self.view),
                ("from", &self.from),
                ("to", &self.to),
            ];
            let scope = Some(("scope", &self.scope)).filter(|(_, uid)| !uid.is_empty());
            said.into_iter().chain(scope).map(own).chain(self.hidden()).collect()
        } else {
            let mut panes = vec![self.pane()];
            if let Some(other) = &self.around.other {
                panes.insert(usize::from(!self.around.second), other.pane());
            }
            let named = ["left", "right"].map(str::to_owned).into_iter().zip(panes);
            let panes = Value::Object(named.collect::<Map<_, _>>()).to_string();
            vec![
                ("schemaVersion".to_owned(), "1".to_owned()),
                ("panes".to_owned(), panes),
            ]
        };
        let around = &self.around;
        let shared = [
            ("tz", &around.zone),
            ("fiscal", &around.fiscal),
            ("refresh", &around.refresh),
        ];
        pairs.extend(shared.into_iter().filter(|(_, value)| !value.is_empty()).map(own));
        if around.linked && around.other.is_some() {
            pairs.push(("linked".to_owned(), "1".to_owned()));
        }
        pairs
    }

    fn pane(&self) -> Value {
        let mut pane = json!({
            "datasource": self.source, "queries": self.targets(),
            "range": { "from": self.from, "to": self.to }, "view": self.view,
        });
        if !self.scope.is_empty() {
            pane["scope"] = json!(self.scope);
        }
        pane
    }

    /// The stored queries, the first with the text of `query`, which links on the page change.
    fn targets(&self) -> Vec<Value> {
        let mut targets = self.stored.clone();
        if let Some(first) = targets.first_mut()
            && text_of(first) != self.query
        {
            let kind = first["datasource"]["type"].as_str().unwrap_or_default();
            let key = query_fields::main(kind).unwrap_or("expr");
            query_fields::set(first, key, json!(self.query));
        }
        targets
    }

    /// The other boxes as form names and values.
    pub(in crate::ui) fn hidden(&self) -> Vec<(String, String)> {
        let named = |path: &str| match path.strip_prefix("has_") {
            Some(path) => format!("has_f.{path}"),
            None => format!("f.{path}"),
        };
        let given = self.more.iter().filter(|(_, value)| !value.is_empty());
        given.map(|(path, value)| (named(path), value.clone())).collect()
    }

    /// The target this query is, for a data source of this kind.
    fn target(&self, kind: &str) -> Value {
        let mut target = json!({});
        let Some((&(key, ..), rest)) = query_fields::fields(kind).split_first() else {
            target["expr"] = json!(self.query);
            return target;
        };
        if !self.query.is_empty() || key == "stringInput" {
            query_fields::set(&mut target, key, json!(self.query));
        }
        let form = self.more.clone().into_iter().collect();
        query_fields::apply(rest, &mut target, &form, "");
        query_fields::finish(kind, &mut target);
        target
    }

    /// The panel that shows this pane, also what "add to a dashboard" stores.
    pub(in crate::ui) fn panel(&self, source: &Source) -> Value {
        let kind = panel_kind(&self.view);
        let format = if kind == "timeseries" { "time_series" } else { "table" };
        let reference = json!({ "type": source.kind, "uid": source.uid });
        if !self.stored.is_empty() {
            let mut targets = self.targets();
            for target in &mut targets {
                let kind = target["datasource"]["type"].as_str().unwrap_or_default();
                if query_fields::main(kind) == Some("rawSql") {
                    target["format"] = json!(format);
                }
            }
            let reference = match self.source.as_str() {
                queries::MIXED => json!({ "type": "datasource", "uid": queries::MIXED }),
                _ => reference,
            };
            return json!({ "type": kind, "title": "Result", "datasource": reference, "targets": targets });
        }
        let key = query_fields::main(&source.kind).unwrap_or("expr");
        let mut target = self.target(&source.kind);
        target["refId"] = json!("A");
        target["datasource"] = reference.clone();
        // A search counts documents by default, the log view wants the documents.
        let search = matches!(source.kind.as_str(), "elasticsearch" | "grafana-opensearch-datasource");
        if search && self.view == "logs" && target["metrics"][0]["type"] == "count" {
            target["metrics"] = json!([{ "type": "logs", "id": "1" }]);
        }
        match key {
            "rawSql" => target["format"] = json!(format),
            // Influx speaking SQL keeps its own main box.
            "stringInput" if target["scenarioId"].is_null() => {
                target["scenarioId"] = json!(if self.query.is_empty() {
                    "random_walk"
                } else {
                    "csv_metric_values"
                });
            }
            _ => {}
        }
        json!({ "type": kind, "title": "Result", "datasource": reference, "targets": [target] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources() -> Vec<Source> {
        [("p", "Prom", "prometheus"), ("l", "Lines", "loki")]
            .map(|(uid, name, kind)| Source {
                uid: uid.into(),
                name: name.into(),
                kind: kind.into(),
                default: uid == "p",
            })
            .to_vec()
    }

    fn fields(pairs: &[(&str, &str)]) -> Fields {
        pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    /// The panes a path of this page opens again.
    fn reopened(asked: &Asked) -> Vec<Asked> {
        Asked::panes(&asked.pairs().into_iter().collect(), &sources())
    }

    #[test]
    fn an_address_of_another_tool_opens_with_its_panes_in_order() {
        let panes = json!({
            "x9k": { "datasource": "p", "queries": [
                { "refId": "A", "expr": "up", "datasource": { "type": "prometheus", "uid": "p" } },
                { "expr": "go_info", "hide": true },
            ], "range": { "from": "now-6h", "to": "now" } },
            "b2c": { "datasource": "Lines", "queries": [{ "refId": "A", "expr": "{a=\"b\"}" }],
                "range": { "from": "1700000000000", "to": 1_700_000_060_000_i64 } },
        });
        let given = fields(&[("schemaVersion", "1"), ("orgId", "1"), ("panes", &panes.to_string())]);
        let found = Asked::panes(&given, &sources());
        let [left, right] = found.as_slice() else {
            panic!("two panes");
        };
        assert_eq!(
            (left.source.as_str(), left.query.as_str(), left.view.as_str()),
            ("p", "up", "chart")
        );
        assert_eq!((left.from.as_str(), left.stored.len()), ("now-6h", 2));
        assert_eq!(left.stored[1]["refId"], "B");
        assert_eq!(
            left.stored[1]["datasource"],
            json!({ "type": "prometheus", "uid": "p" })
        );
        // A source named instead of given by its uid.
        assert_eq!((right.source.as_str(), right.view.as_str()), ("l", "logs"));
        assert_eq!(
            (right.from.as_str(), right.to.as_str()),
            ("1700000000000", "1700000060000")
        );
        assert_eq!(Asked::read(&given, &sources()).source, "p");
        let mut second = given.clone();
        second.insert("pane".into(), "1".into());
        assert_eq!(Asked::read(&second, &sources()).source, "l");
        // Either pane writes the same address.
        assert_eq!(left.path(), right.path());
        assert_eq!(reopened(left)[1].query, "{a=\"b\"}");
    }

    #[test]
    fn older_addresses_hold_a_pane_in_left() {
        let left = json!({ "datasource": "p", "queries": [{ "refId": "A", "expr": "up" }],
            "range": { "from": "now-1h", "to": "now" } });
        let found = Asked::panes(&fields(&[("left", &left.to_string())]), &sources());
        assert_eq!((found.len(), found[0].query.as_str()), (1, "up"));
    }

    #[test]
    fn a_form_adds_hides_and_mixes_queries() {
        let mut asked = Asked::of("p", "up", "chart").settled(&sources());
        let form = fields(&[
            ("source", "p"),
            ("query0", "up"),
            ("base0", r#"{"refId":"A","expr":"up"}"#),
            ("has_hide0", "1"),
            ("hide0", "on"),
            ("query1", "go_info"),
            ("from", "now-3h"),
            ("tz", "Asia/Jakarta"),
        ]);
        asked.apply(&form, &sources());
        assert_eq!(asked.stored.len(), 2);
        assert_eq!(
            (&asked.stored[0]["hide"], &asked.stored[1]["expr"]),
            (&json!(true), &json!("go_info"))
        );
        assert_eq!(asked.from, "now-3h");
        let again = reopened(&asked).remove(0);
        assert_eq!(
            (again.stored, again.around.zone),
            (asked.stored.clone(), "Asia/Jakarta".to_owned())
        );

        let mixed = fields(&[
            ("source", queries::MIXED),
            ("query0", "up"),
            (
                "base0",
                r#"{"refId":"A","expr":"up","datasource":{"type":"prometheus","uid":"p"}}"#,
            ),
            ("ds0", "p"),
            ("query1", "{a=\"b\"}"),
            ("ds1", "l"),
        ]);
        asked.apply(&mixed, &sources());
        assert_eq!(asked.source, queries::MIXED);
        assert_eq!(asked.stored[1]["datasource"]["uid"], "l");
        assert_eq!(asked.lead(&sources()).unwrap().uid, "p");
        assert_eq!(asked.panel(&sources()[0])["datasource"]["uid"], queries::MIXED);
    }

    #[test]
    fn one_plain_query_keeps_the_short_address() {
        let mut asked = Asked::of("p", "", "chart").settled(&sources());
        asked.apply(&fields(&[("source", "p"), ("query0", "up")]), &sources());
        let asked = asked.short(&sources());
        assert_eq!(asked.path(), "/explore?source=p&q=up&view=chart&from=now-1h&to=now");
        // A source of another kind is shown its own way.
        let mut asked = asked;
        asked.apply(
            &fields(&[("source", "l"), ("query0", "{a=\"b\"}"), ("view", "chart")]),
            &sources(),
        );
        assert_eq!(asked.view, "logs");
    }

    #[test]
    fn linked_panes_move_together_and_one_can_be_closed() {
        let mut asked = Asked::of("p", "up", "chart").settled(&sources());
        asked.split(&sources());
        asked.query = "go_info".into();
        let [left, right] = reopened(&asked).try_into().ok().unwrap();
        assert_eq!((left.query.as_str(), right.query.as_str()), ("go_info", "up"));
        let mut right = right;
        right.over("now-2d", "now");
        assert_eq!(reopened(&right)[0].from, "now-1h");
        right.around.linked = true;
        right.over("now-2d", "now");
        let both = reopened(&right);
        assert!(both.iter().all(|pane| pane.from == "now-2d" && pane.around.linked));
        let left = right.close().short(&sources());
        assert_eq!((left.query.as_str(), left.stored.len()), ("go_info", 0));
        assert!(left.path().starts_with("/explore?source=p&q=go_info&"));
    }
}
