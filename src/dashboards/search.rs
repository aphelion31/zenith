//! Search over dashboards and folders, the tag list, and stars.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::permissions;
use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/search", get(search))
        .route("/api/search/sorting", get(sorting))
        .route("/api/dashboards/tags", get(tags))
        .route("/api/user/stars/dashboard/uid/{uid}", post(star).delete(unstar))
}

/// The dashboards this person opened last, newest first, as uids. The search knows which of them
/// they may still see.
pub async fn viewed(pool: &PgPool, me: &Session, limit: i64) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT d.uid FROM dashboard_view v JOIN dashboard d ON d.id = v.dashboard_id
         WHERE v.account_id = $1 AND d.org_id = $2 ORDER BY v.viewed_at DESC LIMIT $3",
    )
    .bind(me.account_id)
    .bind(me.org_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Repeatable parameters such as `tag` rule out a plain struct here. With `panels=true` the text may
/// also be in the title of a panel, and the hit names those panels.
pub async fn search(
    me: Session,
    State(pool): State<PgPool>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    let all = |name: &str| -> Vec<String> {
        params
            .iter()
            .filter(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.clone())
            .collect()
    };
    let first = |name: &str| all(name).into_iter().next();
    let number = |name: &str, default: i64| first(name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let any = |name: &str| Some(all(name)).filter(|list| !list.is_empty());
    let ids = |name: &str| any(name).map(|list| list.iter().filter_map(|id| id.parse().ok()).collect::<Vec<i64>>());
    // The deleted dashboards are those in the trash, which only an org Admin searches.
    if first("deleted").as_deref() == Some("true") {
        me.require_org_admin()?;
        let gone = sqlx::query_scalar(
            "SELECT coalesce(jsonb_agg(jsonb_build_object('id', id, 'uid', uid, 'orgId', org_id, 'title', title,
                 'type', 'dash-db', 'tags', coalesce(dashboard -> 'tags', '[]'), 'isDeleted', true,
                 'slug', '', 'uri', '', 'url', '', 'isStarred', false,
                 'permanentlyDeleteDate', deleted_at + interval '30 days') ORDER BY lower(title), uid), '[]')
             FROM deleted_dashboard WHERE org_id = $1 AND deleted_at > now() - interval '30 days'
                 AND strpos(lower(title), lower($2)) > 0",
        )
        .bind(me.org_id)
        .bind(first("query").unwrap_or_default())
        .fetch_one(&pool)
        .await?;
        return Ok(Json(gone));
    }
    // The lowest level of access a hit needs.
    let level: i32 = if first("permission").as_deref() == Some("Edit") {
        permissions::EDIT
    } else {
        permissions::VIEW
    };
    let limit = number("limit", 1000).clamp(1, 5000);
    let offset = (number("page", 1).clamp(1, 1_000_000) - 1) * limit;
    let hits = sqlx::query_scalar(
        "WITH item AS (
             SELECT 'dash-db' AS type, d.id, d.uid, d.title, d.tags, '/d/' || d.uid || '/' || d.slug AS url,
                 d.slug, d.data ->> 'description' AS description,
                 f.id AS folder_id, f.uid AS folder_uid, f.title AS folder_title,
                 EXISTS (SELECT 1 FROM star s WHERE s.dashboard_id = d.id AND s.account_id = $2) AS starred,
                 ARRAY(SELECT t #>> '{}' FROM (
                         SELECT jsonb_path_query(d.data, '$.panels[*].title') AS t
                         UNION ALL SELECT jsonb_path_query(d.data, '$.panels[*].panels[*].title')) p
                     WHERE $13 AND strpos(lower(t #>> '{}'), lower($3)) > 0 LIMIT 5) AS panels,
                 (SELECT jsonb_build_object(
                         'views_total', coalesce(sum(views), 0),
                         'views_last_1_days', coalesce(sum(views) FILTER (WHERE day > current_date - 1), 0),
                         'views_last_7_days', coalesce(sum(views) FILTER (WHERE day > current_date - 7), 0),
                         'views_last_30_days', coalesce(sum(views) FILTER (WHERE day > current_date - 30), 0),
                         'queries_last_1_days', coalesce(sum(queries) FILTER (WHERE day > current_date - 1), 0),
                         'queries_last_7_days', coalesce(sum(queries) FILTER (WHERE day > current_date - 7), 0),
                         'queries_last_30_days', coalesce(sum(queries) FILTER (WHERE day > current_date - 30), 0),
                         'errors_last_1_days', coalesce(sum(errors) FILTER (WHERE day > current_date - 1), 0),
                         'errors_last_7_days', coalesce(sum(errors) FILTER (WHERE day > current_date - 7), 0),
                         'errors_last_30_days', coalesce(sum(errors) FILTER (WHERE day > current_date - 30), 0))
                     FROM dashboard_usage u WHERE u.dashboard_id = d.id) AS usage
             FROM dashboard d LEFT JOIN folder f
                 ON f.id = d.folder_id AND access_level(NULL, f.id, $2, $12) > 0
             WHERE d.org_id = $1 AND access_level(d.id, d.folder_id, $2, $12) >= $16
                 -- A draft is listed for the one who made it only.
                 AND (d.data ->> 'draft' IS DISTINCT FROM 'true' OR d.created_by = $2)
             UNION ALL
             SELECT 'dash-folder', f.id, f.uid, f.title, '{}', '/dashboards/f/' || f.uid, '', f.description,
                 p.id, p.uid, p.title, false, '{}', NULL
             FROM folder f LEFT JOIN folder p
                 ON p.id = f.parent_id AND access_level(NULL, p.id, $2, $12) > 0
             WHERE f.org_id = $1 AND access_level(NULL, f.id, $2, $12) >= $16
         )
         SELECT coalesce(jsonb_agg(hit), '[]') FROM (
             SELECT jsonb_strip_nulls(jsonb_build_object(
                 'id', id, 'uid', uid, 'orgId', $1, 'title', title, 'type', type, 'tags', tags, 'url', url,
                 'slug', slug, 'uri', 'db/' || slug, 'description', nullif(description, ''),
                 'sortMeta', (usage ->> $15)::bigint, 'sortMetaName', $19::text,
                 'isStarred', starred, 'isDeleted', false, 'folderId', folder_id, 'folderUid', folder_uid,
                 'folderTitle', folder_title, 'folderUrl', '/dashboards/f/' || folder_uid,
                 'panels', CASE WHEN $13 THEN to_jsonb(panels) END,
                 'usage', CASE WHEN $14 THEN usage END)) AS hit
             FROM item
             WHERE (strpos(lower(title), lower($3)) > 0 OR cardinality(panels) > 0) AND tags @> $4
                 AND ($5::text IS NULL OR type = $5)
                 AND ($6::text[] IS NULL OR coalesce(folder_uid, 'general') = ANY($6))
                 AND ($7::text[] IS NULL OR uid = ANY($7))
                 AND (starred OR NOT $8)
                 AND ($17::bigint[] IS NULL OR type = 'dash-db' AND id = ANY($17))
                 -- Folder 0 is the top level.
                 AND ($18::bigint[] IS NULL OR coalesce(folder_id, 0) = ANY($18))
             ORDER BY (usage ->> $15)::bigint DESC NULLS LAST,
                 CASE WHEN $9 THEN lower(title) END DESC, lower(title), uid
             LIMIT $10 OFFSET $11) s",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(first("query").unwrap_or_default())
    .bind(all("tag"))
    .bind(first("type"))
    .bind(any("folderUIDs"))
    .bind(any("dashboardUIDs").or_else(|| any("dashboardUID")))
    .bind(first("starred").as_deref() == Some("true"))
    .bind(first("sort").as_deref() == Some("alpha-desc"))
    .bind(limit)
    .bind(offset)
    .bind(&me.org_role)
    .bind(first("panels").as_deref() == Some("true"))
    .bind(first("usage").as_deref() == Some("true"))
    // The counter to sort by, most used first.
    .bind(match first("sort").as_deref() {
        Some("views-desc") => Some("views_last_30_days"),
        Some("queries-desc") => Some("queries_last_30_days"),
        Some("errors-desc") => Some("errors_last_30_days"),
        _ => None,
    })
    .bind(level)
    .bind(ids("dashboardIds"))
    .bind(ids("folderIds"))
    // What the counter counts, only next to a counter.
    .bind(match first("sort").as_deref() {
        Some("views-desc") => Some("Views in 30 days"),
        Some("queries-desc") => Some("Queries in 30 days"),
        Some("errors-desc") => Some("Errors in 30 days"),
        _ => None,
    })
    .fetch_one(&pool)
    .await?;
    Ok(Json(hits))
}

async fn sorting(_me: Session) -> Json<Value> {
    let option = |name: &str, label: &str| json!({ "name": name, "displayName": label, "description": "", "meta": "" });
    Json(
        json!({ "sortOptions": [option("alpha-asc", "Title A to Z"), option("alpha-desc", "Title Z to A"),
        option("views-desc", "Most viewed, last 30 days"), option("queries-desc", "Most queries, last 30 days"),
        option("errors-desc", "Most errors, last 30 days")] }),
    )
}

async fn tags(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let tags = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('term', term, 'count', uses) ORDER BY term), '[]')
         FROM (SELECT term, count(*) AS uses FROM dashboard, unnest(tags) AS term
               WHERE org_id = $1 AND access_level(id, folder_id, $2, $3) > 0 GROUP BY term) s",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Json(tags))
}

/// Stars are personal, so any member may set them.
pub(crate) async fn star(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let id = permissions::dashboard(&pool, &me, &uid, permissions::VIEW).await?;
    sqlx::query("INSERT INTO star (account_id, dashboard_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(me.account_id)
        .bind(id)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Dashboard starred" })))
}

pub(crate) async fn unstar(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let id = permissions::dashboard(&pool, &me, &uid, permissions::VIEW).await?;
    sqlx::query("DELETE FROM star WHERE account_id = $1 AND dashboard_id = $2")
        .bind(me.account_id)
        .bind(id)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Dashboard unstarred" })))
}
