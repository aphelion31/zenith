//! Turns Prometheus rules, pasted or read from a data source, into rules of Zenith.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse as _, Redirect, Response},
};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    alerting::convert::{self, alertmanager},
    error::Error,
    session::Session,
    ui::dashboards::{Source, sources},
};

#[derive(Template)]
#[template(path = "alerting_import.html")]
struct Import {
    shell: Shell,
    /// (uid, name) of the sources rules can read from.
    readable: Vec<(String, String)>,
    /// (uid, name) of those recorded metrics can be written to.
    writable: Vec<(String, String)>,
    source: String,
    target: String,
    folder: String,
    file: String,
    paused: bool,
    /// The Alertmanager form.
    config: String,
    label: String,
    value: String,
    error: String,
}

fn of_kind(all: &[Source], kinds: &[&str]) -> Vec<(String, String)> {
    let found = all.iter().filter(|s| s.usable && kinds.contains(&s.kind.as_str()));
    found.map(|s| (s.uid.clone(), s.name.clone())).collect()
}

/// The page, filled with what was posted.
async fn render(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    form: &HashMap<String, String>,
    paused: bool,
    error: Option<Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let all = match sources(&pool, &me).await {
        Ok(all) => all,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &Import {
            shell,
            readable: of_kind(&all, &["prometheus", "loki"]),
            writable: of_kind(&all, &["prometheus"]),
            source: field("source"),
            target: field("target"),
            folder: field("folder"),
            file: field("file"),
            paused,
            config: field("config"),
            label: field("label"),
            value: field("value"),
            error: error.map(|error| error.to_string()).unwrap_or_default(),
        },
    )
}

pub(super) async fn form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    // Paused unless the box is cleared, so that nobody is told about rules they have not looked at.
    render(base, pool, me, &HashMap::new(), true, None).await
}

pub(super) async fn import(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let paused = form.contains_key("paused");
    let mut headers = HeaderMap::new();
    let mut header = |name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value)
            && !value.is_empty()
        {
            headers.insert(name, value);
        }
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    header("x-grafana-alerting-datasource-uid", field("source"));
    header("x-grafana-alerting-target-datasource-uid", field("target"));
    if paused {
        header("x-grafana-alerting-alert-rules-paused", "true");
        header("x-grafana-alerting-recording-rules-paused", "true");
    }
    let done = if field("from") == "source" {
        convert::import_from_source(me.clone(), State(pool.clone()), headers).await
    } else {
        convert::import_namespace(
            me.clone(),
            State(pool.clone()),
            Path(field("folder").to_owned()),
            headers,
            Bytes::from(field("file").to_owned()),
        )
        .await
    };
    match done {
        Ok(_) => Redirect::to(&base.url("/alerting")).into_response(),
        Err(error) => render(base, pool, Ok(me), &form, paused, Some(error)).await,
    }
}

pub(super) async fn alertmanager(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let config = form.get("config").map(String::as_str).unwrap_or_default();
    match alertmanager::import(me.clone(), pool.clone(), config, field("label"), field("value")).await {
        Ok(()) => Redirect::to(&base.url("/alerting/policies")).into_response(),
        Err(error) => render(base, pool, Ok(me), &form, true, Some(error)).await,
    }
}
