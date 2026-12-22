use super::{evaluate, indices, project, table, Graph};
use crate::compiled::{
    compiler::graph::{Expressions, Op, Step},
    trace::graph,
};
use crate::model::{DecisionNodeKind as Node, DecisionTableHitPolicy, TransformExecutionMode};
use serde_json::{json, Value};
use zen_expression::{context::EvaluationContext, Scope, Variable};

#[derive(Default, Clone)]
pub(crate) struct Item {
    pub value: Variable,
    pub error: Option<String>,
    pub facts: Value,
    pub rows: Vec<Value>,
}
impl Item {
    pub fn new(value: Variable) -> Self {
        Self {
            value,
            ..Default::default()
        }
    }
    pub fn fail(msg: impl ToString) -> Self {
        Self {
            error: Some(msg.to_string()),
            ..Default::default()
        }
    }
}
pub(super) fn scope(input: Variable, nodes: Option<&Variable>) -> Scope {
    let mut scope = Scope::new(input);
    if let Some(nodes) = nodes {
        scope.set_local(Variable::nodes_key(), nodes.clone());
    }
    scope
}
fn expressions(
    expr: &Expressions,
    scopes: &[Scope],
    cx: &EvaluationContext,
    trace: bool,
) -> Vec<Item> {
    let mut results: Vec<_> = (0..scopes.len())
        .map(|_| Item::new(Variable::empty_object()))
        .collect();
    if expr.fields.is_empty() {
        if trace {
            for r in &mut results {
                r.facts = json!({"results":{}});
            }
        }
        return results;
    }
    let projection = match &expr.projection {
        Ok(p) => p,
        Err(e) => return scopes.iter().map(|_| Item::fail(e)).collect(),
    };
    project(projection, scopes, cx, trace, |i, values| {
        let item = &mut results[i];
        match values {
            Ok(mut values) => {
                if expr.assembled {
                    item.value = values.pop().unwrap_or_default();
                }
                let repeated = trace && expr.repeated;
                if repeated {
                    item.facts["results"] = json!([]);
                }
                for (field, v) in expr.fields.iter().zip(values) {
                    if repeated {
                        if let Some(entries) = item.facts["results"].as_array_mut() {
                            entries.push(json!({"id":field.id,"key":field.key,"value":v}));
                        }
                    } else if trace {
                        item.facts["results"][field.key.as_ref()] = v.to_value();
                    }
                    if !expr.assembled {
                        item.value.dot_insert(&field.key, v);
                    }
                }
            }
            Err((stage, _)) => item.error = Some(expression_error(expr, stage)),
        }
    });
    results
}
pub(crate) fn expression_error(expr: &Expressions, stage: usize) -> String {
    let text = expr
        .fields
        .get(stage)
        .or_else(|| expr.fields.last())
        .map_or("", |f| &*f.value);
    format!("Failed to evaluate expression: \"{text}\"")
}

#[derive(Default)]
pub(super) struct ChildMemo {
    program: Option<std::sync::Arc<crate::compiled::compiler::graph::Program>>,
    inputs: Vec<Variable>,
    outputs: Vec<Item>,
}
impl ChildMemo {
    fn same(
        &self,
        program: &std::sync::Arc<crate::compiled::compiler::graph::Program>,
        scopes: &[Scope],
    ) -> bool {
        self.program
            .as_ref()
            .is_some_and(|p| std::sync::Arc::ptr_eq(p, program))
            && scopes.len() == self.inputs.len()
            && scopes
                .iter()
                .zip(&self.inputs)
                .all(|(s, x)| match (s.base(), x) {
                    (Variable::Object(a), Variable::Object(b)) => std::rc::Rc::ptr_eq(a, b),
                    _ => false,
                })
    }
}
impl Graph<'_> {
    pub(super) async fn transform(
        &self,
        step: &Step,
        memo: &mut ChildMemo,
        inputs: &[Variable],
        history: &[Option<Variable>],
        cx: &EvaluationContext,
    ) -> Vec<Item> {
        let t = &step.transform;
        let trace = self.options.trace;
        let looping = t.execution_mode == TransformExecutionMode::Loop;
        let mut selected: Vec<_> = inputs.iter().cloned().map(Item::new).collect();
        if let Some(field) = &step.select {
            let scopes: Vec<_> = inputs
                .iter()
                .zip(history)
                .map(|(v, h)| scope(v.clone(), h.as_ref()))
                .collect();
            evaluate(field, &scopes, &indices(scopes.len()), cx, |i, v| {
                selected[i] = v.map(Item::new).unwrap_or_else(|e| {
                    if field.code.is_err() && !matches!(step.op, Op::Call) {
                        Item::fail(e)
                    } else {
                        Item::fail(format!("Failed to evaluate expression: {e}"))
                    }
                })
            });
        }
        let mut map = Vec::new();
        let mut scopes = Vec::new();
        let mut offsets = vec![0];
        for (i, item) in selected.iter_mut().enumerate() {
            if item.error.is_none() {
                let mut push = |j, v| {
                    map.push((i, j));
                    scopes.push(scope(v, history[i].as_ref()));
                };
                if looping {
                    if let Some(a) = item.value.as_array() {
                        for (j, v) in a.borrow().iter().enumerate() {
                            push(j, v.clone());
                        }
                    } else {
                        item.error = Some("Expected an array".into())
                    }
                } else {
                    push(0, item.value.clone());
                }
            }
            offsets.push(map.len());
        }
        let context = if looping {
            cx.items(&map)
        } else if scopes.len() != inputs.len() {
            cx.rows(&map.iter().map(|r| r.0).collect::<Vec<_>>())
        } else {
            cx.clone()
        };
        let mut items = match (&step.op, &step.node.kind) {
            _ if scopes.is_empty() => Vec::new(),
            (Op::Project(expr), _) if looping && expr.assembled && shares_items(&scopes) => scopes
                .iter()
                .enumerate()
                .flat_map(|(i, s)| {
                    expressions(expr, std::slice::from_ref(s), &context.at(i), trace)
                })
                .collect(),
            (Op::Project(expr), _) => expressions(expr, &scopes, &context, trace),
            (Op::Table(t), Node::DecisionTableNode { content }) => table::run(
                t,
                content.hit_policy == DecisionTableHitPolicy::Collect,
                &mut scopes,
                &context,
                trace,
            ),
            (Op::Call, Node::DecisionNode { content }) => {
                if looping {
                    use crate::compiled::diagnostics::record;
                    record("bound list", inputs.len(), 0);
                    let operation = if scopes.iter().all(|s| s.base().is_object()) {
                        "child loop items"
                    } else {
                        "whole child items"
                    };
                    record(operation, scopes.len(), 0);
                }
                self.call(&content.key, &scopes, &context, memo).await
            }
            _ => unreachable!(),
        };
        for (i, item) in selected.iter_mut().enumerate() {
            if item.error.is_some() {
                continue;
            }
            let range = offsets[i]..offsets[i + 1];
            let part = &mut items[range.clone()];
            if trace {
                graph::transform(step, item, part, looping);
            }
            if let Some(failed) = part.iter_mut().find(|v| v.error.is_some()) {
                item.error = failed.error.take();
                continue;
            }
            if t.pass_through && self.program.history {
                if let Op::Project(expr) = &step.op {
                    for result in part.iter_mut() {
                        for field in &expr.fields {
                            if field.value.contains("$nodes") {
                                if let Some(v) = result.value.dot(&field.key) {
                                    result.value.dot_insert(&field.key, v.deep_clone());
                                }
                            }
                        }
                    }
                }
            }
            let mut output = if looping {
                Variable::from_array(
                    part.iter_mut()
                        .zip(&scopes[range])
                        .map(|(v, s)| {
                            if t.pass_through {
                                s.base().clone().merge_clone(&v.value)
                            } else {
                                std::mem::take(&mut v.value)
                            }
                        })
                        .collect(),
                )
            } else {
                std::mem::take(&mut part[0].value)
            };
            if let Some(path) = &t.output_path {
                let wrap = Variable::empty_object();
                wrap.dot_insert(path, output);
                output = wrap;
            }
            item.value = if t.pass_through {
                inputs[i].clone().merge_clone(&output)
            } else {
                output
            };
        }
        selected
    }
    async fn call(
        &self,
        key: &str,
        scopes: &[Scope],
        cx: &EvaluationContext,
        memo: &mut ChildMemo,
    ) -> Vec<Item> {
        let fail = |s: String| scopes.iter().map(|_| Item::fail(&s)).collect();
        let content = match self.host.loader.load(key).await {
            Ok(c) => c,
            Err(e) => return fail(e.to_string()),
        };
        let Some(content) = content.into_graph_arc() else {
            return fail(format!("sub-decision '{key}' is a policy, expected graph"));
        };
        let program = self.host.cache.graph(key, content);
        let cacheable = self.program.linear.is_none() && program.pure && !program.history;
        if cacheable && memo.same(&program, scopes) {
            crate::compiled::diagnostics::record("reused child", scopes.len(), 0);
            return memo
                .outputs
                .iter()
                .map(|item| Item {
                    value: item.value.deep_clone(),
                    ..item.clone()
                })
                .collect();
        }
        let child = Graph {
            program: &program,
            depth: self.depth + 1,
            physical: false,
            ..*self
        };
        let inputs = scopes.iter().map(|s| s.base().clone()).collect();
        let parents = scopes
            .iter()
            .map(|s| s.local(&Variable::nodes_key()).cloned())
            .collect();
        let outputs: Vec<_> = Box::pin(child.run(inputs, parents, cx))
            .await
            .into_iter()
            .map(|r| {
                let (mut item, doc) = match r {
                    Ok(v) => (
                        Item::new(v.result),
                        v.trace.and_then(|t| t.as_v1().cloned()),
                    ),
                    Err(e) => {
                        let doc =
                            if let crate::EvaluationError::NodeError { trace, .. } = e.as_ref() {
                                trace.as_ref().map(|v| {
                                    crate::compiled::trace::api::TraceDocument::new(v.to_value())
                                })
                            } else {
                                None
                            };
                        (Item::fail(e), doc)
                    }
                };
                if let Some(doc) = doc {
                    item.facts["sub"] = graph::subgraph(doc);
                }
                item
            })
            .collect();
        if cacheable {
            memo.program = Some(program);
            memo.inputs = scopes.iter().map(|s| s.base().clone()).collect();
            memo.outputs = outputs
                .iter()
                .map(|item| Item {
                    value: item.value.deep_clone(),
                    ..item.clone()
                })
                .collect();
        }
        outputs
    }
}

fn shares_items(scopes: &[Scope]) -> bool {
    fn shared(v: &Variable, seen: &mut ahash::HashSet<*const ()>) -> bool {
        match v {
            Variable::Object(o) => {
                !seen.insert(std::rc::Rc::as_ptr(o).cast())
                    || o.borrow().iter().any(|(_, child)| shared(child, seen))
            }
            Variable::Array(a) => {
                !seen.insert(std::rc::Rc::as_ptr(a).cast())
                    || a.borrow().iter().any(|child| shared(child, seen))
            }
            _ => false,
        }
    }
    let mut seen = ahash::HashSet::default();
    scopes.iter().any(|s| shared(s.base(), &mut seen))
}
