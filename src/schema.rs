//! Arguments checked against the tool's published input schema, so what the model
//! reads and what kit accepts cannot drift apart. Covers what kit's schemas use:
//! object, array, string, integer, boolean, enum, bounds, `$ref` to `definitions`.
//! Unknown argument names are refused, so a misspelled one never goes unnoticed.

use serde_json::{Map, Value};

use crate::format::js;

/// Every problem with `args`, joined; nothing when they fit.
pub fn validate(schema: &Value, args: &Value) -> Result<(), String> {
    let mut problems = Vec::new();
    check(schema, schema, args, "", &mut problems);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

fn name(path: &str) -> &str {
    if path.is_empty() { "arguments" } else { path }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn check(root: &Value, schema: &Value, value: &Value, path: &str, problems: &mut Vec<String>) {
    if let Some(target) = schema.get("$ref").and_then(Value::as_str) {
        let resolved = target
            .strip_prefix("#/definitions/")
            .and_then(|n| root.get("definitions")?.get(n));
        if let Some(s) = resolved {
            check(root, s, value, path, problems);
        }
        return;
    }
    let at = name(path);
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(object) = value.as_object() else {
                return problems.push(format!("{at}: expected an object"));
            };
            object_fields(root, schema, object, path, problems);
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                return problems.push(format!("{at}: expected an array"));
            };
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < min {
                    problems.push(format!(
                        "{at}: needs at least {min} item{}",
                        if min == 1 { "" } else { "s" }
                    ));
                }
            }
            if let Some(item) = schema.get("items") {
                for (i, v) in items.iter().enumerate() {
                    check(root, item, v, &join(path, &i.to_string()), problems);
                }
            }
        }
        Some("string") => {
            let Some(text) = value.as_str() else {
                return problems.push(format!("{at}: expected a string"));
            };
            if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
                if !allowed.iter().any(|a| a.as_str() == Some(text)) {
                    let list: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
                    problems.push(format!("{at}: expected one of {}", list.join(", ")));
                }
            }
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64) {
                if (js::units(text) as u64) < min {
                    problems.push(format!("{at}: must not be empty"));
                }
            }
        }
        Some("integer") => {
            let Some(n) = value.as_f64().filter(|n| n.fract() == 0.0) else {
                return problems.push(format!("{at}: expected an integer"));
            };
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
                if n < min {
                    problems.push(format!("{at}: must be at least {}", js::num(min)));
                }
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
                if n > max {
                    problems.push(format!("{at}: must be at most {}", js::num(max)));
                }
            }
        }
        Some("boolean") if !value.is_boolean() => {
            problems.push(format!("{at}: expected true or false"));
        }
        _ => {}
    }
}

fn object_fields(
    root: &Value,
    schema: &Value,
    object: &Map<String, Value>,
    path: &str,
    problems: &mut Vec<String>,
) {
    // `{"type":"object"}` alone is a record: any keys.
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for key in object.keys() {
        if !properties.contains_key(key) {
            let known: Vec<&str> = properties.keys().map(String::as_str).collect();
            let known = if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            };
            problems.push(format!(
                "{}: unknown argument (known: {known})",
                join(path, key)
            ));
        }
    }
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for (key, field) in properties {
        match object.get(key) {
            // A null stands for "not given", as an optional zod field read it.
            None | Some(Value::Null) if required.contains(&key.as_str()) => {
                problems.push(format!("{}: required", join(path, key)));
            }
            None | Some(Value::Null) => {}
            Some(v) => check(root, field, v, &join(path, key), problems),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "file": { "type": "string" },
                "maxEdge": { "type": "integer", "minimum": 64, "maximum": 2048 },
                "format": { "type": "string", "enum": ["png", "jpg"] },
                "nodes": { "minItems": 1, "type": "array", "items": { "$ref": "#/definitions/__schema0" } }
            },
            "required": ["file"],
            "definitions": { "__schema0": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["FRAME"] },
                    "props": { "type": "object" },
                    "children": { "type": "array", "items": { "$ref": "#/definitions/__schema0" } }
                },
                "required": ["type"]
            } }
        })
    }

    #[test]
    fn accepts_arguments_that_fit_including_nested_definitions() {
        let args = json!({ "file": "k", "maxEdge": 64.0, "nodes": [{ "type": "FRAME", "props": { "any": 1 }, "children": [{ "type": "FRAME" }] }] });
        assert_eq!(validate(&schema(), &args), Ok(()));
    }

    #[test]
    fn names_every_problem_with_its_path() {
        let args = json!({ "maxEdge": 10.5, "format": "gif", "nodes": [{ "type": "FRAME", "children": [{ "typo": 1 }] }], "fiel": "k" });
        let problems = validate(&schema(), &args).unwrap_err();
        assert_eq!(
            problems,
            "fiel: unknown argument (known: file, maxEdge, format, nodes); file: required; maxEdge: expected an integer; format: expected one of png, jpg; nodes.0.children.0.typo: unknown argument (known: type, props, children); nodes.0.children.0.type: required"
        );
        assert_eq!(
            validate(
                &schema(),
                &json!({ "file": "k", "maxEdge": 4096, "nodes": [] })
            )
            .unwrap_err(),
            "maxEdge: must be at most 2048; nodes: needs at least 1 item"
        );
        assert_eq!(
            validate(&schema(), &json!([])).unwrap_err(),
            "arguments: expected an object"
        );
    }
}
