//! Virtual machine shared by compiled policy and graph programs.
//!
//! Instructions address typed operand pools in the specialization. There is
//! one execution order. Layout binding chooses the instruction stream before
//! the first instruction runs, including which values escape into a trace.
//! An error never causes the machine to issue an instruction again.
use std::future::Future;

#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Branch,
    Return,
}

#[derive(Debug)]
pub(crate) struct Code {
    ops: Box<[Inst]>,
    exit: Exit,
    last: Box<[(u32, usize)]>,
}

impl Code {
    pub(crate) fn new(ops: Vec<Inst>, exit: Exit, last: &[(u32, usize)]) -> Self {
        debug_assert!(last.windows(2).all(|pair| pair[0].1 <= pair[1].1));
        debug_assert!(last.last().is_none_or(|&(_, pc)| pc < ops.len()));
        Self {
            ops: ops.into(),
            exit,
            last: last.into(),
        }
    }

    pub(crate) fn instructions(&self) -> &[Inst] {
        &self.ops
    }

    pub(crate) fn exit(&self) -> Exit {
        self.exit
    }
}

pub(crate) type Edges<M> = Vec<(<M as Machine>::Target, <M as Machine>::Rows)>;

// The async boundary is limited to calls and opaque host nodes. In particular,
// executing arithmetic, selecting members, and testing a table never poll a
// future. A policy backend implements only synchronous instruction kernels.
macro_rules! instruction_set {
    ($( $op:ident => $fn:ident ),* ; $( $suspend:ident => $async_fn:ident ),* ) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Inst {
            $($op(u32),)*
            $($suspend(u32),)*
        }

        impl Inst {
            fn counter(self) -> &'static str {
                match self {
                    $(Inst::$op(_) => concat!("vm ", stringify!($op)),)*
                    $(Inst::$suspend(_) => concat!("vm ", stringify!($suspend)),)*
                }
            }
        }

        pub(crate) trait Machine: Sized {
            type Target;
            type Rows;
            type Mark: Copy;
            type Frame;
            type Error;
            fn activate(&mut self, target: Self::Target, rows: Self::Rows)
                -> Result<Self::Frame, Self::Error>;
            fn code<'a>(&self, frame: &'a Self::Frame) -> &'a Code;
            fn resume(&mut self, _mark: Self::Mark) {}
            fn mark(&self, frame: &Self::Frame) -> Self::Mark;
            fn live(&mut self, _frame: &mut Self::Frame, _pc: usize) -> bool { true }
            fn release(&mut self, _frame: &mut Self::Frame, _reg: u32) {}
            fn observe(&mut self, _frame: &mut Self::Frame) {}
            fn branch(&mut self, frame: Self::Frame, edges: &mut Edges<Self>) -> Result<(),Self::Error>;
            fn finish(&mut self, frame: Self::Frame) -> Result<(),Self::Error>;
            $(
                fn $fn(&mut self, _frame: &mut Self::Frame, _index: u32)
                    -> Result<(),Self::Error> {
                    unreachable!(concat!("unbound opcode ", stringify!($op)))
                }
            )*
            $(
                async fn $async_fn(&mut self, _frame: &mut Self::Frame, _index: u32)
                    -> Result<(),Self::Error> {
                    unreachable!(concat!("unbound opcode ", stringify!($suspend)))
                }
            )*
        }

        pub(crate) async fn execute<M: Machine>(
            machine: &mut M, target: M::Target, rows: M::Rows,
        ) -> Result<(),M::Error> {
            let mut pending = smallvec::SmallVec::<[(M::Target, M::Rows, Option<M::Mark>); 4]>::new();
            let mut edges = Edges::<M>::new();
            pending.push((target, rows, None));
            'frames: while let Some((target, rows, mark)) = pending.pop() {
                if let Some(mark) = mark { machine.resume(mark); }
                let mut frame = machine.activate(target, rows)?;
                let census = Census::on();
                if census { Census::movement("vm frame", 0, 0); }
                let mut retire = 0;
                let count = machine.code(&frame).instructions().len();
                for pc in 0..count {
                    if !machine.live(&mut frame, pc) {
                        machine.observe(&mut frame);
                        continue 'frames;
                    }
                    let instruction = machine.code(&frame).instructions()[pc];
                    if census { Census::movement(instruction.counter(), 0, 0); }
                    #[cfg(test)]
                    tests::issued(instruction);
                    match instruction {
                        $(Inst::$op(index) => machine.$fn(&mut frame, index)?,)*
                        $(Inst::$suspend(index) => machine.$async_fn(&mut frame, index).await?,)*
                    }
                    while let Some(&(reg, at)) = machine.code(&frame).last.get(retire) {
                        if at != pc { break; }
                        machine.release(&mut frame, reg);
                        retire += 1;
                    }
                }
                let live = machine.live(&mut frame, count);
                machine.observe(&mut frame);
                if !live { continue; }
                match machine.code(&frame).exit() {
                    Exit::Branch => {
                        if census { Census::movement("vm branch", 0, 0); }
                        let mark = machine.mark(&frame);
                        machine.branch(frame, &mut edges)?;
                        pending.extend(edges.drain(..).rev().map(|(to, rows)| (to, rows, Some(mark))));
                    }
                    Exit::Return => {
                        if census { Census::movement("vm return", 0, 0); }
                        machine.finish(frame)?;
                    }
                }
            }
            Ok(())
        }
    };
}

instruction_set! {
    Compute => compute, Lookup => lookup, Select => select, Settle => settle,
    Order => order, Detach => detach, Pack => pack, Extract => extract, Null => null,
    Empty => empty, Coalesce => coalesce, Merge => merge, Equal => equal, Join => join,
    Map => map, Fail => fail, Fused => fused, Predicate => predicate, Commit => commit,
    Enter => enter, Leave => leave, Assert => assert, Match => match_arm, Write => write;
    Host => host, Call => call, MapCall => map_call, Invoke => invoke
}

pub(crate) fn execute_sync<M: Machine>(
    machine: &mut M,
    target: M::Target,
    rows: M::Rows,
) -> Result<(), M::Error> {
    let mut task = std::pin::pin!(execute(machine, target, rows));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match task.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => unreachable!("synchronous program suspended"),
    }
}

impl Default for Code {
    fn default() -> Self {
        Self::new(Vec::new(), Exit::Return, &[])
    }
}
use crate::compiled::census::Census;
use crate::compiled::input::Selection;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;

// Keep local masks word aligned. A tile is an entire function invocation,
// including called decisions, member domains, observations and the return.
// Only use zero-copy input windows. A nested layout without a borrowable
// view keeps the original domain. No partial execution or re-evaluation.
pub(super) const WIDTH: usize = 2048;

pub(super) fn tiles<'a>(
    columns: &Columns<'a>,
    context: &EvaluationContext,
) -> Option<impl Iterator<Item = (Columns<'a>, Selection)> + use<'a>> {
    let rows = columns.rows;
    if rows <= WIDTH {
        return None;
    }
    let parts = (0..rows)
        .step_by(WIDTH)
        .map(|start| {
            let range = start..(start + WIDTH).min(rows);
            Some((columns.window(range.clone())?, range))
        })
        .collect::<Option<Vec<_>>>()?;
    let context = context.clone();
    Some(parts.into_iter().map(move |(columns, range)| {
        Census::movement("program tile", range.len(), 0);
        (columns, Selection::new(range.collect(), &context))
    }))
}

/// A flat member domain plus its parent offsets. The fields, membership,
/// and parent validity can all have different physical owners. A selected
/// parent can reference the same domain without copying its children.
pub(super) struct Domain<'a> {
    pub fields: Vec<(&'a str, Column<'a>)>,
    pub children: usize,
    pub offsets: &'a [i32],
    pub present: Option<(&'a [u64], usize)>,
    pub items: Option<(&'a [u64], usize)>,
}

use crate::compiled::bound::Outs;
use zen_expression::lane::{Binding, Column, Dictionary, Fault, LaneProgram, LaneRunner, Values};
use zen_expression::Scope;

impl Domain<'_> {
    pub fn item(&self) -> Column<'_> {
        Column {
            values: Values::Struct {
                fields: &self.fields,
                len: self.children,
            },
            validity: self.items,
        }
    }

    pub fn list<'b>(&'b self, item: &'b Column<'b>) -> Column<'b> {
        Column {
            values: Values::List {
                offsets: self.offsets,
                child: Dictionary::Column(item),
            },
            validity: self.present,
        }
    }
}

/// The call convention for a Lane body. All bindings address columns in
/// this frame. Selection indices are relative to it. Failures are returned
/// in selection order with the linked stage, never with the parent's row.
pub(super) struct Vector<'a> {
    pub program: &'a LaneProgram,
    pub columns: &'a Columns<'a>,
    pub sites: &'a [Binding],
    pub scopes: &'a [Scope],
    pub context: &'a EvaluationContext,
    pub selection: Option<&'a [usize]>,
}

impl Vector<'_> {
    #[inline]
    pub fn run(
        &self,
        runner: &mut LaneRunner,
        outputs: &mut Outs,
        failed: impl FnMut(usize, usize, Fault),
    ) {
        if Census::on() {
            let rows = self.selection.map_or(self.columns.rows, |s| s.len());
            Census::movement("program vector", rows, 0);
            for step in &self.program.program().steps {
                if let zen_expression::lane::Op::Fold(fold) = &step.op {
                    if let Some(Binding::Column(index)) = self.sites.get(fold.site as usize) {
                        if self
                            .columns
                            .get(*index)
                            .is_some_and(|(_, col)| col.items().is_some())
                        {
                            Census::movement("bound segmented fold", rows, 0);
                        }
                    }
                }
            }
        }
        runner.evaluate_sites(
            self.program,
            self.context,
            self.scopes,
            self.columns,
            self.sites,
            self.selection,
            outputs,
            failed,
        );
    }
}
