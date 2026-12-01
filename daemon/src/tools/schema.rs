//! A small JSON Schema check for tool arguments.
//!
//! Covers the subset tool definitions actually use: object, required,
//! properties, type, and enum. It is deliberately strict about types and
//! quiet about unknown keywords.

use serde_json::Value;

pub fn validate(schema: &Value, args: &Value) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if schema.is_empty() {
        return Ok(());
    }
    let expect = schema.get("type").and_then(|v| v.as_str()).unwrap_or("object");
    if expect == "object" {
        let obj = args.as_object().ok_or_else(|| "arguments must be a JSON object".to_string())?;
        if let Some(required) = schema.get("required").and_then(|v| v.as_array()) {
            for key in required {
                let key = key.as_str().unwrap_or("");
                if key.is_empty() {
                    continue;
                }
                match obj.get(key) {
                    None | Some(Value::Null) => {
                        return Err(format!("missing required argument `{key}`"));
                    }
                    _ => {}
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(|v| v.as_object()) {
            for (key, prop) in properties {
                if let Some(value) = obj.get(key) {
                    check_property(key, prop, value)?;
                }
            }
        }
        return Ok(());
    }
    check_type("arguments", expect, args)
}

fn check_property(name: &str, schema: &Value, value: &Value) -> Result<(), String> {
    if let Some(enum_values) = schema.get("enum").and_then(|v| v.as_array()) {
        if !enum_values.iter().any(|c| c == value) {
            return Err(format!("argument `{name}` is not one of the allowed values"));
        }
    }
    if let Some(kind) = schema.get("type").and_then(|v| v.as_str()) {
        check_type(name, kind, value)?;
    }
    Ok(())
}

fn check_type(name: &str, kind: &str, value: &Value) -> Result<(), String> {
    let ok = match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("argument `{name}` must be a {kind}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn required_and_types() {
        let schema = json!({
            "type": "object",
            "required": ["path"],
            "properties": {"path": {"type": "string"}, "n": {"type": "integer"}}
        });
        assert!(validate(&schema, &json!({"path": "a"})).is_ok());
        assert!(validate(&schema, &json!({})).unwrap_err().contains("path"));
        assert!(validate(&schema, &json!({"path": "a", "n": "x"})).is_err());
        assert!(validate(&schema, &json!({"path": 1})).is_err());
    }
}
