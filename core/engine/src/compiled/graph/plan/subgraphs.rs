use crate::compiled::content::Content;
use crate::compiled::graph::batched::Failure;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::{CompiledGraph, Condition, Kind, Step};
use crate::compiled::host::NodeHandlerExtensions;
use crate::model::DecisionNodeKind;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Subgraphs {
    graphs: Vec<(Arc<str>, Arc<Content>)>,
    failed: Vec<(Arc<str>, Arc<Failure>)>,
    truncated: bool,
}

pub(crate) type Closure = Vec<(Arc<str>, Arc<Content>)>;

#[derive(Default)]
pub(super) struct Effects {
    pub history: bool,
    pub shared_writes: bool,
    pub item_context: bool,
}

impl Subgraphs {
    pub async fn resolve(graph: &CompiledGraph, extensions: &NodeHandlerExtensions) -> Subgraphs {
        let mut found = Subgraphs::default();
        // Breadth first ensures the first encounter has the largest
        // remaining budget even when the same key has multiple callers.
        let first = extensions.depth.saturating_add(1);
        let mut pending: std::collections::VecDeque<_> =
            Self::keys(graph).into_iter().map(|k| (k, first)).collect();
        let mut seen = ahash::HashSet::default();
        while let Some((key, depth)) = pending.pop_front() {
            if !seen.insert(key.clone()) {
                continue;
            }
            let content = match CompiledGraph::resolve_key(&key, extensions).await {
                Ok(content) => content,
                Err(failure) => {
                    found.failed.push((key, Arc::new(failure)));
                    continue;
                }
            };
            if let Ok(child) = Call::compiled(&content) {
                if depth < extensions.settings.max_depth {
                    pending.extend(Self::keys(child).into_iter().map(|k| (k, depth + 1)));
                } else {
                    // Load the last target so a load failure still wins
                    // over the depth fault. No descendants can be reached.
                    found.truncated |= Self::wanted(child);
                }
            }
            found.graphs.push((key, content));
        }
        found
    }

    pub fn wanted(graph: &CompiledGraph) -> bool {
        graph
            .steps
            .iter()
            .flatten()
            .any(|step| matches!(step.node.kind, DecisionNodeKind::DecisionNode { .. }))
    }

    fn keys(graph: &CompiledGraph) -> Vec<Arc<str>> {
        graph
            .steps
            .iter()
            .flatten()
            .filter_map(|step| match &step.node.kind {
                DecisionNodeKind::DecisionNode { content } => Some(content.key.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn get(&self, key: &str) -> Option<&Arc<Content>> {
        self.graphs
            .iter()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, content)| content)
    }

    fn failure(&self, key: &str) -> Option<Arc<Failure>> {
        self.failed
            .iter()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, err)| err.clone())
    }

    pub(super) fn bind(links: Option<&Self>, key: &str) -> Result<Arc<Content>, Arc<Failure>> {
        links.and_then(|s| s.get(key)).cloned().ok_or_else(|| {
            links.and_then(|s| s.failure(key)).unwrap_or_else(|| {
                // A diagnostic compilation has no loader.
                Arc::new(Failure::Loader(crate::loader::LoaderError::NotFound(
                    key.to_owned(),
                )))
            })
        })
    }

    pub(super) fn complete(&self) -> bool {
        !self.truncated && self.failed.is_empty()
    }

    // Cached functions retain only their descendants. Holding the enclosing
    // program here would create a strong cycle through the caller's cache.
    pub(super) fn scoped(self: &Arc<Self>, closure: &Closure) -> Arc<Self> {
        if self.graphs.len() == closure.len() {
            self.clone()
        } else {
            Arc::new(Self {
                graphs: closure.clone(),
                failed: self.failed.clone(),
                truncated: self.truncated,
            })
        }
    }

    pub fn closure(&self, graph: &CompiledGraph) -> Closure {
        let mut out: Closure = Vec::new();
        let mut pending = Self::keys(graph);
        while let Some(key) = pending.pop() {
            if out.iter().any(|(k, _)| *k == key) {
                continue;
            }
            let Some(content) = self.get(&key) else {
                continue;
            };
            if let Ok(child) = Call::compiled(content) {
                pending.extend(Self::keys(child));
            }
            out.push((key, content.clone()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    // The caller's history is nested under the child's input snapshot.
    // A statically bound field of a local snapshot only needs that child's
    // slots. Exposing the snapshot itself can expose the caller as well.
    fn outer_history(step: &Step) -> bool {
        if step.dynamic || step.root {
            return true;
        }
        if !step.nodes {
            return false;
        }
        let mut local = false;
        for site in &step.sites {
            let Some(path) = site.as_deref() else {
                return true;
            };
            if path == "$nodes" {
                return true;
            }
            let Some(path) = path.strip_prefix("$nodes.") else {
                continue;
            };
            let Some((name, field)) = path.split_once('.') else {
                return true;
            };
            if name.is_empty()
                || field
                    .split('.')
                    .any(|part| part.is_empty() || part == "$nodes")
            {
                return true;
            }
            local = true;
        }
        !local
    }

    // Only open objects whose descendants are actually addressed by
    // the callee. Preserve other objects as one shared field.
    pub(super) fn object_paths(graph: &CompiledGraph) -> Box<[Arc<str>]> {
        let mut objects: Vec<Arc<str>> = Vec::new();
        for step in graph.compiled_steps() {
            for path in step.sites.iter().flatten() {
                let path = match path.strip_prefix("$nodes.") {
                    Some(rest) => match rest.split_once('.') {
                        Some((_, suffix)) => suffix,
                        None => continue,
                    },
                    None => path.as_ref(),
                };
                for (at, _) in path.match_indices('.') {
                    let prefix = &path[..at];
                    if !prefix.is_empty() && !objects.iter().any(|p| p.as_ref() == prefix) {
                        objects.push(Arc::from(prefix));
                    }
                }
            }
        }
        objects.into_boxed_slice()
    }

    // The outermost map needs an item context only when some linked
    // instruction can observe a random stream or enter an opaque host.
    // Walk each target in the closure once, including recursive references.
    pub(super) fn effects(&self, graph: &CompiledGraph) -> Effects {
        use zen_expression::lane::SourceInfo;

        let mut effects = Effects::default();
        let mut scan = |g: &CompiledGraph| {
            effects.shared_writes |= g.plan().shared_writes;
            for step in g.compiled_steps() {
                if let Kind::Decision(content) = &step.kind {
                    let unresolved = self
                        .get(&content.key)
                        .and_then(|c| Call::compiled(c).ok())
                        .is_none();
                    effects.history |= unresolved;
                    effects.item_context |= unresolved;
                    if let Some(field) = content.transform_attributes.input_field.as_deref() {
                        if !super::Builder::plain(field) {
                            effects.history |= SourceInfo::reads(field, false).nodes;
                            effects.item_context |=
                                step.decision_selector().is_some_and(|p| p.program().draws);
                        }
                    }
                    continue;
                }
                effects.history |= Self::outer_history(step);
                effects.item_context |= match &step.kind {
                    Kind::Node { body, transform } => {
                        CompiledGraph::draws(body)
                            || transform
                                .input_field
                                .as_ref()
                                .is_some_and(|(p, _)| p.program().draws)
                    }
                    Kind::Switch { conditions, .. } => conditions
                        .iter()
                        .any(|(_, c)| matches!(c, Condition::Program(p) if p.program().draws)),
                    Kind::Host(_) => true,
                    _ => false,
                };
            }
        };
        scan(graph);
        for (_, content) in self.closure(graph) {
            if let Ok(g) = Call::compiled(&content) {
                scan(g);
            }
        }
        effects
    }

    pub fn independent(graph: &CompiledGraph, linked: Option<&Self>) -> bool {
        let pure = |g: &CompiledGraph| {
            !g.plan().shared_writes
                && g.compiled_steps().all(|step| match &step.kind {
                    Kind::Decision(d) => linked.is_some_and(|subs| subs.get(&d.key).is_some()),
                    Kind::Host(_) => false,
                    _ => true,
                })
        };
        pure(graph)
            && linked.is_none_or(|subs| {
                subs.graphs
                    .iter()
                    .all(|(_, content)| Call::compiled(content).is_ok_and(pure))
            })
    }

    pub fn same(a: &Closure, b: &Closure) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|((ka, ca), (kb, cb))| ka == kb && Arc::ptr_eq(ca, cb))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Layout, SegPlan, Shape};
    use super::*;
    use crate::compiled::vm::{Exit, Inst};
    use crate::model::GraphContent;
    use serde_json::{json, Value};

    fn graph(kind: &str, content: Value) -> Arc<Content> {
        let graph: GraphContent = serde_json::from_value(json!({
            "nodes": [
                {"id":"i", "name":"input", "type":"inputNode"},
                {"id":"op", "name":"op", "type":kind, "content":content},
                {"id":"o", "name":"output", "type":"outputNode"}
            ],
            "edges":[
                {"id":"a", "type":"edge", "sourceId":"i", "targetId":"op"},
                {"id":"b", "type":"edge", "sourceId":"op", "targetId":"o"}
            ]
        }))
        .unwrap();
        let mut content = Content::of(&graph);
        content.prepare();
        Arc::new(content)
    }

    fn expression(source: &str) -> Arc<Content> {
        graph(
            "expressionNode",
            json!({
                "expressions": [{"id":"field", "key":"v", "value":source}]
            }),
        )
    }

    fn compiled(content: &Content, graphs: Subgraphs, input: &str, shape: Shape) -> Arc<SegPlan> {
        let graph = Call::compiled(content).unwrap();
        let layout = Layout {
            clean: false,
            columns: vec![(input.into(), shape)],
            order: vec![],
        };
        let (_, body) = graph
            .plan()
            .nested(graph, layout, &Arc::new(graphs), Arc::from([]));
        body.as_ref().as_ref().unwrap().clone()
    }

    #[test]
    fn only_escaping_snapshots_require_the_invoker_history() {
        for (source, expected) in [
            ("$nodes.input.o.k", false),
            ("$nodes.input", true),
            ("$nodes.input.$nodes.outer.x", true),
            ("keys($nodes)", true),
        ] {
            let child = expression(source);
            let graph = Call::compiled(&child).unwrap();
            assert_eq!(
                Subgraphs::default().effects(graph).history,
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn traced_entry_preserves_calls_and_the_vector_entry_splices_nested_returns() {
        let leaf = expression("x * 3");
        let body = graph("decisionNode", json!({"key":"leaf"}));
        let parent = graph("decisionNode", json!({"key":"body"}));
        let linked = Subgraphs {
            graphs: vec![("leaf".into(), leaf), ("body".into(), body)],
            ..Default::default()
        };
        let root = compiled(&parent, linked, "x", Shape::Num);
        assert_eq!(root.plain.instructions(), &[Inst::Call(0)]);
        assert!(root.pool.call[0].inherited);
        assert!(root.pool.call[0].root.pool.call[0].inherited);
        assert_eq!(
            root.pool.call[0].root.plain.instructions(),
            &[Inst::Call(0)]
        );
        let (fused, depth) = root.optimized.as_ref().unwrap();
        assert_eq!(*depth, 2);
        assert_eq!(fused.instructions(), &[Inst::Fused(0)]);
        assert_eq!(fused.exit(), Exit::Return);
    }

    #[test]
    fn only_forwarded_input_lists_can_inherit_normalization() {
        for (selector, inherited) in [
            ("items", true),
            ("items ?? []", true),
            ("map(items ?? [], {x: #.v})", false),
        ] {
            let parent = graph(
                "decisionNode",
                json!({"key":"leaf", "executionMode":"loop", "inputField":selector, "outputPath":"out"}),
            );
            let linked = Subgraphs {
                graphs: vec![("leaf".into(), expression("x + 1"))],
                ..Default::default()
            };
            let root = compiled(&parent, linked, "items", Shape::Dyn);
            let call = &root.pool.map_call[0];
            assert_eq!(call.inherited, inherited, "{selector}");
            assert_eq!(call.empty_default, selector == "items ?? []");
        }
    }

    #[test]
    fn whole_item_nullish_selectors_bind_as_map_calls_and_keep_transitive_draws() {
        let top = graph(
            "decisionNode",
            json!({
                "key":"sub", "executionMode":"loop", "inputField":"items ?? []", "outputPath":"out"
            }),
        );
        let sub = graph(
            "decisionNode",
            json!({
                "key":"leaf", "executionMode":"loop", "inputField":"xs ?? []", "outputPath":"out"
            }),
        );
        for (source, streams) in [("x + 1", false), ("rand(100)", true)] {
            let linked = Subgraphs {
                graphs: vec![
                    ("leaf".into(), expression(source)),
                    ("sub".into(), sub.clone()),
                ],
                ..Default::default()
            };
            let root = compiled(&top, linked, "", Shape::Dyn);
            // A dynamic whole item can be a scalar. Normalize it on
            // the incoming edge without first packing a row column.
            assert_eq!(
                root.plain.instructions(),
                &[Inst::Join(0), Inst::Compute(0), Inst::MapCall(0)]
            );
            assert!(root.pool.compute[0].scope.as_ref().unwrap().nodes.is_none());
            assert_eq!(root.pool.map_call[0].item_context, streams);
        }
    }

    #[test]
    fn dynamic_selectors_preserve_the_callee_without_a_host_instruction() {
        let parent = graph(
            "decisionNode",
            json!({
                "key":"leaf", "inputField":"{x: x + 1}"
            }),
        );
        for available in [false, true] {
            let mut linked = Subgraphs::default();
            if available {
                linked.graphs.push(("leaf".into(), expression("x * 3")));
            }
            let root = compiled(&parent, linked, "x", Shape::Num);
            assert!(root.plain.instructions().contains(&Inst::Invoke(0)));
            assert!(root.pool.host.is_empty());
            assert_eq!(root.pool.invoke[0].callee.is_ok(), available);
        }
    }

    #[test]
    fn selector_effects_belong_to_the_caller_even_without_a_target() {
        for (selector, writes) in [
            ("base.rate == 2", false),
            ("v = base; v", false),
            ("v = base; v.rate = 2; v", true),
        ] {
            let caller = graph(
                "decisionNode",
                json!({"key":"missing","inputField":selector}),
            );
            let outer = graph("decisionNode", json!({"key":"caller"}));
            let linked = Subgraphs {
                graphs: vec![("caller".into(), caller.clone())],
                ..Default::default()
            };
            let local = Call::compiled(&caller).unwrap();
            assert_eq!(local.plan().shared_writes, writes, "{selector}");
            let inherited = linked.effects(Call::compiled(&outer).unwrap());
            assert_eq!(inherited.shared_writes, writes, "{selector}");
            let root = compiled(&outer, linked, "base", Shape::Dyn);
            assert_eq!(root.nested.shared_writes, writes, "{selector}");
            assert_eq!(
                root.plain
                    .instructions()
                    .iter()
                    .any(|op| matches!(op, Inst::Detach(_))),
                writes
            );
        }
    }

    #[tokio::test]
    async fn decision_selector_writes_stay_inside_their_column_row() {
        use crate::compiled::vm::tests::{chain, expression, instructions, record};
        use crate::{loader::MemoryLoader, model::DecisionContent, Decision, EvaluationOptions};
        use zen_expression::{
            lane::{Column, Columns, Values},
            Variable,
        };

        // All rows and both runs borrow the very same object. A different
        // amount in each row detects interference between successful calls.
        let shared = Variable::from(json!({"rate":-1}));
        let amounts: Vec<i64> = (1..=65).collect();
        let bases = vec![shared.clone(); amounts.len()];
        let input = Columns::new(amounts.len())
            .column("base", Column::new(Values::Any(&bases)))
            .column("amount", Column::new(Values::I64(&amounts)));
        for available in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            if available {
                loader.add(
                    "read",
                    DecisionContent::Graph(chain(vec![expression("read", "rate")])),
                );
            }
            let call = json!({"type":"decisionNode","id":"call","name":"call","content":{
                "key":"read","inputField":"v = base; v.rate = amount; v",
                "passThrough":true,"outputPath":"after"
            }});
            let decision = Decision::from(chain(vec![call]))
                .with_loader(loader)
                .compiled_engine();
            for trace in [false, true] {
                record();
                let out = decision
                    .evaluate_columns(
                        &input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                let ops = instructions();
                assert!(
                    ops.iter().any(|op| matches!(op, Inst::Detach(_))),
                    "{ops:?}"
                );
                assert_eq!(shared.to_value(), json!({"rate":-1}));
                for (row, amount) in amounts.iter().enumerate() {
                    assert_eq!(out.errors[row].is_none(), available, "row {row}");
                    if available {
                        assert_eq!(
                            out.row(row).to_value(),
                            json!({
                                "base":{"rate":amount}, "amount":amount, "after":{"x":amount}
                            })
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_nested_selector_updates_the_outer_loop_alias_only_in_its_private_row() {
        use crate::compiled::vm::tests::{chain, expression};
        use crate::{loader::MemoryLoader, model::DecisionContent, Decision, EvaluationOptions};
        use zen_expression::{
            lane::{Column, Columns, Values},
            Variable,
        };

        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "read",
            DecisionContent::Graph(chain(vec![expression("read", "rate")])),
        );
        let selector = json!({"type":"decisionNode","id":"set","name":"set","content":{
            "key":"read","inputField":"v = base; v.rate = v.rate + 1; v"
        }});
        loader.add("update", DecisionContent::Graph(chain(vec![selector])));
        let map = json!({"type":"decisionNode","id":"map","name":"map","content":{
            "key":"update","inputField":"items","executionMode":"loop",
            "passThrough":true,"outputPath":"out"
        }});
        let decision = Decision::from(chain(vec![map]))
            .with_loader(loader)
            .compiled_engine();
        let shared = Variable::from(json!([{"base":{"rate":7}}]));
        let lists = vec![shared.clone(); 3];
        let input = Columns::new(lists.len()).column("items", Column::new(Values::Any(&lists)));
        for trace in [false, true] {
            let out = decision
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert_eq!(shared.to_value(), json!([{"base":{"rate":7}}]));
            for row in 0..lists.len() {
                assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
                assert_eq!(
                    out.row(row).to_value(),
                    json!({
                        "items":[{"base":{"rate":8}}],
                        "out":[{"base":{"rate":8},"x":8}]
                    })
                );
            }
        }
    }

    #[test]
    fn a_table_lowers_to_a_lookup() {
        let table = graph(
            "decisionTableNode",
            json!({
                "hitPolicy":"first",
                "inputs":[{"id":"i","field":"x"}], "outputs":[{"id":"o","field":"rate"}],
                "rules":[{"_id":"r1", "i":"> 3", "o":"10"}, {"_id":"r2","i":"","o":"0"}]
            }),
        );
        let root = compiled(&table, Subgraphs::default(), "x", Shape::Num);
        assert!(root.plain.instructions().contains(&Inst::Lookup(0)));
        assert!(root.pool.host.is_empty());
        assert_eq!(root.plain.exit(), Exit::Return);
    }
}
