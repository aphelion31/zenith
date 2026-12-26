//! Silences: mute notifications for matching alerts for a while. The alerts themselves keep running.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    notifier::Active,
    routing::{Labels, Matcher},
    settings::Settings,
};
use crate::access::basic;
use crate::{AppState, error::Error, session::Session};

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "Silence not found");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/alertmanager/grafana/api/v2/silences", get(list).post(save))
        .route("/api/alertmanager/grafana/api/v2/silence/{id}", get(read).delete(end))
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Condition {
    name: String,
    value: String,
    #[serde(default)]
    is_regex: bool,
    #[serde(default = "yes")]
    is_equal: bool,
}

impl Condition {
    fn compile(&self) -> Option<Matcher> {
        let operator = match (self.is_regex, self.is_equal) {
            (false, true) => "=",
            (false, false) => "!=",
            (true, true) => "=~",
            (true, false) => "!~",
        };
        Matcher::new(&self.name, operator, &self.value)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    #[serde(default)]
    id: String,
    matchers: Vec<Condition>,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    comment: String,
}

impl Draft {
    fn check(&self) -> Result<(), Error> {
        let matchers: Option<Vec<Matcher>> = self.matchers.iter().map(Condition::compile).collect();
        let problem = match matchers {
            None => "A matcher has a broken pattern",
            // Also true for an empty list, which would mute the whole org.
            Some(matchers) if matchers.iter().all(|matcher| matcher.accepts(&Labels::new())) => {
                "At least one matcher must require a label"
            }
            _ if self.ends_at <= self.starts_at || self.ends_at <= Utc::now() => {
                "A silence must end later than it starts"
            }
            _ if self.comment.trim().is_empty() => "Say why this is silenced",
            _ => return Ok(()),
        };
        Err(Error::new(StatusCode::BAD_REQUEST, problem))
    }
}

#[derive(sqlx::FromRow)]
struct Silence {
    id: String,
    matchers: sqlx::types::Json<Vec<Condition>>,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    created_by: String,
    comment: String,
}

impl Silence {
    fn view(&self, now: DateTime<Utc>) -> Value {
        let state = if self.ends_at <= now {
            "expired"
        } else if self.starts_at > now {
            "pending"
        } else {
            "active"
        };
        json!({
            "id": self.id,
            "matchers": self.matchers.0,
            "startsAt": self.starts_at,
            "endsAt": self.ends_at,
            "updatedAt": self.starts_at,
            "createdBy": self.created_by,
            "comment": self.comment,
            "status": { "state": state },
        })
    }
}

/// Notes on each alert the silences in force at `now` that match it.
pub async fn apply(pool: &PgPool, org_id: i64, now: DateTime<Utc>, alerts: &mut [Active]) -> Result<(), sqlx::Error> {
    let rows: Vec<(String, sqlx::types::Json<Vec<Condition>>)> =
        sqlx::query_as("SELECT id, matchers FROM silence WHERE org_id = $1 AND starts_at <= $2 AND ends_at > $2")
            .bind(org_id)
            .bind(now)
            .fetch_all(pool)
            .await?;
    for (id, conditions) in rows {
        let Some(matchers) = conditions.iter().map(Condition::compile).collect::<Option<Vec<_>>>() else {
            continue;
        };
        for one in &mut *alerts {
            if matchers.iter().all(|matcher| matcher.accepts(&one.alert.labels)) {
                one.silences.push(id.clone());
            }
        }
    }
    Ok(())
}

/// What the pages of the frontend ask for beside a silence.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Extras {
    accesscontrol: Option<bool>,
    #[serde(rename = "ruleMetadata")]
    rule_metadata: Option<bool>,
}

/// The label a silence of one rule matches on.
const RULE_LABEL: &str = "__alert_rule_uid__";

async fn detail(pool: &PgPool, me: &Session, row: &Silence, asked: &Extras) -> Result<Value, Error> {
    let mut view = row.view(Utc::now());
    if asked.accesscontrol == Some(true) {
        let may = async |action| crate::access::editor_or(me, pool, action).await.is_ok();
        let (create, write) = (may("alert.silences:create").await, may("alert.silences:write").await);
        view["accessControl"] = json!({ "read": true, "create": create, "write": write });
    }
    let rule = row.matchers.0.iter().find(|one| one.name == RULE_LABEL);
    if let Some(rule) = rule.filter(|_| asked.rule_metadata == Some(true)) {
        // Only of a rule in a folder the caller may see.
        let found: Option<(String, String)> = sqlx::query_as(
            "SELECT r.title, r.folder_uid FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
             WHERE r.org_id = $1 AND r.uid = $2 AND may_rules(f.id, $3, $4, 'alert.rules:read')",
        )
        .bind(me.org_id)
        .bind(&rule.value)
        .bind(me.account_id)
        .bind(&me.org_role)
        .fetch_optional(pool)
        .await?;
        if let Some((title, folder)) = found {
            view["metadata"] = json!({ "rule_uid": rule.value, "rule_title": title, "folder_uid": folder });
        }
    }
    Ok(view)
}

pub async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(asked): Query<Extras>,
) -> Result<Json<Vec<Value>>, Error> {
    let rows: Vec<Silence> = sqlx::query_as("SELECT * FROM silence WHERE org_id = $1 ORDER BY ends_at DESC, id")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    let mut found = Vec::new();
    for row in &rows {
        found.push(detail(&pool, &me, row, &asked).await?);
    }
    Ok(Json(found))
}

pub async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<String>,
    Query(asked): Query<Extras>,
) -> Result<Json<Value>, Error> {
    let row: Option<Silence> = sqlx::query_as("SELECT * FROM silence WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .fetch_optional(&pool)
        .await?;
    Ok(Json(detail(&pool, &me, &row.ok_or(NOT_FOUND)?, &asked).await?))
}

/// Whether the caller may do `action` on a silence with these matchers. The org role or a custom role
/// on everything allows any silence. The silence of one rule is also allowed by the rule's folder:
/// its edit permission, or a custom role on it.
async fn permit(pool: &PgPool, me: &Session, action: &str, matchers: &[Condition]) -> Result<(), Error> {
    let taken = !me.is_admin && basic::removed(pool, me.org_id, &me.org_role).await?.contains(action);
    if (me.require_editor().is_ok() && !taken) || crate::access::granted(me, pool, action, "").await? {
        return Ok(());
    }
    let rule = matchers
        .iter()
        .find(|one| one.name == RULE_LABEL && one.is_equal && !one.is_regex);
    if let Some(rule) = rule {
        let allowed: Option<bool> = sqlx::query_scalar(
            "SELECT level > 0 AND (role_allows_folder(id, $3, $5)
                 OR (level >= 2 AND (NOT role_removed($1, $4, $3, ARRAY[$5])
                     OR ($4 <> 'Admin' AND EXISTS (SELECT 1 FROM acl_of(NULL, id))))))
             FROM (SELECT f.id, access_level(NULL, f.id, $3, $4) AS level
                 FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
                 WHERE r.org_id = $1 AND r.uid = $2) found",
        )
        .bind(me.org_id)
        .bind(&rule.value)
        .bind(me.account_id)
        .bind(&me.org_role)
        .bind(action)
        .fetch_optional(pool)
        .await?;
        if allowed == Some(true) {
            return Ok(());
        }
    }
    Err(Error::new(StatusCode::FORBIDDEN, "You may not silence these alerts"))
}

/// The matchers of a silence that is stored.
async fn matchers_of(pool: &PgPool, org_id: i64, id: &str) -> Result<Vec<Condition>, Error> {
    let found: Option<sqlx::types::Json<Vec<Condition>>> =
        sqlx::query_scalar("SELECT matchers FROM silence WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(found.ok_or(NOT_FOUND)?.0)
}

/// Creates a silence, or changes the one named by `id`. The author is always the signed-in account.
pub async fn save(me: Session, State(pool): State<PgPool>, Json(draft): Json<Draft>) -> Result<Json<Value>, Error> {
    let action = if draft.id.is_empty() {
        "alert.silences:create"
    } else {
        "alert.silences:write"
    };
    permit(&pool, &me, action, &draft.matchers).await?;
    // Changing one also takes what it silenced before.
    if !draft.id.is_empty() {
        permit(&pool, &me, action, &matchers_of(&pool, me.org_id, &draft.id).await?).await?;
    }
    draft.check()?;
    let settings = Settings::load(&pool).await?;
    let refuse = |problem| Error::new(StatusCode::BAD_REQUEST, problem);
    let size = json!(draft.matchers).to_string().len() + draft.comment.len();
    let largest = settings.number("unified_alerting.alertmanager_max_silence_size_bytes");
    if largest.is_some_and(|largest| largest > 0 && i64::try_from(size).unwrap_or(i64::MAX) > largest) {
        return Err(refuse("The silence is too large"));
    }
    let most = settings.number("unified_alerting.alertmanager_max_silences_count");
    if let Some(most @ 1..) = most {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM silence WHERE org_id = $1 AND ends_at > now() AND id <> $2")
                .bind(me.org_id)
                .bind(&draft.id)
                .fetch_one(&pool)
                .await?;
        if count >= most {
            return Err(refuse("The org has as many silences as this server allows"));
        }
    }
    let sql = if draft.id.is_empty() {
        "INSERT INTO silence (org_id, matchers, starts_at, ends_at, created_by, comment)
         SELECT $1, $3, $4, $5, $6, $7 WHERE $2 = '' RETURNING id"
    } else {
        "UPDATE silence SET matchers = $3, starts_at = $4, ends_at = $5, created_by = $6, comment = $7
         WHERE org_id = $1 AND id = $2 RETURNING id"
    };
    let id: Option<String> = sqlx::query_scalar(sql)
        .bind(me.org_id)
        .bind(&draft.id)
        .bind(sqlx::types::Json(&draft.matchers))
        .bind(draft.starts_at)
        .bind(draft.ends_at)
        .bind(&me.email)
        .bind(draft.comment.trim())
        .fetch_optional(&pool)
        .await?;
    Ok(Json(json!({ "silenceID": id.ok_or(NOT_FOUND)? })))
}

/// Ends a silence now and keeps it as history.
pub async fn end(me: Session, State(pool): State<PgPool>, Path(id): Path<String>) -> Result<Json<Value>, Error> {
    let matchers = matchers_of(&pool, me.org_id, &id).await?;
    permit(&pool, &me, "alert.silences:write", &matchers).await?;
    let ended = sqlx::query(
        "UPDATE silence SET starts_at = LEAST(starts_at, now()), ends_at = LEAST(ends_at, now())
         WHERE org_id = $1 AND id = $2",
    )
    .bind(me.org_id)
    .bind(id)
    .execute(&pool)
    .await?;
    if ended.rows_affected() == 0 {
        return Err(NOT_FOUND);
    }
    Ok(Json(json!({ "message": "Silence ended" })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;
    use chrono::Duration;

    const SILENCES: &str = "/api/alertmanager/grafana/api/v2/silences";
    const ADMIN: Option<&str> = Some("superadmin");

    fn draft(from_hours: i64, to_hours: i64) -> Value {
        let now = Utc::now();
        json!({
            "matchers": [{ "name": "team", "value": "db" }],
            "startsAt": now + Duration::hours(from_hours), "endsAt": now + Duration::hours(to_hours),
            "createdBy": "someone else", "comment": "Planned work"
        })
    }

    async fn create(pool: &PgPool, body: Value) -> String {
        let (status, body) = call(pool, "POST", SILENCES, ADMIN, Some(body)).await;
        assert_eq!(status, 200, "{body}");
        let id = body["silenceID"].as_str().unwrap();
        format!("/api/alertmanager/grafana/api/v2/silence/{id}")
    }

    #[sqlx::test]
    async fn the_pages_learn_what_they_may_do(pool: PgPool) {
        let path = create(&pool, draft(-1, 1)).await;
        let asked = format!("{path}?accesscontrol=true&ruleMetadata=true");
        let found = call(&pool, "GET", &asked, Some("user"), None).await.1;
        assert_eq!(found["accessControl"]["write"], false, "{found}");
        let listed = call(&pool, "GET", &format!("{SILENCES}?accesscontrol=true"), ADMIN, None)
            .await
            .1;
        assert_eq!(listed[0]["accessControl"]["write"], true, "{listed}");
    }

    #[sqlx::test]
    async fn a_silence_runs_can_change_and_ends(pool: PgPool) {
        let path = create(&pool, draft(-1, 1)).await;
        let saved = call(&pool, "GET", &path, ADMIN, None).await.1;
        assert_eq!(saved["status"]["state"], "active");
        assert_eq!(saved["createdBy"], "superadmin@example.com");
        let mut change = draft(1, 2);
        change["id"] = saved["id"].clone();
        assert_eq!(create(&pool, change).await, path);
        assert_eq!(
            call(&pool, "GET", &path, ADMIN, None).await.1["status"]["state"],
            "pending"
        );
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 200);
        assert_eq!(
            call(&pool, "GET", &path, ADMIN, None).await.1["status"]["state"],
            "expired"
        );
        assert_eq!(
            call(&pool, "GET", SILENCES, ADMIN, None)
                .await
                .1
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[sqlx::test]
    async fn a_silence_cannot_mute_everything_or_run_backwards(pool: PgPool) {
        for (field, value) in [
            ("matchers", json!([])),
            ("matchers", json!([{ "name": "team", "value": ".*", "isRegex": true }])),
            ("matchers", json!([{ "name": "team", "value": "(", "isRegex": true }])),
            ("endsAt", json!(Utc::now() - Duration::hours(2))),
            ("comment", json!("  ")),
        ] {
            let mut bad = draft(-1, 1);
            bad[field] = value;
            assert_eq!(
                call(&pool, "POST", SILENCES, ADMIN, Some(bad.clone())).await.0,
                400,
                "{bad}"
            );
        }
        let mut unknown = draft(-1, 1);
        unknown["id"] = json!("missing");
        assert_eq!(call(&pool, "POST", SILENCES, ADMIN, Some(unknown)).await.0, 404);
    }

    #[sqlx::test]
    async fn viewers_read_only_and_other_orgs_see_nothing(pool: PgPool) {
        let path = create(&pool, draft(-1, 1)).await;
        assert_eq!(call(&pool, "GET", &path, Some("user"), None).await.0, 200);
        assert_eq!(
            call(&pool, "POST", SILENCES, Some("user"), Some(draft(-1, 1))).await.0,
            403
        );
        assert_eq!(call(&pool, "DELETE", &path, Some("user"), None).await.0, 403);
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 404);
        assert_eq!(
            call(&pool, "GET", &path, Some("user"), None).await.1["status"]["state"],
            "active"
        );
    }
}
