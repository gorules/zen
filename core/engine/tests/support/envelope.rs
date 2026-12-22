use serde_json::Value;

pub fn validate(doc: &Value) -> Result<(), String> {
    let body = match doc["kind"].as_str() {
        Some("graph") => "nodes",
        Some("policy") => "executions",
        _ => return Err("unknown trace kind".into()),
    };
    if doc["version"] != 1
        || !doc[body].is_array()
        || doc.get("context").is_some_and(|v| !v.is_object())
    {
        return Err("invalid trace envelope".into());
    }
    let mut required = vec![];
    if let Some(flags) = doc.get("requires") {
        for f in flags.as_array().ok_or("invalid requires")? {
            match f.as_str() {
                Some(
                    key @ ("steps" | "result-rows" | "documents" | "redacted" | "absent-default"
                    | "truncated"),
                ) => required.push(key),
                _ => return Err("unsupported trace feature".into()),
            }
        }
    }
    if doc["truncated"] == true && !required.contains(&"truncated") {
        return Err("missing truncated feature".into());
    }
    check(&doc[body], body, &required, true)
}

fn check(v: &Value, key: &str, flags: &[&str], last: bool) -> Result<(), String> {
    if let Value::Array(a) = v {
        for (i, v) in a.iter().enumerate() {
            check(v, key, flags, i + 1 == a.len())?
        }
    }
    if let Value::Object(map) = v {
        if map.contains_key("$literal") {
            return Ok(());
        }
        if let Some(marker) = map.get("$redacted") {
            if !flags.contains(&"redacted")
                || marker != true
                || map.keys().any(|k| k != "$redacted" && k != "reason")
                || map.get("reason").is_some_and(|v| !v.is_string())
            {
                return Err("invalid redaction".into());
            }
            return Ok(());
        }
        if let Some(marker) = map.get("$omitted") {
            if !flags.contains(&"truncated")
                || map.len() != 1
                || !marker.is_object()
                || marker.get("iterations").is_some() && !matches!(key, "loop" | "results")
                || marker.get("nodes").is_some() && (key != "nodes" || !last)
            {
                return Err("invalid omission".into());
            }
            return Ok(());
        }
        for (k, v) in map {
            check(v, k, flags, true)?
        }
    }
    Ok(())
}
