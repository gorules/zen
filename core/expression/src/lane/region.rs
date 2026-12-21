//! Link an ordered sequence before choosing typed instructions. Names
//! belong to the front end. The VM sees external columns and stage numbers.
use super::{ExpressionKind, IsolateError, LaneProgram, Plan, Term};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    Column(Arc<str>),
    Stage(usize),
    Missing,
}

pub(super) type Environment = Vec<(Arc<str>, Wire)>;
pub(super) type Wires<'a> = ahash::HashMap<(usize, &'a str), &'a Wire>;

pub(super) enum Source {
    Term(Term),
    Compiled(Fragment),
    Choice(Box<[Arm]>),
}

pub(super) struct Fragment {
    pub plan: Arc<Plan>,
    pub at: usize,
    pub chain: bool,
    pub snapshot: bool,
}

impl Fragment {
    fn new(program: &LaneProgram, at: usize) -> Self {
        Self {
            plan: program.plan.clone(),
            at,
            chain: program.program().chain || program.program().incoming.is_some(),
            snapshot: program.program().snapshots_stage(at),
        }
    }

    // A missing arm is legal. A supplied program without a source
    // expression must not silently become a default test or a null value.
    fn arm(program: Option<&LaneProgram>) -> Option<Option<Self>> {
        Some(match program {
            Some(p) => Some(Self::new(p, p.plan.output_stage(0)?)),
            None => None,
        })
    }
}

pub(super) struct Arm {
    pub test: Option<Fragment>,
    pub value: ArmValue,
    pub site: u32,
}

pub(super) enum ArmValue {
    Result(Option<Fragment>),
    Index(u32),
}

enum Failure {
    Stop,
    ObservePrefix,
    Independent,
}

#[derive(Default)]
pub struct Region {
    entries: Vec<(String, Source)>,
    environments: Vec<Environment>,
}

impl Region {
    /// A read takes its longest matching explicit input before considering
    /// earlier stage names. Conflicting sources for one input fail at link time.
    pub fn push(&mut self, term: Term, inputs: Environment) -> usize {
        let stage = self.entries.len();
        self.entries.push((String::new(), Source::Term(term)));
        self.environments.push(inputs);
        stage
    }

    /// Splice a previously parsed expression into a new register scope.
    /// The index addresses the source stage, including hidden stages, as
    /// in LaneProgram::effects. A producer outside that fragment cannot
    /// supply a register or a dynamically assembled dollar scope here.
    pub fn embed(
        &mut self,
        key: &str,
        program: &LaneProgram,
        index: usize,
        inputs: Environment,
    ) -> usize {
        let stage = self.entries.len();
        self.entries.push((
            key.to_owned(),
            Source::Compiled(Fragment::new(program, index)),
        ));
        self.environments.push(inputs);
        stage
    }

    /// Link a first-hit selection into one commit. Each arm has consecutive
    /// fault sites for its test and value, starting at `first`. A missing test
    /// is the default and a missing value produces null. Sites belong to
    /// the caller's diagnostic table, independent of the output registers.
    /// Each supplied program contributes its first visible expression.
    /// Like `embed`, this splices a fragment and cannot import prior stages.
    pub fn choice(
        &mut self,
        key: &str,
        first: usize,
        tests: &[Option<LaneProgram>],
        values: &[Option<LaneProgram>],
    ) -> Option<()> {
        self.choice_bound(key, first, tests, values, Vec::new())
    }

    /// The predicates and values see the same pre-commit field versions.
    /// Resolve their reads exactly as for an embedded expression.
    pub fn choice_bound(
        &mut self,
        key: &str,
        first: usize,
        tests: &[Option<LaneProgram>],
        values: &[Option<LaneProgram>],
        inputs: Environment,
    ) -> Option<()> {
        if tests.len() != values.len() {
            return None;
        }
        self.push_choice(key, tests, inputs, |i| {
            let site = u32::try_from(first.checked_add(i * 2)?).ok()?;
            site.checked_add(1)?;
            let value = Fragment::arm(values[i].as_ref())?;
            Some((site, ArmValue::Result(value)))
        })
    }

    /// Stop at the first matching test, emitting its zero-based index or
    /// null. Fault sites are test indices. No result expressions execute.
    /// Each test contributes its first visible expression, as in `choice`.
    pub fn selector(tests: &[Option<LaneProgram>]) -> Option<LaneProgram> {
        if tests.iter().flatten().any(|test| {
            let p = test.program();
            p.needs_scope() || !p.stable()
        }) {
            return None;
        }
        let mut region = Self::default();
        region.push_choice("", tests, Vec::new(), |i| {
            let index = u32::try_from(i).ok()?;
            Some((index, ArmValue::Index(index)))
        })?;
        region.commits().ok()
    }

    fn push_choice(
        &mut self,
        key: &str,
        tests: &[Option<LaneProgram>],
        inputs: Environment,
        outcome: impl Fn(usize) -> Option<(u32, ArmValue)>,
    ) -> Option<()> {
        let mut arms = Vec::new();
        for (i, test) in tests.iter().enumerate() {
            // Deeper selections retain the iterative mask implementation.
            if i >= 128 && test.is_some() {
                return None;
            }
            let (site, value) = outcome(i)?;
            arms.push(Arm {
                test: Fragment::arm(test.as_ref())?,
                value,
                site,
            });
            if test.is_none() {
                break;
            }
        }
        self.entries
            .push((key.to_owned(), Source::Choice(arms.into())));
        self.environments.push(inputs);
        Some(())
    }

    pub fn commits(self) -> Result<LaneProgram, IsolateError> {
        self.predicates()
    }

    /// Resolve graph-local names once, before specialization. Faults
    /// stop the affected row at the first failing stage.
    pub fn compile(self, exports: &[bool]) -> Result<LaneProgram, IsolateError> {
        Self::lower(
            &self.entries,
            Some(&self.environments),
            exports,
            Failure::Stop,
        )
    }

    /// Preserve values produced before each row's first fault. Every
    /// observed output denotes one stage, including intermediate writes.
    pub fn observed(self) -> Result<LaneProgram, IsolateError> {
        let exports = vec![true; self.entries.len()];
        Self::lower(
            &self.entries,
            Some(&self.environments),
            &exports,
            Failure::ObservePrefix,
        )
    }

    /// Policy commits form a lexical sequence. Keep the original stage
    /// numbers for ranking independent failures, including hidden outputs.
    pub fn named(
        entries: &[(String, Term)],
        exports: &[bool],
    ) -> Result<LaneProgram, IsolateError> {
        let entries: Vec<_> = entries
            .iter()
            .map(|(k, t)| (k.clone(), Source::Term(t.clone())))
            .collect();
        Self::lower(&entries, None, exports, Failure::Independent)
    }

    /// Switch tests have independent faults. The caller clears each
    /// failing predicate without dropping the row from later tests.
    pub fn predicates(self) -> Result<LaneProgram, IsolateError> {
        let exports = vec![true; self.entries.len()];
        Self::lower(
            &self.entries,
            Some(&self.environments),
            &exports,
            Failure::Independent,
        )
    }

    fn lower(
        entries: &[(String, Source)],
        env: Option<&[Environment]>,
        exports: &[bool],
        failure: Failure,
    ) -> Result<LaneProgram, IsolateError> {
        let mut wires = Wires::default();
        for (stage, inputs) in env.unwrap_or_default().iter().enumerate() {
            for (name, wire) in inputs {
                if matches!(wire, Wire::Stage(index) if *index >= stage) {
                    return Err(LaneProgram::unsupported(&format!(
                        "a forward reference for input '{name}' at stage {stage}"
                    )));
                }
                if wires
                    .insert((stage, name.as_ref()), wire)
                    .is_some_and(|old| old != wire)
                {
                    return Err(LaneProgram::unsupported(&format!(
                        "a conflicting binding for input '{name}' at stage {stage}"
                    )));
                }
            }
        }
        let mut plan = Plan::embed(entries, matches!(failure, Failure::Independent))?;
        plan.link(&wires, exports, matches!(failure, Failure::ObservePrefix))?;
        let program = plan.lower(None)?;
        if program.draws || program.writes_env || program.needs_scope() {
            return Err(LaneProgram::unsupported("an observable operation"));
        }
        Ok(LaneProgram {
            program: Arc::new(program),
            kind: ExpressionKind::Standard,
            plan: Arc::new(plan),
            constant: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::EvaluationContext;
    use crate::lane::{Binding, Column, Columns, LaneRunner, Output, Values};
    use crate::{Scope, Variable};

    fn run(
        program: LaneProgram,
        x: &[i64],
        selected: Option<&[usize]>,
    ) -> (Vec<Output>, Vec<(usize, usize)>) {
        let cols = Columns::new(x.len()).column("x", Column::new(Values::I64(x)));
        let program = program.specialize_columns(&cols).unwrap();
        let sites: Vec<_> = program
            .program()
            .read_sites()
            .map(|key| {
                assert_eq!(key, Some("x"));
                Binding::Column(0)
            })
            .collect();
        let mut outs = Vec::new();
        let mut faults = Vec::new();
        LaneRunner::new().evaluate_sites(
            &program,
            &EvaluationContext::default(),
            &vec![Scope::default(); x.len()],
            &cols,
            &sites,
            selected,
            &mut outs,
            |row, stage, _| faults.push((row, stage)),
        );
        (outs, faults)
    }

    #[test]
    fn selector_returns_indices_and_attributes_only_the_live_test() {
        let tests = [
            Some(LaneProgram::standard("x == 1").expect("first test")),
            Some(LaneProgram::standard("1 / x > 0").expect("second test")),
        ];
        let selector = Region::selector(&tests).expect("selector");
        let (output, faults) = run(selector, &[0, 1, -1, 2], Some(&[1, 3, 2, 0]));
        assert_eq!(faults, [(3, 1)]);
        for (row, expected) in [
            serde_json::json!(0),
            serde_json::json!(1),
            serde_json::json!(null),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                output[0]
                    .variable(row)
                    .expect("output")
                    .expect("value")
                    .to_value(),
                expected
            );
        }
    }

    #[test]
    fn projected_tests_and_results_keep_first_hit_and_caller_fault_sites() {
        let projected = |hidden: &str, visible: &str| {
            let mut source = Region::default();
            source.push(Term::text(hidden), vec![]);
            source.push(Term::text(visible), vec![]);
            Some(source.compile(&[false, true]).unwrap())
        };
        let always = Region::selector(&[projected("false", "true")]).unwrap();
        let (output, faults) = run(always, &[0], None);
        assert!(faults.is_empty());
        assert_eq!(output[0].variable(0).unwrap().unwrap().to_value(), 0);

        let tests = [
            projected("false", "x == 1"),
            projected("true", "1 / x > 0"),
            None,
        ];
        let mut fallback = Region::default();
        for source in ["17", "x * 10", "99"] {
            fallback.push(Term::text(source), vec![]);
        }
        let values = [
            projected("unused", "x + 5"),
            // Division by zero yields null. Adding zero to null triggers the result fault.
            projected("17", "(1 / (x - 2)) + 0"),
            Some(fallback.compile(&[false, true, true]).unwrap()),
        ];
        let mut choice = Region::default();
        choice.choice("", 20, &tests, &values).unwrap();
        let xs = [1, 2, 0, -1, 3];
        let rows = [2, 0, 3, 1, 4, 0];
        // The hidden "unused" read must not enter the result's site directory.
        let (output, faults) = run(choice.commits().unwrap(), &xs, Some(&rows));
        assert_eq!(faults, [(0, 22), (3, 23)]);
        let values = [None, Some(6), Some(-10), None, Some(1), Some(6)];
        for (at, expected) in values.into_iter().enumerate() {
            let actual = output[0].variable(at).map(|v| v.unwrap().to_value());
            assert_eq!(actual, expected.map(serde_json::Value::from));
        }
        let (output, faults) = run(Region::selector(&tests).unwrap(), &xs, Some(&rows));
        assert_eq!(faults, [(0, 1)]);
        assert!(output[0].variable(0).is_none());
        for (at, expected) in [0, 2, 1, 1, 0].into_iter().enumerate() {
            assert_eq!(
                output[0].variable(at + 1).unwrap().unwrap().to_value(),
                expected
            );
        }
    }

    #[test]
    fn projected_arms_need_a_relocatable_expression() {
        let linked = |source: &str| {
            let mut body = Region::default();
            let first = body.push(Term::text(source), vec![]);
            body.push(
                Term::text("prior == 0"),
                vec![("prior".into(), Wire::Stage(first))],
            );
            body.compile(&[false, true]).unwrap()
        };
        let dependent = linked("x");
        let (out, faults) = run(dependent.clone(), &[0], None);
        assert!(faults.is_empty());
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), true);
        assert!(Region::selector(&[Some(dependent.clone())]).is_none());
        let mut choice = Region::default();
        choice.choice("", 1, &[None], &[Some(dependent)]).unwrap();
        assert!(choice.commits().is_err());
        // Propagation discharged the same register dependency for a literal.
        let selector = Region::selector(&[Some(linked("0"))]).unwrap();
        let (out, faults) = run(selector, &[0], None);
        assert!(faults.is_empty());
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), 0);

        let assembled = LaneProgram::compile_object(&[("field", "x")], &[]).unwrap();
        assert_eq!(assembled.plan.output_stage(1), None);
        let mut choice = Region::default();
        choice
            .choice("", 1, &[None], &[Some(assembled.clone())])
            .unwrap();
        let (out, faults) = run(choice.commits().unwrap(), &[7], None);
        assert!(faults.is_empty());
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), 7);
        let mut synthetic = Region::default();
        synthetic.embed("", &assembled, 1, vec![]);
        assert!(synthetic.observed().is_err());
        let empty = LaneProgram::compile_many(&[], false).unwrap();
        assert!(Region::selector(&[Some(empty.clone())]).is_none());
        assert!(Region::default()
            .choice("", 1, &[None], &[Some(empty)])
            .is_none());
    }

    #[test]
    fn incoming_local_is_read_only_before_its_assignment() {
        for source in [
            "work = acct.seed * 2; work",
            "sum(map(acct.list, (work = #; work + 445)))",
            "map(acct.list as work, work.price)",
        ] {
            assert!(
                !LaneProgram::standard(source)
                    .unwrap()
                    .observes_local("work"),
                "{source}"
            );
        }
        for source in [
            "work = work + 1; work",
            "work.score",
            "acct.flag ? work : 0",
            "sum(map(acct.list, (work = #; work + 445))) + work",
            "$root",
        ] {
            assert!(
                LaneProgram::standard(source)
                    .unwrap()
                    .observes_local("work"),
                "{source}"
            );
        }
    }

    #[test]
    fn assignment_targets_include_closure_writes_but_reject_path_aliases() {
        let plain = LaneProgram::standard("acct.seed + 1").unwrap();
        assert_eq!(plain.local_assignments(), Some(vec![]));
        let local = LaneProgram::standard("sum(map(acct.list, (work = #; work + 1)))").unwrap();
        assert_eq!(local.local_assignments(), Some(vec!["work"]));
        let alias = LaneProgram::standard("tmp = acct; tmp.score = 1; tmp").unwrap();
        assert_eq!(alias.local_assignments(), None);
    }

    #[test]
    fn relocation_rebases_projected_trees_and_propagates_literals() {
        let source = LaneProgram::compile_many(
            &[("unused", "x - 9"), ("calc", "x > 1 ? x * 3 : x + 7")],
            false,
        )
        .unwrap();
        let projected = source.project_outputs(&[1]).unwrap();
        let constant = LaneProgram::standard("2").unwrap();
        let consumer = LaneProgram::standard("price * factor").unwrap();
        let mut body = Region::default();
        let scale = body.embed("", &constant, 0, vec![]);
        let calc = body.embed(
            "",
            &projected,
            0,
            vec![("x".into(), Wire::Column("x".into()))],
        );
        body.embed(
            "",
            &consumer,
            0,
            vec![
                ("price".into(), Wire::Stage(calc)),
                ("factor".into(), Wire::Stage(scale)),
            ],
        );
        let (output, failed) = run(
            body.compile(&[false, false, true]).unwrap(),
            &[1, 2, 3],
            Some(&[2, 0]),
        );
        assert!(failed.is_empty());
        assert_eq!(
            output[0].variable(0).unwrap().unwrap().to_value(),
            serde_json::json!(18)
        );
        assert_eq!(
            output[0].variable(1).unwrap().unwrap().to_value(),
            serde_json::json!(16)
        );
    }

    #[test]
    fn a_relocated_qualified_receiver_can_become_literal_and_bind_again() {
        use serde_json::json;

        let mut child = Region::default();
        let input = || vec![("xs".into(), Wire::Column("cart".into()))];
        child.push(Term::text("xs.n"), input());
        child.push(Term::text("map(items, # + xs.n)"), input());
        let child = child.observed().unwrap();
        let mut region = Region::default();
        for i in 0..2 {
            region.embed(
                "",
                &child,
                i,
                vec![("cart".into(), Wire::Column(r"literal\key".into()))],
            );
        }
        region.push(
            Term::text("xs.n"),
            vec![("xs".into(), Wire::Column(r"literal\key".into()))],
        );
        let plan = region.observed().unwrap();
        let record = [Variable::from(json!({"n": 12}))];
        let items = [Variable::from(json!([1, 2]))];
        let columns = Columns::new(1)
            .column("cart.n", Column::new(Values::I64(&[7])))
            .column(r"literal\key", Column::new(Values::Any(&record)))
            .column("items", Column::new(Values::Any(&items)));
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let ctx = EvaluationContext::default();
        let scope = Scope::new(
            json!({
                "cart":{"n":7}, "literal\\key":{"n":12}, "items":[1,2], "next":{"n":19}
            })
            .into(),
        );
        let scopes = [scope];
        for code in [
            &plan,
            &plan.specialize_columns(&columns).unwrap(),
            &plan.specialize(&scopes).unwrap(),
        ] {
            assert!(code.program().reads().any(|k| k == r"literal\key"));
            assert!(code
                .program()
                .reads()
                .all(|k| k == "items" || k == r"literal\key"));
            assert!(code.observes_local(r"literal\key"));
            assert!(!code.observes_local("cart"));
            runner.evaluate_columns_many(code, &ctx, &columns, &mut outputs, |_, _, _| panic!());
            let expected = [json!(12), json!([13, 14]), json!(12)];
            assert_eq!(outputs.len(), expected.len());
            for (output, want) in outputs.iter().zip(&expected) {
                assert_eq!(output.variable(0).unwrap().unwrap().to_value(), *want);
            }
            runner.evaluate_many(code, &ctx, &scopes, None, |_, result| {
                let values = result.unwrap().unwrap();
                for (value, want) in values.iter().zip(&expected) {
                    assert_eq!(value.to_value(), *want);
                }
            });
        }
        let mut rebound = Region::default();
        rebound.embed(
            "",
            &plan,
            0,
            vec![
                (r"literal\key.n".into(), Wire::Missing),
                (r"literal\key".into(), Wire::Column("next".into())),
            ],
        );
        let rebound = rebound.observed().unwrap();
        assert!(rebound.program().reads().eq(["next.n"]));
        assert_eq!(
            runner
                .evaluate_one(&rebound, &ctx, &scopes[0])
                .unwrap()
                .to_value(),
            19
        );
    }

    #[test]
    fn literal_writers_keep_live_order_and_scope_overrides_after_relocation() {
        use serde_json::json;

        let mut child = Region::default();
        for text in ["xs.n", "xs['a.b']", "map([1], xs.n ?? #)"] {
            child.push(
                Term::text(text),
                vec![("xs".into(), Wire::Column("cart".into()))],
            );
        }
        let child = child.observed().unwrap();
        let old = [
            json!({"n":7}),
            json!({"n":8,"a.b":9}),
            json!({"n":10}),
            json!({"n":11}),
        ]
        .map(Variable::from);
        let new = [
            json!({"n":12,"a.b":13}),
            json!({"n":14}),
            json!(null),
            json!({"n":15}),
        ]
        .map(Variable::from);
        let prior = Column::with_validity(Values::Any(&old), &[0b0111], 0);
        let last = Column::with_validity(Values::Any(&new), &[0b0101], 0);
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let ctx = EvaluationContext::default();
        for head in ["cart..data", r"literal\key.data"] {
            let mut region = Region::default();
            for at in 0..3 {
                region.embed(
                    "",
                    &child,
                    at,
                    vec![("cart".into(), Wire::Column(head.into()))],
                );
            }
            let code = region.observed().unwrap();
            let base = [(head, prior)];
            let columns = Columns::borrowed(4, &base).column(head, last);
            let reverse = Columns::new(4).column(head, last).column(head, prior);
            assert_eq!(columns.bind(head), Binding::Row);
            let bound = vec![Binding::Row; code.program().site_keys.len()];
            assert_eq!(
                code.program().row_roots(&bound).unwrap(),
                vec![Arc::<str>::from(head)]
            );
            let paths = code.program().column_paths(&bound).unwrap();
            assert!(paths.fields.is_empty());
            assert_eq!(paths.literals.as_slice(), &[head]);
            for plan in [&code, &code.specialize_columns(&columns).unwrap()] {
                for (columns, expected) in [
                    (
                        &columns,
                        json!([
                            [12, 13, [12]],
                            [8, 9, [8]],
                            [null, null, [1]],
                            [null, null, [1]]
                        ]),
                    ),
                    (
                        &reverse,
                        json!([
                            [7, null, [7]],
                            [8, 9, [8]],
                            [10, null, [10]],
                            [null, null, [1]]
                        ]),
                    ),
                ] {
                    runner.evaluate_columns_many(
                        plan,
                        &ctx,
                        columns,
                        &mut outputs,
                        |_, _, _| panic!(),
                    );
                    for (slot, out) in outputs.iter().enumerate() {
                        for row in 0..4 {
                            assert_eq!(
                                out.variable(row).unwrap().unwrap().to_value(),
                                expected[row][slot]
                            );
                        }
                    }
                }
                // Bound callers supply the row. Its local overrides even
                // a valid physical writer and repeated selections keep order.
                let scopes = [31, 32, 33, 34].map(|n| {
                    let mut scope = Scope::new(json!({(head): {"n":99}}).into());
                    scope.set_local(head.into(), json!({"n": n}).into());
                    scope
                });
                runner.evaluate_bound_into(
                    plan,
                    &ctx,
                    &scopes,
                    &columns,
                    &|key| columns.bind(key),
                    Some(&[2, 0, 2, 1]),
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                for (row, n) in [33, 31, 33, 32].into_iter().enumerate() {
                    assert_eq!(outputs[0].variable(row).unwrap().unwrap().to_value(), n);
                    assert_eq!(
                        outputs[2].variable(row).unwrap().unwrap().to_value(),
                        json!([n])
                    );
                }
            }
        }
    }

    #[test]
    fn an_opaque_list_can_also_supply_an_ordinary_dotted_writer() {
        use serde_json::json;

        let mut region = Region::default();
        region.push(Term::text("cart"), vec![]);
        region.push(
            Term::text("items[0]['x.y']"),
            vec![("items".into(), Wire::Column("cart..data".into()))],
        );
        let plan = region.observed().unwrap();
        let first = [Variable::from(json!([{"x.y":7}]))];
        let last = [Variable::from(json!([{"x.y":12}]))];
        let columns = Columns::new(1)
            .column("cart..data", Column::new(Values::Any(&first)))
            .column("cart..data", Column::new(Values::Any(&last)));
        let dotted = json!({"cart":{"":{"data":[{"x.y":12}]}}});
        assert_eq!(columns.row(0).to_value(), dotted);
        let mut outputs = Vec::new();
        LaneRunner::new().evaluate_columns_many(
            &plan,
            &EvaluationContext::default(),
            &columns,
            &mut outputs,
            |_, _, _| panic!(),
        );
        assert_eq!(
            outputs[0].variable(0).unwrap().unwrap().to_value(),
            dotted["cart"]
        );
        assert_eq!(outputs[1].variable(0).unwrap().unwrap().to_value(), 12);
    }

    #[test]
    fn exact_member_wires_remain_nullable_and_bare_wires_keep_their_fault_sites() {
        use serde_json::json;

        let relocate = |source: &LaneProgram, key: &str, target: &str| {
            let mut region = Region::default();
            region.embed(
                "",
                source,
                0,
                vec![(key.into(), Wire::Column(target.into()))],
            );
            region.observed().unwrap()
        };
        let choice = |text| {
            let mut region = Region::default();
            region
                .choice(
                    "",
                    9,
                    &[None],
                    &[Some(LaneProgram::standard(text).unwrap())],
                )
                .unwrap();
            region.commits().unwrap()
        };
        let member = choice("xs.n");
        let receiver = relocate(&member, "xs", "cart");
        let exact = relocate(&member, "xs.n", "y");
        let rebound = relocate(&receiver, "cart.n", "y");
        let again = relocate(&relocate(&exact, "y", "z"), "z", "y");
        let bare = relocate(&choice("xs"), "xs", "y");
        let mut local = Scope::new(json!(42).into());
        local.set_local("y".into(), json!(18).into());
        let rows = [
            Scope::new(json!(42).into()),
            Scope::new(json!([]).into()),
            local,
            Scope::new(json!({"y":19}).into()),
        ];
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (source, fallible) in [
            (&exact, false),
            (&rebound, false),
            (&again, false),
            (&bare, true),
        ] {
            for plan in [source, &source.specialize(&rows).unwrap()] {
                assert!(plan.program().reads().eq(["y"]));
                runner.evaluate_many(plan, &ctx, &rows, None, |row, result| {
                    let result = result.unwrap();
                    if fallible && row < 2 {
                        assert_eq!(result.unwrap_err().0, 10);
                    } else {
                        assert_eq!(
                            result.unwrap()[0].to_value(),
                            json!([null, null, 18, 19])[row]
                        );
                    }
                });
            }
        }
    }

    #[test]
    fn a_nullable_wire_cannot_satisfy_a_later_fallible_comparison() {
        use serde_json::json;

        let wire = || vec![("xs.n".into(), Wire::Column("y".into()))];
        let mut pair = Region::default();
        pair.push(Term::text("xs.n == 'a'"), wire());
        pair.push(Term::text("y == 'a'"), vec![]);
        let pair = pair.observed().unwrap();

        let source = |s| Some(LaneProgram::standard(s).unwrap());
        let mut choice = Region::default();
        choice
            .choice(
                "",
                9,
                &[source("xs.n == 'a'"), source("y == 'b'"), None],
                &[source("1"), source("2"), source("3")],
            )
            .unwrap();
        let mut outer = Region::default();
        outer.embed("", &choice.commits().unwrap(), 0, wire());
        let choice = outer.observed().unwrap();
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let rows = [
            Scope::new(json!(42).into()),
            Scope::new(json!({"y":"b"}).into()),
        ];
        for (code, site, valid) in [(&pair, 1, json!(false)), (&choice, 11, json!(2))] {
            for plan in [code, &code.specialize(&rows).unwrap()] {
                runner.evaluate_many(plan, &ctx, &rows, None, |row, result| {
                    if row == 0 {
                        assert_eq!(result.unwrap().unwrap_err().0, site);
                    } else {
                        assert_eq!(result.unwrap().unwrap().last().unwrap().to_value(), valid);
                    }
                });
            }
        }
    }

    #[test]
    fn a_fragment_keeps_resolved_sources_and_rejects_a_foreign_register() {
        use serde_json::json;

        let mut child = Region::default();
        let record = child.push(Term::text("record"), vec![]);
        child.push(Term::text("xs.n"), vec![("xs".into(), Wire::Stage(record))]);
        child.push(Term::text("xs.n ?? 42"), vec![("xs".into(), Wire::Missing)]);
        let literal = child.push(Term::text("9"), vec![]);
        child.push(Term::text("xs"), vec![("xs".into(), Wire::Stage(literal))]);
        child.push(
            Term::text("xs"),
            vec![("xs".into(), Wire::Column("cart".into()))],
        );
        child.push(
            Term::text("xs.n"),
            vec![("xs".into(), Wire::Column("order".into()))],
        );
        let child = child
            .compile(&[false, true, true, false, true, true, true])
            .unwrap();
        let scopes = [Scope::new(
            json!({
                "record":{"n":7}, "xs":{"n":91}, "cart":12, "order":{"n":13}
            })
            .into(),
        )];
        let mut runner = LaneRunner::new();
        let ctx = EvaluationContext::default();
        runner.evaluate_many(&child, &ctx, &scopes, None, |_, result| {
            let values = result.unwrap().unwrap();
            let actual: Vec<_> = values.iter().map(|v| v.to_value()).collect();
            assert_eq!(
                actual,
                [json!(7), json!(42), json!(9), json!(12), json!(13)]
            );
        });
        // Source indices still include hidden stages. A matching lexical
        // wire cannot supply the absent producing register of stage 1.
        for wires in [vec![], vec![("xs".into(), Wire::Column("xs".into()))]] {
            let mut broken = Region::default();
            broken.embed("", &child, 1, wires);
            assert!(broken.observed().is_err());
        }
        let mut body = Region::default();
        let shadow = LaneProgram::standard("1").unwrap();
        body.embed("cart", &shadow, 0, vec![]);
        body.embed("order.n", &shadow, 0, vec![]);
        for i in [2, 4, 5, 6] {
            body.embed(
                "",
                &child,
                i,
                vec![("xs".into(), Wire::Column("xs".into()))],
            );
        }
        body.push(Term::text("cart"), vec![]);
        let plan = body
            .compile(&[false, false, true, true, true, true, true])
            .unwrap();
        for code in [&plan, &plan.specialize(&scopes).unwrap()] {
            assert!(code.program().reads().eq(["cart", "order.n"]));
            runner.evaluate_many(code, &ctx, &scopes, None, |_, result| {
                let values = result.unwrap().unwrap();
                let actual: Vec<_> = values.iter().map(|v| v.to_value()).collect();
                assert_eq!(
                    actual,
                    [json!(42), json!(9), json!(12), json!(13), json!(1)]
                );
            });
        }
    }

    #[test]
    fn a_dynamic_dollar_dependency_cannot_become_a_free_input() {
        let child = LaneProgram::compile_many(
            &[("a.b", "x"), ("read", "$.a"), ("independent", "x + 1")],
            true,
        )
        .unwrap();
        assert!(child.program().chain);
        let mut dependent = Region::default();
        dependent.embed("", &child, 1, vec![]);
        assert!(dependent.observed().is_err());
        let mut independent = Region::default();
        independent.embed("", &child, 2, vec![]);
        let (out, faults) = run(independent.observed().unwrap(), &[3], None);
        assert!(faults.is_empty());
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), 4);
    }

    #[test]
    fn quoted_member_paths_keep_scalar_and_local_scope_semantics() {
        use crate::lane::Op;
        use serde_json::json;

        let build = |source: &str, wires| {
            let mut region = Region::default();
            region.push(Term::text(source), wires);
            region.compile(&[true]).unwrap()
        };
        let wire = || vec![("xs".into(), Wire::Column("xs".into()))];
        let source = "xs['a.b']";
        let direct = LaneProgram::standard(source).unwrap();
        let mut local = Scope::new(json!(42).into());
        local.set_local("xs".into(), json!({"a.b":12, "a":{"b":91}}).into());
        let scopes = [
            Scope::new(json!(42).into()),
            Scope::new(json!([1, 2]).into()),
            local,
            Scope::new(json!({"xs":{"a.b":7, "a":{"b":92}}}).into()),
        ];
        let mut runner = LaneRunner::new();
        let ctx = EvaluationContext::default();
        let expected = [json!(null), json!(null), json!(12), json!(7)];
        for code in [
            build(source, vec![]),
            build(source, wire()),
            LaneProgram::compile_fused(&[("out".into(), source.into())]).unwrap(),
        ] {
            assert!(code.program().reads().eq(["xs"]));
            assert!(code
                .program()
                .steps
                .iter()
                .any(|step| matches!(step.op, Op::Path { .. })));
            for plan in [&code, &code.specialize(&scopes).unwrap(), &direct] {
                for (scope, want) in scopes.iter().zip(&expected) {
                    assert_eq!(
                        runner.evaluate_one(plan, &ctx, scope).unwrap().to_value(),
                        *want
                    );
                }
            }
        }
        for bare in [build("xs", vec![]), build("xs", wire())] {
            assert!(runner.evaluate_one(&bare, &ctx, &scopes[0]).is_err());
            assert!(runner.evaluate_one(&bare, &ctx, &scopes[1]).is_err());
        }
    }

    #[test]
    fn relocation_preserves_choice_fault_coordinates() {
        let mut choice = Region::default();
        choice
            .choice(
                "",
                9,
                &[Some(LaneProgram::standard("x > 0").unwrap())],
                &[Some(LaneProgram::standard("(1 / (x - 1)) + 0").unwrap())],
            )
            .unwrap();
        let child = choice.commits().unwrap();
        let mut region = Region::default();
        region.push(Term::text("1"), vec![]);
        region.embed("", &child, 0, vec![]);
        let mut observed = Region::default();
        observed.push(Term::text("1"), vec![]);
        observed.embed("", &child, 0, vec![]);
        observed.push(Term::text("99"), vec![]);
        let observed = observed.observed().unwrap();
        let columns = Columns::new(2).column("x", Column::new(Values::I64(&[1, 2])));
        let mut out = Vec::new();
        let mut failed = Vec::new();
        LaneRunner::new().evaluate_columns_many(
            &observed,
            &EvaluationContext::default(),
            &columns,
            &mut out,
            |row, site, _| failed.push((row, site)),
        );
        assert_eq!(failed, [(0, 10)]);
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), 1);
        assert!(out[1].variable(0).is_none());
        assert!(out[2].variable(0).is_none());
        assert_eq!(out[2].variable(1).unwrap().unwrap().to_value(), 99);
        for plan in [child, region.commits().unwrap()] {
            let (output, faults) = run(plan, &[0, 1, 2], None);
            assert_eq!(faults, [(1, 10)]);
            let value = output.last().unwrap();
            assert_eq!(
                value.variable(0).unwrap().unwrap().to_value(),
                serde_json::json!(null)
            );
            assert!(value.variable(1).is_none());
            assert_eq!(value.variable(2).unwrap().unwrap().to_value(), 1);
        }
    }

    #[test]
    fn a_dynamic_chain_snapshot_survives_projection_and_repeated_relocation() {
        use serde_json::json;

        let child = LaneProgram::compile_many(
            &[("a.b", "x ?? '$'"), ("read", "$.a"), ("ordinary", "y")],
            true,
        )
        .unwrap();
        let sample = [Scope::new(json!({"x":{"n":1}, "y":{"n":2}}).into())];
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for source in [&child, &child.specialize(&sample).unwrap()] {
            assert!(source.program().chain);
            assert!(source.detached_output(0));
            assert!(!source.detached_output(2));
            let mut region = Region::default();
            region.embed("", source, 0, vec![]);
            let direct = region.observed().unwrap();
            assert!(direct.detached_output(0));
            let mut projected = Region::default();
            projected.push(Term::text("17"), vec![]);
            projected.embed("", &direct, 0, vec![]);
            projected.embed("", source, 2, vec![]);
            let projected = projected.compile(&[false, true, true]).unwrap();
            assert!(projected.detached_output(0));
            assert!(!projected.detached_output(1));
            let mut again = Region::default();
            again.embed("", &projected, 1, vec![]); // source stage, not visible slot
            again.embed("", &projected, 2, vec![]);
            let again = again.observed().unwrap();
            for code in [
                source,
                &direct,
                &projected,
                &again,
                &again.specialize(&sample).unwrap(),
            ] {
                let input = Variable::from(json!({"x":{"n":1}, "y":{"n":2}}));
                let rows = [Scope::new(input.clone())];
                assert!(code.detached_output(0));
                runner.evaluate_many(code, &ctx, &rows, None, |_, result| {
                    let values = result.unwrap().unwrap();
                    assert_eq!(values[0].to_value(), json!({"n":1}));
                    values[0].dot_insert("n", json!(11).into());
                    assert_eq!(input.to_value()["x"]["n"], 1);
                    if values.len() > 1 {
                        assert!(!code.detached_output(values.len() - 1));
                        values.last().unwrap().dot_insert("n", json!(22).into());
                        assert_eq!(input.to_value()["y"]["n"], 22);
                    }
                });
            }
        }
        // The same syntax does not demand a copy in a static dollar chain.
        let ordinary = LaneProgram::compile_many(&[("a.b", "x ?? '$'")], true).unwrap();
        assert!(!ordinary.program().chain);
        assert!(!ordinary.detached_output(0));
        assert_eq!(ordinary.output_read(0).unwrap().0, "x");
    }

    #[test]
    fn snapshot_ownership_is_local_to_the_selected_choice_arm() {
        use serde_json::json;

        let child =
            LaneProgram::compile_many(&[("a.b", "x ?? '$'"), ("read", "$.a")], true).unwrap();
        let ordinary = LaneProgram::standard("x").unwrap();
        let test = LaneProgram::standard("pick").unwrap();
        let select = |test: &LaneProgram, yes: &LaneProgram, no: &LaneProgram| {
            let mut body = Region::default();
            body.choice(
                "",
                9,
                &[Some(test.clone()), None],
                &[Some(yes.clone()), Some(no.clone())],
            )
            .unwrap();
            body.commits().unwrap()
        };
        let mixed = select(&test, &child, &ordinary);
        let guarded = select(&test, &child, &child);
        let condition = LaneProgram::compile_writes(&[("condition", "pick ?? '$'")], &[]).unwrap();
        let borrowed = select(&condition, &ordinary, &ordinary);
        // The hidden stage and the visible expression have opposite
        // ownership in each source. Both the value and the copy decision
        // must follow the projection, including on the default arm.
        let mut saved = Region::default();
        saved.push(Term::text("17"), vec![]);
        saved.embed("", &child, 0, vec![]);
        let saved = saved.compile(&[false, true]).unwrap();
        let mut explicit = Region::default();
        explicit.embed("", &saved, 0, vec![]);
        let (out, faults) = run(explicit.observed().unwrap(), &[0], None);
        assert!(faults.is_empty());
        assert_eq!(out[0].variable(0).unwrap().unwrap().to_value(), 17);
        let mut plain = Region::default();
        plain.embed("", &child, 0, vec![]);
        plain.push(Term::text("x"), vec![]);
        let plain = plain.compile(&[false, true]).unwrap();
        let projected = select(&test, &plain, &saved);
        let detached = select(&test, &saved, &saved);
        let mut default = Region::default();
        default.choice("", 9, &[None], &[Some(saved)]).unwrap();
        let default = default.commits().unwrap();
        let mut runner = LaneRunner::new();
        let ctx = EvaluationContext::default();
        for (plan, first, second) in [
            (&mixed, true, false),
            (&guarded, true, true),
            (&borrowed, false, false),
            (&projected, false, true),
            (&detached, true, true),
            (&default, true, true),
        ] {
            let mut region = Region::default();
            region.embed("", plan, 0, vec![]);
            let again = region.observed().unwrap();
            for code in [plan, &again] {
                assert_eq!(code.detached_output(0), first && second);
                let inputs = [
                    Variable::from(json!({"x":{"n":1},"pick":true})),
                    Variable::from(json!({"x":{"n":1},"pick":false})),
                ];
                let rows = inputs.clone().map(Scope::new);
                for (row, result) in runner.evaluate(code, &ctx, &rows).into_iter().enumerate() {
                    let value = result.unwrap();
                    assert_eq!(value.to_value(), json!({"n":1}));
                    value.dot_insert("n", json!(11).into());
                    let detached = [first, second][row];
                    assert_eq!(
                        inputs[row].to_value()["x"]["n"],
                        if detached { 1 } else { 11 }
                    );
                }
            }
        }
        // A selected output may be an earlier stage's pinned register.
        let write = LaneProgram::compile_writes(&[("value", "$")], &[]).unwrap();
        let choice = select(&test, &write, &ordinary);
        let mut parent = Region::default();
        let saved = parent.push(Term::text("x"), vec![]);
        parent.embed("", &choice, 0, vec![("$".into(), Wire::Stage(saved))]);
        let code = parent.observed().unwrap();
        let x = [
            Variable::from(json!({"n":1})),
            Variable::from(json!({"n":2})),
        ];
        let pick = [Variable::Bool(true), Variable::Bool(false)];
        let columns = Columns::new(2)
            .column("x", Column::new(Values::Any(&x)))
            .column("pick", Column::new(Values::Any(&pick)));
        let mut outputs = Vec::new();
        let specialized = code.specialize_columns(&columns).unwrap();
        runner.evaluate_columns_many(
            &specialized,
            &ctx,
            &columns,
            &mut outputs,
            |_, _, _| panic!(),
        );
        for row in 0..2 {
            outputs[1]
                .variable(row)
                .unwrap()
                .unwrap()
                .dot_insert("n", json!(11).into());
            let expected = if row == 0 { 1 } else { 11 };
            assert_eq!(x[row].to_value()["n"], expected);
            assert_eq!(
                outputs[0].variable(row).unwrap().unwrap().to_value()["n"],
                expected
            );
        }
    }

    #[test]
    fn lexical_arm_failures_follow_their_sites_across_relocation() {
        use crate::lane::Op;
        use serde_json::json;

        let source = |s| Some(LaneProgram::standard(s).unwrap());
        let mut value = Region::default();
        value.choice("", 9, &[None], &[source("xs")]).unwrap();
        let mut test = Region::default();
        test.choice("", 9, &[source("xs")], &[source("1")]).unwrap();
        let mut switch = Region::default();
        switch
            .choice(
                "",
                9,
                &[source("xs == 'a'"), source("xs == 'b'"), None],
                &[source("1"), source("2"), source("3")],
            )
            .unwrap();
        let switch = switch.commits().unwrap();
        assert!(switch
            .program()
            .steps
            .iter()
            .any(|s| matches!(s.op, Op::Switch(_))));
        let scopes = [Scope::new(json!(42).into()), Scope::new(json!([]).into())];
        let mut runner = LaneRunner::new();
        let ctx = EvaluationContext::default();
        for (child, site) in [
            (value.commits().unwrap(), 10),
            (test.commits().unwrap(), 9),
            (switch, 9),
        ] {
            let mut outer = Region::default();
            outer.push(Term::text("1"), vec![]);
            outer.embed("", &child, 0, vec![]);
            let outer = outer.compile(&[true, true]).unwrap();
            for code in [&child, &outer, &outer.specialize(&scopes).unwrap()] {
                runner.evaluate_many(code, &ctx, &scopes, None, |_, result| {
                    assert_eq!(result.unwrap().unwrap_err().0, site);
                });
            }
        }
        let field = LaneProgram::standard("xs.n").unwrap();
        assert!(!field.effects(0).unwrap().may_fail());
        let mut plain = Region::default();
        plain.choice("", 9, &[None], &[Some(field)]).unwrap();
        let plain = plain.commits().unwrap();
        assert!(!plain
            .program()
            .steps
            .iter()
            .any(|s| matches!(s.op, Op::FaultSite { .. })));
        assert_eq!(
            runner
                .evaluate_one(&plain, &ctx, &scopes[0])
                .unwrap()
                .to_value(),
            json!(null)
        );
    }

    #[test]
    fn a_relocated_write_keeps_its_snapshot_and_its_plain_sibling_keeps_the_input() {
        let source = LaneProgram::compile_writes(&[("x", "x ?? '$'"), ("y", "x")], &[]).unwrap();
        let projected = source.project_outputs(&[0]).unwrap();
        assert!(projected.detached_output(0));
        assert!(projected.output_read(0).is_none());
        let mut body = Region::default();
        let bind = || vec![("x".into(), Wire::Column("x".into()))];
        body.embed("", &projected, 0, bind());
        body.embed("", &source, 1, bind());
        let compiled = body.compile(&[true, true]).unwrap();
        let input: Variable = serde_json::json!({"x":{"n":1}}).into();
        let scopes = [Scope::new(input.clone())];
        LaneRunner::new().evaluate_many(
            &compiled.specialize(&scopes).unwrap(),
            &EvaluationContext::default(),
            &scopes,
            None,
            |_, outputs| {
                let values = outputs.unwrap().unwrap();
                values[0].dot_insert("n", serde_json::json!(2).into());
                assert_eq!(values[1].to_value()["n"], 1);
                values[1].dot_insert("n", serde_json::json!(3).into());
                assert_eq!(input.to_value()["x"]["n"], 3);
                assert_eq!(values[0].to_value()["n"], 2);
            },
        );
    }

    #[test]
    fn windows_preserve_nonzero_validity_and_text_offsets() {
        let bits = [0b101100u64];
        let offsets = [0, 1, 3, 6, 10];
        let columns = Columns::new(4).column(
            "s",
            Column::with_validity(
                Values::Text {
                    offsets: &offsets,
                    data: "abbcccdddd",
                },
                &bits,
                2,
            ),
        );
        let tile = columns.window(1..4).unwrap();
        for row in 0..3 {
            assert_eq!(tile.row(row), columns.row(row + 1));
        }
        assert!(columns.window(2..5).is_none());
    }

    #[test]
    fn qualified_index_projections_keep_literal_item_labels() {
        use serde_json::json;

        let mut region = Region::default();
        for expr in ["xs[0].v", "xs[0]['v.x']", "map(xs ?? [], #.v)"] {
            region.push(
                Term::text(expr),
                vec![("xs".into(), Wire::Column("order.cart.items".into()))],
            );
        }
        let plan = region.observed().unwrap();
        let fields = [
            ("v", Column::new(Values::I64(&[2, 3]))),
            ("v.x", Column::new(Values::Strs(&["literal", "other"]))),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&items).into(),
        });
        let cart = [json!({"items": [{"v": 2, "v.x": "literal"}, {"v": 3}]}).into()];
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for columns in [
            Columns::new(1).column("order.cart.items", list),
            Columns::new(1).column("order.cart", Column::new(Values::Any(&cart))),
        ] {
            for code in [&plan, &plan.specialize_columns(&columns).unwrap()] {
                assert!(code.program().reads().all(|k| k == "order.cart.items"));
                runner.evaluate_columns_many(
                    code,
                    &EvaluationContext::default(),
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 2);
                assert_eq!(
                    outputs[1].variable(0).unwrap().unwrap().to_value(),
                    "literal"
                );
                assert_eq!(
                    outputs[2].variable(0).unwrap().unwrap().to_value(),
                    json!([2, 3])
                );
            }
        }
    }

    #[test]
    fn explicit_columns_shadow_literal_and_computed_names_before_propagation() {
        use serde_json::json;

        let fields = [("n", Column::new(Values::I64(&[7])))];
        let columns = Columns::new(1)
            .column(
                "cart",
                Column::new(Values::Struct {
                    fields: &fields,
                    len: 1,
                }),
            )
            .column("seed", Column::new(Values::I64(&[3])));
        let mut scope = Scope::new(columns.row(0));
        scope.set_local("cart".into(), json!({"n": 11}).into());
        let scopes = [scope];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for (source, first) in [("1", 1), ("seed + 1", 4)] {
            let prior = LaneProgram::standard(source).unwrap();
            let build = || {
                let mut region = Region::default();
                region.embed("xs", &prior, 0, vec![]);
                region.push(
                    Term::text("xs"),
                    vec![("xs".into(), Wire::Column("cart.n".into()))],
                );
                region
            };
            for plan in [
                build().observed().unwrap(),
                build().compile(&[true, true]).unwrap(),
                build().commits().unwrap(),
                build().predicates().unwrap(),
            ] {
                assert!(plan.observes_local("cart"));
                assert!(!plan.observes_local("xs"));
                for code in [
                    &plan,
                    &plan.specialize_columns(&columns).unwrap(),
                    &plan.specialize(&scopes).unwrap(),
                ] {
                    assert!(code.program().reads().any(|k| k == "cart.n"));
                    runner.evaluate_columns_many(
                        code,
                        &context,
                        &columns,
                        &mut outputs,
                        |_, _, _| panic!(),
                    );
                    assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), first);
                    assert_eq!(outputs[1].variable(0).unwrap().unwrap().to_value(), 7);
                    runner.evaluate_bound(
                        code,
                        &context,
                        &scopes,
                        &columns,
                        &|_| Binding::Row,
                        None,
                        |_, row| {
                            let values = row.unwrap();
                            assert_eq!(values[0].to_value(), first);
                            assert_eq!(values[1].to_value(), 11);
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn explicit_prefixes_choose_the_longest_source_and_keep_quoted_labels_literal() {
        use serde_json::json;

        let mut region = Region::default();
        region.embed("xs", &LaneProgram::standard("1").unwrap(), 0, vec![]);
        let literal = region.push(Term::text("21"), vec![]);
        let computed = region.push(Term::text("seed + 1"), vec![]);
        let input = || {
            vec![
                ("xs".into(), Wire::Column("order.cart".into())),
                ("xs.a.b".into(), Wire::Stage(literal)),
                ("xs.price".into(), Wire::Stage(computed)),
                ("xs.skip".into(), Wire::Missing),
            ]
        };
        region.push(
            Term::text("[xs.a.b, xs['a.b'], xs.price, xs.skip, xs.list[0], xs.tax]"),
            input(),
        );
        region.push(Term::text("xs"), vec![("xs".into(), Wire::Missing)]);
        region.push(Term::text("xs"), vec![("xs".into(), Wire::Stage(computed))]);
        region.push(Term::text("xs"), vec![("xs".into(), Wire::Stage(literal))]);
        region.push(Term::text("xs"), vec![]);
        let plan = region
            .compile(&[false, false, false, true, true, true, true, true])
            .unwrap();
        let cart = [Variable::from(json!({
            "a": {"b": 91}, "a.b": 12, "price": 92, "skip": 93, "list": [5, 8], "tax": 3
        }))];
        let columns = Columns::new(1)
            .column("seed", Column::new(Values::I64(&[6])))
            .column("order.cart", Column::new(Values::Any(&cart)));
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let expected = [
            json!([21, 12, 7, null, 5, 3]),
            json!(null),
            json!(7),
            json!(21),
            json!(1),
        ];
        for code in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_many(
                code,
                &EvaluationContext::default(),
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert_eq!(outputs.len(), expected.len());
            for (output, want) in outputs.iter().zip(&expected) {
                assert_eq!(output.variable(0).unwrap().unwrap().to_value(), *want);
            }
        }
    }

    #[test]
    fn a_stage_prefix_projects_through_an_implicit_exact_name() {
        use serde_json::json;

        let mut region = Region::default();
        region.embed("xs.value", &LaneProgram::standard("1").unwrap(), 0, vec![]);
        let record = region.push(Term::text("record"), vec![]);
        region.push(
            Term::text("xs.value"),
            vec![("xs".into(), Wire::Stage(record))],
        );
        let plan = region.compile(&[false, false, true]).unwrap();
        let scope = Scope::new(json!({"record": {"value": 7}, "xs": {"value": 99}}).into());
        let mut runner = LaneRunner::new();
        for code in [
            &plan,
            &plan.specialize(std::slice::from_ref(&scope)).unwrap(),
        ] {
            assert!(code.program().reads().eq(["record"]));
            assert!(!code.observes_local("xs"));
            let out = runner.evaluate_one(code, &EvaluationContext::default(), &scope);
            assert_eq!(out.unwrap().to_value(), 7);
        }
    }

    #[test]
    fn an_explicit_receiver_and_nested_column_capture_override_implicit_stages() {
        use serde_json::json;

        let mut region = Region::default();
        let prior = LaneProgram::standard("seed + 10").unwrap();
        region.embed("xs", &prior, 0, vec![]);
        region.embed("bias", &prior, 0, vec![]);
        let actual = region.push(Term::text("items"), vec![]);
        let mapped = region.push(
            Term::text("map(xs, map([1], # + bias))"),
            vec![
                ("xs".into(), Wire::Stage(actual)),
                ("bias".into(), Wire::Column("cart.n".into())),
            ],
        );
        region.push(
            Term::text("mapped[0][0]"),
            vec![("mapped".into(), Wire::Stage(mapped))],
        );
        let plan = region.compile(&[false, false, false, true, true]).unwrap();
        assert!(!plan.observes_local("bias"));
        assert!(!plan.observes_local("mapped"));
        let child = Column::new(Values::I64(&[5, 8, 1]));
        let items = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: (&child).into(),
        });
        let fields = [("n", Column::new(Values::I64(&[7, 11])))];
        let columns = Columns::new(2)
            .column("seed", Column::new(Values::I64(&[2, 3])))
            .column("items", items)
            .column(
                "cart",
                Column::new(Values::Struct {
                    fields: &fields,
                    len: 2,
                }),
            );
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for code in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_many(
                code,
                &EvaluationContext::default(),
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            for (row, want) in [json!([[8], [8]]), json!([[12]])].into_iter().enumerate() {
                assert_eq!(outputs[0].variable(row).unwrap().unwrap().to_value(), want);
                assert_eq!(
                    outputs[1].variable(row).unwrap().unwrap().to_value(),
                    want[0][0]
                );
            }
        }
    }

    #[test]
    fn only_conflicting_duplicate_wires_are_ambiguous() {
        for target in [Wire::Missing, Wire::Column("other".into())] {
            let mut region = Region::default();
            region.push(
                Term::text("a"),
                vec![("a".into(), Wire::Column("x".into())), ("a".into(), target)],
            );
            let error = region.observed().unwrap_err().to_string();
            assert!(
                error.contains("conflicting binding") && error.contains("'a'"),
                "{error}"
            );
        }
        let mut region = Region::default();
        region.push(Term::text("a"), vec![("a".into(), Wire::Missing); 2]);
        assert!(region
            .observed()
            .unwrap()
            .program()
            .reads()
            .next()
            .is_none());
    }

    #[test]
    fn indexed_stage_receivers_are_not_environment_paths() {
        use serde_json::json;

        let mut region = Region::default();
        let source = region.push(
            Term::text("seed"),
            vec![("seed".into(), Wire::Column("cart.n".into()))],
        );
        region.push(
            Term::text("xs[0].value"),
            vec![("xs".into(), Wire::Stage(source))],
        );
        region.push(
            Term::text("absent.value ?? 4"),
            vec![("absent".into(), Wire::Missing)],
        );
        let plan = region.compile(&[false, true, true]).unwrap();
        let scopes = [Scope::new(
            json!({
                "cart": {"n": [{"value": 7}]},
                "xs": [{"value": 91}],
                "absent": {"value": 92}
            })
            .into(),
        )];
        let mut runner = LaneRunner::new();
        for code in [&plan, &plan.specialize(&scopes).unwrap()] {
            assert!(code.program().reads().eq(["cart.n"]));
            runner.evaluate_bound(
                code,
                &EvaluationContext::default(),
                &scopes,
                &Columns::new(1),
                &|_| Binding::Row,
                None,
                |_, values| {
                    let values = values.unwrap();
                    assert_eq!(values[0].to_value(), 7);
                    assert_eq!(values[1].to_value(), 4);
                },
            );
        }
    }

    #[test]
    fn a_named_sibling_keeps_its_own_qualified_input() {
        let code = Region::named(
            &[
                ("cart.previous".into(), Term::text("1")),
                ("cart.next".into(), Term::text("cart.n[0] + cart.previous")),
            ],
            &[false, true],
        )
        .unwrap();
        let child = Column::new(Values::I64(&[5]));
        let list = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&child).into(),
        });
        let fields = [("n", list)];
        let cart = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let input = Columns::new(1).column("cart", cart);
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for program in [&code, &code.specialize_columns(&input).unwrap()] {
            assert!(program.program().reads().eq(["cart.n"]));
            runner.evaluate_columns_many(
                program,
                &EvaluationContext::default(),
                &input,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 6);
        }
    }

    #[test]
    fn qualified_paths_respect_explicit_local_scopes_and_column_bindings() {
        use serde_json::json;

        let mut region = Region::default();
        region.push(
            Term::text("value"),
            vec![("value".into(), Wire::Column("$.n".into()))],
        );
        region.push(
            Term::text("xs[0]"),
            vec![
                ("xs".into(), Wire::Column("cart.n".into())),
                ("".into(), Wire::Column("unrelated".into())),
            ],
        );
        let plan = region.observed().unwrap();
        assert!(plan.observes_local("$"));
        let mut scope = Scope::new(
            json!({
                "$": {"n": 1}, "cart": {"n": [2]}, "$.n": 3, "cart.n": [4]
            })
            .into(),
        );
        scope.set_local("$".into(), json!({"n": 5}).into());
        scope.set_local("cart".into(), json!({"n": [6]}).into());
        let scopes = [scope];
        let child = Column::new(Values::I64(&[8]));
        let list = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&child).into(),
        });
        let columns = Columns::new(1)
            .column("$.n", Column::new(Values::I64(&[7])))
            .column("cart.n", list);
        let mut runner = LaneRunner::new();
        for code in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            assert!(code.program().reads().eq(["$.n", "cart.n"]));
            for (row, expected) in [(true, [5, 6]), (false, [7, 8])] {
                runner.evaluate_bound(
                    code,
                    &EvaluationContext::default(),
                    &scopes,
                    &columns,
                    &|key| if row { Binding::Row } else { columns.bind(key) },
                    None,
                    |_, result| {
                        let values = result.unwrap();
                        for (i, value) in values.iter().enumerate() {
                            assert_eq!(value.to_value(), expected[i]);
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn links_qualified_names_and_recycles_only_after_last_use() {
        let mut r = Region::default();
        let first = r.push(
            Term::text("item.value + 1"),
            vec![(Arc::from("item.value"), Wire::Column(Arc::from("x")))],
        );
        let mut last = first;
        for _ in 0..40 {
            last = r.push(
                Term::text("value + 1"),
                vec![(Arc::from("value"), Wire::Stage(last))],
            );
        }
        r.push(
            Term::text("value + $.start"),
            vec![
                (Arc::from("value"), Wire::Stage(last)),
                (Arc::from("$.start"), Wire::Stage(first)),
            ],
        );
        let mut exports = [false; 42];
        exports[41] = true;
        let program = r.compile(&exports).unwrap();
        assert!(program.program().regs < 12);
        let x: Vec<i64> = (1..1026).collect();
        let order: Vec<usize> = (0..x.len()).rev().step_by(2).collect();
        let (outs, failures) = run(program, &x, Some(&order));
        assert!(failures.is_empty());
        assert_eq!(outs.len(), 1);
        for (row, &source) in order.iter().enumerate() {
            assert_eq!(
                outs[0].variable(row).unwrap().unwrap(),
                Variable::Number((2 * x[source] + 42).into())
            );
        }
    }

    #[test]
    fn observation_keeps_committed_registers_before_each_rows_first_fault() {
        let mut body = Region::default();
        for source in [
            "x + 10",
            "x == 0 ? 1 + {} : x + 20",
            "x == 1 ? 1 + {} : x + 30",
        ] {
            body.push(
                Term::text(source),
                vec![("x".into(), Wire::Column("x".into()))],
            );
        }
        let (outs, mut failures) = run(body.observed().unwrap(), &[0, 1, 2], Some(&[1, 2, 0]));
        failures.sort_unstable();
        assert_eq!(failures, [(0, 2), (2, 1)]);
        for (row, value, committed) in [(0, 1i64, 2), (1, 2, 3), (2, 0, 1)] {
            for (i, out) in outs.iter().enumerate().take(committed) {
                assert_eq!(
                    out.variable(row).unwrap().unwrap(),
                    Variable::Number((value + (i as i64 + 1) * 10).into())
                );
            }
        }
    }

    #[test]
    fn hidden_failures_have_the_original_stage_number() {
        let mut r = Region::default();
        r.push(Term::text("1"), vec![]);
        r.push(
            Term::text("divisor == 0 ? 1 + {} : 1"),
            vec![(Arc::from("divisor"), Wire::Column(Arc::from("x")))],
        );
        r.push(Term::text("42"), vec![]);
        let (outputs, failures) = run(r.compile(&[false, false, true]).unwrap(), &[1, 0, 2], None);
        assert_eq!(failures, [(1, 1)]);
        assert_eq!(
            outputs[0].variable(2).unwrap().unwrap(),
            Variable::Number(42.into())
        );
    }

    #[test]
    fn revived_list_consumers_read_null_and_keep_independent_exports() {
        use serde_json::json;

        let mut region = Region::default();
        let list = region.push(Term::text("map(xs, # + 1)"), vec![]);
        for source in ["len(prev)", "len(prev ?? [])", "prev", "len(prev)"] {
            region.push(Term::text(source), vec![("prev".into(), Wire::Stage(list))]);
        }
        let plan = region.commits().unwrap();
        assert!(plan.program().projected.is_empty());
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for (source, mapped) in [
            (json!([1, 2, 3]), json!([2, 3, 4])),
            (json!(false), json!(null)),
            (json!([4]), json!([5])),
        ] {
            let scope = Scope::new(json!({"xs":source.clone()}).into());
            let values = [Variable::from(source)];
            let columns = Columns::new(1).column("xs", Column::new(Values::Any(&values)));
            let size = mapped.as_array().map_or(0, Vec::len);
            let mut fresh = LaneRunner::new();
            for executor in [&mut runner, &mut fresh] {
                let mut faults = Vec::new();
                executor.evaluate_columns_many(
                    &plan,
                    &context,
                    &columns,
                    &mut outputs,
                    |row, site, _| faults.push((row, site)),
                );
                if mapped.is_null() {
                    assert_eq!(faults, [(0, 0), (0, 1), (0, 4)]);
                    for i in [0, 1, 4] {
                        assert!(outputs[i].variable(0).is_none());
                    }
                } else {
                    assert!(faults.is_empty());
                    assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), mapped);
                    for i in [1, 4] {
                        assert_eq!(outputs[i].variable(0).unwrap().unwrap().to_value(), size);
                    }
                }
                assert_eq!(outputs[2].variable(0).unwrap().unwrap().to_value(), size);
                assert_eq!(outputs[3].variable(0).unwrap().unwrap().to_value(), mapped);
                assert_eq!(
                    executor.evaluate_one(&plan, &context, &scope).is_err(),
                    mapped.is_null()
                );
            }
        }
    }

    #[test]
    fn hidden_selected_lists_invalidate_only_failed_rows_before_register_reuse() {
        use crate::lane::Op;
        use serde_json::json;

        let plan = Region::named(
            &[
                ("kept".into(), Term::text("filter(xs, #.v > 0)")),
                ("values".into(), Term::text("map(kept, #.v)")),
                ("size".into(), Term::text("len(kept)")),
                ("other".into(), Term::text("map([1], # + 2)")),
            ],
            &[false, true, true, true],
        )
        .unwrap();
        let fields = [("v", Column::new(Values::I64(&[11, -1, 33])))];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let xs = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3],
                child: (&child).into(),
            },
            &[0b101],
            0,
        );
        let columns = Columns::new(3).column("xs", xs);
        let scopes: Vec<_> = (0..3).map(|i| Scope::new(columns.row(i))).collect();
        let rows: Vec<_> = [2, 1, 0].into_iter().cycle().take(1031).collect();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for code in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            let p = code.program();
            assert!(p
                .steps
                .iter()
                .any(|s| matches!(&s.op, Op::Closure(c) if c.select)));
            assert_eq!(p.projected[0].export, None);
            assert_eq!(p.projected[0].reg, p.outputs[2]);
            let mut faults = Vec::new();
            runner.evaluate_bound_into(
                code,
                &EvaluationContext::default(),
                &scopes,
                &columns,
                &|k| columns.bind(k),
                Some(&rows),
                &mut outputs,
                |row, site, _| faults.push((row, site)),
            );
            let mut expected = Vec::new();
            for (at, &row) in rows.iter().enumerate() {
                if row == 1 {
                    expected.extend([(at, 0), (at, 1), (at, 2)]);
                    assert!(outputs[0].variable(at).is_none());
                    assert!(outputs[1].variable(at).is_none());
                } else {
                    let value = if row == 0 { 11 } else { 33 };
                    assert_eq!(
                        outputs[0].variable(at).unwrap().unwrap().to_value(),
                        json!([value])
                    );
                    assert_eq!(outputs[1].variable(at).unwrap().unwrap().to_value(), 1);
                }
                assert_eq!(
                    outputs[2].variable(at).unwrap().unwrap().to_value(),
                    json!([3])
                );
            }
            faults.sort_unstable();
            assert_eq!(faults, expected);
        }
    }

    #[test]
    fn isolated_failures_never_clear_an_earlier_receiver_or_a_healthy_lane() {
        use serde_json::json;

        let plan = Region::named(
            &[
                ("saved".into(), Term::text("payload")),
                ("pending".into(), Term::text("gate ? saved : saved")),
                ("safe".into(), Term::text("pending.v ?? 22")),
                ("again".into(), Term::text("saved")),
                ("measured".into(), Term::text("gate ? 2 : 3")),
                ("fallback".into(), Term::text("measured ?? 9")),
                ("label".into(), Term::text("gate ? 'yes' : 'no'")),
                ("result".into(), Term::text("label ?? 'unknown'")),
            ],
            &[true; 8],
        )
        .unwrap();
        let values = [
            Variable::from(json!({"v":7})),
            Variable::from(json!({"v":8})),
        ];
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for gate in [json!(true), json!(42), json!(false)] {
            let gates = [Variable::from(gate.clone()), Variable::Bool(true)];
            let columns = Columns::new(2)
                .column("payload", Column::new(Values::Any(&values)))
                .column("gate", Column::new(Values::Any(&gates)));
            let mut faults = Vec::new();
            runner.evaluate_columns_many(
                &plan,
                &EvaluationContext::default(),
                &columns,
                &mut outputs,
                |row, stage, _| faults.push((row, stage)),
            );
            let read = |i: usize, row: usize| outputs[i].variable(row).unwrap().unwrap().to_value();
            assert_eq!(read(0, 0), json!({"v":7}));
            assert_eq!(read(3, 0), read(0, 0));
            assert_eq!(read(2, 1), 8);
            assert_eq!(read(5, 1), 2);
            assert_eq!(read(7, 1), "yes");
            if let Some(yes) = gate.as_bool() {
                assert!(faults.is_empty());
                assert_eq!(read(2, 0), 7);
                assert_eq!(read(5, 0), if yes { 2 } else { 3 });
                assert_eq!(read(7, 0), if yes { "yes" } else { "no" });
            } else {
                assert_eq!(faults, [(0, 1), (0, 4), (0, 6)]);
                assert_eq!(read(2, 0), 22);
                assert_eq!(read(5, 0), 9);
                assert_eq!(read(7, 0), "unknown");
                outputs[3]
                    .variable(0)
                    .unwrap()
                    .unwrap()
                    .dot_insert("v", json!(11).into());
                assert_eq!(read(0, 0), json!({"v":11}));
                assert_eq!(read(0, 1), json!({"v":8}));
                outputs[3]
                    .variable(0)
                    .unwrap()
                    .unwrap()
                    .dot_insert("v", json!(7).into());
            }
        }
    }

    #[test]
    fn isolated_row_results_report_the_first_failure_and_respect_masks() {
        use serde_json::json;

        let code = LaneProgram::compile_fused(&[
            ("a".into(), "len(xs) + len(items)".into()),
            ("b".into(), "len(items)".into()),
            ("c".into(), "len(xs)".into()),
            ("d".into(), "b + 10".into()),
        ])
        .unwrap();
        let xs = [Variable::from(json!(false)), Variable::from(json!([4]))];
        let items = [Variable::from(json!([1, 2])), Variable::from(json!([1]))];
        let columns = Columns::new(2)
            .column("xs", Column::new(Values::Any(&xs)))
            .column("items", Column::new(Values::Any(&items)));
        let scopes = [Scope::new(columns.row(0)), Scope::new(columns.row(1))];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [&code, &code.specialize(&scopes).unwrap()] {
            let mut faults = Vec::new();
            runner.evaluate_columns_many(plan, &context, &columns, &mut outputs, |row, site, _| {
                faults.push((row, site))
            });
            assert_eq!(faults, [(0, 0), (0, 2)]);
            assert_eq!(outputs[1].variable(0).unwrap().unwrap().to_value(), 2);
            assert_eq!(outputs[3].variable(0).unwrap().unwrap().to_value(), 12);
            let mut out = Output::default();
            runner.evaluate_columns_into(plan, &context, &columns, &mut out);
            assert!(out.variable(0).unwrap().is_err());
            assert_eq!(out.variable(1).unwrap().unwrap().to_value(), 11);
            for mask in [[true, true], [false, true], [true, false]] {
                runner.evaluate_many(plan, &context, &scopes, Some(&mask), |row, result| {
                    if !mask[row] {
                        assert!(result.is_none());
                    } else if row == 0 {
                        assert_eq!(result.unwrap().unwrap_err().0, 0);
                    } else {
                        assert_eq!(result.unwrap().unwrap()[3].to_value(), 11);
                    }
                });
            }
        }
    }

    #[test]
    fn named_commits_keep_independent_failure_semantics() {
        let program = Region::named(
            &[
                ("a".into(), Term::text("x == 0 ? 1 + {} : 1")),
                ("b".into(), Term::text("x + 3")),
                ("c".into(), Term::text("b * 2")),
            ],
            &[true, true, true],
        )
        .unwrap();
        let (outputs, failures) = run(program, &[0, 1], None);
        assert_eq!(failures, [(0, 0)]);
        assert_eq!(
            outputs[2].variable(0).unwrap().unwrap(),
            Variable::Number(6.into())
        );
    }

    #[test]
    fn failed_predicates_cannot_supply_cached_calls_to_later_tests() {
        let mut r = Region::default();
        for test in ["len(a) > 3", "len(a) > 0"] {
            r.push(Term::text(test), vec![(Arc::from("a"), Wire::Missing)]);
        }
        let (_, mut faults) = run(r.predicates().unwrap(), &[1], None);
        faults.sort_unstable();
        assert_eq!(faults, [(0, 0), (0, 1)]);
    }

    #[test]
    fn rejects_forward_references_and_observable_assignments() {
        let mut r = Region::default();
        r.push(Term::text("x"), vec![(Arc::from("x"), Wire::Stage(0))]);
        assert!(r.compile(&[true]).is_err());
        assert!(Region::named(&[("y".into(), Term::text("x = 1; x"))], &[true]).is_err());

        let mut capture = Region::default();
        let bias = capture.push(Term::text("seed + 1"), vec![]);
        capture.push(
            Term::text("map([1], # + bias)"),
            vec![("bias".into(), Wire::Stage(bias))],
        );
        assert!(capture.observed().is_err());
    }
}
