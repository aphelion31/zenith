//! The search behind the browse page and the dashboard pickers.
//! Dependencies: PostgreSQL. Main function: search. Side effects: None.

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::within;
use crate::{error::Error, session::Session};

/// Dashboards and folders the session may see, by title. Repeatable parameters such as `tag` rule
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
    let found: Value = sqlx::query_scalar(
        "WITH item AS (
             SELECT 'dashboards' AS resource, d.uid, d.title, d.tags, d.data ->> 'description' AS description,
                 f.uid AS folder, access_level(d.id, d.folder_id, $2, $3) AS level
             FROM dashboard d LEFT JOIN folder f
                 ON f.id = d.folder_id AND access_level(NULL, f.id, $2, $3) > 0
             -- A draft is listed for the one who made it only.
             WHERE d.org_id = $1 AND (d.data ->> 'draft' IS DISTINCT FROM 'true' OR d.created_by = $2)
             UNION ALL
             SELECT 'folders', f.uid, f.title, '{}', f.description, p.uid, access_level(NULL, f.id, $2, $3)
             FROM folder f LEFT JOIN folder p
                 ON p.id = f.parent_id AND access_level(NULL, p.id, $2, $3) > 0
             WHERE f.org_id = $1
         ), found AS (
             SELECT * FROM item
             WHERE level >= $4 AND strpos(lower(title), lower($5)) > 0 AND tags @> $6
                 AND ($7::text[] IS NULL OR resource = ANY($7))
                 AND ($8::text IS NULL OR coalesce(folder, 'general') = $8)
                 AND ($9::text[] IS NULL OR uid = ANY($9))
                 -- No folder here is owned by a team.
                 AND NOT $10
         )
         SELECT jsonb_build_object(
             'totalHits', (SELECT count(*) FROM found),
             'hits', (SELECT coalesce(jsonb_agg(jsonb_build_object('resource', resource, 'name', uid,
                     'title', title, 'folder', coalesce(folder, ''), 'tags', tags,
                     'description', coalesce(description, ''))), '[]')
                 FROM (SELECT * FROM found
                       ORDER BY CASE WHEN $11 THEN lower(title) END DESC, lower(title), uid
                       LIMIT $12 OFFSET $13) page),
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
    .bind(first("ownerReference").is_some())
    .bind(first("sort").as_deref() == Some("-title"))
    .bind(number("limit").unwrap_or(50).clamp(1, 100_000))
    .bind(number("offset").unwrap_or(0).max(0))
    .bind(first("facet").as_deref() == Some("tags"))
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}
