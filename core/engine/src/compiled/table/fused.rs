use super::{Column, Table};
use crate::compiled::bound::{Bound, Outs};
use crate::compiled::leaf::{Array, Bits, Leaf};
use zen_expression::lane::{Binding, LaneProgram, LaneRunner, Op, Term};

pub(super) struct FusedCells {
    program: LaneProgram,
    cells: Vec<(usize, usize)>,
}

impl Table {
    pub(super) fn fused(
        columns: &[Column],
        plain: &[(usize, usize, Term, u64)],
        lazy: bool,
    ) -> Option<FusedCells> {
        let mut entries: Vec<Term> = Vec::new();
        let mut labels: Vec<u64> = Vec::new();
        let mut cells: Vec<(usize, usize)> = Vec::new();
        for (index, column) in columns.iter().enumerate() {
            match column {
                Column::Field {
                    field, cells: set, ..
                } if !lazy && set.others() > 0 && !set.peelable() && field.path().is_some() => {
                    let Some(target) = field.single_term() else {
                        continue;
                    };
                    let sources: Option<Vec<(Term, u64)>> = (0..set.others())
                        .map(|other| {
                            let (program, _) = set.other(other)?;
                            let label = program.labels().first().copied().unwrap_or(0);
                            Some((program.single_term()?.clone(), label))
                        })
                        .collect();
                    let Some(sources) = sources else {
                        continue;
                    };
                    for (other, (source, label)) in sources.into_iter().enumerate() {
                        entries.push(Term::bind(source, target.clone(), Term::Bool(false)));
                        labels.push(label);
                        cells.push((index, other));
                    }
                }
                Column::Plain {
                    cells: programs, ..
                } if !lazy
                    || plain.len() <= 8
                    || !programs.iter().flat_map(|(p, _)| p).any(Self::heavy) =>
                {
                    for (_, cell, source, label) in
                        plain.iter().filter(|(column, _, _, _)| *column == index)
                    {
                        entries.push(source.clone());
                        labels.push(*label);
                        cells.push((index, *cell));
                    }
                }
                Column::Field { .. } | Column::Plain { .. } => {}
            }
        }
        if entries.is_empty() || entries.len() > Self::FUSED {
            return None;
        }
        LaneProgram::compile_cells(entries.into(), &labels)
            .ok()
            .map(|program| FusedCells { program, cells })
    }

    fn heavy(program: &LaneProgram) -> bool {
        program.program().steps.iter().any(|step| {
            matches!(
                step.op,
                Op::Call { .. } | Op::Method { .. } | Op::Closure(_) | Op::LoadCall(_)
            )
        })
    }

    pub(super) fn fused_truths(
        &self,
        runner: &mut LaneRunner,
        bound: &Bound,
    ) -> Option<Vec<Vec<u64>>> {
        let fused = self.fused.as_ref()?;
        let p = fused.program.program();
        let bound_only = p.site_keys.iter().all(|key| {
            key.as_deref()
                .is_some_and(|key| !matches!((bound.bind)(key), Binding::Row))
        });
        if p.opaque() || !bound_only {
            return None;
        }
        let rows = bound.rows();
        let mut outs = Outs::take();
        let mut failed: Vec<(usize, usize)> = Vec::new();
        bound.export(runner, &fused.program, None, &mut outs, |row, stage, _| {
            failed.push((row, stage))
        });
        let mut truths: Vec<Vec<u64>> = outs
            .iter_mut()
            .map(|out| Leaf::typed(Array::from_output(out)).truths(rows))
            .collect();
        truths.resize(fused.cells.len(), vec![0u64; rows.div_ceil(64)]);
        for (row, stage) in failed {
            if let Some(truth) = truths.get_mut(stage) {
                Bits::set(truth, row, false);
            }
        }
        Some(truths)
    }

    pub(super) fn fused_at(&self, column: usize, cell: usize) -> Option<usize> {
        self.fused
            .as_ref()?
            .cells
            .iter()
            .position(|c| *c == (column, cell))
    }

    pub(super) fn fuses(&self, column: usize) -> bool {
        self.fused
            .as_ref()
            .is_some_and(|fused| fused.cells.iter().any(|(c, _)| *c == column))
    }
}
