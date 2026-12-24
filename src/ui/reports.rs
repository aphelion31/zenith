//! Reports: list, edit, schedule and send now. Only org Admins, as the API enforces.
//! Dependencies: reports and dashboards::search (API handlers).
//! Main functions: router. Side effects: Changes go through those handlers, "send" sends mail.

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeZone as _};
use chrono_tz::Tz;
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, dashboards::search, error::Error, reports, session::Session};

const FREQUENCIES: [(&str, &str); 7] = [
    ("never", "Never"),
    ("once", "Once"),
    ("hourly", "Every hour"),
    ("daily", "Every day"),
    ("weekly", "Every week"),
    ("monthly", "Every month"),
    ("custom", "Every so often"),
];
const UNITS: [&str; 4] = ["hours", "days", "weeks", "months"];
const LOCAL: &str = "%Y-%m-%dT%H:%M";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/reports", get(list).post(change_list))
        .route("/reports/{id}", get(one).post(change_one))
}

/// A posted form. Checkboxes repeat their name.
type Posted = Form<Vec<(String, String)>>;
type Me = Result<Session, Error>;

fn field<'a>(form: &'a [(String, String)], name: &str) -> &'a str {
    form.iter().find(|f| f.0 == name).map_or("", |f| f.1.trim())
}

fn every<'a>(form: &'a [(String, String)], name: &'a str) -> impl Iterator<Item = &'a str> {
    form.iter().filter(move |f| f.0 == name).map(|f| f.1.as_str())
}

fn input<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn zone(name: &str) -> Result<Tz, Error> {
    if name.is_empty() {
        return Ok(Tz::UTC);
    }
    name.parse().map_err(|_| bad("Unknown time zone"))
}

/// What a date and time field sends, read on the clock of the zone, as the API takes it.
fn instant(local: &str, zone: Tz) -> Result<String, Error> {
    if local.is_empty() {
        return Ok(String::new());
    }
    NaiveDateTime::parse_from_str(local, LOCAL)
        .ok()
        .and_then(|time| zone.from_local_datetime(&time).earliest())
        .map(|time| time.to_utc().to_rfc3339_opts(SecondsFormat::Secs, true))
        .ok_or(bad("That date and time does not exist in the time zone"))
}

/// What is not a stored time is a refused entry, shown again as typed.
fn local(stored: &str, zone: Tz) -> String {
    DateTime::parse_from_rfc3339(stored).map_or_else(
        |_| stored.to_owned(),
        |time| time.with_timezone(&zone).format(LOCAL).to_string(),
    )
}

/// The query string of an address, which knows how to write a value that holds `&` or `=`.
fn query(typed: Option<&str>) -> Url {
    let mut url = Url::parse("http://zenith").expect("a constant address");
    url.set_query(typed);
    url
}

/// `name=value&name=other`, as in a dashboard address, to what the API takes.
fn variables(typed: &str) -> Value {
    let mut set = serde_json::Map::new();
    for (name, value) in query(Some(typed)).query_pairs() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let name = name.strip_prefix("var-").unwrap_or(name);
        let values = set.entry(name).or_insert_with(|| json!([]));
        if let Some(values) = values.as_array_mut() {
            values.push(json!(value.trim()));
        }
    }
    Value::Object(set)
}

fn written(set: &Value) -> String {
    let mut url = query(None);
    for (name, value) in set.as_object().into_iter().flatten() {
        for value in value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice) {
            url.query_pairs_mut().append_pair(name, &text(value));
        }
    }
    url.query().unwrap_or_default().to_owned()
}

/// A dashboard that can be ticked, with the variables the report sets on it once it is.
struct Choice {
    uid: String,
    title: String,
    chosen: bool,
    variables: String,
}

/// The report a form describes, laid over what is stored so that other fields stay. A refused
/// entry is kept as typed, next to the reason, so the form can show it again.
fn spec(form: &[(String, String)], mut report: Value) -> (Value, Option<Error>) {
    let time_zone = field(form, "time_zone");
    let mut refused = None;
    let clock = zone(time_zone).unwrap_or_else(|error| {
        refused = Some(error);
        Tz::UTC
    });
    let mut time = |name: &str| {
        let typed = field(form, name);
        instant(typed, clock).unwrap_or_else(|error| {
            refused.get_or_insert(error);
            typed.to_owned()
        })
    };
    let (start, end) = (time("start"), time("end"));
    for key in ["name", "recipients", "replyTo", "subject", "message"] {
        report[key] = json!(field(form, key));
    }
    report["formats"] = json!(every(form, "format").collect::<Vec<_>>());
    // A stored entry may hold more than the form shows, such as its own time range.
    let kept = report["dashboards"].as_array().cloned().unwrap_or_default();
    report["dashboards"] = every(form, "dashboard")
        .map(|uid| {
            let stored = kept.iter().find(|item| item["dashboard"]["uid"] == uid);
            let mut item = stored
                .cloned()
                .unwrap_or_else(|| json!({ "dashboard": { "uid": uid } }));
            // The field is only there once the dashboard is saved as part of the report.
            let typed = format!("vars-{uid}");
            if form.iter().any(|f| f.0 == typed) {
                item["reportVariables"] = variables(field(form, &typed));
            }
            item
        })
        .collect();
    report["state"] = json!(if form.iter().any(|f| f.0 == "paused") {
        "paused"
    } else {
        ""
    });
    report["enableDashboardUrl"] = json!(form.iter().any(|f| f.0 == "link"));
    report["options"]["orientation"] = json!(field(form, "orientation"));
    report["options"]["timeRange"] = json!({ "from": field(form, "from"), "to": field(form, "to") });
    report["schedule"] = json!({
        "frequency": field(form, "frequency"),
        "startDate": start,
        "endDate": end,
        "timeZone": time_zone,
        "workdaysOnly": form.iter().any(|f| f.0 == "workdays"),
        "dayOfMonth": if form.iter().any(|f| f.0 == "last_day") { "last" } else { "" },
        "intervalAmount": field(form, "amount").parse::<u32>().unwrap_or(1),
        "intervalFrequency": field(form, "unit"),
    });
    (report, refused)
}

/// The fields of the form, for a new report or a stored one.
struct Fields {
    name: String,
    recipients: String,
    reply_to: String,
    subject: String,
    message: String,
    pdf: bool,
    csv: bool,
    image: bool,
    link: bool,
    paused: bool,
    landscape: bool,
    from: String,
    to: String,
    frequency: String,
    start: String,
    end: String,
    time_zone: String,
    workdays: bool,
    last_day: bool,
    amount: u64,
    unit: String,
    boards: Vec<Choice>,
}

async fn fields(me: &Session, pool: &PgPool, report: &Value) -> Result<Fields, Error> {
    let wanted = vec![("type".to_owned(), "dash-db".to_owned())];
    let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    let items = report["dashboards"].as_array().map(Vec::as_slice).unwrap_or_default();
    let choice = |uid: String, title: String| {
        let item = items.iter().find(|item| item["dashboard"]["uid"] == uid.as_str());
        Choice {
            chosen: item.is_some(),
            variables: item.map_or_else(String::new, |item| written(&item["reportVariables"])),
            uid,
            title,
        }
    };
    let mut boards: Vec<Choice> = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| choice(text(&d["uid"]), text(&d["title"])))
        .collect();
    // Past the search limit, deleted or closed: still ticked, so a save cannot drop it unseen.
    for item in items {
        let uid = text(&item["dashboard"]["uid"]);
        if !boards.iter().any(|b| b.uid == uid) {
            let title = format!("Not in the list: {uid}");
            boards.push(choice(uid, title));
        }
    }
    let schedule = &report["schedule"];
    let time_zone = text(&schedule["timeZone"]);
    let clock = zone(&time_zone).unwrap_or(Tz::UTC);
    let format = |name: &str| {
        report["formats"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f == name))
    };
    let (csv, image) = (format("csv"), format("image"));
    Ok(Fields {
        name: text(&report["name"]),
        recipients: text(&report["recipients"]),
        reply_to: text(&report["replyTo"]),
        subject: text(&report["subject"]),
        message: text(&report["message"]),
        // No format chosen means PDF.
        pdf: format("pdf") || !(csv || image),
        csv,
        image,
        link: report["enableDashboardUrl"] == true,
        paused: report["state"] == "paused",
        landscape: report["options"]["orientation"] == "landscape",
        from: text(&report["options"]["timeRange"]["from"]),
        to: text(&report["options"]["timeRange"]["to"]),
        frequency: text(&schedule["frequency"]),
        start: local(&text(&schedule["startDate"]), clock),
        end: local(&text(&schedule["endDate"]), clock),
        time_zone,
        workdays: schedule["workdaysOnly"] == true,
        last_day: schedule["dayOfMonth"] == "last",
        amount: schedule["intervalAmount"].as_u64().unwrap_or(1).max(1),
        unit: text(&schedule["intervalFrequency"]),
        boards,
    })
}

struct Entry {
    id: i64,
    name: String,
    recipients: String,
    schedule: &'static str,
    paused: bool,
}

#[derive(Template)]
#[template(path = "reports.html")]
struct List {
    shell: Shell,
    reports: Vec<Entry>,
    titled: bool,
    ranged: bool,
    f: Fields,
    frequencies: [(&'static str, &'static str); 7],
    units: [&'static str; 4],
    error: String,
}

#[derive(Template)]
#[template(path = "report.html")]
struct Edit {
    shell: Shell,
    f: Fields,
    frequencies: [(&'static str, &'static str); 7],
    units: [&'static str; 4],
    error: String,
    sent: bool,
}

fn refusal(refused: Option<Error>) -> (StatusCode, String) {
    refused.map_or((StatusCode::OK, String::new()), |e| (e.status(), e.to_string()))
}

/// What the edit page shows after a post: what was typed, whether it was sent, why it was refused.
type After = (Option<Value>, bool, Option<Error>);

/// `typed` is the refused form of a new report, so nothing has to be typed twice.
async fn list_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    typed: Value,
    refused: Option<Error>,
) -> Response {
    let found = async {
        let Json(found) = reports::list(me.clone(), State(pool.clone())).await?;
        let Json(settings) = reports::settings(me.clone(), State(pool.clone())).await?;
        Ok::<_, Error>((found, settings, fields(&me, &pool, &typed).await?))
    };
    let (found, settings, f) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let reports = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| Entry {
            id: r["id"].as_i64().unwrap_or_default(),
            name: text(&r["name"]),
            recipients: text(&r["recipients"]),
            schedule: FREQUENCIES
                .iter()
                .find(|f| r["schedule"]["frequency"] == f.0)
                .map_or("Never", |f| f.1),
            paused: r["state"] == "paused",
        })
        .collect();
    let (status, error) = refusal(refused);
    page(
        status,
        &List {
            shell,
            reports,
            titled: settings["pdfDashboardTitleEnabled"] == true,
            ranged: settings["pdfTimeRangeEnabled"] == true,
            f,
            frequencies: FREQUENCIES,
            units: UNITS,
            error,
        },
    )
}

async fn edit_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    id: i64,
    (typed, sent, refused): After,
) -> Response {
    let found = async {
        let Json(stored) = reports::read(me.clone(), State(pool.clone()), Path(id)).await?;
        fields(&me, &pool, &typed.unwrap_or(stored)).await
    };
    let f = match found.await {
        Ok(f) => f,
        Err(error) => return problem(base, error.status()),
    };
    let (status, error) = refusal(refused);
    let view = Edit {
        shell,
        f,
        frequencies: FREQUENCIES,
        units: UNITS,
        error,
        sent,
    };
    page(status, &view)
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => list_page(base, shell, me, pool, Value::Null, None).await,
        Err(status) => problem(base, status),
    }
}

async fn change_list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let mut typed = Value::Null;
    let changed = async {
        let state = State(pool.clone());
        if field(&form, "action") == "settings" {
            let new = json!({
                "pdfDashboardTitleEnabled": form.iter().any(|f| f.0 == "titled"),
                "pdfTimeRangeEnabled": form.iter().any(|f| f.0 == "ranged"),
            });
            let _ = reports::set_settings(me.clone(), state, Json(input(new)?)).await?;
        } else {
            let (new, refused) = spec(&form, json!({}));
            typed = new;
            if let Some(error) = refused {
                return Err(error);
            }
            let _ = reports::create(me.clone(), state, Json(input(typed.clone())?)).await?;
        }
        Ok::<_, Error>(())
    };
    match changed.await {
        Ok(()) => Redirect::to(&base.url("/reports")).into_response(),
        Err(error) => list_page(base, shell, me, pool, typed, Some(error)).await,
    }
}

async fn one(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Path(id): Path<i64>) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => edit_page(base, shell, me, pool, id, (None, false, None)).await,
        Err(status) => problem(base, status),
    }
}

async fn change_one(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let mut typed = None;
    let changed = async {
        let state = State(pool.clone());
        match field(&form, "action") {
            "send" => {
                let asked = json!({ "id": id, "useEmailsFromReport": true });
                let _ = reports::email_now(me.clone(), state, Json(input(asked)?)).await?;
                return Ok(None);
            }
            "delete" => {
                if !form.iter().any(|f| f.0 == "confirm") {
                    return Err(bad("Tick the box to confirm the removal"));
                }
                let _ = reports::remove(me.clone(), state, Path(id)).await?;
                return Ok(Some("/reports".to_owned()));
            }
            _ => {
                let Json(stored) = reports::read(me.clone(), state.clone(), Path(id)).await?;
                let (new, refused) = spec(&form, stored);
                typed = Some(new.clone());
                if let Some(error) = refused {
                    return Err(error);
                }
                let new = input(new)?;
                let _ = reports::update(me.clone(), state, Path(id), Json(new)).await?;
            }
        }
        Ok::<_, Error>(Some(format!("/reports/{id}")))
    };
    match changed.await {
        Ok(Some(next)) => Redirect::to(&base.url(&next)).into_response(),
        Ok(None) => edit_page(base, shell, me, pool, id, (None, true, None)).await,
        Err(error) => edit_page(base, shell, me, pool, id, (typed, false, Some(error))).await,
    }
}

#[cfg(test)]
mod tests;
