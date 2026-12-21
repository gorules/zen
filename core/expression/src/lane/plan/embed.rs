//! Relocation for owned Lane IR. The source program may itself be a
//! projection. Copy only the expression's child-first span, with its type,
//! effect, and site information. Only free reads can bind in the destination.
use super::{Effects, Expr, Id, Input, Link, Mode, Plan, Stages, Tree};
use crate::compiler::CompilerError;
use crate::lane::region::{Arm, ArmValue, Fragment, Source};
use crate::lexer::{ComparisonOperator, Operator};
use crate::IsolateError;
use std::sync::Arc;

impl Expr {
    pub(super) fn operands(&mut self, mut visit: impl FnMut(&mut Id)) {
        use Expr::*;
        match self {
            Null | Bool(_) | Number(_) | String(_) | Identifier(_) | External(_) | Qualified(_)
            | Pointer(_) | Root | Error => {}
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
            Parenthesized(id) | Snapshot(id) | Closure(id) | Unary { node: id, .. } => visit(id),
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
    fn append(
        &mut self,
        other: &Tree,
        mut root: Id,
        arm: Option<u32>,
    ) -> Result<Id, CompilerError> {
        let start = self.nodes.len();
        let mut first = root.slot;
        let end = other.links.partition_point(|(slot, _)| *slot <= root.slot);
        let mut links = other.links[..end].iter().rev().peekable();
        for slot in (0..=root.slot).rev() {
            if slot < first {
                break;
            }
            let mut node = match links.next_if(|(at, _)| *at == slot) {
                // The producing register belongs to the original region.
                // Its old lexical spelling is not an external input.
                Some((_, Link::Output { .. })) => return Err(CompilerError::UnexpectedErrorNode),
                Some((_, Link::Missing)) => Expr::Null,
                _ => other.nodes[slot as usize].clone(),
            };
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
        if let Some(site) = arm {
            if root.effects.may_fail() {
                self.sites.push((base + (root.slot - first), site));
            }
        } else if !other.sites.is_empty() {
            let from = other.sites.partition_point(|(slot, _)| *slot < first);
            for &(slot, site) in &other.sites[from..] {
                if slot > root.slot {
                    break;
                }
                self.sites.push((base + (slot - first), site));
            }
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

    fn arm(&mut self, source: &Fragment, site: u32, local: bool) -> Result<Id, CompilerError> {
        let (tree, mut id) = source.resolve()?;
        if local && source.snapshot {
            // A snapshot on the test or just one branch is not a
            // guarantee about the merged output.
            id.effects.0 &= !Effects::SNAPSHOT;
            let inner = self.append(tree, id, Some(site))?;
            return self.push_expr(Expr::Snapshot(inner), inner.effects);
        }
        self.append(tree, id, Some(site))
    }

    fn choice(&mut self, arms: &[Arm]) -> Result<Id, CompilerError> {
        // If every non-null result owns a snapshot, it can still be
        // applied once at the stage output. Otherwise keep it local.
        let mixed = arms
            .iter()
            .any(|arm| matches!(&arm.value, ArmValue::Result(Some(source)) if !source.snapshot));
        let mut branches = Vec::with_capacity(arms.len());
        let mut tail = None;
        for arm in arms {
            let condition = if let Some(test) = &arm.test {
                let left = self.arm(test, arm.site, true)?;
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
                ArmValue::Result(Some(value)) => self.arm(value, arm.site + 1, mixed)?,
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

impl Fragment {
    fn resolve(&self) -> Result<(&Tree, Id), CompilerError> {
        let (tree, mut root) = self
            .plan
            .fragment(self.at)
            .ok_or(CompilerError::UnexpectedErrorNode)?;
        // Both dynamic chains and guarded static chains can see a prior
        // insertion. Even a statically missing field can exist on entry.
        if self.chain
            && self.at != 0
            && (root.effects.reads_dollar() || root.effects.reads_root_scope())
        {
            return Err(CompilerError::UnexpectedErrorNode);
        }
        if self.snapshot {
            root.effects.0 |= Effects::SNAPSHOT;
        }
        Ok((tree, root))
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
                Source::Compiled(fragment) => {
                    let (input, root) = fragment.resolve()?;
                    (
                        tree.append(input, root, None)?,
                        fragment.plan.labels.get(fragment.at).copied().unwrap_or(0),
                    )
                }
                // The stage controls row liveness and prefix export. The
                // selected arm's site only identifies the failing fragment.
                Source::Choice(arms) => (tree.choice(arms)?, 0),
                Source::Term(term) => {
                    let plan = crate::lane::with_arena(|arena| {
                        let node = term.node(arena)?;
                        Ok::<_, IsolateError>(Plan::entries(Mode::Cells, &[("", node)], &[])?)
                    })?;
                    let (input, root) =
                        plan.fragment(0).ok_or(CompilerError::UnexpectedErrorNode)?;
                    (tree.append(input, root, None)?, 0)
                }
            };
            roots.push((Box::<str>::from(name.as_str()), root));
            labels.push(label);
        }
        let stages = Stages::resolve(Mode::Named { isolated }, &roots)?;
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
