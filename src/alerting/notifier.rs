//! Tells contact points about firing and resolved alerts, grouped and paced by the policies.
//!
//! What was sent is stored per group and integration, so a restart neither repeats nor forgets a
//! message, and an integration that fails is tried again without the others.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::StreamExt as _;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, types::Json};

use super::{deliveries, external};
use super::{
    inhibitions,
    leader::Leader,
    mute_timings,
    notification::{Alert, Notification, Status},
    policies,
    routing::{Labels, Route},
    rules::Rule,
    settings::Settings,
    silences,
    state::State,
};
use crate::session::Session;

const TICK: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(50);
const AT_ONCE: usize = 16;
/// The first pause after a failed message, longer than `TIMEOUT` so no attempt overlaps the next.
const RETRY_SECONDS: i64 = 60;
const MAX_DOUBLINGS: i32 = 5;
const RESOLVED_RETENTION: i64 = 15 * 60;

pub async fn run<F>(pool: PgPool, leader: Arc<Leader>, deliver: impl Fn(i64, String, Notification) -> F)
where
    F: Future<Output = Result<(), String>>,
{
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        clock.tick().await;
        if let Err(error) = tick_as(&pool, Utc::now(), &leader, &deliver).await {
            tracing::error!(%error, "notifications were not sent");
        }
    }
}

pub struct Active {
    pub alert: Alert,
    /// The silences that hold it back.
    pub silences: Vec<String>,
    /// The inhibition rules that hold it back.
    pub inhibitions: Vec<String>,
    /// The rule names its own contact point and skips the policies.
    own: Option<Route>,
    /// The named policy tree of the rule, empty for the default one.
    tree: String,
}

type ActiveRow = (
    i64,
    String,
    String,
    Json<Rule>,
    Json<Labels>,
    Json<State>,
    Option<f64>,
    String,
    serde_json::Value,
);

/// The address people open the server at, for links.
async fn root_url(pool: &PgPool) -> Result<String, sqlx::Error> {
    let url: Option<String> = sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'server.root_url'")
        .fetch_optional(pool)
        .await?;
    Ok(url.unwrap_or_default().trim_end_matches('/').to_owned())
}

/// The alerts that fire, by org: all of them, or those `viewer` may see.
pub async fn active(pool: &PgPool, viewer: Option<&Session>) -> Result<BTreeMap<i64, Vec<Active>>, sqlx::Error> {
    let root_url = root_url(pool).await?;
    let settings = Settings::load(pool).await?;
    let rows: Vec<ActiveRow> = sqlx::query_as(
        "SELECT r.org_id, r.uid, f.title, r.spec, i.labels, i.state, i.value, i.reason, i.queries
         FROM alert_instance i
         JOIN alert_rule r ON r.org_id = i.org_id AND r.uid = i.rule_uid
         JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE i.state ->> 'state' IN ('Firing', 'Recovering')
         AND ($1::bigint IS NULL OR (r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')))",
    )
    .bind(viewer.map(|me| me.org_id))
    .bind(viewer.map(|me| me.account_id))
    .bind(viewer.map(|me| &me.org_role))
    .fetch_all(pool)
    .await?;
    let mut found: BTreeMap<i64, Vec<Active>> = BTreeMap::new();
    for (org_id, uid, folder, rule, series, state, value, reason, queries) in rows {
        let Some(since) = state.fired().and_then(|at| DateTime::from_timestamp(at, 0)) else {
            continue;
        };
        let (labels, mut annotations) = rule.texts(settings.folder_label(&folder), &series, &queries);
        if !reason.is_empty() {
            annotations.insert("reason".into(), reason);
        }
        let alert = Alert {
            status: Status::Firing,
            // Without the rule's own labels, whose templates can change with every value.
            fingerprint: digest(&json!([uid, series]))[..16].to_owned(),
            labels,
            annotations,
            starts_at: since,
            ends_at: None,
            value,
            url: format!("{root_url}/alerting/rules/{uid}"),
        };
        found.entry(org_id).or_default().push(Active {
            alert,
            silences: Vec::new(),
            inhibitions: Vec::new(),
            own: rule.route(),
            tree: rule.tree().to_owned(),
        });
    }
    Ok(found)
}

fn digest(value: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(value.to_string()))
}

/// Alerts that share one message, by fingerprint.
pub struct Group<'a> {
    pub receiver: String,
    integration: String,
    pub labels: Labels,
    wait: i64,
    interval: i64,
    repeat: i64,
    /// A mute timing holds every message back.
    held: bool,
    /// An external Alertmanager gets every alert, it has its own silences.
    external: bool,
    pub alerts: BTreeMap<&'a str, &'a Active>,
}

/// What is known about a group from earlier rounds.
#[derive(sqlx::FromRow)]
struct Stored {
    org_id: i64,
    key: String,
    receiver: String,
    integration: String,
    labels: Json<Labels>,
    interval_seconds: i64,
    since: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    sent: Json<Vec<Alert>>,
    attempts: i32,
    retry_at: DateTime<Utc>,
}

/// `integrations` gives the uids behind a contact point name.
pub fn grouped<'a>(
    active: &'a [Active],
    policies: &Route,
    named: &BTreeMap<String, Route>,
    integrations: impl Fn(&str) -> Vec<String>,
    held: impl Fn(&Route) -> bool,
) -> BTreeMap<String, Group<'a>> {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for one in active {
        let routes = match &one.own {
            Some(own) => vec![("rule", own)],
            // A tree that is gone leaves its alerts to the default one.
            None => named
                .get(&one.tree)
                .unwrap_or(policies)
                .matching(&one.alert.labels)
                .into_iter()
                .map(|route| ("policy", route))
                .collect(),
        };
        for (origin, route) in routes {
            let labels = route.group(&one.alert.labels);
            for uid in integrations(&route.receiver) {
                let key = digest(&json!([origin, route.id, uid, labels]));
                let group = groups.entry(key).or_insert_with(|| Group {
                    receiver: route.receiver.clone(),
                    integration: uid,
                    labels: labels.clone(),
                    wait: route.wait,
                    interval: route.interval,
                    repeat: route.repeat,
                    held: held(route),
                    external: false,
                    alerts: BTreeMap::new(),
                });
                group.alerts.insert(&one.alert.fingerprint, one);
            }
        }
    }
    groups
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    /// Nothing fires and nobody has to hear about it.
    Forget,
    /// The alerts of the message.
    Send(Vec<Alert>),
}

/// `burning` holds every alert of the org that still fires. One that left this group because the
/// policies changed has not ended.
fn decide(stored: &Stored, group: &Group, burning: &HashSet<&str>, now: DateTime<Utc>) -> Step {
    let known = |alert: &Alert| {
        let same = |sent: &Alert| sent.fingerprint == alert.fingerprint && sent.status == Status::Firing;
        stored.sent.iter().any(same)
    };
    let firing: Vec<&Alert> = group
        .alerts
        .values()
        .filter(|one| group.external || one.silences.is_empty() && one.inhibitions.is_empty())
        .map(|one| &one.alert)
        .collect();
    let resolved: Vec<Alert> = stored
        .sent
        .iter()
        .filter(|sent| !burning.contains(sent.fingerprint.as_str()))
        .map(|sent| Alert {
            status: Status::Resolved,
            // Kept from an earlier message, it ended then.
            ends_at: sent.ends_at.or(Some(now)),
            ..sent.clone()
        })
        .collect();
    if firing.is_empty() && resolved.is_empty() {
        return if group.alerts.is_empty() && stored.sent.is_empty() {
            Step::Forget
        } else {
            Step::Wait
        };
    }
    let ended = stored
        .sent
        .iter()
        .any(|sent| sent.status == Status::Firing && !burning.contains(sent.fingerprint.as_str()));
    let changed = ended || !firing.iter().all(|alert| known(alert));
    let due = match stored.sent_at {
        None => stored.since + TimeDelta::seconds(group.wait),
        Some(at) if changed => at + TimeDelta::seconds(group.interval),
        Some(at) => at + TimeDelta::seconds(group.repeat),
    };
    if group.held || now < due || now < stored.retry_at {
        return Step::Wait;
    }
    Step::Send(firing.into_iter().cloned().chain(resolved).collect())
}

/// What all of them have in common.
fn shared<'a>(mut maps: impl Iterator<Item = &'a Labels>) -> Labels {
    let mut common = maps.next().cloned().unwrap_or_default();
    for map in maps {
        common.retain(|name, value| map.get(name) == Some(value));
    }
    common
}

fn message(group: &Group, alerts: Vec<Alert>, root_url: &str) -> Notification {
    let fires = alerts.iter().any(|alert| alert.status == Status::Firing);
    Notification {
        receiver: group.receiver.clone(),
        status: if fires { Status::Firing } else { Status::Resolved },
        group_labels: group.labels.clone(),
        common_labels: shared(alerts.iter().map(|alert| &alert.labels)),
        common_annotations: shared(alerts.iter().map(|alert| &alert.annotations)),
        alerts,
        url: format!("{root_url}/alerting/alerts"),
        image: None,
    }
}

/// One tick of a server that is alone.
#[cfg(test)]
pub(super) async fn tick<F>(
    pool: &PgPool,
    now: DateTime<Utc>,
    deliver: &impl Fn(i64, String, Notification) -> F,
) -> Result<(), sqlx::Error>
where
    F: Future<Output = Result<(), String>>,
{
    tick_as(pool, now, &Leader::default(), deliver).await
}

pub(super) async fn tick_as<F>(
    pool: &PgPool,
    now: DateTime<Utc>,
    leader: &Leader,
    deliver: &impl Fn(i64, String, Notification) -> F,
) -> Result<(), sqlx::Error>
where
    F: Future<Output = Result<(), String>>,
{
    let Some(term) = leader.term(pool).await else {
        return Ok(());
    };
    let root_url = root_url(pool).await?;
    let mut orgs = active(pool, None).await?;
    let waiting: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT org_id FROM notification_group")
        .fetch_all(pool)
        .await?;
    for org_id in waiting {
        orgs.entry(org_id).or_default();
    }
    let mut messages = Vec::new();
    for (org_id, mut alerts) in orgs {
        silences::apply(pool, org_id, now, &mut alerts).await?;
        inhibitions::apply(pool, org_id, &mut alerts).await?;
        for (stored, message) in plan(pool, org_id, &alerts, now, &root_url).await? {
            match message {
                Some(message) => messages.push((stored, message)),
                None => forget(pool, &stored).await?,
            }
        }
    }
    futures_util::stream::iter(messages)
        .for_each_concurrent(AT_ONCE, |(stored, (note, keep))| async move {
            let (org_id, key) = (stored.org_id, stored.key.clone());
            // Another server may lead by now, it sends this one.
            if leader.term(pool).await != Some(term) {
                return;
            }
            if let Err(error) = send(pool, stored, note, keep, now, deliver).await {
                tracing::error!(%error, org_id, key, "the result of a notification was not stored");
            }
        })
        .await;
    Ok(())
}

/// The message, and the alerts its receiver knows to be firing once it is sent.
type Message = (Notification, Vec<Alert>);

/// The messages of an org that are due, and with None the groups that are over. New groups are
/// stored first, which starts their wait.
async fn plan(
    pool: &PgPool,
    org_id: i64,
    alerts: &[Active],
    now: DateTime<Utc>,
    root_url: &str,
) -> Result<Vec<(Stored, Option<Message>)>, sqlx::Error> {
    let covering = mute_timings::covering(pool, org_id, now).await?;
    let held = |route: &Route| {
        let covered = |names: &[String]| names.iter().any(|name| covering.contains(name));
        covered(&route.muted) || !(route.active.is_empty() || covered(&route.active))
    };
    let tree = policies::load(pool, org_id).await?.compile().unwrap_or_else(|problem| {
        tracing::error!(org_id, problem, "the stored notification policy is broken");
        Route::default()
    });
    let named = policies::compiled(pool, org_id).await?;
    let names: Vec<(String, String)> = sqlx::query_as("SELECT name, uid FROM contact_point WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await?;
    let uids = |receiver: &str| {
        let own = names.iter().filter(|(name, _)| name == receiver);
        own.map(|(_, uid)| uid.clone()).collect()
    };
    let (internal, externals) = external::targets(pool, org_id).await?;
    let mut groups = if internal {
        grouped(alerts, &tree, &named, uids, held)
    } else {
        BTreeMap::new()
    };
    for one in externals.iter().filter(|_| !alerts.is_empty()) {
        let group = Group {
            receiver: one.name.clone(),
            integration: format!("{}{}", external::PREFIX, one.uid),
            labels: Labels::new(),
            wait: 0,
            interval: 0,
            repeat: external::RESEND_SECONDS,
            held: false,
            external: true,
            alerts: alerts.iter().map(|one| (one.alert.fingerprint.as_str(), one)).collect(),
        };
        groups.insert(digest(&json!(["external", one.uid])), group);
    }
    for (key, group) in &groups {
        sqlx::query(
            "INSERT INTO notification_group (org_id, key, receiver, integration, labels, interval_seconds, since)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (org_id, key) DO UPDATE SET interval_seconds = excluded.interval_seconds",
        )
        .bind(org_id)
        .bind(key)
        .bind(&group.receiver)
        .bind(&group.integration)
        .bind(Json(&group.labels))
        .bind(group.interval)
        .bind(now)
        .execute(pool)
        .await?;
    }
    let rows: Vec<Stored> = sqlx::query_as("SELECT * FROM notification_group WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await?;
    let settings = Settings::load(pool).await?;
    let retention = settings.zero_or_seconds("unified_alerting.resolved_alert_retention");
    let retention = TimeDelta::seconds(retention.unwrap_or(RESOLVED_RETENTION));
    let burning: HashSet<&str> = alerts.iter().map(|one| one.alert.fingerprint.as_str()).collect();
    let mut steps = Vec::new();
    for stored in rows {
        // An Alertmanager that no longer takes the alerts is not told how they end.
        if let Some(uid) = stored.integration.strip_prefix(external::PREFIX)
            && !externals.iter().any(|one| one.uid == uid)
        {
            steps.push((stored, None));
            continue;
        }
        // All alerts of a stored group can be gone, or its route.
        let external = stored.integration.starts_with(external::PREFIX);
        let group = groups.remove(&stored.key).unwrap_or_else(|| Group {
            receiver: stored.receiver.clone(),
            integration: stored.integration.clone(),
            labels: stored.labels.0.clone(),
            wait: 0,
            interval: stored.interval_seconds,
            repeat: if external {
                external::RESEND_SECONDS
            } else {
                stored.interval_seconds
            },
            held: false,
            external,
            alerts: BTreeMap::new(),
        });
        match decide(&stored, &group, &burning, now) {
            Step::Wait => {}
            Step::Forget => steps.push((stored, None)),
            Step::Send(alerts) => {
                let told: Vec<Alert> = alerts.iter().filter(|a| a.status == Status::Firing).cloned().collect();
                // Silenced or moved to another group since, but its end is still news here.
                let quiet = stored.sent.iter().filter(|sent| {
                    burning.contains(sent.fingerprint.as_str())
                        && !told.iter().any(|alert| alert.fingerprint == sent.fingerprint)
                });
                // An external Alertmanager is told of an end again for a while, it may have missed it.
                let recent = alerts
                    .iter()
                    .filter(|alert| group.external && alert.ends_at.is_some_and(|end| now - end < retention));
                let keep = told.iter().chain(quiet).chain(recent).cloned().collect();
                let note = message(&group, alerts, root_url);
                steps.push((stored, Some((note, keep))));
            }
        }
    }
    Ok(steps)
}

async fn forget(pool: &PgPool, stored: &Stored) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM notification_group WHERE org_id = $1 AND key = $2")
        .bind(stored.org_id)
        .bind(&stored.key)
        .execute(pool)
        .await?;
    Ok(())
}

async fn send<F>(
    pool: &PgPool,
    stored: Stored,
    note: Notification,
    keep: Vec<Alert>,
    now: DateTime<Utc>,
    deliver: &impl Fn(i64, String, Notification) -> F,
) -> Result<(), sqlx::Error>
where
    F: Future<Output = Result<(), String>>,
{
    // Waiting longer would let an Alertmanager resolve what still fires.
    let doublings = if stored.integration.starts_with(external::PREFIX) {
        0
    } else {
        MAX_DOUBLINGS
    };
    let pause = RETRY_SECONDS << stored.attempts.clamp(0, doublings);
    // Claimed before it is sent, so two servers do not send the same message.
    let claimed = sqlx::query(
        "UPDATE notification_group SET attempts = attempts + 1, retry_at = $4
         WHERE org_id = $1 AND key = $2 AND attempts = $3 AND sent_at IS NOT DISTINCT FROM $5",
    )
    .bind(stored.org_id)
    .bind(&stored.key)
    .bind(stored.attempts)
    .bind(now + TimeDelta::seconds(pause))
    .bind(stored.sent_at)
    .execute(pool)
    .await?;
    if claimed.rows_affected() == 0 {
        return Ok(());
    }
    let receiver = note.receiver.clone();
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        TIMEOUT,
        deliver(stored.org_id, stored.integration.clone(), note.clone()),
    )
    .await
    .unwrap_or_else(|_| Err("The contact point did not answer in time".into()));
    let error = outcome.as_ref().err().map_or("", String::as_str);
    // The message is out by now: failing here would send it again.
    let duration_ns = i64::try_from(started.elapsed().as_nanos()).unwrap_or(i64::MAX);
    let finished = now + chrono::TimeDelta::nanoseconds(duration_ns);
    if let Err(problem) = deliveries::record(
        pool,
        stored.org_id,
        &stored.integration,
        &note,
        finished,
        error,
        deliveries::Attempt {
            group_key: &stored.key,
            duration_ns,
            retry: stored.attempts > 0,
        },
    )
    .await
    {
        tracing::warn!(error = %problem, "notification history was not stored");
    }
    if let Err(problem) = deliveries::push(pool, stored.org_id, &stored.integration, &note, now, error).await {
        tracing::warn!(error = problem, "notification history did not reach Loki");
    }
    if let Err(error) = outcome {
        tracing::warn!(
            org_id = stored.org_id,
            receiver,
            integration = stored.integration,
            error,
            "a notification failed, it is tried again"
        );
        sqlx::query("UPDATE notification_group SET error = $3 WHERE org_id = $1 AND key = $2")
            .bind(stored.org_id)
            .bind(&stored.key)
            .bind(error)
            .execute(pool)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "UPDATE notification_group SET sent_at = $3, sent = $4, attempts = 0, retry_at = 'epoch', error = ''
         WHERE org_id = $1 AND key = $2",
    )
    .bind(stored.org_id)
    .bind(&stored.key)
    .bind(now)
    .bind(Json(keep))
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{alerting::contact_points, tests::call};
    use serde_json::Value;

    const ADMIN: Option<&str> = Some("superadmin");
    const START: &str = "2026-12-24T07:00:00Z";

    fn at(seconds: i64) -> DateTime<Utc> {
        START.parse::<DateTime<Utc>>().unwrap() + TimeDelta::seconds(seconds)
    }

    /// A folder and a rule in the group `disk`, whose instances the tests set by hand.
    async fn setup(pool: &PgPool, extra: Value) {
        for name in ["ops", "dba", "night"] {
            contact_points::webhook(pool, name, name).await;
        }
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let mut rule = json!({
            "uid": "full", "folderUID": "infra", "ruleGroup": "disk", "title": "Disk full", "condition": "A",
            "data": [{ "refId": "A" }], "noDataState": "OK", "execErrState": "OK", "for": "0",
            "labels": { "team": "ops" }, "annotations": { "summary": "Clean up" }
        });
        rule.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let path = "/api/v1/provisioning/alert-rules";
        let (status, body) = call(pool, "POST", path, ADMIN, Some(rule)).await;
        assert_eq!(status, 201, "{body}");
        policy(
            pool,
            json!({ "receiver": "ops", "group_wait": "30s", "group_interval": "5m", "repeat_interval": "4h" }),
        )
        .await;
    }

    async fn policy(pool: &PgPool, tree: Value) {
        let (status, body) = call(pool, "PUT", "/api/v1/provisioning/policies", ADMIN, Some(tree)).await;
        assert_eq!(status, 202, "{body}");
    }

    /// Makes exactly these hosts fire, since the start.
    async fn fire(pool: &PgPool, hosts: &[&str]) {
        sqlx::query("DELETE FROM alert_instance").execute(pool).await.unwrap();
        for host in hosts {
            sqlx::query(
                "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed)
                 SELECT org_id, uid, $1, $2, $3, 1, '', 0 FROM alert_rule",
            )
            .bind(host)
            .bind(json!({ "host": host }))
            .bind(Json(State::Firing {
                since: at(0).timestamp(),
            }))
            .execute(pool)
            .await
            .unwrap();
        }
    }

    /// One round, and what it sent: receiver, status, and the alerts as `host:status`.
    async fn round(pool: &PgPool, seconds: i64) -> Vec<(String, Status, Vec<String>)> {
        attempt(pool, seconds, Ok(())).await
    }

    async fn attempt(pool: &PgPool, seconds: i64, outcome: Result<(), String>) -> Vec<(String, Status, Vec<String>)> {
        let log = Mutex::new(Vec::new());
        let deliver = |_, _, note: Notification| {
            let name = |alert: &Alert| format!("{}:{:?}", alert.labels["host"], alert.status);
            let mut alerts: Vec<String> = note.alerts.iter().map(name).collect();
            alerts.sort();
            log.lock().unwrap().push((note.receiver, note.status, alerts));
            std::future::ready(outcome.clone())
        };
        tick(pool, at(seconds), &deliver).await.unwrap();
        log.into_inner().unwrap()
    }

    fn told(status: Status, alerts: &[&str]) -> Vec<(String, Status, Vec<String>)> {
        vec![(
            "ops".into(),
            status,
            alerts.iter().map(|text| (*text).to_owned()).collect(),
        )]
    }

    #[sqlx::test]
    async fn an_org_without_a_saved_tree_tells_nobody_and_does_not_fail(pool: PgPool) {
        setup(&pool, json!({})).await;
        // A test database of its own: what is left is an org that saved no tree.
        sqlx::query("DELETE FROM notification_policy")
            .execute(&pool)
            .await
            .unwrap();
        fire(&pool, &["a"]).await;
        assert_eq!(round(&pool, 0).await, []);
        assert_eq!(round(&pool, 30).await, []);
    }

    #[sqlx::test]
    async fn a_group_waits_then_tells_changes_repeats_and_the_end(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a"]).await;
        assert_eq!(round(&pool, 0).await, []);
        fire(&pool, &["a", "b"]).await;
        assert_eq!(round(&pool, 20).await, []);
        assert_eq!(round(&pool, 30).await, told(Status::Firing, &["a:Firing", "b:Firing"]));
        assert_eq!(round(&pool, 40).await, [], "nothing changed");

        fire(&pool, &["a"]).await;
        assert_eq!(round(&pool, 60).await, [], "changes wait for the interval");
        assert_eq!(
            round(&pool, 330).await,
            told(Status::Firing, &["a:Firing", "b:Resolved"])
        );
        assert_eq!(round(&pool, 700).await, [], "the end is told once");
        assert_eq!(round(&pool, 330 + 4 * 3600).await, told(Status::Firing, &["a:Firing"]));

        fire(&pool, &[]).await;
        assert_eq!(
            round(&pool, 640 + 4 * 3600).await,
            told(Status::Resolved, &["a:Resolved"])
        );
        assert_eq!(round(&pool, 650 + 4 * 3600).await, []);
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM notification_group")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[sqlx::test]
    async fn an_alert_that_ends_before_the_first_message_is_not_mentioned(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a"]).await;
        assert_eq!(round(&pool, 0).await, []);
        fire(&pool, &[]).await;
        assert_eq!(round(&pool, 10).await, []);
        assert_eq!(round(&pool, 60).await, []);
    }

    #[sqlx::test]
    async fn a_failed_message_is_tried_again_later(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a"]).await;
        round(&pool, 0).await;
        let expected = told(Status::Firing, &["a:Firing"]);
        assert_eq!(attempt(&pool, 30, Err("down".into())).await, expected);
        assert_eq!(round(&pool, 40).await, [], "a pause follows");
        assert_eq!(attempt(&pool, 90, Err("down".into())).await, expected);
        assert_eq!(round(&pool, 150).await, [], "a longer one after the second failure");
        assert_eq!(round(&pool, 210).await, expected);
        assert_eq!(round(&pool, 220).await, []);
    }

    #[sqlx::test]
    async fn every_attempt_is_kept_for_thirty_days(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a"]).await;
        round(&pool, 0).await;
        attempt(&pool, 30, Err("down".into())).await;
        round(&pool, 90).await;
        let kept = async || -> Vec<(String, String, String)> {
            sqlx::query_as("SELECT receiver, status, error FROM notification_history ORDER BY at")
                .fetch_all(&pool)
                .await
                .unwrap()
        };
        let one = |status: &str, error: &str| ("ops".to_owned(), status.to_owned(), error.to_owned());
        assert_eq!(kept().await, [one("firing", "down"), one("firing", "")]);
        let labels: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT group_labels FROM notification_history ORDER BY at LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(labels.unwrap().is_object());

        type Metadata = (Option<String>, Option<i64>, Option<bool>, Option<i64>, Option<String>);
        let metadata: Metadata =
            sqlx::query_as("SELECT group_key, duration_ns, retry, integration_index, integration_kind FROM notification_history ORDER BY at LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(metadata.0.is_some());
        assert!(metadata.1.is_some_and(|n| n >= 0));
        assert_eq!(metadata.2, Some(false));
        assert_eq!(metadata.3, Some(0));
        assert_eq!(metadata.4.as_deref(), Some("webhook"));
        let history = "/api/v1/notifications/history";
        let (status, all) = call(&pool, "GET", history, ADMIN, None).await;
        assert_eq!((status, all.as_array().map(Vec::len)), (200, Some(2)), "{all}");
        assert_eq!(all[1]["alerts"][0]["labels"]["host"], "a");
        let failed = call(&pool, "GET", &format!("{history}?outcome=failed"), ADMIN, None)
            .await
            .1;
        assert_eq!(failed.as_array().map(Vec::len), Some(1), "{failed}");

        fire(&pool, &[]).await;
        round(&pool, 31 * 24 * 3600).await;
        assert_eq!(kept().await, [one("resolved", "")]);
    }

    #[sqlx::test]
    async fn a_broken_integration_does_not_hold_back_the_others(pool: PgPool) {
        setup(&pool, json!({})).await;
        contact_points::webhook(&pool, "broken", "ops").await;
        let round = async |seconds| {
            let log = Mutex::new(Vec::new());
            let deliver = |_, uid: String, note: Notification| {
                let outcome = if uid == "broken" {
                    Err("down".to_owned())
                } else {
                    Ok(())
                };
                log.lock().unwrap().push((uid, note.status));
                std::future::ready(outcome)
            };
            tick(&pool, at(seconds), &deliver).await.unwrap();
            let mut log = log.into_inner().unwrap();
            log.sort_by(|a, b| a.0.cmp(&b.0));
            log
        };
        let one = |uid: &str, status| (uid.to_owned(), status);
        fire(&pool, &["a"]).await;
        assert_eq!(round(0).await, []);
        let both = [one("broken", Status::Firing), one("ops", Status::Firing)];
        assert_eq!(round(30).await, both);
        assert_eq!(
            round(90).await,
            [one("broken", Status::Firing)],
            "only the broken one again"
        );
        fire(&pool, &[]).await;
        assert_eq!(
            round(330).await,
            [one("ops", Status::Resolved)],
            "it never heard of the start"
        );
    }

    #[sqlx::test]
    async fn silenced_alerts_are_not_told_and_not_called_resolved(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a", "b"]).await;
        round(&pool, 0).await;
        assert_eq!(round(&pool, 30).await, told(Status::Firing, &["a:Firing", "b:Firing"]));
        sqlx::query(
            "INSERT INTO silence (org_id, matchers, starts_at, ends_at, created_by, comment)
             SELECT id, $1, $2, $3, 'me', 'busy' FROM org",
        )
        .bind(json!([{ "name": "host", "value": "a", "isRegex": false, "isEqual": true }]))
        .bind(at(60))
        .bind(at(1000))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(round(&pool, 400).await, []);
        fire(&pool, &["a", "b", "c"]).await;
        assert_eq!(round(&pool, 500).await, told(Status::Firing, &["b:Firing", "c:Firing"]));
        fire(&pool, &["b", "c"]).await;
        assert_eq!(
            round(&pool, 900).await,
            told(Status::Firing, &["a:Resolved", "b:Firing", "c:Firing"])
        );
    }

    #[sqlx::test]
    async fn an_inhibited_alert_is_not_told_while_its_source_fires(pool: PgPool) {
        setup(&pool, json!({})).await;
        let rule = json!({
            "source_matchers": [{ "label": "host", "value": "a" }],
            "target_matchers": [{ "label": "host", "type": "!=", "value": "a" }],
        });
        crate::alerting::inhibitions::provision(&pool, 1, "a-first", &rule)
            .await
            .unwrap();
        fire(&pool, &["a", "b"]).await;
        assert_eq!(round(&pool, 0).await, Vec::new());
        assert_eq!(round(&pool, 31).await, told(Status::Firing, &["a:Firing"]));
    }

    #[sqlx::test]
    async fn inhibition_needs_equal_labels_and_ends_with_its_source(pool: PgPool) {
        setup(&pool, json!({})).await;
        let rule = |equal: &str| {
            json!({
                "source_matchers": [{ "label": "host", "value": "a" }],
                "target_matchers": [{ "label": "host", "value": "b" }],
                "equal": [equal],
            })
        };
        let provision = crate::alerting::inhibitions::provision;
        // Neither alert has `zone`, which counts as equal.
        provision(&pool, 1, "one", &rule("zone")).await.unwrap();
        fire(&pool, &["a", "b"]).await;
        round(&pool, 0).await;
        assert_eq!(round(&pool, 31).await, told(Status::Firing, &["a:Firing"]));
        // The source is gone, so the target is told.
        fire(&pool, &["b"]).await;
        let sent = round(&pool, 400).await;
        assert!(sent.iter().any(|one| one.2.contains(&"b:Firing".into())), "{sent:?}");
        // The two differ in `host`, so requiring it to be equal holds nothing back.
        provision(&pool, 1, "one", &rule("host")).await.unwrap();
        fire(&pool, &["a", "b"]).await;
        let sent = round(&pool, 800).await;
        assert_eq!(sent, told(Status::Firing, &["a:Firing", "b:Firing"]));
    }

    #[sqlx::test]
    async fn a_mute_timing_holds_messages_until_it_is_over(pool: PgPool) {
        setup(&pool, json!({})).await;
        let early = json!({ "name": "early", "time_intervals": [
            { "times": [{ "start_time": "07:00", "end_time": "08:00" }] }
        ] });
        let timings = "/api/v1/provisioning/mute-timings";
        assert_eq!(call(&pool, "POST", timings, ADMIN, Some(early)).await.0, 201);
        policy(&pool, json!({ "receiver": "ops", "mute_time_intervals": ["early"] })).await;
        fire(&pool, &["a"]).await;
        assert_eq!(round(&pool, 0).await, []);
        assert_eq!(round(&pool, 3599).await, []);
        assert_eq!(round(&pool, 3600).await, told(Status::Firing, &["a:Firing"]));
        policy(
            &pool,
            json!({ "receiver": "night", "active_time_intervals": ["early"] }),
        )
        .await;
        assert_eq!(round(&pool, 3700).await, [], "only active before eight");
    }

    #[sqlx::test]
    async fn changing_the_policies_does_not_report_a_firing_alert_as_resolved(pool: PgPool) {
        setup(&pool, json!({})).await;
        fire(&pool, &["a"]).await;
        round(&pool, 0).await;
        assert_eq!(round(&pool, 30).await, told(Status::Firing, &["a:Firing"]));
        policy(&pool, json!({ "receiver": "dba", "group_wait": "10s" })).await;
        assert_eq!(round(&pool, 400).await, []);
        let moved = |status, alert: &str| ("dba".to_owned(), status, vec![alert.to_owned()]);
        assert_eq!(round(&pool, 410).await, [moved(Status::Firing, "a:Firing")]);
        fire(&pool, &[]).await;
        let mut ends = round(&pool, 800).await;
        ends.sort_by(|a, b| a.0.cmp(&b.0));
        let both = [
            vec![moved(Status::Resolved, "a:Resolved")],
            told(Status::Resolved, &["a:Resolved"]),
        ]
        .concat();
        assert_eq!(ends, both, "whoever heard of it hears of its end");
    }

    #[sqlx::test]
    async fn a_rule_with_its_own_contact_point_skips_the_policies(pool: PgPool) {
        let own = json!({ "notification_settings": { "receiver": "dba", "group_by": ["host"], "group_wait": "10s" } });
        setup(&pool, own).await;
        fire(&pool, &["a", "b"]).await;
        assert_eq!(round(&pool, 0).await, []);
        let mut sent = round(&pool, 10).await;
        sent.sort_by(|a, b| a.2.cmp(&b.2));
        let one = |host: &str| ("dba".to_owned(), Status::Firing, vec![format!("{host}:Firing")]);
        assert_eq!(sent, [one("a"), one("b")]);
    }

    #[test]
    fn common_labels_are_the_ones_every_alert_has() {
        let labels = |pairs: &[(&str, &str)]| -> Labels {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        let (a, b) = (
            labels(&[("team", "ops"), ("host", "a")]),
            labels(&[("team", "ops"), ("host", "b")]),
        );
        assert_eq!(shared([&a, &b].into_iter()), labels(&[("team", "ops")]));
        assert_eq!(shared([].into_iter()), Labels::new());
    }
}
