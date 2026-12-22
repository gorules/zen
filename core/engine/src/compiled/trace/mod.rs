pub mod api;
mod iterations;
mod patch;
pub(crate) mod series;
pub(crate) use series::pack;
pub(crate) mod frontier;
pub(crate) mod graph;
pub(crate) mod policy;

use serde_json::Value;
use zen_expression::context::EvaluationContext;
pub(crate) fn pointer(path: &str) -> String {
    let mut out = String::new();
    for part in path.split('.') {
        out.push('/');
        out.push_str(&part.replace('~', "~0").replace('/', "~1"));
    }
    out
}
pub(crate) fn document(
    context: &EvaluationContext,
    row: usize,
    kind: &'static str,
    events: Vec<Value>,
) -> api::TraceDocument {
    let rows = events.iter().any(|e| {
        e["results"]
            .as_array()
            .and_then(|list| list.first())
            .is_some_and(|r| {
                r.get("id").is_some() && r.get("key").is_some() && r.get("value").is_some()
            })
    });
    api::TraceDocument::recorded(context, row, kind, events, rows)
}

pub(crate) fn hit(index: usize, id: Option<&str>) -> Value {
    match id {
        Some(id) => serde_json::json!({"index":index,"id":id}),
        None => index.into(),
    }
}
