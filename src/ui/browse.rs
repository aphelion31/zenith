//! Finding and tidying dashboards, and what is used how much: what is shared with the person,
//! moving and deleting several at once, the use of dashboards and data sources, where a library
//! panel is used, and importing from the public catalogue.
//! Dependencies: dashboards, data (guarded HTTP), platform settings.
//! Main: `router`, `shared_with`. Side effects: Changes go through the API handlers, which check
//! permissions. The catalogue is asked for a dashboard only when a person asks.

use crate::data::egress::Outgoing as _;
use std::{collections::HashMap, time::Duration};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState,
    dashboards::{folders, invites, library, permissions, store},
    data::http,
    error::Error,
    platform,
    session::Session,
};

#[cfg(test)]
mod tests;

/// Someone who opened a dashboard this recently is taken to be looking at it.
const LOOKING: &str = "5 minutes";
const CATALOGUE: &str = "https://grafana.com";
const MOST_BYTES: usize = 4 * 1024 * 1024;

type Me = Result<Session, Error>;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/dashboards/bulk", post(bulk))
        .route("/dashboard/insights/{uid}", get(insights))
        .route("/datasource-usage", get(sources))
        .route("/api/dashboards/uid/{uid}/insights", get(insights_json))
        .route("/api/datasources/uid/{uid}/usage", get(source_usage))
        .route("/library-panels/{uid}", get(uses))
        .route("/dashboard/import/catalogue", post(catalogue))
}

/// What others gave this person or their teams by name, as (title, address).
#[derive(Default)]
pub(super) struct Shared {
    /// Dashboards granted on their own, in a folder the person cannot open.
    pub boards: Vec<(String, String)>,
    /// Folders that name one of the person's teams.
    pub folders: Vec<(String, String)>,
}

pub(super) async fn shared_with(pool: &PgPool, me: &Session) -> Result<Shared, sqlx::Error> {
    let boards = sqlx::query_as(
        "SELECT d.title, '/d/' || d.uid FROM dashboard d
         WHERE d.org_id = $1 AND access_level(d.id, d.folder_id, $2, $3) > 0
             AND (d.folder_id IS NULL OR access_level(NULL, d.folder_id, $2, $3) = 0)
             AND EXISTS (SELECT 1 FROM dashboard_acl a, jsonb_array_elements(a.items) i
                 WHERE a.dashboard_id = d.id AND ((i ->> 'userId')::bigint = $2
                     OR EXISTS (SELECT 1 FROM team_member t
                         WHERE t.team_id = (i ->> 'teamId')::bigint AND t.account_id = $2)))
         ORDER BY lower(d.title), d.uid LIMIT 200",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    let folders = sqlx::query_as(
        "SELECT f.title, '/dashboards/f/' || f.uid FROM folder f
         WHERE f.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0
             AND EXISTS (SELECT 1 FROM dashboard_acl a, jsonb_array_elements(a.items) i
                 JOIN team_member t ON t.team_id = (i ->> 'teamId')::bigint
                 WHERE a.folder_id = f.id AND t.account_id = $2)
         ORDER BY lower(f.title), f.uid LIMIT 200",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    Ok(Shared { boards, folders })
}

#[derive(Template)]
#[template(path = "browse_failed.html")]
struct Failed {
    shell: Shell,
    done: usize,
    /// (title, why)
    failed: Vec<(String, String)>,
}

/// Moves or deletes every ticked entry on its own, so that one refusal keeps the rest.
async fn bulk(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.iter().find(|p| p.0 == name).map_or("", |p| p.1.as_str());
    let (action, to) = (field("action"), field("to").to_owned());
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    if !matches!(action, "move" | "delete") || (action == "delete" && field("confirm") != "yes") {
        return problem(base, StatusCode::BAD_REQUEST);
    }
    let (mut done, mut failed) = (0, Vec::new());
    for (kind, value) in form.iter().filter(|p| p.0 == "board" || p.0 == "folder") {
        // The title comes along only to name what failed.
        let (uid, title) = value.split_once('/').unwrap_or((value, value));
        let uid = uid.to_owned();
        match one(&pool, &me, kind == "folder", uid, action == "delete", &to).await {
            Ok(()) => done += 1,
            Err(error) => failed.push((title.to_owned(), error.to_string())),
        }
    }
    if failed.is_empty() {
        return Redirect::to(&base.url("/dashboards")).into_response();
    }
    page(StatusCode::OK, &Failed { shell, done, failed })
}

fn same(me: &Session) -> Session {
    Session {
        account_id: me.account_id,
        org_id: me.org_id,
        org_role: me.org_role.clone(),
        is_admin: me.is_admin,
        email: me.email.clone(),
        name: me.name.clone(),
    }
}

async fn one(pool: &PgPool, me: &Session, folder: bool, uid: String, delete: bool, to: &str) -> Result<(), Error> {
    let (who, state, path) = (same(me), State(pool.clone()), Path(uid.clone()));
    match (folder, delete) {
        (true, true) => {
            let how = serde_json::from_value(json!({})).map_err(|_| bad("The folder was not deleted"))?;
            let _ = folders::remove(who, state, path, Query(how)).await?;
        }
        (true, false) => {
            let to = serde_json::from_value(json!({ "parentUid": to })).map_err(|_| bad("No such folder"))?;
            let _ = folders::relocate(who, state, path, Json(to)).await?;
        }
        (false, true) => {
            let _ = store::remove(who, state, path).await?;
        }
        (false, false) => {
            // A new version of the dashboard, which refuses to overwrite a newer one.
            permissions::dashboard(pool, me, &uid, permissions::EDIT).await?;
            let Json(found) = store::one(who, state.clone(), path).await?;
            let save = store::Save {
                dashboard: found["dashboard"].clone(),
                folder_uid: Some(to.to_owned()),
                folder_id: None,
                message: None,
                overwrite: false,
            };
            let _ = store::save(same(me), state, Json(save)).await?;
        }
    }
    Ok(())
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

#[derive(sqlx::FromRow, Serialize)]
struct Day {
    day: String,
    views: i64,
    queries: i64,
    errors: i64,
}

#[derive(Template)]
#[template(path = "browse_insights.html")]
struct Insights {
    shell: Shell,
    uid: String,
    title: String,
    days: Vec<Day>,
    /// Who opened it, only for those who may edit: (name, when, looking now).
    people: Vec<(String, String, bool)>,
    can_edit: bool,
}

/// (title, the days, who looked, whether this person may edit).
type Used = (String, Vec<Day>, Vec<(String, String, bool)>, bool);

async fn used(pool: &PgPool, me: &Session, uid: &str) -> Result<Used, Error> {
    let id = permissions::dashboard(pool, me, uid, permissions::VIEW).await?;
    let can_edit = permissions::dashboard(pool, me, uid, permissions::EDIT).await.is_ok();
    let title: String = sqlx::query_scalar("SELECT title FROM dashboard WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let days: Vec<Day> = sqlx::query_as(
        "SELECT day::text AS day, views, queries, errors FROM dashboard_usage
         WHERE dashboard_id = $1 AND day > current_date - 30 ORDER BY day DESC",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let people: Vec<(String, String, bool)> = if can_edit {
        sqlx::query_as(
            "SELECT a.name, to_char(v.viewed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'),
                 v.viewed_at > now() - $2::interval
             FROM dashboard_view v JOIN account a ON a.id = v.account_id
             WHERE v.dashboard_id = $1 ORDER BY v.viewed_at DESC LIMIT 50",
        )
        .bind(id)
        .bind(LOOKING)
        .fetch_all(pool)
        .await?
    } else {
        Vec::new()
    };
    Ok((title, days, people, can_edit))
}

async fn insights_json(State(pool): State<PgPool>, me: Session, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let (_, days, people, _) = used(&pool, &me, &uid).await?;
    let people: Vec<Value> = people
        .into_iter()
        .map(|(name, at, now)| json!({ "name": name, "at": at, "now": now }))
        .collect();
    Ok(Json(json!({ "days": days, "people": people })))
}

async fn source_usage(State(pool): State<PgPool>, me: Session, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    let (queries, errors, queries_today, errors_today): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT coalesce(sum(queries), 0)::bigint, coalesce(sum(errors), 0)::bigint,
             coalesce(sum(queries) FILTER (WHERE day = current_date), 0)::bigint,
             coalesce(sum(errors) FILTER (WHERE day = current_date), 0)::bigint
         FROM data_source_usage WHERE org_id = $1 AND source_uid = $2 AND day > current_date - 30",
    )
    .bind(me.org_id)
    .bind(&uid)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({
        "queries": queries, "errors": errors,
        "queriesToday": queries_today, "errorsToday": errors_today,
    })))
}

async fn insights(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match used(&pool, &me, &uid).await {
        Ok((title, days, people, can_edit)) => page(
            StatusCode::OK,
            &Insights {
                shell,
                uid,
                title,
                days,
                people,
                can_edit,
            },
        ),
        Err(error) => problem(base, error.status()),
    }
}

#[derive(Template)]
#[template(path = "browse_sources.html")]
struct Sources {
    shell: Shell,
    /// (name, queries in 30 days, errors in 30 days, queries today, errors today)
    rows: Vec<(String, i64, i64, i64, i64)>,
}

async fn sources(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let rows = sqlx::query_as(
        "SELECT s.name, coalesce(sum(u.queries), 0)::bigint, coalesce(sum(u.errors), 0)::bigint,
             coalesce(sum(u.queries) FILTER (WHERE u.day = current_date), 0)::bigint,
             coalesce(sum(u.errors) FILTER (WHERE u.day = current_date), 0)::bigint
         FROM data_source s LEFT JOIN data_source_usage u
             ON u.org_id = s.org_id AND u.source_uid = s.uid AND u.day > current_date - 30
         WHERE s.org_id = $1 GROUP BY s.id ORDER BY 2 DESC, lower(s.name)",
    )
    .bind(me.org_id)
    .fetch_all(&pool)
    .await;
    match rows {
        Ok(rows) => page(StatusCode::OK, &Sources { shell, rows }),
        Err(error) => problem(base, Error::from(error).status()),
    }
}

#[derive(Template)]
#[template(path = "browse_uses.html")]
struct Uses {
    shell: Shell,
    name: String,
    /// (title, uid)
    boards: Vec<(String, String)>,
}

async fn uses(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = async {
        // The library handler decides who may see the element and each dashboard.
        let Json(element) = library::one(same(&me), State(pool.clone()), Path(uid.clone())).await?;
        let Json(used) = library::connections(same(&me), State(pool.clone()), Path(uid.clone())).await?;
        let uids: Vec<String> = used["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["connectionUid"].as_str().map(str::to_owned))
            .collect();
        let boards = sqlx::query_as(
            "SELECT title, uid FROM dashboard WHERE org_id = $1 AND uid = ANY($2) ORDER BY lower(title), uid",
        )
        .bind(me.org_id)
        .bind(uids)
        .fetch_all(&pool)
        .await?;
        let name = element["result"]["name"].as_str().unwrap_or_default().to_owned();
        Ok::<_, Error>((name, boards))
    };
    match found.await {
        Ok((name, boards)) => page(StatusCode::OK, &Uses { shell, name, boards }),
        Err(error) => problem(base, error.status()),
    }
}

/// The number of a catalogue dashboard, typed alone or as the address of its page.
fn catalogue_id(typed: &str) -> Option<u64> {
    let typed = typed.trim();
    let rest = typed.split_once("/dashboards/").map_or(typed, |(_, rest)| rest);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let whole = digits.len() == rest.len() || rest[digits.len()..].starts_with(['-', '/', '?']);
    digits.parse().ok().filter(|_| whole)
}

#[derive(Deserialize)]
struct Wanted {
    catalogue: String,
}

async fn fetch(pool: &PgPool, typed: &str) -> Result<String, &'static str> {
    if platform::stored(pool, "dashboards.catalogue_import").await.as_deref() == Some("false") {
        return Err("Importing from the public catalogue is switched off on this server");
    }
    let id = catalogue_id(typed).ok_or("Give the number of a catalogue dashboard, or the address of its page")?;
    let root = platform::stored(pool, "dashboards.catalogue_url").await;
    let root = root.as_deref().filter(|r| !r.is_empty()).unwrap_or(CATALOGUE);
    let url = format!(
        "{}/api/dashboards/{id}/revisions/latest/download",
        root.trim_end_matches('/')
    );
    const CLOSED: &str = "The public catalogue could not be reached. This server may have no way out to the network";
    let client = http::guarded_client(&url).await.map_err(|_| CLOSED)?;
    let mut answer = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .send_cleaned()
        .await
        .map_err(|_| CLOSED)?;
    if !answer.status().is_success() {
        return Err("The public catalogue has no such dashboard");
    }
    let mut body = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(|_| CLOSED)? {
        if body.len() + piece.len() > MOST_BYTES {
            return Err("The dashboard is too large");
        }
        body.extend_from_slice(&piece);
    }
    let found: Value = serde_json::from_slice(&body).map_err(|_| "The public catalogue did not send a dashboard")?;
    serde_json::to_string_pretty(&found).map_err(|_| "The public catalogue did not send a dashboard")
}

#[derive(Template)]
#[template(path = "browse_catalogue.html")]
struct Fetched {
    shell: Shell,
    json: String,
    error: &'static str,
}

/// Fetches the file and shows it for the ordinary import, which asks for its data sources.
async fn catalogue(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(wanted): Form<Wanted>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let (status, json, error) = match fetch(&pool, &wanted.catalogue).await {
        Ok(json) => (StatusCode::OK, json, ""),
        Err(error) => (StatusCode::BAD_REQUEST, String::new(), error),
    };
    page(status, &Fetched { shell, json, error })
}

/// Counts a visit of a public link, and notes when an invited address came.
pub(super) async fn seen(pool: &PgPool, token: &str, key: &str) {
    let noted = sqlx::query(
        "WITH link AS (SELECT org_id, uid FROM public_dashboard WHERE access_token = $1),
         counted AS (INSERT INTO public_dashboard_usage (org_id, link_uid, day, views)
             SELECT org_id, uid, current_date, 1 FROM link
             ON CONFLICT (org_id, link_uid, day) DO UPDATE SET views = public_dashboard_usage.views + 1)
         UPDATE public_dashboard_email e SET last_seen_at = now() FROM public_dashboard_key k, link
         WHERE k.hash = $2 AND k.session AND k.org_id = link.org_id AND k.link_uid = link.uid
             AND e.org_id = k.org_id AND e.link_uid = k.link_uid AND e.email = k.email",
    )
    .bind(token)
    .bind(crate::session::token_hash(key))
    .execute(pool)
    .await;
    if let Err(error) = noted {
        tracing::warn!(%error, "could not count the visit of a public link");
    }
}

/// Mails an invited address a new link, or takes its access back with the links it was sent.
pub(super) async fn address(
    pool: &PgPool,
    me: &Session,
    dashboard_uid: &str,
    link_uid: &str,
    email: &str,
    again: bool,
) -> Result<(), Error> {
    me.require_editor()?;
    let dashboard = permissions::dashboard(pool, me, dashboard_uid, permissions::EDIT).await?;
    let token: String = sqlx::query_scalar(
        "SELECT p.access_token FROM public_dashboard p JOIN public_dashboard_email e
             ON e.org_id = p.org_id AND e.link_uid = p.uid
         WHERE p.org_id = $1 AND p.dashboard_id = $2 AND p.uid = $3 AND e.email = $4",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(link_uid)
    .bind(email)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::new(StatusCode::NOT_FOUND, "This address is not invited"))?;
    if again {
        return invites::request(pool.clone(), token, email.to_owned()).await;
    }
    sqlx::query("DELETE FROM public_dashboard_email WHERE org_id = $1 AND link_uid = $2 AND email = $3")
        .bind(me.org_id)
        .bind(link_uid)
        .bind(email)
        .execute(pool)
        .await?;
    Ok(())
}

/// Public links: invited people and visits.
#[derive(Default)]
pub(super) struct Visits {
    pub views: i64,
    pub last: String,
    /// (address, last visit)
    pub people: Vec<(String, String)>,
}

pub(super) async fn visits(pool: &PgPool, org_id: i64) -> Result<HashMap<String, Visits>, sqlx::Error> {
    let mut found: HashMap<String, Visits> = HashMap::new();
    let counted: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT link_uid, coalesce(sum(views) FILTER (WHERE day > current_date - 30), 0)::bigint, max(day)::text
         FROM public_dashboard_usage WHERE org_id = $1 GROUP BY link_uid",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    for (link, views, last) in counted {
        let entry = found.entry(link).or_default();
        (entry.views, entry.last) = (views, last);
    }
    let people: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT link_uid, email, to_char(last_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"')
         FROM public_dashboard_email WHERE org_id = $1 ORDER BY email",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    for (link, email, seen) in people {
        found
            .entry(link)
            .or_default()
            .people
            .push((email, seen.unwrap_or_default()));
    }
    Ok(found)
}
