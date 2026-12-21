//! A single live predecessor is also the decoder's sole outstanding
//! result. Keep its committed scalar writes and switch choices, instead
//! of constructing and comparing every successive record. This applies
//! to the executed path, including joins with only one selected arm.
use super::batch;
use super::bound::{Bound, Capture, Chosen, Detail, Output};
use super::collect::{Fact, Level, NodeT, Slot, Template};
use super::native::{self, Kind};
use super::publication::Publication;
use super::value::{self, FastMap, Obj, Val};
use crate::compiled::census::Census;
use crate::compiled::graph::link::Sites;
use crate::compiled::runtime::{Event, EventRow, Sample};
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::sync::Arc;
use zen_expression::Variable;

pub(super) enum Scalar {
    Bool(bool),
    Number(Decimal),
    String(Box<str>),
}

impl Scalar {
    fn detach(value: &Variable) -> Option<Self> {
        match value {
            Variable::Bool(v) => Some(Self::Bool(*v)),
            Variable::Number(v) => Some(Self::Number(*v)),
            Variable::String(v) => Some(Self::String(v.as_str().into())),
            _ => None,
        }
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Self::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
            Self::Number(v) => super::value::write_num(v, out),
            Self::String(v) => super::value::write_str(v, out),
        }
    }

    fn path_value(&self) -> Val {
        match self {
            Self::Bool(v) => Val::Bool(*v),
            Self::Number(v) => Val::Num(v.normalize()),
            Self::String(v) => Val::str(v),
        }
    }
}

pub(super) enum Edit {
    Branches(SmallVec<[u32; 2]>),
    Results(SmallVec<[Scalar; 2]>),
    Published(Box<Publication>),
    Bound(Box<Bound>),
    Output,
}

pub(super) struct Step {
    pub slot: Slot,
    pub ns: u64,
    pub empty_input: bool,
    pub edit: Edit,
}

// Decoder-local entry and return evidence. Only the immutable steps
// pass into the wire series. A caller still proves its own return edge.
#[derive(Clone)]
pub(super) struct Tail {
    pub slot: Slot,
    pub ns: u64,
    pub input: Variable,
    pub steps: Arc<[Step]>,
}

#[derive(Clone, Copy)]
pub(super) struct Caller<'r> {
    pub input: &'r Variable,
    pub scalar_return: bool,
}

#[derive(Clone)]
pub(super) enum Exit<'a> {
    Unknown,
    Results(Sample<'a>),
    Collection(Sample<'a>),
}

pub(super) fn project<'s, 'a>(
    root: &Sites,
    events: EventRow<'s, 'a>,
    state: &mut batch::Projection<'s, 'a>,
    request: Option<(&Variable, &[bool])>,
    caller: Option<Caller<'_>>,
) -> Option<(Tail, Exit<'a>)> {
    if root.admission.explicit(events) {
        return None;
    }
    let mut stream = events.iter();
    let first = stream.next()?;
    let slot = first.site.0.checked_sub(root.start.0)? as Slot;
    let ns = first.ns;
    let input = first.output.clone();
    let mut steps = Vec::new();
    let Some(exit) = project_into(
        root, first, stream, state, request, caller, &input, &mut steps,
    ) else {
        // A frontier that later branches or requires the general pricer
        // cannot invalidate a completed column publication. Keep this
        // prefix and resume at the first unproved transition.
        if let Some((request, _)) = request {
            if steps
                .iter()
                .any(|step| matches!(&step.edit, Edit::Published(_)))
                && native::stable_equal(&state.reader.get(&input), request)
            {
                Census::domain("trace retained transitions", steps.len(), size_of::<Step>());
                state.prefix = Some(Arc::new(Series {
                    template: root.template.clone(),
                    slot,
                    ns,
                    tail: steps.into(),
                    entry: None,
                }));
            }
        }
        return None;
    };
    Census::domain(
        "trace inherited transitions",
        steps.len(),
        size_of::<Step>(),
    );
    let tail = Tail {
        slot,
        ns,
        input: state.reader.get(&input),
        steps: steps.into(),
    };
    Some((tail, exit))
}

fn project_into<'s, 'a>(
    root: &Sites,
    mut previous: Event<'s, 'a>,
    stream: impl ExactSizeIterator<Item = Event<'s, 'a>>,
    state: &mut batch::Projection<'s, 'a>,
    request: Option<(&Variable, &[bool])>,
    caller: Option<Caller<'_>>,
    first_output: &Sample<'a>,
    steps: &mut Vec<Step>,
) -> Option<Exit<'a>> {
    let mut stream = stream.peekable();
    let rest = stream.len();
    let index = previous.site.0 - root.start.0;
    if previous.failed
        || rest < 2
        || root.template.node(index as Slot)?.kind != Kind::Input
        || previous
            .facts
            .iter()
            .any(|f| f.host.is_some() || f.children.is_some())
    {
        return None;
    }
    let top = request.is_some();
    // A general parent may still have eligible children.
    let second = stream.peek()?.site.0.checked_sub(root.start.0)?;
    let next = root.template.node(second as Slot)?;
    if !(matches!(next.kind, Kind::Switch | Kind::Table | Kind::Decision) || next.independent) {
        return None;
    }
    let order = root
        .linear
        .as_deref()
        .filter(|sites| sites.len() == rest + 1);
    let mut seen: SmallVec<[Option<&[usize]>; 8]> = SmallVec::new();
    if let Some(order) = order {
        if order[0] != previous.site {
            return None;
        }
    } else {
        seen.resize(root.parents.len(), None);
        seen[index] = Some(previous.hits());
        if batch::parents(root, second, &seen).as_slice() != [index as Slot] {
            return None;
        }
    }
    let mut exit = Exit::Unknown;
    steps.reserve(rest);
    let mut table = false;
    let mut object = None;
    for i in 0..rest {
        let event = stream.next()?;
        let next = event.site.0.checked_sub(root.start.0)?;
        let slot = next as Slot;
        let node = root.template.node(slot)?;
        if event.failed {
            return None;
        }
        // The decoder has only the preceding output open. A multi-hit
        // route may reach this same frontier (including duplicate edges).
        // Only scalar results and output/switch sites are independent of
        // the additional sources. Verify the actual merged input below.
        let mut joined = false;
        if let Some(order) = order {
            if order[i + 1] != event.site {
                return None;
            }
        } else {
            if table && i > 0 {
                let parents = batch::parents(root, next, &seen);
                let prior = (previous.site.0 - root.start.0) as Slot;
                joined = parents.as_slice() != [prior];
                if joined
                    && !(top
                        && parents.len() > 1
                        && parents.contains(&prior)
                        && (node.flat || matches!(node.kind, Kind::Switch | Kind::Output)))
                {
                    return None;
                }
            }
            seen[next] = Some(event.hits());
            if !table && (!top || node.kind != Kind::Table) {
                if let Some(after) = stream.peek() {
                    let child = after.site.0.checked_sub(root.start.0)?;
                    if batch::parents(root, child, &seen).as_slice() != [slot] {
                        return None;
                    }
                }
            }
        }
        let mut empty_input = false;
        if !event.input.inherits(&previous.output)
            && !(steps.last().is_some_and(|step| match &step.edit {
                Edit::Results(_) => true,
                Edit::Published(p) => matches!(&**p, Publication::Results(_)),
                Edit::Bound(bound) => {
                    matches!(&bound.output, Output::Collection(_) | Output::Returned(_))
                        || matches!(&bound.detail, Detail::Results(_))
                }
                _ => false,
            }) && event.input.receives_container(&previous.output))
            && !state.reader.selected_input(&event.input, &previous.output)
            && !((table
                || matches!(
                    steps.last(),
                    Some(Step {
                        edit: Edit::Published(_) | Edit::Bound(_),
                        ..
                    })
                ))
                && event.input.shares_columns(&previous.output))
        {
            if !event.input.comparable() {
                return None;
            }
            let old = state.reader.get(&previous.output);
            let input = state.reader.get(&event.input);
            if !native::stable_equal(&old, &input) {
                // A scalar at a mapped input is visible to the input
                // node. The first ordinary edge normalizes it to {}.
                // The next record replaces this non-object frontier.
                if i != 0
                    || top
                    || !(node.flat
                        || matches!(node.kind, Kind::Switch | Kind::Decision | Kind::Table))
                    || !matches!(
                        old,
                        Variable::Bool(_)
                            | Variable::Number(_)
                            | Variable::String(_)
                            | Variable::Null
                    )
                    || !matches!(input, Variable::Object(ref o) if o.borrow().is_empty())
                {
                    return None;
                }
                empty_input = true;
            }
        }
        let edit = match node.kind {
            Kind::Switch => {
                let f = event.facts.first()?;
                if f.children.is_some()
                    || !event.output.inherits(&event.input)
                        && !(table && event.output.shares_columns(&event.input))
                {
                    return None;
                }
                Edit::Branches(f.hits.iter().map(|&id| id as u32).collect())
            }
            Kind::Expression if node.flat => {
                let f = event.facts.first()?;
                if event.facts.len() != 1 || f.children.is_some() || f.skipped || f.host.is_some() {
                    return None;
                }
                let values: SmallVec<[Variable; 2]> =
                    f.values.observed(&mut state.reader).collect();
                if node.pass
                    && top
                    && !*object.get_or_insert_with(|| state.reader.get(first_output).is_object())
                {
                    return None;
                }
                object = Some(true);
                let simple = (top || !node.pass)
                    && values.iter().all(|v| {
                        matches!(
                            v,
                            Variable::Bool(_) | Variable::String(_) | Variable::Number(_)
                        )
                    })
                    && (event
                        .output
                        .publishes(&event.input, &node.exprs, &values, node.pass)
                        || (table
                            || steps
                                .last()
                                .is_some_and(|step| matches!(&step.edit, Edit::Published(_))))
                            && node.pass
                            && node.order.len() == values.len()
                            && event.output.scalar_patch(&event.input, &values, |name| {
                                node.result_slot(name)
                            }));
                if simple {
                    Edit::Results(values.iter().map(Scalar::detach).collect::<Option<_>>()?)
                } else if !joined && (!top || !node.pass) {
                    Edit::Bound(Bound::expression(state, root, node, &event, &f, &values)?)
                } else {
                    return None;
                }
            }
            Kind::Decision | Kind::Table if node.kind == Kind::Decision || !top => {
                let (bound, is_object) = Bound::project(
                    state,
                    root,
                    next,
                    node,
                    &event,
                    request.map(|r| r.0),
                    caller.map(|c| c.input),
                )?;
                object = Some(is_object);
                Edit::Bound(bound)
            }
            Kind::Table | Kind::Expression => {
                if node.looped && request.is_some_and(|(_, mixed)| mixed.get(next) == Some(&true)) {
                    return None;
                }
                let publication = Publication::project(
                    &root.template,
                    node,
                    &event,
                    &previous,
                    &mut state.reader,
                    request.map(|(v, _)| v),
                )?;
                object = Some(
                    !node.looped && !node.multiple
                        || node.at.as_deref().is_some_and(|p| !p.is_empty()),
                );
                table |= node.kind == Kind::Table;
                Edit::Published(Box::new(publication))
            }
            Kind::Output
                if i + 1 == rest
                    && event
                        .facts
                        .iter()
                        .all(|f| f.host.is_none() && f.children.is_none()) =>
            {
                if let Some(caller) = caller {
                    exit = match steps.last().map(|step| &step.edit) {
                        Some(Edit::Results(_))
                            if caller.scalar_return
                                && event.output.ends_results(&previous.output) =>
                        {
                            Exit::Results(event.output.clone())
                        }
                        Some(Edit::Bound(bound))
                            if matches!(&bound.output, Output::Collection(_)) =>
                        {
                            Exit::Collection(event.output.clone())
                        }
                        _ => Exit::Unknown,
                    };
                }
                Edit::Output
            }
            _ => return None,
        };
        steps.push(Step {
            slot,
            ns: event.ns,
            empty_input,
            edit,
        });
        previous = event;
    }
    if order.is_some() {
        Census::domain("trace linked chain", rest + 1, 0);
    }
    Some(exit)
}

// If the first node also inherits the request, no handle, row reference
// or domain coordinate needs to survive the public response boundary.
pub(super) struct Series {
    pub template: Arc<Template>,
    pub slot: Slot,
    pub ns: u64,
    pub tail: Arc<[Step]>,
    pub entry: Option<Box<Output>>,
}

// The child already owns the detached results. Retain the immutable tail
// and its names, never another copy of the fields or the execution view.
pub(super) struct Returned {
    template: Arc<Template>,
    tail: Arc<[Step]>,
    dictionary: bool,
}

impl Returned {
    pub fn bind<'a>(
        series: &Series,
        call: &Event<'_, 'a>,
        terminal: &Sample<'a>,
        input: &Variable,
        request: Option<&Variable>,
        guarded: &mut usize,
    ) -> Option<Self> {
        let [.., result, end] = &*series.tail else {
            return None;
        };
        let Edit::Results(values) = &result.edit else {
            return None;
        };
        let node = series.template.node(result.slot)?;
        let width = values.len();
        if !matches!(end.edit, Edit::Output)
            || node.pass
            || !node.flat
            || width != node.exprs.len()
            || !call.output.returns_results(terminal)
        {
            return None;
        }
        let input_fields = input.as_object()?;
        let fields = input_fields.borrow();
        let members = native::Members::bind(&fields)?;
        if node
            .exprs
            .iter()
            .any(|(_, key)| key.starts_with('$') || members.contains(key))
        {
            return None;
        }
        // A different request may supply a shorter reference. A shallow
        // source with matching arity or dynamic contents needs the writer.
        if width >= super::rows::REFERENCE_FROM {
            let possible = |v: &Variable| match v {
                Variable::Object(fields) => fields.borrow().len() == width,
                Variable::Dynamic(_) => true,
                _ => false,
            };
            for source in [request?, input] {
                if possible(source)
                    || matches!(source, Variable::Object(o) if o.borrow().iter().any(|(_, v)| possible(v)))
                {
                    return None;
                }
            }
            *guarded += 1;
        }
        Census::domain("trace scalar returns shared", 1, 0);
        Some(Self {
            template: series.template.clone(),
            tail: series.tail.clone(),
            dictionary: crate::compiled::runtime::Reader::dictionary(width),
        })
    }

    // V1 orders results by name, but a shaped output retains declaration
    // order until the ending spills it into a dictionary.
    fn fields(&self) -> impl Iterator<Item = (&str, &Scalar)> {
        let result = &self.tail[self.tail.len() - 2];
        let Edit::Results(values) = &result.edit else {
            unreachable!()
        };
        let node: &NodeT = self.template.node(result.slot).expect("bound result");
        (0..values.len()).map(move |at| {
            let i = if self.dictionary {
                node.order[at].ordinal
            } else {
                at
            };
            (node.exprs[i].1.as_ref(), &values[i])
        })
    }

    pub fn write(&self, out: &mut String) {
        out.push('{');
        for (i, (key, value)) in self.fields().enumerate() {
            if i != 0 {
                out.push(',');
            }
            value::write_str(key, out);
            out.push(':');
            value.write(out);
        }
        out.push('}');
    }

    pub fn path_value(&self) -> Val {
        let fields = self.fields();
        let mut record = Obj::with_capacity(fields.size_hint().0);
        for (key, value) in fields {
            record.set(key, value.path_value());
        }
        Val::obj(record)
    }
}

impl Series {
    // Only instrumentation visits the complete subtree before encoding.
    pub fn children(&self) -> usize {
        self.tail
            .iter()
            .map(|step| {
                if let Edit::Bound(bound) = &step.edit {
                    if let super::bound::Detail::Decision { calls, .. } = &bound.detail {
                        return calls.len() + calls.iter().map(Self::children).sum::<usize>();
                    }
                }
                0
            })
            .sum()
    }

    pub fn bind(level: &Level, request: &Variable) -> Option<Self> {
        let tail = level.inherited.as_ref()?;
        let first = level.records.first()?;
        native::stable_equal(&first.output, request).then(|| Self {
            template: level.template.clone(),
            slot: first.slot,
            ns: first.ns,
            tail: tail.clone(),
            entry: None,
        })
    }

    pub fn bind_child(level: &Level, request: &Variable, capture: &mut Capture) -> Option<Self> {
        let tail = level.inherited.as_ref()?;
        let first = level.records.first()?;
        Self::child(
            &level.template,
            first.slot,
            first.ns,
            tail.clone(),
            &first.output,
            request,
            capture,
        )
    }

    pub fn child(
        template: &Arc<Template>,
        slot: Slot,
        ns: u64,
        tail: Arc<[Step]>,
        input: &Variable,
        request: &Variable,
        capture: &mut Capture,
    ) -> Option<Self> {
        // A selector may have no wire pointer into the caller. Normalized
        // or protected inputs can differ even at a named scope. Price the
        // override against this invocation's request, never a previous one.
        let entry = if native::checked_equal(input, request)? {
            None
        } else {
            let output =
                super::rows::RowWriter::new(template).project_entry(capture, request, input)?;
            Census::domain("trace child input overrides", 1, 0);
            Some(Box::new(output))
        };
        Some(Self {
            template: template.clone(),
            slot,
            ns,
            tail,
            entry,
        })
    }
}

// A span identifies the exact field written by the winning encoder. Leave
// branch ids, merge tags, extra events, scopes, and non-hoisted timings in
// the immutable parts. Their bytes participate in equality, independently
// of any hash, so a changed shape cannot inherit a stale field or tag.
pub(super) struct Span {
    pub node: usize,
    pub bytes: std::ops::Range<usize>,
    pub field: Field,
}

pub(super) enum Field {
    Results,
    Output(Chosen),
    Children(Box<Group>),
}

// A hoisted group has no in-place timings. Keep the positions of its
// representative paths before the writer splices duplicates back into
// iteration order. No subtree is copied into the enclosing template key.
pub(super) struct Group {
    pub looped: bool,
    pub ids: Vec<u32>,
    pub texts: Vec<std::ops::Range<usize>>,
    pub spans: Vec<Span>,
    pub ends: Vec<usize>,
}

impl Field {
    fn name(&self) -> &'static str {
        match self {
            Self::Results => "results",
            Self::Output(_) => "output",
            Self::Children(group) if group.looped => "loop",
            Self::Children(_) => "sub",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Call(&'a Series),
    Level(&'a Level),
}

impl<'a> Source<'a> {
    fn child(self, node: usize, item: usize, count: usize) -> Option<Self> {
        let steps = match self {
            Self::Call(call) => &call.tail,
            Self::Level(level) => {
                if let Some(record) = level.records.get(node) {
                    let fact = match &record.fact {
                        Fact::Items(facts) if facts.len() == count => facts.get(item)?,
                        one if count == 1 => one,
                        _ => return None,
                    };
                    let Fact::Sub { level, .. } = fact else {
                        return None;
                    };
                    return Some(Self::Level(level));
                }
                level.inherited.as_ref()?
            }
        };
        let Edit::Bound(bound) = &steps.get(node.checked_sub(1)?)?.edit else {
            return None;
        };
        let Detail::Decision { calls, .. } = &bound.detail else {
            return None;
        };
        (calls.len() == count).then(|| Self::Call(&calls[item]))
    }

    fn payload(self, span: &Span) -> Option<Val> {
        let (template, steps) = match self {
            Self::Call(call) => {
                if span.node == 0 {
                    let Field::Output(chosen) = &span.field else {
                        return None;
                    };
                    return call.entry.as_ref()?.path_value(*chosen);
                }
                (&call.template, &call.tail)
            }
            Self::Level(level) => {
                if let Some(record) = level.records.get(span.node) {
                    let Fact::Results(values) = &record.fact else {
                        return None;
                    };
                    let node = level.template.node(record.slot)?;
                    let mut results = Obj::with_capacity(node.order.len());
                    for key in &node.order {
                        let (name, cell) = values.get(key.ordinal)?;
                        let v = match cell {
                            Variable::Null => Val::Null,
                            Variable::Bool(v) => Val::Bool(*v),
                            Variable::Number(v) => Val::Num(v.normalize()),
                            Variable::String(v) => Val::str(v.as_str()),
                            _ => return None,
                        };
                        results.set(name, v);
                    }
                    return Some(Val::obj(results));
                }
                (&level.template, level.inherited.as_ref()?)
            }
        };
        let step = steps.get(span.node.checked_sub(1)?)?;
        if let Field::Output(chosen) = &span.field {
            let Edit::Bound(bound) = &step.edit else {
                return None;
            };
            return bound.output.path_value(*chosen);
        }
        let node = template.node(step.slot)?;
        let mut results = Obj::with_capacity(node.order.len());
        for key in &node.order {
            let i = key.ordinal;
            let value = match &step.edit {
                Edit::Results(values) => values.get(i)?.path_value(),
                Edit::Bound(bound) => {
                    let Detail::Results(values) = &bound.detail else {
                        return None;
                    };
                    values.get(i)?.path_value()
                }
                _ => return None,
            };
            results.set(&node.exprs[i].1, value);
        }
        Some(Val::obj(results))
    }
}

type Shape<'a> = SmallVec<[(&'a str, usize, &'static str); 3]>;

#[derive(Default)]
pub(super) struct Paths<'a> {
    shapes: FastMap<Shape<'a>, Val>,
}

impl<'a> Paths<'a> {
    fn parse(text: &str) -> Option<Val> {
        Census::domain("trace item paths parsed", 1, 0);
        value::parse(text).ok()
    }

    pub fn read(
        &mut self,
        source: Source<'_>,
        start: usize,
        text: &'a str,
        spans: &[Span],
    ) -> Option<Val> {
        if text.contains("\"$runs\"") || text.contains("\"$pick\"") {
            return super::core::unpack(&Self::parse(text)?).ok();
        }
        let mut shape = Shape::new();
        let mut at = 0;
        for span in spans {
            let end = span.bytes.start.checked_sub(start)?;
            shape.push((text.get(at..end)?, span.node, span.field.name()));
            at = span.bytes.end.checked_sub(start)?;
        }
        shape.push((text.get(at..)?, 0, ""));
        let Some(Val::Obj(root)) = self.shapes.get(&shape) else {
            Census::domain("trace path templates", 1, 0);
            let representative = Self::parse(text)?;
            self.shapes.insert(shape, representative.clone());
            return Some(representative);
        };
        let mut root = root.as_ref().clone();
        let mut nodes = root.get("nodes")?.as_arr()?.clone();
        for span in spans {
            let Val::Obj(saved) = nodes.get_mut(span.node)? else {
                return None;
            };
            let node = std::rc::Rc::make_mut(saved);
            let payload = match &span.field {
                Field::Children(group) => {
                    let range = span.bytes.start - start..span.bytes.end - start;
                    self.group(source, span.node, group, text.get(range)?)
                }
                _ => source.payload(span),
            };
            let Some(value) = payload else {
                return Self::parse(text);
            };
            node.set(span.field.name(), value);
        }
        root.set("nodes", Val::arr(nodes));
        Census::domain("trace path templates reused", 1, 0);
        Some(Val::obj(root))
    }

    fn group(
        &mut self,
        source: Source<'_>,
        node: usize,
        group: &Group,
        text: &'a str,
    ) -> Option<Val> {
        let mut object = Obj::with_capacity(2);
        let count = group.ids.len();
        let uniform = group.texts.len() == 1;
        let prefix = if uniform {
            "{\"path\":"
        } else {
            "{\"iterationPaths\":["
        };
        let mut text = text.strip_prefix(prefix)?;
        let mut paths = Vec::with_capacity(group.texts.len());
        for (i, &id) in group.ids.iter().enumerate() {
            let id = id as usize;
            let range = group.texts.get(id)?;
            let child = text.get(..range.len())?;
            if id == paths.len() {
                let first = if id == 0 { 0 } else { group.ends[id - 1] };
                let fields = group.spans.get(first..group.ends[id])?;
                paths.push(self.read(source.child(node, i, count)?, range.start, child, fields)?);
            }
            if uniform {
                object.set("path", paths.pop()?);
                if group.looped {
                    object.set("iterations", Val::int(count as i64));
                }
                return Some(Val::obj(object));
            }
            if i + 1 < count {
                text = text.get(range.len()..)?.strip_prefix(',')?;
            }
        }
        let values = group
            .ids
            .iter()
            .map(|&id| paths[id as usize].clone())
            .collect();
        object.set("iterationPaths", Val::arr(values));
        Some(Val::obj(object))
    }
}
