//! The fields of every answer of a GET route, against `docs/parity/api-fields.tsv`, which lists
//! what the public contract names. A client written for that contract reads these.

use std::collections::BTreeMap;

use serde_json::Value;
use sqlx::PgPool;

use crate::{
    permission_matrix::{filled, ids, setup},
    tests::call,
};

const LIST: &str = include_str!("../docs/parity/api-fields.tsv");

/// Every field below `value` with its type. A field that is `null` once and filled in another item
/// of the same list has the type of the filled one.
fn fields(value: &Value, path: &str, out: &mut BTreeMap<String, &'static str>) {
    match value {
        Value::Object(object) => {
            for (name, value) in object {
                let path = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}.{name}")
                };
                let kind = match value {
                    Value::Null => "null",
                    Value::Bool(_) => "boolean",
                    Value::Number(number) if number.is_f64() => "number",
                    Value::Number(_) => "integer",
                    Value::String(_) => "string",
                    Value::Array(_) => "array",
                    Value::Object(_) => "object",
                };
                let known = out.entry(path.clone()).or_insert(kind);
                if *known == "null" {
                    *known = kind;
                }
                fields(value, &path, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| fields(item, &format!("{path}[]"), out)),
        _ => {}
    }
}

#[sqlx::test]
async fn answers_have_the_fields_of_the_contract(pool: PgPool) {
    setup(&pool).await;
    let ids = ids(&pool).await;
    let mut answers = BTreeMap::new();
    let mut problems = Vec::new();
    for line in LIST.lines().filter(|line| !line.starts_with('#')) {
        let mut columns = line.split('\t');
        let mut next = || columns.next().unwrap_or_default();
        let (route, field, kind, state) = (next(), next(), next(), next());
        if state == "n/a" {
            assert!(!next().is_empty(), "{route} {field}: n/a without a reason");
            continue;
        }
        if !answers.contains_key(route) {
            let mut path = filled(&ids, route);
            if route.ends_with("/export") {
                path += "?format=json";
            }
            let (status, answer) = call(&pool, "GET", &path, Some("superadmin"), None).await;
            if status != 200 {
                problems.push(format!("{route}: {status} {answer}"));
            }
            let mut found = BTreeMap::new();
            fields(&answer, "", &mut found);
            answers.insert(route, found);
        }
        let found = answers[route].get(field).copied();
        let fits = found.is_some_and(|found| {
            found == kind || matches!((found, kind), ("null", _) | (_, "any") | ("integer", "number"))
        });
        match (fits, state) {
            (true, "done") | (false, "todo") => {}
            (true, _) => problems.push(format!("{route}\t{field}: is there, mark it done")),
            (false, _) => problems.push(format!(
                "{route}\t{field}: {} instead of {kind}",
                found.unwrap_or("nothing")
            )),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
