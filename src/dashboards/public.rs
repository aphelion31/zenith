//! Public dashboard links: a random token, off until switched on, and read-only.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, patch},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found, permissions};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "This public link does not exist";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/dashboards/public-dashboards", get(list))
        .route("/api/dashboards/uid/{uid}/public-dashboards", get(one).post(create))
        .route(
            "/api/dashboards/uid/{uid}/public-dashboards/{link}",
            patch(update).delete(remove),
        )
        .route("/api/public/dashboards/{token}", get(view))
        .route("/api/public/dashboards/{token}/annotations", get(view_annotations))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    is_enabled: Option<bool>,
    annotations_enabled: Option<bool>,
    time_selection_enabled: Option<bool>,
    share: Option<String>,
}

impl Settings {
    fn check(&self) -> Result<(), Error> {
        if self.share.as_deref().is_some_and(|share| share != "public") {
            return Err(bad("Only public sharing is supported"));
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
        return Err(bad("A dashboard with custom permissions cannot be public"));
    }
    Ok(())
}

async fn load(pool: &PgPool, org_id: i64, dashboard_id: i64) -> Result<Json<Value>, Error> {
    let found = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'uid', p.uid, 'dashboardUid', d.uid, 'accessToken', p.access_token, 'share', 'public',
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
async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    new.check()?;
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    refuse_restricted(&pool, dashboard, &new).await?;
    let made = sqlx::query(
        "INSERT INTO public_dashboard (org_id, dashboard_id, is_enabled, annotations_enabled,
             time_selection_enabled, created_by, updated_by)
         VALUES ($1, $2, $3, $4, $5, $6, $6) ON CONFLICT (dashboard_id) DO NOTHING",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(new.is_enabled.unwrap_or(false))
    .bind(new.annotations_enabled.unwrap_or(false))
    .bind(new.time_selection_enabled.unwrap_or(false))
    .bind(me.account_id)
    .execute(&pool)
    .await?;
    if made.rows_affected() == 0 {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "The dashboard already has a public link",
        ));
    }
    load(&pool, me.org_id, dashboard).await
}

async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, link)): Path<(String, String)>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    new.check()?;
    let dashboard = permissions::dashboard(&pool, &me, &uid, permissions::EDIT).await?;
    refuse_restricted(&pool, dashboard, &new).await?;
    let changed = sqlx::query(
        "UPDATE public_dashboard SET is_enabled = coalesce($4, is_enabled),
             annotations_enabled = coalesce($5, annotations_enabled),
             time_selection_enabled = coalesce($6, time_selection_enabled),
             updated_by = $7, updated_at = now()
         WHERE org_id = $1 AND dashboard_id = $2 AND uid = $3",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(link)
    .bind(new.is_enabled)
    .bind(new.annotations_enabled)
    .bind(new.time_selection_enabled)
    .bind(me.account_id)
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    load(&pool, me.org_id, dashboard).await
}

async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, link)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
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

async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let links: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object(
             'uid', p.uid, 'accessToken', p.access_token, 'dashboardUid', d.uid, 'title', d.title,
             'slug', d.slug, 'isEnabled', p.is_enabled) ORDER BY lower(d.title), d.id), '[]')
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.org_id = $1 AND access_level(d.id, d.folder_id, $2, $3) > 0",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    let total = links.as_array().map_or(0, Vec::len);
    Ok(Json(
        json!({ "publicDashboards": links, "totalCount": total, "page": 1, "perPage": total }),
    ))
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
async fn view(State(pool): State<PgPool>, Path(token): Path<String>) -> Result<Json<Value>, Error> {
    let (mut dashboard, slug, version, time_selection): (Value, String, i32, bool) = sqlx::query_as(
        "SELECT d.data, d.slug, d.version, p.time_selection_enabled
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND p.is_enabled
             AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    redact(&mut dashboard);
    Ok(Json(json!({
        "dashboard": dashboard,
        "meta": {
            "slug": slug, "version": version, "publicDashboardEnabled": true,
            "timeSelectionEnabled": time_selection, "canSave": false, "canEdit": false, "canDelete": false,
        },
    })))
}

async fn view_annotations(State(pool): State<PgPool>, Path(token): Path<String>) -> Result<Json<Value>, Error> {
    let notes: Value = sqlx::query_scalar(
        "SELECT CASE WHEN p.annotations_enabled THEN (
             SELECT coalesce(jsonb_agg(jsonb_build_object(
                 'id', n.id, 'dashboardUID', d.uid, 'panelId', coalesce(n.panel_id, 0), 'time', n.time,
                 'timeEnd', n.time_end, 'isRegion', n.time_end > n.time, 'text', n.text, 'tags', n.tags)
                 ORDER BY n.time, n.id), '[]')
             FROM annotation n WHERE n.org_id = p.org_id AND n.dashboard_id = d.id
         ) ELSE '[]' END
         FROM public_dashboard p JOIN dashboard d ON d.id = p.dashboard_id
         WHERE p.access_token = $1 AND p.is_enabled
             AND NOT EXISTS (SELECT 1 FROM acl_of(d.id, d.folder_id))",
    )
    .bind(token)
    .fetch_optional(&pool)
    .await?
    .ok_or(not_found(MISSING))?;
    Ok(Json(notes))
}
