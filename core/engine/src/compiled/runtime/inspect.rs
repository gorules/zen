//! Test-only inspection of the exact programs submitted for execution.
//! Keep the full physical contract separate from the projection used to
//! compare operators from frontends with different publication semantics.
use super::*;
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Issued {
    Compute,
    Choose,
    Commit,
    Selected,
    Lookup,
    Assert,
    Call,
    MapCall,
    Demand,
    Host,
    Validate,
    Fail,
    Copy,
}

// Report actual file operations, independently of the normalized source
// plan. Guarded-out blocks must produce no register events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ColumnEvent {
    Bind(Key, usize),
    Domain(&'static str, usize),
    Trace(&'static str, usize),
    CallInput {
        keys: Vec<Key>,
        rows: usize,
    },
    CallReturn {
        keys: Vec<Key>,
        rows: usize,
    },
    Reuse(usize),
    WriterInput {
        keys: Vec<Key>,
        rows: usize,
    },
    WriterReturn {
        keys: Vec<Key>,
        rows: usize,
    },
    Visit {
        target: Id,
        rows: Vec<usize>,
    },
    Issue {
        reads: Vec<usize>,
        writes: Vec<usize>,
        rows: usize,
    },
    Operand {
        reads: Vec<usize>,
        rows: usize,
    },
    Retire(usize),
    Join {
        fields: usize,
        rows: usize,
    },
    Publish(usize),
}

pub(crate) fn record_columns() {
    COLUMNS.with_borrow_mut(|log| *log = Some(Vec::new()));
}

pub(crate) fn columns() -> Vec<ColumnEvent> {
    COLUMNS.with_borrow_mut(|log| log.take().unwrap())
}

pub(in crate::compiled) fn column(event: ColumnEvent) {
    COLUMNS.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(event);
        }
    });
}

thread_local! {
    static COLUMNS: RefCell<Option<Vec<ColumnEvent>>> = const { RefCell::new(None) };
    static ISSUED: RefCell<Option<Vec<Issued>>> = const { RefCell::new(None) };
    static PLANS: RefCell<Option<Vec<Physical>>> = const {RefCell::new(None)};
}

pub(crate) fn record() {
    ISSUED.with_borrow_mut(|log| *log = Some(Vec::new()));
}
pub(crate) fn instructions() -> Vec<Issued> {
    ISSUED.with_borrow_mut(|log| log.take().unwrap())
}
pub(crate) fn capture() {
    PLANS.with_borrow_mut(|log| *log = Some(Vec::new()));
}
pub(crate) fn plans() -> Vec<Physical> {
    PLANS.with_borrow_mut(|log| log.take().unwrap())
}

pub(super) fn issue(step: &Step) {
    ISSUED.with_borrow_mut(|log| {
        let Some(log) = log else { return };
        if matches!(&step.src,Source::Join(edges) if edges.iter().any(|e|e.arm.is_some())) {
            log.push(Issued::Selected);
        }
        log.push(opcode(step));
    });
}
pub(super) fn committed() {
    ISSUED.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(Issued::Commit)
        }
    });
}

fn opcode(step: &Step) -> Issued {
    match &step.op {
        Op::Copy => Issued::Copy,
        Op::Compute(_) => Issued::Compute,
        Op::Lookup(_) => Issued::Lookup,
        Op::Assert(_) => Issued::Assert,
        Op::Choose(_) => Issued::Choose,
        Op::Fail(_) => Issued::Fail,
        Op::Host(_) => Issued::Host,
        Op::Validate(_) => Issued::Validate,
        Op::Demand(_) => Issued::Demand,
        Op::Call(_) if step.map.is_some() => Issued::MapCall,
        Op::Call(_) => Issued::Call,
    }
}

use zen_expression::lane::{Effects, Op as LaneOp, Program as LaneCode};
use zen_expression::ExpressionKind;

/// Compare the entire executable, including layouts, value kinds, masks,
/// registers, fallback instructions, and all nested closure bodies. Cloning
/// LaneCode resets its memoized analysis. Program IDs are per allocation.
/// Draw labels are source coordinates. Keep their sharing and draw indices.
#[derive(Clone, Debug)]
pub(crate) struct Executable(pub LaneCode);

impl PartialEq for Executable {
    fn eq(&self, other: &Self) -> bool {
        // Lane operations have no structural Eq. Use the complete derived
        // representation after removing only the identities described above.
        format!("{:?}", self.0) == format!("{:?}", other.0)
    }
}

impl Eq for Executable {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lane {
    pub kind: ExpressionKind,
    pub outputs: Vec<Key>,
    pub labels: Vec<usize>,
    pub effects: Vec<Effects>,
    pub code: Executable,
}

fn number<T: PartialEq + Copy>(ids: &mut Vec<T>, id: T) -> usize {
    ids.iter().position(|i| *i == id).unwrap_or_else(|| {
        ids.push(id);
        ids.len() - 1
    })
}

fn normalize_op(op: &mut LaneOp, labels: &mut Vec<u64>) {
    match op {
        LaneOp::Closure(c) => normalize_code(&mut c.body, labels),
        LaneOp::LoadCall(c) => normalize_op(&mut c.call, labels),
        LaneOp::Call { draw, .. } => {
            let label = number(labels, draw.label()) as u64;
            *draw = zen_expression::context::Site::new(label, draw.index());
        }
        _ => {}
    }
}

fn normalize_code(program: &mut LaneCode, labels: &mut Vec<u64>) {
    program.id = 0;
    for step in &mut program.steps {
        normalize_op(&mut step.op, labels);
    }
}

pub(crate) fn lane(code: &LaneProgram, outputs: &[Key]) -> Lane {
    let mut labels = vec![0];
    let sites = code
        .labels()
        .iter()
        .map(|&label| number(&mut labels, label))
        .collect();
    let mut body = code.program().clone();
    normalize_code(&mut body, &mut labels);
    Lane {
        kind: code.kind().clone(),
        labels: sites,
        effects: (0..).map_while(|i| code.effects(i)).collect(),
        outputs: outputs.to_vec(),
        code: Executable(body),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CellShape {
    pub stage: usize,
    pub program: Option<Lane>,
}

pub(crate) type Cells = Vec<Option<CellShape>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TableShape {
    pub independent: bool,
    pub first: Vec<usize>,
    pub reassign: Vec<usize>,
    pub mode: lookup::Mode,
    pub inputs: Cells,
    pub outputs: Vec<(Key, bool)>,
    pub rules: Vec<(Cells, Cells)>,
    pub repeated: bool,
    pub cache_slots: Vec<usize>,
    pub indexes: Vec<Option<(Vec<bool>, Vec<Lane>)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Operands {
    Copy,
    Compute(Lane),
    Lookup(TableShape),
    Choose {
        tests: Vec<Result<Option<Lane>, Key>>,
        first: bool,
        suppress: bool,
        values: Vec<Option<Lane>>,
        invalid_values: Vec<(usize, Key)>,
        output: Option<Key>,
    },
    Assert {
        tests: Vec<Result<Lane, Key>>,
        reduce: String,
        output: Key,
    },
    Call(Id),
    Demand(Vec<Id>),
    Host(usize),
    Validate(usize),
    Fail(Key),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Input {
    Slot(Slot),
    Join(Vec<Edge>),
    Ending(Vec<Edge>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Select {
    Path(Lane),
    Expr(Lane),
    List {
        path: Key,
        empty: bool,
        fields: Vec<(Key, Key)>,
        program: Lane,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Operation {
    pub observe: Option<Vec<Key>>,
    pub site: Option<usize>,
    pub src: Input,
    pub dst: Slot,
    pub operands: Operands,
    pub select: Option<Select>,
    pub map: Option<Map>,
    pub publish: Publish,
    pub needs: Vec<(Vec<Condition>, Vec<Id>)>,
    pub gate: Option<Key>,
    pub context: Option<u64>,
    pub remember: Option<Key>,
    pub remember_arms: Vec<usize>,
    pub history: bool,
    pub inherit: bool,
    pub terminal: bool,
    pub fork: bool,
    pub retain: Vec<Key>,
    pub expose: Vec<Key>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InstructionShape {
    pub step: Operation,
    pub stages: Vec<Operation>,
    pub retire: Vec<Slot>,
    pub reuse: Option<Slot>,
    pub cache: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FunctionShape {
    pub code: Vec<InstructionShape>,
    pub result: Slot,
    pub slots: usize,
    pub repeatable: bool,
    pub barrier: bool,
    pub receivers: Vec<Key>,
    pub routed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Physical {
    pub entry: Id,
    pub mutable: bool,
    pub functions: Vec<FunctionShape>,
}

fn edges(input: &[Edge]) -> Vec<Edge> {
    let mut edges = input.to_vec();
    // A sole predecessor has no priority competition.
    if let [edge] = edges.as_mut_slice() {
        edge.rank = 0;
    }
    edges
}

fn operation(step: &Step, sites: &mut Vec<Site>) -> Operation {
    let src = match &step.src {
        Source::Slot(i) => Input::Slot(*i),
        Source::Join(e) => Input::Join(edges(e)),
        Source::Ending(e) => Input::Ending(edges(e)),
    };
    let select = step.select.as_ref().map(|selector| match selector {
        Selector::Path(p) => Select::Path(lane(p, &[])),
        Selector::Expr(p) => Select::Expr(lane(p, &[])),
        Selector::List {
            path,
            empty,
            fields,
            program,
        } => Select::List {
            path: path.clone(),
            empty: *empty,
            fields: fields.clone(),
            program: lane(program, &[]),
        },
    });
    let operands = match &step.op {
        Op::Copy => Operands::Copy,
        Op::Compute(c) => Operands::Compute(lane(&c.program, &c.outputs)),
        Op::Lookup(table) => Operands::Lookup(table.shape()),
        Op::Call(id) => Operands::Call(*id),
        Op::Demand(targets) => Operands::Demand(targets.clone()),
        Op::Choose(c) => Operands::Choose {
            tests: c
                .tests
                .iter()
                .map(|t| match t {
                    Test::Always => Ok(None),
                    Test::Invalid(reason) => Err(reason.clone()),
                    Test::Expr(p) => Ok(Some(lane(p, &[]))),
                })
                .collect(),
            values: c
                .values
                .iter()
                .map(|p| p.as_ref().map(|p| lane(p, &[])))
                .collect(),
            first: c.first,
            suppress: c.suppress,
            output: c.output.clone(),
            invalid_values: c.invalid_values.clone(),
        },
        Op::Assert(a) => Operands::Assert {
            tests: a
                .tests
                .iter()
                .map(|p| p.as_ref().map(|p| lane(p, &[])).map_err(Clone::clone))
                .collect(),
            reduce: format!("{:?}", a.reduce),
            output: a.output.clone(),
        },
        Op::Validate(i) => Operands::Validate(*i),
        Op::Host(i) => Operands::Host(*i),
        Op::Fail(reason) => Operands::Fail(reason.clone()),
    };
    Operation {
        observe: step.observe.clone(),
        site: step.site.map(|id| number(sites, id)),
        src,
        dst: step.dst,
        operands,
        select,
        map: step.map.clone(),
        publish: step.publish.clone(),
        needs: step
            .needs
            .iter()
            .map(|n| (n.any.clone(), n.targets.clone()))
            .collect(),
        gate: step.gate.clone(),
        context: step.context,
        remember: step.remember.clone(),
        remember_arms: step.remember_arms.clone(),
        history: step.history,
        inherit: step.inherit,
        terminal: step.terminal,
        fork: step.fork,
        retain: step.retain.clone(),
        expose: step.expose.clone(),
    }
}

pub(super) fn enter(program: &Program, entry: Id) {
    PLANS.with_borrow_mut(|log| {
        let Some(log) = log else { return };
        let mut sites = Vec::new();
        let functions = program
            .functions
            .iter()
            .map(|function| FunctionShape {
                code: function
                    .code
                    .iter()
                    .map(|instruction| InstructionShape {
                        step: operation(&instruction.step, &mut sites),
                        stages: instruction
                            .stages
                            .iter()
                            .map(|s| operation(s, &mut sites))
                            .collect(),
                        retire: instruction.release.clone(),
                        reuse: instruction.reuse,
                        cache: instruction.cache,
                    })
                    .collect(),
                result: function.result,
                slots: function.slots,
                repeatable: function.repeatable,
                barrier: function.barrier,
                receivers: function.receivers.to_vec(),
                routed: function.flow.is_some(),
            })
            .collect();
        log.push(Physical {
            entry,
            mutable: !program.functions[entry].effects.writes.is_empty(),
            functions,
        });
    });
}
