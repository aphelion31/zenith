//! The notification policy tree of an org: which contact point hears about which alert.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    contact_points, mute_timings,
    routing::{Matcher, Route},
    rules::seconds,
};
use crate::{AppState, error::Error, session::Session};

/// What an org without a saved tree used to send to, and still does when it made this contact point.
const DEFAULT_RECEIVER: &str = "default";
/// The contact point of a new org, which has no integrations and so tells nobody.
pub const EMPTY_RECEIVER: &str = "empty";
const MAX_DEPTH: usize = 16;
const GROUP_BY: [&str; 2] = ["grafana_folder", "alertname"];
const WAIT: i64 = 30;
const INTERVAL: i64 = 5 * 60;
const REPEAT: i64 = 4 * 3600;

const TREES: &str = "/api/v1/provisioning/policy-trees";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/provisioning/policies", get(read).put(save).delete(reset))
        .route(TREES, get(list_named))
        .route(
            &format!("{TREES}/{{name}}"),
            get(read_named).put(save_named).delete(remove_named),
        )
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Policy {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub receiver: String,
    /// Only in the settings of a rule: the named tree its alerts go through.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub policy: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    /// Label, operator, value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub object_matchers: Vec<(String, String, String)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mute_time_intervals: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub active_time_intervals: Vec<String>,
    #[serde(rename = "continue", skip_serializing_if = "std::ops::Not::not")]
    pub proceed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group_wait: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group_interval: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub repeat_interval: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Policy>,
    /// Older spellings of `object_matchers`, which `modern` moves there. One it cannot read stays and
    /// is refused, because ignoring it would match every alert.
    #[serde(skip_serializing)]
    pub matchers: Value,
    #[serde(skip_serializing, rename = "match")]
    pub equal: Value,
    #[serde(skip_serializing)]
    pub match_re: Value,
}

impl Policy {
    fn fallback() -> Self {
        Self {
            receiver: DEFAULT_RECEIVER.into(),
            ..Self::default()
        }
    }

    /// The same tree with every older spelling of a matcher as an `object_matchers` entry.
    fn modern(mut self) -> Self {
        for (old, operator) in [(&mut self.equal, "="), (&mut self.match_re, "=~")] {
            let readable = old
                .as_object()
                .is_some_and(|pairs| pairs.values().all(Value::is_string));
            if readable && let Value::Object(pairs) = old.take() {
                let pairs = pairs.into_iter();
                self.object_matchers.extend(pairs.map(|(label, value)| {
                    (
                        label,
                        operator.to_owned(),
                        value.as_str().unwrap_or_default().to_owned(),
                    )
                }));
            }
        }
        let texts = self.matchers.as_array().into_iter().flatten();
        let read: Option<Vec<_>> = texts.map(|text| Matcher::split(text.as_str()?)).collect();
        if let Some(read) = read.filter(|read| !read.is_empty()) {
            let read = read.into_iter();
            let read: Vec<_> = read
                .map(|(a, b, c)| (a.to_owned(), b.to_owned(), c.to_owned()))
                .collect();
            self.object_matchers.extend(read);
            self.matchers = Value::Null;
        }
        self.routes = self.routes.into_iter().map(Self::modern).collect();
        self
    }

    /// The mute timings named anywhere in the tree.
    pub fn timings(&self) -> Vec<&str> {
        let own = self.mute_time_intervals.iter().chain(&self.active_time_intervals);
        let below = self.routes.iter().flat_map(Self::timings);
        own.map(String::as_str).chain(below).collect()
    }

    /// The contact points named anywhere in the tree.
    fn receivers(&self) -> Vec<&str> {
        let own = (!self.receiver.is_empty()).then_some(self.receiver.as_str());
        own.into_iter()
            .chain(self.routes.iter().flat_map(Self::receivers))
            .collect()
    }

    /// Refuses contact points and mute timings the org does not have.
    pub async fn check_names(&self, pool: &PgPool, org_id: i64) -> Result<(), Error> {
        for name in self.receivers() {
            // A default tree names these before anybody has made them.
            if name != DEFAULT_RECEIVER && name != EMPTY_RECEIVER && !contact_points::exists(pool, org_id, name).await?
            {
                return Err(Error::new(StatusCode::BAD_REQUEST, "This contact point does not exist"));
            }
        }
        if !self.policy.is_empty() && load_named(pool, org_id, &self.policy).await?.is_none() {
            return Err(Error::new(StatusCode::BAD_REQUEST, "This policy tree does not exist"));
        }
        if !mute_timings::exist(pool, org_id, &self.timings()).await? {
            return Err(Error::new(StatusCode::BAD_REQUEST, "This mute timing does not exist"));
        }
        Ok(())
    }

    /// The matchable form of the tree, or what is wrong with it.
    pub fn compile(&self) -> Result<Route, &'static str> {
        self.compile_as("")
    }

    /// As `compile`, with the name of the tree in every route id, so that trees share no group.
    pub fn compile_as(&self, id: &str) -> Result<Route, &'static str> {
        if self.receiver.is_empty() || !self.object_matchers.is_empty() {
            return Err("The top policy needs a contact point and takes no matchers");
        }
        let defaults = Route {
            id: id.to_owned(),
            group_by: GROUP_BY.map(String::from).to_vec(),
            wait: WAIT,
            interval: INTERVAL,
            repeat: REPEAT,
            ..Route::default()
        };
        self.branch(&defaults, 0)
    }

    /// Everything but the mute timings is taken from the parent when it is left open.
    fn branch(&self, parent: &Route, depth: usize) -> Result<Route, &'static str> {
        if depth > MAX_DEPTH {
            return Err("Policies are nested too deeply");
        }
        let empty = |value: &Value| match value {
            Value::Null => true,
            Value::Array(list) => list.is_empty(),
            Value::Object(map) => map.is_empty(),
            _ => false,
        };
        if ![&self.matchers, &self.equal, &self.match_re].into_iter().all(empty) {
            return Err("A matcher cannot be read, write it like [[\"team\", \"=\", \"db\"]] in object_matchers");
        }
        if !self.policy.is_empty() {
            return Err("A policy tree cannot send into another tree");
        }
        let time = |text: &str, inherited: i64| match text {
            "" => Ok(inherited),
            text => seconds(text).ok_or("Durations look like 30s, 5m or 1h30m"),
        };
        let matchers = self.object_matchers.iter().map(|(label, operator, value)| {
            Matcher::new(label, operator, value).ok_or("A matcher has an unknown operator or a broken pattern")
        });
        let mut route = Route {
            id: format!("{}/{}", parent.id, json!(self.object_matchers)),
            receiver: inherit(&self.receiver, &parent.receiver),
            group_by: match self.group_by.is_empty() {
                true => parent.group_by.clone(),
                false => self.group_by.clone(),
            },
            wait: time(&self.group_wait, parent.wait)?,
            interval: time(&self.group_interval, parent.interval)?,
            repeat: time(&self.repeat_interval, parent.repeat)?,
            muted: self.mute_time_intervals.clone(),
            active: self.active_time_intervals.clone(),
            matchers: matchers.collect::<Result<_, _>>()?,
            proceed: self.proceed,
            routes: Vec::new(),
        };
        if route.interval <= 0 || route.repeat <= 0 {
            return Err("The group interval and the repeat interval must be longer than 0");
        }
        let routes: Result<_, _> = self
            .routes
            .iter()
            .map(|child| child.branch(&route, depth + 1))
            .collect();
        route.routes = routes?;
        Ok(route)
    }
}

fn inherit(own: &str, parent: &str) -> String {
    if own.is_empty() { parent.into() } else { own.into() }
}

/// The policy tree of an org, or the default one.
pub async fn load(pool: &PgPool, org_id: i64) -> Result<Policy, sqlx::Error> {
    let tree: Option<sqlx::types::Json<Policy>> =
        sqlx::query_scalar("SELECT tree FROM notification_policy WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    if let Some(tree) = tree {
        return Ok(tree.0);
    }
    // An org that relies on its own contact point called "default" keeps sending to it.
    if contact_points::exists(pool, org_id, DEFAULT_RECEIVER).await? {
        return Ok(Policy::fallback());
    }
    Ok(Policy {
        receiver: EMPTY_RECEIVER.into(),
        group_by: GROUP_BY.map(String::from).to_vec(),
        ..Policy::default()
    })
}

async fn load_named(pool: &PgPool, org_id: i64, name: &str) -> Result<Option<Policy>, sqlx::Error> {
    let tree: Option<sqlx::types::Json<Policy>> =
        sqlx::query_scalar("SELECT tree FROM policy_tree WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(tree.map(|tree| tree.0))
}

/// Every named tree of an org.
pub async fn named(pool: &PgPool, org_id: i64) -> Result<Vec<(String, Policy)>, sqlx::Error> {
    let found: Vec<(String, sqlx::types::Json<Policy>)> =
        sqlx::query_as("SELECT name, tree FROM policy_tree WHERE org_id = $1 ORDER BY name")
            .bind(org_id)
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().map(|(name, tree)| (name, tree.0)).collect())
}

/// The named trees in the form alerts are matched against. A broken one is left out, its alerts
/// then go through the default tree.
pub async fn compiled(pool: &PgPool, org_id: i64) -> Result<BTreeMap<String, Route>, sqlx::Error> {
    let trees = named(pool, org_id).await?;
    Ok(trees
        .into_iter()
        .filter_map(|(name, tree)| tree.compile_as(&name).ok().map(|route| (name, route)))
        .collect())
}

/// Applies `change` to every policy of every tree of an org, after a name in them changed.
pub async fn rewrite(
    db: &mut sqlx::PgConnection,
    org_id: i64,
    change: impl Fn(&mut Policy) + Send + Sync,
) -> Result<(), sqlx::Error> {
    fn walk(policy: &mut Policy, change: &dyn Fn(&mut Policy)) {
        change(policy);
        for child in &mut policy.routes {
            walk(child, change);
        }
    }
    let trees: Vec<(Option<String>, sqlx::types::Json<Policy>)> = sqlx::query_as(
        "SELECT NULL, tree FROM notification_policy WHERE org_id = $1
         UNION ALL SELECT name, tree FROM policy_tree WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_all(&mut *db)
    .await?;
    for (name, mut tree) in trees {
        walk(&mut tree.0, &change);
        let update = match name {
            None => "UPDATE notification_policy SET tree = $2 WHERE org_id = $1 AND $3::text IS NULL",
            Some(_) => "UPDATE policy_tree SET tree = $2 WHERE org_id = $1 AND name = $3",
        };
        sqlx::query(update)
            .bind(org_id)
            .bind(tree)
            .bind(name)
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

const NO_TREE: Error = Error::new(StatusCode::NOT_FOUND, "There is no policy tree with this name");

async fn list_named(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let trees = named(&pool, me.org_id).await?;
    let trees = trees
        .into_iter()
        .map(|(name, tree)| json!({ "name": name, "route": tree }));
    Ok(Json(trees.collect()))
}

pub async fn read_named(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Policy>, Error> {
    load_named(&pool, me.org_id, &name).await?.map(Json).ok_or(NO_TREE)
}

/// Adds the tree or replaces the one with this name.
pub async fn save_named(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Json(policy): Json<Policy>,
) -> Result<(StatusCode, Json<Policy>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    let policy = policy.modern();
    if name.trim() != name || name.is_empty() || name.len() > 190 || name.contains('/') {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A tree name has 1 to 190 characters, no slash and no space at either end",
        ));
    }
    policy
        .compile()
        .map_err(|problem| Error::new(StatusCode::BAD_REQUEST, problem))?;
    policy.check_names(&pool, me.org_id).await?;
    sqlx::query(
        "INSERT INTO policy_tree (org_id, name, tree) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, name) DO UPDATE SET tree = excluded.tree, updated_at = now()",
    )
    .bind(me.org_id)
    .bind(name)
    .bind(sqlx::types::Json(&policy))
    .execute(&pool)
    .await?;
    Ok((StatusCode::ACCEPTED, Json(policy)))
}

pub async fn remove_named(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<StatusCode, Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1
             AND spec -> 'notification_settings' ->> 'policy' = $2)",
    )
    .bind(me.org_id)
    .bind(&name)
    .fetch_one(&pool)
    .await?;
    if used {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "Alert rules still use this policy tree",
        ));
    }
    let done = sqlx::query("DELETE FROM policy_tree WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(NO_TREE);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn read(me: Session, State(pool): State<PgPool>) -> Result<Json<Policy>, Error> {
    Ok(Json(load(&pool, me.org_id).await?))
}

/// Replaces the policy tree with the one from a provisioning file.
pub async fn provision(me: Session, pool: PgPool, tree: serde_json::Value) -> anyhow::Result<()> {
    let _ = save(me, State(pool), Json(serde_json::from_value(tree)?)).await?;
    Ok(())
}

pub async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Json(policy): Json<Policy>,
) -> Result<(StatusCode, Json<Policy>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    let policy = policy.modern();
    policy
        .compile()
        .map_err(|problem| Error::new(StatusCode::BAD_REQUEST, problem))?;
    policy.check_names(&pool, me.org_id).await?;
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

pub async fn reset(me: Session, State(pool): State<PgPool>) -> Result<(StatusCode, Json<Policy>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    sqlx::query("DELETE FROM notification_policy WHERE org_id = $1")
        .bind(me.org_id)
        .execute(&pool)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(load(&pool, me.org_id).await?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const POLICIES: &str = "/api/v1/provisioning/policies";
    const ADMIN: Option<&str> = Some("superadmin");

    #[sqlx::test]
    async fn a_new_org_has_the_default_tree_and_a_saved_one_stays(pool: PgPool) {
        let fresh = call(&pool, "GET", POLICIES, ADMIN, None).await.1;
        assert_eq!(fresh["receiver"], "empty");
        assert_eq!(fresh["group_by"], json!(["grafana_folder", "alertname"]));
        let found = contact_points::receivers(&pool, 1).await.unwrap();
        assert_eq!(found.get("empty"), Some(&Vec::new()), "{found:?}");

        // A contact point called "default" made earlier keeps receiving.
        contact_points::webhook(&pool, "old", "default").await;
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "default");

        let own = json!({ "receiver": "default", "group_by": ["team"] });
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(own.clone())).await.0, 202);
        let saved = call(&pool, "GET", POLICIES, ADMIN, None).await.1;
        assert_eq!(
            (&saved["receiver"], &saved["group_by"]),
            (&own["receiver"], &own["group_by"])
        );
        assert!(!contact_points::receivers(&pool, 1).await.unwrap().contains_key("empty"));
    }

    #[sqlx::test]
    async fn a_tree_can_be_saved_and_reset(pool: PgPool) {
        contact_points::webhook(&pool, "ops", "ops").await;
        contact_points::webhook(&pool, "dba", "dba").await;
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "empty");
        let tree = json!({
            "receiver": "ops", "group_by": ["team"], "group_wait": "30s",
            "routes": [{ "receiver": "dba", "object_matchers": [["team", "=~", "db.*"]], "continue": true }]
        });
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(tree)).await.0, 202);
        let saved = call(&pool, "GET", POLICIES, ADMIN, None).await.1;
        assert_eq!(saved["routes"][0]["object_matchers"], json!([["team", "=~", "db.*"]]));
        assert_eq!(saved["routes"][0]["continue"], true);
        assert_eq!(call(&pool, "DELETE", POLICIES, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "empty");
    }

    #[sqlx::test]
    async fn older_spellings_of_matchers_are_kept_as_object_matchers(pool: PgPool) {
        contact_points::webhook(&pool, "ops", "ops").await;
        let tree = json!({ "receiver": "ops", "routes": [{
            "match": { "team": "db" }, "match_re": { "host": "a.*" }, "object_matchers": [["env", "!=", "dev"]],
            "routes": [{ "matchers": ["zone=~\"eu|us\"", "tier!=gold"] }] }] });
        for path in [POLICIES.to_owned(), format!("{TREES}/other")] {
            let (status, reply) = call(&pool, "PUT", &path, ADMIN, Some(tree.clone())).await;
            assert!(status < 300, "{path}: {status} {reply}");
            let saved = call(&pool, "GET", &path, ADMIN, None).await.1;
            let route = &saved["routes"][0];
            assert_eq!(
                route["object_matchers"],
                json!([["env", "!=", "dev"], ["team", "=", "db"], ["host", "=~", "a.*"]])
            );
            assert_eq!(
                route["routes"][0]["object_matchers"],
                json!([["zone", "=~", "eu|us"], ["tier", "!=", "gold"]])
            );
        }
    }

    #[test]
    fn a_child_takes_over_what_it_leaves_open() {
        let tree: Policy = serde_json::from_value(json!({
            "receiver": "ops", "group_by": ["team"], "group_wait": "10s", "mute_time_intervals": ["night"],
            "routes": [{ "object_matchers": [["team", "=", "db"]], "repeat_interval": "1h" }]
        }))
        .unwrap();
        let root = tree.compile().unwrap();
        let child = &root.routes[0];
        assert_eq!(
            (child.receiver.as_str(), child.group_by.as_slice()),
            ("ops", &["team".to_owned()][..])
        );
        assert_eq!((child.wait, child.interval, child.repeat), (10, 300, 3600));
        assert!(child.muted.is_empty() && root.muted == ["night"]);
        assert_ne!(child.id, root.id);
    }

    #[sqlx::test]
    async fn a_broken_tree_is_refused_and_the_old_one_stays(pool: PgPool) {
        contact_points::webhook(&pool, "ops", "ops").await;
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
            json!({ "receiver": "nobody" }),
            json!({ "receiver": "ops", "routes": [{ "receiver": "nobody" }] }),
            json!({ "receiver": "ops", "repeat_interval": "0s" }),
            json!({ "receiver": "ops", "routes": [{ "object_matchers": [["team", "=~", "("]] }] }),
            json!({ "receiver": "ops", "routes": [{ "object_matchers": [["team", "like", "db"]] }] }),
            json!({ "receiver": "ops", "match": { "team": "db" } }),
            json!({ "receiver": "ops", "routes": [{ "match": { "team": ["db"] } }] }),
            json!({ "receiver": "ops", "routes": [{ "match_re": { "team": "(" } }] }),
            json!({ "receiver": "ops", "routes": [{ "matchers": ["team"] }] }),
            json!({ "receiver": "ops", "routes": [{ "matchers": "team=db" }] }),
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
        contact_points::webhook(&pool, "ops", "ops").await;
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
        assert_eq!(call(&pool, "GET", POLICIES, ADMIN, None).await.1["receiver"], "empty");
    }
}
