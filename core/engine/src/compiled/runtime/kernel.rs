//! The only expression call convention in the runtime. The columns own
//! their buffers through the end of the Lane call, including list children.
use super::scratch::{Bound, Outs, Scopes};
use super::*;
use crate::compiled::census::Census;
use crate::compiled::leaf::{
    Array, Bits, Leaf, LengthBinding, ListParents, NativePlan, NativeView, PackedList,
};
use smallvec::SmallVec;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::RecordBinding;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, LaneRunner, PackedView, Values};
use zen_expression::Scope;

pub(super) type Active = SmallVec<[usize; 2]>;
pub(super) type Outputs<'a> = SmallVec<[Leaf<'a>; 1]>;

// A direct table path has no local scope or root reads. The header may
// borrow a typed field, but a member, missing path or unsupported storage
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
        Some(&self.input.fields[*slot].1)
    }

    pub(super) fn eval(
        &self,
        kernel: &mut Kernel<'_, 'a>,
        rows: &[usize],
        stage: usize,
    ) -> Leaf<'a> {
        debug_assert!(!rows.is_empty());
        let selection = (rows.len() != self.input.rows).then_some(rows);
        kernel
            .issue(
                self.program,
                self.input,
                selection,
                stage,
                false,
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

    pub(super) fn boolean(&self, row: usize) -> bool {
        match self {
            Self::Cell(value) => matches!(value, Variable::Bool(_)),
            Self::Columns(values) => {
                values[0].read().shape(row) == crate::compiled::leaf::Shape::Boolean
            }
        }
    }

    pub(super) fn truthy(&self, row: usize) -> bool {
        match self {
            Self::Cell(value) => {
                debug_assert_eq!(row, 0);
                Census::domain("Lane predicate cell", 1, 0);
                matches!(value, Variable::Bool(true))
            }
            Self::Columns(values) => values[0].truthy(row),
        }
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

impl<'k, 'a> Inputs<'k, 'a> {
    // A direct column never requires an offset directory, a structural
    // receiver or a return adapter. Native dictionaries can hide lists.
    fn direct(self, index: usize, program: &Expression) -> bool {
        match self.get(index) {
            Leaf::Any(_) => true,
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

    fn gather(self, index: usize, program: &Expression) -> bool {
        if self
            .register(index)
            .is_some_and(|(file, reg)| file.deferred(reg))
        {
            return true;
        }
        let field = self.get(index);
        match program.record_use(index) {
            expression::RecordUse::Return(_) => false,
            expression::RecordUse::View | expression::RecordUse::Lookup
                if matches!(field, Leaf::Object(_)) =>
            {
                false
            }
            _ => field.structural() && !program.length_only(index),
        }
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
    suppress: bool,
    width: usize,
    count: usize,
    sites: &'s [Binding],
}

impl Invocation<'_, '_> {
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

    pub fn fail(&mut self, row: usize, stage: usize, err: IsolateError) {
        self.failures.record(row, || {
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
        self.eval_bound(program, input, selection, stage, suppress, None)
            .columns()
    }

    pub(super) fn predicate(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        value: Option<&Leaf<'a>>,
    ) -> Evaluation<'a> {
        use expression::ReferenceRead;
        let Some(value) = value else {
            return self.eval_bound(program, input, selection, stage, false, None);
        };
        match program.reference() {
            ReferenceRead::Independent => {
                self.eval_bound(program, input, selection, stage, false, None)
            }
            ReferenceRead::Column(slot) => {
                let header = HeaderArgument { slot, value };
                self.eval_bound(program, input, selection, stage, false, Some(header))
            }
            ReferenceRead::Scope => {
                Census::domain(
                    "table scoped predicate",
                    selection.map_or(input.rows, <[usize]>::len),
                    0,
                );
                let scope = input.local("$".into(), value.clone());
                self.reference(value);
                let result = self.eval_bound(program, &scope, selection, stage, false, None);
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
        suppress: bool,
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
                    return self.bind_eval(program, input, selection, stage, suppress, true);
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
                    return self.bind_eval(program, input, selection, stage, suppress, true);
                }
                let typed = if program.record_roots() {
                    self.regular(program, input, Some(&bound), stage, suppress, header)
                } else {
                    self.bind_eval(program, input, Some(&bound), stage, suppress, false)
                };
                let other = self.bind_eval(program, input, Some(&scoped), stage, suppress, true);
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
        self.regular(program, input, selection, stage, suppress, header)
    }

    fn regular(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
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
                    suppress,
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
                        suppress,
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
            suppress,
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
        suppress: bool,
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
                        suppress,
                    )
                } else {
                    args.evaluate(self, program, &file, selection, stage, suppress)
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
                suppress,
                header,
            );
        }
        let result = self.bind_eval(program, input, selection, stage, suppress, false);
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
        suppress: bool,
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
                    suppress,
                    header,
                );
            }
        }
        let picked = scopes
            .source()
            .filter(|_| !positions.is_empty())
            .map(Rc::<[usize]>::from);
        let leaves: SmallVec<[Leaf<'a>; 4]> = program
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
            .collect();
        if header.is_some() {
            let rows = scopes.subset().map_or(scopes.slice().len(), <[usize]>::len);
            Census::domain("table predicate fields", rows, 0);
        }
        self.evaluate(program, Inputs::Fields(&leaves), &scopes, stage, suppress)
    }

    pub(super) fn bind_eval(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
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
                suppress,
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
            self.evaluate(program, Inputs::Rows, &scopes, stage, suppress)
        } else {
            self.fields(
                program,
                input,
                &program.positions(input),
                scopes,
                stage,
                suppress,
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
        suppress: bool,
    ) -> Evaluation<'a> {
        let rows = scopes.slice().len();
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
        if let Some(at) =
            selection.filter(|at| scopes.source().is_none() && (at.len() < rows || lengths))
        {
            // Decide before resolving any indirect register. A later arm
            // may reference the same version on a different subset, so
            // never install a compact decode in its dense register.
            if (at.is_sorted_by(|a, b| a < b)
                || lengths && program.gather_lengths(|i| inputs.primitive(i)))
                && (0..width).any(|i| inputs.gather(i, program))
            {
                let picks = Rc::<[usize]>::from(at);
                let fields: SmallVec<[Leaf<'a>; 4]> = (0..width)
                    .map(|i| inputs.projected(i, Some(&picks), program))
                    .collect();
                Census::domain("record selected rows", count, 0);
                return self.evaluate(
                    program,
                    Inputs::Fields(&fields),
                    &Bound::gathered(at),
                    stage,
                    suppress,
                );
            }
        }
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
            suppress,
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
        let rows = scopes.slice().len();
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
                _ => None,
            };
            if let Some(binding) = borrowed {
                objects.push((i, binding));
                continue;
            }
            let point = if program.indexed_return() == Some(i) && selection.is_none() {
                domain::IndexedReturn::bind(leaf, self.runner.active_packed_owner())
            } else {
                None
            };
            if let Some(view) = point {
                if let Some(parents) = ListParents::bind(leaf) {
                    indexed = Some((i, view));
                    let child = parents.empty_items();
                    offsets.push((i, parents, child));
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
        let Invocation {
            program,
            inputs,
            scopes,
            stage,
            suppress,
            count,
            sites,
            ..
        } = call;
        let selection = scopes.subset();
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
        let mut outs = Outs::take();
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
        self.runner.evaluate_records(
            code,
            projected.as_ref().unwrap_or(self.context),
            scopes.slice(),
            columns,
            sites,
            objects,
            selection,
            &mut outs,
            |local, at, error| {
                if returning {
                    Bits::set(valid.get_or_insert_with(|| Bits::ones(count)), local, false);
                }
                if !suppress {
                    failures.record(scopes.caller(local), || {
                        let err = IsolateError::VMError { source: error.vm() };
                        Failure::new(stage.saturating_add(at), Reason::Evaluation(Rc::new(err)))
                    });
                }
            },
        );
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

    fn choose(&mut self, choice: &Choice, input: &Data<'a>) -> (Hits, Vec<Vec<u8>>) {
        let mut hits = Hits::empty(choice.first, input.rows);
        let active = self.active(input.rows);
        let passes = self.route(
            choice,
            input.rows,
            active,
            self.enhanced,
            |kernel, program, rows, arm, suppress| {
                kernel.eval_bound(program, input, Some(rows), arm, suppress, None)
            },
            |row, arm| hits.push(row, arm),
        );
        (hits, passes)
    }

    // The register schedule writes directly to edge masks. Observed and
    // value-producing choices record the same decisions in row coordinates.
    pub(super) fn route(
        &mut self,
        choice: &Choice,
        rows: usize,
        mut active: Active,
        diagnostics: bool,
        mut evaluate: impl FnMut(&mut Self, &Expression, &[usize], usize, bool) -> Evaluation<'a>,
        mut hit: impl FnMut(usize, usize),
    ) -> Vec<Vec<u8>> {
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

        for (arm, test) in choice.tests.iter().enumerate() {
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
                        let vals = evaluate(self, program, &skipped, arm, true);
                        for (j, &r) in skipped.iter().enumerate() {
                            passes[r][arm] = vals.truthy(j) as u8;
                        }
                    }
                    _ => {}
                }
            }
            if active.is_empty() {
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
                        for &row in &active {
                            self.failures.record(row, || {
                                Failure::new(arm, Reason::Message(message.clone()))
                            });
                        }
                        break;
                    }
                    continue;
                }
                Test::Expr(p) => Some(evaluate(self, p, &active, arm, choice.suppress)),
            };
            let failed = self.failures.count() != prior;
            let mut local = 0;
            active.retain(|&mut row| {
                let success = !failed || self.failures[row].is_none();
                let yes = success && result.as_ref().is_none_or(|leaf| leaf.truthy(local));
                if yes {
                    hit(row, arm);
                    if diagnostics {
                        if choice.first {
                            skipped.push(row);
                        }
                        passes[row][arm] = 1;
                    }
                }
                local += 1;
                success && !(yes && choice.first)
            });
        }
        passes
    }

    pub(super) fn values(
        &mut self,
        choice: &Choice,
        count: usize,
        hits: &Hits,
        mut evaluate: impl FnMut(&mut Self, &Expression, Option<&[usize]>, usize) -> Evaluation<'a>,
    ) -> Leaf<'a> {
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
        let mut choices = (0..count).map(|row| {
            let arm = hits.row(row).first().copied().filter(|&arm| {
                choice.values.get(arm).is_some_and(Option::is_some) && self.failures[row].is_none()
            });
            (row, arm)
        });
        let first = choices.next().and_then(|(_, arm)| arm);
        let Some(split) = choices.find(|&(_, arm)| arm != first) else {
            let Some(arm) = first else {
                return Leaf::nulls(count);
            };
            let program = choice.values[arm].as_ref().expect("selected value");
            Census::domain("choice uniform rows", count, 0);
            return evaluate(self, program, None, choice.tests.len() + arm)
                .columns()
                .remove(0);
        };
        let mut selected: SmallVec<[Active; 4]> = SmallVec::new();
        selected.resize_with(choice.values.len(), Active::new);
        if let Some(arm) = first {
            selected[arm].extend(0..split.0);
        }
        for (row, arm) in std::iter::once(split).chain(choices) {
            if let Some(arm) = arm {
                selected[arm].push(row);
            }
        }
        // Commit in declaration order, preserving the order of rows
        // inside each arm, even after a conditional writer narrowed it.
        let mut parts = Vec::new();
        let mut locations = Vec::new();
        for (arm, rows) in selected.into_iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            let program = choice.values[arm].as_ref().expect("selected value");
            let out = evaluate(self, program, Some(&rows), choice.tests.len() + arm)
                .columns()
                .remove(0);
            // One shared mapping for disjoint arms. The default is a
            // present null, including a matched arm with no value cell.
            if parts.is_empty() {
                parts.push(Leaf::nulls(1));
                locations.resize(count, (0, 0));
            }
            for (i, row) in rows.into_iter().enumerate() {
                locations[row] = (parts.len(), i);
            }
            parts.push(out);
        }
        if parts.is_empty() {
            Leaf::nulls(count)
        } else {
            Census::domain("choice output mapping", count, size_of::<(usize, usize)>());
            Leaf::stitched(parts, locations.into())
        }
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
                    let out = self.eval_bound(program, input, active.as_deref(), i, false, None);
                    if let Some(rows) = &active {
                        let mut bits = vec![0u64; n.div_ceil(64)];
                        for (at, &r) in rows.iter().enumerate() {
                            Bits::set(&mut bits, r, out.truthy(at));
                        }
                        bits
                    } else {
                        Bits::of(n, |r| out.truthy(r))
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

// First-hit choices carry a single ordinal per row, including across
// graph edges and lazy policy writers. Only collect needs a list per row.
pub(super) enum Hits {
    First(SmallVec<[Option<usize>; 1]>),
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

    pub(super) fn push(&mut self, row: usize, arm: usize) {
        match self {
            Self::First(arms) => arms[row] = Some(arm),
            Self::Collect(arms) => arms[row].push(arm),
        }
    }

    fn pick(self, rows: &[usize]) -> Self {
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
                let (hits, passes) = kernel.choose(c, data);
                Self::Choice(hits, passes)
            }
            _ => Self::None,
        }
    }

    pub(super) fn matched(&self, condition: Condition, i: usize) -> bool {
        match (self, condition) {
            (Self::Choice(hits, _), Condition::Hit(arm)) => hits.row(i).binary_search(&arm).is_ok(),
            (Self::Table(p), Condition::Hit(arm)) => p.hits[i].binary_search(&arm).is_ok(),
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
            let value = self.values(choice, data.rows, hits, |k, p, rows, stage| {
                k.eval_bound(p, data, rows, stage, false, None)
            });
            #[cfg(test)]
            super::inspect::committed();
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
        data: &Data<'a>,
        observations: &mut [Facts<'a>],
        picks: Picks<'a>,
    ) -> (Data<'a>, Option<Hits>) {
        let observe = self.trace;
        let n = data.rows;
        let result;
        let mut routes = None;
        match &step.action.op {
            Op::Compute(op) => {
                let leaves = self.eval(&op.program, data, None, 0, false);
                if observe {
                    let columns = observation::Results::columns(&leaves);
                    let policy = step.observation.operands().is_some();
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.values = observation::Results::at(&columns, i);
                        if policy {
                            f.writes = op.outputs.iter().cloned().zip(f.values.writes()).collect();
                        }
                    }
                }
                if op.outputs.is_empty() {
                    result = Data::one(
                        Arc::from(""),
                        leaves.into_iter().last().unwrap_or_else(|| Leaf::nulls(n)),
                    );
                } else {
                    result = Data::from_fields(n, op.outputs.iter().cloned().zip(leaves).collect());
                }
            }
            Op::Lookup(lookup) => {
                let mut picks = match picks {
                    Picks::None => lookup.select(self, data, step.plan.lookup),
                    Picks::Table(picks) => picks,
                    _ => unreachable!("linked table"),
                };
                result = lookup.publish(self, data, &mut picks);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits = std::mem::take(&mut picks.hits[i]);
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
            Op::Choose(choice) => {
                let (hits, flags) = match picks {
                    Picks::None => self.choose(choice, data),
                    Picks::Choice(hits, passes) => (hits, passes),
                    _ => unreachable!("linked choice"),
                };
                result = match self.finish_choice(choice, data, &hits, flags, observations, None) {
                    Some((key, value)) => Data::one(key, value),
                    None => {
                        // The caller forwards the original scope for a switch.
                        routes = Some(hits);
                        Data::empty(n)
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
