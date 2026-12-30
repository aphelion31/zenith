//! Reports: stored definitions and their rendering as CSV or PDF. A report sends data out of the
//! server, so only org Admins work with them.

mod branding;
mod pdf;
mod shaped;
mod text;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, SecondsFormat, TimeDelta, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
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
pub(crate) use branding::{set_settings, settings};
use pdf::{Look, Part, pdf};

const MAX_DASHBOARDS: usize = 10;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/reports", get(list).post(create))
        .route("/api/reports/settings", get(settings).post(set_settings))
        .route("/api/reports/images/{image}", get(branding::image))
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
    urls: Vec<Link>,
}

/// An address the mail ends with. Older reports hold the address alone.
#[derive(Clone, Deserialize, Serialize)]
#[serde(from = "GivenLink")]
struct Link {
    title: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GivenLink {
    Url(String),
    Named {
        #[serde(default)]
        title: String,
        url: String,
    },
}

impl From<GivenLink> for Link {
    fn from(given: GivenLink) -> Self {
        match given {
            GivenLink::Url(url) => Self {
                title: String::new(),
                url,
            },
            GivenLink::Named { title, url } => Self { title, url },
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Item {
    dashboard: Board,
    time_range: Value,
    report_variables: Value,
    /// The panels whose numbers the PDF lists, all of them when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<Vec<u64>>,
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
            _ => {
                return Err(bad(
                    "Choose how often it is sent. Every so often needs a number from 1 to 1000 and a unit",
                ));
            }
        }
        let start = date(&self.start_date).map_err(|_| bad("Fill in the time of the first send (startDate)"))?;
        let end = match self.end_date.as_str() {
            "" => None,
            text => Some(
                date(text)
                    .map_err(|_| bad("The time to stop after (endDate) is not a time. Correct it or leave it empty"))?,
            ),
        };
        let zone = match self.time_zone.as_str() {
            "" => Tz::UTC,
            name => name
                .parse()
                .map_err(|_| bad("Unknown time zone. Use a name such as Asia/Jakarta, or leave it empty for UTC"))?,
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

#[derive(Clone, Default, Deserialize, Serialize)]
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
        return Err(bad("A format is pdf, csv or image"));
    }
    if spec.dashboards.is_empty() || spec.dashboards.len() > MAX_DASHBOARDS {
        return Err(bad("Choose 1 to 10 dashboards for the report"));
    }
    for item in &spec.dashboards {
        variables(&item.report_variables)?;
        load(pool, org_id, &item.dashboard.uid).await?;
    }
    options(&spec.options)?;
    // A range that cannot be read would only fail when the report is sent.
    let ranges = spec.dashboards.iter().map(|item| &item.time_range);
    for range in ranges.chain([&spec.options["timeRange"]]) {
        let now = Utc::now().timestamp_millis();
        let readable = |value: &Value| value == "" || instant(value, now, now).is_some();
        if !readable(&range["from"]) || !readable(&range["to"]) {
            return Err(bad("The time range is not valid, use times such as now-24h and now"));
        }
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

/// Refuses an option that would change nothing.
fn options(set: &Value) -> Result<(), Error> {
    let one_of = |key: &str, allowed: &[&str]| {
        set[key].is_null() || set[key].as_str().is_some_and(|v| v.is_empty() || allowed.contains(&v))
    };
    let flag = |key: &str| set[key].is_null() || set[key].is_boolean();
    if !one_of("layout", &["grid", "simple"]) {
        return Err(bad("The layout is grid or simple"));
    }
    if !one_of("csvEncoding", &["utf-8", "utf-16le"]) {
        return Err(bad("The CSV encoding is utf-8 or utf-16le"));
    }
    if !one_of("orientation", &["portrait", "landscape"]) {
        return Err(bad("The orientation is portrait or landscape"));
    }
    if !flag("pdfCombineOneFile") || !flag("pdfShowTemplateVariables") {
        return Err(bad("pdfCombineOneFile and pdfShowTemplateVariables are true or false"));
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
    let boards: Vec<(String, i64)> = sqlx::query_as(
        "SELECT uid, id FROM dashboard WHERE org_id = $1 AND uid IN (
             SELECT jsonb_path_query(spec, '$.dashboards[*].dashboard.uid') #>> '{}' FROM report WHERE org_id = $1)",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    let mut views: Vec<Value> = rows.into_iter().map(Row::view).collect();
    for item in views
        .iter_mut()
        .filter_map(|v| v["dashboards"].as_array_mut())
        .flatten()
    {
        let found = boards.iter().find(|(uid, _)| item["dashboard"]["uid"] == uid.as_str());
        item["dashboard"]["id"] = json!(found.map_or(0, |(_, id)| *id));
    }
    Ok(views)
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

/// One panel's result as rows of text.
struct Table {
    title: String,
    head: Vec<String>,
    rows: Vec<Vec<String>>,
    /// Whether the PDF lists it. The CSV holds every table.
    in_pdf: bool,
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
        return Err(bad("Give at most 50 valid mail addresses, separated by commas"));
    }
    Ok(found)
}

/// The mail of one report, with the data as it is now.
async fn compose(pool: &PgPool, org_id: i64, spec: &Spec, to: &str) -> Result<Mail, Error> {
    let to = addresses(to)?;
    if to.is_empty() {
        return Err(bad("The report has no recipients, add a mail address to send it to"));
    }
    let settings = branding::stored(pool, org_id).await?;
    let root: Option<String> = sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'server.root_url'")
        .fetch_optional(pool)
        .await?;
    let wants = |format: &str| spec.formats.iter().any(|f| f == format);
    let (as_pdf, as_image) = (spec.formats.is_empty() || wants("pdf"), wants("image"));
    let (simple, scale) = (spec.options["layout"] == "simple", spec.scale_factor);
    let show_variables = spec.options["pdfShowTemplateVariables"] == true;
    let (pdf_dark, image_dark) = (settings.pdf_theme == "dark", settings.embedded_image_theme == "dark");
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut body = spec.message.clone();
    for item in &spec.dashboards {
        let mut item = item.clone();
        if item.time_range.is_null() {
            item.time_range = spec.options["timeRange"].clone();
        }
        let mut part = part(pool, org_id, &item, &settings, show_variables).await?;
        let drawn = async {
            if as_pdf {
                part.pictures = pictures(pool, org_id, &item, pdf_dark, simple, scale).await?;
            }
            if as_image {
                if as_pdf && !simple && pdf_dark == image_dark {
                    images.extend(part.pictures.iter().cloned());
                } else {
                    images.extend(pictures(pool, org_id, &item, image_dark, false, scale).await?);
                }
            }
            Ok::<_, Error>(())
        }
        .await;
        match drawn {
            Ok(()) => {}
            // The PDF still has the numbers, and says why the drawing is missing.
            Err(error) if !as_image => part.tables.push(failed(item.dashboard.uid.clone(), &error.to_string())),
            Err(error) => return Err(error),
        }
        parts.push(part);
        if let (true, Some(root)) = (spec.enable_dashboard_url, &root) {
            body += &format!("\n{}/d/{}", root.trim_end_matches('/'), item.dashboard.uid);
        }
    }
    let subject = if spec.subject.is_empty() {
        &spec.name
    } else {
        &spec.subject
    };
    let mut attachments = Vec::new();
    if as_pdf {
        let logo = branding::logo(pool, org_id, &settings.branding.report_logo_url).await?;
        let look = Look {
            landscape: spec.options["orientation"] == "landscape",
            settings: &settings,
            logo: logo.as_deref(),
        };
        if spec.options["pdfCombineOneFile"] == false && parts.len() > 1 {
            for (n, part) in parts.chunks(1).enumerate() {
                let file = pdf(&spec.name, part, &look)?;
                attachments.push((format!("report-{}.pdf", n + 1), "application/pdf", file));
            }
        } else {
            let file = pdf(&spec.name, &parts, &look)?;
            attachments.push(("report.pdf".into(), "application/pdf", file));
        }
    }
    if wants("csv") || spec.enable_csv {
        let text = csv(parts.iter().flat_map(|part| &part.tables));
        let encoding = spec.options["csvEncoding"].as_str().unwrap_or_default();
        let (kind, data) = encoded(text, encoding);
        attachments.push(("report.csv".into(), kind, data));
    }
    for (n, png) in images.into_iter().enumerate() {
        attachments.push((format!("dashboard-{}.png", n + 1), "image/png", png));
    }
    for Link { title, url } in &spec.urls {
        let title = if title.is_empty() {
            String::new()
        } else {
            format!("{title}: ")
        };
        body += &format!("\n{title}{url}");
    }
    let logo = branding::logo(pool, org_id, &settings.branding.email_logo_url).await?;
    let html = branding::mail_page(&settings.branding, &mut body, logo.is_some());
    Ok(Mail {
        to,
        single: false,
        subject: subject.replace(['\r', '\n'], " "),
        body,
        reply_to: spec.reply_to.clone(),
        attachments,
        html,
        picture: logo.unwrap_or_default(),
    })
}

/// The numbers of one dashboard and what is printed with them, without its pictures.
async fn part(
    pool: &PgPool,
    org_id: i64,
    item: &Item,
    settings: &branding::Settings,
    show_variables: bool,
) -> Result<Part, Error> {
    let (tables, variables, range) = tables(pool, org_id, item, settings).await?;
    Ok(Part {
        pictures: Vec::new(),
        tables,
        variables: show_variables.then_some(variables).filter(|v| !v.is_empty()),
        range,
    })
}

/// The dashboard as pictures, one per tab. `simple` puts every panel on its own full width row.
async fn pictures(
    pool: &PgPool,
    org_id: i64,
    item: &Item,
    dark: bool,
    simple: bool,
    scale: u32,
) -> Result<Vec<Vec<u8>>, Error> {
    let board = load(pool, org_id, &item.dashboard.uid).await?;
    let mut tabs: Vec<&str> = Vec::new();
    for tab in board_panels(&board)
        .into_iter()
        .filter_map(|panel| panel["tab"].as_str())
    {
        if !tab.is_empty() && !tabs.contains(&tab) {
            tabs.push(tab);
        }
    }
    if tabs.is_empty() {
        tabs.push("");
    }
    let mut found = Vec::new();
    for tab in tabs {
        found.push(picture(pool, org_id, item, tab, dark, simple, scale).await?);
    }
    Ok(found)
}

/// A whole dashboard as PNG, with the permissions a report's tables are read with.
async fn picture(
    pool: &PgPool,
    org_id: i64,
    item: &Item,
    tab: &str,
    dark: bool,
    stacked: bool,
    scale: u32,
) -> Result<Vec<u8>, Error> {
    let range = &item.time_range;
    let mut pairs = variables(&item.report_variables)?;
    pairs.extend(["from", "to"].into_iter().filter_map(|key| {
        let value = range[key].as_str().filter(|v| !v.is_empty())?;
        Some((key.to_owned(), value.to_owned()))
    }));
    if !tab.is_empty() {
        pairs.push(("dtab".into(), tab.into()));
    }
    let wanted = Wanted {
        width: 1000,
        height: 500,
        scale: scale.clamp(1, 3),
        dark,
        stacked,
        pairs,
        history: false,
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
        Error::new(
            StatusCode::BAD_GATEWAY,
            "The mail server did not take the report. Try again, or ask your administrator to check the mail settings",
        )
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
pub(crate) async fn send_due<F>(pool: &PgPool, deliver: impl Fn(Mail) -> F) -> Result<(), Error>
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
            // No person asks: data sources with label rules are read in full.
            match crate::data::unattended(compose(pool, org_id, &spec, &spec.recipients)).await {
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
async fn tables(
    pool: &PgPool,
    org_id: i64,
    item: &Item,
    settings: &branding::Settings,
) -> Result<(Vec<Table>, String, String), Error> {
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
        let id = panel["id"].as_u64();
        let listed = item
            .tables
            .as_ref()
            .is_none_or(|wanted| id.is_some_and(|id| wanted.contains(&id)));
        let first = found.len();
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
                found.push(Table {
                    in_pdf: listed,
                    ..failed(title, "This panel cannot be queried")
                });
                continue;
            }
        };
        if finish_panel(&mut results, &hidden, panel).is_err() {
            found.push(Table {
                in_pdf: listed,
                ..failed(title, "This panel cannot be transformed")
            });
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
        for table in &mut found[first..] {
            table.in_pdf = listed;
        }
    }
    let picked: Vec<String> = vars
        .list
        .iter()
        .filter(|variable| !variable.hidden && !variable.picked.is_empty())
        .map(|variable| {
            format!(
                "{} = {}",
                variable.name,
                variable.picked.join(", ").replace("$__all", "All")
            )
        })
        .collect();
    let printed = if picked.is_empty() {
        String::new()
    } else {
        let title = board["title"].as_str().unwrap_or_default();
        format!("{title}: {}", picked.join("; "))
    };
    let shown = format!("{} to {}", time(range.from), time(range.to));
    Ok((found, printed, shown))
}

fn failed(title: String, error: &str) -> Table {
    Table {
        title,
        head: vec!["error".into()],
        rows: vec![vec![error.into()]],
        in_pdf: true,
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
    Table {
        title,
        head,
        rows,
        in_pdf: true,
    }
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

/// The bytes of a CSV. UTF-16 with a byte order mark is what some spreadsheets need.
fn encoded(text: String, encoding: &str) -> (&'static str, Vec<u8>) {
    if encoding != "utf-16le" {
        return ("text/csv; charset=utf-8", text.into_bytes());
    }
    let units = std::iter::once(0xFEFF).chain(text.encode_utf16());
    ("text/csv; charset=utf-16", units.flat_map(u16::to_le_bytes).collect())
}

fn csv<'a>(tables: impl IntoIterator<Item = &'a Table>) -> String {
    let line = |cells: &[String]| cells.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(",") + "\r\n";
    tables
        .into_iter()
        .map(|table| {
            let rows: String = table.rows.iter().map(|row| line(row)).collect();
            line(std::slice::from_ref(&table.title)) + &line(&table.head) + &rows
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Render {
    /// Dashboard uids separated by commas.
    dashboards: String,
    title: Option<String>,
    orientation: Option<String>,
    #[serde(rename = "scaleFactor")]
    scale_factor: Option<u32>,
    layout: Option<String>,
    /// false for no tables, or the panel ids to list, separated by commas.
    include_tables: Option<String>,
}

/// The dashboards a download names, checked, with their numbers.
async fn render(
    pool: &PgPool,
    me: &Session,
    asked: &Render,
) -> Result<(Vec<Item>, branding::Settings, Vec<Part>), Error> {
    me.require_org_admin()?;
    let uids: Vec<&str> = asked.dashboards.split(',').filter(|uid| !uid.is_empty()).collect();
    if uids.is_empty() || uids.len() > MAX_DASHBOARDS {
        return Err(bad("Name 1 to 10 dashboards"));
    }
    let listed = match asked.include_tables.as_deref() {
        None | Some("" | "true") => None,
        Some("false") => Some(Vec::new()),
        Some(ids) => Some(
            ids.split(',')
                .map(str::parse)
                .collect::<Result<Vec<u64>, _>>()
                .map_err(|_| bad("includeTables is true, false or panel ids"))?,
        ),
    };
    let settings = branding::stored(pool, me.org_id).await?;
    let mut items = Vec::new();
    let mut parts = Vec::new();
    for uid in uids {
        let item = Item {
            dashboard: Board {
                uid: uid.to_owned(),
                name: String::new(),
            },
            tables: listed.clone(),
            ..Item::default()
        };
        parts.push(part(pool, me.org_id, &item, &settings, false).await?);
        items.push(item);
    }
    Ok((items, settings, parts))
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
    let (_, _, parts) = render(&pool, &me, &asked).await?;
    let text = csv(parts.iter().flat_map(|part| &part.tables));
    Ok(download("text/csv; charset=utf-8", "report.csv", text.into_bytes()))
}

async fn pdfs(me: Session, State(pool): State<PgPool>, Query(asked): Query<Render>) -> Result<Response, Error> {
    let layout = asked.layout.as_deref().unwrap_or_default();
    options(&json!({ "layout": layout }))?;
    let (items, settings, mut parts) = render(&pool, &me, &asked).await?;
    for (item, part) in items.iter().zip(&mut parts) {
        let dark = settings.pdf_theme == "dark";
        let scale = asked.scale_factor.unwrap_or(1);
        match pictures(&pool, me.org_id, item, dark, layout == "simple", scale).await {
            Ok(found) => part.pictures = found,
            Err(error) => part.tables.push(failed(item.dashboard.uid.clone(), &error.to_string())),
        }
    }
    let logo = branding::logo(&pool, me.org_id, &settings.branding.report_logo_url).await?;
    let look = Look {
        landscape: asked.orientation.as_deref() == Some("landscape"),
        settings: &settings,
        logo: logo.as_deref(),
    };
    let title = asked.title.as_deref().unwrap_or("Report");
    Ok(download("application/pdf", "report.pdf", pdf(title, &parts, &look)?))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use tower::ServiceExt as _;

    use super::{text::shown, *};
    use crate::{
        access::testing::{ROOT, USER, other_org, root, status, viewer},
        sso,
    };

    async fn text_of(pool: &PgPool, path: &str) -> (u16, String) {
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
        assert_eq!(text_of(&pool, "/api/reports/render/csvs?dashboards=d1").await.0, 404);
    }

    #[sqlx::test]
    async fn dashboards_render_as_csv_and_pdf(pool: PgPool) {
        board(&pool).await;
        let (status, csv) = text_of(&pool, "/api/reports/render/csvs?dashboards=d1").await;
        assert!(status == 200 && csv.starts_with("Board / Load (=1) ("), "{csv}");
        assert!(csv.lines().count() > 3, "{csv}");
        let (status, pdf) = text_of(&pool, "/api/reports/render/pdfs?dashboards=d1&title=(x)").await;
        // The dashboard is drawn, not only listed.
        assert!(pdf.contains("/Subtype /Image /Width 1000") && pdf.contains("/P Do"));
        assert!(status == 200 && pdf.starts_with("%PDF-1.4") && pdf.ends_with("%%EOF\n"));
        assert!(shown(&pdf).contains("(x)"), "{pdf}");
        let drawn = "/api/reports/render/pdfs?dashboards=d1&includeTables=false&scaleFactor=2";
        let (_, pdf) = text_of(&pool, drawn).await;
        assert!(pdf.contains("/Width 2000") && !shown(&pdf).contains("Load"), "{pdf}");
        let off = json!({ "pdfDashboardTitleEnabled": false, "pdfTimeRangeEnabled": false });
        root(&pool, "POST", "/api/reports/settings", off).await;
        let found = root(&pool, "GET", "/api/reports/settings", Value::Null).await;
        assert_eq!(found["pdfTimeRangeEnabled"], false);
        let (_, csv) = text_of(&pool, "/api/reports/render/csvs?dashboards=d1").await;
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
            "enableCsv": true, "urls": ["https://example.com/runbook", { "title": "Help", "url": "https://example.com/help" }],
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
                sent[0].body.contains("\nhttps://example.com/runbook\n"),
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

    #[sqlx::test]
    async fn options_change_the_mail_and_its_files(pool: PgPool) {
        board(&pool).await;
        let panel = |id: u64, title: &str| {
            json!({ "id": id, "title": title, "type": "timeseries", "datasource": { "uid": "t" },
                "gridPos": { "x": (id - 1) * 12, "y": 0, "w": 12, "h": 8 },
                "targets": [{ "refId": "A", "scenarioId": "random_walk" }] })
        };
        let variable = json!({ "name": "env", "type": "custom", "query": "prod,dev" });
        let second = json!({ "dashboard": { "uid": "d2", "title": "Two",
            "panels": [panel(1, "Kept"), panel(2, "Dropped")], "templating": { "list": [variable] } } });
        root(&pool, "POST", "/api/dashboards/db", second).await;
        let mail = |options: Value| {
            let pool = pool.clone();
            async move {
                let spec: Spec = serde_json::from_value(json!({ "name": "x", "formats": ["pdf", "csv"],
                    "dashboards": [{ "dashboard": { "uid": "d1" } },
                        { "dashboard": { "uid": "d2" }, "tables": [1] }],
                    "options": options }))
                .unwrap();
                compose(&pool, 1, &spec, "a@example.com").await.unwrap()
            }
        };
        let text = |data: &[u8]| String::from_utf8_lossy(data).into_owned();
        let plain = mail(json!({})).await;
        assert_eq!(plain.attachments.len(), 2);
        let (pdf, csv) = (text(&plain.attachments[0].2), text(&plain.attachments[1].2));
        // The chosen table is in the PDF, the CSV keeps all of them.
        assert!(
            shown(&pdf).contains("Two / Kept") && !shown(&pdf).contains("Two / Dropped"),
            "{pdf}"
        );
        assert!(csv.contains("Two / Dropped") && !shown(&pdf).contains("env = prod"));
        assert!(pdf.contains("/Width 1000 /Height 288 "), "{pdf}");
        let other = mail(json!({ "layout": "simple", "csvEncoding": "utf-16le",
            "pdfCombineOneFile": false, "pdfShowTemplateVariables": true }))
        .await;
        let names: Vec<&str> = other.attachments.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(names, ["report-1.pdf", "report-2.pdf", "report.csv"]);
        let pdf = text(&other.attachments[1].2);
        // Two panels one under the other instead of side by side.
        assert!(
            shown(&pdf).contains("Two: env = prod") && pdf.contains("/Width 1000 /Height 576 "),
            "{pdf}"
        );
        assert!(other.attachments[2].2.starts_with(&[0xFF, 0xFE, b'B', 0]));
        // Each tab of a tabbed dashboard is drawn.
        let mut tabbed = [panel(1, "One"), panel(2, "Other")];
        (tabbed[0]["tab"], tabbed[1]["tab"]) = (json!("a"), json!("b"));
        let third = json!({ "dashboard": { "uid": "d3", "title": "Tabs", "panels": tabbed } });
        root(&pool, "POST", "/api/dashboards/db", third).await;
        let spec: Spec = serde_json::from_value(json!({ "name": "x", "formats": ["image"],
            "dashboards": [{ "dashboard": { "uid": "d3" } }] }))
        .unwrap();
        let tabs = compose(&pool, 1, &spec, "a@example.com").await.unwrap();
        assert_eq!(tabs.attachments.len(), 2);
        for options in [json!({ "layout": "round" }), json!({ "csvEncoding": "ebcdic" })] {
            let report = json!({ "name": "x", "dashboards": [{ "dashboard": { "uid": "d1" } }], "options": options });
            assert_eq!(status(&pool, "POST", "/api/reports", ROOT, report).await, 400);
        }
        let (code, pdf) = text_of(
            &pool,
            "/api/reports/render/pdfs?dashboards=d2&layout=simple&includeTables=2",
        )
        .await;
        assert!(code == 200 && pdf.contains("/Height 576 ") && shown(&pdf).contains("Two / Dropped"));
        assert!(!shown(&pdf).contains("Two / Kept"), "{pdf}");
    }

    #[sqlx::test]
    async fn branding_reaches_the_pdf_and_the_mail(pool: PgPool) {
        board(&pool).await;
        viewer(&pool).await;
        let png = resvg::tiny_skia::Pixmap::new(40, 20).unwrap().encode_png().unwrap();
        let data = format!("data:image/png;base64,{}", STANDARD.encode(&png));
        let settings = json!({ "pdfHeaderEnabled": true, "pdfTheme": "dark", "footerFontFamily": "times",
            "embeddedImageTheme": "dark",
            "footerItems": [{ "type": "text", "value": "Secret (ops)", "color": "#ff0000", "fontWeight": "bold" },
                { "type": "pageNumber" }],
            "branding": { "reportLogoUrl": data, "emailLogoUrl": data, "emailFooterMode": "sent-by",
                "emailFooterText": "<b>Ops</b>", "emailFooterLink": "https://example.com/?a=\"1" } });
        root(&pool, "POST", "/api/reports/settings", settings).await;
        let found = root(&pool, "GET", "/api/reports/settings", Value::Null).await;
        assert_eq!(found["branding"]["reportLogoUrl"], "/api/reports/images/report-logo");
        let (code, image) = text_of(&pool, "/api/reports/images/report-logo").await;
        assert!(code == 200 && image.contains("PNG"));
        assert_eq!(
            status(&pool, "GET", "/api/reports/images/report-logo", USER, Value::Null).await,
            403
        );
        assert_eq!(text_of(&pool, "/api/reports/images/none").await.0, 404);

        let spec: Spec = serde_json::from_value(json!({ "name": "x", "formats": ["pdf"],
            "dashboards": [{ "dashboard": { "uid": "d1" } }] }))
        .unwrap();
        let mail = compose(&pool, 1, &spec, "a@example.com").await.unwrap();
        let pdf = String::from_utf8_lossy(&mail.attachments[0].2).into_owned();
        for part in [
            "/Times-Bold",
            "/L Do",
            "(Secret \\(ops\\)) Tj",
            "1.000 0.000 0.000 rg",
            "(Page 1 of ",
            "/B 10 Tf",
            " re f Q",
        ] {
            assert!(pdf.contains(part), "{part}: {pdf}");
        }
        assert_eq!(mail.picture, png);
        assert!(mail.body.contains("<b>Ops</b>\nhttps://example.com/"), "{}", mail.body);
        assert!(mail.html.contains("cid:alert") && mail.html.contains("&lt;b&gt;Ops") && !mail.html.contains("<b>"));
        assert!(mail.html.contains("a=&quot;1\""), "{}", mail.html);

        for wrong in [
            json!({ "pdfTheme": "pink" }),
            json!({ "footerItems": [{ "type": "script" }] }),
            json!({ "branding": { "emailFooterLink": "javascript:alert(1)" } }),
            json!({ "branding": { "reportLogoUrl": "file:///etc/passwd" } }),
            json!({ "branding": { "reportLogoUrl": "data:image/png;base64,aGVsbG8=" } }),
        ] {
            assert_eq!(status(&pool, "POST", "/api/reports/settings", ROOT, wrong).await, 400);
        }
        // Removing the logo removes the stored image.
        root(&pool, "POST", "/api/reports/settings", json!({})).await;
        assert_eq!(text_of(&pool, "/api/reports/images/report-logo").await.0, 404);
    }

    #[sqlx::test]
    async fn the_footer_font_and_the_theme_change_the_pdf(pool: PgPool) {
        board(&pool).await;
        let mut files = Vec::new();
        for (theme, font, base) in [("light", "helvetica", "/Helvetica"), ("dark", "times", "/Times-Roman")] {
            let settings = json!({ "pdfTheme": theme, "footerFontFamily": font, "pdfHeaderEnabled": true,
                "footerItems": [{ "type": "text", "value": "5 µs" }, { "type": "text", "value": "日本" }] });
            root(&pool, "POST", "/api/reports/settings", settings).await;
            let (_, pdf) = text_of(&pool, "/api/reports/render/pdfs?dashboards=d1&title=Ops").await;
            // What the chosen font can write stays in it, the rest comes from the embedded ones.
            assert!(pdf.contains(base) && pdf.contains("(5 \\265s) Tj") && shown(&pdf).contains("日本"));
            assert_eq!(pdf.contains(" re f Q"), theme == "dark");
            files.push(pdf);
        }
        assert!(!files[0].contains("/Times") && !files[1].contains("/Helvetica"));
    }

    /// 4 by 2 pixels.
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAASABIAAD/wAARCAACAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9sAQwAGBgYGBgYKBgYKDgoKCg4SDg4ODhIXEhISEhIXHBcXFxcXFxwcHBwcHBwcIiIiIiIiJycnJycsLCwsLCwsLCws/9sAQwEHBwcLCgsTCgoTLh8aHy4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4u/90ABAAB/9oADAMBAAIRAxEAPwDzqiiivjj+kT//2Q==";

    #[sqlx::test]
    async fn pdf_text_beyond_ascii_is_embedded_and_can_be_copied(pool: PgPool) {
        board(&pool).await;
        let panel = json!({ "title": "°µ€é 日本語", "type": "timeseries", "datasource": { "uid": "t" },
            "targets": [{ "refId": "A", "scenarioId": "random_walk" }] });
        let second = json!({ "dashboard": { "uid": "d2", "title": "Board", "panels": [panel] } });
        root(&pool, "POST", "/api/dashboards/db", second).await;
        let (code, pdf) = text_of(&pool, "/api/reports/render/pdfs?dashboards=d2").await;
        assert!(code == 200 && pdf.contains("/ToUnicode"), "text is not embedded");
        let text = shown(&pdf);
        assert!(text.contains("Board / °µ€é 日本語 ("), "{text}");
    }

    #[sqlx::test]
    async fn jpeg_and_svg_logos_are_taken_by_their_bytes(pool: PgPool) {
        board(&pool).await;
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><script>alert(1)</script><rect width="40" height="20"/></svg>"#;
        for data in [JPEG.to_owned(), STANDARD.encode(svg)] {
            // The declared type says nothing, the bytes decide.
            let settings = json!({ "branding": { "reportLogoUrl": format!("data:image/png;base64,{data}") } });
            assert_eq!(
                status(&pool, "POST", "/api/reports/settings", ROOT, settings).await,
                200
            );
            let (code, image) = text_of(&pool, "/api/reports/images/report-logo").await;
            assert!(code == 200 && image.contains("PNG") && !image.contains("alert"));
        }
    }
}
