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

pub(super) enum Source {
    Term(Term),
    Compiled(Arc<Plan>, usize),
    Choice(Box<[Arm]>),
}

pub(super) struct Arm {
    pub test: Option<Arc<Plan>>,
    pub value: ArmValue,
    pub site: u32,
}

pub(super) enum ArmValue {
    Result(Option<Arc<Plan>>),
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
    pub fn push(&mut self, term: Term, inputs: Environment) -> usize {
        let stage = self.entries.len();
        self.entries.push((String::new(), Source::Term(term)));
        self.environments.push(inputs);
        stage
    }

    /// Splice a previously parsed expression into a new register scope.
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
            Source::Compiled(program.plan.clone(), index),
        ));
        self.environments.push(inputs);
        stage
    }

    /// Link a first-hit selection into one commit. Each arm has consecutive
    /// fault sites for its test and value, starting at `first`. A missing test
    /// is the default and a missing value produces null. Sites belong to
    /// the caller's diagnostic table, independent of the output registers.
    pub fn choice(
        &mut self,
        key: &str,
        first: usize,
        tests: &[Option<LaneProgram>],
        values: &[Option<LaneProgram>],
    ) -> Option<()> {
        if tests.len() != values.len() {
            return None;
        }
        self.push_choice(key, tests, |i| {
            let site = u32::try_from(first.checked_add(i * 2)?).ok()?;
            site.checked_add(1)?;
            let value = values[i].as_ref().map(|p| p.plan.clone());
            Some((site, ArmValue::Result(value)))
        })
    }

    /// Stop at the first matching test, emitting its zero-based index or
    /// null. Fault sites are test indices. No result expressions execute.
    pub fn selector(tests: &[Option<LaneProgram>]) -> Option<LaneProgram> {
        if tests.iter().flatten().any(|test| {
            let p = test.program();
            p.needs_scope() || !p.stable()
        }) {
            return None;
        }
        let mut region = Self::default();
        region.push_choice("", tests, |i| {
            let index = u32::try_from(i).ok()?;
            Some((index, ArmValue::Index(index)))
        })?;
        region.commits().ok()
    }

    fn push_choice(
        &mut self,
        key: &str,
        tests: &[Option<LaneProgram>],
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
                test: test.as_ref().map(|p| p.plan.clone()),
                value,
                site,
            });
            if test.is_none() {
                break;
            }
        }
        self.entries
            .push((key.to_owned(), Source::Choice(arms.into())));
        self.environments.push(Vec::new());
        Some(())
    }

    pub fn commits(self) -> Result<LaneProgram, IsolateError> {
        let exports = vec![true; self.entries.len()];
        Self::lower(&self.entries, None, &exports, Failure::Independent)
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
        let mut plan = Plan::embed(entries, matches!(failure, Failure::Independent))?;
        plan.link(env, exports, matches!(failure, Failure::ObservePrefix))?;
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
    }
}
