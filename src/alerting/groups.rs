//! Rule groups: rules of one folder that are evaluated together, in order, on one interval.

use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use super::rules::{Row, Rule, Verb, from_row, refused, require_folder, require_savable};
use super::settings::Settings;
use crate::{
    AppState,
    dashboards::permissions::{self, EDIT},
    error::Error,
    session::Session,
};

/// The scheduler wakes up this often, so intervals are a multiple of it.
const TICK_SECONDS: i32 = 10;
const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "Rule group not found");

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/api/v1/provisioning/folder/{folder}/rule-groups/{group}",
        get(read).put(save).delete(remove),
    )
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Group {
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "folderUid")]
    pub folder_uid: String,
    /// Seconds between two evaluations.
    pub interval: i32,
    pub rules: Vec<Rule>,
}

async fn load(conn: &mut PgConnection, org_id: i64, folder_uid: String, title: String) -> Result<Json<Group>, Error> {
    let interval: Option<i32> = sqlx::query_scalar(
        "SELECT min(interval_seconds) FROM alert_rule WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3",
    )
    .bind(org_id)
    .bind(&folder_uid)
    .bind(&title)
    .fetch_one(&mut *conn)
    .await?;
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT uid, spec FROM alert_rule WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3
         ORDER BY position, title",
    )
    .bind(org_id)
    .bind(&folder_uid)
    .bind(&title)
    .fetch_all(conn)
    .await?;
    Ok(Json(Group {
        interval: interval.ok_or(NOT_FOUND)?,
        rules: rows.into_iter().map(|row| from_row(org_id, row)).collect(),
        title,
        folder_uid,
    }))
}

pub async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path((folder, group)): Path<(String, String)>,
) -> Result<Json<Group>, Error> {
    require_folder(&pool, &me, &folder, Verb::Read).await?;
    load(&mut *pool.acquire().await?, me.org_id, folder, group).await
}

/// Saves a group from a provisioning file.
pub async fn provision(me: Session, pool: PgPool, folder: String, title: String, group: Value) -> anyhow::Result<()> {
    let group: Group = serde_json::from_value(group)?;
    let _ = save(me, State(pool), Path((folder, title)), Json(group)).await?;
    Ok(())
}

/// Makes the group exactly what is sent: rules left out are deleted, the rest keep their uid and state.
pub async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Path((folder, title)): Path<(String, String)>,
    Json(group): Json<Group>,
) -> Result<Json<Group>, Error> {
    require_folder(&pool, &me, &folder, Verb::Replace).await?;
    let refuse = |problem| Error::new(StatusCode::BAD_REQUEST, problem);
    if group.interval <= 0 || group.interval % TICK_SECONDS != 0 {
        return Err(refuse("The interval must be a multiple of 10 seconds"));
    }
    if i64::from(group.interval) < Settings::load(&pool).await?.min_interval() {
        return Err(refuse("The interval is below the smallest one this server allows"));
    }
    if group.rules.is_empty() {
        return Err(refuse("A group needs at least one rule. Delete the group instead"));
    }
    let mut rules = group.rules;
    for rule in &mut rules {
        rule.folder_uid.clone_from(&folder);
        rule.rule_group.clone_from(&title);
        rule.admit(&pool, me.org_id).await?;
        require_savable(&pool, &me, rule).await?;
    }
    let mut tx = pool.begin().await?;
    // A rule sent with the uid of one elsewhere moves here, which changes that folder too.
    let least: Option<i32> = sqlx::query_scalar(
        "SELECT min(rule_level(f.id, $3, $4))
         FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND r.uid = ANY($2)",
    )
    .bind(me.org_id)
    .bind(rules.iter().map(|rule| rule.uid.as_str()).collect::<Vec<_>>())
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&mut *tx)
    .await?;
    permissions::need(least.unwrap_or(EDIT), EDIT, "Alert rule not found")?;
    let mut kept = HashSet::new();
    for (position, rule) in (0_i32..).zip(&rules) {
        let uid: String = sqlx::query_scalar(
            "INSERT INTO alert_rule
                 (org_id, uid, folder_uid, rule_group, title, is_paused, spec, interval_seconds, position)
             VALUES ($1, COALESCE(NULLIF($2, ''), gen_random_uuid()::text), $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (org_id, uid) DO UPDATE SET folder_uid = excluded.folder_uid,
                 rule_group = excluded.rule_group, title = excluded.title, is_paused = excluded.is_paused,
                 spec = excluded.spec, interval_seconds = excluded.interval_seconds,
                 position = excluded.position, updated_at = now()
             RETURNING uid",
        )
        .bind(me.org_id)
        .bind(&rule.uid)
        .bind(&rule.folder_uid)
        .bind(&rule.rule_group)
        .bind(rule.title.trim())
        .bind(rule.is_paused)
        .bind(sqlx::types::Json(rule))
        .bind(group.interval)
        .bind(position)
        .fetch_one(&mut *tx)
        .await
        .map_err(refused)?;
        if !kept.insert(uid) {
            return Err(refuse("Two rules in the group have the same uid"));
        }
    }
    sqlx::query("DELETE FROM alert_rule WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3 AND uid <> ALL($4)")
        .bind(me.org_id)
        .bind(&folder)
        .bind(&title)
        .bind(Vec::from_iter(kept))
        .execute(&mut *tx)
        .await?;
    let saved = load(&mut tx, me.org_id, folder, title).await?;
    // Titles are compared here, so two rules can swap theirs.
    tx.commit().await.map_err(refused)?;
    Ok(saved)
}

pub async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((folder, group)): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    require_folder(&pool, &me, &folder, Verb::Delete).await?;
    let done = sqlx::query("DELETE FROM alert_rule WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3")
        .bind(me.org_id)
        .bind(folder)
        .bind(group)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The groups of an org that run as a sequence, as (folder uid, group).
pub async fn sequences(pool: &PgPool, org_id: i64) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT folder_uid, rule_group FROM rule_sequence WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await
}

/// Makes a group a sequence or ends that. The caller checks that the folder may be edited.
pub async fn set_sequence(pool: &PgPool, org_id: i64, folder: &str, group: &str, on: bool) -> Result<(), sqlx::Error> {
    let query = if on {
        "INSERT INTO rule_sequence (org_id, folder_uid, rule_group) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM rule_sequence WHERE org_id = $1 AND folder_uid = $2 AND rule_group = $3"
    };
    sqlx::query(query)
        .bind(org_id)
        .bind(folder)
        .bind(group)
        .execute(pool)
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;
    use serde_json::{Value, json};

    const GROUP: &str = "/api/v1/provisioning/folder/infra/rule-groups/disk";
    const RULES: &str = "/api/v1/provisioning/alert-rules";
    const ADMIN: Option<&str> = Some("superadmin");

    fn rule(uid: &str, title: &str) -> Value {
        json!({
            "uid": uid, "title": title, "condition": "A", "data": [{ "refId": "A" }],
            "noDataState": "OK", "execErrState": "OK", "for": "0"
        })
    }

    fn titles(group: &Value) -> Vec<(&str, &str)> {
        let rules = group["rules"].as_array().unwrap();
        assert!(rules.iter().all(|rule| rule["ruleGroup"] == "disk"));
        rules
            .iter()
            .map(|rule| (rule["uid"].as_str().unwrap(), rule["title"].as_str().unwrap()))
            .collect()
    }

    async fn put(pool: &PgPool, interval: i32, rules: Value) -> (u16, Value) {
        let body = json!({ "interval": interval, "rules": rules });
        call(pool, "PUT", GROUP, ADMIN, Some(body)).await
    }

    async fn folder(pool: &PgPool) {
        let body = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
    }

    #[sqlx::test]
    async fn saving_a_group_replaces_its_rules_and_keeps_their_order(pool: PgPool) {
        folder(&pool).await;
        let (status, saved) = put(&pool, 30, json!([rule("b", "Beta"), rule("a", "Alpha")])).await;
        assert_eq!((status, saved["interval"].as_i64()), (200, Some(30)));
        assert_eq!(titles(&saved), [("b", "Beta"), ("a", "Alpha")]);

        // Swapped titles, one new rule, and later one rule left out.
        let (status, saved) = put(
            &pool,
            60,
            json!([rule("a", "Beta"), rule("b", "Alpha"), rule("c", "Gamma")]),
        )
        .await;
        assert_eq!(status, 200, "{saved}");
        assert_eq!(titles(&saved), [("a", "Beta"), ("b", "Alpha"), ("c", "Gamma")]);
        assert_eq!(put(&pool, 60, json!([rule("c", "Gamma")])).await.0, 200);
        let read = call(&pool, "GET", GROUP, ADMIN, None).await.1;
        assert_eq!(titles(&read), [("c", "Gamma")]);
        assert_eq!(call(&pool, "GET", &format!("{RULES}/a"), ADMIN, None).await.0, 404);
    }

    #[sqlx::test]
    async fn a_refused_group_changes_nothing(pool: PgPool) {
        assert_eq!(
            put(&pool, 60, json!([rule("a", "Alpha")])).await.0,
            404,
            "no folder yet"
        );
        folder(&pool).await;
        assert_eq!(put(&pool, 60, json!([rule("a", "Alpha")])).await.0, 200);
        for (interval, rules) in [
            (0, json!([rule("a", "Changed")])),
            (15, json!([rule("a", "Changed")])),
            (60, json!([])),
            (60, json!([rule("a", "Changed"), rule("a", "Again")])),
            (60, json!([rule("a", "Same"), rule("b", "Same")])),
            (60, json!([rule("a", "Changed"), rule("b", " ")])),
        ] {
            assert_eq!(put(&pool, interval, rules.clone()).await.0, 400, "{interval} {rules}");
        }
        let read = call(&pool, "GET", GROUP, ADMIN, None).await.1;
        assert_eq!(titles(&read), [("a", "Alpha")]);
    }

    #[sqlx::test]
    async fn a_rule_added_alone_joins_the_group_at_the_end(pool: PgPool) {
        folder(&pool).await;
        assert_eq!(put(&pool, 120, json!([rule("z", "Zeta")])).await.0, 200);
        let mut single = rule("a", "Alpha");
        single["folderUID"] = json!("infra");
        single["ruleGroup"] = json!("disk");
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(single)).await.0, 201);
        let read = call(&pool, "GET", GROUP, ADMIN, None).await.1;
        assert_eq!(read["interval"], 120);
        assert_eq!(titles(&read), [("z", "Zeta"), ("a", "Alpha")]);
    }

    #[sqlx::test]
    async fn viewers_read_only_and_a_deleted_group_is_gone(pool: PgPool) {
        folder(&pool).await;
        assert_eq!(put(&pool, 60, json!([rule("a", "Alpha")])).await.0, 200);
        let body = json!({ "interval": 60, "rules": [rule("a", "Changed")] });
        assert_eq!(call(&pool, "GET", GROUP, Some("user"), None).await.0, 200);
        assert_eq!(call(&pool, "PUT", GROUP, Some("user"), Some(body)).await.0, 403);
        assert_eq!(call(&pool, "DELETE", GROUP, Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "DELETE", GROUP, ADMIN, None).await.0, 204);
        assert_eq!(call(&pool, "DELETE", GROUP, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "GET", GROUP, ADMIN, None).await.0, 404);
    }
}
