pub(crate) mod artifact;
pub(crate) mod blocks;
mod columnar;
mod entity;
mod layout;
mod private;
mod record;
mod rooted;
mod schedule;
pub(crate) mod site;
pub(crate) mod validator;

use crate::compiled::core::special::Shared;
use crate::compiled::leaf::Literal;
use crate::compiled::pinning::Located;
use crate::compiled::policy::artifact::{Artifact as EvalArtifact, Iteration};
use crate::compiled::table::{Table, TableIr};
use crate::policy::blocks::Block;
use crate::policy::blocks::{AssertionIr, BlockKind, MatchIr};
use crate::workspace::EvaluationError;
use schedule::{Blocks, Demand, End, Replay, Segment};
use std::cell::RefCell;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{LaneProgram, LaneRunner, Term};
use zen_expression::ExpressionKind;

enum Native {
    Expression {
        key: Arc<str>,
        program: Box<LaneProgram>,
    },
    Assertion {
        ir: Arc<AssertionIr>,
        conditions: Vec<LaneProgram>,
    },
    Match {
        ir: Arc<MatchIr>,
        conditions: Vec<Option<LaneProgram>>,
        values: Vec<Option<LaneProgram>>,
        pick: Option<Box<LaneProgram>>,
        constants: Vec<Option<Literal>>,
    },
}

#[derive(Debug, Clone)]
enum Refused {
    Kind,
    Compile(Arc<str>),
    Unparsed(Arc<str>),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Kind => f.write_str("block kind"),
            Refused::Compile(why) => write!(f, "compile: {why}"),
            Refused::Unparsed(expression) => write!(f, "does not parse: {expression}"),
        }
    }
}

impl Native {
    fn program(source: &str, label: u64) -> Result<LaneProgram, Refused> {
        LaneProgram::located(source, ExpressionKind::Standard, label).map_err(|e| {
            match zen_expression::compile_expression(source) {
                Err(_) => Refused::Unparsed(Arc::from(source)),
                Ok(_) => Refused::Compile(Arc::from(e.to_string())),
            }
        })
    }

    fn optional(source: &str, label: u64) -> Result<Option<LaneProgram>, Refused> {
        match source.is_empty() {
            true => Ok(None),
            false => Self::program(source, label).map(Some),
        }
    }

    fn pick(ir: &MatchIr, conditions: &[Option<LaneProgram>]) -> Option<Box<LaneProgram>> {
        // Keep scoped arms separate. The selector evaluates only the rows
        // left open by earlier arms, each with its original program and label.
        if conditions.iter().flatten().any(|condition| {
            let program = condition.program();
            program.needs_scope() || !program.stable()
        }) {
            return None;
        }
        let selector = Self::match_term(ir, |index| Term::text(&index.to_string()))?;
        LaneProgram::compile_term(&selector, 0).ok().map(Box::new)
    }

    // Both the arm selector and fused value program use first-match order.
    // Preserve expression boundaries instead of joining source fragments.
    fn match_term(ir: &MatchIr, value: impl Fn(usize) -> Term) -> Option<Term> {
        let end = ir.arms.iter().position(|arm| arm.condition.is_empty());
        let count = end.unwrap_or(ir.arms.len());
        // Very large matches use the iterative remaining-rows selector.
        if count > 128 {
            return None;
        }
        let tail = end.map_or_else(|| Term::text("null"), &value);
        Some((0..count).rev().fold(tail, |rest, index| {
            let condition = Term::Text(ir.arms[index].condition.clone());
            Term::choose(Term::truth(condition), value(index), rest)
        }))
    }

    fn compile(block: &Block) -> Result<Self, Refused> {
        let id = &block.id;
        match &block.kind {
            BlockKind::Expression(ir) if !ir.key.is_empty() && !ir.value.is_empty() => {
                Self::program(&ir.value, Located::block(id)).map(|program| Native::Expression {
                    key: ir.key.clone(),
                    program: Box::new(program),
                })
            }
            BlockKind::Assertion(ir) => Ok(Native::Assertion {
                ir: ir.clone(),
                conditions: ir
                    .conditions
                    .iter()
                    .map(|c| Self::program(&c.expression, Located::condition(id, &c.id)))
                    .collect::<Result<Vec<_>, _>>()?,
            }),
            BlockKind::Match(ir) => {
                let values = ir
                    .arms
                    .iter()
                    .map(|arm| Self::optional(&arm.value, Located::value(id, &arm.id)))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut runner = LaneRunner::new();
                let constants = values
                    .iter()
                    .map(|value| Literal::constant(&mut runner, value.as_ref()?))
                    .collect();
                let conditions = ir
                    .arms
                    .iter()
                    .map(|arm| Self::optional(&arm.condition, Located::arm(id, &arm.id)))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Native::Match {
                    ir: ir.clone(),
                    pick: Self::pick(ir, &conditions),
                    conditions,
                    values,
                    constants,
                })
            }
            _ => Err(Refused::Kind),
        }
    }
}

struct BlockPlan {
    native: Result<Native, Refused>,
    table: Option<Table>,
    iteration: Option<Iteration>,
}

impl BlockPlan {
    fn native(&self) -> Option<&Native> {
        self.native.as_ref().ok()
    }

    fn refused(&self) -> Option<&Refused> {
        self.native.as_ref().err()
    }
}

pub(crate) struct PolicyPlan {
    blocks: Blocks,
    plans: Vec<BlockPlan>,
    roots: Vec<Arc<str>>,
    root: Arc<Segment>,
    special: Shared<(u64, u64), Option<Arc<LaneProgram>>>,
    safe: std::sync::OnceLock<Vec<Iteration>>,
    quiet: std::sync::OnceLock<Vec<bool>>,
    owners: std::sync::OnceLock<Vec<Option<Arc<str>>>>,
    records: std::sync::OnceLock<bool>,
    record_programs: std::sync::OnceLock<Arc<zen_expression::lane::Programs>>,
    referable: std::sync::OnceLock<bool>,
    fusions: columnar::Fusions,
    rooted: Vec<Option<rooted::Rooted>>,
    gates: Vec<Arc<str>>,
    links: Vec<(Arc<str>, Arc<str>)>,
}

struct Rows {
    context: EvaluationContext,
    failures: Failures,
}

pub(crate) struct Failures {
    rows: usize,
    slots: Vec<Option<EvaluationError>>,
    ranks: Vec<u32>,
}

impl Failures {
    pub(crate) fn new(rows: usize) -> Self {
        Self {
            rows,
            slots: Vec::new(),
            ranks: Vec::new(),
        }
    }

    pub(crate) fn is_none(&self, row: usize) -> bool {
        self.slots.get(row).is_none_or(Option::is_none)
    }

    pub(crate) fn set(&mut self, row: usize, error: EvaluationError) {
        self.raise(row, 0, error);
    }

    pub(crate) fn precedes(&self, row: usize, rank: u32) -> bool {
        self.is_none(row) || rank < self.ranks[row]
    }

    pub(crate) fn raise(&mut self, row: usize, rank: u32, error: EvaluationError) {
        if self.slots.is_empty() {
            self.slots.resize_with(self.rows, || None);
            self.ranks.resize(self.rows, u32::MAX);
        }
        self.slots[row] = Some(error);
        self.ranks[row] = rank;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub(crate) fn all(&self) -> bool {
        self.slots.len() == self.rows && self.slots.iter().all(Option::is_some)
    }

    pub(crate) fn into_vec(self) -> Vec<Option<EvaluationError>> {
        self.slots
    }
}

impl PolicyPlan {
    thread_local! {
        static RUNNER: RefCell<LaneRunner> = RefCell::new(LaneRunner::new());
    }

    pub(crate) fn compile(artifact: &EvalArtifact, roots: Vec<Arc<str>>) -> Self {
        let blocks = Blocks::new(artifact);
        let root = Arc::new(
            Replay {
                artifact,
                blocks: &blocks,
                roots: &roots,
            }
            .segment(&[], Default::default()),
        );
        let plans = blocks
            .rules
            .iter()
            .map(|rule| BlockPlan {
                native: Native::compile(rule),
                table: match &rule.kind {
                    BlockKind::DecisionTable(ir) => {
                        Table::compile(TableIr::policy(ir).at(&rule.id)).ok()
                    }
                    _ => None,
                },
                iteration: artifact.iteration(rule),
            })
            .collect::<Vec<BlockPlan>>();
        let (rooted, gates) = rooted::Rooted::compile(artifact, &blocks.rules, &plans);
        Self {
            links: artifact
                .reference_fields
                .iter()
                .map(|field| (field.target.clone(), field.path.clone()))
                .collect(),
            rooted,
            gates,
            blocks,
            plans,
            roots,
            root,
            special: Shared::default(),
            records: Default::default(),
            record_programs: Default::default(),
            safe: std::sync::OnceLock::new(),
            quiet: std::sync::OnceLock::new(),
            owners: std::sync::OnceLock::new(),
            referable: std::sync::OnceLock::new(),
            fusions: columnar::Fusions::default(),
        }
    }

    fn signature(columns: &zen_expression::lane::Columns) -> u64 {
        use std::hash::{Hash, Hasher};
        use zen_expression::lane::{Column, Values};
        let mut hasher = ahash::AHasher::default();
        let shape = |column: &Column, hasher: &mut ahash::AHasher| {
            std::mem::discriminant(&column.values).hash(hasher);
            column.validity.is_some().hash(hasher);
        };
        for (name, column) in columns.iter() {
            name.hash(&mut hasher);
            shape(column, &mut hasher);
            if let Some(child) = column.items() {
                shape(&child, &mut hasher);
                if let Values::Struct { fields, .. } = child.values {
                    for (field, column) in fields {
                        field.hash(&mut hasher);
                        shape(column, &mut hasher);
                    }
                }
            }
        }
        hasher.finish()
    }

    fn special(
        &self,
        program: &LaneProgram,
        columns: &zen_expression::lane::Columns,
    ) -> Option<Arc<LaneProgram>> {
        let key = (program.program().id, Self::signature(columns));
        self.special.get_or_build(&key, || {
            program.specialize_columns(columns).ok().map(Arc::new)
        })
    }

    fn child(&self, artifact: &EvalArtifact, segment: &Segment, demand: Demand) -> Arc<Segment> {
        let End::Branch { children, .. } = &segment.end else {
            return Arc::new(Segment::finished());
        };
        children.get(&demand, |budget| {
            let mut path = segment.path.to_vec();
            path.push(demand.clone());
            Arc::new(
                Replay {
                    artifact,
                    blocks: &self.blocks,
                    roots: &self.roots,
                }
                .segment(&path, budget),
            )
        })
    }
}
