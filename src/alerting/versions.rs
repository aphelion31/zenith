//! Earlier versions of rules and the rules that were deleted. Bringing one back is writing it
//! again through the rules API.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{rules, settings::Settings};
use crate::{AppState, error::Error, session::Session};

const DELETED_SECONDS: i64 = 30 * 86_400;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/rules/deleted", get(deleted))
        .route("/api/v1/rules/{uid}/versions", get(of_rule))
}

#[derive(sqlx::FromRow)]
struct Version {
    id: i64,
    rule_uid: String,
    folder_uid: String,
    rule_group: String,
    interval_seconds: i32,
    spec: sqlx::types::Json<rules::Rule>,
    deleted: bool,
    at: DateTime<Utc>,
}

/// Newest first. A version is seen by those who may see the folder it was in. When that folder is
/// gone, only an Admin does.
async fn versions(pool: &PgPool, me: &Session, uid: Option<&str>, action: &str) -> Result<Vec<Value>, Error> {
    let rows: Vec<Version> = sqlx::query_as(
        "SELECT v.id, v.rule_uid, v.folder_uid, v.rule_group, v.interval_seconds, v.spec, v.deleted, v.at
         FROM alert_rule_version v LEFT JOIN folder f ON f.org_id = v.org_id AND f.uid = v.folder_uid
         WHERE v.org_id = $1
           AND CASE WHEN f.id IS NULL THEN $3 = 'Admin' AND NOT role_removed($1, $3, $2, ARRAY[$5])
               ELSE may_rules(f.id, $2, $3, $5) END
           AND CASE WHEN $4::text IS NULL
               THEN v.deleted AND NOT EXISTS
                   (SELECT 1 FROM alert_rule r WHERE r.org_id = v.org_id AND r.uid = v.rule_uid)
                   AND v.id = (SELECT max(id) FROM alert_rule_version l
                       WHERE l.org_id = v.org_id AND l.rule_uid = v.rule_uid)
               ELSE v.rule_uid = $4 END
         ORDER BY v.id DESC",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(uid)
    .bind(action)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let mut rule = rules::from_row(me.org_id, (row.rule_uid, row.spec));
            rule.folder_uid = row.folder_uid;
            rule.rule_group = row.rule_group;
            json!({ "id": row.id, "at": row.at, "deleted": row.deleted, "interval": row.interval_seconds, "rule": rule })
        })
        .collect())
}

pub async fn of_rule(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let found = versions(&pool, &me, Some(&uid), "alert.rules:read").await?;
    if found.is_empty() {
        return Err(Error::new(StatusCode::NOT_FOUND, "Alert rule not found"));
    }
    Ok(Json(json!(found)))
}

pub async fn deleted(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    // The list to restore from is for those who may delete there.
    Ok(Json(json!(versions(&pool, &me, None, "alert.rules:delete").await?)))
}

pub(crate) async fn readable_deleted(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    versions(pool, me, None, "alert.rules:read").await
}

/// Forgets what the retention settings no longer keep.
pub async fn prune(pool: &PgPool, settings: &Settings, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let kept = settings.zero_or_seconds("unified_alerting.deleted_rule_retention");
    sqlx::query(
        "DELETE FROM alert_rule_version v WHERE NOT EXISTS
             (SELECT 1 FROM alert_rule r WHERE r.org_id = v.org_id AND r.uid = v.rule_uid)
         AND (SELECT max(at) FROM alert_rule_version l WHERE l.org_id = v.org_id AND l.rule_uid = v.rule_uid)
             <= $1 - make_interval(secs => $2)",
    )
    .bind(now)
    .bind(kept.unwrap_or(DELETED_SECONDS) as f64)
    .execute(pool)
    .await?;
    let most = settings.number("unified_alerting.rule_version_record_limit");
    if let Some(most @ 1..) = most {
        sqlx::query(
            "DELETE FROM alert_rule_version WHERE id IN (SELECT id FROM
                 (SELECT id, row_number() OVER (PARTITION BY org_id, rule_uid ORDER BY id DESC) AS number
                  FROM alert_rule_version) numbered WHERE number > $1)",
        )
        .bind(most)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");
    const RULES: &str = "/api/v1/provisioning/alert-rules";
    const DELETED: &str = "/api/v1/rules/deleted";

    async fn read(pool: &PgPool, path: &str) -> Vec<Value> {
        let (status, body) = call(pool, "GET", path, ADMIN, None).await;
        assert!(status == 200 || status == 404, "{status} {body}");
        body.as_array().cloned().unwrap_or_default()
    }

    #[sqlx::test]
    async fn an_admin_forgets_a_deleted_rule_for_good(pool: PgPool) {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let rule = json!({ "uid": "r", "title": "gone", "folderUID": "infra", "ruleGroup": "g",
            "condition": "A", "data": [{ "refId": "A", "datasourceUid": "x" }] });
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule)).await.0, 201);
        let list = "/api/ruler/grafana/api/v1/rules/?deleted=true";
        let trash = "/api/ruler/grafana/api/v1/trash/rule/guid";
        // A rule that still exists keeps its history.
        let kept: i64 = sqlx::query_scalar("SELECT max(id) FROM alert_rule_version")
            .fetch_one(&pool)
            .await
            .unwrap();
        let path = format!("{trash}/{kept}");
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "DELETE", &format!("{RULES}/r"), ADMIN, None).await.0, 204);

        let (status, found) = call(&pool, "GET", list, ADMIN, None).await;
        assert_eq!(status, 200, "{found}");
        let gone = &found[""][0]["rules"][0]["grafana_alert"];
        assert_eq!(gone["title"], "gone");
        let path = format!("{trash}/{}", gone["guid"].as_str().unwrap());
        assert_eq!(call(&pool, "GET", list, Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "DELETE", &path, Some("user"), None).await.0, 403);
        // Nor does an Editor, who restores over the other list.
        sqlx::query(
            "UPDATE org_member SET role = 'Editor' WHERE account_id =
             (SELECT id FROM account WHERE email = 'user@example.com')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(call(&pool, "GET", list, Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "DELETE", &path, Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", list, ADMIN, None).await.1, json!({}));
        assert!(read(&pool, "/api/v1/rules/r/versions").await.is_empty());
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 404);
    }

    #[sqlx::test]
    async fn changes_and_deletions_are_kept_for_those_who_may_see_the_folder(pool: PgPool) {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let mut rule = json!({ "uid": "r", "title": "first", "folderUID": "infra", "ruleGroup": "g",
            "condition": "A", "noDataState": "OK", "execErrState": "Error",
            "data": [{ "refId": "A", "datasourceUid": "x" }] });
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule.clone())).await.0, 201);
        let one = format!("{RULES}/r");
        // Writing the same again is no new version.
        for title in ["first", "second"] {
            rule["title"] = json!(title);
            assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(rule.clone())).await.0, 200);
        }
        let path = "/api/v1/rules/r/versions";
        let versions = read(&pool, path).await;
        let titles: Vec<&Value> = versions.iter().map(|version| &version["rule"]["title"]).collect();
        assert_eq!(titles, ["second", "first"]);
        assert!(read(&pool, DELETED).await.is_empty());

        assert_eq!(call(&pool, "DELETE", &one, ADMIN, None).await.0, 204);
        let gone = read(&pool, DELETED).await;
        assert_eq!((gone.len(), &gone[0]["rule"]["title"]), (1, &json!("second")));
        assert_eq!(call(&pool, "GET", DELETED, Some("user"), None).await.0, 403);
        // It comes back by writing what was kept.
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(gone[0]["rule"].clone())).await.0,
            201
        );
        assert!(read(&pool, DELETED).await.is_empty());

        sqlx::query("INSERT INTO server_setting VALUES ('unified_alerting.rule_version_record_limit', '2')")
            .execute(&pool)
            .await
            .unwrap();
        let prune_now = async || {
            let settings = Settings::load(&pool).await.unwrap();
            prune(&pool, &settings, Utc::now()).await.unwrap();
        };
        prune_now().await;
        assert_eq!(read(&pool, path).await.len(), 2);

        let hidden = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
        let permissions = "/api/folders/infra/permissions";
        assert_eq!(call(&pool, "POST", permissions, ADMIN, Some(hidden)).await.0, 200);
        assert_eq!(call(&pool, "GET", path, Some("user"), None).await.0, 404);

        assert_eq!(call(&pool, "DELETE", &one, ADMIN, None).await.0, 204);
        sqlx::query("INSERT INTO server_setting VALUES ('unified_alerting.deleted_rule_retention', '0')")
            .execute(&pool)
            .await
            .unwrap();
        prune_now().await;
        assert!(read(&pool, DELETED).await.is_empty());
    }

    #[sqlx::test]
    async fn another_org_sees_none_of_it(pool: PgPool) {
        sqlx::query(
            "INSERT INTO alert_rule_version
                 (org_id, rule_uid, folder_uid, rule_group, title, is_paused, interval_seconds, spec, deleted)
             VALUES (1, 'r', 'gone', 'g', 't', false, 60, $1, true)",
        )
        .bind(json!({ "title": "t", "data": [] }))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(read(&pool, DELETED).await.len(), 1);
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert!(read(&pool, DELETED).await.is_empty());
        assert_eq!(call(&pool, "GET", "/api/v1/rules/r/versions", ADMIN, None).await.0, 404);
    }
}
