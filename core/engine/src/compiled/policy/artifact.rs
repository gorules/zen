use crate::compiled::policy::blocks::TableIndexes;
use crate::compiled::policy::private::{Owned, Privacy, Written};
use crate::compiled::policy::validator::InputSchema;
use crate::compiled::policy::{Host, PolicyPlan};
use crate::compiled::shred::{Shaped, Shelved, Shredder};
use crate::policy::evaluator::EvalArtifact;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::context::EvaluationContext;

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use zen_expression::variable::Variable;

use zen_expression::lane::{Bits, Programs};

use crate::compiled::trace::{PolicyTrace, TraceFormat};
use crate::policy::blocks::Block;
use crate::policy::ir::PropertyPath;
use crate::policy::queries::dependency::{DataModelPaths, WriteScope};
use crate::policy::queries::scope::{EntityForm, ReferenceField};
use crate::policy::refs::RefPoolIndex;
use crate::workspace::db::Db;
use crate::workspace::{BlockRef, EvaluateRequest, EvaluationError, EvaluationResult, Trace};

pub(crate) struct Artifact {
    base: Arc<EvalArtifact>,
    pub(crate) input_schema: InputSchema,
    compiled: OnceLock<Arc<PolicyPlan>>,
    goal_plans: Mutex<HashMap<Vec<Arc<str>>, Arc<PolicyPlan>>>,
    requirements: OnceLock<Requirements>,
    goal_checks: Mutex<HashMap<Vec<Arc<str>>, Arc<[Requirement]>>>,
    programs: OnceLock<Arc<Programs>>,
    pub(crate) indexes: TableIndexes,
    documents: Arc<[Arc<crate::model::DecisionContent>]>,
    documents_json: OnceLock<Arc<str>>,
    privacy: OnceLock<Privacy>,
}

impl Deref for Artifact {
    type Target = EvalArtifact;

    fn deref(&self) -> &EvalArtifact {
        &self.base
    }
}

impl Artifact {
    pub(crate) fn new(db: &Db, policy: &str, base: Arc<EvalArtifact>) -> Self {
        Self {
            base,
            input_schema: InputSchema::of(db, policy),
            compiled: OnceLock::new(),
            goal_plans: Mutex::new(HashMap::new()),
            requirements: OnceLock::new(),
            goal_checks: Mutex::new(HashMap::new()),
            programs: OnceLock::new(),
            indexes: TableIndexes::default(),
            documents: Self::release_of(db, policy),
            documents_json: OnceLock::new(),
            privacy: OnceLock::new(),
        }
    }

    fn release_of(db: &Db, policy: &str) -> Arc<[Arc<crate::model::DecisionContent>]> {
        let mut seen: Vec<Arc<str>> = vec![Arc::from(policy)];
        let mut out: Vec<Arc<crate::model::DecisionContent>> = Vec::new();
        let mut at = 0;
        while at < seen.len() {
            let path = seen[at].clone();
            at += 1;
            let Some(doc) = db.raw_document(&path) else {
                continue;
            };
            if let crate::model::DecisionContent::Policy(policy) = doc.as_ref() {
                for import in &policy.0.imports {
                    if !seen.iter().any(|s| s == import) {
                        seen.push(import.clone());
                    }
                }
            }
            out.push(doc);
        }
        Arc::from(out)
    }

    pub(crate) fn snapshot(&self, req: &EvaluateRequest, extras: bool) -> Option<Variable> {
        (req.trace == TraceFormat::V1).then(|| match extras {
            true => req.input.deep_clone(),
            false => req.input.clone(),
        })
    }

    fn documents_json(&self) -> &str {
        self.documents_json.get_or_init(|| {
            Arc::from(serde_json::to_string(&*self.documents).unwrap_or_else(|_| "[]".to_string()))
        })
    }

    fn converted(
        &self,
        request: &Variable,
        trace: PolicyTrace,
        context: &EvaluationContext,
    ) -> PolicyTrace {
        match trace {
            PolicyTrace::Legacy(trace) => PolicyTrace::V1(crate::compiled::trace::policy_v1(
                trace,
                request,
                self.documents_json(),
                Some(&crate::compiled::pinning::evaluation(context)),
            )),
            other => other,
        }
    }

    pub(crate) fn finish(
        &self,
        req: &EvaluateRequest,
        request: Option<Variable>,
        result: Result<EvaluationResult, EvaluationError>,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        let Some(request) = request.filter(|_| req.trace == TraceFormat::V1) else {
            return result;
        };
        match result {
            Ok(mut result) => {
                result.trace = result.trace.map(|t| self.converted(&request, t, context));
                Ok(result)
            }
            Err(EvaluationError::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace,
            }) => Err(EvaluationError::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace: partial_trace
                    .map(|t| Box::new(self.converted(&request, *t, context))),
            }),
            Err(other) => Err(other),
        }
    }

    pub(crate) fn base(&self) -> &Arc<EvalArtifact> {
        &self.base
    }
}

pub(crate) type Iteration = (Arc<str>, Arc<str>, Option<Arc<str>>);

type Evaluated = Result<EvaluationResult, EvaluationError>;

struct One(Option<Evaluated>);

impl FromIterator<Evaluated> for One {
    fn from_iter<I: IntoIterator<Item = Evaluated>>(iter: I) -> Self {
        One(iter.into_iter().next())
    }
}

pub(crate) struct Requirements {
    order: Vec<PropertyPath>,
    goals: Vec<Arc<str>>,
    checks: Vec<Requirement>,
}

struct Requirement {
    path: PropertyPath,
    primary: Probe,
    alternate: Option<Probe>,
}

struct Probe {
    segments: Vec<Arc<str>>,
    optional: Vec<bool>,
    prefixes: Vec<String>,
}

impl Probe {
    fn new(paths: &DataModelPaths, path: &str) -> Self {
        let segments: Vec<Arc<str>> = path.split('.').map(Arc::from).collect();
        let prefixes = (0..segments.len())
            .map(|i| {
                segments[..=i]
                    .iter()
                    .map(|s| s.as_ref())
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .collect();
        Self {
            segments,
            optional: paths.optional_steps(path),
            prefixes,
        }
    }

    fn missing(&self, input: &Variable) -> bool {
        let mut current = input.shallow_clone();
        for (i, segment) in self.segments.iter().enumerate() {
            if current.as_object().is_none() {
                return false;
            }
            let next = current
                .as_object()
                .and_then(|o| o.borrow().get_str(segment).map(Variable::shallow_clone));
            match next {
                Some(Variable::Null) | None => return !self.optional[i..].iter().any(|o| *o),
                Some(v) => current = v,
            }
        }
        false
    }
}

struct Lookup<'c, 'r> {
    columns: &'r [(&'c str, zen_expression::lane::Column<'c>)],
    index: Option<(HashMap<&'c str, usize>, HashMap<&'c str, Vec<usize>>)>,
}

impl<'c, 'r> Lookup<'c, 'r> {
    const NARROW: usize = 16;

    fn new(columns: &'r zen_expression::lane::Columns<'c>) -> Self {
        let columns = columns.columns.as_slice();
        if columns.len() <= Self::NARROW {
            return Self {
                columns,
                index: None,
            };
        }
        let mut exact = HashMap::with_capacity(columns.len());
        let mut under: HashMap<&'c str, Vec<usize>> = HashMap::new();
        for (at, (path, _)) in columns.iter().enumerate() {
            let path: &'c str = path;
            exact.entry(path).or_insert(at);
            for (dot, _) in path.match_indices('.') {
                under.entry(&path[..dot]).or_default().push(at);
            }
        }
        Self {
            columns,
            index: Some((exact, under)),
        }
    }

    fn exact(&self, path: &str) -> Option<usize> {
        match &self.index {
            Some((exact, _)) => exact.get(path).copied(),
            None => {
                let (len, last) = (path.len(), path.as_bytes().last());
                self.columns
                    .iter()
                    .position(|(p, _)| p.len() == len && p.as_bytes().last() == last && *p == path)
            }
        }
    }

    fn under(&self, path: &str, mut test: impl FnMut(usize) -> bool) -> bool {
        match &self.index {
            Some((_, under)) => under
                .get(path)
                .is_some_and(|ats| ats.iter().any(|at| test(*at))),
            None => self.columns.iter().enumerate().any(|(at, (p, _))| {
                p.len() > path.len()
                    && p.as_bytes()[path.len()] == b'.'
                    && p.starts_with(path)
                    && test(at)
            }),
        }
    }
}

struct Steps<'p, 'l, 'c, 'r> {
    probe: &'p Probe,
    lookup: &'l Lookup<'c, 'r>,
}

impl<'p, 'l, 'c, 'r> Steps<'p, 'l, 'c, 'r> {
    fn new(probe: &'p Probe, lookup: &'l Lookup<'c, 'r>) -> Self {
        Self { probe, lookup }
    }

    fn coded(column: &zen_expression::lane::Column) -> Option<usize> {
        use zen_expression::lane::{Dictionary, Values};
        match column.values {
            Values::Dict {
                values:
                    values @ (Dictionary::Text { .. }
                    | Dictionary::Scaled { .. }
                    | Dictionary::Bool { .. }),
                ..
            } => Some(values.len()),
            _ => None,
        }
    }

    fn held(column: &zen_expression::lane::Column, row: usize) -> bool {
        use zen_expression::lane::Values;
        match (column.values, Self::coded(column)) {
            (Values::Dict { .. }, Some(len)) => {
                column.valid(row) && column.code(row).is_some_and(|key| key < len)
            }
            (Values::Any(_) | Values::Dict { .. }, _) => {
                column.valid(row) && !matches!(column.variable(row), Variable::Null)
            }
            _ => column.valid(row),
        }
    }

    fn solid(column: &zen_expression::lane::Column, rows: usize) -> bool {
        use zen_expression::lane::Values;
        let full = column
            .validity
            .is_none_or(|(bits, offset)| Self::ones(bits, offset, rows));
        match (column.values, Self::coded(column)) {
            (Values::Dict { keys, .. }, Some(len)) => {
                full && keys.get(..rows).is_some_and(|keys| {
                    keys.iter()
                        .all(|&key| usize::try_from(key).is_ok_and(|key| key < len))
                })
            }
            (values, _) => full && !matches!(values, Values::Any(_) | Values::Dict { .. }),
        }
    }

    fn ones(bits: &[u64], offset: usize, rows: usize) -> bool {
        (0..rows.div_ceil(64)).all(|w| {
            let take = (rows - (w << 6)).min(64);
            let mask = match take {
                64 => u64::MAX,
                _ => (1u64 << take) - 1,
            };
            Bits::word(bits, offset + (w << 6), take) & mask == mask
        })
    }

    fn always(&self, columns: &zen_expression::lane::Columns) -> bool {
        let rows = columns.rows;
        let last = self.probe.prefixes.len();
        for (i, path) in self.probe.prefixes.iter().enumerate() {
            if let Some(at) = self.lookup.exact(path) {
                let column = &columns.columns[at].1;
                return Self::solid(column, rows)
                    && (i + 1 == last
                        || !matches!(column.values, zen_expression::lane::Values::Struct { .. }));
            }
            if !self
                .lookup
                .under(path, |at| Self::solid(&columns.columns[at].1, rows))
            {
                return false;
            }
        }
        true
    }

    fn missing(&self, columns: &zen_expression::lane::Columns, row: usize) -> bool {
        let absent = |i: usize| !self.probe.optional[i..].iter().any(|o| *o);
        let last = self.probe.prefixes.len();
        for (i, path) in self.probe.prefixes.iter().enumerate() {
            if let Some(at) = self.lookup.exact(path) {
                let column = &columns.columns[at].1;
                if !Self::held(column, row) {
                    return absent(i);
                }
                if i + 1 == last {
                    return false;
                }
                let nested = matches!(
                    column.values,
                    zen_expression::lane::Values::Any(_)
                        | zen_expression::lane::Values::Struct { .. }
                );
                let value = if nested {
                    column.variable(row)
                } else {
                    Variable::Null
                };
                return match value {
                    Variable::Object(_) => Probe {
                        segments: self.probe.segments[i + 1..].to_vec(),
                        optional: self.probe.optional[i + 1..].to_vec(),
                        prefixes: Vec::new(),
                    }
                    .missing(&column.variable(row)),
                    _ => false,
                };
            }
            if !self
                .lookup
                .under(path, |at| Self::exists(&columns.columns[at].1, row))
            {
                return absent(i);
            }
        }
        false
    }

    fn exists(column: &zen_expression::lane::Column, row: usize) -> bool {
        match Self::coded(column) {
            Some(_) => Self::held(column, row),
            None => column.valid(row),
        }
    }
}

impl Requirement {
    fn missing(&self, input: &Variable) -> bool {
        if !self.primary.missing(input) {
            return false;
        }
        self.alternate
            .as_ref()
            .is_none_or(|alternate| alternate.missing(input))
    }
}

type Checked = (std::sync::Weak<crate::workspace::db::Snapshot>, Arc<Artifact>);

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
        if let Some(artifact) = artifacts.checked(db, &req.policy_path) {
            return artifact.evaluate(req, false, context);
        }
        if db.is_graph(&req.policy_path) {
            return Err(EvaluationError::GraphNotEvaluable(req.policy_path.clone()));
        }
        if db.raw_policy(&req.policy_path).is_none() {
            return Err(EvaluationError::PolicyNotFound(req.policy_path.clone()));
        }
        Self::check_imports_resolved(db, &req.policy_path)?;
        let artifact = artifacts.get(db, &req.policy_path);
        artifacts.check(db, &req.policy_path, &artifact);
        artifact.evaluate(req, false, context)
    }

    pub(crate) fn enhance_trace(
        db: &Db,
        artifacts: &Artifacts,
        req: &EvaluateRequest,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        if db.is_graph(&req.policy_path) {
            return Err(EvaluationError::GraphNotEvaluable(req.policy_path.clone()));
        }
        if db.raw_policy(&req.policy_path).is_none() {
            return Err(EvaluationError::PolicyNotFound(req.policy_path.clone()));
        }
        Self::check_imports_resolved(db, &req.policy_path)?;
        let mut req = req.clone();
        if req.trace != crate::compiled::trace::TraceFormat::V1 {
            req.trace = crate::compiled::trace::TraceFormat::Legacy;
        }
        artifacts
            .get(db, &req.policy_path)
            .evaluate(&req, true, context)
    }

    pub(crate) fn evaluate_columns<'a>(
        db: &Db,
        artifacts: &Artifacts,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &'a zen_expression::lane::Columns<'a>,
        context: &EvaluationContext,
    ) -> Result<crate::compiled::ColumnarOutput<'a>, EvaluationError> {
        let probe = EvaluateRequest {
            policy_path: policy_path.clone(),
            input: Variable::Null,
            goals: goals.to_vec(),
            trace: crate::compiled::trace::TraceFormat::Off,
        };
        Self::check_evaluable(db, &probe)?;
        let artifact = artifacts.get(db, policy_path);
        Ok(artifact
            .plan(goals)
            .evaluate_columns(&artifact, policy_path, goals, columns, context))
    }

    pub(crate) fn evaluate_batch(
        db: &Db,
        artifacts: &Artifacts,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let mut results: Vec<Option<Result<EvaluationResult, EvaluationError>>> =
            (0..requests.len()).map(|_| None).collect();
        let mut groups: Vec<(Arc<str>, Vec<usize>)> = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            match Self::check_evaluable(db, request) {
                Err(error) => results[index] = Some(Err(error)),
                Ok(()) => match groups.iter_mut().find(|(p, _)| *p == request.policy_path) {
                    Some((_, members)) => members.push(index),
                    None => groups.push((request.policy_path.clone(), vec![index])),
                },
            }
        }
        for (path, members) in groups {
            let artifact = artifacts.get(db, &path);
            let batch: Vec<EvaluateRequest> =
                members.iter().map(|&i| requests[i].clone()).collect();
            let evaluated = artifact.evaluate_batch(&batch, &context.rows(&members));
            for (index, result) in members.into_iter().zip(evaluated) {
                results[index] = Some(result);
            }
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(EvaluationError::PolicyNotFound(Arc::from("")))))
            .collect()
    }

    pub(crate) fn check_evaluable(db: &Db, req: &EvaluateRequest) -> Result<(), EvaluationError> {
        if db.is_graph(&req.policy_path) {
            return Err(EvaluationError::GraphNotEvaluable(req.policy_path.clone()));
        }
        if db.raw_policy(&req.policy_path).is_none() {
            return Err(EvaluationError::PolicyNotFound(req.policy_path.clone()));
        }
        Self::check_imports_resolved(db, &req.policy_path)
    }

    fn check_imports_resolved(db: &Db, entry: &Arc<str>) -> Result<(), EvaluationError> {
        if db
            .parsed(entry)
            .is_none_or(|parsed| parsed.policy.imports().is_empty())
        {
            return Ok(());
        }
        let mut visited: HashSet<Arc<str>> = HashSet::new();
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
        self.evaluate(&request, false, &invocation.context)
    }

    pub(crate) fn evaluate(
        &self,
        req: &EvaluateRequest,
        extras: bool,
        context: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        let plan = self.plan(&req.goals);
        if !req.trace.is_on() && !extras {
            if let One(Some(result)) =
                self.columned::<One>(&plan, std::slice::from_ref(req), context)
            {
                return result;
            }
        }
        let request = self.snapshot(req, extras);
        self.finish(
            req,
            request,
            plan.traced(self, req, extras, context),
            context,
        )
    }

    fn columned<C: FromIterator<Evaluated>>(
        &self,
        plan: &PolicyPlan,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
    ) -> C {
        let Some(first) = requests.first() else {
            return std::iter::empty().collect();
        };
        if let Some(goal) = first
            .goals
            .iter()
            .find(|goal| !self.eval_graph.contains(*goal))
        {
            return requests
                .iter()
                .map(|_| Err(EvaluationError::GoalNotFound(goal.clone())))
                .collect();
        }
        if let [request] = requests {
            if let Some(error) = self.invalid(request, context.timezone()) {
                return std::iter::once(Err(error)).collect();
            }
            if let Variable::Object(_) = request.input {
                let start = std::time::Instant::now();
                let inputs = std::slice::from_ref(&request.input);
                let shelved = Shredder::row(&request.input);
                return self.shredded(plan, requests, inputs, &shelved, context, start, true);
            }
        }
        let missing = || Err(EvaluationError::PolicyNotFound(first.policy_path.clone()));
        let mut results: Vec<Option<Result<EvaluationResult, EvaluationError>>> =
            (0..requests.len()).map(|_| None).collect();
        let objects: Vec<usize> = (0..requests.len())
            .filter(|&row| matches!(requests[row].input, Variable::Object(_)))
            .collect();
        if objects.len() < requests.len() {
            let picked: Vec<EvaluateRequest> =
                objects.iter().map(|&row| requests[row].clone()).collect();
            let evaluated: Vec<Evaluated> = self.columned(plan, &picked, &context.rows(&objects));
            Self::placed(&mut results, &objects, evaluated);
            return results
                .into_iter()
                .enumerate()
                .map(|(row, result)| {
                    result
                        .or_else(|| {
                            plan.evaluate(
                                self,
                                std::slice::from_ref(&requests[row]),
                                &context.at(row),
                            )
                            .pop()
                        })
                        .unwrap_or_else(missing)
                })
                .collect();
        }
        let start = std::time::Instant::now();
        let inputs: Vec<Variable> = requests.iter().map(|r| r.input.clone()).collect();
        let groups = match Shredder::shaped(&inputs, Self::SHAPE_ROWS, Self::SHAPES) {
            Shaped::Kept(shelved) => {
                return self.shredded(plan, requests, &inputs, &shelved, context, start, false)
            }
            Shaped::Split(groups) => groups,
        };
        for (rows, shelved) in groups {
            let picked: Vec<EvaluateRequest> =
                rows.iter().map(|&row| requests[row].clone()).collect();
            let inputs: Vec<Variable> = rows.iter().map(|&row| inputs[row].clone()).collect();
            let evaluated: Vec<Evaluated> = self.shredded(
                plan,
                &picked,
                &inputs,
                &shelved,
                &context.rows(&rows),
                start,
                false,
            );
            Self::placed(&mut results, &rows, evaluated);
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or_else(missing))
            .collect()
    }

    const SHAPE_ROWS: usize = 16;
    const SHAPES: usize = 4;

    fn placed(
        results: &mut [Option<Result<EvaluationResult, EvaluationError>>],
        rows: &[usize],
        evaluated: Vec<Evaluated>,
    ) {
        for (&row, result) in rows.iter().zip(evaluated) {
            results[row] = Some(result);
        }
    }

    fn shredded<C: FromIterator<Evaluated>>(
        &self,
        plan: &PolicyPlan,
        requests: &[EvaluateRequest],
        inputs: &[Variable],
        shelved: &Shelved,
        context: &EvaluationContext,
        start: std::time::Instant,
        validated: bool,
    ) -> C {
        let Some(first) = requests.first() else {
            return std::iter::empty().collect();
        };
        let columns = shelved.columns();
        let mut output = plan.evaluate_shredded(
            self,
            &first.policy_path,
            &first.goals,
            &columns,
            Some(inputs),
            Some(shelved),
            context,
            validated,
        );
        let mut errors = std::mem::take(&mut output.errors).into_iter();
        let duration = start.elapsed();
        (0..requests.len())
            .map(|row| match errors.next().flatten() {
                None => Ok(EvaluationResult {
                    output: output.row(row),
                    duration,
                    trace: None,
                }),
                Some(error) => match std::rc::Rc::try_unwrap(error) {
                    Ok(crate::EvaluationError::Policy(error)) => Err(error),
                    _ => plan
                        .evaluate(self, std::slice::from_ref(&requests[row]), &context.at(row))
                        .pop()
                        .unwrap_or_else(|| {
                            Err(EvaluationError::PolicyNotFound(first.policy_path.clone()))
                        }),
                },
            })
            .collect()
    }

    const GOAL_PLANS: usize = 32;

    fn plan(&self, goals: &[Arc<str>]) -> Planned<'_> {
        if goals.is_empty() {
            return Planned::Shared(self.compiled.get_or_init(|| {
                Arc::new(PolicyPlan::compile(
                    self,
                    self.eval_graph.terminal_sinks(&self.members),
                ))
            }));
        }
        if let Some(plan) = self
            .goal_plans
            .lock()
            .ok()
            .and_then(|p| p.get(goals).cloned())
        {
            return Planned::Owned(plan);
        }
        let plan = Arc::new(PolicyPlan::compile(self, goals.to_vec()));
        if let Ok(mut plans) = self.goal_plans.lock() {
            if plans.len() >= Self::GOAL_PLANS {
                plans.clear();
            }
            plans.insert(goals.to_vec(), plan.clone());
        }
        Planned::Owned(plan)
    }

    pub(crate) fn evaluate_batch(
        &self,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let owned: Vec<EvaluateRequest> = requests
            .iter()
            .map(|request| EvaluateRequest {
                input: request.input.deep_clone(),
                ..request.clone()
            })
            .collect();
        let requests = owned.as_slice();
        let mut results: Vec<Option<Result<EvaluationResult, EvaluationError>>> =
            (0..requests.len()).map(|_| None).collect();
        let mut groups: Vec<(&[Arc<str>], Vec<usize>)> = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            match request.trace.is_on() {
                true => {
                    let context = context.at(index);
                    let snapshot = self.snapshot(request, false);
                    let traced = self
                        .plan(&request.goals)
                        .traced(self, request, false, &context);
                    results[index] = Some(self.finish(request, snapshot, traced, &context))
                }
                false => match groups
                    .iter_mut()
                    .find(|(g, _)| *g == request.goals.as_slice())
                {
                    Some((_, members)) => members.push(index),
                    None => groups.push((&request.goals, vec![index])),
                },
            }
        }
        for (goals, members) in groups {
            let batch: Vec<EvaluateRequest> =
                members.iter().map(|&i| requests[i].clone()).collect();
            let evaluated: Vec<Evaluated> =
                self.columned(&self.plan(goals), &batch, &context.rows(&members));
            for (index, result) in members.into_iter().zip(evaluated) {
                results[index] = Some(result);
            }
        }
        results.into_iter().flatten().collect()
    }

    pub(crate) fn prepare(
        &self,
        req: &EvaluateRequest,
        tz: zen_expression::context::Timezone,
        private: bool,
    ) -> Result<(Variable, Vec<PropertyPath>), EvaluationError> {
        let input = self
            .input_schema
            .convert_dates(&req.input, tz)
            .unwrap_or_else(|| req.input.clone());
        self.validate_request(req, &input)?;
        let store = self.store(&input, private);
        let order_to_run = self.compute_order_to_run(req, &store)?;
        Ok((store, order_to_run))
    }

    pub(crate) fn stored(
        &self,
        req: &EvaluateRequest,
        tz: zen_expression::context::Timezone,
        private: bool,
        validated: bool,
    ) -> Result<Variable, EvaluationError> {
        let input = self
            .input_schema
            .convert_dates(&req.input, tz)
            .unwrap_or_else(|| req.input.clone());
        match validated {
            true => {
                if let Some(goal) = req.goals.iter().find(|g| !self.eval_graph.contains(g)) {
                    return Err(EvaluationError::GoalNotFound(goal.clone()));
                }
            }
            false => self.validate_request(req, &input)?,
        }
        let store = self.store(&input, private);
        self.missing_inputs(req, &store)?;
        Ok(store)
    }

    fn missing_inputs(
        &self,
        req: &EvaluateRequest,
        input: &Variable,
    ) -> Result<(), EvaluationError> {
        let (goals, checks) = match req.goals.is_empty() {
            true => {
                let requirements = self.requirements();
                (&requirements.goals, None)
            }
            false => match self.goal_checks(&req.goals) {
                Some(checks) => (&req.goals, Some(checks)),
                None => return self.compute_order_to_run(req, input).map(|_| ()),
            },
        };
        let checks: &[Requirement] = match &checks {
            Some(checks) => checks,
            None => &self.requirements().checks,
        };
        let mut missing: Vec<PropertyPath> = checks
            .iter()
            .filter(|check| check.missing(input))
            .map(|check| check.path.clone())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort();
        Err(EvaluationError::MissingRequiredInputs {
            goals: goals.clone(),
            missing,
        })
    }

    fn store(&self, input: &Variable, private: bool) -> Variable {
        let store = input.depth_clone(1);
        let ref_targets: HashSet<Arc<str>> = self
            .reference_fields
            .iter()
            .map(|f| f.target.clone())
            .collect();
        let privacy = private.then(|| self.privacy());
        let pools = privacy.map_or(&[][..], |privacy| privacy.pools.as_slice());
        let mut owned = match pools.is_empty() {
            true => Owned::default(),
            false => Owned::tracked(),
        };
        for target in pools {
            let Some(pool) = store.dot(target.as_ref()) else {
                continue;
            };
            let Some(items) = pool.as_array() else {
                continue;
            };
            let members: Vec<Variable> = items
                .borrow()
                .iter()
                .map(|item| item.depth_clone(1))
                .collect();
            members.iter().for_each(|member| owned.own(member));
            let copy = Variable::from_array(members);
            owned.own(&copy);
            store.unshared_insert(target.as_ref(), copy);
        }
        let pool_index = RefPoolIndex::from_input(&store, ref_targets);
        store.hydrate_references(&self.reference_fields, &pool_index);
        if let Some(privacy) = privacy {
            privacy.written.apply(&mut owned, &store);
        }
        store
    }

    fn invalid(
        &self,
        request: &EvaluateRequest,
        tz: zen_expression::context::Timezone,
    ) -> Option<EvaluationError> {
        let errors = self.input_schema.validate(&request.input);
        if errors.is_empty() {
            return None;
        }
        let errors = match self.input_schema.has_dates() {
            true => match self.input_schema.convert_dates(&request.input, tz) {
                Some(converted) => self.input_schema.validate(&converted),
                None => errors,
            },
            false => errors,
        };
        (!errors.is_empty()).then_some(EvaluationError::InputValidationFailed { errors })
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

    pub(crate) fn sure(
        &self,
        columns: &zen_expression::lane::Columns,
        goals: &[Arc<str>],
        converted: bool,
        resolved: bool,
        validated: bool,
    ) -> Option<smallvec::SmallVec<[bool; 16]>> {
        if !resolved && !self.reference_fields.is_empty() {
            return None;
        }
        let checked = validated;
        let goal_checks;
        let checks: &[Requirement] = match goals.is_empty() {
            true => &self.requirements().checks,
            false => {
                goal_checks = self.goal_checks(goals)?;
                &goal_checks
            }
        };
        let schema = match checked {
            true => Some(smallvec::smallvec![true; columns.rows]),
            false => self
                .input_schema
                .sure(columns, converted, resolved)
                .map(smallvec::SmallVec::from_vec),
        };
        let Some(mut sure) = schema else {
            if crate::compiled::census::Census::on() {
                crate::compiled::census::Census::record(
                    format!(
                        "policy unsure | schema none | converted {converted} resolved {resolved}"
                    ),
                    columns.rows,
                    0,
                );
            }
            return None;
        };
        let lookup = Lookup::new(columns);
        for check in checks {
            let primary = Steps::new(&check.primary, &lookup);
            let several = columns.rows > 1;
            if several && primary.always(columns) {
                continue;
            }
            let alternate = check.alternate.as_ref().map(|a| Steps::new(a, &lookup));
            if several && alternate.as_ref().is_some_and(|a| a.always(columns)) {
                continue;
            }
            let mut dropped = 0;
            for (row, sure) in sure.iter_mut().enumerate() {
                if *sure
                    && primary.missing(columns, row)
                    && alternate.as_ref().is_none_or(|a| a.missing(columns, row))
                {
                    *sure = false;
                    dropped += 1;
                }
            }
            if dropped > 0 && crate::compiled::census::Census::on() {
                crate::compiled::census::Census::record(
                    format!(
                        "policy unsure | requirement | {}",
                        check.primary.segments.join(".")
                    ),
                    dropped,
                    0,
                );
            }
        }
        for check in checks {
            self.referred(&check.primary, columns, &mut sure);
        }
        Some(sure)
    }

    fn goal_checks(&self, goals: &[Arc<str>]) -> Option<Arc<[Requirement]>> {
        if goals.iter().any(|goal| !self.eval_graph.contains(goal)) {
            return None;
        }
        let mut cache = self.goal_checks.lock().ok()?;
        Some(
            cache
                .entry(goals.to_vec())
                .or_insert_with(|| self.checks_for(goals).into())
                .clone(),
        )
    }

    fn checks_for(&self, goals: &[Arc<str>]) -> Vec<Requirement> {
        let visible = &self.members;
        let entity_form = EntityForm::new(&self.entity_sources);
        self.eval_graph
            .reachable_input_paths(goals, visible)
            .into_iter()
            .filter(|p| {
                !entity_form
                    .rewrite(p)
                    .is_some_and(|entity| self.eval_graph.written_at(&entity, visible))
            })
            .map(|path| {
                let alternate = path.split_once('.').and_then(|(entity, rest)| {
                    let src = self.entity_sources.get(entity)?;
                    Some(Probe::new(
                        &self.data_model_paths,
                        &format!("{}.{}", src.path, rest),
                    ))
                });
                Requirement {
                    primary: Probe::new(&self.data_model_paths, &path),
                    alternate,
                    path,
                }
            })
            .collect()
    }

    fn referred(&self, probe: &Probe, columns: &zen_expression::lane::Columns, sure: &mut [bool]) {
        let Some((field, depth)) = self.reference_fields.iter().find_map(|field| {
            let depth = field.path.split('.').count();
            (!field.array
                && depth < probe.segments.len()
                && probe.prefixes.get(depth - 1).map(String::as_str) == Some(field.path.as_ref()))
            .then_some((field, depth))
        }) else {
            return;
        };
        let Some(key) = columns.find(&field.path).map(|at| columns.columns[at].1) else {
            return;
        };
        let pool = columns.find(&field.target).map(|at| columns.columns[at].1);
        let rest = Probe {
            segments: probe.segments[depth..].to_vec(),
            optional: probe.optional[depth..].to_vec(),
            prefixes: Vec::new(),
        };
        for (row, sure) in sure.iter_mut().enumerate() {
            if !*sure || !key.valid(row) {
                continue;
            }
            let variable;
            let id: &str = match key.text(row) {
                Some(id) => id,
                None => {
                    variable = key.variable(row);
                    match &variable {
                        Variable::String(id) => id,
                        _ => continue,
                    }
                }
            };
            let items = pool.map(|pool| pool.variable(row));
            let item = items.as_ref().and_then(Variable::as_array).and_then(|items| {
                items
                    .borrow()
                    .iter()
                    .rev()
                    .find(|item| {
                        item.as_object().is_some_and(|object| {
                            matches!(object.borrow().get_str("id"), Some(Variable::String(at)) if at.as_str() == id)
                        })
                    })
                    .map(Variable::shallow_clone)
            });
            if item.is_none_or(|item| rest.missing(&item)) {
                *sure = false;
            }
        }
    }

    fn requirements(&self) -> &Requirements {
        self.requirements.get_or_init(|| {
            let visible = &self.members;
            let order: Vec<PropertyPath> = self
                .execution_order
                .iter()
                .filter(|path| {
                    self.eval_graph
                        .writer_for(path)
                        .is_some_and(|o| visible.contains(&o.policy_path))
                })
                .cloned()
                .collect();
            let goals = self.eval_graph.terminal_sinks(visible);
            let checks = self.checks_for(&goals);
            Requirements {
                order,
                goals,
                checks,
            }
        })
    }

    fn compute_order_to_run(
        &self,
        req: &EvaluateRequest,
        input: &Variable,
    ) -> Result<Vec<PropertyPath>, EvaluationError> {
        if req.goals.is_empty() {
            let requirements = self.requirements();
            let mut missing: Vec<PropertyPath> = requirements
                .checks
                .iter()
                .filter(|check| check.missing(input))
                .map(|check| check.path.clone())
                .collect();
            if !missing.is_empty() {
                missing.sort();
                return Err(EvaluationError::MissingRequiredInputs {
                    goals: requirements.goals.clone(),
                    missing,
                });
            }
            return Ok(requirements.order.clone());
        }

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

impl Artifact {
    pub(crate) fn privatise(&self, store: &Variable) {
        self.privacy().written.apply(&mut Owned::default(), store);
    }

    fn privacy(&self) -> &Privacy {
        self.privacy.get_or_init(|| {
            let mut root = Written::default();
            for rule in self.rule_by_ref.values() {
                let paths = rule.write_paths();
                let Some((_, source, owner)) = self.iteration(rule) else {
                    paths.iter().for_each(|path| root.parents(path));
                    continue;
                };
                let owner_path = source.rsplit_once('.').map(|(path, _)| path);
                for path in &paths {
                    let Some((_, relative)) = path.split_once('.') else {
                        continue;
                    };
                    if let (Some(name), Some(owner_path)) = (owner.as_deref(), owner_path) {
                        if let Some(rest) = relative
                            .strip_prefix(name)
                            .and_then(|rest| rest.strip_prefix('.'))
                        {
                            root.parents(&format!("{owner_path}.{rest}"));
                        }
                    }
                    root.at(&source).members().parents(relative);
                }
            }
            let mut pools: Vec<Arc<str>> = self
                .reference_fields
                .iter()
                .filter(|field| root.reaches(&field.target) || root.reaches(&field.path))
                .map(|field| field.target.clone())
                .collect();
            pools.sort();
            pools.dedup();
            Privacy {
                written: root,
                pools,
            }
        })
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

    pub(crate) fn programs(&self) -> Arc<Programs> {
        self.programs
            .get_or_init(|| {
                Arc::new(Host::programs(
                    self.rule_by_ref
                        .iter()
                        .filter(|(owner, _)| self.members.contains(&owner.policy_path))
                        .map(|(_, rule)| rule.as_ref()),
                ))
            })
            .clone()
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

impl From<crate::policy::blocks::ExecutionError> for EvaluationError {
    fn from(error: crate::policy::blocks::ExecutionError) -> Self {
        <crate::workspace::types::EvaluationError>::from(error).into()
    }
}

impl EvaluationError {
    pub(crate) fn partially_traced(self, trace: Option<Trace>) -> Self {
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
                partial_trace: Some(Box::new(crate::compiled::trace::PolicyTrace::Legacy(trace))),
            },
            (other, _) => other,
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
    use super::EvalArtifact;

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn eval_artifact_is_send_sync() {
        assert_send_sync::<EvalArtifact>();
    }
}
