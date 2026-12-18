//! JavaScript can inspect a child trace as ordinary result data. Render
//! that API from the same observations as the compact public document.
use super::collect::{Fact, Level, NodeT};
use crate::{DecisionGraphTrace, EvaluationTrace};
use serde_json::{json, Value};
use zen_expression::Variable;
use zen_types::decision::DecisionNodeKind;

impl Level {
    pub(crate) fn script_trace(&self) -> EvaluationTrace {
        self.script_level(false)
    }

    fn script_level(&self, reused: bool) -> EvaluationTrace {
        let mut nodes = ahash::HashMap::default();
        for record in &self.records {
            let Some(template) = self.template.node(record.slot) else {
                continue;
            };
            let node = &template.node;
            let order = nodes.len() as u32;
            let input = match &node.kind {
                DecisionNodeKind::InputNode { .. } => Variable::Null,
                _ => record.input.clone(),
            };
            let output = match &node.kind {
                DecisionNodeKind::OutputNode { .. } => Variable::Null,
                _ => record.output.clone(),
            };
            nodes.insert(
                node.id.clone(),
                DecisionGraphTrace {
                    name: node.name.clone(),
                    id: node.id.clone(),
                    order,
                    performance: Some(
                        format!(
                            "{:.1?}",
                            std::time::Duration::from_nanos(if reused { 0 } else { record.ns })
                        )
                        .into(),
                    ),
                    trace_data: data(&record.fact, template, &input, reused),
                    input,
                    output,
                },
            );
        }
        EvaluationTrace::Graph(nodes)
    }
}

fn data(fact: &Fact, node: &NodeT, input: &Variable, reused: bool) -> Option<Variable> {
    let hit = |index: u32| -> Option<Value> {
        let DecisionNodeKind::DecisionTableNode { content } = &node.node.kind else {
            return None;
        };
        let row = content.rules.get(index as usize)?;
        let mut rule = json!({"_id":row.get("_id").map_or("",|v|v.as_ref())});
        if let Some(desc) = row.get("_description") {
            rule["_description"] = json!(desc);
        }
        let mut references = json!({});
        for col in content.inputs.iter() {
            let (Some(key), Some(cell)) = (col.field.as_ref(), row.get(&col.id)) else {
                continue;
            };
            rule[format!("{key}[{}]", col.id)] = json!(cell);
            references[key.as_ref()] = json!(input.dot(key));
        }
        Some(json!({"index":index,"reference_map":references,"rule":rule}))
    };
    let value = match fact {
        Fact::None => return None,
        Fact::Data(value) => return Some(value.clone()),
        Fact::Results(results) => {
            let mut out = json!({});
            for (id, v) in results {
                let key = node
                    .exprs
                    .iter()
                    .find(|(expr, _)| expr == id)
                    .map_or(id, |(_, key)| key);
                out[key.as_ref()] = json!({"result":v});
            }
            out
        }
        Fact::Branches(selected) => {
            json!({"statements":selected.iter().filter_map(|i|node.statements.get(*i as usize).map(|id|json!({"id":id}))).collect::<Vec<_>>()})
        }
        Fact::Sub {
            level,
            reused: child,
        } => json!(level.script_level(reused || *child)),
        Fact::Items(items) => json!(items
            .iter()
            .map(|f| data(f, node, input, reused))
            .collect::<Vec<_>>()),
        Fact::Hit(i) => hit(*i)?,
        Fact::Hits(indices) => Value::Array(indices.iter().filter_map(|i| hit(*i)).collect()),
    };
    Some(value.into())
}
