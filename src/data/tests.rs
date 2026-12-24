//! The data area through the HTTP router, against stub servers and throwaway databases.

use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, Uri},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");

async fn create(pool: &PgPool, body: Value) -> String {
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
    out["datasource"]["uid"].as_str().unwrap().to_owned()
}

async fn query(pool: &PgPool, queries: Value) -> (u16, Value) {
    let body = json!({ "from": "1700000000000", "to": "1700000060000", "queries": queries });
    call(pool, "POST", "/api/ds/query", ADMIN, Some(body)).await
}

/// Column values of the first frame of one result.
fn values(body: &Value, ref_id: &str) -> Value {
    body["results"][ref_id]["frames"][0]["data"]["values"].clone()
}

async fn other_org(pool: &PgPool) {
    let (_, org) = call(pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" }))).await;
    let path = format!("/api/user/using/{}", org["orgId"]);
    assert_eq!(call(pool, "POST", &path, ADMIN, None).await.0, 200);
}

/// A server that records each request and always answers with `reply`.
async fn stub(reply: Value) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
        let tenant = headers.get("x-scope-orgid").and_then(|v| v.to_str().ok()).unwrap_or("");
        let body = String::from_utf8_lossy(&body);
        log.lock()
            .unwrap()
            .push(format!("{uri} {body} auth={auth} tenant={tenant}"));
        let reply = reply.clone();
        async move { axum::Json(reply) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

#[sqlx::test]
async fn crud_keeps_credentials_encrypted_and_private(pool: PgPool) {
    let uid = create(
        &pool,
        json!({ "name": "Prom", "type": "prometheus", "url": "http://10.0.0.1:9090", "isDefault": true,
                "basicAuth": true, "basicAuthUser": "u", "secureJsonData": { "basicAuthPassword": "s3cret-pw" } }),
    )
    .await;
    let path = format!("/api/datasources/uid/{uid}");

    let (status, one) = call(&pool, "GET", &path, ADMIN, None).await;
    assert_eq!(status, 200);
    assert_eq!(one["secureJsonFields"], json!({ "basicAuthPassword": true }));
    let list = call(&pool, "GET", "/api/datasources", ADMIN, None).await.1;
    assert_eq!(list[0]["uid"], json!(uid));
    assert!(!format!("{one}{list}").contains("s3cret-pw"));
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secrets FROM data_source")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("s3cret-pw"));

    let by_name = call(&pool, "GET", "/api/datasources/name/Prom", ADMIN, None).await.1;
    assert_eq!(by_name["uid"], json!(uid));
    let id = call(&pool, "GET", "/api/datasources/id/Prom", ADMIN, None).await.1;
    assert_eq!(id["id"], one["id"]);

    // An update without secureJsonData keeps the stored secret.
    let mut change = json!({ "name": "Prom 2", "type": "prometheus", "url": "http://10.0.0.1:9090" });
    let (status, out) = call(&pool, "PUT", &path, ADMIN, Some(change.clone())).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        out["datasource"]["secureJsonFields"],
        json!({ "basicAuthPassword": true })
    );
    assert_eq!(out["datasource"]["version"], 2);

    // Pointing it elsewhere drops the secret, so an editor cannot send it to their own server.
    change["url"] = json!("http://10.0.0.2:9090");
    let out = call(&pool, "PUT", &path, ADMIN, Some(change)).await.1;
    assert_eq!(out["datasource"]["secureJsonFields"], json!({}));

    assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 200);
    assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
    create(&pool, json!({ "name": "Again", "type": "loki" })).await;
    assert_eq!(
        call(&pool, "DELETE", "/api/datasources/name/Again", ADMIN, None)
            .await
            .0,
        200
    );
}

#[sqlx::test]
async fn writes_need_an_editor_and_input_is_checked(pool: PgPool) {
    let body = json!({ "name": "T", "type": "testdata", "uid": "t1" });
    let viewer = call(&pool, "POST", "/api/datasources", Some("user"), Some(body.clone())).await;
    assert_eq!(viewer.0, 403);
    create(&pool, body.clone()).await;
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 409);
    let path = "/api/datasources/uid/t1";
    assert_eq!(call(&pool, "GET", path, Some("user"), None).await.0, 200);
    assert_eq!(call(&pool, "DELETE", path, Some("user"), None).await.0, 403);
    let put = json!({ "name": "T", "type": "testdata" });
    assert_eq!(call(&pool, "PUT", path, Some("user"), Some(put.clone())).await.0, 403);
    sqlx::query("UPDATE org_member SET role = 'Editor'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(call(&pool, "PUT", path, Some("user"), Some(put)).await.0, 200);

    for bad in [
        json!({ "name": " ", "type": "testdata" }),
        json!({ "name": "x", "type": "" }),
        json!({ "name": "x", "type": "loki", "uid": "a/b" }),
        json!({ "name": "x", "type": "loki", "url": "http://user:pw@host" }),
        json!({ "name": "x", "type": "loki", "url": "http://169.254.169.254/" }),
    ] {
        let (status, out) = call(&pool, "POST", "/api/datasources", ADMIN, Some(bad.clone())).await;
        assert_eq!(status, 400, "{bad} {out}");
    }
}

#[sqlx::test]
async fn another_org_gets_404_on_every_route(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    other_org(&pool).await;
    let put = json!({ "name": "T", "type": "testdata" });
    for (method, path, body) in [
        ("GET", format!("/api/datasources/uid/{uid}"), None),
        ("PUT", format!("/api/datasources/uid/{uid}"), Some(put)),
        ("DELETE", format!("/api/datasources/uid/{uid}"), None),
        ("GET", format!("/api/datasources/uid/{uid}/health"), None),
        ("GET", "/api/datasources/name/T".into(), None),
        ("DELETE", "/api/datasources/name/T".into(), None),
        ("GET", "/api/datasources/id/T".into(), None),
    ] {
        assert_eq!(call(&pool, method, &path, ADMIN, body).await.0, 404, "{method} {path}");
    }
    assert_eq!(call(&pool, "GET", "/api/datasources", ADMIN, None).await.1, json!([]));
    let (status, _) = query(&pool, json!([{ "refId": "A", "datasource": { "uid": uid } }])).await;
    assert_eq!(status, 404);
}

#[sqlx::test]
async fn test_source_answers_health_and_queries(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "grafana-testdata-datasource" })).await;
    let health = call(&pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!((health.0, &health.1["status"]), (200, &json!("OK")));
    let ds = json!({ "uid": uid });
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": "1,2,3" },
            { "refId": "B", "datasource": ds, "maxDataPoints": 6 },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let schema = &out["results"]["A"]["frames"][0]["schema"];
    assert_eq!(schema["refId"], "A");
    assert_eq!(schema["fields"][0]["type"], "time");
    assert_eq!(schema["fields"][1]["type"], "number");
    assert_eq!(
        values(&out, "A"),
        json!([
            [1700000000000_i64, 1700000030000_i64, 1700000060000_i64],
            [1.0, 2.0, 3.0]
        ])
    );
    assert_eq!(values(&out, "B")[1].as_array().unwrap().len(), 6);
}

#[sqlx::test]
async fn expressions_reduce_math_threshold_and_resample(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ds = json!({ "uid": uid });
    let expr = json!({ "uid": "__expr__", "type": "__expr__" });
    let (status, out) = query(
        &pool,
        json!([
            // Declared before what it depends on.
            { "refId": "D", "datasource": expr, "type": "threshold", "expression": "C",
              "conditions": [{ "evaluator": { "type": "gt", "params": [20] } }] },
            { "refId": "C", "datasource": expr, "type": "math", "expression": "$B * 10 + ${B} % 2 - -1" },
            { "refId": "B", "datasource": expr, "type": "reduce", "expression": "A", "reducer": "mean" },
            { "refId": "A", "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": "1,null,5" },
            { "refId": "E", "datasource": expr, "type": "resample", "expression": "A", "window": "60s",
              "downsampler": "max", "upsampler": "pad" },
            { "refId": "F", "datasource": expr, "type": "math", "expression": "$A > 2 && !is_null($A)" },
            { "refId": "G", "datasource": expr, "type": "reduce", "expression": "A", "reducer": "count",
              "settings": { "mode": "dropNN" } },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    // A null makes the mean unknown unless the reducer is told to drop it.
    assert_eq!(values(&out, "B"), json!([[null]]));
    assert_eq!(values(&out, "G"), json!([[2.0]]));
    assert_eq!(values(&out, "C"), json!([[null]]));
    assert_eq!(values(&out, "D"), json!([[null]]));
    assert_eq!(values(&out, "E")[1], json!([1.0, 5.0]));
    assert_eq!(values(&out, "F")[1], json!([0.0, null, 1.0]));

    let (_, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": "1,3" },
            { "refId": "B", "datasource": expr, "type": "reduce", "expression": "$A", "reducer": "sum" },
            { "refId": "C", "datasource": expr, "type": "math", "expression": "$B * 10 + $B ** 2" },
            { "refId": "D", "datasource": expr, "type": "threshold", "expression": "C",
              "conditions": [{ "evaluator": { "type": "within_range", "params": [50, 60] } }] },
            { "refId": "E", "datasource": expr, "type": "math", "expression": "$A + $B" },
        ]),
    )
    .await;
    assert_eq!(values(&out, "C"), json!([[56.0]]));
    assert_eq!(values(&out, "D"), json!([[1.0]]));
    assert_eq!(values(&out, "E")[1], json!([5.0, 7.0]));
}

#[sqlx::test]
async fn bad_expressions_fail_their_own_result(pool: PgPool) {
    let expr = json!({ "uid": "__expr__" });
    let deep = "(".repeat(5000);
    for bad in ["$A +", "$Z", "$A", "nope(1)", deep.as_str()] {
        let (status, out) = query(
            &pool,
            json!([{ "refId": "A", "datasource": expr, "type": "math", "expression": bad }]),
        )
        .await;
        assert_eq!(status, 400, "{out}");
        assert!(out["results"]["A"]["error"].is_string(), "{out}");
    }
}

#[sqlx::test]
async fn prometheus_range_query_and_health(pool: PgPool) {
    let (url, seen) = stub(
        json!({ "status": "success", "data": { "resultType": "matrix", "result": [
        { "metric": { "__name__": "up", "job": "api" }, "values": [[1700000000, "1"], [1700000015.5, "NaN"]] }
    ] } }),
    )
    .await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url, "basicAuth": true, "basicAuthUser": "u",
                "secureJsonData": { "basicAuthPassword": "p" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "rate(up[$__rate_interval])",
                 "legendFormat": "job {{job}}", "intervalMs": 15000 }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let frame = &out["results"]["A"]["frames"][0];
    assert_eq!(frame["schema"]["name"], "job api");
    assert_eq!(
        frame["schema"]["fields"][1]["labels"],
        json!({ "__name__": "up", "job": "api" })
    );
    assert_eq!(
        values(&out, "A"),
        json!([[1700000000000_i64, 1700000015500_i64], [1.0, null]])
    );
    let health = call(&pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!(health.0, 200, "{}", health.1);
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains("/api/v1/query_range"), "{seen}");
    assert!(seen.contains("rate%28up%5B60s%5D%29"), "{seen}");
    assert!(seen.contains("auth=Basic dTpw"), "{seen}");
}

#[sqlx::test]
async fn loki_log_lines_with_a_custom_header(pool: PgPool) {
    let (url, seen) = stub(
        json!({ "status": "success", "data": { "resultType": "streams", "result": [
        { "stream": { "app": "web" }, "values": [["1700000001000000000", "hello"]] }
    ] } }),
    )
    .await;
    let uid = create(
        &pool,
        json!({ "name": "L", "type": "loki", "url": url, "jsonData": { "httpHeaderName1": "X-Scope-OrgID" },
                "secureJsonData": { "httpHeaderValue1": "tenant-7" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "{app=\"web\"}", "maxLines": 5 }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[1700000001000_i64], ["hello"]]));
    let health = call(&pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!(health.0, 200, "{}", health.1);
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/loki/api/v1/query_range") && seen.contains("limit=5"),
        "{seen}"
    );
    assert!(seen.contains("tenant=tenant-7"), "{seen}");
}

#[sqlx::test]
async fn upstream_failures_are_reported_without_following_redirects(pool: PgPool) {
    let app = Router::new()
        .route(
            "/big/api/v1/query_range",
            axum::routing::post(|| async { "x".repeat(17 << 20) }),
        )
        .fallback(|| async { axum::response::Redirect::temporary("http://169.254.169.254/") });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (name, path, want) in [("big", "/big", "too large"), ("moved", "", "307")] {
        let body = json!({ "name": name, "type": "prometheus", "url": format!("{url}{path}") });
        let uid = create(&pool, body).await;
        let (status, out) = query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up" }]),
        )
        .await;
        assert_eq!(status, 400, "{out}");
        let error = out["results"]["A"]["error"].as_str().unwrap();
        assert!(error.contains(want), "{error}");
    }
    // Saving refuses a blocked address, so plant one to check the guard that runs at connect time.
    let uid = create(&pool, json!({ "name": "meta", "type": "postgres" })).await;
    sqlx::query("UPDATE data_source SET url = '[fe80::1]:5432' WHERE uid = $1")
        .bind(&uid)
        .execute(&pool)
        .await
        .unwrap();
    let health = call(&pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!((health.0, &health.1["status"]), (400, &json!("ERROR")));
    assert!(
        health.1["message"].as_str().unwrap().contains("blocked"),
        "{}",
        health.1
    );
}

/// Creates a data source for the database named by a `scheme://user:password@host:port/database` URL.
async fn sql_source(pool: &PgPool, kind: &str, env: &str) -> String {
    let url = reqwest::Url::parse(&std::env::var(env).unwrap_or_else(|_| panic!("{env} is not set"))).unwrap();
    create(
        pool,
        json!({ "name": kind, "type": kind,
                "url": format!("{}:{}", url.host_str().unwrap(), url.port().unwrap()),
                "user": url.username(), "database": url.path().trim_start_matches('/'),
                "secureJsonData": { "password": url.password().unwrap_or("") } }),
    )
    .await
}

async fn check_sql(pool: &PgPool, kind: &str, env: &str, series: &str, writes: &[&str], many: &str) {
    let uid = sql_source(pool, kind, env).await;
    let ds = json!({ "uid": uid });
    let health = call(pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!(health.0, 200, "{}", health.1);

    let (status, out) = query(
        pool,
        json!([{ "refId": "A", "datasource": ds, "format": "time_series", "rawSql": series }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let frames = out["results"]["A"]["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 2, "{out}");
    assert_eq!(frames[0]["schema"]["fields"][1]["labels"], json!({ "host": "a" }));
    assert_eq!(frames[0]["data"]["values"], json!([[1700000000000_i64], [1.5]]));

    for write in writes {
        let (status, out) = query(pool, json!([{ "refId": "A", "datasource": ds, "rawSql": write }])).await;
        assert_eq!(status, 400, "{write} {out}");
    }

    let (status, out) = query(pool, json!([{ "refId": "A", "datasource": ds, "rawSql": many }])).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[0].as_array().unwrap().len(), 10_000);
    assert!(
        out["results"]["A"]["frames"][0]["schema"]["meta"]["notices"].is_array(),
        "{out}"
    );
}

#[sqlx::test]
async fn postgres_is_read_only_and_row_limited(pool: PgPool) {
    check_sql(
        &pool,
        "postgres",
        "DATABASE_URL",
        "SELECT to_timestamp(1700000000) AS time, host, v::numeric AS value
         FROM (VALUES ('a', 1.5), ('b', 2)) t(host, v) WHERE $__timeFilter(to_timestamp(1700000000)) ORDER BY host",
        &[
            "CREATE TABLE nope (id int)",
            "SELECT 1; CREATE TABLE nope (id int)",
            "SELECT set_config('transaction_read_only', 'off', true)",
            "WITH x AS (INSERT INTO org (name) VALUES ('x') RETURNING 1) SELECT * FROM x",
        ],
        "SELECT g FROM generate_series(1, 10001) g",
    )
    .await;
}

#[sqlx::test]
async fn mysql_is_read_only_and_row_limited(pool: PgPool) {
    check_sql(
        &pool,
        "mysql",
        "ZENITH_TEST_MYSQL_URL",
        "SELECT FROM_UNIXTIME(1700000000) AS time, 'a' AS host, 1.5 AS value
         UNION ALL SELECT FROM_UNIXTIME(1700000000), 'b', 2 ORDER BY host",
        &["CREATE TABLE nope (id int)", "SELECT 1; CREATE TABLE nope (id int)"],
        "SELECT 1 AS n FROM information_schema.columns a, information_schema.columns b LIMIT 20000",
    )
    .await;
}
