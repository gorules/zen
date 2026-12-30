use super::{
    cache, lane,
    names::{Names, Origin, Path},
    Arc, Assign, Assignment, Body, Cache, Case, Child, Compiler, DecisionContent, DecisionEdge,
    DecisionNode, DecisionNodeKind, DecisionTableHitPolicy, DynamicLoader, Each, Edge, Expr,
    Failure, Field, FunctionNodeContent, Graph, GraphContent, Handed, HandedOrigin, HandedRecord,
    HashMap, Host, Join, JoinField, Link, Lookup, Mode, Name, Node, NodeId, Op, Patch, Program,
    Publish, Published, Schema, Scope, Sharing, Slot, Step, Switch, SwitchStatement,
    SwitchStatementHitPolicy, Target, TransformExecutionMode, Used, Validation,
};
use crate::compiled::wire::Json;
use crate::nodes::decision_table::index::TableIndex;
use crate::nodes::{custom::DynamicCustomNode, http_handler::DynamicHttpHandler};
use crate::{decision_graph::schema_dict, Decision};
use std::borrow::Cow;

impl Node {
    /// The names in its output, by those in its input, in what it worked on
    /// and in what it made.
    fn names(&self, input: Names, arg: Names, made: Names, changed: Option<&[Name]>) -> Names {
        let from = self.each.map_or(self.input, |each| each.item);
        let over = |all: Names| {
            let mut all = all.then(self.each.map_or(self.output, |_| self.item_result()));
            let places: Vec<_> = match (&self.op, changed) {
                (Op::Assign(list), _) => list.iter().map(|a| Names::path(&a.target.path)).collect(),
                (_, Some(keys)) if self.each.is_none() => {
                    keys.iter().map(|key| vec![(**key).into()]).collect()
                }
                _ => vec![vec![]],
            };
            places
                .iter()
                .for_each(|place| all.merge(place, &made, place, from));
            all
        };
        let whole = self.attrs.output_path.as_deref().is_none_or(str::is_empty);
        match (self.attrs.pass_through, self.each) {
            (false, _) if whole => made,
            (true, None) if whole => over(input),
            (true, Some(_)) if whole => over(arg),
            (kept, each) => {
                let made = match kept && each.is_some() {
                    true => over(arg),
                    false => made.clone(),
                };
                let mut all = match kept {
                    true => input.then(self.output),
                    false => Names::new(self.output),
                };
                let place = self.attrs.output_path.as_deref().map(Names::path);
                let place = place.unwrap_or_default();
                match kept && each.is_none() {
                    true => all.merge(&place, &made, &[], from),
                    false => all.put(&place, &made, &[]),
                }
                all
            }
        }
    }
}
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
        let recorder = Arc::new(cache::Recorder::new(loader.clone()));
        let source: DynamicLoader = recorder.clone();
        let nested = !stack.is_empty();
        let linker = |references| Compiler {
            shared_state: nested,
            steps,
            ..Compiler::new(references)
        };
        let mut compiler = linker(nested);
        let mut graph = (compiler.graph(
            model.clone(),
            &source,
            Slot::ROOT,
            &mut stack,
            Names::new(Slot::ROOT),
        ))
        .await?
        .0;
        if !nested && compiler.aliased() {
            compiler = linker(true);
            graph = (compiler.graph(
                model,
                &source,
                Slot::ROOT,
                &mut stack,
                Names::new(Slot::ROOT),
            ))
            .await?
            .0
        }
        let mut linker = compiler;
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
            expressions: linker.code.len(),
            sites: linker.sites,
            modules,
            slots: linker.slots,
            body: Body::Graph(graph),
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
        let last = |&i: &usize| {
            let output = matches!(model.nodes[i].kind, DecisionNodeKind::OutputNode { .. });
            output && outbound[i].is_empty()
        };
        order.sort_by_key(last);
        order
    }

    /// The edges between nodes which can run, in the order of the model.
    fn links(model: &GraphContent, order: &[usize]) -> Vec<Link> {
        let ids = order.iter().enumerate();
        let ids: HashMap<_, _> = ids.map(|(k, &i)| (&model.nodes[i].id, k)).collect();
        let link = |e: &DecisionEdge| {
            let from = *ids.get(&e.source_id)?;
            let to = *ids.get(&e.target_id)?;
            let mut arms = None;
            if let DecisionNodeKind::SwitchNode { content } = &model.nodes[order[from]].kind {
                let leads = |s: &SwitchStatement| Some(&s.id) == e.source_handle.as_ref();
                arms = Some(content.statements.iter().map(leads).collect())
            }
            Some(Link { from, to, arms })
        };
        model.edges.iter().filter_map(|e| link(e)).collect()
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
        names: &mut Names,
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
            self.lent = true;
            return Child::Dynamic(key.clone());
        };
        let DecisionContent::Graph(child) = child.as_ref() else {
            return Child::Invalid(format!("sub-decision '{key}' is a policy, expected graph"));
        };
        stack.push(key.clone());
        let linked = Box::pin(self.graph(child.clone(), loader, input, stack, names.clone())).await;
        stack.pop();
        match linked {
            Ok((g, last)) => {
                *names = last;
                Child::Linked(Box::new(g))
            }
            Err(e) => Child::Invalid(e.to_string()),
        }
    }
    /// What a node merges over its input and may have found right there.
    /// Functions, tables and custom nodes make all they return.
    fn handed(&mut self, node: &Node, old: &Names, made: &Names) -> Handed {
        let place = node.attrs.output_path.as_deref();
        let place = place.filter(|_| node.each.is_none()).unwrap_or_default();
        if !node.attrs.pass_through || !matches!(node.op, Op::Call(_) | Op::Assign(_)) {
            return Handed::default();
        }
        let shared = old.shared(&Names::path(place), made);
        if shared.iter().all(|(_, same)| same.is_none()) {
            return Handed::default();
        }
        let mut handed = self.shared(place, node.value, shared);
        for v in handed.0.iter_mut().filter(|_| node.each.is_some()) {
            let own = v.own;
            if let Some(origins) = &mut v.origins {
                *origins = vec![HandedOrigin {
                    slot: own,
                    inner: origins.iter().all(|v| v.inner),
                    over: origins.iter().flat_map(|v| v.over.clone()).collect(),
                }]
            }
        }
        handed
    }
    fn shared(
        &mut self,
        place: &str,
        value: Slot,
        paths: Vec<(Path, Option<Vec<Origin>>)>,
    ) -> Handed {
        let mut at = |slot, path: &Path| path.iter().fold(slot, |s, key| self.slots.field(s, key));
        let parts = |path: &Path| path.iter().map(|key| key.as_str().into()).collect();
        let record = |(path, origins): (Path, Option<Vec<Origin>>)| {
            let keys = path.iter().map(lane::Key::as_str);
            let keys: Vec<_> = Some(place)
                .filter(|p| !p.is_empty())
                .into_iter()
                .chain(keys)
                .collect();
            HandedRecord {
                path: keys.join(".").into(),
                own: at(value, &path),
                origins: origins.map(|list| {
                    let origins = list.iter().map(|v| HandedOrigin {
                        slot: at(v.version, &v.path),
                        inner: v.inner,
                        over: v.over.iter().map(|(s, path)| (*s, parts(path))).collect(),
                    });
                    origins.collect()
                }),
            }
        };
        Handed(paths.into_iter().map(record).collect())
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
        names: &[Names],
        edges: &[Edge],
        input: Slot,
        routed: bool,
    ) -> (Join, Names) {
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
        let mut seen = vec![false; nodes.len()];
        let origin = |e: &Edge| {
            let mut trail = vec![false; nodes.len()];
            trail[e.from.0] = true;
            let mut shared = vec![];
            for i in (0..=e.from.0).rev() {
                if !trail[i] {
                    continue;
                }
                let known = std::mem::replace(&mut seen[i], true);
                if known {
                    shared.push(NodeId(i))
                }
                if nodes[i].hands_on() && !(known && nodes[i].carries()) {
                    nodes[i].edges.iter().for_each(|e| trail[e.from.0] = true)
                }
            }
            shared
        };
        let origins: Vec<_> = edges.iter().map(origin).collect();
        let mut join = Join {
            fresh: false,
            origins,
            handed: vec![Handed::default()],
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
        let mut all = names[edges[0].from.0].clone();
        let outputs: Vec<_> = edges.iter().map(|e| nodes[e.from.0].output).collect();
        for (i, e) in edges.iter().enumerate().skip(1) {
            let next = &names[e.from.0];
            let shared = all.shared(&[], next);
            join.handed
                .push(self.shared("", nodes[e.from.0].output, shared));
            all = all.joined(next, &outputs[..i], input)
        }
        join.align();
        (join, all)
    }
    async fn graph(
        &mut self,
        model: Arc<GraphContent>,
        loader: &DynamicLoader,
        root: Slot,
        stack: &mut Vec<Name>,
        first: Names,
    ) -> Result<(Graph, Names), Failure> {
        use DecisionNodeKind::{
            CustomNode, DecisionNode, DecisionTableNode, ExpressionNode, FunctionNode, InputNode,
            OutputNode, SwitchNode,
        };
        self.nodes += model.nodes.len();
        Decision::from(model.clone()).validate()?;
        let mut dictionaries = None;
        let history = self.slots.scope();
        let enabled = cache::Links::history_enabled();
        let mut nodes: Vec<Node> = Vec::new();
        let mut shapes = Vec::new();
        let mut names: Vec<Names> = Vec::new();
        let mut terminals = Vec::new();
        let order = Self::topology(&model);
        let links = Self::links(&model, &order);
        let mut into = vec![vec![]; order.len()];
        let mut out = into.clone();
        for (k, link) in links.iter().enumerate() {
            into[link.to].push(k);
            out[link.from].push(k)
        }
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
            let incoming = into[id.0].iter().rev();
            let mut edges: Vec<_> = incoming
                .map(|&k| Edge {
                    from: NodeId(links[k].from),
                    links: vec![k],
                })
                .collect();
            // First-hit arms routed to a common successor are one edge.
            if edges.len() > 1 && edges.iter().all(|e| e.from == edges[0].from) {
                if let Op::Switch(s) = &nodes[edges[0].from.0].op {
                    if s.mode == Mode::Route {
                        let all = edges.iter().flat_map(|e| e.links.iter().copied());
                        edges[0].links = all.collect();
                        edges.truncate(1)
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
            let (join, given_names) = match sources {
                [] if entry => (None, first.clone()),
                [] => (None, Names::new(input)),
                [edge] => (None, names[edge.from.0].clone()),
                _ => {
                    let join = self.join(&nodes, &shapes, &names, sources, input, routed);
                    (Some(join.0), join.1)
                }
            };
            let arg = match &select {
                Some(e) => e.projection().unwrap_or_else(|| self.slots.scope()),
                None => input,
            };
            let projected = select.as_ref().and_then(|e| e.projection());
            let scope_path = projected.and_then(|slot| self.pointer(input, slot));
            let looped = matches!(attrs.execution_mode, TransformExecutionMode::Loop);
            let item = looped.then(|| {
                let item = self.slots.scope();
                let source = |n: &&Node| n.each.is_some_and(|e| e.list == Some(arg));
                nodes.iter().find(source).map_or(item, Node::item_result)
            });
            let mut made = match &select {
                Some(e) if e.source.contains('$') => Names::new(arg),
                Some(e) => {
                    let mut part = Names::new(arg);
                    part.write(&[], &given_names, e.leaks());
                    part
                }
                None => given_names.clone(),
            };
            if let (Some(item), DecisionNode { .. }) = (item, &node.kind) {
                made = Names::new(item)
            }
            let arg_names = made.clone();
            if let Some(nodes) = scope.nodes.as_mut() {
                nodes.items = item.is_some();
                nodes.fields = item.is_none() && !self.slots.references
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
                    Op::Switch(Switch {
                        mode,
                        cases,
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
                    let list = Assign {
                        clash: Target::clash(list.iter().map(|a| &a.target)),
                        reopens: Target::reopen(list.iter().map(|a| &a.target)),
                        list,
                    };
                    self.aliased |= list.reopens && list.aliased();
                    Op::Assign(list)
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
                    let (inputs, rules) = (&content.inputs, &content.rules);
                    let lookup = || {
                        let index = match &model.dt_indexes {
                            Some(known) => Cow::Borrowed(known.get(&node.id)?),
                            None if stack.is_empty() => return None,
                            None => Cow::Owned(TableIndex::build(inputs, rules)?),
                        };
                        Some(Lookup::new(&index, rules.len()))
                    };
                    let mut table = self.table(scope, mode, inputs, outputs, rules, lookup);
                    table.clash =
                        Target::clash(table.outputs.iter().map(|o| &o.target)) || table.scattered();
                    Op::Switch(table)
                }
                DecisionNode { content } => {
                    let child = self
                        .child(&content.key, loader, scope.input, stack, &mut made)
                        .await;
                    if let Child::Linked(g) = &child {
                        value = g.value
                    }
                    Op::Call(child)
                }
                FunctionNode { content } => {
                    self.effects += 1;
                    let (source, old) = match content {
                        FunctionNodeContent::Version1(source) => (source, true),
                        FunctionNodeContent::Version2(content) => (&content.source, false),
                    };
                    let script = self.script(&node.id, source, old);
                    let again = !old && (looped || !stack.is_empty());
                    self.shared_state |=
                        script.lingers() || script.sharing == Sharing::Realm && again;
                    Op::Function(script)
                }
                CustomNode { .. } => {
                    self.effects += 1;
                    self.lent = true;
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
            if out[id.0].is_empty() {
                terminals.push((i, id));
            }
            let path = attrs.output_path.as_ref();
            let each = item.map(|item| {
                let whole = path.is_none_or(|p| !p.is_empty() && !p.contains('.'));
                let list = (!attrs.pass_through || whole)
                    .then(|| path.map_or(output, |p| self.path(output, p)));
                let other =
                    path.filter(|_| attrs.pass_through && attrs.input_field != attrs.output_path);
                let older = other.map(|p| self.path(input, p));
                Each { item, list, older }
            });
            let place = path.filter(|_| item.is_none());

            match &op {
                Op::Assign(list) => {
                    made = Names::new(value);
                    for a in list.iter() {
                        let place = Names::path(&a.target.path);
                        match a.source.plain() {
                            true => made.fill(&place),
                            false => made.write(&place, &arg_names, a.leaks()),
                        }
                    }
                }
                Op::Switch(s) if matches!(s.mode, Mode::First) => {
                    made = Names::new(value);
                    for (i, output) in s.outputs.iter().enumerate() {
                        let mut cells = s.cases.iter().filter_map(|c| c.values.get(i)?.as_ref());
                        if !output.collect && cells.all(|cell| cell.plain()) {
                            made.fill(&Names::path(&output.target.path))
                        }
                    }
                }
                Op::Call(Child::Linked(_)) | Op::Input(None) | Op::Output(None) => {}
                Op::Switch(s) if matches!(s.mode, Mode::Route | Mode::Routes) => {}
                Op::Call(_) => made = arg_names.unknown(value),
                _ => made = Names::new(value),
            }
            let old = item.map_or(&given_names, |_| &arg_names);

            let publish = match place {
                path if attrs.pass_through => {
                    self.patches(path, &op, item.unwrap_or(input), value, output)
                }
                Some(p) if !p.is_empty() => Publish::Wrap(self.path(output, p)),
                _ => Publish::Value,
            };
            let effects = self.effects - prior_effects;
            nodes.push(Node {
                effects,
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
                handed: Handed::default(),
                changes: None,
                scope: scope_path,
            });
            nodes[id.0].handed = self.handed(&nodes[id.0], old, &made);
            let last = &nodes[id.0];
            let changes = self.changed(last);
            names.push(last.names(given_names, arg_names, made, changes.as_deref()));
            let step = |k: &Name| Step::Field(k.as_ref().into());
            nodes[id.0].changes = changes.as_ref().map(|keys| keys.iter().map(step).collect());
            shapes.push(self.shape(&nodes[id.0], routed, &shapes));
        }
        terminals.sort_by_key(|(i, _)| *i);
        let terminals: Vec<_> = terminals.into_iter().map(|(_, id)| id).collect();
        let output = |(i, n): (usize, &Node)| matches!(n.op, Op::Output(_)).then_some(NodeId(i));
        let outputs = nodes.iter().enumerate().filter_map(output);
        let whole = !self.slots.references
            && links.iter().all(|l| l.arms.is_none())
            && outputs
                .chain(terminals.iter().copied())
                .all(|id| id == terminals[0]);
        let mut result = nodes[terminals[0].0].output;
        let mut end = None;
        let mut last = names[terminals[0].0].clone();
        if !whole {
            result = self.slots.scope();
            let open = |&from: &NodeId| Edge {
                from,
                links: vec![],
            };
            let edges: Vec<_> = terminals.iter().map(open).collect();
            let (join, all) = self.join(&nodes, &shapes, &names, &edges, result, routed);
            self.ends |= edges.len() > 1;
            let hands_on = |e: &Edge| nodes[e.from.0].hands_on();
            self.aliased |= edges.len() > 1 && edges.iter().any(hands_on);
            let fresh = edges.len() > 1 || self.slots.references;
            last = all.then(result).renewed();
            end = Some((edges, Join { fresh, ..join }))
        }
        let fields = match terminals.as_slice() {
            [id] if !stack.is_empty() && !self.slots.references => {
                shapes.swap_remove(id.0).unwrap_or_default()
            }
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
        let entry = nodes.iter().position(|n| matches!(n.op, Op::Input(_)));
        let graph = Graph {
            serial: None,
            entry: entry.expect("a graph has one input"),
            into,
            out,
            links,
            courses: Default::default(),
            nodes,
            result,
            value,
            exports,
            end,
            history: false,
        };
        Ok((graph, last))
    }

    fn specialize(&mut self, g: &mut Graph) -> usize {
        let mut removed = 0;
        for n in &mut g.nodes {
            let effects = n.effects;
            if let Some(list) = n.each.and_then(|e| e.list) {
                self.widen(list, n.item_result())
            }
            if let Op::Function(script) = &mut n.op {
                if self.shared_state && !script.old {
                    script.sharing = Sharing::Nothing
                }
                for (name, slot) in script.fields.iter_mut().flatten() {
                    *slot = self.slots.field(n.arg, name)
                }
                if !script.lingers() && !script.draws {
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
                    Op::Custom => true,
                    op => op.expressions().any(scoped),
                };
            removed += effects - n.effects;
        }
        g.history = g.nodes.iter().any(|n| n.needs_history);
        let mut sites = (0..g.nodes.len()).filter(|&i| g.nodes[i].effects > 0);
        let first = sites.next();
        g.serial = first.filter(|_| sites.next().is_some());
        removed
    }
}
