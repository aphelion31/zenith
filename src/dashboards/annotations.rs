//! Annotations: notes on a point or a range in time, optionally tied to a dashboard panel.
//! Times are milliseconds since the Unix epoch.

use crate::{
    alerting::duration,
    platform::{self, Settings},
};
use std::time::SystemTime;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found, permissions};
use crate::{AppState, error::Error, session::Session};

const MISSING: &str = "Annotation not found";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/annotations", get(list).post(create))
        .route("/api/annotations/graphite", post(graphite))
        .route("/api/annotations/mass-delete", post(mass_delete))
        .route("/api/annotations/tags", get(tags))
        .route(
            "/api/annotations/{id}",
            get(one).put(replace).patch(patch).delete(remove),
        )
}

#[derive(Default)]
struct Filter {
    id: Option<i64>,
    from: Option<i64>,
    to: Option<i64>,
    dashboard_uid: Option<String>,
    dashboard_id: Option<i64>,
    panel_id: Option<i64>,
    user_id: Option<i64>,
    tags: Vec<String>,
    match_any: bool,
    /// `alert` for changes of alert state alone, `annotation` for notes alone.
    kind: Option<String>,
    alert_uid: Option<String>,
    limit: i64,
}

async fn find(pool: &PgPool, me: &Session, filter: Filter) -> Result<Value, Error> {
    let found = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(item ORDER BY ends DESC, starts DESC), '[]') FROM (SELECT * FROM (
             SELECT n.time_end AS ends, n.time AS starts, jsonb_build_object(
                 'id', n.id, 'dashboardId', coalesce(n.dashboard_id, 0), 'dashboardUID', d.uid,
                 'panelId', coalesce(n.panel_id, 0), 'time', n.time, 'timeEnd', n.time_end,
                 'text', n.text, 'tags', n.tags, 'data', n.data,
                 'userId', a.id, 'userUID', a.id::text, 'login', a.email, 'email', a.email,
                 'avatarUrl', '/avatar/' || md5(a.email),
                 'alertId', 0, 'alertUID', '', 'alertName', '', 'prevState', '', 'newState', '',
                 'created', (extract(epoch FROM n.created_at) * 1000)::bigint,
                 'updated', (extract(epoch FROM n.updated_at) * 1000)::bigint) AS item
             FROM annotation n
             JOIN account a ON a.id = n.created_by
             LEFT JOIN dashboard d ON d.id = n.dashboard_id
             WHERE n.org_id = $1
                 AND (n.dashboard_id IS NULL OR access_level(d.id, d.folder_id, $12, $13) > 0)
                 AND ($2::bigint IS NULL OR n.id = $2)
                 AND ($3::bigint IS NULL OR n.time_end >= $3)
                 AND ($4::bigint IS NULL OR n.time <= $4)
                 AND ($5::text IS NULL OR d.uid = $5)
                 AND ($6::bigint IS NULL OR n.dashboard_id = $6)
                 AND ($7::bigint IS NULL OR n.panel_id = $7)
                 AND ($8::bigint IS NULL OR n.created_by = $8)
                 AND (cardinality($9::text[]) = 0 OR CASE WHEN $10 THEN n.tags && $9 ELSE n.tags @> $9 END)
                 AND $14::text IS DISTINCT FROM 'alert' AND $15::text IS NULL
             UNION ALL
             -- Changes of alert state. Their ids are negative, apart from those of notes.
             SELECT ms, ms, jsonb_build_object(
                 'id', -h.id, 'alertId', r.id, 'alertUID', h.rule_uid, 'alertName', r.title,
                 'dashboardId', coalesce(d.id, 0), 'dashboardUID', d.uid,
                 'panelId', coalesce((r.spec -> 'annotations' ->> '__panelId__')::bigint, 0),
                 'time', ms, 'timeEnd', ms, 'tags', '[]'::jsonb,
                 'text', r.title || ' ' || h.labels::text,
                 'prevState', replace(h.previous, 'Firing', 'Alerting'),
                 'newState', replace(h.current, 'Firing', 'Alerting'),
                 'created', ms, 'updated', ms)
             FROM alert_history h
             CROSS JOIN LATERAL (SELECT (extract(epoch FROM h.at) * 1000)::bigint AS ms) t
             JOIN alert_rule r ON r.org_id = h.org_id AND r.uid = h.rule_uid
             JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
             LEFT JOIN dashboard d ON d.org_id = r.org_id
                 AND d.uid = r.spec -> 'annotations' ->> '__dashboardUid__'
             WHERE h.org_id = $1 AND access_level(NULL, f.id, $12, $13) > 0
                 AND $14::text IS DISTINCT FROM 'annotation' AND $2::bigint IS NULL AND $8::bigint IS NULL
                 AND cardinality($9::text[]) = 0
                 AND ($3::bigint IS NULL OR ms >= $3)
                 AND ($4::bigint IS NULL OR ms <= $4)
                 AND ($5::text IS NULL OR d.uid = $5)
                 AND ($6::bigint IS NULL OR d.id = $6)
                 AND ($7::bigint IS NULL OR r.spec -> 'annotations' ->> '__panelId__' = $7::text)
                 AND ($15::text IS NULL OR h.rule_uid = $15)
             ) u ORDER BY ends DESC, starts DESC LIMIT $11) s",
    )
    .bind(me.org_id)
    .bind(filter.id)
    .bind(filter.from)
    .bind(filter.to)
    .bind(filter.dashboard_uid)
    .bind(filter.dashboard_id)
    .bind(filter.panel_id)
    .bind(filter.user_id)
    .bind(filter.tags)
    .bind(filter.match_any)
    .bind(filter.limit)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(filter.kind)
    .bind(filter.alert_uid)
    .fetch_one(pool)
    .await?;
    Ok(found)
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    let mut filter = Filter {
        limit: 100,
        ..Filter::default()
    };
    for (key, value) in params.into_iter().filter(|(_, value)| !value.is_empty()) {
        let number = value.parse::<i64>().ok();
        match key.as_str() {
            "from" => filter.from = number,
            "to" => filter.to = number,
            "dashboardUID" => filter.dashboard_uid = Some(value),
            "dashboardId" => filter.dashboard_id = number,
            "panelId" => filter.panel_id = number,
            // The uid of a user is its id.
            "userId" => filter.user_id = number.filter(|id| *id > 0),
            "userUID" => filter.user_id = Some(number.unwrap_or(0)),
            "type" => filter.kind = Some(value),
            "alertUID" => filter.alert_uid = Some(value),
            "limit" => filter.limit = number.unwrap_or(100).clamp(1, 5000),
            "tags" => filter.tags.push(value),
            "matchAny" => filter.match_any = value == "true",
            _ => {}
        }
    }
    Ok(Json(find(&pool, &me, filter).await?))
}

async fn load(pool: &PgPool, me: &Session, id: i64) -> Result<Value, Error> {
    let filter = Filter {
        id: Some(id),
        limit: 1,
        ..Filter::default()
    };
    let mut found = find(pool, me, filter).await?;
    found.as_array_mut().and_then(Vec::pop).ok_or(not_found(MISSING))
}

async fn one(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    Ok(Json(load(&pool, &me, id).await?))
}

/// The dashboard a request names by uid or id, which the session must be able to edit.
async fn dashboard_of(pool: &PgPool, me: &Session, uid: Option<&str>, id: Option<i64>) -> Result<Option<i64>, Error> {
    if let Some(uid) = uid.filter(|uid| !uid.is_empty()) {
        return Ok(Some(permissions::dashboard(pool, me, uid, permissions::EDIT).await?));
    }
    let Some(id) = id.filter(|id| *id > 0) else {
        return Ok(None);
    };
    let uid: String = sqlx::query_scalar("SELECT uid FROM dashboard WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(not_found("Dashboard not found"))?;
    Ok(Some(permissions::dashboard(pool, me, &uid, permissions::EDIT).await?))
}

/// An annotation may be changed by whoever may edit its dashboard, one of the whole org by its Editors.
async fn editable(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    let level: Option<i32> = sqlx::query_scalar(
        "SELECT CASE WHEN n.dashboard_id IS NULL THEN CASE $4 WHEN 'Viewer' THEN 1 ELSE 4 END
             ELSE access_level(d.id, d.folder_id, $3, $4) END
         FROM annotation n LEFT JOIN dashboard d ON d.id = n.dashboard_id
         WHERE n.org_id = $1 AND n.id = $2",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?;
    permissions::need(level.unwrap_or(0), permissions::EDIT, MISSING)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Note {
    #[serde(rename = "dashboardUID")]
    dashboard_uid: Option<String>,
    dashboard_id: Option<i64>,
    panel_id: Option<i64>,
    time: Option<i64>,
    time_end: Option<i64>,
    text: Option<String>,
    tags: Option<Vec<String>>,
    data: Option<Value>,
}

/// Refuses tags that are together longer than `annotations.tags_length` characters.
async fn short_enough(pool: &PgPool, tags: Option<&[String]>) -> Result<(), Error> {
    let Some(tags) = tags else {
        return Ok(());
    };
    let most: Option<String> =
        sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'annotations.tags_length'")
            .fetch_optional(pool)
            .await?;
    let most = most.and_then(|n| n.parse().ok()).unwrap_or(500);
    if tags.iter().map(|tag| tag.chars().count()).sum::<usize>() > most {
        return Err(bad("The tags are too long together"));
    }
    Ok(())
}

/// Removes annotations that are older or more numerous than the settings keep, in batches.
/// Notes of a dashboard and notes made without one are limited apart, each per organisation.
pub async fn cleanup(pool: &PgPool, settings: &Settings) -> sqlx::Result<()> {
    let batch = platform::value(settings, "annotations.cleanupjob_batchsize").and_then(|n| n.parse().ok());
    let batch: i64 = batch.unwrap_or(100);
    for (kind, general) in [("api", true), ("dashboard", false)] {
        let value = |name: &str| platform::value(settings, &format!("annotations.{kind}.{name}"));
        let age = value("max_age").and_then(duration).filter(|s| *s > 0);
        let most = value("max_annotations_to_keep").and_then(|n| n.parse::<i64>().ok());
        let most = most.filter(|n| *n > 0);
        // Oldest first, each batch after the last id of the one before, so kept rows are read once.
        let mut last = 0i64;
        while let Some(age) = age {
            let gone: Vec<i64> = sqlx::query_scalar(
                "DELETE FROM annotation WHERE id IN (
                     SELECT id FROM annotation
                     WHERE (dashboard_id IS NULL) = $1 AND id > $2
                       AND created_at < now() - $3::bigint * interval '1 second'
                     ORDER BY id LIMIT $4) RETURNING id",
            )
            .bind(general)
            .bind(last)
            .bind(age)
            .bind(batch)
            .fetch_all(pool)
            .await?;
            let Some(highest) = gone.into_iter().max() else { break };
            last = highest;
        }
        while let Some(most) = most {
            let gone = sqlx::query(
                "DELETE FROM annotation WHERE id IN (
                     SELECT id FROM (
                         SELECT id, row_number() OVER (PARTITION BY org_id ORDER BY created_at DESC, id DESC) AS place
                         FROM annotation WHERE (dashboard_id IS NULL) = $1
                     ) AS ranked
                     WHERE place > $2 LIMIT $3)",
            )
            .bind(general)
            .bind(most)
            .bind(batch)
            .execute(pool)
            .await?;
            if gone.rows_affected() == 0 {
                break;
            }
        }
    }
    Ok(())
}

async fn insert(pool: &PgPool, me: &Session, note: Note) -> Result<Json<Value>, Error> {
    let dashboard = dashboard_of(pool, me, note.dashboard_uid.as_deref(), note.dashboard_id).await?;
    if dashboard.is_none() {
        me.require_editor()?;
    }
    let text = note
        .text
        .filter(|text| !text.is_empty())
        .ok_or(bad("text is required"))?;
    short_enough(pool, note.tags.as_deref()).await?;
    let now = SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis() as i64);
    let time = note.time.filter(|time| *time > 0).unwrap_or(now);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO annotation
             (org_id, dashboard_id, panel_id, time, time_end, text, tags, data, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind(me.org_id)
    .bind(dashboard)
    .bind(note.panel_id)
    .bind(time)
    .bind(note.time_end.filter(|end| *end >= time).unwrap_or(time))
    .bind(text)
    .bind(note.tags.unwrap_or_default())
    .bind(note.data)
    .bind(me.account_id)
    .fetch_one(pool)
    .await?;
    Ok(Json(json!({ "id": id, "message": "Annotation added" })))
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(note): Json<Note>,
) -> Result<Json<Value>, Error> {
    insert(&pool, &me, note).await
}

#[derive(Deserialize)]
struct Graphite {
    what: String,
    /// Seconds since the Unix epoch.
    when: Option<i64>,
    #[serde(default)]
    tags: Value,
    data: Option<String>,
}

async fn graphite(me: Session, State(pool): State<PgPool>, Json(event): Json<Graphite>) -> Result<Json<Value>, Error> {
    let tags = match event.tags {
        Value::String(list) => list.split_whitespace().map(str::to_owned).collect(),
        other => serde_json::from_value(other).unwrap_or_default(),
    };
    let note = Note {
        time: event.when.map(|secs| secs.saturating_mul(1000)),
        text: Some(match event.data {
            Some(data) if !data.is_empty() => format!("{}\n{data}", event.what),
            _ => event.what,
        }),
        tags: Some(tags),
        ..Note::default()
    };
    let Json(mut made) = insert(&pool, &me, note).await?;
    made["message"] = json!("Graphite annotation added");
    Ok(Json(made))
}

/// `keep` is PATCH: fields left out stay. PUT resets them.
async fn change(pool: &PgPool, me: &Session, id: i64, note: Note, keep: bool) -> Result<Json<Value>, Error> {
    editable(pool, me, id).await?;
    short_enough(pool, note.tags.as_deref()).await?;
    let changed = sqlx::query(
        "UPDATE annotation SET
             time = coalesce($3, time),
             time_end = greatest(coalesce($4, CASE WHEN $8 THEN time_end END, $3, time), coalesce($3, time)),
             text = coalesce($5, text),
             tags = coalesce($6, CASE WHEN $8 THEN tags END, '{}'),
             data = coalesce($7, CASE WHEN $8 THEN data END),
             updated_at = now()
         WHERE org_id = $1 AND id = $2",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(note.time)
    .bind(note.time_end)
    .bind(note.text)
    .bind(note.tags)
    .bind(note.data)
    .bind(keep)
    .execute(pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    let done = if keep { "patched" } else { "updated" };
    Ok(Json(json!({ "message": format!("Annotation {done}") })))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(note): Json<Note>,
) -> Result<Json<Value>, Error> {
    change(&pool, &me, id, note, false).await
}

pub(crate) async fn patch(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(note): Json<Note>,
) -> Result<Json<Value>, Error> {
    change(&pool, &me, id, note, true).await
}

pub(crate) async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    editable(&pool, &me, id).await?;
    let deleted = sqlx::query("DELETE FROM annotation WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&pool)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(not_found(MISSING));
    }
    Ok(Json(json!({ "message": "Annotation deleted" })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mass {
    annotation_id: Option<i64>,
    #[serde(rename = "dashboardUID")]
    dashboard_uid: Option<String>,
    dashboard_id: Option<i64>,
    panel_id: Option<i64>,
}

/// Deletes one annotation by id, or all annotations of one dashboard panel.
async fn mass_delete(me: Session, State(pool): State<PgPool>, Json(mass): Json<Mass>) -> Result<Json<Value>, Error> {
    let dashboard = dashboard_of(&pool, &me, mass.dashboard_uid.as_deref(), mass.dashboard_id).await?;
    let id = mass.annotation_id.filter(|id| *id > 0);
    if id.is_none() && (dashboard.is_none() || mass.panel_id.is_none()) {
        return Err(bad("Pass annotationId, or a dashboard and panelId"));
    }
    if let Some(id) = id {
        editable(&pool, &me, id).await?;
    }
    sqlx::query(
        "DELETE FROM annotation WHERE org_id = $1
         AND CASE WHEN $2::bigint IS NULL THEN dashboard_id = $3 AND panel_id = $4 ELSE id = $2 END",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(dashboard)
    .bind(mass.panel_id)
    .execute(&pool)
    .await?;
    Ok(Json(json!({ "message": "Annotations deleted" })))
}

#[derive(Deserialize)]
struct TagSearch {
    #[serde(default)]
    tag: String,
    limit: Option<u32>,
}

async fn tags(me: Session, State(pool): State<PgPool>, Query(q): Query<TagSearch>) -> Result<Json<Value>, Error> {
    let tags: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('tag', tag, 'count', uses) ORDER BY tag), '[]') FROM (
             SELECT tag, count(*) AS uses FROM annotation n
             LEFT JOIN dashboard d ON d.id = n.dashboard_id, unnest(n.tags) AS tag
             WHERE n.org_id = $1
             AND (n.dashboard_id IS NULL OR access_level(d.id, d.folder_id, $4, $5) > 0) AND strpos(lower(tag), lower($2)) > 0
             GROUP BY tag ORDER BY tag LIMIT $3) s",
    )
    .bind(me.org_id)
    .bind(q.tag)
    .bind(i64::from(q.limit.unwrap_or(100).min(1000)))
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "result": { "tags": tags } })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::testing::root, tests::call};

    #[sqlx::test]
    async fn a_viewer_with_edit_rights_on_a_dashboard_annotates_it_alone(pool: PgPool) {
        let me = crate::access::testing::viewer(&pool).await;
        let board = json!({ "dashboard": { "uid": "a", "title": "A" } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let ours = root(&pool, "POST", "/api/annotations", json!({ "text": "org" })).await["id"].clone();
        let as_user =
            async |method: &str, path: &str, body: Value| call(&pool, method, path, Some("user"), Some(body)).await.0;
        let note = json!({ "text": "n", "dashboardUID": "a", "panelId": 1 });
        assert_eq!(as_user("POST", "/api/annotations", note.clone()).await, 403);
        let rights = json!({ "items": [{ "userId": me, "permission": 2 }] });
        root(&pool, "POST", "/api/dashboards/uid/a/permissions", rights).await;
        let (status, made) = call(&pool, "POST", "/api/annotations", Some("user"), Some(note)).await;
        assert_eq!(status, 200, "{made}");
        let path = format!("/api/annotations/{}", made["id"]);
        assert_eq!(as_user("PATCH", &path, json!({ "text": "m" })).await, 200);
        assert_eq!(as_user("DELETE", &path, Value::Null).await, 200);
        // Annotations of the whole org stay with its Editors.
        assert_eq!(as_user("POST", "/api/annotations", json!({ "text": "n" })).await, 403);
        let path = format!("/api/annotations/{ours}");
        assert_eq!(as_user("PATCH", &path, json!({ "text": "m" })).await, 403);
        assert_eq!(as_user("DELETE", &path, Value::Null).await, 403);
        let mass = json!({ "annotationId": ours });
        assert_eq!(as_user("POST", "/api/annotations/mass-delete", mass).await, 403);
    }

    #[sqlx::test]
    async fn changes_of_alert_state_are_listed_with_the_notes(pool: PgPool) {
        root(&pool, "POST", "/api/folders", json!({ "uid": "f", "title": "F" })).await;
        sqlx::query(
            "INSERT INTO alert_rule (org_id, uid, folder_uid, rule_group, title, is_paused, interval_seconds,
                 position, spec) VALUES (1, 'r', 'f', 'g', 'Hot', false, 60, 0, '{}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, reason)
             VALUES (1, 'r', to_timestamp(5), '{}', 'Normal', 'Firing', '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        root(
            &pool,
            "POST",
            "/api/annotations",
            json!({ "text": "note", "time": 1000 }),
        )
        .await;
        let names = async |query: &str| -> Vec<String> {
            let found = root(&pool, "GET", &format!("/api/annotations?{query}"), Value::Null).await;
            let found = found.as_array().unwrap().iter();
            found
                .map(|a| match a["newState"].as_str() {
                    Some("") | None => a["text"].as_str().unwrap().to_owned(),
                    Some(state) => state.to_owned(),
                })
                .collect()
        };
        assert_eq!(names("").await, ["Alerting", "note"]);
        assert_eq!(names("type=alert").await, ["Alerting"]);
        assert_eq!(names("type=annotation").await, ["note"]);
        assert_eq!(names("alertUID=r").await, ["Alerting"]);
        assert_eq!(names("userUID=999").await, Vec::<String>::new());
    }

    #[sqlx::test]
    async fn settings_limit_tags_and_remove_old_annotations(pool: PgPool) {
        let note = |text: &str, tags: Value| json!({ "text": text, "tags": tags });
        root(&pool, "POST", "/api/annotations", note("a", json!([]))).await;
        let long = note("b", json!(["x".repeat(501)]));
        let (status, _) = call(&pool, "POST", "/api/annotations", Some("superadmin"), Some(long)).await;
        assert_eq!(status, 400);
        for text in ["b", "c"] {
            root(&pool, "POST", "/api/annotations", note(text, json!(["t"]))).await;
        }
        let left = || sqlx::query_scalar::<_, String>("SELECT text FROM annotation ORDER BY id").fetch_all(&pool);
        let set =
            |pairs: &[(&'static str, &str)]| -> Settings { pairs.iter().map(|(k, v)| (*k, (*v).to_owned())).collect() };
        // Nothing is removed unless asked, and the dashboard limits leave general notes alone.
        cleanup(&pool, &set(&[])).await.unwrap();
        cleanup(&pool, &set(&[("annotations.dashboard.max_annotations_to_keep", "1")]))
            .await
            .unwrap();
        assert_eq!(left().await.unwrap(), ["a", "b", "c"]);
        let keep = [
            ("annotations.api.max_annotations_to_keep", "2"),
            ("annotations.cleanupjob_batchsize", "1"),
        ];
        cleanup(&pool, &set(&keep)).await.unwrap();
        assert_eq!(left().await.unwrap(), ["b", "c"]);
        sqlx::query("UPDATE annotation SET created_at = now() - interval '2 days' WHERE text = 'b'")
            .execute(&pool)
            .await
            .unwrap();
        cleanup(&pool, &set(&[("annotations.api.max_age", "1d")]))
            .await
            .unwrap();
        assert_eq!(left().await.unwrap(), ["c"]);
        // Expired notes on both sides of a kept one, removed one at a time, with both limits set.
        for text in ["d", "e", "f"] {
            root(&pool, "POST", "/api/annotations", note(text, json!([]))).await;
        }
        sqlx::query("UPDATE annotation SET created_at = now() - interval '2 days' WHERE text IN ('c', 'e')")
            .execute(&pool)
            .await
            .unwrap();
        let both = [
            ("annotations.api.max_age", "1d"),
            ("annotations.api.max_annotations_to_keep", "1"),
            ("annotations.cleanupjob_batchsize", "1"),
        ];
        cleanup(&pool, &set(&both[..1])).await.unwrap();
        assert_eq!(left().await.unwrap(), ["d", "f"]);
        cleanup(&pool, &set(&both)).await.unwrap();
        assert_eq!(left().await.unwrap(), ["f"]);
    }
}
