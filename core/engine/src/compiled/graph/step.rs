use crate::compiled::content::Content;
use crate::compiled::graph::plan::refusal::Hosted;
use crate::compiled::graph::schedule::Replay;
use crate::compiled::graph::{CompiledGraph, Invalid};
use crate::compiled::host::graph::graph::DecisionGraph;
use crate::compiled::pinning::Located;
use crate::compiled::table::{Table, TableIr};
use crate::decision_graph::schema_dict;
use crate::model::DecisionNodeKind;
use std::sync::{Arc, OnceLock};
use zen_expression::lane::{LaneProgram, Programs, Reads, SourceInfo};
use zen_expression::ExpressionKind;
use zen_types::decision::{
    CustomNodeContent, DecisionNode, DecisionNodeContent, DecisionTableContent,
    ExpressionNodeContent, FunctionNodeContent, SwitchStatementHitPolicy, TransformAttributes,
    TransformExecutionMode,
};
use zen_types::path::DotPath;

pub(super) enum Body {
    Expression {
        program: Box<LaneProgram>,
        empty: Box<[bool]>,
        entries: Box<[(Arc<str>, Arc<str>)]>,
        fragments: Box<[Arc<str>]>,
        overlapping: bool,
        opaque: bool,
        keys: Arc<[Arc<str>]>,
    },
    Table(Box<Table>),
    Invalid(Arc<str>),
}

pub(super) struct Transform {
    pub(super) input_field: Option<(LaneProgram, Arc<str>)>,
    pub(super) base: Option<Arc<str>>,
    pub(super) looped: bool,
    pub(super) output_path: Option<Arc<str>>,
    pub(super) pass_through: bool,
}

pub(super) enum Kind {
    Input,
    Output,
    Switch {
        first: bool,
        conditions: Box<[(Arc<str>, Condition)]>,
    },
    Node {
        body: Body,
        transform: Box<Transform>,
    },
    Host(External),
    Fail(Arc<str>),
}

pub(super) enum External {
    Function(FunctionNodeContent),
    Decision(DecisionNodeContent),
    Custom(CustomNodeContent),
}

impl External {
    pub(super) fn hosted(&self) -> Hosted {
        match self {
            External::Function(_) => Hosted::Function,
            External::Decision(_) => Hosted::Decision,
            External::Custom(_) => Hosted::Custom,
        }
    }
}

pub(super) enum Condition {
    Always,
    Invalid(Arc<str>),
    Program(Box<LaneProgram>),
}

pub(super) struct Slot {
    pub(super) node: Arc<DecisionNode>,
    step: OnceLock<Step>,
    subdecision: bool,
    preceding_index: Option<crate::nodes::decision_table::index::TableIndex>,
}

impl Slot {
    pub(super) fn shared_writes(&self) -> bool {
        // Avoid compiling ordinary expressions on otherwise lazy branches.
        let candidate = match &self.node.kind {
            DecisionNodeKind::ExpressionNode { content } => {
                content
                    .expressions
                    .iter()
                    .any(|e| e.key.contains('.') || e.value.contains('='))
                    || content
                        .transform_attributes
                        .input_field
                        .as_deref()
                        .is_some_and(|s| s.contains('='))
            }
            DecisionNodeKind::SwitchNode { content } => {
                content.statements.iter().any(|s| s.condition.contains('='))
            }
            DecisionNodeKind::DecisionTableNode { content } => {
                content
                    .transform_attributes
                    .input_field
                    .as_deref()
                    .is_some_and(|s| s.contains('='))
                    || content
                        .inputs
                        .iter()
                        .any(|i| i.field.as_deref().is_some_and(|s| s.contains('=')))
                    || content
                        .rules
                        .iter()
                        .any(|r| r.values().any(|s| s.contains('=')))
            }
            _ => false,
        };
        candidate && self.step().shared_writes
    }

    pub(super) fn step(&self) -> &Step {
        self.step.get_or_init(|| {
            let mut step = CompiledGraph::step(&self.node);
            if let (
                index,
                Kind::Node {
                    body: Body::Table(table),
                    ..
                },
                DecisionNodeKind::DecisionTableNode { content },
            ) = (&self.preceding_index, &mut step.kind, &self.node.kind)
            {
                if self.subdecision {
                    table.bind_index(content, index.as_ref())
                }
            }
            step
        })
    }
}

pub(super) struct Step {
    pub(super) node: Arc<DecisionNode>,
    pub(super) kind: Kind,
    pub(super) nodes: bool,
    pub(super) root: bool,
    pub(super) schema: bool,
    pub(super) shared_writes: bool,
    pub(super) sites: Vec<Option<Arc<str>>>,
    pub(super) dynamic: bool,
    programs: OnceLock<Arc<Programs>>,
    pub(super) item_keys: OnceLock<Option<Arc<[Arc<str>]>>>,
    pub(super) results: OnceLock<Option<Arc<crate::compiled::trace::batch::ResultKeys>>>,
}

impl Step {
    pub(super) fn programs(&self) -> &Arc<Programs> {
        self.programs.get_or_init(|| {
            let mut sources: Vec<(&str, ExpressionKind)> = Vec::new();
            match &self.node.kind {
                DecisionNodeKind::ExpressionNode { content } => {
                    sources.extend(
                        content
                            .expressions
                            .iter()
                            .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                            .map(|e| (e.value.as_ref(), ExpressionKind::Standard)),
                    );
                    sources.extend(
                        content
                            .transform_attributes
                            .input_field
                            .iter()
                            .map(|f| (f.as_ref(), ExpressionKind::Standard)),
                    );
                }
                DecisionNodeKind::DecisionTableNode { content } => {
                    for rule in content.rules.iter() {
                        for input in content.inputs.iter() {
                            if let Some(cell) = rule.get(&input.id).filter(|c| !c.is_empty()) {
                                let kind = match input.field.is_some() {
                                    true => ExpressionKind::Unary,
                                    false => ExpressionKind::Standard,
                                };
                                sources.push((cell.as_ref(), kind));
                            }
                        }
                        for output in content.outputs.iter() {
                            if let Some(cell) = rule.get(&output.id).filter(|c| !c.is_empty()) {
                                sources.push((cell.as_ref(), ExpressionKind::Standard));
                            }
                        }
                    }
                    sources.extend(
                        content
                            .inputs
                            .iter()
                            .filter_map(|i| i.field.as_deref())
                            .map(|f| (f, ExpressionKind::Standard)),
                    );
                    sources.extend(
                        content
                            .transform_attributes
                            .input_field
                            .iter()
                            .map(|f| (f.as_ref(), ExpressionKind::Standard)),
                    );
                }
                DecisionNodeKind::DecisionNode { content } => {
                    sources.extend(
                        content
                            .transform_attributes
                            .input_field
                            .iter()
                            .map(|f| (f.as_ref(), ExpressionKind::Standard)),
                    );
                }
                DecisionNodeKind::SwitchNode { content } => {
                    sources.extend(
                        content
                            .statements
                            .iter()
                            .filter(|s| !s.condition.is_empty())
                            .map(|s| (s.condition.as_ref(), ExpressionKind::Standard)),
                    );
                }
                _ => {}
            }
            Arc::new(Programs::compile(sources))
        })
    }
}

impl Step {
    pub(super) fn label(&self) -> &'static str {
        match &self.node.kind {
            DecisionNodeKind::InputNode { .. } => "input",
            DecisionNodeKind::OutputNode { .. } => "output",
            DecisionNodeKind::SwitchNode { .. } => "switch",
            DecisionNodeKind::ExpressionNode { .. } => "expression",
            DecisionNodeKind::DecisionTableNode { .. } => "table",
            DecisionNodeKind::FunctionNode { .. } => "function",
            DecisionNodeKind::DecisionNode { .. } => "decision",
            DecisionNodeKind::CustomNode { .. } => "custom",
        }
    }
}

impl CompiledGraph {
    pub(super) fn compile(content: &Content) -> Result<Self, Invalid> {
        crate::compiled::switches::SWITCHES.compiled();
        let graph = DecisionGraph::build_graph(content).map_err(Invalid::Build)?;
        DecisionGraph::validate_graph(&graph).map_err(Invalid::Validation)?;

        let mut dictionaries = false;
        let mut steps: Vec<Option<Slot>> = Vec::new();
        let mut tables = ahash::HashMap::default();
        for nid in graph.node_indices() {
            let node = graph[nid].clone();
            dictionaries |= Self::dictionary(&node);
            let index = nid.index();
            if steps.len() <= index {
                steps.resize_with(index + 1, || None);
            }
            let preceding_index = match &graph[nid].kind {
                DecisionNodeKind::DecisionTableNode { content } => {
                    use crate::nodes::decision_table::index::TableIndex;
                    tables
                        .insert(node.id.clone(), content)
                        .and_then(|previous| TableIndex::build(&previous.inputs, &previous.rules))
                }
                _ => None,
            };
            steps[index] = Some(Slot {
                subdecision: content.subdecision,
                preceding_index,
                node,
                step: OnceLock::new(),
            });
        }

        let root = Arc::new(Replay::new(&graph).segment(&[], Default::default()));
        Ok(Self {
            graph,
            steps,
            root,
            dictionaries,
            plan: OnceLock::new(),
            template: OnceLock::new(),
            layouts: Default::default(),
        })
    }

    fn transform(
        node: &str,
        attributes: &TransformAttributes,
    ) -> Result<(Transform, Vec<Arc<str>>), String> {
        let input_field = attributes
            .input_field
            .as_ref()
            .map(|f| {
                LaneProgram::located(f, ExpressionKind::Standard, Located::input(node))
                    .map(|p| (p, f.clone()))
                    .map_err(|e| e.to_string())
            })
            .transpose()?;
        let looped = matches!(attributes.execution_mode, TransformExecutionMode::Loop);
        let base = input_field
            .as_ref()
            .filter(|_| !looped)
            .and_then(|(program, _)| program.path().map(Arc::from));
        Ok((
            Transform {
                input_field,
                base,
                looped,
                output_path: attributes.output_path.clone(),
                pass_through: attributes.pass_through,
            },
            attributes.input_field.iter().cloned().collect(),
        ))
    }

    fn expression_kind(
        node: &str,
        content: &ExpressionNodeContent,
        sources: &mut Vec<Arc<str>>,
    ) -> Result<Kind, String> {
        let entries: Box<[(Arc<str>, Arc<str>)]> = content
            .expressions
            .iter()
            .filter(|e| !e.key.is_empty() && !e.value.is_empty())
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        sources.extend(entries.iter().map(|(_, v)| v.clone()));
        // A reference through $ can observe an earlier output as a whole.
        // Preserve boundaries for those programs, including computed keys.
        let opaque = entries.iter().any(|(_, source)| {
            source.contains('$')
                && (SourceInfo::reads_dollar(source) || SourceInfo::reads_root(source))
        });
        let keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_ref()).collect();
        let (transform, extra) = Self::transform(node, &content.transform_attributes)?;
        // Loop traces capture one result per declared expression for each item.
        // Expanding object fields would break that correspondence.
        let expandable = !transform.looped && !opaque && !Self::overlapping(&keys);
        let mut expanded: Vec<(Arc<str>, Arc<str>, Arc<str>)> = Vec::with_capacity(entries.len());
        for (key, source) in entries.iter() {
            let flat = expandable && !SourceInfo::draws(source);
            match flat {
                true => Self::expand(key, source, source, &mut expanded),
                false => expanded.push((key.clone(), source.clone(), source.clone())),
            }
        }
        let refs: Vec<(&str, &str)> = expanded
            .iter()
            .map(|(k, _, v)| (k.as_ref(), v.as_ref()))
            .collect();
        let labels: Vec<u64> = expanded
            .iter()
            .map(|(key, _, _)| Located::expression(node, key))
            .collect();
        let keys: Vec<&str> = expanded.iter().map(|(key, _, _)| key.as_ref()).collect();
        let overlapping = Self::overlapping(&keys);
        let program = if overlapping {
            LaneProgram::compile_object(&refs, &labels)
        } else {
            LaneProgram::compile_many_located(&refs, true, &labels)
        };
        let program = match program {
            Ok(program) => program,
            Err(e) if transform.looped => {
                return Ok(Kind::Node {
                    body: Body::Invalid(Arc::from(e.to_string())),
                    transform: Box::new(transform),
                })
            }
            Err(e) => return Err(e.to_string()),
        };
        let empty: Box<[bool]> = expanded
            .iter()
            .map(|(_, _, fragment)| fragment.trim() == "{}")
            .collect();
        let fragments: Box<[Arc<str>]> = expanded
            .iter()
            .map(|(_, _, fragment)| fragment.clone())
            .collect();
        let entries: Box<[(Arc<str>, Arc<str>)]> = expanded
            .into_iter()
            .map(|(key, source, _)| (key, source))
            .collect();
        sources.extend(extra);
        Ok(Kind::Node {
            transform: Box::new(transform),
            body: Body::Expression {
                program: Box::new(program),
                keys: entries.iter().map(|(k, _)| k.clone()).collect(),
                entries,
                fragments,
                empty,
                overlapping,
                opaque,
            },
        })
    }

    pub(super) fn overlapping(keys: &[&str]) -> bool {
        keys.iter().enumerate().any(|(at, a)| {
            a.split('.').any(str::is_empty)
                || keys[at + 1..].iter().any(|b| DotPath::overlaps(a, b))
        })
    }

    fn reads(sources: &[Arc<str>], unary: bool) -> Reads {
        let mut seen: ahash::HashSet<&str> = ahash::HashSet::default();
        let mut reads = Reads::default();
        for source in sources {
            if reads.root {
                break;
            }
            if seen.insert(source) {
                let found = SourceInfo::reads(source, unary);
                reads.root |= found.root;
                reads.nodes |= found.nodes;
            }
        }
        reads
    }

    fn table_kind(
        node: &str,
        content: &DecisionTableContent,
        sources: &mut Vec<Arc<str>>,
        cells: &mut Vec<Arc<str>>,
    ) -> Result<Kind, String> {
        for rule in content.rules.iter() {
            for input in content.inputs.iter() {
                if let Some(cell) = rule.get(&input.id) {
                    match input.field.is_some() {
                        true => cells.push(cell.clone()),
                        false if !cell.trim().is_empty() && !SourceInfo::parses(cell, false) => {}
                        false => sources.push(cell.clone()),
                    }
                }
            }
            for output in content.outputs.iter() {
                sources.extend(rule.get(&output.id).cloned());
            }
        }
        sources.extend(content.inputs.iter().filter_map(|i| i.field.clone()));
        let (transform, extra) = match Self::transform(node, &content.transform_attributes) {
            Ok(transform) => transform,
            Err(why) => return Ok(Kind::Fail(Arc::from(why))),
        };
        let body = match Table::compile(TableIr::graph(content).at(node)) {
            Ok(table) => Body::Table(Box::new(table.order_fields(content))),
            Err(e) if transform.looped => Body::Invalid(Arc::from(e)),
            Err(e) => return Err(e),
        };
        sources.extend(extra);
        Ok(Kind::Node {
            body,
            transform: Box::new(transform),
        })
    }

    fn dictionary(node: &DecisionNode) -> bool {
        let schema = match &node.kind {
            DecisionNodeKind::InputNode { content } => content.schema.as_deref(),
            DecisionNodeKind::OutputNode { content } => content.schema.as_deref(),
            _ => None,
        };
        schema.is_some_and(schema_dict::schema_references_dictionary)
    }

    fn step(node: &Arc<DecisionNode>) -> Step {
        let mut sources: Vec<Arc<str>> = Vec::new();
        let mut cells: Vec<Arc<str>> = Vec::new();
        let kind = match &node.kind {
            DecisionNodeKind::InputNode { .. } => Kind::Input,
            DecisionNodeKind::OutputNode { .. } => Kind::Output,
            DecisionNodeKind::SwitchNode { content } => {
                let conditions = content
                    .statements
                    .iter()
                    .map(|s| {
                        sources.push(s.condition.clone());
                        let condition = match s.condition.is_empty() {
                            true => Condition::Always,
                            false => LaneProgram::located(
                                &s.condition,
                                ExpressionKind::Standard,
                                Located::statement(&node.id, &s.id),
                            )
                            .map(|p| Condition::Program(Box::new(p)))
                            .unwrap_or_else(|e| Condition::Invalid(Arc::from(e.to_string()))),
                        };
                        (s.id.clone(), condition)
                    })
                    .collect();
                Kind::Switch {
                    first: matches!(content.hit_policy, SwitchStatementHitPolicy::First),
                    conditions,
                }
            }
            DecisionNodeKind::ExpressionNode { content } => {
                Self::expression_kind(&node.id, content, &mut sources)
                    .unwrap_or_else(|why| Kind::Fail(Arc::from(why)))
            }
            DecisionNodeKind::DecisionTableNode { content } => {
                Self::table_kind(&node.id, content, &mut sources, &mut cells)
                    .unwrap_or_else(|why| Kind::Fail(Arc::from(why)))
            }
            DecisionNodeKind::FunctionNode { content } => {
                Kind::Host(External::Function(content.clone()))
            }
            DecisionNodeKind::DecisionNode { content } => {
                Kind::Host(External::Decision(content.clone()))
            }
            DecisionNodeKind::CustomNode { content } => {
                Kind::Host(External::Custom(content.clone()))
            }
        };
        let mut kind = kind;
        if let Kind::Node { body, transform } = &mut kind {
            if let Some(base) = transform.base.clone() {
                let mappable = match &*body {
                    Body::Expression { program, .. } => program
                        .program()
                        .reads()
                        .all(|key| Self::rebased(&base, key).is_some()),
                    Body::Table(_) | Body::Invalid(_) => false,
                };
                if !mappable {
                    transform.base = None;
                }
            }
        }
        let mut programs: Vec<&LaneProgram> = Vec::new();
        match &kind {
            Kind::Switch { conditions, .. } => {
                programs.extend(conditions.iter().filter_map(|(_, c)| match c {
                    Condition::Program(p) => Some(p.as_ref()),
                    _ => None,
                }))
            }
            Kind::Node { body, transform } => {
                match body {
                    Body::Expression { program, .. } => programs.push(program),
                    Body::Table(table) => programs.extend(table.programs()),
                    Body::Invalid(_) => {}
                }
                programs.extend(transform.input_field.iter().map(|(p, _)| p));
            }
            Kind::Input | Kind::Output | Kind::Host(_) | Kind::Fail(_) => {}
        }
        let base = match &kind {
            Kind::Node { transform, .. } => transform.base.clone(),
            _ => None,
        };
        let input_sites = match &kind {
            Kind::Node { transform, .. } => transform.input_field.iter().count(),
            _ => 0,
        };
        let body_programs = programs.len() - input_sites;
        let programs = match base {
            Some(_) => &programs[..body_programs],
            None => &programs[..],
        };
        let sites: Vec<Option<Arc<str>>> = programs
            .iter()
            .enumerate()
            .flat_map(|(index, p)| {
                let base = base.as_deref().filter(|_| index < body_programs);
                p.program().read_sites().map(move |k| {
                    k.map(|key| match base {
                        Some(base) => Self::rebased(base, key).unwrap_or_else(|| Arc::from(key)),
                        None => Arc::from(key),
                    })
                })
            })
            .collect();
        let dynamic = programs.iter().any(|p| p.program().has_dynamic_scope());
        let schema = match &node.kind {
            DecisionNodeKind::InputNode { content } => content.schema.is_some(),
            DecisionNodeKind::OutputNode { content } => content.schema.is_some(),
            _ => false,
        };
        let reads = match Self::reads(&sources, false) {
            reads if reads.root => reads,
            reads => {
                let cells = Self::reads(&cells, true);
                Reads {
                    root: cells.root,
                    nodes: reads.nodes || cells.nodes,
                }
            }
        };
        Step {
            shared_writes: programs.iter().any(|p| p.program().shared_writes),
            node: node.clone(),
            programs: OnceLock::new(),
            item_keys: OnceLock::new(),
            results: OnceLock::new(),
            nodes: matches!(kind, Kind::Host(_)) || reads.nodes,
            root: match &kind {
                Kind::Node {
                    body: Body::Expression { program, .. },
                    transform,
                } => {
                    program
                        .program()
                        .keys
                        .iter()
                        .any(|k| k == "$" || k.starts_with("$."))
                        || transform
                            .input_field
                            .as_ref()
                            .is_some_and(|(_, source)| SourceInfo::reads_root(source))
                }
                _ => reads.root,
            },
            schema,
            sites,
            dynamic,
            kind,
        }
    }

    fn expand(
        key: &Arc<str>,
        origin: &Arc<str>,
        source: &str,
        out: &mut Vec<(Arc<str>, Arc<str>, Arc<str>)>,
    ) {
        match LaneProgram::object_fields(source).filter(|fields| !fields.is_empty()) {
            Some(fields) => {
                for (field, fragment) in fields.into_iter().rev() {
                    Self::expand(&Arc::from(format!("{key}.{field}")), origin, &fragment, out);
                }
            }
            None => out.push((key.clone(), origin.clone(), Arc::from(source))),
        }
    }

    pub(super) fn rebased(base: &str, key: &str) -> Option<Arc<str>> {
        if key.starts_with("$nodes") {
            return Some(Arc::from(key));
        }
        match key.strip_prefix('$') {
            Some("") => Some(Arc::from(base)),
            Some(rest) if rest.starts_with('.') => Some(Arc::from(format!("{base}{rest}"))),
            Some(_) => None,
            None => Some(Arc::from(format!("{base}.{key}"))),
        }
    }
}
