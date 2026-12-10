use super::store::{Columned, Shaped, Store};
use super::Run;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::{LaneOp, Op, Program, SegPlan};
use crate::compiled::graph::schedule::End;
use crate::compiled::graph::{Body, CompiledGraph, Kind};
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::trace::batch::{BatchEvent, Cols, Encoding, Facts, Value};
use crate::compiled::trace::collect::{Fact, Slot};
use crate::compiled::trace::record::{KernelFacts, Probe};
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
) -> Option<(Rc<[Variable]>, Vec<Fact>)> {
    let trace = trace.as_mut()?;
    let at = trace.hosted.iter().position(|h| h.node == node)?;
    let hosted = trace.hosted.swap_remove(at);
    let walked = hosted.walked.len() == hosted.at.len();
    let picked: Vec<Option<usize>> = rows
        .iter()
        .map(|row| hosted.at.binary_search(row).ok())
        .collect();
    let values = picked
        .iter()
        .map(|at| at.map_or(Variable::Null, |at| hosted.values[at].clone()))
        .collect();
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
    values: Rc<[Variable]>,
    walked: Vec<Fact>,
}
pub(super) type Groups = [(Vec<u64>, Option<Rc<[usize]>>)];

enum Own<'o, 'a> {
    Values(&'o Rc<[Variable]>),
    Columns(&'o Columned<'a>),
}

pub(crate) enum Source<'a> {
    Rows {
        requests: Rc<[Variable]>,
        shared: bool,
    },
    Derived {
        data: Rc<Data<'a>>,
        reserved: crate::compiled::trace::batch::Reserved<'a>,
    },
}

pub(crate) struct PlanTrace<'a> {
    pub(crate) events: Vec<BatchEvent<'a>>,
    kernels: Vec<(NodeIndex, Option<Rc<[usize]>>, KernelFacts)>,
    probe: Option<Rc<Probe>>,
    hosted: Vec<Hosted>,
    times: Vec<(NodeIndex, u64)>,
    values: Vec<Option<Rc<Data<'a>>>>,
    pub(crate) source: Source<'a>,
    lazy: bool,
    pub(crate) aliased: bool,
    pub(crate) reserved: bool,
    pub(crate) refused: Option<&'static str>,
}

impl<'a> PlanTrace<'a> {
    pub(crate) fn new(slots: usize, source: Source<'a>, lazy: bool) -> Self {
        Self {
            events: Vec::new(),
            kernels: Vec::new(),
            probe: None,
            hosted: Vec::new(),
            times: Vec::new(),
            values: vec![None; slots],
            source,
            lazy,
            aliased: true,
            reserved: false,
            refused: None,
        }
    }

    fn refuse(&mut self, reason: &'static str) {
        self.refused.get_or_insert(reason);
    }

    pub(super) fn settle(&mut self) {
        self.kernels.clear();
        self.hosted.clear();
        self.times.clear();
    }

    fn piece(&self, slot: Slot, rows: &Rc<[usize]>) -> Option<Rc<Data<'a>>> {
        let piece = self.values.get(slot as usize)?.as_ref()?;
        match Rc::ptr_eq(&piece.rows, rows) || piece.rows == *rows {
            true => Some(piece.clone()),
            false => Some(Rc::new(Data::gather(std::slice::from_ref(piece), rows))),
        }
    }

    fn input(&self, parents: &[NodeIndex], rows: &Rc<[usize]>) -> Rc<Data<'a>> {
        let mut held: Vec<Slot> = parents
            .iter()
            .map(|parent| parent.index() as Slot)
            .filter(|slot| matches!(self.values.get(*slot as usize), Some(Some(_))))
            .collect();
        held.dedup();
        let mut gathered: Vec<Rc<Data<'a>>> = held
            .into_iter()
            .filter_map(|slot| self.piece(slot, rows))
            .collect();
        if let [single] = gathered.as_slice() {
            if single.single() {
                return gathered.swap_remove(0);
            }
        }
        Rc::new(Data::merged(
            rows,
            gathered.iter().map(|piece| piece.copied()).collect(),
        ))
    }
}

impl<'a> Run<'_, 'a> {
    pub(super) fn traced_op(
        &mut self,
        seg: &SegPlan,
        op: &Op,
        positions: Option<&Rc<[usize]>>,
    ) -> bool {
        match op {
            Op::Lane(_) | Op::Table(_) | Op::Loop { .. } => {
                self.traced_unit(seg, op, positions);
                true
            }
            _ => false,
        }
    }

    fn positions(ran: &[usize], rows: &[usize]) -> Option<Vec<usize>> {
        let mut at = ran.iter().enumerate();
        rows.iter()
            .map(|row| at.find(|(_, r)| *r == row).map(|(i, _)| i))
            .collect()
    }

    fn refuse(&mut self, reason: &'static str) {
        if let Some(trace) = self.trace.as_mut() {
            trace.refuse(reason);
        }
    }

    pub(super) fn probe(&self) -> Option<Rc<Probe>> {
        self.trace.as_ref()?.probe.clone()
    }

    pub(super) fn entries_ran(&self, op: &LaneOp, leaves: Vec<Leaf<'a>>) {
        let Some(probe) = self.probe() else {
            return;
        };
        let Some(Kind::Node {
            body: Body::Expression { entries, .. },
            ..
        }) = self.graph.step_at(op.node).map(|step| &step.kind)
        else {
            return;
        };
        let kept: &[(Arc<str>, Arc<str>)] = match &op.own {
            Some(own) => &own.entries,
            None => entries,
        };
        if kept.len() != leaves.len() {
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
        if let Some(trace) = self.trace.as_mut() {
            trace.hosted.push(Hosted {
                node,
                at: at.into(),
                values: match trace.aliased {
                    true => output
                        .materialized()
                        .iter()
                        .map(Variable::deep_clone)
                        .collect(),
                    false => output.materialized(),
                },
                walked,
            });
        }
    }

    pub(super) fn timed_rows(&mut self, node: NodeIndex, start: Instant) {
        if let Some(trace) = self.trace.as_mut() {
            trace.times.push((node, start.elapsed().as_nanos() as u64));
        }
    }

    fn traced_unit(&mut self, seg: &SegPlan, op: &Op, positions: Option<&Rc<[usize]>>) {
        let node = match op {
            Op::Lane(lane) => lane.node,
            Op::Table(table) => table.node,
            Op::Loop { node, .. } => *node,
            _ => {
                self.unit(seg, op, positions);
                return;
            }
        };
        let start = Instant::now();
        let probe = Probe::new(
            self.graph
                .step_at(node)
                .is_some_and(CompiledGraph::wants_fields),
        );
        if let Some(trace) = self.trace.as_mut() {
            trace.probe = Some(probe.clone());
        }
        match op {
            Op::Lane(lane) => self.lane(seg, lane, positions, true),
            Op::Table(table) => self.table(seg, table, positions),
            Op::Loop {
                node,
                list,
                out,
                nodes,
            } => self.looped(seg, *node, *list, *out, nodes, positions),
            _ => {}
        }
        let ns = start.elapsed().as_nanos() as u64;
        let field = matches!(op, Op::Lane(lane) if matches!(lane.program, Program::Field));
        if let Some(trace) = self.trace.as_mut() {
            trace.probe = None;
            trace.times.push((node, ns));
            if !field {
                trace
                    .kernels
                    .push((node, positions.cloned(), probe.finish()));
            }
        }
    }

    fn captured(&self, shape: &Shaped<'a>, rows: &[usize]) -> Rc<[Variable]> {
        match rows.len() == self.store.rows {
            true => Store::objects(shape, self.store.rows).into(),
            false => rows.iter().map(|&row| Store::object(shape, row)).collect(),
        }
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
        for (index, event) in seg.segment.events.iter().enumerate() {
            let Some(step) = graph.step_at(event.node) else {
                continue;
            };
            let rows = Self::event_rows(&live, &failed, index);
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
            let ns = trace
                .times
                .iter()
                .filter(|(n, _)| *n == event.node)
                .map(|(_, ns)| *ns)
                .sum();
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
            let parents: Box<[Slot]> = event.parents.iter().map(|p| p.index() as Slot).collect();
            if let Some((failing, facts)) = failing {
                trace.events.push(BatchEvent {
                    slot,
                    parents: parents.clone(),
                    rows: failing,
                    input: !matches!(step.kind, Kind::Input),
                    output: Some(Value::Null),
                    ns,
                    facts,
                    encoding: Encoding::Null,
                });
            }
            if rows.is_empty() {
                continue;
            }
            let (input, values, output, facts, encoding) = match &step.kind {
                Kind::Input => {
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
                            rows.iter()
                                .map(|&row| requests.get(row).cloned().unwrap_or(Variable::Null))
                                .collect(),
                        )),
                        Source::Rows { shared: false, .. } => {
                            let Some(view) = seg
                                .views
                                .iter()
                                .rev()
                                .find(|(n, _)| *n == event.node)
                                .map(|(_, v)| v.clone())
                            else {
                                self.refuse("node without a view");
                                return;
                            };
                            let shape = self.store.shape(seg, &view);
                            Rc::new(Data::plain(rows.clone(), self.captured(&shape, &rows)))
                        }
                    };
                    (
                        false,
                        values.clone(),
                        Value::Data(values),
                        Facts::None,
                        Encoding::Request,
                    )
                }
                Kind::Output => {
                    let values = trace.input(&event.parents, &rows);
                    (true, values, Value::Null, Facts::None, Encoding::Null)
                }
                Kind::Node { .. } if !seg.results.iter().any(|(n, _)| *n == event.node) => {
                    self.refuse("plan hosts the node row by row");
                    return;
                }
                Kind::Node { transform, body } => {
                    let Some(own) = seg
                        .results
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == event.node)
                        .map(|(_, v)| v.clone())
                    else {
                        self.refuse("node without its own view");
                        return;
                    };
                    let shape = self.store.shape(seg, &own);
                    let Some(trace) = self.trace.as_ref() else {
                        return;
                    };
                    let input = trace.input(&event.parents, &rows);
                    let columned = match trace.lazy {
                        true => Store::columned(&shape, &rows, total)
                            .filter(|columned| !(transform.pass_through && columned.nulls)),
                        false => None,
                    };
                    let touched = graph.template().touched(slot).is_some();
                    let keys =
                        |facts: &Facts| match (facts, transform.pass_through, transform.looped) {
                            (Facts::Results((keys, _)), false, false) => {
                                let prefix = transform.output_path.as_deref();
                                Some(
                                    keys.iter()
                                        .map(|key| match prefix {
                                            Some(prefix) => format!("{prefix}.{key}"),
                                            None => key.to_string(),
                                        })
                                        .collect::<Vec<String>>(),
                                )
                            }
                            _ => None,
                        };
                    match columned {
                        Some(columned) => {
                            let layer = columned.layer(&rows, total);
                            let facts = match self.facts(
                                step,
                                event,
                                body,
                                transform.looped,
                                kernel,
                                &rows,
                                Own::Columns(&columned),
                            ) {
                                Ok(facts) => facts,
                                Err(reason) => {
                                    self.refuse(reason);
                                    return;
                                }
                            };
                            let values = Rc::new(match transform.pass_through {
                                false => Data::record(&rows, layer, None),
                                true => input.layered(layer),
                            });
                            let complete = keys(&facts).map(|paths| {
                                let exact: Vec<Option<usize>> =
                                    paths.iter().map(|path| columned.at(path)).collect();
                                match exact.iter().all(Option::is_some) {
                                    true => rows
                                        .iter()
                                        .map(|&row| {
                                            exact.iter().flatten().all(|&index| {
                                                Bits::get(&columned.present[index], row)
                                            })
                                        })
                                        .collect::<Rc<[bool]>>(),
                                    false => self
                                        .captured(&shape, &rows)
                                        .iter()
                                        .map(|o| paths.iter().all(|p| o.dot(p).is_some()))
                                        .collect(),
                                }
                            });
                            let encoding = match (transform.pass_through, touched, complete) {
                                (false, _, Some(complete)) => Encoding::Results(complete),
                                (false, _, None) => Encoding::Checked(false),
                                (true, true, _) => Encoding::Touched(Some(input.clone())),
                                (true, false, _) => Encoding::Checked(true),
                            };
                            (true, values.clone(), Value::Data(values), facts, encoding)
                        }
                        None => {
                            let own = self.captured(&shape, &rows);
                            let values: Rc<[Variable]> = match transform.pass_through {
                                false => own.clone(),
                                true => input
                                    .materialized()
                                    .iter()
                                    .zip(own.iter())
                                    .map(|(before, own)| before.clone().merge_clone(own))
                                    .collect(),
                            };
                            let facts = match self.facts(
                                step,
                                event,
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
                            let complete = keys(&facts).map(|paths| {
                                own.iter()
                                    .map(|o| paths.iter().all(|p| o.dot(p).is_some()))
                                    .collect::<Rc<[bool]>>()
                            });
                            let encoding = match (transform.pass_through, touched, complete) {
                                (false, _, Some(complete)) => Encoding::Results(complete),
                                (false, _, None) => Encoding::Checked(false),
                                (true, true, _) => Encoding::Touched(None),
                                (true, false, _) => Encoding::Checked(true),
                            };
                            let output = Rc::new(Data::plain(rows.clone(), values));
                            (true, output.clone(), Value::Data(output), facts, encoding)
                        }
                    }
                }
                Kind::Switch { .. } | Kind::Fail(_) => continue,
                Kind::Host(_) => {
                    let Some((values, facts)) = hosted_partial(&mut self.trace, event.node, &rows)
                    else {
                        self.refuse("hosted node");
                        return;
                    };
                    let output = Rc::new(Data::plain(rows.clone(), values));
                    (
                        true,
                        output.clone(),
                        Value::Data(output),
                        Facts::Rows(facts),
                        Encoding::Checked(false),
                    )
                }
            };
            let Some(trace) = self.trace.as_mut() else {
                return;
            };
            trace.events.push(BatchEvent {
                slot,
                parents,
                rows: rows.clone(),
                input,
                output: Some(output),
                ns,
                facts,
                encoding,
            });
            if let Some(entry) = trace.values.get_mut(slot as usize) {
                *entry = Some(values);
            }
        }
        if let Some(trace) = self.trace.as_mut() {
            trace.settle();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn facts(
        &self,
        step: &crate::compiled::graph::Step,
        event: &crate::compiled::graph::schedule::Execute,
        body: &Body,
        looped: bool,
        kernel: Option<KernelFacts>,
        rows: &Rc<[usize]>,
        own: Own<'_, 'a>,
    ) -> Result<Facts<'a>, &'static str> {
        let count = rows.len();
        let reason = match (looped, body) {
            (true, _) => match kernel {
                Some(kernel) => {
                    let slot = event.node.index() as Slot;
                    let inner = CompiledGraph::loop_body(step);
                    match kernel.loop_facts(self.graph.template(), slot, rows, inner) {
                        Ok(facts) => return Ok(facts),
                        Err(reason) => reason,
                    }
                }
                None => "evaluated outside the batch kernels",
            },
            (false, Body::Expression { entries, .. }) => {
                let named = CompiledGraph::named_results(step);
                let keys: Arc<[Arc<str>]> = match &named {
                    Some(named) => named.clone(),
                    None => entries.iter().map(|(key, _)| key.clone()).collect(),
                };
                let captured = match (&named, kernel) {
                    (Some(_), _) => None,
                    (None, Some(kernel)) => match kernel.entry_facts(count) {
                        Ok(captured) if captured.len() == keys.len() => Some(captured),
                        Ok(_) => return Err("expression results not captured"),
                        Err(reason) => return Err(reason),
                    },
                    (None, None) => return Err("evaluated outside the batch kernels"),
                };
                if let Some(captured) = &captured {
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
                let prefix = match &step.kind {
                    Kind::Node { transform, .. } => transform.output_path.clone(),
                    _ => None,
                };
                let path = |key: &Arc<str>| match &prefix {
                    Some(prefix) => format!("{prefix}.{key}"),
                    None => key.to_string(),
                };
                fn dotted<'x>(values: &Rc<[Variable]>, path: &str) -> Leaf<'x> {
                    Leaf::Any(
                        values
                            .iter()
                            .map(|o| o.dot(path).unwrap_or(Variable::Null))
                            .collect(),
                    )
                }
                let leaves = match &own {
                    Own::Values(values) => {
                        Cols::Owned(keys.iter().map(|key| dotted(values, &path(key))).collect())
                    }
                    Own::Columns(columned) => {
                        let total = self.store.rows;
                        let mut whole: Option<Rc<[Variable]>> = None;
                        let exact: Vec<Option<usize>> =
                            keys.iter().map(|key| columned.at(&path(key))).collect();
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
                                keys.iter()
                                    .zip(&exact)
                                    .map(|(key, exact)| match exact {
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
                                                    Data::record(
                                                        rows,
                                                        columned.layer(rows, total),
                                                        None,
                                                    )
                                                    .materialized()
                                                }),
                                                &path(key),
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
                return Ok(Facts::Results((keys, leaves)));
            }
            (false, Body::Table(table)) => {
                let slot = event.node.index() as Slot;
                let (first, derived) = (table.first_hit(), CompiledGraph::derived_refs(step));
                let template = self.graph.template();
                let facts =
                    kernel.map(|kernel| kernel.table_facts(template, slot, first, derived, count));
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
        groups: &Groups,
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
        let Some(trace) = self.trace.as_mut() else {
            return;
        };
        let merged = trace.input(parents, &rows);
        trace.events.push(BatchEvent {
            slot,
            parents: parents.iter().map(|p| p.index() as Slot).collect(),
            rows: rows.clone(),
            input: true,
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
