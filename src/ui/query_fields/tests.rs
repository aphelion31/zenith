use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use sqlx::PgPool;

use crate::tests::call;
use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;

fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

#[test]
fn every_queryable_kind_has_fields() {
    for kind in [
        "prometheus",
        "loki",
        "postgres",
        "grafana-postgresql-datasource",
        "mysql",
        "testdata",
        "grafana-testdata-datasource",
        "influxdb",
        "elasticsearch",
        "grafana-opensearch-datasource",
        "graphite",
        "opentsdb",
        "tempo",
        "jaeger",
        "zipkin",
        "pyroscope",
        "grafana-pyroscope-datasource",
        "parca",
        "cloudwatch",
        "grafana-azure-monitor-datasource",
        "stackdriver",
    ] {
        assert!(!fields(kind).is_empty(), "{kind}");
    }
}

#[test]
fn each_shape_goes_into_the_target_and_back() {
    let all: [Field; 7] = [
        ("a.line", "", Shape::Line),
        ("number", "", Shape::Number),
        ("choice", "", Shape::Choice(&[("", "A"), ("1", "B")])),
        ("tick", "", Shape::Tick(true)),
        ("list", "", Shape::List),
        ("words", "", Shape::Words),
        ("pairs.0.tags", "", Shape::Pairs),
    ];
    let typed = form(&[
        ("x.a.line", "text"),
        ("x.number", "7"),
        ("x.choice", "1"),
        ("has_x.tick", "1"),
        ("x.list", "a, b"),
        ("x.words", "metric.type = up"),
        ("x.pairs.0.tags", "host=a\nzone=b,c"),
    ]);
    let mut target = json!({ "kept": true });
    apply(&all, &mut target, &typed, "x.");
    assert_eq!(
        target,
        json!({ "kept": true, "a": { "line": "text" }, "number": 7, "choice": 1, "tick": false,
                "list": ["a", "b"], "words": ["metric.type", "=", "up"],
                "pairs": [{ "tags": { "host": "a", "zone": ["b", "c"] } }] })
    );

    // What the boxes show, sent back unchanged, leaves the target as it is.
    let again: HashMap<String, String> = inputs(&all, &target, "x.")
        .into_iter()
        .flat_map(|x| match (x.shape, x.value.as_str()) {
            ("tick", "true") => vec![(format!("has_{}", x.name), "1".into()), (x.name, "on".into())],
            ("tick", _) => vec![(format!("has_{}", x.name), "1".into())],
            _ => vec![(x.name, x.value)],
        })
        .collect();
    let before = target.clone();
    apply(&all, &mut target, &again, "x.");
    assert_eq!(target, before);

    // Emptied boxes take their parents with them.
    let emptied = form(&[("x.a.line", ""), ("x.pairs.0.tags", "")]);
    apply(&all, &mut target, &emptied, "x.");
    assert_eq!(target["a"], Value::Null);
    assert!(target.get("pairs").is_none() && target["kept"] == true);
}

#[test]
fn an_elasticsearch_query_gets_ids_and_something_to_group_by() {
    let mut target = json!({});
    finish("elasticsearch", &mut target);
    assert_eq!(
        target,
        json!({ "metrics": [{ "type": "count", "id": "1" }],
                "bucketAggs": [{ "type": "date_histogram", "id": "101" }] })
    );
    let mut logs = json!({ "metrics": [{ "type": "logs" }] });
    finish("elasticsearch", &mut logs);
    assert!(logs["bucketAggs"].is_null());
}

#[test]
fn the_logs_builder_writes_the_kql() {
    let mut target = json!({ "azureLogAnalytics": { "query": "kept" } });
    finish("grafana-azure-monitor-datasource", &mut target);
    assert_eq!(target["azureLogAnalytics"]["query"], "kept");
    target["azureLogAnalytics"]["builder"] = json!({ "table": "Heartbeat", "columns": ["Computer"],
        "filters": "Level == \"Error\"\n\nValue > 1", "limit": 5 });
    finish("grafana-azure-monitor-datasource", &mut target);
    assert_eq!(
        target["azureLogAnalytics"]["query"],
        "Heartbeat\n| where Level == \"Error\"\n| where Value > 1\n| project Computer\n| take 5"
    );
    target["azureLogAnalytics"]["builder"]["groupBy"] = json!(["Computer", "Level"]);
    finish("grafana-azure-monitor-datasource", &mut target);
    let query = target["azureLogAnalytics"]["query"].as_str().unwrap();
    assert!(
        query.contains("summarize count() by Computer, Level") && !query.contains("project"),
        "{query}"
    );
}

#[test]
fn boxes_wait_for_a_choice_the_form_offers() {
    let mut used = std::collections::HashSet::new();
    for kind in [
        "testdata",
        "cloudwatch",
        "grafana-azure-monitor-datasource",
        "stackdriver",
        "jaeger",
        "pyroscope",
    ] {
        let shown = inputs(fields(kind), &json!({}), "q.");
        for x in &shown {
            let Some((by, choices)) = &x.when else { continue };
            let decider = shown.iter().find(|d| d.name == *by).unwrap();
            assert!(decider.when.is_none(), "{kind} {}", decider.label);
            for choice in choices.split('|') {
                assert!(
                    decider.options.iter().any(|o| o.0 == choice),
                    "{kind} {} {choice}",
                    x.label
                );
            }
            used.insert(x.label);
        }
    }
    assert!(
        used.contains("Random walk: noise") && used.contains("Logs builder: most rows"),
        "{used:?}"
    );
    // The built-in source draws its query type outside this table.
    let live = &inputs(fields("-- Grafana --"), &json!({}), "q0.")[0];
    assert_eq!(live.when, Some(("q0.queryType".to_owned(), "measurements".to_owned())));
    // A search of another source has the same label and its own choice, a source without the box none.
    assert!(inputs(fields("tempo"), &json!({}), "").iter().all(|x| x.when.is_none()));
}

const ADMIN: Option<&str> = Some("superadmin");

/// The queries each source is asked before a row's value is put in.
fn plain_query(source: &str) -> Value {
    match source {
        "stackdriver" => json!({ "intervalMs": 60000,
            "timeSeriesList": { "projectName": "p", "filters": ["metric.type", "=", "a"] },
            "timeSeriesQuery": { "projectName": "p", "query": "fetch x" },
            "promQLQuery": { "projectName": "p", "expr": "up" },
            "sloQuery": { "projectName": "p", "serviceId": "s", "sloId": "o", "selectorName": "select_slo_health" } }),
        "cloudwatch" => json!({ "intervalMs": 60000, "namespace": "AWS/EC2", "metricName": "CPU",
            "expression": "fields @message | $__source", "promqlExpression": "up", "sqlExpression": "SELECT 1" }),
        // No randomness, so that only the field can change the answer.
        "testdata" => json!({ "startValue": 50, "spread": 0, "maxDataPoints": 5 }),
        "elasticsearch" => json!({ "intervalMs": 60000,
            "metrics": [{ "id": "1", "type": "avg", "field": "v" }],
            "bucketAggs": [{ "id": "101", "type": "date_histogram" }] }),
        "prometheus" => json!({ "intervalMs": 60000, "expr": "up" }),
        "loki" => json!({ "intervalMs": 60000, "expr": "{app=\"a\"}" }),
        "tempo" => json!({ "intervalMs": 60000, "query": "{}" }),
        "grafana-pyroscope-datasource" | "parca" => json!({ "intervalMs": 60000,
            "profileTypeId": "process_cpu:cpu:nanoseconds:cpu:nanoseconds" }),
        "jaeger" | "zipkin" => json!({ "query": "ab" }),
        "graphite" => json!({ "target": "a.b" }),
        "opentsdb" => json!({ "intervalMs": 60000, "metric": "cpu" }),
        "influxdb" => json!({ "intervalMs": 60000, "measurement": "cpu" }),
        "postgres" => json!({ "rawSql": "SELECT to_timestamp(1700000000) AS time, 'a' AS host, 1.5 AS value" }),
        "grafana-azure-monitor-datasource" => json!({
            "azureMonitor": { "resources": [{ "resourceGroup": "rg", "resourceName": "vm1" }],
                "metricNamespace": "Microsoft.Compute/virtualMachines", "metricName": "Percentage CPU" },
            "azureLogAnalytics": { "workspace": "w1", "query": "Heartbeat" },
            "azureResourceGraph": { "query": "Resources" },
            "azureTraces": { "resources": ["/subscriptions/s1/components/a"] } }),
        "-- Grafana --" => json!({ "startValue": 50, "spread": 0, "maxDataPoints": 5, "channel": "stream/query-fields",
            "timeRegion": { "from": "00:00", "to": "23:59" } }),
        other => panic!("no query for {other}"),
    }
}

/// What a source answers: enough of every list and series for each row to show.
fn reply() -> Value {
    let zone = json!({ "labels": { "zone": "z" } });
    let one = json!({ "type": "a/b", "name": "projects/p/services/svc", "displayName": "Shop" });
    json!({
        "access_token": "tok", "status": "success", "data": { "resultType": "matrix", "result": [
            { "metric": { "job": "j", "le": "1" }, "values": [[1700000000, "1"]] },
            { "metric": { "job": "j", "le": "2" }, "values": [[1700000000, "3"]] }] },
        "timeSeries": [{ "metric": { "type": "x.googleapis.com/cpu", "labels": {} }, "resource": zone,
            "points": [{ "interval": { "endTime": "2023-11-14T22:13:30Z" }, "value": { "doubleValue": 1.0 } }] }],
        "projects": [{ "projectId": "p", "name": "Prod" }], "metricDescriptors": [one], "services": [one],
        "resourceDescriptors": [{ "type": "gce_instance" }],
        "queryId": "q",
        "value": [{ "name": { "value": "cpu" }, "timeseries": [{ "metadatavalues": [],
            "data": [{ "timeStamp": "2023-11-14T22:13:20Z", "average": 4 }] }] }],
        "tables": [{ "columns": [{ "name": "time", "type": "datetime" }, { "name": "n", "type": "long" }],
            "rows": [["2023-11-14T22:13:20Z", 9]] }], "results": [[{ "field": "bin(5m)", "value": "2023-11-14 22:15:00.000" },
            { "field": "level", "value": "error" }, { "field": "count()", "value": "2" }]],
        "Metrics": [{ "Namespace": "AWS/EC2", "MetricName": "CPU", "Dimensions": [{ "Name": "Id", "Value": "i" }] }],
        "OwningAccounts": ["111122223333"], "logGroups": [{ "logGroupName": "/a" }], "anomalies": [],
        "MetricAlarms": [{ "AlarmName": "hot" }], "AlarmHistoryItems": [],
        "aggregations": { "101": { "buckets": [
            { "key": 1700000000000_i64, "doc_count": 1, "1": { "value": 1 } },
            { "key": 1700000060000_i64, "doc_count": 2, "1": { "value": 2 } },
            { "key": 1700000120000_i64, "doc_count": 3, "1": { "value": 3 } }] } },
        "columns": [{ "name": "a", "type": "long" }], "values": [[1]],
        "hits": { "hits": [{ "_id": "x", "_source": { "@timestamp": 1700000000000_i64, "message": "m" } }] },
        "traces": [{ "traceID": "ab", "rootServiceName": "s", "rootTraceName": "t", "durationMs": 1,
            "startTimeUnixNano": "1700000000000000000",
            "spanSet": { "spans": [{ "spanID": "cd", "name": "n", "durationNanos": "5" }] } }],
        "series": [{ "labels": [], "value": 4,
            "annotations": [{ "timestamp": "1700000000000", "key": "k", "value": "v" }],
            "points": [{ "timestamp": "1700000000000", "value": 1,
                "exemplars": [{ "timestamp": "1700000000000", "value": "2", "profileId": "p" }] }], "samples": [{ "timestampMs": "1700000000000", "value": 1 }] }],
        "summaries": [],
        "batches": [{ "scopeSpans": [{ "spans": [
            { "traceId": "ab", "spanId": "cd", "name": "root", "startTimeUnixNano": "1700000000000000000" },
            { "traceId": "ab", "spanId": "ef", "name": "leaf", "startTimeUnixNano": "1700000000000000000" }] }] }],
        "ResourceTagMappingList": [{ "ResourceARN": "arn:x" }],
        "MetricDataResults": [{ "Id": "q", "Label": "cpu", "Timestamps": [1700000000], "Values": [1] }]
    })
}

type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

async fn stub() -> (String, Seen) {
    let seen = Seen::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            // A log search is complete the first time its results are asked for.
            let mut answer = reply();
            let text = String::from_utf8_lossy(&body);
            if text.starts_with("{\"queryId\"") {
                answer["status"] = json!("Complete");
            }
            // InfluxQL and CloudWatch both answer `results`, in different shapes.
            if text.starts_with("q=") {
                answer = json!({ "results": [{ "series": [{ "name": "cpu", "tags": { "host": "a" },
                    "columns": ["time", "value"], "values": [[1700000000000_i64, 1]] }] }] });
            }
            // Graphite and OpenTSDB answer a list of series or events.
            if uri.path().ends_with("/render") {
                answer = json!([]);
            }
            if uri.path().ends_with("/api/query") {
                answer = json!([{ "metric": "cpu", "tags": { "host": "a" }, "dps": { "1700000000": 1 } }]);
            }
            if uri.path().ends_with("/events/get_data") {
                answer = json!([{ "when": 1700000000, "what": "w", "tags": ["a"], "data": "d" }]);
            }
            // A signed assertion differs by the second.
            if !uri.path().ends_with("/token") {
                let body = String::from_utf8_lossy(&body);
                // The region and service a request was signed for, the rest of the signature changes by the second.
                let signed = headers.get("authorization").and_then(|v| v.to_str().ok());
                let scope: Vec<&str> = signed.into_iter().flat_map(|v| v.split('/').skip(2).take(2)).collect();
                log.lock().unwrap().push(format!("{method} {uri} {scope:?} {body}"));
            }
            // EC2 alone answers in XML.
            let xml = text.starts_with("Action=DescribeInstances").then_some(
                "<R><reservationSet><item><instancesSet><item><instanceId>i-1</instanceId>\
                 <privateIpAddress>10.0.0.1</privateIpAddress></item></instancesSet></item></reservationSet></R>",
            );
            let answer = match xml {
                Some(xml) => xml.into_response(),
                None => axum::Json(answer).into_response(),
            };
            async move { answer }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn private_key() -> String {
    let made = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
        .output()
        .unwrap();
    String::from_utf8(made.stdout).unwrap()
}

async fn made_source(pool: &PgPool, kind: &str, url: &str) -> String {
    let settings = match kind {
        "stackdriver" => json!({ "jsonData": { "clientEmail": "a@b.test", "defaultProject": "p" },
            "secureJsonData": { "privateKey": private_key() } }),
        "grafana-azure-monitor-datasource" => json!({
            "jsonData": { "tenantId": "t1", "clientId": "c1", "subscriptionId": "s1" },
            "secureJsonData": { "clientSecret": "shh" } }),
        "cloudwatch" => json!({ "jsonData": { "defaultRegion": "eu-west-1" },
            "secureJsonData": { "accessKey": "a", "secretKey": "b" } }),
        "tempo" => {
            let map = json!({ "name": "map", "uid": "map", "type": "prometheus", "url": url });
            let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(map)).await;
            assert_eq!(status, 200, "{out}");
            json!({ "jsonData": { "serviceMap": { "datasourceUid": "map" } } })
        }
        _ => json!({}),
    };
    // SQL needs a real server: the test's own database.
    // The built-in source needs no source, only something to find.
    if kind == "-- Grafana --" {
        for title in ["Alpha", "Beta"] {
            let board = json!({ "dashboard": { "title": title, "tags": [title] } });
            let (status, out) = call(pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await;
            assert_eq!(status, 200, "{out}");
            let note = json!({ "time": 1700000100000_i64, "text": title, "tags": [title] });
            let (status, out) = call(pool, "POST", "/api/annotations", ADMIN, Some(note)).await;
            assert_eq!(status, 200, "{out}");
        }
        for n in [1, 2] {
            crate::live::remember(1, "stream/query-fields", &json!({ "a": n, "b": n }));
        }
        return kind.to_owned();
    }
    let database = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    let address = format!("{}:{}", database.host_str().unwrap(), database.port().unwrap_or(5432));
    let (url, settings) = match kind {
        "postgres" => (
            address.as_str(),
            json!({ "user": database.username(), "database": database.path().trim_start_matches('/'),
                "secureJsonData": { "password": database.password().unwrap_or("") } }),
        ),
        _ => (url, settings),
    };
    let mut body = json!({ "name": kind, "uid": kind, "type": kind, "url": url });
    for (key, value) in settings.as_object().unwrap() {
        body[key] = value.clone();
    }
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
    kind.to_owned()
}

/// What the source was asked and what came back.
async fn outcome(pool: &PgPool, seen: &Seen, uid: &str, mut query: Value) -> String {
    query["refId"] = json!("A");
    query["datasource"] = json!({ "uid": uid });
    let body = json!({ "from": "1700000000000", "to": "1700003600000", "queries": [query] });
    let (_, out) = call(pool, "POST", "/api/ds/query", ADMIN, Some(body)).await;
    let mut asked = std::mem::take(&mut *seen.lock().unwrap());
    asked.sort();
    format!("{}\n{}", asked.join("\n"), out["results"]["A"])
}

#[sqlx::test]
async fn every_done_query_field_has_a_box_and_an_effect(pool: PgPool) {
    let (url, seen) = stub().await;
    let mut sources = HashMap::new();
    let mut idle = Vec::new();
    for line in include_str!("../../../docs/parity/query-fields.tsv").lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        if line.starts_with('#') || columns[2] != "done" {
            continue;
        }
        let (kind, path) = (columns[0], columns[1]);
        let mut boxes = fields(kind).iter().chain(variable_fields(kind));
        // The built-in source draws its query type outside the table of boxes.
        let drawn = kind == "-- Grafana --" && path == "queryType";
        if !drawn && !boxes.any(|field| field.0 == path) {
            idle.push(format!("no box: {line}"));
            continue;
        }
        if !sources.contains_key(kind) {
            sources.insert(kind.to_owned(), made_source(&pool, kind, &url).await);
        }
        let uid = &sources[kind];
        let mut before = plain_query(kind);
        let base: Value = serde_json::from_str(columns.get(5).filter(|c| !c.is_empty()).unwrap_or(&"{}")).unwrap();
        for (path, value) in base.as_object().unwrap() {
            set(&mut before, path, value.clone());
        }
        let mut after = before.clone();
        set(&mut after, path, serde_json::from_str(columns[4]).expect(line));
        // As the editor saves it: a builder writes its query then.
        finish(kind, &mut before);
        finish(kind, &mut after);
        // Only the length of the wait changes, no answer shows it:
        // data::testdata::tests::flaky_delay_stays_within_the_configured_range measures it.
        if path == "queryDelayVariability" {
            continue;
        }
        // Raw SQL reaches InfluxDB only when the source speaks SQL.
        let sql;
        let uid = if (kind, path) == ("influxdb", "rawSql") {
            let body = json!({ "name": "influx-sql", "uid": "influx-sql", "type": kind, "url": url,
                "jsonData": { "version": "SQL", "dbName": "d" } });
            let (status, out) = call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
            assert_eq!(status, 200, "{out}");
            sql = "influx-sql".to_owned();
            &sql
        } else {
            uid
        };
        let first = outcome(&pool, &seen, uid, before).await;
        if first == outcome(&pool, &seen, uid, after).await {
            idle.push(format!("{line}\n  {first}"));
        }
    }
    assert!(idle.is_empty(), "{}", idle.join("\n"));
}

#[sqlx::test]
async fn a_legacy_metric_query_is_read(pool: PgPool) {
    let (url, seen) = stub().await;
    let uid = made_source(&pool, "stackdriver", &url).await;
    let old = json!({ "metricQuery": { "projectName": "p", "metricType": "a/b",
        "filters": ["resource.label.zone", "=", "z"], "aliasBy": "{{metric.name}}", "editorMode": "visual" } });
    let found = outcome(&pool, &seen, &uid, old).await;
    assert!(
        found.contains("resource.label.zone") && found.contains("metric.type"),
        "{found}"
    );
    assert!(found.contains("\"cpu\""), "{found}");
}
