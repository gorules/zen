use super::store::{Group, Origin, Store, View};
use super::{Host, Run};
use crate::compiled::content::Content;
use crate::compiled::graph::columnar::Admitted;
use crate::compiled::graph::plan::subgraphs::Subgraphs;
use crate::compiled::graph::plan::Plan;
use crate::compiled::graph::{ColumnarOutput, CompiledGraph, Kind};
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf};
use crate::compiled::output::OutputColumn;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Values};

impl<'a> Run<'_, 'a> {
    pub(super) fn assemble(store: Store<'a>, clean: bool, nested_rows: bool) -> ColumnarOutput<'a> {
        let rows = store.rows;
        let mut store = store;
        let mut groups = std::mem::take(&mut store.groups);
        groups.retain(|group| group.positions.as_ref().is_none_or(|p| !p.is_empty()));
        // Structural output masks can omit top-level nulls. An ending
        // that replaced an array with an object has already been reduced,
        // so its explicit nulls are data. Reconcile only mixed branches.
        let materialized = groups.iter().any(|g| g.materialized);
        if materialized && groups.len() > 1 {
            for group in groups.iter_mut().filter(|g| !g.materialized) {
                for (path, leaf, mask) in &mut group.leaves {
                    if path.contains('.') {
                        continue;
                    }
                    let mut bits = vec![0; rows.div_ceil(64)];
                    let mark = |row| {
                        if mask.as_ref().is_none_or(|m| Bits::get(m, row))
                            && !matches!(leaf.get(row), zen_expression::Variable::Null)
                        {
                            Bits::set(&mut bits, row, true);
                        }
                    };
                    match &group.positions {
                        Some(at) => at.iter().copied().for_each(mark),
                        None => (0..rows).for_each(mark),
                    }
                    *mask = Some(bits.into());
                }
            }
        }
        let finish = |leaf: &Leaf<'a>, presence: &Option<Rc<[u64]>>| match presence {
            None => leaf.clone(),
            Some(mask) => Leaf::masked(leaf.clone(), mask),
        };
        let columns: Vec<(Arc<str>, Leaf<'a>, Option<Rc<[u64]>>)> = match groups.as_slice() {
            [Group {
                positions: None,
                leaves,
                ..
            }] => leaves
                .iter()
                .map(|(path, leaf, presence)| {
                    (path.clone(), finish(leaf, presence), presence.clone())
                })
                .collect(),
            // Materialized subdecision results can be enumerated by the
            // caller. Each branch must keep its own output order.
            _ if nested_rows && groups.len() > 1 => {
                let mut values = vec![zen_expression::Variable::Null; rows];
                for group in groups {
                    let columns: Vec<_> = group
                        .leaves
                        .into_iter()
                        .map(|(path, leaf, presence)| {
                            let leaf = finish(&leaf, &presence);
                            (path, OutputColumn::planned(leaf, presence, materialized))
                        })
                        .collect();
                    if let Some(positions) = group.positions {
                        for &row in positions.iter() {
                            values[row] = OutputColumn::row(&columns, row);
                        }
                    } else {
                        for (row, value) in values.iter_mut().enumerate() {
                            *value = OutputColumn::row(&columns, row);
                        }
                    }
                }
                vec![(Arc::from(""), Leaf::Any(values.into()), None)]
            }
            _ => {
                let mut owner: Vec<Option<(usize, usize)>> = vec![None; rows];
                let mut reach: Vec<Vec<u64>> = Vec::with_capacity(groups.len());
                for (g, Group { positions, .. }) in groups.iter().enumerate() {
                    let mut bits = vec![0u64; rows.div_ceil(64)];
                    match positions {
                        Some(positions) => positions.iter().enumerate().for_each(|(i, &row)| {
                            owner[row] = Some((g, i));
                            Bits::set(&mut bits, row, true);
                        }),
                        None => (0..rows).for_each(|row| {
                            owner[row] = Some((g, row));
                            Bits::set(&mut bits, row, true);
                        }),
                    }
                    reach.push(bits);
                }
                // Index each branch once, keeping first-seen field order.
                // Retain only actual occurrences for sparse, disjoint outputs.
                let mut slots = ahash::HashMap::default();
                let mut paths: Vec<(Arc<str>, Vec<(usize, usize)>)> = Vec::new();
                for (group, branch) in groups.iter().enumerate() {
                    for (at, (path, _, _)) in branch.leaves.iter().enumerate() {
                        let slot = *slots.entry(path.as_ref()).or_insert_with(|| {
                            paths.push((path.clone(), Vec::new()));
                            paths.len() - 1
                        });
                        paths[slot].1.push((group, at));
                    }
                }
                paths
                    .into_iter()
                    .map(|(path, occurrences)| {
                        let mut sources: Vec<Origin<'_, 'a>> = vec![None; groups.len()];
                        for (group, at) in occurrences {
                            let (_, leaf, mask) = &groups[group].leaves[at];
                            sources[group].get_or_insert((leaf, mask));
                        }
                        if let Some(Some((first, _))) = sources.iter().find(|s| s.is_some()) {
                            if sources.iter().flatten().all(|(s, _)| s.same(first)) {
                                if sources.iter().all(|s| s.is_some_and(|(_, m)| m.is_none())) {
                                    return (path, (*first).clone(), None);
                                }
                                let mut combined = vec![0u64; rows.div_ceil(64)];
                                for (source, bits) in sources.iter().zip(&reach) {
                                    match source {
                                        None => {}
                                        Some((_, Some(mask))) => combined
                                            .iter_mut()
                                            .zip(bits.iter().zip(mask.iter()))
                                            .for_each(|(c, (b, m))| *c |= b & m),
                                        Some((_, None)) => {
                                            combined.iter_mut().zip(bits).for_each(|(c, b)| *c |= b)
                                        }
                                    }
                                }
                                let combined: Rc<[u64]> = combined.into();
                                return (
                                    path,
                                    Leaf::masked((*first).clone(), &combined),
                                    Some(combined),
                                );
                            }
                        }
                        let views: Vec<Option<View>> = sources
                            .iter()
                            .zip(&groups)
                            .map(|(source, Group { positions, .. })| {
                                source.map(|(leaf, presence)| {
                                    match (leaf.scatter_parts(), positions) {
                                        (Some((inner, at)), Some(positions))
                                            if Rc::ptr_eq(at, positions) =>
                                        {
                                            View {
                                                column: inner.column(),
                                                local: true,
                                                presence: presence.as_ref(),
                                                dict: inner.coded_dict(),
                                            }
                                        }
                                        _ => View {
                                            column: leaf.column(),
                                            local: false,
                                            presence: presence.as_ref(),
                                            dict: leaf.coded_dict(),
                                        },
                                    }
                                })
                            })
                            .collect();
                        let located = |row: usize| -> Option<(usize, &Column, usize)> {
                            let (g, i) = owner[row]?;
                            let view = views[g].as_ref()?;
                            if view.presence.is_some_and(|p| !Bits::get(p, row)) {
                                return None;
                            }
                            let at = if view.local { i } else { row };
                            view.column.valid(at).then_some((g, &view.column, at))
                        };
                        let cell = |row: usize| located(row).map(|(_, view, at)| (view, at));
                        let mut reached = vec![0u64; rows.div_ceil(64)];
                        for (row, owned) in owner.iter().enumerate() {
                            let held = owned.is_some_and(|(g, _)| {
                                views[g].as_ref().is_some_and(|view| {
                                    view.presence.is_none_or(|p| Bits::get(p, row))
                                })
                            });
                            Bits::set(&mut reached, row, held);
                        }
                        let reached: Rc<[u64]> = reached.into();
                        let done = |leaf: Leaf<'a>| {
                            (
                                path.clone(),
                                Leaf::masked(leaf, &reached),
                                Some(reached.clone()),
                            )
                        };
                        if let Some(array) = Self::coded_gather(rows, &views, &located) {
                            return done(Leaf::typed(array));
                        }
                        let family = |column: &Column| match column.values {
                            Values::Scaled { .. }
                            | Values::I64(_)
                            | Values::Dict {
                                values: Dictionary::Scaled { .. },
                                ..
                            } => 0u8,
                            Values::Bool { .. }
                            | Values::Dict {
                                values: Dictionary::Bool { .. },
                                ..
                            } => 1,
                            Values::Text { .. }
                            | Values::Utf8 { .. }
                            | Values::Dict {
                                values: Dictionary::Text { .. },
                                ..
                            } => 2,
                            _ => 3,
                        };
                        let families: Vec<u8> = views
                            .iter()
                            .flatten()
                            .map(|view| family(&view.column))
                            .collect();
                        let common = families
                            .first()
                            .copied()
                            .filter(|f| families.iter().all(|x| x == f));
                        if let Some(array) = Self::typed_gather(rows, common, &cell) {
                            return done(Leaf::typed(array));
                        }
                        let mut builder = ColumnBuilder::with_capacity(rows);
                        for row in 0..rows {
                            match cell(row) {
                                Some((view, at)) => builder.push_cell(view, at),
                                None => builder.push_null(),
                            }
                        }
                        done(Leaf::typed(builder.finish()))
                    })
                    .collect()
            }
        };
        ColumnarOutput {
            rows,
            columns: columns
                .into_iter()
                .map(|(path, leaf, presence)| {
                    (
                        path,
                        OutputColumn::planned(
                            match clean {
                                true => CompiledGraph::cleaned(&leaf),
                                false => leaf,
                            },
                            presence,
                            materialized,
                        ),
                    )
                })
                .collect(),
            errors: store.errors.take(),
            paths: crate::compiled::diagnostics::Paths {
                laned: store.laned,
                hosted: 0,
            },
            traces: None,
        }
    }
}

impl CompiledGraph {
    fn request_data<'a>(columns: &Columns<'a>) -> super::trace::Source<'a> {
        use crate::compiled::graph::data::{Data, Layer};
        use crate::compiled::leaf::Mask;
        use zen_expression::Variable;
        let rows = columns.rows;
        let scalars = |values: &[Variable]| {
            values.iter().all(|value| {
                !matches!(
                    value,
                    Variable::Array(_) | Variable::Object(_) | Variable::Dynamic(_)
                )
            })
        };
        let scalar = |column: &Column<'a>| match column.values {
            Values::List { .. } => false,
            Values::Any(values) => scalars(values),
            Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => scalars(values),
            _ => true,
        };
        let paths: Arc<[Arc<str>]> = columns.iter().map(|(path, _)| Arc::from(*path)).collect();
        let leaves: Vec<Leaf<'a>> = columns
            .iter()
            .map(|(_, column)| match scalar(column) {
                true => Leaf::input(*column, rows),
                false => Leaf::Any((0..rows).map(|row| column.variable(row)).collect()),
            })
            .collect();
        let present: Vec<Option<Vec<u64>>> = columns
            .iter()
            .map(|(_, column)| match column.validity {
                None => None,
                Some(_) => {
                    let bits = Bits::of(rows, |row| {
                        column.valid(row) || !matches!(column.variable(row), Variable::Null)
                    });
                    (0..rows).any(|row| !Bits::get(&bits, row)).then_some(bits)
                }
            })
            .collect();
        let masks = present.iter().any(Option::is_some).then(|| {
            present
                .into_iter()
                .map(|bits| Mask::Bits(bits.unwrap_or_else(|| Bits::ones(rows)).into()))
                .collect()
        });
        let all: Rc<[usize]> = (0..rows).collect();
        super::trace::Source::Derived {
            data: Rc::new(Data::record(&all, Layer::new(paths, leaves, masks), None)),
        }
    }

    pub(super) fn shared_rows(columns: &Columns<'_>) -> Rc<[zen_expression::Variable]> {
        use zen_expression::Variable;
        use zen_types::symbol::Symbol;
        let shapes: Vec<(Box<[Symbol]>, bool)> = columns
            .iter()
            .map(|(path, column)| {
                let nested = matches!(column.values, Values::Any(_))
                    && columns
                        .iter()
                        .any(|(other, _)| zen_types::path::DotPath::under(other, path));
                (path.split('.').map(Symbol::from).collect(), nested)
            })
            .collect();
        (0..columns.rows)
            .map(|row| {
                let object = Variable::empty_object();
                for ((_, column), (segments, nested)) in columns.iter().zip(&shapes) {
                    let column = column.resolved();
                    let value = match nested {
                        true => column.variable(row).depth_clone(usize::MAX),
                        false => column.variable(row),
                    };
                    if !matches!(value, Variable::Null) || column.valid(row) {
                        Self::shared_insert(&object, segments, value);
                    }
                }
                object
            })
            .collect()
    }

    fn flat_scalars(columns: &Columns<'_>) -> bool {
        columns
            .iter()
            .all(|(path, column)| !path.contains('.') && !matches!(column.values, Values::Any(_)))
    }

    fn shared_insert(
        target: &zen_expression::Variable,
        segments: &[zen_types::symbol::Symbol],
        value: zen_expression::Variable,
    ) {
        use zen_expression::Variable;
        let Some((last, head)) = segments.split_last() else {
            return;
        };
        let mut current = target.shallow_clone();
        for part in head {
            let Variable::Object(object) = &current else {
                return;
            };
            let existing = object.borrow().get(part).map(Variable::shallow_clone);
            let next = match existing {
                Some(existing) => existing,
                None => {
                    let created = Variable::empty_object();
                    object
                        .borrow_mut()
                        .insert(part.clone(), created.shallow_clone());
                    created
                }
            };
            current = next;
        }
        if let Variable::Object(object) = current {
            object.borrow_mut().insert(last.clone(), value);
        }
    }

    fn plan_traces<'a>(
        &self,
        extensions: &NodeHandlerExtensions,
        columns: &Columns<'_>,
        trace: super::PlanTrace<'a>,
        output: &ColumnarOutput<'_>,
    ) -> crate::compiled::trace::TraceBatch<'a> {
        let rows = columns.rows;
        let mut traces = crate::compiled::trace::batch::Traces::new(
            self.template().clone(),
            self.steps.len(),
            rows,
        );
        traces.events = trace.events;
        let requests = match trace.source {
            super::trace::Source::Rows { requests, .. } => {
                crate::compiled::trace::Requests::Owned(requests)
            }
            super::trace::Source::Derived { data } => {
                traces.derived = true;
                crate::compiled::trace::Requests::derived(data)
            }
        };
        let failures: Vec<Option<(Arc<str>, String)>> = (0..rows)
            .map(|row| match output.errors.get(row)?.as_deref()? {
                crate::EvaluationError::NodeError {
                    node_id, source, ..
                } => Some((node_id.clone(), source.to_string())),
                _ => None,
            })
            .collect();
        crate::compiled::trace::TraceBatch::with_failures(
            traces,
            requests,
            Vec::new(),
            failures,
            &extensions.context,
        )
    }
}

impl Plan {
    pub async fn evaluate<'a>(
        &self,
        graph: &CompiledGraph,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: crate::compiled::input::Input<'a, '_, '_>,
        admitted: Admitted<'a>,
        traced: bool,
        receiver: Option<crate::compiled::graph::plan::Receiver<'_>>,
    ) -> PlanOutcome<'a> {
        let columns = input.columns;
        let given = input.originals;
        let Admitted { failures, dated } = admitted;
        let indexes: Vec<usize> = dated.iter().map(|(index, _)| *index).collect();
        let parents = receiver.as_ref().map(|r| r.parents);
        let subgraphs = match (Subgraphs::wanted(graph), receiver.and_then(|r| r.links)) {
            (false, _) => None,
            (true, Some(links)) => Some(links.clone()),
            (true, None) => Some(Arc::new(
                Box::pin(Subgraphs::resolve(graph, extensions)).await,
            )),
        };
        let Some((layout, root)) = self.root(
            graph,
            columns,
            subgraphs.as_ref(),
            &indexes,
            extensions.depth == 0,
        ) else {
            return PlanOutcome::Refused(Arc::from("overlapping input columns"));
        };
        let root = match root.as_ref() {
            Ok(root) => root,
            Err(refusal) => return PlanOutcome::Refused(Arc::from(refusal.to_string())),
        };
        let top = parents.is_none() && extensions.depth == 0;
        if top {
            crate::compiled::trace::count_run();
        }
        // Bind loaders and validate inputs once, outside the tile loop.
        // Opaque calls may observe execution order across rows. Batched
        // traces use a single TraceBatch as their public response.
        if top
            && columns.rows > crate::compiled::vm::WIDTH
            && (!traced || given.is_none())
            && failures.is_empty()
            && dated.is_empty()
            && !root.nested.shared_writes
            && Subgraphs::independent(graph, subgraphs.as_deref())
        {
            if let Some(tiles) = crate::compiled::vm::tiles(columns, input.context) {
                let mut parts = Vec::new();
                let mut start = 0;
                for (tile, selection) in tiles {
                    let scoped = extensions.scoped(selection.context);
                    let originals = given.map(|rows| &rows[start..start + tile.rows]);
                    parts.push(
                        Self::run_function(
                            graph,
                            content,
                            &scoped,
                            &layout,
                            root,
                            &tile,
                            originals,
                            Admitted::default(),
                            traced,
                            None,
                        )
                        .await,
                    );
                    start += tile.rows;
                }
                return PlanOutcome::Done(ColumnarOutput::concatenate(parts));
            }
        }
        PlanOutcome::Done(
            Self::run_function(
                graph,
                content,
                extensions,
                &layout,
                root,
                columns,
                given,
                Admitted { failures, dated },
                traced,
                parents,
            )
            .await,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_function<'a>(
        graph: &CompiledGraph,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        layout: &super::Layout,
        root: &Arc<super::SegPlan>,
        columns: &Columns<'a>,
        given: Option<&[zen_expression::Variable]>,
        admitted: Admitted<'a>,
        traced: bool,
        parents: Option<super::Parents<'_>>,
    ) -> ColumnarOutput<'a> {
        let whole = given.is_some();
        let top = parents.is_none() && extensions.depth == 0;
        let Admitted { failures, dated } = admitted;
        let plain = dated.is_empty();
        let opaque = root.pool.opaque();
        // Host calls can observe aliases, and a merge treats a shared
        // receiver differently from two equal snapshots (notably for nulls).
        // Reuse snapshots only when no operation can observe their identity.
        let read_only = top && !root.nested.shared_writes;
        let share_snapshots = read_only && !opaque && !root.pool.structural();
        let mut store = Store::new(root, columns, dated);
        for (row, error) in failures {
            store.errors.set(row, error);
        }
        let mut run = Run {
            graph,
            layout,
            read_only,
            share_snapshots,
            runner: CompiledGraph::RUNNER
                .with_borrow_mut(std::mem::take)
                .with_graph_inputs(root.nested.shared_writes, traced),
            host: Host {
                content,
                extensions,
            },
            store,
            failures: Vec::new(),
            shreds: Vec::new(),
            parents,
            trace: traced.then(|| {
                let overlapping = root.nested.shared_writes
                    || graph.compiled_steps().any(|step| {
                        matches!(
                            &step.kind,
                            Kind::Node {
                                body: crate::compiled::graph::Body::Expression {
                                    overlapping: true,
                                    ..
                                },
                                ..
                            }
                        )
                    });
                let hosted_rows = opaque || graph.compiled_steps().any(|step| step.nodes);
                let lazy = !overlapping && !hosted_rows;
                let source = match (given, lazy && plain, plain) {
                    (Some(given), _, plain) => super::trace::Source::Rows {
                        requests: if parents.is_some() && root.nested.shared_writes {
                            // A child writes into the parent's row. Snapshot
                            // the request before the first child runs.
                            given
                                .iter()
                                .map(zen_expression::Variable::deep_clone)
                                .collect()
                        } else {
                            given.into()
                        },
                        shared: plain,
                    },
                    (None, true, _) => CompiledGraph::request_data(columns),
                    (None, false, plain) => super::trace::Source::Rows {
                        requests: CompiledGraph::shared_rows(columns),
                        shared: plain
                            && (root.nested.shared_writes || CompiledGraph::flat_scalars(columns)),
                    },
                };
                let mut trace = super::PlanTrace::new(graph.steps.len(), source, lazy);
                trace.aliased = overlapping;
                Box::new(trace)
            }),
            whole,
            nested: false,
        };
        if run.trace.is_some() || run.store.errors.generation() < run.store.rows {
            run.execute(root.clone()).await;
        }
        let Run {
            runner,
            store,
            trace,
            ..
        } = run;
        CompiledGraph::RUNNER.with_borrow_mut(|slot| *slot = runner);
        let rows = store.rows;
        let output = Run::assemble(store, extensions.depth == 0, whole && extensions.depth > 0);
        let output = match (traced, trace) {
            (true, Some(trace)) if trace.refused.is_some() => {
                if std::env::var("ZEN_TRACE_COLUMNAR_DEBUG").is_ok_and(|v| v != "0") {
                    eprintln!("plan not traced: {}", trace.refused.unwrap_or_default());
                }
                crate::compiled::trace::count_columnar(false, rows);
                output
            }
            (true, Some(trace)) => {
                if top {
                    crate::compiled::trace::count_columnar(true, rows);
                }
                let batch = graph.plan_traces(extensions, columns, *trace, &output);
                output.traced(batch)
            }
            _ => output,
        };
        output
    }
}

pub(crate) enum PlanOutcome<'a> {
    Refused(Arc<str>),
    Done(ColumnarOutput<'a>),
}
