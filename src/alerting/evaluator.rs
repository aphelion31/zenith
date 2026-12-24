//! Runs the rules that are due and stores what became of each of their alert instances.
//!
//! An instance is one label set of a rule's condition, for example one host out of many.

use std::{collections::BTreeMap, mem::discriminant, time::Duration};

use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{
    routing::Labels,
    rules::Rule,
    state::{Outcome, Policy, State},
};
use crate::{
    data::query::{Range, run_queries},
    frame::{Frame, Values},
};

const TICK: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
// ponytail: a tick waits for its slowest rule. Give every org its own loop if that ever delays others.
const AT_ONCE: usize = 16;
const MAX_INSTANCES: usize = 10_000;
/// Evaluations in a row a series may be missing before its alert resolves.
const MAX_MISSED: i32 = 2;

pub async fn run(pool: PgPool) {
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        clock.tick().await;
        if let Err(error) = tick(&pool, Utc::now()).await {
            tracing::error!(%error, "alert rules were not evaluated");
        }
    }
}

#[derive(sqlx::FromRow)]
struct Due {
    org_id: i64,
    uid: String,
    spec: sqlx::types::Json<Rule>,
}

/// Claims the due rules in one statement, so two servers never evaluate the same one.
async fn tick(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let due: Vec<Due> = sqlx::query_as(
        "UPDATE alert_rule SET evaluated_at = $1
         WHERE NOT is_paused
         AND (evaluated_at IS NULL OR evaluated_at <= $1 - make_interval(secs => interval_seconds))
         RETURNING org_id, uid, spec",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    futures_util::stream::iter(due)
        .for_each_concurrent(AT_ONCE, |due| async move {
            let (seen, queries) = observe(pool, due.org_id, &due.spec, now).await;
            if let Err(error) = store(pool, &due, &seen, &queries, now).await {
                tracing::error!(%error, org = due.org_id, rule = due.uid, "alert state was not stored");
            }
        })
        .await;
    sqlx::query(
        "DELETE FROM alert_instance i USING alert_rule r
         WHERE r.org_id = i.org_id AND r.uid = i.rule_uid AND r.is_paused",
    )
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM alert_history WHERE at < $1 - interval '30 days'")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// The value of the condition per label set, or why the rule could not be evaluated.
type Seen = Result<Series, String>;
type Series = BTreeMap<Labels, Option<f64>>;

/// The condition, and what every query that worked returned.
async fn observe(pool: &PgPool, org_id: i64, rule: &Rule, now: DateTime<Utc>) -> (Seen, BTreeMap<String, Series>) {
    let to = now.timestamp_millis();
    let longest = rule.data.iter().map(|query| query.relative_time_range.from).max();
    let range = Range {
        from: to - i64::from(longest.unwrap_or(0)) * 1000,
        to,
    };
    let queries = rule.data.iter().map(|query| query.request(to)).collect();
    let results = tokio::time::timeout(TIMEOUT, run_queries(pool, org_id, queries, range))
        .await
        .map_err(|_| "The queries took too long".to_owned())
        .and_then(|results| results.map_err(|error| error.to_string()));
    let mut results = match results {
        Ok(results) => results,
        Err(problem) => return (Err(problem), BTreeMap::new()),
    };
    let queries = results
        .iter()
        .filter_map(|(name, result)| Some((name.clone(), latest(result.as_ref().ok()?))))
        .collect();
    let seen = match results.remove(&rule.condition) {
        Some(Ok(frames)) => Ok(latest(&frames)),
        // The query that failed explains more than the expression that needed it.
        Some(Err(error)) => Err(results.into_values().find_map(Result::err).unwrap_or(error)),
        None => Err("The condition has no result".into()),
    };
    if seen.as_ref().is_ok_and(|seen| seen.len() > MAX_INSTANCES) {
        let problem = format!("The condition returns more than {MAX_INSTANCES} series");
        return (Err(problem), BTreeMap::new());
    }
    (seen, queries)
}

fn latest(frames: &[Frame]) -> Series {
    let fields = frames.iter().flat_map(|frame| &frame.fields);
    fields
        .filter_map(|field| match &field.values {
            Values::Number(values) => Some((field.labels.clone(), values.last().copied().flatten())),
            _ => None,
        })
        .collect()
}

/// What each query said about one alert. A result without labels is about all of them.
fn about(queries: &BTreeMap<String, Series>, labels: &Labels) -> BTreeMap<String, Value> {
    let one = |(name, series): (&String, &Series)| {
        let (labels, value) = series
            .get_key_value(labels)
            .or_else(|| series.get_key_value(&Labels::new()))?;
        Some((name.clone(), json!({ "Labels": labels, "Value": value })))
    };
    queries.iter().filter_map(one).collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Instance {
    state: State,
    value: Option<f64>,
    /// Why there is no value.
    reason: String,
    missed: i32,
}

/// The instances of a rule after one evaluation.
fn advance(known: &BTreeMap<Labels, Instance>, seen: &Seen, policy: &Policy, now: i64) -> BTreeMap<Labels, Instance> {
    let mut next = known.clone();
    let whole_rule = match seen {
        Err(reason) => Some((Outcome::Failed, reason.as_str())),
        Ok(seen) if seen.is_empty() => Some((Outcome::NoData, "No data")),
        Ok(_) => None,
    };
    if let Some((outcome, reason)) = whole_rule {
        if next.is_empty() {
            next.insert(Labels::new(), Instance::default());
        }
        for instance in next.values_mut() {
            instance.state = instance.state.next(outcome, policy, now);
            instance.value = None;
            instance.reason = reason.into();
        }
        return next;
    }
    let seen = seen.as_ref().ok();
    next.retain(|labels, instance| {
        if seen.is_some_and(|seen| seen.contains_key(labels)) {
            return true;
        }
        instance.missed += 1;
        if instance.missed >= MAX_MISSED {
            instance.state = instance.state.next(Outcome::Clear, policy, now);
        }
        instance.missed < MAX_MISSED || instance.state != State::Normal
    });
    for (labels, value) in seen.into_iter().flatten() {
        let (outcome, reason) = match value {
            None => (Outcome::NoData, "No data"),
            Some(value) if *value != 0.0 => (Outcome::Breached, ""),
            Some(_) => (Outcome::Clear, ""),
        };
        let instance = next.entry(labels.clone()).or_default();
        *instance = Instance {
            state: instance.state.next(outcome, policy, now),
            value: *value,
            reason: reason.into(),
            missed: 0,
        };
    }
    next
}

/// Instances whose state is no longer what it was, with the state before.
fn changes<'a>(
    known: &'a BTreeMap<Labels, Instance>,
    next: &'a BTreeMap<Labels, Instance>,
) -> impl Iterator<Item = (&'a Labels, State, Instance)> {
    let gone = known.keys().filter(move |labels| !next.contains_key(*labels));
    next.keys().chain(gone).filter_map(move |labels| {
        let before = known.get(labels).map_or(State::Normal, |instance| instance.state);
        let after = next.get(labels).cloned().unwrap_or_default();
        (discriminant(&before) != discriminant(&after.state)).then_some((labels, before, after))
    })
}

type Row = (
    sqlx::types::Json<Labels>,
    sqlx::types::Json<State>,
    Option<f64>,
    String,
    i32,
);

async fn store(
    pool: &PgPool,
    due: &Due,
    seen: &Seen,
    queries: &BTreeMap<String, Series>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Holds off an edit or delete of the rule until its state is written.
    let rule: Option<i32> = sqlx::query_scalar("SELECT 1 FROM alert_rule WHERE org_id = $1 AND uid = $2 FOR SHARE")
        .bind(due.org_id)
        .bind(&due.uid)
        .fetch_optional(&mut *tx)
        .await?;
    if rule.is_none() {
        return Ok(());
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT labels, state, value, reason, missed FROM alert_instance WHERE org_id = $1 AND rule_uid = $2",
    )
    .bind(due.org_id)
    .bind(&due.uid)
    .fetch_all(&mut *tx)
    .await?;
    let known = rows
        .into_iter()
        .map(|(labels, state, value, reason, missed)| {
            let instance = Instance {
                state: state.0,
                value,
                reason,
                missed,
            };
            (labels.0, instance)
        })
        .collect();
    let next = advance(&known, seen, &due.spec.policy(), now.timestamp());

    let history: Vec<Value> = changes(&known, &next)
        .map(|(labels, before, after)| {
            json!({
                "labels": labels, "previous": before.name(), "current": after.state.name(),
                "value": after.value, "reason": after.reason
            })
        })
        .collect();
    let instances: Vec<Value> = next
        .iter()
        .map(|(labels, instance)| {
            json!({
                "key": hex::encode(Sha256::digest(json!(labels).to_string())), "labels": labels,
                "state": instance.state, "value": instance.value, "reason": instance.reason,
                "missed": instance.missed, "queries": about(queries, labels)
            })
        })
        .collect();
    sqlx::query("DELETE FROM alert_instance WHERE org_id = $1 AND rule_uid = $2")
        .bind(due.org_id)
        .bind(&due.uid)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries)
         SELECT $1, $2, i.* FROM jsonb_to_recordset($3)
             AS i (key text, labels jsonb, state jsonb, value float8, reason text, missed integer, queries jsonb)",
    )
    .bind(due.org_id)
    .bind(&due.uid)
    .bind(Value::from(instances))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, value, reason)
         SELECT $1, $2, $3, h.* FROM jsonb_to_recordset($4)
             AS h (labels jsonb, previous text, current text, value float8, reason text)",
    )
    .bind(due.org_id)
    .bind(&due.uid)
    .bind(now)
    .bind(Value::from(history))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{alerting::state::Reading, tests::call};

    const RULE: &str = "/api/v1/provisioning/alert-rules/load";
    const ADMIN: Option<&str> = Some("superadmin");
    const POLICY: Policy = Policy {
        pending_secs: 0,
        keep_firing_secs: 0,
        no_data: Reading::Keep,
        failed: Reading::Breached,
    };

    fn host(name: &str) -> Labels {
        Labels::from([("host".into(), name.into())])
    }

    fn seen(pairs: &[(&str, f64)]) -> Seen {
        Ok(pairs.iter().map(|(name, value)| (host(name), Some(*value))).collect())
    }

    #[test]
    fn every_series_has_its_own_state() {
        let next = advance(&BTreeMap::new(), &seen(&[("a", 1.0), ("b", 0.0)]), &POLICY, 10);
        assert_eq!(next[&host("a")].state, State::Firing { since: 10 });
        assert_eq!(next[&host("b")].state, State::Normal);
        let known = BTreeMap::new();
        let changed: Vec<_> = changes(&known, &next).map(|(labels, ..)| labels.clone()).collect();
        assert_eq!(changed, [host("a")]);
    }

    #[test]
    fn a_series_that_disappears_resolves_after_two_evaluations() {
        let firing = advance(&BTreeMap::new(), &seen(&[("a", 1.0), ("b", 0.0)]), &POLICY, 10);
        let once = advance(&firing, &seen(&[("b", 0.0)]), &POLICY, 20);
        assert_eq!(once[&host("a")].state, State::Firing { since: 10 });
        let twice = advance(&once, &seen(&[("b", 0.0)]), &POLICY, 30);
        assert!(!twice.contains_key(&host("a")));
        assert_eq!(changes(&once, &twice).count(), 1, "the end is part of the history");
        let back = advance(&once, &seen(&[("a", 1.0), ("b", 0.0)]), &POLICY, 30);
        assert_eq!(
            (back[&host("a")].missed, back[&host("a")].state),
            (0, firing[&host("a")].state)
        );
    }

    #[test]
    fn no_data_and_failures_follow_the_rule_for_all_series() {
        let calm = advance(&BTreeMap::new(), &seen(&[("a", 0.0), ("b", 1.0)]), &POLICY, 10);
        let silent = advance(&calm, &Ok(BTreeMap::new()), &POLICY, 20);
        assert_eq!(silent[&host("a")].state, State::Normal);
        assert_eq!(silent[&host("b")].state, State::Firing { since: 10 });
        let failed = advance(&calm, &Err("down".into()), &POLICY, 20);
        assert_eq!(failed[&host("a")].state, State::Firing { since: 20 });
        assert_eq!(failed[&host("a")].reason, "down");
        let first = advance(&BTreeMap::new(), &Err("down".into()), &POLICY, 20);
        assert_eq!(first[&Labels::new()].state, State::Firing { since: 20 });
    }

    #[test]
    fn an_alert_knows_what_the_queries_said_about_it() {
        let queries = BTreeMap::from([
            ("A".to_owned(), seen(&[("a", 7.0), ("b", 2.0)]).unwrap()),
            ("B".to_owned(), Series::from([(Labels::new(), Some(3.0))])),
            ("C".to_owned(), seen(&[("b", 1.0)]).unwrap()),
        ]);
        let found = about(&queries, &host("a"));
        assert_eq!(found["A"], json!({ "Labels": { "host": "a" }, "Value": 7.0 }));
        assert_eq!(found["B"]["Value"], 3.0, "one number for all hosts");
        assert!(!found.contains_key("C"));
    }

    /// A rule that fires when the last of `values` is above 3, checked every minute.
    async fn save(pool: &PgPool, method: &str, path: &str, source: &str, values: &str, paused: bool) {
        let expression = |body: Value| json!({ "refId": body["refId"], "datasourceUid": "__expr__", "model": body });
        let rule = json!({
            "uid": "load", "folderUID": "infra", "ruleGroup": "cpu", "title": "Load", "condition": "C",
            "data": [
                { "refId": "A", "datasourceUid": source, "relativeTimeRange": { "from": 600, "to": 0 },
                  "model": { "scenarioId": "csv_metric_values", "stringInput": values } },
                expression(json!({ "refId": "B", "type": "reduce", "expression": "A", "reducer": "last" })),
                expression(json!({ "refId": "C", "type": "threshold", "expression": "B",
                    "conditions": [{ "evaluator": { "type": "gt", "params": [3] } }] })),
            ],
            "noDataState": "OK", "execErrState": "Error", "for": "0", "isPaused": paused
        });
        let (status, body) = call(pool, method, path, ADMIN, Some(rule)).await;
        assert!(matches!(status, 200 | 201), "{status} {body}");
    }

    async fn state(pool: &PgPool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT state->>'state', reason FROM alert_instance")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn a_due_rule_fires_resolves_and_leaves_a_history(pool: PgPool) {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let source = json!({ "name": "Test", "type": "testdata", "access": "proxy" });
        let created = call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
        let source = created["datasource"]["uid"].as_str().unwrap();
        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        let after = |seconds| start + chrono::Duration::seconds(seconds);
        let is = |name: &str, reason: &str| vec![(name.to_owned(), reason.to_owned())];

        save(&pool, "POST", "/api/v1/provisioning/alert-rules", source, "1,5", false).await;
        tick(&pool, start).await.unwrap();
        assert_eq!(state(&pool).await, is("Firing", ""));
        let queries: Value = sqlx::query_scalar("SELECT queries FROM alert_instance")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queries["B"]["Value"], 5.0);

        save(&pool, "PUT", RULE, source, "5,1", false).await;
        tick(&pool, after(50)).await.unwrap();
        assert_eq!(state(&pool).await, is("Firing", ""), "not due yet");
        tick(&pool, after(60)).await.unwrap();
        assert_eq!(state(&pool).await, is("Normal", ""));

        save(&pool, "PUT", RULE, "missing", "1", false).await;
        tick(&pool, after(120)).await.unwrap();
        let failed = state(&pool).await;
        assert_eq!(failed[0].0, "Firing");
        assert!(!failed[0].1.is_empty(), "the reason is kept");

        save(&pool, "PUT", RULE, source, "5", true).await;
        tick(&pool, after(180)).await.unwrap();
        assert_eq!(state(&pool).await, [], "a paused rule has no alerts");

        let history: Vec<(String, String)> = sqlx::query_as("SELECT previous, current FROM alert_history ORDER BY at")
            .fetch_all(&pool)
            .await
            .unwrap();
        let step = |from: &str, to: &str| (from.to_owned(), to.to_owned());
        assert_eq!(
            history,
            [
                step("Normal", "Firing"),
                step("Firing", "Normal"),
                step("Normal", "Firing")
            ]
        );
    }
}
