//! Mute timings: the times of the week or year a policy can keep quiet.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{Base, Shell, items, open, page, problem, text};
use crate::{alerting::mute_timings, error::Error, session::Session};

const LISTS: [&str; 4] = ["weekdays", "days_of_month", "months", "years"];

pub(super) async fn all(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let Json(found) = mute_timings::list(me.clone(), State(pool.clone())).await?;
    Ok(found
        .iter()
        .filter_map(|timing| serde_json::to_value(timing).ok())
        .collect())
}

/// One interval as typed: lists are separated by commas, times look like `09:00-17:00`.
#[derive(Default)]
struct Interval {
    times: String,
    weekdays: String,
    days_of_month: String,
    months: String,
    years: String,
    location: String,
    /// Stored with no limit at all, so it mutes always and stays although its boxes are empty.
    always: bool,
}

impl Interval {
    fn of(value: &Value) -> Self {
        let list = |name: &str| items(&value[name]).map(text).collect::<Vec<_>>().join(", ");
        let times = items(&value["times"])
            .map(|t| format!("{}-{}", text(&t["start_time"]), text(&t["end_time"])))
            .collect::<Vec<_>>()
            .join(", ");
        let mut found = Self {
            times,
            weekdays: list("weekdays"),
            days_of_month: list("days_of_month"),
            months: list("months"),
            years: list("years"),
            location: text(&value["location"]),
            always: false,
        };
        found.always = found.empty();
        found
    }

    fn empty(&self) -> bool {
        self.fields().iter().all(|f| f.is_empty())
    }

    fn fields(&self) -> [&str; 6] {
        [
            &self.times,
            &self.weekdays,
            &self.days_of_month,
            &self.months,
            &self.years,
            &self.location,
        ]
    }

    /// The API form, or nothing for a box left empty.
    fn value(&self) -> Result<Option<Value>, String> {
        if self.empty() && !self.always {
            return Ok(None);
        }
        let split = |typed: &str| {
            let parts = typed.split(',').map(str::trim).filter(|s| !s.is_empty());
            parts.map(str::to_owned).collect::<Vec<_>>()
        };
        let times = split(&self.times)
            .iter()
            .map(|span| match span.split_once('-') {
                Some((from, to)) => Ok(json!({ "start_time": from.trim(), "end_time": to.trim() })),
                None => Err(format!("{span}: a time range looks like 09:00-17:00")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Map::new();
        out.insert("times".into(), json!(times));
        for (name, typed) in LISTS
            .iter()
            .zip([&self.weekdays, &self.days_of_month, &self.months, &self.years])
        {
            out.insert((*name).into(), json!(split(typed)));
        }
        if !self.location.is_empty() {
            out.insert("location".into(), json!(self.location));
        }
        Ok(Some(Value::Object(out)))
    }
}

struct Timing {
    name: String,
    safe: String,
    intervals: Vec<String>,
}

#[derive(Template)]
#[template(path = "alerting_timings.html")]
struct List {
    shell: Shell,
    timings: Vec<Timing>,
    can_edit: bool,
    error: String,
}

fn words(interval: &Value) -> String {
    let found = Interval::of(interval);
    let names = ["Times", "Weekdays", "Days of the month", "Months", "Years", "Time zone"];
    let parts: Vec<String> = names
        .iter()
        .zip(found.fields())
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    match parts.is_empty() {
        true => "Always".into(),
        false => parts.join(". "),
    }
}

async fn listing(base: Base, pool: PgPool, me: Session, shell: Shell, refused: Option<Error>) -> Response {
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let timings = found
        .iter()
        .map(|timing| {
            let name = text(&timing["name"]);
            Timing {
                safe: super::encode(&name),
                name,
                intervals: items(&timing["time_intervals"]).map(words).collect(),
            }
        })
        .collect();
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &List {
            shell,
            timings,
            can_edit: me.require_editor().is_ok(),
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    match open(&base, &pool, me, "alerts").await {
        Ok((shell, me)) => listing(base, pool, me, shell, None).await,
        Err(status) => problem(base, status),
    }
}

#[derive(Template)]
#[template(path = "alerting_timing.html")]
struct Editor {
    shell: Shell,
    name: String,
    /// The name it is stored under, empty for a new one.
    stored: String,
    intervals: Vec<Interval>,
    error: String,
}

/// The editor shows the intervals and one empty box to add another.
fn editor(
    shell: Shell,
    name: String,
    stored: String,
    mut intervals: Vec<Interval>,
    error: Option<(StatusCode, String)>,
) -> Response {
    intervals.push(Interval::default());
    let (status, error) = error.unwrap_or((StatusCode::OK, String::new()));
    page(
        status,
        &Editor {
            shell,
            name,
            stored,
            intervals,
            error,
        },
    )
}

async fn editor_of(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

pub(super) async fn form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let name = params.get("name").cloned().unwrap_or_default();
    let mut intervals = Vec::new();
    if !name.is_empty() {
        let found = match all(&pool, &me).await {
            Ok(found) => found,
            Err(error) => return problem(base, error.status()),
        };
        let Some(one) = found.iter().find(|t| t["name"] == name.as_str()) else {
            return problem(base, StatusCode::NOT_FOUND);
        };
        intervals = items(&one["time_intervals"]).map(Interval::of).collect();
    }
    editor(shell, name.clone(), name, intervals, None)
}

pub(super) async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let stored = field("stored");
    let name = if stored.is_empty() {
        field("name")
    } else {
        stored.clone()
    };
    let intervals: Vec<Interval> = (0..)
        .map_while(|i| {
            form.contains_key(&format!("times{i}")).then(|| {
                let of = |name: &str| field(&format!("{name}{i}"));
                Interval {
                    times: of("times"),
                    weekdays: of("weekdays"),
                    days_of_month: of("days_of_month"),
                    months: of("months"),
                    years: of("years"),
                    location: of("location"),
                    always: form.contains_key(&format!("always{i}")),
                }
            })
        })
        .filter(|interval| interval.always || !interval.empty())
        .collect();
    if let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "mute", &name).await {
        let error = (error.status(), error.to_string());
        return editor(shell, name, stored, intervals, Some(error));
    }
    let values: Result<Vec<Option<Value>>, String> = intervals.iter().map(Interval::value).collect();
    let done = match values {
        Err(problem) => Err((StatusCode::BAD_REQUEST, problem)),
        Ok(values) => {
            let values: Vec<Value> = values.into_iter().flatten().collect();
            match serde_json::from_value(json!({ "name": name, "time_intervals": values })) {
                Err(_) => Err((StatusCode::BAD_REQUEST, "The mute timing could not be read".into())),
                Ok(timing) => {
                    let done = if stored.is_empty() {
                        mute_timings::create(me, State(pool), Json(timing)).await.map(drop)
                    } else {
                        mute_timings::update(me, State(pool), Path(stored.clone()), Json(timing))
                            .await
                            .map(drop)
                    };
                    done.map_err(|e| (e.status(), e.to_string()))
                }
            }
        }
    };
    match done {
        Ok(()) => Redirect::to(&base.url("/alerting/mute-timings")).into_response(),
        Err(error) => editor(shell, name, stored, intervals, Some(error)),
    }
}

pub(super) async fn delete(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let name = params.get("name").cloned().unwrap_or_default();
    if let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "mute", &name).await {
        return listing(base, pool, me, shell, Some(error)).await;
    }
    match mute_timings::remove(me.clone(), State(pool.clone()), Path(name)).await {
        Ok(_) => Redirect::to(&base.url("/alerting/mute-timings")).into_response(),
        Err(error) => listing(base, pool, me, shell, Some(error)).await,
    }
}
