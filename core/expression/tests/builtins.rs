use std::rc::Rc;
use strum::IntoEnumIterator;
use zen_expression::context::system_timezone;
use zen_expression::functions::{
    DateMethod, DeprecatedFunction, FunctionKind, FunctionRegistry, InternalFunction, MethodKind,
    MethodRegistry,
};
use zen_expression::lane::rows::ByRow;
use zen_expression::lane::{Column, Columns, Output, Program, Runner, ValueRef};
use zen_expression::{compile_expression, DateValue, Variable};

const VALUES: &[&str] = &[
    "null",
    "true",
    "false",
    "0",
    "1",
    "2",
    "2.50",
    "-7.5",
    "1.005",
    "79228162514264337593543950335",
    "0.0000000000000000000000000001",
    "1735689600000",
    "''",
    "' '",
    "'abc'",
    "'ABC ß İΣ'",
    "' false '",
    "'12.50'",
    "'1e3'",
    "'2024-02-29'",
    "'2024-12-31T23:59:59.250Z'",
    "'2024-06-15T10:00:00+02:00'",
    "'2025-03-30 02:30'",
    "'10:30'",
    "'now'",
    "'Europe/Belgrade'",
    "'day'",
    "'M'",
    "'1d 2h'",
    "'2 months'",
    "'%Y-%m-%d %H'",
    "'%Q'",
    "'(b)(x)?'",
    "'('",
    "'a text that is longer than an inline one, abc'",
    "[]",
    "[1, 2.0, 2.00, 3]",
    "[4, 1, 3.0, 2]",
    "['abc', 'b', null]",
    "['x', 'abcd']",
    "[d('2024-01-01'), d('2023-01-01')]",
    "[d('2024-02-29'), '2024-02-29']",
    "[null, [1], [2, [3]]]",
    "[{ a: 1, b: { c: 1 } }, null, { b: { d: 2 }, a: [1] }]",
    "[1, 'x']",
    "[79228162514264337593543950335, 1]",
    "[79228162514264337593543950335, 1, null]",
    "{}",
    "{ a: 1, b: null, c: [1] }",
    "[1..3]",
];
const DATES: &[&str] = &[
    "d()",
    "d('2024-02-29')",
    "d('2023-12-31T23:30:00Z').tz('Asia/Tokyo')",
    "d('2024-06-15T12:00:00Z', 'America/New_York')",
    "d('bad')",
    "d(253402300799999)",
];
const LAST: &[&str] = &[
    "null",
    "2",
    "-1.5",
    "4294967296",
    "'day'",
    "'q'",
    "'year'",
    "'bad'",
    "d()",
];

#[derive(Clone)]
struct Value {
    source: Option<&'static str>,
    variable: Variable,
    missing: bool,
}
impl Value {
    fn list(sources: &[&'static str]) -> Vec<Self> {
        sources
            .iter()
            .map(|source| Self {
                source: Some(source),
                variable: compile_expression(source)
                    .unwrap()
                    .evaluate(Variable::Null)
                    .unwrap(),
                missing: false,
            })
            .collect()
    }
    fn all() -> Vec<Self> {
        let mut all = Self::list(VALUES);
        all.extend(Self::list(DATES));
        all.push(Self {
            source: None,
            variable: DateValue::from_text("2024-05-05", system_timezone()).unwrap(),
            missing: false,
        });
        all.push(Self {
            source: None,
            variable: Variable::Null,
            missing: true,
        });
        all
    }
    fn cell(&self) -> ValueRef<'_> {
        match &self.variable {
            _ if self.missing => ValueRef::Missing,
            Variable::String(text) => ValueRef::Text(text),
            other => other.clone().into(),
        }
    }
}

type Outcome = Result<String, String>;
fn show(value: &Variable) -> String {
    match value {
        Variable::Array(items) => {
            let items = items.borrow();
            format!("[{}]", items.iter().map(show).collect::<Vec<_>>().join(","))
        }
        Variable::Object(fields) => {
            let fields = fields.borrow();
            let shown = fields.iter().map(|(k, v)| format!("{k}:{}", show(v)));
            format!("{{{}}}", shown.collect::<Vec<_>>().join(","))
        }
        Variable::String(text) => format!("{text:?}"),
        Variable::Dynamic(other) => format!("{}({other})", other.type_name()),
        other => other.to_string(),
    }
}
fn v1(source: &str, rows: &[Vec<Value>]) -> Vec<Outcome> {
    let program = compile_expression(source).unwrap();
    rows.iter()
        .map(|row| {
            let environment = Variable::empty_object();
            for (name, value) in ["a", "b", "c"].into_iter().zip(row) {
                if !value.missing {
                    let fields = environment.as_object().unwrap();
                    fields
                        .borrow_mut()
                        .insert(name.into(), value.variable.clone());
                }
            }
            let result = program.evaluate(environment);
            result.map(|v| show(&v)).map_err(|e| e.to_string())
        })
        .collect()
}
fn batch(source: &str, columns: &Columns, expected: &[Outcome]) {
    let program = Program::standard(source).unwrap();
    let (mut runner, mut out) = (Runner::new(), Output::new());
    for _ in 0..2 {
        fastrand::seed(7);
        runner.run(&program.bind(columns), &mut out);
        assert_eq!(out.len(), expected.len());
        for (i, expected) in expected.iter().enumerate() {
            let actual = match runner.error(i) {
                Some(error) => Err(error.to_string()),
                None => Ok(show(&out.at(i).materialize())),
            };
            assert_eq!(&actual, expected, "{source} in row {i}");
        }
    }
}
fn verify(call: &dyn Fn(&[&str]) -> String, domains: &[&[Value]]) {
    let names = &["a", "b", "c"][..domains.len()];
    let rows = domains.iter().fold(vec![vec![]], |rows, domain| {
        rows.iter()
            .flat_map(|row: &Vec<Value>| {
                domain.iter().map(move |value| {
                    let mut row = row.clone();
                    row.push(value.clone());
                    row
                })
            })
            .collect()
    });
    let source = call(names);
    fastrand::seed(7);
    let expected = v1(&source, &rows);

    let program = Program::standard(&source).unwrap();
    fastrand::seed(7);
    for (row, expected) in rows.iter().zip(&expected) {
        let cells: Vec<_> = row.iter().map(|value| [value.cell()]).collect();
        let columns = names
            .iter()
            .zip(&cells)
            .fold(Columns::new(1), |c, (name, cell)| {
                c.with(name, Column::Refs(cell))
            });
        let actual = Runner::new().one(&program.bind(&columns));
        let actual = actual
            .map(|v| show(&v.materialize()))
            .map_err(|e| e.to_string());
        assert_eq!(&actual, expected, "{source} in one row");
    }

    let pick = |keep: &dyn Fn(&[Value]) -> bool| {
        let kept = rows.iter().zip(&expected).filter(|(row, _)| keep(row));
        kept.map(|(row, e)| (row.clone(), e.clone()))
            .unzip::<_, _, Vec<_>, Vec<_>>()
    };
    let check = |source: &str, rows: &[Vec<Value>], expected: &[Outcome]| {
        let lanes: Vec<Vec<_>> = (0..names.len())
            .map(|at| rows.iter().map(|row| row[at].cell()).collect())
            .collect();
        let mut columns = Columns::new(rows.len());
        for (name, lane) in names.iter().zip(&lanes) {
            columns = columns.with(name, Column::Refs(lane))
        }
        batch(source, &columns, expected);
        for (name, lane) in names.iter().zip(&lanes) {
            let texts: Vec<_> = lane.iter().filter_map(ValueRef::text).collect();
            let numbers: Vec<_> = lane.iter().filter_map(ValueRef::number).collect();
            if texts.len() == rows.len() {
                columns = columns.with(name, Column::Text(&texts));
                return batch(source, &columns, expected);
            }
            if numbers.len() == rows.len() {
                columns = columns.with(name, Column::Decimal(&numbers));
                return batch(source, &columns, expected);
            }
            let Some(sample) = numbers.first() else {
                continue;
            };
            let valid: Vec<_> = lane.iter().map(|v| v.number().is_some()).collect();
            let filled: Vec<_> = lane.iter().map(|v| v.number().unwrap_or(*sample)).collect();
            if lane
                .iter()
                .all(|v| v.number().is_some() || matches!(v, ValueRef::Null))
            {
                let filled = Column::Decimal(&filled);
                let columns = columns.with(name, Column::Nullable(&filled, &valid));
                return batch(source, &columns, expected);
            }
        }
    };
    check(&source, &rows, &expected);
    if source.starts_with("rand") {
        return;
    }
    for at in 0..names.len() {
        for kind in ["string", "number"] {
            let (rows, expected) =
                pick(&|row| !row[at].missing && row[at].variable.type_name() == kind);
            check(&source, &rows, &expected);
        }
        for value in domains[at].iter().filter(|value| value.source.is_some()) {
            let mut arguments = names.to_vec();
            arguments[at] = value.source.unwrap();
            let (rows, expected) = pick(&|row| row[at].source == value.source);
            check(&call(&arguments), &rows, &expected);
        }
    }
    if let [_, rest @ ..] = domains {
        let mut constants = vec![vec![]];
        for domain in rest {
            constants = constants
                .iter()
                .flat_map(|prior: &Vec<&'static str>| {
                    let sources = domain.iter().filter_map(|value| value.source);
                    sources.map(move |source| [&prior[..], &[source]].concat())
                })
                .collect()
        }
        for (k, constants) in constants.iter().enumerate().filter(|(k, _)| k % 7 == 0) {
            let arguments = [&["a"], &constants[..]].concat();
            let chosen: Vec<_> = rows
                .iter()
                .zip(&expected)
                .filter(|(row, _)| {
                    row[1..]
                        .iter()
                        .map(|v| v.source)
                        .eq(constants.iter().map(|s| Some(*s)))
                })
                .map(|(row, e)| (row.clone(), e.clone()))
                .collect();
            let (rows, expected): (Vec<_>, Vec<_>) = chosen.into_iter().unzip();
            assert!(!rows.is_empty(), "{k}");
            check(&call(&arguments), &rows, &expected);
        }
    }
}
fn setup() {
    std::env::set_var("__ZEN_MOCK_UTC_TIME", "2025-03-20T10:15:30Z");
    std::env::set_var("TZ", "Europe/Belgrade");
}

#[test]
fn functions_match_the_first_engine() {
    setup();
    let all = Value::all();
    let last = Value::list(LAST);
    let internal = InternalFunction::iter().map(FunctionKind::Internal);
    let deprecated = DeprecatedFunction::iter().map(FunctionKind::Deprecated);
    for kind in internal.chain(deprecated) {
        let definition = FunctionRegistry::get_definition(&kind).unwrap();
        let required = definition.required_parameters();
        let most = required + definition.optional_parameters();
        let call = |arguments: &[&str]| format!("{kind}({})", arguments.join(", "));
        for count in 0..=3 {
            let source = call(&["a", "b", "c"][..count]);
            let valid = (required..=most).contains(&count);
            assert_eq!(compile_expression(&source).is_ok(), valid, "{source}");
            assert_eq!(Program::standard(&source).is_ok(), valid, "{source}");
            if valid {
                let domains: [&[Value]; 3] = [&all, &all, &last];
                verify(&call, &domains[..count])
            }
        }
    }
}

#[test]
fn operators_match_the_first_engine() {
    setup();
    let all = Value::all();
    let last = Value::list(LAST);
    for operator in [
        "+", "-", "*", "/", "%", "^", "==", "!=", "<", "<=", ">", ">=", "in", "not in",
    ] {
        let call = |arguments: &[&str]| format!("({}) {operator} ({})", arguments[0], arguments[1]);
        verify(&call, &[&all, &all]);
    }
    for (left, right) in [("-(", ")"), ("not (", ")"), ("(", ")[1:]")] {
        verify(&|a| format!("{left}{}{right}", a[0]), &[&all]);
    }
    for other in ["0", "2.50", "1.0", "true", "'abc'", "null"] {
        verify(&|a| format!("({}) ?? {other}", a[0]), &[&all]);
        verify(&|a| format!("({} + 1) ?? {other}", a[0]), &[&all]);
    }
    for test in [
        "[1, 2.0]",
        "['abc', 'day']",
        "[1, 'abc', null, true]",
        "[1..2.5)",
        "(0..2]",
    ] {
        for operator in ["in", "not in"] {
            let call = |arguments: &[&str]| format!("({}) {operator} {test}", arguments[0]);
            verify(&call, &[&all]);
        }
    }
    verify(
        &|a| format!("({})[{}:{}]", a[0], a[1], a[2]),
        &[&all, &last, &last],
    );
    verify(&|a| format!("[{}..{})", a[0], a[1]), &[&all, &all]);
    let mut flat = all;
    flat.retain(|value| !value.source.is_some_and(|source| source.contains('{')));
    verify(&|a| format!("`x${{{}}}y`", a[0]), &[&flat]);
    verify(
        &|a| format!("`${{{}}}-${{{}}}`", a[0], a[1]),
        &[&flat, &flat],
    );
}

#[test]
fn date_methods_match_the_first_engine() {
    setup();
    let all = Value::all();
    let mut dates = Value::list(DATES);
    dates.extend(all.iter().rev().take(2).cloned());
    dates.extend(Value::list(&["null", "'2024-01-01'", "1", "[]"]));
    let last = Value::list(LAST);
    for method in DateMethod::iter() {
        let definition = MethodRegistry::get_definition(&MethodKind::DateMethod(method));
        let definition = definition.unwrap();
        let required = definition.required_parameters();
        let most = required + definition.optional_parameters();
        let call = |arguments: &[&str]| {
            format!("({}).{method}({})", arguments[0], arguments[1..].join(", "))
        };
        for count in required..=most {
            let domains: [&[Value]; 3] = [&dates, &all, &last];
            verify(&call, &domains[..count])
        }
    }
}

#[test]
fn calls_compose_over_columns() {
    setup();
    let values = Value::list(&[
        "'2024-02-29'",
        "'2024-12-31T23:59:59Z'",
        "'bad'",
        "null",
        "5",
        "[1, 2.0, 3]",
        "[]",
        "['b', 'bb']",
    ]);
    for source in [
        "d(a).add(1, 'day').diff(d(b), 'day')",
        "d(a) < d(b)",
        "d(a) >= b",
        "d(a) == d(b)",
        "a in [d(b), d('2024-02-29')]",
        "a == 5 ? d(b) : d(a)",
        "a == 5 ? d(b).format('%Y') : a",
        "[d(a), { b: d(b) }]",
        "max([d(a), d(b)])",
        "min([d(a), b])",
        "min([len(a), 2, len(b)])",
        "d() == d() and d(a).isBefore(d(), 'year')",
        "string(d(a)) + string(d(b))",
        "`${a}`",
        "`${a} and ${d(b)} or ${len(a)}`",
        "sum(filter(a, # > 1))",
        "max(filter(a, # > 1))",
        "median(filter(a, # > 1))",
        "len(filter(a, # > 1)) + len(b)",
        "flatten([filter(a, # > 1), b])",
        "contains(map(a, # + 1), 2)",
        "keys(filter(a, # > 1))",
        "map(a, d('2024-01-31').add(#, 'month').format('%F'))",
        "map(a, { v: upper(string(#)) })",
        "round(sum(a) / len(a), 2)",
        "upper(a) + lower(b) + trim(' x ')",
        "a[len(a) - 1:]",
    ] {
        let rows: Vec<_> = values
            .iter()
            .flat_map(|a| values.iter().map(|b| vec![a.clone(), b.clone()]))
            .collect();
        let expected = v1(source, &rows);
        let environments: Rc<Vec<Variable>> = Rc::new(
            rows.iter()
                .map(|row| {
                    let environment = Variable::empty_object();
                    let fields = environment.as_object().unwrap();
                    for (name, value) in ["a", "b"].into_iter().zip(row) {
                        fields
                            .borrow_mut()
                            .insert(name.into(), value.variable.clone());
                    }
                    environment
                })
                .collect(),
        );
        let program = Program::standard(source).unwrap();
        let (mut runner, mut out) = (Runner::new(), Output::new());
        runner.run(&program.bind(&*environments), &mut out);
        for (i, expected) in expected.iter().enumerate() {
            let one = program.evaluate(&environments[i]);
            let one = one.map(|v| show(&v)).map_err(|e| e.to_string());
            assert_eq!(&one, expected, "{source} in one row, {i}");
            let many = match runner.error(i) {
                Some(error) => Err(error.to_string()),
                None => Ok(show(&out.at(i).materialize())),
            };
            assert_eq!(&many, expected, "{source} in row {i}");
        }
        let lanes: Vec<Vec<_>> = (0..2)
            .map(|at| rows.iter().map(|row| row[at].cell()).collect())
            .collect();
        let columns = Columns::new(rows.len())
            .with("a", Column::Refs(&lanes[0]))
            .with("b", Column::Refs(&lanes[1]));
        batch(source, &columns, &expected);
    }
}

#[test]
fn equal_arguments_share_one_result_but_not_containers() {
    setup();
    let rows = [1i64, 2, 3];
    let columns = Columns::new(3).with("x", Column::I64(&rows));
    let run = |source: &str| {
        let program = Program::standard(source).unwrap();
        let mut out = Output::new();
        let mut runner = Runner::new();
        runner.enable_diagnostics(true);
        runner.run(&program.bind(&columns), &mut out);
        assert_eq!(runner.diagnostics().unwrap().scalar_cells, 0, "{source}");
        (0..3).map(|i| out.at(i).materialize()).collect::<Vec<_>>()
    };
    let dates = run("d()");
    assert!(dates.iter().all(|date| show(date) == show(&dates[0])));
    let lists = run("split('a,b', ',')");
    let items = lists[0].as_array().unwrap();
    items.borrow_mut().push(Variable::Null);
    assert_eq!(show(&lists[1]), r#"["a","b"]"#);
}
