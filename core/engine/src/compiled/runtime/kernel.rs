//! The only expression call convention in the runtime. The columns own
//! their buffers through the end of the Lane call, including list children.
use super::distinct::Distinct;
use super::faults::Capture;
use super::scratch::{Bound, Outs, Scopes};
use super::*;
use crate::compiled::census::Census;
use crate::compiled::core::list::Offsets;
use crate::compiled::leaf::{
    ArmRows, Arms, Array, Bits, Destinations, Leaf, LengthBinding, NativePlan, NativeView,
    PackedList,
};
use smallvec::SmallVec;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::RecordBinding;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, LaneRunner, PackedView, Values};
use zen_expression::Scope;

pub(super) type Active = ArmRows;
pub(super) type Outputs<'a> = SmallVec<[Leaf<'a>; 1]>;

// Lane numbers results from zero even when it borrows a selection.
// Destinations stay in the surrounding file/domain's coordinates.
pub(super) enum Candidates {
    Dense(usize),
    Rows(Destinations),
}

impl Candidates {
    // The branch schedule supplies OrderedRows and register selections
    // only filter file order. Thus a full-length selection is identity.
    pub(super) fn ordered(rows: usize, selected: Option<&Rc<[usize]>>) -> Self {
        debug_assert!(selected.is_none_or(|at| {
            at.is_sorted_by(|a, b| a < b) && at.last().is_none_or(|&i| i < rows)
        }));
        match selected {
            Some(at) if at.len() != rows => Self::Rows(Destinations::Shared(at.clone())),
            _ => Self::Dense(rows),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Dense(n) => *n,
            Self::Rows(at) => at.len(),
        }
    }

    fn selection(&self) -> Option<&[usize]> {
        match self {
            Self::Dense(_) => None,
            Self::Rows(at) => Some(at),
        }
    }

    // A prior split already owns the survivor list. Compact it in place.
    // On the first split keep the original selection until a row drops.
    fn retain(&mut self, remaining: Option<usize>, mut keep: impl FnMut(usize, usize) -> bool) {
        if let Self::Rows(Destinations::Selected(rows)) = self {
            let mut local = 0;
            rows.retain(|&mut row| {
                let retain = keep(local, row);
                local += 1;
                retain
            });
            return;
        }
        let n = self.len();
        let at = self.selection();
        let row = |i| at.map_or(i, |a| a[i]);
        let Some(first) = (0..n).find(|&i| !keep(i, row(i))) else {
            return;
        };
        let mut live = Active::with_capacity(remaining.unwrap_or(first));
        live.extend((0..first).map(row));
        for i in first + 1..n {
            let dest = row(i);
            if keep(i, dest) {
                live.push(dest);
            }
        }
        if !live.is_empty() {
            Census::domain("choice survivor rows", live.len(), size_of::<usize>());
        }
        *self = Self::Rows(live.into());
    }
}

pub(super) type Groups = SmallVec<[(usize, Candidates); 2]>;

pub(super) enum Decisions {
    Rows(Hits),
    Groups(Groups),
}

impl Decisions {
    // A member predicate failure can revoke winners from an earlier
    // arm. Recover row coordinates only on that exceptional path.
    pub(super) fn into_hits(self, count: usize) -> Hits {
        match self {
            Self::Rows(hits) => hits,
            Self::Groups(groups) => {
                let mut hits = Hits::empty(true, count);
                for (arm, rows) in groups {
                    let at = rows.selection();
                    for i in 0..rows.len() {
                        hits.push(at.map_or(i, |a| a[i]), arm);
                    }
                }
                hits
            }
        }
    }
}

impl Compute {
    fn result<'a>(&self, rows: usize, leaves: Outputs<'a>) -> Data<'a> {
        if self.outputs.is_empty() {
            Data::one(
                Arc::from(""),
                leaves
                    .into_iter()
                    .last()
                    .unwrap_or_else(|| Leaf::nulls(rows)),
            )
        } else {
            Data::from_fields(rows, self.outputs.iter().cloned().zip(leaves).collect())
        }
    }
}

// A direct table path has no local scope or root reads. The header may
// borrow a scalar field, but a member, missing path or unsupported storage
// still needs Lane. Keep the probe tied to its expression and live input
// through that issue, including on the unregistered diagnostic path.
pub(super) struct PathProbe<'d, 'a> {
    program: &'d Expression,
    input: &'d Data<'a>,
    positions: layout::Bound<expression::Positions>,
}

impl<'d, 'a> PathProbe<'d, 'a> {
    pub(super) fn new(program: &'d Expression, input: &'d Data<'a>) -> Option<Self> {
        debug_assert!(program.path().is_some() && program.columns().is_some());
        if input.root().is_some() {
            return None;
        }
        Some(Self {
            program,
            input,
            positions: program.positions(input),
        })
    }

    pub(super) fn field(&self) -> Option<&Leaf<'a>> {
        let [data::Read::Field(slot)] = self.positions.as_slice() else {
            return None;
        };
        let field = &self.input.fields[*slot].1;
        (field.len() == self.input.rows).then_some(field)
    }

    pub(super) fn eval(
        &self,
        kernel: &mut Kernel<'_, 'a>,
        rows: &[usize],
        stage: usize,
        capture: &Capture<'_>,
    ) -> Leaf<'a> {
        debug_assert!(!rows.is_empty());
        let selection = (rows.len() != self.input.rows).then_some(rows);
        kernel
            .issue(
                self.program,
                self.input,
                selection,
                stage,
                capture,
                None,
                Some(&self.positions),
            )
            .columns()
            .into_iter()
            .next()
            .unwrap_or_else(|| Leaf::nulls(rows.len()))
    }
}

// Keep a single cell unshared until it actually escapes. In particular,
// a predicate can consume its boolean without building a column. A typed
// missing cell still needs Lane's validity mask and stays in Columns.
pub(super) enum Evaluation<'a> {
    Cell(Variable),
    Columns(Outputs<'a>),
}

impl<'a> Evaluation<'a> {
    fn extract(outs: &mut [zen_expression::lane::Output]) -> Self {
        if let [out] = outs {
            if let Some(value) = Array::single(out) {
                return Self::Cell(value);
            }
            return Self::Columns(Outputs::from_buf([Leaf::typed(Array::from_output(out))]));
        }
        Self::Columns(outs.iter_mut().map(Leaf::output).collect())
    }

    pub(super) fn columns(self) -> Outputs<'a> {
        match self {
            Self::Cell(value) => {
                Census::domain("Lane cell published", 1, size_of::<Variable>());
                Outputs::from_buf([Leaf::Any(Rc::from([value]))])
            }
            Self::Columns(values) => values,
        }
    }

    // Lane can change the physical result between issues (including a
    // mixed or singleton selection). Bind only this completed result.
    pub(super) fn predicate(&self) -> Predicate<'_, 'a> {
        let leaf = match self {
            Self::Cell(Variable::Bool(value)) => return Predicate::Cell(Some(*value)),
            Self::Cell(_) => return Predicate::Cell(None),
            Self::Columns(values) => &values[0],
        };
        let column = match leaf {
            Leaf::Typed(array) => array.column(),
            Leaf::Input(input) => input.column,
            _ => return Predicate::Indirect(leaf),
        };
        let Values::Bool { bits, offset } = column.values else {
            return Predicate::Indirect(leaf);
        };
        // Discard complete leading words once. Even an offset beyond
        // the buffer then reads as zero, including in Bits::word.
        fn window(bits: &[u64], offset: usize) -> (&[u64], usize) {
            (bits.get(offset / 64..).unwrap_or_default(), offset % 64)
        }
        let (bits, offset) = window(bits, offset);
        Census::domain("predicate boolean bits", leaf.len(), 0);
        Predicate::Bits {
            bits,
            offset,
            valid: column.validity.map(|(bits, offset)| window(bits, offset)),
        }
    }
}

pub(super) enum Predicate<'s, 'a> {
    Bits {
        bits: &'s [u64],
        offset: usize,
        valid: Option<(&'s [u64], usize)>,
    },
    Cell(Option<bool>),
    Indirect(&'s Leaf<'a>),
}

impl Predicate<'_, '_> {
    // Row is the compact result ordinal, never the caller's destination.
    // Only a required boolean distinguishes a cast failure from a miss.
    #[inline]
    pub(super) fn get(&self, row: usize, required: bool) -> Option<bool> {
        match self {
            Self::Bits {
                bits,
                offset,
                valid,
            } => valid
                .is_none_or(|(mask, at)| Bits::get(mask, at + row))
                .then(|| Bits::get(bits, offset + row)),
            Self::Cell(value) => {
                debug_assert_eq!(row, 0);
                // A failed unary cast never consumed a truth value.
                if !required || value.is_some() {
                    Census::domain("Lane predicate cell", 1, 0);
                }
                *value
            }
            Self::Indirect(leaf) => leaf.boolean(row),
        }
    }

    #[inline]
    fn passes(&self, row: usize) -> bool {
        self.get(row, false) == Some(true)
    }

    // Size both sides of a split without scanning dynamic cells twice.
    fn count(&self, rows: usize) -> Option<usize> {
        let Self::Bits {
            bits,
            offset,
            valid,
        } = self
        else {
            return None;
        };
        Some(
            (0..rows)
                .step_by(64)
                .map(|i| {
                    let mut word = Bits::word(bits, offset + i, rows - i);
                    if let Some((mask, at)) = valid {
                        word &= Bits::word(mask, at + i, 64);
                    }
                    word.count_ones() as usize
                })
                .sum(),
        )
    }

    // Assertions already own an output mask. Copy whole words directly
    // into that mask, with independent value and validity bit offsets.
    fn mask(&self, rows: usize) -> Vec<u64> {
        let Self::Bits {
            bits,
            offset,
            valid,
        } = self
        else {
            return Bits::of(rows, |row| self.passes(row));
        };
        let mut out = Bits::window(bits, *offset, rows);
        if let Some((mask, at)) = valid {
            for (i, word) in out.iter_mut().enumerate() {
                *word &= Bits::word(mask, at + i * 64, 64);
            }
        }
        out
    }
}

#[cfg(test)]
mod predicate_tests {
    use super::*;
    use crate::compiled::leaf::Store;
    use inspect::ColumnEvent::Domain;

    #[test]
    fn singleton_handoff_preserves_typed_nulls_and_selected_failure_coordinates() {
        let columns = Columns::new(3).column(
            "x",
            Column::with_validity(Values::I64(&[17, 0, 4]), &[0b110], 0),
        );
        let data = Data::input(&columns);
        let read = Expression::from(
            LaneProgram::standard("x")
                .unwrap()
                .specialize_columns(&columns)
                .unwrap(),
        );
        let divide = Expression::from(LaneProgram::standard("12 / (x == 0 ? 1 + {} : x)").unwrap());
        for trace in [false, true] {
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let context = EvaluationContext::default();
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, false);
            for (code, row, expected) in [
                (&divide, 2, Some(3)),
                (&read, 0, None),
                (&divide, 1, None),
                (&divide, 2, Some(3)),
            ] {
                inspect::take_vectors();
                inspect::record_columns();
                let result =
                    kernel.eval_bound(code, &data, Some(&[row]), 7, &Capture::Commit, None);
                let work = inspect::columns();
                assert_eq!(inspect::take_vectors(), (1, 1));
                assert_eq!(
                    work.contains(&Domain("Lane direct scalar", 1)),
                    expected.is_some(),
                    "{work:?}"
                );
                match (expected, result) {
                    (Some(n), Evaluation::Cell(value)) => assert_eq!(value.to_value(), n),
                    (None, Evaluation::Columns(leaves)) => {
                        let column = leaves[0].materialize_lane_column();
                        assert!(!column.valid(0));
                        assert!(matches!(column.variable(0), Variable::Null));
                    }
                    _ => panic!("unexpected scalar delivery at row {row}"),
                }
            }
            assert_eq!(faults.count(), 1);
            assert_eq!(faults[1].as_ref().unwrap().stage, 7);
        }
    }

    #[test]
    fn predicates_borrow_independent_windows_and_trim_the_assertion_tail() {
        let rows = 131;
        let values = Bits::of(69 + rows + 64, |i| i % 3 != 1);
        let valid = Bits::of(127 + rows + 64, |i| i % 5 != 2);
        let input = Leaf::input(
            Column::with_validity(
                Values::Bool {
                    bits: &values,
                    offset: 69,
                },
                &valid,
                127,
            ),
            rows,
        );
        let typed = Leaf::typed(Array::parts(
            Store::Bool(Bits::window(&values, 69, rows)),
            Some(Bits::window(&valid, 127, rows)),
            rows,
        ));
        for leaf in [input, typed] {
            let result = Evaluation::Columns(Outputs::from_buf([leaf]));
            inspect::record_columns();
            let test = result.predicate();
            let expected = |i: usize| ((127 + i) % 5 != 2).then_some((69 + i) % 3 != 1);
            for i in (0..rows).chain([130, 63, 0, 63]) {
                assert_eq!(test.get(i, true), expected(i));
            }
            assert_eq!(
                test.mask(rows),
                Bits::of(rows, |i| expected(i) == Some(true))
            );
            assert_eq!(
                test.count(rows),
                Some((0..rows).filter(|&i| expected(i) == Some(true)).count())
            );
            assert_eq!(
                inspect::columns(),
                vec![Domain("predicate boolean bits", rows)]
            );
        }
    }

    #[test]
    fn indirect_first_hits_materialize_only_after_the_first_dense_miss() {
        let expr = || Expression::from(LaneProgram::standard("flag").unwrap());
        let choice = Choice {
            tests: vec![Test::Expr(expr()), Test::Always],
            values: vec![Some(expr()), Some(expr())],
            invalid_values: Vec::new(),
            output: Some("v".into()),
            first: true,
            suppress: false,
        };
        for mixed in [false, true] {
            let input = Leaf::Any(Rc::from([
                Variable::Bool(true),
                Variable::Bool(true),
                if mixed {
                    Variable::Null
                } else {
                    Variable::Bool(true)
                },
                Variable::Bool(true),
            ]));
            let mut runner = LaneRunner::new();
            let context = EvaluationContext::default();
            let mut failures = Faults::empty(4);
            let mut kernel = Kernel::new(&context, &mut runner, &mut failures, false, false);
            inspect::record_columns();
            let (decisions, _) = kernel.decide(
                &choice,
                4,
                Candidates::Dense(4),
                &plan::ChoiceDelivery::Groups,
                |_, _, selection, arm, _| {
                    assert!(selection.is_none());
                    assert_eq!(arm, 0);
                    Evaluation::Columns(Outputs::from_buf([input.clone()]))
                },
            );
            let Decisions::Groups(groups) = decisions else {
                panic!("unexpected row hits");
            };
            let log = inspect::columns();
            if mixed {
                assert_eq!(groups.len(), 2);
                assert_eq!(groups[0].1.selection().unwrap(), [0, 1, 3]);
                assert_eq!(groups[1].1.selection().unwrap(), [2]);
                assert!(log.contains(&Domain("choice selected rows", 3)));
            } else {
                assert!(matches!(groups.as_slice(), [(0, Candidates::Dense(4))]));
                assert!(!log.iter().any(|e| matches!(
                    e,
                    Domain("choice selected rows" | "choice survivor rows", _)
                )));
            }
        }
    }

    #[test]
    fn sparse_predicates_keep_false_distinct_from_hidden_and_mixed_cells() {
        let dict = Column::with_validity(
            Values::Bool {
                bits: &[0b1010],
                offset: 1,
            },
            &[3],
            0,
        );
        let values = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 1, 2, -1, 0],
                values: Dictionary::Column(&dict),
            }),
            5,
        );
        let sparse = Leaf::scattered(
            Leaf::masked(values, &Rc::from([0b01111])),
            Rc::from([3, 65, 127, 129, 255]),
            256,
        );
        let picked = sparse.borrow_rows(&Rc::from([65, 3, 65, 3, 0, 127, 129, 255]));
        let mixed = Leaf::Any(Rc::from([Variable::Number(1.into()), Variable::Null]));
        let selected = Leaf::stitched(
            vec![picked, mixed],
            Rc::from([
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 4),
                (0, 5),
                (0, 6),
                (0, 7),
                (1, 0),
                (1, 1),
            ]),
        );
        let result = Evaluation::Columns(Outputs::from_buf([selected]));
        inspect::record_columns();
        let test = result.predicate();
        for i in 0..10 {
            assert_eq!(test.get(i, true), (i < 4).then_some(i % 2 == 1));
        }
        assert_eq!(test.mask(10), [0b1010]);
        assert!(!inspect::columns().iter().any(|event| {
            matches!(
                event,
                Domain(
                    "predicate boolean bits" | "full scatter" | "dense gather",
                    _
                )
            )
        }));
    }
}

// The expression has exactly one distinct '$' operand (possibly many
// read sites), no '$.member' reads and no dynamic scope. Only this call
// borrows the header. It never overwrites the previous reference register.
#[derive(Clone, Copy)]
pub(super) struct HeaderArgument<'k, 'a> {
    slot: usize,
    value: &'k Leaf<'a>,
}

impl HeaderArgument<'_, '_> {
    pub(super) fn replaces(&self, slot: usize) -> bool {
        self.slot == slot
    }
}

// A register invocation borrows the file through the Lane call. Structural
// reads on the general path can create leaves and own them for that call.
// A mutable expression must see preceding writes at every load.
#[derive(Clone, Copy)]
pub(super) enum Inputs<'k, 'a> {
    Registers(&'k registers::File<'a>, &'k registers::Arguments),
    Predicate(
        &'k registers::File<'a>,
        &'k registers::Arguments,
        HeaderArgument<'k, 'a>,
    ),
    Fields(&'k [Leaf<'a>]),
    Rows,
}

// Only a matching scatter proves that the ordinal slice is already a
// compact operand domain. Other fields can then borrow those same indices.
enum Projection<'k, 'a> {
    Column(&'k Leaf<'a>),
    Gather(Rc<[usize]>),
}

impl<'k, 'a> Inputs<'k, 'a> {
    // A direct column never requires an offset directory, a structural
    // receiver or a return adapter. Native dictionaries can hide lists.
    fn direct(self, index: usize, program: &Expression) -> bool {
        match self.get(index) {
            Leaf::Any(_) | Leaf::Joined(_) => true,
            Leaf::Masked(mask) => matches!(mask.parts().0, Leaf::Joined(_)),
            leaf @ Leaf::Typed(_) => {
                !leaf.immutable_scalar_list()
                    || !matches!(program.record_use(index), expression::RecordUse::Return(_))
            }
            Leaf::Input(i) => !matches!(
                i.column.values,
                Values::Struct { .. }
                    | Values::List { .. }
                    | Values::Dict {
                        values: Dictionary::Column(_),
                        ..
                    }
            ),
            Leaf::Picked(pick) => {
                let source = pick.parts().0;
                !program.length_only(index) && source.flat_operand(source.len())
            }
            _ => false,
        }
    }

    fn descriptor(self, index: usize) -> Option<ItemLayout<'k>> {
        match self.get(index) {
            Leaf::Input(input) => Some(ItemLayout::Immutable(&input.descriptor)),
            _ => None,
        }
    }

    fn register(self, index: usize) -> Option<(&'k registers::File<'a>, registers::Reg)> {
        match self {
            Self::Predicate(_, _, header) if header.replaces(index) => None,
            Self::Registers(file, args) | Self::Predicate(file, args, _) => {
                Some((file, args.columns()[index]))
            }
            _ => None,
        }
    }

    fn projection(
        self,
        program: &Expression,
        width: usize,
        rows: usize,
        at: &[usize],
        lengths: bool,
    ) -> Option<Projection<'k, 'a>> {
        use expression::RecordUse;
        let mut gather = false;
        let mut flat = true;
        let mut shared = None;
        for index in 0..width {
            if self
                .register(index)
                .is_some_and(|(file, reg)| file.deferred(reg))
            {
                gather = true;
                continue;
            }
            let field = self.get(index);
            if matches!(field, Leaf::Scattered(_)) && field.len() == rows {
                if let Some((positions, inner)) = field.compact_operand(at) {
                    if width == 1 {
                        return Some(Projection::Column(inner));
                    }
                    shared = Some(positions);
                    continue;
                }
            }
            if width > 1 && flat {
                flat = field.flat_operand(rows);
            }
            gather |= match program.record_use(index) {
                RecordUse::Return(_) => false,
                RecordUse::View | RecordUse::Lookup if matches!(field, Leaf::Object(_)) => false,
                _ => field.structural() && !program.length_only(index),
            };
        }
        // Keep the normal adapters for mixed receivers unless they were
        // already going to project the issue. Their identity and length
        // guards must never be decided by a neighbouring scalar.
        if let Some(positions) = shared.filter(|_| gather || flat) {
            return Some(Projection::Gather(positions.clone()));
        }
        if gather
            && (at.is_sorted_by(|a, b| a < b)
                || lengths && program.gather_lengths(|i| self.primitive(i)))
        {
            Census::domain("record selected rows", at.len(), 0);
            return Some(Projection::Gather(Rc::from(at)));
        }
        None
    }

    fn pending_lengths(self, program: &Expression, width: usize) -> bool {
        let file = match self {
            Self::Registers(file, _) | Self::Predicate(file, ..) => file,
            _ => return false,
        };
        file.has_members()
            && program.has_lengths()
            && (0..width).any(|i| {
                program.length_only(i)
                    && self
                        .register(i)
                        .is_some_and(|(file, reg)| file.deferred(reg))
            })
    }

    fn primitive(self, index: usize) -> bool {
        if self
            .register(index)
            .is_some_and(|(file, reg)| file.deferred(reg))
        {
            return false;
        }
        let source = self.get(index);
        !source.has_dating() && source.scalar()
    }

    fn projected(
        self,
        index: usize,
        selected: Option<&Rc<[usize]>>,
        program: &Expression,
    ) -> Leaf<'a> {
        match self.register(index) {
            Some((file, reg)) => file.projected(reg, selected, program.member_use(index)),
            None => self
                .get(index)
                .operand_view(selected, program.member_use(index)),
        }
    }

    fn get(self, index: usize) -> &'k Leaf<'a> {
        match self {
            Self::Predicate(_, _, header) if header.replaces(index) => header.value,
            Self::Registers(file, args) | Self::Predicate(file, args, _) => {
                file.get(args.columns()[index])
            }
            Self::Fields(fields) => &fields[index],
            Self::Rows => unreachable!("row bindings have no columns"),
        }
    }
}

#[derive(Clone, Copy)]
struct Invocation<'s, 'a> {
    program: &'s Expression,
    inputs: Inputs<'s, 'a>,
    scopes: &'s Scopes<'s>,
    stage: usize,
    capture: &'s Capture<'s>,
    width: usize,
    count: usize,
    sites: &'s [Binding],
}

impl Invocation<'_, '_> {
    fn distinct(
        &self,
        columns: &Columns<'_>,
        objects: &[(usize, RecordBinding<'_>)],
    ) -> Option<Distinct> {
        if self.count < Distinct::MIN_ROWS
            || !self.program.distinct_inputs()
            || !matches!(self.scopes, Scopes::Blank { .. })
            || matches!(self.capture, Capture::Resume(_))
        {
            return None;
        }
        let selection = self.scopes.subset();
        let operands = columns.iter().map(|(_, col)| *col);
        if objects.is_empty() {
            if !self.program.scalar() {
                return None;
            }
            return Distinct::bind(operands, self.count, selection);
        }
        // Only packed observations of the original literal directory are
        // interchangeable. A borrowed return or a shared item would instead
        // have to name the particular receiver of each logical caller.
        if !self.program.record_returns().is_empty() {
            return None;
        }
        let mut records = SmallVec::<[_; 2]>::new();
        for &(slot, ref binding) in objects {
            if !matches!(binding, RecordBinding::Packed(_))
                || self.program.exposure(slot) == expression::Exposure::Value
                || self
                    .inputs
                    .register(slot)
                    .is_some_and(|(file, reg)| file.deferred(reg))
            {
                return None;
            }
            let Leaf::Records(source) = self.inputs.get(slot) else {
                return None;
            };
            records.push((slot, source.collect_codes()?));
        }
        let groups = Distinct::with_records(operands, self.count, selection, &records)?;
        Census::domain("distinct collect groups", groups.first.len(), 0);
        Some(groups)
    }

    fn specialize<'d>(
        &self,
        columns: &Columns<'_>,
        descriptor: impl Fn(usize) -> Option<ItemLayout<'d>>,
    ) -> Option<Rc<LaneProgram>> {
        if self.count <= 1 || self.width == 0 {
            return None;
        }
        Bound::specialized_over(columns, self.program, descriptor)
    }
}

// Normal masks visit each row once in increasing order. If a caller
// repeats rows, use a local Lane subset so those visits still share
// the same root, mutable locals and stream within each Lane block.
fn repeated_rows(rows: &[usize]) -> Option<(Vec<usize>, Vec<usize>)> {
    if rows.is_sorted_by(|a, b| a < b) {
        return None;
    }
    let mut index = ahash::HashMap::default();
    let mut source = Vec::new();
    let mut lanes = Vec::with_capacity(rows.len());
    for &row in rows {
        let lane = *index.entry(row).or_insert_with(|| {
            source.push(row);
            source.len() - 1
        });
        lanes.push(lane);
    }
    (source.len() != rows.len()).then_some((source, lanes))
}

// Header values, tests and outputs often address the same opaque rows.
// Cache just their outer shape for the lifetime of one selection. A dense
// run of objects or nulls needs only a prefix length. One isolated row
// fits alongside it without a mask over the unvisited tail.
pub(super) struct Receivers<'a> {
    source: Leaf<'a>,
    regular: usize,
    isolated: Option<(usize, bool)>,
    mask: Vec<Option<bool>>,
    repeated: bool,
    classified: usize,
}

impl Drop for Receivers<'_> {
    fn drop(&mut self) {
        Census::domain("receiver rows classified", self.classified, 0);
    }
}

impl Receivers<'_> {
    pub fn irregular(&mut self, row: usize) -> bool {
        if row < self.regular {
            return false;
        }
        if let Some((cached, exception)) = self.isolated {
            if cached == row {
                return exception;
            }
        }
        let index = row - self.regular;
        if let Some(&Some(exception)) = self.mask.get(index) {
            return exception;
        }
        let exception = self.source.read().shape(row).irregular();
        self.classified += 1;
        if self.repeated {
            if index == 0 && !exception && self.mask.is_empty() {
                self.regular += 1;
            } else {
                if self.mask.is_empty() {
                    let Some((cached, prior)) = self.isolated.take() else {
                        self.isolated = Some((row, exception));
                        return exception;
                    };
                    let n = self.source.len() - self.regular;
                    Census::domain("receiver mask", n, size_of::<Option<bool>>());
                    self.mask.resize(n, None);
                    self.mask[cached - self.regular] = Some(prior);
                }
                self.mask[index] = Some(exception);
            }
        }
        exception
    }
}

pub(crate) struct Kernel<'k, 'a> {
    receivers: Option<Receivers<'a>>,
    bound: Option<(&'k registers::Layout, registers::File<'a>)>,
    index: Option<&'k bindings::Index>,
    pub context: &'k EvaluationContext,
    pub runner: &'k mut LaneRunner,
    pub failures: &'k mut Faults,
    pub trace: bool,
    pub enhanced: bool,
}

impl<'k, 'a> Kernel<'k, 'a> {
    pub fn new(
        context: &'k EvaluationContext,
        runner: &'k mut LaneRunner,
        failures: &'k mut Faults,
        trace: bool,
        enhanced: bool,
    ) -> Self {
        Self {
            receivers: None,
            bound: None,
            index: None,
            context,
            runner,
            failures,
            trace,
            enhanced: trace && enhanced,
        }
    }

    pub(super) fn bind(
        &mut self,
        step: &'k LinkedStep,
        data: &Data<'a>,
        scratch: &mut registers::Scratch<'a>,
    ) {
        self.receivers = None;
        self.index = None;
        self.bound = step
            .inputs
            .as_deref()
            .filter(|layout| layout.registers())
            .map(|layout| (layout, layout.bind(data, scratch)));
    }

    // Use the same linked register file on either side of a lazy demand.
    // Its contents are released before entering the writer. The index
    // then names the newly published versions for the selected arm.
    pub(super) fn bind_indexed(
        &mut self,
        step: &'k LinkedStep,
        data: &Data<'a>,
        index: &'k bindings::Index,
        scratch: &mut registers::Scratch<'a>,
    ) {
        self.bind(step, data, scratch);
        self.index = Some(index);
    }

    pub(super) fn release(self, scratch: &mut registers::Scratch<'a>) {
        if let Some((_, file)) = self.bound {
            scratch.release(file);
        }
    }

    pub(super) fn receivers(&mut self, input: &Data<'a>) -> Option<&mut Receivers<'a>> {
        let root = input.root()?;
        if self
            .receivers
            .as_ref()
            .is_none_or(|guard| !guard.source.same(root))
        {
            self.receivers = Some(Receivers {
                source: root.clone(),
                regular: 0,
                isolated: None,
                classified: 0,
                mask: Vec::new(),
                repeated: self
                    .bound
                    .as_ref()
                    .is_some_and(|(layout, _)| layout.repeated),
            });
        }
        let guard = self.receivers.as_mut().unwrap();
        (guard.regular < input.rows).then_some(guard)
    }

    pub(super) fn refresh(&mut self, data: &Data<'a>) {
        self.receivers = None;
        self.index = None;
        if let Some((layout, file)) = &mut self.bound {
            layout.refresh(data, file);
        }
    }

    pub(super) fn reference(&mut self, value: &Leaf<'a>) {
        if let Some((layout, file)) = &mut self.bound {
            layout.reference(file, value);
        }
    }

    pub(super) fn fail(
        &mut self,
        row: usize,
        stage: usize,
        err: IsolateError,
        capture: &Capture<'_>,
    ) {
        capture.record(self.failures, row, || {
            Failure::new(stage, Reason::Evaluation(Rc::new(err)))
        });
    }

    pub fn eval(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
    ) -> Outputs<'a> {
        let capture = Capture::suppression(suppress);
        self.eval_bound(program, input, selection, stage, capture, None)
            .columns()
    }

    pub(super) fn predicate(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        value: Option<&Leaf<'a>>,
        capture: &Capture<'_>,
    ) -> Evaluation<'a> {
        use expression::ReferenceRead;
        let Some(value) = value else {
            return self.eval_bound(program, input, selection, stage, capture, None);
        };
        match program.reference() {
            ReferenceRead::Independent => {
                self.eval_bound(program, input, selection, stage, capture, None)
            }
            ReferenceRead::Column(slot) => {
                let header = HeaderArgument { slot, value };
                self.eval_bound(program, input, selection, stage, capture, Some(header))
            }
            ReferenceRead::Scope => {
                Census::domain(
                    "table scoped predicate",
                    selection.map_or(input.rows, <[usize]>::len),
                    0,
                );
                let scope = input.local("$".into(), value.clone());
                self.reference(value);
                let result = self.eval_bound(program, &scope, selection, stage, capture, None);
                // A member read or shared write may have populated slots
                // tied to this temporary environment.
                self.refresh(input);
                result
            }
        }
    }

    fn eval_bound(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        capture: &Capture<'_>,
        header: Option<HeaderArgument<'_, 'a>>,
    ) -> Evaluation<'a> {
        // A bare name on a non-object can fault, while a path on the
        // same value can simply be missing. Let Lane decide on the active
        // masks. Choose the binding before executing either set of rows.
        let p = program.lane().program();
        if selection.map_or(input.rows, <[usize]>::len) == 0 {
            return Evaluation::Columns(
                (0..p.output_count().max(1))
                    .map(|_| Leaf::nulls(0))
                    .collect(),
            );
        }
        let receivers = program
            .check_receiver()
            .then(|| self.receivers(input))
            .flatten();
        let nulls = input
            .nulls
            .as_deref()
            .filter(|_| program.record_roots() && input.root().is_none());
        if receivers.is_some() || nulls.is_some() {
            let mut receivers = receivers;
            let rows = selection.map_or(input.rows, <[usize]>::len);
            let index = |i| selection.map_or(i, |s| s[i]);
            let mut irregular = |i| {
                let row = index(i);
                receivers.as_mut().is_some_and(|r| r.irregular(row))
                    || nulls.is_some_and(|bits| Bits::get(bits, row))
            };
            if let Some(first) = (0..rows).find(|&i| irregular(i)) {
                let scope = header.map(|h| input.local("$".into(), h.value.clone()));
                let input = scope.as_ref().unwrap_or(input);
                if rows == 1 {
                    return self.bind_eval(program, input, selection, stage, capture, true);
                }
                let mut scoped = Vec::new();
                let mut bound = Vec::new();
                let map: Rc<[(usize, usize)]> = (0..rows)
                    .map(|i| {
                        if i == first || i > first && irregular(i) {
                            scoped.push(index(i));
                            (1, scoped.len() - 1)
                        } else {
                            bound.push(index(i));
                            (0, bound.len() - 1)
                        }
                    })
                    .collect();
                if bound.is_empty() {
                    return self.bind_eval(program, input, selection, stage, capture, true);
                }
                let typed = if program.record_roots() {
                    self.regular(program, input, Some(&bound), stage, capture, header)
                } else {
                    self.bind_eval(program, input, Some(&bound), stage, capture, false)
                };
                let other = self.bind_eval(program, input, Some(&scoped), stage, capture, true);
                return Evaluation::Columns(
                    typed
                        .columns()
                        .into_iter()
                        .zip(other.columns())
                        .map(|(a, b)| Leaf::stitched(vec![a, b], map.clone()))
                        .collect(),
                );
            }
        }
        self.regular(program, input, selection, stage, capture, header)
    }

    fn regular(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        capture: &Capture<'_>,
        header: Option<HeaderArgument<'_, 'a>>,
    ) -> Evaluation<'a> {
        use expression::RecordAccess;
        let positions = program.record_roots().then(|| program.positions(input));
        let rows = selection.map_or(input.rows, <[usize]>::len);
        if let Some(positions) = positions.as_deref() {
            if positions.access == RecordAccess::Scope {
                Census::domain("root scope guard", rows, 0);
                let scope = header.map(|h| input.local("$".into(), h.value.clone()));
                return self.bind_eval(
                    program,
                    scope.as_ref().unwrap_or(input),
                    selection,
                    stage,
                    capture,
                    true,
                );
            }
            if positions.access == RecordAccess::Gather {
                if let Some(at) = selection.filter(|at| at.len() < input.rows) {
                    Census::domain("root gathered rows", rows, 0);
                    return self.fields(
                        program,
                        input,
                        positions,
                        Bound::gathered(at),
                        stage,
                        capture,
                        header,
                    );
                }
            }
        }
        self.issue(
            program,
            input,
            selection,
            stage,
            capture,
            header,
            positions.as_deref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn issue(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        capture: &Capture<'_>,
        header: Option<HeaderArgument<'_, 'a>>,
        positions: Option<&expression::Positions>,
    ) -> Evaluation<'a> {
        if let Some((layout, mut file)) = self.bound.take() {
            if let Some(args) = layout.arguments(
                program,
                &mut file,
                input,
                header,
                positions,
                self.index,
                data::RowAccess::Lane(self.runner),
            ) {
                let result = if let Some(header) = header {
                    Census::domain(
                        "table predicate register",
                        selection.map_or(input.rows, <[usize]>::len),
                        0,
                    );
                    self.evaluate(
                        program,
                        Inputs::Predicate(&file, args, header),
                        &Bound::blank(input.rows, selection),
                        stage,
                        capture,
                    )
                } else {
                    args.evaluate(self, program, &file, selection, stage, capture)
                };
                Census::movement(
                    "register operand",
                    selection.map_or(input.rows, <[usize]>::len),
                    0,
                );
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Operand {
                    reads: args
                        .columns()
                        .iter()
                        .copied()
                        .enumerate()
                        .filter_map(|(i, reg)| {
                            (!header.is_some_and(|h| h.replaces(i))).then_some(reg)
                        })
                        .collect(),
                    rows: selection.map_or(input.rows, <[usize]>::len),
                });
                self.bound = Some((layout, file));
                return result;
            }
            self.bound = Some((layout, file));
        }
        if positions.is_some() || header.is_some() {
            let resolved;
            let positions: &expression::Positions = match positions {
                Some(checked) => checked,
                None => {
                    resolved = program.positions(input);
                    &resolved
                }
            };
            return self.fields(
                program,
                input,
                positions,
                Bound::blank(input.rows, selection),
                stage,
                capture,
                header,
            );
        }
        let result = self.bind_eval(program, input, selection, stage, capture, false);
        if program.shared() {
            self.refresh(input);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn fields(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        positions: &expression::Positions,
        scopes: Scopes<'_>,
        stage: usize,
        capture: &Capture<'_>,
        header: Option<HeaderArgument<'_, 'a>>,
    ) -> Evaluation<'a> {
        // Project both mixed scope reads and sparse record fields before
        // decoding opaque members. Their faults keep caller coordinates.
        if positions.access == expression::RecordAccess::Gather && scopes.source().is_none() {
            if let Some(rows) = scopes.subset().filter(|at| {
                at.len() < input.rows && at.is_sorted_by(|a, b| a < b)
                    || program.gather_lengths(|i| {
                        let field = if let Some(h) = header.filter(|h| h.replaces(i)) {
                            h.value
                        } else {
                            match positions[i] {
                                data::Read::Field(slot) => &input.fields[slot].1,
                                data::Read::Missing => return true,
                                _ => return false,
                            }
                        };
                        !field.has_dating() && field.scalar()
                    })
            }) {
                return self.fields(
                    program,
                    input,
                    positions,
                    Bound::gathered(rows),
                    stage,
                    capture,
                    header,
                );
            }
        }
        let picked = scopes
            .source()
            .filter(|_| !positions.is_empty())
            .map(Rc::<[usize]>::from);
        let leaves = self.operands(program, input, positions, picked, header);
        if header.is_some() {
            let rows = scopes.subset().map_or(scopes.len(), <[usize]>::len);
            Census::domain("table predicate fields", rows, 0);
        }
        self.evaluate(program, Inputs::Fields(&leaves), &scopes, stage, capture)
    }

    fn operands(
        &self,
        program: &Expression,
        input: &Data<'a>,
        positions: &expression::Positions,
        picked: Option<Rc<[usize]>>,
        header: Option<HeaderArgument<'_, 'a>>,
    ) -> SmallVec<[Leaf<'a>; 4]> {
        program
            .reads()
            .zip(positions.iter())
            .enumerate()
            .map(|(i, (key, read))| {
                if let Some(h) = header.filter(|h| h.replaces(i)) {
                    h.value.operand_view(picked.as_ref(), program.member_use(i))
                } else if let data::Read::Field(slot) = read {
                    input.fields[*slot]
                        .1
                        .operand_view(picked.as_ref(), program.member_use(i))
                } else if let data::Read::Member(slot, start) = read {
                    let field = &input.fields[*slot].1;
                    let selected = picked.as_ref().map(|at| field.borrow_rows(at));
                    Data::bind_member(
                        selected.as_ref().unwrap_or(field),
                        &key[*start..],
                        program.member_use(i),
                    )
                } else if matches!(read, data::Read::Whole) && program.record_roots() {
                    // Only an admitted shape query can reach Whole here.
                    // eval_bound separated every active null parent before
                    // this issue. Nulls outside a repeated selection must
                    // not turn its key directory into a nullable value.
                    debug_assert_eq!(program.record_use(i), expression::RecordUse::View);
                    let mut view = picked
                        .as_ref()
                        .map_or_else(|| input.clone(), |at| input.borrow_rows(at));
                    view.nulls = None;
                    Census::domain("root key views", 1, 0);
                    data::Object::record(view)
                } else if !program.materialize() {
                    input.borrowed_in(
                        key,
                        read,
                        picked.as_ref(),
                        data::RowAccess::Lane(self.runner),
                    )
                } else {
                    input.operand_in(
                        key,
                        read,
                        picked.as_ref(),
                        data::RowAccess::Lane(self.runner),
                    )
                }
            })
            .collect()
    }

    // Admission has already checked the actual argument and selected
    // rows. A sole compute consumes that entire domain in operand order.
    pub(super) fn field_call(
        &mut self,
        op: &Compute,
        data: &mut Data<'a>,
        dates: Option<dates::Bound<'_>>,
    ) -> observation::Writes<'a> {
        let program = &op.program;
        let rows = data.rows;
        let mut leaves = self.operands(program, data, &program.positions(data), None, None);
        if let Some(dates) = dates {
            registers::argument(op, rows, leaves.len(), "inline child");
            dates.visit(leaves.len(), |i| {
                use crate::compiled::shred::Normalizer;
                if !Normalizer::may_convert(&leaves[i]) {
                    return false;
                }
                Census::domain("child argument rows normalized", rows, 0);
                Normalizer::normalize(&mut leaves[i]);
                true
            });
        }
        Census::domain("call field issue", rows, 0);
        let values = self
            .evaluate(
                program,
                Inputs::Fields(&leaves),
                &Bound::blank(rows, None),
                0,
                &Capture::Commit,
            )
            .columns();
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::FieldIssue {
            reads: leaves.len(),
            writes: values.len(),
            rows,
        });
        let mut writes = observation::Writes::default();
        if self.trace {
            writes.raw = values.clone();
        }
        *data = op.result(rows, values);
        writes
    }

    pub(super) fn bind_eval(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        capture: &Capture<'_>,
        dynamic: bool,
    ) -> Evaluation<'a> {
        debug_assert!(dynamic || !program.record_roots());
        let p = program.lane().program();
        let count = selection.map_or(input.rows, <[usize]>::len);
        if count == 0 {
            return Evaluation::Columns(
                (0..p.output_count().max(1))
                    .map(|_| Leaf::nulls(0))
                    .collect(),
            );
        }
        if !dynamic
            && program.column_chain(input)
            && selection.is_none_or(|at| at.is_sorted_by(|a, b| a < b))
        {
            // DollarInsert and its copy/trace rules still execute in Lane.
            // Only the unobserved base of those private scopes is elided.
            Census::domain("ordered record rows", count, 0);
            let scopes = selection.map_or_else(|| Bound::blank(input.rows, None), Bound::gathered);
            return self.fields(
                program,
                input,
                &program.positions(input),
                scopes,
                stage,
                capture,
                None,
            );
        }
        let repeated;
        let scopes = if dynamic || program.materialize() {
            let selected = selection.filter(|s| !data::identity(input.rows, s));
            repeated = selected.and_then(repeated_rows);
            let (source, repeats) = match &repeated {
                Some((source, lanes)) => (Some(source.as_slice()), Some(lanes.as_slice())),
                None => (selected, None),
            };
            let access = data::RowAccess::Lane(self.runner);
            let bind = |i| input.lane_scope(i, access);
            let values: Vec<_> = match source {
                Some(rows) => rows.iter().copied().map(bind).collect(),
                None => (0..input.rows).map(bind).collect(),
            };
            Census::domain("scope slots", values.capacity(), size_of::<Scope>());
            Census::movement("scope materialization", values.len(), 0);
            Scopes::Owned {
                values,
                source,
                repeats,
            }
        } else {
            Bound::blank(input.rows, selection)
        };
        if dynamic || program.mutable() {
            self.evaluate(program, Inputs::Rows, &scopes, stage, capture)
        } else {
            self.fields(
                program,
                input,
                &program.positions(input),
                scopes,
                stage,
                capture,
                None,
            )
        }
    }

    // Dynamic scopes and statically allocated registers meet at the same
    // Lane entry. No scope, name lookup or site assignment in the latter.
    pub(super) fn evaluate(
        &mut self,
        program: &Expression,
        inputs: Inputs<'_, 'a>,
        scopes: &Scopes<'_>,
        stage: usize,
        capture: &Capture<'_>,
    ) -> Evaluation<'a> {
        let rows = scopes.len();
        let selection = scopes.subset();
        let count = selection.map_or(rows, <[usize]>::len);
        // An empty site slice is Lane's row convention. Unnamed operations
        // inside mixed programs keep their own explicit Binding::Row.
        let (sites, width) = match inputs {
            Inputs::Rows => (&[][..], 0),
            Inputs::Fields(fields) => (program.sites(), fields.len()),
            Inputs::Registers(_, args) | Inputs::Predicate(_, args, _) => {
                (program.sites(), args.columns().len())
            }
        };
        let lengths = inputs.pending_lengths(program, width);
        // Decide before resolving indirect registers. Only this issue sees
        // compact operands. Dense versions, return ranks and observation
        // keep caller coordinates even if a later arm narrows the mask.
        let projection = selection
            .filter(|at| scopes.source().is_none() && (at.len() < rows || lengths))
            .and_then(|at| {
                inputs
                    .projection(program, width, rows, at, lengths)
                    .map(|projection| (at, projection))
            });
        let projected: SmallVec<[Leaf<'a>; 4]>;
        let gathered;
        let (inputs, scopes, lengths) = if let Some((at, projection)) = projection {
            let fields = match projection {
                Projection::Column(inner) => {
                    Census::domain("compact operand rows", count, 0);
                    std::slice::from_ref(inner)
                }
                Projection::Gather(picks) => {
                    projected = (0..width)
                        .map(|i| inputs.projected(i, Some(&picks), program))
                        .collect();
                    projected.as_slice()
                }
            };
            gathered = Bound::gathered(at);
            (Inputs::Fields(fields), &gathered, false)
        } else {
            (inputs, scopes, lengths)
        };
        let rows = scopes.len();
        if program.record_roots() {
            if width == 0 {
                Census::domain("root scope rows", count, 0);
            } else {
                Census::domain("root operand fields", width, 0);
                Census::domain("root column rows", count, 0);
            }
        }
        if Census::on() {
            let source = match inputs {
                Inputs::Rows => "Lane row bindings",
                Inputs::Fields(_) => "Lane field bindings",
                Inputs::Registers(_, _) | Inputs::Predicate(..) => "Lane register bindings",
            };
            Census::movement(source, program.sites().len(), 0);
        }
        // A length view is private to this issue. The next issue may
        // observe an aliased replacement, a different date boundary or
        // a true receiver lent by an intervening ordinary read.
        let members: SmallVec<[Leaf<'a>; 4]>;
        let inputs = if lengths {
            members = (0..width)
                .map(|i| inputs.projected(i, None, program))
                .collect();
            Inputs::Fields(&members)
        } else {
            inputs
        };
        let call = Invocation {
            program,
            inputs,
            scopes,
            stage,
            capture,
            width,
            count,
            sites,
        };
        if let Some(first) = (0..width).find(|&i| !inputs.direct(i, program)) {
            return self.adapt(call, first);
        }
        // The borrowed slice is local to this issue. It does not enlarge
        // every Columns handle or persist input references in the runner.
        let mut fields = SmallVec::<[_; 2]>::with_capacity(width);
        for (i, key) in program.reads().take(width).enumerate() {
            fields.push((key, inputs.get(i).materialize_lane_column().resolved()));
        }
        if !fields.spilled() {
            Census::domain("Lane inline descriptors", width, 0);
        }
        let columns = Columns::borrowed(rows, &fields);
        let special = call.specialize(&columns, |i| inputs.descriptor(i));
        self.submit(call, &columns, special.as_deref(), &[], None)
    }

    // Only non-direct operands need the record and list scratch below.
    // The direct prefix is already classified, including any deferred
    // reads it resolved. It still participates in descriptor publication.
    fn adapt(&mut self, mut call: Invocation<'_, 'a>, first: usize) -> Evaluation<'a> {
        let Invocation {
            program,
            inputs,
            scopes,
            width,
            count,
            ..
        } = call;
        let rows = scopes.len();
        let selection = scopes.subset();
        // Proven lengths need only parent offsets and validity. Bind those
        // before discovering record layouts or assembling item columns.
        // Sparse descriptors are produced and consumed in operand order.
        let mut offsets = SmallVec::<[_; 2]>::new();
        let mut live_lengths = SmallVec::<[_; 2]>::new();
        let mut live_records = SmallVec::<[_; 2]>::new();
        let mut sources = SmallVec::<[_; 2]>::new();
        let mut records = Vec::new();
        let mut native = SmallVec::<[_; 2]>::new();
        let mut parents = SmallVec::<[_; 2]>::new();
        let mut adapted = SmallVec::<[_; 2]>::new();
        // These bindings use the same offset-only directory as Len. The
        // dedicated whole return is installed after Lane reports failures.
        // Sparse issues may repeat positions and need ordinary receivers.
        let mut indexed = None;
        // The slot order is also the lookup order used by Lane. Only
        // dense objects can answer metadata and subscript reads as views.
        // A direct result can retain sparse presence through explicit().
        let mut objects = SmallVec::<[(usize, RecordBinding<'_>); 2]>::new();
        use expression::{Exposure, RecordUse};
        for i in first..width {
            let leaf = inputs.get(i);
            if program.length_only(i) {
                // An escaped array owns its current size. Even direct
                // native descriptors and dictionary picks can have one.
                if let Some(view) = self
                    .runner
                    .active_packed_owner()
                    .and_then(|owner| leaf.live_lengths(owner))
                {
                    live_lengths.push((i, view));
                    continue;
                }
                match leaf.lengths(count < rows) {
                    LengthBinding::Column => {}
                    LengthBinding::Offsets(parents) => {
                        let child = parents.empty_items();
                        offsets.push((i, parents, child));
                    }
                    LengthBinding::Rows(view) => {
                        Census::domain("Lane length rows", count, 0);
                        objects.push((i, RecordBinding::Lengths(view)));
                    }
                }
                continue;
            }
            let usage = program.record_use(i);
            let exposure = program.exposure(i);
            if matches!(usage, RecordUse::Lookup)
                || matches!((usage, leaf), (RecordUse::View, Leaf::Picked(_)))
            {
                if let Some(view) = data::LiveRecord::bind(leaf, self.runner) {
                    Census::domain("Lane record view", count, 0);
                    live_records.push((i, view));
                    continue;
                }
            }
            let borrowed = match (usage, leaf) {
                (RecordUse::View, Leaf::Object(record)) => {
                    Census::domain("Lane record view", count, 0);
                    Some(RecordBinding::View(record.as_ref()))
                }
                (RecordUse::Return(_), _) if leaf.structural() => {
                    Census::domain("record results forwarded", count, 0);
                    Some(RecordBinding::Return)
                }
                (RecordUse::Return(_), _) if leaf.immutable_scalar_list() => {
                    Census::domain("scalar list results forwarded", count, 0);
                    Some(RecordBinding::Return)
                }
                (RecordUse::Return(_), Leaf::Stitched(_))
                    if width == 1
                        && selection.is_none()
                        && domain::IndexedReturn::cold_join(
                            leaf,
                            self.runner.active_packed_owner(),
                        )
                        .is_some() =>
                {
                    Census::domain("joined list results forwarded", count, 0);
                    Some(RecordBinding::Return)
                }
                _ => None,
            };
            if let Some(binding) = borrowed {
                objects.push((i, binding));
                continue;
            }
            if program.indexed_return() == Some(i) {
                let point = if selection.is_none() {
                    domain::IndexedReturn::bind(leaf, self.runner.active_packed_owner())
                } else {
                    None
                };
                if let Some((view, parents)) = point {
                    indexed = Some((i, view));
                    let child = parents.empty_items();
                    offsets.push((i, parents, child));
                    continue;
                }
                if leaf.joined_lists().is_some() {
                    // Retention deliberately left this operand structural.
                    // A late loan, repeated directory, sparse issue or
                    // overflow needs one shared cell for both sites.
                    parents.push(i);
                    continue;
                }
            }
            // Scalar fallback can consume whole elements even with no
            // packed projection. A live occurrence invalidates the ordinary
            // column just as it invalidates a stored field or offset.
            let live = || {
                self.runner
                    .active_packed_owner()
                    .is_some_and(|owner| leaf.any_records(|origin| origin.escaped(owner)))
            };
            // An escaping read can be first. The directory's current
            // existence is a guard only for proven observing consumers.
            let receivers = || match exposure {
                Exposure::Observe => live() || leaf.has_lent_list(),
                Exposure::Projected | Exposure::Value => leaf.receiver_source(),
            };
            match leaf.list_base() {
                Some(Leaf::Object(_)) if receivers() => parents.push(i),
                Some(Leaf::Records(record)) => sources.push((i, Some(record))),
                Some(Leaf::List(list)) => {
                    if let Some(view) = program
                        .packed(i)
                        .and_then(|p| p.mixed.as_ref())
                        .and_then(|plan| plan.project(list, leaf, selection))
                    {
                        if view.forwarded() {
                            Census::domain("packed list forwarded", count, 0);
                        }
                        records.push((i, view));
                    } else if selection.is_some() {
                        parents.push(i);
                    }
                }
                Some(base @ Leaf::Input(input)) => {
                    let Some(child) = input.column.items() else {
                        // This includes dictionary-wrapped native records.
                        if usage != RecordUse::View && base.can_lend() && receivers() {
                            parents.push(i);
                        }
                        continue;
                    };
                    let plan = program.packed(i);
                    if exposure == Exposure::Value && plan.is_none() {
                        // Whole values with no packed proof need the same
                        // owner as subsequent field and length consumers.
                        parents.push(i);
                        continue;
                    }
                    if let Some(record) = base.bound_receivers() {
                        sources.push((i, Some(record)));
                        continue;
                    }
                    if live() {
                        // An irregular native source can retain only a
                        // descendant of an earlier decoded row.
                        sources.push((i, None));
                        continue;
                    }
                    // A whole item or list can escape without any
                    // literal path, including in a direct Kernel call.
                    let Some(plan) = plan.filter(|p| {
                        !p.read.paths().is_empty()
                            || matches!(
                                p.read.access(),
                                zen_expression::lane::PackedAccess::Shared
                                    | zen_expression::lane::PackedAccess::Indexed
                            )
                    }) else {
                        if input.descriptor.layered_items(child) {
                            // A fold or an unprojected closure can otherwise
                            // select one ordinal for every item.
                            sources.push((i, base.native_receivers().and_then(|r| r.packed())));
                        } else if exposure == Exposure::Value {
                            parents.push(i);
                        }
                        continue;
                    };
                    if usage == RecordUse::View {
                        continue;
                    }
                    let strategy = input
                        .descriptor
                        .item_hints(&plan.native, || NativePlan::bind(child, &plan.read));
                    match &*strategy {
                        NativePlan::Direct => {}
                        NativePlan::Receivers => {
                            sources.push((i, base.native_receivers().and_then(|r| r.packed())));
                        }
                        NativePlan::Columns(_) => {
                            // Dictionary picks preserve the source offsets.
                            // A dense gather may instead replace the child.
                            let actual = leaf.materialize_lane_column().items();
                            let same = match (child.values, actual.map(|c| c.values)) {
                                (
                                    Values::Struct { fields, .. },
                                    Some(Values::Struct {
                                        fields: selected, ..
                                    }),
                                ) => std::ptr::eq(fields, selected),
                                (
                                    Values::Dict {
                                        keys,
                                        values: Dictionary::Column(values),
                                    },
                                    Some(Values::Dict {
                                        keys: at,
                                        values: Dictionary::Column(selected),
                                    }),
                                ) => std::ptr::eq(keys, at) && std::ptr::eq(values, selected),
                                _ => false,
                            };
                            if same {
                                native.push((
                                    i,
                                    NativeView {
                                        child,
                                        plan: strategy,
                                        forward: matches!(
                                            plan.read.access(),
                                            zen_expression::lane::PackedAccess::Forward(_)
                                        ),
                                    },
                                ));
                            } else if exposure == Exposure::Value {
                                sources.push((i, None));
                            }
                        }
                    }
                }
                None if receivers() => {
                    if program.packed(i).is_some() {
                        sources.push((i, None));
                    } else {
                        parents.push(i);
                    }
                }
                _ => {}
            }
        }
        // Only siblings that can both expose the same item need one
        // common cache. Counting, field reads and length-only reads
        // still borrow the source, including through parent dictionaries.
        let exposes = |slot| program.exposure(slot) == Exposure::Value;
        let mut aliases = SmallVec::<[_; 4]>::new();
        if sources.len() > 1 {
            aliases.extend(
                sources
                    .iter()
                    .filter_map(|&(slot, source)| exposes(slot).then_some(Rc::as_ptr(source?))),
            );
            aliases.sort_unstable();
            let mut previous = None;
            aliases.retain(|address| previous.replace(*address) == Some(*address));
        }
        let mixed = records.len();
        records.reserve_exact(sources.len());
        let mut appended = !live_lengths.is_empty() || !live_records.is_empty();
        for (i, view) in &live_records {
            objects.push((*i, RecordBinding::View(view)));
        }
        for (i, view) in &live_lengths {
            objects.push((*i, RecordBinding::Lengths(view)));
        }
        for (i, record) in sources {
            let leaf = inputs.get(i);
            if !aliases.is_empty()
                && exposes(i)
                && record.is_some_and(|r| aliases.binary_search(&Rc::as_ptr(r)).is_ok())
            {
                Census::domain("packed list alias fallback", count, 0);
                adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
                continue;
            }
            if record.is_some() && matches!(program.record_use(i), expression::RecordUse::Return(_))
            {
                Census::domain("packed list forwarded", count, 0);
                objects.push((i, RecordBinding::Return));
                appended = true;
                continue;
            }
            let routed = match record {
                Some(_) => self
                    .runner
                    .active_packed_owner()
                    .is_some_and(|owner| leaf.any_records(|origin| origin.escaped(owner))),
                None => true,
            };
            if let Some(list) = program.packed(i).and_then(|plan| {
                if routed {
                    PackedList::live(leaf, &plan.read, &plan.site, selection, self.runner)
                } else {
                    PackedList::bind(leaf, record?, &plan.read, &plan.site, self.runner)
                }
            }) {
                if list.forwarded() {
                    Census::domain("packed list forwarded", count, 0);
                }
                records.push((i, list));
            } else if record.is_none() {
                Census::domain("packed mixed source", count, 0);
                adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
            } else {
                Census::domain("packed list fallback", count, 0);
                if routed || !program.scalar() {
                    adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
                }
            }
        }
        if mixed != 0 && records.len() > mixed {
            records.sort_unstable_by_key(|(slot, _)| *slot);
        }
        // Bind projected members before a whole native parent, even
        // when the whole output is syntactically first. Its row then
        // lends exactly the same child handles to Lane.
        if !parents.is_empty() {
            for i in parents {
                let field = inputs.get(i);
                adapted.push((i, field.lane_rows(self.runner.packed_owner(), selection)));
            }
            adapted.sort_unstable_by_key(|&(slot, _)| slot);
        }
        if appended && objects.len() > 1 {
            objects.sort_unstable_by_key(|&(slot, _)| slot);
        }
        let domains: Vec<_> = records.iter().map(|(_, r)| r.domain()).collect();
        let items: Vec<_> = domains.iter().map(|d| d.item()).collect();
        let lists: SmallVec<[_; 2]> = records
            .iter()
            .zip(&items)
            .map(|((_, record), item)| record.parents.list(item))
            .collect();
        let spans: SmallVec<[_; 2]> = offsets
            .iter()
            .map(|(_, parents, child)| parents.list(child))
            .collect();
        let mut columns = Columns::with_capacity(rows, width);
        let mut length = 0;
        let mut next = 0;
        let mut object = 0;
        let mut adapted_values = adapted.iter().peekable();
        for (i, key) in program.reads().take(width).enumerate() {
            let col = if objects.get(object).is_some_and(|(slot, _)| *slot == i) {
                object += 1;
                // A dynamic kind avoids publishing hints about a view's
                // contents. Every site is served by its linked binding.
                Column::new(Values::Struct {
                    fields: &[],
                    len: rows,
                })
            } else if let Some((_, parents, _)) =
                offsets.get(length).filter(|(slot, ..)| *slot == i)
            {
                let column = parents.selected(&spans[length]);
                length += 1;
                if program.length_only(i) {
                    Census::domain("list length view", count, 0);
                }
                column
            } else if records.get(next).is_some_and(|(index, _)| *index == i) {
                let column = records[next].1.parents.selected(&lists[next]);
                next += 1;
                column
            } else if let Some((_, rows)) = adapted_values.next_if(|(slot, _)| *slot == i) {
                Column::new(Values::Any(rows))
            } else {
                inputs.get(i).materialize_lane_column()
            };
            columns = columns.column(key, col);
        }
        let projected_lists = !records.is_empty() || !native.is_empty() || indexed.is_some();
        if projected_lists {
            call.sites = program.packed_sites();
            let merge = !objects.is_empty() || !native.is_empty() && !records.is_empty();
            if let Some((slot, view)) = &indexed {
                objects.push((*slot, RecordBinding::Packed(view)));
            }
            objects.extend(
                records
                    .iter()
                    .map(|(slot, view)| (*slot, RecordBinding::Packed(view))),
            );
            objects.extend(
                native
                    .iter()
                    .map(|(slot, view)| (*slot, RecordBinding::Packed(view))),
            );
            if merge || indexed.is_some() && objects.len() > 1 {
                objects.sort_unstable_by_key(|&(slot, _)| slot);
            }
        }
        let special = call.specialize(&columns, |i| {
            if let Ok(at) = records.binary_search_by_key(&i, |(slot, _)| *slot) {
                return records[at].1.layout();
            }
            if !adapted.is_empty() && adapted.binary_search_by_key(&i, |(slot, _)| *slot).is_ok() {
                // Dynamic cells cannot publish type hints to the raw
                // list descriptor used by a later scalar projection.
                return None;
            }
            inputs.descriptor(i)
        });
        self.submit(
            call,
            &columns,
            special.as_deref(),
            &objects,
            indexed.as_ref(),
        )
    }

    fn submit(
        &mut self,
        call: Invocation<'_, 'a>,
        columns: &Columns<'_>,
        special: Option<&LaneProgram>,
        objects: &[(usize, RecordBinding<'_>)],
        indexed: Option<&(usize, domain::IndexedReturn<'a>)>,
    ) -> Evaluation<'a> {
        let grouped = call.distinct(columns, objects);
        let Invocation {
            program,
            inputs,
            scopes,
            stage,
            capture,
            count,
            sites,
            ..
        } = call;
        let selection = scopes.subset();
        let (selection, count) = if let Some(group) = &grouped {
            Census::domain("distinct expression rows", count, 0);
            (Some(group.first.as_ref()), group.first.len())
        } else {
            (selection, count)
        };
        let mut rejected = Vec::<Option<Failure>>::new();
        let code = special.unwrap_or(program.lane());
        Census::movement("program vector", count, 0);
        if Census::on() {
            for step in &code.program().steps {
                if let zen_expression::lane::Op::Fold(fold) = &step.op {
                    if let Some(Binding::Column(index)) = sites.get(fold.site as usize) {
                        if columns
                            .get(*index)
                            .is_some_and(|(_, col)| col.items().is_some())
                        {
                            Census::movement("bound segmented fold", count, 0);
                        }
                    }
                }
            }
        }
        let failures = &mut *self.failures;
        let projected = scopes
            .source()
            .filter(|_| program.draws())
            .map(|rows| match rows {
                [row] => self.context.at(*row),
                _ => self.context.rows(rows),
            });
        let returning = !objects.is_empty() && !program.record_returns().is_empty();
        let mut valid = None;
        let mut scratch: Option<Outs> = None;
        let slot = &mut scratch;
        #[cfg(test)]
        super::inspect::vector(count);
        let cell = self.runner.evaluate_record_result(
            code,
            projected.as_ref().unwrap_or(self.context),
            scopes.records(),
            columns,
            sites,
            objects,
            selection,
            !returning && grouped.is_none(),
            move || {
                let destination = slot;
                &mut **destination.insert(Outs::take())
            },
            |local, at, error| {
                if returning {
                    Bits::set(valid.get_or_insert_with(|| Bits::ones(count)), local, false);
                }
                let failure = || {
                    let err = IsolateError::VMError { source: error.vm() };
                    Failure::new(stage.saturating_add(at), Reason::Evaluation(Rc::new(err)))
                };
                if grouped.is_some() {
                    if rejected.is_empty() {
                        rejected.resize(count, None);
                    }
                    rejected[local].get_or_insert_with(failure);
                } else {
                    capture.record(failures, scopes.caller(local), failure);
                }
            },
        );
        if let Some(value) = cell {
            Census::domain("Lane direct scalar", 1, 0);
            return Evaluation::Cell(value);
        }
        let mut outs = scratch.expect("Lane column output");
        if let Some(group) = &grouped {
            // Every caller retains its own first-error slot and observation.
            // Scatter failures in logical order, including repeated picks.
            if !rejected.is_empty() {
                for (local, &id) in group.groups.iter().enumerate() {
                    if let Some(fault) = &rejected[id] {
                        capture.record(failures, scopes.caller(local), || fault.clone());
                    }
                }
            }
            let mut values: Outputs<'a> = outs
                .iter_mut()
                .map(|out| {
                    let leaf = Leaf::output(out);
                    if program.scalar() || leaf.known_scalar() {
                        leaf.borrow_rows(&group.groups)
                    } else {
                        leaf.pick(&group.groups)
                    }
                })
                .collect();
            if !program.scalar() {
                Leaf::isolate_repeats(&mut values, group.groups.len());
            }
            return Evaluation::Columns(values);
        }
        if !returning {
            return Evaluation::extract(&mut outs);
        }
        // Consume the sparse mapping in output order. Keep the null
        // placeholders in the Lane scratch pool instead of converting
        // them to arrays immediately discarded by the caller.
        let mut returned = program.record_returns().iter().copied().peekable();
        let mut picked = None;
        let valid = valid.map(Rc::<[u64]>::from);
        let values = outs
            .iter_mut()
            .enumerate()
            .map(|(i, out)| {
                let Some((_, slot)) = returned.next_if(|(index, _)| *index == i) else {
                    return Leaf::output(out);
                };
                let forwarded = objects
                    .binary_search_by_key(&slot, |&(i, _)| i)
                    .ok()
                    .is_some_and(|at| match objects[at].1 {
                        RecordBinding::Return => true,
                        RecordBinding::Packed(view) => view.forwarded(),
                        RecordBinding::View(_) | RecordBinding::Lengths(_) => false,
                    });
                if !forwarded {
                    return Leaf::output(out);
                }
                let source = inputs.get(slot);
                let mut value = match selection {
                    None => match indexed {
                        Some((i, view)) if *i == slot => view.publish(source),
                        _ => source.clone(),
                    },
                    Some(at) => source.borrow_rows(picked.get_or_insert_with(|| Rc::from(at))),
                };
                if let Some(owner) = self.runner.active_packed_owner() {
                    value = source.live_return(owner, selection, value);
                }
                if let Some(mask) = &valid {
                    value = Leaf::masked(value, mask);
                }
                value.explicit()
            })
            .collect();
        Evaluation::Columns(values)
    }

    pub(super) fn active(&self, rows: usize) -> Active {
        if self.failures.any() {
            (0..rows).filter(|&i| self.failures[i].is_none()).collect()
        } else {
            (0..rows).collect()
        }
    }

    fn choose(
        &mut self,
        choice: &Choice,
        input: &Data<'a>,
        delivery: &plan::ChoiceDelivery,
    ) -> (Decisions, Vec<Vec<u8>>) {
        let active = if self.failures.any() {
            Candidates::Rows(self.active(input.rows).into())
        } else {
            Candidates::Dense(input.rows)
        };
        self.decide(
            choice,
            input.rows,
            active,
            delivery,
            |kernel, program, rows, arm, capture| {
                kernel.eval_bound(program, input, rows, arm, capture, None)
            },
        )
    }

    pub(super) fn decide(
        &mut self,
        choice: &Choice,
        rows: usize,
        active: Candidates,
        delivery: &plan::ChoiceDelivery,
        evaluate: impl FnMut(
            &mut Self,
            &Expression,
            Option<&[usize]>,
            usize,
            &Capture<'_>,
        ) -> Evaluation<'a>,
    ) -> (Decisions, Vec<Vec<u8>>) {
        let group = matches!(delivery, plan::ChoiceDelivery::Groups) && !self.trace;
        let mut hits = (!group).then(|| Hits::empty(choice.first, rows));
        let (groups, passes) = self.route(
            choice,
            delivery,
            rows,
            active,
            self.enhanced,
            evaluate,
            hits.as_mut().map(|h| move |row, arm| h.push(row, arm)),
        );
        let decisions = match hits {
            Some(hits) => Decisions::Rows(hits),
            None => Decisions::Groups(groups),
        };
        (decisions, passes)
    }

    // Route directly into edge masks or row hits when requested. Otherwise
    // keep winners in declaration order, ready for the value issues.
    pub(super) fn route(
        &mut self,
        choice: &Choice,
        delivery: &plan::ChoiceDelivery,
        rows: usize,
        active: Candidates,
        diagnostics: bool,
        mut evaluate: impl FnMut(
            &mut Self,
            &Expression,
            Option<&[usize]>,
            usize,
            &Capture<'_>,
        ) -> Evaluation<'a>,
        mut hit: Option<impl FnMut(usize, usize)>,
    ) -> (Groups, Vec<Vec<u8>>) {
        // Enhanced first-hit diagnostics also observe skipped predicates.
        // Those sites retain their individual, independently masked issues.
        let program = match delivery {
            plan::ChoiceDelivery::Switch(p)
                if active.len() != 0 && !(diagnostics && choice.first) =>
            {
                p
            }
            _ => return self.route_from(choice, 0, rows, active, diagnostics, evaluate, hit),
        };
        let hit = hit.as_mut().expect("routing destination");
        let selection = active.selection();
        let row = |i| selection.map_or(i, |rows| rows[i]);
        // The fused operand follows the original predicates in
        // the register file. Keep their indices for continuations.
        let slot = choice.tests.len();
        Census::domain("fused switch rows", active.len(), 0);
        if choice.first {
            use rust_decimal::prelude::ToPrimitive;
            let pending =
                std::cell::RefCell::new(std::collections::BTreeMap::<usize, Active>::new());
            let resume = |row: usize, site: usize| {
                let next = site - slot + 1;
                if next < slot {
                    pending.borrow_mut().entry(next).or_default().push(row);
                }
            };
            match evaluate(self, program, selection, slot, &Capture::Resume(&resume)) {
                Evaluation::Cell(value) => {
                    if let Some(arm) = value.as_number() {
                        hit(row(0), arm.to_usize().expect("linked arm index"));
                    }
                }
                Evaluation::Columns(values) => {
                    let column = values[0].materialize_lane_column();
                    for i in 0..active.len() {
                        if !column.valid(i) {
                            continue;
                        }
                        if let Some((arm, 0)) = column.parts(i) {
                            hit(row(i), arm as usize);
                        } else if let Some(arm) = column.number(i) {
                            hit(row(i), arm.to_usize().expect("linked arm index"));
                        }
                    }
                }
            }
            // A graph treats an invalid predicate as a miss. Only
            // the failing rows visit the remaining tests, once.
            for (start, rows_at_fault) in pending.into_inner() {
                Census::domain("switch resumed rows", rows_at_fault.len(), 0);
                self.route_from(
                    choice,
                    start,
                    rows,
                    Candidates::Rows(rows_at_fault.into()),
                    false,
                    &mut evaluate,
                    Some(&mut *hit),
                );
            }
            return (Groups::new(), Vec::new());
        }
        let results = evaluate(self, program, selection, slot, &Capture::Ignore).columns();
        let mut passes = if diagnostics {
            vec![vec![0; slot]; rows]
        } else {
            Vec::new()
        };
        for (arm, values) in results.iter().enumerate() {
            for i in 0..active.len() {
                if values.boolean(i) == Some(true) {
                    hit(row(i), arm);
                    if diagnostics {
                        passes[row(i)][arm] = 1;
                    }
                }
            }
        }
        (Groups::new(), passes)
    }

    fn route_from(
        &mut self,
        choice: &Choice,
        start: usize,
        rows: usize,
        mut active: Candidates,
        diagnostics: bool,
        mut evaluate: impl FnMut(
            &mut Self,
            &Expression,
            Option<&[usize]>,
            usize,
            &Capture<'_>,
        ) -> Evaluation<'a>,
        mut hit: Option<impl FnMut(usize, usize)>,
    ) -> (Groups, Vec<Vec<u8>>) {
        let mut groups = Groups::new();
        let initial = match &active {
            Candidates::Dense(_) => "choice dense rows",
            Candidates::Rows(Destinations::Shared(_)) => "choice borrowed rows",
            Candidates::Rows(Destinations::Selected(_)) => "choice filtered rows",
        };
        Census::domain(initial, active.len(), 0);
        if hit.is_none() {
            Census::domain("choice grouped rows", active.len(), 0);
        }
        let mut passes = if diagnostics {
            observation::movement(
                "trace choice passes",
                rows,
                size_of::<Vec<u8>>() + choice.tests.len(),
            );
            vec![vec![0; choice.tests.len()]; rows]
        } else {
            Vec::new()
        };
        // Only first-hit choices can leave previously matched rows to
        // diagnose. The extra probes cannot draw or write, so an ordinal
        // list suffices and needs no full-mask scan on each arm.
        let mut skipped = Active::new();
        let capture = Capture::suppression(choice.suppress);

        for (arm, test) in choice.tests.iter().enumerate().skip(start) {
            // Extra diagnostics can read only untouched rows of a pure
            // predicate. An unreachable failure cannot change the choice.
            if !skipped.is_empty() {
                match test {
                    Test::Always => {
                        for &r in &skipped {
                            passes[r][arm] = 1;
                        }
                    }
                    Test::Expr(program) if program.diagnostic() => {
                        let vals = evaluate(self, program, Some(&skipped), arm, &Capture::Ignore);
                        let predicate = vals.predicate();
                        for (j, &r) in skipped.iter().enumerate() {
                            passes[r][arm] = predicate.passes(j) as u8;
                        }
                    }
                    _ => {}
                }
            }
            let n = active.len();
            if n == 0 {
                if skipped.is_empty() {
                    break;
                }
                continue;
            }
            let prior = self.failures.count();
            let result = match test {
                Test::Always => None,
                Test::Invalid(message) => {
                    if !choice.suppress {
                        let at = active.selection();
                        for i in 0..n {
                            let row = at.map_or(i, |a| a[i]);
                            self.failures.record(row, || {
                                Failure::new(arm, Reason::Message(message.clone()))
                            });
                        }
                        break;
                    }
                    continue;
                }
                Test::Expr(p) => Some(evaluate(self, p, active.selection(), arm, capture)),
            };
            let failed = self.failures.count() != prior;
            let predicate = result.as_ref().map(Evaluation::predicate);
            let winners = match &predicate {
                _ if failed => None,
                None => Some(n),
                Some(p @ Predicate::Cell(_)) => Some(usize::from(p.passes(0))),
                Some(p) if choice.first => p.count(n),
                Some(_) => None,
            };
            if winners == Some(0) {
                continue;
            }
            let value = hit.is_none() && choice.values.get(arm).is_some_and(Option::is_some);
            if winners == Some(n) && choice.first && hit.is_none() {
                if value {
                    groups.push((arm, active));
                }
                break;
            }
            let mut selected = if value {
                Active::with_capacity(winners.unwrap_or(0))
            } else {
                Active::new()
            };
            let all = winners == Some(n);
            let narrow = (choice.first || failed) && arm + 1 < choice.tests.len();
            // An indirect result has no cheap count. Leave an all-true
            // dense prefix implicit until the first miss, reading each
            // dynamic cell once. A full winner needs no gather or join.
            let mut prefix = value && winners.is_none() && active.selection().is_none();
            active.retain(winners.map(|yes| n - yes), |local, row| {
                let success = !failed || self.failures[row].is_none();
                let yes = success && (all || predicate.as_ref().is_none_or(|p| p.passes(local)));
                if yes {
                    if let Some(hit) = &mut hit {
                        hit(row, arm);
                    } else if value && !prefix {
                        selected.push(row);
                    }
                    if diagnostics {
                        if choice.first {
                            skipped.push(row);
                        }
                        passes[row][arm] = 1;
                    }
                } else if prefix {
                    selected.extend(0..local);
                    prefix = false;
                }
                !narrow || success && !(yes && choice.first)
            });
            if prefix {
                groups.push((arm, Candidates::Dense(n)));
                break;
            }
            if !selected.is_empty() {
                Census::domain("choice selected rows", selected.len(), size_of::<usize>());
                groups.push((arm, Candidates::Rows(selected.into())));
            }
        }
        (groups, passes)
    }

    pub(super) fn groups(&mut self, choice: &Choice, count: usize, hits: &Hits) -> Groups {
        for (arm, message) in &choice.invalid_values {
            for i in 0..count {
                if hits.row(i).first() == Some(arm) {
                    self.failures.record(i, || {
                        Failure::new(choice.tests.len() + *arm, Reason::Message(message.clone()))
                    });
                }
            }
        }
        // A uniform choice already has its output coordinates. Allocate
        // per-arm selections only after the first different destination.
        let selected = |row| {
            hits.row(row).first().copied().filter(|&arm| {
                choice.values.get(arm).is_some_and(Option::is_some) && self.failures[row].is_none()
            })
        };
        let first = (0..count).next().and_then(&selected);
        let Some(split) = (1..count).find(|&i| selected(i) != first) else {
            return first
                .into_iter()
                .map(|arm| (arm, Candidates::Dense(count)))
                .collect();
        };
        let mut counts: SmallVec<[usize; 4]> = smallvec::smallvec![0; choice.values.len()];
        if let Some(arm) = first {
            counts[arm] = split;
        }
        for arm in (split..count).filter_map(&selected) {
            counts[arm] += 1;
        }
        let mut grouped: SmallVec<[Active; 4]> =
            counts.into_iter().map(Active::with_capacity).collect();
        if let Some(arm) = first {
            grouped[arm].extend(0..split);
        }
        for row in split..count {
            if let Some(arm) = selected(row) {
                grouped[arm].push(row);
            }
        }
        grouped
            .into_iter()
            .enumerate()
            .filter_map(|(arm, rows)| {
                (!rows.is_empty()).then(|| (arm, Candidates::Rows(rows.into())))
            })
            .collect()
    }

    pub(super) fn values(
        &mut self,
        choice: &Choice,
        count: usize,
        groups: Groups,
        mut evaluate: impl FnMut(&mut Self, &Expression, Option<&[usize]>, usize) -> Evaluation<'a>,
    ) -> Leaf<'a> {
        // Commit in declaration order, preserving the order of rows
        // inside each arm, even after a conditional writer narrowed it.
        let mut arms = Arms::with_capacity(groups.len());
        for (arm, rows) in groups {
            let program = choice.values[arm].as_ref().expect("selected value");
            let out = evaluate(self, program, rows.selection(), choice.tests.len() + arm)
                .columns()
                .remove(0);
            let Candidates::Rows(destinations) = rows else {
                Census::domain("choice uniform rows", count, 0);
                return out;
            };
            arms.push((destinations, out));
        }
        Leaf::outcomes(count, arms)
    }

    pub(super) fn assertion(
        &mut self,
        assertion: &Assertion,
        input: &Data<'a>,
        facts: &mut [Facts<'a>],
    ) -> Data<'a> {
        let n = input.rows;
        let mut tests = Vec::with_capacity(assertion.tests.len());
        let mut active = self.failures.any().then(|| self.active(n));
        if self.trace {
            observation::movement("trace assertion passes", n, assertion.tests.len());
            for fact in facts.iter_mut() {
                fact.passes.reserve_exact(assertion.tests.len());
            }
        }
        for (i, program) in assertion.tests.iter().enumerate() {
            let prior = self.failures.count();
            let bits = match program {
                Ok(program) => {
                    let out = self.eval_bound(
                        program,
                        input,
                        active.as_deref(),
                        i,
                        &Capture::Commit,
                        None,
                    );
                    let predicate = out.predicate();
                    if let Some(rows) = &active {
                        let mut bits = vec![0u64; n.div_ceil(64)];
                        for (at, &r) in rows.iter().enumerate() {
                            Bits::set(&mut bits, r, predicate.passes(at));
                        }
                        bits
                    } else {
                        predicate.mask(n)
                    }
                }
                Err(message) => {
                    for row in 0..n {
                        self.failures
                            .record(row, || Failure::new(i, Reason::Message(message.clone())));
                    }
                    vec![0u64; n.div_ceil(64)]
                }
            };
            if self.failures.count() != prior {
                active = Some(self.active(n));
            }
            for (r, f) in facts.iter_mut().enumerate() {
                f.passes.push(Bits::get(&bits, r) as u8);
            }
            tests.push(bits);
        }
        // Reduction is semantic even with no trace. Apply the linked
        // postfix expression to whole mask words, once per 64 rows.
        let mut stack = SmallVec::<[u64; 8]>::new();
        let mut values = Vec::with_capacity(n);
        for word in 0..n.div_ceil(64) {
            stack.clear();
            for op in &assertion.reduce {
                match op {
                    Reduce::Input(i) => stack.push(tests[*i][word]),
                    Reduce::All | Reduce::Any => {
                        let b = stack.pop().unwrap();
                        let a = stack.pop().unwrap();
                        stack.push(if matches!(op, Reduce::All) {
                            a & b
                        } else {
                            a | b
                        });
                    }
                }
            }
            let bits = stack.pop().unwrap_or(0);
            values.extend(
                (0..(n - values.len()).min(64)).map(|i| Variable::Bool(bits & (1 << i) != 0)),
            );
        }
        Data::one(assertion.output.clone(), Leaf::Any(values.into()))
    }
}

impl Failure {
    pub fn new(stage: usize, reason: Reason) -> Self {
        Self {
            site: None,
            stage,
            reason,
            child: None,
        }
    }
}

// First-hit choices and graph table transitions carry a single
// ordinal per row. A miss still owns its position in the wave.
pub(super) type FirstHits = SmallVec<[Option<usize>; 1]>;

#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum Hits {
    First(FirstHits),
    Collect(Vec<Vec<usize>>),
}

impl Hits {
    pub(super) fn empty(first: bool, rows: usize) -> Self {
        if first {
            Census::domain("first choice rows", rows, size_of::<Option<usize>>());
            Self::First(smallvec::smallvec![None; rows])
        } else {
            Census::domain("collect choice rows", rows, size_of::<Vec<usize>>());
            Self::Collect(vec![Vec::new(); rows])
        }
    }

    pub fn row(&self, row: usize) -> &[usize] {
        match self {
            Self::First(arms) => arms[row].as_slice(),
            Self::Collect(arms) => &arms[row],
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::First(arms) => arms.is_empty(),
            Self::Collect(arms) => arms.is_empty(),
        }
    }

    pub(super) fn push(&mut self, row: usize, arm: usize) {
        match self {
            Self::First(arms) => arms[row] = Some(arm),
            Self::Collect(arms) => arms[row].push(arm),
        }
    }

    pub(super) fn pick(self, rows: &[usize]) -> Self {
        match self {
            Self::First(arms) => Self::First(rows.iter().map(|&i| arms[i]).collect()),
            Self::Collect(mut arms) => {
                Self::Collect(rows.iter().map(|&i| std::mem::take(&mut arms[i])).collect())
            }
        }
    }

    pub fn scatter(self, into: &mut Option<Self>, count: usize, rows: impl Iterator<Item = usize>) {
        let target = into.get_or_insert_with(|| Self::empty(matches!(self, Self::First(_)), count));
        match (target, self) {
            (Self::First(all), Self::First(part)) => {
                for (row, arm) in rows.zip(part) {
                    all[row] = arm;
                }
            }
            (Self::Collect(all), Self::Collect(part)) => {
                for (row, arms) in rows.zip(part) {
                    all[row] = arms;
                }
            }
            _ => unreachable!("one switch per routed slot"),
        }
    }
}

/// Tests and value publication can be separated by a conditional writer.
/// Keep the original per-item picks so neither tests nor draws are replayed.
#[derive(Default)]
pub(super) enum Picks<'a> {
    #[default]
    None,
    Table(lookup::Picks<'a>),
    Choice(Hits, Vec<Vec<u8>>),
}

impl<'a> Picks<'a> {
    pub(super) fn select(step: &LinkedStep, kernel: &mut Kernel<'_, 'a>, data: &Data<'a>) -> Self {
        match &step.action.op {
            Op::Lookup(t) => Self::Table(t.select(kernel, data, step.plan.lookup)),
            Op::Choose(c) => {
                let (decisions, passes) = kernel.choose(c, data, &plan::ChoiceDelivery::Rows);
                Self::Choice(decisions.into_hits(data.rows), passes)
            }
            _ => Self::None,
        }
    }

    pub(super) fn matched(&self, condition: Condition, i: usize) -> bool {
        match (self, condition) {
            (Self::Choice(hits, _), Condition::Hit(arm)) => hits.row(i).binary_search(&arm).is_ok(),
            (Self::Table(p), Condition::Hit(arm)) => p.hits.row(i).binary_search(&arm).is_ok(),
            (Self::Table(p), Condition::Cell(r, c)) => p.cells[i].binary_search(&(r, c)).is_ok(),
            _ => false,
        }
    }

    pub(super) fn pick(self, rows: &[usize]) -> Self {
        match self {
            Self::None => Self::None,
            Self::Table(p) => Self::Table(p.pick(rows)),
            Self::Choice(hits, mut flags) => {
                if !flags.is_empty() {
                    flags = rows
                        .iter()
                        .map(|&i| std::mem::take(&mut flags[i]))
                        .collect();
                }
                Self::Choice(hits.pick(rows), flags)
            }
        }
    }
}

impl<'a> Kernel<'_, 'a> {
    fn choice_value(&mut self, choice: &Choice, data: &Data<'a>, groups: Groups) -> Leaf<'a> {
        let value = self.values(choice, data.rows, groups, |k, p, rows, stage| {
            k.eval_bound(p, data, rows, stage, &Capture::Commit, None)
        });
        #[cfg(test)]
        super::inspect::committed();
        value
    }

    // Both a projected wave and an indexed continuation consume the
    // already tested arms. Keep the result as a column until the caller
    // chooses a physical destination. A routing choice has no result.
    pub(super) fn finish_choice(
        &mut self,
        choice: &Choice,
        data: &Data<'a>,
        hits: &Hits,
        mut flags: Vec<Vec<u8>>,
        observations: &mut [Facts<'a>],
        live: Option<&Rc<[u64]>>,
    ) -> Option<(Key, Leaf<'a>)> {
        let output = choice.output.as_ref().map(|key| {
            let groups = self.groups(choice, data.rows, hits);
            let value = self.choice_value(choice, data, groups);
            let value = match live {
                Some(mask) => Leaf::masked(value, mask),
                None => value,
            };
            (key.clone(), value)
        });
        if self.trace {
            for (i, fact) in observations.iter_mut().enumerate() {
                if live.is_some_and(|bits| !Bits::get(bits, i)) {
                    continue;
                }
                fact.hits.extend_from_slice(hits.row(i));
                if let Some(flag) = flags.get_mut(i) {
                    fact.passes = std::mem::take(flag);
                }
                if let Some((key, leaf)) = &output {
                    fact.writes
                        .push((key.clone(), observation::Written::capture(leaf, i)));
                }
            }
        }
        output
    }

    pub(super) fn apply(
        &mut self,
        step: &LinkedStep,
        issue: data::WaveInput<'_, 'a>,
        observations: &mut [Facts<'a>],
        picks: Picks<'a>,
        compact: &mut events::Payload<'a>,
        collected: Option<(&Offsets, &mut Option<observation::Collected>)>,
    ) -> (Data<'a>, Option<Hits>) {
        let observe = self.trace;
        let data = issue.read();
        let n = data.rows;
        let result;
        let mut routes = None;
        match &step.action.op {
            Op::Compute(op) => {
                let leaves = self.eval(&op.program, data, None, 0, false);
                if observe {
                    let columns = collected
                        .filter(|_| !self.failures.any())
                        .and_then(|(offsets, view)| {
                            observation::Collected::capture(&leaves, offsets, view)
                        })
                        .unwrap_or_else(|| observation::Results::columns(&leaves));
                    if observations.is_empty() {
                        debug_assert!(step.observation.full());
                        *compact = events::Payload::Results(columns);
                    } else {
                        let policy = step.observation.operands().is_some();
                        for (i, f) in observations.iter_mut().enumerate() {
                            f.values = observation::Results::at(&columns, i);
                            if policy {
                                f.writes =
                                    op.outputs.iter().cloned().zip(f.values.writes()).collect();
                            }
                        }
                    }
                }
                result = op.result(n, leaves);
            }
            Op::Lookup(lookup) => {
                let demand = if observe && observations.is_empty() {
                    lookup::Demand::FirstTrace
                } else {
                    step.plan.lookup
                };
                let mut picks = match picks {
                    Picks::None => lookup.select(self, data, demand),
                    Picks::Table(picks) => picks,
                    _ => unreachable!("linked table"),
                };
                result = lookup.publish(self, issue, &mut picks);
                if observe {
                    match picks.hits {
                        Hits::First(hits) => {
                            debug_assert!(observations.is_empty());
                            observation::movement("trace compact table rows", hits.len(), 0);
                            *compact = events::Payload::Table {
                                hits,
                                #[cfg(test)]
                                table: lookup.clone(),
                            };
                        }
                        Hits::Collect(hits) => {
                            for (i, (f, ids)) in observations.iter_mut().zip(hits).enumerate() {
                                f.hits = ids;
                                f.cells = std::mem::take(&mut picks.cells[i]);
                                if let Some(passes) = picks.passes.get_mut(i) {
                                    f.passes = std::mem::take(passes);
                                }
                                if let Some(writes) = picks.writes.get_mut(i) {
                                    f.writes = std::mem::take(writes);
                                }
                            }
                        }
                    }
                }
            }
            Op::Choose(choice) => {
                let (decisions, flags) = match picks {
                    Picks::None => self.choose(choice, data, &step.plan.choice),
                    Picks::Choice(hits, passes) => (Decisions::Rows(hits), passes),
                    _ => unreachable!("linked choice"),
                };
                result = match decisions {
                    Decisions::Groups(groups) => Data::one(
                        choice.output.clone().expect("linked value"),
                        self.choice_value(choice, data, groups),
                    ),
                    Decisions::Rows(hits) => {
                        match self.finish_choice(choice, data, &hits, flags, observations, None) {
                            Some((key, value)) => Data::one(key, value),
                            None => {
                                // The caller forwards the original scope for a switch.
                                routes = Some(hits);
                                Data::empty(n)
                            }
                        }
                    }
                };
            }
            Op::Assert(assertion) => {
                result = self.assertion(assertion, data, observations);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.writes.push((
                            assertion.output.clone(),
                            Written::Value(result.fields[0].1.materialize(i)),
                        ));
                    }
                }
            }
            _ => unreachable!("not a Lane operation"),
        }
        (result, routes)
    }
}
