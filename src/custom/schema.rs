//! The part of JSON Schema a declared kind may use. A keyword outside it is refused when the
//! kind is declared, so that nothing an org writes down goes unchecked.
//! Dependencies: regex. Main functions: supported, check. Side effects: None.

use regex::Regex;
use serde_json::Value;

/// Objects and lists inside each other.
const DEPTH: usize = 16;
const TYPES: [&str; 7] = ["object", "array", "string", "number", "integer", "boolean", "null"];

/// Why `schema` cannot be used.
pub fn supported(schema: &Value) -> Result<(), String> {
    walk(schema, DEPTH)
}

fn walk(schema: &Value, depth: usize) -> Result<(), String> {
    let Some(depth) = depth.checked_sub(1) else {
        return Err("The schema is nested too deeply".into());
    };
    let Some(map) = schema.as_object() else {
        return Err("A schema is a JSON object".into());
    };
    for (key, value) in map {
        let valid = match key.as_str() {
            "title" | "description" | "default" => true,
            "type" => value.as_str().is_some_and(|t| TYPES.contains(&t)),
            "enum" => value.is_array(),
            "required" => value.as_array().is_some_and(|l| l.iter().all(Value::is_string)),
            "minimum" | "maximum" => value.is_number(),
            "minLength" | "maxLength" | "minItems" | "maxItems" => value.is_u64(),
            "pattern" => value.as_str().is_some_and(|p| Regex::new(p).is_ok()),
            "items" => return_walk(value, depth)?,
            "additionalProperties" => value.is_boolean() || return_walk(value, depth)?,
            "properties" => match value.as_object() {
                Some(fields) => {
                    for field in fields.values() {
                        walk(field, depth)?;
                    }
                    true
                }
                None => false,
            },
            _ => return Err(format!("The schema keyword {key} is not supported")),
        };
        if !valid {
            return Err(format!("The schema keyword {key} has a value that does not fit it"));
        }
    }
    Ok(())
}

fn return_walk(schema: &Value, depth: usize) -> Result<bool, String> {
    walk(schema, depth).map(|()| true)
}

/// The first way `value` breaks a `supported` schema. `at` names the value in the message.
pub fn check(schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let fail = |what: &str| Err(format!("{at} {what}"));
    if let Some(wanted) = schema["type"].as_str() {
        let fits = match wanted {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            _ => value.is_null(),
        };
        if !fits {
            return fail(&format!("must be of type {wanted}"));
        }
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return fail("is not one of the allowed values");
    }
    let outside = |low: &str, high: &str, found: f64| {
        schema[low].as_f64().is_some_and(|n| found < n) || schema[high].as_f64().is_some_and(|n| found > n)
    };
    match value {
        Value::Number(n) if outside("minimum", "maximum", n.as_f64().unwrap_or_default()) => {
            return fail("is out of range");
        }
        Value::String(text) => {
            if outside("minLength", "maxLength", text.chars().count() as f64) {
                return fail("has a length out of range");
            }
            let pattern = schema["pattern"].as_str().and_then(|p| Regex::new(p).ok());
            if pattern.is_some_and(|p| !p.is_match(text)) {
                return fail("does not match the pattern");
            }
        }
        Value::Array(items) => {
            if outside("minItems", "maxItems", items.len() as f64) {
                return fail("has too few or too many items");
            }
            if schema["items"].is_object() {
                for (i, item) in items.iter().enumerate() {
                    check(&schema["items"], item, &format!("{at}[{i}]"))?;
                }
            }
        }
        Value::Object(map) => {
            for name in schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !map.contains_key(name) {
                    return fail(&format!("lacks {name}"));
                }
            }
            for (name, field) in map {
                let inner = format!("{at}.{name}");
                match schema["properties"].get(name) {
                    Some(own) => check(own, field, &inner)?,
                    None if schema["additionalProperties"] == false => {
                        return fail(&format!("may not have {name}"));
                    }
                    None if schema["additionalProperties"].is_object() => {
                        check(&schema["additionalProperties"], field, &inner)?;
                    }
                    None => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_are_held_to_the_schema_and_unknown_keywords_are_refused() {
        let schema = json!({ "type": "object", "required": ["name"], "additionalProperties": false,
            "properties": {
                "name": { "type": "string", "minLength": 1, "pattern": "^[a-z]+$" },
                "count": { "type": "integer", "maximum": 3 },
                "tags": { "type": "array", "items": { "enum": ["a", "b"] } },
            } });
        supported(&schema).unwrap();
        check(&schema, &json!({ "name": "x", "count": 3, "tags": ["a"] }), "spec").unwrap();
        for bad in [
            json!({}),
            json!({ "name": "" }),
            json!({ "name": "X" }),
            json!({ "name": "x", "count": 4 }),
            json!({ "name": "x", "count": 1.5 }),
            json!({ "name": "x", "tags": ["c"] }),
            json!({ "name": "x", "more": 1 }),
        ] {
            assert!(check(&schema, &bad, "spec").is_err(), "{bad}");
        }
        for refused in [json!({ "oneOf": [] }), json!({ "type": "text" }), json!({ "items": 1 })] {
            assert!(supported(&refused).is_err(), "{refused}");
        }
    }
}
