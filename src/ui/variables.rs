//! Dashboard variables: their options, what is picked, and their substitution into panels.
//! Dependencies: data (query, lookup), regex.
//! Main functions: resolve, Variables::apply, Variables::title. Side effects: Queries data sources.

pub(crate) mod adhoc;

use super::units;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    data::{
        lookup,
        query::{Range, duration, run_queries},
    },
    frame::Values,
    scopes::{self, Scope},
    session::Session,
};

/// The value the "All" option travels as.
pub const ALL: &str = "$__all";
const MAX_VARIABLES: usize = 30;
const MAX_OPTIONS: usize = 1000;

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    // A braced name may name a part, `${__user.login}`, and its format may take words.
    Regex::new(r"\$\{(\w+(?:\.[^:}]+)?)(?::([^}]*))?\}|\[\[(\w+)(?::(\w+))?\]\]|\$(\w+)")
        .expect("variable pattern compiles")
});

#[derive(Clone)]
pub struct Variable {
    pub name: String,
    pub label: String,
    /// Free text instead of a list.
    pub free: bool,
    pub multi: bool,
    pub hidden: bool,
    /// Two values shown as a checkbox: the on one, then the off one.
    pub switch: bool,
    /// Picked label names, written as a list such as `by (a,b)` takes. On ad hoc filters: labels
    /// to split by are taken too.
    pub groups: bool,
    /// (text, value, picked)
    pub options: Vec<(String, String, bool)>,
    /// What else is known of a value, by its name: `${v.region}` writes it.
    parts: Vec<(String, Value)>,
    pub picked: Vec<String>,
    all_value: Option<String>,
    /// Set on ad hoc filters: the data source they change, empty when they cannot.
    pub filters: Option<String>,
    pub error: Option<String>,
}

/// How a value is written into the place that names it.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    Text,
    Raw,
    /// Prometheus and Loki, where several values become a regular expression.
    Pattern,
    Sql {
        mysql: bool,
    },
}

#[derive(Clone)]
pub struct Variables {
    pub list: Vec<Variable>,
    builtins: Vec<(&'static str, String)>,
    /// (uid, kind) of the org's data sources.
    sources: Vec<(String, String)>,
    default_source: String,
    /// Matchers of the chosen scopes, for every Prometheus and Loki query.
    scoped: Vec<String>,
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// `a, b, Shown : c` into (text, value) pairs. `\,` is a literal comma.
fn custom(list: &str) -> Vec<(String, String)> {
    list.replace("\\,", "\u{1}")
        .split(',')
        .map(|item| item.replace('\u{1}', ",").trim().to_owned())
        .filter(|item| !item.is_empty())
        .map(|item| match item.split_once(" : ") {
            Some((text, value)) => (text.trim().to_owned(), value.trim().to_owned()),
            None => (item.clone(), item),
        })
        .collect()
}

/// A list of `{ "text": .., "value": .. }`, the text being the value when it has none.
fn pairs(list: &Value) -> Vec<(String, String)> {
    let entries = list.as_array().into_iter().flatten();
    entries
        .filter(|o| !o["value"].is_null())
        .map(|o| {
            let value = text(&o["value"]);
            let shown = text(&o["text"]);
            (if shown.is_empty() { value.clone() } else { shown }, value)
        })
        .collect()
}

/// The on and off values of a switch: its stored options, else the typed `on, off`, else
/// `true` and `false`.
fn switch_values(entry: &Value, query: &str) -> Vec<(String, String)> {
    let typed = custom(query);
    let value = |at: usize, default: &str| {
        let stored = entry["options"][at]["value"].as_str().map(str::to_owned);
        let found = stored.or_else(|| typed.get(at).map(|o| o.1.clone()));
        let found = found.unwrap_or_else(|| default.to_owned());
        (found.clone(), found)
    };
    vec![value(0, "true"), value(1, "false")]
}

/// The variable's `regex` setting keeps matching values, or the first captured group of them.
/// Groups named `text` and `value` set the two apart.
fn filtered(values: Vec<(String, String)>, pattern: &str, on_text: bool) -> Result<Vec<(String, String)>, String> {
    let pattern = pattern
        .strip_prefix('/')
        .map_or(pattern, |p| p.rsplit_once('/').map_or(p, |p| p.0));
    if pattern.is_empty() {
        return Ok(values);
    }
    let pattern = Regex::new(pattern).map_err(|_| "The filter pattern of this variable is not valid")?;
    Ok(values
        .into_iter()
        .filter_map(|(text, value)| {
            let found = pattern.captures(if on_text { &text } else { &value })?;
            let named = |name: &str| found.name(name).map(|group| group.as_str().to_owned());
            Some(match (named("text"), named("value"), found.get(1)) {
                (None, None, Some(group)) => (group.as_str().to_owned(), group.as_str().to_owned()),
                (None, None, None) => (text, value),
                (shown, value, _) => {
                    let value = value.or(shown.clone()).unwrap_or_default();
                    (shown.unwrap_or_else(|| value.clone()), value)
                }
            })
        })
        .collect())
}

fn percent(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `label_values(label)`, `label_values(selector, label)` and `metrics(pattern)`.
async fn label_query(
    pool: &PgPool,
    org_id: i64,
    source: (&str, &str),
    query: &str,
    range: Range,
) -> Result<Vec<String>, String> {
    let (uid, kind) = source;
    let inside = |name: &str| query.trim().strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')');
    let loki = kind == "loki";
    // Loki counts in nanoseconds, Prometheus in seconds.
    let (from, to) = if loki {
        (range.from.saturating_mul(1_000_000), range.to.saturating_mul(1_000_000))
    } else {
        (range.from / 1000, range.to / 1000)
    };
    let prefix = if loki { "loki/api/v1" } else { "api/v1" };
    if inside("label_names").is_some() {
        let answer = lookup(pool, org_id, uid, &format!("{prefix}/labels?start={from}&end={to}")).await?;
        let names = answer["data"].as_array().into_iter().flatten().map(text);
        return Ok(names.filter(|name| name != "__name__").collect());
    }
    let (label, selector, pattern) = if let Some(args) = inside("label_values") {
        match args.rsplit_once(',') {
            Some((selector, label)) => (label.trim(), selector.trim(), ""),
            None => (args.trim(), "", ""),
        }
    } else if let Some(pattern) = inside("metrics") {
        ("__name__", "", pattern.trim())
    } else {
        return Err("Zenith reads label_values(...) and metrics(...) queries for this data source".into());
    };
    if label.is_empty() || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("That label name is not valid".into());
    }
    let mut path = format!("{prefix}/label/{label}/values?start={from}&end={to}");
    if !selector.is_empty() {
        let key = if loki { "query" } else { "match%5B%5D" };
        path.push_str(&format!("&{key}={}", percent(selector)));
    }
    let answer = lookup(pool, org_id, uid, &path).await?;
    let values = answer["data"].as_array().into_iter().flatten().map(text);
    filtered(values.map(|v| (v.clone(), v)).collect(), pattern, false).map(|v| v.into_iter().map(|v| v.1).collect())
}

/// The options a query found, and the columns of each value.
type Rows = (Vec<(String, String)>, Vec<(String, Value)>);

/// SQL and other query sources: the columns `meta` names, `__text` and `__value`, or the first one.
async fn table_query(
    pool: &PgPool,
    org_id: i64,
    uid: &str,
    query: &str,
    meta: &Value,
    range: Range,
) -> Result<Rows, String> {
    let mut request = json!({ "rawSql": query, "format": "table",
                              "scenarioId": "variables-query", "stringInput": query });
    // Sources without a query language of their own take the fields of a query as JSON.
    if let Ok(Value::Object(own)) = serde_json::from_str(query)
        && let Some(request) = request.as_object_mut()
    {
        request.extend(own);
    }
    request["refId"] = json!("A");
    request["datasource"] = json!({ "uid": uid });
    let mut results = run_queries(pool, org_id, vec![request], range)
        .await
        .map_err(|e| e.to_string())?;
    let frames = results.remove("A").unwrap_or_else(|| Ok(Vec::new()))?;
    let Some(frame) = frames.first() else {
        return Ok(Rows::default());
    };
    let cell = |values: &Values, row: usize| match values {
        Values::Text(v) => v[row].clone(),
        Values::Number(v) => v[row].map(|n| n.to_string()),
        Values::Bool(v) => v[row].map(|b| b.to_string()),
        Values::Time(v) => v[row].map(|t| t.to_string()),
        Values::Json(_) | Values::Nested(_) => None,
    };
    let named = |chosen: &Value, usual: &str| {
        let chosen = chosen
            .as_str()
            .and_then(|name| frame.fields.iter().find(|f| f.name == name));
        chosen.or_else(|| frame.fields.iter().find(|f| f.name == usual))
    };
    let shown = named(&meta["textField"], "__text");
    let value = named(&meta["valueField"], "__value")
        .or(shown.filter(|_| meta["textField"].is_string()))
        .or_else(|| frame.fields.iter().find(|f| !matches!(f.values, Values::Time(_))));
    let Some(value) = value else {
        return Ok(Rows::default());
    };
    let shown = shown.unwrap_or(value);
    let (mut options, mut parts) = Rows::default();
    for row in 0..value.values.len() {
        let Some(own) = cell(&value.values, row) else {
            continue;
        };
        if parts.len() < MAX_OPTIONS {
            let columns = frame.fields.iter();
            let columns = columns.filter_map(|f| Some((f.name.clone(), Value::from(cell(&f.values, row)?))));
            parts.push((own.clone(), Value::Object(columns.collect())));
        }
        options.push((cell(&shown.values, row).unwrap_or_else(|| own.clone()), own));
    }
    Ok((options, parts))
}

/// A step that gives about `points` points over the range, at least ten seconds.
fn step(range: Range, points: i64) -> String {
    let secs = ((range.to - range.from) / 1000 / points.max(1)).max(10);
    match secs {
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The variable of ad hoc filters. Its `picked` are the filters as typed, the address's over the
/// stored ones.
fn filters(entry: &Value, name: String, chosen: &[(String, String)], source: Option<(&String, &String)>) -> Variable {
    let key = format!("var-{name}");
    let mut picked: Vec<String> = chosen.iter().filter(|c| c.0 == key).map(|c| c.1.clone()).collect();
    if picked.is_empty() {
        let stored = entry["filters"].as_array().into_iter().flatten();
        picked = stored
            .map(|f| format!("{}|{}|{}", text(&f["key"]), text(&f["operator"]), text(&f["value"])))
            .collect();
    }
    picked.retain(|typed| !typed.trim().is_empty());
    picked.truncate(MAX_OPTIONS);
    let (uid, error) = match source {
        Some((uid, kind)) if kind == "prometheus" || kind == "loki" => (uid.clone(), None),
        _ => (
            String::new(),
            Some("Filters work on Prometheus and Loki data sources".to_owned()),
        ),
    };
    let groups = entry["enableGroupBy"] == true;
    let refused = picked
        .iter()
        .find(|typed| adhoc::matcher(typed).is_none() && !(groups && adhoc::grouping(typed).is_some()));
    let shape = if groups {
        "label=value or by label"
    } else {
        "label=value"
    };
    let error = error.or_else(|| refused.map(|typed| format!("Not applied: {typed}. Write it as {shape}")));
    let label = text(&entry["label"]);
    Variable {
        label: if label.is_empty() { name.clone() } else { label },
        name,
        free: true,
        multi: true,
        switch: false,
        groups,
        hidden: entry["hide"].as_u64() == Some(2),
        options: Vec::new(),
        parts: Vec::new(),
        picked,
        all_value: None,
        filters: Some(uid),
        error,
    }
}

/// The choice of scopes, which every dashboard has once the org has scopes, and what it filters by.
fn scope(all: &[Scope], chosen: &[(String, String)]) -> Option<(Variable, Vec<String>)> {
    let asked = chosen.iter().filter(|(key, _)| key == "scopes" || key == "var-scopes");
    let picked = scopes::chosen(all, asked.map(|(_, uid)| uid.as_str()));
    let matchers = scopes::narrowing(all, &picked);
    let options = all.iter().map(|s| (s.name(), s.uid.clone(), picked.contains(&s.uid)));
    let variable = Variable {
        name: "scopes".into(),
        label: "Scopes".into(),
        free: false,
        multi: true,
        hidden: false,
        switch: false,
        groups: false,
        options: options.collect(),
        parts: Vec::new(),
        picked,
        all_value: None,
        filters: None,
        error: None,
    };
    (!all.is_empty()).then_some((variable, matchers))
}

/// Works out every variable of the dashboard. `chosen` holds the `var-<name>` address parameters.
/// Variables resolve in order, so a later one may use an earlier one in its query.
pub async fn resolve(
    pool: &PgPool,
    me: &Session,
    board: &Value,
    chosen: &[(String, String)],
    range: Range,
) -> Result<Variables, sqlx::Error> {
    let sources: Vec<(String, String, String, bool)> =
        // Only sources the viewer may query, else a variable would show what is behind a closed one.
        sqlx::query_as(
            "SELECT uid, kind, name, is_default FROM data_source
             WHERE org_id = $1 AND resource_level(org_id, 'datasources', id, $2, $3) >= 1 ORDER BY name",
        )
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_all(pool)
        .await?;
    let span = (range.to - range.from).max(1000);
    let interval = (span / 200).max(1000);
    let builtins = vec![
        ("__interval_ms", interval.to_string()),
        ("__interval", format!("{}s", interval / 1000)),
        ("__rate_interval", format!("{}s", (interval / 1000 + 15).max(60))),
        (
            "__rate_interval_ms",
            ((interval / 1000 + 15).max(60) * 1000).to_string(),
        ),
        (
            "__namespace",
            match me.org_id {
                1 => "default".to_owned(),
                org => format!("org-{org}"),
            },
        ),
        ("__range_ms", span.to_string()),
        ("__range_s", (span / 1000).to_string()),
        ("__range", format!("{}s", span / 1000)),
        ("__from", range.from.to_string()),
        ("__to", range.to.to_string()),
        ("__url_time_range", format!("from={}&to={}", range.from, range.to)),
    ];
    let org: String = sqlx::query_scalar("SELECT name FROM org WHERE id = $1")
        .bind(me.org_id)
        .fetch_optional(pool)
        .await?
        .unwrap_or_default();
    let mut builtins = builtins;
    builtins.extend([
        ("__user", me.email.clone()),
        ("__user.login", me.email.clone()),
        ("__user.email", me.email.clone()),
        ("__user.id", me.account_id.to_string()),
        ("__org", org.clone()),
        ("__org.name", org),
        ("__org.id", me.org_id.to_string()),
        ("__dashboard", text(&board["title"])),
        ("__dashboard.name", text(&board["title"])),
        ("__dashboard.uid", text(&board["uid"])),
        (
            "__timezone",
            Some(text(&board["timezone"]))
                .filter(|zone| !zone.is_empty())
                .unwrap_or_else(|| "browser".into()),
        ),
    ]);
    let mut vars = Variables {
        list: Vec::new(),
        builtins,
        sources: sources.iter().map(|s| (s.0.clone(), s.1.clone())).collect(),
        default_source: sources.iter().find(|s| s.3).map(|s| s.0.clone()).unwrap_or_default(),
        scoped: Vec::new(),
    };
    // Shared variables marked for every dashboard of their folder, or of the org at the top level.
    let global: Vec<Value> = sqlx::query_scalar(
        "SELECT e.model FROM library_element e
         WHERE e.org_id = $1 AND e.kind = 2 AND e.model ->> 'global' = 'true'
             AND (e.folder_id IS NULL OR e.folder_id =
                  (SELECT folder_id FROM dashboard WHERE org_id = $1 AND uid = $2))
             AND access_level(NULL, e.folder_id, $3, $4) > 0
         ORDER BY e.folder_id IS NOT NULL, e.name",
    )
    .bind(me.org_id)
    .bind(board["uid"].as_str())
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    let own: Vec<&Value> = board["templating"]["list"].as_array().into_iter().flatten().collect();
    // Global ones come first, so the dashboard's own may use them. A same name of its own wins,
    // and the nearer folder wins over the top level.
    let taken = |name: &Value| own.iter().any(|entry| entry["name"] == *name);
    let mut entries: Vec<&Value> = Vec::new();
    for entry in global.iter().rev().filter(|entry| !taken(&entry["name"])) {
        if !entries.iter().any(|known| known["name"] == entry["name"]) {
            entries.insert(0, entry);
        }
    }
    entries.extend(own.iter().copied());
    for entry in entries.into_iter().take(MAX_VARIABLES) {
        let name = text(&entry["name"]);
        let kind = entry["type"].as_str().unwrap_or("query");
        if name.is_empty() {
            continue;
        }
        if kind == "adhoc" {
            let uid = if entry["datasource"].is_object() {
                &entry["datasource"]["uid"]
            } else {
                &entry["datasource"]
            };
            let named = vars.fill_text(&text(uid));
            let source = sources
                .iter()
                .find(|s| s.0 == named || s.2 == named)
                .or_else(|| sources.iter().find(|s| s.3 && (named.is_empty() || named == "default")));
            vars.list
                .push(filters(entry, name, chosen, source.map(|s| (&s.0, &s.1))));
            continue;
        }
        let mut query = entry["query"]
            .as_str()
            .or_else(|| entry["query"]["query"].as_str())
            .or_else(|| entry["query"]["rawSql"].as_str())
            .unwrap_or_default();
        // Without a list of its own, a group by variable offers the labels of its data source.
        let groups = kind == "groupby";
        if groups && query.is_empty() {
            query = "label_names()";
        }
        let mut error = None;
        let mut parts = Vec::new();
        let mut options = match kind {
            // Written as `[{"text": .., "value": ..}]` instead of the comma separated list.
            "custom" if entry["valuesFormat"] == "json" => {
                let list: Value = serde_json::from_str(query).unwrap_or_default();
                let entries = list.as_array().into_iter().flatten().take(MAX_OPTIONS);
                parts = entries.map(|entry| (text(&entry["value"]), entry.clone())).collect();
                pairs(&list)
            }
            "custom" => custom(query),
            "constant" => vec![(query.to_owned(), query.to_owned())],
            "interval" => {
                let mut list = custom(query);
                if entry["auto"].as_bool().unwrap_or_default() {
                    let points = entry["auto_count"].as_i64().unwrap_or(30);
                    list.insert(0, ("auto".into(), step(range, points)));
                }
                list.retain(|(_, value)| duration(value).is_some());
                list
            }
            "datasource" => sources
                .iter()
                .filter(|s| s.1 == query)
                .map(|s| (s.2.clone(), s.0.clone()))
                .collect(),
            "textbox" => Vec::new(),
            "switch" => switch_values(entry, query),
            "groupby" if query != "label_names()" => custom(query),
            _ => {
                let named = vars.fill_text(&text(if entry["datasource"].is_object() {
                    &entry["datasource"]["uid"]
                } else {
                    &entry["datasource"]
                }));
                let source = sources
                    .iter()
                    .find(|s| s.0 == named || s.2 == named)
                    .or_else(|| sources.iter().find(|s| s.3 && (named.is_empty() || named == "default")));
                let found = match source {
                    None => Err("Its data source was not found".into()),
                    Some(s) if s.1 == "prometheus" || s.1 == "loki" => {
                        let query = vars.fill(query, Style::Raw);
                        label_query(pool, me.org_id, (&s.0, &s.1), &query, range)
                            .await
                            .map(|v| v.into_iter().map(|v| (v.clone(), v)).collect())
                    }
                    Some(s) => {
                        let style = Style::Sql { mysql: s.1 == "mysql" };
                        let query = vars.fill(query, style);
                        let found = table_query(pool, me.org_id, &s.0, &query, &entry["query"]["meta"], range).await;
                        found.map(|(options, columns)| {
                            parts = columns;
                            options
                        })
                    }
                };
                found
                    .and_then(|list| {
                        let pattern = entry["regex"].as_str().unwrap_or_default();
                        filtered(list, pattern, entry["regexApplyTo"] == "text")
                    })
                    .unwrap_or_else(|message| {
                        error = Some(message);
                        Vec::new()
                    })
            }
        };
        // Options written on the variable join what its query found.
        let fixed = pairs(&entry["staticOptions"]);
        let order = entry["staticOptionsOrder"].as_str().unwrap_or("before");
        if order == "sorted" {
            options.extend(fixed.iter().cloned());
        }
        options.dedup_by(|a, b| a.1 == b.1);
        options.truncate(MAX_OPTIONS);
        match entry["sort"].as_u64() {
            Some(1 | 5) => options.sort_by_key(|o| o.0.to_lowercase()),
            Some(2 | 6) => options.sort_by_key(|o| std::cmp::Reverse(o.0.to_lowercase())),
            Some(3) => options.sort_by_key(|o| o.0.parse::<i64>().unwrap_or(i64::MAX)),
            Some(4) => options.sort_by_key(|o| std::cmp::Reverse(o.0.parse::<i64>().unwrap_or(i64::MIN))),
            _ => {}
        }
        if order != "sorted" && !fixed.is_empty() {
            options.retain(|o| !fixed.iter().any(|f| f.1 == o.1));
            let at = if order == "after" { options.len() } else { 0 };
            options.splice(at..at, fixed);
        }

        let free = kind == "textbox";
        let switch = kind == "switch";
        let multi = !switch && entry["multi"].as_bool().unwrap_or(groups);
        if entry["includeAll"].as_bool().unwrap_or_default() {
            options.insert(0, ("All".into(), ALL.into()));
        }
        // Only listed values are accepted, so an address cannot put arbitrary text into a query.
        // A dashboard may say its viewers type their own.
        let custom = entry["allowCustomValue"] == true;
        let allowed = |value: &String| free || custom || options.iter().any(|o| &o.1 == value);
        let from_address: Vec<String> = chosen
            .iter()
            .filter(|(key, _)| key.strip_prefix("var-") == Some(name.as_str()))
            .map(|(_, value)| value.clone())
            .filter(allowed)
            .collect();
        let stored = match &entry["current"]["value"] {
            Value::Array(list) => list.iter().map(text).collect(),
            Value::Null => Vec::new(),
            value => vec![text(value)],
        };
        let stored: Vec<String> = stored.into_iter().filter(allowed).collect();
        let mut picked = if !from_address.is_empty() { from_address } else { stored };
        if picked.is_empty() {
            // A switch starts off.
            let start = if switch { options.last() } else { options.first() };
            picked = match start {
                Some(first) => vec![first.1.clone()],
                None if free => vec![query.to_owned()],
                // Grouping by nothing is a fair start.
                None if groups => Vec::new(),
                // The query failed, the saved choice is better than nothing.
                None => vec![text(&entry["current"]["value"])],
            };
        }
        if !multi {
            picked.truncate(1);
        }
        let label = text(&entry["label"]);
        vars.list.push(Variable {
            label: if label.is_empty() { name.clone() } else { label },
            name,
            free,
            multi,
            switch,
            groups,
            hidden: kind == "constant" || entry["hide"].as_u64() == Some(2),
            options: options
                .into_iter()
                .map(|(text, value)| {
                    let on = picked.contains(&value);
                    (text, value, on)
                })
                .collect(),
            parts,
            picked,
            all_value: entry["allValue"].as_str().filter(|v| !v.is_empty()).map(str::to_owned),
            filters: None,
            error,
        });
    }
    if let Some((scope, matchers)) = scope(&scopes::list(pool, me.org_id).await?, chosen)
        && !vars.list.iter().any(|v| v.name == scope.name)
    {
        vars.list.insert(0, scope);
        vars.scoped = matchers;
    }
    Ok(vars)
}

/// `{a,b}` for several values, the value itself for one.
fn braced(values: &[&str]) -> String {
    match values.len() {
        0 | 1 => values.concat(),
        _ => format!("{{{}}}", values.join(",")),
    }
}

/// As a browser encodes a whole address: the marks that shape one stay.
fn uri(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            _ if b.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&b) => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A backslash before every mark a Lucene query reads as its own.
fn lucene(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if r#"+-=&|><!(){}[]^"~*?:\/"#.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Milliseconds written as `iso`, `seconds` or a date pattern.
fn dated(millis: &str, pattern: &str) -> Option<String> {
    let when = chrono::DateTime::from_timestamp_millis(millis.parse().ok()?)?;
    if pattern == "seconds" {
        return Some(when.timestamp().to_string());
    }
    let pattern = match pattern {
        "" | "iso" => "%Y-%m-%dT%H:%M:%S%.3fZ".to_owned(),
        other => units::pattern(other),
    };
    let mut out = String::new();
    std::fmt::Write::write_fmt(&mut out, format_args!("{}", when.format(&pattern))).ok()?;
    Some(out)
}

impl Variable {
    /// A built-in name with its one value, so that it takes the same formats.
    fn single(name: &str, value: &str) -> Self {
        Variable {
            name: name.to_owned(),
            label: String::new(),
            free: false,
            multi: false,
            hidden: true,
            switch: false,
            groups: false,
            options: Vec::new(),
            parts: Vec::new(),
            picked: vec![value.to_owned()],
            all_value: None,
            filters: None,
            error: None,
        }
    }

    /// The text of a free variable.
    pub fn value(&self) -> &str {
        self.picked.first().map(String::as_str).unwrap_or_default()
    }

    /// The picked values, every listed one when All is picked.
    fn values(&self) -> Vec<&str> {
        if self.picked.iter().any(|v| v == ALL) {
            let listed = self.options.iter().filter(|o| o.1 != ALL);
            return listed.map(|o| o.1.as_str()).collect();
        }
        self.picked.iter().map(String::as_str).collect()
    }

    /// The value at a position, `${v.0}`, or a property of each value, `${v.region}`. `None` when
    /// there is no such thing.
    fn part(&self, path: &str) -> Option<Self> {
        let values = self.values();
        let found: Vec<String> = match path.parse::<usize>() {
            Ok(at) => values.get(at).map(|v| (*v).to_owned()).into_iter().collect(),
            Err(_) => values
                .iter()
                .filter_map(|value| self.parts.iter().find(|part| part.0 == *value))
                .map(|(_, own)| match &own[path] {
                    // A property inside another one.
                    Value::Null => text(path.split('.').fold(own, |own, key| &own[key])),
                    found => text(found),
                })
                .filter(|found| !found.is_empty())
                .collect(),
        };
        (!found.is_empty()).then(|| Self {
            multi: self.multi && found.len() > 1,
            picked: found,
            ..Self::single(&self.name, "")
        })
    }

    fn written(&self, asked: &str, style: Style) -> String {
        let (format, argument) = asked.split_once(':').unwrap_or((asked, ""));
        let all = self.picked.iter().any(|v| v == ALL);
        if all && let Some(value) = &self.all_value {
            return value.clone();
        }
        let values = self.values();
        let shown = || {
            let texts = self.options.iter().filter(|o| o.2).map(|o| o.0.as_str());
            let texts: Vec<&str> = texts.collect();
            if texts.is_empty() {
                values.join(" + ")
            } else {
                texts.join(" + ")
            }
        };
        let several = self.multi || all;
        let quoted = |mysql: bool| {
            let escape = |v: &&str| {
                let v = if mysql {
                    v.replace('\\', "\\\\")
                } else {
                    (*v).to_owned()
                };
                v.replace('\'', "''")
            };
            values.iter().map(escape).collect::<Vec<_>>()
        };
        let pattern = || {
            let escaped: Vec<String> = values.iter().map(|v| regex::escape(v)).collect();
            if several && escaped.len() > 1 {
                format!("({})", escaped.join("|"))
            } else {
                escaped.concat()
            }
        };
        match (format, style) {
            ("text", _) | ("", Style::Text) => shown(),
            ("raw" | "csv", _) => values.join(","),
            ("pipe", _) => values.join("|"),
            ("regex", _) => pattern(),
            ("singlequote", _) => quoted(false)
                .iter()
                .map(|v| format!("'{v}'"))
                .collect::<Vec<_>>()
                .join(","),
            ("sqlstring", _) => quoted(matches!(style, Style::Sql { mysql: true }))
                .iter()
                .map(|v| format!("'{v}'"))
                .collect::<Vec<_>>()
                .join(","),
            ("doublequote", _) => values
                .iter()
                .map(|v| format!("\"{}\"", v.replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(","),
            ("", _) if self.groups => values.join(","),
            ("json", _) => json!(values).to_string(),
            ("percentencode", _) => percent(&values.join(",")),
            ("uriencode", _) => uri(&braced(&values)),
            ("glob", _) => braced(&values),
            ("lucene", _) if several => {
                let terms: Vec<String> = values.iter().map(|v| format!("\"{}\"", lucene(v))).collect();
                format!("({})", terms.join(" OR "))
            }
            ("lucene", _) => values.iter().map(|v| lucene(v)).collect(),
            // The first value bare, every further one behind the name again.
            ("distributed", _) => values.join(&format!(",{}=", self.name)),
            ("queryparam", _) => values
                .iter()
                .map(|v| format!("var-{}={}", percent(&self.name), percent(v)))
                .collect::<Vec<_>>()
                .join("&"),
            // `customqueryparam:name:prefix`, both optional.
            ("customqueryparam", _) => {
                let (name, prefix) = argument.split_once(':').unwrap_or((argument, ""));
                let name = if name.is_empty() { &self.name } else { name };
                values
                    .iter()
                    .map(|v| format!("{}={prefix}{}", percent(name), percent(v)))
                    .collect::<Vec<_>>()
                    .join("&")
            }
            (_, Style::Sql { mysql }) if several => quoted(mysql)
                .iter()
                .map(|v| format!("'{v}'"))
                .collect::<Vec<_>>()
                .join(","),
            (_, Style::Sql { mysql }) => quoted(mysql).concat(),
            (_, Style::Pattern) if several => pattern(),
            _ if several && values.len() > 1 => format!("{{{}}}", values.join(",")),
            _ => values.concat(),
        }
    }
}

impl Variables {
    /// The values picked for `name`, and whether "All" is one of the picks.
    pub fn picked(&self, name: &str) -> Option<(Vec<&str>, bool)> {
        let variable = self.list.iter().find(|v| v.name == name)?;
        let all = variable.picked.iter().any(|v| v == ALL);
        let values = if all {
            let options = variable.options.iter().filter(|o| o.1 != ALL);
            options.map(|o| o.1.as_str()).collect()
        } else {
            variable.picked.iter().map(String::as_str).collect()
        };
        Some((values, all))
    }

    /// One copy of the variables for each picked value of `name`, at most `limit` of them, for
    /// repeated panels and rows.
    pub fn each(&self, name: &str, limit: usize) -> Vec<Self> {
        let Some(at) = self.list.iter().position(|v| v.name == name) else {
            return Vec::new();
        };
        let variable = &self.list[at];
        let all = variable.picked.iter().any(|v| v == ALL);
        let values = variable.options.iter().filter(|o| o.1 != ALL && (all || o.2));
        values
            .take(limit)
            .map(|(_, value, _)| {
                let mut copy = self.clone();
                let variable = &mut copy.list[at];
                variable.picked = vec![value.clone()];
                variable.options.iter_mut().for_each(|o| o.2 = o.1 == *value);
                copy
            })
            .collect()
    }

    fn fill(&self, template: &str, style: Style) -> String {
        REFERENCE
            .replace_all(template, |found: &Captures| {
                let group = |i: usize| found.get(i).map(|m| m.as_str());
                let name = group(1).or(group(3)).or(group(5)).unwrap_or_default();
                let format = group(2).or(group(4)).unwrap_or_default();
                if let Some(variable) = self.list.iter().find(|v| v.name == name) {
                    return variable.written(format, style);
                }
                if let Some((of, path)) = name.split_once('.')
                    && let Some(variable) = self.list.iter().find(|v| v.name == of)
                {
                    let part = variable.part(path);
                    return part.map_or_else(|| found[0].to_owned(), |part| part.written(format, style));
                }
                // The step an interval variable picks on its own.
                if let Some(step) = name.strip_prefix("__auto_interval_").and_then(|of| self.automatic(of)) {
                    return step.to_owned();
                }
                match self.builtins.iter().find(|b| b.0 == name) {
                    // A moment written as a date, `${__from:date:YYYY-MM}`.
                    Some(builtin) if format == "date" || format.starts_with("date:") => {
                        let pattern = format.strip_prefix("date:").unwrap_or("iso");
                        dated(&builtin.1, pattern).unwrap_or_else(|| builtin.1.clone())
                    }
                    // Names and titles are escaped for their place like the value of a variable.
                    Some(builtin) => Variable::single(builtin.0, &builtin.1).written(format, style),
                    // Not ours, such as a data source macro.
                    None => found[0].to_owned(),
                }
            })
            .into_owned()
    }

    fn automatic(&self, name: &str) -> Option<&str> {
        let variable = self.list.iter().find(|v| v.name == name)?;
        variable.options.iter().find(|o| o.0 == "auto").map(|o| o.1.as_str())
    }

    fn fill_text(&self, template: &str) -> String {
        self.fill(template, Style::Raw)
    }

    fn walk(&self, value: &mut Value, style: Style) {
        match value {
            Value::String(s) if s.contains('$') || s.contains("[[") => *s = self.fill(s, style),
            Value::Array(items) => items.iter_mut().for_each(|item| self.walk(item, style)),
            Value::Object(map) => map.values_mut().for_each(|item| self.walk(item, style)),
            _ => {}
        }
    }

    /// Writes the ad hoc filters of the query's data source into it. A query naming no source
    /// reads the default one.
    fn filter(&self, uid: &str, target: &mut Value) {
        let Some(expr) = target["expr"].as_str() else {
            return;
        };
        let kind = |uid: &str| self.sources.iter().find(|s| s.0 == uid).map(|s| s.1.as_str());
        let uid = if uid.is_empty() {
            self.default_source.as_str()
        } else {
            uid
        };
        let own = || self.list.iter().filter(|v| v.filters.as_deref() == Some(uid));
        let matchers: Vec<String> = own()
            .flat_map(|v| v.picked.iter().filter_map(|typed| adhoc::matcher(typed)))
            .chain(self.scoped.iter().cloned())
            .collect();
        let labels: Vec<String> = own()
            .filter(|v| v.groups)
            .flat_map(|v| v.picked.iter().filter_map(|typed| adhoc::grouping(typed)))
            .collect();
        if !matches!(kind(uid), Some("prometheus" | "loki")) {
            return;
        }
        let mut written = expr.to_owned();
        if !matchers.is_empty() {
            written = adhoc::matched(&written, &matchers.join(","), kind(uid) == Some("loki"));
        }
        if !labels.is_empty() {
            written = adhoc::grouped(&written, &labels);
        }
        target["expr"] = Value::String(written);
    }

    /// One line for each ad hoc filter that changes none of the panel's queries: they read another
    /// data source, or are not written in a language with label selectors.
    pub fn not_applied(&self, panel: &Value) -> Vec<String> {
        let targets: Vec<&Value> = panel["targets"].as_array().into_iter().flatten().collect();
        if targets.is_empty() {
            return Vec::new();
        }
        let reaches = |uid: &str| {
            targets.iter().any(|target| {
                let own = &target["datasource"];
                let source = if own.is_null() { &panel["datasource"] } else { own };
                let named = source.as_str().or_else(|| source["uid"].as_str()).unwrap_or_default();
                let named = if named.is_empty() { &self.default_source } else { named };
                target["expr"].is_string() && named == uid
            })
        };
        self.list
            .iter()
            .filter(|v| v.filters.as_deref().is_some_and(|uid| !uid.is_empty() && !reaches(uid)))
            .flat_map(|v| v.picked.iter().map(|typed| (typed, v.groups)))
            .filter(|(typed, groups)| adhoc::matcher(typed).is_some() || *groups && adhoc::grouping(typed).is_some())
            .map(|(typed, _)| format!("Filter {typed} does not apply to this panel"))
            .collect()
    }

    /// The ad hoc filter variable that changes a query of the panel, if there is one, and whether
    /// it splits by labels too.
    pub fn narrowing(&self, panel: &Value) -> Option<(&str, bool)> {
        let targets = panel["targets"].as_array()?;
        targets
            .iter()
            .filter(|target| target["expr"].is_string())
            .find_map(|target| {
                let own = &target["datasource"];
                let source = if own.is_null() { &panel["datasource"] } else { own };
                let named = source.as_str().or_else(|| source["uid"].as_str()).unwrap_or_default();
                let named = if named.is_empty() { &self.default_source } else { named };
                let found = self.list.iter().find(|v| v.filters.as_deref() == Some(named));
                found.map(|v| (v.name.as_str(), v.groups))
            })
    }

    /// The panel as it is to be drawn: every reference replaced, in the way its place needs.
    pub fn apply(&self, panel: &Value) -> Value {
        let mut panel = panel.clone();
        let Some(map) = panel.as_object_mut() else {
            return panel;
        };
        if let Some(source) = map.get_mut("datasource") {
            self.walk(source, Style::Raw);
        }
        let inherited = map.get("datasource").cloned().unwrap_or_default();
        for (key, value) in map.iter_mut() {
            match key.as_str() {
                "datasource" => {}
                "targets" => {
                    for target in value.as_array_mut().into_iter().flatten() {
                        if let Some(source) = target.get_mut("datasource") {
                            self.walk(source, Style::Raw);
                        }
                        let source = if target["datasource"].is_null() {
                            &inherited
                        } else {
                            &target["datasource"]
                        };
                        let uid = source.as_str().or_else(|| source["uid"].as_str()).unwrap_or_default();
                        let uid = uid.to_owned();
                        let style = match self.sources.iter().find(|s| s.0 == uid).map(|s| s.1.as_str()) {
                            Some("prometheus" | "loki") => Style::Pattern,
                            Some("mysql") => Style::Sql { mysql: true },
                            Some("postgres" | "grafana-postgresql-datasource") => Style::Sql { mysql: false },
                            _ => Style::Raw,
                        };
                        self.walk(target, style);
                        self.filter(&uid, target);
                    }
                }
                _ => self.walk(value, Style::Text),
            }
        }
        if let Some(fields) = map.get_mut("fieldConfig") {
            numbers(fields);
        }
        panel
    }

    pub fn title(&self, template: &str) -> String {
        self.fill(template, Style::Text)
    }
}

/// A variable leaves text behind, the options that take a number are read as one again.
fn numbers(fields: &mut Value) {
    fn number(value: &mut Value) {
        if let Some(read) = value.as_str().and_then(|s| s.trim().parse::<serde_json::Number>().ok()) {
            *value = Value::Number(read);
        }
    }
    fn steps(thresholds: &mut Value) {
        for step in thresholds
            .get_mut("steps")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            // `valueExpr` names a variable; the written value stays when it gives no number.
            let named = step["valueExpr"]
                .as_str()
                .and_then(|s| s.trim().parse::<serde_json::Number>().ok());
            if let Some(named) = named {
                step["value"] = Value::Number(named);
            }
            step.get_mut("value").map(number);
        }
    }
    if let Some(defaults) = fields.get_mut("defaults") {
        for key in ["min", "max", "decimals"] {
            defaults.get_mut(key).map(number);
        }
        defaults.get_mut("thresholds").map(steps);
    }
    let overrides = fields.get_mut("overrides").and_then(Value::as_array_mut);
    for one in overrides.into_iter().flatten() {
        for property in one
            .get_mut("properties")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let id = property["id"].as_str().unwrap_or_default().to_owned();
            match (id.as_str(), property.get_mut("value")) {
                ("min" | "max" | "decimals", Some(value)) => number(value),
                ("thresholds", Some(value)) => steps(value),
                _ => {}
            }
        }
    }
}

/// Whether any text inside names the variable.
fn names(value: &Value, name: &str) -> bool {
    match value {
        Value::String(text) => REFERENCE.captures_iter(text).any(|found| {
            let written = [1, 3, 5].into_iter().find_map(|at| found.get(at));
            written.is_some_and(|w| w.as_str().split('.').next() == Some(name))
        }),
        Value::Array(list) => list.iter().any(|one| names(one, name)),
        Value::Object(map) => map.values().any(|one| names(one, name)),
        _ => false,
    }
}

/// Where a dashboard uses a variable: the titles of its panels and rows, and the names of its other
/// variables, annotations and links.
pub(super) fn used_in(board: &Value, name: &str) -> Vec<String> {
    let listed = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let mut places = Vec::new();
    for panel in listed(&board["panels"]) {
        // A row holds its folded panels, which are places of their own.
        let inside = listed(&panel["panels"]);
        let mut own = panel;
        if let Some(map) = own.as_object_mut() {
            map.remove("panels");
        }
        places.extend(std::iter::once(own).chain(inside));
    }
    for list in ["/templating/list", "/annotations/list", "/links"] {
        let entries = board.pointer(list).map(listed).unwrap_or_default();
        places.extend(entries.into_iter().filter(|entry| entry["name"] != name));
    }
    let uses = |place: &Value| place["repeat"] == name || names(place, name);
    let titled = |place: Value| {
        let title = place["title"].as_str().or(place["name"].as_str());
        title.filter(|t| !t.is_empty()).unwrap_or("(no name)").to_owned()
    };
    places.into_iter().filter(uses).map(titled).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(multi: bool, picked: &[&str]) -> Variables {
        let options = ["a.b", "o'k", ALL]
            .iter()
            .map(|v| ((*v).to_owned(), (*v).to_owned(), picked.contains(v)))
            .collect();
        Variables {
            list: vec![Variable {
                name: "h".into(),
                label: "h".into(),
                free: false,
                multi,
                hidden: false,
                switch: false,
                groups: false,
                options,
                parts: vec![("a.b".into(), json!({ "region": "eu", "of": { "team": "ops" } }))],
                picked: picked.iter().map(|v| (*v).to_owned()).collect(),
                all_value: None,
                filters: None,
                error: None,
            }],
            builtins: vec![("__range", "60s".into())],
            sources: Vec::new(),
            default_source: String::new(),
            scoped: Vec::new(),
        }
    }

    #[test]
    fn values_are_written_the_way_their_place_needs() {
        let sql = Style::Sql { mysql: false };
        let vars = one(false, &["o'k"]);
        assert_eq!(vars.fill("x='$h'", sql), "x='o''k'");
        assert_eq!(
            vars.fill("${h} [[h]] ${h:csv} $__range $other", Style::Raw),
            "o'k o'k o'k 60s $other"
        );
        let vars = one(true, &["a.b", "o'k"]);
        assert_eq!(vars.fill("$h", sql), "'a.b','o''k'");
        assert_eq!(vars.fill("$h", Style::Pattern), r"(a\.b|o'k)");
        assert_eq!(vars.fill("$h", Style::Raw), "{a.b,o'k}");
        assert_eq!(vars.title("on $h"), "on a.b + o'k");
        assert_eq!(one(true, &[ALL]).fill("$h", Style::Pattern), r"(a\.b|o'k)");
    }

    #[test]
    fn every_format_of_the_list_writes_what_it_says() {
        let mut vars = one(true, &["a b", "c:d"]);
        vars.list[0].name = "s".into();
        vars.builtins = vec![("__from", "1798070400000".into()), ("__user.login", "o'hara".into())];
        let mut seen = 0;
        for line in include_str!("../../docs/parity/variable-formats.tsv").lines() {
            let columns: Vec<&str> = line.split('\t').collect();
            if line.starts_with('#') || columns[1] != "done" {
                continue;
            }
            assert_eq!(vars.fill(columns[2], Style::Raw), columns[3], "{line}");
            seen += 1;
        }
        assert!(seen > 20);
        let sql = Style::Sql { mysql: false };
        assert_eq!(vars.fill("'x' = ${__user.login:sqlstring}", sql), "'x' = 'o''hara'");
        assert_eq!(vars.fill("${__user.login}", sql), "o''hara");
    }

    #[test]
    fn written_options_and_the_filter_on_shown_text() {
        let list = json!([{ "text": "One", "value": 1 }, { "value": "two" }, { "text": "none" }]);
        let found = pairs(&list);
        assert_eq!(found, [("One".into(), "1".into()), ("two".into(), "two".into())]);
        let kept = filtered(found.clone(), "^O", true).unwrap();
        assert_eq!(kept, [("One".into(), "1".into())]);
        assert!(filtered(found, "^O", false).unwrap().is_empty());
        let named = |pattern: &str| filtered(vec![("web 1".into(), "web 1".into())], pattern, false).unwrap();
        let both = named(r"(?<value>\w+) (?<text>\d)");
        assert_eq!(both, [("1".into(), "web".into())]);
        assert_eq!(named(r"(?<text>\w+)"), [("web".into(), "web".into())]);
    }

    #[test]
    fn the_places_that_use_a_variable_are_found() {
        let board = json!({
            "panels": [
                { "title": "Asks", "targets": [{ "expr": "up{job=\"$job\"}" }] },
                { "title": "Repeats", "repeat": "job" },
                { "title": "Other", "description": "$jobs" },
                { "type": "row", "title": "Folded", "panels": [{ "title": "Inside ${job.0}" }] },
            ],
            "templating": { "list": [{ "name": "job", "query": "a,b" }, { "name": "pod", "query": "pods([[job]])" }] },
        });
        assert_eq!(used_in(&board, "job"), ["Asks", "Repeats", "Inside ${job.0}", "pod"]);
        assert!(used_in(&board, "pod").is_empty());
    }

    #[test]
    fn a_value_is_read_by_its_place_and_its_properties() {
        let vars = one(true, &["a.b", "o'k"]);
        for (written, expected) in [
            ("${h.0}", "a.b"),
            ("${h.1:raw}", "o'k"),
            ("${h.region}", "eu"),
            ("${h.of.team:doublequote}", "\"ops\""),
            ("${h.7} ${h.none}", "${h.7} ${h.none}"),
        ] {
            assert_eq!(vars.fill(written, Style::Raw), expected);
        }
    }

    #[test]
    fn the_automatic_step_and_a_threshold_from_a_variable() {
        let mut vars = one(false, &["80"]);
        vars.list[0].name = "limit".into();
        vars.list[0].options = vec![("auto".into(), "2m".into(), false)];
        assert_eq!(vars.fill("$__auto_interval_limit", Style::Raw), "2m");
        let panel = json!({ "fieldConfig": { "defaults": { "thresholds": { "steps": [
            { "value": 1, "valueExpr": "$limit" }, { "value": 5, "valueExpr": "$nothing" }] } } } });
        let steps = &vars.apply(&panel)["fieldConfig"]["defaults"]["thresholds"]["steps"];
        assert_eq!(
            (steps[0]["value"].as_i64(), steps[1]["value"].as_i64()),
            (Some(80), Some(5))
        );
    }

    #[test]
    fn a_variable_in_a_numeric_option_is_read_as_a_number() {
        let vars = one(false, &["5"]);
        let panel = vars.apply(&json!({ "fieldConfig": {
            "defaults": { "min": "$h", "decimals": "${h}", "unit": "$h",
                "thresholds": { "steps": [{ "value": null }, { "value": "$h" }] } },
            "overrides": [{ "properties": [{ "id": "max", "value": "$h" }] }] } }));
        let defaults = &panel["fieldConfig"]["defaults"];
        assert_eq!(defaults["min"], json!(5));
        assert_eq!(defaults["decimals"], json!(5));
        assert_eq!(defaults["unit"], json!("5"));
        assert_eq!(defaults["thresholds"]["steps"][1]["value"], json!(5));
        assert_eq!(panel["fieldConfig"]["overrides"][0]["properties"][0]["value"], json!(5));
    }

    #[test]
    fn ad_hoc_filters_change_the_queries_of_their_source() {
        let entry = json!({ "filters": [{ "key": "job", "operator": "=", "value": "old" }] });
        let (uid, kind) = ("p".to_owned(), "prometheus".to_owned());
        let chosen = [
            ("var-f".to_owned(), "env=dev".to_owned()),
            ("var-f".to_owned(), String::new()),
        ];
        let mut vars = one(false, &["a.b"]);
        vars.sources = vec![(uid.clone(), kind.clone())];
        vars.default_source = uid.clone();
        for (chosen, expected) in [
            (&chosen[..], r#"up{env="dev"}"#),
            (&[], r#"up{job="old"}"#),
            (&chosen[1..], "up"),
        ] {
            vars.list = vec![filters(&entry, "f".into(), chosen, Some((&uid, &kind)))];
            let panel = vars.apply(&json!({ "targets": [{ "expr": "up" }] }));
            assert_eq!(panel["targets"][0]["expr"], expected);
        }
        vars.list = vec![filters(&entry, "f".into(), &[], Some((&uid, &kind)))];
        let other = json!({ "targets": [{ "datasource": { "uid": "other" }, "expr": "up" }] });
        assert_eq!(vars.apply(&other), other);
        // A scope reaches every source with labels, not only the one of a filter.
        vars.sources.push(("other".into(), "loki".into()));
        vars.scoped = vec![r#"env="prod""#.to_owned()];
        let logs = json!({ "targets": [{ "datasource": { "uid": "other" }, "expr": "{app=\"x\"}" }] });
        assert_eq!(vars.apply(&logs)["targets"][0]["expr"], r#"{app="x",env="prod"}"#);

        // Filters may split sums by a label when the dashboard says so.
        vars.scoped.clear();
        let sum = json!({ "targets": [{ "expr": "sum(up)" }] });
        for (allowed, expected) in [(true, "sum(up) by (job)"), (false, "sum(up)")] {
            let entry = json!({ "enableGroupBy": allowed,
                "filters": [{ "key": "job", "operator": "groupBy", "value": "" }] });
            vars.list = vec![filters(&entry, "f".into(), &[], Some((&uid, &kind)))];
            assert_eq!(vars.apply(&sum)["targets"][0]["expr"], expected);
            assert_eq!(vars.list[0].error.is_none(), allowed);
        }
    }

    #[test]
    fn a_repeat_copies_no_more_than_asked() {
        assert_eq!(one(true, &[ALL]).each("h", 1).len(), 1);
        assert_eq!(one(true, &[ALL]).each("h", 9).len(), 2);
    }

    #[test]
    fn custom_lists_and_filters_parse() {
        let pairs = custom(r"a, Two : 2 ,x\,y,");
        let values: Vec<&str> = pairs.iter().map(|p| p.1.as_str()).collect();
        assert_eq!(values, ["a", "2", "x,y"]);
        assert_eq!(pairs[1].0, "Two");
        let kept = filtered(custom("web-1,web-2,db-1"), "/web-(\\d)/", false).unwrap();
        assert_eq!(kept.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["1", "2"]);
        assert!(filtered(custom("a"), "(", false).is_err());
    }
}
