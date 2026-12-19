use super::{Key, PolicyPlan};
use crate::compiled::core::special::Specialized;
use crate::compiled::policy::validator::InputSchema;
use crate::policy::evaluator::EvalArtifact;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::context::EvaluationContext;

use ahash::{HashMap, HashMapExt, HashSet};
use zen_expression::variable::Variable;

use crate::compiled::trace::PolicyTrace;
use crate::policy::blocks::Block;
use crate::policy::queries::dependency::WriteScope;
use crate::policy::queries::scope::ReferenceField;
use crate::policy::refs::RefPoolIndex;
use crate::workspace::db::Db;
use crate::workspace::{BlockRef, EvaluateRequest, EvaluationError, EvaluationResult};

struct Pending {
    goals: Arc<[Key]>,
    plan: OnceLock<Arc<PolicyPlan>>,
}

type GoalPlans = Specialized<Arc<[Key]>, Arc<Pending>, 16>;

pub(crate) struct Artifact {
    base: Arc<EvalArtifact>,
    pub(crate) input_schema: InputSchema,
    compiled: OnceLock<Arc<PolicyPlan>>,
    goal_plans: Mutex<GoalPlans>,
    pub(super) sinks: Arc<[Key]>,
    pub(super) targets: Box<[Key]>,
}

impl Deref for Artifact {
    type Target = EvalArtifact;

    fn deref(&self) -> &EvalArtifact {
        &self.base
    }
}

impl Artifact {
    pub(crate) fn new(db: &Db, policy: &str, base: Arc<EvalArtifact>) -> Self {
        let input_schema = InputSchema::of(db, policy);
        let mut targets = input_schema.targets().clone();
        targets.extend(base.reference_fields.iter().map(|f| f.target.clone()));
        Self {
            sinks: base.eval_graph.terminal_sinks(&base.members).into(),
            targets: targets.into_iter().collect(),
            base,
            input_schema,
            compiled: OnceLock::new(),
            goal_plans: Default::default(),
        }
    }

    pub(crate) fn base(&self) -> &Arc<EvalArtifact> {
        &self.base
    }
}

pub(super) type Iteration = (Arc<str>, Arc<str>, Option<Arc<str>>);

type Checked = (
    std::sync::Weak<crate::workspace::db::Snapshot>,
    Arc<Artifact>,
);

pub(crate) struct Artifacts {
    kept: std::cell::RefCell<HashMap<Arc<str>, Arc<Artifact>>>,
    checked: std::cell::RefCell<HashMap<Arc<str>, Checked>>,
}

impl Default for Artifacts {
    fn default() -> Self {
        Self {
            kept: std::cell::RefCell::new(HashMap::new()),
            checked: std::cell::RefCell::new(HashMap::new()),
        }
    }
}

impl Artifacts {
    fn checked(&self, db: &Db, policy: &str) -> Option<Arc<Artifact>> {
        let snapshot = db.snapshot();
        let checked = self.checked.borrow();
        let (seen, artifact) = checked.get(policy)?;
        (std::sync::Weak::as_ptr(seen) == Arc::as_ptr(&snapshot)).then(|| artifact.clone())
    }

    fn check(&self, db: &Db, policy: &Arc<str>, artifact: &Arc<Artifact>) {
        let snapshot = Arc::downgrade(&db.snapshot());
        self.checked
            .borrow_mut()
            .insert(policy.clone(), (snapshot, artifact.clone()));
    }

    // Import resolution belongs to the workspace snapshot, independently
    // of the request shape, goals, trace setting or execution mode.
    fn resolve(&self, db: &Db, path: &Arc<str>) -> Result<Arc<Artifact>, EvaluationError> {
        if let Some(artifact) = self.checked(db, path) {
            return Ok(artifact);
        }
        Runtime::check_path(db, path)?;
        let artifact = self.get(db, path);
        self.check(db, path, &artifact);
        Ok(artifact)
    }

    pub(crate) fn get(&self, db: &Db, policy: &str) -> Arc<Artifact> {
        let base = db.eval_artifact(policy);
        if let Some(kept) = self.kept.borrow().get(policy) {
            if Arc::ptr_eq(kept.base(), &base) {
                return kept.clone();
            }
        }
        let artifact = Arc::new(Artifact::new(db, policy, base));
        self.kept
            .borrow_mut()
            .insert(Arc::from(policy), artifact.clone());
        artifact
    }
}

pub(crate) struct Runtime;

impl Runtime {
    pub(crate) fn evaluate(
        db: &Db,
        artifacts: &Artifacts,
        req: &EvaluateRequest,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        let artifact = artifacts.resolve(db, &req.policy_path)?;
        artifact.evaluate(req, context)
    }

    pub(crate) fn enhance_trace(
        db: &Db,
        artifacts: &Artifacts,
        req: &EvaluateRequest,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        let artifact = artifacts.resolve(db, &req.policy_path)?;
        artifact.enhanced(req, context)
    }

    pub(crate) fn evaluate_columns<'a>(
        db: &Db,
        artifacts: &Artifacts,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &'a zen_expression::lane::Columns<'a>,
        context: &EvaluationContext,
        traced: bool,
    ) -> Result<crate::compiled::ColumnarOutput<'a>, EvaluationError> {
        let artifact = artifacts.resolve(db, policy_path)?;
        let (output, traces) =
            artifact
                .plan(goals)
                .evaluate_columns(&artifact, policy_path, columns, context, traced);
        if !traced {
            return Ok(output);
        }
        let mut traces = traces.into_iter();
        let rendered: Vec<Option<PolicyTrace>> =
            (0..output.rows).map(|_| traces.next().flatten()).collect();
        Ok(output.rendered_policy(rendered))
    }

    pub(crate) fn evaluate_batch(
        db: &Db,
        artifacts: &Artifacts,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let Some(first) = requests.first() else {
            return Vec::new();
        };
        if requests.iter().all(|r| r.policy_path == first.policy_path) {
            if let Ok(artifact) = artifacts.resolve(db, &first.policy_path) {
                return artifact.evaluate_batch(requests, context);
            }
        }
        let mut results: Vec<Option<Result<EvaluationResult, EvaluationError>>> =
            (0..requests.len()).map(|_| None).collect();
        // Keep first-appearance order for evaluation and preserve original
        // coordinates when returning to the caller.
        let mut groups: Vec<(Arc<Artifact>, Vec<usize>)> = Vec::new();
        let mut by_path = HashMap::new();
        for (index, request) in requests.iter().enumerate() {
            let group = match by_path.get(&request.policy_path) {
                Some(&group) => group,
                None => match artifacts.resolve(db, &request.policy_path) {
                    Err(error) => {
                        results[index] = Some(Err(error));
                        continue;
                    }
                    Ok(artifact) => {
                        let group = groups.len();
                        groups.push((artifact, Vec::new()));
                        by_path.insert(request.policy_path.clone(), group);
                        group
                    }
                },
            };
            groups[group].1.push(index);
        }
        for (artifact, members) in groups {
            artifact.groups(requests, members, context, &mut results);
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(EvaluationError::PolicyNotFound(Arc::from("")))))
            .collect()
    }

    pub(crate) fn check_evaluable(db: &Db, req: &EvaluateRequest) -> Result<(), EvaluationError> {
        Self::check_path(db, &req.policy_path)
    }

    fn check_path(db: &Db, path: &Arc<str>) -> Result<(), EvaluationError> {
        if db.is_graph(path) {
            return Err(EvaluationError::GraphNotEvaluable(path.clone()));
        }
        if db.raw_policy(path).is_none() {
            return Err(EvaluationError::PolicyNotFound(path.clone()));
        }
        Self::check_imports_resolved(db, path)
    }

    fn check_imports_resolved(db: &Db, entry: &Arc<str>) -> Result<(), EvaluationError> {
        if db
            .parsed(entry)
            .is_none_or(|parsed| parsed.policy.imports().is_empty())
        {
            return Ok(());
        }
        let mut visited: HashSet<Arc<str>> = HashSet::default();
        let mut queue: Vec<Arc<str>> = vec![entry.clone()];
        visited.insert(entry.clone());

        while let Some(path) = queue.pop() {
            let Some(parsed) = db.parsed(&path) else {
                continue;
            };
            for import in parsed.policy.imports() {
                if db.raw_policy(import).is_none() {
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

impl Artifact {
    pub(crate) fn evaluate_entry(
        &self,
        key: &str,
        input: Variable,
        invocation: &crate::compiled::pinning::Invocation,
    ) -> Result<EvaluationResult, EvaluationError> {
        let request = EvaluateRequest {
            policy_path: Arc::from(key),
            input,
            goals: Vec::new(),
            trace: invocation.trace,
        };
        self.evaluate(&request, &invocation.context)
    }

    pub(crate) fn evaluate(
        &self,
        req: &EvaluateRequest,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.evaluated(req, context, false)
    }

    fn enhanced(
        &self,
        req: &EvaluateRequest,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.evaluated(req, context, true)
    }

    fn evaluated(
        &self,
        req: &EvaluateRequest,
        context: &EvaluationContext,
        extras: bool,
    ) -> Result<EvaluationResult, EvaluationError> {
        self.plan(&req.goals)
            .requests(self, std::slice::from_ref(req), context, extras)
            .pop()
            .expect("one result per request")
    }

    fn plan(&self, goals: &[Key]) -> Planned<'_> {
        if goals.is_empty() || goals == self.sinks.as_ref() {
            return Planned::Shared(
                self.compiled
                    .get_or_init(|| Arc::new(PolicyPlan::compile(self, self.sinks.clone()))),
            );
        }
        // Publish the cell under the lock. Compiling, waiting for another
        // compiler and evaluating a plan all happen after the lock is gone.
        let cell = {
            let mut plans = self.goal_plans.lock().unwrap_or_else(|e| e.into_inner());
            plans.get(goals).unwrap_or_else(|| {
                let cell = Arc::new(Pending {
                    goals: Arc::from(goals),
                    plan: OnceLock::new(),
                });
                plans.insert_new(cell.goals.clone(), cell.clone());
                cell
            })
        };
        Planned::Owned(
            cell.plan
                .get_or_init(|| Arc::new(PolicyPlan::compile(self, cell.goals.clone())))
                .clone(),
        )
    }

    pub(crate) fn evaluate_batch(
        &self,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let Some(first) = requests.first() else {
            return Vec::new();
        };
        if requests.len() <= crate::compiled::runtime::WIDTH
            && requests[1..]
                .iter()
                .all(|req| req.trace == first.trace && req.goals == first.goals)
        {
            return self
                .plan(&first.goals)
                .requests(self, requests, context, false);
        }
        let mut results: Vec<_> = (0..requests.len()).map(|_| None).collect();
        self.groups(
            requests,
            (0..requests.len()).collect(),
            context,
            &mut results,
        );
        results
            .into_iter()
            .map(|row| row.expect("one result per request"))
            .collect()
    }

    fn groups(
        &self,
        requests: &[EvaluateRequest],
        members: Vec<usize>,
        context: &EvaluationContext,
        results: &mut [Option<Result<EvaluationResult, EvaluationError>>],
    ) {
        let key = |index: usize| {
            let req = &requests[index];
            (req.goals.as_slice(), req.trace)
        };
        let first = key(members[0]);
        if members.iter().all(|&index| key(index) == first) {
            self.group(requests, &members, context, results);
            return;
        }
        // Hash borrowed goal slices, execute in order of first appearance
        // and preserve the original row coordinates for picks and draws.
        let mut groups = Vec::<Vec<usize>>::new();
        let mut positions = HashMap::new();
        for index in members {
            let group = *positions.entry(key(index)).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[group].push(index);
        }
        for members in groups {
            self.group(requests, &members, context, results);
        }
    }

    fn group(
        &self,
        requests: &[EvaluateRequest],
        members: &[usize],
        context: &EvaluationContext,
        results: &mut [Option<Result<EvaluationResult, EvaluationError>>],
    ) {
        let plan = self.plan(&requests[members[0]].goals);
        for chunk in members.chunks(crate::compiled::runtime::WIDTH) {
            let batch = chunk.iter().map(|&i| &requests[i]);
            let evaluated = plan.requests(self, batch, &context.rows(chunk), false);
            for (&index, result) in chunk.iter().zip(evaluated) {
                results[index] = Some(result);
            }
        }
    }

    // The rule index belongs to the entire workspace. Analysis must be
    // limited to the entry policy and its transitive imports.
    pub(super) fn rules(&self) -> impl Iterator<Item = (&BlockRef, &Arc<Block>)> {
        self.rule_by_ref
            .iter()
            .filter(|(key, _)| self.members.contains(&key.policy_path))
    }

    pub(crate) fn iteration(&self, rule: &Block) -> Option<Iteration> {
        match rule.write_scope(&self.classifier) {
            WriteScope::Entity(entity) => self
                .entity_sources
                .get(entity.as_ref())
                .map(|src| (entity, src.path.clone(), src.owner.clone())),
            _ => None,
        }
    }

    pub(crate) fn writers_of_longest_prefix(&self, prop: &str) -> &[BlockRef] {
        let graph = &self.eval_graph;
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
}

pub(crate) trait StoreOps {
    fn hydrate_references(&self, reference_fields: &[ReferenceField], pool_index: &RefPoolIndex);
    fn unshared_insert(&self, path: &str, value: Variable);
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
            let replaced = match (field.array, ref_var.as_array()) {
                (true, Some(items)) => {
                    let items = items.borrow();
                    let found = |slot: &Variable| {
                        slot.as_rc_str()
                            .and_then(|id| lookup.get(&id).map(Variable::shallow_clone))
                    };
                    match items.iter().any(|slot| found(slot).is_some()) {
                        true => Some(Variable::from_array(
                            items
                                .iter()
                                .map(|slot| found(slot).unwrap_or_else(|| slot.shallow_clone()))
                                .collect(),
                        )),
                        false => None,
                    }
                }
                (true, None) => None,
                (false, _) => ref_var
                    .as_rc_str()
                    .and_then(|id| lookup.get(&id).map(Variable::shallow_clone)),
            };
            if let Some(value) = replaced {
                self.unshared_insert(field.path.as_ref(), value);
            }
        }
    }

    fn unshared_insert(&self, path: &str, value: Variable) {
        let (parents, last) = match path.rsplit_once('.') {
            Some((parents, last)) => (Some(parents), last),
            None => (None, path),
        };
        let mut head = self.shallow_clone();
        for part in parents.into_iter().flat_map(|parents| parents.split('.')) {
            let Some(object) = head.as_object() else {
                return;
            };
            let Some(child) = object.borrow().get_str(part).map(Variable::shallow_clone) else {
                return;
            };
            if !child.is_object() {
                return;
            }
            let copied = child.depth_clone(1);
            object.borrow_mut().insert_str(part, copied.shallow_clone());
            head = copied;
        }
        if let Some(object) = head.as_object() {
            object.borrow_mut().insert_str(last, value);
        }
    }
}

enum Planned<'p> {
    Shared(&'p Arc<PolicyPlan>),
    Owned(Arc<PolicyPlan>),
}

impl std::ops::Deref for Planned<'_> {
    type Target = PolicyPlan;

    fn deref(&self) -> &PolicyPlan {
        match self {
            Planned::Shared(plan) => plan,
            Planned::Owned(plan) => plan,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Artifact, EvalArtifact};

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn eval_artifact_is_send_sync() {
        assert_send_sync::<EvalArtifact>();
        assert_send_sync::<Artifact>();
    }
}
