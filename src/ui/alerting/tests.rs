//! The alert pages that stay, and alert behaviour of the API, with the built-in test data source.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");
const RULES: &str = "/api/v1/provisioning/alert-rules";

async fn api(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let (status, out) = call(pool, method, path, ADMIN, Some(body)).await;
    assert!((200..300).contains(&status), "{path}: {status} {out}");
    // What the API makes is locked for other writers, which these tests are not about.
    sqlx::query("DELETE FROM alert_provenance").execute(pool).await.unwrap();
    out
}

async fn setup(pool: &PgPool) {
    api(
        pool,
        "POST",
        "/api/datasources",
        json!({ "name": "Test data", "uid": "test", "type": "testdata", "isDefault": true }),
    )
    .await;
    api(
        pool,
        "POST",
        "/api/folders",
        json!({ "uid": "infra", "title": "Infra" }),
    )
    .await;
}

async fn add(pool: &PgPool, uid: &str, title: &str) {
    let rule = json!({
        "uid": uid, "folderUID": "infra", "ruleGroup": "disk", "title": title, "condition": "A",
        "data": [{ "refId": "A", "datasourceUid": "test", "relativeTimeRange": { "from": 600, "to": 0 },
            "model": { "scenarioId": "csv_metric_values", "stringInput": "1", "extra": true } }],
        "noDataState": "NoData", "execErrState": "Error", "for": "5m",
        "labels": { "team": "ops" }, "annotations": { "__panelId__": "3", "owner": "sre" }
    });
    api(pool, "POST", RULES, rule).await;
}

async fn stored(pool: &PgPool, uid: &str) -> (u16, Value) {
    call(pool, "GET", &format!("{RULES}/{uid}"), ADMIN, None).await
}

#[sqlx::test]
async fn groups_change_their_interval_and_can_be_deleted(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/groups", None).await;
    assert!(html.contains("No group yet"));
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    let (_, _, html) = send(&pool, "user", "/alerting/groups", None).await;
    assert!(html.contains("Infra / disk") && !html.contains("Save interval") && !html.contains("<full>"));
    let save = "folder=infra&group=disk&every=120";
    assert_eq!(send(&pool, "user", "/alerting/groups", Some(save)).await.0, 403);
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/alerting/groups",
        Some("folder=infra&group=disk&every=7"),
    )
    .await;
    assert!(status == 400 && html.contains("multiple of 10"));
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(save)).await.0, 303);
    let group = "/api/v1/provisioning/folder/infra/rule-groups/disk";
    assert_eq!(call(&pool, "GET", group, ADMIN, None).await.1["interval"], 120);
    let delete = "folder=infra&group=disk&action=delete";
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(delete)).await.0, 303);
    assert_eq!(stored(&pool, "full").await.0, 404);
}

/// Makes `user` an Editor and closes the data source `closed` to everyone but admins.
async fn editor_with_a_closed_source(pool: &PgPool) {
    setup(pool).await;
    send(pool, "user", "/", None).await;
    let found = call(pool, "GET", "/api/org/users?query=user@", ADMIN, None).await.1;
    let member = format!("/api/org/users/{}", found[0]["userId"]);
    api(pool, "PATCH", &member, json!({ "role": "Editor" })).await;
    let source = json!({ "name": "Payroll numbers", "uid": "closed", "type": "testdata" });
    api(pool, "POST", "/api/datasources", source).await;
    let only_admins = json!({ "permissions": [
        { "builtInRole": "Viewer", "permission": "" }, { "builtInRole": "Editor", "permission": "" }
    ] });
    api(pool, "POST", "/api/access-control/datasources/closed", only_admins).await;
}

#[sqlx::test]
async fn sent_notifications_are_listed_only_for_folders_one_may_see(pool: PgPool) {
    editor_with_a_closed_source(&pool).await;
    add(&pool, "full", "Disk full").await;
    let hook = json!({ "uid": "hook", "name": "ops", "type": "webhook", "settings": { "url": "http://h" } });
    api(&pool, "POST", "/api/v1/provisioning/contact-points", hook).await;
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, now(), 'ops', 'hook', 'firing', $1, 'refused by 10.0.0.1' FROM contact_point",
    )
    .bind(json!([{ "status": "firing", "labels": { "alertname": "Disk <full>" }, "url": "/alerting/rules/full" }]))
    .execute(&pool)
    .await
    .unwrap();

    let historian = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/default/notifications/queryalerts";
    let id: i64 = sqlx::query_scalar("SELECT id FROM notification_history LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE notification_history SET group_labels = $1, group_key = $2, duration_ns = $3, retry = $4, integration_index = $5, integration_kind = $6 WHERE id = $7")
        .bind(json!({"team":"ops"})).bind("group").bind(10_i64).bind(false).bind(0_i64).bind("webhook").bind(id).execute(&pool).await.unwrap();
    let request = json!({"uuid":id.to_string()});
    assert_eq!(
        crate::tests::call(&pool, "POST", historian, None, Some(request.clone()))
            .await
            .0,
        401
    );
    let admin = crate::tests::call(&pool, "POST", historian, ADMIN, Some(request.clone())).await;
    assert_eq!(admin.0, 200);
    assert_eq!(admin.1["alerts"].as_array().unwrap().len(), 1);
    let listing = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/default/notification/query";
    let listed = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({}))).await;
    assert_eq!(listed.0, 200);
    assert_eq!(listed.1["entries"].as_array().unwrap().len(), 1);
    let entry = &listed.1["entries"][0];
    let timestamp = entry["timestamp"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let pipeline = entry["pipelineTime"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    assert_eq!((timestamp - pipeline).num_nanoseconds(), Some(10));
    let filtered = json!({"groupLabels":[{"label":"team","type":"=","value":"ops"}]});
    assert_eq!(
        crate::tests::call(&pool, "POST", listing, ADMIN, Some(filtered.clone()))
            .await
            .0,
        200
    );
    assert_eq!(
        crate::tests::call(&pool, "POST", listing, Some("user"), Some(filtered))
            .await
            .0,
        200
    );
    let old_id: i64 = sqlx::query_scalar("INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) SELECT org_id, at - interval '1 second', receiver, integration, status, alerts, error FROM notification_history WHERE id = $1 RETURNING id")
        .bind(id).fetch_one(&pool).await.unwrap();
    let both = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({}))).await;
    assert_eq!(both.0, 200);
    let entries = both.1["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let old_id_text = old_id.to_string();
    let old = entries
        .iter()
        .find(|entry| entry["uuid"].as_str() == Some(old_id_text.as_str()))
        .unwrap();
    assert_eq!(old["groupLabels"], json!({}));
    assert_eq!(old["groupKey"], "");
    assert_eq!(old["duration"], 0);
    assert_eq!(old["retry"], false);
    assert_eq!(old["integrationIndex"], 0);
    let filtered = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"groupLabels":[{"label":"team","type":"=","value":"ops"}]})),
    )
    .await;
    assert_eq!(filtered.0, 200);
    assert_eq!(filtered.1["entries"].as_array().unwrap().len(), 1);
    sqlx::query("DELETE FROM notification_history WHERE id = $1")
        .bind(old_id)
        .execute(&pool)
        .await
        .unwrap();
    let matched = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"outcome":"error", "status":"firing", "receiver":"ops", "ruleUID":"full"})),
    )
    .await;
    assert_eq!(matched.1["entries"].as_array().unwrap().len(), 1);
    let missed = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"outcome":"success"}))).await;
    assert_eq!(missed.1["entries"], json!([]));
    let labels = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"labels":[{"label":"alertname","type":"=","value":"Disk <full>"}]})),
    )
    .await;
    assert_eq!(labels.1["entries"].as_array().unwrap().len(), 1);
    let range = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"type":"range_counts", "step":60})),
    )
    .await;
    assert_eq!(range.1["counts"][0]["count"], 1);
    assert_eq!(range.1["counts"][0]["values"].as_array().unwrap().len(), 1);
    let bad = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"type":"range_counts", "step":0})),
    )
    .await;
    assert_eq!(bad.0, 400);
    let by = json!({"type":"counts", "groupBy":{"receiver":true,"outcome":true,"ruleUID":true}});
    let grouped = crate::tests::call(&pool, "POST", listing, ADMIN, Some(by.clone())).await;
    assert_eq!(grouped.0, 200, "{}", grouped.1);
    assert_eq!(
        grouped.1["counts"],
        json!([{"receiver":"ops","outcome":"error","ruleUID":"full","count":1,"values":[]}])
    );
    let counts = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"type":"counts"}))).await;
    assert_eq!(counts.1["counts"][0]["count"], 1);
    // More attempts than one page of memory would hold, all of them counted.
    let many = sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, at, receiver, integration, status, alerts, error
         FROM notification_history, generate_series(1, 10001) WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(many.rows_affected(), 10001);
    let total = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"type":"counts"}))).await;
    assert_eq!(total.1["counts"][0]["count"], 10002, "{}", total.1);
    sqlx::query("DELETE FROM notification_history WHERE id <> $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    // An attempt with an alert one may not see is in no count and names no group.
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, at, 'hidden', integration, status,
             alerts || '[{\"status\":\"firing\",\"labels\":{},\"url\":\"/alerting/rules/elsewhere\"}]', error
         FROM notification_history WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let seen = crate::tests::call(&pool, "POST", listing, Some("user"), Some(by)).await;
    assert_eq!(seen.1["counts"][0]["count"], 1, "{}", seen.1);
    assert!(!seen.1.to_string().contains("hidden") && !seen.1.to_string().contains("elsewhere"));
    sqlx::query("DELETE FROM notification_history WHERE id <> $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let visible = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(visible.0, 200);
    assert_eq!(visible.1["entries"].as_array().unwrap().len(), 1);
    sqlx::query(
        "UPDATE notification_history SET alerts = alerts || $1::jsonb, group_labels = $2, group_key = $3 WHERE id = $4",
    )
    .bind(json!([{"status":"firing","labels":{"secret":"hidden"},"url":"/alerting/rules/missing"}]))
    .bind(json!({"secret":"hidden"}))
    .bind("private-group")
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let mixed = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(mixed.1["entries"], json!([]));
    let mixed_details = crate::tests::call(&pool, "POST", historian, Some("user"), Some(request.clone())).await;
    assert_eq!(mixed_details.1["alerts"], json!([]));
    let permissions = "/api/folders/infra/permissions";
    api(&pool, "POST", permissions, json!({ "items": [] })).await;
    let hidden_list = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(hidden_list.0, 200);
    assert_eq!(hidden_list.1["entries"], json!([]));
    let hidden = crate::tests::call(&pool, "POST", historian, Some("user"), Some(request)).await;
    assert_eq!(hidden.0, 200);
    assert_eq!(hidden.1["alerts"], json!([]));
    // Reading rules taken from the basic role: the attempt is in no count and names no group.
    for role in ["Editor", "Admin"] {
        sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE email = 'user@example.com')")
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO basic_role_removed (org_id, role, action)
             SELECT org_id, $1, 'alert.rules:read' FROM notification_history LIMIT 1",
        )
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
        let by = json!({"type":"counts", "groupBy":{"receiver":true,"ruleUID":true}});
        let counts = crate::tests::call(&pool, "POST", listing, Some("user"), Some(by)).await;
        assert_eq!(counts.0, 200, "{role}: {}", counts.1);
        assert_eq!(counts.1["counts"], json!([{"count":0,"values":[]}]), "{role}");
        let entries = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
        assert_eq!(entries.1["entries"], json!([]), "{role}");
    }
}

#[sqlx::test]
async fn a_rule_file_is_imported_paused_and_mistakes_keep_what_was_typed(pool: PgPool) {
    setup(&pool).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/import", None).await;
    assert!(html.contains("need a Prometheus or Loki data source"), "{html}");
    assert_eq!(send(&pool, "user", "/alerting/import", None).await.0, 403);
    let source = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "url": "http://prom:9090" });
    api(&pool, "POST", "/api/datasources", source).await;

    let bad = "source=prom&target=&folder=hosts&file=nonsense%3A+%3Cx%3E";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/import", Some(bad)).await;
    assert!(status == 400 && html.contains("nonsense: &#60;x&#62;"), "{html}");
    let file = "source=prom&target=&folder=hosts&paused=true\
                &file=name%3A+disk%0Arules%3A%0A++-+alert%3A+DiskFull%0A++++expr%3A+up+%3D%3D+0%0A";
    assert_eq!(send(&pool, "user", "/alerting/import", Some(file)).await.0, 403);
    let (status, location, html) = send(&pool, "superadmin", "/alerting/import", Some(file)).await;
    assert_eq!((status, location.as_str()), (303, "/alerting"), "{html}");
    let rules = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(
        (&rules[0]["title"], &rules[0]["isPaused"]),
        (&json!("DiskFull"), &json!(true))
    );
}

#[sqlx::test]
async fn rules_of_a_data_source_are_imported_into_a_folder_per_file(pool: PgPool) {
    let ruler = axum::Router::new().route(
        "/api/v1/rules",
        axum::routing::get(|| async {
            axum::Json(json!({ "status": "success", "data": { "groups": [{
                "name": "disk", "file": "/etc/prometheus/hosts.yml", "interval": 120.0,
                "rules": [{ "type": "alerting", "name": "DiskFull", "query": "up == 0", "duration": 300.0,
                    "labels": { "team": "ops" }, "annotations": {} }]
            }] } }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, ruler).await.unwrap() });
    let source = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "url": url });
    api(&pool, "POST", "/api/datasources", source).await;

    let posted = "source=prom&target=&folder=&file=&paused=true&from=source";
    assert_eq!(send(&pool, "user", "/alerting/import", Some(posted)).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", "/alerting/import", Some(posted)).await;
    assert_eq!(status, 303, "{html}");
    let rule = call(&pool, "GET", RULES, ADMIN, None).await.1[0].clone();
    assert_eq!(
        (&rule["title"], &rule["ruleGroup"]),
        (&json!("DiskFull"), &json!("disk"))
    );
    assert_eq!((&rule["for"], &rule["isPaused"]), (&json!("300s"), &json!(true)));
    let folders = call(&pool, "GET", "/api/folders", ADMIN, None).await.1;
    assert_eq!(folders[0]["title"], "hosts");
}

#[sqlx::test]
async fn an_alertmanager_configuration_is_added_next_to_what_exists(pool: PgPool) {
    let post = async |config: &str| {
        let encoded: String = config.bytes().map(|b| format!("%{b:02X}")).collect();
        let form = format!("label=source&value=am&config={encoded}");
        send(&pool, "superadmin", "/alerting/import/alertmanager", Some(&form)).await
    };
    let good = "
route:
  receiver: hook
  routes:
    - receiver: hook
      matchers: ['severity=\"critical\"']
      mute_time_intervals: [weekend]
receivers:
  - name: hook
    webhook_configs: [{ url: 'http://h/x', http_config: { basic_auth: { username: u, password: s3cret } } }]
time_intervals:
  - name: weekend
    time_intervals: [{ weekdays: [saturday, sunday] }]
";
    let points = "/api/v1/provisioning/contact-points";
    for bad in [
        "route: { receiver: a }\ninhibit_rules: [{}]",
        "receivers: [{ name: a, webhook_configs: [{ url: 'http://h', secret_thing: 1 }] }]",
        // The policy names a receiver that is not there, after the contact point was made.
        "route: { receiver: nobody }\nreceivers: [{ name: a, webhook_configs: [{ url: 'http://h' }] }]",
    ] {
        let (status, _, html) = post(bad).await;
        assert_eq!(status, 400, "{bad}: {html}");
        assert_eq!(call(&pool, "GET", points, ADMIN, None).await.1, json!([]), "{bad}");
    }
    assert_eq!(
        send(
            &pool,
            "user",
            "/alerting/import/alertmanager",
            Some("label=a&value=b&config=x")
        )
        .await
        .0,
        403
    );

    let (status, location, html) = post(good).await;
    assert_eq!((status, location.as_str()), (303, "/alerting/policies"), "{html}");
    let saved = call(&pool, "GET", points, ADMIN, None).await.1;
    assert_eq!(saved[0]["settings"]["password"], "[REDACTED]");
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    assert_eq!(tree["routes"][0]["object_matchers"], json!([["source", "=", "am"]]));
    assert_eq!(
        tree["routes"][0]["routes"][0]["object_matchers"],
        json!([["severity", "=", "critical"]])
    );
    // Again, under other names, so that nothing is overwritten.
    assert_eq!(post(good).await.0, 303);
    let saved = call(&pool, "GET", points, ADMIN, None).await.1;
    let names: Vec<&str> = saved
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, ["hook", "hook_am"]);
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    let inner = &tree["routes"][0]["routes"][0];
    assert_eq!(tree["routes"][0]["receiver"], "hook_am", "{tree}");
    assert_eq!(inner["mute_time_intervals"], json!(["weekend_am"]), "{tree}");
}

#[sqlx::test]
async fn oauth2_takes_the_api_shape_and_a_proxy(pool: PgPool) {
    let api_path = "/api/v1/provisioning/contact-points";
    let point = |proxy: &str| {
        json!({ "name": "api", "type": "webhook", "settings": { "url": "https://hooks.example/y", "http_config": {
            "oauth2": { "client_id": "id", "client_secret": "oauth-secret", "token_url": "https://id.example/token",
                "proxy_config": { "proxy_url": proxy, "no_proxy": "example.com" } } } } })
    };
    let bad = call(
        &pool,
        "POST",
        api_path,
        ADMIN,
        Some(point("http://me:pw@proxy.example")),
    )
    .await;
    assert_eq!(bad.0, 400, "{}", bad.1);
    let (status, made) = call(&pool, "POST", api_path, ADMIN, Some(point("http://proxy.example:3128"))).await;
    assert_eq!(status, 202, "{made}");
    assert_eq!(made["settings"]["oauth2"]["proxy_config"]["no_proxy"], "example.com");
    assert_eq!(made["settings"]["oauth2.client_secret"], "[REDACTED]");
    // A new proxy would be handed the stored secret.
    let mut moved = made.clone();
    moved["settings"]["oauth2"]["proxy_config"]["proxy_url"] = json!("http://other.example:3128");
    let path = format!("{api_path}/{}", made["uid"].as_str().unwrap());
    assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(moved)).await.0, 400);
}

#[sqlx::test]
async fn a_group_is_made_to_run_one_rule_after_another(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "one", "One").await;
    let posted = "folder=infra&group=disk&action=sequence&on=true";
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(posted)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/alerting/groups", None).await;
    assert!(html.contains("recording rules first"), "{html}");
    crate::alerting::evaluator::tick(&pool, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(send(&pool, "user", "/alerting/groups", Some(posted)).await.0, 403);
}

/// One rule as the API takes it.
fn rule(title: &str, labels: Value, extra: Value) -> Value {
    let mut rule = json!({
        "folderUID": "infra", "ruleGroup": "disk", "title": title, "condition": "A",
        "data": [{ "refId": "A", "datasourceUid": "test", "relativeTimeRange": { "from": 600, "to": 0 },
            "model": { "scenarioId": "csv_metric_values", "stringInput": "1" } }],
        "noDataState": "NoData", "execErrState": "Error", "for": "0s",
        "labels": labels, "annotations": { "summary": "Full" }
    });
    for (key, value) in extra.as_object().unwrap() {
        rule[key] = value.clone();
    }
    rule
}

#[sqlx::test]
async fn a_rule_without_the_required_labels_is_refused(pool: PgPool) {
    setup(&pool).await;
    let path = "/alerting/requirements";
    let posted = "labels=team&annotations=summary";
    assert_eq!(send(&pool, "superadmin", path, Some(posted)).await.0, 303);
    let bare = rule("Bare", json!({}), json!({}));
    let (status, said) = call(&pool, "POST", RULES, ADMIN, Some(bare)).await;
    assert!(
        status == 400 && said.to_string().contains("need the label team"),
        "{said}"
    );
    let full = rule("Full", json!({ "team": "db" }), json!({}));
    assert_eq!(call(&pool, "POST", RULES, ADMIN, Some(full)).await.0, 201);
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
}

#[sqlx::test]
async fn a_rule_names_the_policy_tree_its_alerts_go_through(pool: PgPool) {
    setup(&pool).await;
    for name in ["main", "own"] {
        let contact = json!({ "name": name, "type": "webhook", "settings": { "url": "http://x.test" } });
        api(&pool, "POST", "/api/v1/provisioning/contact-points", contact).await;
    }
    api(
        &pool,
        "PUT",
        "/api/v1/provisioning/policies",
        json!({ "receiver": "main" }),
    )
    .await;
    let path = "/api/v1/provisioning/policy-trees/db";
    api(&pool, "PUT", path, json!({ "receiver": "own" })).await;
    let posted = rule(
        "Load",
        json!({}),
        json!({ "notification_settings": { "policy": "db" } }),
    );
    api(&pool, "POST", RULES, posted).await;
    let rules = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(rules[0]["notification_settings"], json!({ "policy": "db" }));
    crate::alerting::evaluator::tick(&pool, chrono::Utc::now())
        .await
        .unwrap();
    let found = call(
        &pool,
        "GET",
        "/api/alertmanager/grafana/api/v2/alerts/groups",
        ADMIN,
        None,
    )
    .await
    .1;
    assert_eq!(found[0]["receiver"]["name"], "own", "{found}");

    assert_eq!(call(&pool, "DELETE", path, ADMIN, None).await.0, 409);
}

#[sqlx::test]
async fn an_alertmanager_configuration_is_imported_through_the_conversion_api(pool: PgPool) {
    let config = "route: { receiver: team }\nreceivers: [{ name: team, webhook_configs: [{ url: 'http://x.test' }] }]";
    let body = json!({ "alertmanager_config": config });
    let path = "/api/convert/api/v1/alerts";
    // Without a matcher or a name there is nothing to pick the policy by.
    assert_eq!(call(&pool, "POST", path, ADMIN, Some(body.clone())).await.0, 400);
    let request = json!({ "alertmanager_config": config, "template_files": { "a": "b" } });
    assert_eq!(call(&pool, "POST", path, ADMIN, Some(request)).await.0, 400);
}

#[sqlx::test]
async fn earlier_notification_settings_are_listed_and_restored(pool: PgPool) {
    let timings = "/api/v1/provisioning/mute-timings";
    for name in ["nights", "weekends"] {
        api(
            &pool,
            "POST",
            timings,
            json!({ "name": name, "time_intervals": [{ "weekdays": ["monday"] }] }),
        )
        .await;
    }
    let path = "/api/alertmanager/grafana/config/history";
    let found = call(&pool, "GET", path, ADMIN, None).await.1;
    assert_eq!(found.as_array().map(Vec::len), Some(2), "{found}");
    let first = found[1]["id"].as_i64().unwrap();
    api(&pool, "POST", &format!("{path}/{first}/_activate"), Value::Null).await;
    let names = call(&pool, "GET", timings, ADMIN, None).await.1;
    assert_eq!(
        (names.as_array().map(Vec::len), &names[0]["name"]),
        (Some(1), &json!("nights"))
    );
    let after = call(&pool, "GET", path, ADMIN, None).await.1;
    assert_eq!(after.as_array().map(Vec::len), Some(3), "{after}");
}

#[sqlx::test]
async fn data_source_switches_start_from_the_server_settings(pool: PgPool) {
    let prom = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "access": "proxy", "url": "http://127.0.0.1:9",
            "jsonData": { "alertmanagerUid": "am" } });
    api(&pool, "POST", "/api/datasources", prom).await;
    let am =
        json!({ "name": "Pager", "uid": "am", "type": "alertmanager", "access": "proxy", "url": "http://127.0.0.1:9" });
    api(&pool, "POST", "/api/datasources", am).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/sources", None).await;
    assert!(
        html.contains("/sources/edit/am\"") && html.contains(">Pager</a>"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/sources/edit/prom", None).await;
    assert!(html.contains("name=\"manageAlerts\" checked"), "{html}");
    sqlx::query(
        "INSERT INTO server_setting (key, value) VALUES ('datasources.default_manage_alerts_ui_toggle', 'false')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, _, html) = send(&pool, "superadmin", "/sources/edit/prom", None).await;
    assert!(html.contains("name=\"manageAlerts\">"), "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/alerting/sources", None).await;
    assert!(!html.contains(">Prom<"), "{html}");
}

#[sqlx::test]
async fn a_key_rotation_leaves_no_settings_sealed_with_the_old_key(pool: PgPool) {
    let contacts = "/api/v1/provisioning/contact-points";
    let hook = json!({ "name": "hook", "type": "webhook", "settings": { "url": "http://x.test", "password": "p" } });
    api(&pool, "POST", contacts, hook).await;
    let timing = json!({ "name": "nights", "time_intervals": [{ "weekdays": ["monday"] }] });
    api(&pool, "POST", "/api/v1/provisioning/mute-timings", timing).await;
    let count = "SELECT count(*) FROM alert_configuration_history";
    let before: i64 = sqlx::query_scalar(count).fetch_one(&pool).await.unwrap();
    assert_eq!(before, 2);
    // The key the tests seal with.
    let current = "test-key-test-key-test-key-test-key";
    crate::data::rotate_key(&pool, current, &"n".repeat(40)).await.unwrap();
    let after: i64 = sqlx::query_scalar(count).fetch_one(&pool).await.unwrap();
    assert_eq!(after, 1);
}

#[sqlx::test]
async fn notification_history_can_be_filtered_to_one_rule(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk full").await;
    add(&pool, "lag", "Replica lag").await;
    sqlx::query("INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) VALUES (1, now(), 'ops', 'hook', 'firing', $1, '')")
        .bind(json!([
            {"status": "firing", "labels": {"alertname": "Disk full"}, "url": "/alerting/rules/full"},
            {"status": "firing", "labels": {"alertname": "Replica lag"}, "url": "/alerting/rules/lag"}
        ]))
        .execute(&pool).await.unwrap();
    let (status, history) = call(&pool, "GET", "/api/v1/notifications/history?rule=full", ADMIN, None).await;
    assert_eq!(status, 200);
    assert_eq!(history[0]["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(history[0]["alerts"][0]["labels"]["alertname"], "Disk full");
}

#[sqlx::test]
async fn nested_webhook_secrets_are_sealed(pool: PgPool) {
    let api_path = "/api/v1/provisioning/contact-points";
    let nested = json!({ "name": "api", "type": "webhook", "settings": { "url": "https://hooks.example/y",
        "oauth2": { "client_id": "id", "client_secret": "oauth-secret", "token_url": "https://id.example/token",
            "tls_config": { "clientCertificate": "CERT", "clientKey": "private-key" } } } });
    let (status, made) = call(&pool, "POST", api_path, ADMIN, Some(nested)).await;
    assert_eq!(status, 202, "{made}");
    assert_eq!(made["settings"]["oauth2.client_secret"], "[REDACTED]");
    assert_eq!(made["settings"]["oauth2.tls_config.clientKey"], "[REDACTED]");
    let plain: Vec<String> = sqlx::query_scalar("SELECT settings::text FROM contact_point")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        !plain.concat().contains("private-key") && !plain.concat().contains("oauth-secret"),
        "{plain:?}"
    );
}

#[sqlx::test]
async fn the_start_page_lists_what_fires(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    sqlx::query(
        "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries)
         SELECT org_id, uid, 'a', '{\"host\": \"a\"}', '{\"state\": \"Firing\", \"since\": 1798092000}', 1, '', 0, '{}'
         FROM alert_rule WHERE uid = 'full'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, _, html) = send(&pool, "user", "/", None).await;
    assert!(
        html.contains("Broken now") && html.contains("host=a") && !html.contains("<full>"),
        "{html}"
    );
    sqlx::query("DELETE FROM alert_instance").execute(&pool).await.unwrap();
    let (_, _, html) = send(&pool, "user", "/", None).await;
    assert!(html.contains("Nothing fires right now"), "{html}");
}
