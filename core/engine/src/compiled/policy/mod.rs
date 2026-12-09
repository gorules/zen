pub(crate) mod artifact;
pub(crate) mod blocks;
mod columnar;
mod entity;
mod private;
mod rooted;
mod schedule;
pub(crate) mod site;
pub(crate) mod validator;


use crate::compiled::core::special::Specialized;
use crate::compiled::leaf::Literal;
use crate::compiled::pinning::Located;
use crate::compiled::policy::artifact::{Artifact as EvalArtifact, Iteration};
use crate::compiled::table::{Table, TableIr};
use crate::policy::blocks::Block;
use crate::policy::blocks::{AssertionIr, BlockKind, MatchIr};
use crate::workspace::types::BlockRef;
use crate::workspace::EvaluationError;
use schedule::{Blocks, Demand, End, Replay, Segment};
use std::cell::RefCell;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::SourceInfo;
use zen_expression::lane::{LaneProgram, LaneRunner};
use zen_expression::ExpressionKind;
use zen_types::path::DotPath;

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
    Iterated,
    Compile(Arc<str>),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Kind => f.write_str("block kind"),
            Refused::Iterated => f.write_str("iteration not lane safe"),
            Refused::Compile(why) => write!(f, "compile: {why}"),
        }
    }
}

impl Native {
    fn program(source: &str, label: u64) -> Result<LaneProgram, Refused> {
        LaneProgram::located(source, ExpressionKind::Standard, label)
            .map_err(|e| Refused::Compile(Arc::from(e.to_string())))
    }

    fn optional(source: &str, label: u64) -> Result<Option<LaneProgram>, Refused> {
        match source.is_empty() {
            true => Ok(None),
            false => Self::program(source, label).map(Some),
        }
    }

    fn pick(ir: &MatchIr) -> Option<Box<LaneProgram>> {
        if ir.arms.iter().any(|arm| SourceInfo::draws(&arm.condition)) {
            return None;
        }
        let mut source = String::new();
        let mut open = 0usize;
        let mut tail = String::from("null");
        for (index, arm) in ir.arms.iter().enumerate() {
            if arm.condition.is_empty() {
                tail = index.to_string();
                break;
            }
            source.push_str(&format!("(({}) == true) ? {index} : (", arm.condition));
            open += 1;
        }
        source.push_str(&tail);
        source.push_str(&")".repeat(open));
        LaneProgram::standard(&source).ok().map(Box::new)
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
                Ok(Native::Match {
                    ir: ir.clone(),
                    conditions: ir
                        .arms
                        .iter()
                        .map(|arm| Self::optional(&arm.condition, Located::arm(id, &arm.id)))
                        .collect::<Result<Vec<_>, _>>()?,
                    values,
                    pick: Self::pick(ir),
                    constants,
                })
            }
            _ => Err(Refused::Kind),
        }
    }
}

struct BlockPlan {
    native: Result<Native, Refused>,
    iterated: bool,
    table: Option<Table>,
    member: Option<Native>,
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
    special: std::sync::RwLock<Specialized<(usize, u64), Arc<LaneProgram>>>,
    safe: std::sync::OnceLock<Vec<Iteration>>,
    quiet: std::sync::OnceLock<Vec<bool>>,
    owners: std::sync::OnceLock<Vec<Option<Arc<str>>>>,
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
}

impl Failures {
    pub(crate) fn new(rows: usize) -> Self {
        Self {
            rows,
            slots: Vec::new(),
        }
    }

    pub(crate) fn is_none(&self, row: usize) -> bool {
        self.slots.get(row).is_none_or(Option::is_none)
    }

    pub(crate) fn set(&mut self, row: usize, error: EvaluationError) {
        if self.slots.is_empty() {
            self.slots.resize_with(self.rows, || None);
        }
        self.slots[row] = Some(error);
    }

    pub(crate) fn all(&self) -> bool {
        self.slots.len() == self.rows && self.slots.iter().all(Option::is_some)
    }

    pub(crate) fn into_vec(self) -> Vec<Option<EvaluationError>> {
        self.slots
    }
}

impl PolicyPlan {
    const SPECIAL: usize = 4096;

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
            .segment(&[]),
        );
        let plans = blocks
            .rules
            .iter()
            .zip(&blocks.refs)
            .map(|(rule, owner)| {
                let iteration = artifact.iteration(rule);
                let (native, iterated) = match &iteration {
                    None => (Native::compile(rule), false),
                    Some((_, path, _)) if Self::lane_safe(artifact, owner, rule, path) => {
                        (Native::compile(rule), true)
                    }
                    Some(_) => (Err(Refused::Iterated), false),
                };
                BlockPlan {
                    native,
                    iterated,
                    table: match &rule.kind {
                        BlockKind::DecisionTable(ir) if !ir.draws() => {
                            Table::compile(TableIr::policy(ir)).ok()
                        }
                        _ => None,
                    },
                    member: iteration.as_ref().and_then(|_| Native::compile(rule).ok()),
                    iteration,
                }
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
            special: std::sync::RwLock::new(Specialized::new(Self::SPECIAL)),
            safe: std::sync::OnceLock::new(),
            quiet: std::sync::OnceLock::new(),
            owners: std::sync::OnceLock::new(),
            referable: std::sync::OnceLock::new(),
            fusions: columnar::Fusions::default(),
        }
    }

    fn signature(columns: &zen_expression::lane::Columns) -> u64 {
        use std::hash::{Hash, Hasher};
        use zen_expression::lane::{Column, Dictionary, Values};
        let mut hasher = ahash::AHasher::default();
        let shape = |column: &Column, hasher: &mut ahash::AHasher| {
            std::mem::discriminant(&column.values).hash(hasher);
            column.validity.is_some().hash(hasher);
        };
        for (name, column) in &columns.columns {
            name.hash(&mut hasher);
            shape(column, &mut hasher);
            if let Values::List { child, .. } = column.values {
                let child = match child {
                    Dictionary::Column(child) => *child,
                    other => other.column(),
                };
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
        let key = (program.program().id as usize, Self::signature(columns));
        if let Some(found) = self.special.read().ok().and_then(|cache| cache.get(&key)) {
            return Some(found);
        }
        let built = Arc::new(program.specialize_columns(columns).ok()?);
        if let Ok(mut cache) = self.special.write() {
            cache.insert(key, built.clone());
        }
        Some(built)
    }

    fn lane_safe(artifact: &EvalArtifact, owner: &BlockRef, rule: &Block, iter_path: &str) -> bool {
        let Some(reads) = artifact.reads.get(owner) else {
            return false;
        };
        let overlaps =
            |a: &str, b: &str| a == b || DotPath::indexed(a, b) || DotPath::indexed(b, a);
        let writes: Vec<Arc<str>> = rule
            .kind
            .write_sites()
            .into_iter()
            .map(|w| w.path)
            .collect();
        let reads_safe = reads.iter().all(|read| {
            !read.unresolved
                && !overlaps(&read.path, iter_path)
                && writes.iter().all(|w| !overlaps(&read.path, w))
        });
        reads_safe
            && rule
                .kind
                .expressions(&rule.id)
                .iter()
                .all(|e| !SourceInfo::reads_root(&e.source) && !SourceInfo::reads_dollar(&e.source))
    }

    fn child(&self, artifact: &EvalArtifact, segment: &Segment, demand: Demand) -> Arc<Segment> {
        let End::Branch { children, .. } = &segment.end else {
            return Arc::new(Segment::finished());
        };
        children.get(&demand, || {
            let mut path = segment.path.to_vec();
            path.push(demand.clone());
            Arc::new(
                Replay {
                    artifact,
                    blocks: &self.blocks,
                    roots: &self.roots,
                }
                .segment(&path),
            )
        })
    }
}
