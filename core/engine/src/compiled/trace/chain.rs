//! A single live predecessor is also the decoder's sole outstanding
//! result. Keep its committed scalar writes and switch choices, instead
//! of constructing and comparing every successive record. This applies
//! to the executed path, including joins with only one selected arm.
use super::batch;
use super::bound::{Bound, Capture, Output};
use super::collect::{Level, Slot, Template};
use super::native::{self, Kind};
use super::publication::Publication;
use crate::compiled::census::Census;
use crate::compiled::graph::link::Sites;
use crate::compiled::runtime::Event;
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

pub(super) fn project<'a>(
    root: &Sites,
    events: &[Event<'a>],
    state: &mut batch::Projection<'_, 'a>,
    request: Option<(&Variable, &[bool])>,
) -> Option<Arc<[Step]>> {
    let (first, rest) = events.split_first()?;
    let mut previous = first;
    let index = first.site.0 - root.start.0;
    if first.failed
        || rest.len() < 2
        || root.template.node(index as Slot)?.kind != Kind::Input
        || first
            .facts
            .iter()
            .any(|f| f.host.is_some() || !f.children.is_empty())
    {
        return None;
    }
    let top = request.is_some();
    // A general parent may still have eligible children.
    let next = root
        .template
        .node((rest[0].site.0 - root.start.0) as Slot)?;
    if !(matches!(next.kind, Kind::Switch | Kind::Table | Kind::Decision) || next.independent) {
        return None;
    }
    let mut seen: SmallVec<[Option<&Event<'_>>; 8]> = SmallVec::from_elem(None, root.parents.len());
    seen[index] = Some(first);
    if batch::parents(root, rest[0].site.0 - root.start.0, &seen).as_slice() != [index as Slot] {
        return None;
    }
    let mut steps = Vec::with_capacity(rest.len());
    let mut object = None;
    for (i, event) in rest.iter().enumerate() {
        let next = event.site.0 - root.start.0;
        let slot = next as Slot;
        let node = root.template.node(slot)?;
        if event.failed {
            return None;
        }
        // Check the next edge before detaching a potentially large
        // output. A sibling of this call keeps the frontier explicit.
        seen[next] = Some(event);
        if let Some(after) = rest.get(i + 1) {
            let child = after.site.0 - root.start.0;
            if batch::parents(root, child, &seen).as_slice() != [slot] {
                return None;
            }
        }
        let mut empty_input = false;
        if !event.input.inherits(&previous.output)
            && !(matches!(
                steps.last(),
                Some(Step {
                    edit: Edit::Published(_) | Edit::Bound(_),
                    ..
                })
            ) && event.input.shares_columns(&previous.output))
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
                    || node.kind != Kind::Expression
                    || !node.flat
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
                if !f.children.is_empty() || !event.output.inherits(&event.input) {
                    return None;
                }
                Edit::Branches(f.hits.iter().map(|&id| id as u32).collect())
            }
            Kind::Expression if node.flat => {
                let f = event.facts.first()?;
                if event.facts.len() != 1 || !f.children.is_empty() || f.skipped || f.host.is_some()
                {
                    return None;
                }
                let values: SmallVec<[Variable; 2]> = f.values.iter().collect();
                if node.pass
                    && top
                    && !*object.get_or_insert_with(|| state.reader.get(&first.output).is_object())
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
                    && event
                        .output
                        .publishes(&event.input, &node.exprs, &values, node.pass);
                if simple {
                    Edit::Results(values.iter().map(Scalar::detach).collect::<Option<_>>()?)
                } else if !top || !node.pass {
                    Edit::Bound(Bound::expression(state, root, node, event, &values)?)
                } else {
                    return None;
                }
            }
            Kind::Decision | Kind::Table if node.kind == Kind::Decision || !top => {
                let (bound, is_object) =
                    Bound::project(state, root, next, node, event, request.map(|r| r.0))?;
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
                    event,
                    previous,
                    &mut state.reader,
                    request.map(|(v, _)| v),
                )?;
                object = Some(
                    !node.looped && !node.multiple
                        || node.at.as_deref().is_some_and(|p| !p.is_empty()),
                );
                Edit::Published(Box::new(publication))
            }
            Kind::Output
                if i + 1 == rest.len()
                    && event
                        .facts
                        .iter()
                        .all(|f| f.host.is_none() && f.children.is_empty()) =>
            {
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
    Census::domain(
        "trace inherited transitions",
        steps.len(),
        size_of::<Step>(),
    );
    Some(steps.into())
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
        if let Some(series) = Self::bind(level, request) {
            return Some(series);
        }
        // An expression selector has no wire pointer into the caller.
        // V1 uses null as the request and records the actual input value.
        if !matches!(request, Variable::Null) {
            return None;
        }
        let tail = level.inherited.as_ref()?;
        let first = level.records.first()?;
        let entry = super::rows::RowWriter::new(&level.template).project_output(
            capture,
            request,
            &first.output,
            None,
        )?;
        Census::domain("trace child input overrides", 1, 0);
        Some(Self {
            template: level.template.clone(),
            slot: first.slot,
            ns: first.ns,
            tail: tail.clone(),
            entry: Some(Box::new(entry)),
        })
    }
}

// The path packer needs an ordered JSON tree to compare numeric runs.
// Parse one representative of each executed path. With all timings
// hoisted, only scalar results can vary between calls on that path.
#[derive(Default)]
pub(super) struct Paths<'a> {
    shapes: super::value::FastMap<SmallVec<[usize; 12]>, super::value::Val>,
    template: Option<&'a Template>,
}

impl<'a> Paths<'a> {
    pub fn read(
        &mut self,
        call: Option<&'a Series>,
        timings: usize,
        text: &str,
    ) -> Option<super::value::Val> {
        use super::value::{parse, Val};
        if text.contains("\"$runs\"") || text.contains("\"$pick\"") {
            return super::core::unpack(&parse(text).ok()?).ok();
        }
        let Some(series) = call.filter(|s| s.entry.is_none() && s.tail.len() + 1 == timings) else {
            return parse(text).ok();
        };
        let template = *self.template.get_or_insert(&series.template);
        if !std::ptr::eq(template, series.template.as_ref()) {
            return parse(text).ok();
        }
        let mut sites = SmallVec::<[usize; 12]>::new();
        sites.push(series.slot as usize);
        for step in series.tail.iter() {
            // Unlike scalar edits, columns and table rows can change the
            // shape of a path without changing the executed sites.
            if step.empty_input || matches!(step.edit, Edit::Published(_) | Edit::Bound(_)) {
                return parse(text).ok();
            }
            sites.push(step.slot as usize);
            if let Edit::Branches(arms) = &step.edit {
                sites.push(arms.len());
                sites.extend(arms.iter().map(|&i| i as usize));
            }
        }
        let Some(Val::Obj(root)) = self.shapes.get(&sites) else {
            Census::domain("trace path templates", 1, 0);
            let shape = parse(text).ok()?;
            self.shapes.insert(sites, shape.clone());
            return Some(shape);
        };
        let mut root = root.as_ref().clone();
        let mut nodes = root.get("nodes")?.as_arr()?.clone();
        for (step, saved) in series.tail.iter().zip(nodes.iter_mut().skip(1)) {
            let Edit::Results(values) = &step.edit else {
                continue;
            };
            let Val::Obj(saved) = saved else { return None };
            let node = std::rc::Rc::make_mut(saved);
            let Some(Val::Obj(before)) = node.get("results") else {
                return None;
            };
            let mut results = before.as_ref().clone();
            for ((_, key), value) in template.node(step.slot)?.exprs.iter().zip(values) {
                results.set(
                    key,
                    match value {
                        Scalar::Bool(v) => Val::Bool(*v),
                        Scalar::Number(v) => Val::Num(v.normalize()),
                        Scalar::String(v) => Val::str(v),
                    },
                );
            }
            node.set("results", Val::obj(results));
        }
        root.set("nodes", Val::arr(nodes));
        Census::domain("trace path templates reused", 1, 0);
        Some(Val::obj(root))
    }
}
