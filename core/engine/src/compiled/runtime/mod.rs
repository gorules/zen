mod demand;
mod dispatch;
mod dynamic;
mod execution;
mod host;
mod javascript;
mod matching;
mod scheduler;
use super::trace::{Event, Execution, NodeEvent, Observation};
use super::*;
use crate::model::DecisionNodeKind as Kind;
use crate::nodes::NodeHandlerExtensions;
use crate::policy::EvaluationError as PolicyError;
use std::time::Instant;

/// One actual Lane invocation. Versions are per logical domain and
/// conservative for overlapping paths. Readiness follows submission order.
#[derive(Debug, Clone)]
pub struct Submission {
    pub id: ExprId,
    pub site: usize,
    pub sites: Vec<usize>,
    pub domain: usize,
    pub ready: usize,
    pub width: usize,
    pub reads: Vec<(Slot, usize)>,
    pub ordered: bool,
}

/// Optional per-run counters. Lane widths count submitted logical rows.
#[derive(Default, Debug, Clone)]
pub struct Diagnostics {
    pub widths: Vec<usize>,
    pub dependency_widths: Vec<usize>,
    pub validated: usize,
    pub validation_fallbacks: usize,
    pub child_loads: usize,
    pub child_preparations: usize,
    pub dynamic_widths: Vec<usize>,
    pub grouped_sites: usize,
    pub independent_widths: Vec<usize>,
    pub submissions: Vec<Submission>,
    pub domains: usize,
    pub reused_tests: usize,
    pub skipped_rules: usize,
    pub candidates: usize,
    pub lookups: usize,
    pub exceptional: usize,
    pub trace_cells: usize,
    pub rule_checks: usize,
    pub gathered: usize,
    pub copied: usize,
    pub records: usize,
    pub histories: usize,
    pub hosts: usize,
    pub runtimes: usize,
    pub contexts: usize,
    pub modules: usize,
    pub bytecode_loads: usize,
    pub isolated_rows: usize,
    pub handlers: usize,
    pub wrappers: usize,
    pub joined_fields: usize,
    pub list_domains: usize,
    pub typed_reads: usize,
    pub linked_calls: usize,
    pub reused_frames: usize,
}

pub struct Session<'a> {
    pub(super) plan: &'a Program,
    pub(super) frame: Frame<'a>,
    rows: Vec<usize>,
    realm: Option<javascript::Realm>,
    pub(super) diagnostics: Option<Diagnostics>,
}

struct Context<'s> {
    code: &'s [Result<lane::Program, IsolateError>],
    options: EvaluationOptions,
    host: Option<&'s NodeHandlerExtensions>,
    request: Option<NodeHandlerExtensions>,
    realm: &'s mut Option<javascript::Realm>,
    metrics: Option<&'s mut Diagnostics>,
}

pub(super) struct Frame<'a> {
    pub(super) data: Storage<'a>,
    vm: lane::Runner<'a>,
    ready: Vec<execution::Ready<'a>>,
    pool: Vec<Output<'a>>,
    pub(super) errors: Vec<Option<Failure>>,
    pub(super) traces: Vec<Trace>,
    child: Option<Box<Frame<'a>>>,

    failed: usize,
    domain: usize,
    versions: Vec<usize>,
    clock: usize,
}

impl<'a> Session<'a> {
    pub(super) fn new(plan: &'a Program) -> Self {
        Self {
            plan,
            frame: Frame::new(&plan.slots),
            rows: Vec::new(),
            realm: None,
            diagnostics: None,
        }
    }
    pub fn enable_diagnostics(&mut self, enabled: bool) {
        self.diagnostics = enabled.then(Diagnostics::default)
    }
    pub fn diagnostics(&self) -> Option<&Diagnostics> {
        self.diagnostics.as_ref()
    }
    pub async fn run(&mut self, input: impl Into<View<'a>>, options: EvaluationOptions) {
        let input = input.into();
        let n = input.len();
        let mut cx = Context {
            code: &self.plan.code,
            options,
            host: self.plan.host.as_ref(),
            request: None,
            realm: &mut self.realm,
            metrics: self.diagnostics.as_mut(),
        };
        if let Some(d) = &mut cx.metrics {
            **d = Diagnostics::default()
        }
        self.rows.clear();
        self.rows.extend(0..n);
        let f = &mut self.frame;
        f.reset(n, options.trace, matches!(self.plan.body, Body::Policy(_)));
        f.instrument(&mut cx);
        if self.plan.isolate && !input.column().flat_record() {
            let mut out = f.buffer();
            out.values().extend((0..n).map(|i| {
                Cell::from(match input.at(i) {
                    Cell::Json(v) => Variable::from(v),
                    v => v.materialize().deep_clone(),
                })
            }));
            if let Some(d) = &mut cx.metrics {
                d.records += n
            }
            f.publish(Slot::ROOT, out);
        } else {
            f.data.bind_view(Slot::ROOT, input)
        }
        if let Body::Policy(p) = &self.plan.body {
            f.admit(p, &mut cx);
            self.rows.retain(|&i| f.live(i));
        }
        if self.rows.is_empty() {
            return;
        }
        match &self.plan.body {
            Body::Graph(g) => f.graph(g, &self.rows, 0, None, &mut cx).await,
            Body::Policy(p) => f.policy(p, &self.rows, &mut cx),
        }
    }
}

impl Context<'_> {
    fn fresh(&self) -> NodeHandlerExtensions {
        NodeHandlerExtensions {
            function_runtime: Default::default(),
            ..self.host.expect("graph extensions").clone()
        }
    }
    // An enclosing ordered phase already owns the extension state in
    // nested calls. Otherwise open it for exactly one logical request.
    fn enter(&mut self, serial: bool) -> bool {
        if !serial || self.request.is_some() {
            return false;
        }
        self.request = Some(self.fresh());
        true
    }
    fn leave(&mut self, opened: bool) {
        if opened {
            self.request = None
        }
    }
}

impl<'a> Frame<'a> {
    fn new(layout: &'a Slots) -> Self {
        Self {
            data: Storage::new(layout, 0),
            vm: lane::Runner::new(),
            ready: vec![],
            pool: Vec::new(),
            errors: vec![],
            traces: vec![],

            child: None,
            failed: 0,
            domain: 0,
            versions: vec![],
            clock: 0,
        }
    }
    fn reset(&mut self, n: usize, trace: bool, policy: bool) {
        self.data.reset(n, &mut self.pool);
        self.ready.clear();
        self.failed = 0;
        self.errors.clear();
        self.errors.resize_with(n, || None);

        self.traces.clear();
        if trace {
            self.traces.resize_with(n, || Trace::new(policy));
        }
    }
    fn instrument(&mut self, cx: &mut Context) {
        self.versions.clear();
        if let Some(d) = &mut cx.metrics {
            self.versions.resize(self.data.layout().len(), 0);
            self.domain = d.domains;
            d.domains += 1;
            self.clock = 0;
        }
    }
    fn changed(&mut self, slot: Slot) {
        if self.versions.is_empty() {
            return;
        }
        self.clock += 1;
        let layout = self.data.layout();
        let below = |mut s: Slot, ancestor: Slot| {
            while s != ancestor && !matches!(layout[s].step, Step::Scope) {
                s = layout[s].parent
            }
            s == ancestor
        };
        for (s, _) in layout.iter() {
            if below(s, slot) || below(slot, s) {
                self.versions[s.index()] = self.clock
            }
        }
    }
    fn child(&mut self, n: usize, cx: &mut Context) -> Box<Self> {
        let mut f = match self.child.take() {
            Some(child) => {
                if let Some(d) = &mut cx.metrics {
                    d.reused_frames += 1
                };
                child
            }
            None => Box::new(Self::new(self.data.layout())),
        };
        f.reset(n, cx.options.trace, false);
        f.instrument(cx);
        f
    }
    fn live(&self, row: usize) -> bool {
        self.errors[row].is_none()
    }
    fn fail(&mut self, row: usize, error: EvaluationError) {
        if self.live(row) {
            self.errors[row] = Some(Box::new(error));
            self.failed += 1
        }
    }
    fn buffer(&mut self) -> Output<'a> {
        self.pool.pop().unwrap_or_default()
    }
    fn publish(&mut self, target: Slot, out: Output<'a>) {
        self.changed(target);
        let old = self.data.publish(target, out);
        if !old.is_empty() {
            self.pool.push(old)
        }
    }
    fn scatter(&mut self, slot: Slot, rows: &[usize], out: Output<'a>, cx: &mut Context) {
        if rows.len() == self.data.len() {
            self.publish(slot, out)
        } else {
            self.changed(slot);
            let visits = self.data.publish_selected(slot, rows, &out);
            if let Some(d) = &mut cx.metrics {
                d.copied += visits
            }
            self.pool.push(out);
        }
    }
    fn write(
        &mut self,
        target: Slot,
        rows: &[usize],
        cx: &mut Context,
        mut get: impl FnMut(&Storage<'a>, usize) -> Cell<'a>,
    ) {
        let mut out = self.buffer();
        out.values()
            .extend(rows.iter().map(|&i| get(&self.data, i)));
        self.scatter(target, rows, out, cx);
    }
}

#[derive(Clone, Copy)]
enum Site<'b> {
    Node(&'b Node),
    Policy(&'b Block),
    Quiet,
}
impl Site<'_> {
    fn error(&self, e: &Expr, source: IsolateError) -> Option<EvaluationError> {
        Some(match self {
            Site::Quiet => return None,
            Site::Node(n) => n.error(if n.select.as_ref().is_some_and(|v| std::ptr::eq(v, e)) {
                format!("Failed to evaluate expression: {source}")
            } else {
                format!("Failed to evaluate expression: \"{}\"", e.source)
            }),
            Site::Policy(b) => EvaluationError::Policy(PolicyError::ExpressionFailed {
                policy_path: b.owner.policy_path.clone(),
                block_id: b.owner.block_id.clone(),
                expression: e.source.clone(),
                source,
                partial_trace: None,
            }),
        })
    }
}
impl Node {
    fn error(&self, message: impl Into<Box<dyn std::error::Error>>) -> EvaluationError {
        EvaluationError::NodeError {
            node_id: self.model.id.clone(),
            trace: None,
            source: message.into(),
        }
    }
}
