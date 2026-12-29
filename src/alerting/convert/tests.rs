use axum::{Router, body::Body, http::Request, routing::any};
use chrono::Utc;
use tower::ServiceExt as _;

use super::*;
use crate::{sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");
const MIMIR: &str = "/api/convert/prometheus/config/v1/rules";
const COMPAT: &str = "/api/convert/api/prom/rules";
const FILE: &str = r#"
name: hosts
interval: 2m
query_offset: 30s
labels: { team: ops, severity: warning }
rules:
  - alert: DiskFull
    expr: disk_used > 0.9
    for: 5m
    keep_firing_for: 10m
    annotations: { summary: "{{ $labels.host }} is at {{ $value }}" }
  - alert: DiskFull
    expr: disk_used > 0.99
    labels: { severity: critical }
  - record: host:disk:max
    expr: max by (host) (disk_used)
"#;

/// Sends a text body and returns the status and the text of the reply.
pub(crate) async fn send(
    pool: &PgPool,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims("superadmin", now + 60);
    claims["email"] = json!("superadmin@example.com");
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let request = request.body(Body::from(body.to_owned())).unwrap();
    let response = crate::app(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn source(pool: &PgPool, uid: &str, url: &str) {
    let new = json!({ "uid": uid, "name": uid, "type": "prometheus", "access": "proxy", "url": url });
    let (status, reply) = call(pool, "POST", "/api/datasources", ADMIN, Some(new)).await;
    assert_eq!(status, 200, "{reply}");
}

const FROM_PROM: [(&str, &str); 1] = [("x-grafana-alerting-datasource-uid", "prom")];

async fn rules_of(pool: &PgPool) -> Vec<Value> {
    let (status, rules) = call(pool, "GET", "/api/v1/provisioning/alert-rules", ADMIN, None).await;
    assert_eq!(status, 200);
    rules.as_array().cloned().unwrap_or_default()
}

#[sqlx::test]
async fn a_group_becomes_rules_and_reads_back_as_it_was(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    let path = format!("{MIMIR}/infra");
    let (status, reply) = send(&pool, "POST", &path, &FROM_PROM, FILE).await;
    assert_eq!(status, 202, "{reply}");

    let rules = rules_of(&pool).await;
    let titles: Vec<&str> = rules.iter().filter_map(|rule| rule["title"].as_str()).collect();
    assert_eq!(titles, ["DiskFull", "DiskFull (2)", "host:disk:max"]);
    let first = &rules[0];
    assert_eq!(
        (&first["for"], &first["keep_firing_for"]),
        (&json!("5m"), &json!("10m"))
    );
    assert_eq!(first["labels"], json!({ "severity": "warning", "team": "ops" }));
    assert_eq!(first["data"][0]["relativeTimeRange"], json!({ "from": 630, "to": 30 }));
    assert_eq!(
        first["annotations"]["summary"],
        "{{ $labels.host }} is at {{ $values.A.Value }}"
    );
    assert_eq!(rules[1]["labels"]["alertname"], "DiskFull");
    assert_eq!(rules[1]["labels"]["severity"], "critical");
    assert_eq!(rules[2]["record"]["target_datasource_uid"], "prom");

    for prefix in [MIMIR, COMPAT] {
        let (status, body) = send(&pool, "GET", &format!("{prefix}/infra/hosts"), &[], "").await;
        assert_eq!(status, 200, "{body}");
        let back: Value = serde_yaml_ng::from_str(&body).unwrap();
        let given: Value = serde_yaml_ng::from_str(FILE).unwrap();
        assert_eq!(back, given);
        for listed in [prefix.to_owned(), format!("{prefix}/infra")] {
            let (status, body) = send(&pool, "GET", &listed, &[], "").await;
            let all: Value = serde_yaml_ng::from_str(&body).unwrap();
            assert_eq!((status, &all["infra"][0]["name"]), (200, &json!("hosts")), "{listed}");
        }
    }

    // Importing again replaces the group and keeps the uid of what is still there.
    let shorter = json!({ "infra": [{ "name": "hosts", "rules": [{ "alert": "DiskFull", "expr": "up" }] }] });
    let (status, reply) = send(&pool, "POST", COMPAT, &FROM_PROM, &shorter.to_string()).await;
    assert_eq!(status, 202, "{reply}");
    let after = rules_of(&pool).await;
    assert_eq!((after.len(), &after[0]["uid"]), (1, &first["uid"]));

    assert_eq!(send(&pool, "DELETE", &format!("{path}/hosts"), &[], "").await.0, 202);
    assert!(rules_of(&pool).await.is_empty());
    assert_eq!(send(&pool, "DELETE", &path, &[], "").await.0, 404);
    assert_eq!(send(&pool, "GET", &path, &[], "").await.0, 404);
}

#[sqlx::test]
async fn headers_choose_the_folder_the_pause_and_the_target(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    source(&pool, "long", "http://127.0.0.1:9").await;
    let folder = json!({ "uid": "teams", "title": "Teams" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let headers = [
        ("x-grafana-alerting-datasource-uid", "prom"),
        ("x-grafana-alerting-target-datasource-uid", "long"),
        ("x-grafana-alerting-folder-uid", "teams"),
        ("x-grafana-alerting-recording-rules-paused", "true"),
        ("x-grafana-alerting-notification-settings", r#"{"receiver":"default"}"#),
        ("x-grafana-alerting-extra-labels", "team=infra"),
        ("x-grafana-alerting-exec-err-state", "KeepLast"),
    ];
    let (status, reply) = send(&pool, "POST", &format!("{MIMIR}/infra"), &headers, FILE).await;
    assert_eq!(status, 202, "{reply}");
    let rules = rules_of(&pool).await;
    assert_eq!(rules[0]["isPaused"], false);
    assert_eq!(rules[0]["notification_settings"]["receiver"], "default");
    assert_eq!(
        (&rules[0]["labels"]["team"], &rules[0]["execErrState"]),
        (&json!("infra"), &json!("KeepLast"))
    );
    assert_eq!(rules[2]["isPaused"], true);
    assert_eq!(rules[2]["record"]["target_datasource_uid"], "long");
    let parent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM folder child JOIN folder parent ON parent.id = child.parent_id
         WHERE child.title = 'infra' AND parent.uid = 'teams')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(parent);
}

#[sqlx::test]
async fn a_refused_file_changes_nothing(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    let path = format!("{MIMIR}/infra");
    let bad = [
        "name: g\nrules: [{ expr: up }]",
        "name: g\nrules: [{ alert: a, record: b, expr: up }]",
        "name: g\nrules: [{ alert: a, expr: up, surprise: 1 }]",
        "name: g\ninterval: 15s\nrules: [{ alert: a, expr: up }]",
        "name: g\nrules: []",
        "groups:\n  - { name: a, rules: [{ alert: a, expr: up }] }\n  - { name: b, rules: [{ record: 'no good', expr: up }] }",
        ": not yaml",
    ];
    for body in bad {
        assert_eq!(send(&pool, "POST", &path, &FROM_PROM, body).await.0, 400, "{body}");
    }
    assert_eq!(send(&pool, "POST", &path, &[], FILE).await.0, 400, "no data source");
    let unknown = [("x-grafana-alerting-datasource-uid", "nothing")];
    assert_eq!(send(&pool, "POST", &path, &unknown, FILE).await.0, 400);
    assert!(rules_of(&pool).await.is_empty());
    let folders: i64 = sqlx::query_scalar("SELECT count(*) FROM folder")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(folders, 0);
}

#[sqlx::test]
async fn folder_and_data_source_rights_are_needed_and_orgs_are_apart(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    let path = format!("{MIMIR}/infra");
    assert_eq!(send(&pool, "POST", &path, &FROM_PROM, FILE).await.0, 202);
    let status = async |method: &str, path: &str| call(&pool, method, path, Some("user"), None).await.0;
    assert_eq!(status("GET", &path).await, 200);
    assert_eq!(status("DELETE", &path).await, 403, "a viewer");
    assert_eq!(status("POST", &path).await, 400, "no body");

    let uid: String = sqlx::query_scalar("SELECT uid FROM folder WHERE title = 'infra'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let hidden = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    let permissions = format!("/api/folders/{uid}/permissions");
    assert_eq!(call(&pool, "POST", &permissions, ADMIN, Some(hidden)).await.0, 200);
    assert_eq!(status("GET", &path).await, 404);

    let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
        .await
        .1;
    let switch = format!("/api/user/using/{}", org["orgId"]);
    assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
    assert_eq!(send(&pool, "GET", &path, &[], "").await.0, 404);
    assert_eq!(send(&pool, "DELETE", &path, &[], "").await.0, 404);
    assert_eq!(
        send(&pool, "POST", &path, &FROM_PROM, FILE).await.0,
        400,
        "not its source"
    );
}

#[sqlx::test]
async fn every_sample_is_an_alert_up_to_the_limit_of_the_group(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let vector = any(|| async {
        Json(
            json!({ "status": "success", "data": { "resultType": "vector", "result": [
            { "metric": { "host": "a" }, "value": [1, "0"] },
            { "metric": { "host": "b" }, "value": [1, "NaN"] },
        ] } }),
        )
    });
    tokio::spawn(async move { axum::serve(listener, Router::new().fallback_service(vector)).await });
    source(&pool, "prom", &url).await;

    let file = |name: &str, limit: u32| format!("name: {name}\nlimit: {limit}\nrules: [{{ alert: {name}, expr: up }}]");
    for (name, limit) in [("all", 0), ("few", 1)] {
        let body = file(name, limit);
        assert_eq!(
            send(&pool, "POST", &format!("{MIMIR}/infra"), &FROM_PROM, &body)
                .await
                .0,
            202
        );
    }
    super::super::evaluator::tick(&pool, Utc::now()).await.unwrap();
    let states: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT r.title, count(i.rule_uid) FILTER (WHERE i.state->>'state' = 'Firing'), r.error
         FROM alert_rule r LEFT JOIN alert_instance i ON i.org_id = r.org_id AND i.rule_uid = r.uid
         GROUP BY r.title, r.error ORDER BY r.title",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(states[0], ("all".into(), 2, String::new()));
    assert!(states[1].2.contains("limit"), "{states:?}");
}

#[sqlx::test]
async fn quotas_hold_for_every_way_of_writing_rules(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    let set = async |key: &str, value: &str| {
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
            .bind(key)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
    };
    set("quota.alerting_rule_group_rules", "2").await;
    let path = format!("{MIMIR}/infra");
    let file = |name: &str, rules: &[&str]| {
        let rules: Vec<Value> = rules
            .iter()
            .map(|alert| json!({ "alert": alert, "expr": "up" }))
            .collect();
        json!({ "name": name, "rules": rules }).to_string()
    };
    let import = async |body: String| send(&pool, "POST", &path, &FROM_PROM, &body).await.0;
    assert_eq!(import(file("g", &["a", "b", "c"])).await, 403, "a full group");
    assert_eq!(import(file("g", &["a", "b"])).await, 202);

    let org = json!({ "limit": 3 });
    let (status, reply) = call(&pool, "PUT", "/api/orgs/1/quotas/alert_rule", ADMIN, Some(org)).await;
    assert_eq!(status, 200, "{reply}");
    // Replacing a group counts what remains.
    assert_eq!(import(file("g", &["a", "c"])).await, 202);
    assert_eq!(import(file("h", &["d"])).await, 202);
    assert_eq!(import(file("i", &["e"])).await, 403, "a full org");
    let mut copy = rules_of(&pool).await[0].clone();
    copy["uid"] = json!("");
    copy["title"] = json!("another");
    copy["ruleGroup"] = json!("j");
    let rules = "/api/v1/provisioning/alert-rules";
    assert_eq!(call(&pool, "POST", rules, ADMIN, Some(copy.clone())).await.0, 403);
    assert_eq!(rules_of(&pool).await.len(), 3);
    let listed = call(&pool, "GET", "/api/org/quotas", ADMIN, None).await.1;
    assert!(
        listed
            .as_array()
            .into_iter()
            .flatten()
            .any(|q| q["target"] == "alert_rule" && q["used"] == 3),
        "{listed}"
    );

    assert_eq!(
        call(
            &pool,
            "PUT",
            "/api/orgs/1/quotas/alert_rule",
            ADMIN,
            Some(json!({ "limit": -1 }))
        )
        .await
        .0,
        200
    );
    set("quota.global_alert_rule", "3").await;
    assert_eq!(
        call(&pool, "POST", rules, ADMIN, Some(copy)).await.0,
        403,
        "the whole server"
    );
}

#[sqlx::test]
async fn evaluation_can_be_turned_off_for_an_org_or_all(pool: PgPool) {
    source(&pool, "prom", "http://127.0.0.1:9").await;
    let body = "name: g\nrules: [{ alert: a, expr: up }]";
    assert_eq!(
        send(&pool, "POST", &format!("{MIMIR}/infra"), &FROM_PROM, body).await.0,
        202
    );
    let evaluated = async |key: &str, value: &str| {
        sqlx::query("DELETE FROM server_setting").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO server_setting VALUES ($1, $2)")
            .bind(key)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        super::super::evaluator::tick(&pool, Utc::now()).await.unwrap();
        let done: bool = sqlx::query_scalar("SELECT evaluated_at IS NOT NULL FROM alert_rule")
            .fetch_one(&pool)
            .await
            .unwrap();
        done
    };
    assert!(!evaluated("unified_alerting.execute_alerts", "false").await);
    assert!(!evaluated("unified_alerting.disabled_orgs", "7, 1").await);
    assert!(evaluated("unified_alerting.disabled_orgs", "7").await);
}

#[sqlx::test]
async fn an_imported_alertmanager_file_is_read_only_until_promoted(pool: PgPool) {
    let config = "route: { receiver: team }\nreceivers: [{ name: team, webhook_configs: [{ url: 'http://x.test' }] }]";
    let body = json!({ "alertmanager_config": config }).to_string();
    let headers = [("x-grafana-alerting-config-identifier", "old")];
    let (status, reply) = send(&pool, "POST", "/api/convert/api/v1/alerts", &headers, &body).await;
    assert_eq!(status, 202, "{reply}");
    let points = "/api/v1/provisioning/contact-points";
    let found = call(&pool, "GET", points, ADMIN, None).await.1;
    assert_eq!(found[0]["provenance"], "converted_prometheus", "{found}");
    let routes: Vec<(String, String)> = sqlx::query_as("SELECT key, source FROM alert_provenance WHERE kind = 'route'")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(routes, [("__grafana_managed_route__=old".to_owned(), "old".to_owned())]);
    let promote = "/api/convert/api/v1/alerts/old/promote";
    assert_eq!(send(&pool, "POST", promote, &[], "").await.0, 202);
    assert_eq!(call(&pool, "GET", points, ADMIN, None).await.1[0]["provenance"], "");
    assert_eq!(send(&pool, "POST", promote, &[], "").await.0, 404);
}

#[sqlx::test]
async fn an_alertmanager_file_brings_its_templates_rules_and_defaults(pool: PgPool) {
    let config = r##"
global: { slack_api_url: "http://slack.test/hook", opsgenie_api_key: k }
route: { receiver: nobody, routes: [{ receiver: team }] }
receivers:
  - name: nobody
  - name: team
    slack_configs: [{ channel: "#a" }]
    webhook_configs:
      - url: http://x.test
        http_config:
          oauth2: { client_id: id, client_secret: s3cret, token_url: "http://x.test/token", scopes: [a] }
inhibit_rules:
  - source_matchers: ['severity="critical"']
    target_match: { severity: warning }
    equal: [alertname]
templates: ["*.tmpl"]
"##;
    let body = json!({ "alertmanager_config": config,
        "template_files": { "mine.tmpl": "{{ define \"mine\" }}x{{ end }}" } });
    let headers = [("x-grafana-alerting-config-identifier", "old")];
    for _ in 0..2 {
        let (status, reply) = send(&pool, "POST", "/api/convert/api/v1/alerts", &headers, &body.to_string()).await;
        assert_eq!(status, 202, "{reply}");
    }
    let points = "/api/v1/provisioning/contact-points";
    let found = call(&pool, "GET", points, ADMIN, None).await.1;
    let slack = found.as_array().unwrap().iter().find(|p| p["type"] == "slack").unwrap();
    assert_eq!(slack["settings"]["url"], "[REDACTED]", "{found}");
    let hook = found
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["type"] == "webhook")
        .unwrap();
    assert_eq!(hook["settings"]["oauth2"]["client_id"], "id", "{found}");
    assert!(!found.to_string().contains("s3cret"));
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    assert_eq!(tree["routes"][0]["receiver"], "empty", "{tree}");
    let templates: Vec<String> = sqlx::query_scalar("SELECT name FROM notification_template ORDER BY name")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(templates, ["mine.tmpl", "mine.tmpl_old"]);
    // The second import replaced the rules of the first.
    let rules: Vec<String> = sqlx::query_scalar("SELECT name FROM inhibition_rule")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rules, ["old/0"]);
    // As in Grafana, an imported rule only holds back the alerts of the imported policy.
    let spec: Value = sqlx::query_scalar("SELECT spec FROM inhibition_rule")
        .fetch_one(&pool)
        .await
        .unwrap();
    let scope = json!({ "label": "__grafana_managed_route__", "type": "=", "value": "old" });
    for side in ["source_matchers", "target_matchers"] {
        assert!(spec[side].as_array().unwrap().contains(&scope), "{spec}");
    }
}

#[sqlx::test]
async fn an_imported_receiver_does_not_overwrite_one_of_the_same_name(pool: PgPool) {
    let mine = json!({ "uid": "mine", "name": "team", "type": "webhook", "settings": { "url": "http://mine.test" } });
    let points = "/api/v1/provisioning/contact-points";
    assert_eq!(call(&pool, "POST", points, ADMIN, Some(mine)).await.0, 202);
    let config =
        "route: { receiver: team }\nreceivers: [{ name: team, webhook_configs: [{ url: 'http://theirs.test' }] }]";
    let body = json!({ "alertmanager_config": config }).to_string();
    let headers = [("x-grafana-alerting-config-identifier", "old")];
    let (status, reply) = send(&pool, "POST", "/api/convert/api/v1/alerts", &headers, &body).await;
    assert_eq!(status, 202, "{reply}");
    let found = call(&pool, "GET", points, ADMIN, None).await.1;
    let mut names: Vec<&str> = found
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|one| one["name"].as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["team", "team_old"], "{found}");
}

#[sqlx::test]
async fn an_import_keeps_the_rules_of_a_file_with_a_like_name(pool: PgPool) {
    let mine = json!({ "source_matchers": [{ "label": "a", "value": "b" }],
        "target_matchers": [{ "label": "c", "value": "d" }] });
    for name in ["old/0", "old/mine"] {
        crate::alerting::inhibitions::provision(&pool, 1, name, &mine)
            .await
            .unwrap();
    }
    let body = json!({ "alertmanager_config": "route: { receiver: hook }\nreceivers: [{ name: hook }]\ninhibit_rules: [{ source_matchers: ['e=f'], target_matchers: ['g=h'] }]\n" });
    let headers = [("x-grafana-alerting-config-identifier", "old")];
    let (status, reply) = send(&pool, "POST", "/api/convert/api/v1/alerts", &headers, &body.to_string()).await;
    assert_eq!(status, 202, "{reply}");
    let rules: Vec<(String, Value)> = sqlx::query_as("SELECT name, spec FROM inhibition_rule ORDER BY name")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rules.len(), 3, "{rules:?}");
    for (name, spec) in &rules {
        let label = &spec["source_matchers"][0]["label"];
        assert!(
            if name == "old/0" || name == "old/mine" {
                label == "a"
            } else {
                label == "e"
            },
            "{rules:?}"
        );
    }
}

#[sqlx::test]
async fn a_global_sign_in_that_a_destination_cannot_carry_is_refused(pool: PgPool) {
    let file = |receiver: &str| {
        json!({ "alertmanager_config": format!(
            "global: {{ http_config: {{ basic_auth: {{ username: u, password: p }} }} }}\nroute: {{ receiver: team }}\nreceivers: [{{ name: team, {receiver} }}]\n"
        ) })
        .to_string()
    };
    let path = "/api/convert/api/v1/alerts";
    let headers = [("x-grafana-alerting-config-identifier", "old")];
    let slack = file("slack_configs: [{ api_url: 'http://slack.test/hook' }]");
    let (status, reply) = send(&pool, "POST", path, &headers, &slack).await;
    assert_eq!(status, 400, "{reply}");
    assert!(reply.contains("http_config"), "{reply}");
    let hook = file("webhook_configs: [{ url: 'http://x.test' }]");
    let (status, reply) = send(&pool, "POST", path, &headers, &hook).await;
    assert_eq!(status, 202, "{reply}");
}

#[sqlx::test]
async fn a_staged_import_is_shown_and_reverted(pool: PgPool) {
    const CONFIG: &str = "/api/alertmanager/grafana/config/api/v1/alerts";
    let admin = Some("superadmin");
    let file = json!({
        "alertmanager_config": "route: { receiver: hook }\nreceivers: [{ name: hook, webhook_configs: [{ url: 'http://secret.test/key' }] }]\ninhibit_rules: [{ source_matchers: ['a=b'], target_matchers: ['c=d'] }]\n",
        "template_files": { "greeting": "{{ define \"g\" }}hi{{ end }}" },
    });
    let ask = async |method: &str, headers: &[(&str, &str)], body: String| {
        let mut all = vec![
            ("content-type", "application/json"),
            ("x-grafana-alerting-config-identifier", "old"),
        ];
        all.extend_from_slice(headers);
        send(&pool, method, "/api/convert/api/v1/alerts", &all, &body).await
    };
    let (status, found) = ask("POST", &[], file.to_string()).await;
    assert_eq!(status, 202, "{found}");

    let (_, config) = call(&pool, "GET", CONFIG, admin, None).await;
    let staged = &config["extra_config"][0];
    assert_eq!(staged["identifier"], "old", "{config}");
    let summary = staged["alertmanager_config"].as_str().unwrap();
    assert!(
        summary.contains("webhook_configs") && !summary.contains("secret.test"),
        "{summary}"
    );
    assert!(staged["template_files"]["greeting"].is_string(), "{staged}");
    // The preview of a promote sends the summary back.
    let again = json!({ "alertmanager_config": summary, "template_files": staged["template_files"] });
    let preview = [
        ("x-grafana-alerting-dry-run", "true"),
        ("x-grafana-alerting-promote", "true"),
    ];
    let (status, found) = ask("POST", &preview, again.to_string()).await;
    assert_eq!(status, 202, "{found}");

    let (status, found) = ask("DELETE", &[], String::new()).await;
    assert_eq!(status, 202, "{found}");
    let (_, config) = call(&pool, "GET", CONFIG, admin, None).await;
    assert_eq!(config["extra_config"], json!([]));
    assert!(
        !config.to_string().contains("hook") && config["template_files"]["greeting"].is_null(),
        "{config}"
    );
    let left: i64 =
        sqlx::query_scalar("SELECT (SELECT count(*) FROM inhibition_rule) + (SELECT count(*) FROM alert_provenance)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

#[sqlx::test]
async fn a_revert_that_cannot_finish_changes_nothing(pool: PgPool) {
    const CONFIG: &str = "/api/alertmanager/grafana/config/api/v1/alerts";
    let headers = [
        ("content-type", "application/json"),
        ("x-grafana-alerting-config-identifier", "old"),
    ];
    let file = json!({
        "alertmanager_config": "route: { receiver: hook }\nreceivers: [{ name: spare, webhook_configs: [{ url: 'http://x.test' }] }, { name: hook, webhook_configs: [{ url: 'http://x.test' }] }]\ntime_intervals: [{ name: nights, time_intervals: [{ weekdays: [saturday] }] }]\ninhibit_rules: [{ source_matchers: ['a=b'], target_matchers: ['c=d'] }]\n",
        "template_files": { "greeting": "{{ define \"g\" }}hi{{ end }}" },
    });
    let path = "/api/convert/api/v1/alerts";
    let (status, reply) = send(&pool, "POST", path, &headers, &file.to_string()).await;
    assert_eq!(status, 202, "{reply}");
    let new = json!({ "name": "Test", "uid": "x", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(new)).await.0, 200);
    let folder = json!({ "uid": "infra", "title": "Infra" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let before = call(&pool, "GET", CONFIG, ADMIN, None).await.1;
    for (uid, settings) in [
        ("by-name", json!({ "receiver": "hook" })),
        (
            "by-time",
            json!({ "receiver": "default", "mute_time_intervals": ["nights"] }),
        ),
    ] {
        let rule = json!({ "uid": uid, "title": uid, "folderUID": "infra", "ruleGroup": "g", "condition": "A",
            "data": [{ "refId": "A", "datasourceUid": "x" }], "notification_settings": settings });
        let (status, reply) = call(&pool, "POST", "/api/v1/provisioning/alert-rules", ADMIN, Some(rule)).await;
        assert_eq!(status, 201, "{reply}");
        let (status, reply) = send(&pool, "DELETE", path, &headers, "").await;
        assert_eq!(status, 409, "{reply}");
        assert_eq!(call(&pool, "GET", CONFIG, ADMIN, None).await.1, before);
        let rules: i64 = sqlx::query_scalar("SELECT count(*) FROM inhibition_rule")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rules, 1);
        let rule = format!("/api/v1/provisioning/alert-rules/{uid}");
        assert_eq!(call(&pool, "DELETE", &rule, ADMIN, None).await.0, 204);
    }
    let (status, reply) = send(&pool, "DELETE", path, &headers, "").await;
    assert_eq!(status, 202, "{reply}");
}
