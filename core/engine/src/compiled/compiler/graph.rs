use super::*;
use crate::compiled::wire::Json;
use crate::nodes::{custom::DynamicCustomNode, http_handler::DynamicHttpHandler};
use crate::{decision_graph::schema_dict, Decision};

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
        let host = Some(Host {
            loader,
            custom_node,
            http_handler,
            validators: linker.validators,
            children: Cache::default(),
        });
        Ok(Self {
            code: linker.code,
            sites: linker.sites,
            modules,
            slots: linker.slots,
            body: Body::Graph(graph),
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
    fn topology(model: &GraphContent) -> Vec<usize> {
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
        let mut order = Vec::new();
        while let Some(i) = stack.pop() {
            if seen[i] {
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
        order
    }

    fn schema(
        &mut self,
        node: &DecisionNode,
        schema: Option<&serde_json::Value>,
        salt: u64,
        mut error: Option<String>,
        place: Option<(Slot, Slot)>,
    ) -> Option<Box<Schema>> {
        use crate::nodes::validator_cache::ValidatorCache;
        let schema = schema?;
        let mut validation = None;
        if error.is_none() {
            let key = ValidatorCache::key(&node.id, &node.name, salt);
            match self.validators.get_or_insert(key, schema) {
                Ok(v) => validation = Some(Validation::link(schema, v, &mut self.slots, place)),
                Err(e) => error = Some(e.to_string()),
            }
        }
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
        let head = |target: &Target| {
            let key: Name = target.path.split('.').next()?.into();
            let slot = self.slots.get(value, Step::Field((*key).into()))?;
            Some((key, slot))
        };
        let fields: Vec<_> = match (path, op) {
            (Some(key), _) if key.is_empty() || key.contains('.') => vec![],
            (Some(key), _) => vec![(key.clone(), value)],
            (_, Op::Assign(list)) => list.iter().filter_map(|a| head(&a.target)).collect(),
            (_, Op::Switch(s)) if s.mode == Mode::First && !s.clash => {
                let written = s.columns().map(|j| &s.outputs[j].target);
                written.filter_map(head).collect()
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
    /// The quoted path from a record to a field below it.
    fn pointer(&self, record: Slot, field: Slot) -> Option<Box<str>> {
        let mut keys = vec![];
        let mut at = field;
        while at != record {
            let Step::Field(key) = &self.slots[at].step else {
                return None;
            };
            keys.push(Json::escape(key));
            at = self.slots[at].parent
        }
        let path = keys
            .iter()
            .rev()
            .fold(String::new(), |path, k| format!("{path}/{k}"));
        Some(Json::quoted(&path))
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
        e.reads(&self.code).any(|s| s == slot)
    }
    fn shape(&self, node: &Node, routed: bool, shapes: &[Option<Vec<Name>>]) -> Option<Vec<Name>> {
        let mut lists = vec![];
        if node.carries() {
            if node.edges.is_empty() {
                return None;
            }
            let edges = node.edges.iter().map(|e| shapes[e.from.0].clone());
            lists = edges.collect::<Option<_>>()?
        }
        let mut fields: Vec<_> = Self::keys(&lists, routed).into_iter().cloned().collect();
        for key in self.changed(node)? {
            if !fields.contains(&key) {
                fields.push(key)
            }
        }
        Some(fields)
    }
    /// One order for the keys of all lists. Rows of a routed graph mostly come
    /// by one edge, so there a new key goes next to its neighbour.
    fn keys(lists: &[Vec<Name>], routed: bool) -> Vec<&Name> {
        let mut keys: Vec<&Name> = vec![];
        for list in lists {
            let known = |key: &Name, keys: &[&Name]| keys.iter().position(|k| *k == key);
            let mut next = list.iter().find_map(|key| known(key, &keys));
            for key in list {
                let place = known(key, &keys).unwrap_or_else(|| {
                    let place = next.filter(|_| routed).unwrap_or(keys.len());
                    keys.insert(place, key);
                    place
                });
                next = Some(place + 1)
            }
        }
        keys
    }
    /// How the versions behind several edges come together. Without a base
    /// and fields, whole records are merged.
    fn join(
        &mut self,
        nodes: &[Node],
        shapes: &[Option<Vec<Name>>],
        edges: &[Edge],
        input: Slot,
        routed: bool,
    ) -> Join {
        let line = |e| Edge::line(std::slice::from_ref(e), nodes);
        let carried = |e| {
            let line = line(e);
            line.scan(true, |on, n| {
                std::mem::replace(on, n.carries()).then_some(n)
            })
        };
        let mut outputs = carried(&edges[0]).map(|n| n.output);
        let mut base =
            outputs.find(|&base| edges.iter().all(|e| carried(e).any(|n| n.output == base)));
        let changes = edges.iter().map(|edge| match base {
            None => shapes[edge.from.0].clone(),
            Some(base) => {
                let steps: Vec<_> = carried(edge).take_while(|n| n.output != base).collect();
                let changes = steps.into_iter().rev().map(|n| self.changed(n));
                changes
                    .collect::<Option<Vec<_>>>()
                    .map(|list| list.concat())
            }
        });
        let changes = changes.collect::<Option<Vec<_>>>();
        base = base.filter(|_| changes.is_some());
        let changes = changes.unwrap_or_default();
        let keys = Self::keys(&changes, routed);
        let place = |key: &Name| keys.iter().position(|k| *k == key);
        let orders = changes.iter().map(|c| c.iter().filter_map(place).collect());
        let mut join = Join {
            fresh: false,
            base,
            orders: orders.collect(),
            fields: vec![],
            aligned: [false; 2],
        };
        for key in keys {
            let writes = edges.iter().zip(&changes).enumerate();
            let writes = writes.filter(|(_, (_, change))| change.contains(key));
            join.fields.push(JoinField {
                prior: base.map(|base| self.slots.field(base, key)),
                target: self.slots.field(input, key),
                sources: writes
                    .map(|(k, (e, _))| (k, self.slots.field(nodes[e.from.0].output, key)))
                    .collect(),
            })
        }
        join.aligned = [1, edges.len()].map(|many| join.aligned(many));
        join
    }
    async fn graph(
        &mut self,
        model: Arc<GraphContent>,
        loader: &DynamicLoader,
        root: Slot,
        stack: &mut Vec<Name>,
    ) -> Result<Graph, Failure> {
        use DecisionNodeKind::*;
        self.nodes += model.nodes.len();
        Decision::from(model.clone()).validate()?;
        let mut dictionaries = None;
        let history = self.slots.scope();
        let enabled = cache::Links::history_enabled();
        let mut nodes: Vec<Node> = Vec::new();
        let mut links = Vec::new();
        let mut shapes = Vec::new();
        let mut ids = HashMap::default();
        let mut terminals = Vec::new();
        let order = Self::topology(&model);
        let routed = (model.nodes.iter()).any(|n| matches!(n.kind, SwitchNode { .. }));
        let mut occurrences = HashMap::default();
        for n in &model.nodes {
            *occurrences.entry(n.name.clone()).or_insert(0usize) += 1;
        }
        for &i in &order {
            let prior_effects = self.effects;
            let mut node = model.nodes[i].clone();
            let mut salt = 0;
            let mut error = None;
            let schema = match &node.kind {
                InputNode { content } => content.schema.as_deref(),
                OutputNode { content } => content.schema.as_deref(),
                _ => None,
            };
            let resolved = match (&model.resolved_schemas, schema) {
                (Some(known), _) => known.get(&node.id).cloned(),
                (_, Some(schema)) if schema_dict::schema_references_dictionary(schema) => {
                    if dictionaries.is_none() {
                        let load = schema_dict::load_import_dictionaries(loader, &model.imports);
                        dictionaries = Some(load.await)
                    }
                    let known = dictionaries.as_ref().expect("dictionaries");
                    let known = known.as_ref().map_err(Clone::clone);
                    match known.and_then(|known| schema_dict::resolve_schema(schema, known)) {
                        Ok((schema, salt)) => Some((Arc::new(schema), salt)),
                        Err(message) => {
                            error = Some(message);
                            None
                        }
                    }
                }
                _ => None,
            };
            if let Some((schema, s)) = resolved {
                salt = s;
                match &mut Arc::make_mut(&mut node).kind {
                    InputNode { content } => content.schema = Some(schema),
                    OutputNode { content } => content.schema = Some(schema),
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
                let gate = match &nodes[from.0].model.kind {
                    SwitchNode { content } => {
                        let from = |s: &SwitchStatement| Some(&s.id) == e.source_handle.as_ref();
                        let arms: Vec<_> = content.statements.iter().map(from).collect();
                        match arms.contains(&true) {
                            true => Gate::Arms(arms),
                            false => Gate::Closed,
                        }
                    }
                    _ => Gate::Open,
                };
                let (from, to) = (from.0, id.0);
                edges.push(Edge {
                    from: NodeId(from),
                    gate: gate.clone(),
                });
                links.push((index, Link { from, to, gate }));
            }
            // First-hit arms routed to a common successor are one edge.
            if edges.len() > 1 && edges.iter().all(|e| e.from == edges[0].from) {
                if let Op::Switch(s) = &nodes[edges[0].from.0].op {
                    if s.mode == Mode::Route {
                        let mut mask = vec![false; s.cases.len()];
                        for e in &edges {
                            if let Gate::Arms(arms) = &e.gate {
                                mask.iter_mut().zip(arms).for_each(|(m, arm)| *m |= arm)
                            }
                        }
                        edges.truncate(1);
                        edges[0].gate = Gate::Arms(mask);
                    }
                }
            }
            let entry = matches!(node.kind, InputNode { .. });
            let sources = if entry { &[] } else { edges.as_slice() };
            let input = match sources {
                [] if entry => root,
                [] => self.slots.scope(),
                [edge] => nodes[edge.from.0].output,
                _ => self.slots.scope(),
            };
            let attrs = match &node.kind {
                ExpressionNode { content } => content.transform_attributes.clone(),
                DecisionTableNode { content } => content.transform_attributes.clone(),
                DecisionNode { content } => content.transform_attributes.clone(),
                _ => Default::default(),
            };
            // Only arrays and records pass intact between nodes. Keep the original
            // slot for history and trace, even when the incoming value is scalar.
            let incoming = match sources {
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
            let records = sources.iter().filter_map(|e| nodes[e.from.0].record());
            let given = match incoming {
                None if !entry => records.reduce(|a, b| if a == b { a } else { input }),
                _ => Some(input),
            };
            let mut scope = Scope {
                record: given,
                nodes: enabled.then_some(Published {
                    slot: history,
                    nodes: &nodes,
                    edges: &edges,
                    occurrences: &occurrences,
                    nested_input: nodes
                        .iter()
                        .find(|n| !stack.is_empty() && matches!(n.op, Op::Input(_)))
                        .map(|n| n.output),
                    items: false,
                    fields: false,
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
            let projected = select.as_ref().and_then(Expr::projection);
            let scope_path = projected.and_then(|slot| self.pointer(input, slot));
            let looped = matches!(attrs.execution_mode, TransformExecutionMode::Loop);
            let item = looped.then(|| {
                let item = self.slots.scope();
                let source = |n: &&Node| n.each.is_some_and(|e| e.list == Some(arg));
                nodes.iter().find(source).map_or(item, Node::item_result)
            });
            if let Some(nodes) = scope.nodes.as_mut() {
                nodes.items = item.is_some();
                nodes.fields = item.is_none()
            }
            scope.input = item.unwrap_or(arg);
            if item.is_some() || arg != input {
                scope.record = Some(scope.input)
            }
            let mut value = self.slots.scope();
            let salt = salt ^ (history.index() as u64).rotate_left(32);
            let mut op = match &node.kind {
                InputNode { content } => {
                    let place = Some((input, value));
                    let schema = self.schema(&node, content.schema.as_deref(), salt, error, place);
                    if schema.is_none() && stack.is_empty() {
                        value = input
                    }
                    Op::Input(schema)
                }
                OutputNode { content } => {
                    value = input;
                    Op::Output(self.schema(&node, content.schema.as_deref(), salt, error, None))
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
                    for e in content.used() {
                        list.push(self.assignment(scope, value, &e.key, &e.value));
                        scope.dollar = Some(value);
                    }
                    let draws = |a: &Assignment| (usize::from(a.source.draws), false);
                    let span = if self.effects - prior_effects > 1 {
                        Span::plan(list.iter().map(draws))
                    } else {
                        Span::default()
                    };
                    Op::Assign(Assign {
                        clash: Target::clash(list.iter().map(|a| &a.target)),
                        reopens: Target::reopen(list.iter().map(|a| &a.target)),
                        list,
                        span,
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
                            })
                        })
                        .collect();
                    let mut table =
                        self.table(scope, mode, &content.inputs, outputs, &content.rules);
                    table.clash =
                        Target::clash(table.outputs.iter().map(|o| &o.target)) || table.scattered();
                    Op::Switch(table)
                }
                DecisionNode { content } => {
                    let child = self.child(&content.key, loader, scope.input, stack).await;
                    if let Child::Linked(g) = &child {
                        value = g.value
                    }
                    Op::Call(child)
                }
                FunctionNode { content } => {
                    self.effects += 1;
                    match content {
                        FunctionNodeContent::Version1(_) => Op::Legacy,
                        FunctionNodeContent::Version2(content) => {
                            let script = self.script(&node.id, &content.source);
                            let again = looped || !stack.is_empty();
                            self.shared_state |= script.sharing == Sharing::Nothing
                                || script.sharing == Sharing::Realm && again;
                            Op::Function(script)
                        }
                    }
                }
                CustomNode { .. } => {
                    self.effects += 1;
                    Op::Custom
                }
            };
            self.optimize(&mut op);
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
            let join =
                (sources.len() > 1).then(|| self.join(&nodes, &shapes, sources, input, routed));
            self.merges |= attrs.pass_through || join.is_some();
            ids.insert(node.id.clone(), id);
            let retain = matches!(node.kind, InputNode { .. })
                && model.edges.len() >= model.nodes.len()
                || outgoing.len() > 1;
            let rereads = |a: &Assignment| {
                let keys = a.target.path.split('.').map(|k| Step::Field(k.into()));
                let head = keys.clone().next();
                let start = scope.nodes.zip(head).map(|(n, key)| n.version(input, &key));
                let own = keys.fold(start.or(Some(input)), |s, key| self.slots.get(s?, key));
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
                retain,
                merges,
                model: Arc::new(node.into()),
                edges,
                incoming,
                input,
                given,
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
                scope: scope_path,
            });
            let last = &nodes[id.0];
            let changes = self.changed(last);
            let step = |k: &Name| Step::Field(k.as_ref().into());
            nodes[id.0].changes = changes.as_ref().map(|keys| keys.iter().map(step).collect());
            shapes.push(self.shape(&nodes[id.0], routed, &shapes));
        }
        terminals.sort_by_key(|(i, _)| *i);
        let terminals: Vec<_> = terminals.into_iter().map(|(_, id)| id).collect();
        let output = |(i, n): (usize, &Node)| matches!(n.op, Op::Output(_)).then_some(NodeId(i));
        let outputs = nodes.iter().enumerate().filter_map(output);
        let whole = links.iter().all(|(_, l): &(_, Link)| l.gate == Gate::Open)
            && outputs
                .chain(terminals.iter().copied())
                .all(|id| id == terminals[0]);
        let mut result = nodes[terminals[0].0].output;
        let mut end = None;
        if !whole {
            result = self.slots.scope();
            let open = |&from: &NodeId| Edge {
                from,
                gate: Gate::Open,
            };
            let edges: Vec<_> = terminals.iter().map(open).collect();
            let join = self.join(&nodes, &shapes, &edges, result, routed);
            let fresh = edges.len() > 1;
            end = Some((edges, Join { fresh, ..join }))
        }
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
        links.sort_by_key(|(i, _)| *i);
        let links = links.into_iter().map(|(_, link)| link).collect();
        Ok(Graph {
            span: Span::default(),
            visits: (0..nodes.len()).map(NodeId).collect(),
            links,
            walk: None,
            nodes,
            result,
            value,
            exports,
            end,
            history: false,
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
                if self.shared_state {
                    script.sharing = Sharing::Nothing
                }
                for (name, slot) in script.fields.iter_mut().flatten() {
                    *slot = self.slots.field(n.arg, name)
                }
                if script.sharing != Sharing::Nothing && !script.draws {
                    n.effects -= 1
                }
            } else if let Op::Call(Child::Linked(child)) = &mut n.op {
                n.effects -= self.specialize(child)
            }
            let scoped = |e: &Expr| e.records.is_some();
            n.needs_history &= n.select.as_ref().is_some_and(scoped)
                || match &n.op {
                    Op::Call(Child::Linked(child)) => child.history,
                    Op::Call(Child::Dynamic(_)) => true,
                    Op::Function(script) => script.fields.is_none(),
                    Op::Custom | Op::Legacy => true,
                    op => op.expressions().any(scoped),
                };
            removed += effects - n.effects;
        }
        g.history = g.nodes.iter().any(|n| n.needs_history);
        g.walk = Walk::plan(std::mem::take(&mut g.links), &g.nodes);
        if let Some(walk) = &g.walk {
            let ends = |id: &NodeId| matches!(g.nodes[id.0].op, Op::Output(_));
            let visits = std::mem::take(&mut g.visits).into_iter();
            let (outputs, mut visits): (Vec<_>, Vec<_>) = visits.partition(ends);
            let gated: Vec<_> = (visits.iter().copied())
                .filter(|id| walk.gated[id.0])
                .collect();
            // Every round reaches at least one more switch of a row.
            let routed = |id: &&NodeId| g.nodes[id.0].routes() || g.nodes[id.0].needs_history;
            for _ in 0..=gated.iter().filter(routed).count() {
                visits.extend(&gated)
            }
            visits.extend(outputs);
            g.visits = visits
        }
        g.span = Span::plan(g.visits.iter().map(|id| {
            let node = &g.nodes[id.0];
            // A selector and a body are separate observable sites. Child
            // graphs and assignments otherwise delimit their own intervals.
            let atomic = matches!(node.op, Op::Switch(_)) && node.in_turn()
                || node.effects > 1 && node.select.as_ref().is_some_and(|e| e.draws);
            (node.effects, atomic)
        }));

        removed
    }
}
