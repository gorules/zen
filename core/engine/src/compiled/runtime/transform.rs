use super::{
    frame::{Destination, Frame},
    iteration::Instances,
    Graph,
};
use crate::compiled::{
    compiler::graph::Stage as Step,
    program::{Instruction, Iteration},
    trace::Facts,
    Selection,
};
use zen_expression::{context::EvaluationContext, Scope, Variable};
#[derive(Default, Clone)]
pub(crate) struct Item {
    pub value: Variable,
    pub error: Option<String>,
    pub facts: Facts,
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
impl Item {
    pub(super) fn scope(input: Variable, nodes: Option<&Variable>) -> Scope {
        let mut scope = Scope::new(input);
        if let Some(nodes) = nodes {
            scope.set_local(Variable::nodes_key(), nodes.clone());
        }
        scope
    }
}
#[derive(Default)]
pub(super) struct ChildMemo {
    program: Option<std::sync::Arc<crate::compiled::compiler::graph::GraphPlan>>,
    inputs: Vec<Variable>,
    outputs: Vec<Item>,
}
impl ChildMemo {
    fn same(
        &self,
        program: &std::sync::Arc<crate::compiled::compiler::graph::GraphPlan>,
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
        let t = &step.binding.transform;
        let trace = self.options.trace;
        let looping = t.iteration == Iteration::Each;
        let mut selected: Vec<_> = inputs.iter().cloned().map(Item::new).collect();
        if let Some(field) = &step.binding.select {
            let scopes: Vec<_> = inputs
                .iter()
                .zip(history)
                .map(|(v, h)| Item::scope(v.clone(), h.as_ref()))
                .collect();
            field.evaluate(&scopes, Selection::All(scopes.len()), cx, |i, v| {
                selected[i] = v.map(Item::new).unwrap_or_else(|e| {
                    if field.code.is_err() && !matches!(step.op, Instruction::Call(_)) {
                        Item::fail(e)
                    } else {
                        Item::fail(format!("Failed to evaluate expression: {e}"))
                    }
                })
            });
        }
        let mut members = Instances::new(inputs.len(), t.iteration);
        let mut offsets = vec![0];
        for (row, item) in selected.iter_mut().enumerate() {
            if item.error.is_none() && !members.push(row, &item.value, false) {
                item.error = Some("Expected an array".into())
            }
            offsets.push(members.items.len());
        }
        let context = members.context(cx, inputs.len());
        let mut scopes: Vec<_> = members
            .items
            .into_iter()
            .map(|i| Item::scope(i.value, history[i.row].as_ref()))
            .collect();
        let mut items = match &step.op {
            _ if scopes.is_empty() => vec![],
            Instruction::Call(key) => {
                if looping {
                    use crate::compiled::diagnostics::Diagnostics;
                    Diagnostics::record("bound list", inputs.len(), 0);
                    let operation = if scopes.iter().all(|s| s.base().is_object()) {
                        "child loop items"
                    } else {
                        "whole child items"
                    };
                    Diagnostics::record(operation, scopes.len(), 0);
                }
                self.call(key.as_ref(), &scopes, &context, memo).await
            }
            _ => {
                let mut items = vec![Item::default(); scopes.len()];
                if looping
                    && matches!(&step.op,Instruction::Assign(a) if a.assembled)
                    && Self::shares_items(&scopes)
                {
                    for (i, (scope, item)) in scopes.iter_mut().zip(&mut items).enumerate() {
                        step.op.execute(
                            &mut Frame {
                                scopes: std::slice::from_mut(scope),
                                cx: &context.at(i),
                                trace,
                            },
                            Destination::Create(std::slice::from_mut(item)),
                        );
                    }
                } else {
                    step.op.execute(
                        &mut Frame {
                            scopes: &mut scopes,
                            cx: &context,
                            trace,
                        },
                        Destination::Create(&mut items),
                    );
                }
                items
            }
        };
        for (i, item) in selected.iter_mut().enumerate() {
            if item.error.is_some() {
                continue;
            }
            let range = offsets[i]..offsets[i + 1];
            let part = &mut items[range.clone()];
            if trace {
                item.facts = Facts::transform(step, &item.value, part, looping);
            }
            if let Some(failed) = part.iter_mut().find(|v| v.error.is_some()) {
                item.error = failed.error.take();
                continue;
            }
            if t.pass_through && self.program.history {
                if let Instruction::Assign(expr) = &step.op {
                    for result in part.iter_mut() {
                        for field in &expr.fields {
                            if field.history {
                                if let Some(v) = field.path.get(&result.value) {
                                    field.path.insert(&result.value, v.deep_clone());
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
                path.insert(&wrap, output);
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
            crate::compiled::diagnostics::Diagnostics::record("reused child", scopes.len(), 0);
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
        let outputs: Vec<_> = Box::pin(child.run(crate::compiled::View::Scopes(scopes), cx))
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
                    item.facts = Facts::Call(doc);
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
    fn shared(v: &Variable, seen: &mut ahash::HashSet<*const ()>) -> bool {
        match v {
            Variable::Object(o) => {
                !seen.insert(std::rc::Rc::as_ptr(o).cast())
                    || o.borrow()
                        .iter()
                        .any(|(_, child)| Self::shared(child, seen))
            }
            Variable::Array(a) => {
                !seen.insert(std::rc::Rc::as_ptr(a).cast())
                    || a.borrow().iter().any(|child| Self::shared(child, seen))
            }
            _ => false,
        }
    }
    fn shares_items(scopes: &[Scope]) -> bool {
        let mut seen = ahash::HashSet::default();
        scopes.iter().any(|s| Self::shared(s.base(), &mut seen))
    }
}
