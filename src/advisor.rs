//! Advisor: looks through an org for what is broken or forgotten and says where to fix it.
//! Dependencies: data (health checks), the tables of dashboards, alerting and access.
//! Main functions: router, run. Side effects: asks every data source whether it answers.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use axum::{Json, Router, extract::State, routing::get};
use serde::Serialize;
use sqlx::PgPool;
use tokio::{sync::Semaphore, task::JoinSet};

use crate::{
    AppState,
    data::{self, Key},
    error::Error,
    session::Session,
};

/// Findings one check lists at most.
const MOST: i64 = 100;
/// Data sources asked at the same time.
const AT_ONCE: usize = 8;

pub fn router() -> Router<AppState> {
    Router::new().route("/api/advisor/checks", get(checks))
}

#[derive(Clone, Serialize, sqlx::FromRow)]
pub struct Finding {
    /// The thing itself, by name.
    pub what: String,
    pub why: String,
    /// The page where it is fixed.
    pub link: String,
}

#[derive(Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub title: &'static str,
    /// What to do about a finding.
    pub advice: &'static str,
    pub findings: Vec<Finding>,
}

/// What the last scheduled run found, by org. Kept by this server only, so a restart forgets it
/// until the next run.
static LAST: LazyLock<Mutex<Runs>> = LazyLock::new(Mutex::default);
type Runs = BTreeMap<i64, (String, Vec<Check>)>;

/// When the last scheduled run of this org was, and what it found.
pub fn last(org_id: i64) -> Option<(String, Vec<Check>)> {
    LAST.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&org_id)
        .cloned()
}

/// The findings of the last scheduled run as `/metrics` lines, for an alert rule to watch.
pub fn metrics(out: &mut String) {
    let last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if last.is_empty() {
        return;
    }
    out.push_str("# TYPE zenith_advisor_findings gauge\n");
    for (org_id, (_, checks)) in last.iter() {
        for check in checks {
            let (id, count) = (check.id, check.findings.len());
            let _ = writeln!(
                out,
                "zenith_advisor_findings{{org=\"{org_id}\",check=\"{id}\"}} {count}"
            );
        }
    }
}

/// Runs every check of every org, now and then every `every`.
pub async fn schedule(pool: PgPool, every: Duration) {
    let mut clock = tokio::time::interval(every);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        clock.tick().await;
        if let Err(error) = sweep(&pool, &Key::from_env()).await {
            tracing::warn!(%error, "the advisor did not run");
        }
    }
}

async fn sweep(pool: &PgPool, key: &Key) -> Result<(), Error> {
    let orgs: Vec<i64> = sqlx::query_scalar("SELECT id FROM org ORDER BY id")
        .fetch_all(pool)
        .await?;
    for org_id in orgs {
        // Nobody asked, so no person's own sign in is passed on to a data source.
        let me = Session {
            account_id: 0,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id,
            org_role: "Admin".into(),
        };
        let checks = run(pool, key, &me).await?;
        for check in checks.iter().filter(|check| !check.findings.is_empty()) {
            tracing::warn!(
                org_id,
                check = check.id,
                findings = check.findings.len(),
                "the advisor found problems"
            );
        }
        let at = chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string();
        LAST.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(org_id, (at, checks));
    }
    Ok(())
}

async fn checks(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Check>>, Error> {
    run(&pool, &Key::from_env(), &me).await.map(Json)
}

/// Every check, for an admin of the org.
pub async fn run(pool: &PgPool, key: &Key, me: &Session) -> Result<Vec<Check>, Error> {
    me.require_org_admin()?;
    let sql = async |query: &'static str| -> Result<Vec<Finding>, Error> {
        let found = sqlx::query_as(query).bind(me.org_id).bind(MOST).fetch_all(pool);
        Ok(found.await?)
    };
    Ok(vec![
        Check {
            id: "datasources",
            title: "Data sources answer",
            advice: "Check the address and the credentials, and whether this server can reach the other one.",
            findings: silent_sources(pool, key, me).await?,
        },
        Check {
            id: "dashboards",
            title: "Dashboards find their data sources",
            advice: "Pick another data source in the panels, or add the missing one with the same uid.",
            // Variables, and the sources that are part of the server, have no row of their own.
            findings: sql(
                "SELECT d.title AS what, 'Data source ' || string_agg(s.uid, ', ' ORDER BY s.uid) || ' does not exist' AS why,
                     '/d/' || d.uid AS link
                 FROM dashboard d, LATERAL (
                     SELECT DISTINCT found #>> '{}' AS uid
                     FROM jsonb_path_query(d.data, '$.panels.**.datasource.uid') AS found) s
                 WHERE d.org_id = $1 AND s.uid <> '' AND s.uid NOT LIKE '$%' AND s.uid NOT LIKE '-- %'
                     AND s.uid NOT IN ('__expr__', 'grafana', '-100')
                     AND NOT EXISTS (SELECT 1 FROM data_source x
                         WHERE x.org_id = $1 AND (x.uid = s.uid OR x.name = s.uid))
                 GROUP BY d.id ORDER BY lower(d.title), d.id LIMIT $2",
            )
            .await?,
        },
        Check {
            id: "rules",
            title: "Alert rules can be evaluated",
            advice: "Open the rule and try its queries with Preview.",
            findings: sql(
                "SELECT title AS what, error AS why, '/alerting/rules/' || uid AS link
                 FROM alert_rule WHERE org_id = $1 AND NOT is_paused AND error <> ''
                 ORDER BY lower(title), uid LIMIT $2",
            )
            .await?,
        },
        Check {
            id: "contacts",
            title: "Notifications arrive",
            advice: "Send a test from the contact point after correcting it.",
            findings: sql(
                "SELECT receiver || ' (' || integration || ')' AS what, error AS why, '/alerting/contacts' AS link
                 FROM (SELECT DISTINCT ON (receiver, integration) receiver, integration, error
                     FROM notification_history WHERE org_id = $1
                     ORDER BY receiver, integration, at DESC, id DESC) last
                 WHERE error <> '' ORDER BY 1 LIMIT $2",
            )
            .await?,
        },
        Check {
            id: "tokens",
            title: "Tokens are in use",
            advice: "Delete tokens nobody needs. Each one opens this org to whoever holds it.",
            findings: sql(
                "SELECT a.name || ': ' || t.name AS what,
                     CASE WHEN t.expires_at < now() THEN 'It has expired' ELSE 'Not used for 90 days' END AS why,
                     '/admin/service-accounts/' || a.id AS link
                 FROM service_token t JOIN account a ON a.id = t.account_id
                 WHERE t.org_id = $1 AND (t.expires_at < now()
                     OR coalesce(t.last_used_at, t.created_at) < now() - interval '90 days')
                 ORDER BY 1, t.id LIMIT $2",
            )
            .await?,
        },
    ])
}

async fn silent_sources(pool: &PgPool, key: &Key, me: &Session) -> Result<Vec<Finding>, Error> {
    let sources: Vec<(String, String)> =
        sqlx::query_as("SELECT uid, name FROM data_source WHERE org_id = $1 ORDER BY lower(name), uid")
            .bind(me.org_id)
            .fetch_all(pool)
            .await?;
    let slots = Arc::new(Semaphore::new(AT_ONCE));
    let mut asked = JoinSet::new();
    for (uid, _) in &sources {
        let (pool, key, me, uid, slots) = (pool.clone(), key.clone(), me.clone(), uid.clone(), slots.clone());
        asked.spawn(data::inherit(async move {
            let _slot = slots.acquire_owned().await;
            let answer = data::check_health(&pool, &key, &me, &uid).await;
            (uid, answer.unwrap_or_else(|error| Err(error.to_string())))
        }));
    }
    let mut silent = HashMap::new();
    while let Some(done) = asked.join_next().await {
        if let Ok((uid, Err(why))) = done {
            silent.insert(uid, why);
        }
    }
    let finding = |(uid, what): (String, String)| {
        let why = silent.remove(&uid)?;
        let link = format!("/sources/edit/{uid}");
        Some(Finding { what, why, link })
    };
    Ok(sources.into_iter().filter_map(finding).take(MOST as usize).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    async fn a_scheduled_run_keeps_what_it_found(pool: PgPool) {
        let source =
            serde_json::json!({ "name": "Gone", "uid": "gone", "type": "prometheus", "url": "http://127.0.0.1:1" });
        crate::access::testing::root(&pool, "POST", "/api/datasources", source).await;
        sweep(&pool, &Key::from_env()).await.unwrap();
        let (at, checks) = last(1).unwrap();
        assert!(at.ends_with("UTC"), "{at}");
        assert_eq!(checks[0].findings[0].what, "Gone");
        let mut out = String::new();
        metrics(&mut out);
        assert!(
            out.contains("\nzenith_advisor_findings{org=\"1\",check=\"datasources\"} 1\n"),
            "{out}"
        );
    }

    #[sqlx::test]
    async fn the_api_answers_findings_with_links_to_their_fixes(pool: PgPool) {
        let source =
            serde_json::json!({ "name": "Gone", "uid": "gone", "type": "prometheus", "url": "http://127.0.0.1:1" });
        crate::access::testing::root(&pool, "POST", "/api/datasources", source).await;
        let path = "/api/advisor/checks";
        assert_eq!(crate::tests::call(&pool, "GET", path, Some("user"), None).await.0, 403);
        let (status, checks) = crate::tests::call(&pool, "GET", path, Some("superadmin"), None).await;
        assert_eq!(status, 200, "{checks}");
        assert_eq!(checks[0]["findings"][0]["what"], "Gone", "{checks}");
        assert_eq!(checks[0]["findings"][0]["link"], "/sources/edit/gone", "{checks}");
    }
}
