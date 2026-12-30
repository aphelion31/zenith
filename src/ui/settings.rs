//! Dashboard settings: general, variables, annotations, links, JSON and versions.
//! Dependencies: dashboards::store (API handlers).
//! Main functions: router. Side effects: Saves new versions of dashboards through the API.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    Base, Shell,
    dashboards::{Source, sources},
    open, page, problem, query_fields, variables,
};
use crate::{
    AppState,
    dashboards::{schema_v2, store},
    error::Error,
    session::Session,
};

const TABS: [(&str, &str); 6] = [
    ("general", "General"),
    ("variables", "Variables"),
    ("annotations", "Annotations"),
    ("links", "Links"),
    ("versions", "Versions"),
    ("json", "JSON"),
];
const MAX_ITEMS: usize = 100;
const MAX_SHOWN: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new().route("/dashboard/settings/{uid}", get(show).post(change))
}

/// How a setting is typed in and stored.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Long,
    Check,
    Choice,
    /// A choice stored as a number.
    Number,
    /// Words separated by commas, stored as a list.
    Words,
    /// Panel ids separated by commas, stored as a list of numbers.
    Ids,
    /// A data source by uid.
    Source,
    /// One `Shown : value` or bare value per line, stored as `{text, value}`.
    Pairs,
    /// One `from, to, name` per line, stored as `{from, to, display}`.
    Ranges,
}

struct Field {
    /// Dot path inside the object, also the form field name.
    path: &'static str,
    label: &'static str,
    kind: Kind,
    choices: Vec<(String, String)>,
    value: String,
}

fn field(path: &'static str, label: &'static str, kind: Kind) -> Field {
    Field {
        path,
        label,
        kind,
        choices: Vec::new(),
        value: String::new(),
    }
}

fn choice(path: &'static str, label: &'static str, kind: Kind, choices: &[(&str, &str)]) -> Field {
    let choices = choices.iter().map(|(v, l)| ((*v).into(), (*l).into())).collect();
    Field {
        choices,
        ..field(path, label, kind)
    }
}

/// Where the list of a tab lives, and the settings of one entry.
fn list_of(tab: &str) -> Option<(&'static str, Vec<Field>)> {
    use Kind::*;
    let found = match tab {
        "variables" => (
            "/templating/list",
            vec![
                field("name", "Name", Text),
                field("label", "Shown as", Text),
                choice(
                    "type",
                    "Type",
                    Choice,
                    &[
                        ("query", "Query"),
                        ("custom", "Custom list"),
                        ("textbox", "Free text"),
                        ("constant", "Constant"),
                        ("interval", "Time step"),
                        ("datasource", "Data source"),
                        ("adhoc", "Ad hoc filters"),
                        ("switch", "On or off"),
                        ("groupby", "Group by labels"),
                    ],
                ),
                field("query", "Query, list, value, on and off, or data source kind", Long),
                field("datasource", "Data source of a query", Source),
                field("regex", "Keep values matching", Text),
                choice(
                    "sort",
                    "Order",
                    Number,
                    &[
                        ("0", "As returned"),
                        ("1", "A to Z"),
                        ("2", "Z to A"),
                        ("3", "Numbers rising"),
                        ("4", "Numbers falling"),
                    ],
                ),
                field("multi", "Several values at once", Check),
                field("includeAll", "Offer All", Check),
                field("allValue", "Text All stands for", Text),
                field("allowCustomValue", "Accept values that are not listed", Check),
                field("staticOptions", "Extra options, one per line, Shown : value", Pairs),
                choice(
                    "staticOptionsOrder",
                    "Where the extra options go",
                    Choice,
                    &[("", "Before"), ("after", "After"), ("sorted", "Sorted together")],
                ),
                choice(
                    "regexApplyTo",
                    "Match the pattern against",
                    Choice,
                    &[("", "The value"), ("text", "The shown text")],
                ),
                choice(
                    "valuesFormat",
                    "A custom list is written as",
                    Choice,
                    &[("", "Values separated by commas"), ("json", "JSON")],
                ),
                field("auto", "Time step: offer an automatic one", Check),
                field(
                    "enableGroupBy",
                    "Ad hoc filters: let viewers split by a label too",
                    Check,
                ),
                choice(
                    "hide",
                    "On the dashboard",
                    Number,
                    &[("0", "Shown"), ("1", "Shown without name"), ("2", "Hidden")],
                ),
            ],
        ),
        "annotations" => (
            "/annotations/list",
            vec![
                field("name", "Name", Text),
                field("enable", "On when the dashboard opens", Check),
                field("hide", "Without a switch", Check),
                field("datasource", "Data source, empty for notes kept in Zenith", Source),
                choice(
                    "target.type",
                    "Which notes",
                    Choice,
                    &[("dashboard", "Of this dashboard"), ("tags", "With these tags")],
                ),
                field("target.tags", "Tags", Words),
                field("target.rawSql", "SQL", Long),
                field("target.expr", "Expression", Long),
                choice(
                    "iconColor",
                    "Colour",
                    Choice,
                    &[("", "Plain"), ("green", "Green"), ("orange", "Orange"), ("red", "Red")],
                ),
                field("filter.ids", "Only these panel ids", Ids),
                field("filter.exclude", "All panels except those", Check),
            ],
        ),
        "links" => (
            "/links",
            vec![
                field("title", "Title", Text),
                choice(
                    "type",
                    "Leads to",
                    Choice,
                    &[("link", "An address"), ("dashboards", "Dashboards with these tags")],
                ),
                field("url", "Address", Text),
                field("tags", "Tags", Words),
                field("tooltip", "Hint", Text),
                field("targetBlank", "Open in a new tab", Check),
                field("asDropdown", "Fold the list into a menu", Check),
                field("keepTime", "Keep the time range", Check),
                field("includeVars", "Keep the variables", Check),
            ],
        ),
        _ => return None,
    };
    Some(found)
}

fn general() -> Vec<Field> {
    use Kind::*;
    vec![
        field("title", "Title", Text),
        field("description", "Description", Long),
        field("tags", "Tags, separated by commas", Words),
        field("timezone", "Time zone, empty for the browser's", Text),
        field("time.from", "Time range from", Text),
        field("time.to", "Time range to", Text),
        choice(
            "refresh",
            "Refresh",
            Choice,
            &[
                ("", "Off"),
                ("auto", "Automatic"),
                ("10s", "10s"),
                ("30s", "30s"),
                ("1m", "1m"),
                ("5m", "5m"),
                ("15m", "15m"),
            ],
        ),
        field(
            "timepicker.refresh_intervals",
            "Refresh choices offered, such as 10s, 1m",
            Words,
        ),
        field("timepicker.hidden", "Hide the time controls", Check),
        field("timepicker.nowDelay", "End this long before now, such as 1m", Text),
        field(
            "timepicker.quick_ranges",
            "Time ranges offered, one per line: from, to, name",
            Ranges,
        ),
        field("liveNow", "Keep the time axis moving", Check),
        field("hideControlsInKiosk", "Hide the controls in kiosk mode", Check),
        choice(
            "weekStart",
            "Week starts on",
            Choice,
            &[("", "Monday"), ("saturday", "Saturday"), ("sunday", "Sunday")],
        ),
        choice(
            "fiscalYearStartMonth",
            "Fiscal year starts in",
            Number,
            &[
                ("0", "January"),
                ("1", "February"),
                ("2", "March"),
                ("3", "April"),
                ("4", "May"),
                ("5", "June"),
                ("6", "July"),
                ("7", "August"),
                ("8", "September"),
                ("9", "October"),
                ("10", "November"),
                ("11", "December"),
            ],
        ),
        choice(
            "graphTooltip",
            "Pointer on a chart",
            Number,
            &[
                ("0", "Marks that chart only"),
                ("1", "Marks the same moment on every chart"),
            ],
        ),
        choice(
            "layout.kind",
            "Panels are laid out",
            Choice,
            &[
                ("", "Where each one is placed"),
                ("AutoGridLayout", "As equal boxes that wrap"),
            ],
        ),
        choice(
            "preferences.layout.kind",
            "Default layout, used when none is chosen above",
            Choice,
            &[
                ("", "Where each one is placed"),
                ("AutoGridLayout", "As equal boxes that wrap"),
            ],
        ),
        field(
            "layout.spec.maxColumnCount",
            "Equal boxes: most side by side, 1 to 10",
            Number,
        ),
        choice(
            "layout.spec.columnWidthMode",
            "Equal boxes: narrowest width",
            Choice,
            &[("", "Standard"), ("narrow", "Narrow"), ("wide", "Wide")],
        ),
        choice(
            "layout.spec.rowHeightMode",
            "Equal boxes: height",
            Choice,
            &[("", "Standard"), ("short", "Short"), ("tall", "Tall")],
        ),
        field("editable", "Offer editing on the dashboard", Check),
    ]
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn at<'a>(item: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(item, |value, key| &value[key])
}

/// What the form shows for a stored value.
fn shown(kind: Kind, value: &Value) -> String {
    match (kind, value) {
        (Kind::Check, value) => (*value == true).to_string(),
        (Kind::Words | Kind::Ids, Value::Array(list)) => {
            let words: Vec<String> = list.iter().map(|v| shown(Kind::Text, v)).collect();
            words.join(", ")
        }
        (Kind::Pairs, Value::Array(list)) => {
            let lines: Vec<String> = list
                .iter()
                .map(|o| match (text(&o["text"]), shown(Kind::Text, &o["value"])) {
                    (name, value) if name.is_empty() || name == value => value,
                    (name, value) => format!("{name} : {value}"),
                })
                .collect();
            lines.join("\n")
        }
        (Kind::Ranges, Value::Array(list)) => {
            let lines: Vec<String> = list
                .iter()
                .map(|r| {
                    let parts = [text(&r["from"]), text(&r["to"]), text(&r["display"])];
                    parts.join(", ").trim_end_matches([',', ' ']).to_owned()
                })
                .collect();
            lines.join("\n")
        }
        (Kind::Source, Value::Object(source)) => source.get("uid").map(text).unwrap_or_default(),
        (_, Value::String(s)) => s.clone(),
        (_, Value::Number(n)) => n.to_string(),
        // Some query variables keep their query inside an object.
        (_, Value::Object(map)) => map.get("query").map(text).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Writes what changed. Settings the form left alone keep their stored shape.
fn apply(item: &mut Value, fields: &[Field], form: &HashMap<String, String>, sources: &[Source]) -> Result<(), Error> {
    for field in fields {
        let typed = match form.get(field.path) {
            Some(typed) => typed.trim().replace("\r\n", "\n"),
            None if field.kind == Kind::Check => "false".into(),
            None => continue,
        };
        let typed = if field.kind == Kind::Check && typed == "on" {
            "true".into()
        } else {
            typed
        };
        if typed == shown(field.kind, at(item, field.path)).trim() {
            continue;
        }
        let words = || typed.split(',').map(str::trim).filter(|w| !w.is_empty());
        let value = match field.kind {
            Kind::Check => json!(typed == "true"),
            Kind::Number => json!(typed.parse::<i64>().unwrap_or(0)),
            Kind::Words => json!(words().collect::<Vec<_>>()),
            Kind::Ids => json!(words().filter_map(|w| w.parse::<i64>().ok()).collect::<Vec<_>>()),
            Kind::Source if typed.is_empty() => Value::Null,
            Kind::Source => match sources.iter().find(|s| s.uid == typed && s.usable) {
                Some(source) => json!({ "uid": source.uid, "type": source.kind }),
                None => return Err(refused("You cannot query that data source")),
            },
            Kind::Text | Kind::Long | Kind::Choice => json!(typed),
            Kind::Pairs => typed
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| match line.split_once(" : ") {
                    Some((name, value)) => json!({ "text": name.trim(), "value": value.trim() }),
                    None => json!({ "text": line.trim(), "value": line.trim() }),
                })
                .collect(),
            Kind::Ranges => typed
                .lines()
                .filter_map(|line| {
                    let mut parts = line.splitn(3, ',').map(str::trim);
                    let (from, to) = (parts.next()?, parts.next()?);
                    let mut range = json!({ "from": from, "to": to });
                    if let Some(name) = parts.next() {
                        range["display"] = json!(name);
                    }
                    Some(range)
                })
                .collect(),
        };
        let mut place = &mut *item;
        for key in field.path.split('.') {
            if !place.is_object() {
                *place = Value::Object(Map::new());
            }
            place = &mut place[key];
        }
        *place = value;
    }
    Ok(())
}

struct Change {
    path: String,
    from: String,
    to: String,
}

struct Version {
    number: i64,
    by: String,
    message: String,
    when: String,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct Page {
    shell: Shell,
    uid: String,
    title: String,
    back: String,
    action: String,
    tabs: [(&'static str, &'static str); 6],
    tab: String,
    version: i64,
    /// The form of the general tab, or of the entry being edited.
    fields: Vec<Field>,
    /// The query boxes of the entry's data source.
    inputs: Vec<query_fields::Input>,
    /// Names of the entries of a list tab.
    items: Vec<String>,
    /// Which entry `fields` belongs to.
    item: Option<usize>,
    /// Where the shown variable is used.
    used: Option<Vec<String>>,
    adding: bool,
    versions: Vec<Version>,
    from: i64,
    changes: Vec<Change>,
    json: String,
    error: Option<String>,
}

async fn editor(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "dashboards").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

fn clip(value: &Value) -> String {
    let text = if value.is_null() {
        "(not set)".to_owned()
    } else {
        value.to_string()
    };
    match text.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    }
}

async fn render(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: String,
    params: HashMap<String, String>,
    // What was refused and why: the form is shown as typed, not as stored.
    refusal: Option<(Error, HashMap<String, String>)>,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let tab = params.get("tab").map_or("general", String::as_str);
    let tab = TABS.iter().find(|t| t.0 == tab).map_or("general", |t| t.0);
    let number = |name: &str| params.get(name).and_then(|v| v.parse::<i64>().ok());
    let data = async {
        let Json(found) = store::one(me.clone(), State(pool.clone()), Path(uid.clone())).await?;
        let board = &found["dashboard"];
        let version = board["version"].as_i64().unwrap_or_default();
        let mut view = Page {
            shell,
            title: text(&board["title"]),
            back: base.url(&format!("/d/{uid}")),
            action: base.url(&format!("/dashboard/settings/{uid}")),
            tabs: TABS,
            tab: tab.to_owned(),
            version,
            fields: Vec::new(),
            inputs: Vec::new(),
            items: Vec::new(),
            item: None,
            used: None,
            adding: params.get("item").is_some_and(|i| i == "new"),
            versions: Vec::new(),
            from: 0,
            changes: Vec::new(),
            json: String::new(),
            error: None,
            uid: uid.clone(),
        };
        let mut shown_item = None;
        if tab == "general" {
            view.fields = general();
            let mut item = board.clone();
            // Editing is offered unless the dashboard says otherwise.
            if item["editable"].is_null() {
                item["editable"] = json!(true);
            }
            shown_item = Some(item);
        } else if let Some((place, fields)) = list_of(tab) {
            let list = board.pointer(place).and_then(Value::as_array);
            let list = list.map(Vec::as_slice).unwrap_or_default();
            view.items = list
                .iter()
                .map(|item| {
                    let name = item["name"].as_str().or(item["title"].as_str());
                    name.filter(|n| !n.is_empty()).unwrap_or("(no name)").to_owned()
                })
                .collect();
            view.item = number("item").map(|i| i as usize).filter(|i| *i < list.len());
            if let Some(i) = view.item {
                shown_item = Some(list[i].clone());
                view.fields = fields;
                if tab == "variables" {
                    let name = list[i]["name"].as_str().unwrap_or_default();
                    view.used = Some(variables::used_in(board, name));
                }
            } else if view.adding {
                shown_item = Some(json!({ "enable": true }));
                view.fields = fields;
            }
        } else if tab == "json" {
            let shown = match params.get("schema").map(String::as_str) {
                Some("v1") => schema_v2::version_one(board),
                Some("v2") => schema_v2::version_two(board),
                _ => board.clone(),
            };
            view.json = serde_json::to_string_pretty(&shown).unwrap_or_default();
        } else {
            let wanted = serde_json::from_value(json!({ "limit": 1000 }))
                .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Bad version query"))?;
            let listed = store::list_versions(&pool, &me, &uid, wanted, false).await?;
            view.versions = listed["versions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| Version {
                    number: v["version"].as_i64().unwrap_or_default(),
                    by: text(&v["createdBy"]),
                    message: text(&v["message"]),
                    when: text(&v["created"])
                        .chars()
                        .take(16)
                        .collect::<String>()
                        .replace('T', " "),
                })
                .collect();
            if let Some(from) = number("from") {
                let path = Path((uid.clone(), from as i32, version as i32));
                let Json(found) = store::diff(me.clone(), State(pool.clone()), path).await?;
                view.from = from;
                view.changes = found["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| Change {
                        path: text(&c["path"]),
                        from: clip(&c["from"]),
                        to: clip(&c["to"]),
                    })
                    .collect();
            }
        }
        if let Some(item) = shown_item {
            let sources = sources(&pool, &me).await?;
            let (table, target) = query_of(tab, &item, &sources);
            if !table.is_empty() {
                view.inputs = query_fields::inputs(table, &target, "q.");
                view.fields.retain(|f| !QUERY_TEXT.contains(&f.path));
            }
            for field in &mut view.fields {
                field.value = shown(field.kind, at(&item, field.path));
                if field.kind == Kind::Source {
                    field.choices = std::iter::once((String::new(), "Default".to_owned()))
                        .chain(
                            sources
                                .iter()
                                // A stored source stays listed, so saving keeps it.
                                .filter(|s| s.usable || s.uid == field.value)
                                .map(|s| (s.uid.clone(), s.name.clone())),
                        )
                        .collect();
                }
                // A value the list does not know is offered as it is, so saving keeps it.
                if matches!(field.kind, Kind::Choice | Kind::Number | Kind::Source)
                    && !field.value.is_empty()
                    && !field.choices.iter().any(|c| c.0 == field.value)
                {
                    field.choices.push((field.value.clone(), field.value.clone()));
                }
            }
        }
        Ok::<_, Error>(view)
    };
    let mut view = match data.await {
        Ok(view) => view,
        Err(error) => return problem(base, error.status()),
    };
    let mut status = StatusCode::OK;
    if let Some((error, typed)) = refusal {
        status = error.status();
        view.error = Some(error.to_string());
        // Saving again after a clash is a choice made with the newer version named.
        if typed.get("version").and_then(|v| v.parse().ok()) != Some(view.version) {
            view.error = Some(format!(
                "{error}. Version {} was saved meanwhile, saving again replaces it.",
                view.version
            ));
        }
        for field in &mut view.fields {
            match typed.get(field.path) {
                Some(value) => field.value.clone_from(value),
                None if field.kind == Kind::Check => field.value = "false".into(),
                None => {}
            }
        }
        if let Some(json) = typed.get("json") {
            view.json.clone_from(json);
        }
    }
    page(status, &view)
}

async fn show(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    render(base, pool, me, uid, params, None).await
}

fn refused(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

/// The generic boxes that the boxes of a data source replace.
const QUERY_TEXT: [&str; 3] = ["target.rawSql", "target.expr", "query"];

/// The data source kind an annotation or a variable asks, empty when it names none.
fn asked_kind<'a>(item: &Value, sources: &'a [Source]) -> &'a str {
    let named = item["datasource"]["uid"].as_str().or(item["datasource"].as_str());
    let found = named.and_then(|uid| sources.iter().find(|s| s.uid == uid));
    found.map_or("", |s| s.kind.as_str())
}

/// The query boxes of an annotation or a variable, and what they show.
fn query_of(tab: &str, item: &Value, sources: &[Source]) -> (&'static [query_fields::Field], Value) {
    let kind = asked_kind(item, sources);
    match tab {
        "annotations" => (query_fields::fields(kind), item["target"].clone()),
        "variables" => (
            query_fields::variable_fields(kind),
            query_fields::variable_query(&item["query"]),
        ),
        _ => (&[], Value::Null),
    }
}

fn apply_query(tab: &str, item: &mut Value, form: &HashMap<String, String>, sources: &[Source]) {
    // Without any of the boxes on the form, the source was only just chosen.
    if !form.keys().any(|name| name.starts_with("q.")) {
        return;
    }
    let (table, mut target) = query_of(tab, item, sources);
    let before = target.clone();
    query_fields::apply(table, &mut target, form, "q.");
    if target == before {
        return;
    }
    let kind = asked_kind(item, sources);
    match tab {
        "annotations" => {
            query_fields::finish(kind, &mut target);
            item["target"] = target;
        }
        _ => item["query"] = query_fields::variable_text(kind, target),
    }
}

/// Applies one form to the dashboard. Returns the dashboard to save.
fn edited(mut board: Value, form: &HashMap<String, String>, sources: &[Source]) -> Result<Value, Error> {
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    let tab = field("tab");
    if tab == "general" {
        if field("title").trim().is_empty() {
            return Err(refused("A dashboard needs a title"));
        }
        // As shown: editing is offered unless the dashboard says otherwise.
        if board["editable"].is_null() {
            board["editable"] = json!(true);
        }
        apply(&mut board, &general(), form, sources)?;
        return Ok(board);
    }
    if tab == "json" {
        let typed: Value = serde_json::from_str(field("json")).map_err(|_| refused("That is not valid JSON"))?;
        // Version 1 and 2 files are taken out of their envelope first, so that the uid below holds.
        let mut typed = schema_v2::classic(typed);
        if !typed.is_object() {
            return Err(refused("A dashboard is a JSON object"));
        }
        // The address decides which dashboard this is, not the text.
        typed["uid"] = board["uid"].take();
        typed["id"] = board["id"].take();
        return Ok(typed);
    }
    let (place, fields) = list_of(tab).ok_or_else(|| refused("Unknown settings"))?;
    if board.pointer(place).and_then(Value::as_array).is_none() {
        let mut spot = &mut board;
        for key in place.split('/').skip(1) {
            if !spot.is_object() {
                *spot = json!({});
            }
            spot = &mut spot[key];
        }
        *spot = json!([]);
    }
    let Some(list) = board.pointer_mut(place).and_then(Value::as_array_mut) else {
        return Err(refused("That list cannot be changed"));
    };
    let index = field("item").parse::<usize>().ok().filter(|i| *i < list.len());
    match (field("action"), index) {
        ("delete", Some(i)) => {
            list.remove(i);
        }
        ("up", Some(i)) if i > 0 => list.swap(i, i - 1),
        ("down", Some(i)) if i + 1 < list.len() => list.swap(i, i + 1),
        ("save", index) => {
            if tab == "variables" {
                let name = field("name");
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(refused("A variable name takes letters, digits and _"));
                }
                let taken = list
                    .iter()
                    .enumerate()
                    .any(|(i, v)| Some(i) != index && v["name"] == name);
                if taken {
                    return Err(refused("Another variable has that name"));
                }
            }
            let i = match index {
                Some(i) => i,
                None if list.len() < MAX_ITEMS => {
                    list.push(json!({}));
                    list.len() - 1
                }
                None => return Err(refused("That is too many entries")),
            };
            apply(&mut list[i], &fields, form, sources)?;
            apply_query(tab, &mut list[i], form, sources);
        }
        _ => return Err(refused("Nothing to do")),
    }
    Ok(board)
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let tab = field("tab");
    let done = async {
        me.require_editor()?;
        let (who, state) = (me.clone(), State(pool.clone()));
        if tab == "versions" {
            let wanted = serde_json::from_value(json!({ "version": field("restore").parse::<i32>().ok() }))
                .map_err(|_| refused("Which version?"))?;
            let _ = store::restore(who, state, Path(uid.clone()), Json(wanted)).await?;
            return Ok(());
        }
        let Json(found) = store::one(who.clone(), state.clone(), Path(uid.clone())).await?;
        let sources = sources(&pool, &me).await?;
        let mut dashboard = edited(found["dashboard"].clone(), &form, &sources)?;
        // The version the form was filled from, so a newer save is not overwritten.
        dashboard["version"] = json!(field("version").parse::<i64>().ok());
        let save = store::Save {
            dashboard,
            folder_uid: Some(text(&found["meta"]["folderUid"])),
            folder_id: None,
            message: Some(field("message")),
            overwrite: false,
        };
        let _ = store::save(who, state, Json(save)).await?;
        Ok::<_, Error>(())
    };
    match done.await {
        Ok(()) => Redirect::to(&base.url(&format!("/dashboard/settings/{uid}?tab={}", tab_name(&tab)))).into_response(),
        Err(error) => {
            let mut params = HashMap::from([("tab".to_owned(), tab)]);
            if let Some(item) = form.get("item") {
                params.insert("item".into(), item.clone());
            }
            render(base, pool, Ok(me), uid, params, Some((error, form))).await
        }
    }
}

/// Only a known tab goes back into an address.
fn tab_name(tab: &str) -> &'static str {
    TABS.iter().find(|t| t.0 == tab).map_or("general", |t| t.0)
}

#[cfg(test)]
mod box_tests {
    use super::*;

    #[test]
    fn options_and_ranges_typed_as_lines_are_stored_as_lists() {
        let fields = [
            field("staticOptions", "", Kind::Pairs),
            field("timepicker.quick_ranges", "", Kind::Ranges),
        ];
        let form = HashMap::from([
            ("staticOptions".to_owned(), "One : 1\r\ntwo".to_owned()),
            ("timepicker.quick_ranges".to_owned(), "now-2d, now, Two days".to_owned()),
        ]);
        let mut item = json!({});
        apply(&mut item, &fields, &form, &[]).unwrap();
        assert_eq!(
            item["staticOptions"],
            json!([{ "text": "One", "value": "1" }, { "text": "two", "value": "two" }])
        );
        let ranges = json!([{ "from": "now-2d", "to": "now", "display": "Two days" }]);
        assert_eq!(item["timepicker"]["quick_ranges"], ranges);
        assert_eq!(shown(Kind::Pairs, &item["staticOptions"]), "One : 1\ntwo");
        assert_eq!(shown(Kind::Ranges, &ranges), "now-2d, now, Two days");
    }
}

#[cfg(test)]
mod tests;
