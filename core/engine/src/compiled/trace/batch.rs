//! Decode physical observations using graph source metadata. Child events
//! remain shared across callers and need no execution to render a trace.
use super::collect::{Fact, Level, NodeT, Record, Slot};
use super::native::Kind;
use crate::compiled::graph::link::{Bundle, Sites};
use crate::compiled::runtime::{Event, Facts, Reader};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

pub(super) struct Recorded<'a> {
    sites: Arc<[Sites]>,
    pub rows: Vec<Vec<Event<'a>>>,
    logs: Vec<Option<Variable>>,
}

impl<'a> Recorded<'a> {
    pub fn new(
        bundle: &Bundle<'_>,
        rows: Vec<Vec<Event<'a>>>,
        logs: Vec<Option<Variable>>,
    ) -> Self {
        let sites = bundle.trace_sites();
        Self { sites, rows, logs }
    }

    pub fn level(&self, row: usize) -> Level {
        self.project(row, false, None)
    }

    pub fn project(&self, row: usize, compact: bool, root: Option<(&Variable, &[bool])>) -> Level {
        let mut state = Projection {
            sites: &self.sites,
            host: self.logs[row].as_ref(),
            reader: Reader::for_calls(compact && self.sites.len() > 1),
            capture: Default::default(),
            children: Default::default(),
        };
        recorded(&mut state, &self.sites[0], &self.rows[row], compact, root)
    }
}

pub(super) fn parents<'a>(
    root: &Sites,
    index: usize,
    previous: &[Option<&Event<'a>>],
) -> smallvec::SmallVec<[Slot; 4]> {
    root.parents[index]
        .iter()
        .filter_map(|edge| {
            let parent = edge.slot.0 - 1;
            let source = previous[parent]?;
            if let Some(arm) = edge.arm {
                if !source.facts.first()?.hits.contains(&arm) {
                    return None;
                }
            }
            Some(parent as Slot)
        })
        .collect()
}

// One projection per physical child event slice for this request. A
// rejected enclosing chain consumes the already projected children when
// it switches to explicit records, including on memoized sibling sites.
pub(super) struct Projection<'s, 'a> {
    sites: &'s [Sites],
    host: Option<&'s Variable>,
    pub reader: Reader,
    pub capture: super::bound::Capture,
    children: ahash::HashMap<*const Event<'a>, Rc<Level>>,
}

impl<'a> Projection<'_, 'a> {
    pub fn child(
        &mut self,
        root: &Sites,
        index: usize,
        events: &[Event<'a>],
        compact: bool,
    ) -> Rc<Level> {
        let key = events.as_ptr();
        if let Some(level) = self.children.get(&key) {
            crate::compiled::census::Census::domain("trace child projections reused", 1, 0);
            return level.clone();
        }
        let owner = root.children[index].expect("executed linked child");
        let sites = self.sites;
        let child = &sites[owner.0];
        debug_assert!(
            events[0].site >= child.start && events[0].site.0 - child.start.0 < child.parents.len()
        );
        let level = Rc::new(recorded(self, child, events, compact, None));
        self.children.insert(key, level.clone());
        level
    }
}

fn recorded<'a>(
    state: &mut Projection<'_, 'a>,
    root: &Sites,
    events: &[Event<'a>],
    compact: bool,
    request: Option<(&Variable, &[bool])>,
) -> Level {
    let inherited = if compact {
        super::chain::project(root, events, state, request)
    } else {
        None
    };
    if inherited.is_some() {
        let first = &events[0];
        return Level {
            template: root.template.clone(),
            records: vec![Record {
                slot: (first.site.0 - root.start.0) as Slot,
                parents: Default::default(),
                fact: Fact::None,
                input: Variable::Null,
                output: state.reader.get(&first.output),
                ns: first.ns,
            }],
            inherited,
        };
    }
    if compact {
        crate::compiled::census::Census::domain(
            "trace explicit transitions",
            events.len(),
            size_of::<Record>(),
        );
    }
    let mut level = Level {
        template: root.template.clone(),
        records: Vec::with_capacity(events.len()),
        inherited,
    };
    let mut previous: Vec<Option<&Event<'a>>> = vec![None; root.parents.len()];
    for event in events {
        let index = event.site.0 - root.start.0;
        let slot = index as Slot;
        let template = root.template.node(slot).expect("recorded graph site");
        let kind = template.kind;
        let parents = parents(root, index, &previous);
        let failed_host = state.host;
        let mut observe = |f: &Facts<'a>| {
            if f.children.is_empty() {
                return fact(template, f);
            }
            Fact::Sub {
                level: state.child(root, index, &f.children, compact && !event.failed),
                reused: f.reused,
            }
        };
        let fact = if event.failed {
            match kind {
                Kind::Function | Kind::Custom => {
                    failed_host.cloned().map(Fact::Data).unwrap_or_default()
                }
                Kind::Decision => event
                    .facts
                    .iter()
                    .find(|f| f.children.last().is_some_and(|e| e.failed))
                    .map(observe)
                    .unwrap_or_default(),
                _ => Fact::None,
            }
        } else if template.looped {
            Fact::Items(event.facts.iter().map(observe).collect())
        } else {
            event.facts.first().map(&mut observe).unwrap_or_default()
        };
        level.records.push(Record {
            slot,
            parents,
            fact,
            ns: event.ns,
            input: if kind == Kind::Input {
                Variable::Null
            } else {
                state.reader.get(&event.input)
            },
            output: if kind == Kind::Output || event.failed {
                Variable::Null
            } else {
                state.reader.get(&event.output)
            },
        });
        previous[index] = Some(event);
    }
    level
}

// V1 uses the general row encoding when a batch mixes lists of records
// with scalar items. In particular, a null field may be a short deletion
// from input + items + results. Classify the frozen inputs only once.
pub(super) fn mixed_loops(traces: &Recorded<'_>) -> Vec<bool> {
    if traces.rows.len() <= 1 {
        return Vec::new();
    }
    let template = &traces.sites[0].template;
    if !template.mixed_candidates {
        return Vec::new();
    }
    let mut shapes = vec![0u8; template.nodes.len()];
    for record in traces.rows.iter().flatten() {
        let slot = record.site.0 - traces.sites[0].start.0;
        if !template.node(slot as Slot).is_some_and(NodeT::check_mixed) {
            continue;
        }
        if shapes[slot] == 3 {
            continue;
        }
        if !record.facts.is_empty() {
            shapes[slot] |= if record.facts.iter().all(|item| item.record_item) {
                1
            } else {
                2
            };
        }
    }
    shapes.into_iter().map(|shape| shape == 3).collect()
}

fn fact(node: &NodeT, facts: &Facts<'_>) -> Fact {
    let hits = || facts.hits.iter().map(|&index| index as u32).collect();
    match node.kind {
        Kind::Switch => Fact::Branches(hits()),
        Kind::Expression => Fact::Results(
            node.exprs
                .iter()
                .map(|(_, key)| key.clone())
                .zip(facts.values.iter())
                .collect(),
        ),
        Kind::Table => {
            if node.multiple {
                Fact::Hits(hits())
            } else {
                facts
                    .hits
                    .first()
                    .map(|&rule| Fact::Hit(rule as u32))
                    .unwrap_or_default()
            }
        }
        _ => facts
            .host
            .as_ref()
            .filter(|v| !matches!(v, Variable::Null))
            .cloned()
            .map(Fact::Data)
            .unwrap_or_default(),
    }
}

#[test]
fn observation_is_lazy() {
    use crate::compiled::runtime::{
        Body, Data, Id, Observation, Op, Options, Program, Site, Slot as FrameSlot, Step,
    };

    let mut step = Step::new(FrameSlot::INPUT, FrameSlot(1), Op::Copy);
    step.observation = Observation::Transition(Site(0));
    let program = Program::link(vec![Body {
        steps: vec![step],
        result: FrameSlot(1),
    }]);
    let run = |trace| {
        program.run_sync(
            Id::ROOT,
            Data::empty(1),
            &Default::default(),
            Options {
                trace,
                ..Default::default()
            },
        )
    };
    assert!(run(false).events.is_empty());
    let observed = run(true);
    assert_eq!(observed.events[0].len(), 1);
    assert_eq!(observed.events[0][0].site, Site(0));
}
