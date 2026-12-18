use super::store::{Columned, Store};
use super::Run;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::view::Node;
use crate::compiled::graph::plan::{LaneOp, Program, SegPlan};
use crate::compiled::graph::schedule::End;
use crate::compiled::graph::{Body, CompiledGraph, Kind};
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::trace::batch::{BatchEvent, Cols, Encoding, Facts, ResultKeys, Value};
use crate::compiled::trace::collect::{Fact, Slot};
use crate::compiled::trace::record::{KernelFacts, Observe, Probe};
use petgraph::prelude::NodeIndex;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;
use zen_expression::Variable;
use zen_types::path::DotPath;

fn hosted_partial(
    trace: &mut Option<Box<PlanTrace<'_>>>,
    node: NodeIndex,
    rows: &[usize],
) -> Option<(Option<Rc<[Variable]>>, Vec<Fact>)> {
    let trace = trace.as_mut()?;
    let at = trace.hosted.iter().position(|h| h.node == node)?;
    let hosted = trace.hosted.swap_remove(at);
    let walked = hosted.walked.len() == hosted.at.len();
    if walked && hosted.at.as_ref() == rows {
        return Some((hosted.values, hosted.walked));
    }
    let picked: Vec<Option<usize>> = rows
        .iter()
        .map(|row| hosted.at.binary_search(row).ok())
        .collect();
    let values = hosted.values.map(|values| {
        picked
            .iter()
            .map(|at| at.map_or(Variable::Null, |at| values[at].clone()))
            .collect()
    });
    let facts = picked
        .iter()
        .map(|at| match (at, walked) {
            (Some(at), true) => hosted.walked[*at].clone(),
            _ => Fact::None,
        })
        .collect();
    Some((values, facts))
}

struct Hosted {
    node: NodeIndex,
    at: Rc<[usize]>,
    // A planned child already committed its output into the parent view.
    // Only opaque hosts need to supply a separate snapshot.
    values: Option<Rc<[Variable]>>,
    walked: Vec<Fact>,
}
pub(super) type Groups = [(Vec<u64>, Option<Rc<[usize]>>)];

pub(super) enum Routes<'a> {
    Groups(&'a Groups),
    Exclusive(&'a [u64]),
}

enum Own<'o, 'a> {
    Values(&'o Rc<[Variable]>),
    Columns(
        &'o Columned<'a>,
        &'o crate::compiled::graph::data::Layer<'a>,
    ),
}

pub(crate) enum Source<'a> {
    Rows {
        requests: Rc<[Variable]>,
        shared: bool,
    },
    Derived {
        data: Rc<Data<'a>>,
    },
}

pub(crate) struct PlanTrace<'a> {
    pub(crate) events: Vec<BatchEvent<'a>>,
    kernels: Vec<(NodeIndex, Option<Rc<[usize]>>, KernelFacts)>,
    probe: Option<Rc<Probe>>,
    hosted: Vec<Hosted>,
    pub(super) history: super::rows::TraceHistory,
    times: Vec<u64>,
    timed: Vec<NodeIndex>,
    values: Vec<Option<Rc<Data<'a>>>>,
    pub(crate) source: Source<'a>,
    lazy: bool,
    pub(crate) aliased: bool,
    pub(crate) refused: Option<&'static str>,
}

impl<'a> PlanTrace<'a> {
    pub(crate) fn new(slots: usize, source: Source<'a>, lazy: bool) -> Self {
        Self {
            events: Vec::with_capacity(slots),
            kernels: Vec::new(),
            probe: None,
            hosted: Vec::new(),
            history: Default::default(),
            times: vec![0; slots],
            timed: Vec::new(),
            values: vec![None; slots],
            source,
            lazy,
            aliased: true,
            refused: None,
        }
    }

    pub(super) fn refuse(&mut self, reason: &'static str) {
        self.refused.get_or_insert(reason);
    }

    pub(super) fn settle(&mut self) {
        self.kernels.clear();
        self.hosted.clear();
        for node in self.timed.drain(..) {
            self.times[node.index()] = 0;
        }
    }

    fn elapsed(&mut self, node: NodeIndex, start: Instant) {
        let elapsed = &mut self.times[node.index()];
        if *elapsed == 0 {
            self.timed.push(node);
        }
        *elapsed += start.elapsed().as_nanos() as u64;
    }

    fn piece(&self, slot: Slot, rows: &Rc<[usize]>) -> Option<Rc<Data<'a>>> {
        let piece = self.values.get(slot as usize)?.as_ref()?;
        match Rc::ptr_eq(&piece.rows, rows) || piece.rows == *rows {
            true => Some(piece.clone()),
            false => Some(Rc::new(Data::gather(std::slice::from_ref(piece), rows))),
        }
    }

    fn input(&self, parents: &[NodeIndex], rows: &Rc<[usize]>) -> Rc<Data<'a>> {
        let mut held: SmallVec<[Slot; 4]> = parents
            .iter()
            .map(|parent| parent.index() as Slot)
            .filter(|slot| matches!(self.values.get(*slot as usize), Some(Some(_))))
            .collect();
        held.dedup();
        let gathered: SmallVec<[Rc<Data<'a>>; 4]> = held
            .into_iter()
            .filter_map(|slot| self.piece(slot, rows))
            .collect();
        if let [single] = gathered.as_slice() {
            if single.single() {
                return single.clone();
            }
        }
        Rc::new(Data::merged(
            rows,
            gathered.iter().map(|piece| piece.copied()).collect(),
        ))
    }
}

impl<'a> Run<'_, 'a> {
    fn positions(ran: &[usize], rows: &[usize]) -> Option<Vec<usize>> {
        let mut at = ran.iter().enumerate();
        rows.iter()
            .map(|row| at.find(|(_, r)| *r == row).map(|(i, _)| i))
            .collect()
    }

    pub(super) fn refuse(&mut self, reason: &'static str) {
        self.trace.record(|trace| trace.refuse(reason));
    }

    pub(super) fn probe(&self) -> Option<Rc<Probe>> {
        self.trace.as_ref()?.probe.clone()
    }

    pub(super) fn entries_ran(&self, op: &LaneOp, leaves: Vec<Leaf<'a>>) {
        let Some(probe) = self.probe() else {
            return;
        };
        let Some(Kind::Node {
            body:
                Body::Expression {
                    entries,
                    overlapping,
                    ..
                },
            ..
        }) = self.graph.step_at(op.node).map(|step| &step.kind)
        else {
            return;
        };
        let kept: &[(Arc<str>, Arc<str>)] = match &op.own {
            Some(own) => &own.entries,
            None => entries,
        };
        if kept.len() + usize::from(*overlapping) != leaves.len() {
            return;
        }
        let mut kept = kept.iter().zip(leaves).peekable();
        let aligned = entries
            .iter()
            .map(|entry| match kept.peek() {
                Some((found, _)) if *found == entry => kept.next().map(|(_, leaf)| leaf),
                _ => None,
            })
            .collect();
        probe.record_entries(aligned);
    }

    pub(super) fn hosted_rows(
        &mut self,
        node: NodeIndex,
        at: &[usize],
        output: &Data<'_>,
        walked: Vec<Fact>,
    ) {
        self.trace.record(|trace| {
            trace.hosted.push(Hosted {
                node,
                at: at.into(),
                values: Some(match trace.aliased {
                    true => output
                        .materialized()
                        .iter()
                        .map(Variable::deep_clone)
                        .collect(),
                    false => output.materialized(),
                }),
                walked,
            });
        });
    }

    pub(super) fn reuse_observation(
        &mut self,
        seg: &SegPlan,
        previous: NodeIndex,
        node: NodeIndex,
        positions: Option<&Rc<[usize]>>,
    ) -> bool {
        let Some(trace) = self.trace.as_mut() else {
            return true;
        };
        // Nested requests retain their original receivers for rendering.
        // That snapshot alone says nothing about mutation. Use the compiled
        // write analysis of the full caller and its reachable children.
        if seg.nested.shared_writes {
            return false;
        }
        let Some(source) = trace.hosted.iter().find(|event| event.node == previous) else {
            return false;
        };
        let same = match positions {
            Some(rows) => Rc::ptr_eq(rows, &source.at) || **rows == *source.at,
            None => source.at.len() == self.store.rows,
        };
        if !same || source.values.is_some() || source.walked.len() != source.at.len() {
            return false;
        }
        let Some(walked) = source
            .walked
            .iter()
            .map(Fact::reused)
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let at = source.at.clone();
        self.child_facts(node, at, walked);
        true
    }

    pub(super) fn child_facts(&mut self, node: NodeIndex, at: Rc<[usize]>, walked: Vec<Fact>) {
        self.trace.record(|trace| {
            trace.hosted.push(Hosted {
                node,
                at,
                values: None,
                walked,
            })
        });
    }

    pub(super) fn timed_rows(&mut self, node: NodeIndex, start: Instant) {
        self.trace.record(|trace| trace.elapsed(node, start));
    }

    #[inline]
    pub(super) fn begin_unit(
        &mut self,
        node: NodeIndex,
        program: Option<Program>,
    ) -> Option<Instant> {
        let trace = self.trace.as_mut()?;
        let start = Instant::now();
        let probe = match program {
            Some(Program::Expression) => !self
                .graph
                .step_at(node)
                .and_then(CompiledGraph::results)
                .is_some_and(|results| results.named),
            None => true,
            _ => false,
        };
        trace.probe = probe.then(Probe::new);
        Some(start)
    }

    pub(super) fn finish_unit(
        &mut self,
        node: NodeIndex,
        start: Instant,
        positions: Option<&Rc<[usize]>>,
    ) {
        self.trace.record(|trace| {
            trace.elapsed(node, start);
            if let Some(probe) = trace.probe.take() {
                trace
                    .kernels
                    .push((node, positions.cloned(), probe.finish()));
            }
        });
    }

    fn complete(rows: impl Iterator<Item = bool> + Clone) -> Option<Rc<[bool]>> {
        (!rows.clone().all(|complete| complete)).then(|| rows.collect())
    }

    fn captured(&mut self, seg: &SegPlan, node: &Node, rows: &[usize]) -> Rc<[Variable]> {
        let mut values: Rc<[Variable]> = if let [row] = rows {
            Rc::from([self.store.built(seg, node, *row).unwrap_or(Variable::Null)])
        } else {
            let shape = self.store.shape(seg, node);
            match rows.len() == self.store.rows {
                true => Store::objects(&shape, self.store.rows, None).into(),
                false => rows.iter().map(|&row| Store::object(&shape, row)).collect(),
            }
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.history.project(&mut values);
        }
        values
    }

    // Keep slot-backed objects shared across all consumers of a fork.
    // Scalar columns can still be read lazily from the committed view.
    fn observed(&mut self, seg: &SegPlan, view: &Node, rows: &Rc<[usize]>) -> Data<'a> {
        if rows.len() > 1 {
            let total = self.store.rows;
            let shape = self.store.shape(seg, view);
            if let Some(columns) = Store::columned(&shape, rows, total, |_| false) {
                return Data::record(rows, columns.layer(rows, total), None);
            }
        }
        Data::plain(rows.clone(), self.captured(seg, view, rows))
    }

    fn failed_rows(
        &self,
        seg: &SegPlan,
        entered: Option<&Rc<[usize]>>,
        positions: Option<&Rc<[usize]>>,
    ) -> (Rc<[usize]>, Vec<(usize, usize)>) {
        let total = self.store.rows;
        let all = || -> Rc<[usize]> { (0..total).collect() };
        if self.store.errors.generation() == 0 {
            return (positions.cloned().unwrap_or_else(all), Vec::new());
        }
        let graph = self.graph;
        let cutoff = |row: usize| -> Option<usize> {
            let crate::EvaluationError::NodeError { node_id, .. } =
                &**self.store.errors.get(row)?
            else {
                return None;
            };
            seg.segment.events.iter().position(|event| {
                graph
                    .step_at(event.node)
                    .is_some_and(|step| step.node.id == *node_id)
            })
        };
        let mut live = Vec::new();
        let mut failed = Vec::new();
        let mut visit = |row: usize| match self.store.errors.ok(row) {
            true => live.push(row),
            false => {
                if let Some(at) = cutoff(row) {
                    failed.push((row, at));
                }
            }
        };
        match entered {
            Some(entered) => entered.iter().copied().for_each(&mut visit),
            None => (0..total).for_each(&mut visit),
        }
        let live: Rc<[usize]> = match (positions, live.len() == total) {
            (None, true) => all(),
            (Some(positions), _) if positions.len() == live.len() => positions.clone(),
            _ => live.into(),
        };
        (live, failed)
    }

    fn event_rows(live: &Rc<[usize]>, failed: &[(usize, usize)], index: usize) -> Rc<[usize]> {
        let mut later = failed
            .iter()
            .filter(|(_, at)| *at > index)
            .map(|(row, _)| *row)
            .peekable();
        if later.peek().is_none() {
            return live.clone();
        }
        let mut rows: Vec<usize> = live.iter().copied().chain(later).collect();
        rows.sort_unstable();
        rows.into()
    }

    fn hosted_facts(&self, node: NodeIndex, rows: &[usize]) -> Option<Facts<'a>> {
        let picked = self.trace.as_ref().and_then(|trace| {
            let hosted = trace.hosted.iter().find(|hosted| hosted.node == node)?;
            if hosted.walked.len() != hosted.at.len() {
                return None;
            }
            rows.iter()
                .map(|row| {
                    let at = hosted.at.binary_search(row).ok()?;
                    Some(hosted.walked[at].clone())
                })
                .collect::<Option<Vec<Fact>>>()
        });
        picked.map(Facts::Rows)
    }

    pub(super) fn capture(
        &mut self,
        seg: &SegPlan,
        entered: Option<&Rc<[usize]>>,
        positions: Option<&Rc<[usize]>>,
    ) {
        if self.trace.as_ref().is_none_or(|t| t.refused.is_some()) {
            return;
        }
        let (live, failed) = self.failed_rows(seg, entered, positions);
        let total = self.store.rows;
        let graph = self.graph;
        // The builder appends one committed view per event after any
        // inherited views. Results and joins are sparse, in event order.
        let events = &seg.segment.events;
        let views = &seg.views[seg.views.len() - events.len()..];
        let mut results = seg.results.iter().peekable();
        let mut joins = seg.joins.iter().peekable();
        for (index, event) in events.iter().enumerate() {
            let (node, committed) = &views[index];
            debug_assert_eq!(*node, event.node);
            let own = results.next_if(|(node, _)| *node == event.node);
            let joined = joins.next_if(|(node, _)| *node == event.node);
            let Some(step) = graph.step_at(event.node) else {
                continue;
            };
            let rows = Self::event_rows(&live, &failed, index);
            // A joined segment executes both arms under complementary masks.
            // Keep each event on its own rows, including when the other arm
            // failed. The common continuation already has a joined view.
            let arm = seg.diamond.and_then(|d| d.arm(event.node));
            let rows = match arm {
                Some(domain) => {
                    let bits = self.store.mask(seg, domain);
                    rows.iter()
                        .copied()
                        .filter(|&row| Bits::get(&bits, row))
                        .collect::<Rc<[usize]>>()
                }
                None => rows,
            };
            let failing: Option<(Rc<[usize]>, Facts<'a>)> = {
                let mut failing: Vec<usize> = failed
                    .iter()
                    .filter(|(_, at)| *at == index)
                    .map(|(row, _)| *row)
                    .collect();
                failing.sort_unstable();
                (!failing.is_empty()).then(|| {
                    let failing: Rc<[usize]> = failing.into();
                    let facts = self
                        .hosted_facts(event.node, &failing)
                        .unwrap_or(Facts::None);
                    (failing, facts)
                })
            };
            let slot = event.node.index() as Slot;
            let Some(trace) = self.trace.as_mut() else {
                return;
            };
            let ns = trace.times[event.node.index()];
            let looped = matches!(&step.kind, Kind::Node { transform, .. } if transform.looped);
            let kernel = trace
                .kernels
                .iter()
                .position(|(n, _, _)| *n == event.node)
                .map(|at| trace.kernels.swap_remove(at))
                .and_then(|(_, ran, kernel)| {
                    let at = match &ran {
                        None if rows.len() == total => return Some(kernel),
                        None => rows.to_vec(),
                        Some(ran) if Rc::ptr_eq(ran, &rows) || **ran == *rows => {
                            return Some(kernel)
                        }
                        Some(ran) => Self::positions(ran, &rows)?,
                    };
                    Some(match looped {
                        true => kernel,
                        false => kernel.picked(&at),
                    })
                });
            let parents: SmallVec<[Slot; 4]> =
                event.parents.iter().map(|p| p.index() as Slot).collect();
            if let Some((failing, facts)) = failing {
                trace.events.push(BatchEvent {
                    slot,
                    parents: parents.clone(),
                    rows: failing,
                    input: !matches!(step.kind, Kind::Input),
                    joined_input: None,
                    output: Some(Value::Null),
                    ns,
                    facts,
                    encoding: Encoding::Null,
                });
            }
            if rows.is_empty() {
                continue;
            }
            // A first-hit join has two static edges but only one predecessor
            // per row. The trace already indexes that predecessor by row.
            // Only a real merge needs an independent input snapshot.
            let exclusive = seg.diamond.is_some_and(|d| {
                event.parents.len() == 2 && d.arms.iter().all(|n| event.parents.contains(n))
            });
            let joined_input = joined
                .filter(|_| !exclusive)
                .map(|(_, view)| Rc::new(self.observed(seg, view, &rows)));
            let Some(trace) = self.trace.as_mut() else {
                return;
            };
            let mut successors = graph.graph.neighbors(event.node);
            let consumed = successors.next().is_some();
            let fork = consumed && successors.next().is_some();
            let (input, output, facts, encoding) = match &step.kind {
                Kind::Input => {
                    // The request and the input event must share the same
                    // receivers, including when a switch forks further down.
                    // Keep the original snapshot for mutable or rebased inputs.
                    let branches = graph.graph.edge_count() >= graph.graph.node_count();
                    if branches
                        && !trace.aliased
                        && rows.len() == total
                        && !matches!(trace.source, Source::Rows { shared: false, .. })
                    {
                        let source = match trace.source {
                            Source::Derived { .. } => Source::Derived {
                                data: Rc::new(self.observed(seg, committed, &rows)),
                            },
                            Source::Rows { .. } => Source::Rows {
                                requests: self.captured(seg, committed, &rows),
                                shared: true,
                            },
                        };
                        self.trace.record(|trace| trace.source = source);
                    }
                    let Some(trace) = self.trace.as_ref() else {
                        return;
                    };
                    let values = match &trace.source {
                        Source::Derived { data, .. } => match rows.len() == total {
                            true => data.clone(),
                            false => Rc::new(Data::gather(std::slice::from_ref(data), &rows)),
                        },
                        Source::Rows {
                            requests,
                            shared: true,
                        } => Rc::new(Data::plain(
                            rows.clone(),
                            match rows.len() == total {
                                true => requests.clone(),
                                false => Data::pick(requests, &rows),
                            },
                        )),
                        Source::Rows { shared: false, .. } => Rc::new(Data::plain(
                            rows.clone(),
                            self.captured(seg, committed, &rows),
                        )),
                    };
                    (false, Value::Data(values), Facts::None, Encoding::Request)
                }
                Kind::Output => (true, Value::Null, Facts::None, Encoding::Null),
                Kind::Node { transform, body } => {
                    let Some((_, own)) = own else {
                        self.refuse("plan hosts the node row by row");
                        return;
                    };
                    // A join can preserve a shared null that merging two trace
                    // projections would delete. Observe the committed record
                    // and verify its encoding against the reconstructed input.
                    let joined = transform.pass_through && joined_input.is_some();
                    // Leave a wide receiver shared. A single small record
                    // costs less to capture than a layer of one-cell columns.
                    let wide = committed.fields.len().saturating_sub(own.fields.len()) > 32;
                    // One loop row can still hold thousands of columnar items.
                    let lazy = trace.lazy
                        && (rows.len() > 1
                            || transform.pass_through && wide
                            || transform.looped && !transform.pass_through);
                    let touched = graph.template().touched(slot).is_some();
                    // An exclusive arm feeds only this join. Keep its flat
                    // writes relative to the switch, without gathering the
                    // entire receiver into a second set of selected columns.
                    let patch = arm.is_some() && transform.pass_through && touched && lazy;
                    let snapshot = transform.pass_through && exclusive;
                    let input = (transform.pass_through && !snapshot && !patch).then(|| {
                        joined_input
                            .clone()
                            .unwrap_or_else(|| trace.input(&event.parents, &rows))
                    });
                    let columned = match lazy {
                        true => Store::columned(&self.store.shape(seg, own), &rows, total, |at| {
                            patch
                                || snapshot
                                || input.as_ref().is_some_and(|input| input.object(at))
                        }),
                        false => None,
                    };
                    // Wrapped writes have a known output path. Keep the
                    // path-based encoder so nested nulls remain explicit.
                    let checked_join = joined && transform.output_path.is_none();
                    let keys = |facts: &Facts| -> Option<Arc<ResultKeys>> {
                        match (facts, transform.pass_through, transform.looped) {
                            (Facts::Results((keys, _)), false, false) => Some(keys.clone()),
                            _ => None,
                        }
                    };
                    let keyed = |values: &[Variable], paths: &[Arc<str>]| {
                        Self::complete(
                            values
                                .iter()
                                .map(|value| paths.iter().all(|path| value.dot(path).is_some())),
                        )
                    };
                    match columned {
                        Some(columned) => {
                            let layer = columned.layer(&rows, total);
                            let facts = match self.facts(
                                step,
                                body,
                                transform.looped,
                                kernel,
                                &rows,
                                Own::Columns(&columned, &layer),
                            ) {
                                Ok(facts) => facts,
                                Err(reason) => {
                                    self.refuse(reason);
                                    return;
                                }
                            };
                            let observe_view = fork
                                || snapshot
                                || joined
                                || (transform.pass_through
                                    && columned.leaves.iter().any(Leaf::objects));
                            let values = Rc::new(if observe_view {
                                self.observed(seg, committed, &rows)
                            } else {
                                match &input {
                                    None => Data::record(&rows, layer, None),
                                    Some(input) => input.layered(layer),
                                }
                            });
                            let complete = keys(&facts).map(|keys| {
                                let paths = &keys.paths;
                                let exact: Vec<Option<usize>> =
                                    paths.iter().map(|path| columned.at(path)).collect();
                                match exact.iter().all(Option::is_some) {
                                    true => Self::complete(rows.iter().map(|&row| {
                                        exact
                                            .iter()
                                            .flatten()
                                            .all(|&index| Bits::get(&columned.present[index], row))
                                    })),
                                    false => keyed(&self.captured(seg, own, &rows), paths),
                                }
                            });
                            let encoding = match (transform.pass_through, touched, complete) {
                                (false, _, Some(complete)) => Encoding::Results(complete),
                                (false, _, None) => Encoding::Checked(false),
                                (true, true, _) if checked_join => Encoding::Checked(true),
                                (true, true, _) if observe_view => Encoding::Touched(None),
                                (true, true, _) if patch => Encoding::Patch,
                                (true, true, _) => Encoding::Touched(input.clone()),
                                (true, false, _) => Encoding::Checked(true),
                            };
                            (true, Value::Data(values), facts, encoding)
                        }
                        None => {
                            let own = self.captured(seg, own, &rows);
                            // The plan already merged this patch. Reapplying it
                            // to a trace snapshot would turn shared receivers
                            // into distinct objects and invent null deletions.
                            let values = if let Some(input) = &input {
                                // A miss has no patch. Retain the entire input
                                // receiver when another branch also holds it.
                                if own.iter().all(|v| matches!(v, Variable::Null)) {
                                    input.materialized()
                                } else {
                                    let mut values = self.captured(seg, committed, &rows);
                                    for (row, patch) in own.iter().enumerate() {
                                        if matches!(patch, Variable::Null) {
                                            Rc::make_mut(&mut values)[row] =
                                                input.materialize_row(row);
                                        }
                                    }
                                    values
                                }
                            } else if fork || snapshot || patch {
                                self.captured(seg, committed, &rows)
                            } else {
                                own.clone()
                            };
                            let facts = match self.facts(
                                step,
                                body,
                                transform.looped,
                                kernel,
                                &rows,
                                Own::Values(&own),
                            ) {
                                Ok(facts) => facts,
                                Err(reason) => {
                                    self.refuse(reason);
                                    return;
                                }
                            };
                            let complete = keys(&facts).map(|keys| keyed(&own, &keys.paths));
                            let encoding = match (transform.pass_through, touched, complete) {
                                (false, _, Some(complete)) => Encoding::Results(complete),
                                (false, _, None) => Encoding::Checked(false),
                                (true, true, _) if checked_join => Encoding::Checked(true),
                                (true, true, _) => Encoding::Touched(None),
                                (true, false, _) => Encoding::Checked(true),
                            };
                            let output = Rc::new(Data::plain(rows.clone(), values));
                            (true, Value::Data(output), facts, encoding)
                        }
                    }
                }
                Kind::Switch { .. } | Kind::Fail(_) => continue,
                Kind::Host(_) | Kind::Decision(_) => {
                    let Some((values, facts)) = hosted_partial(&mut self.trace, event.node, &rows)
                    else {
                        self.refuse("hosted node");
                        return;
                    };
                    let values = match values {
                        Some(values) => values,
                        None => self.captured(seg, committed, &rows),
                    };
                    let output = Rc::new(Data::plain(rows.clone(), values));
                    (
                        true,
                        Value::Data(output),
                        Facts::Rows(facts),
                        Encoding::Checked(false),
                    )
                }
            };
            let Some(trace) = self.trace.as_mut() else {
                return;
            };
            // Only successors read the stored value. A terminal output has no
            // value of its own and the writer already has its parent slots.
            if consumed && !matches!(&encoding, Encoding::Patch) {
                trace.values[slot as usize] = Some(match &output {
                    Value::Data(data) => data.clone(),
                    Value::Null => trace.input(&event.parents, &rows),
                });
            }
            trace.events.push(BatchEvent {
                slot,
                parents,
                rows: rows.clone(),
                input,
                joined_input,
                output: Some(output),
                ns,
                facts,
                encoding,
            });
        }
        self.trace.record(PlanTrace::settle);
    }

    #[allow(clippy::too_many_arguments)]
    fn facts(
        &self,
        step: &crate::compiled::graph::Step,
        body: &Body,
        looped: bool,
        kernel: Option<KernelFacts>,
        rows: &Rc<[usize]>,
        own: Own<'_, 'a>,
    ) -> Result<Facts<'a>, &'static str> {
        let count = rows.len();
        let reason = match (looped, body) {
            (true, Body::Invalid(_)) => {
                // Only rows with no items can reach this successful event.
                return Ok(Facts::Loop(
                    vec![(0, 0); count].into(),
                    Box::new(Facts::None),
                ));
            }
            (true, _) => match kernel {
                Some(kernel) => {
                    let inner = CompiledGraph::loop_body(step);
                    match kernel.loop_facts(rows, inner) {
                        Ok(facts) => return Ok(facts),
                        Err(reason) => reason,
                    }
                }
                None => "evaluated outside the batch kernels",
            },
            (false, Body::Invalid(_)) => return Err("invalid loop body"),
            (false, Body::Expression { .. }) => {
                let Some(results) = CompiledGraph::results(step) else {
                    return Err("expression without results");
                };
                let captured = match (results.named, kernel) {
                    (true, _) => None,
                    (false, Some(kernel)) => match kernel.entry_facts(count) {
                        Ok(captured) if captured.len() == results.keys.len() => Some(captured),
                        Ok(_) => return Err("expression results not captured"),
                        Err(reason) => return Err(reason),
                    },
                    (false, None) => return Err("evaluated outside the batch kernels"),
                };
                if let Some(captured) = &captured {
                    let keys = &results.keys;
                    let hidden = captured.iter().enumerate().any(|(at, leaf)| {
                        leaf.is_none()
                            && keys[at + 1..].iter().any(|later| {
                                DotPath::overlaps(&keys[at], later) || *later == keys[at]
                            })
                    });
                    if hidden {
                        return Err("expression result hidden by a later key");
                    }
                }
                fn dotted<'x>(values: &Rc<[Variable]>, path: &str) -> Leaf<'x> {
                    Leaf::Any(
                        values
                            .iter()
                            .map(|o| o.dot(path).unwrap_or(Variable::Null))
                            .collect(),
                    )
                }
                let leaves = match &own {
                    Own::Values(values) => Cols::Rows((*values).clone(), results.clone()),
                    Own::Columns(columned, layer) => {
                        let total = self.store.rows;
                        let mut whole: Option<Rc<[Variable]>> = None;
                        let exact: Vec<Option<usize>> =
                            results.paths.iter().map(|path| columned.at(path)).collect();
                        match exact.iter().all(Option::is_some) {
                            true => Cols::Lazy(
                                exact
                                    .iter()
                                    .flatten()
                                    .map(|&index| columned.leaf(index))
                                    .collect(),
                                (rows.len() != total).then(|| rows.clone()),
                            ),
                            false => Cols::Lazy(
                                results
                                    .paths
                                    .iter()
                                    .zip(&exact)
                                    .map(|(path, exact)| match exact {
                                        Some(index) => {
                                            let (leaf, present) = columned.leaf(*index);
                                            let leaf = match rows.len() == total {
                                                true => leaf,
                                                false => leaf.pick(rows),
                                            };
                                            let present = present.map(|present| {
                                                Rc::from(Bits::gather(&present, rows))
                                            });
                                            (leaf, present)
                                        }
                                        None => (
                                            dotted(
                                                whole.get_or_insert_with(|| {
                                                    Data::record(rows, (*layer).clone(), None)
                                                        .materialized()
                                                }),
                                                path,
                                            ),
                                            None,
                                        ),
                                    })
                                    .collect(),
                                None,
                            ),
                        }
                    }
                };
                let leaves = match captured {
                    None => leaves,
                    Some(captured) => {
                        let count = rows.len();
                        Cols::Owned(
                            captured
                                .into_iter()
                                .enumerate()
                                .map(|(at, leaf)| match leaf {
                                    Some(leaf) => leaf,
                                    None => Leaf::Any(
                                        (0..count)
                                            .map(|position| leaves.get(at, position))
                                            .collect(),
                                    ),
                                })
                                .collect(),
                        )
                    }
                };
                return Ok(Facts::Results((results.clone(), leaves)));
            }
            (false, Body::Table(table)) => {
                let facts = kernel.map(|kernel| kernel.table_facts(table.first_hit(), count));
                match facts {
                    Some(Ok(facts)) => return Ok(facts),
                    Some(Err(reason)) => reason,
                    None => "evaluated outside the batch kernels",
                }
            }
        };
        Err(reason)
    }

    pub(super) fn trace_switch(
        &mut self,
        seg: &SegPlan,
        positions: Option<&Rc<[usize]>>,
        ids: &[std::sync::Arc<str>],
        routes: Routes<'_>,
        ns: u64,
    ) {
        if self.trace.as_ref().is_none_or(|t| t.refused.is_some()) {
            return;
        }
        let End::Switch { node, parents, .. } = &seg.segment.end else {
            return;
        };
        let rows: Rc<[usize]> = match positions {
            Some(positions) => positions.clone(),
            None => (0..self.store.rows).collect(),
        };
        let rows: Rc<[usize]> = match self.store.errors.generation() == 0 {
            true => rows,
            false => rows
                .iter()
                .copied()
                .filter(|&row| self.store.errors.ok(row))
                .collect(),
        };
        if rows.is_empty() {
            return;
        }
        let slot = node.index() as Slot;
        let template = self.graph.template().clone();
        let statements: Vec<Option<u32>> =
            ids.iter().map(|id| template.statement(slot, id)).collect();
        let mut taken: Vec<SmallVec<[u32; 4]>> = vec![SmallVec::new(); rows.len()];
        match routes {
            Routes::Exclusive(take) => {
                for (&row, selected) in rows.iter().zip(&mut taken) {
                    let arm = usize::from(!Bits::get(take, row));
                    selected.extend(statements[arm]);
                }
            }
            Routes::Groups(groups) => {
                for (key, members) in groups {
                    let picked: SmallVec<[u32; 4]> = (0..ids.len())
                        .filter(|i| key.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0))
                        .filter_map(|i| statements[i])
                        .collect();
                    match members {
                        None => taken.iter_mut().for_each(|t| *t = picked.clone()),
                        Some(members) => {
                            for row in members.iter() {
                                if let Ok(at) = rows.binary_search(row) {
                                    taken[at] = picked.clone();
                                }
                            }
                        }
                    }
                }
            }
        }
        let Some(trace) = self.trace.as_mut() else {
            return;
        };
        let merged = trace.input(parents, &rows);
        trace.events.push(BatchEvent {
            slot,
            parents: parents.iter().map(|p| p.index() as Slot).collect(),
            rows: rows.clone(),
            input: true,
            joined_input: None,
            output: None,
            ns,
            facts: Facts::Branches(taken),
            encoding: Encoding::Passed,
        });
        if let Some(entry) = trace.values.get_mut(slot as usize) {
            *entry = Some(merged);
        }
    }
}
