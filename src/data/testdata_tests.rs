//! Every scenario of the test source answers, in the shape its panel reads.

use serde_json::{Value, json};

use super::run;
use crate::{data::query::Range, frame::Values};

const RANGE: Range = Range {
    from: 1_700_000_000_000,
    to: 1_700_003_600_000,
};

/// Column names and rows of every frame of an answer.
async fn shape(query: Value) -> Vec<(Vec<String>, usize)> {
    let frames = run(&query, RANGE).await.unwrap();
    frames
        .iter()
        .map(|frame| {
            let names = frame.fields.iter().map(|f| f.name.clone()).collect();
            (names, frame.fields.first().map_or(0, |f| f.values.len()))
        })
        .collect()
}

macro_rules! answers {
    ($($test:ident: $query:tt => $frames:expr, $columns:expr, $rows:expr;)*) => {$(
        #[tokio::test]
        async fn $test() {
            let found = shape(json!($query)).await;
            assert_eq!(found.len(), $frames);
            let (names, rows) = &found[0];
            assert_eq!(names.join(","), $columns);
            assert_eq!(*rows, $rows);
        }
    )*};
}

answers! {
    random_walk: { "seriesCount": 3, "maxDataPoints": 20 } => 3, "time,A-series", 20;
    live: { "scenarioId": "live", "channel": "random-2s-stream", "maxDataPoints": 5 } => 1, "Time,Value,Min,Max", 5;
    streaming_client: { "scenarioId": "streaming_client", "maxDataPoints": 5 } => 1, "time,value", 5;
    random_walk_table: { "scenarioId": "random_walk_table", "maxDataPoints": 4 } => 1, "Time,Value,Min,Max,Info", 4;
    random_walk_with_error: { "scenarioId": "random_walk_with_error", "maxDataPoints": 4 } => 1, "time,A-series", 4;
    csv_metric_values: { "scenarioId": "csv_metric_values", "stringInput": "1,null,3" } => 1, "time,A-series", 3;
    csv_content: { "scenarioId": "csv_content", "csvContent": "path,ms\n/a,1\n/b,2\n" } => 1, "path,ms", 2;
    csv_file: { "scenarioId": "csv_file", "csvFileName": "sales.csv" } => 1, "month,orders,revenue", 4;
    server_error_with_values: { "scenarioId": "server_error_500", "stringInput": "1,2" } => 1, "time,A-series", 2;
    slow_query: { "scenarioId": "slow_query", "stringInput": "1ms", "maxDataPoints": 2 } => 1, "time,A-series", 2;
    outside_range: { "scenarioId": "datapoints_outside_range" } => 1, "Time,Value", 1;
    steps: { "scenarioId": "steps" } => 1, "time,index,step,step-a,step-,b,step-c", 1;
    manual_entry: { "scenarioId": "manual_entry", "pointsText": "2,5\n1,4", "points": [[3, 3]] } => 1, "Time,Value", 3;
    predictable_pulse: { "scenarioId": "predictable_pulse", "pulseWave": { "timeStep": 600 } } => 1, "Time,Value", 6;
    csv_wave: { "scenarioId": "predictable_csv_wave", "csvWave": [{ "timeStep": 600, "valuesCSV": "1,2" }] } => 1, "Time,Value", 6;
    linear_buckets: { "scenarioId": "linear_heatmap_bucket_data" } => 1, "time,0,10,20,30,40,50,60,70,80,90", 50;
    exponential_buckets: { "scenarioId": "exponential_heatmap_bucket_data" } => 1, "time,1,2,4,8,16,32,64,128,256,512", 50;
    logs: { "scenarioId": "logs", "lines": 8, "levelColumn": true } => 1, "labels,timestamp,body,id,labelTypes", 8;
    node_graph: { "scenarioId": "node_graph" } => 2, "id,title,mainstat,arc__ok,arc__failed", 8;
    flame_graph: { "scenarioId": "flame_graph" } => 1, "level,value,self,label", 10;
    trace: { "scenarioId": "trace" } => 1, "traceID,spanID,parentSpanID,serviceName,operationName,startTime,duration", 8;
    annotations: { "scenarioId": "annotations" } => 1, "time,title,tags", 4;
    exemplars: { "scenarioId": "exemplars", "exemplarCount": 3 } => 1, "Time,Value,traceID", 3;
    usa: { "scenarioId": "usa", "usa": { "states": ["CA", "NY"], "fields": ["foo"], "period": "30m" } } => 2, "Time,Value", 2;
    raw_frame: { "scenarioId": "raw_frame", "rawFrameContent": "[{\"schema\":{\"fields\":[{\"name\":\"n\",\"type\":\"number\"}]},\"data\":{\"values\":[[1,2]]}}]" } => 1, "n", 2;
    table_static: { "scenarioId": "table_static" } => 1, "Time,Message,Description,Value", 10;
    variables_query: { "scenarioId": "variables-query", "stringInput": "a, b" } => 1, "value,text", 2;
    errors_and_notices: { "scenarioId": "errors_and_notices", "maxDataPoints": 2 } => 1, "time,A-series", 2;
    flaky_that_never_fails: { "scenarioId": "flaky_query", "errorProbability": 0, "maxDataPoints": 2 } => 1, "time,A-series", 2;
}

/// The logs view picks its reader by these marks.
#[tokio::test]
async fn logs_are_marked_as_log_lines() {
    let frames = run(&json!({ "scenarioId": "logs", "lines": 2, "levelColumn": true }), RANGE)
        .await
        .unwrap();
    let wire = frames[0].to_json("A");
    assert_eq!(wire["schema"]["meta"]["type"], "log-lines");
    assert_eq!(wire["schema"]["meta"]["preferredVisualisationType"], "logs");
    assert_eq!(wire["schema"]["fields"][0]["type"], "other");
    assert_eq!(wire["data"]["values"][0][0]["level"], "info");
}

#[tokio::test]
async fn failing_scenarios_say_why() {
    for (query, said) in [
        (json!({ "scenarioId": "server_error_500" }), "internal server error"),
        (
            json!({ "scenarioId": "error_with_source", "errorSource": "downstream" }),
            "downstream",
        ),
        (
            json!({ "scenarioId": "flaky_query", "errorProbability": 100 }),
            "now and then",
        ),
        (json!({ "scenarioId": "nothing" }), "Unknown test scenario"),
    ] {
        let error = run(&query, RANGE).await.unwrap_err();
        assert!(error.contains(said), "{error}");
    }
    assert!(
        run(&json!({ "scenarioId": "no_data_points" }), RANGE)
            .await
            .unwrap()
            .is_empty()
    );
}

// The clock is paused, so a wait takes exactly its length.
#[tokio::test(start_paused = true)]
async fn flaky_delay_stays_within_the_configured_range() {
    for (delay, variability, shortest, longest) in [
        ("200ms", 25, 150, 250),
        ("200ms", 0, 200, 200),
        // More than all of it never waits less than nothing.
        ("200ms", 300, 0, 800),
        ("60s", 0, 30_000, 30_000),
    ] {
        let query = json!({ "scenarioId": "flaky_query", "queryDelay": delay,
            "queryDelayVariability": variability, "errorProbability": 0, "maxDataPoints": 2 });
        let (mut low, mut high) = (u128::MAX, 0);
        for _ in 0..200 {
            let start = tokio::time::Instant::now();
            run(&query, RANGE).await.unwrap();
            let waited = start.elapsed().as_millis();
            (low, high) = (low.min(waited), high.max(waited));
        }
        // The timer rounds up to the next millisecond.
        assert!(
            low >= shortest && high <= longest + 1,
            "{delay} {variability}: {low}..{high}"
        );
        // With a variability the waits differ.
        assert_eq!(low < high, variability > 0, "{delay} {variability}: {low}..{high}");
    }
}

#[tokio::test]
async fn walks_keep_their_bounds_and_labels() {
    let query = json!({ "startValue": 5, "spread": 100, "min": "4", "max": 6, "seriesCount": 2,
        "labels": "host=web-$seriesIndex", "maxDataPoints": 50 });
    let frames = run(&query, RANGE).await.unwrap();
    assert_eq!(frames[1].fields[1].labels["host"], "web-1");
    let Values::Number(values) = &frames[0].fields[1].values else {
        panic!("numbers expected");
    };
    assert!(values.iter().flatten().all(|v| (4.0..=6.0).contains(v)));
}

#[sqlx::test]
async fn the_query_editor_gets_its_list_of_scenarios(pool: sqlx::PgPool) {
    use crate::tests::call;

    let new = serde_json::json!({ "name": "Sample", "uid": "sample", "type": "testdata" });
    let (status, _) = call(&pool, "POST", "/api/datasources", Some("superadmin"), Some(new)).await;
    assert_eq!(status, 200);
    let path = "/api/datasources/uid/sample/resources/scenarios";
    let (status, found) = call(&pool, "GET", path, Some("superadmin"), None).await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found[0]["id"], "random_walk");
    for id in ["grafana_api", "query_meta"] {
        assert!(found.as_array().unwrap().iter().any(|one| one["id"] == id), "{id}");
    }
}

/// The CSV inputs of upstream's `testdata` golden files, with the columns those files hold.
#[tokio::test]
async fn csv_content_matches_the_upstream_golden_files() {
    let read = async |content: &str| {
        let query = json!({ "scenarioId": "csv_content", "csvContent": content });
        run(&query, RANGE).await.unwrap().remove(0).to_json("A")
    };
    let mixed = read("Field1,Field2,Field3,123\nTrue,Hello,6,\nFalse,6,World,6").await;
    assert_eq!(
        mixed["data"]["values"],
        json!([[true, false], ["Hello", "6"], ["6", "World"], [null, 6.0]])
    );
    let labels = read("\"a{foo=bar,x=y}\",b{foo=baz},\"{foo=x, no=name, idx=$seriesIndex}\"\n1,2,3\n4,5,6").await;
    let fields = &labels["schema"]["fields"];
    assert_eq!(fields[0]["name"], "a");
    assert_eq!(fields[0]["labels"], json!({ "foo": "bar", "x": "y" }));
    assert_eq!(fields[1]["labels"], json!({ "foo": "baz" }));
    assert_eq!(fields[2]["name"], "");
    assert_eq!(fields[2]["labels"], json!({ "foo": "x", "idx": "2", "no": "name" }));
}

/// The column names of upstream's `usa-*` golden files.
#[tokio::test]
async fn usa_modes_name_their_columns_as_the_golden_files_do() {
    let asked = |mode: &str| json!({ "scenarioId": "usa", "usa": { "mode": mode, "states": ["CA", "OR"], "fields": ["foo", "bar"] } });
    for (mode, frames, columns) in [
        ("timeseries", 4, "Time,Value"),
        ("timeseries-wide", 1, "Time,foo,foo,bar,bar"),
        ("values-as-rows", 1, "state,foo,bar"),
        ("values-as-fields", 2, "CA,OR"),
        ("values-as-labeled-fields", 2, ","),
    ] {
        let found = shape(asked(mode)).await;
        assert_eq!(found.len(), frames, "{mode}");
        assert_eq!(found[0].0.join(","), columns, "{mode}");
    }
}
