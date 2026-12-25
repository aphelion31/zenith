//! Reports: stored definitions and their rendering as CSV or PDF. A report sends data out of the
//! server, so only org Admins work with them.

use std::io::Write as _;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, SecondsFormat, TimeDelta, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use flate2::{Compression, write::ZlibEncoder};
use resvg::tiny_skia;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState,
    alerting::send::{self, Mail},
    data::query::{Range, finish_panel, instant, run_queries},
    error::Error,
    session::Session,
    ui::{Wanted, board_panels, default_source, panel_queries, render_image, resolve_variables},
};

const MAX_DASHBOARDS: usize = 10;
const PAGE_LINES: usize = 60;
const LINE_CHARS: usize = 120;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/reports", get(list).post(create))
        .route("/api/reports/settings", get(settings).post(set_settings))
        .route("/api/reports/dashboards/{uid}", get(by_dashboard))
        .route("/api/reports/render/csvs", get(csvs))
        .route("/api/reports/render/pdfs", get(pdfs))
        .route("/api/reports/{id}", get(read).put(update).delete(remove))
        .route("/api/reports/email", post(email_now))
        .route("/api/reports/test-email", post(test_email))
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Report not found")
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Spec {
    name: String,
    recipients: String,
    reply_to: String,
    subject: String,
    message: String,
    formats: Vec<String>,
    dashboards: Vec<Item>,
    schedule: Schedule,
    options: Value,
    state: String,
    enable_dashboard_url: bool,
    /// Attaches the numbers, like `csv` among the formats.
    enable_csv: bool,
    /// How sharp the drawn dashboards are, 1 to 3.
    scale_factor: u32,
    /// Further links the mail ends with.
    urls: Vec<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Item {
    dashboard: Board,
    time_range: Value,
    report_variables: Value,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Schedule {
    /// never, once, hourly, daily, weekly, monthly or custom.
    frequency: String,
    start_date: String,
    end_date: String,
    time_zone: String,
    workdays_only: bool,
    /// `last` sends a monthly report on the last day of each month.
    day_of_month: String,
    interval_amount: u32,
    /// hours, days, weeks or months, for a custom frequency.
    interval_frequency: String,
}

/// First send, last send and the zone whose clock the schedule follows.
type Window = (DateTime<Utc>, Option<DateTime<Utc>>, Tz);

impl Schedule {
    fn parts(&self) -> Result<Option<Window>, Error> {
        let date = |text: &str| DateTime::parse_from_rfc3339(text).map(|date| date.to_utc());
        match self.frequency.as_str() {
            "" | "never" => return Ok(None),
            "once" | "hourly" | "daily" | "weekly" | "monthly" => {}
            "custom"
                if self.interval_amount > 0
                    && self.interval_amount <= 1000
                    && matches!(self.interval_frequency.as_str(), "hours" | "days" | "weeks" | "months") => {}
            _ => return Err(bad("The schedule frequency is not valid")),
        }
        let start = date(&self.start_date).map_err(|_| bad("A schedule needs a startDate"))?;
        let end = match self.end_date.as_str() {
            "" => None,
            text => Some(date(text).map_err(|_| bad("The endDate is not valid"))?),
        };
        let zone = match self.time_zone.as_str() {
            "" => Tz::UTC,
            name => name.parse().map_err(|_| bad("Unknown time zone"))?,
        };
        Ok(Some((start, end, zone)))
    }

    /// The first send after `after`. Times of day follow the clock of the time zone.
    fn next(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let (start, end, zone) = self.parts().ok()??;
        let (unit, amount) = match self.frequency.as_str() {
            "once" => return (start > after).then_some(start),
            "hourly" => ("hours", 1),
            "daily" => ("days", 1),
            "weekly" => ("weeks", 1),
            "monthly" => ("months", 1),
            _ => (self.interval_frequency.as_str(), self.interval_amount),
        };
        let local = start.with_timezone(&zone).naive_local();
        let at = |step: u32| -> Option<DateTime<Utc>> {
            let count = step.checked_mul(amount)?;
            let date: NaiveDate = match unit {
                "hours" => return start.checked_add_signed(TimeDelta::try_hours(count.into())?),
                "days" => local.date().checked_add_days(Days::new(count.into()))?,
                "weeks" => local.date().checked_add_days(Days::new(u64::from(count) * 7))?,
                _ => {
                    let date = local.date().checked_add_months(Months::new(count))?;
                    if self.day_of_month == "last" {
                        date.with_day(1)?.checked_add_months(Months::new(1))?.pred_opt()?
                    } else {
                        date
                    }
                }
            };
            let wanted = date.and_time(local.time());
            // A time that the clock skips is sent an hour later.
            zone.from_local_datetime(&wanted)
                .earliest()
                .or_else(|| zone.from_local_datetime(&(wanted + TimeDelta::hours(1))).earliest())
                .map(|time| time.to_utc())
        };
        // ponytail: walks from the start date, a few thousand steps even for hourly over years.
        (0..1_000_000)
            .map_while(at)
            .take_while(|time| end.is_none_or(|end| *time <= end))
            .find(|time| {
                let weekend = matches!(time.with_timezone(&zone).weekday(), Weekday::Sat | Weekday::Sun);
                *time > after && *time >= start && !(self.workdays_only && weekend)
            })
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Board {
    uid: String,
    name: String,
}

async fn check(pool: &PgPool, org_id: i64, spec: &Spec) -> Result<(), Error> {
    if spec.name.trim().is_empty() || spec.name.len() > 200 {
        return Err(bad("A report needs a name of at most 200 characters"));
    }
    if spec
        .formats
        .iter()
        .any(|f| !matches!(f.as_str(), "pdf" | "csv" | "image"))
    {
        return Err(bad("Formats are pdf and csv"));
    }
    if spec.dashboards.is_empty() || spec.dashboards.len() > MAX_DASHBOARDS {
        return Err(bad("A report holds 1 to 10 dashboards"));
    }
    for item in &spec.dashboards {
        variables(&item.report_variables)?;
        load(pool, org_id, &item.dashboard.uid).await?;
    }
    spec.schedule.parts()?;
    if !spec.recipients.is_empty() {
        addresses(&spec.recipients)?;
    }
    if !spec.reply_to.is_empty() {
        addresses(&spec.reply_to)?;
    }
    Ok(())
}

/// The `var-` parameters a report sets, from `{"name": "value"}` or `{"name": ["a", "b"]}`.
fn variables(set: &Value) -> Result<Vec<(String, String)>, Error> {
    let wrong = || bad("Report variables are a name with a text or a list of texts");
    let Some(set) = set.as_object() else {
        return if set.is_null() { Ok(Vec::new()) } else { Err(wrong()) };
    };
    let mut pairs = Vec::new();
    for (name, value) in set {
        for value in value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice) {
            let value = value.as_str().ok_or_else(wrong)?;
            pairs.push((format!("var-{name}"), value.to_owned()));
        }
    }
    Ok(pairs)
}

/// Who a report reads as: it only runs while its owner is an Admin of the org.
fn admin(org_id: i64) -> Session {
    Session {
        account_id: 0,
        email: String::new(),
        name: String::new(),
        is_admin: false,
        org_id,
        org_role: "Admin".into(),
    }
}

async fn load(pool: &PgPool, org_id: i64, uid: &str) -> Result<Value, Error> {
    sqlx::query_scalar("SELECT data FROM dashboard WHERE org_id = $1 AND uid = $2")
        .bind(org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Dashboard not found"))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    org_id: i64,
    user_id: i64,
    spec: Value,
    created: String,
    updated: String,
}

impl Row {
    fn view(self) -> Value {
        let mut view = self.spec;
        view["id"] = json!(self.id);
        view["uid"] = json!(self.id.to_string());
        view["orgId"] = json!(self.org_id);
        view["userId"] = json!(self.user_id);
        view["created"] = json!(self.created);
        view["updated"] = json!(self.updated);
        view
    }
}

/// Every report of the org, or the one with `id`.
async fn rows(pool: &PgPool, org_id: i64, id: Option<i64>) -> Result<Vec<Value>, Error> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, org_id, user_id, spec, to_json(created_at) #>> '{}' AS created,
             to_json(updated_at) #>> '{}' AS updated
         FROM report WHERE org_id = $1 AND ($2::bigint IS NULL OR id = $2) ORDER BY id",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Row::view).collect())
}

pub(crate) async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    Ok(Json(rows(&pool, me.org_id, None).await?.into()))
}

pub(crate) async fn read(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let found = rows(&pool, me.org_id, Some(id)).await?.pop();
    Ok(Json(found.ok_or_else(missing)?))
}

async fn by_dashboard(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    load(&pool, me.org_id, &uid).await?;
    let mut all = rows(&pool, me.org_id, None).await?;
    all.retain(|report| {
        let mut items = report["dashboards"].as_array().into_iter().flatten();
        items.any(|item| item["dashboard"]["uid"] == uid.as_str())
    });
    Ok(Json(all.into()))
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(spec): Json<Spec>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&pool, me.org_id, &spec).await?;
    let id: i64 =
        sqlx::query_scalar("INSERT INTO report (org_id, user_id, spec, next_run) VALUES ($1, $2, $3, $4) RETURNING id")
            .bind(me.org_id)
            .bind(me.account_id)
            .bind(sqlx::types::Json(&spec))
            .bind(upcoming(&spec, Utc::now()))
            .fetch_one(&pool)
            .await?;
    Ok(Json(json!({ "id": id, "message": "Report created" })))
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(spec): Json<Spec>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&pool, me.org_id, &spec).await?;
    // The one who saves it becomes the one whose permissions it runs with.
    let done = sqlx::query(
        "UPDATE report SET user_id = $3, spec = $4, next_run = $5, last_error = NULL, updated_at = now()
         WHERE org_id = $1 AND id = $2",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(me.account_id)
    .bind(sqlx::types::Json(&spec))
    .bind(upcoming(&spec, Utc::now()))
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "message": "Report updated" })))
}

pub(crate) async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let done = sqlx::query("DELETE FROM report WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "message": "Report deleted" })))
}

pub(crate) async fn settings(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let found: Option<Value> = sqlx::query_scalar("SELECT settings FROM report_setting WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_optional(&pool)
        .await?;
    let mut settings =
        found.unwrap_or_else(|| json!({ "pdfDashboardTitleEnabled": true, "pdfTimeRangeEnabled": true }));
    settings["orgId"] = json!(me.org_id);
    Ok(Json(settings))
}

/// Only what the rendering uses is kept.
#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Settings {
    pdf_dashboard_title_enabled: bool,
    pdf_time_range_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pdf_dashboard_title_enabled: true,
            pdf_time_range_enabled: true,
        }
    }
}

pub(crate) async fn set_settings(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    sqlx::query(
        "INSERT INTO report_setting (org_id, settings) VALUES ($1, $2)
         ON CONFLICT (org_id) DO UPDATE SET settings = excluded.settings",
    )
    .bind(me.org_id)
    .bind(sqlx::types::Json(&new))
    .execute(&pool)
    .await?;
    Ok(Json(json!({ "message": "Report settings saved" })))
}

/// One panel's result as rows of text.
struct Table {
    title: String,
    head: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn upcoming(spec: &Spec, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if matches!(spec.state.as_str(), "paused" | "draft") {
        return None;
    }
    spec.schedule.next(after)
}

/// Splits a list of mail addresses and refuses what is none.
fn addresses(text: &str) -> Result<Vec<String>, Error> {
    let found: Vec<String> = text
        .split([';', ',', '\n'])
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
        .collect();
    if found.len() > 50 || found.iter().any(|a| a.parse::<lettre::message::Mailbox>().is_err()) {
        return Err(bad("Give at most 50 valid mail addresses"));
    }
    Ok(found)
}

/// The mail of one report, with the data as it is now.
async fn compose(pool: &PgPool, org_id: i64, spec: &Spec, to: &str) -> Result<Mail, Error> {
    let to = addresses(to)?;
    if to.is_empty() {
        return Err(bad("The report has no recipients"));
    }
    let settings = stored_settings(pool, org_id).await?;
    let root: Option<String> = sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'server.root_url'")
        .fetch_optional(pool)
        .await?;
    let mut all = Vec::new();
    let mut body = spec.message.clone();
    for item in &spec.dashboards {
        let range = if item.time_range.is_null() {
            &spec.options["timeRange"]
        } else {
            &item.time_range
        };
        let item = Item {
            dashboard: Board {
                uid: item.dashboard.uid.clone(),
                name: String::new(),
            },
            time_range: range.clone(),
            report_variables: item.report_variables.clone(),
        };
        all.extend(tables(pool, org_id, &item, &settings).await?);
        if let (true, Some(root)) = (spec.enable_dashboard_url, &root) {
            body += &format!("\n{}/d/{}", root.trim_end_matches('/'), item.dashboard.uid);
        }
    }
    let subject = if spec.subject.is_empty() {
        &spec.name
    } else {
        &spec.subject
    };
    let landscape = spec.options["orientation"] == "landscape";
    let formats: &[String] = &spec.formats;
    let mut attachments = Vec::new();
    let wants = |format: &str| formats.iter().any(|f| f == format);
    let (as_pdf, as_image) = (formats.is_empty() || wants("pdf"), wants("image"));
    let mut pictures = Vec::new();
    if as_pdf || as_image {
        for item in &spec.dashboards {
            let range = if item.time_range.is_null() {
                &spec.options["timeRange"]
            } else {
                &item.time_range
            };
            match picture(pool, org_id, item, range, spec.scale_factor).await {
                Ok(png) => pictures.push(png),
                // The PDF still has the numbers, and says why the drawing is missing.
                Err(error) if !as_image => all.push(failed(item.dashboard.uid.clone(), &error.to_string())),
                Err(error) => return Err(error),
            }
        }
    }
    if as_pdf {
        let file = pdf(&spec.name, &pictures, &all, landscape)?;
        attachments.push(("report.pdf".into(), "application/pdf", file));
    }
    if wants("csv") || spec.enable_csv {
        attachments.push(("report.csv".into(), "text/csv; charset=utf-8", csv(&all).into_bytes()));
    }
    if as_image {
        for (n, png) in pictures.into_iter().enumerate() {
            attachments.push((format!("dashboard-{}.png", n + 1), "image/png", png));
        }
    }
    for url in &spec.urls {
        body += &format!("\n{url}");
    }
    Ok(Mail {
        to,
        single: false,
        subject: subject.replace(['\r', '\n'], " "),
        body,
        reply_to: spec.reply_to.clone(),
        attachments,
        html: String::new(),
        picture: Vec::new(),
    })
}

/// A whole dashboard as PNG, with the permissions a report's tables are read with.
async fn picture(pool: &PgPool, org_id: i64, item: &Item, range: &Value, scale: u32) -> Result<Vec<u8>, Error> {
    let mut pairs = variables(&item.report_variables)?;
    pairs.extend(["from", "to"].into_iter().filter_map(|key| {
        let value = range[key].as_str().filter(|v| !v.is_empty())?;
        Some((key.to_owned(), value.to_owned()))
    }));
    let wanted = Wanted {
        width: 1000,
        height: 500,
        scale: scale.clamp(1, 3),
        dark: false,
        pairs,
    };
    render_image(pool, &admin(org_id), &item.dashboard.uid, None, &wanted).await
}

async fn spec_of(pool: &PgPool, org_id: i64, id: i64) -> Result<Spec, Error> {
    let found: Option<sqlx::types::Json<Spec>> =
        sqlx::query_scalar("SELECT spec FROM report WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(found.ok_or_else(missing)?.0)
}

async fn send_now(mail: Mail) -> Result<Json<Value>, Error> {
    send::send_from_env(mail).await.map_err(|error| {
        tracing::warn!(%error, "report was not sent");
        Error::new(StatusCode::BAD_GATEWAY, "The mail server did not take the report")
    })?;
    Ok(Json(json!({ "message": "Report sent" })))
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub(crate) struct Email {
    id: Value,
    uid: String,
    emails: String,
    use_emails_from_report: bool,
}

pub(crate) async fn email_now(
    me: Session,
    State(pool): State<PgPool>,
    Json(asked): Json<Email>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let id = asked.id.as_i64().or_else(|| asked.id.as_str()?.parse().ok());
    let id = id.or_else(|| asked.uid.parse().ok());
    let spec = spec_of(&pool, me.org_id, id.ok_or_else(missing)?).await?;
    let to = if asked.use_emails_from_report {
        &spec.recipients
    } else {
        &asked.emails
    };
    send_now(compose(&pool, me.org_id, &spec, to).await?).await
}

async fn test_email(me: Session, State(pool): State<PgPool>, Json(spec): Json<Spec>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&pool, me.org_id, &spec).await?;
    send_now(compose(&pool, me.org_id, &spec, &spec.recipients).await?).await
}

/// Sends the reports that are due. Each one runs only while its owner is still an Admin of the org.
async fn send_due<F>(pool: &PgPool, deliver: impl Fn(Mail) -> F) -> Result<(), Error>
where
    F: Future<Output = Result<(), String>>,
{
    let due: Vec<(i64, i64, sqlx::types::Json<Spec>, bool)> = sqlx::query_as(
        "SELECT r.id, r.org_id, r.spec, EXISTS (SELECT 1 FROM account a WHERE a.id = r.user_id
             AND NOT a.is_disabled AND (a.is_admin OR EXISTS (SELECT 1 FROM org_member m
             WHERE m.org_id = r.org_id AND m.account_id = a.id AND m.role = 'Admin')))
         FROM report r WHERE r.next_run <= now() ORDER BY r.next_run LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    for (id, org_id, spec, allowed) in due {
        // Moving the time on first claims the report, so it is sent once.
        let claimed = sqlx::query("UPDATE report SET next_run = $2 WHERE id = $1 AND next_run <= now()")
            .bind(id)
            .bind(upcoming(&spec, Utc::now()))
            .execute(pool)
            .await?;
        if claimed.rows_affected() == 0 {
            continue;
        }
        let sent = if !allowed {
            Err("The owner of this report is no longer an Admin".to_owned())
        } else {
            match compose(pool, org_id, &spec, &spec.recipients).await {
                Ok(mail) => deliver(mail).await,
                Err(_) => Err("The report could not be rendered".to_owned()),
            }
        };
        if let Err(error) = &sent {
            tracing::warn!(report = id, %error, "report was not sent");
        }
        sqlx::query("UPDATE report SET last_error = $2 WHERE id = $1")
            .bind(id)
            .bind(sent.err())
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn run(pool: PgPool) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        every.tick().await;
        if send_due(&pool, send::send_from_env).await.is_err() {
            tracing::warn!("reports could not be checked");
        }
    }
}

/// Runs the panels of one dashboard with the permissions of `account`, an Admin of the org.
async fn tables(pool: &PgPool, org_id: i64, item: &Item, settings: &Settings) -> Result<Vec<Table>, Error> {
    let mut board = load(pool, org_id, &item.dashboard.uid).await?;
    crate::data::query::borrow_panels(&mut board);
    let now = chrono::Utc::now().timestamp_millis();
    let pick = |key: &str, default: i64| {
        let asked = &item.time_range[key];
        let value = if asked.is_null() || asked == "" {
            &board["time"][key]
        } else {
            asked
        };
        instant(value, now, default).ok_or(bad("Time range is not valid"))
    };
    let range = Range {
        from: pick("from", now - 6 * 3_600_000)?,
        to: pick("to", now)?,
    };
    let default = default_source(pool, org_id).await?;
    let chosen = variables(&item.report_variables)?;
    let vars = resolve_variables(pool, &admin(org_id), &board, &chosen, range).await?;
    let mut found = Vec::new();
    for panel in board_panels(&board) {
        let panel = &vars.apply(panel);
        let (queries, hidden) = panel_queries(panel, default.as_deref(), range);
        if queries.is_empty() {
            continue;
        }
        let mut title = panel["title"].as_str().unwrap_or_default().to_owned();
        if settings.pdf_dashboard_title_enabled {
            title = format!("{} / {title}", board["title"].as_str().unwrap_or_default());
        }
        if settings.pdf_time_range_enabled {
            title = format!("{title} ({} to {})", time(range.from), time(range.to));
        }
        let mut results = match run_queries(pool, org_id, queries, range).await {
            Ok(results) => results,
            Err(_) => {
                found.push(failed(title, "This panel cannot be queried"));
                continue;
            }
        };
        if finish_panel(&mut results, &hidden, panel).is_err() {
            found.push(failed(title, "This panel cannot be transformed"));
            continue;
        }
        for (ref_id, outcome) in results {
            match outcome {
                Ok(frames) => {
                    for frame in frames {
                        found.push(table(title.clone(), &frame.to_json(&ref_id)));
                    }
                }
                Err(error) => found.push(failed(title.clone(), &error)),
            }
        }
    }
    Ok(found)
}

fn failed(title: String, error: &str) -> Table {
    Table {
        title,
        head: vec!["error".into()],
        rows: vec![vec![error.into()]],
    }
}

fn time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Turns the query API form of a frame, columns, into rows.
fn table(title: String, frame: &Value) -> Table {
    let fields = frame["schema"]["fields"].as_array().cloned().unwrap_or_default();
    let columns = &frame["data"]["values"];
    let length = columns[0].as_array().map_or(0, Vec::len);
    let head = fields
        .iter()
        .map(|f| f["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    let rows = (0..length)
        .map(|row| {
            fields
                .iter()
                .enumerate()
                .map(|(i, field)| match &columns[i][row] {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    Value::Number(n) if field["type"] == "time" => time(n.as_i64().unwrap_or_default()),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect();
    Table { title, head, rows }
}

fn csv_cell(text: &str) -> String {
    // A spreadsheet would run a cell starting like this as a formula.
    let formula =
        text.starts_with(['=', '+', '@', '\t', '\r']) || (text.starts_with('-') && text.parse::<f64>().is_err());
    let text = if formula { format!("'{text}") } else { text.to_owned() };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn csv(tables: &[Table]) -> String {
    let line = |cells: &[String]| cells.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(",") + "\r\n";
    tables
        .iter()
        .map(|table| {
            let rows: String = table.rows.iter().map(|row| line(row)).collect();
            line(std::slice::from_ref(&table.title)) + &line(&table.head) + &rows
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// A picture as PDF takes it: width, height and the compressed RGB pixels.
fn pixels(png: &[u8]) -> Result<(u32, u32, Vec<u8>), Error> {
    let failed = || Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The PDF could not be drawn");
    let map = tiny_skia::Pixmap::decode_png(png).map_err(|_| failed())?;
    let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
    // The background is opaque, so the alpha channel says nothing.
    for pixel in map.data().as_chunks::<4>().0 {
        packed.write_all(&pixel[..3]).map_err(|_| failed())?;
    }
    Ok((map.width(), map.height(), packed.finish().map_err(|_| failed())?))
}

/// The drawn dashboards, each over as many pages as it needs, then the numbers as text in a
/// built-in fixed width font. Characters outside ASCII show as `?`.
fn pdf(title: &str, pictures: &[Vec<u8>], tables: &[Table], landscape: bool) -> Result<Vec<u8>, Error> {
    let mut lines = vec![title.to_owned()];
    for table in tables {
        lines.extend([String::new(), table.title.clone(), table.head.join(" | ")]);
        lines.extend(table.rows.iter().map(|row| row.join(" | ")));
    }
    let (width, height) = if landscape { (842, 595) } else { (595, 842) };
    let per_page = if landscape { PAGE_LINES * 2 / 3 } else { PAGE_LINES };
    let wide = if landscape { LINE_CHARS * 3 / 2 } else { LINE_CHARS };
    let escape = |line: &str| {
        let mut text = String::new();
        for c in line.chars().take(wide) {
            match c {
                '(' | ')' | '\\' => text.extend(['\\', c]),
                ' '..='~' => text.push(c),
                _ => text.push('?'),
            }
        }
        text
    };
    // Objects: 1 catalog, 2 page list, 3 font, then whatever the pages need.
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        Vec::new(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_vec(),
    ];
    let mut kids = Vec::new();
    let mut page = |objects: &mut Vec<Vec<u8>>, resources: &str, content: &str| {
        let id = objects.len() + 1;
        kids.push(format!("{id} 0 R"));
        let head = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] \
             /Resources << {resources} >> /Contents {} 0 R >>",
            id + 1
        );
        objects.push(head.into_bytes());
        let stream = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
        objects.push(stream.into_bytes());
    };
    for png in pictures {
        let (w, h, data) = pixels(png)?;
        let image = objects.len() + 1;
        let mut object = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            data.len()
        )
        .into_bytes();
        object.extend(data);
        object.extend(b"\nendstream");
        objects.push(object);
        // As wide as the page inside its margins. A tall one continues on the next page.
        let (inner, usable) = (f64::from(width) - 48.0, f64::from(height) - 48.0);
        let tall = inner * f64::from(h) / f64::from(w);
        for part in 0..(tall / usable).ceil() as usize {
            let bottom = f64::from(height) - 24.0 - tall + part as f64 * usable;
            let content = format!("q 24 24 {inner} {usable} re W n {inner} 0 0 {tall:.2} 24 {bottom:.2} cm /P Do Q");
            page(&mut objects, &format!("/XObject << /P {image} 0 R >>"), &content);
        }
    }
    for lines in lines.chunks(per_page) {
        let text: String = lines.iter().map(|line| format!("({}) '\n", escape(line))).collect();
        let content = format!("BT /F 7 Tf 11 TL 36 {} Td\n{text}ET", height - 30);
        page(&mut objects, "/Font << /F 3 0 R >>", &content);
    }
    let count = kids.len();
    objects[1] = format!("<< /Type /Pages /Kids [{}] /Count {count} >>", kids.join(" ")).into_bytes();
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    }
    let start = out.len();
    let mut tail = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    tail.extend(offsets.iter().map(|offset| format!("{offset:010} 00000 n \n")));
    tail += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
        objects.len() + 1
    );
    out.extend(tail.into_bytes());
    Ok(out)
}

#[derive(Deserialize)]
struct Render {
    /// Dashboard uids separated by commas.
    dashboards: String,
    title: Option<String>,
    orientation: Option<String>,
    #[serde(rename = "scaleFactor")]
    scale_factor: Option<u32>,
    /// `false` leaves the pages of numbers out of a PDF that has its drawings.
    #[serde(rename = "includeTables")]
    include_tables: Option<bool>,
}

async fn stored_settings(pool: &PgPool, org_id: i64) -> Result<Settings, Error> {
    let found: Option<sqlx::types::Json<Settings>> =
        sqlx::query_scalar("SELECT settings FROM report_setting WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.map(|found| found.0).unwrap_or_default())
}

async fn render(pool: &PgPool, me: &Session, asked: &Render) -> Result<Vec<Table>, Error> {
    me.require_org_admin()?;
    let uids: Vec<&str> = asked.dashboards.split(',').filter(|uid| !uid.is_empty()).collect();
    if uids.is_empty() || uids.len() > MAX_DASHBOARDS {
        return Err(bad("Name 1 to 10 dashboards"));
    }
    let settings = stored_settings(pool, me.org_id).await?;
    let mut all = Vec::new();
    for uid in uids {
        let item = Item {
            dashboard: Board {
                uid: uid.to_owned(),
                name: String::new(),
            },
            time_range: Value::Null,
            report_variables: Value::Null,
        };
        all.extend(tables(pool, me.org_id, &item, &settings).await?);
    }
    Ok(all)
}

fn download(kind: &'static str, name: &'static str, body: Vec<u8>) -> Response {
    let disposition = format!("attachment; filename=\"{name}\"");
    (
        [
            (header::CONTENT_TYPE, kind.to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        body,
    )
        .into_response()
}

async fn csvs(me: Session, State(pool): State<PgPool>, Query(asked): Query<Render>) -> Result<Response, Error> {
    let tables = render(&pool, &me, &asked).await?;
    Ok(download(
        "text/csv; charset=utf-8",
        "report.csv",
        csv(&tables).into_bytes(),
    ))
}

async fn pdfs(me: Session, State(pool): State<PgPool>, Query(asked): Query<Render>) -> Result<Response, Error> {
    let mut tables = render(&pool, &me, &asked).await?;
    if asked.include_tables == Some(false) {
        tables.clear();
    }
    let mut pictures = Vec::new();
    for uid in asked.dashboards.split(',').filter(|uid| !uid.is_empty()) {
        let item = Item {
            dashboard: Board {
                uid: uid.to_owned(),
                name: String::new(),
            },
            time_range: Value::Null,
            report_variables: Value::Null,
        };
        match picture(&pool, me.org_id, &item, &Value::Null, asked.scale_factor.unwrap_or(1)).await {
            Ok(png) => pictures.push(png),
            Err(error) => tables.push(failed(uid.to_owned(), &error.to_string())),
        }
    }
    let title = asked.title.as_deref().unwrap_or("Report");
    let landscape = asked.orientation.as_deref() == Some("landscape");
    Ok(download(
        "application/pdf",
        "report.pdf",
        pdf(title, &pictures, &tables, landscape)?,
    ))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        access::testing::{ROOT, USER, other_org, root, status, viewer},
        sso,
    };

    async fn text(pool: &PgPool, path: &str) -> (u16, String) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims("superadmin", now + 60);
        // The same account as `root` signs in.
        claims["email"] = json!("superadmin@example.com");
        let ticket = sso::tests::sign(sso::tests::SECRET, &claims);
        let req = Request::get(path)
            .header(sso::HEADER, ticket)
            .body(Body::empty())
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let res = crate::app(state).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn board(pool: &PgPool) {
        let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
        root(pool, "POST", "/api/datasources", source).await;
        let panel = json!({ "title": "Load (=1)", "type": "timeseries", "datasource": { "uid": "t" },
            "targets": [{ "refId": "A", "scenarioId": "random_walk" }] });
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board", "panels": [panel] } });
        root(pool, "POST", "/api/dashboards/db", board).await;
    }

    #[sqlx::test]
    async fn reports_belong_to_admins_of_their_org(pool: PgPool) {
        board(&pool).await;
        viewer(&pool).await;
        let report = json!({ "name": "Weekly", "formats": ["pdf"], "dashboards": [{ "dashboard": { "uid": "d1" } }] });
        assert_eq!(status(&pool, "POST", "/api/reports", USER, report.clone()).await, 403);
        assert_eq!(status(&pool, "GET", "/api/reports", USER, Value::Null).await, 403);
        let id = root(&pool, "POST", "/api/reports", report.clone()).await["id"]
            .as_i64()
            .unwrap();
        let path = format!("/api/reports/{id}");
        let read = root(&pool, "GET", &path, Value::Null).await;
        assert_eq!(
            (&read["name"], &read["uid"]),
            (&json!("Weekly"), &json!(id.to_string()))
        );
        let found = root(&pool, "GET", "/api/reports/dashboards/d1", Value::Null).await;
        assert_eq!(found.as_array().map(Vec::len), Some(1));
        let mut renamed = report.clone();
        renamed["name"] = json!("Daily");
        root(&pool, "PUT", &path, renamed).await;
        assert_eq!(
            root(&pool, "GET", "/api/reports", Value::Null).await[0]["name"],
            "Daily"
        );
        let wrong = json!({ "name": "x", "dashboards": [{ "dashboard": { "uid": "none" } }] });
        assert_eq!(status(&pool, "POST", "/api/reports", ROOT, wrong).await, 404);

        other_org(&pool).await;
        for method in ["GET", "DELETE"] {
            assert_eq!(status(&pool, method, &path, ROOT, Value::Null).await, 404);
        }
        assert_eq!(status(&pool, "PUT", &path, ROOT, report).await, 404);
        assert_eq!(text(&pool, "/api/reports/render/csvs?dashboards=d1").await.0, 404);
    }

    #[sqlx::test]
    async fn dashboards_render_as_csv_and_pdf(pool: PgPool) {
        board(&pool).await;
        let (status, csv) = text(&pool, "/api/reports/render/csvs?dashboards=d1").await;
        assert!(status == 200 && csv.starts_with("Board / Load (=1) ("), "{csv}");
        assert!(csv.lines().count() > 3, "{csv}");
        let (status, pdf) = text(&pool, "/api/reports/render/pdfs?dashboards=d1&title=(x)").await;
        // The dashboard is drawn, not only listed.
        assert!(pdf.contains("/Subtype /Image /Width 1000") && pdf.contains("/P Do"));
        assert!(status == 200 && pdf.starts_with("%PDF-1.4") && pdf.ends_with("%%EOF\n"));
        assert!(pdf.contains("(\\(x\\)) '"), "{pdf}");
        let drawn = "/api/reports/render/pdfs?dashboards=d1&includeTables=false&scaleFactor=2";
        let (_, pdf) = text(&pool, drawn).await;
        assert!(pdf.contains("/Width 2000") && !pdf.contains("Load"), "{pdf}");
        let off = json!({ "pdfDashboardTitleEnabled": false, "pdfTimeRangeEnabled": false });
        root(&pool, "POST", "/api/reports/settings", off).await;
        let found = root(&pool, "GET", "/api/reports/settings", Value::Null).await;
        assert_eq!(found["pdfTimeRangeEnabled"], false);
        let (_, csv) = text(&pool, "/api/reports/render/csvs?dashboards=d1").await;
        assert!(csv.starts_with("Load (=1)\r\n"), "{csv}");
    }

    #[test]
    fn schedules_follow_the_clock_of_their_zone() {
        let at = |text: &str| DateTime::parse_from_rfc3339(text).unwrap().to_utc();
        let schedule = |body: Value| serde_json::from_value::<Schedule>(body).unwrap();
        let next = |body: &Value, after: &str| schedule(body.clone()).next(at(after));
        let daily = json!({ "frequency": "daily", "startDate": "2026-03-27T08:00:00+01:00",
            "timeZone": "Europe/Berlin", "workdaysOnly": true });
        // Friday, then over the weekend with the clock change to Monday 08:00 summer time.
        assert_eq!(next(&daily, "2026-01-01T00:00:00Z"), Some(at("2026-03-27T07:00:00Z")));
        assert_eq!(next(&daily, "2026-03-27T07:00:00Z"), Some(at("2026-03-30T06:00:00Z")));
        let monthly = json!({ "frequency": "monthly", "startDate": "2026-01-15T10:00:00Z", "dayOfMonth": "last",
            "endDate": "2026-03-01T00:00:00Z" });
        assert_eq!(next(&monthly, "2026-01-31T10:00:00Z"), Some(at("2026-02-28T10:00:00Z")));
        assert_eq!(next(&monthly, "2026-02-28T10:00:00Z"), None);
        let custom = json!({ "frequency": "custom", "intervalAmount": 6, "intervalFrequency": "hours",
            "startDate": "2026-01-01T00:00:00Z" });
        assert_eq!(next(&custom, "2026-01-01T07:00:00Z"), Some(at("2026-01-01T12:00:00Z")));
        let once = json!({ "frequency": "once", "startDate": "2026-01-01T00:00:00Z" });
        assert_eq!(next(&once, "2026-01-02T00:00:00Z"), None);
        assert!(schedule(json!({ "frequency": "yearly" })).parts().is_err());
    }

    #[sqlx::test]
    async fn due_reports_are_sent_once_with_their_files(pool: PgPool) {
        board(&pool).await;
        let report = json!({ "name": "Weekly", "recipients": "a@example.com", "formats": ["pdf", "image"],
            "enableCsv": true, "urls": ["https://example.com/runbook"],
            "dashboards": [{ "dashboard": { "uid": "d1" } }],
            "schedule": { "frequency": "weekly", "startDate": "2030-01-01T00:00:00Z" } });
        root(&pool, "POST", "/api/reports", report).await;
        let due = || sqlx::query("UPDATE report SET next_run = now() - interval '1 minute'").execute(&pool);
        let sent = std::sync::Mutex::new(Vec::new());
        let deliver = |mail: Mail| {
            sent.lock().unwrap().push(mail);
            async { Ok(()) }
        };
        send_due(&pool, deliver).await.unwrap();
        assert!(sent.lock().unwrap().is_empty());
        due().await.unwrap();
        send_due(&pool, deliver).await.unwrap();
        send_due(&pool, deliver).await.unwrap();
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            let names: Vec<&str> = sent[0].attachments.iter().map(|a| a.0.as_str()).collect();
            assert_eq!(
                (sent[0].subject.as_str(), names),
                ("Weekly", vec!["report.pdf", "report.csv", "dashboard-1.png"])
            );
            assert!(
                sent[0].body.ends_with("https://example.com/runbook"),
                "{}",
                sent[0].body
            );
        }
        // An owner who lost the Admin role sends nothing.
        sqlx::query("UPDATE org_member SET role = 'Viewer'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE account SET is_admin = false")
            .execute(&pool)
            .await
            .unwrap();
        due().await.unwrap();
        send_due(&pool, deliver).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let error: Option<String> = sqlx::query_scalar("SELECT last_error FROM report")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(error.is_some());
    }

    #[sqlx::test]
    async fn mail_requests_are_checked_before_anything_is_sent(pool: PgPool) {
        board(&pool).await;
        viewer(&pool).await;
        let report = json!({ "name": "x", "dashboards": [{ "dashboard": { "uid": "d1" } }] });
        for path in ["/api/reports/test-email", "/api/reports/email"] {
            assert_eq!(status(&pool, "POST", path, USER, report.clone()).await, 403);
        }
        assert_eq!(
            status(&pool, "POST", "/api/reports/test-email", ROOT, report.clone()).await,
            400
        );
        let id = root(&pool, "POST", "/api/reports", report.clone()).await["id"]
            .as_i64()
            .unwrap();
        let mut bad = report.clone();
        bad["recipients"] = json!("nobody");
        assert_eq!(status(&pool, "POST", "/api/reports", ROOT, bad).await, 400);
        let ask = json!({ "id": id.to_string(), "emails": "" });
        assert_eq!(
            status(&pool, "POST", "/api/reports/email", ROOT, ask.clone()).await,
            400
        );
        other_org(&pool).await;
        assert_eq!(status(&pool, "POST", "/api/reports/email", ROOT, ask).await, 404);
    }

    #[sqlx::test]
    async fn a_report_sets_dashboard_variables(pool: PgPool) {
        board(&pool).await;
        let panel = json!({ "title": "Load $n", "type": "timeseries", "datasource": { "uid": "t" },
            "targets": [{ "refId": "A", "scenarioId": "random_walk" }] });
        let variable = json!({ "name": "n", "type": "custom", "query": "one,two" });
        let board = json!({ "dashboard": { "uid": "d2", "title": "Board", "panels": [panel],
            "templating": { "list": [variable] } } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let report = |set: Value| {
            json!({ "name": "x", "formats": ["csv"],
                "dashboards": [{ "dashboard": { "uid": "d2" }, "reportVariables": set }] })
        };
        for (set, title) in [(json!({ "n": "two" }), "Load two"), (Value::Null, "Load one")] {
            let spec: Spec = serde_json::from_value(report(set)).unwrap();
            let mail = compose(&pool, 1, &spec, "a@example.com").await.unwrap();
            let csv = String::from_utf8_lossy(&mail.attachments[0].2).into_owned();
            assert!(csv.contains(title), "{csv}");
        }
        assert_eq!(
            status(&pool, "POST", "/api/reports", ROOT, report(json!({ "n": 1 }))).await,
            400
        );
    }

    #[test]
    fn csv_cells_cannot_become_formulas() {
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        assert_eq!(csv_cell("-2.5"), "-2.5");
        assert_eq!(csv_cell("a,\"b\""), "\"a,\"\"b\"\"\"");
    }
}
