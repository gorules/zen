mod observe;
pub use observe::{Diagnostics, Submission};
mod demand;
mod dispatch;
mod dynamic;
mod execution;
mod history;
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

pub struct Session<'a> {
    pub(super) plan: &'a Program,
    pub(super) frame: Frame<'a>,
    rows: Vec<usize>,
    realm: Option<javascript::Realm>,
    pub(super) diagnostics: Option<Diagnostics>,
}

struct Context<'s> {
    evaluation: &'s lane::EvaluationContext,
    history: Option<&'s dyn history::History>,
    code: &'s [Result<lane::Program, IsolateError>],
    mutable: bool,
    options: EvaluationOptions,
    host: Option<&'s NodeHandlerExtensions>,
    request: &'s mut Option<NodeHandlerExtensions>,
    realm: &'s mut Option<javascript::Realm>,
    metrics: Option<&'s mut Diagnostics>,
}

pub(super) struct Frame<'a> {
    pub(super) data: Storage<'a>,
    vm: lane::Runner<'a>,
    ready: Vec<execution::Ready<'a>>,
    staged: Vec<Option<(usize, usize)>>,
    masks: execution::Masks,
    routing: Vec<scheduler::Routing>,
    members: Vec<demand::Members<'a>>,
    pub(super) errors: Vec<Option<Failure>>,
    pub(super) traces: Vec<Trace>,
    children: Vec<Box<Frame<'a>>>,
    indices: Vec<usize>,
    visited: Vec<Vec<bool>>,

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
        self.run_with(input, options, self.plan.runtime).await
    }
    /// Replace the program defaults for this invocation only. The frozen
    /// instant and draw stream are shared across all rows and nested calls.
    pub async fn run_with(
        &mut self,
        input: impl Into<View<'a>>,
        options: EvaluationOptions,
        settings: RuntimeOptions,
    ) {
        let evaluation = settings.start();
        let input = input.into();
        let n = input.len();
        let mut cx = Context {
            evaluation: &evaluation,
            history: None,
            code: &self.plan.code,
            mutable: self.plan.isolate,
            options,
            host: self.plan.host.as_ref(),
            request: &mut None,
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
            let mut out = f.data.buffer();
            out.values().extend((0..n).map(|i| {
                Cell::from(match input.at(i) {
                    Cell::Json(v) => Variable::from(v),
                    v => v.materialize().deep_clone(),
                })
            }));
            cx.observe(|d| d.records += n);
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
            Body::Graph(g) => f.graph(g, &self.rows, 0, &mut cx).await,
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
        *self.request = Some(self.fresh());
        true
    }
    fn leave(&mut self, opened: bool) {
        if opened {
            *self.request = None
        }
    }
}

impl<'a> Frame<'a> {
    fn new(layout: &'a Slots) -> Self {
        Self {
            data: Storage::new(layout, 0),
            vm: lane::Runner::new(),
            ready: vec![],
            staged: vec![],
            masks: Default::default(),
            routing: vec![],
            members: vec![],
            errors: vec![],
            traces: vec![],

            children: vec![],
            indices: vec![],
            visited: vec![],
            failed: 0,
            domain: 0,
            versions: vec![],
            clock: 0,
        }
    }
    fn reset(&mut self, n: usize, trace: bool, policy: bool) {
        self.children
            .extend(self.members.drain(..).rev().map(|m| m.frame));
        self.data.clear(n);
        if !self.ready.is_empty() {
            self.staged.fill(None);
            self.ready.clear()
        }
        self.failed = 0;
        self.errors.clear();
        self.errors.resize_with(n, || None);

        self.traces.clear();
        if trace {
            self.traces.resize_with(n, || Trace::new(policy));
        }
    }
    fn instrument(&mut self, cx: &mut Context) {
        self.vm.enable_diagnostics(cx.metrics.is_some());
        self.versions.clear();
        if let Some(d) = &mut cx.metrics {
            self.versions.resize(self.data.layout().len(), 0);
            self.domain = d.domains;
            d.domains += 1;
            self.clock = 0;
        }
    }
    fn changed(&mut self, slot: Slot) {
        for members in &mut self.members {
            members.invalidate(self.data.layout(), slot);
        }
        if self.versions.is_empty() {
            return;
        }
        self.clock += 1;
        let layout = self.data.layout();
        for s in std::iter::once(slot)
            .chain(layout.ancestors(slot))
            .chain(layout.descendants(slot))
        {
            self.versions[s.index()] = self.clock
        }
    }
    fn take_child(&mut self, cx: &mut Context) -> Box<Self> {
        match self.children.pop() {
            Some(child) => {
                cx.observe(|d| d.reused_frames += 1);
                child
            }
            None => Box::new(Self::new(self.data.layout())),
        }
    }
    fn start_child(&mut self, n: usize, cx: &mut Context) {
        self.reset(n, cx.options.trace, false);
        self.instrument(cx);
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
    fn publish(&mut self, target: Slot, out: Output<'a>) {
        self.changed(target);
        self.data.set(target, out)
    }
    fn scatter(&mut self, slot: Slot, rows: &[usize], out: Output<'a>, cx: &mut Context) {
        self.changed(slot);
        let visits = self.data.commit(slot, rows, out);
        cx.observe(|d| d.copied += visits);
    }
    fn write(
        &mut self,
        target: Slot,
        rows: &[usize],
        cx: &mut Context,
        get: impl FnMut(&Storage<'a>, usize) -> Cell<'a>,
    ) {
        self.changed(target);
        let visits = self.data.write(target, rows, get);
        cx.observe(|d| d.copied += visits);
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
