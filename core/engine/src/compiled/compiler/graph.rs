use super::*;
use crate::nodes::{
    custom::DynamicCustomNode, function::v2::shared::Sharing, http_handler::DynamicHttpHandler,
};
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
            children: Cache::default(),
        });
        Ok(Self {
            code: linker.code,
            sites: linker.sites,
            modules,
            slots: linker.slots,
            body: Body::Graph(graph),
            isolate: linker.isolate,
            merges: linker.merges,
            host,
            steps,
            links: recorder.links(),
        })
    }
}

impl Compiler {
    /// Beyond this many nodes a sub-decision is compiled once and shared
    /// by its calls instead of being compiled into each of them.
    const INLINED: usize = 4096;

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

    fn overlapping(content: &ExpressionNodeContent) -> bool {
        let mut keys: Vec<&str> = Vec::new();
        content
            .expressions
            .iter()
            .filter(|e| !e.key.is_empty() && !e.value.is_empty())
            .any(|e| {
                let within = |k: &&str| {
                    let rest = e.key.strip_prefix(k);
                    rest.is_some_and(|rest| rest.starts_with('.'))
                };
                let overlaps = keys.iter().any(within);
                keys.push(&e.key);
                overlaps
            })
    }
    fn schema(
        &mut self,
        node: &DecisionNode,
        schema: Option<&serde_json::Value>,
        salt: u64,
        mut error: Option<String>,
        input: Slot,
    ) -> Option<Box<Schema>> {
        use crate::nodes::validator_cache::ValidatorCache;
        let schema = schema?;
        if error.is_none() {
            let key = ValidatorCache::key(&node.id, &node.name, salt);
            let validator = self.validators.get_or_insert(key, schema);
            error = validator.err().map(|e| e.to_string());
        }
        let validation = match &error {
            None => Validation::link(schema, &mut self.slots, input),
            Some(_) => None,
        };
        Some(Box::new(Schema {
            validation,
            salt,
            error,
        }))
    }
    async fn child(
        &mut self,
        key: &Name,
        loader: &DynamicLoader,
        input: Slot,
        stack: &mut Vec<Name>,
    ) -> Child {
        let full = self.nodes >= Self::INLINED;
        let child = if full || stack.contains(key) || stack.len() >= 32 {
            None
        } else {
            loader.load_sync(key)
        };
        let Some(Ok(child)) = child else {
            self.effects += 1;
            self.isolate |= self.aliased;
            self.shared_state = true;
            self.merges = true;
            return Child::Dynamic(key.clone());
        };
        let DecisionContent::Graph(child) = child.as_ref() else {
            return Child::Invalid(format!("sub-decision '{key}' is a policy, expected graph"));
        };
        stack.push(key.clone());
        let linked = Box::pin(self.graph(child.clone(), loader, input, stack)).await;
        stack.pop();
        match linked {
            Ok(g) => Child::Linked(Box::new(g)),
            Err(e) => Child::Invalid(e.to_string()),
        }
    }
    fn patches(
        &mut self,
        path: Option<&Name>,
        op: &Op,
        input: Slot,
        value: Slot,
        output: Slot,
    ) -> Publish {
        let named = |&src: &Slot| match &self.slots[src].step {
            Step::Field(k) => Some((k.as_str().into(), src)),
            _ => None,
        };
        let fields: Vec<_> = match (path, op) {
            (Some(key), _) if key.is_empty() || key.contains('.') => vec![],
            (Some(key), _) => vec![(key.clone(), value)],
            (_, Op::Assign(_))
            | (
                _,
                Op::Switch(Switch {
                    mode: Mode::First, ..
                }),
            ) => {
                let children = self.slots.children(value).iter();
                children.filter_map(named).collect()
            }
            (_, Op::Call(Child::Linked(g))) => {
                let exports = g.exports.iter().map(|p| &p.target);
                exports.filter_map(named).collect()
            }
            _ => vec![],
        };
        let mut patches = vec![];
        for (key, src) in fields {
            let patch = Patch {
                target: self.slots.field(output, &key),
                prior: Some(self.slots.field(input, &key)),
                value: src,
            };
            if !patches.contains(&patch) {
                patches.push(patch)
            }
        }
        if patches.is_empty() {
            Publish::Value
        } else {
            Publish::Fields(patches)
        }
    }
    fn changed(&self, node: &Node) -> Option<Vec<Name>> {
        let paths: Vec<&str> = match (node.attrs.output_path.as_deref(), &node.op) {
            (Some(""), _) => return None,
            (Some(path), _) => vec![path],
            _ if node.each.is_some() => return None,
            (_, Op::Assign(list)) => list.iter().map(|a| a.target.path.as_ref()).collect(),
            (_, Op::Switch(s)) if s.mode == Mode::First => {
                s.outputs.iter().map(|f| f.target.path.as_ref()).collect()
            }
            (_, Op::Call(Child::Linked(g))) if !g.exports.is_empty() => {
                let key = |p: &Patch| match &self.slots[p.target].step {
                    Step::Field(k) => Some(k.as_str()),
                    _ => None,
                };
                g.exports.iter().filter_map(key).collect()
            }
            _ if node.carries() && !node.attrs.pass_through => vec![],
            _ => return None,
        };
        let roots = paths.into_iter().filter_map(|p| p.split('.').next());
        Some(roots.map(Name::from).collect())
    }
    fn reads(&self, e: &Expr, slot: Slot) -> bool {
        let (Ok(map), Ok(code)) = (&e.linked, &self.code[e.id.0]) else {
            return false;
        };
        code.reads()
            .any(|dep| matches!(dep.access, lane::Access::Read(s) if map[s] == slot))
    }
    fn shape(&self, node: &Node, shapes: &[Option<Vec<Name>>]) -> Option<Vec<Name>> {
        let mut all = vec![];
        if node.carries() {
            if node.edges.is_empty() {
                return None;
            }
            for edge in &node.edges {
                all.extend_from_slice(shapes[edge.from.0].as_deref()?)
            }
        }
        all.extend(self.changed(node)?);
        let mut fields = vec![];
        for key in all {
            if !fields.contains(&key) {
                fields.push(key)
            }
        }
        Some(fields)
    }
    fn join(
        &mut self,
        nodes: &[Node],
        shapes: &[Option<Vec<Name>>],
        edges: &[Edge],
        input: Slot,
    ) -> Option<Join> {
        let [first, _, ..] = edges else { return None };
        let line = |e: &Edge| {
            std::iter::successors(Some(&nodes[e.from.0]), |n| match n.edges.as_slice() {
                [edge] if n.carries() => Some(&nodes[edge.from.0]),
                _ => None,
            })
        };
        let base = line(first)
            .map(|n| n.output)
            .find(|&base| edges.iter().all(|e| line(e).any(|n| n.output == base)));
        let mut join = Join {
            base,
            fields: vec![],
        };
        for (k, edge) in edges.iter().enumerate() {
            let changes = match base {
                None => shapes[edge.from.0].clone(),
                Some(base) => {
                    let steps: Vec<_> = line(edge).take_while(|n| n.output != base).collect();
                    let changes: Option<Vec<_>> =
                        steps.into_iter().rev().map(|n| self.changed(n)).collect();
                    changes.map(|list| list.concat())
                }
            };
            let Some(changes) = changes else {
                join.fields.clear();
                break;
            };
            for key in &changes {
                let target = self.slots.field(input, key);
                let source = (k, self.slots.field(nodes[edge.from.0].output, key));
                if let Some(f) = join.fields.iter_mut().find(|f| f.target == target) {
                    if !f.sources.contains(&source) {
                        f.sources.push(source)
                    }
                } else {
                    join.fields.push(JoinField {
                        prior: base.map(|base| self.slots.field(base, key)),
                        target,
                        sources: vec![source],
                    })
                }
            }
        }
        Some(join)
    }
    async fn graph(
        &mut self,
        mut model: Arc<GraphContent>,
        loader: &DynamicLoader,
        root: Slot,
        stack: &mut Vec<Name>,
    ) -> Result<Graph, Failure> {
        use DecisionNodeKind::*;
        self.nodes += model.nodes.len();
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
        let mut links = Vec::new();
        let mut shapes = Vec::new();
        let mut touched: Vec<Name> = Vec::new();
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
            let outgoing = model.edges.iter().filter(|e| e.source_id == node.id);
            let outgoing: Vec<_> = outgoing.map(|e| &e.source_handle).collect();
            let mut edges = Vec::new();
            let incoming = model.edges.iter().enumerate().rev();
            for (index, e) in incoming.filter(|(_, e)| e.target_id == node.id) {
                let from: NodeId = ids[&e.source_id];
                let branch = match &nodes[from.0].model.kind {
                    SwitchNode { content } => {
                        let mut arms = content.statements.iter();
                        let arm = arms.position(|s| Some(&s.id) == e.source_handle.as_ref());
                        Some(arm.unwrap_or(usize::MAX))
                    }
                    _ => None,
                };
                let (from, to) = (from.0, id.0);
                links.push((index, Link { from, to, branch }));
                edges.push(Edge {
                    from: NodeId(from),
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
            let overlapping =
                matches!(&node.kind, ExpressionNode { content } if Self::overlapping(content));
            // Only arrays and records pass intact between nodes. Keep the original
            // slot for history and trace, even when the incoming value is scalar.
            let incoming = match edges.as_slice() {
                [edge] => {
                    let source = &nodes[edge.from.0];
                    let nullable = source.output == source.value
                        && matches!(&source.op, Op::Switch(s) if s.mode == Mode::First);
                    (nullable
                        || matches!(
                            source.model.kind,
                            InputNode { .. } | FunctionNode { .. } | CustomNode { .. }
                        ))
                    .then_some(input)
                }
                _ => None,
            };
            let input = incoming.map_or(input, |_| self.slots.scope());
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
            let looped = matches!(attrs.execution_mode, TransformExecutionMode::Loop);
            let item = looped.then(|| {
                let item = self.slots.scope();
                let source = |n: &&Node| n.each.is_some_and(|e| e.list == Some(arg));
                nodes.iter().find(source).map_or(item, Node::item_result)
            });
            if let Some(nodes) = scope.nodes.as_mut() {
                nodes.items = item.is_some()
            }
            scope.input = item.unwrap_or(arg);
            let mut value = self.slots.scope();
            let received = match edges.as_slice() {
                [] => shared_input,
                edges => edges.iter().any(|e| aliased[e.from.0]),
            };
            let salt = salt ^ (history.index() as u64).rotate_left(32);
            let mut op = match &node.kind {
                InputNode { content } => {
                    let error = schema_error.clone();
                    let schema = self.schema(&node, content.schema.as_deref(), salt, error, input);
                    if schema.is_none() {
                        value = input
                    }
                    Op::Input(schema)
                }
                OutputNode { content } => {
                    let error = schema_error.clone();
                    let schema = self.schema(&node, content.schema.as_deref(), salt, error, input);
                    if schema.as_ref().is_none_or(|s| s.validation.is_some()) {
                        value = input
                    }
                    Op::Output(schema)
                }
                SwitchNode { content } => {
                    value = input;
                    let cases = content
                        .statements
                        .iter()
                        .map(|s| Case {
                            tests: vec![(!s.condition.is_empty())
                                .then(|| self.expression(scope, &s.condition))],
                            ..Default::default()
                        })
                        .collect();
                    let mode = match content.hit_policy {
                        SwitchStatementHitPolicy::First => Mode::Route,
                        _ => Mode::Routes,
                    };
                    let linked = |s: &SwitchStatement| {
                        outgoing.iter().any(|handle| handle.as_ref() == Some(&s.id))
                    };
                    let mut connected = vec![];
                    if !outgoing.is_empty() {
                        connected.extend(content.statements.iter().map(linked))
                    }
                    Op::Switch(Switch {
                        mode,
                        cases,
                        connected,
                        ..Default::default()
                    })
                }
                ExpressionNode { content } => {
                    scope.dollar = None;
                    let mut list: Vec<Assignment> = Vec::new();
                    for e in content
                        .expressions
                        .iter()
                        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                    {
                        list.push(self.assignment(scope, value, &e.key, &e.value));
                        scope.dollar = Some(value);
                    }
                    let draws = |a: &Assignment| {
                        let code = self.code[a.source.id.0].as_ref();
                        (usize::from(code.is_ok_and(lane::Program::draws)), false)
                    };
                    let span = if self.effects - prior_effects > 1 {
                        Span::plan(list.iter().map(draws))
                    } else {
                        Span::default()
                    };
                    Op::Assign(Assign {
                        clash: Target::clash(list.iter().map(|a| &a.target)),
                        list,
                        span,
                        overlapping,
                    })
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
                                exclusive: false,
                            })
                        })
                        .collect();
                    Op::Switch(self.table(scope, mode, &content.inputs, outputs, &content.rules))
                }
                DecisionNode { content } => {
                    self.aliased =
                        received || select.as_ref().is_some_and(|e| e.projection().is_none());
                    let child = self.child(&content.key, loader, scope.input, stack).await;
                    if let Child::Linked(g) = &child {
                        value = g.value
                    }
                    Op::Call(child)
                }
                FunctionNode { content } => {
                    self.effects += 1;
                    let mut script = Script::default();
                    if let FunctionNodeContent::Version2(content) = content {
                        let compiled = self.script(&node.id, &content.source);
                        script.handler = compiled.handler.clone();
                        script.bytecode = compiled.code.clone();
                        script.sharing = Sharing::new(compiled.stateless);
                        let handler = script.handler.as_ref();
                        self.shared_state |= handler.is_none();
                        self.isolate |= received && handler.is_none_or(|s| s.fields.len() > 1);
                    }
                    Op::Function(script)
                }
                CustomNode { .. } => {
                    self.effects += 1;
                    Op::Custom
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
            let output = if attrs.pass_through || attrs.output_path.is_some() || item.is_some() {
                self.slots.scope()
            } else {
                value
            };
            if outgoing.is_empty() {
                terminals.push((i, id));
            }
            let path = attrs.output_path.as_ref();
            let each = item.map(|item| {
                let whole = path.is_none_or(|p| !p.is_empty() && !p.contains('.'));
                let list = (!attrs.pass_through || whole)
                    .then(|| path.map_or(output, |p| self.path(output, p)));
                Each { item, list }
            });
            let publish = match path.filter(|_| item.is_none()) {
                path if attrs.pass_through => {
                    self.patches(path, &op, item.unwrap_or(input), value, output)
                }
                Some(p) if !p.is_empty() => Publish::Wrap(self.path(output, p)),
                _ => Publish::Value,
            };
            let join = self.join(&nodes, &shapes, &edges, input);
            self.merges |= attrs.pass_through || join.is_some();
            if enabled && straight {
                names.insert(node.name.clone(), output);
            }
            ids.insert(node.id.clone(), id);
            let retain = matches!(node.kind, InputNode { .. })
                && model.edges.len() >= model.nodes.len()
                || outgoing.len() > 1;
            let rereads = |a: &Assignment| {
                let keys = a.target.path.split('.').map(|k| Step::Field(k.into()));
                let own = keys.fold(Some(input), |s, key| self.slots.get(s?, key));
                own.is_some_and(|slot| self.reads(&a.source, slot))
            };
            let merges = attrs.pass_through
                && match &op {
                    Op::Call(_) => true,
                    op => op.assignments().is_some_and(|a| a.iter().any(rereads)),
                };
            let effects = self.effects - prior_effects;
            nodes.push(Node {
                effects,
                ordered_items: effects != 0 || self.local_effects != prior_local || overlapping,
                retain,
                merges,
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
                join,
                publish,
                changes: None,
                carried: false,
                stepped: false,
            });
            let last = &nodes[id.0];
            let changes = self.changed(last);
            let carried = match last.edges.as_slice() {
                [] => id.0 == 0,
                edges => {
                    last.carries()
                        && changes.is_some()
                        && edges.iter().all(|e| nodes[e.from.0].carried)
                }
            };
            let stepped = |a: &Assignment| {
                let code = self.code[a.source.id.0].as_ref();
                code.is_ok_and(lane::Program::has_steps)
            };
            let stepped = (last.op.assignments()).is_some_and(|list| list.iter().any(stepped));
            let step = |k: &Name| Step::Field(k.as_ref().into());
            let last = &mut nodes[id.0];
            (last.carried, last.stepped) = (carried, stepped);
            last.changes = changes.as_ref().map(|keys| keys.iter().map(step).collect());
            touched.extend(changes.into_iter().flatten().filter(|_| carried));
            shapes.push(self.shape(&nodes[id.0], &shapes));
        }
        self.aliased = terminals.iter().any(|(_, id)| aliased[id.0]);
        terminals.sort_by_key(|(i, _)| *i);
        let terminals: Vec<_> = terminals.into_iter().map(|(_, id)| id).collect();
        straight &= terminals.len() == 1
            && !nodes
                .iter()
                .rev()
                .skip(1)
                .any(|n| matches!(n.op, Op::Output(_)));
        let owns =
            |n: &Node| n.output != n.input && matches!(self.slots[n.output].step, Step::Scope);
        let merged = |n: &Node| {
            matches!(n.op, Op::Output(_))
                && match n.edges.as_slice() {
                    [e] => owns(&nodes[e.from.0]),
                    edges => edges.len() > 1,
                }
        };
        let result = match terminals.as_slice() {
            [id] if straight || merged(&nodes[id.0]) => nodes[id.0].output,
            _ => self.slots.scope(),
        };
        let merged = !straight && !terminals.iter().any(|id| nodes[id.0].output == result);
        let fields = match terminals.as_slice() {
            [id] if !stack.is_empty() => shapes.swap_remove(id.0).unwrap_or_default(),
            _ => vec![],
        };
        let value = match fields.as_slice() {
            [] if result != root || stack.is_empty() => result,
            _ => self.slots.scope(),
        };
        let exports = (fields.iter())
            .map(|key| Patch {
                target: self.slots.field(value, key),
                prior: None,
                value: self.slots.field(result, key),
            })
            .collect();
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
        links.sort_by_key(|(i, _)| *i);
        let links = links.into_iter().map(|(_, link)| link).collect();
        let walk = Walk::plan(links, &nodes);
        if let Some(walk) = &walk {
            let ends = |v: &Visit| matches!(nodes[v.node.0].op, Op::Output(_));
            let (outputs, mut rest): (Vec<_>, Vec<_>) = visits.into_iter().partition(ends);
            let gated = rest.iter().map(|v| v.node).filter(|id| walk.gated[id.0]);
            let gated: Vec<_> = gated.map(|node| Visit { node, after: None }).collect();
            // Every round reaches at least one more switch of a row.
            let rounds = gated.iter().filter(|v| nodes[v.node.0].routes()).count() + 1;
            for _ in 0..rounds {
                rest.extend(gated.iter().copied())
            }
            rest.extend(outputs);
            visits = rest
        }
        Ok(Graph {
            span: Span::default(),
            visits,
            walk,
            nodes,
            merged,
            terminals,
            result,
            value,
            exports,
            straight,
            history: false,
            touched,
        })
    }

    fn specialize(&mut self, g: &mut Graph) -> usize {
        let mut removed = 0;
        for n in &mut g.nodes {
            let effects = n.effects;
            if let Some(list) = n.each.and_then(|e| e.list) {
                self.widen(list, n.item_result())
            }
            if let Op::Function(script) = &mut n.op {
                script.handler.take_if(|_| self.shared_state);
                if let Some(handler) = &mut script.handler {
                    let inputs = handler.fields.iter();
                    handler.inputs = inputs.map(|k| self.slots.field(n.arg, k)).collect();
                    n.effects -= 1;
                    n.ordered_items = false
                }
            } else if let Op::Call(Child::Linked(child)) = &mut n.op {
                n.effects -= self.specialize(child);
                if n.effects == 0 && effects > 0 && !child.nodes.iter().any(|v| v.ordered_items) {
                    n.ordered_items = false
                }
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
                    Op::Function(script) => script.handler.is_none(),
                    Op::Custom => true,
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
