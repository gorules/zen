use super::*;
use crate::model::{DecisionContent, GraphContent};

// The loader is observable. Coalesce a run only after each logical call
// returned the same immutable graph. No key cache crosses loader calls.
struct Resolved {
    source: Arc<GraphContent>,
    plan: Arc<Program>,
    pure: bool,
    projections: bool,
}
impl Resolved {
    async fn prepare(
        source: Arc<GraphContent>,
        key: &Name,
        cx: &mut Context<'_>,
    ) -> Result<Self, String> {
        let host = cx.host.expect("graph extensions");
        let children = cx.children.expect("graph extensions");
        let prepare = async {
            cx.observe(|d| d.child_preparations += 1);
            Program::link_graph(
                source.clone(),
                host.loader.clone(),
                host.custom_node.clone(),
                host.http_handler.clone(),
                cx.steps,
                Some(key.clone()),
            )
            .await
        };
        let content = DecisionContent::Graph(source.clone());
        let plan = children
            .get(key, &content, &host.loader, prepare)
            .await
            .map_err(|e| e.to_string())?;
        let Body::Graph(g) = &plan.body else {
            unreachable!()
        };
        let direct = |op: &Op| {
            matches!(
                op,
                Op::Input(None) | Op::Output(None) | Op::Assign(_) | Op::Switch(_)
            )
        };
        let mut nodes = g.nodes.iter();
        let pure = nodes.all(|n| !n.ordered_items && direct(&n.op));
        // An item failure prevents loading later items of that parent.
        // Only simple direct reads on a record can continue without a barrier.
        let projections = pure
            && g.straight
            && g.nodes.iter().all(|n| {
                n.each.is_none()
                    && n.select.is_none()
                    && match &n.op {
                        Op::Input(None) | Op::Output(None) => true,
                        Op::Assign(list) => list.iter().all(|a| {
                            !a.source.uses_dollar
                                && plan.code[a.source.id.0].as_ref().is_ok_and(|code| {
                                    code.facts.literal.as_ref().is_some()
                                        || code.facts.projection.is_some_and(|s| {
                                            code.slots()[s].parent == Slot::ROOT
                                                && matches!(code.slots()[s].step, Step::Field(_))
                                        })
                                })
                        }),
                        _ => false,
                    }
            });
        Ok(Self {
            source,
            plan,
            pure,
            projections,
        })
    }
}

impl Frame<'_> {
    pub(super) async fn dynamic(
        &mut self,
        node: &Node,
        key: &Name,
        rows: &[usize],
        offsets: Option<&[usize]>,
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        let loader = &cx.host.expect("graph extensions").loader;
        let mut pending = Vec::new();
        let mut current: Option<Resolved> = None;
        let mut end = 0;
        let mut skip = 0;
        let mut opened = false;
        for &r in rows {
            if r < skip {
                continue;
            }
            let begins = offsets.is_none() || r >= end;
            if let Some(o) = offsets {
                if begins {
                    cx.leave(opened);
                    opened = false;
                    end = o[o.partition_point(|&i| i <= r)]
                }
            }
            if depth + 1 >= cx.options.max_depth {
                self.fail(
                    r,
                    node.error(EvaluationError::DepthLimitExceeded.to_string()),
                );
                skip = end;
                continue;
            }
            // One request sees one version of the child.
            if begins {
                let result = loader
                    .load(key)
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|m| {
                        m.into_graph_arc().ok_or_else(|| {
                            format!("sub-decision '{key}' is a policy, expected graph")
                        })
                    });
                let same = match (&current, &result) {
                    (Some(child), Ok(source)) if Arc::ptr_eq(&child.source, source) => {
                        child.pure || child.plan.links.current(loader).await
                    }
                    _ => false,
                };
                if !same {
                    if let Some(child) = &current {
                        self.invoke(node, child, &pending, depth, cx).await;
                        pending.clear();
                    }
                    let prepared = match result {
                        Ok(source) => Resolved::prepare(source, key, cx).await,
                        Err(err) => Err(err),
                    };
                    match prepared {
                        Ok(child) => current = Some(child),
                        Err(err) => {
                            self.fail(r, node.error(err));
                            skip = end;
                            continue;
                        }
                    }
                }
            }
            let child = current.as_ref().expect("resolved graph");
            if !child.pure && offsets.is_some() && !opened {
                opened = cx.enter(true)
            }
            pending.push(r);
            if !child.pure
                || (r + 1 < end
                    && !(child.projections
                        && self
                            .data
                            .at(node.each.map_or(node.arg, |e| e.item), r)
                            .is_record()))
            {
                self.invoke(node, child, &pending, depth, cx).await;
                pending.clear();
                if !self.live(r) {
                    skip = end
                }
            }
        }
        if let Some(child) = current {
            self.invoke(node, &child, &pending, depth, cx).await
        }
        cx.leave(opened);
    }

    async fn invoke(
        &mut self,
        node: &Node,
        child: &Resolved,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        if rows.is_empty() {
            return;
        }
        let plan = &child.plan;
        let Body::Graph(g) = &plan.body else {
            unreachable!()
        };
        let mut out = self.data.buffer();
        let mut f = Frame::new(&plan.slots);
        f.start_child(rows.len(), cx);
        f.descend(self, rows.iter().copied(), cx);
        let from = node.each.map_or(node.arg, |e| e.item);
        // Resolved plans borrow the caller's live view until this invocation
        // returns. Resolve mutable aliases before crossing a host boundary.
        if child.pure && !cx.mutable {
            let view = self.data.view(from);
            let selected = if rows.len() == view.len() {
                view
            } else {
                view.select(rows)
            };
            f.data.bind_view(Slot::ROOT, selected);
        } else {
            let mut out = f.data.buffer();
            out.collect_typed(rows.len(), |i| self.data.at(from, rows[i]));
            f.publish(Slot::ROOT, out);
        }
        let parent = cx.history.filter(|_| g.history).map(|view| history::Rows {
            last: Default::default(),
            view,
            data: &self.data,
            rows,
        });
        if !child.pure || cx.mutable {
            cx.observe(|d| d.records += rows.len())
        }
        let domain: Vec<_> = (0..rows.len()).collect();
        let opened = cx.enter(!child.pure);
        let mut realm = None;
        let mut inner = Context {
            evaluation: cx.evaluation,
            history: parent.as_ref().map(|h| h as &dyn history::History),
            code: &plan.code,
            mutable: plan.isolate,
            steps: cx.steps,
            host: plan.host.as_ref(),
            children: cx.children,
            request: &mut cx.request.as_ref().map(|req| {
                plan.host
                    .as_ref()
                    .expect("child extensions")
                    .extensions(req.function_runtime.clone(), cx.evaluation)
            }),
            options: cx.options,
            realm: &mut realm,
            metrics: cx.metrics.as_deref_mut(),
            journal: cx.journal.as_deref_mut(),
        };
        Box::pin(f.graph(g, &domain, depth + 1, &mut inner)).await;
        drop(inner);
        cx.leave(opened);
        let dst = out.values();
        for (i, &r) in rows.iter().enumerate() {
            if cx.options.trace {
                let trace = &mut self.traces[r];
                trace.open_call(&node.model.id);
                trace.append(std::mem::take(&mut f.traces[i]));
                trace.close_call(&node.model.id)
            }
            if f.errors[i].is_some() {
                dst.push(Cell::Missing)
            } else {
                dst.push(g.output(&f.data, i, None).into())
            }
        }
        let errors = std::mem::take(&mut f.errors);
        drop(f);
        for (&r, err) in rows.iter().zip(errors) {
            if let Some(e) = err {
                self.fail(r, node.error(e.to_string()))
            }
        }
        self.scatter(node.value, rows, out)
    }
}
