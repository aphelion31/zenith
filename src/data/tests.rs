//! The data area through the HTTP router, against stub servers and throwaway databases.

use std::collections::HashMap;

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
        let agent = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
        let user = headers
            .get("x-grafana-user")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        log.lock().unwrap().push(format!(
            "{uri} {body} auth={auth} tenant={tenant} user={user} agent={agent}"
        ));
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

    // Pointing it elsewhere needs the secret again, so an editor cannot send it to their own server.
    for (key, value) in [("url", "http://10.0.0.2:9090"), ("type", "loki")] {
        let mut moved = change.clone();
        moved[key] = json!(value);
        let (status, out) = call(&pool, "PUT", &path, ADMIN, Some(moved)).await;
        assert_eq!(status, 400, "{out}");
        assert_eq!(out["message"], "Enter the credentials again when the address changes");
    }
    change["url"] = json!("http://10.0.0.2:9090");
    change["secureJsonData"] = json!({ "basicAuthPassword": "again" });
    let (status, out) = call(&pool, "PUT", &path, ADMIN, Some(change)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        out["datasource"]["secureJsonFields"],
        json!({ "basicAuthPassword": true })
    );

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
async fn writes_need_an_admin_and_input_is_checked(pool: PgPool) {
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
    assert_eq!(call(&pool, "PUT", path, Some("user"), Some(put.clone())).await.0, 403);
    sqlx::query("UPDATE org_member SET role = 'Admin'")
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
    assert_eq!(frame["schema"]["fields"][1]["config"]["displayNameFromDS"], "job api");
    assert_eq!(frame["schema"]["fields"][1]["name"], "up");
    assert_eq!(frame["schema"]["fields"][0]["config"]["interval"], 15_000);
    assert_eq!(frame["schema"]["meta"]["type"], "timeseries-multi");
    assert_eq!(frame["schema"]["meta"]["custom"]["resultType"], "matrix");
    let executed = frame["schema"]["meta"]["executedQueryString"].as_str().unwrap();
    assert!(
        executed.starts_with("Expr: rate(up[") && executed.contains("\nStep: "),
        "{executed}"
    );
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
        { "stream": { "app": "web" }, "values": [["1700000001000000000", "hello",
            { "structuredMetadata": { "trace_id": "abc" }, "parsed": { "took": "5" } }]] }
    ], "stats": { "summary": { "totalBytesProcessed": 2048 } } } }),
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
    let found = values(&out, "A");
    assert_eq!(
        json!([found[0], found[1], found[2], found[3]]),
        json!([[{ "app": "web", "trace_id": "abc", "took": "5" }], [1700000001000_i64], ["hello"],
               ["1700000001000000000"]])
    );
    assert_eq!(found[4], json!([{ "app": "I", "trace_id": "S", "took": "P" }]), "{out}");
    assert!(
        found[5][0].as_str().unwrap().starts_with("1700000001000000000_"),
        "{out}"
    );
    let meta = &out["results"]["A"]["frames"][0]["schema"]["meta"];
    assert_eq!(meta["stats"][0]["value"], 2048, "{out}");
    assert_eq!(meta["custom"]["frameType"], "LabeledTimeValues", "{out}");
    assert_eq!(meta["executedQueryString"], "Expr: {app=\"web\"}", "{out}");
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
async fn loki_answers_in_dataplane_form_when_asked(pool: PgPool) {
    let (url, _) = stub(
        json!({ "status": "success", "data": { "resultType": "streams", "result": [
        { "stream": { "level": "warn" }, "values": [["1700000001000000000", "hello"]] }
    ] } }),
    )
    .await;
    let uid = create(
        &pool,
        json!({ "name": "L", "type": "loki", "url": url,
                "jsonData": { "logsDataplane": true } }),
    )
    .await;
    let asked = json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "{app=\"web\"}", "maxLines": 5 }]);
    let (status, out) = query(&pool, asked).await;
    assert_eq!(status, 200, "{out}");
    let found = values(&out, "A");
    assert_eq!(found[1][0], "hello", "{out}");
    assert_eq!(found[2][0], "warn", "{out}");
    assert_eq!(found[4][0], json!({ "level": "warn" }), "{out}");
}

#[sqlx::test]
async fn prometheus_heatmaps_stay_cumulative_for_the_frontend(pool: PgPool) {
    let bucket = |le: &str, count: &str| json!({ "metric": { "le": le }, "values": [[1700000000, count]] });
    let (url, _) = stub(json!({ "status": "success", "data": { "resultType": "matrix",
        "result": [bucket("1", "3"), bucket("+Inf", "5")] } }))
    .await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "h_bucket", "format": "heatmap",
                 "legendFormat": "{{le}}" }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let frames = &out["results"]["A"]["frames"];
    assert_eq!(frames[1]["data"]["values"][1], json!([5.0]), "{out}");
    assert!(frames[1]["schema"].get("name").is_none(), "{out}");
    assert_eq!(
        frames[1]["schema"]["fields"][1]["config"]["displayNameFromDS"], "+Inf",
        "{out}"
    );
}

/// The shape of upstream's `range_infinity` and `range_nan` golden files.
#[sqlx::test]
async fn prometheus_infinity_and_nan_are_told_apart(pool: PgPool) {
    let (url, _) = stub(
        json!({ "status": "success", "data": { "resultType": "matrix", "result": [
        { "metric": {}, "values": [[1641889530, "+Inf"], [1641889531, "NaN"], [1641889532, "-Inf"]] }
    ] } }),
    )
    .await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "x" }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let data = &out["results"]["A"]["frames"][0]["data"];
    assert_eq!(data["values"][1], json!([null, null, null]), "{out}");
    assert_eq!(
        data["entities"],
        json!([null, { "Inf": [0], "NaN": [1], "NegInf": [2] }]),
        "{out}"
    );
}

#[sqlx::test]
async fn loki_and_prometheus_resources_reach_their_api(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": [] })).await;
    let loki = create(&pool, json!({ "name": "L", "type": "loki", "url": url })).await;
    let prom = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let path = format!("/api/datasources/uid/{loki}/resources/label/app/values");
    let (status, out) = call(&pool, "GET", &path, ADMIN, None).await;
    assert_eq!(status, 200, "{out}");
    assert!(said(&seen).contains("/loki/api/v1/label/app/values"));
    let path = format!("/api/datasources/uid/{prom}/resources/api/v1/query_exemplars");
    let (status, out) = call(&pool, "POST", &path, Some("user"), None).await;
    assert_eq!(status, 200, "{out}");
    assert!(said(&seen).contains("/api/v1/query_exemplars"));
    let path = format!("/api/datasources/uid/{prom}/resources/api/v1/admin/tsdb/delete_series");
    let (status, out) = call(&pool, "POST", &path, Some("user"), None).await;
    assert_eq!(status, 403, "{out}");
    assert_eq!(said(&seen), "");
    let path = format!("/api/datasources/uid/{prom}/resources/api/v1/status/tsdb");
    let (status, out) = call(&pool, "GET", &path, ADMIN, None).await;
    assert_eq!(status, 403, "{out}");
    assert_eq!(said(&seen), "");
}

#[sqlx::test]
async fn loki_asks_for_the_shard_names_before_it_splits(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": { "resultType": "streams", "result": [] } })).await;
    let uid = create(
        &pool,
        json!({ "name": "L", "type": "loki", "url": url, "jsonData": { "shardSplitting": true } }),
    )
    .await;
    let asked = json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "{app=\"web\"}" }]);
    let (status, out) = query(&pool, asked).await;
    assert_eq!(status, 200, "{out}");
    // The stub names no shards, so the query stays whole.
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains("__stream_shard__/values"), "{seen}");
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

#[sqlx::test]
async fn proxy_and_resources_forward_without_the_callers_credentials(pool: PgPool) {
    let (url, seen) = stub(json!({ "data": ["job"] })).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url, "basicAuth": true, "basicAuthUser": "u",
                "secureJsonData": { "basicAuthPassword": "p" } }),
    )
    .await;
    let resource = format!("/api/datasources/uid/{uid}/resources/api/v1/labels?match%5B%5D=up");
    let (status, out) = call(&pool, "GET", &resource, Some("user"), None).await;
    assert_eq!((status, out), (200, json!({ "data": ["job"] })));
    let proxy = format!("/api/datasources/proxy/uid/{uid}/api/v1/query");
    let body = Some(json!({ "q": 1 }));
    assert_eq!(call(&pool, "POST", &proxy, ADMIN, body.clone()).await.0, 200);
    assert_eq!(call(&pool, "DELETE", &proxy, ADMIN, None).await.0, 200);
    assert_eq!(call(&pool, "POST", &proxy, Some("user"), body).await.0, 403);
    assert_eq!(call(&pool, "DELETE", &proxy, Some("user"), None).await.0, 403);
    for escape in ["a/../b", "a/%2e%2e/b", "a/..%2fb", "a%5c..%5cb"] {
        let path = format!("/api/datasources/proxy/uid/{uid}/{escape}");
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 400, "{escape}");
    }
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[0].starts_with("/api/v1/labels?match%5B%5D=up "), "{}", seen[0]);
        assert!(seen[1].contains(r#"{"q":1}"#), "{}", seen[1]);
        assert!(seen.iter().all(|line| line.contains("auth=Basic dTpw")), "{seen:?}");
    }
    other_org(&pool).await;
    for (method, path) in [
        ("GET", &resource),
        ("GET", &proxy),
        ("POST", &proxy),
        ("DELETE", &proxy),
    ] {
        assert_eq!(call(&pool, method, path, ADMIN, None).await.0, 404, "{method} {path}");
    }
}

#[sqlx::test]
async fn correlations_link_data_sources_of_one_org(pool: PgPool) {
    let logs = create(&pool, json!({ "name": "L", "type": "loki" })).await;
    let traces = create(&pool, json!({ "name": "T", "type": "tempo" })).await;
    let all = format!("/api/datasources/uid/{logs}/correlations");
    let new = json!({ "targetUID": traces, "label": "Trace", "config": { "field": "message", "target": {} } });
    assert_eq!(call(&pool, "POST", &all, Some("user"), Some(new.clone())).await.0, 403);
    for bad in [
        json!({ "label": "no target" }),
        json!({ "targetUID": "missing" }),
        json!({ "type": "other", "targetUID": traces }),
    ] {
        let status = call(&pool, "POST", &all, ADMIN, Some(bad.clone())).await.0;
        assert!(status == 400 || status == 404, "{bad} {status}");
    }
    let (status, made) = call(&pool, "POST", &all, ADMIN, Some(new.clone())).await;
    assert_eq!(status, 200, "{made}");
    let uid = made["result"]["uid"].as_str().unwrap().to_owned();
    let one = format!("{all}/{uid}");
    let got = call(&pool, "GET", &one, Some("user"), None).await.1;
    assert_eq!(
        (&got["sourceUID"], &got["targetUID"], &got["type"]),
        (&json!(logs), &json!(traces), &json!("query"))
    );
    let (status, changed) = call(&pool, "PATCH", &one, ADMIN, Some(json!({ "label": "Spans" }))).await;
    assert_eq!(status, 200, "{changed}");
    assert_eq!(changed["result"]["label"], "Spans");
    assert_eq!(changed["result"]["config"]["field"], "message");
    for path in [all.as_str(), "/api/datasources/correlations"] {
        let found = call(&pool, "GET", path, ADMIN, None).await.1;
        let list = found.get("correlations").unwrap_or(&found);
        assert_eq!(list[0]["uid"], json!(uid), "{path}");
    }
    let remove = format!("/api/datasources/uid/{logs}/correlations/{uid}");
    assert_eq!(call(&pool, "DELETE", &remove, Some("user"), None).await.0, 403);

    other_org(&pool).await;
    for (method, path, body) in [
        ("GET", &all, None),
        ("POST", &all, Some(new.clone())),
        ("GET", &one, None),
        ("PATCH", &one, Some(json!({}))),
        ("DELETE", &remove, None),
    ] {
        assert_eq!(call(&pool, method, path, ADMIN, body).await.0, 404, "{method} {path}");
    }
    let list = call(&pool, "GET", "/api/datasources/correlations", ADMIN, None).await.1;
    assert_eq!(list["correlations"], json!([]));
    assert_eq!(list["totalCount"], 0);
    let main = "/api/user/using/1";
    assert_eq!(call(&pool, "POST", main, ADMIN, None).await.0, 200);
    assert_eq!(call(&pool, "DELETE", &remove, ADMIN, None).await.0, 200);
    assert_eq!(call(&pool, "GET", &one, ADMIN, None).await.0, 404);
}

#[sqlx::test]
async fn query_results_can_be_transformed(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ds = json!({ "uid": uid });
    let body = json!({
        "from": "1700000000000", "to": "1700000060000",
        "queries": [{ "refId": "A", "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": "1,2,3" }],
        "transformations": [{ "id": "limit", "options": { "limitField": 2 } }],
    });
    let (status, out) = call(&pool, "POST", "/api/ds/query", ADMIN, Some(body.clone())).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[1], json!([1.0, 2.0]));
    let mut bad = body;
    bad["transformations"] = json!([{ "id": "nope" }]);
    assert_eq!(call(&pool, "POST", "/api/ds/query", ADMIN, Some(bad)).await.0, 400);
}

#[sqlx::test]
async fn a_query_may_have_its_own_time_range(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ds = json!({ "uid": uid });
    let csv = |ref_id: &str| json!({ "refId": ref_id, "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": "1,2" });
    let mut own = csv("B");
    own["timeRange"] = json!({ "from": "1600000000000", "to": 1600000030000_i64 });
    let mut relative = csv("C");
    relative["timeRange"] = json!({ "from": "now-1h", "to": "now" });
    let resample = json!({ "refId": "D", "datasource": { "uid": "__expr__" }, "type": "resample", "expression": "B",
                           "window": "30s", "timeRange": own["timeRange"] });
    let (status, out) = query(&pool, json!([csv("A"), own, relative, resample])).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[0], json!([1700000000000_i64, 1700000060000_i64]));
    assert_eq!(values(&out, "B")[0], json!([1600000000000_i64, 1600000030000_i64]));
    assert_eq!(values(&out, "D")[0], values(&out, "B")[0]);
    let times = values(&out, "C")[0].clone();
    assert_eq!(times[1].as_i64().unwrap() - times[0].as_i64().unwrap(), 3_600_000);

    let mut wrong = csv("A");
    wrong["timeRange"] = json!({ "from": "yesterday" });
    assert_eq!(query(&pool, json!([wrong])).await.0, 400);
}

async fn text_stub(reply: &'static str) -> String {
    let app = Router::new().fallback(move || async move { reply });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Creates a source of this type, checks its health and runs one query.
async fn roundtrip(pool: &PgPool, mut source: Value, query_body: Value) -> Value {
    source["name"] = source["type"].clone();
    let uid = create(pool, source).await;
    let health = call(pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!(health.0, 200, "{}", health.1);
    let mut body = query_body;
    body["refId"] = json!("A");
    body["datasource"] = json!({ "uid": uid });
    let (status, out) = query(pool, json!([body])).await;
    assert_eq!(status, 200, "{out}");
    out
}

#[sqlx::test]
async fn graphite_targets(pool: PgPool) {
    let (url, seen) = stub(json!([{ "target": "cpu", "tags": { "name": "cpu" },
                                    "datapoints": [[1.5, 1700000000], [null, 1700000010]] }]))
    .await;
    let source = json!({ "type": "graphite", "url": url });
    let out = roundtrip(&pool, source, json!({ "target": "aliasByNode(servers.*.cpu, 1)" })).await;
    // The shape of upstream's `successful_single_query_with_tags` golden file.
    let schema = &out["results"]["A"]["frames"][0]["schema"];
    assert_eq!(schema["name"], "", "{out}");
    assert_eq!(schema["meta"]["type"], "timeseries-multi", "{out}");
    assert_eq!(schema["fields"][0]["name"], "time", "{out}");
    assert_eq!(schema["fields"][1]["name"], "value", "{out}");
    assert_eq!(schema["fields"][1]["labels"], json!({ "name": "cpu" }), "{out}");
    assert_eq!(schema["fields"][1]["config"]["displayNameFromDS"], "cpu", "{out}");
    assert_eq!(
        values(&out, "A"),
        json!([[1700000000000_i64, 1700000010000_i64], [1.5, null]])
    );
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/render") && seen.contains("from=1700000000&until=1700000060"),
        "{seen}"
    );
}

#[sqlx::test]
async fn opentsdb_metrics(pool: PgPool) {
    let (url, seen) = stub(json!([{ "metric": "cpu", "tags": { "host": "a" },
                                    "dps": { "1700000010": 2, "1700000000": 1 } }]))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "opentsdb", "url": url }),
        json!({ "metric": "cpu", "aggregator": "sum", "downsampleInterval": "1m", "downsampleAggregator": "avg",
                "alias": "cpu on $tag_host", "shouldComputeRate": true, "tags": { "host": "*" } }),
    )
    .await;
    assert_eq!(out["results"]["A"]["frames"][0]["schema"]["name"], "cpu on a");
    assert_eq!(
        values(&out, "A"),
        json!([[1700000000000_i64, 1700000010000_i64], [1.0, 2.0]])
    );
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/api/query") && seen.contains(r#""downsample":"1m-avg""#),
        "{seen}"
    );
    assert!(seen.contains(r#""rate":true"#), "{seen}");
}

#[sqlx::test]
async fn influxql_from_the_query_builder(pool: PgPool) {
    let (url, seen) = stub(json!({ "results": [{ "series": [
        { "name": "cpu", "tags": { "host": "a" }, "columns": ["time", "mean"], "values": [[1700000000000_i64, 3]] }
    ] }] }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "influxdb", "url": url, "jsonData": { "dbName": "metrics" },
                "secureJsonData": { "token": "tk" } }),
        json!({ "measurement": "cpu", "policy": "default", "alias": "$measurement $tag_host $col",
                "select": [[{ "type": "field", "params": ["value"] }, { "type": "mean", "params": [] }]],
                "tags": [{ "key": "host", "operator": "=", "value": "a'b" }],
                "groupBy": [{ "type": "time", "params": ["$__interval"] }, { "type": "tag", "params": ["host"] },
                            { "type": "fill", "params": ["null"] }],
                "intervalMs": 10000 }),
    )
    .await;
    assert_eq!(out["results"]["A"]["frames"][0]["schema"]["name"], "cpu a mean");
    assert_eq!(values(&out, "A"), json!([[1700000000000_i64], [3.0]]));
    let seen = seen.lock().unwrap().join("\n");
    let sent = reqwest::Url::parse(&format!(
        "http://x/?{}",
        seen.lines().last().unwrap().split(' ').nth(1).unwrap()
    ));
    let q = sent.unwrap().query_pairs().find(|p| p.0 == "q").unwrap().1.into_owned();
    assert_eq!(
        q,
        "SELECT mean(\"value\") FROM \"cpu\" WHERE (\"host\" = 'a\\'b') AND time >= 1700000000000ms and \
         time <= 1700000060000ms GROUP BY time(10000ms), \"host\" fill(null)"
    );
    assert!(seen.contains("db=metrics") && seen.contains("auth=Token tk"), "{seen}");
}

#[sqlx::test]
async fn influxdb_flux_and_sql(pool: PgPool) {
    let csv = "#datatype,string,long,dateTime:RFC3339,double,string\r\n\
               #group,false,false,false,false,true\r\n\
               #default,_result,,,,\r\n\
               ,result,table,_time,_value,host\r\n\
               ,,0,2023-11-14T22:13:20Z,4.5,a\r\n\
               ,,1,2023-11-14T22:13:30Z,5,b\r\n";
    let url = text_stub(csv).await;
    let flux = json!({ "type": "influxdb", "url": url, "jsonData": { "version": "Flux", "organization": "o" } });
    let out = roundtrip(&pool, flux, json!({ "query": "from(bucket: v.defaultBucket)" })).await;
    let frames = &out["results"]["A"]["frames"];
    assert_eq!(frames[1]["schema"]["fields"][1]["labels"], json!({ "host": "b" }));
    assert_eq!(values(&out, "A"), json!([[1700000000000_i64], [4.5]]));
    call(&pool, "DELETE", "/api/datasources/name/influxdb", ADMIN, None).await;

    let (url, seen) = stub(json!([{ "time": "2023-11-14T22:13:20", "host": "a", "load": 2 }])).await;
    let sql = json!({ "type": "influxdb", "url": url, "jsonData": { "version": "SQL", "dbName": "d" } });
    let raw = "SELECT time, host, load FROM cpu WHERE $__timeFilter(time)";
    let out = roundtrip(&pool, sql, json!({ "rawSql": raw, "format": "table" })).await;
    assert_eq!(values(&out, "A"), json!([[1700000000000_i64], ["a"], [2.0]]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/api/v3/query_sql") && seen.contains("to_timestamp(1700000000)"),
        "{seen}"
    );
}

#[sqlx::test]
async fn influxdb_3_answers_raw_sql(pool: PgPool) {
    let Ok(url) = std::env::var("ZENITH_TEST_INFLUX3_URL") else {
        return;
    };
    let write = reqwest::Client::new()
        .post(format!("{url}/api/v3/write_lp?db=zenith&precision=millisecond"))
        .body("cpu,host=web load=2i 1700000000000")
        .send()
        .await
        .unwrap();
    assert!(write.status().is_success(), "{}", write.status());
    let source = json!({ "type": "influxdb", "url": url, "jsonData": { "version": "SQL", "dbName": "zenith" } });
    let out = roundtrip(
        &pool,
        source,
        json!({ "rawSql": "SELECT host, load FROM cpu", "format": "table" }),
    )
    .await;
    assert_eq!(values(&out, "A"), json!([["web"], [2.0]]));
}

#[sqlx::test]
async fn elasticsearch_aggregations(pool: PgPool) {
    let (url, seen) = stub(json!({ "aggregations": { "2": { "buckets": [
        { "key": "web", "doc_count": 3, "3": { "buckets": [
            { "key": 1700000000000_i64, "doc_count": 3, "1": { "value": 7.5 } }
        ] } }
    ] } } }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "elasticsearch", "url": url, "jsonData": { "index": "[logs-]YYYY.MM.DD", "timeField": "@ts" },
                "secureJsonData": { "apiKey": "k" } }),
        json!({ "query": "status:500",
                "metrics": [{ "id": "1", "type": "avg", "field": "ms" }, { "id": "4", "type": "count" }],
                "bucketAggs": [{ "id": "2", "type": "terms", "field": "app", "settings": { "size": "5" } },
                               { "id": "3", "type": "date_histogram", "field": "@ts" }] }),
    )
    .await;
    let frames = &out["results"]["A"]["frames"];
    assert_eq!(frames[0]["schema"]["fields"][1]["labels"], json!({ "app": "web" }));
    assert_eq!(values(&out, "A"), json!([[1700000000000_i64], [7.5]]));
    assert_eq!(frames[1]["data"]["values"][1], json!([3.0]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/logs-*/_search") && seen.contains("auth=ApiKey k"),
        "{seen}"
    );
    assert!(
        seen.contains(r#""query":"status:500""#) && seen.contains(r#""size":5"#),
        "{seen}"
    );
}

#[sqlx::test]
async fn elasticsearch_sibling_buckets_answer_one_value_for_the_series(pool: PgPool) {
    let (url, seen) = stub(json!({ "aggregations": {
        "3": { "buckets": [{ "key": 1700000000000_i64, "doc_count": 1, "1": { "value": 2 } },
                           { "key": 1700000060000_i64, "doc_count": 1, "1": { "value": 6 } }] },
        "5": { "value": 6 }
    } }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "elasticsearch", "url": url }),
        json!({ "metrics": [{ "id": "1", "type": "avg", "field": "ms" }, { "id": "5", "type": "max_bucket", "field": "1" }],
                "bucketAggs": [{ "id": "3", "type": "date_histogram" }] }),
    )
    .await;
    assert_eq!(
        out["results"]["A"]["frames"][1]["data"]["values"][1],
        json!([6.0, 6.0]),
        "{out}"
    );
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains(r#""buckets_path":"3>1""#), "{seen}");
}

#[sqlx::test]
async fn elasticsearch_documents(pool: PgPool) {
    let (url, _) = stub(json!({ "hits": { "hits": [
        { "_id": "x", "_index": "logs", "_source": { "@timestamp": "2023-11-14T22:13:20Z", "msg": "boom",
                                                    "http": { "status": 500 } } }
    ] } }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "elasticsearch", "url": url }),
        json!({ "metrics": [{ "id": "1", "type": "logs" }] }),
    )
    .await;
    let names: Vec<&Value> = out["results"]["A"]["frames"][0]["schema"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| &f["name"])
        .collect();
    assert_eq!(names, ["@timestamp", "_id", "_index", "http.status", "msg"]);
    assert_eq!(values(&out, "A")[0], json!([1700000000000_i64]));
}

#[sqlx::test]
async fn classic_conditions_of_old_alert_rules(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ds = json!({ "uid": uid });
    let csv = |ref_id: &str, input: &str| json!({ "refId": ref_id, "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": input });
    let condition = |query: &str, reducer: &str, kind: &str, limit: i64, operator: &str| {
        json!({ "query": { "params": [query] }, "reducer": { "type": reducer },
                "evaluator": { "type": kind, "params": [limit] }, "operator": { "type": operator } })
    };
    let classic = |ref_id: &str, conditions: Value| {
        json!({ "refId": ref_id, "datasource": { "uid": "__expr__" }, "type": "classic_conditions",
                "conditions": conditions })
    };
    let (status, out) = query(
        &pool,
        json!([
            classic(
                "C",
                json!([
                    condition("A", "avg", "gt", 1, "and"),
                    condition("B", "max", "lt", 5, "and")
                ])
            ),
            csv("A", "1,null,5"),
            csv("B", "10"),
            classic(
                "D",
                json!([
                    condition("A", "avg", "gt", 1, "and"),
                    condition("B", "max", "lt", 5, "or")
                ])
            ),
            classic("E", json!([condition("A", "percent_diff", "gt", 300, "and")])),
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "C"), json!([[0.0]]));
    assert_eq!(values(&out, "D"), json!([[1.0]]));
    assert_eq!(values(&out, "E"), json!([[1.0]]));
}

#[sqlx::test]
async fn elasticsearch_calendar_intervals(pool: PgPool) {
    let (url, seen) = stub(json!({ "aggregations": { "2": { "buckets": [] } } })).await;
    let uid = create(&pool, json!({ "name": "E", "type": "elasticsearch", "url": url })).await;
    for (interval, want) in [
        ("1w", r#""calendar_interval":"1w""#),
        ("1M", r#""calendar_interval":"1M""#),
        ("1q", r#""calendar_interval":"1q""#),
        ("1y", r#""calendar_interval":"1y""#),
        ("2w", r#""fixed_interval":"14d""#),
        ("5m", r#""fixed_interval":"5m""#),
    ] {
        let (status, out) = query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "metrics": [{ "id": "1", "type": "count" }],
                     "bucketAggs": [{ "id": "2", "type": "date_histogram", "settings": { "interval": interval } }] }]),
        )
        .await;
        assert_eq!(status, 200, "{out}");
        let sent = seen.lock().unwrap().pop().unwrap();
        assert!(sent.contains(want), "{interval}: {sent}");
    }
}

#[sqlx::test]
async fn influxql_interval_in_milliseconds(pool: PgPool) {
    let (url, seen) = stub(json!({ "results": [{}] })).await;
    let uid = create(&pool, json!({ "name": "I", "type": "influxdb", "url": url })).await;
    let raw = "SELECT $__interval_ms, $__interval FROM cpu";
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "query": raw, "rawQuery": true, "intervalMs": 10000 }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains("q=SELECT+10000%2C+10000ms+FROM+cpu"), "{seen}");
}

#[sqlx::test]
async fn tempo_search_trace_and_metrics(pool: PgPool) {
    let (url, seen) = stub(json!({
        "traces": [{ "traceID": "ab12", "rootServiceName": "web", "rootTraceName": "GET /",
                     "startTimeUnixNano": "1700000000000000000", "durationMs": 12 }],
        "batches": [{ "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "web" } }] },
                      "scopeSpans": [{ "spans": [{ "traceId": "AAAAAAAAAAAAAAAAAAAAAQ==", "spanId": "AAAAAAAAAAI=",
                          "name": "GET /", "startTimeUnixNano": "1700000000000000000",
                          "endTimeUnixNano": "1700000000005000000" }] }] }]
    }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "tempo", "url": url }),
        json!({ "queryType": "traceqlSearch",
                "filters": [{ "tag": "service.name", "scope": "resource", "operator": "=", "value": ["web"] }] }),
    )
    .await;
    assert_eq!(values(&out, "A")[1], json!(["web: GET /"]));
    let uid = call(&pool, "GET", "/api/datasources/name/tempo", ADMIN, None).await.1["uid"].clone();
    let (_, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "query": "ab12" }]),
    )
    .await;
    assert_eq!(values(&out, "A")[1], json!(["0000000000000002"]));
    assert_eq!(values(&out, "A")[7], json!([5.0]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/api/search?q=%7Bresource.service.name%3D%22web%22%7D"),
        "{seen}"
    );
    assert!(seen.contains("/api/traces/ab12"), "{seen}");
}

#[sqlx::test]
async fn a_trace_is_looked_up_within_a_time_when_its_source_says_so(pool: PgPool) {
    let (url, seen) = stub(json!({ "data": [], "batches": [] })).await;
    for (kind, settings) in [
        (
            "tempo",
            json!({ "traceQuery": { "timeShiftEnabled": true, "spanStartTimeShift": "-1h" } }),
        ),
        ("jaeger", json!({ "traceIdTimeParams": { "enabled": true } })),
        ("tempo", json!({ "traceQuery": { "spanStartTimeShift": "1h" } })),
    ] {
        let name = format!("{kind} {settings}");
        let uid = create(
            &pool,
            json!({ "name": name, "type": kind, "url": url, "jsonData": settings }),
        )
        .await;
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "query": "ab12" }]),
        )
        .await;
    }
    let seen = seen.lock().unwrap();
    let asked: Vec<&str> = seen.iter().filter_map(|s| s.split(' ').next()).collect();
    assert_eq!(
        asked,
        [
            // An hour before, and the usual half hour after.
            "/api/traces/ab12?start=1699996400&end=1700001860",
            "/api/traces/ab12?start=1700000000000000&end=1700000060000000",
            "/api/traces/ab12",
        ]
    );
}

#[sqlx::test]
async fn grafana_api_obeys_the_requesters_permissions_and_stays_local(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "Sample", "type": "testdata" })).await;
    let _ = create(
        &pool,
        json!({ "name": "Private source", "uid": "private-source", "type": "testdata" }),
    )
    .await;
    sqlx::query("INSERT INTO resource_acl (org_id, kind, resource_id, builtin, permission) SELECT org_id, 'datasources', id, 'Admin', 4 FROM data_source WHERE uid = $1")
        .bind("private-source").execute(&pool).await.unwrap();
    for (role, path, expected) in [
        ("superadmin", "datasources", 200),
        ("user", "datasources", 200),
        ("user", "users", 400),
        ("superadmin", "https://example.com/", 400),
        ("superadmin", "../health", 400),
    ] {
        let body = json!({ "from": "1700000000000", "to": "1700000060000", "queries": [{
            "refId": "A", "datasource": { "uid": uid }, "scenarioId": "grafana_api", "stringInput": path
        }] });
        let (status, out) = call(&pool, "POST", "/api/ds/query", Some(role), Some(body)).await;
        assert_eq!(status, expected, "{role} {path}: {out}");
        if path == "datasources" {
            let cells = values(&out, "A").to_string();
            assert_eq!(cells.contains("private-source"), role == "superadmin", "{out}");
        }
    }
}

#[sqlx::test]
async fn query_meta_identifies_each_requester(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "Sample", "type": "testdata" })).await;
    sqlx::query("INSERT INTO resource_acl (org_id, kind, resource_id, builtin, permission) SELECT org_id, 'datasources', id, 'Admin', 4 FROM data_source WHERE uid = $1")
        .bind(&uid).execute(&pool).await.unwrap();
    for (role, expected) in [("user", 403), ("superadmin", 200)] {
        let body = json!({ "from": "1700000000000", "to": "1700000060000", "queries": [{
            "refId": "A", "datasource": { "uid": uid }, "scenarioId": "query_meta"
        }] });
        let (status, out) = call(&pool, "POST", "/api/ds/query", Some(role), Some(body)).await;
        assert_eq!(status, expected, "{out}");
        if expected == 200 {
            assert_eq!(values(&out, "A"), json!([["username"], ["Ops"]]));
        }
    }
}

#[sqlx::test]
async fn query_meta_answers_the_name_of_who_asks_not_the_login(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "Sample", "type": "testdata" })).await;
    let range = super::query::Range {
        from: 1700000000000,
        to: 1700000060000,
    };
    for (name, login) in [("Ana Lima", "ana@example.com"), ("Budi S", "budi@example.com")] {
        let me = crate::session::Session {
            account_id: 0,
            email: login.into(),
            name: name.into(),
            is_admin: true,
            org_id: 1,
            org_role: "Admin".into(),
        };
        let query = json!({ "refId": "A", "datasource": { "uid": uid }, "scenarioId": "query_meta" });
        let out = super::query::run_for(&pool, &me, vec![query], range).await.unwrap();
        let frames = out["A"].as_ref().unwrap();
        let values = frames[0].to_json("A")["data"]["values"].clone();
        // As upstream: the key is `username`, the value is the person's name.
        assert_eq!(values, json!([["username"], [name]]));
    }
}

#[sqlx::test]
async fn jaeger_and_zipkin_traces(pool: PgPool) {
    let (url, seen) = stub(
        json!({ "data": [{ "traceID": "ab", "processes": { "p1": { "serviceName": "api" } },
        "spans": [{ "spanID": "1", "operationName": "get", "processID": "p1", "startTime": 1700000000000000_i64,
                    "duration": 2500 }] }] }),
    )
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "jaeger", "url": url }),
        json!({ "queryType": "search", "service": "api", "tags": "error=true" }),
    )
    .await;
    assert_eq!(
        values(&out, "A"),
        json!([["ab"], ["api: get"], [1700000000000_i64], [2.5]])
    );
    assert!(
        seen.lock()
            .unwrap()
            .join("\n")
            .contains("tags=%7B%22error%22%3A%22true%22%7D")
    );

    let (url, _) = stub(json!([{ "traceId": "cd", "id": "2", "parentId": "1", "name": "q",
        "timestamp": 1700000000000000_i64, "duration": 1000, "localEndpoint": { "serviceName": "db" } }]))
    .await;
    let out = roundtrip(&pool, json!({ "type": "zipkin", "url": url }), json!({ "query": "cd" })).await;
    assert_eq!(values(&out, "A")[2], json!(["1"]));
    assert_eq!(values(&out, "A")[4], json!(["db"]));
    let uid = call(&pool, "GET", "/api/datasources/name/zipkin", ADMIN, None).await.1["uid"].clone();
    let file = json!([{ "traceId": "cd", "id": "2", "name": "q", "timestamp": 1700000000000000_i64,
        "duration": 1000, "localEndpoint": { "serviceName": "db" } }])
    .to_string();
    let (status, uploaded) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid },
        "queryType": "upload", "query": file }]),
    )
    .await;
    assert_eq!(status, 200, "{uploaded}");
    assert_eq!(values(&uploaded, "A")[4], json!(["db"]));
    let bad = json!([{ "refId": "A", "datasource": { "uid": uid }, "query": "../x" }]);
    assert_eq!(query(&pool, bad).await.0, 400);
}

#[sqlx::test]
async fn alertmanager_health(pool: PgPool) {
    let (url, seen) = stub(json!({ "cluster": {} })).await;
    let body = json!({ "name": "am", "type": "alertmanager", "url": url, "jsonData": { "implementation": "mimir" } });
    let uid = create(&pool, body).await;
    let health = call(&pool, "GET", &format!("/api/datasources/uid/{uid}/health"), ADMIN, None).await;
    assert_eq!(health.0, 200, "{}", health.1);
    assert!(seen.lock().unwrap()[0].starts_with("/alertmanager/api/v2/status"));
}

#[sqlx::test]
async fn an_org_holds_no_more_data_sources_than_the_limit(pool: PgPool) {
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('datasources.datasource_limit', '1')")
        .execute(&pool)
        .await
        .unwrap();
    let add = |uid: &'static str| {
        let body = json!({ "name": uid, "uid": uid, "type": "testdata" });
        crate::access::testing::status(&pool, "POST", "/api/datasources", crate::access::testing::ROOT, body)
    };
    assert_eq!((add("one").await, add("two").await), (200, 403));
}

#[sqlx::test]
async fn sql_expressions_join_query_results(pool: PgPool) {
    let uid = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ds = json!({ "uid": uid });
    let csv = |ref_id: &str, input: &str| json!({ "refId": ref_id, "datasource": ds, "scenarioId": "csv_metric_values", "stringInput": input });
    let sql = |ref_id: &str, text: &str| json!({ "refId": ref_id, "datasource": { "uid": "__expr__" }, "type": "sql", "expression": text });
    let join = "SELECT A.time, A.\"A-series\" + B.\"B-series\" AS total, 'x' AS tag FROM A JOIN B ON A.time = B.time;";
    let (status, out) = query(&pool, json!([sql("C", join), csv("A", "1,2"), csv("B", "10,20")])).await;
    assert_eq!(status, 200, "{out}");
    let fields = &out["results"]["C"]["frames"][0]["schema"]["fields"];
    assert_eq!(fields[0]["type"], "time");
    assert_eq!(
        values(&out, "C"),
        json!([[1700000000000_i64, 1700000060000_i64], [11.0, 22.0], ["x", "x"]])
    );

    for bad in [
        "SELECT 1; SELECT 2",
        "SELECT 1); ATTACH 'x' AS y; SELECT (1",
        "PRAGMA database_list",
        "DELETE FROM A",
        "SELECT count(*) FROM (WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s) SELECT n FROM s)",
    ] {
        let (status, out) = query(&pool, json!([csv("A", "1"), sql("C", bad)])).await;
        assert_eq!(status, 400, "{bad} {out}");
    }
}

#[sqlx::test]
async fn pyroscope_profiles_and_series(pool: PgPool) {
    // One root of 10 with two children of 6 and 4. Each bar is offset, total, self, name.
    let (url, seen) = stub(json!({
        "flamegraph": { "names": ["total", "a", "b"],
                        "levels": [{ "values": ["0", "10", "0", "0"] },
                                   { "values": ["0", "6", "6", "1", "0", "4", "4", "2"] }] },
        "series": [{ "labels": [{ "name": "pod", "value": "p1" }],
                     "points": [{ "value": 3, "timestamp": "1700000000000" }] }]
    }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "grafana-pyroscope-datasource", "url": url }),
        json!({ "queryType": "both", "profileTypeId": "cpu", "labelSelector": "{}", "groupBy": ["pod"] }),
    )
    .await;
    assert_eq!(
        values(&out, "A"),
        json!([[0.0, 1.0, 1.0], [10.0, 6.0, 4.0], [0.0, 6.0, 4.0], ["total", "a", "b"]])
    );
    let series = &out["results"]["A"]["frames"][1];
    assert_eq!(series["schema"]["fields"][1]["labels"], json!({ "pod": "p1" }));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("/querier.v1.QuerierService/SelectMergeStacktraces"),
        "{seen}"
    );
    assert!(seen.contains("/querier.v1.QuerierService/SelectSeries"), "{seen}");
}

#[sqlx::test]
async fn pyroscope_heatmap(pool: PgPool) {
    let (url, seen) = stub(json!({ "series": [{ "slots": [
        { "timestamp": "1700000060000", "yMin": [0, 2000], "counts": [1, 7] }
    ] }] }))
    .await;
    let out = roundtrip(
        &pool,
        json!({ "type": "grafana-pyroscope-datasource", "url": url }),
        json!({ "queryType": "heatmap", "heatmapType": "span",
                "profileTypeId": "process_cpu:cpu:nanoseconds:cpu:nanoseconds" }),
    )
    .await;
    let frames = &out["results"]["A"]["frames"];
    assert_eq!(frames[0]["schema"]["name"], "from 2 µs", "{out}");
    assert_eq!(frames[0]["data"]["values"][1], json!([7.0]));
    assert_eq!(frames[1]["data"]["values"][1], json!([1.0]));
    let seen = seen.lock().unwrap().join("\n");
    for part in [
        "/querier.v1.QuerierService/SelectHeatmap",
        "HEATMAP_QUERY_TYPE_SPAN",
        "EXEMPLAR_TYPE_NONE",
        "\"profileTypeID\":\"process_cpu",
        "\"step\":",
    ] {
        assert!(seen.contains(part), "missing {part} in {seen}");
    }
}

#[sqlx::test]
async fn one_request_may_mix_data_sources(pool: PgPool) {
    let test = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let (url, _) = stub(
        json!({ "status": "success", "data": { "resultType": "vector", "result": [
        { "metric": {}, "value": [1700000000, "7"] }
    ] } }),
    )
    .await;
    let prom = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": test }, "scenarioId": "csv_metric_values", "stringInput": "1" },
            { "refId": "B", "datasource": { "uid": prom }, "expr": "up", "instant": true },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[1], json!([1.0]));
    assert_eq!(values(&out, "B")[1], json!([7.0]));
}

#[sqlx::test]
async fn cloudwatch_metrics_and_log_queries(pool: PgPool) {
    let (url, seen) = stub(json!({
        "MetricDataResults": [{ "Label": "CPU", "Timestamps": [1700000000], "Values": [3.5] }],
        "queryId": "q1",
        "status": "Complete",
        "results": [[
            { "field": "@timestamp", "value": "2023-11-14 22:13:20.000" },
            { "field": "n", "value": "2" },
            { "field": "@ptr", "value": "x" }
        ]]
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url,
                "jsonData": { "defaultRegion": "eu-west-1" },
                "secureJsonData": { "accessKey": "AKID", "secretKey": "hidden-key" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "namespace": "AWS/EC2", "metricName": "CPUUtilization",
              "dimensions": { "InstanceId": ["i-1"] }, "statistic": "Maximum", "period": "300", "region": "default" },
            { "refId": "B", "datasource": { "uid": uid }, "queryMode": "Logs", "expression": "stats count() as n",
              "logGroupNames": ["app"] },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[1700000000000i64], [3.5]]));
    assert_eq!(values(&out, "B"), json!([[1700000000000i64], [2.0]]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("\"Stat\":\"Maximum\"") && seen.contains("\"Value\":\"i-1\""),
        "{seen}"
    );
    assert!(seen.contains("auth=AWS4-HMAC-SHA256 Credential=AKID/"), "{seen}");
    assert!(seen.contains("/eu-west-1/logs/aws4_request"), "{seen}");
    assert!(!seen.contains("hidden-key"));
    let health = format!("/api/datasources/uid/{uid}/health");
    assert_eq!(call(&pool, "GET", &health, ADMIN, None).await.0, 200);
    other_org(&pool).await;
    assert_eq!(call(&pool, "GET", &health, ADMIN, None).await.0, 404);
}

#[sqlx::test]
async fn azure_metrics_and_log_queries(pool: PgPool) {
    let (url, seen) = stub(json!({
        "access_token": "tok",
        "value": [{ "name": { "value": "Percentage CPU" }, "timeseries": [{
            "metadatavalues": [],
            "data": [{ "timeStamp": "2023-11-14T22:13:20Z", "average": 4 }]
        }] }],
        "tables": [{
            "name": "PrimaryResult",
            "columns": [{ "name": "TimeGenerated", "type": "datetime" }, { "name": "Count", "type": "long" }],
            "rows": [["2023-11-14T22:13:20Z", 9]]
        }]
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "Az", "type": "grafana-azure-monitor-datasource", "url": url,
                "jsonData": { "tenantId": "t1", "clientId": "c1", "subscriptionId": "s1" },
                "secureJsonData": { "clientSecret": "shh" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "queryType": "Azure Monitor", "azureMonitor": {
                "resources": [{ "resourceGroup": "rg", "resourceName": "vm1" }],
                "metricNamespace": "Microsoft.Compute/virtualMachines",
                "metricName": "Percentage CPU", "aggregation": "Average" } },
            { "refId": "B", "datasource": { "uid": uid }, "queryType": "Azure Log Analytics",
              "azureLogAnalytics": { "workspace": "w1", "query": "Heartbeat | count" } },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[1700000000000i64], [4.0]]));
    assert_eq!(values(&out, "B"), json!([[1700000000000i64], [9.0]]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains("/t1/oauth2/v2.0/token"), "{seen}");
    assert!(seen.contains(
        "/subscriptions/s1/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/vm1/providers/microsoft.insights/metrics?"
    ));
    assert!(
        seen.contains("/v1/workspaces/w1/query") && seen.contains("auth=Bearer tok"),
        "{seen}"
    );
}

#[sqlx::test]
async fn google_cloud_time_series_and_promql(pool: PgPool) {
    // A throwaway key, made for this run so none is stored in the repository.
    let made = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
        .output()
        .expect("openssl is needed for this test");
    let pem = String::from_utf8(made.stdout).unwrap();
    let (url, seen) = stub(json!({
        "access_token": "tok",
        "timeSeries": [{
            "metric": { "type": "compute.googleapis.com/x", "labels": {} },
            "resource": { "labels": { "zone": "a" } },
            "points": [
                { "interval": { "endTime": "2023-11-14T22:14:20Z" }, "value": { "int64Value": "7" } },
                { "interval": { "endTime": "2023-11-14T22:13:20Z" }, "value": { "doubleValue": 5 } }
            ]
        }],
        "status": "success",
        "data": { "resultType": "vector", "result": [{ "metric": {}, "value": [1700000000, "2"] }] }
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "GCM", "type": "stackdriver", "url": url,
                "jsonData": { "clientEmail": "a@p.iam.gserviceaccount.com", "defaultProject": "p1" },
                "secureJsonData": { "privateKey": pem } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "queryType": "timeSeriesList", "timeSeriesList": {
                "filters": ["metric.type", "=", "compute.googleapis.com/x", "AND", "resource.label.zone", "=~", "a.*"] } },
            { "refId": "B", "datasource": { "uid": uid }, "queryType": "promQL", "promQLQuery": { "expr": "up" } },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        values(&out, "A"),
        json!([[1700000000000i64, 1700000060000i64], [5.0, 7.0]])
    );
    assert_eq!(values(&out, "B")[1], json!([2.0]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(seen.contains("/v3/projects/p1/timeSeries?"), "{seen}");
    assert!(
        seen.contains("grant_type=urn%3Aietf") && seen.contains("auth=Bearer tok"),
        "{seen}"
    );
    assert!(
        seen.contains("/v1/projects/p1/location/global/prometheus/api/v1/query_range"),
        "{seen}"
    );
}

#[test]
fn limits_come_from_the_server_settings() {
    let settings = crate::platform::read(|name| match name {
        "ZENITH_DATAPROXY_DIALTIMEOUT" => Some("2".into()),
        "ZENITH_DATAPROXY_TIMEOUT" => Some("7".into()),
        "ZENITH_DATAPROXY_KEEP_ALIVE_SECONDS" => Some("9".into()),
        "ZENITH_DATAPROXY_ROW_LIMIT" => Some("3".into()),
        _ => None,
    })
    .unwrap();
    let limits = super::Limits::from(&settings);
    assert_eq!(limits.dial_timeout.as_secs(), 2);
    assert_eq!(limits.timeout.as_secs(), 7);
    assert_eq!(limits.keep_alive.as_secs(), 9);
    assert_eq!((limits.rows, limits.response_bytes), (3, 16 << 20));
    assert!(limits.expressions && !limits.log_requests);
}

/// Runs one request with other limits than the defaults.
async fn limited<T>(change: impl FnOnce(&mut super::Limits), work: impl Future<Output = T>) -> T {
    let mut limits = super::Limits::default();
    change(&mut limits);
    super::TEST_LIMITS.scope(limits, work).await
}

#[sqlx::test]
async fn denied_hosts_and_listed_headers_apply_to_data_sources(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } })).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url, "jsonData": { "httpHeaderName1": "X-Scope-OrgID" },
                "secureJsonData": { "httpHeaderValue1": "tenant-7" } }),
    )
    .await;
    let asked = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up" }]),
        )
    };
    let (status, out) = limited(|l| l.drop_headers = "x-scope-orgid".into(), asked()).await;
    assert_eq!(status, 200, "{out}");
    assert!(said(&seen).contains("tenant= "));
    let (status, out) = limited(|l| l.deny_hosts = "127.0.0.1".into(), asked()).await;
    assert_eq!(status, 400, "{out}");
    assert!(out.to_string().contains("blocked"), "{out}");
    assert_eq!(said(&seen), "");
}

#[tokio::test]
async fn a_redirect_to_a_denied_host_is_not_followed() {
    // 127.0.0.1 answers with a redirect to the denied address or name.
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/target",
            axum::routing::get(move || async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        )
        .route(
            "/to/{host}",
            axum::routing::get(
                move |axum::extract::Path(host): axum::extract::Path<String>| async move {
                    axum::response::Redirect::temporary(&format!("http://{host}:{port}/target"))
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for denied in ["localhost", "127.0.0.2"] {
        let url = format!("http://127.0.0.1:{port}/to/{denied}");
        let asked = async {
            let client = super::http::guarded_client(&url).await.unwrap();
            client.get(&url).send().await.unwrap().status().as_u16()
        };
        let status = limited(|l| l.deny_hosts = "localhost, 127.0.0.2".into(), asked).await;
        assert_eq!(status, 307, "{denied}");
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[sqlx::test]
async fn the_header_drop_list_also_takes_off_the_azure_token(pool: PgPool) {
    let (url, seen) = stub(json!({ "access_token": "t", "data": [] })).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url,
                "jsonData": { "azureAuth": true, "cloudName": "near", "tenantId": "t1", "clientId": "c1",
                              "azureEndpointResourceId": "https://own.test/" },
                "secureJsonData": { "clientSecret": "hidden-secret" } }),
    )
    .await;
    let clouds = json!([{ "name": "near", "aadAuthority": url,
                          "properties": { "resourceManager": url, "logAnalytics": url } }])
    .to_string();
    let path = format!("/api/datasources/proxy/uid/{uid}/api/v1/labels");
    let allowed = |l: &mut super::Limits| {
        (l.azure_auth, l.azure_clouds) = (true, clouds);
        l.drop_headers = "Authorization".into();
    };
    limited(allowed, call(&pool, "GET", &path, ADMIN, None)).await;
    let seen = seen.lock().unwrap().concat();
    assert!(seen.contains("/api/v1/labels") && !seen.contains("Bearer"), "{seen}");
}

#[sqlx::test]
async fn server_limits_apply_to_queries(pool: PgPool) {
    let (url, seen) = stub(
        json!({ "status": "success", "data": { "resultType": "vector", "result": [
        { "metric": {}, "value": [1700000000, "7"] }
    ] } }),
    )
    .await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up", "instant": true }]),
        )
    };

    let (status, out) = limited(|l| l.response_bytes = 10, ask()).await;
    assert_eq!(status, 400);
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("too large"),
        "{out}"
    );
    let (status, out) = limited(|l| (l.concurrent_queries, l.log_requests) = (1, true), ask()).await;
    assert_eq!(status, 200, "{out}");
    let (status, _) = limited(|l| l.user_agent = "probe/1".into(), ask()).await;
    assert_eq!(status, 200);
    assert!(seen.lock().unwrap().last().unwrap().contains("agent=probe/1"));

    let expression = json!([{ "refId": "B", "datasource": { "uid": "__expr__" }, "type": "math", "expression": "1" }]);
    let (status, out) = limited(|l| l.expressions = false, query(&pool, expression)).await;
    assert_eq!(status, 400);
    assert!(out["message"].as_str().unwrap().contains("disabled"), "{out}");
}

#[sqlx::test]
async fn cloudwatch_metric_queries_share_one_call(pool: PgPool) {
    let (url, seen) = stub(json!({ "MetricDataResults": [
        { "Id": "q0", "Label": "doubled", "Timestamps": [1700000000], "Values": [7.0] },
        { "Id": "cpu", "Label": "CPU", "Timestamps": [1700000000], "Values": [3.5] }
    ] }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url,
                "jsonData": { "defaultRegion": "eu-west-1" },
                "secureJsonData": { "accessKey": "AKID", "secretKey": "s" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "id": "cpu", "namespace": "AWS/EC2",
              "metricName": "CPUUtilization", "dimensions": { "InstanceId": "i-1" } },
            { "refId": "B", "datasource": { "uid": uid }, "region": "default", "metricEditorMode": 1,
              "expression": "cpu * 2" },
            { "refId": "C", "datasource": { "uid": uid }, "namespace": "AWS/EC2" },
        ]),
    )
    .await;
    assert_eq!(status, 400, "{out}");
    assert_eq!(values(&out, "A"), json!([[1700000000000i64], [3.5]]));
    assert_eq!(values(&out, "B"), json!([[1700000000000i64], [7.0]]));
    assert!(
        out["results"]["C"]["error"].as_str().unwrap().contains("metricName"),
        "{out}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].contains("\"Id\":\"cpu\"") && seen[0].contains("cpu * 2"),
        "{seen:?}"
    );
}

#[sqlx::test]
async fn azure_log_results_are_not_cut_off(pool: PgPool) {
    let rows: Vec<Value> = (0..40_000).map(|n| json!([n])).collect();
    let (url, _) = stub(json!({
        "access_token": "t",
        "tables": [{ "name": "PrimaryResult", "columns": [{ "name": "n", "type": "long" }], "rows": rows }]
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "Az", "type": "grafana-azure-monitor-datasource", "url": url,
                "jsonData": { "tenantId": "t1", "clientId": "c1", "subscriptionId": "s1" },
                "secureJsonData": { "clientSecret": "s" } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "queryType": "Azure Log Analytics",
                 "azureLogAnalytics": { "workspace": "w1", "query": "Heartbeat" } }]),
    )
    .await;
    assert_eq!(status, 200, "{}", out["results"]["A"]["error"]);
    assert_eq!(values(&out, "A")[0].as_array().unwrap().len(), 40_000);
}

#[sqlx::test]
async fn math_between_queries_stays_within_its_memory_limit(pool: PgPool) {
    let data = create(&pool, json!({ "name": "T", "type": "testdata" })).await;
    let ask = || {
        query(
            &pool,
            json!([
                { "refId": "A", "datasource": { "uid": data }, "scenarioId": "csv_metric_values", "stringInput": "1,2,3" },
                { "refId": "B", "datasource": { "uid": "__expr__" }, "type": "math", "expression": "$A + $A" },
            ]),
        )
    };
    let (status, out) = limited(|l| l.math_memory = 10, ask()).await;
    assert_eq!(status, 400, "{out}");
    assert!(
        out["results"]["B"]["error"].as_str().unwrap().contains("labels match"),
        "{out}"
    );
    assert_eq!(limited(|l| l.math_memory = 0, ask()).await.0, 200);
    let set = |name: &str| (name == "ZENITH_EXPRESSIONS_MATH_EXPRESSION_MEMORY_LIMIT").then(|| "10".into());
    let settings = crate::platform::read(set).unwrap();
    assert_eq!(super::Limits::from(&settings).math_memory, 10);
}

/// A SOCKS5 proxy that leads every connection to `to`, and notes the user and the address asked for.
async fn socks_proxy(
    to: String,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

    async fn serve(mut near: impl AsyncRead + AsyncWrite + Unpin, to: String, seen: &std::sync::Mutex<Vec<String>>) {
        let mut head = [0; 2];
        near.read_exact(&mut head).await.unwrap();
        let mut methods = vec![0; usize::from(head[1])];
        near.read_exact(&mut methods).await.unwrap();
        let mut note = String::new();
        if methods.contains(&2) {
            near.write_all(&[5, 2]).await.unwrap();
            near.read_exact(&mut head).await.unwrap();
            let mut user = vec![0; usize::from(head[1])];
            near.read_exact(&mut user).await.unwrap();
            let mut password = vec![0; usize::from(near.read_u8().await.unwrap())];
            near.read_exact(&mut password).await.unwrap();
            note = format!(
                "{}:{} ",
                String::from_utf8_lossy(&user),
                String::from_utf8_lossy(&password)
            );
            near.write_all(&[1, 0]).await.unwrap();
        } else {
            near.write_all(&[5, 0]).await.unwrap();
        }
        let mut request = [0; 4];
        near.read_exact(&mut request).await.unwrap();
        assert_eq!(request[3], 3, "the name is left to the proxy");
        let mut name = vec![0; usize::from(near.read_u8().await.unwrap())];
        near.read_exact(&mut name).await.unwrap();
        let port = near.read_u16().await.unwrap();
        note += &format!("{}:{port}", String::from_utf8_lossy(&name));
        seen.lock().unwrap().push(note);
        let mut far = tokio::net::TcpStream::connect(to).await.unwrap();
        near.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    }

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (to, log, tls) = (to.clone(), log.clone(), tls.clone());
            tokio::spawn(async move {
                match tls {
                    Some(tls) => {
                        if let Ok(stream) = tls.accept(stream).await {
                            serve(stream, to, &log).await;
                        }
                    }
                    None => serve(stream, to, &log).await,
                }
            });
        }
    });
    (address, seen)
}

#[sqlx::test]
async fn data_sources_connect_through_the_socks_proxy(pool: PgPool) {
    let (url, _) = stub(
        json!({ "status": "success", "data": { "resultType": "vector", "result": [
        { "metric": {}, "value": [1700000000, "7"] }
    ] } }),
    )
    .await;
    let (address, seen) = socks_proxy(url.trim_start_matches("http://").to_owned(), None).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": "http://metrics.internal:9090",
                "jsonData": { "enableSecureSocksProxy": true },
                "secureJsonData": { "secureSocksProxyPassword": "p@ss word" } }),
    )
    .await;
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up", "instant": true }]),
        )
    };
    // Without a proxy on the server, the source is refused rather than reached directly.
    let (status, out) = ask().await;
    assert_eq!(status, 400);
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("SOCKS"),
        "{out}"
    );

    let settings = crate::platform::read(|name| match name {
        "ZENITH_SECURE_SOCKS_DATASOURCE_PROXY_ENABLED" => Some("true".into()),
        "ZENITH_SECURE_SOCKS_DATASOURCE_PROXY_ALLOW_INSECURE" => Some("true".into()),
        "ZENITH_SECURE_SOCKS_DATASOURCE_PROXY_PROXY_ADDRESS" => Some(address.clone()),
        _ => None,
    })
    .unwrap();
    let server = super::Limits::from(&settings).socks;
    let (status, out) = limited(|l| l.socks = server, ask()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        *seen.lock().unwrap(),
        [format!("{uid}:p@ss word metrics.internal:9090")]
    );
}

#[sqlx::test]
async fn the_socks_proxy_gets_the_client_certificate_and_carries_sql(pool: PgPool) {
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            RootCertStore, ServerConfig,
            crypto::ring,
            pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
            server::WebPkiClientVerifier,
        },
    };
    let own = |name: &str| rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
    let (server, client) = (own("proxy.internal"), own("client"));
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(ring::default_provider());
    let mut trusted = RootCertStore::empty();
    trusted.add(client.cert.der().clone()).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(std::sync::Arc::new(trusted), provider.clone())
        .build()
        .unwrap();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(server.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![server.cert.der().clone()], key)
        .unwrap();
    let folder = std::env::temp_dir().join(format!("zenith-socks-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = |name: &str, text: String| {
        let path = folder.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    };

    // The test database server, under a name only the proxy knows.
    let database = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    let real = format!("{}:{}", database.host_str().unwrap(), database.port().unwrap());
    let tls = TlsAcceptor::from(std::sync::Arc::new(config));
    let (address, seen) = socks_proxy(real, Some(tls)).await;
    let uid = create(
        &pool,
        json!({ "name": "Db", "type": "postgres", "url": "db.internal:5432",
                "user": database.username(), "database": database.path().trim_start_matches('/'),
                "jsonData": { "enableSecureSocksProxy": true, "sslmode": "disable" },
                "secureJsonData": { "password": database.password().unwrap_or("") } }),
    )
    .await;
    let proxy = super::socks::Server {
        address,
        insecure: false,
        root_ca: Some(file("ca.pem", server.cert.pem())),
        certificate: Some(file("client.pem", client.cert.pem())),
        key: Some(file("client.key", client.signing_key.serialize_pem())),
        server_name: Some("proxy.internal".into()),
    };
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "rawSql": "SELECT 41 + 1 AS n" }]),
        )
    };
    let (status, out) = limited(|l| l.socks = Some(proxy.clone()), ask()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[42.0]]));
    assert_eq!(*seen.lock().unwrap(), ["db.internal:5432"]);
    let anonymous = super::socks::Server {
        certificate: None,
        ..proxy.clone()
    };
    assert_eq!(limited(|l| l.socks = Some(anonymous), ask()).await.0, 400);
    std::fs::remove_dir_all(folder).unwrap();
}

#[sqlx::test]
async fn the_built_in_source_needs_no_setup(pool: PgPool) {
    let (status, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "type": "datasource", "uid": "grafana" },
                 "queryType": "randomWalk", "maxDataPoints": 5 }]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[1].as_array().map(Vec::len), Some(5));
}

#[sqlx::test]
async fn the_built_in_source_reads_annotations_and_streams_lines(pool: PgPool) {
    let note = json!({ "time": 1700000000000i64, "text": "deploy", "tags": ["a", "b"] });
    let (status, out) = call(&pool, "POST", "/api/annotations", ADMIN, Some(note)).await;
    assert_eq!(status, 200, "{out}");
    let asked = json!([{ "refId": "A", "datasource": { "uid": "-- Grafana --" },
                         "queryType": "annotations", "tags": ["a"] }]);
    let (status, out) = query(&pool, asked).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A")[2], json!(["deploy"]), "{out}");
}

#[test]
fn a_panel_borrows_the_queries_of_another() {
    let mut board = json!({ "panels": [
        { "id": 1, "datasource": { "uid": "p" }, "targets": [{ "refId": "A", "expr": "up" }] },
        { "type": "row", "panels": [
            { "id": 2, "datasource": { "uid": "-- Dashboard --" }, "targets": [{ "panelId": 1 }] }
        ] }
    ] });
    super::query::borrow_panels(&mut board);
    let copy = &board["panels"][1]["panels"][0];
    assert_eq!(copy["targets"][0]["expr"], "up");
    assert_eq!(copy["datasource"]["uid"], "p");
}

#[sqlx::test]
async fn a_cached_source_is_asked_once_until_cleaned(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } })).await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up" }]),
        )
    };
    let cache = format!("/api/datasources/{uid}/cache");
    let (status, out) = call(&pool, "POST", &format!("{cache}/enable"), ADMIN, None).await;
    assert_eq!((status, &out["enabled"]), (200, &json!(true)), "{out}");
    ask().await;
    ask().await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    call(&pool, "POST", &format!("{cache}/clean"), ADMIN, None).await;
    ask().await;
    assert_eq!(seen.lock().unwrap().len(), 2);
    let (status, _) = call(&pool, "POST", &cache, ADMIN, Some(json!({ "ttlQueriesMs": 0 }))).await;
    assert_eq!(status, 400);
}

#[sqlx::test]
async fn tempo_draws_its_service_map_from_prometheus(pool: PgPool) {
    let (url, _) = stub(
        json!({ "status": "success", "data": { "resultType": "vector", "result": [
        { "metric": { "client": "web", "server": "db" }, "value": [1700000000, "4"] }
    ] } }),
    )
    .await;
    let prom = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let tempo = create(
        &pool,
        json!({ "name": "T", "type": "tempo", "url": url,
                "jsonData": { "serviceMap": { "datasourceUid": prom } } }),
    )
    .await;
    let asked = json!([{ "refId": "A", "datasource": { "uid": tempo }, "queryType": "serviceMap" }]);
    let (status, out) = query(&pool, asked).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["results"]["A"]["frames"].as_array().map(Vec::len), Some(2), "{out}");
}

/// A FlightSQL server with one table: a column of numbers.
async fn flight_stub() -> String {
    use axum::{body::Body, http::Uri, response::Response};

    use super::grpc::{bytes_field, frame};

    let app = axum::Router::new().fallback(|uri: Uri| async move {
        let mut answers = Vec::new();
        if uri.path().ends_with("/GetFlightInfo") {
            let mut ticket = Vec::new();
            bytes_field(&mut ticket, 1, b"t");
            let mut endpoint = Vec::new();
            bytes_field(&mut endpoint, 1, &ticket);
            let mut info = Vec::new();
            bytes_field(&mut info, 3, &endpoint);
            answers.extend(frame(&info));
        } else {
            for (header, body) in [(super::arrow::tests::schema(), vec![]), super::arrow::tests::batch()] {
                let mut data = Vec::new();
                bytes_field(&mut data, 2, &header);
                bytes_field(&mut data, 1000, &body);
                answers.extend(frame(&data));
            }
        }
        Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::from(answers))
            .unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[sqlx::test]
async fn influxdb_cloud_answers_sql_over_flight(pool: PgPool) {
    let url = flight_stub().await;
    let uid = create(
        &pool,
        json!({ "name": "I", "type": "influxdb", "url": url,
                "jsonData": { "version": "SQL", "product": "InfluxDB Cloud Dedicated", "dbName": "d" } }),
    )
    .await;
    let asked = json!([{ "refId": "A", "datasource": { "uid": uid }, "rawSql": "SELECT n FROM t",
                         "format": "table" }]);
    let (status, out) = query(&pool, asked).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[7.0, null]]));
}

#[sqlx::test]
async fn elasticsearch_signs_with_sigv4_and_answers_esql(pool: PgPool) {
    let (url, seen) = stub(json!({
        "columns": [{ "name": "@timestamp", "type": "date" }, { "name": "n", "type": "long" }],
        "values": [["2023-11-14T22:13:20.000Z", 3]]
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "E", "type": "elasticsearch", "url": url,
                "jsonData": { "index": "logs", "sigV4Auth": true, "sigV4Region": "eu-west-1" },
                "secureJsonData": { "sigV4AccessKey": "AKID", "sigV4SecretKey": "hidden-key" } }),
    )
    .await;
    let own = create(
        &pool,
        json!({ "name": "Own", "type": "elasticsearch", "url": url,
                "jsonData": { "sigV4Auth": true, "sigV4Region": "eu-west-1", "sigV4AuthType": "default" } }),
    )
    .await;
    let ask = |uid: &str| {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "queryType": "esql",
                     "query": "FROM $__index | LIMIT 1" }]),
        )
    };
    let (status, out) = ask(&uid).await;
    assert_eq!(status, 400, "SigV4 is off by default: {out}");
    let (status, out) = limited(|l| (l.sigv4, l.sigv4_log) = (true, true), ask(&uid)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([[1700000000000i64], [3.0]]));
    // The server's own identity is never sent to a host outside AWS.
    let (status, out) = limited(|l| l.sigv4 = true, ask(&own)).await;
    assert_eq!(status, 400);
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("amazonaws.com"),
        "{out}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with("/_query ") && seen[0].contains("FROM logs | LIMIT 1"),
        "{seen:?}"
    );
    assert!(seen[0].contains("auth=AWS4-HMAC-SHA256 Credential=AKID/"), "{seen:?}");
    assert!(seen[0].contains("/eu-west-1/es/aws4_request"), "{seen:?}");
    assert!(!seen[0].contains("hidden-key"));
}

#[sqlx::test]
async fn the_data_proxy_keeps_to_its_whitelist(pool: PgPool) {
    let (url, seen) = stub(json!({ "data": [] })).await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let path = format!("/api/datasources/proxy/uid/{uid}/api/v1/labels");
    let ask = |list: String| limited(|l| l.proxy_whitelist = list, call(&pool, "GET", &path, ADMIN, None));
    assert_eq!(ask("other.test:9090".into()).await.0, 502);
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(ask(url.trim_start_matches("http://").to_owned()).await.0, 200);
}

#[sqlx::test]
async fn cloudwatch_searches_anomalies_annotations_and_roles(pool: PgPool) {
    let (url, seen) = stub(json!({
        "AssumeRoleResponse": { "AssumeRoleResult": { "Credentials":
            { "AccessKeyId": "TEMP", "SecretAccessKey": "s", "SessionToken": "session" } } },
        "MetricDataResults": [],
        "anomalies": [{ "patternString": "boom", "firstSeen": 1700000000000i64, "lastSeen": 1700000000000i64 }],
        "MetricAlarms": [{ "AlarmName": "high" }],
        "AlarmHistoryItems": [{ "Timestamp": 1700000000, "HistorySummary": "OK to ALARM" }],
        "queryId": "q1", "status": "Complete", "results": []
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url,
                "jsonData": { "defaultRegion": "eu-west-1", "assumeRoleArn": "arn:aws:iam::1:role/r",
                              "externalId": "ext" },
                "secureJsonData": { "accessKey": "AKID", "secretKey": "hidden-key" } }),
    )
    .await;
    let ds = json!({ "uid": uid });
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": ds, "namespace": "AWS/EC2", "metricName": "CPUUtilization",
              "dimensions": { "InstanceId": ["i-1", "i-2"], "Zone": "*" }, "accountId": "123" },
            { "refId": "B", "datasource": ds, "queryMode": "Logs", "logsMode": "Anomalies" },
            { "refId": "C", "datasource": ds, "queryMode": "Annotations", "namespace": "AWS/EC2",
              "metricName": "CPUUtilization" },
            { "refId": "D", "datasource": ds, "queryMode": "Logs", "expression": "fields @message",
              "logGroups": [{ "arn": "arn:aws:logs:eu-west-1:1:log-group:app:*", "name": "app" }] },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "B")[2], json!(["boom"]));
    assert_eq!(
        values(&out, "C"),
        json!([[1700000000000i64], ["high"], ["OK to ALARM"]])
    );
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("Action=AssumeRole") && seen.contains("ExternalId=ext"),
        "{seen}"
    );
    assert!(seen.contains("Credential=TEMP/"), "{seen}");
    assert!(
        seen.contains(
            r#"REMOVE_EMPTY(SEARCH('{\"AWS/EC2\",\"InstanceId\",\"Zone\"} MetricName=\"CPUUtilization\" \"InstanceId\"=(\"i-1\" OR \"i-2\") :aws.AccountId=\"123\"', 'Average', 60))"#
        ),
        "{seen}"
    );
    assert!(
        seen.contains("\"logGroupIdentifiers\":[\"arn:aws:logs:eu-west-1:1:log-group:app\"]"),
        "{seen}"
    );

    // Signing in as the server is off unless the operator allows it, and never goes to a chosen URL.
    let own = create(
        &pool,
        json!({ "name": "Own", "type": "cloudwatch", "url": url,
                "jsonData": { "defaultRegion": "eu-west-1", "authType": "default" } }),
    )
    .await;
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": own }, "namespace": "n", "metricName": "m" }]),
        )
    };
    let (status, out) = ask().await;
    assert_eq!(status, 400);
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("not allowed"),
        "{out}"
    );
    let (status, out) = limited(|l| l.aws_providers = "default".into(), ask()).await;
    assert_eq!(status, 400);
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("own URL"),
        "{out}"
    );
}

#[sqlx::test]
async fn azure_resource_graph_traces_and_clouds(pool: PgPool) {
    let (url, seen) = stub(json!({
        "access_token": "tok",
        "data": { "columns": [{ "name": "name", "type": "string" }], "rows": [["vm1"]] },
        "tables": [{ "columns": [], "rows": [
            ["op1", "s1", "op1", "GET /", "web", "2023-11-14T22:13:20Z", 12.5, "True"]
        ] }]
    }))
    .await;
    let source = |name: &str, extra: Value| {
        let mut data = json!({ "tenantId": "t1", "clientId": "c1", "subscriptionId": "s1" });
        data.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({ "name": name, "type": "grafana-azure-monitor-datasource", "url": url,
                "jsonData": data, "secureJsonData": { "clientSecret": "shh" } })
    };
    let uid = create(&pool, source("Az", json!({}))).await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "queryType": "Azure Resource Graph",
              "azureResourceGraph": { "query": "resources | project name" } },
            { "refId": "B", "datasource": { "uid": uid }, "queryType": "Azure Traces",
              "azureTraces": { "resources": ["/subscriptions/s1/x"], "operationId": "op1" } },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([["vm1"]]));
    assert_eq!(values(&out, "B")[2], json!([""]));
    assert_eq!(values(&out, "B")[7], json!([12.5]));
    assert!(seen.lock().unwrap().join("\n").contains("\"subscriptions\":[\"s1\"]"));

    let ask = |uid: String| {
        let pool = pool.clone();
        async move {
            let ask = json!([{ "refId": "A", "datasource": { "uid": uid }, "queryType": "Azure Resource Graph",
                               "azureResourceGraph": { "query": "q" } }]);
            let out = query(&pool, ask).await.1;
            out["results"]["A"]["error"].as_str().unwrap_or_default().to_owned()
        }
    };
    let unknown = create(&pool, source("Far", json!({ "cloudName": "far" }))).await;
    assert!(ask(unknown.clone()).await.contains("no Azure cloud"));
    let clouds = json!([{ "name": "far", "aadAuthority": "https://login.far.test",
                          "properties": { "resourceManager": "https://m.far.test", "logAnalytics": "https://l.far.test" } }]);
    assert_eq!(limited(|l| l.azure_clouds = clouds.to_string(), ask(unknown)).await, "");
    let machine = create(&pool, source("Msi", json!({ "azureAuthType": "msi" }))).await;
    assert!(ask(machine.clone()).await.contains("not allowed"));
    assert!(
        limited(|l| l.azure_managed_identity = true, ask(machine))
            .await
            .contains("own URL")
    );
    let workload = create(&pool, source("Wl", json!({ "azureAuthType": "workloadidentity" }))).await;
    assert!(ask(workload).await.contains("not allowed"));
}

#[sqlx::test]
async fn google_cloud_objectives_and_query_language(pool: PgPool) {
    let made = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
        .output()
        .expect("openssl is needed for this test");
    let (url, seen) = stub(json!({
        "access_token": "tok",
        "timeSeriesDescriptor": { "labelDescriptors": [{ "key": "zone" }], "pointDescriptors": [{ "key": "cpu" }] },
        "timeSeriesData": [{ "labelValues": [{ "stringValue": "a" }], "pointData": [
            { "values": [{ "doubleValue": 2 }], "timeInterval": { "endTime": "2023-11-14T22:13:20Z" } }
        ] }]
    }))
    .await;
    let uid = create(
        &pool,
        json!({ "name": "GCM", "type": "stackdriver", "url": url,
                "jsonData": { "clientEmail": "a@p.iam.gserviceaccount.com", "defaultProject": "p1" },
                "secureJsonData": { "privateKey": String::from_utf8(made.stdout).unwrap() } }),
    )
    .await;
    let (status, out) = query(
        &pool,
        json!([
            { "refId": "A", "datasource": { "uid": uid }, "queryType": "slo", "sloQuery": {
                "serviceId": "s", "sloId": "o", "selectorName": "select_slo_burn_rate", "lookbackPeriod": "3600s" } },
            { "refId": "B", "datasource": { "uid": uid }, "queryType": "timeSeriesQuery",
              "timeSeriesQuery": { "query": "fetch gce_instance" } },
        ]),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "B"), json!([[1700000000000i64], [2.0]]));
    let seen = seen.lock().unwrap().join("\n");
    assert!(
        seen.contains("filter=select_slo_burn_rate%28%22projects%2Fp1%2Fservices%2Fs"),
        "{seen}"
    );
    assert!(
        seen.contains("fetch gce_instance | within d'2023/11/14 22:13:20', d'2023/11/14 22:14:20'"),
        "{seen}"
    );

    let machine = create(
        &pool,
        json!({ "name": "Gce", "type": "stackdriver",
                "jsonData": { "authenticationType": "gce", "defaultProject": "p1" } }),
    )
    .await;
    let ask = json!([{ "refId": "A", "datasource": { "uid": machine }, "queryType": "timeSeriesQuery",
                       "timeSeriesQuery": { "query": "q" } }]);
    let (_, out) = query(&pool, ask).await;
    assert!(
        out["results"]["A"]["error"].as_str().unwrap().contains("not allowed"),
        "{out}"
    );
}

#[sqlx::test]
async fn cloud_lookups_fill_variables(pool: PgPool) {
    let (url, seen) = stub(json!({
        "Metrics": [{ "Namespace": "AWS/EC2", "MetricName": "CPU", "Dimensions": [{ "Name": "InstanceId", "Value": "i-1" }] }],
        "NextToken": "more",
        "access_token": "tok",
        "value": [{ "displayName": "Prod", "subscriptionId": "s1" }],
        "nextLink": "https://elsewhere.test/next"
    }))
    .await;
    let cw = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url, "jsonData": { "defaultRegion": "eu-west-1" },
                "secureJsonData": { "accessKey": "a", "secretKey": "b" } }),
    )
    .await;
    let az = create(
        &pool,
        json!({ "name": "Az", "type": "grafana-azure-monitor-datasource", "url": url,
                "jsonData": { "tenantId": "t1", "clientId": "c1" }, "secureJsonData": { "clientSecret": "s" } }),
    )
    .await;
    let ask = || {
        query(
            &pool,
            json!([
                { "refId": "A", "datasource": { "uid": cw }, "queryMode": "Variable", "lookup": "dimensionValues",
                  "namespace": "AWS/EC2", "dimensionKey": "InstanceId" },
                { "refId": "B", "datasource": { "uid": az }, "queryType": "Variable", "lookup": "subscriptions" },
            ]),
        )
    };
    let (status, out) = limited(|l| l.aws_list_metrics_pages = 2, ask()).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(values(&out, "A"), json!([["i-1"], ["i-1"]]));
    assert_eq!(values(&out, "B"), json!([["Prod"], ["s1"]]));
    // Both lists were cut: by the page limit, and by a next page somewhere else.
    for id in ["A", "B"] {
        let meta = &out["results"][id]["frames"][0]["schema"]["meta"];
        assert!(meta.to_string().contains("cut short"), "{out}");
    }
    let seen = seen.lock().unwrap().join("\n");
    assert_eq!(seen.matches("\"Namespace\":\"AWS/EC2\"").count(), 2, "{seen}");
}

#[sqlx::test]
async fn series_limit_caller_headers_and_cloudwatch_label(pool: PgPool) {
    let (url, seen) = stub(
        json!({ "status": "success", "data": { "resultType": "vector", "result": [
        { "metric": { "a": "1" }, "value": [1700000000, "1"] },
        { "metric": { "a": "2" }, "value": [1700000000, "2"] }
    ] }, "MetricDataResults": [] }),
    )
    .await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let ask = || {
        query(
            &pool,
            json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up", "instant": true }]),
        )
    };
    let (_, out) = ask().await;
    assert_eq!(out["results"]["A"]["frames"].as_array().unwrap().len(), 2);
    assert!(seen.lock().unwrap().last().unwrap().contains("user= "));
    let (_, out) = limited(|l| (l.series, l.send_user_header) = (1, true), ask()).await;
    let frames = out["results"]["A"]["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 1, "{out}");
    assert!(
        frames[0]["schema"]["meta"].to_string().contains("first 1 series"),
        "{out}"
    );
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert!(!last.contains("user= ") && last.contains("user="), "{last}");

    let cw = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url, "jsonData": { "defaultRegion": "eu-west-1" },
                "secureJsonData": { "accessKey": "a", "secretKey": "b" } }),
    )
    .await;
    let metric = json!([{ "refId": "A", "datasource": { "uid": cw }, "namespace": "n", "metricName": "m",
                          "label": "${PROP('Dim.InstanceId')}" }]);
    assert_eq!(query(&pool, metric).await.0, 200);
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert!(last.contains("\"Label\":\"${PROP('Dim.InstanceId')}\""), "{last}");
    assert!(last.contains("\"EndTime\":1700000100"), "{last}");
}

#[sqlx::test]
async fn pages_and_proxy_requests_say_who_asks(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } })).await;
    let uid = create(&pool, json!({ "name": "P", "type": "prometheus", "url": url })).await;
    let page = format!("/explore?source={uid}&q=up");
    let proxy = format!("/api/datasources/proxy/uid/{uid}/api/v1/query");
    let board = json!({ "dashboard": { "uid": "who", "title": "Who", "panels": [
        { "id": 1, "type": "timeseries", "title": "Up", "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 },
          "datasource": { "uid": uid }, "targets": [{ "refId": "A", "expr": "up" }] }
    ] } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await.0,
        200
    );
    for path in [page, proxy, "/d/who".to_owned()] {
        let before = seen.lock().unwrap().len();
        let change = |l: &mut super::Limits| (l.send_user_header, l.forward_user_agent) = (true, true);
        assert_eq!(limited(change, call(&pool, "GET", &path, ADMIN, None)).await.0, 200);
        let log = seen.lock().unwrap();
        let last = log.last().unwrap();
        assert!(log.len() > before, "{path} asked nothing");
        assert!(
            last.contains("user=superadmin@example.com agent=test-browser/1"),
            "{path}: {last}"
        );
    }
}

#[sqlx::test]
async fn azure_authentication_signs_requests_once_the_server_allows_it(pool: PgPool) {
    let (url, seen) = stub(json!({ "access_token": "azure-token", "data": [] })).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url,
                "jsonData": { "azureAuth": true, "cloudName": "near", "tenantId": "t1", "clientId": "c1" },
                "secureJsonData": { "clientSecret": "hidden-secret" } }),
    )
    .await;
    let path = format!("/api/datasources/proxy/uid/{uid}/api/v1/labels");
    let clouds = json!([{ "name": "near", "aadAuthority": url,
                          "properties": { "resourceManager": url, "logAnalytics": url } }])
    .to_string();
    call(&pool, "GET", &path, ADMIN, None).await;
    assert!(!seen.lock().unwrap().concat().contains("azure-token"));
    let allowed = |l: &mut super::Limits| (l.azure_auth, l.azure_clouds) = (true, clouds);
    assert_eq!(limited(allowed, call(&pool, "GET", &path, ADMIN, None)).await.0, 200);
    let seen = seen.lock().unwrap();
    assert!(seen.last().unwrap().contains("auth=Bearer azure-token"), "{seen:?}");
}

#[sqlx::test]
async fn exemplars_come_with_their_trace_link_and_pass_transformations(pool: PgPool) {
    let (url, _) = stub(
        json!({ "status": "success", "data": [{ "seriesLabels": { "job": "api" },
        "exemplars": [{ "labels": { "traceID": "abc" }, "value": "0.5", "timestamp": 1700000000.5 }] }] }),
    )
    .await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url,
                "jsonData": { "exemplarTraceIdDestinations": [{ "name": "traceID", "datasourceUid": "tempo" }] } }),
    )
    .await;
    let source = super::find_uid(&pool, 1, &uid).await.unwrap();
    let range = super::query::Range {
        from: 1_699_999_000_000,
        to: 1_700_001_000_000,
    };
    let asked = json!({ "expr": "up", "exemplar": true });
    let frames = super::http::prometheus(&source, &super::Secrets::default(), &asked, range)
        .await
        .unwrap();
    let frame = frames.iter().find(|frame| frame.exemplar).unwrap();
    let wire = frame.to_json("A");
    assert_eq!(wire["schema"]["meta"]["custom"]["resultType"], "exemplar");
    assert!(
        wire.to_string().contains("/explore?source=tempo&q=abc&view=trace"),
        "{wire}"
    );
    let kept = super::transform::apply(frames, &[json!({ "id": "reduce", "options": {} })]).unwrap();
    assert!(kept.iter().any(|frame| frame.exemplar));
}

#[sqlx::test]
async fn an_azure_audience_replaces_the_usual_one(pool: PgPool) {
    let (url, seen) = stub(json!({ "access_token": "t", "data": [] })).await;
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url,
                "jsonData": { "azureAuth": true, "cloudName": "near", "tenantId": "t1", "clientId": "c1",
                              "azureEndpointResourceId": "https://own.test/" },
                "secureJsonData": { "clientSecret": "hidden-secret" } }),
    )
    .await;
    let clouds = json!([{ "name": "near", "aadAuthority": url,
                          "properties": { "resourceManager": url, "logAnalytics": url } }])
    .to_string();
    let path = format!("/api/datasources/proxy/uid/{uid}/api/v1/labels");
    let allowed = |l: &mut super::Limits| (l.azure_auth, l.azure_clouds) = (true, clouds);
    limited(allowed, call(&pool, "GET", &path, ADMIN, None)).await;
    let seen = seen.lock().unwrap().concat();
    assert!(seen.contains("scope=https%3A%2F%2Fown.test%2F.default"), "{seen}");
}

async fn loaded(pool: &PgPool, uid: &str) -> (super::DataSource, super::Secrets) {
    let source = super::find_uid(pool, 1, uid).await.unwrap();
    let secrets = super::Key::from_env().open(&source.owner(), &source.secrets).unwrap();
    (source, secrets)
}

fn said(seen: &std::sync::Mutex<Vec<String>>) -> String {
    std::mem::take(&mut *seen.lock().unwrap()).join("\n")
}

#[sqlx::test]
async fn settings_shape_prometheus_and_loki_requests(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } })).await;
    let mut prom = json!({ "name": "P", "type": "prometheus", "url": url,
        "jsonData": { "httpMode": "GET", "customQueryParameters": "partial_response=true&x=a%20b" } });
    let uid = create(&pool, prom.clone()).await;
    query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "up" }]),
    )
    .await;
    let sent = said(&seen);
    // GET carries the query in the address, with the extra parameters and an empty body.
    assert!(sent.contains("/api/v1/query_range?query=up&"), "{sent}");
    assert!(sent.contains("partial_response=true&x=a+b  auth="), "{sent}");
    prom["name"] = json!("P2");
    prom["type"] = json!("loki");
    let uid = create(&pool, prom).await;
    query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": uid }, "expr": "{a=\"b\"}" }]),
    )
    .await;
    let sent = said(&seen);
    assert!(sent.contains("partial_response=true"), "{sent}");
}

#[sqlx::test]
async fn a_moving_range_asks_only_for_its_new_end(pool: PgPool) {
    let starts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = starts.clone();
    // A point every 15 seconds, like a real server from the asked start on.
    let app = Router::new().fallback(move |axum::Form(form): axum::Form<HashMap<String, String>>| {
        let at = |name: &str| form[name].parse::<f64>().unwrap() as i64;
        let (start, end) = (at("start"), at("end"));
        log.lock().unwrap().push(start - 1_700_000_000);
        let points: Vec<Value> = (start..=end).step_by(15).map(|t| json!([t, "1"])).collect();
        let result = json!([{ "metric": { "job": "a" }, "values": points }]);
        async move { axum::Json(json!({ "status": "success", "data": { "resultType": "matrix", "result": result } })) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let uid = create(
        &pool,
        json!({ "name": "P", "type": "prometheus", "url": url,
            "jsonData": { "incrementalQuerying": true, "incrementalQueryOverlapWindow": "15s" } }),
    )
    .await;
    // Seconds after the first asked moment, for a window of a minute.
    for (from, points) in [
        (0, [-5, 10, 25, 40, 55]),
        (15, [10, 25, 40, 55, 70]),
        (0, [-5, 10, 25, 40, 55]),
    ] {
        let from = 1_700_000_000_000_i64 + from * 1000;
        let body = json!({ "from": from.to_string(), "to": (from + 60_000).to_string(), "queries": [
            { "refId": "A", "datasource": { "uid": uid }, "expr": "up", "intervalMs": 15000 }] });
        let (status, out) = call(&pool, "POST", "/api/ds/query", ADMIN, Some(body)).await;
        assert_eq!(status, 200, "{out}");
        let wanted = points.map(|p: i64| 1_700_000_000_000 + p * 1000);
        assert_eq!(values(&out, "A")[0], json!(wanted), "{out}");
        assert_eq!(values(&out, "A")[1].as_array().unwrap().len(), 5, "{out}");
    }
    // The second request leaves out what is kept, the third goes further back than that.
    assert_eq!(*starts.lock().unwrap(), [-5, 40, -5]);
}

#[sqlx::test]
async fn settings_shape_search_influx_and_profile_requests(pool: PgPool) {
    let (url, seen) = stub(json!({
        "hits": { "hits": [{ "_source": { "@timestamp": 1700000001000_i64, "a": "x", "msg": "hello", "sev": "warn" } }] },
        "results": [{ "series": [
            { "name": "one", "columns": ["time", "v"], "values": [[1, 2]] },
            { "name": "two", "columns": ["time", "v"], "values": [[1, 2]] }] }]
    }))
    .await;
    let es = create(
        &pool,
        json!({ "name": "E", "type": "elasticsearch", "url": url, "jsonData": {
            "logMessageField": "msg", "logLevelField": "sev", "maxConcurrentShardRequests": "3" } }),
    )
    .await;
    let logs = json!([{ "refId": "A", "datasource": { "uid": es }, "metrics": [{ "type": "logs", "id": "1" }] }]);
    let (_, out) = query(&pool, logs).await;
    let fields = &out["results"]["A"]["frames"][0]["schema"]["fields"];
    assert_eq!(fields[1]["name"], "msg", "{out}");
    assert!(fields.to_string().contains("\"level\""), "{out}");
    let sent = said(&seen);
    assert!(sent.contains("max_concurrent_shard_requests=3"), "{sent}");

    let influx = create(
        &pool,
        json!({ "name": "I", "type": "influxdb", "url": url, "jsonData": { "dbName": "d", "maxSeries": 1 } }),
    )
    .await;
    let (_, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": influx }, "rawQuery": true, "query": "SELECT v FROM m" }]),
    )
    .await;
    assert_eq!(out["results"]["A"]["frames"].as_array().unwrap().len(), 1, "{out}");
    said(&seen);

    let profiles = create(
        &pool,
        json!({ "name": "Y", "type": "grafana-pyroscope-datasource", "url": url, "jsonData": { "minStep": "30s" } }),
    )
    .await;
    query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": profiles }, "queryType": "metrics", "profileTypeId": "cpu" }]),
    )
    .await;
    let sent = said(&seen);
    assert!(sent.contains("\"step\":30"), "{sent}");
}

#[sqlx::test]
async fn settings_shape_cloud_sign_in_and_lookups(pool: PgPool) {
    let (url, seen) = stub(json!({ "access_token": "tok", "value": [], "Metrics": [] })).await;
    let made = std::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=zenith"])
        .args(["-keyout", "/dev/stdout", "-out", "/dev/stdout"])
        .output()
        .unwrap();
    let pem = String::from_utf8(made.stdout).unwrap();
    let block = |label: &str| {
        let from = pem.find(&format!("-----BEGIN {label}")).unwrap();
        let end = format!("-----END {label}-----");
        pem[from..from + pem[from..].find(&end).unwrap() + end.len()].to_owned()
    };
    let (key, certificate) = (block("PRIVATE KEY"), block("CERTIFICATE"));
    let azure = create(
        &pool,
        json!({ "name": "Az", "type": "grafana-azure-monitor-datasource", "url": url,
            "jsonData": { "azureAuthType": "clientcertificate", "tenantId": "t1", "clientId": "c1",
                          "subscriptionId": "s1" },
            "secureJsonData": { "clientCertificate": certificate, "privateKey": key } }),
    )
    .await;
    let (source, secrets) = loaded(&pool, &azure).await;
    let _ = super::cloud::azure_health(&source, &secrets).await;
    let sent = said(&seen);
    assert!(
        sent.contains("client_assertion=") && sent.contains("jwt-bearer"),
        "{sent}"
    );

    // The same pair packed into one file with a password.
    let mut packing = std::process::Command::new("openssl")
        .args(["pkcs12", "-export", "-passout", "pass:pw"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut packing.stdin.take().unwrap(), pem.as_bytes()).unwrap();
    let packed = packing.wait_with_output().unwrap().stdout;
    let packed = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, packed);
    for (name, password, opens) in [("Packed", "pw", true), ("Locked", "other", false)] {
        let uid = create(
            &pool,
            json!({ "name": name, "type": "grafana-azure-monitor-datasource", "url": url,
                "jsonData": { "azureAuthType": "clientcertificate", "tenantId": "t1", "clientId": "c1",
                              "subscriptionId": "s1", "certificateFormat": "pfx" },
                "secureJsonData": { "clientCertificate": packed, "certificatePassword": password } }),
        )
        .await;
        let (source, secrets) = loaded(&pool, &uid).await;
        let health = super::cloud::azure_health(&source, &secrets).await;
        let refused = health.is_err_and(|error| error.contains("check its password"));
        assert_eq!(refused, !opens, "{name}");
        assert_eq!(said(&seen).contains("client_assertion="), opens, "{name}");
    }

    let google = create(
        &pool,
        json!({ "name": "G", "type": "stackdriver", "url": url,
            "jsonData": { "clientEmail": "a@b.test", "tokenUri": format!("{url}/own-token") },
            "secureJsonData": { "privateKey": key } }),
    )
    .await;
    let (source, secrets) = loaded(&pool, &google).await;
    assert_eq!(super::cloud::google_token(&source, &secrets).await.unwrap(), "tok");
    let sent = said(&seen);
    assert!(sent.contains("/own-token "), "{sent}");

    let cw = create(
        &pool,
        json!({ "name": "CW", "type": "cloudwatch", "url": url,
            "jsonData": { "defaultRegion": "eu-west-1", "customMetricsNamespaces": "Mine, Other" },
            "secureJsonData": { "accessKey": "a", "secretKey": "b" } }),
    )
    .await;
    let (_, out) = query(
        &pool,
        json!([{ "refId": "A", "datasource": { "uid": cw }, "queryMode": "Variable", "lookup": "namespaces" }]),
    )
    .await;
    assert_eq!(values(&out, "A"), json!([["Mine", "Other"], ["Mine", "Other"]]));
}

#[sqlx::test]
async fn a_source_says_how_long_lookups_are_kept_or_not_at_all(pool: PgPool) {
    let (url, seen) = stub(json!({ "status": "success", "data": [] })).await;
    for (name, settings, asked) in [
        ("kept", json!({ "cacheLevel": "Low" }), 1),
        ("never", json!({ "cacheLevel": "None" }), 2),
        ("off", json!({ "disableGrafanaCache": true }), 2),
    ] {
        let source = json!({ "name": name, "type": "prometheus", "url": url, "jsonData": settings });
        let uid = create(&pool, source).await;
        let on = format!("/api/datasources/{uid}/cache/enable");
        assert_eq!(call(&pool, "POST", &on, ADMIN, None).await.0, 200);
        let path = format!("/api/datasources/uid/{uid}/resources/api/v1/labels");
        for _ in 0..2 {
            assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 200);
        }
        assert_eq!(said(&seen).matches("/api/v1/labels").count(), asked, "{name}");
    }
}
