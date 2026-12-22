use super::{Expr, Fault, Projection};
use crate::compiled::{
    access::{Lifetime, Selector, Versions, Write},
    program::*,
};
use crate::{model::*, DecisionGraphValidationError as Invalid};
use ahash::HashMap;
use std::sync::Arc;
use zen_expression::{
    context::location,
    lane::{LaneProgram, SourceInfo},
};
pub(crate) struct GraphPlan {
    pub content: Arc<GraphContent>,
    pub code: Program<Flow>,
    pub edges: Vec<(Id, Id)>,
    pub handles: Vec<Routes>,
    pub input: Id,
    pub degraded: Vec<(String, String)>,
    pub invalid: Option<Invalid>,
    pub history: bool,
    pub linear: Option<Vec<Id>>,
    pub flow: Option<Vec<Id>>,
    pub pure: bool,
    pub hosted: bool,
}
pub(crate) type Stage = Step<Flow>;
pub(crate) struct Flow {
    pub meta: Arc<crate::compiled::trace::graph::Metadata>,
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub incoming: Vec<usize>,
    pub outgoing: Vec<usize>,
    pub schema: Option<Arc<serde_json::Value>>,
    pub transform: Transform,
    pub select: Option<Expr>,
    pub selector: Option<Selector>,
}
#[derive(Default)]
pub(crate) struct Transform {
    pub input_field: Option<Arc<str>>,
    pub output_path: Option<Write>,
    pub iteration: Iteration,
    pub pass_through: bool,
}
impl From<&TransformAttributes> for Transform {
    fn from(t: &TransformAttributes) -> Self {
        Self {
            input_field: t.input_field.clone(),
            output_path: t.output_path.as_ref().map(Write::compile),
            iteration: if t.execution_mode == TransformExecutionMode::Loop {
                Iteration::Each
            } else {
                Iteration::Once
            },
            pass_through: t.pass_through,
        }
    }
}
impl Assignment {
    fn new(id: &str, node: &ExpressionNodeContent) -> Self {
        let fields: Vec<_> = node
            .expressions
            .iter()
            .filter(|e| !e.value.is_empty() && !e.key.is_empty())
            .map(|e| Field {
                id: e.id.clone(),
                path: Write::compile(&e.key),
                value: e.value.clone(),
                history: SourceInfo::reads(&e.value, false).nodes,
            })
            .collect();
        let entries: Vec<_> = fields
            .iter()
            .map(|e| (e.path.key.as_ref(), e.value.as_ref()))
            .collect();
        let labels: Vec<_> = fields
            .iter()
            .map(|e| location(&[id, &e.path.key]))
            .collect();
        let assembled = fields.iter().enumerate().any(|(i, e)| {
            fields[..i].iter().any(|p| {
                e.path
                    .key
                    .strip_prefix(p.path.key.as_ref())
                    .is_some_and(|s| s.starts_with('.'))
            })
        });
        let code = if assembled {
            LaneProgram::compile_object(&entries, &labels)
        } else {
            LaneProgram::compile_many_located(&entries, true, &labels)
        };
        let projection = code
            .map(|c| Projection::new(fields.iter().map(|e| e.path.clone()).collect(), c))
            .map_err(Fault);
        Self {
            repeated: fields
                .iter()
                .enumerate()
                .any(|(i, e)| fields[..i].iter().any(|f| f.path.key == e.path.key)),
            fields,
            projection,
            assembled,
        }
    }
}
impl TryFrom<&Arc<GraphContent>> for GraphPlan {
    type Error = Invalid;
    fn try_from(graph: &Arc<GraphContent>) -> Result<Self, Invalid> {
        let code = Self::compile(graph.clone());
        code.valid()?;
        Ok(code)
    }
}
impl GraphPlan {
    pub fn valid(&self) -> Result<(), Invalid> {
        match &self.invalid {
            None => Ok(()),
            Some(e) => Err(match e {
                Invalid::InvalidInputCount(n) => Invalid::InvalidInputCount(*n),
                Invalid::InvalidOutputCount(n) => Invalid::InvalidOutputCount(*n),
                Invalid::CyclicGraph => Invalid::CyclicGraph,
                Invalid::MissingNode(s) => Invalid::MissingNode(s.clone()),
            }),
        }
    }
    pub fn compile(content: Arc<GraphContent>) -> Self {
        crate::compiled::diagnostics::COMPILES
            .set(crate::compiled::diagnostics::compilations() + 1);
        use DecisionNodeKind::*;
        let ids: HashMap<_, _> = content
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_ref(), Id(i)))
            .collect();
        let mut inputs = Vec::new();
        let mut history = false;
        let mut degraded = Vec::new();
        let mut hosted = false;
        let steps = content
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let id = &node.id;
                let mut transform = Transform::default();
                let mut schema = None;
                let op = match &node.kind {
                    InputNode { content } => {
                        inputs.push(Id(i));
                        schema = content.schema.clone();
                        Instruction::Bind(Port::Input)
                    }
                    OutputNode { content } => {
                        schema = content.schema.clone();
                        Instruction::Bind(Port::Output)
                    }
                    ExpressionNode { content: c } => {
                        transform = (&c.transform_attributes).into();
                        let expr = Assignment::new(id, c);
                        history |= expr.fields.iter().any(|f| f.history);
                        if let Err(e) = &expr.projection {
                            if !expr.fields.is_empty() {
                                degraded.push((id.to_string(), e.to_string()))
                            }
                        }
                        Instruction::Assign(expr)
                    }
                    DecisionTableNode { content: c } => {
                        transform = (&c.transform_attributes).into();
                        let switch = Switch::graph(id, c);
                        history |= switch.history();
                        Instruction::Switch(switch)
                    }
                    DecisionNode { content: c } => {
                        history = true;
                        transform = (&c.transform_attributes).into();
                        Instruction::Call(ProgramId(c.key.clone()))
                    }
                    SwitchNode { content: c } => {
                        let rules = c
                            .statements
                            .iter()
                            .map(|s| {
                                let mut tests = vec![];
                                if !s.condition.is_empty() {
                                    let test = Expr::new(&s.condition, &[id, &s.id]);
                                    history |= test.history;
                                    if let Err(why) = &test.code {
                                        degraded.push((id.to_string(), why.to_string()))
                                    }
                                    tests.push((FieldId(0), test));
                                }
                                Rule {
                                    id: Some(s.id.clone()),
                                    tests,
                                    writes: vec![],
                                }
                            })
                            .collect();
                        Instruction::Switch(Switch::branches(
                            Dispatch::Route {
                                first: c.hit_policy == SwitchStatementHitPolicy::First,
                            },
                            vec![],
                            rules,
                        ))
                    }
                    FunctionNode { content: f } => {
                        let mut script = f.clone();
                        if let FunctionNodeContent::Version2(v) = &mut script {
                            v.source = content
                                .stripped_functions
                                .as_ref()
                                .and_then(|m| m.get(&v.source).cloned())
                                .unwrap_or_else(|| {
                                    crate::nodes::function::v2::strip::TypeStripper::strip(
                                        &v.source,
                                    )
                                });
                        }
                        Instruction::Host(HostCall::JavaScript(script))
                    }
                    CustomNode { content } => Instruction::Host(HostCall::Custom(content.clone())),
                };
                if matches!(op, Instruction::Host(_)) {
                    hosted = true;
                    history = true;
                }
                let select = transform
                    .input_field
                    .as_ref()
                    .map(|s| Expr::new(s, &[id, "input"]));
                history |= select.as_ref().is_some_and(|e| e.history);
                let selector = select
                    .as_ref()
                    .and_then(|e| e.code.as_ref().ok()?.path())
                    .map(Selector::new);
                let path = select.as_ref().and_then(|e| e.code.as_ref().ok()?.path());
                let meta = Arc::new(crate::compiled::trace::graph::Metadata::compile(
                    id, &node.name, &op, &transform, path,
                ));
                let binding = Flow {
                    meta,
                    id: id.clone(),
                    name: node.name.clone(),
                    incoming: vec![],
                    outgoing: vec![],
                    schema,
                    transform,
                    select,
                    selector,
                };
                Step {
                    binding,
                    op,
                    label: location(&[id]),
                    access: Versions::default(),
                }
            })
            .collect();
        let mut code = Program {
            steps,
            inputs: Default::default(),
        };
        let mut invalid = None;
        let mut edges = Vec::new();
        for e in &content.edges {
            let Some(&s) = ids.get(e.source_id.as_ref()) else {
                invalid = Some(Invalid::MissingNode(e.source_id.to_string()));
                break;
            };
            let Some(&t) = ids.get(e.target_id.as_ref()) else {
                invalid = Some(Invalid::MissingNode(e.target_id.to_string()));
                break;
            };
            code[s].binding.outgoing.push(edges.len());
            code[t].binding.incoming.push(edges.len());
            edges.push((s, t));
        }
        let input = inputs.first().copied().unwrap_or(Id(0));
        if invalid.is_none() {
            if inputs.len() != 1 {
                invalid = Some(Invalid::InvalidInputCount(inputs.len() as u32))
            } else if Self::cyclic(&code, &edges) {
                invalid = Some(Invalid::CyclicGraph)
            }
        }
        let linear = if invalid.is_none() {
            Self::chain(input, &code, &edges)
        } else {
            None
        };
        for step in &mut code.steps {
            let s = &step.binding;
            let mut access = Versions::new(s.incoming.iter().rev().map(|&i| edges[i].0).collect());
            if s.outgoing.is_empty() {
                access.lifetime = Lifetime::Retained
            } else if history || linear.is_none() {
                access.lifetime = Lifetime::Observable
            }
            step.access = access;
        }
        let handles = edges
            .iter()
            .zip(&content.edges)
            .map(
                |(&(id, _), edge)| match (&code[id].op, &edge.source_handle) {
                    (Instruction::Switch(s), Some(handle)) if code[id].routes() => s
                        .rules
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.id.as_ref() == Some(handle))
                        .map(|(i, _)| i)
                        .collect(),
                    _ => Routes::new(),
                },
            )
            .collect();
        let mut program = Self {
            content,
            code,
            edges,
            handles,
            input,
            degraded,
            invalid,
            history,
            linear,
            flow: None,
            pure: false,
            hosted,
        };
        program.flow = program.field_order();
        if let Some(order) = program.flow.as_ref().or(program.linear.as_ref()) {
            program.code.schedule(order);
        }
        program.pure = program.flow.is_some()
            && program.code.steps.iter().all(|s| match &s.op {
                Instruction::Assign(a) => {
                    a.projection.as_ref().is_ok_and(|p| !p.code.program().draws)
                }
                _ => true,
            });
        program
    }
    fn cyclic(code: &Program<Flow>, edges: &[(Id, Id)]) -> bool {
        let mut counts: Vec<_> = code
            .steps
            .iter()
            .map(|s| s.binding.incoming.len())
            .collect();
        let mut ready: Vec<_> = (0..counts.len())
            .filter(|&i| counts[i] == 0)
            .map(Id)
            .collect();
        let mut n = 0;
        while let Some(i) = ready.pop() {
            n += 1;
            for &e in &code[i].binding.outgoing {
                let j = edges[e].1;
                counts[j.0] -= 1;
                if counts[j.0] == 0 {
                    ready.push(j)
                }
            }
        }
        n != code.steps.len()
    }
    fn chain(mut i: Id, code: &Program<Flow>, edges: &[(Id, Id)]) -> Option<Vec<Id>> {
        let mut order = vec![];
        loop {
            let step = &code[i];
            order.push(i);
            if step.routes() {
                return None;
            }
            if step.binding.outgoing.is_empty()
                || matches!(step.op, Instruction::Bind(Port::Output))
            {
                return Some(order);
            }
            let [edge] = step.binding.outgoing.as_slice() else {
                return None;
            };
            i = edges[*edge].1;
            if code[i].binding.incoming.len() != 1 {
                return None;
            }
        }
    }
    // A version can be carried as fields until an operation observes the
    // container itself. Resolve disjoint fan-in statically in edge order.
    fn field_order(&self) -> Option<Vec<Id>> {
        if self.invalid.is_some() {
            return None;
        }
        let mut remaining: Vec<_> = self
            .code
            .steps
            .iter()
            .map(|s| s.binding.incoming.len())
            .collect();
        let mut order = Vec::new();
        let mut ready = vec![self.input];
        let mut draws = false;
        let mut calls = false;
        while let Some(i) = ready.pop() {
            let s = &self.code[i];
            let v = &s.access;
            if s.binding.outgoing.is_empty() && order.len() + 1 != self.code.steps.len() {
                return None;
            }
            if v.inputs.len() > 1 {
                let mut roots = ahash::HashSet::default();
                for &j in &v.inputs {
                    if self.code[j].binding.transform.iteration == Iteration::Each {
                        return None;
                    }
                    let Instruction::Assign(expr) = &self.code[j].op else {
                        return None;
                    };
                    for f in &expr.fields {
                        if !roots.insert(f.path.root()) {
                            return None;
                        }
                    }
                }
            }
            let t = &s.binding.transform;
            if t.iteration == Iteration::Each {
                if t.pass_through || v.inputs != [self.input] || s.binding.selector.is_none() {
                    return None;
                }
            } else if t.input_field.is_some() || t.output_path.is_some() || t.pass_through {
                return None;
            }
            match &s.op {
                Instruction::Bind(Port::Input) if s.binding.schema.is_none() => {}
                Instruction::Bind(Port::Output)
                    if s.binding.schema.is_none() && s.binding.outgoing.is_empty() => {}
                Instruction::Assign(expr) => {
                    let p = expr.projection.as_ref().ok()?.code.program();
                    if expr.assembled
                        || expr.repeated
                        || expr.fields.is_empty()
                        || p.writes_env
                        || expr.fields.iter().any(|f| {
                            f.history || f.path.parts().iter().any(|k| k.as_ref() == "$nodes")
                        })
                    {
                        return None;
                    }
                    draws |= p.draws;
                }
                Instruction::Call(_) => calls = true,
                _ => return None,
            }
            order.push(i);
            for &e in s.binding.outgoing.iter().rev() {
                let target = self.edges[e].1;
                remaining[target.0] -= 1;
                if remaining[target.0] == 0 {
                    ready.push(target);
                }
            }
        }
        if order.len() != self.code.steps.len()
            || order.len() <= 1
            || (draws
                && (calls
                    || order
                        .iter()
                        .filter(|&&i| matches!(self.code[i].op, Instruction::Assign(_)))
                        .count()
                        > 1
                    || self.linear.is_none()
                    || self
                        .code
                        .steps
                        .iter()
                        .any(|s| s.binding.transform.iteration == Iteration::Each)))
        {
            return None;
        }
        let last = *order.last()?;
        if matches!(self.code[last].op, Instruction::Bind(Port::Output))
            && self.code[last].access.inputs.contains(&self.input)
        {
            return None;
        }
        Some(order)
    }
}

impl Stage {
    pub fn routes(&self) -> bool {
        matches!(
            self.op,
            Instruction::Switch(Switch {
                mode: Dispatch::Route { .. },
                ..
            })
        )
    }
}
