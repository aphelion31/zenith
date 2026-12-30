//! The search behind the browse page and the dashboard pickers.
//! Dependencies: PostgreSQL. Main function: search. Side effects: None.

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde_json::Value;
use sqlx::PgPool;

use super::within;
use crate::{error::Error, session::Session};

/// What a usage sort may count, as the frontend names it.
const COUNTERS: [&str; 4] = [
    "views_total",
    "views_last_30_days",
    "errors_total",
    "errors_last_30_days",
];

/// Dashboards and folders the session may see, by title or by use. Repeatable parameters such as `tag` rule
/// out a plain struct here.
pub(super) async fn search(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let all = |name: &str| -> Vec<String> {
        let found = params.iter().filter(|(key, value)| key == name && !value.is_empty());
        found.map(|(_, value)| value.clone()).collect()
    };
    let first = |name: &str| all(name).into_iter().next();
    let number = |name: &str| first(name).and_then(|value| value.parse::<i64>().ok());
    let names = Some(all("name")).filter(|names| !names.is_empty());
    let types: Vec<String> = all("type").iter().map(|kind| format!("{kind}s")).collect();
    let types = Some(types).filter(|types| !types.is_empty());
    let text = first("query").filter(|text| text != "*").unwrap_or_default();
    // "-" sorts the most first.
    let sort = first("sort").unwrap_or_default();
    let (ascending, field) = match sort.strip_prefix('-') {
        Some(field) => (false, field),
        None => (true, sort.as_str()),
    };
    let counter = COUNTERS.iter().find(|counter| **counter == field).copied();
    let owners = Some(all("ownerReference")).filter(|owners| !owners.is_empty());
    let found: Value = sqlx::query_scalar(
        "WITH item AS (
             SELECT 'dashboards' AS resource, d.uid, d.title, d.tags, d.data ->> 'description' AS description,
                 f.uid AS folder, access_level(d.id, d.folder_id, $2, $3) AS level,
                 d.id AS board, d.data, NULL::text AS owner
             FROM dashboard d LEFT JOIN folder f
                 ON f.id = d.folder_id AND access_level(NULL, f.id, $2, $3) > 0
             -- A draft is listed for the one who made it only.
             WHERE d.org_id = $1 AND (d.data ->> 'draft' IS DISTINCT FROM 'true' OR d.created_by = $2)
             UNION ALL
             SELECT 'folders', f.uid, f.title, '{}', f.description, p.uid, access_level(NULL, f.id, $2, $3),
                 NULL, NULL, 'iam.grafana.app/Team/' || f.owner_team_id
             FROM folder f LEFT JOIN folder p
                 ON p.id = f.parent_id AND access_level(NULL, p.id, $2, $3) > 0
             WHERE f.org_id = $1
         ), found AS (
             SELECT resource, uid, title, tags, description, folder,
                 CASE WHEN $15::text IS NOT NULL THEN (
                     SELECT coalesce(sum(CASE WHEN $15 LIKE 'views%' THEN views ELSE errors END)
                         FILTER (WHERE $15 LIKE '%total' OR day > current_date - 30), 0)
                     FROM dashboard_usage u WHERE u.dashboard_id = item.board) END AS used
             FROM item
             WHERE level >= $4 AND tags @> $6
                 AND (strpos(lower(title), lower($5)) > 0 OR $16 AND EXISTS (
                     SELECT 1 FROM (
                         SELECT jsonb_path_query(item.data, '$.panels[*].title')
                         UNION ALL SELECT jsonb_path_query(item.data, '$.panels[*].panels[*].title')) p (panel)
                     WHERE strpos(lower(panel #>> '{}'), lower($5)) > 0))
                 AND ($7::text[] IS NULL OR resource = ANY($7))
                 AND ($8::text IS NULL OR coalesce(folder, 'general') = $8)
                 AND ($9::text[] IS NULL OR uid = ANY($9))
                 AND ($10::text[] IS NULL OR owner = ANY($10))
         )
         SELECT jsonb_build_object(
             'totalHits', (SELECT count(*) FROM found),
             'hits', (SELECT coalesce(jsonb_agg(jsonb_build_object('resource', resource, 'name', uid,
                     'title', title, 'folder', coalesce(folder, ''), 'tags', tags,
                     'description', coalesce(description, ''),
                     'field', CASE WHEN $15::text IS NULL THEN '{}' ELSE jsonb_build_object($15::text, used) END)
                     ORDER BY place), '[]')
                 FROM (SELECT *, row_number() OVER (ORDER BY
                           CASE WHEN $17 THEN used END, CASE WHEN NOT $17 THEN used END DESC,
                           CASE WHEN $11 THEN lower(title) END DESC, lower(title), uid) AS place
                       FROM found ORDER BY place LIMIT $12 OFFSET $13) page),
             'facets', CASE WHEN $14 THEN jsonb_build_object('tags', jsonb_build_object('terms',
                 (SELECT coalesce(jsonb_agg(jsonb_build_object('term', term, 'count', uses) ORDER BY term), '[]')
                  FROM (SELECT term, count(*) AS uses FROM found, unnest(tags) AS term GROUP BY term) t)))
                 END)",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    // The level of access a hit needs.
    .bind(if first("permission").is_some_and(|p| p.eq_ignore_ascii_case("edit")) {
        crate::dashboards::permissions::EDIT
    } else {
        crate::dashboards::permissions::VIEW
    })
    .bind(text)
    .bind(all("tag"))
    .bind(types)
    .bind(first("folder"))
    .bind(names)
    .bind(owners)
    .bind(sort == "-title")
    .bind(number("limit").unwrap_or(50).clamp(1, 100_000))
    .bind(number("offset").unwrap_or(0).max(0))
    .bind(first("facet").as_deref() == Some("tags"))
    .bind(counter)
    .bind(first("panelTitleSearch").as_deref() == Some("true"))
    .bind(ascending)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}
