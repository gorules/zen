pub(crate) mod affected;
pub(crate) mod db;
pub mod document_dependencies;
pub(crate) mod editor;
pub(crate) mod graph;
pub(crate) mod paths;
pub(crate) mod reads;
pub(crate) mod search;
pub(crate) mod slot;
pub(crate) mod types;

use std::sync::Arc;

use crate::model::DecisionContent;
use crate::policy::evaluator::EvalArtifact;
use crate::policy::raw::PolicyDocument;
use db::Db;
use zen_expression::variable::VariableType;

pub use graph::{
    FunctionResolutionRequest, FunctionTypeResolver, GraphAnalysis, GraphNodeAnalysis,
    GraphSignature, GraphTraceMap,
};
pub use slot::{CursorScope, ExpressionFacts, SlotResponse};
pub use types::{
    BlockExecution, BlockRef, BlockTrace, Completion, ConditionTrace, ConditionalSchema, Cursor,
    CursorTarget, DecisionTableExtras, DependencyNode, Diagnostic, DiagnosticCode,
    DiagnosticLocation, Dictionary, DictionaryEntryInfo, DiscriminantVariant, DiscriminatedUnion,
    EngineEdit, Entity, EntityField, ExpressionKind, FieldOrigin, GuardedProperty, InputProperty,
    InputValidationError, InspectResult, OutputProperty, PathEdit, PrepareRename, PropertyKind,
    ReferenceKind, ReferenceSite, RenameTarget, SchemaFieldKind, SchemaGroup, ScopeRequest,
    SearchHit, SearchHitKind, Severity, SlotRole, Span, Trace, WriteConflict, WriteTrace,
};

use types::Global;

pub type EvaluateRequest = types::EvaluateRequest;
pub type EvaluationResult = types::EvaluationResult<crate::trace::PolicyTrace>;
pub type EvaluationError = types::EvaluationError<crate::trace::PolicyTrace>;

pub struct Workspace {
    db: Db,
    compiled: crate::compiled::policy::artifact::Artifacts,
    engine: crate::compiled::Engine,
}

impl Workspace {
    pub fn new() -> Self {
        Self {
            db: Db::new(),
            compiled: Default::default(),
            engine: crate::compiled::Engine::Interpreted,
        }
    }

    pub fn set_document(&mut self, path: impl Into<Arc<str>>, document: DecisionContent) {
        self.db.set_document(path.into(), Arc::new(document));
    }

    pub fn set_document_arc(&mut self, path: impl Into<Arc<str>>, document: Arc<DecisionContent>) {
        self.db.set_document(path.into(), document);
    }

    pub fn set_policy(&mut self, path: impl Into<Arc<str>>, document: PolicyDocument) {
        self.db.set_policy(path.into(), Arc::new(document));
    }

    pub fn set_policy_arc(&mut self, path: impl Into<Arc<str>>, document: Arc<PolicyDocument>) {
        self.db.set_policy(path.into(), document);
    }

    pub fn remove_path(&mut self, path: &str) -> bool {
        self.db.remove_document(path)
    }

    pub fn paths(&self) -> Vec<Arc<str>> {
        self.db.document_paths()
    }

    pub fn get_document(&self, path: &str) -> Option<Arc<DecisionContent>> {
        self.db.raw_document(path)
    }

    pub fn get_policy(&self, path: &str) -> Option<Arc<PolicyDocument>> {
        self.db.raw_policy(path)
    }

    pub fn is_graph(&self, path: &str) -> bool {
        self.db.is_graph(path)
    }

    pub fn evaluate(&self, req: &EvaluateRequest) -> Result<EvaluationResult, EvaluationError> {
        self.evaluate_pinned(req, &Default::default())
    }

    pub fn evaluate_pinned(
        &self,
        req: &EvaluateRequest,
        options: &crate::EvaluationOptions,
    ) -> Result<EvaluationResult, EvaluationError> {
        if self.engine.compiled() {
            let context = options.single();
            return crate::compiled::policy::artifact::Runtime::evaluate(
                &self.db,
                &self.compiled,
                req,
                &context,
            );
        }
        self.evaluate_with_driver(req, options.now)
    }

    pub fn enhance_trace(
        &self,
        req: &EvaluateRequest,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.enhance_trace_pinned(req, &Default::default())
    }

    pub fn enhance_trace_pinned(
        &self,
        req: &EvaluateRequest,
        options: &crate::EvaluationOptions,
    ) -> Result<EvaluationResult, EvaluationError> {
        if self.engine.compiled() {
            let context = options.single();
            return crate::compiled::policy::artifact::Runtime::enhance_trace(
                &self.db,
                &self.compiled,
                req,
                &context,
            );
        }
        self.enhance_trace_with_driver(req, options.now)
    }

    pub fn evaluate_batch(
        &self,
        requests: &[EvaluateRequest],
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        self.evaluate_batch_pinned(requests, &Default::default())
    }

    pub fn evaluate_batch_pinned(
        &self,
        requests: &[EvaluateRequest],
        options: &crate::EvaluationOptions,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        if !self.engine.compiled() {
            return requests
                .iter()
                .map(|req| {
                    let isolated = EvaluateRequest {
                        input: req.input.deep_clone(),
                        ..req.clone()
                    };
                    self.evaluate_with_driver(&isolated, options.now)
                })
                .collect();
        }
        crate::compiled::policy::artifact::Runtime::evaluate_batch(
            &self.db,
            &self.compiled,
            requests,
            &crate::compiled::pinning::Batch::from(options),
        )
    }

    pub fn evaluate_columns<'a>(
        &self,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &'a crate::columns::Columns<'a>,
    ) -> Result<crate::ColumnarOutput<'a>, EvaluationError> {
        self.evaluate_columns_pinned(policy_path, goals, columns, &Default::default())
    }

    pub fn evaluate_columns_pinned<'a>(
        &self,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &'a crate::columns::Columns<'a>,
        options: &crate::EvaluationOptions,
    ) -> Result<crate::ColumnarOutput<'a>, EvaluationError> {
        self.evaluate_view(policy_path, goals, crate::View::from(columns), options)
    }

    /// Evaluate policy goals against a borrowed batch, respecting the workspace engine version.
    pub fn evaluate_view<'a>(
        &self,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        view: crate::View<'a, 'a>,
        options: &crate::EvaluationOptions,
    ) -> Result<crate::ColumnarOutput<'a>, EvaluationError> {
        if !self.engine.compiled() {
            let mut request = EvaluateRequest {
                policy_path: policy_path.clone(),
                goals: goals.to_vec(),
                input: zen_expression::Variable::Null,
                trace: options.trace,
            };
            crate::compiled::policy::artifact::Runtime::check_evaluable(&self.db, &request)?;
            let results = (0..view.len())
                .map(|row| {
                    request.input = view.materialize(row);
                    self.evaluate_with_driver(&request, options.now)
                        .map(crate::DecisionGraphResponse::from)
                        .map_err(|e| Box::new(crate::EvaluationError::Policy(e)))
                })
                .collect();
            return Ok(crate::ColumnarOutput::interpreted(results, options.trace));
        }
        crate::compiled::policy::artifact::Runtime::evaluate_view(
            &self.db,
            &self.compiled,
            policy_path,
            goals,
            view,
            &crate::compiled::pinning::Batch::from(options),
            options.trace,
        )
    }

    #[doc(hidden)]
    pub fn evaluate_with_driver(
        &self,
        req: &EvaluateRequest,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.db
            .evaluate_at(req, now)
            .map(Into::into)
            .map_err(Into::into)
    }

    #[doc(hidden)]
    pub fn enhance_trace_with_driver(
        &self,
        req: &EvaluateRequest,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.db
            .enhance_trace(req, now)
            .map(Into::into)
            .map_err(Into::into)
    }

    pub fn with_version(mut self, version: crate::EngineVersion) -> Self {
        self.engine = version.into();
        self
    }

    pub fn set_version(&mut self, version: crate::EngineVersion) {
        self.engine = version.into();
    }

    pub fn version(&self) -> crate::EngineVersion {
        self.engine.version()
    }

    #[doc(hidden)]
    pub fn interpreted(mut self) -> Self {
        self.engine = crate::compiled::Engine::Interpreted;
        self
    }

    #[doc(hidden)]
    pub fn compiled_engine(mut self) -> Self {
        self.engine = crate::compiled::Engine::Compiled;
        self
    }

    pub fn enhance_graph_trace(
        &self,
        document: &Arc<str>,
        trace: &GraphTraceMap,
    ) -> Result<Trace, EvaluationError> {
        self.db
            .enhance_graph_trace(document, trace)
            .map_err(Into::into)
    }

    pub(crate) fn eval_artifact(&self, policy: &str) -> Arc<EvalArtifact> {
        self.db.eval_artifact(policy)
    }

    pub fn entities(&self, req: &ScopeRequest) -> Vec<Entity> {
        if self.db.is_graph(&req.policy_path) {
            return Vec::new();
        }
        self.db.entities(req)
    }

    pub fn globals(&self, req: &ScopeRequest) -> Vec<Global> {
        if self.db.is_graph(&req.policy_path) {
            return Vec::new();
        }
        self.db.globals(req)
    }

    pub fn dictionaries(&self, req: &ScopeRequest) -> Vec<Dictionary> {
        self.db.dictionaries(req)
    }

    pub fn inputs(&self, req: &ScopeRequest) -> Vec<InputProperty> {
        self.db.inputs(req)
    }

    pub fn outputs(&self, req: &ScopeRequest) -> Vec<OutputProperty> {
        self.db.outputs(req)
    }

    pub fn conditional_schema(&self, req: &ScopeRequest) -> ConditionalSchema {
        self.db.conditional_schema(req)
    }

    pub fn component_members(&self, policy: &str) -> Vec<Arc<str>> {
        self.db.component_members(policy)
    }

    pub fn cross_component_write_conflicts(&self) -> Vec<WriteConflict> {
        self.db.cross_component_write_conflicts()
    }

    pub fn diagnostics(&self, path: &str) -> Vec<Diagnostic> {
        let path_arc: Arc<str> = Arc::from(path);
        (*self.db.policy_diagnostics(&path_arc)).clone()
    }

    pub fn all_diagnostics(&self) -> Vec<Diagnostic> {
        self.db.all_diagnostics()
    }

    pub fn changes_since(&self, cursor: u64) -> (u64, Vec<Arc<str>>) {
        self.db.changes_since(cursor)
    }

    pub fn document_uses(&self, path: &str) -> Vec<document_dependencies::Dependency> {
        self.db.document_dependencies().uses(path).to_vec()
    }

    pub fn document_used_by(&self, path: &str) -> Vec<document_dependencies::Dependency> {
        self.db.document_dependencies().used_by(path)
    }

    pub(crate) fn imports(&self, importer: &str, policy: &str) -> bool {
        self.db.unit(importer).members.contains(policy)
    }

    pub(crate) fn evaluation_diagnostics(&self, entry: &str) -> Vec<Diagnostic> {
        self.db.evaluation_diagnostics(&Arc::from(entry))
    }

    pub fn set_function_resolver(
        &mut self,
        resolver: impl Fn(&str, &VariableType) -> Option<String> + 'static,
    ) {
        self.db.set_function_resolver(Some(Box::new(resolver)));
    }

    pub fn function_resolution_requests(&self) -> Vec<FunctionResolutionRequest> {
        self.db.function_resolution_requests()
    }

    pub fn set_function_type(&self, source: &str, input: &VariableType, ts_type: Option<&str>) {
        self.db.set_function_type(source, input, ts_type);
    }

    pub fn graph_analysis(&self, path: &str) -> Option<Arc<GraphAnalysis>> {
        let path_arc: Arc<str> = Arc::from(path);
        self.db.graph_analysis(&path_arc)
    }

    pub fn unchecked_nodes(&self, path: &str) -> Vec<Arc<str>> {
        self.db.graph_unchecked_nodes(path)
    }

    pub fn inspect(&self, cursor: &Cursor) -> Option<InspectResult> {
        self.db.inspect(cursor)
    }

    pub fn completions(&self, cursor: &Cursor) -> Vec<Completion> {
        self.db.completions(cursor)
    }

    pub fn cursor_scope(&self, cursor: &Cursor) -> Option<CursorScope> {
        self.db.cursor_scope(cursor)
    }

    pub fn slot(&self, cursor: &Cursor, text: &str) -> Option<SlotResponse> {
        self.db.slot(cursor, text)
    }

    pub fn facts(&self, policy_path: &str) -> Vec<ExpressionFacts> {
        self.db.facts(policy_path)
    }

    pub fn prepare_rename(&self, cursor: &Cursor) -> Option<PrepareRename> {
        self.db.prepare_rename(cursor)
    }

    pub fn rename(&self, target: &RenameTarget, new_name: &str) -> Vec<EngineEdit> {
        self.db.rename(target, new_name)
    }

    pub fn move_paths(&self, moves: &[(Arc<str>, Arc<str>)]) -> Vec<PathEdit> {
        self.db.move_paths(moves)
    }

    pub fn references(&self, target: &RenameTarget) -> Vec<ReferenceSite> {
        self.db.references(target)
    }

    pub fn rename_from(
        &self,
        target: &RenameTarget,
        new_name: &str,
        origin: Option<&str>,
    ) -> Vec<EngineEdit> {
        self.db.rename_from(target, new_name, origin)
    }

    pub fn references_from(
        &self,
        target: &RenameTarget,
        origin: Option<&str>,
    ) -> Vec<ReferenceSite> {
        self.db.references_from(target, origin)
    }

    pub fn search(&self, query: &str, limit: Option<u32>) -> Vec<SearchHit> {
        self.db.search(query, limit)
    }

    pub fn input_skeleton(&self, req: &ScopeRequest) -> serde_json::Value {
        self.db.input_skeleton(req)
    }

    pub fn dependencies(&self, target: &str) -> DependencyNode {
        self.db.dependencies(target, None)
    }

    pub fn dependencies_scoped(&self, target: &str, document: Option<&str>) -> DependencyNode {
        if let Some(doc) = document {
            if self.db.is_graph(doc) {
                let doc_arc: Arc<str> = Arc::from(doc);
                return self.db.graph_dependencies(&doc_arc, target);
            }
        }
        self.db.dependencies(target, document)
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}
