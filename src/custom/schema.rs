//! The part of JSON Schema a declared kind may use. A keyword outside it is refused when the
//! kind is declared, so that nothing an org writes down goes unchecked.
//! Dependencies: regex. Main functions: supported, check. Side effects: None.

use regex::Regex;
use serde_json::Value;

/// Objects and lists inside each other.
const DEPTH: usize = 16;
const TYPES: [&str; 7] = ["object", "array", "string", "number", "integer", "boolean", "null"];

/// Why `schema` cannot be used.
pub fn supported(schema: &Value) -> Result<(), &'static str> {
    walk(schema, DEPTH)
}

fn walk(schema: &Value, depth: usize) -> Result<(), &'static str> {
    let Some(depth) = depth.checked_sub(1) else {
        return Err("The schema is nested too deeply");
    };
    let Some(map) = schema.as_object() else {
        return Err("A schema is a JSON object");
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
            _ => return Err("The schema uses a keyword that is not supported"),
        };
        if !valid {
            return Err("A schema keyword has a value that does not fit it");
        }
    }
    Ok(())
}

fn return_walk(schema: &Value, depth: usize) -> Result<bool, &'static str> {
    walk(schema, depth).map(|()| true)
}

/// The first way `value` breaks a `supported` schema.
pub fn check(schema: &Value, value: &Value) -> Result<(), &'static str> {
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
            return Err("A value of the spec has the wrong type");
        }
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return Err("A value of the spec is not one of the allowed ones");
    }
    let outside = |low: &str, high: &str, found: f64| {
        schema[low].as_f64().is_some_and(|n| found < n) || schema[high].as_f64().is_some_and(|n| found > n)
    };
    match value {
        Value::Number(n) if outside("minimum", "maximum", n.as_f64().unwrap_or_default()) => {
            return Err("A number of the spec is out of range");
        }
        Value::String(text) => {
            if outside("minLength", "maxLength", text.chars().count() as f64) {
                return Err("A text of the spec has a length out of range");
            }
            let pattern = schema["pattern"].as_str().and_then(|p| Regex::new(p).ok());
            if pattern.is_some_and(|p| !p.is_match(text)) {
                return Err("A text of the spec does not match its pattern");
            }
        }
        Value::Array(items) => {
            if outside("minItems", "maxItems", items.len() as f64) {
                return Err("A list of the spec has too few or too many items");
            }
            if schema["items"].is_object() {
                for item in items {
                    check(&schema["items"], item)?;
                }
            }
        }
        Value::Object(map) => {
            let mut required = schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            if !required.all(|name| map.contains_key(name)) {
                return Err("The spec lacks a required field");
            }
            for (name, field) in map {
                match schema["properties"].get(name) {
                    Some(own) => check(own, field)?,
                    None if schema["additionalProperties"] == false => {
                        return Err("The spec has a field its schema does not allow");
                    }
                    None if schema["additionalProperties"].is_object() => {
                        check(&schema["additionalProperties"], field)?;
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
        check(&schema, &json!({ "name": "x", "count": 3, "tags": ["a"] })).unwrap();
        for bad in [
            json!({}),
            json!({ "name": "" }),
            json!({ "name": "X" }),
            json!({ "name": "x", "count": 4 }),
            json!({ "name": "x", "count": 1.5 }),
            json!({ "name": "x", "tags": ["c"] }),
            json!({ "name": "x", "more": 1 }),
        ] {
            assert!(check(&schema, &bad).is_err(), "{bad}");
        }
        for refused in [json!({ "oneOf": [] }), json!({ "type": "text" }), json!({ "items": 1 })] {
            assert!(supported(&refused).is_err(), "{refused}");
        }
    }
}
