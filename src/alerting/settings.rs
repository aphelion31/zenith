//! The `unified_alerting.*` and `recording_rules.*` server settings.

use std::{collections::HashMap, time::Duration};

use sqlx::PgPool;

use super::rules::seconds;

pub struct Settings(HashMap<String, String>);

impl Settings {
    pub async fn load(pool: &PgPool) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM server_setting")
            .fetch_all(pool)
            .await?;
        Ok(Self(rows.into_iter().collect()))
    }

    pub fn is(&self, key: &str, value: &str) -> bool {
        self.0.get(key).is_some_and(|found| found == value)
    }

    /// The value, empty when unset.
    pub fn text(&self, key: &str) -> &str {
        self.0.get(key).map_or("", String::as_str)
    }

    pub fn number(&self, key: &str) -> Option<i64> {
        self.0.get(key)?.parse().ok()
    }

    /// Whole seconds of a setting such as `30s` or `90d`.
    pub fn seconds(&self, key: &str) -> Option<i64> {
        self.0
            .get(key)
            .and_then(|text| seconds(text))
            .filter(|seconds| *seconds > 0)
    }

    /// Like `seconds`, but `0` is a value of its own.
    pub fn zero_or_seconds(&self, key: &str) -> Option<i64> {
        self.0.get(key).and_then(|text| seconds(text))
    }

    pub fn duration(&self, key: &str) -> Option<Duration> {
        self.seconds(key)
            .and_then(|seconds| u64::try_from(seconds).ok())
            .map(Duration::from_secs)
    }

    /// The folder title for the `grafana_folder` label, empty when the server leaves that label out.
    pub fn folder_label<'a>(&self, title: &'a str) -> &'a str {
        let disabled = self.text("unified_alerting.reserved_labels.disabled_labels");
        if disabled.split(',').any(|label| label.trim() == "grafana_folder") {
            ""
        } else {
            title
        }
    }

    /// The orgs whose rules are not evaluated.
    pub fn disabled_orgs(&self) -> Vec<i64> {
        let listed = self.0.get("unified_alerting.disabled_orgs");
        let ids = listed.into_iter().flat_map(|ids| ids.split(','));
        ids.filter_map(|id| id.trim().parse().ok()).collect()
    }

    /// The smallest evaluation interval of a rule group, in seconds.
    pub fn min_interval(&self) -> i64 {
        self.seconds("unified_alerting.min_interval").unwrap_or(10)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::{Value, json};

    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");
    const RULES: &str = "/api/v1/provisioning/alert-rules";

    async fn set(pool: &PgPool, key: &str, value: &str) {
        sqlx::query("INSERT INTO server_setting VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
            .bind(key)
            .bind(value)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A rule that fires on the test data source.
    async fn rule(pool: &PgPool) -> Value {
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let source = json!({ "name": "Test", "type": "testdata", "access": "proxy" });
        let source = call(pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
        let uid = source["datasource"]["uid"].clone();
        json!({ "uid": "r", "title": "r", "folderUID": "infra", "ruleGroup": "g", "condition": "B",
            "for": "0", "noDataState": "OK", "execErrState": "Error",
            "data": [{ "refId": "A", "datasourceUid": uid,
                "model": { "scenarioId": "csv_metric_values", "stringInput": "5" } },
                { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }] })
    }

    #[sqlx::test]
    async fn groups_and_rules_keep_to_the_smallest_interval(pool: PgPool) {
        set(&pool, "unified_alerting.min_interval", "5m").await;
        let rule = rule(&pool).await;
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule.clone())).await.0, 201);
        let interval: i32 = sqlx::query_scalar("SELECT interval_seconds FROM alert_rule")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(interval, 300);
        let group = "/api/v1/provisioning/folder/infra/rule-groups/g";
        for (interval, status) in [(60, 400), (600, 200)] {
            let body = json!({ "interval": interval, "rules": [rule] });
            assert_eq!(
                call(&pool, "PUT", group, ADMIN, Some(body)).await.0,
                status,
                "{interval}"
            );
        }
    }

    #[sqlx::test]
    async fn history_and_recording_can_be_turned_off(pool: PgPool) {
        set(&pool, "unified_alerting.state_history.enabled", "false").await;
        set(&pool, "recording_rules.enabled", "false").await;
        let mut rule = rule(&pool).await;
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule.clone())).await.0, 201);
        rule["uid"] = json!("stored");
        rule["title"] = json!("stored");
        rule["record"] = json!({ "metric": "m", "from": "A" });
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule)).await.0, 201);
        super::super::evaluator::tick(&pool, Utc::now()).await.unwrap();
        let (history, firing): (i64, i64) =
            sqlx::query_as("SELECT (SELECT count(*) FROM alert_history), (SELECT count(*) FROM alert_instance)")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((history, firing), (0, 1));
        let skipped: bool = sqlx::query_scalar("SELECT evaluated_at IS NULL FROM alert_rule WHERE uid = 'stored'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(skipped);
    }

    #[sqlx::test]
    async fn silences_have_a_size_and_a_count(pool: PgPool) {
        let silence = |comment: &str| {
            let now = Utc::now();
            json!({ "matchers": [{ "name": "a", "value": "b", "isRegex": false }], "comment": comment,
                "startsAt": now, "endsAt": now + chrono::Duration::hours(1) })
        };
        let path = "/api/alertmanager/grafana/api/v2/silences";
        let post = async |comment: &str| call(&pool, "POST", path, ADMIN, Some(silence(comment))).await.0;
        set(&pool, "unified_alerting.alertmanager_max_silence_size_bytes", "200").await;
        assert_eq!(post(&"x".repeat(300)).await, 400);
        set(&pool, "unified_alerting.alertmanager_max_silences_count", "1").await;
        assert_eq!(post("one").await, 200);
        assert_eq!(post("two").await, 400);
    }

    #[sqlx::test]
    async fn history_count_folder_label_and_template_rules_are_settings(pool: PgPool) {
        set(
            &pool,
            "unified_alerting.state_history.annotations.max_annotations_to_keep",
            "1",
        )
        .await;
        set(
            &pool,
            "unified_alerting.reserved_labels.disabled_labels",
            "grafana_folder",
        )
        .await;
        set(&pool, "unified_alerting.validate_template_external_url", "true").await;
        let rule = rule(&pool).await;
        assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(rule)).await.0, 201);
        sqlx::query(
            "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, reason)
             SELECT org_id, uid, now(), '{}', 'Normal', 'Firing', '' FROM alert_rule, generate_series(1, 3)",
        )
        .execute(&pool)
        .await
        .unwrap();
        super::super::evaluator::tick(&pool, Utc::now()).await.unwrap();
        // One kept by the tick, which may then add the change it saw itself.
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_history WHERE reason = ''")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(kept <= 2, "{kept}");
        let alerts = call(&pool, "GET", "/api/prometheus/grafana/api/v1/alerts", ADMIN, None)
            .await
            .1;
        let labels = &alerts["data"]["alerts"][0]["labels"];
        assert!(
            labels["alertname"].is_string() && labels["grafana_folder"].is_null(),
            "{alerts}"
        );

        let path = "/api/v1/provisioning/templates/link";
        let template = |after: &str| json!({ "template": format!("{{{{ define \"l\" }}}}{{{{ .ExternalURL }}}}{after}{{{{ end }}}}") });
        assert_eq!(
            call(&pool, "PUT", path, ADMIN, Some(template("/alerting"))).await.0,
            400
        );
        assert_eq!(call(&pool, "PUT", path, ADMIN, Some(template("alerting"))).await.0, 202);
    }
}
