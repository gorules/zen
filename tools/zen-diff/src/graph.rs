use crate::case::Case;
use crate::encode::Shaped;
use crate::host::{Host, Nodes};
use crate::matrix::{Layout, Mode, Plan};
use crate::outcome::{Guard, Key, Outcome, Recall};
use crate::report::{Collector, ModeStat, PathsOut, Report, Sample};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use zen_engine::columns::Columns;
use zen_engine::loader::DynamicLoader;
use zen_engine::model::DecisionContent;
use zen_engine::trace::TraceFormat;
use zen_engine::{
    Decision, DecisionEngine, DecisionGraphResponse, EngineVersion, EvaluationError,
    EvaluationOptions,
};
use zen_expression::Variable;

type Response = Result<DecisionGraphResponse, Box<EvaluationError>>;

pub struct GraphRun<'a> {
    case: &'a Case,
    plan: &'a Plan,
    host: &'a Host,
    content: Arc<DecisionContent>,
    loader: DynamicLoader,
    key: String,
    memory: bool,
    oracle: Decision,
    memo: HashMap<String, Outcome>,
    collector: Collector,
}

impl<'a> GraphRun<'a> {
    pub fn report(case: &'a Case, plan: &'a Plan, host: &'a Host) -> Report {
        match Self::new(case, plan, host) {
            Ok(run) => run.run(),
            Err(why) => Report::invalid(&case.source, format!("[{}] {why}", case.name)),
        }
    }

    fn new(case: &'a Case, plan: &'a Plan, host: &'a Host) -> Result<GraphRun<'a>, String> {
        let content = Arc::new(Host::content(&case.content)?);
        let (loader, key, memory) = Host::loader(case)?;
        let oracle = Self::build(&content, &loader, EngineVersion::V1)?;
        Ok(GraphRun {
            case,
            plan,
            host,
            content,
            loader,
            key,
            memory,
            oracle,
            memo: HashMap::new(),
            collector: Collector::new(host.max),
        })
    }

    fn build(
        content: &Arc<DecisionContent>,
        loader: &DynamicLoader,
        version: EngineVersion,
    ) -> Result<Decision, String> {
        DecisionEngine::default()
            .with_version(version)
            .with_loader(loader.clone())
            .with_adapter(Arc::new(Nodes))
            .create_decision(content.clone())
            .map_err(|e| e.to_string())
    }

    fn fresh(&self) -> Decision {
        Self::build(&self.content, &self.loader, EngineVersion::V2)
            .unwrap_or_else(|_| self.oracle.with_version(EngineVersion::V2))
    }

    fn compiled(&self) -> Decision {
        let mut decision = self.fresh();
        decision.compile();
        decision
    }

    fn outcome(response: Result<Response, String>) -> Outcome {
        match response {
            Ok(Ok(response)) => Outcome::Value(response.result),
            Ok(Err(error)) => Outcome::graph(&error),
            Err(panic) => Outcome::Panic(panic),
        }
    }

    fn want(&mut self, input: &Variable, traced: bool) -> Outcome {
        let key = format!("{}{}", u8::from(traced), Key::of(&[], input));
        if let Some(found) = self.memo.get(&key) {
            return found.clone();
        }
        let oracle = &self.oracle;
        let host = self.host;
        let options = match traced {
            true => host.traced(TraceFormat::V1),
            false => host.options,
        };
        let outcome = Self::outcome(Guard::catch(|| {
            host.block(oracle.evaluate_with_opts(input.depth_clone(usize::MAX), options))
        }));
        self.memo.insert(key, outcome.clone());
        outcome
    }

    fn cycled(&self, size: usize) -> Vec<Variable> {
        let rows = &self.case.rows;
        (0..size).map(|i| rows[i % rows.len()].fresh()).collect()
    }

    fn run(mut self) -> Report {
        let case = self.case;
        let rows = case.rows.len();
        let wants: Vec<Outcome> = case
            .rows
            .iter()
            .map(|row| self.want(&row.input, false))
            .collect();
        let traced: Vec<Outcome> = case
            .rows
            .iter()
            .map(|row| self.want(&row.input, true))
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
        let decision = self.fresh();
        self.rows(&Mode::plain("single"), &wants, |_, input, host| {
            host.block(decision.evaluate_with_opts(input, host.options))
        });
        let cold = rows.min(self.plan.cold);
        self.cold(&wants[..cold]);
        let compiled = self.compiled();
        self.rows(&Mode::plain("compiled"), &wants, |_, input, host| {
            host.block(compiled.evaluate_with_opts(input, host.options))
        });
        self.engine(&wants);
        for (family, format) in [
            ("traced", TraceFormat::V1),
            ("traced.legacy", TraceFormat::Legacy),
        ] {
            let options = self.host.traced(format);
            self.rows(&Mode::plain(family), &traced, |_, input, host| {
                host.block(compiled.evaluate_with_opts(input, options))
            });
        }
        for size in self.plan.sizes(rows) {
            self.batch(&Mode::sized("batch", size), &wants, self.host.options);
            self.batch(
                &Mode::sized("batch.traced", size),
                &traced,
                self.host.traced(TraceFormat::V1),
            );
        }
        for size in self.plan.sizes(rows) {
            self.columns(&compiled, size);
        }
        zen_engine::diagnostics::set_typed(true);
        if self.host.census {
            self.verdicts(&compiled);
        }
        self.collector.report(case)
    }

    fn rows(
        &mut self,
        mode: &Mode,
        wants: &[Outcome],
        run: impl Fn(usize, Variable, &Host) -> Response,
    ) {
        if !self.plan.wants(mode) || !self.collector.affordable(mode, self.plan.budget) {
            return;
        }
        let mut stat = ModeStat::start(mode, wants.len());
        let host = self.host;
        let case = self.case;
        for (at, (row, want)) in case.rows.iter().zip(wants).enumerate() {
            let got = Self::outcome(Guard::catch(|| run(at, row.fresh(), host)));
            self.collector.compare(
                mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(at),
                    origin: Some(&row.origin),
                    goals: &[],
                    input: &row.input,
                },
                want,
                &got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn cold(&mut self, wants: &[Outcome]) {
        let mode = Mode::plain("cold");
        if !self.plan.wants(&mode) {
            return;
        }
        let mut stat = ModeStat::start(&mode, wants.len());
        let case = self.case;
        for (at, want) in wants.iter().enumerate() {
            let row = &case.rows[at];
            let decision = self.fresh();
            let host = self.host;
            let got = Self::outcome(Guard::catch(|| {
                host.block(decision.evaluate_with_opts(row.fresh(), host.options))
            }));
            self.collector.compare(
                &mode,
                &mut stat,
                Sample {
                    row: at,
                    base: Some(at),
                    origin: Some(&row.origin),
                    goals: &[],
                    input: &row.input,
                },
                want,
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
        let engine = DecisionEngine::default()
            .with_version(EngineVersion::V2)
            .with_loader(self.loader.clone())
            .with_adapter(Arc::new(Nodes));
        if self.memory {
            let failures = engine.compile();
            if !failures.is_empty() {
                self.collector
                    .notes
                    .push(format!("engine compile failures: {}", failures.len()));
            }
        }
        let key = self.key.clone();
        self.rows(&mode, wants, |_, input, host| {
            host.block(engine.evaluate_with_opts(key.as_str(), input, host.options))
        });
    }

    fn batch(&mut self, mode: &Mode, wants: &[Outcome], options: EvaluationOptions) {
        if !self.plan.wants(mode) || !self.collector.affordable(mode, self.plan.budget) {
            return;
        }
        let size = mode.size.unwrap_or(wants.len());
        let inputs = self.cycled(size);
        let mut stat = ModeStat::start(mode, size);
        let decision = self.fresh();
        let host = self.host;
        let results = Guard::catch(|| host.block(decision.evaluate_batch(&inputs, options)));
        let case = self.case;
        let rows = case.rows.len();
        let outcomes: Vec<Outcome> = match results {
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
                    goals: &[],
                    input: &row.input,
                },
                &wants[base],
                got,
                false,
            );
        }
        self.collector.finish_mode(stat, self.host.census);
    }

    fn columns(&mut self, decision: &Decision, size: usize) {
        if !["columns.typed", "columns.lane", "columns.traced"]
            .iter()
            .any(|family| self.plan.wants_family(family))
        {
            return;
        }
        let values: Vec<Value> = self.cycled(size).iter().map(Variable::to_value).collect();
        let mut lane: Option<Decision> = None;
        for layout in Layout::ALL {
            let mut built: Option<Option<Shaped>> = None;
            for encoding in self.plan.encodings.clone() {
                for (family, typed, trace) in [
                    ("columns.typed", true, TraceFormat::Off),
                    ("columns.lane", false, TraceFormat::Off),
                    ("columns.traced", true, TraceFormat::V1),
                ] {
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
                    let target = match typed {
                        true => decision,
                        false => &*lane.get_or_insert_with(|| self.compiled()),
                    };
                    let options = self.host.traced(trace);
                    let mut stat = ModeStat::start(&mode, size);
                    stat.skipped = size.saturating_sub(shaped.rows());
                    let aligned = shaped.rows() == size;
                    let mutated = shaped.with(encoding, |columns| {
                        self.compare_columns(&mode, &mut stat, target, columns, options, aligned)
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
        decision: &Decision,
        columns: &Columns,
        options: EvaluationOptions,
        aligned: bool,
    ) -> bool {
        let host = self.host;
        let case = self.case;
        let rows = case.rows.len();
        let traced = options.trace.is_on();
        let mut recall = Recall::new(rows);
        let before: Vec<Variable> = (0..columns.rows)
            .map(|at| columns.row(at).depth_clone(usize::MAX))
            .collect();
        let output = Guard::catch(|| host.block(decision.evaluate_columns(columns, options)));
        let output = match output {
            Ok(output) => output,
            Err(panic) => {
                let got = Outcome::Panic(panic);
                for (at, input) in before.iter().enumerate() {
                    let base = aligned.then_some(at % rows);
                    let want = recall.get(base, || self.want(input, traced));
                    self.collector.compare(
                        mode,
                        stat,
                        Sample {
                            row: at,
                            base,
                            origin: None,
                            goals: &[],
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
            let base = aligned.then_some(at % rows);
            let want = recall.get(base, || self.want(input, traced));
            let got = match output.errors.get(at).and_then(Option::as_ref) {
                Some(error) => Outcome::graph(error),
                None => match Guard::catch(|| output.row(at)) {
                    Ok(value) => Outcome::Value(value),
                    Err(panic) => Outcome::Panic(panic),
                },
            };
            let origin = base.map(|base| &case.rows[base].origin);
            let sample = || Sample {
                row: at,
                base,
                origin,
                goals: &[],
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

    fn verdicts(&mut self, decision: &Decision) {
        let compiled = match zen_engine::diagnostics::compiled_verdict(decision) {
            Some(Ok(())) => json!("compiled"),
            Some(Err(reason)) => json!({"walker": reason}),
            None => json!("not compiled"),
        };
        let degraded: Vec<Value> = zen_engine::diagnostics::degraded(decision)
            .unwrap_or_default()
            .into_iter()
            .map(|(node, why)| json!({"node": node, "why": why}))
            .collect();
        let values: Vec<Value> = self.case.rows.iter().map(|r| r.input.to_value()).collect();
        let plans: Vec<Value> = Layout::ALL
            .iter()
            .filter_map(|layout| {
                let shaped = Shaped::new(&values, *layout)?;
                let verdict = shaped.with(crate::matrix::Encoding::Plain, |columns| {
                    zen_engine::diagnostics::plan_verdict(decision, columns)
                });
                Some(json!({
                    "layout": layout.name(),
                    "plan": match verdict {
                        Some(Ok(())) => json!("columnar"),
                        Some(Err(reason)) => json!({"refused": reason}),
                        None => json!("none"),
                    },
                }))
            })
            .collect();
        self.collector.verdicts = Some(json!({
            "compiled": compiled,
            "degraded": degraded,
            "plans": plans,
        }));
    }
}
