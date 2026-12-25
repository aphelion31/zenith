//! The smaller content pages: profile, playlists, snapshots, library panels, public links, import.
//! Dependencies: dashboards, access and orgs (API handlers).
//! Main functions: router. Side effects: Changes go through those handlers, which check permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, browse, open, page, problem};
use crate::{
    AppState,
    access::{quotas, teams},
    dashboards::{library, playlists, preferences, public, search, sharing, store, trash},
    data::{self, Key},
    error::Error,
    orgs,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/profile", get(profile).post(change_profile))
        .route("/profile/notifications", get(my_notifications))
        .route("/playlists", get(playlist_list).post(add_playlist))
        .route("/playlists/{uid}", get(playlist).post(change_playlist))
        .route("/playlists/{uid}/play", get(play))
        .route("/dashboard/snapshots", get(snapshots))
        .route("/dashboard/snapshot/{key}", get(snapshot).post(remove_snapshot))
        .route("/library-panels", get(panels).post(change_panel))
        .route("/dashboard/recently-deleted", get(deleted).post(change_deleted))
        .route("/dashboards/shared", get(shared).post(change_shared))
        .route("/dashboard/import", get(import_form).post(import))
        .layer(Extension(Key::from_env()))
}

type Posted = Form<HashMap<String, String>>;
type Me = Result<Session, Error>;

fn field<'a>(form: &'a HashMap<String, String>, name: &str) -> &'a str {
    form.get(name).map(|v| v.trim()).unwrap_or_default()
}

fn input<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

fn output<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Unexpected reply"))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn list_of(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn confirmed(form: &HashMap<String, String>) -> Result<(), Error> {
    if form.contains_key("confirm") {
        return Ok(());
    }
    Err(Error::new(
        StatusCode::BAD_REQUEST,
        "Tick the box to confirm the removal",
    ))
}

fn go(base: &Base, path: &str) -> Response {
    Redirect::to(&base.url(path)).into_response()
}

fn refusal(refused: Option<Error>) -> (StatusCode, String) {
    refused.map_or((StatusCode::OK, String::new()), |e| (e.status(), e.to_string()))
}

macro_rules! opened {
    ($base:ident, $pool:ident, $me:ident, $section:literal) => {
        match open(&$base, &$pool, $me, $section).await {
            Ok(opened) => opened,
            Err(status) => return problem($base, status),
        }
    };
}

macro_rules! loaded {
    ($base:ident, $found:expr) => {
        match $found {
            Ok(found) => found,
            Err(error) => return problem($base, Error::status(&error)),
        }
    };
}

/// Every dashboard the person may see, as (uid, title).
async fn dashboards(me: &Session, pool: &PgPool, tag: Option<&str>) -> Result<Vec<(String, String)>, Error> {
    let mut wanted = vec![
        ("type".to_owned(), "dash-db".to_owned()),
        ("limit".to_owned(), "500".to_owned()),
    ];
    wanted.extend(tag.map(|tag| ("tag".to_owned(), tag.to_owned())));
    let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    Ok(list_of(&found)
        .iter()
        .map(|d| (text(&d["uid"]), text(&d["title"])))
        .collect())
}

// ---- profile

#[derive(Template)]
#[template(path = "library_profile.html")]
struct Profile {
    shell: Shell,
    name: String,
    teams: Vec<String>,
    theme: String,
    language: String,
    languages: Vec<(&'static str, &'static str)>,
    timezone: String,
    week_start: String,
    first_queries: String,
    home: String,
    themes: [(&'static str, &'static str); 4],
    days: [(&'static str, &'static str); 4],
    /// (what, used, limit)
    quotas: Vec<(String, i64, i64)>,
    error: String,
}

async fn profile_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = async {
        let Json(teams) = teams::mine(me.clone(), State(pool.clone())).await?;
        let Json(chosen) = preferences::mine(me.clone(), State(pool.clone())).await?;
        let Json(limits) = quotas::mine(me.clone(), State(pool.clone())).await?;
        Ok::<_, Error>((teams, chosen, limits))
    };
    let (teams, chosen, limits) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    let shown = Profile {
        shell,
        name: me.name,
        teams: list_of(&teams).iter().map(|t| text(&t["name"])).collect(),
        theme: text(&chosen["theme"]),
        language: text(&chosen["language"]),
        languages: super::i18n::choices("The default of your team or org"),
        timezone: text(&chosen["timezone"]),
        week_start: text(&chosen["weekStart"]),
        first_queries: text(&chosen["queryHistory"]["homeTab"]),
        home: text(&chosen["homeDashboardUID"]),
        themes: [
            ("", "The org's default"),
            ("system", "Follow the device"),
            ("light", "Light"),
            ("dark", "Dark"),
        ],
        days: [
            ("", "The org's default"),
            ("monday", "Monday"),
            ("saturday", "Saturday"),
            ("sunday", "Sunday"),
        ],
        quotas: list_of(&limits)
            .iter()
            .map(|q| {
                let count = |key: &str| q[key].as_i64().unwrap_or_default();
                (text(&q["target"]), count("used"), count("limit"))
            })
            .collect(),
        error,
    };
    page(status, &shown)
}

async fn profile(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "profile");
    profile_page(base, shell, me, pool, None).await
}

async fn edit_profile(me: Session, pool: PgPool, form: &HashMap<String, String>) -> Result<(), Error> {
    if field(form, "action") == "org" {
        let org = field(form, "org").parse().unwrap_or_default();
        let _ = orgs::switch_org(me, State(pool), Path(org)).await?;
        return Ok(());
    }
    let new = input(json!({
        "theme": field(form, "theme"),
        "language": field(form, "language"),
        "timezone": field(form, "timezone"),
        "weekStart": field(form, "weekStart"),
        "queryHistory": { "homeTab": field(form, "homeTab") },
        "homeDashboardUID": field(form, "home"),
    }))?;
    let _ = preferences::patch_mine(me, State(pool), Json(new)).await?;
    Ok(())
}

async fn change_profile(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "profile");
    match edit_profile(me.clone(), pool.clone(), &form).await {
        Ok(()) => go(&base, "/profile"),
        Err(error) => profile_page(base, shell, me, pool, Some(error)).await,
    }
}

// ---- a person's notifications

/// An email contact point of the org names this address among its own.
const MINE: &str = "SELECT h.at, h.receiver, h.status, h.error = '',
        coalesce((SELECT string_agg(DISTINCT a->'labels'->>'alertname', ', ')
            FROM jsonb_array_elements(h.alerts) a), '')
    FROM notification_history h JOIN contact_point c ON c.org_id = h.org_id AND c.uid = h.integration
    WHERE h.org_id = $1 AND c.kind = 'email'
        AND lower($2) = ANY(regexp_split_to_array(lower(c.settings->>'addresses'), '[;,[:space:]]+'))
    ORDER BY h.at DESC, h.id DESC LIMIT 100";

/// When, contact point, status, whether it arrived, alert names.
type Row = (chrono::DateTime<chrono::Utc>, String, String, bool, String);

struct Sent {
    at: String,
    receiver: String,
    status: String,
    arrived: bool,
    alerts: String,
}

#[derive(Template)]
#[template(path = "profile_notifications.html")]
struct MyNotifications {
    shell: Shell,
    sent: Vec<Sent>,
}

async fn my_notifications(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "profile");
    let rows: Result<Vec<Row>, _> = sqlx::query_as(MINE)
        .bind(me.org_id)
        .bind(&me.email)
        .fetch_all(&pool)
        .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let sent = rows
        .into_iter()
        .map(|(at, receiver, status, arrived, alerts)| Sent {
            at: at.format("%Y-%m-%d %H:%M UTC").to_string(),
            receiver,
            status,
            arrived,
            alerts,
        })
        .collect();
    page(StatusCode::OK, &MyNotifications { shell, sent })
}

// ---- playlists

#[derive(Deserialize)]
struct Item {
    r#type: String,
    value: String,
    /// How long it stays, when not as long as the playlist says.
    interval: Option<String>,
}

#[derive(Deserialize)]
struct Playlist {
    #[serde(default)]
    uid: String,
    name: String,
    interval: String,
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Template)]
#[template(path = "library_playlists.html")]
struct Playlists {
    shell: Shell,
    playlists: Vec<Playlist>,
    boards: Vec<(String, String)>,
    can_edit: bool,
    error: String,
}

/// The form's lines, a dashboard uid or `tag:<tag>` each, as playlist items. A time of its own
/// follows a semicolon.
fn playlist_body(form: &HashMap<String, String>) -> Value {
    let items: Vec<Value> = field(form, "items")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (line, own) = line.split_once(';').unwrap_or((line, ""));
            let mut item = match line.strip_prefix("tag:") {
                Some(tag) => json!({ "type": "dashboard_by_tag", "value": tag.trim() }),
                None => json!({ "type": "dashboard_by_uid", "value": line.trim() }),
            };
            if !own.trim().is_empty() {
                item["interval"] = json!(own.trim());
            }
            item
        })
        .collect();
    json!({ "name": field(form, "name"), "interval": field(form, "interval"), "items": items })
}

async fn playlists_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let can_edit = playlists::may_write(&me, &pool, "").await.is_ok();
    let found = async {
        let Json(found) = playlists::list(me.clone(), State(pool.clone()), Query(input(json!({}))?)).await?;
        let boards = if can_edit {
            dashboards(&me, &pool, None).await?
        } else {
            Vec::new()
        };
        Ok::<_, Error>((output::<Vec<Playlist>>(found)?, boards))
    };
    let (playlists, boards) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(
        status,
        &Playlists {
            shell,
            playlists,
            boards,
            can_edit,
            error,
        },
    )
}

async fn playlist_list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    playlists_page(base, shell, me, pool, None).await
}

async fn add_playlist(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let added = async {
        let new = input(playlist_body(&form))?;
        playlists::create(me.clone(), State(pool.clone()), Json(new)).await
    };
    match added.await {
        Ok(_) => go(&base, "/playlists"),
        Err(error) => playlists_page(base, shell, me, pool, Some(error)).await,
    }
}

#[derive(Template)]
#[template(path = "library_playlist.html")]
struct PlaylistPage {
    shell: Shell,
    playlist: Playlist,
    lines: String,
    boards: Vec<(String, String)>,
    can_edit: bool,
    error: String,
}

async fn load_playlist(me: &Session, pool: &PgPool, uid: &str) -> Result<Playlist, Error> {
    let Json(found) = playlists::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    output(found)
}

async fn playlist_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    uid: String,
    refused: Option<Error>,
) -> Response {
    let can_edit = playlists::may_write(&me, &pool, &uid).await.is_ok();
    let found = async {
        let playlist = load_playlist(&me, &pool, &uid).await?;
        Ok::<_, Error>((playlist, dashboards(&me, &pool, None).await?))
    };
    let (playlist, boards) = loaded!(base, found.await);
    let lines: Vec<String> = playlist
        .items
        .iter()
        .map(|item| {
            let own = item.interval.as_deref().unwrap_or_default();
            let line = match item.r#type.as_str() {
                "dashboard_by_tag" => format!("tag:{}; {own}", item.value),
                _ => format!("{}; {own}", item.value),
            };
            line.trim_end_matches("; ").to_owned()
        })
        .collect();
    let (status, error) = refusal(refused);
    let lines = lines.join("\n");
    page(
        status,
        &PlaylistPage {
            shell,
            playlist,
            lines,
            boards,
            can_edit,
            error,
        },
    )
}

async fn playlist(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    playlist_page(base, shell, me, pool, uid, None).await
}

async fn change_playlist(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let delete = field(&form, "action") == "delete";
    let changed = async {
        let (me, pool, path) = (me.clone(), State(pool.clone()), Path(uid.clone()));
        if delete {
            confirmed(&form)?;
            playlists::remove(me, pool, path).await
        } else {
            playlists::update(me, pool, path, Json(input(playlist_body(&form))?)).await
        }
    };
    match changed.await {
        Ok(_) if delete => go(&base, "/playlists"),
        Ok(_) => go(&base, &format!("/playlists/{uid}")),
        Err(error) => playlist_page(base, shell, me, pool, uid, Some(error)).await,
    }
}

#[derive(Template)]
#[template(path = "library_play.html")]
struct Play {
    shell: Shell,
    name: String,
    title: String,
    frame: String,
    /// The dashboard itself, where stopping leads.
    stop: String,
    /// The same place with the clock stopped, or running again.
    pause: String,
    paused: bool,
    previous: String,
    next: String,
    at: usize,
    count: usize,
    seconds: u64,
}

/// The choices of the start form, as the parameters of the address.
const LOOKS: [&str; 5] = [
    "kiosk",
    "fit",
    "_dash.hideTimePicker",
    "_dash.hideVariables",
    "_dash.hideLinks",
];

fn seconds(interval: &str) -> u64 {
    crate::data::query::duration(interval).map_or(60, |d| d.as_secs().max(5))
}

/// One dashboard of a playlist in a frame, the page reloads itself into the next one.
async fn play(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let found = async {
        let playlist = load_playlist(&me, &pool, &uid).await?;
        let all = dashboards(&me, &pool, None).await?;
        let mut shown = Vec::new();
        for item in &playlist.items {
            let found = match item.r#type.as_str() {
                "dashboard_by_tag" => dashboards(&me, &pool, Some(&item.value)).await?,
                _ => all.iter().find(|d| d.0 == item.value).cloned().into_iter().collect(),
            };
            let own = item.interval.clone().filter(|own| !own.is_empty());
            shown.extend(found.into_iter().map(|(uid, title)| (uid, title, own.clone())));
        }
        Ok::<_, Error>((playlist, shown))
    };
    let (playlist, shown) = loaded!(base, found.await);
    if shown.is_empty() {
        return go(&base, &format!("/playlists/{uid}"));
    }
    let count = shown.len();
    let at = field(&params, "at").parse::<usize>().unwrap_or(0) % count;
    let set = |name: &&&str| !field(&params, name).is_empty();
    // How it is shown goes along from one dashboard to the next.
    let looks: String = LOOKS.iter().filter(set).map(|name| format!("&{name}=1")).collect();
    let to = |at: usize| base.url(&format!("/playlists/{uid}/play?at={at}{looks}"));
    let (board, title, own) = shown[at].clone();
    let paused = !field(&params, "paused").is_empty();
    let mut shell = shell;
    shell.kiosk = looks.contains("&kiosk");
    let mut frame = format!("/d/{board}?kiosk=1{}", looks.replace("&kiosk=1", ""));
    if shell.kiosk {
        // Only the panels: what the choices left on goes too.
        let rest = LOOKS.iter().filter(|name| name.starts_with("_dash.") && !set(name));
        frame.extend(rest.map(|name| format!("&{name}=1")));
    }
    let view = Play {
        name: playlist.name,
        title,
        frame: base.url(&frame),
        stop: base.url(&format!("/d/{board}")),
        pause: match paused {
            true => to(at),
            false => to(at) + "&paused=1",
        },
        paused,
        previous: to((at + count - 1) % count),
        next: to((at + 1) % count),
        at: at + 1,
        count,
        seconds: own
            .as_deref()
            .and_then(playlists::item_time)
            .map_or_else(|| seconds(&playlist.interval), |own| own.max(5)),
        shell,
    };
    page(StatusCode::OK, &view)
}

// ---- snapshots

#[derive(Deserialize)]
struct Snapshot {
    key: String,
    name: String,
    created: String,
    expires: Option<String>,
}

#[derive(Template)]
#[template(path = "library_snapshots.html")]
struct Snapshots {
    shell: Shell,
    snapshots: Vec<Snapshot>,
}

async fn snapshots(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let found = async {
        let Json(found) = sharing::list(me, State(pool), Query(input(json!({}))?)).await?;
        output::<Vec<Snapshot>>(found)
    };
    let snapshots = loaded!(base, found.await);
    page(StatusCode::OK, &Snapshots { shell, snapshots })
}

#[derive(Template)]
#[template(path = "library_snapshot.html")]
struct SnapshotPage {
    shell: Shell,
    title: String,
    created: String,
    json: String,
    can_edit: bool,
    error: String,
}

async fn snapshot_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    key: String,
    refused: Option<Error>,
) -> Response {
    let can_edit = me.require_editor().is_ok();
    let org_id = me.org_id;
    let found = sharing::one(me, State(pool.clone()), Path(key.clone())).await;
    let Json(found) = loaded!(base, found);
    let (status, error) = refusal(refused);
    match crate::ui::dashboards::snapshot::frozen(&pool, org_id, &key).await {
        Ok(Some(panels)) => {
            let heading = (text(&found["dashboard"]["title"]), text(&found["meta"]["created"]));
            let allowed = (can_edit, error);
            return crate::ui::dashboards::snapshot::stored(&base, shell, status, panels, heading, allowed);
        }
        Ok(None) => {}
        Err(error) => return problem(base, error.status()),
    }
    let shown = SnapshotPage {
        shell,
        title: text(&found["dashboard"]["title"]),
        created: text(&found["meta"]["created"]),
        json: serde_json::to_string_pretty(&found["dashboard"]).unwrap_or_default(),
        can_edit,
        error,
    };
    page(status, &shown)
}

async fn snapshot(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(key): Path<String>,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    snapshot_page(base, shell, me, pool, key, None).await
}

async fn remove_snapshot(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(key): Path<String>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let removed = async {
        confirmed(&form)?;
        sharing::remove(me.clone(), State(pool.clone()), Path(key.clone())).await
    };
    match removed.await {
        Ok(_) => go(&base, "/dashboard/snapshots"),
        Err(error) => snapshot_page(base, shell, me, pool, key, Some(error)).await,
    }
}

// ---- library panels

struct Element {
    uid: String,
    name: String,
    kind: &'static str,
    folder: String,
    version: i64,
    used: i64,
}

#[derive(Template)]
#[template(path = "library_panels.html")]
struct Panels {
    shell: Shell,
    elements: Vec<Element>,
    can_edit: bool,
    error: String,
}

async fn panels_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    folder: &str,
    refused: Option<Error>,
) -> Response {
    let can_edit = me.require_editor().is_ok();
    let found = async {
        let wanted = json!({ "perPage": 500, "folderFilterUIDs": folder });
        let Json(found) = library::list(me, State(pool), Query(input(wanted)?)).await?;
        Ok::<_, Error>(found)
    };
    let found = loaded!(base, found.await);
    let elements = list_of(&found["result"]["elements"])
        .iter()
        .map(|e| Element {
            uid: text(&e["uid"]),
            name: text(&e["name"]),
            kind: if e["kind"] == 2 { "Variable" } else { "Panel" },
            folder: text(&e["meta"]["folderName"]),
            version: e["version"].as_i64().unwrap_or_default(),
            used: e["meta"]["connectedDashboards"].as_i64().unwrap_or_default(),
        })
        .collect();
    let (status, error) = refusal(refused);
    page(
        status,
        &Panels {
            shell,
            elements,
            can_edit,
            error,
        },
    )
}

async fn panels(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    panels_page(base, shell, me, pool, field(&params, "folder"), None).await
}

async fn change_panel(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let changed = async {
        let (me, pool, path) = (me.clone(), State(pool.clone()), Path(field(&form, "uid").to_owned()));
        if field(&form, "action") == "delete" {
            confirmed(&form)?;
            library::remove(me, pool, path).await
        } else {
            let version = field(&form, "version").parse::<i32>().unwrap_or_default();
            let patch = input(json!({ "version": version, "name": field(&form, "name") }))?;
            library::update(me, pool, path, Json(patch)).await
        }
    };
    match changed.await {
        Ok(_) => go(&base, "/library-panels"),
        Err(error) => panels_page(base, shell, me, pool, "", Some(error)).await,
    }
}

// ---- recently deleted

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Deleted {
    uid: String,
    title: String,
    deleted_at: String,
    deleted_by: Option<String>,
    days_left: i64,
}

#[derive(Template)]
#[template(path = "library_deleted.html")]
struct DeletedPage {
    shell: Shell,
    boards: Vec<Deleted>,
    error: String,
}

async fn deleted_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = async {
        let Json(found) = trash::list(me, State(pool)).await?;
        output::<Vec<Deleted>>(found)
    };
    let boards = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(status, &DeletedPage { shell, boards, error })
}

async fn deleted(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    deleted_page(base, shell, me, pool, None).await
}

async fn change_deleted(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    let changed = async {
        let uid = field(&form, "uid").to_owned();
        let (me, state, path) = (me.clone(), State(pool.clone()), Path(uid.clone()));
        if field(&form, "action") == "delete" {
            confirmed(&form)?;
            let _ = trash::remove(me, state, path).await?;
            Ok::<_, Error>("/dashboard/recently-deleted".to_owned())
        } else {
            let _ = trash::restore(me, state, path).await?;
            Ok(format!("/d/{uid}"))
        }
    };
    match changed.await {
        Ok(next) => go(&base, &next),
        Err(error) => deleted_page(base, shell, me, pool, Some(error)).await,
    }
}

// ---- public links

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    uid: String,
    access_token: String,
    dashboard_uid: String,
    title: String,
    is_enabled: bool,
    share: String,
    /// One address per line.
    recipients: String,
    /// Visits of the last 30 days, the day of the last one, and the invited addresses.
    #[serde(skip)]
    visits: browse::Visits,
}

impl Link {
    fn invited(&self) -> bool {
        self.share == "email"
    }
}

#[derive(Template)]
#[template(path = "library_shared.html")]
struct Shared {
    shell: Shell,
    links: Vec<Link>,
    boards: Vec<(String, String)>,
    /// The dashboard of a refused request, so that it stays chosen.
    picked: String,
    can_edit: bool,
    error: String,
}

async fn shared_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    picked: &str,
    refused: Option<Error>,
) -> Response {
    let can_edit = me.require_editor().is_ok();
    let found = async {
        let Json(mut found) = public::list(me.clone(), State(pool.clone()), Query(Default::default())).await?;
        let mut links: Vec<Link> = output(found["publicDashboards"].take())?;
        let mut visits = browse::visits(&pool, me.org_id).await?;
        for link in &mut links {
            link.visits = visits.remove(&link.uid).unwrap_or_default();
        }
        let mut boards = if can_edit {
            dashboards(&me, &pool, None).await?
        } else {
            Vec::new()
        };
        boards.retain(|b| !links.iter().any(|l| l.dashboard_uid == b.0));
        Ok::<_, Error>((links, boards))
    };
    let (links, boards) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(
        status,
        &Shared {
            shell,
            links,
            boards,
            picked: picked.to_owned(),
            can_edit,
            error,
        },
    )
}

async fn shared(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    shared_page(base, shell, me, pool, "", None).await
}

async fn edit_shared(me: Session, pool: PgPool, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    let board = field(form, "dashboard").to_owned();
    match field(form, "action") {
        "add" => {
            let new = input(json!({ "isEnabled": true, "share": "public" }))?;
            let _ = public::create(me, pool, Path(board), Json(new)).await?;
        }
        "delete" => {
            // The address of the link cannot be had again.
            if !form.contains_key("confirm") {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "The link was not deleted. Tick the box next to Delete link first",
                ));
            }
            let _ = public::remove(me, pool, Path((board, field(form, "uid").to_owned()))).await?;
        }
        "recipients" => {
            let share = if form.contains_key("invited") {
                "email"
            } else {
                "public"
            };
            let emails: Vec<&str> = field(form, "recipients").split([',', '\n', ' ']).collect();
            let new = input(json!({ "share": share, "recipients": emails }))?;
            let _ = public::update(me, pool, Path((board, field(form, "uid").to_owned())), Json(new)).await?;
        }
        action @ ("again" | "revoke") => {
            let (uid, email) = (field(form, "uid"), field(form, "email"));
            browse::address(&pool.0, &me, &board, uid, email, action == "again").await?;
        }
        action => {
            let new = input(json!({ "isEnabled": action == "enable" }))?;
            let _ = public::update(me, pool, Path((board, field(form, "uid").to_owned())), Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_shared(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    match edit_shared(me.clone(), pool.clone(), &form).await {
        Ok(()) => go(&base, "/dashboards/shared"),
        Err(error) => {
            let picked = field(&form, "dashboard");
            shared_page(base, shell, me, pool, picked, Some(error)).await
        }
    }
}

// ---- import

#[derive(Template)]
#[template(path = "library_import.html")]
struct Import {
    shell: Shell,
    json: String,
    overwrite: bool,
    /// (name, label, data source type) that the file asks for.
    inputs: Vec<(String, String, String)>,
    /// (uid, name, type)
    sources: Vec<(String, String, String)>,
    error: String,
}

async fn import_form(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    if let Err(error) = me.require_editor() {
        return problem(base, error.status());
    }
    let shown = Import {
        shell,
        json: String::new(),
        overwrite: false,
        inputs: Vec::new(),
        sources: Vec::new(),
        error: String::new(),
    };
    page(StatusCode::OK, &shown)
}

/// Saves the pasted file. An exported file first asks which sources stand in for its own.
async fn import(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me, "dashboards");
    if let Err(error) = me.require_editor() {
        return problem(base, error.status());
    }
    let pasted = field(&form, "json").to_owned();
    let overwrite = form.contains_key("overwrite");
    // A YAML reader takes JSON too, but JSON goes first for its exact strings and numbers.
    let dashboard: Value = serde_json::from_str(&pasted)
        .or_else(|_| serde_yaml_ng::from_str(&pasted))
        .unwrap_or(Value::Null);
    let inputs: Vec<(String, String, String)> = list_of(&dashboard["__inputs"])
        .iter()
        .map(|i| (text(&i["name"]), text(&i["label"]), text(&i["pluginId"])))
        .collect();
    let chosen: Vec<Value> = inputs
        .iter()
        .filter_map(|(name, ..)| {
            let value = form.get(&format!("input_{name}"))?;
            Some(json!({ "name": name, "value": value }))
        })
        .collect();
    let mut refused = None;
    if !dashboard.is_object() {
        refused = Some(Error::new(StatusCode::BAD_REQUEST, "That is not a dashboard in JSON"));
    } else if chosen.len() == inputs.len() {
        let saved = async {
            let new = input(json!({ "dashboard": dashboard, "inputs": chosen, "overwrite": overwrite }))?;
            store::import(me.clone(), State(pool.clone()), Json(new)).await
        };
        match saved.await {
            Ok(Json(saved)) => return go(&base, &format!("/d/{}", text(&saved["uid"]))),
            Err(error) => refused = Some(error),
        }
    }
    let found = data::list(me, State(pool), Extension(key)).await;
    let Json(found) = loaded!(base, found);
    let sources = list_of(&found)
        .iter()
        .map(|s| (text(&s["uid"]), text(&s["name"]), text(&s["type"])))
        .collect();
    let (status, error) = refusal(refused);
    let shown = Import {
        shell,
        json: pasted,
        overwrite,
        inputs,
        sources,
        error,
    };
    page(status, &shown)
}

#[cfg(test)]
pub(super) mod tests;
