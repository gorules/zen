use serde_json::{json, Value};
pub(crate) struct Series;
impl Series {
    pub(crate) fn pack(value: Value) -> Value {
        Self::encode(value, true)
    }
    pub(crate) fn encode(mut value: Value, arithmetic: bool) -> Value {
        match &mut value {
            Value::Array(a) => {
                return Self::compact(
                    std::mem::take(a)
                        .into_iter()
                        .map(|v| Self::encode(v, arithmetic))
                        .collect(),
                    arithmetic,
                )
            }
            Value::Object(o) => {
                for v in o.values_mut() {
                    *v = Self::encode(v.take(), arithmetic);
                }
            }
            _ => {}
        }
        value
    }
    pub(super) fn series(values: Vec<Value>) -> Value {
        Self::compact(values, true)
    }
    fn compact(values: Vec<Value>, arithmetic: bool) -> Value {
        if values.len() < 4 {
            return Value::Array(values);
        }
        let mut runs = vec![];
        let mut start = 0;
        while start < values.len() {
            let value = &values[start];
            let mut end = start + 1;
            while end < values.len() && &values[end] == value {
                end += 1;
            }
            if arithmetic && end == start + 1 && start + 3 < values.len() {
                if let Some(step) = Self::delta(value, &values[end]) {
                    let mut until = end + 1;
                    while until < values.len()
                        && Self::delta(&values[until - 1], &values[until]).as_ref() == Some(&step)
                    {
                        until += 1;
                    }
                    if until - start >= 4 {
                        runs.push(json!([value, until - start, step]));
                        start = until;
                        continue;
                    }
                }
            }
            runs.push(if end - start == 1 {
                json!([value])
            } else {
                json!([value, end - start])
            });
            start = end;
        }
        let mut dictionary = vec![];
        let mut indexes = vec![];
        for v in &values {
            if dictionary.len() > 64 {
                break;
            }
            let pos = dictionary.iter().position(|a| a == v).unwrap_or_else(|| {
                dictionary.push(v.clone());
                dictionary.len() - 1
            });
            indexes.push(pos);
        }
        let pick = if indexes.len() == values.len() && dictionary.len() < values.len() {
            Some(json!({"$pick":dictionary,"at":indexes}))
        } else {
            None
        };
        // Budget a count for every run when estimating the wire size. Omit
        // the count on singleton runs only after choosing a representation.
        let singleton = runs
            .iter()
            .filter(|run| run.as_array().is_some_and(|a| a.len() == 1))
            .count();
        let raw = Value::Array(values);
        let r = json!({"$runs":runs});
        let run_cost = r.to_string().len() + 2 * singleton + 1;
        let limit = raw.to_string().len() * 4;
        if let Some(pick) = pick {
            let cost = pick.to_string().len() - 2;
            if cost < run_cost && cost * 5 < limit {
                return pick;
            }
        }
        if run_cost * 5 < limit {
            r
        } else {
            raw
        }
    }

    // Differences use the shape of the first value. Equal fields are
    // omitted. Object keys and array indices address the remaining leaves.
    fn delta(a: &Value, b: &Value) -> Option<Value> {
        use rust_decimal::Decimal;
        if a == b {
            return None;
        }
        let mut fields = serde_json::Map::new();
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => {
                let x = x.to_string().parse::<Decimal>().ok()?;
                let y = y.to_string().parse::<Decimal>().ok()?;
                return y.checked_sub(x)?.normalize().to_string().parse().ok();
            }
            (Value::Object(x), Value::Object(y)) if x.len() == y.len() => {
                for (key, v) in x {
                    let w = y.get(key)?;
                    if v != w {
                        fields.insert(key.clone(), Self::delta(v, w)?);
                    }
                }
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() && x.len() <= 4 => {
                for (i, (v, w)) in x.iter().zip(y).enumerate() {
                    if v != w {
                        fields.insert(i.to_string(), Self::delta(v, w)?);
                    }
                }
            }
            _ => return None,
        }
        Some(Value::Object(fields))
    }
}
