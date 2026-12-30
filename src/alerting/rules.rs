//! Alert rules: create, read, change and delete, always inside the caller's org.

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
    policies as notify, requirements,
    routing::{Labels, Route},
    settings::Settings,
    state::{Policy, Reading},
    templates,
};
use crate::{AppState, access, dashboards::permissions, error::Error, session::Session};

const MAX_TITLE_CHARS: usize = 190;
const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "Alert rule not found");
const TITLE_TAKEN: Error = Error::new(
    StatusCode::BAD_REQUEST,
    "The folder already has a rule with this title or uid",
);

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/provisioning/alert-rules", get(list).post(create))
        .route(
            "/api/v1/provisioning/alert-rules/{uid}",
            get(read).put(update).delete(remove),
        )
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub enum OnNoData {
    Alerting,
    #[default]
    NoData,
    #[serde(rename = "OK")]
    Ok,
    KeepLast,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub enum OnError {
    Alerting,
    #[default]
    Error,
    #[serde(rename = "OK")]
    Ok,
    KeepLast,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    pub ref_id: String,
    #[serde(default)]
    pub query_type: String,
    #[serde(default)]
    pub datasource_uid: String,
    #[serde(default)]
    pub relative_time_range: TimeRange,
    #[serde(default)]
    pub model: Value,
}

impl Query {
    /// The query API form of this query, with its window before `now` in milliseconds.
    pub fn request(&self, now: i64) -> Value {
        let mut request = match &self.model {
            Value::Object(model) => Value::Object(model.clone()),
            _ => json!({}),
        };
        let before = |seconds: u32| (now - i64::from(seconds) * 1000).to_string();
        request["refId"] = json!(self.ref_id);
        request["datasource"] = json!({ "uid": self.datasource_uid });
        request["timeRange"] =
            json!({ "from": before(self.relative_time_range.from), "to": before(self.relative_time_range.to) });
        if !self.query_type.is_empty() {
            request["queryType"] = json!(self.query_type);
        }
        request
    }
}

/// Seconds before the evaluation time.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct TimeRange {
    pub from: u32,
    pub to: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    #[serde(default)]
    pub uid: String,
    #[serde(default, rename = "orgID")]
    pub org_id: i64,
    #[serde(default, rename = "folderUID")]
    pub folder_uid: String,
    #[serde(default)]
    pub rule_group: String,
    pub title: String,
    #[serde(default)]
    pub condition: String,
    pub data: Vec<Query>,
    #[serde(default)]
    pub no_data_state: OnNoData,
    #[serde(default)]
    pub exec_err_state: OnError,
    #[serde(default, rename = "for")]
    pub pending: String,
    #[serde(default, rename = "keep_firing_for", alias = "keepFiringFor")]
    pub keep_firing: String,
    /// Evaluations in a row a series may be missing before its alert resolves, 2 when not set.
    #[serde(
        default,
        alias = "missing_series_evals_to_resolve",
        skip_serializing_if = "Option::is_none"
    )]
    pub missing_series_evals_to_resolve: Option<i32>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    #[serde(default)]
    pub is_paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// A contact point of the rule's own, used instead of the policies.
    #[serde(default, rename = "notification_settings", skip_serializing_if = "Option::is_none")]
    pub notification_settings: Option<notify::Policy>,
    /// Makes this a recording rule: its result is stored as a metric instead of raising alerts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Record>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Record {
    pub metric: String,
    /// The query whose result is stored.
    pub from: String,
    /// Empty means the one named by the setting `recording_rules.default_datasource_uid`.
    #[serde(default, alias = "targetDatasourceUid")]
    pub target_datasource_uid: String,
}

/// What Prometheus accepts as a metric name.
fn is_metric(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == ':';
    !name.is_empty() && name.chars().all(plain) && !name.starts_with(|c: char| c.is_ascii_digit())
}

impl Rule {
    /// The query that decides, or is recorded.
    pub fn result(&self) -> &str {
        self.record.as_ref().map_or(&self.condition, |record| &record.from)
    }

    pub fn policy(&self) -> Policy {
        Policy {
            pending_secs: seconds(&self.pending).unwrap_or(0),
            keep_firing_secs: seconds(&self.keep_firing).unwrap_or(0),
            missing_limit: self.missing_series_evals_to_resolve.unwrap_or(2),
            no_data: match self.no_data_state {
                OnNoData::Alerting | OnNoData::NoData => Reading::Breached,
                OnNoData::Ok => Reading::Clear,
                OnNoData::KeepLast => Reading::Keep,
            },
            failed: match self.exec_err_state {
                OnError::Alerting | OnError::Error => Reading::Breached,
                OnError::Ok => Reading::Clear,
                OnError::KeepLast => Reading::Keep,
            },
            urgent: false,
        }
    }

    fn check(&self) -> Result<(), Error> {
        let title = self.title.trim();
        let problem = if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            "Rule title must be 1 to 190 characters"
        } else if self.folder_uid.is_empty() || self.rule_group.is_empty() {
            "A rule needs a folder and a group"
        } else if !self.data.iter().any(|query| query.ref_id == self.result()) {
            "The condition, or what is recorded, must name one of the rule's queries"
        } else if seconds(&self.pending).is_none() || seconds(&self.keep_firing).is_none() {
            "Durations look like 30s, 5m or 1h30m"
        } else if self.missing_series_evals_to_resolve.is_some_and(|count| count < 1) {
            "missingSeriesEvalsToResolve must be 1 or more"
        } else if self.record.as_ref().is_some_and(|record| !is_metric(&record.metric)) {
            "A metric name has letters, digits, _ and :, and does not start with a digit"
        } else if self.notification_settings.as_ref().is_some_and(|own| {
            let unusable = match own.policy.is_empty() {
                true => own.compile().is_err(),
                false => !own.receiver.is_empty(),
            };
            !own.routes.is_empty() || unusable
        }) {
            "notification_settings needs a receiver or a policy tree, valid durations and no routes or matchers"
        } else {
            return Ok(());
        };
        Err(Error::new(StatusCode::BAD_REQUEST, problem))
    }

    /// Everything that can be wrong with a rule before it is written.
    pub async fn admit(&self, pool: &PgPool, org_id: i64) -> Result<(), Error> {
        self.check()?;
        // A recording rule raises no alert for anyone to read.
        if self.record.is_none() {
            let required = requirements::read(pool, org_id).await?;
            if let Some(problem) = requirements::missing(&required, &self.labels, &self.annotations) {
                return Err(Error::owned(StatusCode::BAD_REQUEST, problem));
            }
        }
        match &self.notification_settings {
            Some(own) => own.check_names(pool, org_id).await,
            None => Ok(()),
        }
    }

    /// The named policy tree, empty for the default one.
    pub fn tree(&self) -> &str {
        self.notification_settings.as_ref().map_or("", |own| &own.policy)
    }

    pub fn route(&self) -> Option<Route> {
        self.notification_settings.as_ref()?.compile().ok()
    }

    /// The labels and annotations of one alert. Labels are those of its series, then the rule's own,
    /// then its name and folder. `queries` is what each query said about it.
    pub fn texts(&self, folder: &str, series: &Labels, queries: &Value) -> (Labels, Labels) {
        let name = [
            // A rule may name its alerts, for imported rules that share a name and so not a title.
            (
                "alertname".to_owned(),
                self.labels
                    .get("alertname")
                    .map_or(self.title.trim(), String::as_str)
                    .to_owned(),
            ),
            ("grafana_folder".to_owned(), folder.to_owned()),
        ];
        // No title means the label is switched off, folders always have one.
        let name = name
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .collect::<Vec<_>>();
        let mut known = series.clone();
        known.extend(name.clone());
        let data = json!({ "Labels": known, "Values": queries, "Value": summary(queries) });
        let fill = |(name, text): (&String, &String)| {
            // A broken template must not stop an alert.
            let text = templates::render(text, &data).unwrap_or_else(|_| text.clone());
            (name.clone(), text)
        };
        let mut labels = series.clone();
        labels.extend(self.labels.iter().map(fill));
        labels.extend(name);
        (labels, self.annotations.iter().map(fill).collect())
    }
}

/// All query results in one line, which is what `$value` stands for in templates.
pub(super) fn summary(queries: &Value) -> String {
    let one = |(name, found): (&String, &Value)| {
        let labels = found["Labels"].as_object().into_iter().flatten();
        let labels: Vec<String> = labels
            .map(|(name, value)| format!("{name}={}", value.as_str().unwrap_or_default()))
            .collect();
        format!(
            "[ var='{name}' labels={{{}}} value={} ]",
            labels.join(", "),
            found["Value"]
        )
    };
    let all: Vec<String> = queries.as_object().into_iter().flatten().map(one).collect();
    all.join(", ")
}

/// `1h30m` to seconds. Empty and `0` mean none.
pub fn seconds(text: &str) -> Option<i64> {
    if text.is_empty() || text == "0" {
        return Some(0);
    }
    let (mut total, mut number) = (0_i64, String::new());
    for c in text.chars() {
        let unit = match c {
            '0'..='9' => {
                number.push(c);
                continue;
            }
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        total = total.checked_add(number.parse::<i64>().ok()?.checked_mul(unit)?)?;
        number.clear();
    }
    number.is_empty().then_some(total)
}

/// What a refused write means to the caller.
pub fn refused(error: sqlx::Error) -> Error {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => TITLE_TAKEN,
        sqlx::Error::Database(db) if db.constraint() == Some("alert_rule_quota") => {
            Error::new(StatusCode::FORBIDDEN, "The quota of alert rules is reached")
        }
        sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
            Error::new(StatusCode::BAD_REQUEST, "The rule's folder does not exist")
        }
        _ => error.into(),
    }
}

pub type Row = (String, sqlx::types::Json<Rule>);

pub fn from_row(org_id: i64, (uid, spec): Row) -> Rule {
    Rule { uid, org_id, ..spec.0 }
}

pub async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Rule>>, Error> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.uid, r.spec FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')
         ORDER BY r.folder_uid, r.rule_group, r.position, r.title",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(&pool)
    .await?;
    Ok(Json(rows.into_iter().map(|row| from_row(me.org_id, row)).collect()))
}

/// What is asked of the rules of a folder. A group is replaced by creating, writing and deleting.
#[derive(Clone, Copy)]
pub enum Verb {
    Read,
    Create,
    Write,
    Delete,
    Replace,
}

impl Verb {
    fn actions(self) -> &'static [&'static str] {
        match self {
            Self::Read => &["alert.rules:read"],
            Self::Create => &["alert.rules:create"],
            Self::Write => &["alert.rules:write"],
            Self::Delete => &["alert.rules:delete"],
            Self::Replace => &["alert.rules:create", "alert.rules:write", "alert.rules:delete"],
        }
    }
}

/// A rule follows the permissions of its folder: hidden with it, changed by those who may edit there.
async fn require(pool: &PgPool, me: &Session, uid: &str, verb: Verb) -> Result<(), Error> {
    let folder: Option<String> = sqlx::query_scalar("SELECT folder_uid FROM alert_rule WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?;
    match folder {
        Some(folder) => require_folder(pool, me, &folder, verb).await,
        None => Err(NOT_FOUND),
    }
    .map_err(|error| match error.status() {
        StatusCode::NOT_FOUND => NOT_FOUND,
        _ => error,
    })
}

/// The same for all rules of a folder. A custom role can give an action on a folder to someone the
/// folder itself does not let edit, and what the org took from a basic role is not theirs by it.
pub async fn require_folder(pool: &PgPool, me: &Session, uid: &str, verb: Verb) -> Result<(), Error> {
    let found: Option<(i32, bool)> = sqlx::query_as(
        "SELECT access_level(NULL, f.id, $3, $4),
             (SELECT bool_and(may_rules(f.id, $3, $4, a)) FROM unnest($5::text[]) a)
         FROM folder f WHERE f.org_id = $1 AND f.uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(verb.actions())
    .fetch_optional(pool)
    .await?;
    match found {
        Some((_, true)) => Ok(()),
        // Someone who cannot see the folder is not told it exists.
        Some((level, false)) if level > 0 => permissions::need(level, i32::MAX, "Folder not found"),
        _ => Err(Error::new(StatusCode::NOT_FOUND, "Folder not found")),
    }
}

pub async fn read(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Rule>, Error> {
    require(&pool, &me, &uid, Verb::Read).await?;
    let row: Option<Row> = sqlx::query_as("SELECT uid, spec FROM alert_rule WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .fetch_optional(&pool)
        .await?;
    Ok(Json(from_row(me.org_id, row.ok_or(NOT_FOUND)?)))
}

pub async fn require_sources(pool: &PgPool, me: &Session, rule: &Rule) -> Result<(), Error> {
    let read = rule.data.iter().map(|query| &query.datasource_uid);
    let written = rule.record.iter().map(|record| &record.target_datasource_uid);
    let sources: Vec<Value> = read.chain(written).map(|uid| json!({ "datasource": uid })).collect();
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &sources).await
}

/// `require_sources` for what the scheduler will run: it reads in full, so the account that saves
/// the rule may not be limited on a source the rule reads.
pub async fn require_savable(pool: &PgPool, me: &Session, rule: &Rule) -> Result<(), Error> {
    require_sources(pool, me, rule).await?;
    let read: Vec<&str> = rule.data.iter().map(|query| query.datasource_uid.as_str()).collect();
    crate::data::lbac::require_unlimited(pool, me, &read).await
}

pub async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(rule): Json<Rule>,
) -> Result<(StatusCode, Json<Rule>), Error> {
    rule.check()?;
    require_folder(&pool, &me, &rule.folder_uid, Verb::Create).await?;
    rule.admit(&pool, me.org_id).await?;
    require_savable(&pool, &me, &rule).await?;
    let mut tx = pool.begin().await?;
    let row: Row = sqlx::query_as(
        "INSERT INTO alert_rule
             (org_id, uid, folder_uid, rule_group, title, is_paused, spec, interval_seconds, position)
         SELECT $1, COALESCE(NULLIF($2, ''), gen_random_uuid()::text), $3, $4, $5, $6, $7,
             COALESCE(min(interval_seconds), GREATEST(60, $8)), COALESCE(max(position) + 1, 0)
         FROM alert_rule WHERE org_id = $1 AND folder_uid = $3 AND rule_group = $4
         RETURNING uid, spec",
    )
    .bind(me.org_id)
    .bind(&rule.uid)
    .bind(&rule.folder_uid)
    .bind(&rule.rule_group)
    .bind(rule.title.trim())
    .bind(rule.is_paused)
    .bind(sqlx::types::Json(&rule))
    .bind(i32::try_from(Settings::load(&pool).await?.min_interval()).unwrap_or(i32::MAX))
    .fetch_one(&mut *tx)
    .await
    .map_err(refused)?;
    tx.commit().await.map_err(refused)?;
    Ok((StatusCode::CREATED, Json(from_row(me.org_id, row))))
}

pub async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(rule): Json<Rule>,
) -> Result<Json<Rule>, Error> {
    let from: Option<String> = sqlx::query_scalar("SELECT folder_uid FROM alert_rule WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .fetch_optional(&pool)
        .await?;
    let moves = from.is_some_and(|from| from != rule.folder_uid);
    require(&pool, &me, &uid, if moves { Verb::Delete } else { Verb::Write }).await?;
    rule.check()?;
    let into = if moves { Verb::Create } else { Verb::Write };
    require_folder(&pool, &me, &rule.folder_uid, into).await?;
    rule.admit(&pool, me.org_id).await?;
    require_savable(&pool, &me, &rule).await?;
    let mut tx = pool.begin().await?;
    let row: Option<Row> = sqlx::query_as(
        "UPDATE alert_rule SET folder_uid = $3, rule_group = $4, title = $5, is_paused = $6, spec = $7,
             interval_seconds = COALESCE((SELECT min(g.interval_seconds) FROM alert_rule g
                 WHERE g.org_id = $1 AND g.folder_uid = $3 AND g.rule_group = $4 AND g.uid <> $2), interval_seconds),
             updated_at = now()
         WHERE org_id = $1 AND uid = $2 RETURNING uid, spec",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(&rule.folder_uid)
    .bind(&rule.rule_group)
    .bind(rule.title.trim())
    .bind(rule.is_paused)
    .bind(sqlx::types::Json(&rule))
    .fetch_optional(&mut *tx)
    .await
    .map_err(refused)?;
    tx.commit().await.map_err(refused)?;
    Ok(Json(from_row(me.org_id, row.ok_or(NOT_FOUND)?)))
}

/// Deleting a rule that is already gone succeeds, so a retry is safe.
pub async fn remove(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<StatusCode, Error> {
    match require(&pool, &me, &uid, Verb::Delete).await {
        Err(error) if error.status() == StatusCode::NOT_FOUND => return Ok(StatusCode::NO_CONTENT),
        allowed => allowed?,
    }
    sqlx::query("DELETE FROM alert_rule WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .execute(&pool)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const RULES: &str = "/api/v1/provisioning/alert-rules";
    const ADMIN: Option<&str> = Some("superadmin");

    fn rule(uid: &str, title: &str) -> Value {
        json!({
            "uid": uid, "folderUID": "infra", "ruleGroup": "disk", "title": title, "condition": "B",
            "data": [{ "refId": "A", "datasourceUid": "prom" }, { "refId": "B" }],
            "noDataState": "NoData", "execErrState": "Error", "for": "5m", "labels": { "team": "ops" }
        })
    }

    async fn folder(pool: &PgPool) {
        let body = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
    }

    #[sqlx::test]
    async fn a_rule_needs_a_folder_and_keeps_it_from_being_deleted(pool: PgPool) {
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("disk-full", "Disk full")))
                .await
                .0,
            404
        );
        folder(&pool).await;
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("disk-full", "Disk full")))
                .await
                .0,
            201
        );
        let path = format!("{RULES}/disk-full");
        for query in ["", "?forceDeleteDashboards=true"] {
            let target = format!("/api/folders/infra{query}");
            assert_eq!(call(&pool, "DELETE", &target, ADMIN, None).await.0, 400, "{target}");
        }
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 200);
        assert_eq!(
            call(&pool, "DELETE", "/api/folders/infra?forceDeleteRules=true", ADMIN, None)
                .await
                .0,
            200
        );
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
    }

    #[sqlx::test]
    async fn rules_follow_the_permissions_of_their_folder(pool: PgPool) {
        const USER: Option<&str> = Some("user");
        folder(&pool).await;
        let path = format!("{RULES}/disk-full");
        let new = || Some(rule("disk-full", "Disk full"));
        assert_eq!(call(&pool, "POST", RULES, ADMIN, new()).await.0, 201);
        let group = "/api/v1/provisioning/folder/infra/rule-groups/disk";
        let body = Some(json!({ "interval": 60, "rules": [rule("disk-full", "Disk full")] }));
        let tries = async || {
            let mut codes = Vec::new();
            for (method, path, body) in [
                ("GET", &*path, None),
                ("GET", group, None),
                ("PUT", &path, new()),
                ("PUT", group, body.clone()),
            ] {
                codes.push(call(&pool, method, path, USER, body).await.0);
            }
            let seen = call(&pool, "GET", RULES, USER, None).await.1.as_array().unwrap().len();
            (codes, seen)
        };
        assert_eq!(tries().await, (vec![200, 200, 403, 403], 1), "a viewer");
        let allow = async |items: Value| {
            let path = "/api/folders/infra/permissions";
            assert_eq!(call(&pool, "POST", path, ADMIN, Some(items)).await.0, 200);
        };
        allow(json!({ "items": [{ "role": "Editor", "permission": 2 }] })).await;
        assert_eq!(tries().await, (vec![404; 4], 0), "hidden");
        assert_eq!(call(&pool, "DELETE", &path, USER, None).await.0, 204, "says nothing");
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 200, "and does nothing");
        allow(json!({ "items": [{ "role": "Viewer", "permission": 2 }] })).await;
        assert_eq!(tries().await, (vec![200; 4], 1), "trusted here");

        // A group cannot pull in a rule from a folder the caller may not change.
        let closed = json!({ "uid": "closed", "title": "Closed" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(closed)).await.0, 200);
        let mut other = rule("other", "Other");
        other["folderUID"] = json!("closed");
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(other)).await.0, 201);
        let taken = json!({ "interval": 60, "rules": [rule("other", "Mine now")] });
        assert_eq!(call(&pool, "PUT", group, USER, Some(taken)).await.0, 403);
    }

    #[test]
    fn the_texts_of_an_alert_can_mention_its_labels_and_values() {
        let mut one = rule("full", "Disk full");
        one["labels"] = json!({ "level": "{{ if gt $values.B.Value 90.0 }}page{{ else }}mail{{ end }}" });
        one["annotations"] = json!({
            "summary": "{{ $labels.host }} is {{ $values.B }}% full in {{ $labels.grafana_folder }}",
            "all": "{{ $value }}", "broken": "{{ if }"
        });
        let one: Rule = serde_json::from_value(one).unwrap();
        let series = Labels::from([("host".into(), "a".into())]);
        let queries = json!({ "B": { "Labels": series, "Value": 97.5 } });
        let (labels, annotations) = one.texts("Infra", &series, &queries);
        assert_eq!(
            (labels["level"].as_str(), labels["alertname"].as_str()),
            ("page", "Disk full")
        );
        assert_eq!(annotations["summary"], "a is 97.5% full in Infra");
        assert_eq!(annotations["all"], "[ var='B' labels={host=a} value=97.5 ]");
        assert_eq!(annotations["broken"], "{{ if }", "shown as it was written");
    }

    #[test]
    fn durations_are_strict() {
        assert_eq!(seconds("1h30m"), Some(5400));
        assert_eq!(seconds(""), Some(0));
        assert_eq!(seconds("0"), Some(0));
        for bad in ["5", "m", "5x", "-5m", "99999999999999999999s"] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }

    #[sqlx::test]
    async fn a_rule_can_be_created_changed_and_deleted(pool: PgPool) {
        folder(&pool).await;
        let path = format!("{RULES}/disk-full");
        let (status, created) = call(&pool, "POST", RULES, ADMIN, Some(rule("disk-full", "Disk full"))).await;
        assert_eq!((status, &created["uid"]), (201, &json!("disk-full")));
        let (status, saved) = call(&pool, "GET", &path, ADMIN, None).await;
        assert_eq!((status, &saved["labels"]["team"]), (200, &json!("ops")));
        let (status, changed) = call(&pool, "PUT", &path, ADMIN, Some(rule("ignored", "Disk nearly full"))).await;
        assert_eq!((status, &changed["uid"]), (200, &json!("disk-full")));
        assert_eq!(changed["title"], "Disk nearly full");
        assert_eq!(
            call(&pool, "GET", RULES, ADMIN, None).await.1.as_array().unwrap().len(),
            1
        );
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 204);
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(rule("", "Gone"))).await.0, 404);
    }

    #[sqlx::test]
    async fn invalid_and_duplicate_rules_are_refused(pool: PgPool) {
        folder(&pool).await;
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("", "Disk full"))).await.0,
            201
        );
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("", "Disk full"))).await.0,
            400
        );
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("two", "Second"))).await.0,
            201
        );
        let path = format!("{RULES}/two");
        assert_eq!(
            call(&pool, "PUT", &path, ADMIN, Some(rule("", "Disk full"))).await.0,
            400
        );
        for (field, value) in [("title", " "), ("condition", "Z"), ("for", "soon"), ("folderUID", "")] {
            let mut bad = rule("", "Third");
            bad[field] = json!(value);
            assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(bad)).await.0, 400, "{field}");
        }
    }

    #[sqlx::test]
    async fn viewers_read_only_and_other_orgs_see_nothing(pool: PgPool) {
        folder(&pool).await;
        let path = format!("{RULES}/disk-full");
        assert_eq!(
            call(&pool, "POST", RULES, ADMIN, Some(rule("disk-full", "Disk full")))
                .await
                .0,
            201
        );
        assert_eq!(call(&pool, "GET", &path, Some("user"), None).await.0, 200);
        assert_eq!(
            call(&pool, "POST", RULES, Some("user"), Some(rule("", "Mine"))).await.0,
            403
        );
        assert_eq!(call(&pool, "DELETE", &path, Some("user"), None).await.0, 403);
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
        assert_eq!(
            call(&pool, "PUT", &path, ADMIN, Some(rule("", "Taken over"))).await.0,
            404
        );
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 204);
        assert_eq!(call(&pool, "GET", &path, Some("user"), None).await.0, 200);
    }
}
