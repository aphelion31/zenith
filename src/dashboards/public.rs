//! Public dashboard links: a random token, off until switched on, and read-only.

use std::time::SystemTime;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, invites, library, not_found, permissions, store};
use crate::{
    AppState, access,
    data::query::{Range, finish_panel, instant, run_queries},
    error::Error,
    session::Session,
};

const MISSING: &str = "This public link does not exist";
/// The longest range a visitor can have queried.
const MAX_RANGE_MS: i64 = 31 * 86_400_000;

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(invites::router())
        .route("/api/dashboards/public-dashboards", get(list))
        .route("/api/dashboards/uid/{uid}/public-dashboards", get(one).post(create))
        .route(
            "/api/dashboards/uid/{uid}/public-dashboards/{link}",
            patch(update).delete(remove),
        )
        .route("/api/public/dashboards/{token}", get(view))
        .route("/api/public/dashboards/{token}/annotations", get(view_annotations))
        .route("/api/public/dashboards/{token}/panels/{panel}/query", post(query_panel))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settings {
    is_enabled: Option<bool>,
    annotations_enabled: Option<bool>,
    time_selection_enabled: Option<bool>,
    share: Option<String>,
    /// The addresses of a link with `share: "email"`.
    recipients: Option<Vec<Recipient>>,
}

/// An address, as text or the way this API writes it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Recipient {
    Text(String),
    Named { recipient: String },
}

impl Settings {
    fn emails(&self) -> Option<Vec<String>> {
        let list = self.recipients.as_ref()?.iter();
        Some(
            list.map(|to| match to {
                Recipient::Text(email) | Recipient::Named { recipient: email } => email.clone(),
            })
            .collect(),
        )
    }

    fn check(&self) -> Result<(), Error> {
        if self
            .share
            .as_deref()
            .is_some_and(|share| share != "public" && share != "email")
        {
            return Err(bad("A link is shared public or by email"));
        }
        Ok(())
    }
}

/// Publishing would undo a custom permission list, so it is refused.
async fn refuse_restricted(pool: &PgPool, dashboard: i64, new: &Settings) -> Result<(), Error> {
    if new.is_enabled != Some(true) {
        return Ok(());
    }
    let restricted: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dashboard d, acl_of(d.id, d.folder_id) WHERE d.id = $1)")
            .bind(dashboard)
            .fetch_one(pool)
            .await?;
    if restricted {
        return Err(bad(
            "A dashboard with custom permissions cannot be public, remove those permissions first",
        ));
    }
    Ok(())
}

async fn load(pool: &PgPool, org_id: i64, dashboard_id: i64) -> Result<Json<Value>, Error> {
    let found = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'uid', p.uid, 'dashboardUid', d.uid, 'accessToken', p.access_token, 'share', p.share,
             'recipients', (SELECT coalesce(jsonb_agg(jsonb_build_object('uid', md5(p.uid || e.email),
                 'recipient', e.email) ORDER BY e.email), '[]') FROM public_dashboard_email e
                 WHERE e.org_id = p.org_id AND e.link_uid = p.uid),
             'isEnabled', p.is_enabled, 'annotationsEnabled', p.annotations_enabled,
             'timeSelectionEnabled', p.time_selection_enabled,
             'createdBy', p.created_by, 'updatedBy', p.updated_by,
             'createdAt', p.created_at, 'updatedAt', p.updated_at)
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.org_id = $1 AND p.dashboard_id = $2",
    )
    .bind(org_id)
    .bind(dashboard_id)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found(MISSING))?;
    Ok(Json(found))
}

async fn one(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::VIEW).await?;
    load(&pool, me.org_id, dashboard).await
}

/// The token is always generated here, never taken from the request.
pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    new.check()?;
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    refuse_restricted(&pool, dashboard, &new).await?;
    let mut tx = pool.begin().await?;
    let made: Option<String> = sqlx::query_scalar(
        "INSERT INTO public_dashboard (org_id, dashboard_id, is_enabled, annotations_enabled,
             time_selection_enabled, created_by, updated_by, share)
         VALUES ($1, $2, $3, $4, $5, $6, $6, $7) ON CONFLICT (dashboard_id) DO NOTHING RETURNING uid",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(new.is_enabled.unwrap_or(false))
    .bind(new.annotations_enabled.unwrap_or(false))
    .bind(new.time_selection_enabled.unwrap_or(false))
    .bind(me.account_id)
    .bind(new.share.as_deref().unwrap_or("public"))
    .fetch_optional(&mut *tx)
    .await?;
    let link = made.ok_or(Error::new(
        StatusCode::CONFLICT,
        "The dashboard already has a public link",
    ))?;
    if let Some(emails) = new.emails() {
        invites::set(&mut tx, me.org_id, &link, &emails).await?;
    }
    tx.commit().await?;
    load(&pool, me.org_id, dashboard).await
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, link)): Path<(String, String)>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    new.check()?;
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    refuse_restricted(&pool, dashboard, &new).await?;
    let changed = sqlx::query(
        "UPDATE public_dashboard SET is_enabled = coalesce($4, is_enabled),
             annotations_enabled = coalesce($5, annotations_enabled),
             time_selection_enabled = coalesce($6, time_selection_enabled),
             updated_by = $7, updated_at = now(), share = coalesce($8, share)
         WHERE org_id = $1 AND dashboard_id = $2 AND uid = $3",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(&link)
    .bind(new.is_enabled)
    .bind(new.annotations_enabled)
    .bind(new.time_selection_enabled)
    .bind(me.account_id)
    .bind(&new.share)
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    if let Some(emails) = new.emails() {
        let mut tx = pool.begin().await?;
        invites::set(&mut tx, me.org_id, &link, &emails).await?;
        tx.commit().await?;
    }
    load(&pool, me.org_id, dashboard).await
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, link)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    let deleted = sqlx::query("DELETE FROM public_dashboard WHERE org_id = $1 AND dashboard_id = $2 AND uid = $3")
        .bind(me.org_id)
        .bind(dashboard)
        .bind(link)
        .execute(&pool)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    Ok(Json(json!({ "message": "Public link deleted" })))
}

#[derive(Default, Deserialize)]
pub(crate) struct Page {
    #[serde(default)]
    query: String,
    page: Option<u32>,
    perpage: Option<u32>,
}

pub(crate) async fn list(me: Session, State(pool): State<PgPool>, Query(q): Query<Page>) -> Result<Json<Value>, Error> {
    let links: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object(
             'uid', p.uid, 'accessToken', p.access_token, 'dashboardUid', d.uid, 'title', d.title,
             'slug', d.slug, 'isEnabled', p.is_enabled, 'share', p.share,
             'recipients', (SELECT coalesce(string_agg(e.email, E'\\n' ORDER BY e.email), '')
                 FROM public_dashboard_email e WHERE e.org_id = p.org_id AND e.link_uid = p.uid))
             ORDER BY lower(d.title), d.id), '[]')
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.org_id = $1 AND access_level(d.id, d.folder_id, $2, $3) > 0
             AND strpos(lower(d.title), lower($4)) > 0",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(q.query)
    .fetch_one(&pool)
    .await?;
    let all = match links {
        Value::Array(all) => all,
        _ => Vec::new(),
    };
    let total = all.len();
    let size = q.perpage.map_or(1000, |n| n.clamp(1, 1000)) as usize;
    let page = q.page.unwrap_or(1).max(1) as usize;
    let links: Vec<Value> = all
        .into_iter()
        .skip((page - 1).saturating_mul(size))
        .take(size)
        .collect();
    Ok(Json(
        json!({ "publicDashboards": links, "totalCount": total, "page": page, "perPage": size }),
    ))
}

/// Calls a second that one public link answers, with twice as much at once.
const PER_SECOND: f64 = 10.0;

pub(crate) fn spare(token: &str) -> Result<(), Error> {
    match crate::git_sync::within(format!("public:{token}"), PER_SECOND) {
        true => Ok(()),
        false => Err(Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many calls")),
    }
}

/// What the page of a public link may read.
#[derive(sqlx::FromRow)]
pub(crate) struct Shared {
    pub org_id: i64,
    pub dashboard_id: i64,
    pub data: Value,
    pub enabled: bool,
    pub annotations: bool,
    pub time_selection: bool,
    pub share: String,
}

/// The dashboard behind a link, paused ones too, by the same rules as the API.
pub(crate) async fn shared(pool: &PgPool, token: &str) -> Result<Option<Shared>, Error> {
    let found: Option<Shared> = sqlx::query_as(
        "SELECT p.org_id, d.id AS dashboard_id, d.data, p.is_enabled AS enabled,
             p.annotations_enabled AS annotations, p.time_selection_enabled AS time_selection, p.share
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(pool)
    .await?;
    let Some(mut found) = found else { return Ok(None) };
    library::expand_for_visitor(pool, found.org_id, &mut found.data).await?;
    crate::data::query::borrow_panels(&mut found.data);
    Ok(Some(found))
}

/// Removes queries, variables and annotation sources: a visitor gets the layout, not how the
/// data is fetched.
fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["targets", "templating", "annotations"] {
                map.remove(key);
            }
            map.values_mut().for_each(redact);
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

/// No session: the random token is the permission. Disabled links look like missing ones.
async fn view(
    State(pool): State<PgPool>,
    Path(token): Path<String>,
    Query(visitor): Query<invites::Visitor>,
) -> Result<Json<Value>, Error> {
    spare(&token)?;
    invites::admit(&pool, &token, &visitor).await?;
    let (mut dashboard, slug, version, time_selection, org_id): (Value, String, i32, bool, i64) = sqlx::query_as(
        "SELECT d.data, d.slug, d.version, p.time_selection_enabled, p.org_id
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND p.is_enabled
             AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    library::expand_for_visitor(&pool, org_id, &mut dashboard).await?;
    redact(&mut dashboard);
    Ok(Json(json!({
        "dashboard": dashboard,
        "meta": store::meta(json!({
            "slug": slug, "version": version, "publicDashboardEnabled": true,
            "timeSelectionEnabled": time_selection,
        })),
    })))
}

/// The annotation query these notes belong to, the dashboard's own when it stores one. It asks
/// Zenith itself, so nothing in it tells of another source.
fn note_source(listed: &Value) -> Value {
    const OWN: &str = "-- Grafana --";
    let mut source = json!({
        "name": "Annotations & Alerts", "type": "dashboard", "builtIn": 1, "enable": true, "hide": true,
        "iconColor": "rgba(0, 211, 255, 1)", "datasource": { "type": "grafana", "uid": OWN },
    });
    let mut listed = listed.as_array().into_iter().flatten();
    if let Some(stored) = listed.find(|query| query["builtIn"] == 1 || query["datasource"]["uid"] == OWN) {
        for key in [
            "name",
            "type",
            "builtIn",
            "enable",
            "hide",
            "iconColor",
            "placement",
            "filter",
            "target",
        ] {
            if let Some(value) = stored.get(key) {
                source[key] = value.clone();
            }
        }
    }
    source
}

async fn view_annotations(
    State(pool): State<PgPool>,
    Path(token): Path<String>,
    Query(visitor): Query<invites::Visitor>,
) -> Result<Json<Value>, Error> {
    spare(&token)?;
    invites::admit(&pool, &token, &visitor).await?;
    let (mut notes, listed): (Value, Option<Value>) = sqlx::query_as(
        "SELECT CASE WHEN p.annotations_enabled THEN (
             SELECT coalesce(jsonb_agg(jsonb_build_object(
                 'id', n.id, 'dashboardId', d.id, 'dashboardUID', d.uid, 'panelId', coalesce(n.panel_id, 0),
                 'time', n.time,
                 'timeEnd', n.time_end, 'isRegion', n.time_end > n.time, 'text', n.text, 'tags', n.tags)
                 ORDER BY n.time, n.id), '[]')
             FROM annotation n WHERE n.org_id = p.org_id AND n.dashboard_id = d.id
         ) ELSE '[]' END, d.data #> '{annotations,list}'
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND p.is_enabled
             AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    let source = note_source(&listed.unwrap_or_default());
    for note in notes.as_array_mut().into_iter().flatten() {
        note["color"] = source["iconColor"].clone();
        note["source"] = source.clone();
    }
    Ok(Json(notes))
}

/// The panel with this id, also inside rows.
fn find_panel(value: &Value, id: i64) -> Option<&Value> {
    value["panels"].as_array()?.iter().find_map(|panel| {
        if panel["id"].as_i64() == Some(id) {
            Some(panel)
        } else {
            find_panel(panel, id)
        }
    })
}

#[derive(Deserialize)]
struct Window {
    #[serde(default)]
    from: Value,
    #[serde(default)]
    to: Value,
}

/// Runs the queries stored in one panel. A visitor chooses nothing but the time range, and only
/// if the link allows it. Errors are not passed on, they can name servers and quote queries.
async fn query_panel(
    State(pool): State<PgPool>,
    Path((token, panel)): Path<(String, i64)>,
    Query(visitor): Query<invites::Visitor>,
    Json(window): Json<Window>,
) -> Result<(StatusCode, Json<Value>), Error> {
    spare(&token)?;
    invites::admit(&pool, &token, &visitor).await?;
    let (org_id, mut dashboard, choose): (i64, Value, bool) = sqlx::query_as(
        "SELECT p.org_id, d.data, p.time_selection_enabled
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND p.is_enabled
             AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    library::expand_for_visitor(&pool, org_id, &mut dashboard).await?;
    crate::data::query::borrow_panels(&mut dashboard);
    let panel = find_panel(&dashboard, panel).ok_or(not_found("No such panel"))?;

    let mut hidden = Vec::new();
    let mut queries = Vec::new();
    for target in panel["targets"].as_array().into_iter().flatten() {
        let mut query = target.clone();
        if query["datasource"].is_null() {
            query["datasource"] = panel["datasource"].clone();
        }
        if query["hide"] == true {
            hidden.push(query["refId"].as_str().unwrap_or("A").to_owned());
        }
        queries.push(query);
    }

    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .map_or(0, |since| since.as_millis() as i64);
    let stored = &dashboard["time"];
    let pick = |asked: &Value, saved: &Value, default: i64| {
        let value = if choose && !asked.is_null() { asked } else { saved };
        instant(value, now, default).ok_or(bad("Time range is not valid"))
    };
    let to = pick(&window.to, &stored["to"], now)?;
    let from = pick(&window.from, &stored["from"], now - 6 * 3_600_000)?.max(to.saturating_sub(MAX_RANGE_MS).max(0));

    // Anyone with the link gets what a Viewer may query.
    // The panel's own time options count for a visitor too.
    let (range, _) = crate::ui::panel_range(panel, Range { from, to }, now);
    access::require_sources(&pool, org_id, 0, "Viewer", &queries).await?;
    let mut outcomes = run_queries(&pool, org_id, queries, range)
        .await
        .map_err(|_| bad("This panel cannot be queried"))?;
    finish_panel(&mut outcomes, &hidden, panel).map_err(|_| bad("This panel cannot be transformed"))?;
    let mut status = StatusCode::OK;
    let mut results = serde_json::Map::new();
    for (ref_id, outcome) in outcomes {
        let result = match outcome {
            Ok(frames) => {
                let frames: Vec<Value> = frames.iter().map(|frame| frame.to_json(&ref_id)).collect();
                json!({ "status": 200, "frames": frames })
            }
            Err(_) => {
                status = StatusCode::BAD_REQUEST;
                json!({ "status": 400, "error": "The query failed" })
            }
        };
        results.insert(ref_id, result);
    }
    Ok((status, Json(json!({ "results": results }))))
}
