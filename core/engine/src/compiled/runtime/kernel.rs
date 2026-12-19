//! The only expression call convention in the runtime. The columns own
//! their buffers through the end of the Lane call, including list children.
use super::scratch::{Bound, Outs, Scopes};
use super::*;
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Leaf, ListParents, NativePlan, NativeView, PackedList};
use smallvec::SmallVec;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::RecordBinding;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, LaneRunner, PackedView, Values};
use zen_expression::Scope;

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
            expression::RecordUse::Lookup | expression::RecordUse::Keys
                if matches!(field, Leaf::Object(_)) =>
            {
                false
            }
            _ => field.structural(),
        }
    }

    fn selected(self, index: usize, at: &Rc<[usize]>) -> Leaf<'a> {
        match self.register(index) {
            Some((file, reg)) => file.selected(reg, at),
            None => self.get(index).pick(at),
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
        self.bound = step
            .inputs
            .as_deref()
            .map(|layout| (layout, layout.bind(data, scratch)));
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
    ) -> Vec<Leaf<'a>> {
        self.eval_bound(program, input, selection, stage, suppress, None)
    }

    pub(super) fn predicate(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        rows: &[usize],
        stage: usize,
        value: &Leaf<'a>,
    ) -> Vec<Leaf<'a>> {
        let selection = (rows.len() != input.rows).then_some(rows);
        use expression::ReferenceRead;
        match program.reference() {
            ReferenceRead::Independent => self.eval(program, input, selection, stage, false),
            ReferenceRead::Column(slot) => {
                let header = HeaderArgument { slot, value };
                self.eval_bound(program, input, selection, stage, false, Some(header))
            }
            ReferenceRead::Scope => {
                Census::domain("table scoped predicate", rows.len(), 0);
                let scope = input.local("$".into(), value.clone());
                self.reference(value);
                let result = self.eval(program, &scope, selection, stage, false);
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
    ) -> Vec<Leaf<'a>> {
        // A bare name on a non-object can fault, while a path on the
        // same value can simply be missing. Let Lane decide on the active
        // masks. Choose the binding before executing either set of rows.
        let p = program.lane().program();
        if selection.map_or(input.rows, <[usize]>::len) == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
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
                let scope = header.map(|h| input.local("$".into(), h.value.clone()));
                let input = scope.as_ref().unwrap_or(input);
                if bound.is_empty() {
                    return self.bind_eval(program, input, selection, stage, suppress, true);
                }
                let typed = if program.record_roots() {
                    self.regular(program, input, Some(&bound), stage, suppress, header)
                } else {
                    self.bind_eval(program, input, Some(&bound), stage, suppress, false)
                };
                let other = self.bind_eval(program, input, Some(&scoped), stage, suppress, true);
                return typed
                    .into_iter()
                    .zip(other)
                    .map(|(a, b)| Leaf::stitched(vec![a, b], map.clone()))
                    .collect();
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
    ) -> Vec<Leaf<'a>> {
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
        if let Some((layout, mut file)) = self.bound.take() {
            if let Some(args) =
                layout.arguments(program, &mut file, input, header, positions.as_deref())
            {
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
            let positions = positions.unwrap_or_else(|| program.positions(input));
            return self.fields(
                program,
                input,
                &positions,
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
    ) -> Vec<Leaf<'a>> {
        // Project both mixed scope reads and sparse record fields before
        // decoding opaque members. Their faults keep caller coordinates.
        if positions.access == expression::RecordAccess::Gather && scopes.source().is_none() {
            if let Some(rows) = scopes
                .subset()
                .filter(|at| at.len() < input.rows && at.is_sorted_by(|a, b| a < b))
            {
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
                    picked
                        .as_ref()
                        .map_or_else(|| h.value.clone(), |at| h.value.pick(at))
                } else if !program.materialize() {
                    input.borrowed_operand(key, read, picked.as_ref())
                } else {
                    input.selected_operand(key, read, picked.as_ref())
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
    ) -> Vec<Leaf<'a>> {
        debug_assert!(dynamic || !program.record_roots());
        let p = program.lane().program();
        let count = selection.map_or(input.rows, <[usize]>::len);
        if count == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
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
            let root = input.root();
            let bind = |i: usize| {
                if let Some(base) = root {
                    let mut scope = Scope::new(base.materialize(i));
                    for (key, field) in &input.fields {
                        if !key.is_empty() && field.present_at(i) {
                            scope.set_local(key.as_ref().into(), field.materialize(i));
                        }
                    }
                    scope
                } else {
                    Scope::new(input.materialize_row(i))
                }
            };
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
    ) -> Vec<Leaf<'a>> {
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
        if let Some(at) = selection.filter(|at| at.len() < rows && scopes.source().is_none()) {
            // Decide before resolving any indirect register. A later arm
            // may reference the same version on a different subset, so
            // never install a compact decode in its dense register.
            if (0..width).any(|i| inputs.gather(i, program)) && at.is_sorted_by(|a, b| a < b) {
                let picks = Rc::<[usize]>::from(at);
                let fields: SmallVec<[Leaf<'a>; 4]> =
                    (0..width).map(|i| inputs.selected(i, &picks)).collect();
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
        // Proven lengths need only parent offsets and validity. Bind those
        // before discovering record layouts or assembling item columns.
        // Sparse descriptors are produced and consumed in operand order.
        let mut lengths = SmallVec::<[_; 2]>::new();
        let mut sources = SmallVec::<[_; 2]>::new();
        let mut records = Vec::new();
        let mut native = SmallVec::<[_; 2]>::new();
        let mut parents = SmallVec::<[_; 2]>::new();
        let mut adapted = SmallVec::<[_; 2]>::new();
        // The slot order is also the lookup order used by Lane. Only
        // dense objects can promise key enumeration and indexed access.
        // A direct result can retain sparse presence through explicit().
        let mut objects = SmallVec::<[(usize, RecordBinding<'_>); 2]>::new();
        for i in 0..width {
            let leaf = inputs.get(i);
            use expression::RecordUse;
            let borrowed = match (program.record_use(i), leaf) {
                (RecordUse::Keys | RecordUse::Lookup, Leaf::Object(record)) => {
                    Census::domain("Lane record view", count, 0);
                    Some(RecordBinding::View(record.as_ref()))
                }
                (RecordUse::Return(_), _) if leaf.structural() => {
                    Census::domain("record results forwarded", count, 0);
                    Some(RecordBinding::Return)
                }
                _ => None,
            };
            if let Some(binding) = borrowed {
                objects.push((i, binding));
                continue;
            }
            if program.length_only(i) {
                if let Some(parents) = ListParents::bind(leaf) {
                    let child = parents.empty_items();
                    lengths.push((i, parents, child));
                    continue;
                }
            }
            match leaf.list_base() {
                Some(Leaf::Records(record)) => sources.push((i, Some(record))),
                Some(base @ Leaf::Input(input)) => {
                    if matches!(input.column.values, Values::Struct { .. }) {
                        parents.push(i);
                        continue;
                    }
                    if let Some(record) = base.bound_receivers() {
                        sources.push((i, Some(record)));
                        continue;
                    }
                    let Some(plan) = program.packed(i).filter(|p| !p.read.paths().is_empty())
                    else {
                        if !program.length_only(i) {
                            if input
                                .column
                                .items()
                                .is_some_and(|child| input.descriptor.layered_items(child))
                            {
                                // A fold or an unprojected closure can otherwise
                                // select one ordinal for every item.
                                sources.push((i, base.native_receivers().and_then(|r| r.packed())));
                            } else if !program.scalar() && input.origin().is_some() {
                                sources.push((i, None));
                            }
                        }
                        continue;
                    };
                    let Some(child) = input.column.items() else {
                        continue;
                    };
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
                            }
                        }
                    }
                }
                None if !program.scalar() && leaf.any_records(|_| true) => sources.push((i, None)),
                _ => {}
            }
        }
        // Only siblings that can both expose the same item need one
        // common cache. Counting, field reads and length-only reads
        // still borrow the source, including through parent dictionaries.
        let exposes = |slot| {
            !program.length_only(slot)
                && program
                    .packed(slot)
                    .is_none_or(|p| p.read.access() != zen_expression::lane::PackedAccess::Fields)
        };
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
        records.reserve_exact(sources.len());
        let mut appended = false;
        for (i, record) in sources {
            let leaf = inputs.get(i);
            let Some(record) = record else {
                Census::domain("packed mixed source", count, 0);
                adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
                continue;
            };
            if !aliases.is_empty()
                && exposes(i)
                && aliases.binary_search(&Rc::as_ptr(record)).is_ok()
            {
                Census::domain("packed list alias fallback", count, 0);
                adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
                continue;
            }
            if matches!(program.record_use(i), expression::RecordUse::Return(_)) {
                Census::domain("packed list forwarded", count, 0);
                objects.push((i, RecordBinding::Return));
                appended = true;
                continue;
            }
            if let Some(list) = program.packed(i).and_then(|plan| {
                PackedList::bind(leaf, record, &plan.read, &plan.site, self.runner)
            }) {
                if list.forwarded() {
                    Census::domain("packed list forwarded", count, 0);
                }
                records.push((i, list));
            } else {
                Census::domain("packed list fallback", count, 0);
                if !program.scalar() {
                    adapted.push((i, leaf.lane_rows(self.runner.packed_owner(), selection)));
                }
            }
        }
        // Bind projected members before a whole native parent, even
        // when the whole output is syntactically first. Its row then
        // lends exactly the same child handles to Lane.
        if !parents.is_empty() {
            for i in parents {
                let field = inputs.get(i);
                if field.any_records(|_| true) {
                    adapted.push((i, field.lane_rows(self.runner.packed_owner(), selection)));
                }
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
        let spans: SmallVec<[_; 2]> = lengths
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
                // No value is loaded through this descriptor. Its kind
                // and length describe the record slot in the input order.
                Column::new(Values::Struct {
                    fields: &[],
                    len: rows,
                })
            } else if let Some((_, parents, _)) =
                lengths.get(length).filter(|(slot, ..)| *slot == i)
            {
                let column = parents.selected(&spans[length]);
                length += 1;
                Census::domain("list length view", count, 0);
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
        let projected_lists = !records.is_empty() || !native.is_empty();
        if projected_lists {
            let merge = !objects.is_empty() || !native.is_empty() && !records.is_empty();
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
            if merge {
                objects.sort_unstable_by_key(|&(slot, _)| slot);
            }
        }
        let special = if count > 1 && width != 0 {
            Bound::specialized_over(&columns, program, |i| {
                if let Ok(at) = records.binary_search_by_key(&i, |(slot, _)| *slot) {
                    return Some(&records[at].1.records.descriptor);
                }
                if !adapted.is_empty()
                    && adapted.binary_search_by_key(&i, |(slot, _)| *slot).is_ok()
                {
                    // Dynamic cells cannot publish type hints to the raw
                    // list descriptor used by a later scalar projection.
                    return None;
                }
                if let Leaf::Input(input) = inputs.get(i) {
                    return Some(&input.descriptor);
                }
                None
            })
        } else {
            None
        };
        let code = special.as_deref().unwrap_or(program.lane());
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
            &columns,
            if projected_lists {
                program.packed_sites()
            } else {
                sites
            },
            &objects,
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
            return outs.iter_mut().map(Leaf::output).collect();
        }
        // Consume the sparse mapping in output order. Keep the null
        // placeholders in the Lane scratch pool instead of converting
        // them to arrays immediately discarded by the caller.
        let mut returned = program.record_returns().iter().copied().peekable();
        let mut picked = None;
        let valid = valid.map(Rc::<[u64]>::from);
        outs.iter_mut()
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
                        RecordBinding::View(_) => false,
                    });
                if !forwarded {
                    return Leaf::output(out);
                }
                let source = inputs.get(slot);
                let mut value = match selection {
                    None => source.clone(),
                    Some(at) => source.pick(picked.get_or_insert_with(|| Rc::from(at))),
                };
                if let Some(mask) = &valid {
                    value = Leaf::masked(value, mask);
                }
                value.explicit()
            })
            .collect()
    }

    pub(super) fn active(&self, rows: usize) -> Vec<usize> {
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
                kernel.eval(program, input, Some(rows), arm, suppress)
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
        mut active: Vec<usize>,
        diagnostics: bool,
        mut evaluate: impl FnMut(&mut Self, &Expression, &[usize], usize, bool) -> Vec<Leaf<'a>>,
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
        let mut skipped = Vec::<usize>::new();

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
                        let vals = evaluate(self, program, &skipped, arm, true).remove(0);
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
                Test::Expr(p) => Some(evaluate(self, p, &active, arm, choice.suppress).remove(0)),
            };
            let failed = self.failures.count() != prior;
            let mut local = 0;
            active.retain(|&row| {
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
        mut evaluate: impl FnMut(&mut Self, &Expression, Option<&[usize]>, usize) -> Vec<Leaf<'a>>,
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
        let mut selected: SmallVec<[Vec<usize>; 4]> = SmallVec::new();
        selected.resize_with(choice.values.len(), Vec::new);
        for row in 0..count {
            if let Some(&arm) = hits.row(row).first() {
                if choice.values.get(arm).is_some_and(Option::is_some)
                    && self.failures[row].is_none()
                {
                    selected[arm].push(row);
                }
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
            let dense = rows.len() == count;
            let out = evaluate(
                self,
                program,
                (!dense).then_some(&rows[..]),
                choice.tests.len() + arm,
            )
            .remove(0);
            if dense {
                return out;
            }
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
                    let out = self
                        .eval(program, input, active.as_deref(), i, false)
                        .remove(0);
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
    First(Vec<Option<usize>>),
    Collect(Vec<Vec<usize>>),
}

impl Hits {
    pub(super) fn empty(first: bool, rows: usize) -> Self {
        if first {
            Census::domain("first choice rows", rows, size_of::<Option<usize>>());
            Self::First(vec![None; rows])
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
                            f.writes = op.outputs.iter().cloned().zip(f.values.iter()).collect();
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
                let (hits, mut flags) = match picks {
                    Picks::None => self.choose(choice, data),
                    Picks::Choice(hits, passes) => (hits, passes),
                    _ => unreachable!("linked choice"),
                };
                if let Some(key) = &choice.output {
                    let value = self.values(choice, n, &hits, |k, p, rows, stage| {
                        k.eval(p, data, rows, stage, false)
                    });
                    result = Data::one(key.clone(), value);
                    #[cfg(test)]
                    super::inspect::committed();
                } else {
                    // The caller forwards its original scope for a switch,
                    // excluding selector locals and injected history.
                    result = Data::empty(n);
                }
                if observe {
                    let output = choice
                        .output
                        .as_ref()
                        .map(|key| (key, result.materialize_field(key)));
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits.extend_from_slice(hits.row(i));
                        if let Some(flag) = flags.get_mut(i) {
                            f.passes = std::mem::take(flag);
                        }
                        if let Some((key, leaf)) = &output {
                            f.writes
                                .push(((*key).clone(), leaf.materialize(i).deep_clone()));
                        }
                    }
                }
                if choice.output.is_none() {
                    routes = Some(hits);
                }
            }
            Op::Assert(assertion) => {
                result = self.assertion(assertion, data, observations);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.writes
                            .push((assertion.output.clone(), result.fields[0].1.materialize(i)));
                    }
                }
            }
            _ => unreachable!("not a Lane operation"),
        }
        (result, routes)
    }
}
