use super::frame::Frame;
use super::frame::{Fallbacks, Fault};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::output::{Output, Shape};
use crate::lane::program::{Kind, Layout, Program, Reg};
use crate::variable::Variable;
use crate::vm::VMError;
use std::rc::Rc;
use zen_types::symbol::Symbol;
use zen_types::variable::Shape as MapShape;

impl<M: LaneSet> Frame<M> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn collect_shapes(layout: &Layout, out: &mut Vec<Option<Rc<MapShape>>>) {
        match layout {
            Layout::Value(_) => {}
            Layout::Struct(fields) => {
                let keys: Vec<Symbol> = fields
                    .iter()
                    .rev()
                    .map(|(key, _)| Symbol::from(key.as_ref()))
                    .collect();
                let distinct = keys
                    .iter()
                    .enumerate()
                    .all(|(i, k)| keys[..i].iter().all(|x| x.as_str() != k.as_str()));
                out.push((distinct && keys.len() <= 32).then(|| MapShape::of(keys.iter())));
                fields
                    .iter()
                    .rev()
                    .for_each(|(_, field)| Self::collect_shapes(field, out));
            }
            Layout::List(items) => items
                .iter()
                .for_each(|item| Self::collect_shapes(item, out)),
        }
    }

    pub(super) fn assemble_taken(
        &mut self,
        layout: &Layout,
        lane: usize,
        mut next: Option<&mut usize>,
    ) -> Variable {
        match layout {
            Layout::Value(reg) => self.take(*reg, lane),
            Layout::Struct(fields) => {
                let shape = next.as_deref_mut().and_then(|n| {
                    *n += 1;
                    self.shapes.get(*n - 1).cloned().flatten()
                });
                if let Some(shape) = shape {
                    let values: Vec<Variable> = fields
                        .iter()
                        .rev()
                        .map(|(_, f)| self.assemble_taken(f, lane, next.as_deref_mut()))
                        .collect();
                    return Variable::from_object(crate::variable::VariableMap::from_shape(
                        shape, values,
                    ));
                }
                let mut map = crate::variable::VariableMap::with_capacity(fields.len());
                for (key, field) in fields.iter().rev() {
                    let value = self.assemble_taken(field, lane, next.as_deref_mut());
                    map.insert(Symbol::from(key.as_ref()), value);
                }
                Variable::from_object(map)
            }
            Layout::List(items) => {
                let values = items
                    .iter()
                    .map(|i| self.assemble_taken(i, lane, next.as_deref_mut()))
                    .collect();
                Variable::from_array(values)
            }
        }
    }

    fn child(&mut self, layout: &Layout, lane: usize, out: &mut Output, at: usize, failed: bool) {
        match layout {
            Layout::Struct(_) | Layout::List(_) => self.nested(layout, lane, out, at, failed),
            _ => self.cell(layout, lane, out, at, failed),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn nested(&mut self, layout: &Layout, lane: usize, out: &mut Output, at: usize, failed: bool) {
        self.cell(layout, lane, out, at, failed)
    }

    pub(super) fn cell(
        &mut self,
        layout: &Layout,
        lane: usize,
        out: &mut Output,
        at: usize,
        failed: bool,
    ) {
        if failed {
            out.fail_at(at);
        }
        match (layout, &mut out.shape) {
            (Layout::Struct(fields), Shape::Struct(outputs)) => {
                for ((_, field), (_, output)) in fields.iter().zip(outputs.iter_mut()) {
                    self.child(field, lane, output, at, failed);
                }
            }
            (Layout::List(items), Shape::List(child)) => {
                let width = items.len();
                for (i, item) in items.iter().enumerate() {
                    self.child(item, lane, child, at * width + i, failed);
                }
            }
            _ if failed => {}
            (Layout::Value(reg), Shape::Scalar) => self.scalar(*reg, lane, out, at),
            (layout, _) => {
                let value = self.assemble_taken(layout, lane, None);
                match out.kind() {
                    Kind::Dyn => out.values[at] = value,
                    _ => out.box_at(at, value),
                }
            }
        }
    }

    pub(super) fn scalar(&mut self, reg: Reg, lane: usize, out: &mut Output, at: usize) {
        let kind = out.kind();
        if kind == Kind::Dyn {
            out.values[at] = self.take(reg, lane);
            return;
        }
        let wide = kind == Kind::Num && self.wide[reg as usize].get(lane);
        if self.kind(reg) != kind || self.boxed[reg as usize].get(lane) || wide {
            let value = self.take(reg, lane);
            out.box_at(at, value);
            return;
        }
        let i = self.at(reg, lane);
        match kind {
            Kind::Num => {
                out.mant[at] = self.mant[i];
                out.scale[at] = self.scales[i];
            }
            Kind::Bool => out.set_bit(at, self.bits[reg as usize].get(lane)),
            Kind::Date => out.dates[at] = self.dates[i].0,
            Kind::List => self.push_list(i, out),
            _ => {
                let (a, b) = self.spans[i];
                out.push_text(self.arena.get(a as usize..b as usize).unwrap_or_default());
            }
        }
    }

    pub(super) fn bulk_lists(&self, base: usize, n: usize, out: &mut Output) -> bool {
        let Some(spans) = self.lists.get(base..base + n) else {
            return false;
        };
        let Some((a, b)) = Self::block(spans) else {
            return false;
        };
        let Some((mant, scales)) = self.items.numbers(a, b) else {
            return false;
        };
        out.extend_lists(mant, scales, spans.iter().map(|(_, end)| end - a as u32))
    }

    pub(super) fn push_list(&self, at: usize, out: &mut Output) {
        let (a, b) = self.lists[at];
        if let Shape::List(child) = &mut out.shape {
            match self.items.numbers(a as usize, b as usize) {
                Some((mant, scales)) => child.extend_nums(mant, scales),
                None => {
                    for i in a as usize..b as usize {
                        child.push_item(&self.items.get(i), &self.arena);
                    }
                }
            }
        }
        out.close();
    }

    pub fn export(&mut self, program: &Program, out: &mut Output, start: usize, n: usize) {
        let failed = !self.alive & M::all(n);
        match &program.layout {
            Some(layout) => self.export_shape(layout, out, start, n, failed),
            None => self.export_value(program.out, out, start, n, failed),
        }
        for lane in Lanes::of(failed) {
            let fault = self.errors[lane].take().unwrap_or_else(Fallbacks::fault);
            out.errors.push((
                (start + lane) as u32,
                crate::lane::output::Failure::new(fault),
            ));
        }
    }

    // Only for a single typed primitive register. Keep nulls, boxed
    // exceptions and failed lanes on the ordinary column export path.
    pub(crate) fn scalar_result(&self, reg: Reg) -> Option<Variable> {
        (self.alive.get(0)
            && self.soft.is_empty()
            && !self.boxed[reg as usize].get(0)
            && (self.kind(reg) != Kind::Num || !self.wide[reg as usize].get(0)))
        .then(|| self.value(reg, 0))
    }

    pub fn export_outputs(
        &mut self,
        program: &Program,
        outs: &mut [Output],
        start: usize,
        n: usize,
        mut failure: impl FnMut(usize, usize, Fault),
    ) {
        let failed = !self.alive & M::all(n);
        if !self.soft.is_empty() {
            // Visible outputs and collected faults are both in stage
            // order. A hidden stage contributes only a diagnostic.
            let mut next = 0;
            for (slot, (&reg, out)) in program.outputs.iter().zip(outs.iter_mut()).enumerate() {
                let mut unavailable = self.none();
                while let Some(entry) = self.soft.get(next) {
                    if let Some(export) = entry.export {
                        if export != slot {
                            break;
                        }
                        unavailable.set(entry.lane);
                    }
                    next += 1;
                }
                self.export_value(reg, out, start, n, unavailable);
            }
            for entry in self.soft.drain(..) {
                let fault = match entry.fault {
                    Some(fault) => fault,
                    None => self.errors[entry.lane]
                        .take()
                        .unwrap_or_else(Fallbacks::fault),
                };
                failure(start + entry.lane, entry.position.site as usize, fault);
            }
            return;
        }
        match (
            program.outputs.is_empty(),
            &program.layout,
            outs.first_mut(),
        ) {
            (true, Some(layout), Some(out)) => self.export_shape(layout, out, start, n, failed),
            (true, None, Some(out)) => self.export_value(program.out, out, start, n, failed),
            _ if program.observe_prefix && !failed.is_empty() => {
                // An observed region exports one register per stage. Later
                // faults cannot invalidate a value already seen by a probe.
                // Keep the terminal mask intact for the fault callback.
                for (stage, (&reg, out)) in program.outputs.iter().zip(outs.iter_mut()).enumerate()
                {
                    let mut unavailable = failed;
                    for lane in Lanes::of(failed) {
                        if stage < self.stages[lane].stage as usize {
                            unavailable.unset(lane);
                        }
                    }
                    self.export_value(reg, out, start, n, unavailable);
                }
            }
            _ => {
                for (reg, out) in program.outputs.iter().zip(outs.iter_mut()) {
                    self.export_value(*reg, out, start, n, failed);
                }
            }
        }
        for lane in Lanes::of(failed) {
            let fault = self.errors[lane].take().unwrap_or_else(Fallbacks::fault);
            failure(start + lane, self.stage_of(lane) as usize, fault);
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn export_shape(
        &mut self,
        layout: &Layout,
        out: &mut Output,
        start: usize,
        n: usize,
        failed: M,
    ) {
        if let Layout::Value(reg) = layout {
            if out.kind() == self.kinds[*reg as usize] && !matches!(out.shape, Shape::Struct(_)) {
                return self.export_value(*reg, out, start, n, failed);
            }
        }
        match (layout, &mut out.shape) {
            (Layout::Struct(fields), Shape::Struct(outputs)) => {
                for ((_, field), (_, output)) in fields.iter().zip(outputs.iter_mut()) {
                    self.export_shape(field, output, start, n, failed);
                }
                failed.store_bits(&mut out.failed, start, n);
            }
            (Layout::List(items), Shape::List(child))
                if failed.is_empty() && self.strided(items, child.kind(), n) =>
            {
                let width = items.len();
                for (i, item) in items.iter().enumerate() {
                    let Layout::Value(reg) = item else {
                        continue;
                    };
                    let base = *reg as usize * self.width;
                    for lane in 0..n {
                        let at = (start + lane) * width + i;
                        match child.kind() {
                            Kind::Num => {
                                child.mant[at] = self.mant[base + lane];
                                child.scale[at] = self.scales[base + lane];
                            }
                            _ => child.set_bit(at, self.bits[*reg as usize].get(lane)),
                        }
                    }
                }
            }
            _ => {
                for lane in 0..n {
                    self.cell(layout, lane, out, start + lane, failed.get(lane));
                }
            }
        }
    }

    pub(super) fn strided(&self, items: &[Layout], kind: Kind, n: usize) -> bool {
        let lanes = M::all(n);
        matches!(kind, Kind::Num | Kind::Bool)
            && items.iter().all(|item| match item {
                Layout::Value(reg) => {
                    let r = *reg as usize;
                    self.kinds[r] == kind && ((self.boxed[r] | self.wide[r]) & lanes).is_empty()
                }
                _ => false,
            })
    }

    pub(super) fn export_value(
        &mut self,
        reg: Reg,
        out: &mut Output,
        start: usize,
        n: usize,
        failed: M,
    ) {
        let r = reg as usize;
        let lanes = M::all(n);
        let base = r * self.width;
        let boxed = match self.kinds[r] {
            Kind::Num => {
                out.mant[start..start + n].copy_from_slice(&self.mant[base..base + n]);
                out.scale[start..start + n].copy_from_slice(&self.scales[base..base + n]);
                (self.boxed[r] | self.wide[r]) & lanes & !failed
            }
            Kind::Bool => {
                (self.bits[r] & lanes & !failed).store_bits(&mut out.bits, start, n);
                self.boxed[r] & lanes & !failed
            }
            Kind::Dyn => {
                for lane in Lanes::of(lanes & !failed) {
                    out.values[start + lane] = self.take(reg, lane);
                }
                self.none()
            }
            Kind::List => {
                let boxed = self.boxed[r] & lanes & !failed;
                let plain = lanes & !failed & !boxed;
                if plain != lanes || !self.bulk_lists(base, n, out) {
                    for lane in 0..n {
                        match plain.get(lane) {
                            true => self.push_list(base + lane, out),
                            _ => out.close(),
                        }
                    }
                }
                boxed
            }
            Kind::Date => {
                for (o, d) in out.dates[start..start + n]
                    .iter_mut()
                    .zip(&self.dates[base..base + n])
                {
                    *o = d.0;
                }
                self.boxed[r] & lanes & !failed
            }
            Kind::Str if out.coding() => {
                let boxed = self.boxed[r] & lanes & !failed;
                let plain = lanes & !failed & !boxed;
                let mut seen = [((u32::MAX, u32::MAX), 0i32); 16];
                for lane in 0..n {
                    if !plain.get(lane) {
                        out.push_empty();
                        continue;
                    }
                    let span = self.spans[base + lane];
                    let slot = &mut seen[(span.0 ^ (span.0 >> 4)) as usize % 16];
                    match slot.0 == span && out.coding() {
                        true => out.push_code(slot.1),
                        false => {
                            out.push_text(
                                self.arena
                                    .get(span.0 as usize..span.1 as usize)
                                    .unwrap_or_default(),
                            );
                            if let Some(code) = out.last_code() {
                                *slot = (span, code);
                            }
                        }
                    }
                }
                boxed
            }
            Kind::Str => {
                let boxed = self.boxed[r] & lanes & !failed;
                let spans = &self.spans[base..base + n];
                let clean = failed.is_empty() && boxed.is_empty();
                if let (true, Some(first)) = (clean, spans.first().copied()) {
                    if spans.iter().all(|span| *span == first) {
                        let text = self
                            .arena
                            .get(first.0 as usize..first.1 as usize)
                            .unwrap_or_default()
                            .as_bytes();
                        out.repeat_text(text, n);
                        return self.export_rest(out, start, n, failed, self.none(), reg);
                    }
                }
                if let (true, Some((a, b))) = (clean, Self::block(spans)) {
                    if let Some(text) = self.arena.get(a..b) {
                        let shift = out.data.len() as i64 - a as i64;
                        out.data.extend_from_slice(text.as_bytes());
                        out.offsets
                            .extend(spans.iter().map(|(_, end)| (*end as i64 + shift) as u32));
                        return self.export_rest(out, start, n, failed, self.none(), reg);
                    }
                }
                let plain = lanes & !failed & !boxed;
                for lane in 0..n {
                    if plain.get(lane) {
                        let (a, b) = self.spans[base + lane];
                        if let Some(text) = self.arena.get(a as usize..b as usize) {
                            out.data.extend_from_slice(text.as_bytes());
                        }
                    }
                    out.offsets.push(out.data.len() as u32);
                }
                boxed
            }
        };
        self.export_rest(out, start, n, failed, boxed, reg)
    }

    pub(super) fn export_rest(
        &mut self,
        out: &mut Output,
        start: usize,
        n: usize,
        failed: M,
        boxed: M,
        reg: Reg,
    ) {
        // Reset outputs normally have clear destination words. A draw
        // boundary may share a word with the prior block, and direct
        // exports can replace an existing range. Preserve both cases.
        let clear = |words: &[u64]| {
            words
                .get(start / 64..(start + n).div_ceil(64))
                .is_some_and(crate::lane::Bits::none)
        };
        if !boxed.is_empty() || !clear(&out.boxed) {
            for lane in Lanes::of(boxed) {
                let v = self.take(reg, lane);
                out.extra.push(((start + lane) as u32, v));
            }
            boxed.store_bits(&mut out.boxed, start, n);
        }
        if !failed.is_empty() || !clear(&out.failed) {
            failed.store_bits(&mut out.failed, start, n);
        }
    }

    pub fn take_result(&mut self, program: &Program, lane: usize) -> Result<Variable, VMError> {
        match self.alive.get(lane) {
            true => Ok(match &program.layout {
                Some(layout) => self.assemble_taken(layout, lane, Some(&mut 0)),
                None => self.take(program.out, lane),
            }),
            _ => Err(self.errors[lane]
                .take()
                .map(Fault::vm)
                .unwrap_or_else(Fallbacks::error)),
        }
    }
}

#[cfg(test)]
mod mask_tests {
    use super::*;
    use crate::context::{EvaluationContext, Pinned, Site};
    use crate::functions::{FunctionKind, InternalFunction};
    use crate::lane::{
        Binding, Bits, Column, Columns, Executor, LaneProgram, LaneRunner, Op, RecordScopes, Term,
        Values, Word,
    };
    use crate::Scope;
    use serde_json::json;

    fn fresh() -> EvaluationContext {
        EvaluationContext::batch(Pinned {
            seed: Some(123),
            ..Default::default()
        })
    }

    fn site(p: &Program) -> Site {
        p.steps
            .iter()
            .find_map(|step| match &step.op {
                Op::Call {
                    kind: FunctionKind::Internal(InternalFunction::Rand),
                    draw,
                    ..
                } => Some(*draw),
                _ => None,
            })
            .expect("rand draw")
    }

    // Stream 63 owns positions 63 and 64. It runs in the second block
    // as a unit, so that block begins at the last bit of the first word.
    fn repeated(n: usize) -> Vec<usize> {
        (0..n).map(|i| if i >= 64 { i - 1 } else { i }).collect()
    }

    #[test]
    fn scalar_handoff_matches_export_and_borrows_scratch_only_on_fallback() {
        let columns = Columns::new(3)
            .column("x", Column::new(Values::I64(&[0, 4, 9])))
            .column("s", Column::new(Values::Strs(&["", "two", "é"])))
            .column("d", Column::new(Values::Date(&[None, None, None])))
            .column(
                "amount",
                Column::with_validity(
                    Values::Scaled {
                        mant: &[99, 1200, 30],
                        scale: &[2, 3, 1],
                    },
                    &[0b110],
                    0,
                ),
            );
        let mut runner = LaneRunner::new();
        let mut scratch = Vec::new();
        let mut reference = Vec::new();
        let scopes = vec![Scope::default(); 3];
        let projected = LaneProgram::compile_many(&[("a", "x"), ("b", "x > 0")], false)
            .unwrap()
            .project_outputs(&[1])
            .unwrap();
        let term = |s| LaneProgram::standard(s).unwrap();
        for (program, row, direct) in [
            (term("amount"), 0, false),
            (term("amount"), 1, true),
            (term("s"), 2, true),
            (term("x > 5"), 1, true),
            (term("d"), 1, false),
            (term("{v: x}"), 2, false),
            (projected, 1, false),
            (term("rand(10) > 4"), 2, true),
            (term("(rand(10) + 1) / x"), 0, false),
            (term("amount"), 2, true),
            (term("amount"), 0, false),
        ] {
            let program = program.specialize_columns(&columns).unwrap();
            let p = program.program();
            let sites: Vec<_> = p
                .read_sites()
                .map(|key| key.map_or(Binding::Row, |name| columns.bind(name)))
                .collect();
            let (context, baseline) = (fresh(), fresh());
            let mut faults = Vec::new();
            let mut expected = Vec::new();
            let mut prepared = false;
            let (mark, buffer) = (&mut prepared, &mut scratch);
            let cell = runner.evaluate_record_result(
                &program,
                &context,
                RecordScopes::Supplied(&scopes),
                &columns,
                &sites,
                &[],
                Some(&[row]),
                true,
                move || {
                    *mark = true;
                    buffer
                },
                |i, stage, _| faults.push((i, stage)),
            );
            runner.evaluate_record_scopes(
                &program,
                &baseline,
                RecordScopes::Supplied(&scopes),
                &columns,
                &sites,
                &[],
                Some(&[row]),
                &mut reference,
                |i, stage, _| expected.push((i, stage)),
            );
            assert_eq!(faults, expected);
            assert_eq!(cell.is_some(), direct, "{:?}", program.source());
            assert_eq!(prepared, !direct);
            let value = if let Some(value) = cell {
                Some(value)
            } else {
                assert_eq!(scratch[0].failed(), reference[0].failed());
                assert_eq!(scratch[0].boxed(), reference[0].boxed());
                assert_eq!(scratch[0].kind(), reference[0].kind());
                scratch[0].variable(0).map(Result::unwrap)
            };
            let expected = reference[0].variable(0).map(Result::unwrap);
            if let (Some(Variable::Number(a)), Some(Variable::Number(b))) = (&value, &expected) {
                assert_eq!(a.scale(), b.scale());
            }
            if reference[0].kind() == Kind::Date {
                // Dynamic dates compare handle identity. Compare the
                // preserved physical cells instead of fresh handles.
                assert_eq!(scratch[0].dates(), reference[0].dates());
            } else {
                assert_eq!(value, expected);
            }
            if p.draws {
                let draw = site(p);
                for i in 0..3 {
                    assert_eq!(context.next_u64(i, draw), baseline.next_u64(i, draw));
                }
            }
        }
    }

    #[test]
    fn empty_export_masks_clear_reused_ranges_across_a_word_boundary() {
        let mut output = Output::new();
        output.reset(Kind::Bool, 67);
        output.boxed = Bits::of(67, |i| (62..66).contains(&i));
        output.failed = output.boxed.clone();
        let mut frame = Frame::<Word>::default();
        frame.export_rest(&mut output, 63, 2, Word::none(2), Word::none(2), 0);
        let remaining = Bits::of(67, |i| matches!(i, 62 | 65));
        assert_eq!(output.boxed(), remaining.as_slice());
        assert_eq!(output.failed(), remaining.as_slice());
    }

    #[test]
    fn isolated_outputs_keep_errors_nulls_and_draws_in_dense_and_selected_order() {
        let cells = LaneProgram::compile_cells(
            ["len(xs)", "true", "rand(10)", "flag"]
                .map(Term::text)
                .into(),
            &[10, 20, 30, 40],
        )
        .unwrap();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for n in [65, 128, 130, 64, 65] {
            let bad = |i| i == 7 || n > 65 && matches!(i, 62 | 63 | 64 | 127);
            let xs: Vec<_> = (0..n)
                .map(|i| Variable::from(if bad(i) { json!(false) } else { json!([1, 2]) }))
                .collect();
            let bits = Bits::of(n + 5, |i| i % 3 == 0);
            let valid = Bits::of(n + 11, |i| !matches!(i % 64, 10 | 11 | 14));
            let flag = Column::with_validity(
                Values::Bool {
                    bits: &bits,
                    offset: 5,
                },
                &valid,
                11,
            );
            let columns = Columns::new(n)
                .column("xs", Column::new(Values::Any(&xs)))
                .column("flag", flag);
            let plan = cells.specialize_columns(&columns).unwrap();
            let p = plan.program();
            let draw = site(p);
            let bound: Vec<_> = p
                .read_sites()
                .map(|key| key.map_or(Binding::Row, |name| columns.bind(name)))
                .collect();
            let streams = repeated(n);
            let scopes = vec![Scope::default(); n];
            for selected in [false, true, true, false] {
                let context = if selected {
                    fresh()
                } else {
                    fresh().rows(&streams)
                };
                let reference = fresh();
                let source = |i: usize| if selected { streams[i] } else { i };
                if n == 65 {
                    let blocks = Executor::blocks(n, 1024, p.draws, &context, source);
                    assert_eq!(blocks.as_slice(), &[(0, 63), (63, 2)]);
                }
                let mut faults = Vec::new();
                let fail = |row, stage, _| faults.push((row, stage));
                if selected {
                    runner.evaluate_sites(
                        &plan,
                        &context,
                        &scopes,
                        &columns,
                        &bound,
                        Some(&streams),
                        &mut outputs,
                        fail,
                    );
                } else {
                    runner.evaluate_columns_many(&plan, &context, &columns, &mut outputs, fail);
                }
                let failed = Bits::of(n, |i| bad(source(i)));
                assert_eq!(
                    faults,
                    Bits::rows(&failed).map(|i| (i, 0)).collect::<Vec<_>>()
                );
                assert_eq!(outputs[0].failed(), failed.as_slice());
                assert_eq!(outputs[1].bools(), Bits::ones(n).as_slice());
                assert_eq!(outputs[3].kind(), Kind::Bool);
                assert_eq!(
                    outputs[3].boxed(),
                    Bits::of(n, |i| !flag.valid(source(i))).as_slice()
                );
                for (i, &stream) in streams.iter().enumerate() {
                    let row = source(i);
                    let length = outputs[0].variable(i);
                    if bad(row) {
                        assert!(length.is_none());
                    } else {
                        assert_eq!(length.unwrap().unwrap().to_value(), 2);
                    }
                    let expected = reference.random_int(stream, draw, 10).unwrap();
                    assert_eq!(
                        outputs[2].variable(i).unwrap().unwrap().to_value(),
                        expected
                    );
                    assert_eq!(
                        outputs[3].variable(i).unwrap().unwrap().to_value(),
                        flag.variable(row).to_value()
                    );
                }
                for (i, &stream) in streams.iter().enumerate() {
                    assert_eq!(
                        context.next_u64(source(i), draw),
                        reference.next_u64(stream, draw)
                    );
                }
            }
        }
    }

    #[test]
    fn struct_and_projected_masks_follow_the_same_error_rows_as_scalars() {
        let streams = repeated(130);
        let n = streams.len();
        let bad = |row| matches!(row, 7 | 63 | 66 | 127);
        let xs: Vec<_> = (0..n)
            .map(|i| Variable::from(if bad(i) { json!(false) } else { json!([1]) }))
            .collect();
        let columns = Columns::new(n).column("xs", Column::new(Values::Any(&xs)));
        let rows: Vec<_> = (0..n).map(|i| Scope::new(columns.row(i))).collect();
        let fresh_rows = || fresh().rows(&streams);
        let failed = Bits::of(n, bad);
        let shape = LaneProgram::standard(
            "{ok: true, inner: {flags: [true, false], sample: rand(10)}, size: len(xs)}",
        )
        .unwrap();
        let projected = LaneProgram::compile_many_located(
            &[
                ("skip", "0"),
                ("ok", "true"),
                ("sample", "rand(10)"),
                ("size", "len(xs)"),
            ],
            false,
            &[5, 6, 7, 8],
        )
        .unwrap()
        .project_outputs(&[1, 2, 3])
        .unwrap();
        let mut runner = LaneRunner::new();
        let mut output = Output::new();
        let mut many = Vec::new();
        let expected = runner.evaluate(&shape, &fresh_rows(), &rows);
        for plan in [&shape, &shape.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_into(plan, &fresh_rows(), &columns, &mut output);
            assert_eq!(output.failed(), failed.as_slice());
            assert_eq!(output.fields().len(), 3);
            for (_, field) in output.fields() {
                assert_eq!(field.failed(), failed.as_slice());
            }
            for (i, expected) in expected.iter().enumerate() {
                let result = output.variable(i).unwrap();
                if bad(i) {
                    assert!(expected.is_err() && result.is_err());
                } else {
                    assert_eq!(
                        result.unwrap().to_value(),
                        expected.as_ref().unwrap().to_value()
                    );
                }
            }
        }
        for plan in [&shape, &projected, &shape] {
            let mut faults = Vec::new();
            runner.evaluate_columns_many(
                plan,
                &fresh_rows(),
                &columns,
                &mut many,
                |row, stage, _| {
                    faults.push((row, stage));
                },
            );
            let stage = if many.len() == 1 { 0 } else { 2 };
            assert_eq!(
                faults,
                Bits::rows(&failed)
                    .map(|row| (row, stage))
                    .collect::<Vec<_>>()
            );
            for out in &many {
                assert_eq!(out.failed(), failed.as_slice());
            }
            for (i, expected) in expected.iter().enumerate() {
                let result = many[0].variable(i);
                if bad(i) {
                    assert!(result.is_none());
                } else if many.len() == 1 {
                    assert_eq!(
                        result.unwrap().unwrap().to_value(),
                        expected.as_ref().unwrap().to_value()
                    );
                } else {
                    assert_eq!(result.unwrap().unwrap().to_value(), true);
                }
            }
        }
    }

    #[test]
    fn closure_truths_keep_draw_positions_across_unaligned_parent_groups() {
        let values = Column::new(Values::I64(&[1; 132]));
        let xs = Column::new(Values::List {
            offsets: &[0, 63, 65, 127, 132],
            child: (&values).into(),
        });
        let columns = Columns::new(4).column("xs", xs);
        let plan = LaneProgram::standard("count(xs, # == rand(1))").unwrap();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            let draw = plan
                .program()
                .steps
                .iter()
                .find_map(|step| match &step.op {
                    Op::Closure(c) => Some(site(&c.body)),
                    _ => None,
                })
                .unwrap();
            for rows in [[0, 1, 2, 3], [2, 0, 1, 1]] {
                let context = fresh();
                let reference = fresh();
                runner.evaluate_bound_into(
                    plan,
                    &context,
                    &vec![Scope::default(); 4],
                    &columns,
                    &|key| columns.bind(key),
                    Some(&rows),
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                for (i, row) in rows.into_iter().enumerate() {
                    let (a, b) = xs.list_range(row).unwrap();
                    let count = (a..b)
                        .filter(|_| reference.random_int(row, draw, 1) == Some(1))
                        .count();
                    assert_eq!(outputs[0].variable(i).unwrap().unwrap().to_value(), count);
                }
                for row in 0..4 {
                    assert_eq!(context.next_u64(row, draw), reference.next_u64(row, draw));
                }
            }
        }
    }
}
