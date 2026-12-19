//! A single live predecessor is also the decoder's sole outstanding
//! result. Keep its committed scalar writes and switch choices, instead
//! of constructing and comparing every successive record. This applies
//! to the executed path, including joins with only one selected arm.
use super::batch;
use super::collect::{Level, Slot, Template};
use super::native::{self, Kind};
use crate::compiled::census::Census;
use crate::compiled::graph::link::Sites;
use crate::compiled::runtime::{Event, Reader};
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
    Output,
}

pub(super) struct Step {
    pub slot: Slot,
    pub ns: u64,
    pub edit: Edit,
}

pub(super) fn project(
    root: &Sites,
    events: &[Event<'_>],
    reader: &mut Reader,
    top: bool,
) -> Option<Arc<[Step]>> {
    let (first, rest) = events.split_first()?;
    let mut previous = first;
    let mut index = first.site.0 - root.start.0;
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
    // Reject a table, call or mapped operation before allocating scratch
    // for an inherited path. A general parent may still have eligible children.
    let next = root
        .template
        .node((rest[0].site.0 - root.start.0) as Slot)?;
    if !(next.kind == Kind::Switch || next.flat && (top || !next.pass)) {
        return None;
    }
    let mut seen: SmallVec<[Option<&Event<'_>>; 8]> = SmallVec::from_elem(None, root.parents.len());
    seen[index] = Some(first);
    let mut steps = Vec::with_capacity(rest.len());
    let mut object = None;
    for (i, event) in rest.iter().enumerate() {
        let next = event.site.0 - root.start.0;
        let slot = next as Slot;
        let node = root.template.node(slot)?;
        if event.failed
            || node.looped
            || batch::parents(root, next, &seen).as_slice() != [index as Slot]
        {
            return None;
        }
        let edit = match node.kind {
            Kind::Switch => {
                let f = event.facts.first()?;
                if !f.children.is_empty() || !event.output.inherits(&event.input) {
                    return None;
                }
                Edit::Branches(f.hits.iter().map(|&id| id as u32).collect())
            }
            Kind::Expression if node.flat && (top || !node.pass) => {
                let f = event.facts.first()?;
                if !f.children.is_empty() || f.skipped {
                    return None;
                }
                let values: SmallVec<[Variable; 2]> = f.values.iter().collect();
                let cells: SmallVec<[Scalar; 2]> =
                    values.iter().map(Scalar::detach).collect::<Option<_>>()?;
                if node.pass
                    && !*object.get_or_insert_with(|| reader.get(&first.output).is_object())
                {
                    return None;
                }
                if !event
                    .output
                    .publishes(&event.input, &node.exprs, &values, node.pass)
                {
                    return None;
                }
                object = Some(true);
                Edit::Results(cells)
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
        if !event.input.inherits(&previous.output)
            && !native::stable_equal(&reader.get(&previous.output), &reader.get(&event.input))
        {
            return None;
        }
        steps.push(Step {
            slot,
            ns: event.ns,
            edit,
        });
        seen[next] = Some(event);
        previous = event;
        index = next;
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
}

impl Series {
    pub fn bind(level: &Level, request: &Variable) -> Option<Self> {
        let tail = level.inherited.as_ref()?;
        let first = level.records.first()?;
        native::stable_equal(&first.output, request).then(|| Self {
            template: level.template.clone(),
            slot: first.slot,
            ns: first.ns,
            tail: tail.clone(),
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
        let Some(series) = call.filter(|s| s.tail.len() + 1 == timings) else {
            return parse(text).ok();
        };
        let template = *self.template.get_or_insert(&series.template);
        if !std::ptr::eq(template, series.template.as_ref()) {
            return parse(text).ok();
        }
        let mut sites = SmallVec::<[usize; 12]>::new();
        sites.push(series.slot as usize);
        for step in series.tail.iter() {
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
