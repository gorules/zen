//! Storage bindings for the column VM. A frame has a parent selection,
//! an optional presence selection and (between Enter and Leave) an indexed
//! member domain. Selection and commit may live in different frames.
use super::{fuse::Body, Live, Native, Pass, PolicyPlan, Segment, Units};
use crate::compiled::census::Census;
use crate::compiled::policy::schedule::Targets;
use crate::compiled::vm::{self, Code, Edges};
use std::{convert::Infallible, rc::Rc, sync::Arc};

pub(super) struct Frame {
    body: Arc<Body>,
    rows: Live,
    gated: Option<Live>,
    members: Option<Units>,
    seen: usize,
}

impl Frame {
    fn active(&self) -> &[usize] {
        self.gated.as_deref().unwrap_or(&self.rows)
    }
}

impl Pass<'_, '_> {
    /// Sequential member dependencies need an ordered wave for each
    /// sibling position. All independent parents stay in that same wave.
    fn apply(
        &mut self,
        frame: &Frame,
        block: usize,
        publish: bool,
        mut apply: impl FnMut(&mut Self, Option<&Units>, &[usize]),
    ) {
        let rows = frame.active();
        if rows.is_empty() {
            return;
        }
        self.recorded(publish.then_some(block), rows);
        if let Some(domain) = &frame.members {
            let at = domain.member.expect("member domain");
            if publish && self.sequential(at, block) {
                for (units, owners) in self.waves(at, &domain.units, &domain.owners) {
                    let wave = Units {
                        member: Some(at),
                        units,
                        owners,
                    };
                    apply(self, Some(&wave), rows);
                }
                return;
            }
        }
        apply(self, frame.members.as_ref(), rows);
    }

    fn targets(&self, block: usize, row: usize) -> Targets {
        let demand = self.demand(block, row);
        self.step.targets(&self.plan.blocks, &demand)
    }
}

impl vm::Machine for Pass<'_, '_> {
    type Target = Arc<Segment>;
    type Rows = Live;
    type Mark = ();
    type Frame = Frame;
    type Error = Infallible;

    fn activate(&mut self, target: Self::Target, mut rows: Live) -> Result<Frame, Infallible> {
        let seen = self.fallback.fell();
        if seen > 0 {
            rows.retain(|row| !self.fallback.fallen(*row));
        }
        self.walked(&target, &rows);
        let body = self.instructions(&target, &rows);
        self.step = target;
        Census::movement("policy native frame", rows.len(), 0);
        Ok(Frame {
            body,
            rows,
            gated: None,
            members: None,
            seen,
        })
    }

    fn code<'f>(&self, frame: &'f Frame) -> &'f Code {
        &frame.body.code
    }

    fn mark(&self, _: &Frame) {}

    fn live(&mut self, frame: &mut Frame, pc: usize) -> bool {
        if frame.seen != self.fallback.fell() {
            frame.seen = self.fallback.fell();
            frame.rows.retain(|row| !self.fallback.fallen(*row));
        }
        if !self.state.failures.is_empty() {
            let floor = frame.body.floors[pc];
            frame
                .rows
                .retain(|row| self.state.failures.precedes(*row, floor));
        }
        !frame.rows.is_empty()
    }

    fn finish(&mut self, _: Frame) -> Result<(), Infallible> {
        Ok(())
    }

    fn branch(&mut self, frame: Frame, edges: &mut Edges<Self>) -> Result<(), Infallible> {
        let block = self.step.branch();
        route(
            &self.step,
            self.plan,
            frame.rows,
            edges,
            |row| self.selection(block, row),
            |row| self.targets(block, row),
        );
        Ok(())
    }

    fn enter(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        debug_assert!(frame.gated.is_none() && frame.members.is_none());
        if let Some(gate) = self.plan.gate(block) {
            frame.gated = self.gated(gate, &frame.rows);
        }
        let Some(owner) = &self.owners[block] else {
            return Ok(());
        };
        if self.absent.contains(owner) {
            frame.gated = Some(Live::new());
            return Ok(());
        }
        let selected = self.members.has(block) || self.chosen.has(block);
        let rows = frame.active();
        let reason = if let Some(at) = self.entity_of(block) {
            if self.supported(at, block) {
                let (units, owners) = self.kids(at, rows);
                frame.members = Some(Units {
                    member: Some(at),
                    units,
                    owners,
                });
                return Ok(());
            }
            if selected || self.sheet.entities[at].cached() {
                Some("member block unsupported after selection")
            } else {
                self.retire(at);
                None
            }
        } else {
            selected.then_some("member block without entity after selection")
        };
        if let Some(reason) = reason {
            Self::dropped(reason, rows.len());
            for &row in rows {
                self.fall(row, reason);
            }
        } else {
            self.delegate(block, rows);
        }
        frame.gated = Some(Live::new());
        Ok(())
    }

    fn leave(&mut self, frame: &mut Frame, _: u32) -> Result<(), Infallible> {
        frame.members = None;
        frame.gated = None;
        Ok(())
    }

    fn compute(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.counts.laned += 1;
        self.apply(frame, block, true, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(Native::Expression { key, program }) = plan.flat(block).native() else {
                return pass.delegate(block, rows);
            };
            if let Some(units) = domain {
                let at = units.member.expect("entered member domain");
                let (leaf, failed) = pass.member_run(at, program, &units.units, &units.owners);
                pass.staged(&[super::Stage::Expression(block)], &units.owners);
                pass.member_fail(&units.owners, &failed);
                pass.member_write(at, key, leaf, &units.units);
            } else {
                let inputs = pass.bindings(block);
                pass.expression(block, key, program, inputs, rows);
            }
        });
        Ok(())
    }

    fn assert(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.counts.laned += 1;
        self.apply(frame, block, true, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(Native::Assertion { ir, conditions }) = plan.flat(block).native() else {
                return pass.delegate(block, rows);
            };
            match domain {
                Some(u) => pass.member_assertion(
                    u.member.expect("entered member domain"),
                    block,
                    u,
                    ir,
                    conditions,
                ),
                None => pass.assertion(block, ir, conditions, rows),
            }
        });
        Ok(())
    }

    fn match_arm(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.counts.laned += 1;
        self.apply(frame, block, false, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(Native::Match {
                conditions, pick, ..
            }) = plan.flat(block).native()
            else {
                return pass.delegate(block, rows);
            };
            // Most complete matches lower directly into the enclosing
            // region. Only a split select/commit needs arm indices.
            let pick = pick
                .get_or_init(|| zen_expression::lane::Region::selector(conditions).map(Box::new));
            if let Some(u) = domain {
                pass.member_match(
                    u.member.expect("entered member domain"),
                    block,
                    u,
                    conditions,
                    pick.as_deref(),
                );
            } else {
                pass.select(block, conditions, pick.as_deref(), rows);
                pass.rows_tested(block, rows);
            }
        });
        Ok(())
    }

    fn commit(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.apply(frame, block, true, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(Native::Match {
                ir,
                values,
                constants,
                ..
            }) = plan.flat(block).native()
            else {
                return pass.delegate(block, rows);
            };
            match domain {
                Some(u) => pass.member_commit(
                    u.member.expect("entered member domain"),
                    block,
                    u,
                    ir,
                    values,
                    constants,
                ),
                None => pass.commit(block, ir, values, constants, rows),
            }
        });
        Ok(())
    }

    fn lookup(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.counts.laned += 1;
        self.apply(frame, block, false, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(table) = plan.flat(block).table.as_ref() else {
                return pass.delegate(block, rows);
            };
            match domain {
                Some(u) => pass.table_select(block, table, u),
                None => pass.table_select(block, table, &Units::roots(rows)),
            }
        });
        Ok(())
    }

    fn write(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let block = id as usize;
        self.apply(frame, block, true, |pass, domain, rows| {
            let plan = pass.plan;
            let Some(table) = plan.flat(block).table.as_ref() else {
                return pass.delegate(block, rows);
            };
            match domain {
                Some(u) => pass.table_commit(block, table, u),
                None => pass.table_commit(block, table, &Units::roots(rows)),
            }
        });
        Ok(())
    }

    fn fused(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let group = &frame.body.groups[id as usize];
        let rows = frame.active();
        if !rows.is_empty() {
            self.counts.laned += group.blocks.len();
            Census::movement("fused block rows", group.blocks.len() * rows.len(), 0);
            self.run_region(&group.program, &group.blocks, frame.members.as_ref(), rows);
        }
        Ok(())
    }
}

impl Units {
    fn roots(rows: &[usize]) -> Self {
        let units: Rc<[usize]> = rows.into();
        Self {
            member: None,
            owners: units.clone(),
            units,
        }
    }
}

pub(super) fn route(
    segment: &Segment,
    plan: &PolicyPlan,
    rows: Live,
    edges: &mut Vec<(Arc<Segment>, Live)>,
    selection: impl Fn(usize) -> Option<Vec<u32>>,
    resolve: impl Fn(usize) -> Targets,
) {
    if let [row] = rows[..] {
        let to = segment.child(plan, resolve(row));
        edges.push((to, rows));
        return;
    }
    // Group by actual dependencies. A table with hundreds of distinct
    // arm histories can have only one continuation.
    let mut groups = Vec::<(Targets, Live)>::new();
    let mut memo = ahash::HashMap::<Vec<u32>, usize>::default();
    let mut by_target = ahash::HashMap::<Targets, usize>::default();
    for row in rows {
        let key = selection(row);
        if let Some(&i) = key.as_ref().and_then(|k| memo.get(k)) {
            groups[i].1.push(row);
            continue;
        }
        let targets = resolve(row);
        let at = *by_target.entry(targets.clone()).or_insert_with(|| {
            let index = groups.len();
            groups.push((targets, Live::new()));
            index
        });
        groups[at].1.push(row);
        if let Some(key) = key {
            memo.insert(key, at);
        }
    }
    for (targets, rows) in groups {
        edges.push((segment.child(plan, targets), rows));
    }
}

#[cfg(test)]
mod tests {
    use super::super::EvalArtifact;
    use super::*;
    use crate::compiled::vm::{Exit, Inst};
    use crate::workspace::db::Db;
    use serde_json::{json, Value};
    use zen_expression::context::EvaluationContext;
    use zen_expression::lane::{Column, Columns, Values};

    fn policy(library: Value, main: Value) -> EvalArtifact {
        let mut db = Db::new();
        let schema = json!({"type":"dataModel","id":"model","props":{"data":{
            "name":"acct","scope":"entity","properties":[
                {"id":"seed","name":"seed","type":"number","array":false,"optional":false}
            ]
        }}});
        for (name, doc) in [
            ("lib", json!({"blocks":[schema,library]})),
            ("middle", json!({"imports":["lib"],"blocks":[]})),
            ("main", json!({"imports":["middle"],"blocks":[main]})),
        ] {
            db.set_policy(
                name.into(),
                Arc::new(serde_json::from_value(doc).expect("policy")),
            );
        }
        EvalArtifact::new(&db, "main", db.eval_artifact("main"))
    }

    #[test]
    fn different_arms_share_imported_table_but_retain_their_picks() {
        let artifact = policy(
            json!({"id":"fees","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                "outputs":[{"id":"o","name":"","field":"acct.fee"}],
                "rules":[{"_id":"double","i":"","o":"acct.seed * 2"}]
            }}}),
            json!({"id":"answer","type":"match","props":{"data":{
                "key":"acct.result","arms":[
                    {"id":"big","condition":"acct.seed > 2","value":"acct.fee + 1"},
                    {"id":"small","condition":"acct.seed > 0","value":"acct.fee"},
                    {"id":"none","condition":"","value":"0"}
                ]
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let columns = Columns::new(4).column("acct.seed", Column::new(Values::I64(&[2, -1, 0, 3])));
        for retained in [false, true] {
            let plan = PolicyPlan::compile(&artifact, goals.clone());
            if retained {
                plan.storage
                    .set(crate::compiled::policy::Storage::Retained)
                    .expect("unset storage");
            }
            assert_eq!(plan.needs_records(&artifact), retained);
            assert_eq!(plan.root.code.exit(), Exit::Branch);
            assert!(matches!(plan.root.code.instructions(), [Inst::Match(_)]));
            let mut edges = Vec::new();
            route(
                &plan.root,
                &plan,
                (0..4).collect(),
                &mut edges,
                |row| Some(vec![[2, 3, 3, 1][row]]),
                |row| {
                    let mut paths = vec![Arc::from("acct.seed")];
                    if row == 0 || row == 3 {
                        paths.push(Arc::from("acct.fee"));
                    }
                    plan.root.targets(&plan.blocks, &paths)
                },
            );
            assert_eq!(edges.len(), 2);
            assert_eq!(&edges[0].1[..], &[0, 3]);
            assert_eq!(&edges[1].1[..], &[1, 2]);
            assert!(matches!(edges[0].0.code.instructions(),
                [Inst::Lookup(i), Inst::Write(j), Inst::Commit(_)] if i == j));
            assert!(matches!(edges[1].0.code.instructions(), [Inst::Commit(_)]));
            for traced in [false, true, false] {
                let (result, traces) = plan.evaluate_columns(
                    &artifact,
                    &"main".into(),
                    &goals,
                    &columns,
                    &EvaluationContext::default(),
                    traced,
                );
                assert!(
                    result.errors.iter().all(Option::is_none),
                    "{:?}",
                    result.errors
                );
                for (row, expected) in [4, 0, 0, 7].iter().enumerate() {
                    let output = result.row(row).to_value();
                    assert_eq!(output["acct"]["result"], *expected);
                    assert_eq!(output["acct"].get("fee").is_some(), *expected != 0);
                    if traced {
                        assert!(traces[row].is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn linked_arms_report_the_original_predicate_or_value_without_replay() {
        use crate::workspace::EvaluateRequest;
        let artifact = policy(
            json!({"id":"seed","type":"expression","props":{"data":{
                "key":"acct.fee","value":"acct.seed"
            }}}),
            json!({"id":"choice","type":"match","props":{"data":{
                "key":"acct.result","arms":[
                    {"id":"a","condition":"acct.fee == 1","value":"10 / (acct.fee - 1) > 0"},
                    {"id":"b","condition":"100 / acct.fee > 0","value":"20 / (acct.fee - 2) > 0"},
                    {"id":"c","condition":"","value":"30 / (acct.fee + 1) > 0"}
                ]
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone());
        let seeds = [1, 0, 2, -1, 3, -2];
        let columns = Columns::new(6).column("acct.seed", Column::new(Values::I64(&seeds)));
        for trace in [false, true] {
            vm::tests::record();
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &goals,
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            let code = vm::tests::instructions();
            if !trace {
                assert!(matches!(code.as_slice(), [Inst::Fused(_)]), "{code:?}");
            }
            // Division by zero returns null. It is the comparison of
            // that null with a number that raises a type error.
            for (row, seed) in seeds.iter().enumerate() {
                let request = EvaluateRequest {
                    policy_path: "main".into(),
                    goals: goals.clone(),
                    trace,
                    input: json!({"acct":{"seed":seed}}).into(),
                };
                match artifact.base().evaluate(&request, false, None) {
                    Ok(expected) => {
                        assert!(row >= 4 && out.errors[row].is_none(), "{row} {code:?}");
                        assert_eq!(out.row(row).to_value(), expected.output.to_value());
                    }
                    Err(expected) => {
                        assert!(row < 4, "{expected}");
                        let Some(crate::EvaluationError::Policy(error)) =
                            out.errors[row].as_deref()
                        else {
                            panic!("expected a policy error for {row} {code:?}");
                        };
                        assert_eq!(error.to_string(), expected.to_string(), "{row} {code:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn policy_table_preserves_predicate_errors_and_all_trace_cells() {
        use crate::compiled::{input::Input, trace::Tracing};
        let artifact = policy(
            json!({"id":"fees","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[
                    {"id":"a","name":"","field":"acct.seed"},
                    {"id":"b","name":"","field":"acct.seed"}
                ],
                "outputs":[{"id":"o","name":"","field":"acct.fee"}],
                "rules":[
                    {"_id":"first","a":"> 1","b":"","o":"11"},
                    {"_id":"second","a":"< 1","b":"100 / $ > 0","o":"22"},
                    {"_id":"third","a":"","b":"","o":"33"}
                ]
            }}}),
            json!({"type":"expression","id":"answer","props":{"data":{
                "key":"acct.result","value":"acct.fee"
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let columns = Columns::new(3).column("acct.seed", Column::new(Values::I64(&[2, 1, 0])));
        let context = EvaluationContext::default();
        let plan = PolicyPlan::compile(&artifact, goals.clone());
        assert!(!plan.needs_records(&artifact));
        for extras in [false, true] {
            let (out, rendered) = plan.evaluate_shredded(
                &artifact,
                &"main".into(),
                &goals,
                Input::native(&columns, &context),
                false,
                Some(Tracing {
                    extras,
                    traced: &|_| true,
                }),
            );
            assert_eq!(out.row(0).to_value()["acct"]["result"], 11);
            assert_eq!(out.row(1).to_value()["acct"]["result"], 33);
            let error = out.errors[2]
                .as_ref()
                .expect("division by zero")
                .to_string();
            assert!(
                error.contains("100 / $ > 0") && error.contains("fees"),
                "{error}"
            );
            // Each bit is one input predicate. Extras also observes b on
            // the unselected second rule, without changing the chosen rule.
            for (row, mask) in ["AwID", "AgID"].iter().enumerate() {
                let trace = rendered.traces[row]
                    .as_ref()
                    .expect("trace")
                    .as_v1()
                    .expect("compact")
                    .json();
                assert_eq!(trace.contains(*mask), extras, "{trace}");
            }
        }
    }

    #[test]
    fn policy_table_outputs_see_commit_scope_even_after_an_import() {
        use crate::workspace::EvaluateRequest;
        for value in ["$ + 1", "($ ?? 0) + acct.base"] {
            let artifact = policy(
                json!({"type":"expression","id":"base","props":{"data":{
                    "key":"acct.base","value":"acct.seed * 2"
                }}}),
                json!({"id":"answer","type":"decisionTable","props":{"data":{
                    "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                    "outputs":[{"id":"o","name":"","field":"acct.result"}],
                    "rules":[{"_id":"fee","i":"> 0","o":value}]
                }}}),
            );
            let goals = vec![Arc::<str>::from("acct.result")];
            let plan = PolicyPlan::compile(&artifact, goals.clone());
            assert!(plan.needs_records(&artifact));
            let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[2, 7])));
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &goals,
                &columns,
                &EvaluationContext::default(),
                true,
            );
            for (row, seed) in [2, 7].into_iter().enumerate() {
                let request = EvaluateRequest {
                    policy_path: "main".into(),
                    goals: goals.clone(),
                    trace: true,
                    input: json!({"acct":{"seed":seed}}).into(),
                };
                match artifact.base().evaluate(&request, false, None) {
                    Ok(expected) => {
                        assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
                        assert_eq!(
                            out.row(row).to_value(),
                            expected.output.to_value(),
                            "{value}"
                        );
                    }
                    Err(_) => assert!(out.errors[row].is_some(), "{value}"),
                }
            }
        }
    }

    #[test]
    fn policy_cell_failures_follow_rule_order_and_survive_overwrites() {
        for duplicate in [false, true] {
            let other = if duplicate { "acct.a" } else { "acct.b" };
            // Division by zero yields null. The following comparison is
            // the fault, just as in the input predicate test.
            let rules = if duplicate {
                json!([{"_id":"first","i":">= 0","a":"11 / acct.seed > 0 ? 11 : 0","b":"99"}])
            } else {
                json!([
                    {"_id":"first","i":">= 0","a":"","b":"11 / acct.seed > 0 ? 11 : 0"},
                    {"_id":"later","i":">= 0","a":"22 / acct.seed > 0 ? 22 : 0","b":""}
                ])
            };
            let artifact = policy(
                json!({"id":"fees","type":"decisionTable","props":{"data":{
                    "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                    "outputs":[
                        {"id":"a","name":"","field":"acct.a"},
                        {"id":"b","name":"","field":other}
                    ],
                    "rules":rules
                }}}),
                json!({"type":"expression","id":"answer","props":{"data":{
                    "key":"acct.result","value":"acct.a"
                }}}),
            );
            let goals = vec![Arc::<str>::from("acct.result")];
            let plan = PolicyPlan::compile(&artifact, goals.clone());
            assert_eq!(plan.needs_records(&artifact), duplicate);
            let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[0, 1])));
            for traced in [false, true] {
                let (out, _) = plan.evaluate_columns(
                    &artifact,
                    &"main".into(),
                    &goals,
                    &columns,
                    &EvaluationContext::default(),
                    traced,
                );
                let request = crate::workspace::EvaluateRequest {
                    policy_path: "main".into(),
                    goals: goals.clone(),
                    trace: traced,
                    input: json!({"acct":{"seed":0}}).into(),
                };
                let reference = artifact
                    .base()
                    .evaluate(&request, false, None)
                    .err()
                    .expect("the first rule must fail in V1")
                    .to_string();
                assert!(reference.contains("11 / acct.seed"), "{reference}");
                let first = out.errors[0]
                    .as_ref()
                    .expect("the first rule must fail in V2")
                    .to_string();
                assert!(first.contains("11 / acct.seed > 0 ? 11 : 0"), "{first}");
                assert!(out.errors[1].is_none(), "{:?}", out.errors[1]);
                assert_eq!(
                    out.row(1).to_value()["acct"]["result"],
                    if duplicate { 99 } else { 22 }
                );
            }
        }
    }

    #[test]
    fn unary_table_locals_keep_their_original_environment() {
        use crate::workspace::EvaluateRequest;
        for cell in ["(limit = 2; $ > limit)", "value = $; value == 1"] {
            let artifact = policy(
                json!({"id":"fees","type":"decisionTable","props":{"data":{
                    "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                    "outputs":[{"id":"o","name":"","field":"acct.fee"}],
                    "rules":[{"_id":"some","i":cell,"o":"11"},{"_id":"rest","i":"","o":"0"}]
                }}}),
                json!({"type":"expression","id":"answer","props":{"data":{
                    "key":"acct.result","value":"acct.fee"
                }}}),
            );
            let goals = vec![Arc::<str>::from("acct.result")];
            let plan = PolicyPlan::compile(&artifact, goals.clone());
            let seeds = [1, 2, 3];
            let columns =
                Columns::new(seeds.len()).column("acct.seed", Column::new(Values::I64(&seeds)));
            for trace in [false, true] {
                let (out, _) = plan.evaluate_columns(
                    &artifact,
                    &"main".into(),
                    &goals,
                    &columns,
                    &EvaluationContext::default(),
                    trace,
                );
                for (row, seed) in seeds.iter().enumerate() {
                    let request = EvaluateRequest {
                        policy_path: "main".into(),
                        goals: goals.clone(),
                        trace,
                        input: json!({"acct":{"seed":seed}}).into(),
                    };
                    let reference = artifact
                        .base()
                        .evaluate(&request, false, None)
                        .expect("valid unary assignment");
                    assert!(out.errors[row].is_none(), "{cell}: {:?}", out.errors[row]);
                    assert_eq!(
                        out.row(row).to_value(),
                        reference.output.to_value(),
                        "{cell}"
                    );
                }
            }
        }
    }

    #[test]
    fn schema_free_expressions_use_native_columns() {
        let mut db = Db::new();
        let doc = json!({"blocks":[
            {"type":"expression","id":"double","props":{"data":{"key":"x","value":"seed * 2"}}},
            {"type":"expression","id":"answer","props":{"data":{"key":"result","value":"x + 1"}}}
        ]});
        db.set_policy(
            "main".into(),
            Arc::new(serde_json::from_value(doc).expect("policy")),
        );
        let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
        let goals = vec![Arc::<str>::from("result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone());
        assert!(!artifact.input_schema.rootless());
        assert!(!plan.needs_records(&artifact));
        let columns = Columns::new(3).column("seed", Column::new(Values::I64(&[3, -1, 0])));
        let (out, _) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &goals,
            &columns,
            &EvaluationContext::default(),
            false,
        );
        assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
        for (row, expected) in [7, -1, 1].iter().enumerate() {
            assert_eq!(out.row(row).to_value()["result"], *expected);
        }
    }

    #[test]
    fn private_locals_keep_single_and_vector_requests_isolated() {
        use crate::compiled::policy::Storage;
        use crate::workspace::EvaluateRequest;
        let artifact = policy(
            json!({"id":"fees","type":"expression","props":{"data":{
                "key":"acct.fee","value":"work = acct.seed * 2; work"
            }}}),
            json!({"id":"answer","type":"expression","props":{"data":{
                "key":"acct.result","value":"work = acct.fee + 1; work"
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone());
        assert_eq!(plan.storage(&artifact), Storage::RowLocals);
        assert!(!plan.needs_records(&artifact));
        let context = EvaluationContext::default();
        let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[3, 5])));
        for trace in [false, true] {
            let (out, _) =
                plan.evaluate_columns(&artifact, &"main".into(), &goals, &columns, &context, trace);
            let requests = [3, 5].map(|seed| EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace,
                input: json!({"acct":{"seed":seed}}).into(),
            });
            let batch = artifact.evaluate_batch(&requests, &context);
            for (row, request) in requests.iter().enumerate() {
                let before = request.input.to_value();
                let single = artifact
                    .evaluate(request, &context)
                    .expect("scalar receiver");
                let expected = single.output.to_value();
                assert_eq!(expected["acct"]["result"], [7, 11][row]);
                assert!(expected.get("work").is_none());
                assert_eq!(single.trace.is_some(), trace);
                assert_eq!(request.input.to_value(), before);
                assert_eq!(out.row(row).to_value(), expected);
                assert_eq!(
                    batch[row].as_ref().expect("batch").output.to_value(),
                    expected
                );
            }
        }
    }

    #[test]
    fn standalone_member_match_commits_directly_or_retains_traced_indices() {
        use crate::compiled::shred::Shredder;
        use zen_expression::Variable;
        let mut db = Db::new();
        let doc = json!({"blocks":[
            {"id":"owner","type":"dataModel","props":{"data":{
                "name":"acct","scope":"entity","properties":[
                    {"id":"items","name":"items","type":"relationship","target":"item","array":true}
                ]
            }}},
            {"id":"member","type":"dataModel","props":{"data":{
                "name":"item","scope":"entity","properties":[
                    {"id":"code","name":"code","type":"string"}
                ]
            }}},
            {"id":"label","type":"match","props":{"data":{
                "key":"item.label","arms":[
                    {"id":"a","condition":"item.code == 'a'","value":"'first'"},
                    {"id":"b","condition":"item.code == 'b'","value":"'second'"},
                    {"id":"c","condition":"item.code == 'value'","value":"20 / (len(item.code) - 5) > 0"},
                    {"id":"d","condition":"10 / (len(item.code) - 4) > 0","value":"'long'"},
                    {"id":"e","condition":"","value":"'other'"}
                ]
            }}},
            {"id":"total","type":"expression","props":{"data":{
                "key":"acct.total","value":"len(filter(acct.items, #.label != 'other'))"
            }}}
        ]});
        db.set_policy(
            "main".into(),
            Arc::new(serde_json::from_value(doc).expect("policy")),
        );
        let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
        let goals = vec![Arc::<str>::from("acct.total")];
        let plan = PolicyPlan::compile(&artifact, goals.clone());
        let rows = [
            Variable::from(json!({"acct":{"items":[{"code":"b"},{"code":"a"},{"code":"c"}]}})),
            Variable::from(json!({"acct":{"items":[{"code":"c"}]}})),
            // Member zero's value fails, but member one's predicate runs
            // in the earlier selection phase and takes priority.
            Variable::from(json!({"acct":{"items":[{"code":"value"},{"code":"test"}]}})),
        ];
        let built = Shredder::rows(&rows);
        let columns = built.columns();
        for trace in [false, true] {
            vm::tests::record();
            let (out, traces) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &goals,
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            let code = vm::tests::instructions();
            let result = out.row(0).to_value();
            assert_eq!(result["acct"]["total"], 2, "{code:?}");
            assert_eq!(result["acct"]["items"][0]["label"], "second");
            assert_eq!(result["acct"]["items"][1]["label"], "first");
            assert_eq!(result["acct"]["items"][2]["label"], "other");
            assert_eq!(out.row(1).to_value()["acct"]["total"], 0);
            let error = out.errors[2].as_ref().expect("selection fault").to_string();
            assert!(error.contains("10 / (len(item.code) - 4) > 0"), "{error}");
            assert_eq!(code.iter().any(|op| matches!(op, Inst::Match(_))), trace);
            assert_eq!(code.iter().any(|op| matches!(op, Inst::Fused(_))), !trace);
            if trace {
                assert!(traces[0].is_some() && traces[1].is_some());
            }
        }
    }

    #[test]
    fn local_assignments_only_require_retained_storage_when_visible() {
        let rule = |id: &str, key: &str, value: &str| json!({"type":"expression","id":id,"props":{"data":{"key":key,"value":value}}});
        for (source, observed) in [
            ("work = acct.fee + 1; work", false),
            ("acct.fee + work", true),
            ("work = work + acct.fee; work", true),
        ] {
            let artifact = policy(
                rule("fees", "acct.fee", "work = acct.seed * 2; work"),
                rule("answer", "acct.result", source),
            );
            let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()]);
            assert_eq!(plan.needs_records(&artifact), observed, "{source}");
        }
    }
}
