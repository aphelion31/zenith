//! The notification policy tree of an org: which contact point hears about which alert.

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{
    routing::{Matcher, Route},
    rules::seconds,
};
use crate::{AppState, error::Error, session::Session};

const DEFAULT_RECEIVER: &str = "default";
const MAX_DEPTH: usize = 16;

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v1/provisioning/policies", get(read).put(save).delete(reset))
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Policy {
    pub receiver: String,
    pub group_by: Vec<String>,
    /// Label, operator, value.
    pub object_matchers: Vec<(String, String, String)>,
    pub mute_time_intervals: Vec<String>,
    #[serde(rename = "continue")]
    pub proceed: bool,
    pub group_wait: String,
    pub group_interval: String,
    pub repeat_interval: String,
    pub routes: Vec<Policy>,
}

impl Policy {
    fn fallback() -> Self {
        Self {
            receiver: DEFAULT_RECEIVER.into(),
            ..Self::default()
        }
    }

    /// The matchable form of the tree, or what is wrong with it.
    pub fn compile(&self) -> Result<Route, &'static str> {
        if self.receiver.is_empty() || !self.object_matchers.is_empty() {
            return Err("The top policy needs a contact point and takes no matchers");
        }
        self.branch(0)
    }

    fn branch(&self, depth: usize) -> Result<Route, &'static str> {
        if depth > MAX_DEPTH {
            return Err("Policies are nested too deeply");
        }
        let timings = [&self.group_wait, &self.group_interval, &self.repeat_interval];
        if timings.into_iter().any(|text| seconds(text).is_none()) {
            return Err("Durations look like 30s, 5m or 1h30m");
        }
        let matchers = self.object_matchers.iter().map(|(label, operator, value)| {
            Matcher::new(label, operator, value).ok_or("A matcher has an unknown operator or a broken pattern")
        });
        Ok(Route {
            receiver: self.receiver.clone(),
            matchers: matchers.collect::<Result<_, _>>()?,
            proceed: self.proceed,
            routes: self
                .routes
                .iter()
                .map(|route| route.branch(depth + 1))
                .collect::<Result<_, _>>()?,
        })
    }
}

async fn read(me: Session, State(pool): State<PgPool>) -> Result<Json<Policy>, Error> {
    let tree: Option<sqlx::types::Json<Policy>> =
        sqlx::query_scalar("SELECT tree FROM notification_policy WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_optional(&pool)
            .await?;
    Ok(Json(tree.map_or_else(Policy::fallback, |tree| tree.0)))
}

async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Json(policy): Json<Policy>,
) -> Result<(StatusCode, Json<Policy>), Error> {
    me.require_editor()?;
    policy
        .compile()
        .map_err(|problem| Error::new(StatusCode::BAD_REQUEST, problem))?;
    let unknown_timing: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM jsonb_path_query($2::jsonb, '$.**.mute_time_intervals[*]') wanted
             WHERE NOT EXISTS (SELECT 1 FROM mute_timing WHERE org_id = $1 AND name = wanted #>> '{}'))",
    )
    .bind(me.org_id)
    .bind(sqlx::types::Json(&policy))
    .fetch_one(&pool)
    .await?;
    if unknown_timing {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A policy names a mute timing that does not exist",
        ));
    }
    sqlx::query(
        "INSERT INTO notification_policy (org_id, tree) VALUES ($1, $2)
         ON CONFLICT (org_id) DO UPDATE SET tree = excluded.tree, updated_at = now()",
    )
    .bind(me.org_id)
    .bind(sqlx::types::Json(&policy))
    .execute(&pool)
    .await?;
    Ok((StatusCode::ACCEPTED, Json(policy)))
}

async fn reset(me: Session, State(pool): State<PgPool>) -> Result<(StatusCode, Json<Policy>), Error> {
    me.require_editor()?;
    sqlx::query("DELETE FROM notification_policy WHERE org_id = $1")
        .bind(me.org_id)
        .execute(&pool)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(Policy::fallback())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;
    use serde_json::json;

    const POLICIES: &str = "/api/v1/provisioning/policies";
    const ADMIN: Option<&str> = Some("superadmin");

    #[sqlx::test]
    async fn a_tree_can_be_saved_and_reset(pool: PgPool) {
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "default");
        let tree = json!({
            "receiver": "ops", "group_by": ["team"], "group_wait": "30s",
            "routes": [{ "receiver": "dba", "object_matchers": [["team", "=~", "db.*"]], "continue": true }]
        });
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(tree)).await.0, 202);
        let saved = call(&pool, "GET", POLICIES, ADMIN, None).await.1;
        assert_eq!(saved["routes"][0]["object_matchers"], json!([["team", "=~", "db.*"]]));
        assert_eq!(saved["routes"][0]["continue"], true);
        assert_eq!(call(&pool, "DELETE", POLICIES, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "default");
    }

    #[sqlx::test]
    async fn a_broken_tree_is_refused_and_the_old_one_stays(pool: PgPool) {
        assert_eq!(
            call(&pool, "PUT", POLICIES, ADMIN, Some(json!({ "receiver": "ops" })))
                .await
                .0,
            202
        );
        for bad in [
            json!({}),
            json!({ "receiver": "ops", "object_matchers": [["team", "=", "db"]] }),
            json!({ "receiver": "ops", "group_wait": "soon" }),
            json!({ "receiver": "ops", "routes": [{ "object_matchers": [["team", "=~", "("]] }] }),
            json!({ "receiver": "ops", "routes": [{ "object_matchers": [["team", "like", "db"]] }] }),
        ] {
            assert_eq!(
                call(&pool, "PUT", POLICIES, ADMIN, Some(bad.clone())).await.0,
                400,
                "{bad}"
            );
        }
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "ops");
    }

    #[sqlx::test]
    async fn viewers_cannot_change_it_and_orgs_do_not_share_it(pool: PgPool) {
        let tree = Some(json!({ "receiver": "ops" }));
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, tree.clone()).await.0, 202);
        assert_eq!(call(&pool, "PUT", POLICIES, Some("user"), tree).await.0, 403);
        assert_eq!(call(&pool, "DELETE", POLICIES, Some("user"), None).await.0, 403);
        assert_eq!(
            call(&pool, "GET", POLICIES, Some("user"), None).await.1["receiver"],
            "ops"
        );
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "default");
    }
}
