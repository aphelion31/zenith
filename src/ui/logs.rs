//! Logs without a query: pick a label, pick a value, read the lines and how many there were.
//! Dependencies: logs (settings), data (lookup), ui::explore and ui::dashboards (drawing).
//! Main functions: router. Side effects: Changes the settings of these pages through logs.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Base, Shell,
    dashboards::{PanelView, draw, encode, now_ms, quick_ranges, when, zone},
    explore::{Asked, Source, sources},
    matcher, open, page, problem,
};
use crate::{
    AppState,
    data::{lookup, query::Range},
    error::Error,
    logs::{self, Columns, Defaults, Label, Look, Pair},
    session::Session,
};

/// The label a service usually puts its name in, asked for when the org chose no other.
const FIRST_LABEL: &str = "service_name";
const SHOWN: usize = 500;
/// The stream label under which Loki keeps the line counts of each service.
const AGGREGATED: &str = "__aggregated_metric__";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/explore/logs", get(browse))
        .route("/explore/logs/settings", get(settings).post(change))
}

type Fields = HashMap<String, String>;
type Me = Result<Session, Error>;

/// What the address asks for.
#[derive(Clone, Default)]
struct Wanted {
    source: String,
    label: String,
    value: String,
    /// Another matcher as typed, such as level=error.
    filter: String,
    /// Text a value or a line holds.
    find: String,
    from: String,
    to: String,
}

impl Wanted {
    fn address(&self, base: &Base) -> String {
        let pairs = [
            ("source", &self.source),
            ("label", &self.label),
            ("value", &self.value),
            ("filter", &self.filter),
            ("find", &self.find),
            ("from", &self.from),
            ("to", &self.to),
        ];
        let query: Vec<String> = pairs
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| format!("{name}={}", encode(value)))
            .collect();
        base.url(&format!("/explore/logs?{}", query.join("&")))
    }

    /// The labels every line carries.
    fn picked(&self) -> Vec<(String, String)> {
        let mut picked = vec![(self.label.clone(), self.value.clone())];
        picked.extend(
            matcher::parse(&self.filter)
                .filter(|f| f.1 == "=")
                .map(|(label, _, value)| (label, value)),
        );
        picked
    }

    fn selector(&self) -> String {
        let mut matchers = matcher::written(&self.label, "=", &self.value);
        if let Some((label, operator, value)) = matcher::parse(&self.filter) {
            matchers = format!("{matchers},{}", matcher::written(&label, operator, &value));
        }
        let text = match self.find.as_str() {
            "" => String::new(),
            find => matcher::written("", " |= ", find),
        };
        format!("{{{matchers}}}{text}")
    }
}

#[derive(Template)]
#[template(path = "logs.html")]
struct Browse {
    shell: Shell,
    sources: Vec<Source>,
    labels: Vec<String>,
    wanted: Wanted,
    /// (value, address)
    values: Vec<(String, String)>,
    total: usize,
    /// (label, address, current)
    quick: Vec<(String, String, bool)>,
    panels: Vec<PanelView>,
    explore: String,
    back: String,
    error: String,
}

/// The names in the answer of a Loki label request.
async fn names(pool: &PgPool, me: &Session, source: &str, path: &str, range: Range) -> Result<Vec<String>, String> {
    let path = format!("loki/api/v1/{path}?start={}000000&end={}000000", range.from, range.to);
    let answer = lookup(pool, me.org_id, source, &path).await?;
    let found = answer["data"].as_array().into_iter().flatten();
    Ok(found.filter_map(Value::as_str).map(str::to_owned).collect())
}

/// The lines, and above them how many there were over time.
fn panels(wanted: &Wanted, look: &Look, columns: Option<&[String]>, counted: bool) -> [Value; 2] {
    let selector = wanted.selector();
    let source = json!({ "type": "loki", "uid": wanted.source });
    let target = |expr: &str| json!([{ "refId": "A", "datasource": source, "expr": expr, "legendFormat": "Lines" }]);
    let fields = columns.unwrap_or(&look.default_fields);
    let kind = if fields.is_empty() { "logs" } else { "logstable" };
    // Loki's own counts answer without reading every line.
    let volume = match counted {
        true => format!(
            r#"sum(sum_over_time({{{}}} | logfmt | unwrap count | __error__="" [$__interval]))"#,
            matcher::written(AGGREGATED, "=", &wanted.value)
        ),
        false => format!("sum(count_over_time({selector}[$__interval]))"),
    };
    [
        json!({ "type": "timeseries", "title": "Lines over time", "datasource": source,
            "gridPos": { "w": 24, "h": 5 },
            "fieldConfig": { "defaults": { "custom": { "drawStyle": "bars", "fillOpacity": 60 } } },
            "targets": target(&volume) }),
        json!({ "type": kind, "title": "Lines", "datasource": source, "targets": target(&selector),
            "options": { "displayedFields": fields, "showTime": true, "showLabels": fields.is_empty(),
                "wrapLogMessage": look.wrap_log_message, "prettifyLogMessage": look.prettify_json,
                "enableLogDetails": true } }),
    ]
}

async fn browse(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<Fields>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let needs = async {
        let settings = logs::of(&pool, &me).await?;
        Ok::<_, Error>((
            sources(&me, &pool).await?,
            settings,
            zone(&pool, &me, &Value::Null).await?,
        ))
    };
    let (mut sources, (look, defaults), fixed) = match needs.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    sources.retain(|s| s.kind == "loki");
    let field = |name: &str| params.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let time = when(
        &params,
        &json!({ "time": { "from": "now-1h", "to": "now" } }),
        now_ms(),
        fixed,
    );
    let mut wanted = Wanted {
        source: field("source"),
        label: field("label"),
        value: field("value"),
        filter: field("filter"),
        find: field("find"),
        from: time.from.clone(),
        to: time.to.clone(),
    };
    // Only a source out of the permitted list is ever asked.
    if !sources.iter().any(|s| s.uid == wanted.source) {
        wanted.source = sources.first().map(|s| s.uid.clone()).unwrap_or_default();
    }
    let mut error = String::new();
    if !wanted.filter.is_empty() && matcher::parse(&wanted.filter).is_none() {
        error = "Write the filter as label=value, with = != =~ or !~.".into();
        wanted.filter.clear();
    }
    let mut labels = Vec::new();
    if !wanted.source.is_empty() {
        match names(&pool, &me, &wanted.source, "labels", time.range).await {
            Ok(found) => labels = found,
            Err(problem) => error = problem,
        }
    }
    // Never offered as a label to browse by, it holds no lines.
    let aggregated = labels.iter().any(|l| l == AGGREGATED);
    labels.retain(|l| l != AGGREGATED);
    if !labels.contains(&wanted.label) {
        // An address can be older than the label it names.
        wanted.value.clear();
        let first = defaults.labels.iter().map(|l| l.label.as_str()).chain([FIRST_LABEL]);
        let known = first.filter(|name| labels.iter().any(|l| l == name)).map(str::to_owned);
        wanted.label = known.chain(labels.first().cloned()).next().unwrap_or_default();
    }
    let mut values = Vec::new();
    let mut drawn = Vec::new();
    if !wanted.value.is_empty() {
        let account = (me.account_id, me.org_role.clone());
        // The counts are kept per service and know no other label or text.
        let mut counted = false;
        if aggregated && wanted.label == FIRST_LABEL && wanted.filter.is_empty() && wanted.find.is_empty() {
            let path = format!("label/{AGGREGATED}/values");
            let services = names(&pool, &me, &wanted.source, &path, time.range).await;
            counted = services.is_ok_and(|s| s.contains(&wanted.value));
        }
        for (panel, id) in panels(&wanted, &look, defaults.columns_of(&wanted.picked()), counted)
            .into_iter()
            .zip(["volume", "lines"])
        {
            drawn.push(draw(pool.clone(), me.org_id, account.clone(), panel, time.range, id.into()).await);
        }
    } else if !wanted.label.is_empty() {
        match names(
            &pool,
            &me,
            &wanted.source,
            &format!("label/{}/values", wanted.label),
            time.range,
        )
        .await
        {
            Ok(found) => values = found,
            Err(problem) => error = problem,
        }
        let find = wanted.find.to_lowercase();
        values.retain(|v| v.to_lowercase().contains(&find));
        let first = defaults.labels.iter().find(|l| l.label == wanted.label);
        values.sort_by_key(|v| !first.is_some_and(|l| l.values.contains(v)));
    }
    let to = |value: String, find: String| Wanted {
        value,
        find,
        ..wanted.clone()
    };
    let total = values.len();
    let values = values
        .into_iter()
        .take(SHOWN)
        .map(|value| (value.clone(), to(value, String::new()).address(&base)))
        .collect();
    let quick = quick_ranges(&pool).await;
    let quick = quick
        .into_iter()
        .map(|(from, until, label)| {
            let current = wanted.from == from && wanted.to == until;
            let range = Wanted {
                from,
                to: until,
                ..wanted.clone()
            };
            (label, range.address(&base), current)
        })
        .collect();
    let mut asked = Asked::of(&wanted.source, &wanted.selector(), "logs");
    (asked.from, asked.to) = (wanted.from.clone(), wanted.to.clone());
    let view = Browse {
        shell,
        sources,
        labels,
        values,
        total,
        quick,
        panels: drawn,
        explore: asked.address(&base),
        back: to(String::new(), String::new()).address(&base),
        wanted,
        error,
    };
    page(StatusCode::OK, &view)
}

#[derive(Template)]
#[template(path = "logs_settings.html")]
struct Settings {
    shell: Shell,
    look: Look,
    defaults: Defaults,
    is_admin: bool,
    error: String,
}

impl Settings {
    /// `service_name: api, web`, one label a line.
    fn labels(&self) -> String {
        let line = |l: &Label| format!("{}: {}\n", l.label, l.values.join(", "));
        self.defaults.labels.iter().map(line).collect()
    }

    /// `app=api, env=prod: level, trace_id`, one record a line.
    fn columns(&self) -> String {
        let line = |c: &Columns| {
            let labels: Vec<String> = c.labels.iter().map(|p| format!("{}={}", p.key, p.value)).collect();
            format!("{}: {}\n", labels.join(", "), c.columns.join(", "))
        };
        self.defaults.columns.iter().map(line).collect()
    }
}

fn items(text: &str) -> Vec<String> {
    let items = text.split(',').map(str::trim).filter(|item| !item.is_empty());
    items.map(str::to_owned).collect()
}

/// The two halves of every line that is not empty. The first colon parts them.
fn lines(text: &str) -> impl Iterator<Item = (&str, Vec<String>)> {
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.map(|line| {
        let (first, rest) = line.split_once(':').unwrap_or((line, ""));
        (first.trim(), items(rest))
    })
}

fn look(form: &Fields) -> Look {
    Look {
        default_fields: items(form.get("fields").map_or("", String::as_str)),
        prettify_json: form.contains_key("prettify"),
        wrap_log_message: form.contains_key("wrap"),
        intercept_dismissed: false,
    }
}

fn defaults(form: &Fields) -> Result<Defaults, Error> {
    let text = |name: &str| form.get(name).map_or("", String::as_str);
    let mut columns = Vec::new();
    for (labels, fields) in lines(text("columns")) {
        let mut pairs = Vec::new();
        for typed in items(labels) {
            let Some((key, "=", value)) = matcher::parse(&typed) else {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "Write columns as label=value: field, field",
                ));
            };
            pairs.push(Pair { key, value });
        }
        columns.push(Columns {
            columns: fields,
            labels: pairs,
        });
    }
    let labels = lines(text("labels")).map(|(label, values)| Label {
        label: label.to_owned(),
        values,
    });
    Ok(Defaults {
        look: look(form),
        labels: labels.collect(),
        columns,
    })
}

async fn settings_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let (look, defaults) = match logs::of(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let view = Settings {
        shell,
        look,
        defaults,
        is_admin: me.require_org_admin().is_ok(),
        error: refused.as_ref().map(ToString::to_string).unwrap_or_default(),
    };
    page(refused.map_or(StatusCode::OK, |e| e.status()), &view)
}

async fn settings(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    match open(&base, &pool, me, "explore").await {
        Ok((shell, me)) => settings_page(base, shell, me, pool, None).await,
        Err(status) => problem(base, status),
    }
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Form<Fields>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let saved = async {
        if form.get("of").is_some_and(|of| of == "org") {
            me.require_org_admin()?;
            return logs::save(&pool, me.org_id, 0, &defaults(&form)?).await;
        }
        logs::save(&pool, me.org_id, me.account_id, &look(&form)).await
    };
    match saved.await {
        Ok(()) => Redirect::to(&base.url("/explore/logs")).into_response(),
        Err(error) => settings_page(base, shell, me, pool, Some(error)).await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::{tests::call, ui::dashboards::tests::send};
    use serde_json::json;
    use sqlx::PgPool;

    #[sqlx::test]
    async fn lines_are_found_without_a_query(pool: PgPool) {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            log.lock().unwrap().push(uri.to_string());
            let answer = match uri.path() {
                "/loki/api/v1/labels" => json!({ "data": ["app", "level"] }),
                "/loki/api/v1/label/app/values" => json!({ "data": ["api", "web"] }),
                _ if uri.to_string().contains("count_over_time") => {
                    json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } })
                }
                _ => json!({ "status": "success", "data": { "resultType": "streams", "result": [
                    { "stream": { "app": "web", "level": "error" }, "values": [["1700000000000000000", "it broke"]] }] } }),
            };
            async move { axum::Json(answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let source = json!({ "name": "L", "uid": "l", "type": "loki", "url": url });
        let admin = Some("superadmin");
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );

        let form = "of=org&labels=app%3A+web&columns=app%3Dweb%3A+level&fields=";
        let settings = "/explore/logs/settings";
        assert_eq!(send(&pool, "user", settings, Some(form)).await.0, 403);
        assert_eq!(send(&pool, "superadmin", settings, Some(form)).await.0, 303);
        let wrong = "of=org&columns=web%3A+level";
        assert_eq!(send(&pool, "superadmin", settings, Some(wrong)).await.0, 400);
        let (_, _, html) = send(&pool, "superadmin", settings, None).await;
        assert!(html.contains("app: web") && html.contains("app=web: level"), "{html}");

        let (status, _, html) = send(&pool, "user", "/explore/logs", None).await;
        assert_eq!(status, 200, "{html}");
        let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("no {text} in {html}"));
        assert!(at("value=web") < at("value=api"), "the value the org chose comes first");
        let (_, _, html) = send(
            &pool,
            "user",
            "/explore/logs?source=l&label=app&value=web&filter=level%3Derror&find=br%22oke",
            None,
        )
        .await;
        assert!(html.contains("it broke") && html.contains("Lines over time"), "{html}");
        assert!(
            html.contains("<th") && html.contains("level"),
            "the org's columns: {html}"
        );
        let sent = asked.lock().unwrap().join("\n");
        let query = "%7Bapp%3D%22web%22%2Clevel%3D%22error%22%7D+%7C%3D+%22br%5C%22oke%22";
        assert!(sent.contains(query), "{sent}");

        let mine = json!({ "defaultFields": ["app"], "prettifyJSON": true });
        let path = "/api/logs-drilldown";
        assert_eq!(call(&pool, "PUT", path, Some("user"), Some(mine)).await.0, 200);
        assert_eq!(
            call(&pool, "GET", path, Some("user"), None).await.1["prettifyJSON"],
            true
        );
        assert_eq!(call(&pool, "GET", path, admin, None).await.1["prettifyJSON"], false);
        let path = "/api/logs-drilldown/defaults";
        let (_, kept) = call(&pool, "GET", path, Some("user"), None).await;
        assert_eq!(kept["labels"][0]["label"], "app");
        assert_eq!(call(&pool, "PUT", path, Some("user"), Some(kept)).await.0, 403);
    }

    #[test]
    fn the_counts_of_loki_stand_in_for_counting_lines() {
        let wanted = super::Wanted {
            label: "service_name".into(),
            value: "api".into(),
            ..Default::default()
        };
        let volume =
            |counted| super::panels(&wanted, &Default::default(), None, counted)[0]["targets"][0]["expr"].clone();
        assert!(
            volume(true)
                .as_str()
                .unwrap()
                .contains(r#"{__aggregated_metric__="api"} | logfmt | unwrap count"#)
        );
        assert!(volume(false).as_str().unwrap().starts_with("sum(count_over_time("));
    }
}
