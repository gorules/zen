use super::{table::Table, Expr, Projection};
use crate::compiled::access::{Lifetime, Versions};
use crate::{model::*, DecisionGraphValidationError as Invalid};
use ahash::HashMap;
use std::sync::Arc;
use zen_expression::{context::location, lane::LaneProgram};

pub(crate) type Id = usize;
pub(crate) struct Program {
    pub content: Arc<GraphContent>,
    pub steps: Vec<Step>,
    pub edges: Vec<(Id, Id)>,
    pub input: Id,
    pub degraded: Vec<(String, String)>,
    pub invalid: Option<Invalid>,
    pub history: bool,
    pub linear: Option<Vec<Id>>,
    pub flow: Option<Vec<Id>>,
    pub versions: Vec<Versions>,
    pub pure: bool,
}
pub(crate) struct Step {
    pub node: Arc<DecisionNode>,
    pub incoming: Vec<usize>,
    pub outgoing: Vec<usize>,
    pub transform: TransformAttributes,
    pub select: Option<Expr>,
    pub selector: Option<crate::compiled::access::Selector>,
    pub op: Op,
    pub label: u64,
}
pub(crate) enum Op {
    Input,
    Output,
    Project(Expressions),
    Table(Table),
    Switch(Vec<Option<Expr>>),
    Call,
    Host,
}
pub(crate) struct Expressions {
    pub fields: Vec<Expression>,
    pub projection: Result<Projection, String>,
    pub assembled: bool,
    pub repeated: bool,
}
impl Expressions {
    fn new(id: &str, node: &ExpressionNodeContent) -> Self {
        let fields: Vec<_> = node
            .expressions
            .iter()
            .filter(|e| !e.value.is_empty() && !e.key.is_empty())
            .cloned()
            .collect();
        let entries: Vec<_> = fields
            .iter()
            .map(|e| (e.key.as_ref(), e.value.as_ref()))
            .collect();
        let labels: Vec<_> = fields.iter().map(|e| location(&[id, &e.key])).collect();
        let assembled = fields.iter().enumerate().any(|(i, e)| {
            fields[..i].iter().any(|p| {
                e.key
                    .strip_prefix(p.key.as_ref())
                    .is_some_and(|s| s.starts_with('.'))
            })
        });
        let code = if assembled {
            LaneProgram::compile_object(&entries, &labels)
        } else {
            LaneProgram::compile_many_located(&entries, true, &labels)
        };
        let projection = code
            .map(|c| Projection::new(fields.iter().map(|e| e.key.clone()).collect(), c))
            .map_err(|e| e.to_string());
        Self {
            repeated: fields
                .iter()
                .enumerate()
                .any(|(i, e)| fields[..i].iter().any(|f| f.key == e.key)),
            fields,
            projection,
            assembled,
        }
    }
}
impl Program {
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
            .map(|(i, n)| (n.id.as_ref(), i))
            .collect();
        let mut inputs = Vec::new();
        let mut history = false;
        let mut degraded = Vec::new();
        let mut steps: Vec<_> = content
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let id = &node.id;
                let mut transform = TransformAttributes::default();
                let op = match &node.kind {
                    InputNode { .. } => {
                        inputs.push(i);
                        Op::Input
                    }
                    OutputNode { .. } => Op::Output,
                    ExpressionNode { content: c } => {
                        transform = c.transform_attributes.clone();
                        let expr = Expressions::new(id, c);
                        history |= expr
                            .fields
                            .iter()
                            .any(|f| f.value.contains("$nodes") || f.value.contains("$root"));
                        if let Err(e) = &expr.projection {
                            if !expr.fields.is_empty() {
                                degraded.push((id.to_string(), e.clone()))
                            }
                        }
                        Op::Project(expr)
                    }
                    DecisionTableNode { content: c } => {
                        transform = c.transform_attributes.clone();
                        history |= c.rules.iter().any(|r| {
                            r.values()
                                .any(|s| s.contains("$nodes") || s.contains("$root"))
                        }) || c.inputs.iter().any(|f| {
                            f.field
                                .as_deref()
                                .is_some_and(|s| s.contains("$nodes") || s.contains("$root"))
                        });
                        Op::Table(Table::graph(id, c))
                    }
                    DecisionNode { content: c } => {
                        history = true;
                        transform = c.transform_attributes.clone();
                        Op::Call
                    }
                    SwitchNode { content: c } => Op::Switch(
                        c.statements
                            .iter()
                            .map(|s| {
                                if s.condition.is_empty() {
                                    return None;
                                }
                                history |=
                                    s.condition.contains("$nodes") || s.condition.contains("$root");
                                let e = Expr::new(&s.condition, &[id, &s.id]);
                                if let Err(why) = &e.code {
                                    degraded.push((id.to_string(), why.clone()))
                                }
                                Some(e)
                            })
                            .collect(),
                    ),
                    FunctionNode { .. } | CustomNode { .. } => {
                        history = true;
                        Op::Host
                    }
                };
                let select = transform.input_field.as_ref().map(|s| {
                    history |= s.contains("$nodes") || s.contains("$root");
                    Expr::new(s, &[id, "input"])
                });
                Step {
                    node: node.clone(),
                    op,
                    selector: select
                        .as_ref()
                        .and_then(|e| e.code.as_ref().ok()?.path())
                        .map(crate::compiled::access::Selector::new),
                    select,
                    transform,
                    incoming: vec![],
                    outgoing: vec![],
                    label: location(&[id]),
                }
            })
            .collect();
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
            steps[s].outgoing.push(edges.len());
            steps[t].incoming.push(edges.len());
            edges.push((s, t));
        }
        let input = inputs.first().copied().unwrap_or(0);
        if invalid.is_none() {
            if inputs.len() != 1 {
                invalid = Some(Invalid::InvalidInputCount(inputs.len() as u32))
            } else if cyclic(&steps, &edges) {
                invalid = Some(Invalid::CyclicGraph)
            }
        }
        let linear = if invalid.is_none() {
            chain(input, &steps, &edges)
        } else {
            None
        };
        let versions: Vec<_> = steps
            .iter()
            .map(|s| {
                let mut v = Versions::new(s.incoming.iter().rev().map(|&i| edges[i].0).collect());
                if s.outgoing.is_empty() {
                    v.lifetime = Lifetime::Retained;
                } else if history || linear.is_none() {
                    v.lifetime = Lifetime::Observable;
                }
                v
            })
            .collect();
        let mut program = Self {
            content,
            steps,
            edges,
            input,
            degraded,
            invalid,
            history,
            linear,
            versions,
            flow: None,
            pure: false,
        };
        program.flow = program.field_order();
        if let Some(order) = program.flow.as_ref().or(program.linear.as_ref()) {
            Versions::schedule(&mut program.versions, order);
        }
        program.pure = program.flow.is_some()
            && program.steps.iter().all(|step| match &step.op {
                Op::Project(expr) => expr
                    .projection
                    .as_ref()
                    .is_ok_and(|p| !p.code.program().draws),
                _ => true,
            });
        program
    }
}
fn cyclic(steps: &[Step], edges: &[(Id, Id)]) -> bool {
    let mut counts: Vec<_> = steps.iter().map(|s| s.incoming.len()).collect();
    let mut ready: Vec<_> = (0..steps.len()).filter(|&i| counts[i] == 0).collect();
    let mut n = 0;
    while let Some(i) = ready.pop() {
        n += 1;
        for &edge in &steps[i].outgoing {
            let j = edges[edge].1;
            counts[j] -= 1;
            if counts[j] == 0 {
                ready.push(j)
            }
        }
    }
    n != steps.len()
}
fn chain(mut i: Id, steps: &[Step], edges: &[(Id, Id)]) -> Option<Vec<Id>> {
    let mut code = Vec::new();
    loop {
        let s = &steps[i];
        code.push(i);
        if matches!(s.op, Op::Switch(_)) {
            return None;
        }
        if s.outgoing.is_empty() || matches!(s.op, Op::Output) {
            return Some(code);
        }
        if s.outgoing.len() != 1 || matches!(s.op, Op::Switch(_)) {
            return None;
        }
        i = edges[s.outgoing[0]].1;
        if steps[i].incoming.len() != 1 {
            return None;
        }
    }
}
impl Program {
    // A version can be carried as fields until an operation observes the
    // container itself. Resolve disjoint fan-in statically in edge order.
    fn field_order(&self) -> Option<Vec<Id>> {
        if self.invalid.is_some() {
            return None;
        }
        let mut remaining: Vec<_> = self.steps.iter().map(|s| s.incoming.len()).collect();
        let mut order = Vec::new();
        let mut ready = vec![self.input];
        let mut draws = false;
        let mut calls = false;
        while let Some(i) = ready.pop() {
            let s = &self.steps[i];
            let v = &self.versions[i];
            if s.outgoing.is_empty() && order.len() + 1 != self.steps.len() {
                return None;
            }
            if v.inputs.len() > 1 {
                let mut roots = ahash::HashSet::default();
                for &j in &v.inputs {
                    if self.steps[j].transform.execution_mode == TransformExecutionMode::Loop {
                        return None;
                    }
                    let Op::Project(expr) = &self.steps[j].op else {
                        return None;
                    };
                    for f in &expr.fields {
                        if !roots.insert(f.key.split('.').next()?) {
                            return None;
                        }
                    }
                }
            }
            let t = &s.transform;
            if t.execution_mode == TransformExecutionMode::Loop {
                if t.pass_through
                    || v.inputs != [self.input]
                    || s.select.as_ref()?.code.as_ref().ok()?.path().is_none()
                {
                    return None;
                }
            } else if *t != TransformAttributes::default() {
                return None;
            }
            match (&s.op, &s.node.kind) {
                (Op::Input, DecisionNodeKind::InputNode { content })
                    if content.schema.is_none() => {}
                (Op::Output, DecisionNodeKind::OutputNode { content })
                    if content.schema.is_none() && s.outgoing.is_empty() => {}
                (Op::Project(expr), _) => {
                    let p = expr.projection.as_ref().ok()?.code.program();
                    if expr.assembled
                        || expr.repeated
                        || expr.fields.is_empty()
                        || p.writes_env
                        || expr.fields.iter().any(|f| {
                            f.value.contains("$nodes")
                                || f.value.contains("$root")
                                || f.key.split('.').any(|k| k == "$nodes")
                        })
                    {
                        return None;
                    }
                    draws |= p.draws;
                }
                (Op::Call, _) => calls = true,
                _ => return None,
            }
            order.push(i);
            for &e in s.outgoing.iter().rev() {
                let target = self.edges[e].1;
                remaining[target] -= 1;
                if remaining[target] == 0 {
                    ready.push(target);
                }
            }
        }
        if order.len() != self.steps.len()
            || order.len() <= 1
            || (draws
                && (calls
                    || order
                        .iter()
                        .filter(|&&i| matches!(self.steps[i].op, Op::Project(_)))
                        .count()
                        > 1
                    || self.linear.is_none()
                    || self
                        .steps
                        .iter()
                        .any(|s| s.transform.execution_mode == TransformExecutionMode::Loop)))
        {
            return None;
        }
        let last = *order.last()?;
        if matches!(self.steps[last].op, Op::Output)
            && self.versions[last].inputs.contains(&self.input)
        {
            return None;
        }
        Some(order)
    }
}
