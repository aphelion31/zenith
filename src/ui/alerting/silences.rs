//! Silences: what is muted and until when.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Moment, Shell, items, moment, open, page, pairs, problem, text};
use crate::{
    alerting::{routing::Matcher, rules::seconds, silences, status},
    error::Error,
    session::Session,
    ui::dashboards::{instant, now_ms},
};

/// One matcher as it is typed.
fn written(matcher: &Value) -> String {
    let operator = match (matcher["isRegex"] == true, matcher["isEqual"] != false) {
        (false, true) => "=",
        (false, false) => "!=",
        (true, true) => "=~",
        (true, false) => "!~",
    };
    format!("{}{operator}\"{}\"", text(&matcher["name"]), text(&matcher["value"]))
}

fn parsed(typed: &str) -> Result<Vec<Value>, String> {
    typed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match Matcher::split(line) {
            Some((name, operator, value)) => Ok(json!({
                "name": name, "value": value,
                "isRegex": operator.contains('~'), "isEqual": !operator.starts_with('!'),
            })),
            None => Err(format!(
                "{line}: a matcher looks like team=\"db\", with =, !=, =~ or !~"
            )),
        })
        .collect()
}

struct Line {
    id: String,
    matchers: Vec<String>,
    comment: String,
    by: String,
    starts: Option<Moment>,
    ends: Option<Moment>,
}

#[derive(Template)]
#[template(path = "alerting_silences.html")]
struct List {
    shell: Shell,
    /// (heading, silences)
    states: Vec<(&'static str, bool, Vec<Line>)>,
    any: bool,
    can_edit: bool,
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let can_edit = me.require_editor().is_ok();
    let found = match silences::list(me, State(pool), Default::default()).await {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    let states = [("active", "Active"), ("pending", "Not started"), ("expired", "Ended")]
        .into_iter()
        .map(|(state, heading)| {
            let lines: Vec<Line> = found
                .iter()
                .filter(|s| s["status"]["state"] == state)
                .map(|s| Line {
                    id: text(&s["id"]),
                    matchers: items(&s["matchers"]).map(written).collect(),
                    comment: text(&s["comment"]),
                    by: text(&s["createdBy"]),
                    starts: moment(&s["startsAt"]),
                    ends: moment(&s["endsAt"]),
                })
                .collect();
            (heading, state != "expired", lines)
        })
        .filter(|(_, _, lines)| !lines.is_empty())
        .collect();
    page(
        StatusCode::OK,
        &List {
            shell,
            states,
            any: !found.is_empty(),
            can_edit,
        },
    )
}

/// The form as it is shown and as it comes back.
#[derive(Default)]
struct Draft {
    matchers: String,
    starts: String,
    ends: String,
    duration: String,
    comment: String,
}

struct Match {
    name: String,
    labels: String,
}

#[derive(Template)]
#[template(path = "alerting_silence.html")]
struct Editor {
    shell: Shell,
    action: String,
    id: String,
    state: String,
    draft: Draft,
    /// The firing alerts the matchers catch, when they could be read.
    caught: Option<Vec<Match>>,
    can_edit: bool,
    error: String,
}

#[allow(clippy::too_many_arguments)]
async fn editor(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    id: String,
    draft: Draft,
    error: String,
    status: StatusCode,
) -> Response {
    let mut state = String::new();
    if !id.is_empty() {
        match silences::read(me.clone(), State(pool.clone()), Path(id.clone()), Default::default()).await {
            Ok(Json(found)) => state = text(&found["status"]["state"]),
            Err(error) => return problem(base, error.status()),
        }
    }
    let wanted: Vec<(String, String)> = draft
        .matchers
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| ("filter".to_owned(), line.trim().to_owned()))
        .collect();
    let can_edit = me.require_editor().is_ok();
    // No matcher would list every alert, which a silence never catches.
    let caught = match wanted.is_empty() {
        true => None,
        false => status::notified(me, State(pool), Query(wanted)).await.ok(),
    };
    let caught = caught.map(|Json(found)| {
        found
            .iter()
            .map(|alert| Match {
                name: text(&alert["labels"]["alertname"]),
                labels: pairs(&alert["labels"])
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            })
            .collect()
    });
    let action = match id.as_str() {
        "" => base.url("/alerting/silences/new"),
        id => base.url(&format!("/alerting/silences/{}", super::encode(id))),
    };
    page(
        status,
        &Editor {
            shell,
            action,
            id,
            state,
            draft,
            caught,
            can_edit,
            error,
        },
    )
}

pub(super) async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let draft = Draft {
        matchers: params.get("matchers").cloned().unwrap_or_default(),
        duration: "2h".into(),
        ..Draft::default()
    };
    editor(
        base,
        pool,
        me,
        shell,
        String::new(),
        draft,
        String::new(),
        StatusCode::OK,
    )
    .await
}

pub(super) async fn edit_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = match silences::read(me.clone(), State(pool.clone()), Path(id.clone()), Default::default()).await {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    let time = |value: &Value| {
        let at = value.as_str().and_then(|v| DateTime::parse_from_rfc3339(v).ok());
        at.map(|at| at.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default()
    };
    let draft = Draft {
        matchers: items(&found["matchers"]).map(|m| written(m) + "\n").collect(),
        starts: time(&found["startsAt"]),
        ends: time(&found["endsAt"]),
        comment: text(&found["comment"]),
        duration: String::new(),
    };
    editor(base, pool, me, shell, id, draft, String::new(), StatusCode::OK).await
}

/// The silence the form describes, as the API takes it.
fn request(id: &str, draft: &Draft) -> Result<silences::Draft, String> {
    let now = now_ms();
    let time = |typed: &str| {
        // A bare `YYYY-MM-DDTHH:MM` is read as UTC.
        instant(typed, now)
            .and_then(DateTime::from_timestamp_millis)
            .ok_or_else(|| format!("{typed}: a time looks like 2026-12-24T15:00, in UTC"))
    };
    let starts = match draft.starts.as_str() {
        "" => time("now")?,
        typed => time(typed)?,
    };
    let ends = match draft.ends.as_str() {
        "" => seconds(&draft.duration)
            .filter(|s| *s > 0)
            .and_then(chrono::TimeDelta::try_seconds)
            .and_then(|length| starts.checked_add_signed(length))
            .ok_or("Give an end time, or a duration such as 2h")?,
        typed => time(typed)?,
    };
    let body = json!({
        "id": id, "matchers": parsed(&draft.matchers)?,
        "startsAt": starts, "endsAt": ends, "comment": draft.comment,
    });
    serde_json::from_value(body).map_err(|_| "The silence could not be read".into())
}

async fn submit(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    id: String,
    form: HashMap<String, String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let field = |name: &str| {
        let typed = form.get(name).map(|v| v.replace("\r\n", "\n")).unwrap_or_default();
        typed.trim().to_owned()
    };
    let draft = Draft {
        matchers: field("matchers"),
        starts: field("starts"),
        ends: field("ends"),
        duration: field("duration"),
        comment: field("comment"),
    };
    let silence = match request(&id, &draft) {
        Ok(silence) => silence,
        Err(problem) => return editor(base, pool, me, shell, id, draft, problem, StatusCode::BAD_REQUEST).await,
    };
    if field("action") == "preview" {
        return editor(base, pool, me, shell, id, draft, String::new(), StatusCode::OK).await;
    }
    match silences::save(me.clone(), State(pool.clone()), Json(silence)).await {
        Ok(_) => Redirect::to(&base.url("/alerting/silences")).into_response(),
        Err(error) => {
            let status = error.status();
            editor(base, pool, me, shell, id, draft, error.to_string(), status).await
        }
    }
}

pub(super) async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, String::new(), form).await
}

pub(super) async fn edit(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, id, form).await
}

pub(super) async fn end(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<String>,
) -> Response {
    let done = match me {
        Ok(me) => silences::end(me, State(pool), Path(id)).await,
        Err(error) => Err(error),
    };
    match done {
        Ok(_) => Redirect::to(&base.url("/alerting/silences")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}
