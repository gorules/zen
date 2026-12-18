//! Relocation for owned Lane IR. The source program may itself be a
//! projection. Copy only the expression's child-first span, with its type,
//! effect, and site information. Bind stage links in the destination.
use super::{Effects, Expr, Id, Input, Link, Mode, Plan, Stages, Tree};
use crate::compiler::CompilerError;
use crate::lane::region::{Arm, ArmValue, Source};
use crate::lexer::{ComparisonOperator, Operator};
use crate::IsolateError;
use std::sync::Arc;

impl Expr {
    fn operands(&mut self, mut visit: impl FnMut(&mut Id)) {
        use Expr::*;
        match self {
            Null | Bool(_) | Number(_) | String(_) | Identifier(_) | Pointer(_) | Root | Error => {}
            Array(nodes)
            | TemplateString(nodes)
            | FunctionCall {
                arguments: nodes, ..
            } => {
                nodes.iter_mut().for_each(visit);
            }
            Object(entries) | Assignments { list: entries, .. } => {
                for (key, value) in entries.iter_mut() {
                    visit(key);
                    visit(value);
                }
                if let Assignments {
                    output: Some(id), ..
                } = self
                {
                    visit(id);
                }
            }
            Parenthesized(id) | Closure(id) | Unary { node: id, .. } => visit(id),
            Member { node, property } => {
                visit(node);
                visit(property);
            }
            Slice { node, from, to } => {
                visit(node);
                if let Some(id) = from {
                    visit(id);
                }
                if let Some(id) = to {
                    visit(id);
                }
            }
            Interval { left, right, .. } | Binary { left, right, .. } => {
                visit(left);
                visit(right);
            }
            Conditional {
                condition,
                on_true,
                on_false,
            } => {
                visit(condition);
                visit(on_true);
                visit(on_false);
            }
            MethodCall {
                this, arguments, ..
            } => {
                visit(this);
                arguments.iter_mut().for_each(visit);
            }
        }
    }
}

impl Tree {
    fn append(&mut self, other: &Tree, mut root: Id) -> Result<Id, CompilerError> {
        let start = self.nodes.len();
        let mut first = root.slot;
        for slot in (0..=root.slot).rev() {
            if slot < first {
                break;
            }
            let mut node = other.nodes[slot as usize].clone();
            node.operands(|child| first = first.min(child.slot));
            self.nodes.push(node);
        }
        let base = u32::try_from(start).map_err(|_| CompilerError::UnexpectedErrorNode)?;
        if self.nodes.len() > u32::MAX as usize {
            return Err(CompilerError::UnexpectedErrorNode);
        }
        let relocate = |id: &mut Id| id.slot = base + (id.slot - first);
        self.nodes[start..].reverse();
        for node in &mut self.nodes[start..] {
            node.operands(relocate);
        }
        relocate(&mut root);
        Ok(root)
    }

    pub(in crate::lane) fn site(&self, node: Id) -> Option<u32> {
        let i = self
            .sites
            .binary_search_by_key(&node.slot, |&(key, _)| key)
            .ok()?;
        Some(self.sites[i].1)
    }

    fn push_expr(&mut self, expr: Expr, effects: Effects) -> Result<Id, CompilerError> {
        let slot =
            u32::try_from(self.nodes.len()).map_err(|_| CompilerError::UnexpectedErrorNode)?;
        self.nodes.push(expr);
        Ok(Id {
            slot,
            effects,
            kind: None,
            element: None,
        })
    }

    fn arm(&mut self, plan: &Plan, site: u32) -> Result<Id, CompilerError> {
        let (tree, id) = plan.fragment(0).ok_or(CompilerError::UnexpectedErrorNode)?;
        let root = self.append(tree, id)?;
        if root.effects.may_fail() {
            self.sites.push((root.slot, site));
        }
        Ok(root)
    }

    fn choice(&mut self, arms: &[Arm]) -> Result<Id, CompilerError> {
        let mut branches = Vec::with_capacity(arms.len());
        let mut tail = None;
        for arm in arms {
            let condition = if let Some(test) = &arm.test {
                let left = self.arm(test, arm.site)?;
                let right = self.push_expr(Expr::Bool(true), Effects::default())?;
                // A policy arm hits only on a boolean true.
                Some(self.push_expr(
                    Expr::Binary {
                        left,
                        right,
                        operator: Operator::Comparison(ComparisonOperator::Equal),
                    },
                    Effects(left.effects.0 | Effects::FAULT),
                )?)
            } else {
                None
            };
            let value = match &arm.value {
                ArmValue::Index(at) => {
                    self.push_expr(Expr::Number((*at).into()), Effects::default())?
                }
                ArmValue::Result(Some(value)) => self.arm(value, arm.site + 1)?,
                ArmValue::Result(None) => self.push_expr(Expr::Null, Effects::default())?,
            };
            let Some(condition) = condition else {
                tail = Some(value);
                break;
            };
            branches.push((condition, value));
        }
        let mut rest = match tail {
            Some(value) => value,
            None => self.push_expr(Expr::Null, Effects::default())?,
        };
        for (condition, on_true) in branches.into_iter().rev() {
            let effects = Effects(
                condition.effects.0
                    | on_true.effects.0
                    | rest.effects.0
                    | Effects::GUARDED
                    | Effects::FAULT,
            );
            rest = self.push_expr(
                Expr::Conditional {
                    condition,
                    on_true,
                    on_false: rest,
                },
                effects,
            )?;
        }
        Ok(rest)
    }

    // Only immutable literals can cross a commit without observing field
    // identity, null deletion, a fault or a draw. Do this before computing
    // last uses so the producer register can be released immediately.
    pub(super) fn propagate(&mut self, roots: &[(Box<str>, Id)]) {
        let nodes = &mut self.nodes;
        self.links.retain(|(slot, link)| {
            let Link::Output { stage, fields } = link else {
                return true;
            };
            if !fields.is_empty() {
                return true;
            }
            let source = &nodes[roots[*stage].1.slot as usize];
            if !matches!(
                source,
                Expr::Number(_) | Expr::Bool(_) | Expr::Null | Expr::String(_)
            ) {
                return true;
            }
            nodes[*slot as usize] = source.clone();
            false
        });
    }
}

impl Plan {
    fn fragment(&self, at: usize) -> Option<(&Tree, Id)> {
        match &self.input {
            Input::Single { tree, root, .. } => (at == 0).then_some((tree, *root)),
            Input::Entries { tree, roots, .. } => Some((tree, roots.get(at)?.1)),
        }
    }

    pub(in crate::lane) fn embed(
        entries: &[(String, Source)],
        isolated: bool,
    ) -> Result<Self, IsolateError> {
        let mut tree = Tree::default();
        let mut roots = Vec::with_capacity(entries.len());
        let mut labels = Vec::with_capacity(entries.len());
        for (name, source) in entries {
            let (root, label) = match source {
                Source::Compiled(plan, at) => {
                    let (input, root) = plan
                        .fragment(*at)
                        .ok_or(CompilerError::UnexpectedErrorNode)?;
                    (
                        tree.append(input, root)?,
                        plan.labels.get(*at).copied().unwrap_or(0),
                    )
                }
                Source::Choice(arms) if isolated => (tree.choice(arms)?, 0),
                Source::Choice(_) => return Err(CompilerError::UnexpectedErrorNode.into()),
                Source::Term(term) => {
                    let plan = crate::lane::with_arena(|arena| {
                        let node = term.node(arena)?;
                        Ok::<_, IsolateError>(Plan::entries(Mode::Cells, &[("", node)], &[])?)
                    })?;
                    let (input, root) =
                        plan.fragment(0).ok_or(CompilerError::UnexpectedErrorNode)?;
                    (tree.append(input, root)?, 0)
                }
            };
            roots.push((Box::<str>::from(name.as_str()), root));
            labels.push(label);
        }
        let stages = Stages::resolve(Mode::Named { isolated }, &roots)?;
        tree.bind(stages.exports, &roots);
        Ok(Self {
            input: Input::Entries {
                stages,
                tree: Arc::new(tree),
                roots: roots.into(),
            },
            labels: labels.into(),
        })
    }
}
