use crate::case::{Case, Row};
use crate::encode::Shaped;
use crate::host::Host;
use crate::matrix::{Layout, Mode, Plan};
use crate::outcome::{Guard, Key, Outcome, Recall};
use crate::report::{Collector, ModeStat, PathsOut, Report, Sample};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use zen_engine::columns::Columns;
use zen_engine::loader::MemoryLoader;
use zen_engine::model::DecisionContent;
use zen_engine::policy::{
    EvaluateRequest, EvaluationError, EvaluationResult, PolicyWorkspace, Severity,
};
use zen_engine::trace::TraceFormat;
use zen_engine::{DecisionEngine, EngineVersion};
use zen_expression::Variable;

type Evaluated = Result<EvaluationResult, EvaluationError>;

pub struct PolicyRun<'a> {
    case: &'a Case,
    plan: &'a Plan,
    host: &'a Host,
    workspace: PolicyWorkspace,
    engine: DecisionEngine,
    path: Arc<str>,
    memo: HashMap<String, Outcome>,
    collector: Collector,
    blocking: Vec<String>,
}

impl<'a> PolicyRun<'a> {
    pub fn report(case: &'a Case, plan: &'a Plan, host: &'a Host) -> Report {
        match Self::new(case, plan, host) {
            Ok(run) => run.run(),
            Err(report) => *report,
        }
    }

    fn new(case: &'a Case, plan: &'a Plan, host: &'a Host) -> Result<PolicyRun<'a>, Box<Report>> {
        let invalid = |why: String| {
            Box::new(Report::invalid(
                &case.source,
                format!("[{}] {why}", case.name),
            ))
        };
        let mut workspace = PolicyWorkspace::new().with_version(EngineVersion::V2);
        let loader = Arc::new(MemoryLoader::default());
        let policy = |value: &Value| {
            serde_json::from_value(value.clone()).map_err(|e| format!("invalid policy: {e}"))
        };
        workspace.set_policy(Host::MAIN, policy(&case.content).map_err(invalid)?);
        loader.add(Host::MAIN, Host::content(&case.content).map_err(invalid)?);
        for (key, document) in &case.documents {
            match document.get("nodes") {
                Some(_) => {
                    let content: DecisionContent = Host::content(document).map_err(invalid)?;
                    workspace.set_document(key.as_str(), content);
                }
                None => workspace.set_policy(key.as_str(), policy(document).map_err(invalid)?),
            }
            loader.add(key.as_str(), Host::content(document).map_err(invalid)?);
        }
        let mut blocking: Vec<String> =
            zen_engine::diagnostics::evaluation_diagnostics(&workspace, Host::MAIN)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .map(|d| {
                    serde_json::to_value(d.code)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default()
                })
                .collect();
        blocking.sort();
        blocking.dedup();
        if !blocking.is_empty() && !host.ungated && !case.ungated {
            return Err(Box::new(Report::gated(case, &blocking)));
        }
        let engine = DecisionEngine::default()
            .with_version(EngineVersion::V2)
            .with_loader(loader);
        Ok(PolicyRun {
            case,
            plan,
            host,
            workspace,
            engine,
            path: Arc::from(Host::MAIN),
            memo: HashMap::new(),
            collector: Collector::new(host.max),
            blocking,
        })
    }

    fn request(&self, input: Variable, goals: &[Arc<str>], trace: TraceFormat) -> EvaluateRequest {
        EvaluateRequest {
            policy_path: self.path.clone(),
            input,
            goals: goals.to_vec(),
            trace,
        }
    }

    fn outcome(result: Result<Evaluated, String>) -> Outcome {
        match result {
            Ok(Ok(result)) => Outcome::Value(result.output),
            Ok(Err(error)) => Outcome::policy(&error),
            Err(panic) => Outcome::Panic(panic),
        }
    }

    fn want(&mut self, goals: &[Arc<str>], input: &Variable) -> Outcome {
        let key = Key::of(goals, input);
        if let Some(found) = self.memo.get(&key) {
            return found.clone();
        }
        let request = self.request(input.depth_clone(usize::MAX), goals, TraceFormat::Off);
        let now = self.host.options.now;
        let workspace = &self.workspace;
        let outcome = Self::outcome(Guard::catch(|| {
            workspace.evaluate_with_driver(&request, now)
        }));
        self.memo.insert(key, outcome.clone());
        outcome
    }

    fn run(mut self) -> Report {
        let case = self.case;
        let rows = case.rows.len();
        let wants: Vec<Outcome> = case
            .rows
            .iter()
            .map(|row| self.want(&row.goals, &row.input))
            .collect();
        for (at, row) in case.rows.iter().enumerate() {
            self.collector.expect(at, &row.origin, &wants[at]);
        }
        let nondeterministic = case.nondeterministic();
        if !nondeterministic.is_empty() {
            self.collector.notes.push(format!(
                "content uses {}; V1 is not seeded, so differences there may be noise",
                nondeterministic.join(", ")
            ));
        }
        let options = self.host.options;
        self.rows(&Mode::plain("single"), &wants, |run, row| {
            let request = run.request(row.fresh(), &row.goals, TraceFormat::Off);
            run.workspace.evaluate_pinned(&request, &options)
        });
        self.rows(&Mode::plain("traced"), &wants, |run, row| {
            let request = run.request(row.fresh(), &row.goals, TraceFormat::V1);
            run.workspace.evaluate_pinned(&request, &options)
        });
        self.enhanced();
        self.engine(&wants);
        for size in self.plan.sizes(rows) {
            self.batch(&Mode::sized("batch", size), &wants);
        }
        let mut groups: Vec<Vec<Arc<str>>> = Vec::new();
        for row in &case.rows {
            if !groups.contains(&row.goals) {
                groups.push(row.goals.clone());
            }
        }
        for goals in groups {
            let members: Vec<&Row> = case.rows.iter().filter(|r| r.goals == goals).collect();
            for size in self.plan.sizes(members.len()) {
                self.columns(&goals, &members, size);
            }
        }
        zen_engine::diagnostics::set_typed(true);
        self.collector.report(case)
    }

    fn rows(
        &mut self,
        mode: &Mode,
        wants: &[Outcome],
        evaluate: impl Fn(&PolicyRun, &Row) -> Evaluated,
    ) {
        if !self.plan.wants(mode) || !self.collector.affordable(mode, self.plan.budget) {
            return;
        }
        let mut stat = ModeStat::start(mode, wants.len());
        let case = self.case;
        for (at, (row, want)) in case.rows.iter().zip(wants).enumerate() {
            let got = Self::outcome(Guard::catch(|| evaluate(self, row)));
            self.collector.compare(
                mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(at),
                    origin: Some(&row.origin),
                    goals: &row.goals,
                    input: &row.input,
                },
                want,
                &got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn enhanced(&mut self) {
        let mode = Mode::plain("enhanced");
        if !self.plan.wants(&mode) {
            return;
        }
        let case = self.case;
        let mut stat = ModeStat::start(&mode, case.rows.len());
        let options = self.host.options;
        for (at, row) in case.rows.iter().enumerate() {
            let reference = self.request(row.fresh(), &row.goals, TraceFormat::Off);
            let request = self.request(row.fresh(), &row.goals, TraceFormat::Off);
            let workspace = &self.workspace;
            let want = Self::outcome(Guard::catch(|| {
                workspace.enhance_trace_with_driver(&reference, options.now)
            }));
            let got = Self::outcome(Guard::catch(|| {
                workspace.enhance_trace_pinned(&request, &options)
            }));
            self.collector.compare(
                &mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(at),
                    origin: Some(&row.origin),
                    goals: &row.goals,
                    input: &row.input,
                },
                &want,
                &got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn engine(&mut self, wants: &[Outcome]) {
        let mode = Mode::plain("engine");
        if !self.plan.wants(&mode) {
            return;
        }
        if !self.blocking.is_empty() {
            self.collector.notes.push(format!(
                "engine: skipped, DecisionEngine refuses policies with blocking diagnostics {:?}",
                self.blocking
            ));
            return;
        }
        let case = self.case;
        let mut stat = ModeStat::start(&mode, case.rows.len());
        let host = self.host;
        for (at, (row, want)) in case.rows.iter().zip(wants).enumerate() {
            if !row.goals.is_empty() {
                stat.skipped += 1;
                continue;
            }
            let engine = &self.engine;
            let got = match Guard::catch(|| {
                host.block(engine.evaluate_with_opts(Host::MAIN, row.fresh(), host.options))
            }) {
                Ok(Ok(response)) => Outcome::Value(response.result),
                Ok(Err(error)) => Outcome::graph(&error),
                Err(panic) => Outcome::Panic(panic),
            };
            self.collector.compare(
                &mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(at),
                    origin: Some(&row.origin),
                    goals: &row.goals,
                    input: &row.input,
                },
                want,
                &got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn batch(&mut self, mode: &Mode, wants: &[Outcome]) {
        if !self.plan.wants(mode) || !self.collector.affordable(mode, self.plan.budget) {
            return;
        }
        let case = self.case;
        let rows = case.rows.len();
        let size = mode.size.unwrap_or(rows);
        let requests: Vec<EvaluateRequest> = (0..size)
            .map(|at| {
                let row = &case.rows[at % rows];
                self.request(row.fresh(), &row.goals, TraceFormat::Off)
            })
            .collect();
        let mut stat = ModeStat::start(mode, size);
        let workspace = &self.workspace;
        let options = self.host.options;
        let outcomes: Vec<Outcome> =
            match Guard::catch(|| workspace.evaluate_batch_pinned(&requests, &options)) {
                Ok(results) => results.into_iter().map(|r| Self::outcome(Ok(r))).collect(),
                Err(panic) => vec![Outcome::Panic(panic); size],
            };
        for (at, got) in outcomes.iter().enumerate() {
            let base = at % rows;
            let row = &case.rows[base];
            self.collector.compare(
                mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(base),
                    origin: Some(&row.origin),
                    goals: &row.goals,
                    input: &row.input,
                },
                &wants[base],
                got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn columns(&mut self, goals: &[Arc<str>], members: &[&Row], size: usize) {
        if !["columns.typed", "columns.lane"]
            .iter()
            .any(|family| self.plan.wants_family(family))
        {
            return;
        }
        let values: Vec<Value> = (0..size)
            .map(|at| members[at % members.len()].input.to_value())
            .collect();
        for layout in Layout::ALL {
            let mut built: Option<Option<Shaped>> = None;
            for encoding in self.plan.encodings.clone() {
                for (family, typed) in [("columns.typed", true), ("columns.lane", false)] {
                    let mode = Mode::columns(family, layout, encoding, size);
                    if !self.plan.wants(&mode)
                        || !self.collector.affordable(&mode, self.plan.budget)
                    {
                        continue;
                    }
                    let Some(shaped) = built.get_or_insert_with(|| Shaped::new(&values, layout))
                    else {
                        continue;
                    };
                    zen_engine::diagnostics::set_typed(typed);
                    let mut stat = ModeStat::start(&mode, size);
                    stat.skipped = size.saturating_sub(shaped.rows());
                    let aligned = shaped.rows() == size;
                    let mutated = shaped.with(encoding, |columns| {
                        self.compare_columns(&mode, &mut stat, goals, members, columns, aligned)
                    });
                    self.collector.finish_mode(stat, self.host.census);
                    if mutated {
                        built = None;
                    }
                }
            }
        }
    }

    fn compare_columns(
        &mut self,
        mode: &Mode,
        stat: &mut ModeStat,
        goals: &[Arc<str>],
        members: &[&Row],
        columns: &Columns,
        aligned: bool,
    ) -> bool {
        let case = self.case;
        let bases: Vec<Option<usize>> = members
            .iter()
            .map(|member| case.rows.iter().position(|row| std::ptr::eq(row, *member)))
            .collect();
        let slot = |at: usize| aligned.then_some(at % members.len());
        let mut recall = Recall::new(members.len());
        let workspace = &self.workspace;
        let path = &self.path;
        let options = self.host.options;
        let before: Vec<Variable> = (0..columns.rows)
            .map(|at| columns.row(at).depth_clone(usize::MAX))
            .collect();
        let output = match Guard::catch(|| {
            workspace.evaluate_columns_pinned(path, goals, columns, &options)
        }) {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                stat.skipped += columns.rows;
                self.collector
                    .notes
                    .push(format!("{mode}: columns refused: {error}"));
                return false;
            }
            Err(panic) => {
                let got = Outcome::Panic(panic);
                for (at, input) in before.iter().enumerate() {
                    let want = recall.get(slot(at), || self.want(goals, input));
                    self.collector.compare(
                        mode,
                        stat,
                        Sample {
                            row: at,
                            base: None,
                            origin: None,
                            goals,
                            input,
                        },
                        &want,
                        &got,
                        true,
                    );
                }
                return false;
            }
        };
        let paths = zen_engine::diagnostics::paths(&output);
        let total = stat.paths.get_or_insert_with(PathsOut::default);
        total.typed += paths.typed;
        total.laned += paths.laned;
        total.hosted += paths.hosted;
        let mut mutated = false;
        for (at, input) in before.iter().enumerate() {
            let want = recall.get(slot(at), || self.want(goals, input));
            let got = match output.errors.get(at).and_then(Option::as_ref) {
                Some(error) => Outcome::graph(error),
                None => match Guard::catch(|| output.row(at)) {
                    Ok(value) => Outcome::Value(value),
                    Err(panic) => Outcome::Panic(panic),
                },
            };
            let member = slot(at).map(|at| members[at]);
            let base = slot(at).and_then(|at| bases[at]);
            let sample = || Sample {
                row: at,
                base,
                origin: member.map(|m| &m.origin),
                goals,
                input,
            };
            self.collector
                .compare(mode, stat, sample(), &want, &got, std::env::var_os("ZEN_DIFF_STRICT").is_none());
            mutated |= self
                .collector
                .mutated(mode, stat, sample(), input, &columns.row(at));
        }
        mutated
    }
}
