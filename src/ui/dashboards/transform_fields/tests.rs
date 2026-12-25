use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;

/// What a browser sends for the boxes as they are shown.
fn sent(inputs: Vec<Input>) -> Vec<(String, String)> {
    inputs
        .into_iter()
        .flat_map(|x| match (x.shape, x.value.as_str()) {
            ("tick", "true") => vec![(format!("has_{}", x.name), "1".into()), (x.name, "on".into())],
            ("tick", _) => vec![(format!("has_{}", x.name), "1".into())],
            _ => vec![(x.name, x.value)],
        })
        .collect()
}

fn form_of(spec: &Spec, options: &Value) -> HashMap<String, String> {
    let mut form = sent(query_fields::inputs(spec.fields, options, "t."));
    form.extend(rows(spec, options, "t.").into_iter().flat_map(|row| sent(row.1)));
    form.into_iter().collect()
}

#[test]
fn every_transformation_has_boxes() {
    for (id, _) in super::super::transforms::KINDS {
        assert!(of(id).is_some(), "{id}");
    }
}

#[test]
fn what_the_form_shows_comes_back_unchanged() {
    for (id, options) in [
        (
            "filterByValue",
            json!({ "type": "exclude", "match": "all", "filters": [
            { "fieldName": "v", "config": { "id": "between", "options": { "from": 1, "to": "5" } } }] }),
        ),
        (
            "organize",
            json!({ "renameByName": { "a.b": "c" }, "excludeByName": { "d": true }, "indexByName": { "a.b": 1 } }),
        ),
        (
            "groupBy",
            json!({ "fields": { "host": { "operation": "groupby", "aggregations": [] },
            "v": { "operation": "aggregate", "aggregations": ["sum", "mean"] } } }),
        ),
        (
            "calculateField",
            json!({ "mode": "binary", "binary": { "left": { "matcher": { "options": "a" } }, "right": 2 } }),
        ),
        ("sortBy", json!({ "sort": [{ "field": "v", "desc": true }] })),
        ("histogram", json!({ "bucketSize": 0.5, "combine": true, "extra": 1 })),
        (
            "filterFields",
            json!({ "include": { "id": "byNames", "options": { "names": ["a"], "mode": "exclude" } } }),
        ),
    ] {
        let spec = of(id).unwrap();
        let mut now = options.clone();
        apply(&spec, &options, &mut now, &form_of(&spec, &options), "t.");
        assert_eq!(now, options, "{id}");
    }
}

#[test]
fn rows_are_added_changed_and_removed() {
    let spec = of("organize").unwrap();
    let old = json!({ "renameByName": { "a": "A" }, "excludeByName": { "b": true }, "keep": 1 });
    let mut form = form_of(&spec, &old);
    // The row of `a` is renamed to `z`, the row of `b` removed, and `c` added.
    form.insert("t.k0.name".into(), "z".into());
    form.insert("t.k1.name".into(), String::new());
    form.insert("t.k2.name".into(), "c".into());
    form.insert("t.k2.c0.v".into(), "C".into());
    let mut now = old.clone();
    apply(&spec, &old, &mut now, &form, "t.");
    assert_eq!(now, json!({ "renameByName": { "z": "A", "c": "C" }, "keep": 1 }));

    let spec = of("sortBy").unwrap();
    let old = json!({ "sort": [{ "field": "v" }] });
    let mut form = form_of(&spec, &old);
    form.insert("t.r0.field".into(), String::new());
    form.insert("t.r1.field".into(), "w".into());
    form.insert("t.r1.desc".into(), "on".into());
    let mut now = old.clone();
    apply(&spec, &old, &mut now, &form, "t.");
    assert_eq!(now, json!({ "sort": [{ "field": "w", "desc": true }] }));
}

#[test]
fn options_without_a_box_are_told_apart() {
    let spec = of("calculateField").unwrap();
    let options = json!({ "alias": "x", "binary": { "operator": "-", "odd": 1 }, "other": [2] });
    let (known, rest) = known(&spec, &options);
    assert_eq!(known, json!({ "alias": "x", "binary": { "operator": "-" } }));
    assert_eq!(rest, json!({ "binary": { "odd": 1 }, "other": [2] }));
}
