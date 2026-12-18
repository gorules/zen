//! Link graph instructions after the layout and slot bindings are known.
//! A region has a single row domain. Table indexes, masks, iteration and
//! host operations delimit regions, and resume at the next instruction.
//! Child frames with a static result can be substituted into the caller.
use super::liveness::Uses;
use super::{CompiledGraph, NodeIndex, Program, Ref, Run, SegEnd, SegPlan, SlotId, M};
use crate::compiled::census::Census;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::plan::view::Expr;
use crate::compiled::graph::plan::{ChildOp, LaneOp, Reduced, Source};
use crate::compiled::leaf::Bits;
use crate::compiled::vm::{Code, Exit, Inst};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use zen_expression::lane::{Binding, Region, Wire};

// The linker consumes instruction ranges once, during compilation. The
// executable only retains the finished Lane body and its export metadata.
struct RegionSpan {
    start: usize,
    end: usize,
    body: Block,
}

pub(in crate::compiled::graph::plan) struct Block {
    depth: u8,
    laned: usize,
    code: LaneOp,
    faults: Vec<(NodeIndex, Arc<str>)>,
    masks: Vec<(SlotId, M, bool)>,
    aliases: Vec<(SlotId, SlotId)>,
}

#[derive(Clone, Copy)]
struct Local {
    stage: usize,
    // A returned child column can also be read through the presence
    // bit produced by its call. Other masks are independent operands.
    mask: Option<M>,
}

impl Local {
    fn available(self, seg: &SegPlan, value: Ref) -> bool {
        if seg.masks.implied(value) || self.mask == Some(value.present) {
            return true;
        }
        // A return through a join removes null-valued keys. For a forwarded
        // child result the resulting mask is (call present AND slot valued).
        // Both terms belong to this definition. Never absorb an independent
        // branch mask or a test on a different slot.
        let (Some(own), M::Id(id)) = (self.mask, value.present) else {
            return false;
        };
        let Expr::And(a, b) = seg.masks.exprs[id as usize] else {
            return false;
        };
        let valued = |mask| {
            matches!(mask, M::Id(i)
            if seg.masks.exprs[i as usize] == Expr::Valued(value.slot))
        };
        (a == own && valued(b)) || (b == own && valued(a))
    }
}

#[derive(Default)]
struct Frame {
    slots: ahash::HashMap<SlotId, Local>,
    inputs: Vec<Wire>,
}

#[derive(Default)]
struct Linker {
    region: Region,
    reads: Vec<(Arc<str>, Ref)>,
    faults: Vec<(NodeIndex, Arc<str>)>,
    depth: u8,
    stores: Vec<(SlotId, Local, bool)>,
}

impl Linker {
    fn read(&mut self, seg: &SegPlan, frame: &Frame, r: Ref) -> Option<Wire> {
        if let Some(local) = frame.slots.get(&r.slot) {
            return local.available(seg, r).then_some(Wire::Stage(local.stage));
        }
        if !frame.inputs.is_empty() {
            let Source::Input(index) = seg.slots[r.slot as usize].source else {
                return None;
            };
            return seg.masks.implied(r).then(|| frame.inputs[index].clone());
        }
        // A masked load must not move ahead of the instruction producing
        // the mask. This also excludes implicit parent/child patch merges.
        if !seg.masks.implied(r) && !frame.slots.is_empty() {
            return None;
        }
        if let Some((name, _)) = self.reads.iter().find(|(_, source)| *source == r) {
            return Some(Wire::Column(name.clone()));
        }
        let name: Arc<str> = format!("\x1fin{}", self.reads.len()).into();
        self.reads.push((name.clone(), r));
        Some(Wire::Column(name))
    }

    fn bind(
        &mut self,
        seg: &SegPlan,
        frame: &Frame,
        op: &LaneOp,
        program: &zen_expression::lane::LaneProgram,
    ) -> Option<Vec<(Arc<str>, Wire)>> {
        let p = program.program();
        if !op.stable || !p.timeless() || p.shared_writes || p.writes_env {
            return None;
        }
        let mut inputs = Vec::new();
        for (key, binding) in p.read_sites().zip(&op.bound) {
            let Some(key) = key else { continue };
            let wire = match binding {
                Binding::Column(i) => self.read(seg, frame, op.reads[*i].1)?,
                Binding::Absent => Wire::Missing,
                Binding::Row => return None,
            };
            inputs.push((Arc::from(key), wire));
        }
        Some(inputs)
    }

    fn predicates(graph: &CompiledGraph, seg: &SegPlan) -> Option<LaneOp> {
        let predicates = &seg.pool.predicate;
        if predicates.len() < 2 {
            return None;
        }
        let mut link = Self::default();
        let mut outs = Vec::new();
        let frame = Frame::default();
        let mut first = None;
        // Only speculate across first-hit boundaries if every arm passes
        // bind's purity and scope checks. Otherwise the VM must narrow the
        // selection before running each subsequent instruction.
        for lane in predicates {
            first.get_or_insert(lane);
            let (program, _) = Run::program(graph, lane)?;
            let inputs = link.bind(seg, &frame, lane, program)?;
            link.region.embed("", program, 0, inputs);
            outs.push(*lane.outs.first()?);
        }
        let program = link.region.predicates().ok()?;
        let op = first?;
        let bound = Self::sites(&program, &link.reads)?;
        Some(LaneOp {
            node: op.node,
            program: op.program,
            uniform: link.reads.is_empty(),
            reads: link.reads,
            bound,
            outs,
            list: None,
            stable: true,
            specialized: OnceLock::new(),
            own: Some(Box::new(Reduced {
                program,
                entries: Box::default(),
            })),
            scope: None,
        })
    }

    fn sites(
        program: &zen_expression::lane::LaneProgram,
        reads: &[(Arc<str>, Ref)],
    ) -> Option<Vec<Binding>> {
        program
            .program()
            .read_sites()
            .map(|site| match site {
                None => Some(Binding::Row),
                Some(key) => reads
                    .iter()
                    .position(|(k, _)| k.as_ref() == key)
                    .map(Binding::Column),
            })
            .collect()
    }

    fn expression(
        &mut self,
        graph: &CompiledGraph,
        seg: &SegPlan,
        op: &LaneOp,
        frame: &mut Frame,
        caller: Option<NodeIndex>,
    ) -> Option<()> {
        if !op.stable || op.list.is_some() || !matches!(op.program, Program::Expression) {
            return None;
        }
        let (program, entries) = Run::program(graph, op)?;
        let p = program.program();
        let entries = entries?;
        if p.chain || entries.len() != op.outs.len() {
            return None;
        }
        let mut inputs = self.bind(seg, frame, op, program)?;
        for (index, ((key, origin), &out)) in entries.iter().zip(&op.outs).enumerate() {
            let stage = self.region.embed("", program, index, inputs.clone());
            self.faults
                .push((caller.unwrap_or(op.node), origin.clone()));
            let local = Local { stage, mask: None };
            frame.slots.insert(out, local);
            if caller.is_none() {
                self.stores.push((out, local, false));
            }
            inputs.push((Arc::from(format!("$.{key}")), Wire::Stage(stage)));
        }
        Some(())
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn call(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        frame: &mut Frame,
        caller: Option<NodeIndex>,
        depth: u8,
    ) -> Option<()> {
        if !op.repeatable
            || op.previous.is_some()
            || op.nodes.is_some()
            || op.view.obj != Some(M::All)
            || op.columns.is_empty()
        {
            return None;
        }
        let graph = Call::compiled(&op.content).ok()?;
        let mut child = Frame::default();
        for &column in &op.columns {
            child.inputs.push(self.read(seg, frame, column)?);
        }
        let outer = Some(caller.unwrap_or(op.node));
        self.depth = self.depth.max(depth);
        // Relocate from the child's unabridged bytecode. The optimized
        // stream can omit values needed by a different caller.
        let pool = &op.root.pool;
        for &instruction in op.root.plain.instructions() {
            match instruction {
                Inst::Compute(at) => self.expression(
                    graph,
                    &op.root,
                    &pool.compute[at as usize],
                    &mut child,
                    outer,
                )?,
                Inst::Call(at) => self.call(
                    &op.root,
                    &pool.call[at as usize],
                    &mut child,
                    outer,
                    depth.checked_add(1)?,
                )?,
                _ => return None,
            }
        }
        for key in &op.keys {
            let result = key.child?;
            let from = child.slots.get(&result.slot)?;
            let valued = (!key.empty && !key.path.is_empty() && !key.path.contains('.'))
                || matches!(result.present, M::Id(i) if matches!(op.root.masks.exprs[i as usize], Expr::Valued(s) if s == result.slot));
            if result.present != M::All && !(valued && from.available(&op.root, result)) {
                return None;
            }
            let local = Local {
                stage: from.stage,
                mask: Some(key.present),
            };
            frame.slots.insert(key.out, local);
            if caller.is_none() {
                self.stores.push((key.out, local, valued));
            }
        }
        Some(())
    }

    fn compile(
        graph: &CompiledGraph,
        seg: &SegPlan,
        instructions: &[Inst],
        end: usize,
        live: &Uses<'_>,
    ) -> Option<Block> {
        let mut link = Self::default();
        let mut frame = Frame::default();
        let mut laned = 0;
        for &op in instructions {
            match op {
                Inst::Compute(at) => {
                    link.expression(graph, seg, &seg.pool.compute[at as usize], &mut frame, None)?;
                    laned += 1;
                }
                Inst::Call(at) => {
                    link.call(seg, &seg.pool.call[at as usize], &mut frame, None, 1)?
                }
                _ => return None,
            }
        }
        let mut outputs = vec![None; link.faults.len()];
        let mut masks = Vec::new();
        let mut aliases = Vec::new();
        for (slot, local, valued) in link.stores {
            let observed = local.mask.filter(|m| live.observed(*m, end));
            if let Some(mask) = observed {
                masks.push((slot, mask, valued));
            } else if !live.escapes(slot, end) {
                continue;
            }
            if let Some(previous) = outputs[local.stage] {
                aliases.push((previous, slot));
            } else {
                outputs[local.stage] = Some(slot);
            }
        }
        let exports: Vec<_> = outputs.iter().map(Option::is_some).collect();
        let program = link.region.compile(&exports).ok()?;
        let bound = Self::sites(&program, &link.reads)?;
        let entries = link
            .faults
            .iter()
            .zip(&exports)
            .filter(|(_, keep)| **keep)
            .map(|((_, src), _)| (Arc::from(""), src.clone()))
            .collect();
        let code = LaneOp {
            node: link.faults.first()?.0,
            program: Program::Expression,
            uniform: link.reads.is_empty(),
            reads: link.reads,
            bound,
            outs: outputs.into_iter().flatten().collect(),
            list: None,
            stable: true,
            specialized: OnceLock::new(),
            own: Some(Box::new(Reduced { program, entries })),
            scope: None,
        };
        Some(Block {
            code,
            faults: link.faults,
            depth: link.depth,
            laned,
            masks,
            aliases,
        })
    }

    // When a linkage proof fails, bisect the candidate region at compile
    // time. A shorter adjacent chain may still have a legal register mapping.
    fn partition(
        graph: &CompiledGraph,
        seg: &SegPlan,
        instructions: &[Inst],
        start: usize,
        blocks: &mut Vec<RegionSpan>,
        uses: &Uses<'_>,
    ) {
        if instructions.len() == 1 && !matches!(instructions[0], Inst::Call(_)) {
            return;
        }
        let end = start + instructions.len();
        if let Some(body) = Self::compile(graph, seg, instructions, end, uses) {
            blocks.push(RegionSpan { start, end, body });
        } else if instructions.len() > 1 {
            let mid = instructions.len() / 2;
            Self::partition(graph, seg, &instructions[..mid], start, blocks, uses);
            Self::partition(graph, seg, &instructions[mid..], start + mid, blocks, uses);
        }
    }

    fn build(
        graph: &CompiledGraph,
        seg: &SegPlan,
        ops: &[Inst],
        uses: &Uses<'_>,
    ) -> Vec<RegionSpan> {
        let candidate = |op: Inst| match op {
            Inst::Compute(at) => {
                let lane = &seg.pool.compute[at as usize];
                lane.stable && lane.list.is_none() && matches!(lane.program, Program::Expression)
            }
            Inst::Call(at) => {
                let call = &seg.pool.call[at as usize];
                call.repeatable && call.previous.is_none()
            }
            _ => false,
        };
        let mut blocks = Vec::new();
        let mut start = 0;
        while start < ops.len() {
            let width = ops[start..].iter().take_while(|&&op| candidate(op)).count();
            if width == 0 {
                start += 1;
                continue;
            }
            let end = start + width;
            Self::partition(graph, seg, &ops[start..end], start, &mut blocks, uses);
            start = end;
        }
        blocks
    }
}

// Collapse each region to one instruction and relocate last uses to the
// new instruction coordinates. A value cannot retire halfway through a
// fused expression, even when only its first stage reads the register.
fn rewrite(
    ops: &[Inst],
    ranges: impl Iterator<Item = (usize, usize)>,
    last: &mut [(SlotId, usize)],
) -> Vec<Inst> {
    let mut output = Vec::with_capacity(ops.len());
    let mut old = 0;
    let mut pending = last.iter_mut().peekable();
    for (index, (start, end)) in ranges.enumerate() {
        let skipped = old - output.len();
        output.extend_from_slice(&ops[old..start]);
        while let Some((_, at)) = pending.next_if(|(_, at)| *at < end) {
            *at = if *at < start {
                *at - skipped
            } else {
                output.len()
            };
        }
        output.push(Inst::Fused(index as u32));
        old = end;
    }
    let skipped = old - output.len();
    output.extend_from_slice(&ops[old..]);
    for (_, at) in pending {
        *at -= skipped;
    }
    output
}

impl SegPlan {
    pub(in crate::compiled::graph::plan) fn link(
        &mut self,
        graph: &CompiledGraph,
        mut ops: Vec<Inst>,
    ) {
        let exit = match &self.end {
            SegEnd::Switch { .. } => {
                if let Some(predicate) = Linker::predicates(graph, self) {
                    self.pool.predicate = vec![predicate];
                }
                ops.extend(
                    (0..self.pool.predicate.len()).map(|index| Inst::Predicate(index as u32)),
                );
                Exit::Branch
            }
            SegEnd::Finish(_) => Exit::Return,
        };
        if self.nested.shared_writes {
            self.plain = Code::new(ops, exit, &[]);
            return;
        }
        let uses = Uses::analyse(self, &ops);
        let blocks = Linker::build(graph, self, &ops, &uses);
        let mut last = uses.release();
        if blocks.is_empty() {
            self.plain = Code::new(ops, exit, &last);
            return;
        }
        let optimized = rewrite(&ops, blocks.iter().map(|b| (b.start, b.end)), &mut last);
        let depth = blocks.iter().map(|b| b.body.depth).max().unwrap_or(0);
        self.pool.fused = blocks.into_iter().map(|b| b.body).collect();
        self.optimized = Some((Code::new(optimized, exit, &last), depth));
        self.plain = Code::new(ops, exit, &[]);
    }

    // Select the specialization at frame entry. The only interpreter is the
    // common VM. Both entry points contain the same instruction vocabulary.
    pub(super) fn specialized(&self, run: &Run<'_, '_>) -> bool {
        let Some((_, depth)) = &self.optimized else {
            return false;
        };
        if run.trace.is_some() {
            return false;
        }
        if *depth == 0 {
            return true;
        }
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().row_children {
            return false;
        }
        let ext = run.host.extensions;
        ext.depth.saturating_add(*depth) < ext.settings.max_depth
            && !run.graph.input_step().is_some_and(|step| {
                run.host.content.resolved_schemas.as_ref().is_some_and(|schemas| schemas.contains_key(&step.node.id))
                    || matches!(&step.node.kind,
                        crate::model::DecisionNodeKind::InputNode { content } if content.schema.is_some())
            })
    }

    #[inline]
    pub(super) fn code(&self, specialized: bool) -> &Code {
        match &self.optimized {
            Some((code, _)) if specialized => code,
            _ => &self.plain,
        }
    }
}

impl Run<'_, '_> {
    pub(super) fn dispatch(
        &mut self,
        seg: &SegPlan,
        block: &Block,
        positions: Option<&Rc<[usize]>>,
    ) {
        self.lane(seg, &block.code, positions, false);
        self.store.laned += block.laned;
        let count = positions.map_or(self.store.rows, |p| p.len());
        Census::movement("linked graph stages", block.faults.len() * count, 0);
        Census::movement("linked graph exports", block.code.outs.len() * count, 0);
        if block.depth != 0 {
            Census::movement("inlined call", count, 0);
        }
        for &(at, stage) in &self.failures {
            let row = positions.map_or(at, |p| p[at]);
            let (node, source) = &block.faults[stage];
            if let Some(step) = self.graph.step_at(*node) {
                self.store.errors.fail(
                    row,
                    &step.node,
                    Rc::from(crate::compiled::exact::Failure::expression(source)),
                );
            }
        }
        for &(from, to) in &block.aliases {
            self.store.slots[to as usize] = Some(self.store.leaf(from));
        }
        for &(slot, mask, valued) in &block.masks {
            let mut bits = if valued {
                self.store.leaf(slot).valued(self.store.rows)
            } else {
                Bits::ones(self.store.rows)
            };
            for &(at, _) in &self.failures {
                Bits::set(&mut bits, positions.map_or(at, |p| p[at]), false);
            }
            self.store.produce(mask, bits.into());
        }
    }
}

#[test]
fn last_uses_relocate_over_nested_call_and_domain_boundaries() {
    use Inst::*;
    let input = [
        Enter(0),
        Compute(0),
        Call(0),
        Compute(1),
        Leave(0),
        Lookup(0),
        Compute(2),
        Compute(3),
        MapCall(0),
    ];
    let mut last: Vec<_> = (0..input.len()).map(|pc| (pc as u32, pc)).collect();
    let output = rewrite(&input, [(1, 4), (6, 8)].into_iter(), &mut last);
    assert_eq!(
        output,
        [
            Enter(0),
            Fused(0),
            Leave(0),
            Lookup(0),
            Fused(1),
            MapCall(0)
        ]
    );
    assert_eq!(
        last,
        [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 2),
            (5, 3),
            (6, 4),
            (7, 4),
            (8, 5)
        ]
    );
}
