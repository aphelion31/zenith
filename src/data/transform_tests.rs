//! Each transformation on small frames.

use serde_json::{Value, json};

use super::apply;
use crate::frame::{Field, Frame, Labels, Values};

fn times(ms: &[i64]) -> Values {
    Values::Time(ms.iter().map(|v| Some(*v)).collect())
}

fn numbers(values: &[f64]) -> Values {
    Values::Number(values.iter().map(|v| Some(*v)).collect())
}

fn text(values: &[&str]) -> Values {
    Values::Text(values.iter().map(|v| Some((*v).to_owned())).collect())
}

fn frame(ref_id: &str, fields: Vec<(&str, Values)>) -> Frame {
    let fields = fields
        .into_iter()
        .map(|(name, values)| Field::new(name, values))
        .collect();
    let mut frame = Frame::new("", fields);
    frame.ref_id = ref_id.into();
    frame
}

fn table() -> Frame {
    frame(
        "A",
        vec![
            ("time", times(&[1000, 2000, 3000])),
            ("host", text(&["b", "a", "b"])),
            ("cpu", numbers(&[1.0, 2.0, 3.0])),
        ],
    )
}

/// Column names and values of every resulting frame.
fn run(frames: Vec<Frame>, id: &str, options: Value) -> Vec<(Vec<String>, Value)> {
    let out = apply(frames, &[json!({ "id": id, "options": options })]).unwrap();
    out.iter()
        .map(|frame| {
            let names = frame.fields.iter().map(|f| f.name.clone()).collect();
            (names, frame.to_json("")["data"]["values"].clone())
        })
        .collect()
}

fn one(id: &str, options: Value) -> (Vec<String>, Value) {
    let mut out = run(vec![table()], id, options);
    assert_eq!(out.len(), 1);
    out.remove(0)
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn choosing_renaming_and_ordering_columns() {
    let out = one("filterFieldsByName", json!({ "include": { "names": ["cpu", "host"] } }));
    assert_eq!(out.0, names(&["host", "cpu"]));
    let out = one("filterFieldsByName", json!({ "exclude": { "pattern": "^c" } }));
    assert_eq!(out.0, names(&["time", "host"]));
    let options = json!({ "excludeByName": { "time": true }, "indexByName": { "cpu": 0, "host": 1 },
                          "renameByName": { "cpu": "load" } });
    assert_eq!(one("organize", options).0, names(&["load", "host"]));
    let renamed = one("rename", json!({ "renameByName": { "cpu": "load" } })).0;
    assert_eq!(renamed, names(&["time", "host", "load"]));
    let renamed = one(
        "renameByRegex",
        json!({ "regex": "^(c)pu$", "renamePattern": "$1ores" }),
    )
    .0;
    assert_eq!(renamed, names(&["time", "host", "cores"]));
    let ordered = one("order", json!({ "indexByName": { "cpu": 0 } })).0;
    assert_eq!(ordered, names(&["cpu", "time", "host"]));
    assert_eq!(one("noop", json!({})).0, names(&["time", "host", "cpu"]));
}

#[test]
fn choosing_and_ordering_rows() {
    let out = one("sortBy", json!({ "sort": [{ "field": "cpu", "desc": true }] }));
    assert_eq!(out.1[2], json!([3.0, 2.0, 1.0]));
    assert_eq!(one("limit", json!({ "limitField": 2 })).1[2], json!([1.0, 2.0]));
    assert_eq!(one("limit", json!({ "limitField": -1 })).1[2], json!([3.0]));
    let filter = |kind: &str, id: &str, options: Value| {
        let filters = json!([{ "fieldName": "cpu", "config": { "id": id, "options": options } }]);
        one(
            "filterByValue",
            json!({ "type": kind, "match": "any", "filters": filters }),
        )
        .1[2]
            .clone()
    };
    assert_eq!(filter("include", "greater", json!({ "value": 1 })), json!([2.0, 3.0]));
    assert_eq!(filter("exclude", "greater", json!({ "value": 1 })), json!([1.0]));
    assert_eq!(
        filter("include", "between", json!({ "from": 1, "to": 3 })),
        json!([2.0])
    );
    let two = vec![table(), frame("B", vec![("x", numbers(&[1.0]))])];
    assert_eq!(run(two, "filterByRefId", json!({ "include": "B" }))[0].0, names(&["x"]));
}

#[test]
fn grouping_and_reducing() {
    let options = json!({ "fields": {
        "host": { "operation": "groupby" },
        "cpu": { "operation": "aggregate", "aggregations": ["sum", "max"] } } });
    let out = one("groupBy", options);
    assert_eq!(out.0, names(&["host", "cpu (sum)", "cpu (max)"]));
    assert_eq!(out.1, json!([["b", "a"], [4.0, 2.0], [3.0, 2.0]]));
    let out = one("reduce", json!({ "reducers": ["max", "lastNotNull"] }));
    assert_eq!(out.0, names(&["Field", "max", "lastNotNull"]));
    assert_eq!(out.1, json!([["cpu"], [3.0], [3.0]]));
    let out = one("reduce", json!({ "mode": "reduceFields", "reducers": ["mean"] }));
    assert_eq!((out.0, out.1), (names(&["cpu"]), json!([[2.0]])));
    let out = one("histogram", json!({ "bucketSize": 2 }));
    assert_eq!(out.0, names(&["xMin", "xMax", "cpu"]));
    assert_eq!(out.1, json!([[0.0, 2.0], [2.0, 4.0], [1.0, 2.0]]));
}

#[test]
fn combining_frames() {
    let pair = || {
        vec![
            frame("A", vec![("time", times(&[1, 2])), ("a", numbers(&[10.0, 20.0]))]),
            frame("B", vec![("time", times(&[2, 3])), ("b", numbers(&[200.0, 300.0]))]),
        ]
    };
    let out = run(pair(), "joinByField", json!({ "byField": "time" }));
    assert_eq!(out[0].0, names(&["time", "a", "b"]));
    assert_eq!(out[0].1, json!([[1, 2, 3], [10.0, 20.0, null], [null, 200.0, 300.0]]));
    let out = run(pair(), "joinByField", json!({ "byField": "time", "mode": "inner" }));
    assert_eq!(out[0].1, json!([[2], [20.0], [200.0]]));
    let out = run(pair(), "merge", json!({}));
    assert_eq!(out[0].1, json!([[1, 2, 3], [10.0, 20.0, null], [null, 200.0, 300.0]]));
    let out = run(pair(), "concatenate", json!({ "frameNameMode": "drop" }));
    assert_eq!(out[0].0, names(&["time", "a", "time", "b"]));
    let out = run(pair(), "seriesToRows", json!({}));
    assert_eq!(out[0].0, names(&["Time", "Metric", "Value"]));
    assert_eq!(
        out[0].1,
        json!([[3, 2, 2, 1], ["b", "a", "b", "a"], [300.0, 20.0, 200.0, 10.0]])
    );
}

#[test]
fn reshaping() {
    let mut series = frame("A", vec![("time", times(&[1])), ("Value", numbers(&[5.0]))]);
    series.fields[1].labels = Labels::from([("host".into(), "a".into())]);
    let out = run(vec![series], "labelsToFields", json!({}));
    assert_eq!(out[0].0, names(&["time", "host", "Value"]));
    assert_eq!(out[0].1, json!([[1], ["a"], [5.0]]));
    let matrix = frame(
        "A",
        vec![
            ("col", text(&["x", "y", "x"])),
            ("row", text(&["r", "r", "s"])),
            ("v", numbers(&[1.0, 2.0, 3.0])),
        ],
    );
    let options = json!({ "columnField": "col", "rowField": "row", "valueField": "v" });
    let out = run(vec![matrix], "groupingToMatrix", options);
    assert_eq!(out[0].0, names(&["row\\col", "x", "y"]));
    assert_eq!(out[0].1, json!([["r", "s"], [1.0, 3.0], [2.0, null]]));
    let wide = frame("A", vec![("k", text(&["p", "q"])), ("v", numbers(&[1.0, 2.0]))]);
    let out = run(vec![wide], "transpose", json!({ "firstFieldName": "name" }));
    assert_eq!(out[0].0, names(&["name", "p", "q"]));
    assert_eq!(out[0].1, json!([["v"], [1.0], [2.0]]));
}

#[test]
fn computing_and_converting_columns() {
    let options = json!({ "mode": "binary", "alias": "double",
                          "binary": { "left": "cpu", "operator": "*", "right": "2" } });
    let out = one("calculateField", options);
    assert_eq!((out.0[3].as_str(), &out.1[3]), ("double", &json!([2.0, 4.0, 6.0])));
    let options = json!({ "mode": "reduceRow", "reduce": { "reducer": "sum" }, "replaceFields": true,
                          "alias": "total" });
    let out = one("calculateField", options);
    assert_eq!(
        (out.0, out.1[1].clone()),
        (names(&["time", "total"]), json!([1.0, 2.0, 3.0]))
    );
    let conversions = json!({ "conversions": [{ "targetField": "cpu", "destinationType": "string" }] });
    assert_eq!(one("convertFieldType", conversions).1[2], json!(["1", "2", "3"]));
    let options = json!({ "stringField": "host", "outputFormat": "Upper Case" });
    assert_eq!(one("formatString", options).1[1], json!(["B", "A", "B"]));
    let options = json!({ "timeField": "time", "outputFormat": "YYYY-MM-DD HH:mm:ss" });
    assert_eq!(one("formatTime", options).1[0][0], "1970-01-01 00:00:01");
}

#[test]
fn unknown_and_disabled_transformations() {
    assert!(apply(vec![table()], &[json!({ "id": "nope" })]).is_err());
    let off = json!({ "id": "limit", "disabled": true, "options": { "limitField": 1 } });
    assert_eq!(apply(vec![table()], &[off]).unwrap()[0].fields[0].values.len(), 3);
}

#[test]
fn grouping_to_nested_tables() {
    let options = json!({ "fields": {
        "host": { "operation": "groupby" },
        "cpu": { "operation": "aggregate", "aggregations": ["sum"] } } });
    let out = one("groupToNestedTable", options);
    assert_eq!(out.0, names(&["host", "cpu (sum)", "__nestedFrames"]));
    assert_eq!(out.1[0], json!(["b", "a"]));
    assert_eq!(out.1[1], json!([4.0, 2.0]));
    // Each group keeps the columns that were neither grouped by nor aggregated.
    let nested = &out.1[2][0][0];
    assert_eq!(nested["schema"]["fields"][0]["name"], "time");
    assert_eq!(nested["data"]["values"], json!([[1000, 3000]]));
}

#[test]
fn fields_are_matched_tables_joined_and_series_lined_up() {
    let series = |name: &str| frame(name, vec![("time", times(&[1, 2])), ("v", numbers(&[1.0, 2.0]))]);
    let out = run(vec![series("A"), series("B")], "ensureColumns", json!({}));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.len(), 3);
    let only = json!({ "include": { "id": "byType", "options": "number" } });
    assert_eq!(run(vec![series("A")], "filterFields", only)[0].0, names(&["v"]));
    let frames = json!({ "exclude": { "id": "byFrameRefID", "options": "A" } });
    assert_eq!(run(vec![series("A"), series("B")], "filterFrames", frames).len(), 1);
    let twice = frame("A", vec![("host", text(&["a", "a"])), ("x", numbers(&[1.0, 2.0]))]);
    let one = frame("B", vec![("host", text(&["a"])), ("y", numbers(&[3.0]))]);
    let tabular = json!({ "byField": "host", "mode": "outerTabular" });
    let out = run(vec![twice, one], "joinByField", tabular);
    assert_eq!(out[0].1[0], json!(["a", "a"]));
}

#[test]
fn a_series_can_be_turned_into_exemplars() {
    let series = frame("A", vec![("time", times(&[1])), ("v", numbers(&[1.0]))]);
    let step = json!({ "id": "convertFrameType", "options": { "targetType": "exemplar" } });
    let out = apply(vec![series], &[step]).unwrap();
    assert!(out[0].exemplar && out[0].name == "exemplar");
}

#[test]
fn options_read_from_a_query_become_overrides() {
    let config = frame(
        "config",
        vec![
            ("max", numbers(&[50.0, 80.0])),
            ("unit", text(&["short", "percent"])),
            ("limit", numbers(&[70.0, 75.0])),
        ],
    );
    let step = json!({ "id": "configFromData", "options": { "mappings": [{ "fieldName": "limit",
        "handlerKey": "threshold1", "handlerArguments": { "threshold": { "color": "orange" } } }] } });
    let mut found = Vec::new();
    let out = super::apply_with(vec![table(), config], &[step], &mut found).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(found[0]["matcher"], json!({ "id": "byType", "options": "number" }));
    let properties = found[0]["properties"].as_array().unwrap();
    let value = |id: &str| properties.iter().find(|p| p["id"] == id).unwrap()["value"].clone();
    assert_eq!(value("max"), json!(80.0));
    assert_eq!(value("unit"), json!("percent"));
    assert_eq!(
        value("thresholds")["steps"][1],
        json!({ "value": 75.0, "color": "orange" })
    );
}

#[test]
fn a_config_query_can_name_the_field_of_each_row() {
    let config = frame(
        "config",
        vec![("name", text(&["cpu", "host"])), ("min", numbers(&[1.0, 2.0]))],
    );
    let step = json!({ "id": "configFromData",
        "options": { "applyTo": { "id": "dynamic_field_name", "options": "name" } } });
    let mut found = Vec::new();
    super::apply_with(vec![table(), config], &[step], &mut found).unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[1]["matcher"], json!({ "id": "byName", "options": "host" }));
    assert_eq!(found[1]["properties"], json!([{ "id": "min", "value": 2.0 }]));
}

#[test]
fn smoothing_adds_a_calmer_copy_of_every_series() {
    let ms: Vec<i64> = (0..200).map(|i| i * 1000).collect();
    // A slow rise with a saw tooth on it.
    let noisy: Vec<f64> = (0..200)
        .map(|i| f64::from(i) + if i % 2 == 0 { 5.0 } else { -5.0 })
        .collect();
    let series = frame("A", vec![("time", times(&ms)), ("Value", numbers(&noisy))]);
    let out = apply(vec![series], &[json!({ "id": "smoothing", "options": {} })]).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!((out[1].name.as_str(), out[1].ref_id.as_str()), ("Smoothed", "A"));
    let Values::Number(smooth) = &out[1].fields[1].values else {
        panic!("numbers expected");
    };
    assert_eq!(smooth.len(), 200);
    let jump = (smooth[101].unwrap() - smooth[100].unwrap()).abs();
    assert!(jump < 3.0, "{jump}");
}

#[test]
fn the_reduce_transformation_knows_every_reducer() {
    let cells = Values::Number(
        [2.0, 0.0, 8.0, 8.0, 3.0, 5.0]
            .iter()
            .enumerate()
            .map(|(i, v)| (i != 1).then_some(*v))
            .collect(),
    );
    for line in include_str!("../../docs/parity/reducers.tsv")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let columns: Vec<&str> = line.split('\t').collect();
        let (name, state, expected) = (columns[0], columns[1], columns[2]);
        let out = run(
            vec![frame("A", vec![("cpu", cells.clone())])],
            "reduce",
            json!({ "reducers": [name] }),
        );
        // Yes, no and lists reach a table as text.
        let found = match &out[0].1[1][0] {
            Value::String(text) => serde_json::from_str(text).unwrap(),
            other => other.clone(),
        };
        let expected: Value = serde_json::from_str(expected).unwrap();
        let close = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-9,
            _ => a == b,
        };
        let right = match (state, name) {
            ("list", _) => {
                let (found, expected) = (found.as_array().unwrap(), expected.as_array().unwrap());
                found.len() == expected.len() && found.iter().zip(expected).all(|(a, b)| close(a, b))
            }
            // The transformation counts rows, gaps included.
            (_, "count") => found.as_f64() == Some(6.0),
            _ if found.is_boolean() => found.as_bool() == Some(expected == 1.0),
            _ => close(&found, &expected),
        };
        assert!(right, "{name}: {found}");
    }
}

#[test]
fn every_value_matcher_of_the_list_keeps_its_rows() {
    for line in include_str!("../../docs/parity/matchers.tsv").lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        if line.starts_with('#') || columns[1] != "value" {
            continue;
        }
        let matcher: Value = serde_json::from_str(columns[3]).unwrap();
        let readings = Values::Number(vec![Some(1.0), Some(5.0), Some(9.0), None]);
        let out = run(
            vec![frame("A", vec![("v", readings)])],
            "filterByValue",
            json!({ "type": "include", "match": "any", "filters": [{ "fieldName": "v", "config": matcher }] }),
        );
        let kept: Vec<String> = out[0].1[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| match v.as_f64() {
                Some(n) => n.to_string(),
                None => "null".into(),
            })
            .collect();
        assert_eq!(kept.join(","), columns[4], "{line}");
    }
}

fn input(name: &str) -> Vec<Frame> {
    let series = |job: &str, values: &[f64]| {
        let mut frame = frame("A", vec![("time", times(&[1000, 2000])), ("value", numbers(values))]);
        frame.fields[1].labels = Labels::from([("job".into(), job.into()), ("kind".into(), "cpu".into())]);
        frame
    };
    let one = |fields| vec![frame("A", fields)];
    match name {
        "raw" => one(vec![
            ("time", times(&[1000, 2000])),
            ("line", text(&[r#"{"a":1,"b":{"c":"x"}}"#, r#"{"a":2,"b":{"c":"y"}}"#])),
        ]),
        "kv" => one(vec![("line", text(&["a=1 b=two", "a=3"]))]),
        "list" => one(vec![("line", text(&["x, y", "y"]))]),
        "country" => one(vec![("code", text(&["ID"]))]),
        "states" => one(vec![("code", text(&["tx", "??"]))]),
        "airport" => one(vec![("code", text(&["WIII"]))]),
        "shapes" => one(vec![(
            "wkt",
            text(&[
                "LINESTRING (0 0, 0 1)",
                "POLYGON ((0 0, 0.001 0, 0.001 0.001, 0 0.001, 0 0))",
                "-",
            ]),
        )]),
        "flight" => one(vec![("from", text(&["CGK"])), ("to", text(&["ID"]))]),
        "series" => vec![series("api", &[1.0, 2.0]), series("db", &[3.0, 4.0])],
        "long" => one(vec![
            ("time", times(&[1000, 1000, 2000])),
            ("host", text(&["a", "b", "a"])),
            ("cpu", numbers(&[1.0, 2.0, 3.0])),
        ]),
        "line" => one(vec![
            ("x", numbers(&[0.0, 1.0, 2.0, 3.0])),
            ("y", numbers(&[1.0, 3.0, 5.0, 7.0])),
        ]),
        "rows" => one(vec![
            ("name", text(&["cpu", "ram"])),
            ("value", numbers(&[1.0, 2.0])),
            ("unit", text(&["percent", "bytes"])),
            ("team", text(&["a", "b"])),
        ]),
        "hash" => one(vec![("at", Values::Text(vec![Some("s".into()), None]))]),
        "path" => one(vec![
            ("latitude", numbers(&[0.0, 1.0, 1.0])),
            ("longitude", numbers(&[0.0, 0.0, 1.0])),
        ]),
        "grid" => one(vec![
            ("time", times(&[1000, 1000, 2000])),
            ("v", numbers(&[1.0, 2.0, 15.0])),
        ]),
        other => panic!("no input '{other}'"),
    }
}

fn written(frames: &[Frame]) -> String {
    let one = |v: &Value| match v {
        Value::Null => "-".to_owned(),
        Value::String(text) => text.clone(),
        // A trend cell stands for its value.
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_f64)
            .map_or("-".into(), |n| n.to_string()),
        other => other
            .as_f64()
            .map_or_else(|| other.to_string(), |n| ((n * 1e6).round() / 1e6).to_string()),
    };
    let frames: Vec<String> = frames
        .iter()
        .map(|frame| {
            let json = frame.to_json("");
            let columns: Vec<String> = frame
                .fields
                .iter()
                .enumerate()
                .map(|(i, field)| {
                    let labels: Vec<String> = field.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    let labels = match labels.is_empty() {
                        true => String::new(),
                        false => format!("{{{}}}", labels.join(",")),
                    };
                    let values: Vec<String> = json["data"]["values"][i]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(one)
                        .collect();
                    format!("{}{labels}={}", field.name, values.join(","))
                })
                .collect();
            match frame.name.is_empty() {
                true => columns.join(";"),
                false => format!("{}:{}", frame.name, columns.join(";")),
            }
        })
        .collect();
    frames.join(" / ")
}

#[test]
fn every_option_of_the_list_gives_what_it_says() {
    let mut seen = 0;
    for line in include_str!("../../docs/parity/transformations.tsv").lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        if line.starts_with('#') || columns[2] != "done" {
            continue;
        }
        let options: Value = serde_json::from_str(columns[4]).unwrap_or_else(|_| panic!("{line}"));
        let out = apply(input(columns[3]), &[json!({ "id": columns[0], "options": options })]).unwrap();
        assert_eq!(written(&out), columns[5], "{line}");
        seen += 1;
    }
    assert!(seen > 20);
}

#[test]
fn rows_turned_into_fields_keep_their_options() {
    let mut overrides = Vec::new();
    let mut rows = input("rows");
    rows[0].fields[2].name = "Unit".into();
    let step =
        json!({ "id": "rowsToFields", "options": { "mappings": [{ "fieldName": "Unit", "handlerKey": "unit" }] } });
    super::apply_with(rows, &[step], &mut overrides).unwrap();
    assert_eq!(overrides[0]["matcher"], json!({ "id": "byName", "options": "cpu" }));
    assert_eq!(
        overrides[0]["properties"],
        json!([{ "id": "unit", "value": "percent" }])
    );
}
