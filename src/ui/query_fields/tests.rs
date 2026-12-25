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
