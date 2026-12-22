//! An implicit input consumes pending outputs. A named merge consumes
//! its listed predecessors. An independent input starts another branch.
use super::patch::Patch;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Frontier {
    outputs: Vec<(Arc<str>, Value)>,
    live: Vec<usize>,
}
impl Frontier {
    pub fn push(&mut self, name: Arc<str>, out: Value) {
        self.live.push(self.outputs.len());
        self.outputs.push((name, out));
    }
    // Scalar parents enter a graph as an empty scope. Deletes at a
    // join can also make the effective input empty.
    pub fn rebuilt(&self, sources: &[Arc<str>], actual: &Value) -> bool {
        if !actual.is_object() {
            return false;
        }
        if sources.len() > 1 && actual.as_object().is_some_and(|o| o.is_empty()) {
            return true;
        }
        sources
            .last()
            .and_then(|id| self.outputs.iter().rev().find(|(k, _)| k == id))
            .is_some_and(|(_, v)| !v.is_array() && !v.is_object())
    }
    pub fn request(&self) -> Option<(&str, &Value)> {
        self.outputs.first().map(|(id, v)| (id.as_ref(), v))
    }
    pub fn input(&mut self, actual: &Value, sources: Vec<Arc<str>>) -> Option<Value> {
        let &first = self.live.first()?;
        let mut default = self.outputs[first].1.clone();
        for &i in &self.live[1..] {
            Patch::overlay(&mut default, &self.outputs[i].1);
        }
        if default == *actual {
            self.live.clear();
            return None;
        }
        let mut merged = Value::Null;
        for source in &sources {
            let (_, v) = self.outputs.iter().rev().find(|(k, _)| k == source)?;
            Patch::overlay(&mut merged, v);
        }
        let exact = merged == *actual && !sources.is_empty();
        let mut literal = if exact {
            actual.clone()
        } else {
            Patch::change(&default, actual, false)
        };
        if !exact && actual.is_object() {
            let request = &self.outputs[0].1;
            if request.is_object() {
                let mut patch = Patch::change(request, actual, true);
                patch["$from"] = "request".into();
                if patch.to_string().len() < literal.to_string().len() {
                    literal = patch;
                }
            }
            if actual.as_object().is_some_and(|o| o.len() >= 8) {
                if let Some((idx, (id, _))) = self
                    .outputs
                    .iter()
                    .enumerate()
                    .find(|(_, (_, v))| v == actual)
                {
                    let alias = if idx == 0 {
                        json!({"$ref":"request"})
                    } else {
                        json!({"$ref":format!("nodes/{id}/output")})
                    };
                    if alias.to_string().len() < literal.to_string().len() {
                        literal = alias;
                    }
                }
            }
        }
        if !sources.is_empty() && (exact || (merged.is_object() && actual.is_object())) {
            let mut reference = if exact {
                json!({})
            } else {
                Patch::change(&merged, actual, true)
            };
            reference["$merge"] = json!(sources);
            let a = reference.to_string().len();
            let b = Self::size(&literal);
            if a < b || (a == b && exact) {
                self.live.retain(|&i| !sources.contains(&self.outputs[i].0));
                return Some(reference);
            }
        }
        Some(literal)
    }
    // Compare the wire cost without changing the original number's precision.
    fn size(value: &Value) -> usize {
        match value {
            Value::Object(o) => {
                2 + o.len().saturating_sub(1)
                    + o.iter()
                        .map(|(key, v)| {
                            serde_json::to_string(key).unwrap().len() + 1 + Self::size(v)
                        })
                        .sum::<usize>()
            }
            Value::Array(items) => {
                2 + items.len().saturating_sub(1) + items.iter().map(Self::size).sum::<usize>()
            }
            Value::Number(n) if n.as_i64().is_none() && n.as_u64().is_none() => {
                n.as_f64().map_or_else(
                    || n.to_string().len(),
                    |v| serde_json::json!(v).to_string().len(),
                )
            }
            v => v.to_string().len(),
        }
    }
}
