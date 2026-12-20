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
                _ => record.input.deep_clone(),
            };
            let output = match &node.kind {
                DecisionNodeKind::OutputNode { .. } => Variable::Null,
                _ => record.output.deep_clone(),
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

// Match Variable::dot's object-only path and first matching key. Public
// shaped objects may have fewer values than names, even after deep_clone.
fn reference(input: &Variable, path: &str) -> Option<Variable> {
    path.split('.').try_fold(input.clone(), |value, key| {
        let Variable::Object(fields) = value else {
            return None;
        };
        let fields = fields.borrow();
        super::native::Members::first(&fields, key).cloned()
    })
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
            references[key.as_ref()] = json!(reference(input, key));
        }
        Some(json!({"index":index,"reference_map":references,"rule":rule}))
    };
    let value = match fact {
        Fact::None => return None,
        Fact::Data(value) => return Some(value.deep_clone()),
        Fact::Results(results) => {
            let mut out = json!({});
            // Results already carry output keys. An independent expression
            // can have the same text as its id.
            for (key, v) in results {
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

#[test]
fn a_script_reads_results_by_output_key_even_when_it_matches_an_expression_id() {
    use super::collect::Template;
    use std::sync::Arc;

    let node = serde_json::from_value(json!({
        "id":"calc","name":"calc","type":"expressionNode","content":{"expressions":[
            {"id":"second","key":"first","value":"true"},
            {"id":"other","key":"second","value":"false"}
        ]}
    }))
    .unwrap();
    let template = Template::new([Some(Arc::new(node))]);
    let results = Fact::Results(vec![
        ("first".into(), Variable::Bool(true)),
        ("second".into(), Variable::Bool(false)),
    ]);
    let payload = data(&results, template.node(0).unwrap(), &Variable::Null, false).unwrap();
    assert_eq!(
        payload.to_value(),
        json!({"first":{"result":true},"second":{"result":false}})
    );
}

#[test]
fn script_reference_maps_preserve_first_reads_and_check_missing_slots() {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let mut names: Vec<_> = (0..64)
        .map(|i| Symbol::from(format!("script_{i:02}")))
        .collect();
    names[62] = names[0].clone();
    let mut values = vec![Variable::Bool(false); 63];
    values[0] = Variable::Bool(true);
    let inner = Variable::from_object(VariableMap::from_shape(Shape::of(&names), values));
    let input = super::native::place_at(&["item"], inner).deep_clone();
    assert_eq!(
        reference(&input, "item.script_00"),
        Some(Variable::Bool(true))
    );
    assert_eq!(
        reference(&input, "item.script_61"),
        Some(Variable::Bool(false))
    );
    assert_eq!(reference(&input, "item.script_63"), None);
    assert_eq!(reference(&input, "item.script_64"), None);
    assert_eq!(reference(&Variable::from_array(vec![input]), "0"), None);
}
