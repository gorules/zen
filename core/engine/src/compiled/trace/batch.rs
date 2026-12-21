//! Decode physical observations using graph source metadata. Child events
//! remain shared across callers and need no execution to render a trace.
use super::chain::{self, Caller, Exit, Series, Tail};
use super::collect::{Fact, Level, NodeT, Record, Slot};
use super::native::Kind;
use super::reuse::Reuse;
use crate::compiled::census::Census;
use crate::compiled::graph::link::{Bundle, Sites};
use crate::compiled::runtime::{EventRow, Events, FactView, Reader, Requests, Sample, Site};
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

pub(in crate::compiled) enum Admission {
    Try,
    Explicit,
    Mapped(SmallVec<[(usize, Site); 1]>),
}

impl Admission {
    // A direct call needs an inherited child series. A mapped one needs
    // it only if the actual row contains an item. Propagate unconditional
    // barriers once, including through shared children and recursive links.
    pub(in crate::compiled) fn bind(sites: &mut [Sites]) {
        let mut blocked = Vec::new();
        for (id, owner) in sites.iter_mut().enumerate() {
            if let Some(order) = &owner.linear {
                for site in order.iter() {
                    let index = site.0 - owner.start.0;
                    let Some(node) = owner.template.node(index as Slot) else {
                        break;
                    };
                    match node.kind {
                        // Keep the opportunity to retain a table prefix.
                        Kind::Table if id == 0 => break,
                        Kind::Expression if !node.flat && !node.column_expression(id == 0) => {
                            owner.admission = Self::Explicit;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            if matches!(owner.admission, Self::Explicit) {
                blocked.push(id);
            }
        }
        if blocked.is_empty() || sites.len() == 1 {
            return;
        }
        let mut callers = vec![SmallVec::<[_; 1]>::new(); sites.len()];
        for (id, owner) in sites.iter().enumerate() {
            let Some(order) = &owner.linear else { continue };
            for (position, &site) in order.iter().enumerate() {
                let index = site.0 - owner.start.0;
                let Some(node) = owner.template.node(index as Slot) else {
                    break;
                };
                if id == 0 && node.kind == Kind::Table {
                    break;
                }
                if node.kind == Kind::Decision {
                    if let Some(Some(child)) = owner.children.get(index) {
                        callers[child.0].push((id, position, site, node.looped));
                    }
                }
            }
        }
        while let Some(child) = blocked.pop() {
            for &(id, position, site, mapped) in &callers[child] {
                let route = &mut sites[id].admission;
                if matches!(route, Self::Explicit) {
                    continue;
                }
                if mapped {
                    if let Self::Mapped(probes) = route {
                        probes.push((position, site));
                    } else {
                        *route = Self::Mapped(SmallVec::from_buf([(position, site)]));
                    }
                } else {
                    *route = Self::Explicit;
                    blocked.push(id);
                }
            }
        }
        // The worklist visits children in dependency order. Probe in
        // execution order even when different children supplied the sites.
        for owner in sites {
            if let Self::Mapped(probes) = &mut owner.admission {
                probes.sort_unstable_by_key(|&(position, _)| position);
            }
        }
    }

    pub(super) fn explicit(&self, events: EventRow<'_, '_>) -> bool {
        match self {
            Self::Try => false,
            Self::Explicit => true,
            Self::Mapped(probes) => probes
                .iter()
                .any(|&(position, site)| events.has_mapped_items(position, site)),
        }
    }
}

pub(super) struct Recorded<'a> {
    sites: Arc<[Sites]>,
    pub rows: Events<'a>,
    logs: Vec<Option<Variable>>,
    opening: std::cell::OnceCell<bool>,
    reuse: std::cell::OnceCell<Box<Reuse>>,
}

#[derive(Clone, Copy)]
pub(super) struct Request<'r, 'a> {
    pub source: &'r Requests<'a>,
    pub row: usize,
    pub value: &'r std::cell::OnceCell<Variable>,
    pub mixed: &'r [bool],
}

impl<'r, 'a> Request<'r, 'a> {
    pub fn get(self) -> &'r Variable {
        self.value
            .get_or_init(|| self.source.materialize_row(self.row))
    }

    pub fn owns(self, sample: &Sample<'a>) -> bool {
        self.source.owns(self.row, sample)
    }
}

pub(super) enum Projected {
    Shared(Series),
    Records(Level),
}

impl<'a> Recorded<'a> {
    pub fn new(bundle: &Bundle<'_>, rows: Events<'a>, logs: Vec<Option<Variable>>) -> Self {
        let sites = bundle.trace_sites();
        Self {
            sites,
            rows,
            logs,
            opening: Default::default(),
            reuse: Default::default(),
        }
    }

    pub(super) fn reuse(&self) -> Option<&Reuse> {
        (self.rows.len() >= 8).then(|| self.reuse.get_or_init(Default::default).as_ref())
    }

    pub(super) fn template(&self) -> &super::collect::Template {
        &self.sites[0].template
    }

    pub fn level(&self, row: usize) -> Level {
        explicit(
            &mut self.state(row, false),
            &self.sites[0],
            self.rows.row(row),
            false,
        )
    }

    fn state(&self, row: usize, compact: bool) -> Projection<'_, 'a> {
        Projection {
            sites: &self.sites,
            reuse: if compact { self.reuse() } else { None },
            host: self.logs[row].as_ref(),
            // Pass-through maps retain the same frozen inputs and join
            // coordinates as child calls, including on the explicit fallback.
            reader: Reader::for_calls(
                compact && (self.sites.len() > 1 || self.sites[0].template.mixed_candidates),
            ),
            capture: Default::default(),
            children: Default::default(),
            prefix: None,
            guarded: 0,
        }
    }

    // The first body on a linear chain has no prefix to retain. Check
    // the immutable request layout once, before opening any events.
    // This never replaces mapped admission or the actual commit proof.
    fn admits_opening(&self, input: &Requests<'a>) -> bool {
        *self.opening.get_or_init(|| {
            let root = &self.sites[0];
            let first = root.linear.as_ref().and_then(|order| order.get(1));
            let node = first.and_then(|site| root.template.node((site.0 - root.start.0) as Slot));
            let Some(node) = node.filter(|n| n.wrapped_patch()) else {
                return true;
            };
            Census::domain("trace wrapped entries checked", 1, 0);
            let path = node.at.as_deref().unwrap_or_default();
            path.iter().all(|s| zen_types::path::DotPath::plain(s))
                && path.first().is_some_and(|head| {
                    head.as_ref() != "$nodes" && input.scalar_layout() && input.fresh_member(head)
                })
        })
    }

    pub fn project(&self, root: Request<'_, 'a>, compact: bool) -> Projected {
        let mut state = self.state(root.row, compact);
        let sites = &self.sites[0];
        let events = self.rows.row(root.row);
        if compact && self.admits_opening(root.source) {
            if let Some((tail, _)) = chain::project(sites, events, &mut state, Some(root), None) {
                // Only an exact occurrence can skip both materializations.
                // Keep separate identities for the general V1 edit pricer.
                let shared = root.owns(&tail.input);
                if shared || root.source.scalar_record(root.row, &tail.input) {
                    if shared {
                        Census::domain("trace request rows reused", 1, 0);
                    } else {
                        Census::domain("trace scalar request rows reused", 1, 0);
                    }
                    return Projected::Shared(tail.shared(&sites.template));
                }
                return Projected::Records(inherited(sites, tail.read(&mut state.reader)));
            }
        }
        Projected::Records(explicit(&mut state, sites, events, compact))
    }
}

pub(super) fn parents(
    root: &Sites,
    index: usize,
    previous: &[Option<&[usize]>],
) -> smallvec::SmallVec<[Slot; 4]> {
    root.parents[index]
        .iter()
        .filter_map(|edge| {
            let parent = edge.slot.0 - 1;
            let source = previous[parent]?;
            if let Some(arm) = edge.arm {
                if !source.contains(&arm) {
                    return None;
                }
            }
            Some(parent as Slot)
        })
        .collect()
}

// One projection per physical child row for this request. A
// rejected enclosing chain consumes the already projected children when
// it switches to explicit records, including on memoized sibling sites.
pub(super) struct Projection<'s, 'a> {
    sites: &'s [Sites],
    pub reuse: Option<&'s Reuse>,
    host: Option<&'s Variable>,
    pub reader: Reader,
    pub prefix: Option<Arc<Series>>,
    pub guarded: usize,
    pub capture: super::bound::Capture,
    children: ahash::HashMap<(usize, EventRow<'s, 'a>), (Child<'a>, Exit<'a>)>,
}

// The cache stores a request-independent suffix. Its input still belongs
// to this reader. Bind it separately for each consumer, including overrides
// and reused timings. Build a Level only for an explicit consumer.
#[derive(Clone)]
enum Child<'a> {
    Tail(Tail<Sample<'a>>),
    Records(Rc<Level>),
}

impl<'s, 'a> Projection<'s, 'a> {
    fn projection(
        &mut self,
        root: &Sites,
        index: usize,
        events: EventRow<'s, 'a>,
        compact: bool,
        caller: Option<Caller<'_, 'a>>,
    ) -> (&'s Sites, (Child<'a>, Exit<'a>)) {
        let owner = root.children[index].expect("executed linked child");
        let sites = self.sites;
        let child = &sites[owner.0];
        let key = (owner.0, events);
        if let Some(saved) = self.children.get(&key) {
            Census::domain("trace child projections reused", 1, 0);
            return (child, saved.clone());
        }
        let guarded = self.guarded;
        let projected = if compact {
            chain::project(child, events, self, None, caller)
        } else {
            None
        };
        let saved = match projected {
            Some((tail, exit)) => (Child::Tail(tail), exit),
            None => {
                Census::domain("trace child levels", 1, size_of::<Level>());
                let level = explicit(self, child, events, compact);
                (Child::Records(Rc::new(level)), Exit::Unknown)
            }
        };
        // A possible wide reference was checked against this invocation's
        // request. Never reuse that negative result for a different scope.
        if self.guarded == guarded {
            self.children.insert(key, saved.clone());
        }
        (child, saved)
    }

    pub fn call(
        &mut self,
        root: &Sites,
        index: usize,
        events: EventRow<'s, 'a>,
        caller: Caller<'_, 'a>,
    ) -> Option<(Series, Exit<'a>)> {
        let (sites, (saved, exit)) = self.projection(root, index, events, true, Some(caller));
        let series = match saved {
            Child::Tail(tail) if caller.input.scalar(&tail.input).is_some() => {
                Census::domain("trace scalar child entries inherited", 1, 0);
                Some(tail.shared(&sites.template))
            }
            Child::Tail(tail) => Series::child(
                &sites.template,
                tail.slot,
                tail.ns,
                tail.steps,
                &self.reader.get(&tail.input),
                &caller.input.get(&mut self.reader),
                &mut self.capture,
            ),
            Child::Records(level) => Series::bind_child(
                &level,
                &caller.input.get(&mut self.reader),
                &mut self.capture,
            ),
        }?;
        let exit = if events.len() == series.tail.len() + 1 {
            exit
        } else {
            Exit::Unknown
        };
        Some((series, exit))
    }

    fn child(
        &mut self,
        root: &Sites,
        index: usize,
        events: EventRow<'s, 'a>,
        compact: bool,
    ) -> Rc<Level> {
        let (sites, (saved, _)) = self.projection(root, index, events, compact, None);
        match saved {
            Child::Records(level) => level,
            Child::Tail(tail) => {
                Census::domain("trace child levels", 1, size_of::<Level>());
                let level = Rc::new(inherited(sites, tail.read(&mut self.reader)));
                // Only promote a tail admitted by projection(). A
                // descendant may have consumed an invocation-specific
                // reference guard even while binding an explicit caller.
                let key = (root.children[index].unwrap().0, events);
                if let Some((saved, _)) = self.children.get_mut(&key) {
                    *saved = Child::Records(level.clone());
                }
                level
            }
        }
    }
}

fn inherited(root: &Sites, tail: Tail) -> Level {
    Level {
        template: root.template.clone(),
        records: vec![Record {
            slot: tail.slot,
            parents: Default::default(),
            fact: Fact::None,
            input: Variable::Null,
            output: tail.input,
            ns: tail.ns,
        }],
        inherited: Some(tail.steps),
        prefix: None,
        sources: Vec::new(),
    }
}

fn explicit<'s, 'a>(
    state: &mut Projection<'s, 'a>,
    root: &Sites,
    events: EventRow<'s, 'a>,
    compact: bool,
) -> Level {
    let prefix = state.prefix.take();
    let start = prefix.as_ref().map_or(0, |s| s.tail.len() + 1);
    if compact {
        Census::domain(
            "trace explicit transitions",
            events.len() - start,
            size_of::<Record>(),
        );
    }
    let mut level = Level {
        template: root.template.clone(),
        records: Vec::with_capacity(events.len() - start),
        inherited: None,
        prefix,
        sources: Vec::new(),
    };
    let mut previous: Vec<Option<&[usize]>> = vec![None; root.parents.len()];
    let mut needed = ahash::HashSet::default();
    let mut stream = events.iter();
    for (i, event) in stream.by_ref().take(start).enumerate() {
        let slot = event.site.0 - root.start.0;
        previous[slot] = Some(event.hits());
        if i + 1 == start {
            needed.insert(slot as Slot);
        }
    }
    for event in stream {
        let index = event.site.0 - root.start.0;
        let slot = index as Slot;
        let template = root.template.node(slot).expect("recorded graph site");
        let kind = template.kind;
        let parents = parents(root, index, &previous);
        if start > 0 {
            needed.extend(parents.iter().copied());
        }
        let failed_host = state.host;
        let mut observe = |f: FactView<'s, 'a>| {
            let Some(children) = f.children else {
                return fact(template, &f, &mut state.reader);
            };
            Fact::Sub {
                level: state.child(root, index, children, compact && !event.failed),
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
                    .find(|f| {
                        f.children
                            .and_then(EventRow::last)
                            .is_some_and(|e| e.failed)
                    })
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
        previous[index] = Some(event.hits());
    }
    for event in events.iter().take(start) {
        let slot = (event.site.0 - root.start.0) as Slot;
        if needed.contains(&slot) {
            level.sources.push((slot, state.reader.get(&event.output)));
        }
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
    for record in (0..traces.rows.len()).flat_map(|i| traces.rows.row(i).iter()) {
        let slot = record.site.0 - traces.sites[0].start.0;
        if !template.node(slot as Slot).is_some_and(NodeT::check_mixed) {
            continue;
        }
        if shapes[slot] == 3 {
            continue;
        }
        if !record.facts.is_empty() {
            shapes[slot] |= if record.facts.all_records() { 1 } else { 2 };
        }
    }
    shapes.into_iter().map(|shape| shape == 3).collect()
}

fn fact(node: &NodeT, facts: &FactView<'_, '_>, reader: &mut Reader) -> Fact {
    let hits = || facts.hits.iter().map(|&index| index as u32).collect();
    match node.kind {
        Kind::Switch => Fact::Branches(hits()),
        Kind::Expression => Fact::Results(
            node.exprs
                .iter()
                .map(|(_, key)| key.clone())
                .zip(facts.values.observed(reader))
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
    assert_eq!(observed.events.row(0).len(), 1);
    assert_eq!(observed.events.row(0).site(0), Site(0));
}
