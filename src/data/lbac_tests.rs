//! Label rules on every way to a data source, against a stub server and throwaway databases.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, Uri, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::query::{Range, run_queries};
use crate::{AppState, sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");
const USER: Option<&str> = Some("user");

type Seen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// A server that notes each request with its label policy headers, and answers like all three.
async fn stub() -> (String, Seen) {
    let seen = Seen::default();
    let log = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let policies = headers
            .get_all("x-prom-label-policy")
            .iter()
            .map(|v| v.to_str().unwrap_or("?").to_owned())
            .collect();
        log.lock().unwrap().push((uri.path().to_owned(), policies));
        async move {
            axum::Json(
                json!({ "status": "success", "traces": [], "data": { "resultType": "vector",
                "result": [{ "metric": {}, "value": [1_700_000_000, "1"] }] } }),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn last(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().last().expect("nothing was asked").1.clone()
}

fn count(seen: &Seen) -> usize {
    seen.lock().unwrap().len()
}

/// A source with a tenant, and a header of its own that tries to widen the rules.
async fn source(pool: &PgPool, uid: &str, kind: &str, url: &str) {
    let body = json!({ "name": uid, "uid": uid, "type": kind, "url": url,
        "basicAuth": true, "basicAuthUser": "42", "secureJsonData": {
            "basicAuthPassword": "p", "httpHeaderValue1": "42:%7B%7D" },
        "jsonData": { "httpHeaderName1": "X-Prom-Label-Policy" } });
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
}

/// A team with `user@example.com` in it if `member`. Returns its uid.
async fn team(pool: &PgPool, name: &str, member: bool) -> String {
    // The account exists once it has signed in.
    call(pool, "GET", "/api/datasources", USER, None).await;
    let (status, out) = call(pool, "POST", "/api/teams", ADMIN, Some(json!({ "name": name }))).await;
    assert_eq!(status, 200, "{out}");
    let uid = out["uid"].as_str().unwrap().to_owned();
    if member {
        sqlx::query(
            "INSERT INTO team_member (org_id, team_id, account_id)
             SELECT t.org_id, t.id, a.id FROM team t, account a
             WHERE t.id::text = $1 AND a.email = 'user@example.com'",
        )
        .bind(&uid)
        .execute(pool)
        .await
        .unwrap();
    }
    uid
}

async fn put(pool: &PgPool, uid: &str, rules: Value) -> (u16, Value) {
    let path = format!("/api/datasources/uid/{uid}/lbac/teams");
    call(pool, "PUT", &path, ADMIN, Some(json!({ "rules": rules }))).await
}

async fn rule(pool: &PgPool, uid: &str, team: &str, selector: &str) {
    let (status, out) = put(pool, uid, json!([{ "teamUid": team, "rules": [selector] }])).await;
    assert_eq!(status, 200, "{out}");
}

async fn query(pool: &PgPool, role: Option<&str>, uid: &str, extra: Value) -> (u16, Value) {
    let mut query = json!({ "refId": "A", "datasource": { "uid": uid }, "expr": "up", "instant": true });
    if let (Some(query), Some(extra)) = (query.as_object_mut(), extra.as_object()) {
        query.extend(extra.clone());
    }
    let body = json!({ "from": "1700000000000", "to": "1700000060000", "queries": [query] });
    call(pool, "POST", "/api/ds/query", role, Some(body)).await
}

/// The status and text of a page or a proxied answer.
async fn page(pool: &PgPool, role: &str, method: &str, path: &str) -> (u16, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims))
        // What a caller sends under this name must not reach the source.
        .header("x-prom-label-policy", "42:%7B%7D")
        .header(header::ACCEPT, "*/*")
        .body(Body::empty())
        .unwrap();
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let response = crate::app(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

const DEV: &str = r#"{namespace="dev"}"#;
const DEV_HEADER: &str = "42:%7Bnamespace%3D%22dev%22%7D";
const OPS_HEADER: &str = "42:%7Bnamespace%3D%22ops%22%7D";
/// The header the source stores, the only one on a request that no rule limits.
const UNLIMITED: &str = "42:%7B%7D";

#[sqlx::test]
async fn the_api_reads_and_replaces_rules_and_checks_them(pool: PgPool) {
    source(&pool, "p", "prometheus", "http://10.0.0.1:9090").await;
    let dev = team(&pool, "dev", true).await;
    let path = "/api/datasources/uid/p/lbac/teams";
    // The rules name what other teams may see, so only those who may change them read them.
    assert_eq!(call(&pool, "GET", path, USER, None).await.0, 403);
    assert_eq!(call(&pool, "GET", path, ADMIN, None).await.1, json!({ "rules": [] }));

    let (status, out) = put(&pool, "p", json!([{ "teamUid": dev, "rules": [DEV] }])).await;
    assert_eq!(status, 200, "{out}");
    let listed = json!([{ "teamUid": dev, "teamId": dev, "rules": [DEV] }]);
    assert_eq!(out["rules"], listed);
    assert_eq!(call(&pool, "GET", path, ADMIN, None).await.1["rules"], listed);

    // Only the Admin permission on the source may change them.
    let body = json!({ "rules": [] });
    assert_eq!(call(&pool, "PUT", path, USER, Some(body.clone())).await.0, 403);
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE role = 'Viewer'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(call(&pool, "PUT", path, USER, Some(body)).await.0, 403);

    for wrong in [
        json!([{ "teamUid": "999999", "rules": [DEV] }]),
        json!([{ "teamUid": dev, "rules": ["namespace=dev"] }]),
        json!([{ "teamUid": dev, "teamId": "1x", "rules": [DEV] }]),
        json!([{ "teamUid": dev, "rules": [DEV] }, { "teamId": dev, "rules": [DEV] }]),
    ] {
        assert_eq!(put(&pool, "p", wrong.clone()).await.0, 400, "{wrong}");
    }
    // The rules stay when the source is changed, and its type cannot change under them.
    let change = json!({ "name": "p", "type": "testdata", "url": "http://10.0.0.1:9090",
        "secureJsonData": { "basicAuthPassword": "p", "httpHeaderValue1": "x" } });
    let (status, out) = call(&pool, "PUT", "/api/datasources/uid/p", ADMIN, Some(change)).await;
    assert_eq!(status, 400, "{out}");
    assert_eq!(out["message"], "Remove the label rules before changing the type");

    assert_eq!(put(&pool, "p", json!([])).await.0, 200);
    assert_eq!(call(&pool, "GET", path, ADMIN, None).await.1, json!({ "rules": [] }));
}

#[sqlx::test]
async fn a_source_that_cannot_enforce_a_rule_refuses_it(pool: PgPool) {
    let dev = team(&pool, "dev", true).await;
    let body = json!({ "name": "t", "uid": "t", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let (status, out) = put(&pool, "t", json!([{ "teamUid": dev, "rules": [DEV] }])).await;
    assert_eq!(status, 400, "{out}");
    assert!(out["message"].as_str().unwrap().contains("cannot enforce"), "{out}");

    let body = json!({ "name": "bare", "uid": "bare", "type": "loki", "url": "http://10.0.0.1:3100" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let (status, out) = put(&pool, "bare", json!([{ "teamUid": dev, "rules": [DEV] }])).await;
    assert_eq!(status, 400, "{out}");
    assert!(out["message"].as_str().unwrap().contains("tenant"), "{out}");
}

/// The write guard and provisioning: files go through the same create and update.
#[sqlx::test]
async fn rules_cannot_be_written_into_json_data(pool: PgPool) {
    let headers = json!({ "headers": { "1": [{ "header": "X-Prom-Label-Policy", "value": "1:{}" }] } });
    let body = json!({ "name": "p", "uid": "p", "type": "prometheus", "url": "http://10.0.0.1:9090",
        "jsonData": { "teamHttpHeaders": headers } });
    assert_eq!(
        call(&pool, "POST", "/api/datasources", ADMIN, Some(body.clone()))
            .await
            .0,
        403
    );
    source(&pool, "q", "prometheus", "http://10.0.0.1:9090").await;
    let mut change = body;
    change["name"] = json!("q");
    change["secureJsonData"] = json!({ "basicAuthPassword": "p" });
    assert_eq!(
        call(&pool, "PUT", "/api/datasources/uid/q", ADMIN, Some(change))
            .await
            .0,
        403
    );

    // What an older row carries is not a second place to read rules from.
    sqlx::query("UPDATE data_source SET json_data = json_data || $1")
        .bind(json!({ "teamHttpHeaders": headers }))
        .execute(&pool)
        .await
        .unwrap();
    let path = "/api/datasources/uid/q/lbac/teams";
    assert_eq!(call(&pool, "GET", path, ADMIN, None).await.1, json!({ "rules": [] }));
}

#[sqlx::test]
async fn queries_carry_the_union_of_the_teams_rules(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    let ops = team(&pool, "ops", true).await;
    let other = team(&pool, "other", false).await;
    let rules = json!([
        { "teamUid": dev, "rules": [DEV] },
        { "teamUid": ops, "rules": [r#"{namespace="ops"}"#, DEV] },
        { "teamUid": other, "rules": [r#"{namespace="other"}"#] },
    ]);
    assert_eq!(put(&pool, "p", rules).await.0, 200);

    let (status, out) = query(&pool, USER, "p", json!({})).await;
    assert_eq!(status, 200, "{out}");
    // The stored header of the source is gone, the member's two teams are joined.
    assert_eq!(last(&seen), [DEV_HEADER, OPS_HEADER]);

    // As upstream, someone in no team with a rule is not limited: only their own header goes.
    query(&pool, ADMIN, "p", json!({})).await;
    assert_eq!(last(&seen), [UNLIMITED]);
}

#[sqlx::test]
async fn loki_and_tempo_queries_and_the_explore_stream_carry_the_rules(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "l", "loki", &url).await;
    source(&pool, "t", "tempo", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "l", &dev, DEV).await;
    rule(&pool, "t", &dev, r#"{resource.env="dev"}"#).await;
    let tempo = "42:%7Bresource.env%3D%22dev%22%7D";

    query(&pool, USER, "l", json!({ "expr": "{app=\"a\"}" })).await;
    assert_eq!(last(&seen), [DEV_HEADER]);
    query(&pool, USER, "t", json!({ "queryType": "traceql", "query": "{}" })).await;
    assert_eq!(last(&seen), [tempo]);

    let before = count(&seen);
    let path = "/explore/stream?source=t&q=%7B%7D&from=1700000000000&to=1700000060000&part=0";
    let (status, html) = page(&pool, "user", "GET", path).await;
    assert_eq!(status, 200, "{html}");
    assert!(count(&seen) > before, "{html}");
    assert_eq!(last(&seen), [tempo]);
}

#[sqlx::test]
async fn the_proxy_and_resources_send_the_rules_and_only_pass_reads(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "p", &dev, DEV).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE role = 'Viewer'")
        .execute(&pool)
        .await
        .unwrap();

    for path in [
        "/api/datasources/proxy/uid/p/api/v1/query?query=up",
        "/api/datasources/uid/p/resources/api/v1/labels",
        "/api/datasources/uid/p/resources/api/v1/label/job/values",
    ] {
        let (status, body) = page(&pool, "user", "GET", path).await;
        assert_eq!(status, 200, "{path} {body}");
        assert_eq!(last(&seen), [DEV_HEADER], "{path}");
    }
    let before = count(&seen);
    for (method, path) in [
        ("GET", "/api/datasources/proxy/uid/p/api/v1/rules"),
        ("GET", "/api/datasources/proxy/uid/p/federate?match[]=up"),
        ("GET", "/api/datasources/uid/p/resources/api/v1/alerts"),
        (
            "GET",
            "/api/datasources/proxy/uid/p/api/v1/label/..%2F..%2Frules/values",
        ),
        ("POST", "/api/datasources/proxy/uid/p/api/v1/admin/tsdb/delete_series"),
        ("DELETE", "/api/datasources/proxy/uid/p/api/v1/series"),
    ] {
        let (status, body) = page(&pool, "user", method, path).await;
        assert!(status >= 400, "{method} {path} {status} {body}");
    }
    assert_eq!(count(&seen), before, "a refused request reached the source");
}

#[sqlx::test]
async fn kept_answers_are_not_shared_between_rules(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "kept", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "kept", &dev, DEV).await;
    let enable = "/api/datasources/kept/cache/enable";
    assert_eq!(call(&pool, "POST", enable, ADMIN, None).await.0, 200);

    query(&pool, ADMIN, "kept", json!({})).await;
    let asked = count(&seen);
    query(&pool, USER, "kept", json!({})).await;
    assert_eq!(count(&seen), asked + 1, "the unlimited answer was reused");
    assert_eq!(last(&seen), [DEV_HEADER]);
    query(&pool, USER, "kept", json!({})).await;
    assert_eq!(count(&seen), asked + 1, "the same rules share an answer");

    rule(&pool, "kept", &dev, r#"{namespace="ops"}"#).await;
    query(&pool, USER, "kept", json!({})).await;
    assert_eq!(last(&seen), [OPS_HEADER]);

    let resource = "/api/datasources/uid/kept/resources/api/v1/labels";
    page(&pool, "superadmin", "GET", resource).await;
    let asked = count(&seen);
    page(&pool, "user", "GET", resource).await;
    assert_eq!(count(&seen), asked + 1);
    assert_eq!(last(&seen), [OPS_HEADER]);
}

/// Without a person and outside the schedulers, nothing leaves.
#[sqlx::test]
async fn nobody_in_particular_gets_nothing(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "p", &dev, DEV).await;
    let org: i64 = sqlx::query_scalar("SELECT org_id FROM data_source WHERE uid = 'p'")
        .fetch_one(&pool)
        .await
        .unwrap();

    let queries = vec![json!({ "refId": "A", "datasource": { "uid": "p" }, "expr": "up" })];
    let range = Range { from: 0, to: 60_000 };
    let results = run_queries(&pool, org, queries, range).await.unwrap();
    let error = results["A"].as_ref().unwrap_err();
    assert!(error.contains("signed-in person"), "{error}");
    let looked_up = super::lookup(&pool, org, "p", "api/v1/labels").await;
    assert!(looked_up.unwrap_err().contains("signed-in person"));
    let samples = super::remote_write::write(&pool, org, "p", &[(Default::default(), 1.0)], 0).await;
    assert!(samples.is_err());
    assert_eq!(count(&seen), 0, "a request left without rules");
}

#[sqlx::test]
async fn dashboards_keep_the_rules_and_public_ones_show_nothing(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "p", &dev, DEV).await;
    let board = json!({ "dashboard": { "uid": "b", "title": "B", "panels": [{ "id": 1, "type": "timeseries",
        "title": "Up", "datasource": { "uid": "p" }, "targets": [{ "refId": "A", "expr": "up" }],
        "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 } }] } });
    let (status, out) = call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await;
    assert_eq!(status, 200, "{out}");

    let (status, html) = page(&pool, "user", "GET", "/d/b").await;
    assert_eq!(status, 200, "{html}");
    assert!(count(&seen) > 0, "{html}");
    assert!(seen.lock().unwrap().iter().all(|(_, policy)| policy == &[DEV_HEADER]));

    let path = "/api/dashboards/uid/b/public-dashboards";
    let (status, shared) = call(&pool, "POST", path, ADMIN, Some(json!({ "isEnabled": true }))).await;
    assert_eq!(status, 200, "{shared}");
    let token = shared["accessToken"].as_str().unwrap();
    let before = count(&seen);
    let path = format!("/api/public/dashboards/{token}/panels/1/query");
    let (_, out) = call(&pool, "POST", &path, None, Some(json!({}))).await;
    // Visitors are not told why.
    assert!(out.to_string().contains("The query failed"), "{out}");
    assert_eq!(count(&seen), before);
}

/// A rule that reads `source`, recording into it when `record` is set.
fn alert_rule(uid: &str, source: &str, record: bool) -> Value {
    let mut rule = json!({ "uid": uid, "folderUID": "f", "ruleGroup": "g", "title": uid, "condition": "B",
        "data": [{ "refId": "A", "datasourceUid": source, "model": { "expr": "up", "instant": true },
            "relativeTimeRange": { "from": 600, "to": 0 } },
            { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }],
        "noDataState": "OK", "execErrState": "OK", "for": "0s" });
    if record {
        rule["record"] = json!({ "metric": "recorded", "from": "A", "target_datasource_uid": source });
    }
    rule
}

async fn folder(pool: &PgPool) {
    let body = json!({ "uid": "f", "title": "F" });
    assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
}

const RULES: &str = "/api/v1/provisioning/alert-rules";

#[sqlx::test]
async fn the_evaluator_reads_and_records_a_ruled_source_in_full(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "p", &dev, DEV).await;
    folder(&pool).await;
    for body in [alert_rule("alert", "p", false), alert_rule("record", "p", true)] {
        let (status, out) = call(&pool, "POST", RULES, ADMIN, Some(body)).await;
        assert!(status < 300, "{out}");
    }
    crate::alerting::evaluator::tick(&pool, chrono::Utc::now())
        .await
        .unwrap();

    let errors: Vec<String> = sqlx::query_scalar("SELECT error FROM alert_rule ORDER BY uid")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(errors, ["", ""]);
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|(path, _)| path == "/api/v1/write"), "{seen:?}");
    assert!(seen.iter().all(|(_, policy)| policy == &[UNLIMITED]), "{seen:?}");
}

#[sqlx::test]
async fn a_limited_person_may_not_save_what_the_server_reads_in_full(pool: PgPool) {
    source(&pool, "p", "prometheus", "http://10.0.0.1:9090").await;
    let dev = team(&pool, "dev", true).await;
    folder(&pool).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE role = 'Viewer'")
        .execute(&pool)
        .await
        .unwrap();
    // Before there is a rule the editor saves it.
    let (status, out) = call(&pool, "POST", RULES, USER, Some(alert_rule("a", "p", false))).await;
    assert!(status < 300, "{out}");
    rule(&pool, "p", &dev, DEV).await;

    let refused = "Label rules limit what you see of p, so you may not save a rule that reads it";
    for (method, path, body) in [
        ("POST", RULES.to_owned(), alert_rule("b", "p", false)),
        ("POST", RULES.to_owned(), alert_rule("c", "p", true)),
        ("PUT", format!("{RULES}/a"), alert_rule("a", "p", false)),
        (
            "PUT",
            "/api/v1/provisioning/folder/f/rule-groups/g".to_owned(),
            json!({ "title": "g", "folderUid": "f", "interval": 60, "rules": [alert_rule("a", "p", false)] }),
        ),
    ] {
        let (status, out) = call(&pool, method, &path, USER, Some(body)).await;
        assert_eq!(
            (status, out["message"].as_str()),
            (403, Some(refused)),
            "{method} {path}"
        );
    }
    // Restoring and importing go through the same functions.
    let (status, out) = call(
        &pool,
        "PUT",
        &format!("{RULES}/a"),
        ADMIN,
        Some(alert_rule("a", "p", false)),
    )
    .await;
    assert!(status < 300, "{out}");

    let board = json!({ "dashboard": { "uid": "m", "title": "Mailed" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", USER, Some(board.clone()))
            .await
            .0,
        200
    );
    let report = json!({ "name": "W", "recipients": "a@example.com", "dashboards": [{ "dashboard": { "uid": "m" } }],
        "schedule": { "frequency": "weekly", "startDate": "2030-01-01T00:00:00Z" } });
    let (status, out) = call(&pool, "POST", "/api/reports", ADMIN, Some(report)).await;
    assert_eq!(status, 200, "{out}");
    let mut change = board;
    change["overwrite"] = json!(true);
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", USER, Some(change.clone()))
            .await
            .0,
        403
    );
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(change)).await.0,
        200
    );
}

#[sqlx::test]
async fn the_report_scheduler_reads_a_ruled_source_in_full(pool: PgPool) {
    let (url, seen) = stub().await;
    source(&pool, "p", "prometheus", &url).await;
    let dev = team(&pool, "dev", true).await;
    rule(&pool, "p", &dev, DEV).await;
    let board = json!({ "dashboard": { "uid": "b", "title": "B", "panels": [{ "id": 1, "type": "timeseries",
        "title": "Up", "datasource": { "uid": "p" }, "targets": [{ "refId": "A", "expr": "up" }] }] } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await.0,
        200
    );
    let report = json!({ "name": "W", "recipients": "a@example.com", "formats": ["pdf"],
        "dashboards": [{ "dashboard": { "uid": "b" } }],
        "schedule": { "frequency": "weekly", "startDate": "2030-01-01T00:00:00Z" } });
    let (status, out) = call(&pool, "POST", "/api/reports", ADMIN, Some(report)).await;
    assert_eq!(status, 200, "{out}");
    sqlx::query("UPDATE report SET next_run = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();

    let before = count(&seen);
    crate::reports::send_due(&pool, |_| async { Ok(()) }).await.unwrap();
    assert!(count(&seen) > before);
    assert_eq!(last(&seen), [UNLIMITED]);
    let error: Option<String> = sqlx::query_scalar("SELECT last_error FROM report")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(error, None);
}
