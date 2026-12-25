//! Dashboard pages: the list, one dashboard over a time range, and the panel editor.
//! Dependencies: dashboards (API handlers), data::query (panel data), ui::chart.
//! Main functions: router. Side effects: The editor saves dashboards through the dashboard API.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::SystemTime,
};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use chrono::{
    DateTime, Datelike as _, Days, Months, NaiveDate, NaiveDateTime, TimeDelta, TimeZone as _, Timelike as _,
};
use chrono_tz::Tz;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub(super) use super::table::cells;
use super::{Base, Chart, Kind, Series, Shell, chart::clock, failed, open, page, problem, query_fields, table};
use super::{
    chart::{Event, Exemplar},
    conditions,
    events::{self, Toggle},
    files,
    follow::{self, Follow},
    image::escape,
    layout,
    links::{self, Link},
    markdown,
    options::Options,
    panels, saved_queries, saved_views, starters,
    variables::{self, Variable},
};
use crate::platform;
use crate::{
    AppState, access,
    dashboards::{defaults, folders, library, preferences, schema_v2, search, store, templates},
    data::query::{Range, configure, duration, finish_panel, run_for},
    error::Error,
    frame::{Frame, Values},
    session::Session,
    stars,
};

pub(super) const QUICK: [(&str, &str); 6] = [
    ("15m", "15 min"),
    ("1h", "1 hour"),
    ("6h", "6 hours"),
    ("24h", "24 hours"),
    ("7d", "7 days"),
    ("30d", "30 days"),
];
pub(super) const REFRESH: [&str; 5] = ["10s", "30s", "1m", "5m", "15m"];
/// Panel types the editor offers.
pub(super) const TYPES: [(&str, &str); 29] = [
    ("timeseries", "Line over time"),
    ("barchart", "Bars"),
    ("stat", "Latest value"),
    ("table", "Table"),
    ("text", "Text"),
    ("gauge", "Gauge"),
    ("bargauge", "Bar gauge"),
    ("piechart", "Pie chart"),
    ("histogram", "Histogram"),
    ("heatmap", "Heatmap"),
    ("state-timeline", "State timeline"),
    ("logs", "Logs"),
    ("alertlist", "Alert list"),
    ("annolist", "Annotation list"),
    ("dashlist", "Dashboard list"),
    ("news", "News feed"),
    ("logstable", "Log table"),
    ("debug", "Debug"),
    ("live", "Live messages"),
    ("status-history", "Status history"),
    ("trend", "Trend over a number"),
    ("candlestick", "Candlestick"),
    ("xychart", "XY chart"),
    ("traces", "Trace"),
    ("flamegraph", "Flame graph"),
    ("nodeGraph", "Node graph"),
    ("canvas", "Canvas"),
    ("geomap", "Map"),
    ("row", "Row heading over the panels below"),
];
const MAX_PANELS: usize = 50;
const MAX_SERIES: usize = 20;
/// Rows of a table that become a value each.
const MAX_ROWS: usize = 1000;
const MAX_HITS: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/dashboards", get(list))
        .route("/dashboards/f/{folder}", get(folder))
        .route("/dashboards/f/{folder}/{slug}", get(folder_slug))
        .route("/dashboard/new", get(new_form).post(create))
        .route("/dashboard/new-with-ds/{source}", get(new_form).post(create))
        .route("/d/{uid}", get(view))
        .route("/d/{uid}/{slug}", get(view_slug))
        .route("/d-solo/{uid}", get(solo))
        .route("/d-solo/{uid}/{slug}", get(solo_slug))
        .route("/dashboard/export/{uid}", get(export))
        .route("/d/{uid}/panel/{panel}", get(edit_form).post(edit))
        .route("/d/{uid}/publish", axum::routing::post(publish))
        .route("/grid.css", get(grid_sheet))
        .merge(snapshot::router())
}

/// Where the panels of a page stand, as a stylesheet: the page may not carry `style` attributes.
async fn grid_sheet(Query(asked): Query<HashMap<String, String>>) -> Response {
    let css = match asked.get("auto") {
        Some(spec) => layout::auto_sheet(spec),
        None => layout::sheet(asked.get("p").map_or("", String::as_str)),
    };
    match css {
        Some(css) => (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            css,
        )
            .into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// The address of the stylesheet for these panels, empty when there is nothing to place.
pub(super) fn placing(base: &Base, panels: &[PanelView]) -> String {
    let spec: Vec<String> = panels.iter().map(|p| p.at.map(|n| n.to_string()).join(".")).collect();
    match spec.is_empty() {
        true => String::new(),
        false => base.url(&format!("/grid.css?p={}", spec.join("-"))),
    }
}

// ---- list

#[derive(Template)]
#[template(path = "dashboards.html")]
struct List {
    shell: Shell,
    query: String,
    tag: String,
    heading: String,
    folders: Vec<Hit>,
    /// Opened last by this person, only where the list is long enough to need it.
    recent: Vec<Hit>,
    boards: Vec<Hit>,
    cut: bool,
    can_edit: bool,
    /// The folder being shown, empty for the whole list.
    folder: String,
    folder_starred: bool,
    /// Given to this person or their teams by name, on the whole list only.
    shared: super::browse::Shared,
    /// Where ticked entries may be moved, for editors.
    places: Vec<super::folders::Choice>,
}

#[derive(Default)]
struct Hit {
    uid: String,
    title: String,
    url: String,
    folder: String,
    folder_url: String,
    tags: Vec<String>,
    starred: bool,
    /// Titles of panels that made it a match.
    panels: Vec<String>,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn hit(item: &Value) -> Hit {
    Hit {
        uid: text(&item["uid"]),
        title: text(&item["title"]),
        url: text(&item["url"]),
        folder: text(&item["folderTitle"]),
        folder_url: item["folderUid"]
            .as_str()
            .map(|uid| format!("/dashboards/f/{uid}"))
            .unwrap_or_default(),
        tags: item["tags"].as_array().into_iter().flatten().map(text).collect(),
        starred: item["isStarred"].as_bool().unwrap_or_default(),
        panels: item["panels"].as_array().into_iter().flatten().map(text).collect(),
    }
}

const RECENT: usize = 5;

/// The dashboards this person opened last, newest first.
async fn recent(me: Session, pool: PgPool) -> Result<Vec<Hit>, Error> {
    let uids = search::viewed(&pool, &me, RECENT as i64).await?;
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let wanted = uids.iter().map(|uid| ("dashboardUIDs".to_owned(), uid.clone()));
    let Json(found) = search::search(me, State(pool), Query(wanted.collect())).await?;
    let mut hits: Vec<Hit> = found.as_array().into_iter().flatten().map(hit).collect();
    hits.sort_by_key(|hit| uids.iter().position(|uid| *uid == hit.uid));
    Ok(hits)
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    listing(base, pool, me, (params, pairs), None).await
}

async fn folder(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
    Query(pairs): Query<Vec<(String, String)>>,
    Path(folder): Path<String>,
) -> Response {
    listing(base, pool, me, (params, pairs), Some(folder)).await
}

async fn folder_slug(
    base: Extension<Base>,
    pool: State<PgPool>,
    me: Result<Session, Error>,
    params: Query<HashMap<String, String>>,
    pairs: Query<Vec<(String, String)>>,
    Path((uid, _)): Path<(String, String)>,
) -> Response {
    folder(base, pool, me, params, pairs, Path(uid)).await
}

async fn listing(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    (params, pairs): (HashMap<String, String>, Vec<(String, String)>),
    folder: Option<String>,
) -> Response {
    let (mut shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    shell.keep(&pairs);
    let param = |name: &str| params.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let (query, tag) = (param("query"), param("tag"));
    let can_edit = me.require_editor().is_ok();
    let mut wanted = vec![
        ("query".to_owned(), query.clone()),
        ("tag".to_owned(), tag.clone()),
        ("limit".to_owned(), (MAX_HITS + 1).to_string()),
    ];
    let mut heading = "Dashboards".to_owned();
    if let Some(uid) = &folder {
        // The folders handler decides who may see a folder and its title.
        heading = match folders::one(me.clone(), State(pool.clone()), Path(uid.clone())).await {
            Ok(Json(found)) => text(&found["title"]),
            Err(error) => return problem(base, error.status()),
        };
        wanted.push(("folderUIDs".to_owned(), uid.clone()));
    }
    if !query.is_empty() {
        wanted.push(("panels".to_owned(), "true".to_owned()));
    }
    let found = match search::search(me.clone(), State(pool.clone()), Query(wanted)).await {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    let items = found.as_array().map(Vec::as_slice).unwrap_or_default();
    let of = |kind: &str| items.iter().filter(|i| i["type"] == kind).map(hit).collect::<Vec<_>>();
    let (mut folders, mut boards) = (of("dash-folder"), of("dash-db"));
    // Folders are navigation, a tag filter is about dashboards.
    if !tag.is_empty() {
        folders.clear();
    }
    let cut = items.len() > MAX_HITS;
    boards.truncate(MAX_HITS);
    let starred = match stars::starred(&pool, &me, "folder").await {
        Ok(starred) => starred,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    folders.sort_by_key(|f| !starred.contains(&f.uid));
    let whole = query.is_empty() && tag.is_empty() && folder.is_none();
    let recent = if whole && boards.len() > RECENT {
        match recent(me.clone(), pool.clone()).await {
            Ok(recent) => recent,
            Err(error) => return problem(base, error.status()),
        }
    } else {
        Vec::new()
    };
    let mut recent = recent;
    let shared = match whole {
        true => super::browse::shared_with(&pool, &me).await,
        false => Ok(Default::default()),
    };
    let shared = match shared {
        Ok(shared) => shared,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let places = match can_edit {
        true => super::folders::choices(&pool, &me).await,
        false => Ok(Vec::new()),
    };
    let places = match places {
        Ok(places) => places,
        Err(error) => return problem(base, error.status()),
    };
    let kept = shell.carried("?");
    for hit in folders.iter_mut().chain(&mut recent).chain(&mut boards) {
        hit.url.push_str(&kept);
        if !hit.folder_url.is_empty() {
            hit.folder_url.push_str(&kept);
        }
    }
    page(
        StatusCode::OK,
        &List {
            shell,
            query,
            tag,
            heading,
            folders,
            recent,
            boards,
            cut,
            can_edit,
            shared,
            places,
            folder_starred: folder.as_ref().is_some_and(|uid| starred.contains(uid)),
            folder: folder.unwrap_or_default(),
        },
    )
}

// ---- new dashboard

#[derive(Template)]
#[template(path = "new.html")]
struct New {
    shell: Shell,
    title: String,
    error: String,
    /// Ready-made dashboards: (form value, name, what it shows, source name).
    starters: Vec<(String, &'static str, &'static str, String)>,
    /// Templates of the org as (id, name).
    templates: Vec<(i64, String)>,
}

/// The starters of the sources this account may query, or of `only` one of them.
async fn starters_for(
    pool: &PgPool,
    me: &Session,
    only: Option<&str>,
) -> Vec<(String, &'static str, &'static str, String)> {
    let Ok(sources) = sources(pool, me).await else {
        return Vec::new();
    };
    sources
        .iter()
        .filter(|s| s.usable && only.is_none_or(|uid| s.uid == uid))
        .flat_map(|s| {
            let offered = starters::offered(&s.kind).iter();
            offered.map(|(id, name, what)| (format!("{id}:{}", s.uid), *name, *what, s.name.clone()))
        })
        .collect()
}

async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    source: Option<Path<String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let starters = starters_for(&pool, &me, source.as_ref().map(|Path(uid)| uid.as_str())).await;
    let templates = match templates::list(&pool, me.org_id).await {
        Ok(templates) => templates,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    page(
        StatusCode::OK,
        &New {
            shell,
            title: String::new(),
            error: String::new(),
            starters,
            templates,
        },
    )
}

async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    source: Option<Path<String>>,
    Query(asked): Query<HashMap<String, String>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let title = form.get("title").cloned().unwrap_or_default();
    let filtered = match default_filters(&pool, me.org_id).await {
        Ok(variables) => variables,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    if let Some((id, uid)) = form.get("starter").and_then(|s| s.split_once(':')) {
        let found = match sources(&pool, &me).await {
            Ok(found) => found,
            Err(error) => return problem(base, error.status()),
        };
        let source = found.iter().find(|s| s.uid == uid && s.usable);
        let Some(dashboard) = source.and_then(|s| starters::build(id, &s.uid, &s.kind)) else {
            return problem(base, StatusCode::NOT_FOUND);
        };
        let save = store::Save {
            dashboard,
            folder_uid: None,
            folder_id: None,
            message: None,
            overwrite: false,
        };
        return match store::save(me, State(pool), Json(save)).await {
            Ok(Json(saved)) => Redirect::to(&base.url(&format!("/d/{}", text(&saved["uid"])))).into_response(),
            Err(error) => problem(base, error.status()),
        };
    }
    let id = |name: &str| form.get(name).and_then(|id| id.parse::<i64>().ok());
    if let Some(id) = id("forget") {
        return match templates::remove(&pool, &me, id).await {
            Ok(()) => Redirect::to(&base.url("/dashboard/new")).into_response(),
            Err(error) => problem(base, error.status()),
        };
    }
    let mut dashboard = match id("template") {
        Some(id) => match templates::take(&pool, &me, id).await {
            Ok(mut kept) => {
                kept["title"] = json!(title);
                kept
            }
            Err(error) => return problem(base, error.status()),
        },
        None => json!({ "title": title, "panels": [], "layout": { "kind": "AutoGridLayout" },
                        "templating": { "list": filtered } }),
    };
    if form.contains_key("draft") {
        dashboard["draft"] = json!(true);
    }
    // `?folder=` makes it there, with that folder's defaults.
    let folder = asked.get("folder").filter(|uid| !uid.is_empty()).cloned();
    if let Err(error) = defaults::new_dashboard(&pool, &me, folder.as_deref(), &mut dashboard).await {
        return problem(base, Error::from(error).status());
    }
    let save = store::Save {
        dashboard,
        folder_uid: folder,
        folder_id: None,
        message: None,
        overwrite: false,
    };
    match store::save(me, State(pool), Json(save)).await {
        Ok(Json(saved)) => {
            let mut to = format!("/d/{}", text(&saved["uid"]));
            if let Some(Path(source)) = source {
                to = format!("{to}/panel/new?source={}", encode(&source));
            }
            Redirect::to(&base.url(&to)).into_response()
        }
        Err(error) => page(
            error.status(),
            &New {
                shell,
                title,
                error: error.to_string(),
                starters: Vec::new(),
                templates: Vec::new(),
            },
        ),
    }
}

/// What a new dashboard starts with when its default source can filter and group.
async fn default_filters(pool: &PgPool, org_id: i64) -> Result<Vec<Value>, sqlx::Error> {
    let found: Option<(String, String)> =
        sqlx::query_as("SELECT uid, kind FROM data_source WHERE org_id = $1 AND is_default")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    Ok(found
        .filter(|(_, kind)| kind == "prometheus" || kind == "loki")
        .map(|(uid, kind)| {
            let source = json!({ "uid": uid, "type": kind });
            vec![
                json!({ "name": "filters", "label": "Filters", "type": "adhoc", "datasource": source }),
                json!({ "name": "groupby", "label": "Group by", "type": "groupby", "datasource": source }),
            ]
        })
        .unwrap_or_default())
}

/// Takes a draft into the lists and the search.
async fn publish(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (_, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let done = async {
        let mut found = load(&pool, &me, uid.clone()).await?;
        let mut dashboard = found["dashboard"].take();
        if let Some(map) = dashboard.as_object_mut() {
            map.remove("draft");
        }
        // The folder stays: a save without one would move the dashboard to the top level.
        let save = store::Save {
            dashboard,
            folder_uid: found["meta"]["folderUid"].as_str().map(str::to_owned),
            folder_id: None,
            message: Some("Published".into()),
            overwrite: false,
        };
        store::save(me.clone(), State(pool.clone()), Json(save)).await
    };
    match done.await {
        Ok(_) => Redirect::to(&base.url(&format!("/d/{}", encode(&uid)))).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

// ---- time range

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The `from`, `to` and name of each offered range, from `time_picker.quick_ranges` when set.
pub(super) async fn quick_ranges(pool: &PgPool) -> Vec<(String, String, String)> {
    let own = platform::stored(pool, "time_picker.quick_ranges").await;
    own.and_then(|text| platform::quick_ranges(&text)).unwrap_or_else(|| {
        QUICK
            .iter()
            .map(|(span, label)| (format!("now-{span}"), "now".to_owned(), (*label).to_owned()))
            .collect()
    })
}

/// The `from`, `to` and name of the ranges a dashboard offers in place of the usual ones.
fn own_ranges(listed: &Value) -> Option<Vec<(String, String, String)>> {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let ranges: Vec<_> = listed
        .as_array()?
        .iter()
        .filter_map(|r| {
            let (from, to) = (text(&r["from"])?, text(&r["to"])?);
            let name = text(&r["display"]).unwrap_or_else(|| format!("{from} to {to}"));
            Some((from, to, name))
        })
        .take(30)
        .collect();
    (!ranges.is_empty()).then_some(ranges)
}

/// `now`, `now-6h`, epoch milliseconds, or `YYYY-MM-DDTHH:MM...` read as UTC.
pub(super) fn instant(value: &str, now: i64) -> Option<i64> {
    if let Some(rest) = value.strip_prefix("now") {
        if rest.is_empty() {
            return Some(now);
        }
        let ago = duration(rest.strip_prefix('-')?)?;
        return now.checked_sub(i64::try_from(ago.as_millis()).ok()?);
    }
    if let Ok(ms) = value.parse() {
        return Some(ms);
    }
    // A date with a zone, or a bare one read as UTC.
    if let Ok(dated) = DateTime::parse_from_rfc3339(value) {
        return Some(dated.timestamp_millis());
    }
    let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M").ok()?;
    Some(naive.and_utc().timestamp_millis())
}

pub(super) struct When {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) range: Range,
    pub(super) refresh: &'static str,
    pub(super) bad: bool,
}

/// The refresh that follows how much time is shown.
pub(super) const AUTO: &str = "auto";
/// Refresh steps a dashboard may offer.
const STEPS: [&str; 10] = ["5s", "10s", "30s", "1m", "5m", "15m", "30m", "1h", "2h", "1d"];

pub(super) fn named(zone: &str) -> Option<Tz> {
    if zone.eq_ignore_ascii_case("utc") {
        return Some(Tz::UTC);
    }
    // "browser" and "" name no zone the server knows.
    zone.parse().ok()
}

/// The zone calendar times are counted in: the dashboard's, else the user's, else the org's.
pub(super) async fn zone(pool: &PgPool, me: &Session, board: &Value) -> Result<Option<Tz>, Error> {
    let Json(mine) = preferences::mine(me.clone(), State(pool.clone())).await?;
    let Json(org) = preferences::org(me.clone(), State(pool.clone())).await?;
    let chosen = [&board["timezone"], &mine["timezone"], &org["timezone"]]
        .into_iter()
        .find_map(|zone| named(zone.as_str()?));
    match chosen {
        Some(zone) => Ok(Some(zone)),
        // What the server shows people and dashboards that chose nothing.
        None => {
            let default = platform::stored(pool, "date_formats.default_timezone").await;
            Ok(default.and_then(|zone| named(&zone)))
        }
    }
}

/// Where the days, weeks and fiscal years of a dashboard start.
#[derive(Clone, Copy)]
pub(super) struct Calendar {
    zone: Tz,
    /// Days after Monday.
    week_start: u32,
    /// Months after January.
    fiscal_start: u32,
}

impl Calendar {
    fn of(board: &Value, zone: Tz) -> Self {
        Self {
            zone,
            week_start: match board["weekStart"].as_str() {
                Some("saturday") => 5,
                Some("sunday") => 6,
                _ => 0,
            },
            fiscal_start: (board["fiscalYearStartMonth"].as_u64().unwrap_or(0) % 12) as u32,
        }
    }

    /// A wall clock time of the zone as epoch milliseconds.
    fn at(self, local: NaiveDateTime) -> Option<i64> {
        // A clock change can skip the time itself, then the hour after it counts.
        let later = || local.checked_add_signed(TimeDelta::hours(1));
        let found = self.zone.from_local_datetime(&local).earliest();
        let found = found.or_else(|| self.zone.from_local_datetime(&later()?).earliest());
        Some(found?.timestamp_millis())
    }

    /// The first moment of the `unit` holding `ms`, or with `end` its last one.
    fn round(self, ms: i64, unit: &str, end: bool) -> Option<i64> {
        let local = DateTime::from_timestamp_millis(ms)?
            .with_timezone(&self.zone)
            .naive_local();
        let day = local.date();
        let month_start = |months: i64| {
            let (year, month) = (months.div_euclid(12), months.rem_euclid(12));
            NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month as u32 + 1, 1)
        };
        let months = i64::from(day.year()) * 12 + i64::from(day.month0());
        let fiscal = i64::from(self.fiscal_start);
        let span = |length: i64| {
            let shift = if unit.starts_with('f') { fiscal } else { 0 };
            let first = (months - shift).div_euclid(length) * length + shift;
            Some((month_start(first)?, month_start(first + length)?))
        };
        let midnight = |date: NaiveDate| date.and_hms_opt(0, 0, 0);
        let (from, next) = match unit {
            "m" | "h" => {
                let minute = if unit == "m" { local.minute() } else { 0 };
                let from = day.and_hms_opt(local.hour(), minute, 0)?;
                let length = if unit == "m" {
                    TimeDelta::minutes(1)
                } else {
                    TimeDelta::hours(1)
                };
                (from, from.checked_add_signed(length)?)
            }
            "d" => (midnight(day)?, midnight(day.succ_opt()?)?),
            "w" => {
                let into = (day.weekday().num_days_from_monday() + 7 - self.week_start) % 7;
                let first = day.checked_sub_days(Days::new(into.into()))?;
                (midnight(first)?, midnight(first.checked_add_days(Days::new(7))?)?)
            }
            _ => {
                let (first, next) = span(match unit {
                    "M" => 1,
                    "Q" | "fQ" => 3,
                    "y" | "Y" | "fy" | "fY" => 12,
                    _ => return None,
                })?;
                (midnight(first)?, midnight(next)?)
            }
        };
        if end { Some(self.at(next)? - 1) } else { self.at(from) }
    }

    /// `ms` moved by a count and a unit such as `1M`. Days and longer keep the time on the clock.
    fn shifted(self, ms: i64, by: &str, ahead: bool) -> Option<i64> {
        let split = by.find(|c: char| !c.is_ascii_digit())?;
        let count: u32 = by[..split].parse().ok()?;
        let (months, days) = match &by[split..] {
            "M" => (1, 0),
            "Q" | "fQ" => (3, 0),
            "y" | "Y" | "fy" | "fY" => (12, 0),
            "w" => (0, 7),
            "d" => (0, 1),
            _ => {
                let length = i64::try_from(duration(by)?.as_millis()).ok()?;
                return ms.checked_add(if ahead { length } else { -length });
            }
        };
        let (months, days) = (
            Months::new(count.checked_mul(months)?),
            Days::new(u64::from(count) * days),
        );
        let local = DateTime::from_timestamp_millis(ms)?
            .with_timezone(&self.zone)
            .naive_local();
        self.at(match ahead {
            true => local.checked_add_months(months)?.checked_add_days(days)?,
            false => local.checked_sub_months(months)?.checked_sub_days(days)?,
        })
    }

    /// `now` with any steps after it, such as `now/w`, `now-1y/fy` or `now/d+8h`, else a typed date.
    fn instant(self, value: &str, now: i64, end: bool) -> Option<i64> {
        let Some(mut steps) = value.strip_prefix("now") else {
            return self.typed(value, end).or_else(|| instant(value, now));
        };
        let mut at = now;
        while let Some(sign) = steps.chars().next() {
            let rest = steps.get(1..)?;
            let (step, after) = rest.split_at(rest.find(['+', '-', '/']).unwrap_or(rest.len()));
            at = match sign {
                '/' => self.round(at, step, end)?,
                '+' | '-' => self.shifted(at, step, sign == '+')?,
                _ => return None,
            };
            steps = after;
        }
        Some(at)
    }

    /// A typed date without a zone is a time of the dashboard's zone. A day alone counts whole.
    fn typed(self, value: &str, end: bool) -> Option<i64> {
        let value = value.replacen('T', " ", 1);
        if let Ok(day) = NaiveDate::parse_from_str(&value, "%Y-%m-%d") {
            return self.round(self.at(day.and_hms_opt(0, 0, 0)?)?, "d", end);
        }
        let read = |form| NaiveDateTime::parse_from_str(&value, form).ok();
        self.at(["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M"].into_iter().find_map(read)?)
    }
}

/// The address wins over what the dashboard stores, which wins over the last 6 hours.
pub(super) fn when(params: &HashMap<String, String>, board: &Value, now: i64, zone: Option<Tz>) -> When {
    let pick = |name: &str, stored: &Value, default: &str| {
        let given = params.get(name).map(|v| v.trim()).filter(|v| !v.is_empty());
        match given.or(stored.as_str()).unwrap_or(default) {
            // `13h` alone is the last 13 hours.
            ago if duration(ago).is_some() => format!("now-{ago}"),
            given => given.to_owned(),
        }
    };
    let mut from = pick("from", &board["time"]["from"], "now-6h");
    let mut to = pick("to", &board["time"]["to"], "now");
    // A moment and how much to show around it, both in milliseconds.
    let number = |name: &str| params.get(name).and_then(|v| v.parse::<i64>().ok());
    if let Some((middle, window)) = number("time").zip(number("time.window")) {
        (from, to) = (
            middle.saturating_sub(window / 2).to_string(),
            middle.saturating_add(window / 2).to_string(),
        );
    }
    let calendar = Calendar::of(board, zone.unwrap_or(Tz::UTC));
    // A dashboard may end a little before now, for data that arrives late.
    let delay = board["timepicker"]["nowDelay"].as_str().and_then(duration);
    let end = match delay {
        Some(delay) if to == "now" => now - i64::try_from(delay.as_millis()).unwrap_or(0),
        _ => now,
    };
    let parsed = calendar
        .instant(&from, now, false)
        .zip(calendar.instant(&to, end, true));
    // The query layer refuses anything outside this.
    let valid = parsed.filter(|&(a, b)| 0 <= a && a < b && b < 100_000_000_000_000);
    let bad = valid.is_none();
    if bad {
        (from, to) = ("now-6h".into(), "now".into());
    }
    let (a, b) = valid.unwrap_or((now - 6 * 3_600_000, now));
    let wanted = match params.get("refresh") {
        Some(value) => value.as_str(),
        None => board["refresh"].as_str().unwrap_or_default(),
    };
    let refresh = STEPS.into_iter().chain([AUTO]).find(|r| *r == wanted);
    let refresh = refresh.unwrap_or_default();
    When {
        from,
        to,
        range: Range { from: a, to: b },
        refresh,
        bad,
    }
}

/// The refresh steps this server allows.
pub(super) async fn steps(pool: &PgPool) -> Vec<&'static str> {
    let fastest = platform::stored(pool, "dashboards.min_refresh_interval").await;
    let fastest = fastest.and_then(|v| crate::alerting::duration(&v)).unwrap_or(5);
    let often_enough = |step: &&str| crate::alerting::duration(step).is_some_and(|s| s >= fastest);
    STEPS.into_iter().filter(often_enough).collect()
}

/// Keeps values that are safe inside a query string.
pub(super) fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---- panels

/// One panel ready to draw: `html` is escaped by the template that made it.
pub(super) struct PanelView {
    pub(super) width: u64,
    /// Column, row, width and height on the 24 column grid.
    pub(super) at: [u64; 4],
    /// Charts carry their own heading.
    pub(super) heading: Option<String>,
    pub(super) title: String,
    pub(super) html: String,
    pub(super) errors: Vec<String>,
    pub(super) notes: Vec<String>,
    pub(super) edit: Option<String>,
    /// A row heading: the address that opens or closes it, and whether it is open.
    pub(super) row: Option<(String, bool)>,
    pub(super) links: Vec<Link>,
    /// The address that shows this panel alone.
    pub(super) alone: Option<String>,
    /// As high as its content needs.
    pub(super) grows: bool,
    /// Whether its queries returned anything, `None` when it asked for nothing.
    pub(super) has_data: Option<bool>,
    pub(super) actions: Vec<panels::actions::Button>,
    /// Where Explore opens its queries.
    pub(super) explore: Option<String>,
    /// The names its results use, for linking them elsewhere.
    pub(super) fields: Vec<String>,
    /// What the panel says about itself.
    pub(super) about: String,
}

impl PanelView {
    /// Something drawn elsewhere, in the place of a panel.
    pub(super) fn drawn(html: String, errors: Vec<String>) -> Self {
        Self {
            width: 24,
            at: [0, 0, 24, 8],
            heading: None,
            title: String::new(),
            html,
            errors,
            notes: Vec::new(),
            edit: None,
            row: None,
            links: Vec::new(),
            alone: None,
            grows: true,
            has_data: None,
            actions: Vec::new(),
            explore: None,
            fields: Vec::new(),
            about: String::new(),
        }
    }

    pub(super) fn has_menu(&self) -> bool {
        self.row.is_none()
            && (self.alone.is_some() || self.edit.is_some() || self.explore.is_some() || !self.links.is_empty())
    }
}

#[derive(Template)]
#[template(
    source = "<div class=\"prose\">{% if let Some(html) = html %}{{ html|safe }}{% else %}<pre>{{ raw }}</pre>{% endif %}</div>",
    ext = "html"
)]
struct Prose<'a> {
    /// Safe markup, code has none.
    html: Option<String>,
    raw: &'a str,
}

/// All panels in reading order, with the ones folded into rows.
pub fn panels(board: &Value) -> Vec<&Value> {
    let mut top: Vec<&Value> = board["panels"].as_array().into_iter().flatten().collect();
    top.sort_by_key(|p| (p["gridPos"]["y"].as_u64(), p["gridPos"]["x"].as_u64()));
    top.into_iter()
        .flat_map(|p| std::iter::once(p).chain(p["panels"].as_array().into_iter().flatten()))
        .collect()
}

/// The data source a new or unspecified query goes to.
pub async fn default_source(pool: &PgPool, org_id: i64) -> Result<Option<String>, Error> {
    let uid = sqlx::query_scalar("SELECT uid FROM data_source WHERE org_id = $1 AND is_default")
        .bind(org_id)
        .fetch_optional(pool)
        .await?;
    Ok(uid)
}

/// The panel's targets as query API objects, and the refIds that are not to be drawn.
pub fn queries(panel: &Value, default: Option<&str>, range: Range) -> (Vec<Value>, Vec<String>) {
    let mut hidden = Vec::new();
    let queries = panel["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, target)| {
            let mut query = target.as_object()?.clone();
            let ref_id = query
                .entry("refId")
                .or_insert_with(|| json!(char::from(b'A' + (i % 26) as u8).to_string()));
            if query_hidden(target) {
                hidden.push(text(ref_id));
            }
            if !query.get("datasource").is_some_and(|d| !d.is_null()) {
                let source = match &panel["datasource"] {
                    Value::Null => json!({ "uid": default }),
                    source => source.clone(),
                };
                query.insert("datasource".into(), source);
            }
            // The panel's own query options, then the defaults.
            let points = panel["maxDataPoints"].as_i64().filter(|n| *n > 0).unwrap_or(200);
            let least = panel["interval"].as_str().and_then(duration);
            let least = least.map_or(1000, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX).max(1));
            query.entry("maxDataPoints").or_insert(json!(points));
            // How long the answer of this panel may be kept, where the source keeps answers.
            if let Some(ttl) = panel["queryCachingTTL"].as_i64().filter(|ttl| *ttl > 0) {
                query.insert("queryCachingTTL".into(), json!(ttl));
            }
            query
                .entry("intervalMs")
                .or_insert(json!(((range.to - range.from) / points).max(least)));
            Some(Value::Object(query))
        })
        .collect();
    (queries, hidden)
}

/// The panel's `timeCompare` as written and in milliseconds.
fn compared(panel: &Value) -> Option<(String, i64)> {
    let written = panel["timeCompare"].as_str()?.trim();
    let written = written.strip_prefix("now-").unwrap_or(written);
    let back = i64::try_from(duration(written)?.as_millis()).ok()?;
    (back > 0).then(|| (written.to_owned(), back))
}

/// An earlier answer placed on the present time axis, its series told apart by name.
fn moved_forward(mut frame: Frame, by: i64, said: &str) -> Frame {
    let name = frame.name.clone();
    for field in &mut frame.fields {
        match &mut field.values {
            Values::Time(times) => times.iter_mut().for_each(|t| *t = t.map(|t| t + by)),
            Values::Number(_) if !field.labels.is_empty() => {
                field.labels.insert("earlier".into(), said.to_owned());
            }
            Values::Number(_) => {
                let shown = match field.name.eq_ignore_ascii_case("value") && !name.is_empty() {
                    true => &name,
                    false => &field.name,
                };
                field.name = format!("{shown} ({said} earlier)");
            }
            _ => {}
        }
    }
    frame
}

fn query_hidden(target: &Value) -> bool {
    target["hide"].as_bool().unwrap_or_default()
}

/// The exemplars among the frames, as points of a chart.
pub(super) fn observed(frames: &[(String, Frame)], root: Option<&str>) -> Vec<Exemplar> {
    let mut out = Vec::new();
    for (_, frame) in frames.iter().filter(|(_, frame)| frame.exemplar) {
        // A series turned into exemplars has its own column names.
        let columns = || frame.fields.iter().map(|f| &f.values);
        let times = columns().find_map(|v| if let Values::Time(v) = v { Some(v) } else { None });
        let values = columns().find_map(|v| if let Values::Number(v) = v { Some(v) } else { None });
        let (Some(times), Some(values)) = (times, values) else {
            continue;
        };
        for (row, (time, value)) in times.iter().zip(values).enumerate() {
            let (Some(time), Some(value)) = (time, value) else {
                continue;
            };
            let mut text = format!("Exemplar {value}");
            let mut link = None;
            for field in &frame.fields {
                let Values::Text(cells) = &field.values else {
                    continue;
                };
                let Some(Some(cell)) = cells.get(row) else {
                    continue;
                };
                match field.name.as_str() {
                    "link" if cell.starts_with('/') => link = root.map(|root| format!("{root}{cell}")),
                    "link" => link = Some(cell.clone()),
                    name => text.push_str(&format!("\n{name}: {cell}")),
                }
            }
            out.push(Exemplar {
                at: time / 1000,
                value: *value,
                text,
                link,
            });
        }
    }
    out
}

/// Whether a panel shows every value instead of one per series.
pub(super) fn lists_values(panel: &Value) -> bool {
    panel["options"]["reduceOptions"]["values"] == true
}

/// The numeric columns as series. A table without times gives its last row, or with `each` a series
/// per row, named by its first text.
pub(super) fn series_of(frames: &[(String, Frame)], at: i64, needs_time: bool, each: bool) -> Vec<Series> {
    let mut out = Vec::new();
    // The query each series came from, for names that two of them share.
    let mut from: Vec<&str> = Vec::new();
    for (ref_id, frame) in frames.iter().filter(|(_, frame)| !frame.exemplar) {
        let times = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        });
        if times.is_none() && needs_time {
            continue;
        }
        let numbers = frame.fields.iter().filter(|f| matches!(f.values, Values::Number(_)));
        let alone = numbers.count() == 1;
        let names = frame.fields.iter().find_map(|f| match &f.values {
            Values::Text(names) => Some(names),
            _ => None,
        });
        for field in &frame.fields {
            let Values::Number(values) = &field.values else {
                continue;
            };
            let labels: Vec<String> = field.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let generic = field.name.eq_ignore_ascii_case("value");
            let name = if !labels.is_empty() {
                labels.join(", ")
            } else if generic && !frame.name.is_empty() {
                frame.name.clone()
            } else {
                field.name.clone()
            };
            if each && times.is_none() {
                let row = |(i, value): (usize, &Option<f64>)| Series {
                    row_of: Some(field.name.clone()),
                    name: match names.and_then(|names| names.get(i)?.as_deref()) {
                        Some(row) if alone => row.to_owned(),
                        Some(row) => format!("{row} {name}"),
                        None => format!("{name} {}", i + 1),
                    },
                    points: vec![(at / 1000, *value)],
                };
                out.extend(values.iter().enumerate().take(MAX_ROWS).map(row));
                from.resize(out.len(), ref_id);
                continue;
            }
            let mut column = None;
            let points = match times {
                Some(times) => times
                    .iter()
                    .zip(values)
                    .filter_map(|(t, v)| Some(((*t)? / 1000, *v)))
                    .collect(),
                // A table without times is reduced over all its rows. The times only keep their
                // order, the last one stands for the end of the range.
                None => {
                    let kept = &values[values.len().saturating_sub(MAX_ROWS)..];
                    column = (kept.len() > 1).then(|| field.name.clone());
                    let first = at / 1000 + 1 - kept.len() as i64;
                    kept.iter().enumerate().map(|(i, v)| (first + i as i64, *v)).collect()
                }
            };
            out.push(Series {
                row_of: column,
                name,
                points,
            });
            from.push(ref_id);
        }
    }
    let mut queries: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (series, ref_id) in out.iter().zip(&from) {
        queries.entry(&series.name).or_default().insert(ref_id);
    }
    let shared: Vec<bool> = out.iter().map(|s| queries[s.name.as_str()].len() > 1).collect();
    for ((series, ref_id), shared) in out.iter_mut().zip(from).zip(shared) {
        if shared {
            series.name = format!("{ref_id}: {}", series.name);
        }
    }
    out
}

/// Runs a panel's queries and draws it. Whatever cannot be shown is said on the panel.
pub(super) async fn draw(
    pool: PgPool,
    org_id: i64,
    account: (i64, String),
    panel: Value,
    range: Range,
    id: String,
) -> PanelView {
    let page = table::Page::default();
    draw_marked(pool, org_id, account, panel, range, id, (&[], &page)).await
}

/// `draw` on a page with an address, so that logs can link to other times.
pub(super) async fn draw_paged(
    pool: PgPool,
    org_id: i64,
    account: (i64, String),
    panel: Value,
    range: Range,
    id: String,
    page: table::Page,
) -> PanelView {
    draw_marked(pool, org_id, account, panel, range, id, (&[], &page)).await
}

/// `draw` with the annotations that belong on the panel.
pub(super) async fn draw_marked(
    pool: PgPool,
    org_id: i64,
    account: (i64, String),
    panel: Value,
    range: Range,
    id: String,
    shown: (&[Event], &table::Page),
) -> PanelView {
    // A page without an address of its own, such as a public dashboard, has no session to read
    // uploaded pictures with, so they come inside it.
    let alone = shown.1.root.is_none();
    let mut view = draw_panel(pool.clone(), org_id, account, panel, range, id, shown).await;
    if alone {
        view.html = files::inline(&pool, org_id, view.html, false).await;
    }
    view
}

/// Draws the series of this name with a dashed line.
fn dashed(panel: &mut Value, name: &str) {
    let change = json!({ "matcher": { "id": "byName", "options": name }, "properties": [
        { "id": "custom.lineStyle", "value": { "fill": "dash" } } ] });
    match panel["fieldConfig"]["overrides"].as_array_mut() {
        Some(list) => list.push(change),
        None => panel["fieldConfig"]["overrides"] = json!([change]),
    }
}

async fn draw_panel(
    pool: PgPool,
    org_id: i64,
    account: (i64, String),
    mut panel: Value,
    range: Range,
    id: String,
    (events, page): (&[Event], &table::Page),
) -> PanelView {
    let title = text(&panel["title"]);
    let kind = panel["type"].as_str().unwrap_or("timeseries").to_owned();
    let mut view = PanelView {
        width: panel["gridPos"]["w"].as_u64().unwrap_or(12).clamp(1, 24),
        at: ["x", "y", "w", "h"].map(|key| panel["gridPos"][key].as_u64().unwrap_or(0)),
        heading: Some(title.clone()),
        title: title.clone(),
        html: String::new(),
        errors: Vec::new(),
        notes: Vec::new(),
        edit: None,
        row: None,
        links: Vec::new(),
        about: crate::ui::markdown::render(&text(&panel["description"])),
        alone: None,
        grows: false,
        has_data: None,
        actions: Vec::new(),
        explore: None,
        fields: Vec::new(),
    };
    let (range, moved) = conditions::panel_range(&panel, range, chrono::Utc::now().timestamp_millis());
    view.notes.extend(moved);
    let chart_kind = match kind.as_str() {
        "timeseries" | "graph" => Some(Kind::Line),
        "barchart" => Some(Kind::Bar),
        "stat" => Some(Kind::Stat),
        "table" => None,
        kind if panels::draws(kind) => None,
        // A text written once for every row needs the rows, so it goes on to the queries.
        "text" if panel["options"]["renderMode"] == "perRow" => None,
        kind if panels::LISTS.contains(&kind) => {
            let listing = panels::Listing {
                pool: &pool,
                me: Session {
                    account_id: account.0,
                    org_role: account.1,
                    org_id,
                    is_admin: false,
                    email: String::new(),
                    name: String::new(),
                },
                id: &id,
                title: &title,
                panel: &panel,
                range,
            };
            match panels::list(kind, &listing).await {
                Ok(html) => (view.heading, view.html) = (None, html),
                Err(error) => view.errors.push(error.to_string()),
            }
            return view;
        }
        "row" => {
            view.width = 24;
            return view;
        }
        "text" => {
            let (raw, html) = markdown::panel(&panel);
            // Uploaded pictures are under the address this server is reached at.
            let html = match page.root.as_deref() {
                Some(root) => html.map(|h| h.replace("src=\"/files/", &format!("src=\"{root}/files/"))),
                None => html,
            };
            match (Prose { html, raw }).render() {
                Ok(html) => view.html = html,
                Err(error) => view.errors.push(error.to_string()),
            }
            return view;
        }
        other => {
            view.errors.push(format!("Zenith cannot draw {other} panels yet."));
            return view;
        }
    };
    let results = async {
        let default = default_source(&pool, org_id).await?;
        let (queries, hidden) = queries(&panel, default.as_deref(), range);
        access::require_sources(&pool, org_id, account.0, &account.1, &queries).await?;
        let viewer = Session {
            account_id: account.0,
            org_role: account.1.clone(),
            org_id,
            is_admin: false,
            email: String::new(),
            name: String::new(),
        };
        let follow = match ["table", "logs", "logstable", "traces"].contains(&kind.as_str()) {
            // Explore names its panels after itself.
            true => {
                let exploring = id.starts_with("explore");
                follow::load(&pool, &viewer, &queries, range, page.root.as_deref(), exploring).await?
            }
            false => Follow::default(),
        };
        let mut results = run_for(&pool, &viewer, queries, range).await?;
        // The same queries a while ago, drawn over the present. A time chart that offers the choice
        // draws them its own way below.
        if let Some((said, back)) = compared(&panel).filter(|_| !compare::offered(&panel)) {
            let before = Range {
                from: (range.from - back).max(0),
                to: (range.to - back).max(1),
            };
            let (earlier, _) = self::queries(&panel, default.as_deref(), before);
            for (ref_id, outcome) in run_for(&pool, &viewer, earlier, before).await? {
                if let (Ok(frames), Some(Ok(now))) = (outcome, results.get_mut(&ref_id)) {
                    now.extend(frames.into_iter().map(|frame| moved_forward(frame, back, &said)));
                }
            }
        }
        follow::derive(&follow, &mut results);
        let found = finish_panel(&mut results, &hidden, &panel)
            .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "A transformation of this panel failed"))?;
        // The same queries over the earlier period, when the panel compares. A query that fails
        // there is left out, its error is already shown for this period.
        let now = chrono::Utc::now().timestamp_millis();
        let mut before = None;
        if let Some((moved, forward)) = compare::chosen(&panel, page)
            .filter(|_| matches!(kind.as_str(), "timeseries" | "graph"))
            .and_then(|span| compare::earlier(&span, range, now))
        {
            let (queries, hidden) = self::queries(&panel, default.as_deref(), moved);
            let mut old = run_for(&pool, &viewer, queries, moved).await?;
            let _ = finish_panel(&mut old, &hidden, &panel);
            before = Some((old, forward));
        }
        Ok::<(BTreeMap<_, _>, _, _, _), Error>((results, found, follow, before))
    };
    let (results, found, follow, before) = match results.await {
        Ok(results) => results,
        Err(error) => {
            view.errors.push(error.to_string());
            return view;
        }
    };
    configure(&mut panel, found);
    let page = &table::Page {
        query: page.query.clone(),
        root: page.root.clone(),
        follow,
    };
    let mut frames = Vec::new();
    for (ref_id, outcome) in results {
        match outcome {
            Ok(list) => frames.extend(list.into_iter().map(|frame| (ref_id.clone(), frame))),
            Err(error) => view.errors.push(format!("Query {ref_id}: {error}")),
        }
    }
    view.notes.extend(frames.iter().filter_map(|(_, f)| f.notice.clone()));
    for field in frames.iter().flat_map(|(_, frame)| &frame.fields) {
        if !view.fields.contains(&field.name) && view.fields.len() < 200 {
            view.fields.push(field.name.clone());
        }
    }
    let filled = |f: &Frame| f.fields.first().is_some_and(|c| c.values.len() > 0);
    view.has_data = Some(frames.iter().any(|(_, f)| filled(f)));
    // A panel whose every query failed has nothing to draw, "no data" would mislead.
    if frames.is_empty() && !view.errors.is_empty() {
        return view;
    }
    let most = platform::stored(&pool, "dashboards.panel_series_limit").await;
    let most = most.and_then(|n| n.parse().ok()).unwrap_or(MAX_SERIES);
    let rendered = match chart_kind {
        None if panels::draws(&kind) || kind == "text" => {
            let mut series = series_of(&frames, range.to, false, lists_values(&panel));
            if series.len() > most {
                view.notes.push(format!("Showing {most} of {} series.", series.len()));
                series.truncate(most);
            }
            view.heading = None;
            // Never what the stored panel says, these are addresses this server made.
            let mut panel = panel.clone();
            if let Some(map) = panel.as_object_mut() {
                map.remove("__tiles");
                map.remove("__geojson");
                map.remove("__events");
            }
            if matches!(
                kind.as_str(),
                "candlestick" | "heatmap" | "state-timeline" | "status-history"
            ) {
                panel["__events"] = events.iter().map(|e| json!([e.from, e.to, e.text])).collect();
            }
            if kind == "geomap" {
                panel["__geojson"] = panels::geolayers::fetch(&panel).await;
            }
            if kind == "geomap"
                && let Some(root) = page.root.as_deref()
                && let Some(found) = panels::geomap::basemap(&pool, root, &panel).await
            {
                panel["__tiles"] = found;
            }
            panels::draw(&panels::Panel {
                page,
                id: &id,
                title: &title,
                unit: "",
                json: &panel,
                series: &series,
                frames: &frames,
                range: (range.from, range.to),
            })
        }
        Some(Kind::Bar) if panels::has_categories(&panel, &frames) => {
            view.heading = None;
            let options = Options::read(&panel).with(&frames, page.root.as_deref());
            panels::categories(&id, &title, "", &panel, &frames, options)
        }
        Some(chart_kind) => {
            let timed = matches!(chart_kind, Kind::Line | Kind::Bar);
            let mut series = series_of(&frames, range.to, timed, lists_values(&panel));
            if series.is_empty() && timed && !frames.is_empty() {
                view.notes
                    .push("No time and number columns to plot, a table panel can show this.".into());
            }
            if series.len() > most {
                view.notes.push(format!("Showing {most} of {} series.", series.len()));
                series.truncate(most);
            }
            view.heading = None;
            panels::transformed(&panel, &mut series);
            let mut compared = None;
            if chart_kind == Kind::Line && compare::offered(&panel) {
                let mut old = Vec::new();
                if let Some((results, forward)) = before {
                    let frames: Vec<(String, Frame)> = results
                        .into_iter()
                        .filter_map(|(id, list)| Some(list.ok()?.into_iter().map(move |f| (id.clone(), f))))
                        .flatten()
                        .collect();
                    old = series_of(&frames, range.to, true, false);
                    old.truncate(most);
                    panels::transformed(&panel, &mut old);
                    old.iter_mut()
                        .flat_map(|s| &mut s.points)
                        .for_each(|point| point.0 += forward);
                }
                let written = Options::read(&panel);
                let number = |v| written.number(v);
                compared = compare::view(&panel, page, &series, &old, number).ok();
                for mut earlier in old {
                    earlier.name.push_str(" (earlier)");
                    dashed(&mut panel, &earlier.name);
                    series.push(earlier);
                }
            }
            let facets = panels::faceted(&id, &panel, page, &mut series);
            Chart {
                id,
                title,
                unit: String::new(),
                kind: chart_kind,
                series,
                options: Options::read(&panel).with(&frames, page.root.as_deref()),
            }
            .render_marked(events, &observed(&frames, page.root.as_deref()))
            .map(|html| html + &facets.unwrap_or_default() + &compared.unwrap_or_default())
        }
        None => match frames.first() {
            Some(_) => table::draw(&id, &panel, &frames, &Options::read(&panel), page),
            None => Chart {
                id,
                title,
                unit: String::new(),
                kind: Kind::Table,
                series: vec![],
                options: Options::default(),
            }
            .render()
            .inspect(|_| {
                view.heading = None;
            }),
        },
    };
    // What a chart shows can filter the dashboard, where an ad hoc filter reaches its source.
    let rendered = rendered.and_then(|html| {
        let reached = panel["__adhoc"][0].as_str().filter(|_| page.root.is_some());
        let Some(variable) = reached else {
            return Ok(html);
        };
        let groups = panel["__adhoc"][1] == true;
        Ok(html + &panels::narrow::list(&kind, (variable, groups), page, &frames)?)
    });
    match rendered {
        Ok(html) => view.html = html,
        Err(error) => view.errors.push(error.to_string()),
    }
    view
}

/// Closes the gaps that panels hidden for their data leave.
fn float_up(panels: &mut [PanelView]) {
    let mut placed: Vec<layout::Placed> = panels
        .iter()
        .map(|view| {
            let [x, _, w, h] = view.at;
            layout::Placed {
                panel: json!({ "gridPos": { "x": x, "w": w, "h": h } }),
                row: view.row.clone(),
                rule: None,
                hidden: false,
            }
        })
        .collect();
    layout::compact(&mut placed);
    for (view, placed) in panels.iter_mut().zip(placed) {
        view.at = ["x", "y", "w", "h"].map(|key| placed.panel["gridPos"][key].as_u64().unwrap_or(0));
    }
}

/// The pane beside one panel. Empty choices keep what the panel says.
struct Pane {
    /// The rest of the address, kept when the pane is applied.
    kept: Vec<(String, String)>,
    kind: String,
    legend: String,
    stack: String,
    diagnostics: String,
}

/// Lays the choices of the `show-` address parameters over a panel.
fn shown_as(panel: &mut Value, params: &HashMap<String, String>) {
    let chosen = |key: &str, known: &[&str]| params.get(key).filter(|v| known.contains(&v.as_str())).cloned();
    if let Some(kind) = chosen("show-type", &["timeseries", "barchart", "stat", "table"]) {
        panel["type"] = json!(kind);
    }
    if let Some(legend) = chosen("show-legend", &["bottom", "right", "hidden"]) {
        panel["options"]["legend"]["showLegend"] = json!(legend != "hidden");
        if legend != "hidden" {
            panel["options"]["legend"]["placement"] = json!(legend);
        }
    }
    if let Some(stack) = chosen("show-stack", &["none", "normal", "percent"]) {
        panel["fieldConfig"]["defaults"]["custom"]["stacking"]["mode"] = json!(stack);
    }
}

// ---- view

#[derive(Template)]
#[template(path = "dashboard.html")]
struct View {
    /// The zone typed dates are read in, the browser's own when nothing names one.
    zone: Option<&'static str>,
    editor: bool,
    share: Share,
    settings: String,
    /// Each annotation query with the address that flips it.
    annotations: Vec<(Toggle, String)>,
    links: Vec<Link>,
    /// Links to dashboards picked by tag: (title, folded into a menu, links).
    tagged: Vec<(String, bool, Vec<Link>)>,
    manage: String,
    shell: Shell,
    title: String,
    path: String,
    from: String,
    to: String,
    refresh: &'static str,
    /// (label, address, current)
    quick: Vec<(String, String, bool)>,
    refreshes: Vec<&'static str>,
    /// What the automatic refresh comes to for this range.
    paced: &'static str,
    /// The ranges before and after this one, a wider and a narrower one.
    moves: [String; 4],
    /// Other ways to look at the page: (label, its keys, address).
    looks: Vec<(&'static str, &'static str, String)>,
    /// All panels share the height of the screen.
    fit: bool,
    /// The way back from one panel to the whole dashboard.
    whole: Option<String>,
    /// Kiosk mode without the controls.
    bare: bool,
    /// Whether the time range and the refresh are offered.
    timing: bool,
    /// How often the panels are read again, empty for never.
    every: &'static str,
    /// Calendar ranges: (label, address, current).
    calendar: Vec<(&'static str, String, bool)>,
    /// First and last time shown, in Unix seconds and as text.
    span: [(i64, String); 2],
    picker: bool,
    crosshair: bool,
    poll: String,
    updated: i64,
    updated_text: String,
    notes: Vec<&'static str>,
    /// The stylesheet that places the panels, empty when they just follow each other.
    sheet: String,
    /// The panels wrap as equal boxes.
    auto: bool,
    /// Every tab as (name, address, open).
    tabs: Vec<(String, String, bool)>,
    panels: Vec<PanelView>,
    /// Panels the rules hide, as (title, editor address).
    left_out: Vec<(String, String)>,
    pane: Option<Pane>,
    /// The download of the whole dashboard's queries and errors.
    diagnostics: String,
    views: Vec<saved_views::View>,
    /// (uid, title) of the notebooks the panel shown alone can go into.
    notebooks: Vec<(String, String)>,
    /// That panel's id and where to send it.
    take: Option<(String, String)>,
    views_action: String,
    chosen_now: String,
    /// The live socket, its channel and the version this page shows, to tell of saves by others.
    saves: String,
    channel: String,
    version: i64,
    /// Kept out of lists until published.
    draft: bool,
    publish: String,
    can_edit: bool,
    variables: Vec<Variable>,
    /// The `var-` parameters, kept by the range and refresh forms.
    picked: Vec<(String, String)>,
}

impl View {
    /// The name of the range shown, `None` for one without a name.
    fn range_name(&self) -> Option<&str> {
        let quick = self.quick.iter().map(|(label, _, current)| (label.as_str(), current));
        let calendar = self.calendar.iter().map(|(label, _, current)| (*label, current));
        quick
            .chain(calendar)
            .find(|(_, current)| **current)
            .map(|(label, _)| label)
    }
}

/// Addresses that give this page, or a part of it, to someone else.
struct Share {
    link: String,
    /// The same in a named theme: (label, address).
    themed: [(&'static str, String); 2],
    export: String,
    image: String,
    /// How much this dashboard is used.
    insights: String,
    /// The page that makes a snapshot, for editors.
    snapshot: Option<String>,
    /// The form of a new scheduled report of this view, for org admins.
    report: Option<String>,
    /// For a single panel: the code of a frame around it and the address of its picture.
    frame: Option<(String, String)>,
    /// For a single panel: the form of a new alert rule on its query.
    rule: Option<String>,
}

#[derive(Template)]
#[template(path = "solo.html")]
struct Solo {
    shell: Shell,
    title: String,
    full: String,
    poll: String,
    every: &'static str,
    updated: i64,
    updated_text: String,
    notes: Vec<&'static str>,
    /// The stylesheet that places the panels, empty when they just follow each other.
    sheet: String,
    /// The panels wrap as equal boxes.
    auto: bool,
    panels: Vec<PanelView>,
}

/// The dashboard JSON and its meta, through the API handler so it is read the same way.
async fn load(pool: &PgPool, me: &Session, uid: String) -> Result<Value, Error> {
    let Json(found) = store::one(me.clone(), State(pool.clone()), Path(uid)).await?;
    Ok(found)
}

/// One panel as its dashboard shows it now, its variables filled in, and the time it shows.
pub(super) async fn panel_now(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    id: u64,
    pairs: &[(String, String)],
) -> Result<(Value, When), Error> {
    let mut found = load(pool, me, uid.to_owned()).await?;
    let board = &mut found["dashboard"];
    library::expand(pool, me, board).await?;
    crate::data::query::borrow_panels(board);
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    let when = when(&params, board, now_ms(), zone(pool, me, board).await?);
    let vars = variables::resolve(pool, me, board, pairs, when.range).await?;
    let panel = panels(board).into_iter().find(|p| p["id"].as_u64() == Some(id));
    let panel = panel.ok_or(Error::new(StatusCode::NOT_FOUND, "Panel not found"))?;
    Ok((vars.apply(panel), when))
}

async fn view_slug(
    base: Extension<Base>,
    pool: State<PgPool>,
    me: Result<Session, Error>,
    params: Query<Vec<(String, String)>>,
    Path((uid, _)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    view(base, pool, me, params, Path(uid), headers).await
}

/// The page's address without some of its parameters.
fn without(path: &str, pairs: &[(String, String)], left_out: &[&str]) -> String {
    let kept = pairs.iter().filter(|(key, _)| !left_out.contains(&key.as_str()));
    let kept: Vec<String> = kept.map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect();
    format!("{path}?{}", kept.join("&"))
}

/// The page's address with one parameter set to `value`.
fn flip(path: &str, pairs: &[(String, String)], key: &str, value: &str) -> String {
    let mut query: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k != key)
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect();
    query.push(format!("{key}={value}"));
    format!("{path}?{}", query.join("&"))
}

async fn view(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(pairs): Query<Vec<(String, String)>>,
    Path(uid): Path<String>,
    headers: HeaderMap,
) -> Response {
    screen(base, pool, me, pairs, uid, false, headers.contains_key("hx-request")).await
}

/// One panel without the page around it, for a frame or a wall screen.
async fn solo(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(pairs): Query<Vec<(String, String)>>,
    Path(uid): Path<String>,
) -> Response {
    screen(base, pool, me, pairs, uid, true, true).await
}

async fn solo_slug(
    base: Extension<Base>,
    pool: State<PgPool>,
    me: Result<Session, Error>,
    params: Query<Vec<(String, String)>>,
    Path((uid, _)): Path<(String, String)>,
) -> Response {
    solo(base, pool, me, params, Path(uid)).await
}

/// The dashboard as a file, without the id that only means something here.
async fn export(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let found = match me {
        Ok(me) => load(&pool, &me, uid).await,
        Err(error) => Err(error),
    };
    let mut board = match found {
        Ok(mut found) => found["dashboard"].take(),
        Err(error) => return problem(base, error.status()),
    };
    if let Some(map) = board.as_object_mut() {
        map.remove("id");
    }
    let name: String = text(&board["uid"])
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
        .collect();
    board = match asked.get("schema").map(String::as_str) {
        Some("v1") => schema_v2::version_one(&board),
        Some("v2") => schema_v2::version_two(&board),
        _ => board,
    };
    let attached = |kind| {
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}.{kind}\""),
        )
    };
    if asked.get("format").is_some_and(|f| f == "yaml") {
        return match serde_yaml_ng::to_string(&board) {
            Ok(file) => {
                let headers = [(header::CONTENT_TYPE, "application/yaml".to_owned()), attached("yaml")];
                (headers, file).into_response()
            }
            Err(_) => problem(base, StatusCode::INTERNAL_SERVER_ERROR),
        };
    }
    ([attached("json")], Json(board)).into_response()
}

async fn screen(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    pairs: Vec<(String, String)>,
    uid: String,
    solo: bool,
    // A refresh of an open page or a frame, which is not another view.
    polled: bool,
) -> Response {
    let (mut shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    shell.keep(&pairs);
    let mut found = match load(&pool, &me, uid.clone()).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    if let Err(error) = library::expand(&pool, &me, &mut found["dashboard"]).await {
        return problem(base, Error::from(error).status());
    }
    if !solo {
        // For the recently viewed list. A lost note must not take the page down with it.
        let noted = sqlx::query(
            "INSERT INTO dashboard_view (account_id, dashboard_id)
             SELECT $1, id FROM dashboard WHERE org_id = $2 AND uid = $3
             ON CONFLICT (account_id, dashboard_id) DO UPDATE SET viewed_at = now()",
        )
        .bind(me.account_id)
        .bind(me.org_id)
        .bind(&uid)
        .execute(&pool)
        .await;
        if let Err(error) = noted {
            tracing::warn!(%error, "could not note the dashboard view");
        }
    }
    let mut drawn = found["dashboard"].clone();
    crate::data::query::borrow_panels(&mut drawn);
    let now = now_ms();
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    // An address may name the zone and ask for the page without the menu around it.
    if let Some(zone) = params.get("timezone") {
        drawn["timezone"] = json!(zone);
    }
    let board = &drawn;
    shell.kiosk = params.get("kiosk").is_some_and(|v| v != "false" && v != "0");
    let kiosk = shell.kiosk;
    let fit = params.contains_key("fit") || params.contains_key("autofitpanels");
    // A playlist or a frame can leave out parts of the controls.
    let shows =
        ["hideTimePicker", "hideVariables", "hideLinks"].map(|part| !params.contains_key(&format!("_dash.{part}")));
    let fixed_zone = match zone(&pool, &me, board).await {
        Ok(zone) => zone,
        Err(error) => return problem(base, error.status()),
    };
    let mut when = when(&params, board, now, fixed_zone);
    let ranges = quick_ranges(&pool).await;
    let allowed = steps(&pool).await;
    let often_enough = |step: &str| allowed.contains(&step);
    if when.refresh != AUTO && !often_enough(when.refresh) {
        when.refresh = "";
    }
    let vars = match variables::resolve(&pool, &me, board, &pairs, when.range).await {
        Ok(vars) => vars,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let can_edit = me.require_editor().is_ok();
    // A dashboard may ask not to offer editing, its settings stay reachable to undo that.
    let offer_edits = can_edit && board["editable"] != false;

    // `viewPanel` shows one panel of the page, `panelId` is what a frame asks for.
    let only = params.get(if solo { "panelId" } else { "viewPanel" });
    let mut all = match only {
        None if solo => return problem(base, StatusCode::NOT_FOUND),
        None => layout::arrange(board, &vars, &params, MAX_PANELS + 1, when.range),
        Some(only) => {
            let wanted = only.parse::<u64>().ok();
            let found = panels(board)
                .into_iter()
                .find(|p| p["id"].as_u64() == wanted && p["type"] != "row");
            let Some(found) = found.filter(|_| wanted.is_some()) else {
                return problem(base, StatusCode::NOT_FOUND);
            };
            let mut panel = vars.apply(found);
            panel["gridPos"]["w"] = json!(24);
            shown_as(&mut panel, &params);
            // Asked for by itself, a panel shows whatever its rules say.
            vec![layout::Placed {
                panel,
                row: None,
                rule: None,
                hidden: false,
            }]
        }
    };
    let one = only.cloned();
    let mut notes = Vec::new();
    if when.bad {
        notes.push("That time range is not valid, showing the last 6 hours.");
    }
    if all.len() > MAX_PANELS {
        notes.push("Only the first 50 panels are shown.");
        all.truncate(MAX_PANELS);
    }
    let rows: Vec<String> = all.iter().filter_map(|p| Some(p.row.as_ref()?.0.clone())).collect();
    // What the rules leave out. Editors still need a way to each of them.
    let mut left_out = Vec::new();
    all.retain(|placed| {
        let id = placed.panel["id"].as_u64().filter(|_| offer_edits && !solo);
        if let Some(id) = id.filter(|_| placed.hidden) {
            left_out.push((text(&placed.panel["title"]), base.url(&format!("/d/{uid}/panel/{id}"))));
        }
        !placed.hidden
    });
    let route = if solo { "d-solo" } else { "d" };
    let path = base.url(&format!("/{route}/{uid}"));
    let time = format!("from={}&to={}", encode(&when.from), encode(&when.to));
    let chosen: Vec<String> = pairs
        .iter()
        .filter(|(key, _)| key.starts_with("var-"))
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect();
    let chosen = chosen.join("&");
    let rooted = |path: &str| base.url(path);
    let here = links::Here {
        base: &rooted,
        time: &time,
        vars: &chosen,
    };
    let (toggles, found) = events::load(&pool, &me, &uid, board, &vars, when.range, &params).await;
    let annotations = toggles
        .into_iter()
        .map(|t| {
            let url = flip(&path, &pairs, &t.key, if t.on { "off" } else { "on" });
            (t, url)
        })
        .collect();
    let asked = Arc::new(table::Page {
        query: pairs.clone(),
        root: Some(base.url("")),
        ..table::Page::default()
    });
    let bare: Vec<(String, String)> = pairs.iter().filter(|(k, _)| !table::owns(k)).cloned().collect();
    let explores = platform::stored(&pool, "explore.enabled").await.as_deref() != Some("false");
    let mut queried = 0;
    let mut running = tokio::task::JoinSet::new();
    // What panels that link elsewhere need to know about this page.
    let about = json!({ "base": base.url(""), "uid": uid, "query": format!("{time}&{chosen}") });
    for (i, placed) in all.into_iter().enumerate() {
        let layout::Placed {
            mut panel, row, rule, ..
        } = placed;
        panel["__page"] = about.clone();
        // Never what the stored panel says.
        panel["__adhoc"] = json!(vars.narrowing(&panel));
        queried += panel["targets"].as_array().map_or(0, Vec::len);
        let (pool, org_id, range) = (pool.clone(), me.org_id, when.range);
        let account = (me.account_id, me.org_role.clone());
        let edit = panel["id"]
            .as_u64()
            .filter(|_| offer_edits && !solo && row.is_none())
            .map(|id| base.url(&format!("/d/{uid}/panel/{id}")));
        let skipped = vars.not_applied(&panel);
        let grows = panel["autoHeight"] == true;
        let panel_links = links::list(&panel["links"], &here);
        // The heading of a row is a link that flips it, keeping the rest of the address.
        let row = row.map(|(key, open)| {
            let next = if open { "closed" } else { "open" };
            (flip(&path, &pairs, &key, next), open)
        });
        let alone = panel["id"]
            .as_u64()
            .filter(|_| one.is_none() && row.is_none())
            .map(|id| flip(&path, &bare, "viewPanel", &id.to_string()));
        let explore = panel["id"]
            .as_u64()
            .filter(|_| {
                explores && !solo && row.is_none() && panel["targets"].as_array().is_some_and(|t| !t.is_empty())
            })
            .map(|id| base.url(&format!("/explore/panel/{uid}/{id}?{time}&{chosen}")));
        let actions = panels::actions::buttons(&panel, &base.url(&format!("/d/{uid}")), &chosen);
        let id = panel["id"].as_i64();
        let marks: Vec<Event> = found.iter().filter(|e| e.shows_on(id)).cloned().collect();
        let asked = asked.clone();
        running.spawn(crate::data::inherit(async move {
            let shown = (marks.as_slice(), asked.as_ref());
            let mut view = draw_marked(pool, org_id, account, panel, range, format!("p{i}"), shown).await;
            view.edit = edit;
            view.row = row;
            view.links = panel_links;
            view.alone = alone;
            view.explore = explore;
            view.grows = grows;
            view.notes.extend(skipped);
            view.actions = actions;
            (i, view, rule)
        }));
    }
    let mut drawn = running.join_all().await;
    let (mut direct, mut tagged) = (Vec::new(), Vec::new());
    for item in board["links"].as_array().into_iter().flatten().take(MAX_PANELS) {
        let item = vars.apply(item);
        if item["type"] != "dashboards" {
            direct.extend(links::link(&item, &here));
            continue;
        }
        let tags = item["tags"].as_array().into_iter().flatten();
        let mut wanted: Vec<(String, String)> = tags.map(|tag| ("tag".to_owned(), text(tag))).collect();
        wanted.push(("type".to_owned(), "dash-db".to_owned()));
        // The search only returns what this account may see.
        let found = match search::search(me.clone(), State(pool.clone()), Query(wanted)).await {
            Ok(Json(found)) => found,
            Err(error) => return problem(base, error.status()),
        };
        let found: Vec<Link> = found
            .as_array()
            .into_iter()
            .flatten()
            .filter(|other| other["uid"] != uid.as_str())
            .filter_map(|other| {
                let mut entry = item.clone();
                entry["url"] = json!(format!("/d/{}", encode(other["uid"].as_str()?)));
                entry["title"] = other["title"].clone();
                links::link(&entry, &here)
            })
            .collect();
        if !found.is_empty() {
            let title = item["title"].as_str().filter(|t| !t.is_empty());
            let title = title.unwrap_or("Dashboards").to_owned();
            tagged.push((title, item["asDropdown"] == true, found));
        }
    }
    drawn.sort_by_key(|(i, ..)| *i);
    let failed_panels = drawn.iter().filter(|(_, view, _)| !view.errors.is_empty()).count();
    let used = sqlx::query(
        "INSERT INTO dashboard_usage (dashboard_id, day, views, queries, errors)
         SELECT id, current_date, $3, $4, $5 FROM dashboard WHERE org_id = $1 AND uid = $2
         ON CONFLICT (dashboard_id, day) DO UPDATE SET views = dashboard_usage.views + excluded.views,
             queries = dashboard_usage.queries + excluded.queries, errors = dashboard_usage.errors + excluded.errors",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(i64::from(!polled))
    .bind(queried as i64)
    .bind(failed_panels as i64)
    .execute(&pool)
    .await;
    if let Err(error) = used {
        tracing::warn!(%error, "could not count the use of the dashboard");
    }

    // Picked variables and opened rows travel with every link of this page.
    let carried = |key: &str| {
        key == "viewPanel"
            || key == "panelId"
            || ["dtab", "kiosk", "fit", "autofitpanels", "theme", "timezone"].contains(&key)
            || key.starts_with("show-")
            || key.starts_with("_dash.")
            || table::owns(key)
            || ["var-", "row-", "ann-"].iter().any(|p| key.starts_with(p))
    };
    let picked: String = pairs
        .iter()
        .filter(|(key, _)| carried(key))
        .map(|(key, value)| format!("&{}={}", encode(key), encode(value)))
        .collect();
    let keep = if when.refresh.is_empty() {
        String::new()
    } else {
        format!("&refresh={}", when.refresh)
    };
    let quick = own_ranges(&board["timepicker"]["quick_ranges"])
        .unwrap_or(ranges)
        .into_iter()
        .map(|(from, to, label)| {
            let current = when.from == from && when.to == to;
            let url = format!("{path}?from={}&to={}{keep}{picked}", encode(&from), encode(&to));
            (label, url, current)
        })
        .collect();
    let calendar = [
        ("Today", "now/d"),
        ("This week", "now/w"),
        ("This fiscal year", "now/fy"),
    ]
    .into_iter()
    .map(|(label, span)| {
        let current = when.from == span && when.to == span;
        let url = format!("{path}?from={span}&to={span}{keep}{picked}");
        (label, url, current)
    })
    .collect();
    let offered = &board["timepicker"]["refresh_intervals"];
    let refreshes = match offered.as_array().filter(|list| !list.is_empty()) {
        Some(list) => STEPS
            .into_iter()
            .filter(|step| list.iter().any(|v| v == step))
            .collect(),
        None => REFRESH.to_vec(),
    };
    let refreshes: Vec<&'static str> = refreshes.into_iter().filter(|step| often_enough(step)).collect();
    let poll = format!(
        "{path}?from={}&to={}{keep}{picked}",
        encode(&when.from),
        encode(&when.to)
    );
    let count = drawn.len();
    let mut panels: Vec<PanelView> = Vec::with_capacity(count);
    for (_, view, rule) in drawn {
        match rule {
            Some(rule) if !rule.shows(view.has_data) => {
                if let Some(edit) = view.edit {
                    left_out.push((view.title, edit));
                }
            }
            _ => panels.push(view),
        }
    }
    if panels.len() < count {
        float_up(&mut panels);
    }
    // One panel shown alone takes the whole page.
    let auto = layout::auto(board).filter(|_| one.is_none());
    let sheet = match (&one, &auto) {
        (Some(_), _) => String::new(),
        (None, Some(auto)) => base.url(&format!("/grid.css?auto={}", auto.spec())),
        (None, None) => placing(&base, &panels),
    };
    let auto = auto.is_some();
    let names = match one {
        Some(_) => Vec::new(),
        None => layout::tabs(board, &vars, when.range),
    };
    let tab = layout::open_tab(&names, &params).map(str::to_owned);
    let tabs: Vec<(String, String, bool)> = names
        .into_iter()
        .map(|name| {
            let url = flip(&path, &pairs, "dtab", &encode(&name));
            let current = tab.as_deref() == Some(&name);
            (name, url, current)
        })
        .collect();
    let width = params.get("width").and_then(|w| w.parse().ok()).unwrap_or(1000);
    let paced = controls::paced(when.range, width, &refreshes);
    // A moving time axis needs the data read again even when no refresh is chosen.
    let every = match when.refresh {
        AUTO => paced,
        "" if board["liveNow"] == true && when.to == "now" && often_enough("10s") => "10s",
        chosen => chosen,
    };
    let updated_text = format!("{} UTC", clock(now / 1000, true));
    if solo {
        let shell = Shell { user: None, ..shell };
        return page(
            StatusCode::OK,
            &Solo {
                shell,
                title: vars.title(&text(&board["title"])),
                full: base.url(&format!("/d/{uid}")),
                poll,
                every,
                updated: now / 1000,
                updated_text,
                notes,
                sheet,
                auto,
                panels,
            },
        );
    }
    // Times are fixed in a shared address, so that it shows the same data later.
    let fixed = format!("from={}&to={}{picked}", when.range.from, when.range.to);
    let times = [("from", when.range.from), ("to", when.range.to)].map(|(key, ms)| (key.to_owned(), ms.to_string()));
    let kept = pairs.iter().filter(|(key, _)| carried(key) && key != "theme").cloned();
    let frozen: Vec<(String, String)> = times.into_iter().chain(kept).collect();
    let views = match saved_views::list(&pool, &me, &uid, &path).await {
        Ok(views) => views,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    // What the address says now, which is what saving a view keeps.
    let chosen_now = format!("from={}&to={}{keep}{picked}", encode(&when.from), encode(&when.to));
    // One panel shown alone can be copied into a notebook.
    let notebooks: Vec<(String, String)> = match &one {
        Some(_) if can_edit => super::notebooks::writable(&pool, &me).await.unwrap_or_default(),
        _ => Vec::new(),
    };
    let take = one.clone().filter(|_| !notebooks.is_empty());
    let take = take.map(|panel| (panel, base.url(&format!("/d/{uid}/notebook"))));
    let whole = one.as_ref().map(|_| without(&path, &pairs, &["viewPanel"]));
    // The pane of one panel: how it is shown, for this view only.
    let pane = one.clone().map(|id| {
        let now = |key: &str| params.get(key).cloned().unwrap_or_default();
        let kept: Vec<(String, String)> = pairs.iter().filter(|(k, _)| !k.starts_with("show-")).cloned().collect();
        let full = format!(
            "from={}&to={}&panel={}",
            encode(&when.from),
            encode(&when.to),
            encode(&id)
        );
        Pane {
            kept,
            kind: now("show-type"),
            legend: now("show-legend"),
            stack: now("show-stack"),
            diagnostics: base.url(&format!("/d/{uid}/diagnostics?{full}{picked}")),
        }
    });
    let moves = controls::moves(when.range, now);
    let moved = |(from, to): (i64, i64)| format!("{path}?from={from}&to={to}{keep}{picked}");
    let moves = [moves.back, moves.forward, moves.out, moves.closer].map(moved);
    let mut looks = vec![match kiosk {
        true => ("Leave kiosk mode", "esc", flip(&path, &pairs, "kiosk", "0")),
        false => ("Kiosk mode", "d k", flip(&path, &pairs, "kiosk", "1")),
    }];
    if fit {
        let own = without(&path, &pairs, &["fit", "autofitpanels"]);
        looks.push(("Panels at their own height", "", own));
    } else if one.is_none() && !auto {
        looks.push(("Fit all panels on the screen", "", flip(&path, &pairs, "fit", "1")));
    }
    if !rows.is_empty() {
        let every_row = |state: &str| {
            let kept = pairs.iter().filter(|(key, _)| !key.starts_with("row-")).cloned();
            let set = rows.iter().map(|row| (row.clone(), state.to_owned()));
            without(&path, &kept.chain(set).collect::<Vec<_>>(), &[])
        };
        looks.push(("Open all rows", "d e", every_row("open")));
        looks.push(("Close all rows", "d c", every_row("closed")));
    }
    let diagnostics = base.url(&format!(
        "/d/{uid}/diagnostics?from={}&to={}{picked}",
        encode(&when.from),
        encode(&when.to)
    ));
    let share = Share {
        link: format!("{path}?{fixed}"),
        themed: [("Link in the light theme", "light"), ("Link in the dark theme", "dark")]
            .map(|(label, theme)| (label, flip(&path, &frozen, "theme", theme))),
        export: base.url(&format!("/dashboard/export/{uid}")),
        image: base.url(&format!("/render/d/{uid}/dashboard?{fixed}")),
        insights: base.url(&format!("/dashboard/insights/{uid}")),
        snapshot: can_edit.then(|| base.url(&format!("/d/{uid}/snapshot?{fixed}"))),
        // The range stays relative, so that each report reads the newest data.
        report: (me.org_role == "Admin").then(|| {
            let (from, to) = (encode(&when.from), encode(&when.to));
            base.url(&format!("/reports?dashboard={uid}&from={from}&to={to}{picked}"))
        }),
        rule: one
            .as_ref()
            .filter(|_| can_edit)
            .map(|id| base.url(&format!("/alerting/new?dashboard={uid}&panel={}", encode(id)))),
        // The panel goes in as `panelId`, the page's own `viewPanel` is left out.
        frame: one.map(|id| {
            let viewing = format!("&viewPanel={}", encode(&id));
            let query = format!("{}&panelId={}", fixed.replace(&viewing, ""), encode(&id));
            let address = base.url(&format!("/d-solo/{uid}?{query}"));
            // The page escapes this once more to show it, so a title cannot add markup where it is pasted.
            let code = format!(
                r#"<iframe src="{}" width="600" height="360" title="{}"></iframe>"#,
                escape(&address),
                escape(&vars.title(&text(&board["title"])))
            );
            (code, base.url(&format!("/render/d-solo/{uid}/panel?{query}")))
        }),
    };
    page(
        StatusCode::OK,
        &View {
            shell,
            zone: fixed_zone.map(|zone| zone.name()),
            share,
            settings: base.url(&format!("/dashboard/settings/{uid}")),
            links: if shows[2] { direct } else { Vec::new() },
            annotations: if shows[1] { annotations } else { Vec::new() },
            tagged: if shows[2] { tagged } else { Vec::new() },
            manage: base.url(&format!("/dashboard/manage/{uid}")),
            title: vars.title(&text(&board["title"])),
            picked: pairs.iter().filter(|(key, _)| carried(key)).cloned().collect(),
            variables: vars.list.into_iter().filter(|v| shows[1] && !v.hidden).collect(),
            path,
            from: when.from,
            to: when.to,
            refresh: when.refresh,
            quick,
            refreshes,
            paced,
            moves,
            looks,
            fit,
            whole,
            bare: kiosk && (board["hideControlsInKiosk"] == true || shows == [false; 3]),
            timing: shows[0],
            every,
            calendar,
            span: [when.range.from, when.range.to].map(|ms| (ms / 1000, clock(ms / 1000, true))),
            picker: shows[0] && board["timepicker"]["hidden"] != true,
            crosshair: board["graphTooltip"].as_u64().is_some_and(|mode| mode > 0),
            poll,
            updated: now / 1000,
            updated_text,
            notes,
            sheet,
            auto,
            tabs,
            panels,
            left_out,
            views,
            pane,
            diagnostics,
            notebooks,
            take,
            views_action: base.url(&format!("/d/{uid}/views")),
            chosen_now,
            saves: base.url("/api/live/ws"),
            channel: format!("dashboard/{uid}"),
            version: board["version"].as_i64().unwrap_or_default(),
            draft: board["draft"] == true && can_edit,
            publish: base.url(&format!("/d/{uid}/publish")),
            can_edit: offer_edits,
            editor: can_edit,
        },
    )
}

// ---- panel editor

pub(super) struct Source {
    pub uid: String,
    pub name: String,
    pub kind: String,
    /// Whether the caller may query it, and so may pick it.
    pub usable: bool,
}

/// The target field that holds the query text of a data source kind.
pub(super) fn query_key(kind: &str) -> Option<&'static str> {
    query_fields::main(kind)
}

/// Panels as (id, title), the chosen one, and whether its transformations come along.
type Lenders = (Vec<(u64, String)>, u64, bool);

#[derive(Template)]
#[template(path = "editor.html")]
struct Editor {
    shell: Shell,
    /// The presets of the chosen kind: key and name.
    presets: &'static [(&'static str, &'static str)],
    /// Panels whose look can be taken: id and title.
    lookalikes: Vec<(u64, String)>,
    suggested: Vec<(&'static str, &'static str)>,
    /// Saved queries of the chosen source: uid and title.
    saved: Vec<(String, String)>,
    board: String,
    back: String,
    action: String,
    version: i64,
    new: bool,
    title: String,
    kind: String,
    unit: String,
    width: u64,
    /// Height in grid rows, and the column and row it starts at, counted from 1. Empty when unset.
    height: String,
    column: String,
    row: String,
    time_from: String,
    time_shift: String,
    time_compare: String,
    cache_ttl: String,
    hide_time: bool,
    auto_height: bool,
    /// The show and hide rule as form fields, `None` when it says more than the form can.
    rule: Option<RuleForm>,
    /// A row that is closed when the dashboard opens.
    collapsed: bool,
    /// Library panels a new panel can follow, as (uid, name).
    library: Vec<(String, String)>,
    /// Drawn from a library panel, so changes to what it shows belong there.
    shared: bool,
    /// The tab the panel stands on.
    tab: String,
    source: String,
    content: String,
    modes: [(&'static str, &'static str); 3],
    mode: String,
    types: Vec<(String, String)>,
    sources: Vec<Source>,
    queries: Vec<queries::QueryBox>,
    /// Each query names its own source.
    mixed: bool,
    /// The panels to borrow queries from, when the panel does that: the chosen one and whether
    /// with its transformations.
    borrow: Option<Lenders>,
    /// The other queries, so that the script can ask for their columns. Empty without any.
    columns: String,
    query_url: String,
    query_help: &'static str,
    /// The option boxes of the panel's kind.
    options: String,
    /// The stored transformations, then an empty one to add another.
    steps: Vec<transforms::Step>,
    transforms: [(&'static str, &'static str); 44],
    error: String,
    preview: Option<PanelView>,
}

impl Editor {
    fn per_query<'a>(&'a self, chosen: &'a str) -> Vec<(&'a str, String)> {
        queries::per_query(&self.sources, chosen)
    }
}

pub(super) async fn sources(pool: &PgPool, me: &Session) -> Result<Vec<Source>, Error> {
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT uid, name, kind, resource_level(org_id, 'datasources', id, $2, $3) >= 1
         FROM data_source WHERE org_id = $1 ORDER BY is_default DESC, name",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, name, kind, usable)| Source {
            uid,
            name,
            kind,
            usable,
        })
        .collect())
}

fn find_mut(panels: &mut Value, id: u64) -> Option<&mut Value> {
    for panel in panels.as_array_mut()? {
        if panel["id"].as_u64() == Some(id) {
            return Some(panel);
        }
        if let Some(found) = panel.get_mut("panels").and_then(|nested| find_mut(nested, id)) {
            return Some(found);
        }
    }
    None
}

fn remove_panel(panels: &mut Value, id: u64) {
    if let Some(list) = panels.as_array_mut() {
        list.retain(|p| p["id"].as_u64() != Some(id));
        list.iter_mut()
            .filter_map(|p| p.get_mut("panels"))
            .for_each(|nested| remove_panel(nested, id));
    }
}

fn blank(board: &Value) -> Value {
    let all = panels(board);
    let id = all.iter().filter_map(|p| p["id"].as_u64()).max().unwrap_or(0) + 1;
    let y = all
        .iter()
        .map(|p| p["gridPos"]["y"].as_u64().unwrap_or(0) + p["gridPos"]["h"].as_u64().unwrap_or(8))
        .max()
        .unwrap_or(0);
    json!({ "id": id, "type": "timeseries", "title": "", "gridPos": { "x": 0, "y": y, "w": 12, "h": 8 }, "targets": [] })
}

/// A grid number as its form field shows it.
fn cell(value: &Value, add: u64) -> String {
    value.as_u64().map(|n| (n + add).to_string()).unwrap_or_default()
}

/// A show and hide rule with at most one item of each kind, which is what the form edits.
#[derive(Default)]
struct RuleForm {
    /// "show", "hide", or empty for no rule.
    visibility: String,
    condition: String,
    variable: String,
    operator: String,
    value: String,
    range: String,
    /// "yes", "no" or empty.
    data: String,
}

impl RuleForm {
    fn read(group: &Value) -> Option<Self> {
        let mut form = Self::default();
        if group.is_null() {
            return Some(form);
        }
        let spec = &group["spec"];
        form.visibility = text(&spec["visibility"]);
        form.condition = text(&spec["condition"]);
        for item in spec["items"].as_array()? {
            let spec = &item["spec"];
            match item["kind"].as_str()? {
                "ConditionalRenderingVariable" if form.variable.is_empty() => {
                    form.variable = text(&spec["variable"]);
                    form.operator = text(&spec["operator"]);
                    form.value = text(&spec["value"]);
                }
                "ConditionalRenderingTimeRangeSize" if form.range.is_empty() => form.range = text(&spec["value"]),
                "ConditionalRenderingData" if form.data.is_empty() => {
                    form.data = if spec["value"].as_bool()? { "yes" } else { "no" }.into();
                }
                _ => return None,
            }
        }
        Some(form)
    }

    fn write(&self) -> Option<Value> {
        if !matches!(self.visibility.as_str(), "show" | "hide") {
            return None;
        }
        let mut items = Vec::new();
        if !self.variable.is_empty() {
            let spec = json!({ "variable": self.variable, "operator": self.operator, "value": self.value });
            items.push(json!({ "kind": "ConditionalRenderingVariable", "spec": spec }));
        }
        if !self.range.is_empty() {
            items.push(json!({ "kind": "ConditionalRenderingTimeRangeSize", "spec": { "value": self.range } }));
        }
        if !self.data.is_empty() {
            let spec = json!({ "value": self.data == "yes" });
            items.push(json!({ "kind": "ConditionalRenderingData", "spec": spec }));
        }
        let condition = if self.condition == "or" { "or" } else { "and" };
        let spec = json!({ "visibility": self.visibility, "condition": condition, "items": items });
        (!items.is_empty()).then(|| json!({ "kind": "ConditionalRenderingGroup", "spec": spec }))
    }
}

/// Writes the form into the panel. Fields the form does not show are left as they are.
fn apply(panel: &mut Value, form: &HashMap<String, String>, sources: &[Source]) {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    if !panel.is_object() {
        *panel = Value::Object(Map::new());
    }
    panel["title"] = json!(field("title"));
    let kind = field("type");
    if !kind.is_empty() {
        panel["type"] = json!(kind);
    }
    let width = field("width").parse::<u64>().unwrap_or(12).clamp(1, 24);
    panel["gridPos"]["w"] = json!(width);
    if let Some(tab) = form.get("tab").map(|t| t.trim()) {
        match (tab.is_empty(), panel.as_object_mut()) {
            (true, Some(map)) => drop(map.remove("tab")),
            _ => panel["tab"] = json!(tab),
        }
    }
    if let Some(typed) = form.get("cache_ttl").map(|v| v.trim())
        && let Some(map) = panel.as_object_mut()
    {
        match typed.parse::<i64>().ok().filter(|ttl| *ttl > 0) {
            Some(ttl) => drop(map.insert("queryCachingTTL".into(), json!(ttl))),
            None => drop(map.remove("queryCachingTTL")),
        }
    }
    for (name, key) in [
        ("time_from", "timeFrom"),
        ("time_shift", "timeShift"),
        ("time_compare", "timeCompare"),
    ] {
        if let Some(value) = form.get(name).map(|v| v.trim()) {
            match (value.is_empty(), panel.as_object_mut()) {
                (true, Some(map)) => drop(map.remove(key)),
                _ => panel[key] = json!(value),
            }
        }
    }
    if form.contains_key("time_from") {
        match (field("hide_time").is_empty(), panel.as_object_mut()) {
            (true, Some(map)) => drop(map.remove("hideTimeOverride")),
            _ => panel["hideTimeOverride"] = json!(true),
        }
    }
    if form.contains_key("time_from") {
        match (field("auto_height").is_empty(), panel.as_object_mut()) {
            (true, Some(map)) => drop(map.remove("autoHeight")),
            _ => panel["autoHeight"] = json!(true),
        }
    }
    if form.contains_key("visibility") {
        let rule = RuleForm {
            visibility: field("visibility").into(),
            condition: field("condition").into(),
            variable: field("rule_variable").into(),
            operator: field("rule_operator").into(),
            value: field("rule_value").into(),
            range: field("rule_range").into(),
            data: field("rule_data").into(),
        };
        match (rule.write(), panel.as_object_mut()) {
            (None, Some(map)) => drop(map.remove("conditionalRendering")),
            (Some(group), _) => panel["conditionalRendering"] = group,
            (None, None) => {}
        }
    }
    // An empty field keeps what the panel has.
    let number = |name: &str| field(name).parse::<u64>().ok();
    if let Some(height) = number("height") {
        panel["gridPos"]["h"] = json!(height.clamp(1, 100));
    }
    if let Some(column) = number("column") {
        panel["gridPos"]["x"] = json!(column.saturating_sub(1).min(24 - width));
    }
    if let Some(row) = number("row") {
        panel["gridPos"]["y"] = json!(row.saturating_sub(1).min(100_000));
    }
    // A row is a heading of its own width, it holds no queries.
    if panel["type"] == "row" {
        panel["gridPos"]["w"] = json!(24);
        panel["gridPos"]["h"] = json!(1);
        if form.contains_key("has_collapsed") {
            panel["collapsed"] = json!(form.contains_key("collapsed"));
        }
        return;
    }
    panels::standard::apply(panel, form);
    panels::apply_options(panel, form);
    if panel["type"] == "text" {
        panel["options"]["content"] = json!(field("content"));
        let mode = field("text_mode");
        if markdown::MODES.iter().any(|(known, _)| *known == mode) {
            panel["options"]["mode"] = json!(mode);
        }
        return;
    }
    panel["fieldConfig"]["defaults"]["unit"] = json!(field("unit"));
    queries::apply(panel, form, sources);
}

/// Offers the uploaded pictures where a panel of this kind takes one.
async fn offer_pictures(form: &mut Editor, pool: &PgPool, org_id: i64) {
    if ["canvas", "text", "geomap"].contains(&form.kind.as_str()) {
        let root = form.shell.base.url("");
        form.options = files::pickers(pool, org_id, &root, &form.options, form.kind == "text").await;
    }
}

#[allow(clippy::too_many_arguments)]
fn editor(
    base: &Base,
    shell: Shell,
    found: &Value,
    panel: &Value,
    segment: &str,
    sources: Vec<Source>,
    error: String,
    preview: Option<PanelView>,
    version: i64,
) -> Editor {
    let uid = text(&found["dashboard"]["uid"]);
    let source = queries::uid_of(panel);
    let source = if source.is_empty() {
        let first = sources.iter().find(|s| s.usable && s.kind != "datasource");
        first.map(|s| s.uid.clone()).unwrap_or_default()
    } else {
        source
    };
    // A source that is not a stored one, such as a variable or a built-in one, stays chosen.
    // Without its own option the browser would choose another, and saving would rewrite the queries.
    let mut sources = sources;
    if !source.is_empty() && !sources.iter().any(|s| s.uid == source) {
        let name = source.clone();
        sources.push(Source {
            uid: source.clone(),
            name,
            kind: String::new(),
            usable: false,
        });
    }
    let source_kind = sources
        .iter()
        .find(|s| s.uid == source)
        .map(|s| s.kind.as_str())
        .unwrap_or_default();
    let key = query_key(source_kind);
    let targets = panel["targets"].as_array().map(Vec::as_slice).unwrap_or_default();
    let expression = |t: &Value| t["datasource"]["type"] == "__expr__";
    let boxes = queries::boxes(panel, &source, &sources);
    let borrow = (source == queries::DASHBOARD).then(|| {
        let target = &panel["targets"][0];
        let chosen = target["panelId"].as_u64().unwrap_or(0);
        let mut lenders = queries::lenders(&found["dashboard"], panel);
        if chosen != 0 && !lenders.iter().any(|l| l.0 == chosen) {
            lenders.push((chosen, format!("Panel {chosen} (kept as it is)")));
        }
        (lenders, chosen, target["withTransforms"] == true)
    });
    let columns: Vec<Value> = targets
        .iter()
        .filter(|t| !expression(t))
        .map(|t| {
            let mut t = t.clone();
            if t["datasource"].is_null() {
                t["datasource"] = json!({ "uid": source });
            }
            t
        })
        .collect();
    let query_help = match key {
        _ if source == queries::MIXED => {
            "Each query asks the source picked beside it. Add query keeps the choice without saving."
        }
        _ if source == queries::DASHBOARD => "The panel shows what another panel of this dashboard asks for.",
        _ if source == queries::GRAFANA => "Zenith makes the numbers up itself.",
        Some("expr") => "Query in the language of the data source. Leave a box empty to remove that query.",
        Some("rawSql") => "SQL. Name the time column time. Leave a box empty to remove that query.",
        Some("stringInput") => "Numbers separated by commas, null for a gap. Empty draws a random walk.",
        Some(_) => "Fill the boxes that fit the query. Clear all of them to remove it.",
        None if !sources.iter().any(|s| s.usable && s.kind != "datasource") => {
            "No data source yet. An editor adds one through the data source API."
        }
        None => "Zenith cannot edit queries of this data source yet, they are kept as they are.",
    };
    let kind = panel["type"].as_str().unwrap_or("timeseries").to_owned();
    let mut types: Vec<(String, String)> = TYPES.iter().map(|(v, l)| ((*v).into(), (*l).into())).collect();
    if !types.iter().any(|t| t.0 == kind) {
        types.push((kind.clone(), format!("{kind} (kept, not drawn yet)")));
    }
    let shape = panel["type"].as_str().unwrap_or("timeseries");
    let lookalikes = panels(&found["dashboard"])
        .into_iter()
        .filter(|p| p["type"] == shape && p["id"] != panel["id"])
        .filter_map(|p| Some((p["id"].as_u64()?, text(&p["title"]))))
        .collect();
    Editor {
        shell,
        presets: style::presets(shape),
        lookalikes,
        suggested: Vec::new(),
        saved: Vec::new(),
        board: text(&found["dashboard"]["title"]),
        back: base.url(&format!("/d/{uid}")),
        action: base.url(&format!("/d/{uid}/panel/{segment}")),
        version,
        new: segment == "new",
        title: text(&panel["title"]),
        unit: text(&panel["fieldConfig"]["defaults"]["unit"]),
        width: panel["gridPos"]["w"].as_u64().unwrap_or(12),
        height: cell(&panel["gridPos"]["h"], 0),
        column: cell(&panel["gridPos"]["x"], 1),
        row: cell(&panel["gridPos"]["y"], 1),
        collapsed: panel["collapsed"] == true,
        library: Vec::new(),
        shared: panel["libraryPanel"]["uid"].is_string(),
        tab: text(&panel["tab"]),
        time_from: text(&panel["timeFrom"]),
        time_shift: text(&panel["timeShift"]),
        time_compare: text(&panel["timeCompare"]),
        cache_ttl: panel["queryCachingTTL"]
            .as_i64()
            .map(|ttl| ttl.to_string())
            .unwrap_or_default(),
        hide_time: panel["hideTimeOverride"] == true,
        auto_height: panel["autoHeight"] == true,
        rule: RuleForm::read(&panel["conditionalRendering"]),
        content: text(&panel["options"]["content"]),
        modes: markdown::MODES,
        mode: text(&panel["options"]["mode"]),
        kind,
        mixed: source == queries::MIXED,
        source,
        types,
        sources,
        queries: boxes,
        borrow,
        columns: Value::Array(columns).to_string(),
        query_url: base.url("/api/ds/query"),
        query_help,
        options: panels::option_boxes(panel).unwrap_or_default() + &panels::standard::form(panel).unwrap_or_default(),
        steps: transforms::steps(panel),
        transforms: transforms::KINDS,
        error,
        preview,
    }
}

/// What both editor requests need: the page shell, the dashboard, the data sources.
async fn editing(
    base: &Base,
    pool: &PgPool,
    me: Result<Session, Error>,
    uid: String,
) -> Result<(Shell, Session, Value, Vec<Source>), StatusCode> {
    let (shell, me) = open(base, pool, me, "dashboards").await?;
    me.require_editor().map_err(|e| e.status())?;
    let found = load(pool, &me, uid).await.map_err(|e| e.status())?;
    let sources = sources(pool, &me).await.map_err(|e| e.status())?;
    let sources = queries::choices(&found["dashboard"], sources);
    Ok((shell, me, found, sources))
}

/// Makes a library panel of this one and returns the link the panel keeps to it.
async fn share_panel(pool: &PgPool, me: &Session, panel: &Value, folder: &str) -> Result<Value, Error> {
    let mut model = panel.clone();
    if let Some(map) = model.as_object_mut() {
        for key in ["id", "gridPos", "libraryPanel", "tab"] {
            map.remove(key);
        }
    }
    let name = Some(text(&panel["title"])).filter(|t| !t.is_empty());
    let name = name.unwrap_or_else(|| "Panel".into());
    let new = json!({ "name": name, "kind": 1, "model": model, "folderUid": folder });
    let new = serde_json::from_value(new).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "Not a panel"))?;
    let who = Session {
        account_id: me.account_id,
        org_id: me.org_id,
        org_role: me.org_role.clone(),
        is_admin: me.is_admin,
        email: me.email.clone(),
        name: me.name.clone(),
    };
    let Json(made) = library::create(who, State(pool.clone()), Json(new)).await?;
    Ok(json!({ "uid": made["result"]["uid"], "name": name }))
}

/// The stored panel, or a blank one for `new`.
fn panel_of(board: &mut Value, segment: &str) -> Option<Value> {
    if segment == "new" {
        return Some(blank(board));
    }
    find_mut(&mut board["panels"], segment.parse().ok()?).map(|p| p.clone())
}

async fn edit_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path((uid, segment)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me, mut found, sources) = match editing(&base, &pool, me, uid).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let Some(mut panel) = panel_of(&mut found["dashboard"], &segment) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    // A new panel starts on the source its address names.
    if let Some(source) = params.get("source").filter(|_| segment == "new") {
        panel["datasource"] = json!({ "uid": source });
    }
    if segment == "new" {
        let folder = found["meta"]["folderUid"].as_str();
        if let Err(error) = defaults::new_panel(&pool, &me, folder, &mut panel).await {
            return problem(base, Error::from(error).status());
        }
    }
    let version = found["meta"]["version"].as_i64().unwrap_or(0);
    let shared: Vec<(String, String)> = match segment == "new" {
        true => sqlx::query_as(
            "SELECT uid, name FROM library_element WHERE org_id = $1 AND kind = 1
             AND (folder_id IS NULL OR access_level(NULL, folder_id, $2, $3) > 0) ORDER BY lower(name) LIMIT 200",
        )
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_all(&pool)
        .await
        .unwrap_or_default(),
        false => Vec::new(),
    };
    let mut form = editor(
        &base,
        shell,
        &found,
        &panel,
        &segment,
        sources,
        String::new(),
        None,
        version,
    );
    form.library = shared;
    form.saved = saved_queries::offered(&pool, &me, &form.source).await;
    offer_pictures(&mut form, &pool, me.org_id).await;
    page(StatusCode::OK, &form)
}

async fn edit(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path((uid, segment)): Path<(String, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me, mut found, sources) = match editing(&base, &pool, me, uid.clone()).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let Some(mut panel) = panel_of(&mut found["dashboard"], &segment) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    if segment == "new" {
        let folder = found["meta"]["folderUid"].as_str();
        if let Err(error) = defaults::new_panel(&pool, &me, folder, &mut panel).await {
            return problem(base, Error::from(error).status());
        }
    }
    // Kept for the form drawn again after a save that was refused.
    let (org_id, files_pool) = (me.org_id, pool.clone());
    let account = (me.account_id, me.org_role.clone());
    let mut form = form;
    files::picked(&mut form);
    let action = form.get("action").map(String::as_str).unwrap_or_default();
    let chosen = form
        .get("library_panel")
        .filter(|uid| segment == "new" && !uid.is_empty());
    let mut refused = Ok(());
    if action == "unlink" {
        // The panel becomes its own copy of what the library holds now.
        let mut board = found["dashboard"].clone();
        if let Err(error) = library::expand(&pool, &me, &mut board).await {
            return problem(base, Error::from(error).status());
        }
        let id = panel["id"].as_u64().unwrap_or(0);
        if let Some(full) = find_mut(&mut board["panels"], id) {
            panel = full.take();
        }
        if let Some(map) = panel.as_object_mut() {
            map.remove("libraryPanel");
        }
    } else if let Some(uid) = chosen {
        panel = json!({ "id": panel["id"], "gridPos": panel["gridPos"], "libraryPanel": { "uid": uid } });
    } else {
        apply(&mut panel, &form, &sources);
        refused = transforms::apply(&mut panel, &form);
    }
    if action == "library" && refused.is_ok() {
        let folder = found["meta"]["folderUid"].as_str().unwrap_or_default();
        match share_panel(&pool, &me, &panel, folder).await {
            Ok(link) => panel["libraryPanel"] = link,
            Err(error) => return problem(base, error.status()),
        }
    }
    let mut action = action;
    if refused.is_ok() {
        if action == "copy_style" {
            let from = form.get("style_from").and_then(|v| v.parse::<u64>().ok());
            if let Some(other) = panels(&found["dashboard"])
                .into_iter()
                .find(|p| p["id"].as_u64() == from)
            {
                style::copy(&mut panel, other);
                action = "preview";
            }
        } else if action == "apply_style" {
            style::preset(&mut panel, form.get("preset").map_or("", String::as_str));
            action = "preview";
        } else if let Some(kind) = action.strip_prefix("use_")
            && style::SUGGESTED.iter().any(|s| s.0 == kind)
        {
            panel["type"] = json!(kind);
            action = "preview";
        }
    }
    let id = panel["id"].as_u64().unwrap_or(0);
    let version = form.get("version").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut suggested = Vec::new();

    let mut error = String::new();
    let mut preview = None;
    let mut status = StatusCode::OK;
    if let Err(refused) = refused {
        status = StatusCode::BAD_REQUEST;
        error = refused.into();
    } else if action == "preview" || action == "recommend" {
        let zone = match zone(&pool, &me, &found["dashboard"]).await {
            Ok(zone) => zone,
            Err(error) => return problem(base, error.status()),
        };
        // The preview may look at another time than the dashboard does.
        let asked: HashMap<String, String> = [("preview_from", "from"), ("preview_to", "to")]
            .into_iter()
            .filter_map(|(typed, name)| Some((name.to_owned(), form.get(typed).filter(|v| !v.is_empty())?.clone())))
            .collect();
        let range = when(&asked, &found["dashboard"], now_ms(), zone).range;
        let vars = match variables::resolve(&pool, &me, &found["dashboard"], &[], range).await {
            Ok(vars) => vars,
            Err(error) => return problem(base, Error::from(error).status()),
        };
        if action == "recommend" {
            suggested = style::recommended(&pool, &me, &vars.apply(&panel), range).await;
        }
        let account = (me.account_id, me.org_role.clone());
        let mut shown = vars.apply(&queries::borrowed(&found["dashboard"], &panel));
        shown["__page"] = json!({ "base": base.url(""), "uid": uid });
        // What the queries answered, before anything reshapes it.
        if form.contains_key("preview_table")
            && let Some(map) = shown.as_object_mut()
        {
            map.insert("type".into(), json!("table"));
            map.remove("transformations");
            map.remove("fieldConfig");
            map.remove("options");
        }
        preview = Some(draw(pool.clone(), me.org_id, account, shown, range, "preview".into()).await);
    } else if action == "insert_saved" || action == "save_query" {
        let done = match action {
            "insert_saved" => saved_queries::insert(&pool, &me, &mut panel, &form).await,
            _ => saved_queries::keep(&pool, &me, &panel, &form).await,
        };
        if let Err(refused) = done {
            status = refused.status();
            error = refused.to_string();
        }
    } else if action == "add" {
        // The form is only shown again, with the new query in it.
    } else {
        let mut board = found["dashboard"].clone();
        if action == "delete" {
            remove_panel(&mut board["panels"], id);
        } else if let Some(stored) = find_mut(&mut board["panels"], id) {
            *stored = panel.clone();
        } else {
            if !board["panels"].is_array() {
                board["panels"] = json!([]);
            }
            if let Some(list) = board["panels"].as_array_mut() {
                list.push(panel.clone());
            }
        }
        // The version the form was loaded with, so a change made meanwhile is not overwritten.
        board["version"] = json!(version);
        let save = store::Save {
            dashboard: board,
            folder_uid: found["meta"]["folderUid"].as_str().map(str::to_owned),
            folder_id: None,
            message: None,
            overwrite: false,
        };
        match store::save(me, State(pool), Json(save)).await {
            Ok(_) => return Redirect::to(&base.url(&format!("/d/{uid}"))).into_response(),
            Err(refused) => {
                status = refused.status();
                error = refused.to_string();
                if status == StatusCode::PRECONDITION_FAILED {
                    error.push_str(". Copy your changes, then reload to see theirs.");
                }
            }
        }
    }
    let mut form = editor(&base, shell, &found, &panel, &segment, sources, error, preview, version);
    let person = Session {
        account_id: account.0,
        org_role: account.1,
        org_id,
        is_admin: false,
        email: String::new(),
        name: String::new(),
    };
    form.saved = saved_queries::offered(&files_pool, &person, &form.source).await;
    form.suggested = suggested;
    offer_pictures(&mut form, &files_pool, org_id).await;
    match form.render() {
        Ok(html) => (status, axum::response::Html(html)).into_response(),
        Err(error) => failed(error),
    }
}

mod compare;
mod controls;
pub(super) mod queries;
pub(super) mod snapshot;
mod style;
mod transform_fields;
mod transforms;

pub(super) use panels as store_panels;
pub(super) use queries::borrowed;

#[cfg(test)]
mod option_tests;
#[cfg(test)]
pub(super) mod tests;
