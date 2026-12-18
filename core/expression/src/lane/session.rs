use crate::context::EvaluationContext;
use crate::lane::{LaneProgram, LaneRunner};
use crate::scope::Scope;
use crate::variable::Variable;
use crate::{ExpressionKind, IsolateError};
use ahash::HashMap;
use std::cell::RefCell;
use std::sync::Arc;
use zen_types::symbol::Symbol;

#[derive(Debug, Clone, Default)]
pub struct Programs {
    standard: HashMap<Arc<str>, Option<LaneProgram>>,
    unary: HashMap<Arc<str>, Option<LaneProgram>>,
}

impl Programs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sources(&self) -> impl Iterator<Item = &str> {
        self.standard
            .keys()
            .chain(self.unary.keys())
            .map(|k| k.as_ref())
    }

    pub fn compile<'s>(sources: impl IntoIterator<Item = (&'s str, ExpressionKind)>) -> Self {
        let mut programs = Self::new();
        for (source, kind) in sources {
            programs.insert(source, kind);
        }
        programs
    }

    pub fn insert(&mut self, source: &str, kind: ExpressionKind) -> Option<&LaneProgram> {
        let map = match kind {
            ExpressionKind::Standard => &mut self.standard,
            ExpressionKind::Unary => &mut self.unary,
        };
        if !map.contains_key(source) {
            let program = LaneProgram::compile(source, kind).ok();
            map.insert(Arc::from(source), program);
        }
        map.get(source).and_then(Option::as_ref)
    }

    /// Register the unspecialized program compiled from this exact source.
    /// Random draws have a static site on the column path and a dynamic
    /// site in a session, so they require the session's unlabelled form.
    #[doc(hidden)]
    pub fn insert_compiled(&mut self, source: Arc<str>, program: &LaneProgram) {
        if program.program().draws {
            self.insert(&source, program.kind().clone());
            return;
        }
        let map = match program.kind() {
            ExpressionKind::Standard => &mut self.standard,
            ExpressionKind::Unary => &mut self.unary,
        };
        map.entry(source).or_insert_with(|| Some(program.clone()));
    }

    pub fn get(&self, source: &str, kind: &ExpressionKind) -> Option<Option<&LaneProgram>> {
        let map = match kind {
            ExpressionKind::Standard => &self.standard,
            ExpressionKind::Unary => &self.unary,
        };
        map.get(source).map(Option::as_ref)
    }

    pub fn len(&self) -> usize {
        self.standard.len() + self.unary.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Default)]
pub struct Session {
    context: Option<EvaluationContext>,
    scope: Scope,
    references: HashMap<String, Variable>,
    programs: Option<Arc<Programs>>,
    fallback: Programs,
}

impl Session {
    thread_local! {
        static RUNNER: RefCell<LaneRunner> = RefCell::new(LaneRunner::new());
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_environment(variable: Variable) -> Self {
        let mut session = Self::new();
        session.set_environment(variable);
        session
    }

    pub fn with_context(mut self, context: EvaluationContext) -> Self {
        self.context = Some(context);
        self
    }

    pub fn set_context(&mut self, context: EvaluationContext) {
        self.context = Some(context);
    }

    pub fn locate(&mut self, label: u64) {
        let context = self.context.get_or_insert_with(EvaluationContext::default);
        *context = context.located(label);
    }

    pub fn with_programs(mut self, programs: Option<Arc<Programs>>) -> Self {
        self.programs = programs;
        self
    }

    pub fn set_programs(&mut self, programs: Arc<Programs>) {
        self.programs = Some(programs);
    }

    pub fn set_environment(&mut self, variable: Variable) {
        self.scope.set_base(variable);
        self.references.clear();
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn set_local(&mut self, name: Symbol, value: Variable) {
        self.scope.set_local(name, value);
    }

    pub fn dollar_cycles(&self, path: &str, value: &Variable) -> bool {
        self.scope
            .local(&Variable::dollar_key())
            .is_some_and(|dollar| dollar.dot_insert_cycles(path, value))
    }

    pub fn insert_dollar(&mut self, path: &str, value: Variable) {
        let dollar = match self.scope.local(&Variable::dollar_key()) {
            Some(existing @ Variable::Object(_)) => existing.shallow_clone(),
            _ => {
                let created = Variable::empty_object();
                self.scope
                    .set_local(Variable::dollar_key(), created.clone());
                created
            }
        };

        let _ = dollar.dot_insert_owned(path, value);
    }

    pub fn set_reference(&mut self, reference: &str) -> Result<(), IsolateError> {
        let value = match self.references.get(reference) {
            Some(value) => value.clone(),
            None => {
                let result = self.run_standard(reference)?;
                self.references
                    .insert(reference.to_string(), result.clone());
                result
            }
        };

        self.set_reference_value(value)
    }

    pub fn set_reference_value(&mut self, value: Variable) -> Result<(), IsolateError> {
        self.scope.set_local(Variable::dollar_key(), value);

        Ok(())
    }

    pub fn get_reference(&self, reference: &str) -> Option<Variable> {
        self.references.get(reference).cloned()
    }

    pub fn run_standard(&mut self, source: &str) -> Result<Variable, IsolateError> {
        self.run(source, ExpressionKind::Standard)
    }

    pub fn run_unary(&mut self, source: &str) -> Result<bool, IsolateError> {
        self.run(source, ExpressionKind::Unary)?
            .as_bool()
            .ok_or(IsolateError::ValueCastError)
    }

    fn run(&mut self, source: &str, kind: ExpressionKind) -> Result<Variable, IsolateError> {
        let context = self.context.get_or_insert_with(EvaluationContext::default);
        let program = match self.programs.as_deref().and_then(|p| p.get(source, &kind)) {
            Some(program) => program,
            None => self.fallback.insert(source, kind.clone()),
        };
        match program {
            Some(program) => Self::evaluate(program, context, &self.scope),
            None => Self::evaluate(&LaneProgram::compile(source, kind)?, context, &self.scope),
        }
    }

    fn evaluate(
        program: &LaneProgram,
        context: &EvaluationContext,
        scope: &Scope,
    ) -> Result<Variable, IsolateError> {
        // A session owns one persistent scope. Aliases and cached references
        // must see writes made by earlier expressions in the same session.
        let mut runner = Self::RUNNER.take().with_graph_inputs(true, false);
        let result = runner.evaluate_one(program, context, scope);
        Self::RUNNER.set(runner);
        result
    }
}
