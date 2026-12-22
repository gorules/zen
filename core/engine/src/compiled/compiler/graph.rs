use super::*;
use crate::nodes::{custom::DynamicCustomNode, http_handler::DynamicHttpHandler};
use crate::Decision;

impl Program {
    pub(crate) async fn graph(
        model: Arc<GraphContent>,
        loader: DynamicLoader,
        custom_node: DynamicCustomNode,
        http_handler: DynamicHttpHandler,
        steps: bool,
    ) -> Result<Self, Failure> {
        Self::link_graph(model, loader, custom_node, http_handler, steps, None).await
    }

    pub(in crate::compiled) async fn link_graph(
        model: Arc<GraphContent>,
        loader: DynamicLoader,
        custom_node: DynamicCustomNode,
        http_handler: DynamicHttpHandler,
        steps: bool,
        parent: Option<Name>,
    ) -> Result<Self, Failure> {
        let mut stack: Vec<_> = parent.into_iter().collect();
        let mut linker = Compiler {
            shared_state: !stack.is_empty(),
            steps,
            ..Default::default()
        };
        let recorder = Arc::new(cache::Recorder::new(loader.clone()));
        let source: DynamicLoader = recorder.clone();
        let mut graph = linker.graph(model, &source, Slot::ROOT, &mut stack).await?;
        // A stateful module in the same request could have changed a
        // prototype, even in an earlier invocation of a linked function.
        linker.specialize(&mut graph);
        let modules = linker.scripts.values().filter(|s| s.code.is_some()).count();
        let stripped_functions = (!linker.scripts.is_empty()).then(|| {
            Arc::new(
                linker
                    .scripts
                    .into_iter()
                    .map(|(k, v)| (k, v.source))
                    .collect(),
            )
        });
        let host = Some(Host {
            loader,
            custom_node,
            http_handler,
            validators: linker.validators,
            stripped_functions,
        });
        Ok(Self {
            runtime: RuntimeOptions::default(),
            code: linker.code,
            sites: linker.sites,
            modules,
            slots: linker.slots,
            body: Body::Graph(graph),
            isolate: linker.isolate,
            host,
            links: recorder.links(),
        })
    }
}

impl Compiler {
    // Resolve ties in edge insertion order, visiting unresolved predecessors
    // before the node that needs them. The route bitmap is per invocation.
    fn topology(model: &GraphContent) -> (Vec<usize>, Vec<(usize, usize)>) {
        let mut joins = Vec::new();
        use DecisionNodeKind::InputNode;
        let ids: HashMap<_, _> = model
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (&n.id, i))
            .collect();
        let mut inbound = vec![vec![]; model.nodes.len()];
        let mut outbound = inbound.clone();
        for e in &model.edges {
            let (a, b) = (ids[&e.source_id], ids[&e.target_id]);
            inbound[b].push(a);
            outbound[a].push(b);
        }
        let mut stack: Vec<_> = model
            .nodes
            .iter()
            .position(|n| matches!(n.kind, InputNode { .. }))
            .into_iter()
            .collect();
        let mut seen = vec![false; model.nodes.len()];
        let mut deferred = seen.clone();
        let mut order = Vec::new();
        while let Some(i) = stack.pop() {
            if seen[i] {
                continue;
            }
            // Reconverging switch arms may still be in the work list. Let
            // the last arm reach its join instead of pulling an inactive
            // sibling ahead of the other successors of the switch.
            if !deferred[i]
                && inbound[i].len() > 1
                && !matches!(model.nodes[i].kind, DecisionNodeKind::OutputNode { .. })
                && inbound[i].iter().any(|&p| {
                    !seen[p]
                        && stack.contains(&p)
                        && inbound[p].iter().any(|&s| {
                            matches!(model.nodes[s].kind, DecisionNodeKind::SwitchNode { .. })
                                && inbound[i]
                                    .iter()
                                    .any(|&q| seen[q] && inbound[q].contains(&s))
                        })
                })
            {
                // A later dependency demand must make progress even if the
                // originally queued sibling sits below the blocked join.
                if let Some(&prior) = order.last() {
                    joins.push((prior, i))
                }
                deferred[i] = true;
                continue;
            }
            if inbound[i].iter().any(|&j| !seen[j]) {
                stack.push(i);
                stack.extend(inbound[i].iter().rev().filter(|&&j| !seen[j]));
                continue;
            }
            seen[i] = true;
            order.push(i);
            stack.extend(outbound[i].iter().rev());
        }
        (order, joins)
    }

    async fn graph(
        &mut self,
        mut model: Arc<GraphContent>,
        loader: &DynamicLoader,
        root: Slot,
        stack: &mut Vec<Name>,
    ) -> Result<Graph, Failure> {
        use DecisionNodeKind::*;
        Decision::from(model.clone()).validate()?;
        let schema_error = if model.nodes.iter().any(|n| {
            matches!(&n.kind,InputNode{content} if content.schema.is_some())
                || matches!(&n.kind,OutputNode{content} if content.schema.is_some())
        }) {
            Arc::make_mut(&mut model)
                .resolve_schemas(loader)
                .await
                .err()
        } else {
            None
        };
        let history = self.slots.scope();
        let mut names = HashMap::default();
        let enabled = cache::Links::history_enabled();
        let mut nodes: Vec<Node> = Vec::new();
        let mut ids = HashMap::default();
        let mut terminals = Vec::new();
        let mut straight = true;
        let shared_input = self.aliased;
        let mut aliased: Vec<bool> = Vec::new();
        let (order, joins) = Self::topology(&model);
        // In a split graph a name can be linked only when its definition
        // is unambiguous and runs on every path to the consumer.
        let mut occurrences = HashMap::default();
        for n in &model.nodes {
            *occurrences.entry(n.name.clone()).or_insert(0usize) += 1;
        }
        for &i in &order {
            let prior_effects = self.effects;
            let prior_local = self.local_effects;
            let mut node = model.nodes[i].clone();
            let mut salt = 0;
            if let Some((schema, s)) = model
                .resolved_schemas
                .as_ref()
                .and_then(|m| m.get(&node.id))
            {
                salt = *s;
                match &mut Arc::make_mut(&mut node).kind {
                    InputNode { content } => content.schema = Some(schema.clone()),
                    OutputNode { content } => content.schema = Some(schema.clone()),
                    _ => {}
                }
            }
            let id = NodeId(nodes.len());
            let mut edges = Vec::new();
            for e in model.edges.iter().rev().filter(|e| e.target_id == node.id) {
                let from: NodeId = ids[&e.source_id];
                let branch = match &nodes[from.0].model.kind {
                    SwitchNode { content } => Some(
                        content
                            .statements
                            .iter()
                            .position(|s| Some(&s.id) == e.source_handle.as_ref())
                            .unwrap_or(usize::MAX),
                    ),
                    _ => None,
                };
                edges.push(Edge {
                    from,
                    branch,
                    branches: vec![],
                });
            }
            // First-hit arms routed to a common successor are one edge.
            if edges.len() > 1 && edges.iter().all(|e| e.from == edges[0].from) {
                if let Op::Switch(s) = &nodes[edges[0].from.0].op {
                    if s.mode == Mode::Route {
                        let mut mask = vec![false; s.cases.len()];
                        for e in &edges {
                            if let Some(bit) = e.branch.and_then(|i| mask.get_mut(i)) {
                                *bit = true
                            }
                        }
                        edges.truncate(1);
                        edges[0].branches = mask;
                    }
                }
            }
            let input = match edges.as_slice() {
                [] if matches!(node.kind, InputNode { .. }) => root,
                [] => self.slots.scope(),
                [edge] => nodes[edge.from.0].output,
                _ => self.slots.scope(),
            };
            straight &= (nodes.is_empty()
                || edges.len() == 1 && edges[0].from.0 + 1 == nodes.len())
                && !matches!(node.kind, SwitchNode { .. });
            let attrs = match &node.kind {
                ExpressionNode { content } => content.transform_attributes.clone(),
                DecisionTableNode { content } => content.transform_attributes.clone(),
                DecisionNode { content } => content.transform_attributes.clone(),
                _ => Default::default(),
            };
            let overlapping = matches!(&node.kind, ExpressionNode { content } if {
                let mut keys: Vec<&str> = Vec::new();
                content
                    .expressions
                    .iter()
                    .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                    .any(|e| {
                        let overlaps = keys.iter().any(|k| {
                            e.key.strip_prefix(k).is_some_and(|rest| rest.starts_with('.'))
                        });
                        keys.push(&e.key);
                        overlaps
                    })
            });
            // Only arrays and records pass intact between nodes. Keep the original
            // slot for history and trace, even when the incoming value is scalar.
            let incoming = match edges.as_slice() {
                [edge] => {
                    let source = &nodes[edge.from.0];
                    let nullable = source.output == source.value
                        && matches!(&source.op, Op::Switch(s) if s.mode == Mode::First);
                    (nullable
                        || overlapping
                        || matches!(
                            source.model.kind,
                            InputNode { .. } | FunctionNode { .. } | CustomNode { .. }
                        ))
                    .then_some(input)
                }
                _ => None,
            };
            let input = if incoming.is_some() {
                self.slots.scope()
            } else {
                input
            };
            if enabled && !straight {
                names.clear();
                let mut incoming = edges.as_slice();
                while let [edge] = incoming {
                    let source = &nodes[edge.from.0];
                    if occurrences[&source.model.name] == 1 {
                        names.insert(source.model.name.clone(), source.output);
                    }
                    incoming = &source.edges;
                }
                if let Some(first) = nodes.first().filter(|n| {
                    matches!(n.model.kind, InputNode { .. }) && occurrences[&n.model.name] == 1
                }) {
                    names.insert(first.model.name.clone(), first.output);
                }
            }
            let mut scope = Scope {
                nodes: enabled.then_some(Published {
                    slot: history,
                    names: &names,
                    nested_input: nodes
                        .first()
                        .filter(|_| !stack.is_empty())
                        .map(|n| n.output),
                    items: false,
                }),
                ..Scope::new(input)
            };
            let select = attrs
                .input_field
                .as_ref()
                .map(|s| self.expression(scope, s));
            let arg = match &select {
                Some(e) => e.projection().unwrap_or_else(|| self.slots.scope()),
                None => input,
            };
            let each = matches!(attrs.execution_mode, TransformExecutionMode::Loop)
                .then(|| self.slots.scope());
            let each = each.map(|s| {
                nodes
                    .iter()
                    .find(|prev| prev.list == Some(arg))
                    .map_or(s, |prev| prev.item_result())
            });
            if let Some(nodes) = scope.nodes.as_mut() {
                nodes.items = each.is_some()
            }
            scope.input = each.unwrap_or(arg);
            let mut value = self.slots.scope();
            let received = match edges.as_slice() {
                [] => shared_input,
                edges => edges.iter().any(|e| aliased[e.from.0]),
            };
            let mut script = None;
            let mut bytecode = None;
            let schema_salt = salt ^ (history.index() as u64).rotate_left(32);
            let schema = match &node.kind {
                InputNode { content } => content.schema.as_deref(),
                OutputNode { content } => content.schema.as_deref(),
                _ => None,
            };
            let mut schema_error = schema_error.clone();
            let validation = schema
                .filter(|_| schema_error.is_none())
                .and_then(|schema| {
                    let key = crate::nodes::validator_cache::ValidatorCache::key(
                        &node.id,
                        &node.name,
                        schema_salt,
                    );
                    if let Err(err) = self.validators.get_or_insert(key, schema) {
                        schema_error = Some(err.to_string());
                        return None;
                    }
                    Validation::link(schema, &mut self.slots, input)
                });
            let mut op = match &node.kind {
                InputNode { content } if content.schema.is_none() => {
                    value = input;
                    Op::Bind
                }
                OutputNode { content } if content.schema.is_none() => {
                    value = input;
                    Op::Bind
                }
                OutputNode { .. } if validation.is_some() => {
                    value = input;
                    Op::Host
                }
                SwitchNode { content } => {
                    value = input;
                    let cases = content
                        .statements
                        .iter()
                        .map(|s| Case {
                            duplicates: 0,
                            shares: None,
                            keyed: false,
                            tests: vec![(!s.condition.is_empty())
                                .then(|| self.expression(scope, &s.condition))],
                            values: vec![],
                            needs: vec![],
                        })
                        .collect();
                    let mode = match content.hit_policy {
                        SwitchStatementHitPolicy::First => Mode::Route,
                        _ => Mode::Routes,
                    };
                    Op::Switch(Switch {
                        mode,
                        reference: None,
                        predicates: 0,
                        cases,
                        inputs: vec![],
                        outputs: vec![],
                        dispatch: None,
                    })
                }
                ExpressionNode { content } => {
                    scope.dollar = None;
                    let mut assignments: Vec<Assignment> = Vec::new();
                    for e in content
                        .expressions
                        .iter()
                        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                    {
                        assignments.push(self.assignment(scope, value, &e.key, &e.value));
                        scope.dollar = Some(value);
                    }
                    Op::Assign(assignments)
                }
                DecisionTableNode { content } => {
                    let mode = if content.hit_policy == DecisionTableHitPolicy::Collect {
                        Mode::Collect
                    } else {
                        Mode::First
                    };
                    let outputs = content
                        .outputs
                        .iter()
                        .filter_map(|field| {
                            let (path, collect) = field.write_path();
                            (!path.is_empty()).then(|| Field {
                                id: field.id.clone(),
                                target: self.target(value, &path.into()),
                                collect: collect && mode == Mode::First,
                            })
                        })
                        .collect();
                    Op::Switch(self.table(scope, mode, &content.inputs, outputs, &content.rules))
                }
                DecisionNode { content } => {
                    let key = &content.key;
                    let child = if stack.contains(key) || stack.len() >= 32 {
                        None
                    } else {
                        loader.load_sync(key)
                    };
                    self.aliased =
                        received || select.as_ref().is_some_and(|e| e.projection().is_none());
                    let callee = match child {
                        None | Some(Err(_)) => {
                            self.effects += 1;
                            self.isolate |= self.aliased;
                            self.shared_state = true;
                            Child::Dynamic(key.clone())
                        }
                        Some(Ok(child)) => match child.as_ref() {
                            DecisionContent::Policy(_) => Child::Invalid(format!(
                                "sub-decision '{key}' is a policy, expected graph"
                            )),
                            DecisionContent::Graph(child) => {
                                stack.push(key.clone());
                                let linked =
                                    Box::pin(self.graph(child.clone(), loader, scope.input, stack))
                                        .await;
                                stack.pop();
                                match linked {
                                    Ok(g) => {
                                        value = g.result;
                                        Child::Linked(Box::new(g))
                                    }
                                    Err(e) => Child::Invalid(e.to_string()),
                                }
                            }
                        },
                    };
                    Op::Call(callee)
                }
                _ => {
                    if let FunctionNode {
                        content: FunctionNodeContent::Version2(content),
                    } = &node.kind
                    {
                        let compiled = self.script(&node.id, &content.source);
                        script = compiled.handler.clone();
                        bytecode = compiled.code.clone();
                        self.shared_state |= script.is_none();
                        self.isolate |=
                            received && script.as_ref().is_none_or(|s| s.fields.len() > 1);
                    }
                    if matches!(node.kind, FunctionNode { .. } | CustomNode { .. }) {
                        self.effects += 1;
                    }
                    Op::Host
                }
            };
            self.optimize(&mut op);
            let fresh = |e: &Expr| self.code[e.id.0].as_ref().map_or(true, |p| p.facts.fresh);
            aliased.push(
                received
                    || match &op {
                        Op::Assign(list) => !list.iter().all(|a| fresh(&a.source)),
                        Op::Switch(s) => !s
                            .cases
                            .iter()
                            .flat_map(|c| c.values.iter().flatten())
                            .all(fresh),
                        Op::Call(Child::Linked(_)) => attrs.pass_through || self.aliased,
                        Op::Call(_) => true,
                        _ => false,
                    },
            );
            if let Op::Switch(s) = &op {
                if s.mode == Mode::Collect {
                    self.slots
                        .collection(value, s.outputs.iter().map(|f| f.target.path.as_ref()));
                }
            }
            let output = if attrs.pass_through || attrs.output_path.is_some() || each.is_some() {
                self.slots.scope()
            } else {
                value
            };
            if !model.edges.iter().any(|e| e.source_id == node.id) {
                terminals.push((i, id));
            }
            let list = each
                .filter(|_| {
                    !attrs.pass_through
                        || attrs.output_path.is_none()
                        || attrs
                            .output_path
                            .as_ref()
                            .is_some_and(|p| !p.is_empty() && !p.contains('.'))
                })
                .map(|_| {
                    attrs
                        .output_path
                        .as_ref()
                        .map_or(output, |p| self.path(output, p))
                });
            let wrap = if each.is_none() && !attrs.pass_through {
                attrs
                    .output_path
                    .as_ref()
                    .filter(|p| !p.is_empty())
                    .map(|p| self.path(output, p))
            } else {
                None
            };
            let mut patches = vec![];
            if attrs.pass_through && !overlapping {
                let outputs: Vec<_> = self
                    .slots
                    .children(value)
                    .iter()
                    .filter_map(|&src| {
                        let Step::Field(k) = &self.slots[src].step else {
                            return None;
                        };
                        Some((k.clone(), src))
                    })
                    .collect();
                let mut field = |key: &str, src: Slot| {
                    let patch = (
                        self.slots.field(output, key),
                        self.slots.field(each.unwrap_or(input), key),
                        src,
                    );
                    if !patches.contains(&patch) {
                        patches.push(patch)
                    }
                };
                if let Some(key) = attrs.output_path.as_deref().filter(|_| each.is_none()) {
                    if !key.is_empty() && !key.contains('.') {
                        field(key, value)
                    }
                } else if matches!(&op, Op::Assign(_))
                    || matches!(&op,Op::Switch(s) if s.mode==Mode::First)
                {
                    for (key, src) in outputs {
                        field(&key, src)
                    }
                }
            }
            let join_base = edges.first().map(|e| nodes[e.from.0].input).filter(|base| {
                edges.len() > 1
                    && edges.iter().all(|e| {
                        let prior = &nodes[e.from.0];
                        prior.input == *base && prior.each.is_none() && !prior.patches.is_empty()
                    })
            });
            let mut join: Vec<JoinField> = vec![];
            if edges.len() > 1 {
                for (k, edge) in edges.iter().enumerate() {
                    let prev = &nodes[edge.from.0];
                    if join_base.is_none()
                        && prev.output != prev.value
                        && prev.wrap.is_none()
                        && (prev.list.is_none()
                            || prev.attrs.pass_through
                            || prev.attrs.output_path.as_deref().is_none_or(str::is_empty))
                    {
                        join.clear();
                        break;
                    }
                    // A wrapper publishes exactly one root field, regardless
                    // of whether its producer is a call, a loop or a table.
                    let mut fields = Vec::new();
                    if let Some(path) = prev.attrs.output_path.as_deref().filter(|p| !p.is_empty())
                    {
                        fields.push(path);
                    } else if let Op::Assign(a) = &prev.op {
                        fields.extend(a.iter().map(|a| a.target.path.as_ref()));
                    } else {
                        join.clear();
                        break;
                    }
                    for path in fields {
                        let key = path.split('.').next().expect("field");
                        let target = self.slots.field(input, key);
                        let source = (k, self.slots.field(prev.output, key));
                        if let Some(f) = join.iter_mut().find(|f| f.target == target) {
                            if !f.sources.contains(&source) {
                                f.sources.push(source)
                            }
                        } else {
                            join.push(JoinField {
                                prior: join_base.map(|base| self.slots.field(base, key)),
                                target,
                                sources: vec![source],
                            })
                        }
                    }
                }
            }
            if enabled && straight {
                names.insert(node.name.clone(), output);
            }
            ids.insert(node.id.clone(), id);
            let retain = matches!(node.kind, InputNode { .. })
                && model.edges.len() >= model.nodes.len()
                || model
                    .edges
                    .iter()
                    .filter(|e| e.source_id == node.id)
                    .nth(1)
                    .is_some();
            let effects = self.effects - prior_effects;
            let span = match &op {
                Op::Assign(a) if effects > 1 => Span::plan(a.iter().map(|a| {
                    (
                        usize::from(
                            self.code[a.source.id.0]
                                .as_ref()
                                .is_ok_and(lane::Program::draws),
                        ),
                        false,
                    )
                })),
                _ => Span::default(),
            };
            nodes.push(Node {
                fanout: vec![],
                connected: match &node.kind {
                    SwitchNode { content }
                        if model.edges.iter().any(|e| e.source_id == node.id) =>
                    {
                        content
                            .statements
                            .iter()
                            .map(|s| {
                                model.edges.iter().any(|e| {
                                    e.source_id == node.id
                                        && e.source_handle.as_ref() == Some(&s.id)
                                })
                            })
                            .collect()
                    }
                    _ => vec![],
                },
                script,
                bytecode,
                span,
                effects,
                ordered_items: effects != 0 || self.local_effects != prior_local || overlapping,
                retain,
                model: Arc::new(node.into()),
                edges,
                incoming,
                input,
                select,
                arg,
                each,
                attrs,
                op,
                value,
                output,
                needs_history: enabled,
                list,
                join,
                join_base,
                wrap,
                patches,
                validation,
                schema_salt,
                schema_error,
                overlapping,
            });
        }
        self.aliased = terminals.iter().any(|(_, id)| aliased[id.0]);
        terminals.sort_by_key(|(i, _)| *i);
        let terminals: Vec<_> = terminals.into_iter().map(|(_, id)| id).collect();
        straight &= terminals.len() == 1
            && !nodes
                .iter()
                .rev()
                .skip(1)
                .any(|n| matches!(n.model.kind, OutputNode { .. }));
        let result = if straight
            || terminals.len() == 1
                && matches!(nodes[terminals[0].0].model.kind, OutputNode { .. })
                && (nodes[terminals[0].0].edges.len() > 1
                    || matches!(nodes[terminals[0].0].edges.as_slice(),[e] if matches!(nodes[e.from.0].op,Op::Assign(_)) && !nodes[e.from.0].patches.is_empty()))
        {
            nodes[terminals[0].0].output
        } else {
            self.slots.scope()
        };
        let mut visits = Vec::new();
        // With two live arms the first one demands the second before
        // continuing. With only the second live, its intervening siblings
        // run first. Keep the two selections disjoint at execution.
        for (index, &source) in order.iter().enumerate() {
            let node = NodeId(index);
            visits.push(Visit { node, after: None });
            for &(_, join) in joins.iter().filter(|(prior, _)| *prior == source) {
                let target = ids[&model.nodes[join].id];
                let inbound = &nodes[target.0].edges;
                if inbound.len() != 2 || !inbound.iter().any(|e| e.from == node) {
                    continue;
                }
                let Some(other) = inbound.iter().map(|e| e.from).find(|id| id.0 > index + 1) else {
                    continue;
                };
                if nodes[other.0].edges.iter().any(|e| e.from.0 > index)
                    || [other, target].iter().any(|id| {
                        matches!(
                            nodes[id.0].model.kind,
                            SwitchNode { .. } | OutputNode { .. }
                        )
                    })
                {
                    continue;
                }
                visits.extend([other, target].map(|id| Visit {
                    node: id,
                    after: Some(node),
                }))
            }
        }
        Ok(Graph {
            span: Span::default(),
            visits,
            nodes,
            terminals,
            result,
            straight,
            history: false,
        })
    }

    fn specialize(&mut self, g: &mut Graph) -> usize {
        let mut removed = 0;
        for n in &mut g.nodes {
            let effects = n.effects;
            if self.shared_state {
                n.script = None
            }
            if let Some(script) = &mut n.script {
                script.inputs = script
                    .fields
                    .iter()
                    .map(|k| self.slots.field(n.arg, k))
                    .collect();
                n.effects -= 1;
            }
            if let Op::Call(Child::Linked(child)) = &mut n.op {
                n.effects -= self.specialize(child);
                if n.effects == 0 && effects > 0 && !child.nodes.iter().any(|v| v.ordered_items) {
                    n.ordered_items = false
                }
            } else if n.script.is_some() {
                n.ordered_items = false
            }
            let scoped = |e: &Expr| e.records.is_some();
            n.needs_history &= n.select.as_ref().is_some_and(scoped)
                || match &n.op {
                    Op::Assign(a) => a.iter().any(|a| scoped(&a.source)),
                    Op::Switch(s) => {
                        s.inputs.iter().flat_map(|f| &f.source).any(scoped)
                            || s.cases
                                .iter()
                                .any(|c| c.tests.iter().chain(&c.values).flatten().any(scoped))
                    }
                    Op::Call(Child::Linked(child)) => child.history,
                    Op::Call(Child::Dynamic(_)) => true,
                    Op::Host => {
                        n.script.is_none()
                            && matches!(
                                n.model.kind,
                                DecisionNodeKind::FunctionNode { .. }
                                    | DecisionNodeKind::CustomNode { .. }
                            )
                    }
                    _ => false,
                };
            removed += effects - n.effects;
        }
        g.history = g.nodes.iter().any(|n| n.needs_history);
        g.span = Span::plan(g.visits.iter().map(|v| {
            let node = &g.nodes[v.node.0];
            // A selector and a body are separate observable sites. Child
            // graphs and assignments otherwise delimit their own intervals.
            let atomic = matches!(node.op, Op::Switch(_))
                || node
                    .select
                    .as_ref()
                    .is_some_and(|e| self.code[e.id.0].as_ref().is_ok_and(lane::Program::draws));
            (node.effects, atomic)
        }));

        Self::fanout(g);
        removed
    }
}
