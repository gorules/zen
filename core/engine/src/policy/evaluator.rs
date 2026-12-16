use super::record::Record;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use zen_expression::variable::Variable;

use zen_expression::{Isolate, OpcodeCache};

use crate::policy::blocks::{Block, BlockReadPlan, ExecutionError, PropertyRead};
use crate::policy::ir::PropertyPath;
use crate::policy::queries::dependency::{DataModelPaths, EvalGraph, WriteScope};
use crate::policy::queries::path::PathClassifier;
use crate::policy::queries::scope::{EntityForm, EntitySources, ReferenceField};
use crate::policy::refs::RefPoolIndex;
use crate::policy::validator::InputSchema;
use crate::workspace::db::Db;
use crate::workspace::types::{
    BlockRef, EvaluateRequest, EvaluationError, EvaluationResult, Trace,
};

pub(crate) struct EvalArtifact {
    pub(crate) members: HashSet<Arc<str>>,
    pub(crate) eval_graph: EvalGraph,
    pub(crate) execution_order: Vec<PropertyPath>,
    pub(crate) entity_sources: Arc<EntitySources>,
    pub(crate) reference_fields: Vec<ReferenceField>,
    pub(crate) data_model_paths: DataModelPaths,
    pub(crate) classifier: PathClassifier,
    pub(crate) opcode_cache: Arc<OpcodeCache>,
    pub(crate) rule_by_ref: Arc<HashMap<BlockRef, Arc<Block>>>,
    pub(crate) input_schema: InputSchema,
    pub(crate) reads: HashMap<BlockRef, Arc<[PropertyRead]>>,
    pub(crate) read_plans: HashMap<BlockRef, BlockReadPlan>,
}

impl Db {
    pub fn evaluate_at(
        &self,
        req: &EvaluateRequest,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        if self.is_graph(&req.policy_path) {
            return Err(EvaluationError::GraphNotEvaluable(req.policy_path.clone()));
        }
        if self.raw_policy(&req.policy_path).is_none() {
            return Err(EvaluationError::PolicyNotFound(req.policy_path.clone()));
        }
        self.check_imports_resolved(&req.policy_path)?;
        self.eval_artifact(&req.policy_path)
            .evaluate(req, false, now)
    }

    pub fn enhance_trace(
        &self,
        req: &EvaluateRequest,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        if self.is_graph(&req.policy_path) {
            return Err(EvaluationError::GraphNotEvaluable(req.policy_path.clone()));
        }
        if self.raw_policy(&req.policy_path).is_none() {
            return Err(EvaluationError::PolicyNotFound(req.policy_path.clone()));
        }
        self.check_imports_resolved(&req.policy_path)?;
        let mut req = req.clone();
        req.trace = true;
        self.eval_artifact(&req.policy_path)
            .evaluate(&req, true, now)
    }

    fn check_imports_resolved(&self, entry: &Arc<str>) -> Result<(), EvaluationError> {
        let mut visited: HashSet<Arc<str>> = HashSet::new();
        let mut queue: Vec<Arc<str>> = vec![entry.clone()];
        visited.insert(entry.clone());

        while let Some(path) = queue.pop() {
            let Some(parsed) = self.parsed(&path) else {
                continue;
            };
            for import in parsed.policy.imports() {
                if self.raw_policy(import).is_none() {
                    return Err(EvaluationError::ImportNotFound {
                        policy_path: path,
                        import: import.clone(),
                    });
                }
                if visited.insert(import.clone()) {
                    queue.push(import.clone());
                }
            }
        }
        Ok(())
    }
}

impl EvalArtifact {
    pub(crate) fn evaluate_entry(
        &self,
        key: &str,
        input: Variable,
        trace: bool,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        let request = EvaluateRequest {
            policy_path: Arc::from(key),
            input,
            goals: Vec::new(),
            trace,
        };
        self.evaluate(&request, false, now)
    }

    pub(crate) fn evaluate(
        &self,
        req: &EvaluateRequest,
        extras: bool,
        now: Option<zen_expression::context::Instant>,
    ) -> Result<EvaluationResult, EvaluationError> {
        let start = Instant::now();

        let input = self
            .input_schema
            .convert_dates(&req.input)
            .unwrap_or_else(|| req.input.clone());
        self.validate_request(req, &input)?;

        let store = input.depth_clone(1);
        let ref_targets: HashSet<Arc<str>> = self
            .reference_fields
            .iter()
            .map(|f| f.target.clone())
            .collect();
        let pool_index = RefPoolIndex::from_input(&store, ref_targets);
        store.hydrate_references(&self.reference_fields, &pool_index);

        let order_to_run = self.compute_order_to_run(req, &store)?;

        let roots: Vec<Arc<str>> = if req.goals.is_empty() {
            self.eval_graph.terminal_sinks(&self.members)
        } else {
            req.goals.clone()
        };
        let isolate = RefCell::new(
            Isolate::new()
                .with_cache(Some(self.opcode_cache.clone()))
                .with_now(now),
        );
        let mut driver = Driver {
            record: Record {
                artifact: self,
                store: &store,
                env: store.depth_clone(1),
                entry: &req.policy_path,
                trace: req.trace,
                extras,
                version: crate::EngineVersion::V1,
                isolate: &isolate,
                executions: Vec::new(),
            },
            ran: HashSet::new(),
            in_progress: HashSet::new(),
        };
        let outcome = roots.iter().try_for_each(|root| driver.demand(root));

        let trace = req.trace.then(|| Trace {
            engine_version: Arc::from(crate::ENGINE_VERSION),
            properties: store.snapshot(&order_to_run),
            executions: driver.record.executions,
        });

        if let Err(error) = outcome {
            return Err(error.with_partial_trace(trace));
        }

        Ok(EvaluationResult {
            output: store,
            duration: start.elapsed(),
            trace,
        })
    }

    fn validate_request(
        &self,
        req: &EvaluateRequest,
        input: &Variable,
    ) -> Result<(), EvaluationError> {
        for goal in &req.goals {
            if !self.eval_graph.contains(goal) {
                return Err(EvaluationError::GoalNotFound(goal.clone()));
            }
        }
        let validation_errors = self.input_schema.validate(input);
        if !validation_errors.is_empty() {
            return Err(EvaluationError::InputValidationFailed {
                errors: validation_errors,
            });
        }
        Ok(())
    }

    fn compute_order_to_run(
        &self,
        req: &EvaluateRequest,
        input: &Variable,
    ) -> Result<Vec<PropertyPath>, EvaluationError> {
        let visible = &self.members;
        let visible_order: Vec<PropertyPath> = self
            .execution_order
            .iter()
            .filter(|path| {
                self.eval_graph
                    .writer_for(path)
                    .is_some_and(|o| visible.contains(&o.policy_path))
            })
            .cloned()
            .collect();

        let goals = match req.goals.is_empty() {
            true => self.eval_graph.terminal_sinks(visible),
            false => req.goals.clone(),
        };
        let entity_form = EntityForm::new(&self.entity_sources);
        let mut missing: Vec<PropertyPath> = self
            .eval_graph
            .reachable_input_paths(&goals, visible)
            .into_iter()
            .filter(|p| {
                !entity_form
                    .rewrite(p)
                    .is_some_and(|entity| self.eval_graph.written_at(&entity, visible))
            })
            .filter(|p| self.input_missing(input, p))
            .collect();
        if !missing.is_empty() {
            missing.sort();
            return Err(EvaluationError::MissingRequiredInputs { goals, missing });
        }

        if req.goals.is_empty() {
            return Ok(visible_order);
        }

        let reachable = self.eval_graph.reachable_from(&req.goals);

        Ok(visible_order
            .iter()
            .filter(|p| reachable.contains(*p))
            .cloned()
            .collect())
    }

    fn input_missing(&self, input: &Variable, path: &str) -> bool {
        if !self.path_missing(input, path) {
            return false;
        }
        let Some((entity, rest)) = path.split_once('.') else {
            return true;
        };
        match self.entity_sources.get(entity) {
            Some(src) => self.path_missing(input, &format!("{}.{}", src.path, rest)),
            None => true,
        }
    }

    fn path_missing(&self, input: &Variable, path: &str) -> bool {
        let optional = self.data_model_paths.optional_steps(path);
        let mut current = input.shallow_clone();
        for (i, segment) in path.split('.').enumerate() {
            if current.as_object().is_none() {
                return false;
            }
            match current.dot(segment) {
                Some(Variable::Null) | None => return !optional[i..].iter().any(|o| *o),
                Some(v) => current = v,
            }
        }
        false
    }
}

struct Driver<'a> {
    record: Record<'a>,
    ran: HashSet<BlockRef>,
    in_progress: HashSet<BlockRef>,
}
impl<'a> Driver<'a> {
    fn demand(&mut self, prop: &str) -> Result<(), EvaluationError> {
        self.writers_of_longest_prefix(prop)
            .iter()
            .try_for_each(|owner| self.run_block(owner))
    }

    fn writers_of_longest_prefix(&self, prop: &str) -> &'a [BlockRef] {
        let graph = &self.record.artifact.eval_graph;
        let direct = graph.demand_writers_for(prop);
        if !direct.is_empty() {
            return direct;
        }
        let mut end = prop.len();
        while let Some(dot) = prop[..end].rfind('.') {
            let owners = graph.demand_writers_for(&prop[..dot]);
            if !owners.is_empty() {
                return owners;
            }
            end = dot;
        }
        &[]
    }

    fn run_block(&mut self, owner: &BlockRef) -> Result<(), EvaluationError> {
        if self.ran.contains(owner) || !self.in_progress.insert(owner.clone()) {
            return Ok(());
        }
        let result = self.run_block_inner(owner);
        self.in_progress.remove(owner);
        if result.is_ok() {
            self.ran.insert(owner.clone());
        }
        result
    }

    fn run_block_inner(&mut self, owner: &BlockRef) -> Result<(), EvaluationError> {
        let artifact = self.record.artifact;
        let Some(rule) = artifact.rule_by_ref.get(owner) else {
            return Ok(());
        };
        let rule = rule.clone();

        if let Some(plan) = artifact.read_plans.get(owner) {
            for path in plan.unconditional.iter() {
                self.demand(path)?;
            }
        }

        let iterated = match rule.write_scope(&artifact.classifier) {
            WriteScope::Entity(entity) => artifact
                .entity_sources
                .get(entity.as_ref())
                .map(|src| (entity, src.path.clone(), src.owner.clone())),
            _ => None,
        };

        let selection = self.record.select(owner, &rule, iterated.as_ref())?;
        for path in selection.reads(artifact.read_plans.get(owner)) {
            self.demand(&path)?;
        }
        Ok(self.record.commit(owner, &rule, selection)?)
    }
}

trait StoreOps {
    fn hydrate_references(&self, reference_fields: &[ReferenceField], pool_index: &RefPoolIndex);
    fn snapshot(&self, order: &[PropertyPath]) -> HashMap<Arc<str>, Variable>;
}

impl StoreOps for Variable {
    fn hydrate_references(&self, reference_fields: &[ReferenceField], pool_index: &RefPoolIndex) {
        for field in reference_fields {
            let Some(lookup) = pool_index.pool_for(field.target.as_ref()) else {
                continue;
            };
            let Some(ref_var) = self.dot(field.path.as_ref()) else {
                continue;
            };

            if field.array {
                let Some(ref_arr) = ref_var.as_array() else {
                    continue;
                };
                let mut borrowed = ref_arr.borrow_mut();
                for slot in borrowed.iter_mut() {
                    if let Some(id) = slot.as_rc_str() {
                        if let Some(obj) = lookup.get(&id) {
                            *slot = obj.shallow_clone();
                        }
                    }
                }
            } else if let Some(id) = ref_var.as_rc_str() {
                if let Some(obj) = lookup.get(&id) {
                    self.dot_insert(field.path.as_ref(), obj.shallow_clone());
                }
            }
        }
    }

    fn snapshot(&self, order: &[PropertyPath]) -> HashMap<Arc<str>, Variable> {
        let mut props = HashMap::new();
        for path in order {
            if let Some(val) = self.dot(path) {
                props.insert(path.clone(), val.deep_clone());
            }
        }
        props
    }
}

impl From<ExecutionError> for EvaluationError {
    fn from(e: ExecutionError) -> Self {
        Self::ExpressionFailed {
            policy_path: e.policy_path,
            block_id: e.block_id,
            expression: e.expression,
            source: e.source,
            partial_trace: None,
        }
    }
}

impl EvaluationError {
    fn with_partial_trace(self, trace: Option<Trace>) -> Self {
        match (self, trace) {
            (
                EvaluationError::ExpressionFailed {
                    policy_path,
                    block_id,
                    expression,
                    source,
                    ..
                },
                Some(trace),
            ) => EvaluationError::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace: Some(Box::new(trace)),
            },
            (other, _) => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EvalArtifact;

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn eval_artifact_is_send_sync() {
        assert_send_sync::<EvalArtifact>();
    }
}
