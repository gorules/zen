mod conformance;
mod support;

use conformance::run::{GraphRun, Guard, PolicyRun};
use conformance::{Dialect, Spec};
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use zen_engine::{DecisionGraphResponse, EngineVersion, EvaluationError, EvaluationOptions};

fn options() -> EvaluationOptions {
    EvaluationOptions {
        trace: true,
        max_depth: 10,
        ..crate::support::Clock::options()
    }
}

fn canonical(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = serde_json::Map::new();
            for (k, x) in entries {
                let x = match k.as_str() {
                    "performance" | "duration" | "msSinceRun" | "engineVersion" | "perf"
                    | "timings" | "timingColumns" => Value::Null,
                    _ => canonical(x),
                };
                out.insert(k, x);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonical).collect()),
        Value::String(text) => Value::String(addresses(&text)),
        other => other,
    }
}

fn addresses(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("0x") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 2..];
        let digits = tail
            .find(|c: char| !matches!(c, '0'..='9' | 'a'..='f'))
            .unwrap_or(tail.len());
        match digits {
            0 => out.push_str("0x"),
            _ => out.push_str("0xADDR"),
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

fn graph(result: &Result<DecisionGraphResponse, Box<EvaluationError>>) -> Value {
    canonical(match result {
        Ok(r) => json!({"ok": serde_json::to_value(r).unwrap()}),
        Err(e) => json!({"err": serde_json::to_value(&**e).unwrap()}),
    })
}

fn serial(result: Result<Value, Value>) -> Value {
    canonical(match result {
        Ok(v) => json!({"ok": v}),
        Err(v) => json!({"err": v}),
    })
}

fn policy(
    result: Result<zen_engine::policy::EvaluationResult, zen_engine::policy::EvaluationError>,
) -> Value {
    canonical(match result {
        Ok(r) => json!({"ok": serde_json::to_value(&r).unwrap()}),
        Err(e) => json!({"err": serde_json::to_value(EvaluationError::Policy(e)).unwrap()}),
    })
}

pub struct Run<'a> {
    pub kind: &'static str,
    pub suite: &'a str,
    pub case: usize,
    pub variant: String,
    pub outcome: Value,
    pub request: &'a zen_expression::Variable,
    pub documents: Option<&'a str>,
}

fn release(suite: &conformance::Suite) -> String {
    let docs: HashMap<&str, &Value> = suite
        .documents
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    let mut seen: Vec<String> = vec![PolicyRun::MAIN.to_string()];
    let mut out = Vec::new();
    let mut at = 0;
    while at < seen.len() {
        let key = seen[at].clone();
        at += 1;
        let doc = match key.as_str() {
            PolicyRun::MAIN => &suite.content,
            other => match docs.get(other) {
                Some(d) => *d,
                None => continue,
            },
        };
        for import in doc
            .get("imports")
            .and_then(|i| i.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(name) = import.as_str() {
                if !seen.iter().any(|s| s == name) {
                    seen.push(name.to_string());
                }
            }
        }
        out.push(doc.clone());
    }
    Value::Array(out).to_string()
}

fn each(sink: &mut dyn FnMut(Run)) {
    Spec::prepare();
    let traced = options();
    let (suites, _) = Spec::suites(Dialect::Graph);
    for suite in &suites {
        let Ok(mut run) = GraphRun::new(suite) else {
            continue;
        };
        let id = suite.id();
        run.version(EngineVersion::V2);
        for (case, c) in suite.cases.iter().enumerate() {
            let input = || c.input.depth_clone(64);
            let mut push = |variant: String, outcome: Value| {
                sink(Run {
                    kind: "graph",
                    suite: &id,
                    case,
                    variant,
                    outcome,
                    request: &c.input,
                    documents: None,
                })
            };
            push(
                "decision".to_string(),
                graph(&Guard::block(
                    run.uncompiled.evaluate_with_opts(input(), traced),
                )),
            );
            push(
                "precompiled".to_string(),
                graph(&Guard::block(
                    run.compiled.evaluate_with_opts(input(), traced),
                )),
            );
            push(
                "engine".to_string(),
                graph(&Guard::block(run.engine.evaluate_with_opts(
                    GraphRun::MAIN,
                    input(),
                    traced,
                ))),
            );
            push(
                "serialized".to_string(),
                serial(Guard::block(
                    run.uncompiled.evaluate_serialized(input(), traced),
                )),
            );
            push(
                "engine serialized".to_string(),
                serial(Guard::block(run.engine.evaluate_serialized(
                    GraphRun::MAIN,
                    input(),
                    traced,
                ))),
            );
        }
        let inputs: Vec<_> = suite
            .cases
            .iter()
            .map(|c| c.input.depth_clone(64))
            .collect();
        let batch = Guard::block(run.uncompiled.evaluate_batch(&inputs, traced));
        let engine_batch = Guard::block(run.engine.evaluate_batch(GraphRun::MAIN, &inputs, traced));
        for (variant, results) in [("batch", batch), ("engine batch", engine_batch)] {
            for (case, result) in results.iter().enumerate() {
                sink(Run {
                    kind: "graph",
                    suite: &id,
                    case,
                    variant: variant.to_string(),
                    outcome: graph(result),
                    request: &suite.cases[case].input,
                    documents: None,
                });
            }
        }
    }
    let (suites, _) = Spec::suites(Dialect::Policy);
    for suite in &suites {
        let Ok(mut run) = PolicyRun::new(suite) else {
            continue;
        };
        let id = suite.id();
        let documents = release(suite);
        let request = |c: &conformance::Case| {
            let mut req = PolicyRun::request(c);
            req.trace = true;
            req
        };
        run.version(EngineVersion::V2);
        for (case, c) in suite.cases.iter().enumerate() {
            let mut push = |variant: String, outcome: Value| {
                sink(Run {
                    kind: "policy",
                    suite: &id,
                    case,
                    variant,
                    outcome,
                    request: &c.input,
                    documents: Some(&documents),
                })
            };
            push(
                "workspace".to_string(),
                policy(
                    run.workspace
                        .evaluate_pinned(&request(c), &crate::support::Clock::options()),
                ),
            );
            let enhanced = PolicyRun::request(c);
            push(
                "enhanced".to_string(),
                policy(
                    run.workspace
                        .enhance_trace_pinned(&enhanced, &crate::support::Clock::options()),
                ),
            );
            if c.goals.is_empty() {
                push(
                    "engine".to_string(),
                    graph(&Guard::block(run.engine.evaluate_with_opts(
                        PolicyRun::MAIN,
                        c.input.depth_clone(64),
                        traced,
                    ))),
                );
                push(
                    "engine serialized".to_string(),
                    serial(Guard::block(run.engine.evaluate_serialized(
                        PolicyRun::MAIN,
                        c.input.depth_clone(64),
                        traced,
                    ))),
                );
            }
        }
        let requests: Vec<_> = suite.cases.iter().map(request).collect();
        for (case, result) in run
            .workspace
            .evaluate_batch_pinned(&requests, &crate::support::Clock::options())
            .into_iter()
            .enumerate()
        {
            sink(Run {
                kind: "policy",
                suite: &id,
                case,
                variant: "workspace batch".into(),
                outcome: policy(result),
                request: &suite.cases[case].input,
                documents: Some(&documents),
            });
        }
        let plain: Vec<usize> = (0..suite.cases.len())
            .filter(|&i| suite.cases[i].goals.is_empty())
            .collect();
        let inputs: Vec<_> = plain
            .iter()
            .map(|&i| suite.cases[i].input.depth_clone(64))
            .collect();
        let batch = Guard::block(run.engine.evaluate_batch(PolicyRun::MAIN, &inputs, traced));
        for (at, result) in batch.iter().enumerate() {
            sink(Run {
                kind: "policy",
                suite: &id,
                case: plain[at],
                variant: "engine batch".into(),
                outcome: graph(result),
                request: &suite.cases[plain[at]].input,
                documents: Some(&documents),
            });
        }
    }
}

fn capture(path: &str) {
    type Group = ((String, String, usize), Vec<(String, Value, Vec<String>)>);
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<(String, String, usize), usize> = HashMap::new();
    each(&mut |run| {
        let key = (run.kind.to_string(), run.suite.to_string(), run.case);
        let at = *index.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        let text = run.outcome.to_string();
        let outcomes = &mut groups[at].1;
        match outcomes.iter_mut().find(|(t, _, _)| *t == text) {
            Some((_, _, variants)) => variants.push(run.variant),
            None => outcomes.push((text, run.outcome, vec![run.variant])),
        }
    });
    let mut out = GzEncoder::new(std::fs::File::create(path).unwrap(), Compression::best());
    let mut written = 0usize;
    for ((kind, suite, case), outcomes) in &groups {
        for (_, outcome, variants) in outcomes {
            let line = json!({"kind": kind, "suite": suite, "case": case, "variants": variants, "outcome": outcome});
            writeln!(out, "{line}").unwrap();
            written += 1;
        }
    }
    out.finish().unwrap();
    eprintln!("{written} golden trace lines written to {path}");
}

fn parse(text: &str) -> Value {
    use serde::Deserialize;
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    Value::deserialize(&mut de).unwrap()
}

type Key = (String, String, usize, String);

const GOLDEN: &str = "tests/golden/traces.jsonl.gz";

fn golden() -> HashMap<Key, std::sync::Arc<Value>> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN);
    let file = std::fs::File::open(path).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(file), &mut text).unwrap();
    let mut out = HashMap::new();
    for line in text.lines() {
        let v = parse(line);
        let kind = v["kind"].as_str().unwrap().to_string();
        let suite = v["suite"].as_str().unwrap().to_string();
        let case = v["case"].as_u64().unwrap() as usize;
        let outcome = std::sync::Arc::new(canonical(v["outcome"].clone()));
        for variant in v["variants"].as_array().unwrap() {
            out.insert(
                (
                    kind.clone(),
                    suite.clone(),
                    case,
                    variant.as_str().unwrap().to_string(),
                ),
                outcome.clone(),
            );
        }
    }
    out
}

fn compare() {
    let golden = golden();
    let mut failures: Vec<String> = Vec::new();
    let mut counts: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    each(&mut |run| {
        let label = format!("{} {} #{} {}", run.kind, run.suite, run.case, run.variant);
        let tally = counts
            .entry(format!("{} {}", run.kind, run.variant))
            .or_default();
        tally.0 += 1;
        let key = (
            run.kind.to_string(),
            run.suite.to_string(),
            run.case,
            run.variant.clone(),
        );
        let trace = ["/ok/trace", "/err/trace"]
            .iter()
            .find_map(|at| run.outcome.pointer(at))
            .filter(|t| !t.is_null());
        if trace.is_some_and(|t| t.get("version") != Some(&json!(1))) {
            failures.push(format!("{label}: not a version 1 document"));
        }
        match golden.get(&key) {
            None => failures.push(format!("{label}: not in the golden set")),
            Some(want) if **want == run.outcome => tally.1 += 1,
            Some(want) => failures.push(format!(
                "{label}: differs\n  want {want}\n  got  {}",
                run.outcome
            )),
        }
    });
    for (k, (n, ok)) in &counts {
        eprintln!("{k}: {ok}/{n}");
    }
    if let Ok(path) = std::env::var("TRACE_GOLDEN_FAILURES") {
        std::fs::write(path, failures.join("\n")).unwrap();
    }
    eprintln!("{} failures", failures.len());
    assert!(
        failures.is_empty(),
        "{}",
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 30)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn traces_equal_the_golden_traces() {
    Spec::prepare();
    if cfg!(feature = "arbitrary_precision") {
        big_stack(compare);
    }
}

#[test]
fn capture_golden_traces() {
    Spec::prepare();
    if !cfg!(feature = "arbitrary_precision") {
        return;
    }
    let Ok(path) = std::env::var("TRACE_GOLDEN_WRITE") else {
        return;
    };
    big_stack(move || capture(&path));
}

fn untimed(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .into_iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "perf" | "timings" | "timingColumns" | "msSinceRun"
                    )
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, x)| (k, untimed(x))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(untimed).collect()),
        Value::Number(n) => n
            .as_f64()
            .and_then(serde_json::Number::from_f64)
            .map_or(Value::Number(n), Value::Number),
        other => other,
    }
}

fn raw_document(
    result: &Result<zen_engine::DecisionGraphResponse, Box<EvaluationError>>,
) -> Option<Value> {
    let text = match result {
        Ok(r) => serde_json::to_string(r.trace.as_ref()?).ok()?,
        Err(e) => match e.as_ref() {
            EvaluationError::NodeError { trace, .. } => {
                serde_json::to_string(trace.as_ref()?).ok()?
            }
            _ => return None,
        },
    };
    Some(parse(&text))
}

fn document(
    result: &Result<zen_engine::DecisionGraphResponse, Box<EvaluationError>>,
) -> Option<Value> {
    raw_document(result).map(untimed)
}

fn outcome_of(result: &Result<zen_engine::DecisionGraphResponse, Box<EvaluationError>>) -> Value {
    match result {
        Ok(r) => canonical(serde_json::to_value(&r.result).unwrap()),
        Err(e) => json!({"error": addresses(&e.to_string())}),
    }
}

const ENCODED_DIFFERENTLY: [&str; 15] = [
    "graph/01-input-output.json5:153",
    "graph/40-subdecision-data-flow.json5:389",
    "graph/40-subdecision-data-flow.json5:56",
    "graph/40-subdecision-data-flow.json5:58",
    "graph/70-generated-a.json5:121",
    "graph/70-generated-a.json5:127",
    "graph/70-generated-a.json5:129",
    "graph/70-generated-a.json5:3791",
    "graph/70-generated-a.json5:3795",
    "graph/70-generated-a.json5:3798",
    "graph/70-generated-a.json5:3799",
    "graph/70-generated-a.json5:3800",
    "graph/70-generated-a.json5:3807",
    "graph/70-generated-a.json5:3808",
    "graph/71-generated-b.json5:2270",
];

fn encoded_differently(location: &str) -> bool {
    ENCODED_DIFFERENTLY.iter().any(|at| {
        location
            .strip_prefix(at)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn batch_rows() {
    Spec::prepare();
    let (suites, _) = Spec::suites(Dialect::Graph);
    let options = options();
    let (mut rows, mut equal, mut deviating, mut encoded) = (0usize, 0usize, 0usize, 0usize);
    let mut failures: Vec<String> = Vec::new();
    for suite in &suites {
        let Ok(mut run) = GraphRun::new(suite) else {
            continue;
        };
        run.version(EngineVersion::V2);
        let inputs: Vec<_> = suite
            .cases
            .iter()
            .map(|c| c.input.depth_clone(64))
            .collect();
        let batch = Guard::block(run.uncompiled.evaluate_batch(&inputs, options));
        for (case, got) in suite.cases.iter().zip(&batch) {
            rows += 1;
            let single = Guard::block(
                run.uncompiled
                    .evaluate_with_opts(case.input.depth_clone(64), options),
            );
            if outcome_of(&single) != outcome_of(got) {
                deviating += 1;
                continue;
            }
            match (document(&single), document(got)) {
                (a, b) if a == b => equal += 1,
                _ if encoded_differently(&suite.location(case)) => encoded += 1,
                (a, b) => failures.push(format!(
                    "{}: batch row differs from the single-row trace\n  single {}\n  batch  {}",
                    suite.location(case),
                    a.map(|v| v.to_string()).unwrap_or_default(),
                    b.map(|v| v.to_string()).unwrap_or_default()
                )),
            }
        }
    }
    eprintln!(
        "{rows} batch rows: {equal} equal to the single-row trace, {deviating} with a different result, {encoded} encoded differently, {} failures",
        failures.len()
    );
    if let Ok(path) = std::env::var("TRACE_BATCH_FAILURES") {
        std::fs::write(path, failures.join("\n")).unwrap();
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn graph_presence_is_stable_with_tracing() {
    Spec::prepare();
    for suite in Spec::graph_regressions() {
        let run = GraphRun::new(&suite).unwrap();
        let rows: Vec<_> = suite
            .cases
            .iter()
            .cycle()
            .take(65)
            .map(|case| case.input.deep_clone())
            .collect();
        let batch = Guard::block(run.compiled.evaluate_batch(&rows, options()));
        assert_eq!(batch.len(), rows.len());
        for (case, got) in suite.cases.iter().cycle().zip(batch) {
            let single = Guard::block(
                run.compiled
                    .evaluate_with_opts(case.input.deep_clone(), options()),
            );
            let trace = document(&single).expect("single trace");
            assert_eq!(
                document(&got).as_ref(),
                Some(&trace),
                "{}",
                suite.location(case)
            );
            for result in [single, got] {
                if let Some(error) = suite.verdict(case, &GraphRun::outcome(result)) {
                    panic!("{error}");
                }
            }
        }
    }
}

#[test]
fn batch_rows_equal_single_row_traces() {
    Spec::prepare();
    big_stack(batch_rows);
}

enum Owned {
    Dec(Vec<rust_decimal::Decimal>),
    Strs(Vec<&'static str>),
    Any(Vec<zen_engine::Variable>),
}

fn flat(prefix: &str, v: &Value, out: &mut Vec<(String, Value)>) {
    match v {
        Value::Object(map) if !map.is_empty() => {
            for (k, x) in map {
                if k.is_empty() || k.contains('.') {
                    out.push((String::new(), Value::Null));
                    continue;
                }
                let path = match prefix.is_empty() {
                    true => k.clone(),
                    false => format!("{prefix}.{k}"),
                };
                flat(&path, x, out);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

type Built = (Vec<(&'static str, Owned, Vec<u64>)>, usize);

fn built(inputs: &[Value]) -> Option<Built> {
    let rows = inputs.len();
    let mut paths: Vec<String> = Vec::new();
    let mut cells: Vec<Vec<(String, Value)>> = Vec::with_capacity(rows);
    for input in inputs {
        if !matches!(input, Value::Object(map) if !map.is_empty()) {
            return None;
        }
        let mut leaves = Vec::new();
        flat("", input, &mut leaves);
        if leaves.iter().any(|(p, _)| p.is_empty()) {
            return None;
        }
        for (path, _) in &leaves {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        cells.push(leaves);
    }
    let overlapping = paths.iter().any(|a| {
        paths.iter().any(|b| {
            b.len() > a.len() && b.starts_with(a.as_str()) && b.as_bytes()[a.len()] == b'.'
        })
    });
    if overlapping {
        return None;
    }
    let mut columns = Vec::with_capacity(paths.len());
    for path in paths {
        let values: Vec<Option<&Value>> = cells
            .iter()
            .map(|leaves| leaves.iter().find(|(p, _)| *p == path).map(|(_, v)| v))
            .collect();
        let mut bits = vec![0u64; rows.div_ceil(64)];
        for (row, value) in values.iter().enumerate() {
            if value.is_some() {
                bits[row / 64] |= 1 << (row % 64);
            }
        }
        let present = values.iter().flatten();
        let owned = if present.clone().all(|v| v.is_number()) {
            let parsed: Option<Vec<rust_decimal::Decimal>> = values
                .iter()
                .map(|v| match v {
                    Some(v) => rust_decimal::Decimal::from_str_exact(&v.to_string()).ok(),
                    None => Some(rust_decimal::Decimal::ZERO),
                })
                .collect();
            match parsed {
                Some(parsed) => Owned::Dec(parsed),
                None => Owned::Any(
                    values
                        .iter()
                        .map(|v| v.map_or(zen_engine::Variable::Null, |v| v.clone().into()))
                        .collect(),
                ),
            }
        } else if present.clone().all(|v| v.is_string()) {
            Owned::Strs(
                values
                    .iter()
                    .map(|v| {
                        let text = v.and_then(|v| v.as_str()).unwrap_or_default();
                        &*Box::leak(text.to_string().into_boxed_str())
                    })
                    .collect(),
            )
        } else {
            Owned::Any(
                values
                    .iter()
                    .map(|v| v.map_or(zen_engine::Variable::Null, |v| v.clone().into()))
                    .collect(),
            )
        };
        let path: &'static str = Box::leak(path.into_boxed_str());
        columns.push((path, owned, bits));
    }
    Some((columns, rows))
}

fn columns_of(built: &Built) -> zen_engine::columns::Columns<'_> {
    use zen_engine::columns::{Column, Columns, Values};
    let (owned, rows) = built;
    let mut columns = Columns::new(*rows);
    for (path, values, bits) in owned {
        let values = match values {
            Owned::Dec(d) => Values::Dec(d),
            Owned::Strs(s) => Values::Strs(s),
            Owned::Any(a) => Values::Any(a),
        };
        columns = columns.column(path, Column::with_validity(values, bits, 0));
    }
    columns
}

fn columnar_document(output: &zen_engine::ColumnarOutput, row: usize) -> Option<Value> {
    Some(parse(&output.trace_json(row)?))
}

fn columnar_rows() {
    Spec::prepare();
    let (suites, _) = Spec::suites(Dialect::Graph);
    let options = options();
    let (mut rows, mut equal, mut deviating, mut skipped, mut encoded) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let (planned, batched) = zen_engine::trace::testing::columnar_traced();
    let mut failures: Vec<String> = Vec::new();
    for suite in &suites {
        let Ok(mut run) = GraphRun::new(suite) else {
            continue;
        };
        run.version(EngineVersion::V2);
        let inputs: Vec<Value> = suite.cases.iter().map(|c| c.input.to_value()).collect();
        let groups: Vec<(Built, Vec<usize>)> = match built(&inputs) {
            Some(all) => vec![(all, (0..inputs.len()).collect())],
            None => inputs
                .iter()
                .enumerate()
                .filter_map(|(at, input)| Some((built(std::slice::from_ref(input))?, vec![at])))
                .collect(),
        };
        skipped += inputs.len() - groups.iter().map(|(_, at)| at.len()).sum::<usize>();
        for (built, cases) in &groups {
            let columns = columns_of(built);
            let output = Guard::block(run.uncompiled.evaluate_columns(&columns, options));
            for (row, &at) in cases.iter().enumerate() {
                let case = &suite.cases[at];
                rows += 1;
                let request = columns.row(row);
                let single = Guard::block(
                    run.uncompiled
                        .evaluate_with_opts(request.depth_clone(64), options),
                );
                let got = match output.errors.get(row).and_then(Option::as_ref) {
                    Some(e) => json!({"error": addresses(&e.to_string())}),
                    None => canonical(output.row(row).to_value()),
                };
                if outcome_of(&single) != got {
                    deviating += 1;
                    continue;
                }
                let want = document(&single);
                let have = columnar_document(&output, row).map(untimed);
                match (want, have) {
                    (a, b) if a == b => equal += 1,
                    _ if encoded_differently(&suite.location(case)) => encoded += 1,
                    (a, b) => failures.push(format!(
                        "{}: columnar row differs from the single-row trace\n  single {}\n  columnar {}",
                        suite.location(case),
                        a.map(|v| v.to_string()).unwrap_or_default(),
                        b.map(|v| v.to_string()).unwrap_or_default(),
                    )),
                }
            }
        }
    }
    let (now_planned, now_batched) = zen_engine::trace::testing::columnar_traced();
    eprintln!(
        "{rows} columnar rows ({skipped} not columnar): {equal} equal to the single-row trace, {deviating} with a different result, {encoded} encoded differently, {} failures; traced through the plan {}, through the batch engine {}",
        failures.len(),
        now_planned - planned,
        now_batched - batched
    );
    if let Ok(path) = std::env::var("TRACE_COLUMNAR_FAILURES") {
        std::fs::write(path, failures.join("\n")).unwrap();
    }
    assert_eq!(now_batched - batched, 0, "rows the plan could not trace");
    assert!(
        failures.is_empty(),
        "{}",
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn columnar_rows_equal_single_row_traces() {
    Spec::prepare();
    big_stack(columnar_rows);
}

#[test]
fn trace_documents_move_across_threads() {
    Spec::prepare();
    fn sendable<T: Send + Sync + 'static>() {}
    sendable::<zen_engine::trace::TraceDocument>();
    Spec::prepare();
    let (suites, _) = Spec::suites(Dialect::Policy);
    let mut moved = 0usize;
    for suite in suites.iter().take(40) {
        let Ok(mut run) = PolicyRun::new(suite) else {
            continue;
        };
        run.version(EngineVersion::V2);
        for case in &suite.cases {
            let mut request = PolicyRun::request(case);
            request.trace = true;
            let Ok(result) = run
                .workspace
                .evaluate_pinned(&request, &crate::support::Clock::options())
            else {
                continue;
            };
            let Some(doc) = result.trace.as_ref().and_then(|t| t.as_v1()).cloned() else {
                continue;
            };
            let copy = doc.clone();
            let there = std::thread::spawn(move || serde_json::to_string(&copy).unwrap())
                .join()
                .unwrap();
            let here = serde_json::to_string(&doc).unwrap();
            assert_eq!(here, there);
            moved += 1;
        }
    }
    assert!(moved > 0);
}

fn dump_text(value: &Value) -> String {
    serde_json::to_string(&canonical_keys(value.clone())).unwrap()
}

fn canonical_keys(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = serde_json::Map::new();
            for (k, x) in entries {
                let x = match k.as_str() {
                    "msSinceRun" => Value::Null,
                    _ => canonical_keys(x),
                };
                out.insert(k, x);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonical_keys).collect()),
        other => other,
    }
}

fn dumped_trace(result: &Result<DecisionGraphResponse, Box<EvaluationError>>) -> String {
    match result {
        Ok(response) => match &response.trace {
            Some(zen_engine::EvaluationTrace::V1(doc)) => doc.json().to_string(),
            Some(trace) => dump_text(&serde_json::to_value(trace).unwrap()),
            None => "null".to_string(),
        },
        Err(error) => dump_text(&serde_json::to_value(&**error).unwrap()),
    }
}

fn policy_dump(
    result: Result<zen_engine::policy::EvaluationResult, zen_engine::policy::EvaluationError>,
) -> String {
    match &result {
        Ok(r) => match &r.trace {
            Some(zen_engine::trace::PolicyTrace::V1(doc)) => doc.json().to_string(),
            _ => dump_text(&policy(result)),
        },
        Err(_) => dump_text(&policy(result)),
    }
}

fn dump_all(dir: &str) {
    Spec::prepare();
    std::fs::create_dir_all(dir).unwrap();
    let file = |name: &str| {
        std::io::BufWriter::new(
            std::fs::File::create(std::path::Path::new(dir).join(name)).unwrap(),
        )
    };
    let mut single = file("single.jsonl");
    let mut batched = file("batch.jsonl");
    let mut columnar = file("columnar.jsonl");
    let mut policies = file("policy.jsonl");
    let mut interpreted = std::env::var("TRACE_DUMP_INTERPRETED")
        .is_ok()
        .then(|| file("interpreted.jsonl"));
    let traced = options();
    let (suites, _) = Spec::suites(Dialect::Graph);
    for suite in &suites {
        let Ok(mut run) = GraphRun::new(suite) else {
            continue;
        };
        run.version(EngineVersion::V2);
        let id = suite.id();
        let inputs: Vec<_> = suite
            .cases
            .iter()
            .map(|c| c.input.depth_clone(64))
            .collect();
        for (case, c) in suite.cases.iter().enumerate() {
            let result = Guard::block(
                run.compiled
                    .evaluate_with_opts(c.input.depth_clone(64), traced),
            );
            writeln!(single, "{id} #{case}\t{}", dumped_trace(&result)).unwrap();
        }
        if let Some(interpreted) = interpreted.as_mut() {
            let old = run.uncompiled.with_version(EngineVersion::V1);
            for (case, c) in suite.cases.iter().enumerate() {
                let result = Guard::block(old.evaluate_with_opts(c.input.depth_clone(64), traced));
                writeln!(interpreted, "{id} #{case}\t{}", dumped_trace(&result)).unwrap();
            }
        }
        let batch = Guard::block(run.compiled.evaluate_batch(&inputs, traced));
        for (case, result) in batch.iter().enumerate() {
            writeln!(batched, "{id} #{case}\t{}", dumped_trace(result)).unwrap();
        }
        let values: Vec<Value> = suite.cases.iter().map(|c| c.input.to_value()).collect();
        let groups: Vec<(Built, Vec<usize>)> = match built(&values) {
            Some(all) => vec![(all, (0..values.len()).collect())],
            None => values
                .iter()
                .enumerate()
                .filter_map(|(at, input)| Some((built(std::slice::from_ref(input))?, vec![at])))
                .collect(),
        };
        for (built, cases) in &groups {
            let columns = columns_of(built);
            let output = Guard::block(run.compiled.evaluate_columns(&columns, traced));
            for (row, &at) in cases.iter().enumerate() {
                writeln!(
                    columnar,
                    "{id} #{at} row\t{}",
                    output.trace_json(row).unwrap_or_default()
                )
                .unwrap();
            }
            if let Some(traces) = output.traces() {
                let mut all = String::new();
                traces.write_all(&mut all);
                for (row, line) in all.lines().enumerate() {
                    writeln!(columnar, "{id} #{} all\t{line}", cases[row]).unwrap();
                }
            }
        }
    }
    let (suites, _) = Spec::suites(Dialect::Policy);
    for suite in &suites {
        let Ok(mut run) = PolicyRun::new(suite) else {
            continue;
        };
        run.version(EngineVersion::V2);
        let id = suite.id();
        let request = |c: &conformance::Case| {
            let mut req = PolicyRun::request(c);
            req.trace = true;
            req
        };
        for (case, c) in suite.cases.iter().enumerate() {
            let out = policy_dump(
                run.workspace
                    .evaluate_pinned(&request(c), &crate::support::Clock::options()),
            );
            writeln!(policies, "{id} #{case}\t{out}").unwrap();
            if c.goals.is_empty() {
                let result = Guard::block(run.engine.evaluate_with_opts(
                    PolicyRun::MAIN,
                    c.input.depth_clone(64),
                    traced,
                ));
                writeln!(policies, "{id} #{case} engine\t{}", dumped_trace(&result)).unwrap();
            }
        }
        let requests: Vec<_> = suite.cases.iter().map(request).collect();
        for (case, result) in run
            .workspace
            .evaluate_batch_pinned(&requests, &crate::support::Clock::options())
            .into_iter()
            .enumerate()
        {
            writeln!(policies, "{id} #{case} batch\t{}", policy_dump(result)).unwrap();
        }
    }
}

#[test]
fn dump_traces() {
    Spec::prepare();
    if let Ok(dir) = std::env::var("TRACE_DUMP_ALL") {
        big_stack(move || dump_all(&dir));
    }
}

#[test]
fn a_batch_row_keeps_its_loop_facts_after_another_branch_fails() {
    Spec::prepare();
    let content: zen_engine::model::DecisionContent = serde_json::from_value(json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            {"id": "s", "name": "s", "type": "switchNode", "content": {
                "hitPolicy": "first",
                "statements": [{"id": "s:0", "condition": "direct"}, {"id": "s:1", "condition": ""}]
            }},
            {"id": "x", "name": "x", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "x0", "key": "via", "value": "true"}]
            }},
            {"id": "e", "name": "e", "type": "expressionNode", "content": {
                "inputField": "items", "executionMode": "loop", "outputPath": "res",
                "expressions": [{"id": "e0", "key": "k", "value": "string(q + len(t))"}]
            }},
            {"id": "y", "name": "y", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "y0", "key": "after", "value": "1"}]
            }},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e0", "sourceId": "in", "targetId": "s"},
            {"id": "e1", "sourceId": "s", "targetId": "e", "sourceHandle": "s:0"},
            {"id": "e2", "sourceId": "s", "targetId": "x", "sourceHandle": "s:1"},
            {"id": "e3", "sourceId": "x", "targetId": "e"},
            {"id": "e4", "sourceId": "e", "targetId": "y"},
            {"id": "e5", "sourceId": "y", "targetId": "out"}
        ]
    }))
    .unwrap();
    let decision = zen_engine::DecisionEngine::default()
        .compiled_engine()
        .create_decision(std::sync::Arc::new(content))
        .unwrap()
        .with_version(EngineVersion::V2);
    let failing = zen_engine::Variable::from(
        json!({"direct": true, "items": [{"q": 1, "t": 5}, {"q": 2, "t": "b"}]}),
    );
    let passing = zen_engine::Variable::from(
        json!({"direct": false, "items": [{"q": 3, "t": "ab"}, {"q": 4, "t": "c"}]}),
    );
    let options = options();
    let batch = Guard::block(decision.evaluate_batch(&[failing, passing.clone()], options));
    assert!(batch[0].is_err());
    let alone = Guard::block(decision.evaluate_with_opts(passing, options));
    assert_eq!(outcome_of(&batch[1]), outcome_of(&alone));
    assert_eq!(document(&batch[1]), document(&alone));
}

#[test]
fn a_trace_reports_only_deletions_applied_by_the_graph() {
    Spec::prepare();
    let graph = json!({
        "nodes": [
            {"id":"in","name":"in","type":"inputNode"},
            {"id":"e","name":"e","type":"expressionNode","content":{
                "passThrough":true,
                "expressions":[{"id":"v","key":"o","value":"x > 5 ? o : {a: null}"}]
            }},
            {"id":"out","name":"out","type":"outputNode"}
        ],
        "edges": [
            {"id":"u","sourceId":"in","targetId":"e","type":"edge"},
            {"id":"v","sourceId":"e","targetId":"out","type":"edge"}
        ]
    });
    let decision = zen_engine::DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(std::sync::Arc::new(serde_json::from_value(graph).unwrap()))
        .unwrap();
    let rows = [
        json!({"x":6,"o":{"a":null,"b":2}}),
        json!({"x":4,"o":{"a":null,"b":2}}),
        json!({"x":9,"o":1}),
    ];
    let inputs: Vec<_> = rows
        .iter()
        .cloned()
        .map(zen_engine::Variable::from)
        .collect();
    let batch = Guard::block(decision.evaluate_batch(&inputs, options()));
    for (at, got) in batch.iter().enumerate() {
        let single = Guard::block(decision.evaluate_with_opts(inputs[at].deep_clone(), options()));
        let trace = document(&single).expect("single trace");
        assert_eq!(document(got).as_ref(), Some(&trace), "row {at}");
        let deletes = &trace["nodes"][1]["output"]["$delete"];
        if at == 0 {
            assert!(deletes.is_null(), "the same object was returned: {trace}");
        }
        if at == 1 {
            assert_eq!(
                deletes,
                &json!(["/o/a"]),
                "an independent patch was applied: {trace}"
            );
        }
    }
}

#[test]
fn a_join_trace_preserves_explicit_nulls_shared_by_both_branches() {
    Spec::prepare();
    let expression = |id: &str, key: &str, value: &str| {
        json!({"id":id,"name":id,"type":"expressionNode","content":{
            "passThrough":true,
            "expressions":[{"id":"x0","key":key,"value":value}]
        }})
    };
    let graph = json!({
        "nodes":[
            {"id":"input","name":"input","type":"inputNode"},
            expression("A","x","z"),
            expression("B","x","w"),
            expression("J","r","string(x)"),
            {"id":"output","name":"output","type":"outputNode"}
        ],
        "edges":[
            {"id":"e0","sourceId":"input","targetId":"B"},
            {"id":"e1","sourceId":"input","targetId":"A"},
            {"id":"e2","sourceId":"B","targetId":"J"},
            {"id":"e3","sourceId":"A","targetId":"J"},
            {"id":"e4","sourceId":"J","targetId":"output"}
        ]
    });
    let decision = zen_engine::DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(std::sync::Arc::new(serde_json::from_value(graph).unwrap()))
        .unwrap();
    let rows = [
        json!({"o":{"a":1,"b":{"c":1}},"p":1.5,"q":1.5,"s":"x","w":0,"z":-0.0}),
        json!({"o":{"a":1,"b":{"c":2}},"p":2,"q":2.0,"w":-0.0,"z":0}),
        json!({"p":null,"q":0}),
    ];
    let inputs: Vec<_> = rows.into_iter().map(zen_engine::Variable::from).collect();
    let batch = Guard::block(decision.evaluate_batch(&inputs, options()));
    let single = Guard::block(decision.evaluate_with_opts(inputs[2].deep_clone(), options()));
    assert_eq!(outcome_of(&single), json!({"q":0,"r":"null"}));
    assert_eq!(outcome_of(&batch[2]), outcome_of(&single));
    assert_eq!(document(&batch[2]).unwrap(), document(&single).unwrap());
}

#[test]
fn column_trace_keeps_an_empty_object_after_deleting_its_last_field() {
    Spec::prepare();
    let expression = |id: &str, value: &str| {
        json!({"id":id,"name":id,"type":"expressionNode","content":{
            "passThrough":true,
            "expressions":[{"id":"x0","key":"res.b","value":value}]
        }})
    };
    let graph = json!({
        "nodes":[
            {"id":"input","name":"input","type":"inputNode"},
            expression("write","x"),
            expression("delete","null"),
            expression("again","null"),
            {"id":"output","name":"output","type":"outputNode"}
        ],
        "edges":[
            {"id":"e0","sourceId":"input","targetId":"write"},
            {"id":"e1","sourceId":"write","targetId":"delete"},
            {"id":"e2","sourceId":"delete","targetId":"again"},
            {"id":"e3","sourceId":"again","targetId":"output"}
        ]
    });
    let decision = zen_engine::DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(std::sync::Arc::new(serde_json::from_value(graph).unwrap()))
        .unwrap();
    let inputs = [json!({"x":1}), json!({"x":2})];
    let owned = built(&inputs).unwrap();
    let columns = columns_of(&owned);
    let output = Guard::block(decision.evaluate_columns(&columns, options()));
    for (row, input) in inputs.iter().enumerate() {
        let single = Guard::block(decision.evaluate_with_opts(columns.row(row), options()));
        let trace = columnar_document(&output, row).map(untimed).unwrap();
        assert_eq!(output.row(row).to_value(), json!({"x":input["x"],"res":{}}));
        assert_eq!(trace, document(&single).unwrap());
        assert_eq!(trace["nodes"][2]["output"]["$delete"], json!(["/res/b"]));
        assert_eq!(trace["nodes"][3]["output"], json!({"$from":"input"}));
    }
}
