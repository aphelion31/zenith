//! Runs the rules that are due and stores what became of each of their alert instances.
//!
//! An instance is one label set of a rule's condition, for example one host out of many.

use std::{
    collections::{BTreeMap, HashSet},
    mem::discriminant,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{Connection as _, PgConnection, PgPool};
use tokio::{sync::Semaphore, task::JoinSet};

use super::{
    leader::Leader,
    loki,
    routing::Labels,
    rules::{Record, Rule},
    settings::Settings,
    state::{Outcome, Policy, State},
    versions,
};
use crate::{
    data::{
        query::{Range, run_queries},
        remote_write,
    },
    frame::{Frame, Values},
};

const TICK: Duration = Duration::from_secs(10);
pub const TIMEOUT: Duration = Duration::from_secs(30);
// ponytail: one pool of slots for all orgs. Give every org its own if hanging sources fill it.
const AT_ONCE: usize = 256;
const MAX_INSTANCES: usize = 10_000;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(4);
const HISTORY_SECONDS: i64 = 30 * 86_400;
const ATTEMPTS: i64 = 3;
const JITTER: f64 = 0.1;

/// A pause somewhere within `factor` of `pause`, so failed rules do not return all at once.
/// `random` is between 0 and 1.
fn jittered(pause: Duration, factor: f64, random: f64) -> Duration {
    pause.mul_f64((1.0 + factor * (2.0 * random - 1.0)).max(0.0))
}

/// How long a claimed rule waits for a free slot before it is given up.
const WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// How long a server that stops lets its evaluations finish.
const GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// The evaluations of this process. They outlive the tick that started them, so a slow data source
/// holds up only its own rules.
struct Runs {
    tasks: JoinSet<()>,
    slots: Arc<Semaphore>,
    /// The advisory lock that tells the other servers the claims of this one are alive.
    lock: Option<(PgConnection, i32)>,
    /// The rules whose claim this process holds.
    held: Arc<Mutex<HashSet<(i64, String)>>>,
    /// Whether this process is the one to evaluate, shared with the notifier.
    leader: Arc<Leader>,
}

impl Runs {
    fn new(slots: usize) -> Self {
        Self {
            tasks: JoinSet::new(),
            slots: Arc::new(Semaphore::new(slots)),
            lock: None,
            held: Arc::default(),
            leader: Arc::default(),
        }
    }

    /// The id of the lock this process holds, taken again under a new id when its connection is
    /// gone. None when the database gives none, the claims then last until they expire.
    async fn holder(&mut self, pool: &PgPool) -> Option<i32> {
        if let Some((connection, id)) = &mut self.lock
            && connection.ping().await.is_ok()
        {
            return Some(*id);
        }
        self.lock = take_lock(pool)
            .await
            .inspect_err(|error| tracing::warn!(%error, "claims of alert rules last until they expire"))
            .ok();
        self.lock.as_ref().map(|(_, id)| *id)
    }
}

/// The class of the advisory locks servers hold while they live.
const LIVING: i32 = 901;

/// A connection outside the pool, for a lock that lives as long as it.
pub(super) async fn lasting(pool: &PgPool) -> Result<PgConnection, sqlx::Error> {
    let mut connection = pool.acquire().await?.detach();
    // A host that vanishes is noticed in seconds, not in the hours the system waits by itself.
    for setting in [
        "SET tcp_keepalives_idle = 5",
        "SET tcp_keepalives_interval = 5",
        "SET tcp_keepalives_count = 3",
    ] {
        sqlx::query(setting).execute(&mut connection).await?;
    }
    Ok(connection)
}

/// A connection of its own, so the lock goes when this process or its network does.
async fn take_lock(pool: &PgPool) -> Result<(PgConnection, i32), sqlx::Error> {
    let mut connection = lasting(pool).await?;
    loop {
        let id: i32 = sqlx::query_scalar("SELECT (random() * 2147483646)::int")
            .fetch_one(&mut connection)
            .await?;
        let taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
            .bind(LIVING)
            .bind(id)
            .fetch_one(&mut connection)
            .await?;
        if taken {
            return Ok((connection, id));
        }
    }
}

/// Evaluates until `stop` resolves, then gives back the claims it still holds, so the server that
/// takes over does not wait for them to expire.
pub(super) async fn run(pool: PgPool, leader: Arc<Leader>, stop: impl Future<Output = ()>) {
    let mut runs = Runs::new(AT_ONCE);
    runs.leader = leader;
    let every = match Settings::load(&pool).await {
        Ok(settings) => settings.duration("unified_alerting.scheduler_tick_interval"),
        Err(error) => {
            tracing::warn!(%error, "the settings were not read, rules are looked at every {TICK:?}");
            None
        }
    };
    let every = every.unwrap_or(TICK);
    let mut clock = tokio::time::interval(every);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => break,
            _ = clock.tick() => {}
        }
        while runs.tasks.try_join_next().is_some() {}
        if let Err(error) = start(&pool, Utc::now(), &mut runs).await {
            tracing::error!(%error, "alert rules were not evaluated");
        }
    }
    // Those still waiting for a slot do not start anymore.
    runs.slots.close();
    let finish = async { while runs.tasks.join_next().await.is_some() {} };
    // What is not done by then is cancelled.
    let _ = tokio::time::timeout(GRACE, finish).await;
    runs.tasks.shutdown().await;
    let held: Vec<(i64, String)> = runs
        .held
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain()
        .collect();
    release(&pool, &held).await;
}

/// Gives up claims without an evaluation that would have done it.
async fn release(pool: &PgPool, rules: &[(i64, String)]) {
    let (orgs, uids): (Vec<i64>, Vec<&str>) = rules.iter().map(|(org, uid)| (*org, uid.as_str())).unzip();
    let released = sqlx::query(
        "UPDATE alert_rule SET running_until = NULL
         WHERE (org_id, uid) IN (SELECT * FROM unnest($1::bigint[], $2::text[]))",
    )
    .bind(orgs)
    .bind(uids)
    .execute(pool)
    .await;
    if let Err(error) = released {
        tracing::warn!(%error, "claims of alert rules stay until they expire");
    }
}

#[derive(sqlx::FromRow)]
struct Due {
    org_id: i64,
    uid: String,
    spec: sqlx::types::Json<Rule>,
    /// The `limit` of an imported group, 0 or nothing for none.
    series_limit: Option<i64>,
    folder_uid: String,
    position: i32,
    /// Imported groups and sequences run their rules one after another, a rule may rely on the one
    /// before it.
    ordered: bool,
    /// Whether this is a sequence, where recording rules go first.
    sequence: bool,
}

/// One tick that also waits for its evaluations.
#[cfg(test)]
pub(crate) async fn tick(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let mut runs = Runs::new(AT_ONCE);
    start(pool, now, &mut runs).await?;
    while runs.tasks.join_next().await.is_some() {}
    Ok(())
}

/// Claims the due rules in one statement, so two servers never evaluate the same one, and starts
/// their evaluations. A rule whose last evaluation still runs is left for a later tick.
async fn start(pool: &PgPool, now: DateTime<Utc>, runs: &mut Runs) -> Result<(), sqlx::Error> {
    let Some(term) = runs.leader.term(pool).await else {
        return Ok(());
    };
    let settings = Settings::load(pool).await?;
    let recording = !settings.is("recording_rules.enabled", "false");
    // Checked before the claim, so a rule that is skipped does not look evaluated.
    let execute = !settings.is("unified_alerting.execute_alerts", "false");
    let holder = runs.holder(pool).await;
    let due: Vec<Due> = sqlx::query_as(
        "UPDATE alert_rule r SET evaluated_at = $1, running_by = $6, running_until = $1 + make_interval(secs => $5 *
             CASE WHEN r.prometheus IS NULL AND NOT EXISTS (SELECT 1 FROM rule_sequence s
                 WHERE s.org_id = r.org_id AND s.folder_uid = r.folder_uid AND s.rule_group = r.rule_group) THEN 1 ELSE (SELECT count(*) FROM alert_rule o
                 WHERE o.org_id = r.org_id AND o.folder_uid = r.folder_uid AND o.rule_group = r.rule_group) END)
         WHERE NOT is_paused
         AND (running_until IS NULL OR running_until <= $1 OR (running_by IS NOT NULL AND NOT EXISTS
             (SELECT 1 FROM pg_locks l WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 2
                 AND l.classid::bigint = $7 AND l.objid::bigint = r.running_by
                 AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()))))
         AND (evaluated_at IS NULL OR evaluated_at <= $1 - make_interval(secs => interval_seconds))
         AND ($2 OR NOT spec ? 'record')
         AND $3 AND org_id <> ALL($4)
         RETURNING org_id, uid, spec, (prometheus->>'limit')::bigint AS series_limit, folder_uid, position,
             prometheus IS NOT NULL OR EXISTS (SELECT 1 FROM rule_sequence s WHERE s.org_id = r.org_id
                 AND s.folder_uid = r.folder_uid AND s.rule_group = r.rule_group) AS ordered,
             EXISTS (SELECT 1 FROM rule_sequence s WHERE s.org_id = r.org_id
                 AND s.folder_uid = r.folder_uid AND s.rule_group = r.rule_group) AS sequence",
    )
    .bind(now)
    .bind(recording)
    .bind(execute)
    .bind(settings.disabled_orgs())
    .bind(lease(&settings).as_secs_f64())
    .bind(holder)
    .bind(i64::from(LIVING))
    .fetch_all(pool)
    .await?;
    let spread = if settings.is("unified_alerting.disable_jitter", "true") || cfg!(test) {
        Duration::ZERO
    } else {
        settings
            .duration("unified_alerting.scheduler_tick_interval")
            .unwrap_or(TICK)
    };
    let writes = settings.number("recording_rules.max_write_concurrency");
    let writes = writes
        .and_then(|writes| usize::try_from(writes).ok())
        .filter(|n| *n > 0);
    // ponytail: the limit is per tick of one server, share it if slow writes overlap ticks.
    let writes = Arc::new(Semaphore::new(writes.unwrap_or(AT_ONCE)));
    let shared = Arc::new(settings);
    // An imported group is one batch, every other rule is its own.
    let mut batches: BTreeMap<(i64, String, String), Vec<Due>> = BTreeMap::new();
    for due in due {
        let key = if due.ordered {
            (due.org_id, due.folder_uid.clone(), due.spec.rule_group.clone())
        } else {
            (due.org_id, String::new(), due.uid.clone())
        };
        batches.entry(key).or_default().push(due);
    }
    for mut batch in batches.into_values() {
        batch.sort_by_key(|due| (due.sequence && due.spec.record.is_none(), due.position));
        let (pool, settings, slots) = (pool.clone(), shared.clone(), runs.slots.clone());
        let (held, writes) = (runs.held.clone(), writes.clone());
        let leader = runs.leader.clone();
        let wait = jitter(batch[0].org_id, &batch[0].spec.rule_group, spread);
        let mut claimed = held.lock().unwrap_or_else(PoisonError::into_inner);
        claimed.extend(batch.iter().map(|due| (due.org_id, due.uid.clone())));
        drop(claimed);
        // No person asks: data sources with label rules are read in full.
        runs.tasks.spawn(crate::data::unattended(async move {
            tokio::time::sleep(wait).await;
            for due in batch {
                let key = (due.org_id, due.uid.clone());
                // The claim covers a short wait only. A rule that gets no slot is left for a later
                // tick, so that none is queued twice.
                let done = match tokio::time::timeout(WAIT, slots.clone().acquire_owned()).await {
                    Ok(Ok(_slot)) => evaluate(&pool, &settings, &due, now, &writes, (&leader, term))
                        .await
                        .inspect_err(|error| {
                            tracing::error!(%error, org = due.org_id, rule = due.uid, "alert state was not stored");
                        })
                        .unwrap_or(false),
                    _ => false,
                };
                if !done {
                    release(&pool, std::slice::from_ref(&key)).await;
                }
                held.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
            }
        }));
    }
    let settings = shared.as_ref();
    sqlx::query(
        "DELETE FROM alert_instance i USING alert_rule r
         WHERE r.org_id = i.org_id AND r.uid = i.rule_uid AND (r.is_paused OR r.spec ? 'record')",
    )
    .execute(pool)
    .await?;
    let kept = settings.seconds("unified_alerting.state_history.annotations.max_age");
    sqlx::query("DELETE FROM alert_history WHERE at < $1 - make_interval(secs => $2)")
        .bind(now)
        .bind(kept.unwrap_or(HISTORY_SECONDS) as f64)
        .execute(pool)
        .await?;
    let most = settings.number("unified_alerting.state_history.annotations.max_annotations_to_keep");
    if let Some(most @ 1..) = most {
        sqlx::query(
            "DELETE FROM alert_history WHERE id <=
                 (SELECT id FROM alert_history ORDER BY id DESC OFFSET $1 LIMIT 1)",
        )
        .bind(most)
        .execute(pool)
        .await?;
    }
    versions::prune(pool, settings, now).await?;
    Ok(())
}

/// Longer than a claim can be held: the jitter sleep, every attempt, the pauses between them and
/// the writing.
fn lease(settings: &Settings) -> Duration {
    let timeout = settings
        .duration("unified_alerting.evaluation_timeout")
        .unwrap_or(TIMEOUT);
    let pause = settings
        .duration("unified_alerting.max_retry_delay")
        .unwrap_or(MAX_RETRY_DELAY);
    let attempts = settings.number("unified_alerting.max_attempts").unwrap_or(ATTEMPTS);
    let attempts = u32::try_from(attempts).unwrap_or(1).max(1);
    let write = settings.duration("recording_rules.timeout").unwrap_or(TIMEOUT);
    // The jitter sleep is shorter than one tick.
    let spread = settings
        .duration("unified_alerting.scheduler_tick_interval")
        .unwrap_or(TICK);
    spread + WAIT + (timeout + pause).saturating_mul(attempts) + write + Duration::from_secs(60)
}

/// False when this process stopped leading, nothing is queried or written then.
async fn evaluate(
    pool: &PgPool,
    settings: &Settings,
    due: &Due,
    now: DateTime<Utc>,
    writes: &Semaphore,
    (leader, term): (&Leader, u64),
) -> Result<bool, sqlx::Error> {
    if leader.term(pool).await != Some(term) {
        return Ok(false);
    }
    let started = Instant::now();
    let timeout = settings
        .duration("unified_alerting.evaluation_timeout")
        .unwrap_or(TIMEOUT);
    let attempts = settings.number("unified_alerting.max_attempts").unwrap_or(ATTEMPTS);
    let longest = settings
        .duration("unified_alerting.max_retry_delay")
        .unwrap_or(MAX_RETRY_DELAY);
    let mut pause = settings
        .duration("unified_alerting.initial_retry_delay")
        .unwrap_or(RETRY_DELAY);
    let mut attempt = 1;
    let (mut seen, queries) = loop {
        let observed = observe(pool, due.org_id, &due.spec, now, timeout).await;
        if observed.0.is_ok() || attempt >= attempts {
            break observed;
        }
        attempt += 1;
        let factor = settings
            .text("unified_alerting.randomization_factor")
            .parse()
            .unwrap_or(JITTER);
        let random = getrandom::u32().map_or(0.5, |n| f64::from(n) / f64::from(u32::MAX));
        tokio::time::sleep(jittered(pause.min(longest), factor, random)).await;
        pause = pause.saturating_mul(2);
    };
    let results = settings.number("quota.alerting_rule_evaluation_results");
    let limit = [due.series_limit, results]
        .into_iter()
        .flatten()
        .filter(|limit| *limit > 0)
        .min();
    let count = seen.as_ref().map_or(0, BTreeMap::len);
    if limit.is_some_and(|limit| i64::try_from(count).unwrap_or(i64::MAX) > limit) {
        seen = Err("The rule returns more series than its limit allows".into());
    }
    // The queries took a while, another server may lead by now.
    if leader.term(pool).await != Some(term) {
        return Ok(false);
    }
    let done = match (&due.spec.record, seen) {
        (Some(target), Ok(series)) => {
            // Never closed, so this only waits for a turn.
            let _turn = writes.acquire().await;
            record(pool, settings, due, target, series, now).await
        }
        (Some(_), Err(problem)) => Err(problem),
        (None, seen) => {
            let history = !settings.is("unified_alerting.state_history.enabled", "false");
            let urgent = settings.is("unified_alerting.ignore_pending_for_no_data_and_error", "true");
            let changed = store(pool, due, &seen, &queries, now, history, urgent).await?;
            // Loki being away must not stop the evaluation, PostgreSQL already has the change.
            if let Err(error) = loki::push(settings, due.org_id, &due.uid, &due.spec, &changed, now).await {
                tracing::warn!(%error, org = due.org_id, rule = due.uid, "state history did not reach Loki");
            }
            if let Err(error) = state_metrics(pool, settings, due, now).await {
                tracing::warn!(
                    error,
                    org = due.org_id,
                    rule = due.uid,
                    "state history was not written as metrics"
                );
            }
            seen.map(drop)
        }
    };
    sqlx::query(
        "UPDATE alert_rule SET error = $3, took_seconds = $4, running_until = NULL WHERE org_id = $1 AND uid = $2",
    )
    .bind(due.org_id)
    .bind(&due.uid)
    .bind(done.err().unwrap_or_default())
    .bind(started.elapsed().as_secs_f64())
    .execute(pool)
    .await?;
    Ok(true)
}

/// How long the rules of one group wait within a tick, so that not all groups start at once.
fn jitter(org_id: i64, group: &str, spread: Duration) -> Duration {
    let digest = Sha256::digest(json!([org_id, group]).to_string());
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    let millis = u64::try_from(spread.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(u64::from_be_bytes(first).checked_rem(millis).unwrap_or(0))
}

/// Whether the state history is also written as metrics.
fn keeps_metrics(settings: &Settings) -> bool {
    let secondaries = settings.text("unified_alerting.state_history.secondaries");
    settings.is("unified_alerting.state_history.backend", "prometheus")
        || (settings.is("unified_alerting.state_history.backend", "multiple")
            && secondaries.split(',').any(|name| name.trim() == "prometheus"))
}

/// Writes one sample for every alert of the rule that is pending or firing.
async fn state_metrics(pool: &PgPool, settings: &Settings, due: &Due, now: DateTime<Utc>) -> Result<(), String> {
    let target = settings.text("unified_alerting.state_history.prometheus_target_datasource_uid");
    if !keeps_metrics(settings) || target.is_empty() {
        return Ok(());
    }
    let mut metric = settings.text("unified_alerting.state_history.prometheus_metric_name");
    if metric.is_empty() {
        metric = "GRAFANA_ALERTS";
    }
    let alerts: Vec<(sqlx::types::Json<Labels>, String)> = sqlx::query_as(
        "SELECT labels, lower(state ->> 'state') FROM alert_instance
         WHERE org_id = $1 AND rule_uid = $2 AND state ->> 'state' <> 'Normal'",
    )
    .bind(due.org_id)
    .bind(&due.uid)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let samples: Vec<(Labels, f64)> = alerts
        .into_iter()
        .map(|(labels, state)| {
            let mut labels = labels.0;
            labels.extend(due.spec.labels.clone());
            let alertstate = if state == "pending" { "pending" } else { "firing" };
            for (name, value) in [
                ("__name__", metric),
                ("alertname", due.spec.title.as_str()),
                ("alertstate", alertstate),
                ("grafana_alertstate", state.as_str()),
                ("grafana_rule_uid", due.uid.as_str()),
            ] {
                labels.insert(name.into(), value.into());
            }
            (labels, 1.0)
        })
        .collect();
    let timeout = settings
        .duration("unified_alerting.state_history.prometheus_write_timeout")
        .unwrap_or(Duration::from_secs(10));
    let write = remote_write::write(pool, due.org_id, target, &samples, now.timestamp_millis());
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| "Writing the metrics took too long".to_owned())?
}

/// Stores the result of a recording rule under its metric name, with the labels of the rule.
async fn record(
    pool: &PgPool,
    settings: &Settings,
    due: &Due,
    target: &Record,
    series: Series,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let mut uid = target.target_datasource_uid.clone();
    if uid.is_empty() {
        uid =
            sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'recording_rules.default_datasource_uid'")
                .fetch_optional(pool)
                .await
                .map_err(|error| error.to_string())?
                .ok_or("The rule names no target data source and the server has no default one")?;
    }
    let samples: Vec<(Labels, f64)> = series
        .into_iter()
        .filter_map(|(mut labels, value)| {
            labels.extend(due.spec.labels.clone());
            labels.insert("__name__".into(), target.metric.clone());
            Some((labels, value?))
        })
        .collect();
    let batch = settings.number("recording_rules.max_write_batch_size").unwrap_or(0);
    let batch = usize::try_from(batch).ok().filter(|batch| *batch > 0);
    let write = async {
        for samples in samples.chunks(batch.unwrap_or(samples.len()).max(1)) {
            remote_write::write(pool, due.org_id, &uid, samples, now.timestamp_millis()).await?;
        }
        Ok(())
    };
    let timeout = settings.duration("recording_rules.timeout").unwrap_or(TIMEOUT);
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| "Storing the result took too long".to_owned())?
}

/// The value of the condition per label set, or why the rule could not be evaluated.
pub type Seen = Result<Series, String>;
pub type Series = BTreeMap<Labels, Option<f64>>;

/// The condition, and what every query that worked returned.
pub async fn observe(
    pool: &PgPool,
    org_id: i64,
    rule: &Rule,
    now: DateTime<Utc>,
    timeout: Duration,
) -> (Seen, BTreeMap<String, Series>) {
    let to = now.timestamp_millis();
    let longest = rule.data.iter().map(|query| query.relative_time_range.from).max();
    let range = Range {
        from: to - i64::from(longest.unwrap_or(0)) * 1000,
        to,
    };
    let mut queries: Vec<Value> = rule.data.iter().map(|query| query.request(to)).collect();
    // A recovery threshold needs to know which series fire already.
    let holds = |query: &&mut Value| query["conditions"][0]["unloadEvaluator"].is_object();
    let mut held: Vec<&mut Value> = queries.iter_mut().filter(holds).collect();
    if !held.is_empty() {
        let firing: Result<Vec<sqlx::types::Json<Labels>>, _> = sqlx::query_scalar(
            "SELECT labels FROM alert_instance
             WHERE org_id = $1 AND rule_uid = $2 AND state->>'state' <> 'Normal'",
        )
        .bind(org_id)
        .bind(&rule.uid)
        .fetch_all(pool)
        .await;
        let firing = match firing {
            Ok(firing) => json!(firing.into_iter().map(|labels| labels.0).collect::<Vec<_>>()),
            Err(error) => return (Err(error.to_string()), BTreeMap::new()),
        };
        for query in &mut held {
            query["loadedDimensions"] = firing.clone();
        }
    }
    let results = tokio::time::timeout(timeout, run_queries(pool, org_id, queries, range))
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
    let seen = match results.remove(rule.result()) {
        Some(Ok(frames))
            if rule.record.is_none()
                && frames.iter().any(|frame| {
                    !frame.instant_vector && frame.fields.iter().any(|field| matches!(field.values, Values::Time(_)))
                }) =>
        {
            Err(format!(
                "invalid format of evaluation results for the alert definition {}: looks like time series data, only reduced data can be alerted on.",
                rule.result()
            ))
        }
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
pub(super) fn about(queries: &BTreeMap<String, Series>, labels: &Labels) -> BTreeMap<String, Value> {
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

/// The instances one evaluation gives a rule that has none yet, as a preview shows them.
pub(super) fn fresh(seen: &Seen, policy: &Policy, now: i64) -> impl Iterator<Item = (Labels, State, Option<f64>)> {
    let instances = advance(&BTreeMap::new(), seen, policy, now);
    instances
        .into_iter()
        .map(|(labels, one)| (labels, one.state, one.value))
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
        if instance.missed >= policy.missing_limit {
            instance.state = instance.state.next(Outcome::Clear, policy, now);
        }
        instance.missed < policy.missing_limit || instance.state != State::Normal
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

/// Steps of one backtest, each runs every query of the rule.
const BACKTEST_STEPS: i64 = 100;
/// The longest one backtest may take altogether.
const BACKTEST_TIME: Duration = Duration::from_secs(60);
/// Backtests that run at once on this server, so they cannot take all database connections.
static BACKTESTS: Semaphore = Semaphore::const_new(2);

/// When an alert would have changed, its labels, the states before and after, and what each query
/// said about it then.
pub type Change = (
    DateTime<Utc>,
    Labels,
    &'static str,
    &'static str,
    BTreeMap<String, Value>,
);

/// Runs the rule over past times as if it had been evaluated then, without storing anything. The
/// error is that of the last step that failed, or says why the test stopped early.
pub async fn backtest(
    pool: &PgPool,
    org_id: i64,
    rule: &Rule,
    to: DateTime<Utc>,
    range_secs: i64,
    every_secs: i64,
) -> (Vec<Change>, String) {
    let Ok(_slot) = BACKTESTS.try_acquire() else {
        return (Vec::new(), "Other tests are running, try again in a minute".to_owned());
    };
    let started = std::time::Instant::now();
    let step = every_secs.max(range_secs / BACKTEST_STEPS).max(1);
    let policy = rule.policy();
    let mut known = BTreeMap::new();
    let (mut found, mut error) = (Vec::new(), String::new());
    let mut at = to - chrono::Duration::seconds(range_secs);
    while at <= to {
        let left = BACKTEST_TIME.saturating_sub(started.elapsed());
        if left.is_zero() {
            let until = at.format("%Y-%m-%d %H:%M");
            error = format!("The test took too long and stopped at {until} UTC");
            break;
        }
        let (seen, queries) = observe(pool, org_id, rule, at, TIMEOUT.min(left)).await;
        let next = advance(&known, &seen, &policy, at.timestamp());
        for (labels, before, after) in changes(&known, &next) {
            let values = about(&queries, labels);
            found.push((at, labels.clone(), before.name(), after.state.name(), values));
        }
        if let Err(problem) = seen {
            error = problem;
        }
        known = next;
        at += chrono::Duration::seconds(step);
    }
    (found, error)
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
    keep_history: bool,
    urgent: bool,
) -> Result<Vec<Value>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Holds off an edit or delete of the rule until its state is written.
    let rule: Option<i32> = sqlx::query_scalar("SELECT 1 FROM alert_rule WHERE org_id = $1 AND uid = $2 FOR SHARE")
        .bind(due.org_id)
        .bind(&due.uid)
        .fetch_optional(&mut *tx)
        .await?;
    if rule.is_none() {
        return Ok(Vec::new());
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
    let policy = Policy {
        urgent,
        ..due.spec.policy()
    };
    let next = advance(&known, seen, &policy, now.timestamp());

    let mut history: Vec<Value> = changes(&known, &next)
        .map(|(labels, before, after)| {
            json!({
                "labels": labels, "previous": before.name(), "current": after.state.name(),
                "value": after.value, "reason": after.reason
            })
        })
        .collect();
    if !keep_history {
        history.clear();
    }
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
    .bind(Value::from(history.clone()))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(history)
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
        missing_limit: 2,
        no_data: Reading::Keep,
        failed: Reading::Breached,
        urgent: false,
    };

    fn host(name: &str) -> Labels {
        Labels::from([("host".into(), name.into())])
    }

    fn seen(pairs: &[(&str, f64)]) -> Seen {
        Ok(pairs.iter().map(|(name, value)| (host(name), Some(*value))).collect())
    }

    #[sqlx::test]
    async fn alert_state_metrics_are_written_to_prometheus(pool: PgPool) {
        use std::sync::{Arc, Mutex};
        let written = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let log = written.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            log.lock().unwrap().push((uri.to_string(), body.to_vec()));
            async { axum::http::StatusCode::NO_CONTENT }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                ADMIN,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let source = call(
            &pool,
            "POST",
            "/api/datasources",
            ADMIN,
            Some(json!({"name":"Prom", "type":"prometheus", "access":"proxy", "url":url})),
        )
        .await
        .1;
        let uid = source["datasource"]["uid"].as_str().unwrap();
        for (key, value) in [
            ("unified_alerting.state_history.backend", "prometheus"),
            ("unified_alerting.state_history.prometheus_target_datasource_uid", uid),
        ] {
            sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = excluded.value")
                .bind(key).bind(value).execute(&pool).await.unwrap();
        }
        let testdata = call(
            &pool,
            "POST",
            "/api/datasources",
            ADMIN,
            Some(json!({"name":"Test", "type":"testdata", "access":"proxy"})),
        )
        .await
        .1;
        let query_uid = testdata["datasource"]["uid"].as_str().unwrap();
        let rule = json!({"uid":"load", "folderUID":"infra", "ruleGroup":"cpu", "title":"Load", "condition":"B", "for":"0s", "labels":{"team":"ops"}, "data":[{"refId":"A", "datasourceUid":query_uid, "relativeTimeRange":{"from":600,"to":0}, "model":{"scenarioId":"csv_metric_values", "stringInput":"1"}}, {"refId":"B", "datasourceUid":"__expr__", "model":{"type":"reduce", "expression":"A", "reducer":"last"}}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", ADMIN, Some(rule))
                .await
                .0,
            201
        );
        tick(&pool, "2026-12-24T07:00:00Z".parse().unwrap()).await.unwrap();
        let found = written.lock().unwrap();
        assert_eq!((found.len(), found[0].0.as_str()), (1, "/api/v1/write"));
        let text = String::from_utf8_lossy(&found[0].1);
        for part in [
            "GRAFANA_ALERTS",
            "grafana_rule_uid",
            "load",
            "alertstate",
            "firing",
            "team",
            "ops",
        ] {
            assert!(text.contains(part), "missing {part}");
        }
    }

    #[sqlx::test]
    async fn a_recording_rule_stores_its_result_as_a_metric(pool: PgPool) {
        use std::sync::{Arc, Mutex};
        let written = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let log = written.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            log.lock().unwrap().push((uri.to_string(), body.to_vec()));
            async { axum::http::StatusCode::NO_CONTENT }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let mut uids = Vec::new();
        for source in [
            json!({ "name": "Test", "type": "testdata", "access": "proxy" }),
            json!({ "name": "Prom", "type": "prometheus", "access": "proxy", "url": url }),
        ] {
            let made = call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
            uids.push(made["datasource"]["uid"].as_str().unwrap().to_owned());
        }
        let rule = |metric: &str, target: &str| {
            json!({
                "uid": "load", "folderUID": "infra", "ruleGroup": "cpu", "title": "Load", "labels": { "team": "ops" },
                "data": [
                    { "refId": "A", "datasourceUid": uids[0], "relativeTimeRange": { "from": 600, "to": 0 },
                      "model": { "scenarioId": "csv_metric_values", "stringInput": "1,5" } },
                    { "refId": "B", "datasourceUid": "__expr__",
                      "model": { "type": "reduce", "expression": "A", "reducer": "last" } },
                ],
                "record": { "metric": metric, "from": "B", "target_datasource_uid": target }
            })
        };
        let rules = "/api/v1/provisioning/alert-rules";
        let bad = rule("5 minutes", &uids[1]);
        assert_eq!(call(&pool, "POST", rules, ADMIN, Some(bad)).await.0, 400);
        let good = rule("load:last", &uids[1]);
        assert_eq!(call(&pool, "POST", rules, ADMIN, Some(good)).await.0, 201);
        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        tick(&pool, start).await.unwrap();
        let found = written.lock().unwrap().clone();
        assert_eq!((found.len(), found[0].0.as_str()), (1, "/api/v1/write"));
        let text = String::from_utf8_lossy(&found[0].1).into_owned();
        for part in ["__name__", "load:last", "team", "ops"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(found[0].1.windows(8).any(|bytes| bytes == 5.0_f64.to_le_bytes()));

        let state = "/api/prometheus/grafana/api/v1/rules";
        let first = async || call(&pool, "GET", state, ADMIN, None).await.1["data"]["groups"][0]["rules"][0].clone();
        let shown = first().await;
        assert_eq!((&shown["type"], &shown["health"]), (&json!("recording"), &json!("ok")));
        assert_eq!((&shown["state"], &shown["alerts"]), (&Value::Null, &json!([])));

        let astray = rule("load:last", "nowhere");
        assert_eq!(call(&pool, "PUT", RULE, ADMIN, Some(astray)).await.0, 200);
        tick(&pool, start + chrono::Duration::seconds(60)).await.unwrap();
        let shown = first().await;
        assert_eq!(shown["health"], "error");
        assert_eq!(shown["lastError"], "The target data source does not exist");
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

    #[sqlx::test]
    async fn unreduced_time_series_condition_is_an_evaluation_error(pool: PgPool) {
        let source = call(
            &pool,
            "POST",
            "/api/datasources",
            ADMIN,
            Some(json!({"name":"Test", "type":"testdata", "access":"proxy"})),
        )
        .await
        .1;
        let uid = source["datasource"]["uid"].as_str().unwrap();
        let mut rule: Rule = serde_json::from_value(json!({
            "uid":"direct", "folderUID":"infra", "ruleGroup":"g", "title":"Direct", "condition":"A",
            "data":[{"refId":"A", "datasourceUid":uid, "relativeTimeRange":{"from":600,"to":0},
                "model":{"scenarioId":"csv_metric_values", "stringInput":"1,5"}}]
        }))
        .unwrap();
        let (seen, _) = observe(&pool, 1, &rule, Utc::now(), TIMEOUT).await;
        assert!(seen.unwrap_err().contains("looks like time series data"));
        let expression = |kind: &str, input: &str| {
            json!({"refId":"B", "datasourceUid":"__expr__", "model": {
            "type":kind, "expression":input, "reducer":"last", "conditions":[{"evaluator":{"type":"gt", "params":[1]}}]}})
        };
        rule.data
            .push(serde_json::from_value(expression("threshold", "A")).unwrap());
        rule.condition = "B".into();
        let (seen, _) = observe(&pool, 1, &rule, Utc::now(), TIMEOUT).await;
        assert!(seen.unwrap_err().contains("looks like time series data"));
        rule.data[1] = serde_json::from_value(expression("reduce", "A")).unwrap();
        let (seen, _) = observe(&pool, 1, &rule, Utc::now(), TIMEOUT).await;
        assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(5.0)]);
    }

    #[sqlx::test]
    async fn instant_vectors_are_numbers_for_alert_conditions(pool: PgPool) {
        let app = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
            if uri.query().is_some_and(|query| query.contains("scalar")) {
                return axum::Json(json!({"status":"success", "data":{"resultType":"scalar", "result":[1,"5"]}}));
            }
            let kind = if uri.path().ends_with("query_range") {
                "matrix"
            } else {
                "vector"
            };
            let sample = if kind == "vector" {
                json!({"metric":{"host":"a"}, "value":[1,"5"]})
            } else {
                json!({"metric":{"host":"a"}, "values":[[1,"5"],[2,"6"]]})
            };
            axum::Json(json!({"status":"success", "data":{"resultType":kind,"result":[sample]}}))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = call(
            &pool,
            "POST",
            "/api/datasources",
            ADMIN,
            Some(json!({"uid":"prom", "name":"Prom", "type":"prometheus", "url":url, "jsonData":{"httpMode":"GET"}})),
        )
        .await;
        assert_eq!(source.0, 200);
        let query = |instant: bool| {
            json!({"refId":"A", "datasourceUid":"prom", "relativeTimeRange":{"from":600,"to":0},
            "model":{"expr":"up", "instant":instant, "range":!instant}})
        };
        let threshold = json!({"refId":"B", "datasourceUid":"__expr__", "model":{"type":"threshold", "expression":"A", "conditions":[{"evaluator":{"type":"gt", "params":[1]}}]}});
        let math = json!({"refId":"B", "datasourceUid":"__expr__", "model":{"type":"math", "expression":"$A > 1"}});
        let imported = json!({"refId":"B", "datasourceUid":"__expr__", "model":{"type":"math", "expression":"is_number($A) || is_nan($A) || is_inf($A) || is_null($A)"}});
        let rule = |a: Value, b: Option<Value>| {
            let mut data = vec![a];
            if let Some(b) = b {
                data.push(b);
            }
            serde_json::from_value::<Rule>(
                json!({"title":"test", "condition": if data.len() == 1 {"A"} else {"B"}, "data":data}),
            )
            .unwrap()
        };
        for expression in [threshold.clone(), math, imported] {
            let (seen, _) = observe(&pool, 1, &rule(query(true), Some(expression)), Utc::now(), TIMEOUT).await;
            assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(1.0)]);
        }
        let (seen, _) = observe(&pool, 1, &rule(query(true), None), Utc::now(), TIMEOUT).await;
        assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(5.0)]);
        let mut scalar = query(true);
        scalar["model"]["expr"] = json!("scalar(up)");
        for (condition, expected) in [(None, 5.0), (Some(threshold.clone()), 1.0)] {
            let (seen, _) = observe(&pool, 1, &rule(scalar.clone(), condition), Utc::now(), TIMEOUT).await;
            assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(expected)]);
        }
        for (a, b) in [(query(false), None), (query(false), Some(threshold.clone()))] {
            let (seen, _) = observe(&pool, 1, &rule(a, b), Utc::now(), TIMEOUT).await;
            assert!(seen.unwrap_err().contains("looks like time series data"));
        }
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/datasources",
                ADMIN,
                Some(json!({"uid":"loki", "name":"Loki", "type":"loki", "url":url}))
            )
            .await
            .0,
            200
        );
        let loki = json!({"refId":"A", "datasourceUid":"loki", "relativeTimeRange":{"from":600,"to":0},
            "model":{"expr":"rate({job=\"test\"}[1m])", "queryType":"instant"}});
        for expression in [
            threshold,
            json!({"refId":"B", "datasourceUid":"__expr__", "model":{"type":"math", "expression":"$A > 1"}}),
        ] {
            let (seen, _) = observe(&pool, 1, &rule(loki.clone(), Some(expression)), Utc::now(), TIMEOUT).await;
            assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(1.0)]);
        }
        let backup: Rule = serde_json::from_value(json!({"title":"Backup failed", "condition":"C", "data":[loki,
            {"refId":"C", "datasourceUid":"__expr__", "model":{"type":"threshold", "expression":"A", "conditions":[{"evaluator":{"type":"gt", "params":[0]}}]}}]})).unwrap();
        let (seen, _) = observe(&pool, 1, &backup, Utc::now(), TIMEOUT).await;
        assert_eq!(seen.unwrap().values().copied().collect::<Vec<_>>(), [Some(1.0)]);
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
        let at_once = Policy {
            missing_limit: 1,
            ..POLICY
        };
        assert!(!advance(&firing, &seen(&[("b", 0.0)]), &at_once, 20).contains_key(&host("a")));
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

    #[sqlx::test]
    async fn a_firing_series_recovers_only_past_the_recovery_threshold(pool: PgPool) {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let source = json!({ "name": "Test", "uid": "test", "type": "testdata" });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await;
        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        let mut method = "POST";
        let mut path = "/api/v1/provisioning/alert-rules";
        for (minute, value, expected) in [
            (0, "85", "Normal"),
            (1, "95", "Firing"),
            (2, "85", "Firing"),
            (3, "75", "Normal"),
            (4, "85", "Normal"),
        ] {
            let rule = json!({
                "uid": "load", "folderUID": "infra", "ruleGroup": "cpu", "title": "Load", "condition": "C",
                "data": [
                    { "refId": "A", "datasourceUid": "test", "relativeTimeRange": { "from": 600, "to": 0 },
                      "model": { "scenarioId": "csv_metric_values", "stringInput": value } },
                    { "refId": "B", "datasourceUid": "__expr__",
                      "model": { "type": "reduce", "expression": "A", "reducer": "last" } },
                    { "refId": "C", "datasourceUid": "__expr__", "model": { "type": "threshold", "expression": "B",
                        "conditions": [{ "evaluator": { "type": "gt", "params": [90] },
                            "unloadEvaluator": { "type": "lt", "params": [80] } }] } },
                ],
                "noDataState": "OK", "execErrState": "Error", "for": "0"
            });
            let (status, body) = call(&pool, method, path, ADMIN, Some(rule)).await;
            assert!(matches!(status, 200 | 201), "{status} {body}");
            (method, path) = ("PUT", RULE);
            tick(&pool, start + chrono::Duration::minutes(minute)).await.unwrap();
            let found: String = sqlx::query_scalar("SELECT state->>'state' FROM alert_instance")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(found, expected, "minute {minute}, value {value}");
        }
    }

    #[sqlx::test]
    async fn a_rule_alerts_on_a_tempo_metrics_query(pool: PgPool) {
        let app = axum::Router::new().fallback(|| async {
            axum::Json(json!({ "series": [{ "samples": [{ "timestampMs": "1798095600000", "value": 5 }] }] }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let source = json!({ "name": "Traces", "uid": "traces", "type": "tempo", "url": url });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await;
        let rule = json!({
            "uid": "load", "folderUID": "infra", "ruleGroup": "cpu", "title": "Load", "condition": "C",
            "data": [
                { "refId": "A", "datasourceUid": "traces", "relativeTimeRange": { "from": 600, "to": 0 },
                  "model": { "queryType": "traceql", "query": "{} | rate()" } },
                { "refId": "B", "datasourceUid": "__expr__",
                  "model": { "type": "reduce", "expression": "A", "reducer": "last" } },
                { "refId": "C", "datasourceUid": "__expr__", "model": { "type": "threshold", "expression": "B",
                    "conditions": [{ "evaluator": { "type": "gt", "params": [1] } }] } },
            ],
            "noDataState": "OK", "execErrState": "Error", "for": "0"
        });
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", rules, ADMIN, Some(rule)).await.0, 201);
        tick(&pool, "2026-12-24T07:00:00Z".parse().unwrap()).await.unwrap();
        let found: String = sqlx::query_scalar("SELECT state->>'state' FROM alert_instance")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(found, "Firing");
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
    async fn an_imported_group_runs_its_rules_in_order(pool: PgPool) {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let app = axum::Router::new().fallback(move |body: String| {
            let log = log.clone();
            async move {
                let first = body.contains("first");
                // Slow, so that the second rule would overtake it if both ran at once.
                if first {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                log.lock()
                    .unwrap()
                    .push(if first { "first" } else { "second" }.to_owned());
                axum::Json(json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        rule_on(&pool, &url).await;
        sqlx::query(
            "INSERT INTO alert_rule (org_id, uid, folder_uid, rule_group, title, is_paused, spec, interval_seconds,
                 position, prometheus)
             SELECT org_id, 'second', folder_uid, rule_group, 'second', is_paused,
                 replace(spec::text, '\"up\"', '\"second\"')::jsonb, interval_seconds, position + 1, '{}'
             FROM alert_rule",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE alert_rule SET prometheus = '{}', spec = replace(spec::text, '\"up\"', '\"first\"')::jsonb
             WHERE uid <> 'second'",
        )
        .execute(&pool)
        .await
        .unwrap();
        tick(&pool, "2026-12-24T07:00:00Z".parse().unwrap()).await.unwrap();
        assert_eq!(*asked.lock().unwrap(), ["first", "second"]);
    }

    #[test]
    fn groups_start_at_their_own_moment_within_a_tick() {
        let tick = Duration::from_secs(10);
        assert_eq!(jitter(1, "a", tick), jitter(1, "a", tick));
        assert_ne!(jitter(1, "a", tick), jitter(1, "b", tick));
        assert!(jitter(1, "a", tick) < tick);
        assert_eq!(jitter(1, "a", Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn retry_pauses_vary_within_the_factor() {
        let second = Duration::from_secs(1);
        assert_eq!(jittered(second, 0.5, 0.0), Duration::from_millis(500));
        assert_eq!(jittered(second, 0.5, 1.0), Duration::from_millis(1500));
        assert_eq!(jittered(second, 0.0, 0.9), second);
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

    #[sqlx::test]
    async fn a_hanging_source_holds_up_only_its_own_rule(pool: PgPool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let never = axum::Router::new().fallback(std::future::pending::<()>);
        tokio::spawn(async move { axum::serve(listener, never).await.unwrap() });
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let mut uids = Vec::new();
        for source in [
            json!({ "name": "Test", "type": "testdata", "access": "proxy" }),
            json!({ "name": "Slow", "type": "prometheus", "access": "proxy", "url": url }),
        ] {
            let created = call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
            uids.push(created["datasource"]["uid"].as_str().unwrap().to_owned());
        }
        for (title, source) in [("fast", &uids[0]), ("slow", &uids[1])] {
            let rule = json!({ "title": title, "folderUID": "infra", "ruleGroup": "g", "condition": "B",
                "for": "0", "noDataState": "OK", "execErrState": "Error", "data": [{ "refId": "A",
                    "datasourceUid": source, "relativeTimeRange": { "from": 60, "to": 0 },
                    "model": { "expr": "up", "scenarioId": "csv_metric_values", "stringInput": "5" } },
                    { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }] });
            let path = "/api/v1/provisioning/alert-rules";
            assert_eq!(call(&pool, "POST", path, ADMIN, Some(rule)).await.0, 201);
        }

        let start_at: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        let mut runs = Runs::new(AT_ONCE);
        start(&pool, start_at, &mut runs).await.unwrap();
        assert_eq!(runs.tasks.len(), 2);
        runs.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(state(&pool).await, [("Firing".to_owned(), String::new())]);
        // A minute later both are due, but the hanging one is still running.
        let later = start_at + chrono::Duration::seconds(60);
        start(&pool, later, &mut runs).await.unwrap();
        assert_eq!(runs.tasks.len(), 2, "one hanging and one new");
        runs.tasks.join_next().await.unwrap().unwrap();
        let evaluated: Vec<(String, DateTime<Utc>)> =
            sqlx::query_as("SELECT title, evaluated_at FROM alert_rule ORDER BY title")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(evaluated, [("fast".to_owned(), later), ("slow".to_owned(), start_at)]);
    }

    #[sqlx::test]
    async fn a_failed_evaluation_is_tried_up_to_max_attempts(pool: PgPool) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        // The first two requests fail, so only a third attempt succeeds.
        let app = axum::Router::new().fallback(move || {
            let failing = count.fetch_add(1, Ordering::SeqCst) < 2;
            async move {
                let status = if failing { 503 } else { 200 };
                let body = json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } });
                (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        rule_on(&pool, &url).await;
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ('unified_alerting.max_attempts', '1')")
            .execute(&pool)
            .await
            .unwrap();
        let error = async || {
            sqlx::query_scalar::<_, String>("SELECT error FROM alert_rule")
                .fetch_one(&pool)
                .await
                .unwrap()
        };

        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        tick(&pool, start).await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(!error().await.is_empty());

        sqlx::query("UPDATE server_setting SET value = '3' WHERE key = 'unified_alerting.max_attempts'")
            .execute(&pool)
            .await
            .unwrap();
        asked.store(0, Ordering::SeqCst);
        tick(&pool, start + chrono::Duration::seconds(60)).await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert_eq!(error().await, "");
    }

    async fn claims(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM alert_rule WHERE running_until IS NOT NULL")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// One rule on a data source that never answers.
    async fn hanging(pool: &PgPool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let never = axum::Router::new().fallback(std::future::pending::<()>);
        tokio::spawn(async move { axum::serve(listener, never).await.unwrap() });
        rule_on(pool, &url).await;
    }

    /// One rule on the Prometheus source at `url`.
    async fn rule_on(pool: &PgPool, url: &str) {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let source = json!({ "name": "Slow", "type": "prometheus", "access": "proxy", "url": url });
        let source = call(pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
        let rule = json!({ "title": "slow", "folderUID": "infra", "ruleGroup": "g", "condition": "A",
            "for": "0", "noDataState": "OK", "execErrState": "Error", "data": [{ "refId": "A",
                "datasourceUid": source["datasource"]["uid"], "relativeTimeRange": { "from": 60, "to": 0 },
                "model": { "expr": "up" } }] });
        let path = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(pool, "POST", path, ADMIN, Some(rule)).await.0, 201);
    }

    #[sqlx::test]
    async fn a_rule_without_a_slot_or_a_stored_result_is_given_back(pool: PgPool) {
        hanging(&pool).await;
        let mut runs = Runs::new(0);
        start(&pool, Utc::now(), &mut runs).await.unwrap();
        assert_eq!(claims(&pool).await, 1);
        runs.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(claims(&pool).await, 0);

        // Writing the result fails.
        sqlx::query("ALTER TABLE alert_instance RENAME COLUMN labels TO gone")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE alert_rule SET evaluated_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE data_source SET url = 'http://127.0.0.1:1'")
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool, Utc::now()).await.unwrap();
        assert_eq!(claims(&pool).await, 0);
    }

    #[sqlx::test]
    async fn the_claims_of_a_server_that_died_are_taken_over_at_once(pool: PgPool) {
        hanging(&pool).await;
        let mut first = Runs::new(AT_ONCE);
        let now = Utc::now();
        start(&pool, now, &mut first).await.unwrap();
        // Due again, but its server lives and the claim holds.
        let later = now + chrono::Duration::seconds(90);
        let mut second = Runs::new(AT_ONCE);
        start(&pool, later, &mut second).await.unwrap();
        assert!(second.tasks.is_empty());
        // The connection that holds the lock goes, as when the process is killed.
        let (connection, _) = first.lock.take().unwrap();
        connection.close().await.unwrap();
        // The database drops the lock a moment after the connection.
        for _ in 0..100 {
            start(&pool, later, &mut second).await.unwrap();
            if !second.tasks.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(second.tasks.len(), 1);
    }

    #[sqlx::test]
    async fn a_server_that_stops_gives_back_its_claims(pool: PgPool) {
        hanging(&pool).await;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(run(pool.clone(), Arc::default(), async {
            let _ = stopped.await;
        }));
        while claims(&pool).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(claims(&pool).await, 0);
    }

    async fn single_node(pool: &PgPool) {
        for (key, value) in [
            ("unified_alerting.ha_single_node_evaluation", "true"),
            ("unified_alerting.max_attempts", "1"),
        ] {
            sqlx::query("INSERT INTO server_setting VALUES ($1, $2)")
                .bind(key)
                .bind(value)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn finish(runs: &mut Runs) {
        while runs.tasks.join_next().await.is_some() {}
    }

    #[sqlx::test]
    async fn in_single_node_mode_only_one_server_evaluates(pool: PgPool) {
        rule_on(&pool, "http://127.0.0.1:1").await;
        single_node(&pool).await;
        let (mut first, mut second) = (Runs::new(AT_ONCE), Runs::new(AT_ONCE));
        let now = Utc::now();
        start(&pool, now, &mut first).await.unwrap();
        assert_eq!(first.tasks.len(), 1);
        finish(&mut first).await;
        // Due again and unclaimed, still not for the second server.
        start(&pool, now + chrono::Duration::seconds(90), &mut second)
            .await
            .unwrap();
        assert!(second.tasks.is_empty());
    }

    /// The alerts a notifier of this server sends at `now`.
    async fn sent(pool: &PgPool, leader: &Leader, now: DateTime<Utc>) -> usize {
        let count = std::sync::atomic::AtomicUsize::new(0);
        super::super::notifier::tick_as(pool, now, leader, &|_, _, _| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        })
        .await
        .unwrap();
        count.into_inner()
    }

    #[sqlx::test]
    async fn the_next_server_takes_over_and_the_old_leader_keeps_quiet(pool: PgPool) {
        rule_on(&pool, "http://127.0.0.1:1").await;
        single_node(&pool).await;
        let contact = json!({ "uid": "hook", "name": "hook", "type": "webhook",
            "settings": { "url": "http://127.0.0.1:1" } });
        let path = "/api/v1/provisioning/contact-points";
        assert_eq!(call(&pool, "POST", path, ADMIN, Some(contact)).await.0, 202);
        let tree = json!({ "receiver": "hook", "group_wait": "0s" });
        let path = "/api/v1/provisioning/policies";
        assert_eq!(call(&pool, "PUT", path, ADMIN, Some(tree)).await.0, 202);
        let (mut first, mut second) = (Runs::new(AT_ONCE), Runs::new(AT_ONCE));
        let now = Utc::now();
        start(&pool, now, &mut first).await.unwrap();
        finish(&mut first).await;
        let later = now + chrono::Duration::seconds(90);
        // The alert is due for a message, which only the leader sends.
        assert_eq!(sent(&pool, &second.leader, later).await, 0);
        first.leader.disconnect().await;
        // The database drops the lock a moment after the connection.
        for _ in 0..100 {
            if second.leader.term(&pool).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(first.leader.term(&pool).await, None);
        start(&pool, later, &mut first).await.unwrap();
        assert!(first.tasks.is_empty());
        assert_eq!(sent(&pool, &first.leader, later).await, 0);
        start(&pool, later, &mut second).await.unwrap();
        assert_eq!(second.tasks.len(), 1);
        finish(&mut second).await;
        assert_eq!(sent(&pool, &second.leader, later).await, 1);
    }

    #[sqlx::test]
    async fn an_evaluation_that_outlives_the_leadership_stores_nothing(pool: PgPool) {
        // A source that answers only once it is told to.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (asked, answer) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let gate = (asked.clone(), answer.clone());
        let source = axum::Router::new().fallback(move || async move {
            gate.0.notify_one();
            gate.1.notified().await;
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        });
        tokio::spawn(async move { axum::serve(listener, source).await.unwrap() });
        rule_on(&pool, &url).await;
        single_node(&pool).await;
        let mut first = Runs::new(AT_ONCE);
        start(&pool, Utc::now(), &mut first).await.unwrap();
        asked.notified().await;
        first.leader.disconnect().await;
        let second = Leader::default();
        for _ in 0..100 {
            if second.term(&pool).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        answer.notify_one();
        finish(&mut first).await;
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_instance")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
        // The claim is given back, the new leader does not wait for it.
        assert_eq!(claims(&pool).await, 0);
    }
}
