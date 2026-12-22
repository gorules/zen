//! cargo bench --locked -p zen-engine --bench compiled
use serde_json::{json, Value};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};
use zen_engine::{
    compiled::{Column, Columns, View},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine, EvaluationOptions,
};
struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
// SAFETY: both calls forward the unchanged pointer and layout to System.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) }
    }
}
#[global_allocator]
static GLOBAL: Counting = Counting;
fn graph(call: Option<&str>, each: bool) -> Value {
    let (kind, mut content) = if let Some(key) = call {
        ("decisionNode", json!({"key":key}))
    } else {
        (
            "expressionNode",
            json!({"expressions":[{"id":"x","key":"total","value":"price * qty"}]}),
        )
    };
    if each {
        content["inputField"] = json!("items");
        content["executionMode"] = json!("loop");
        content["outputPath"] = json!("items")
    }
    json!({"nodes":[{"id":"i","name":"i","type":"inputNode"},{"id":"op","name":"op","type":kind,"content":content},{"id":"o","name":"o","type":"outputNode"}],"edges":[{"id":"a","sourceId":"i","targetId":"op"},{"id":"b","sourceId":"op","targetId":"o"}]})
}
fn workload(depth: usize, child: bool) -> DecisionEngine {
    let loader = Arc::new(MemoryLoader::default());
    let add = |key: &str, v| loader.add(key, serde_json::from_value::<DecisionContent>(v).unwrap());
    if depth == 3 {
        let base = json!({"blocks":[{"id":"dm","type":"dataModel","props":{"data":{"name":"order","properties":[{"id":"p","name":"price","type":"number","optional":false,"array":false},{"id":"q","name":"qty","type":"number","optional":false,"array":false}]}}},{"id":"x","type":"expression","props":{"data":{"key":"order.total","value":"order.price * order.qty"}}}]});
        let mut main = if child {
            add("base", base);
            json!({"imports":["base"],"blocks":[]})
        } else {
            base
        };
        main["blocks"].as_array_mut().unwrap().push(json!({"id":"y","type":"expression","props":{"data":{"key":"order.net","value":"order.total - 1"}}}));
        add("main", main);
    } else {
        add("leaf", graph(None, false));
        let body = graph(child.then_some("leaf"), depth > 0);
        if depth == 2 {
            add("inner", body);
            add("main", graph(Some("inner"), true))
        } else {
            add("main", body)
        }
    }
    DecisionEngine::default().with_loader(loader)
}
fn sample(mut f: impl FnMut()) -> f64 {
    let mut times = [0.; 5];
    for t in &mut times {
        let start = Instant::now();
        let mut count = 0;
        while count < 2 || start.elapsed().as_millis() < 8 {
            f();
            count += 1
        }
        *t = start.elapsed().as_nanos() as f64 / count as f64;
    }
    times.sort_by(f64::total_cmp);
    times[2]
}
fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    if let Ok(kind) = std::env::var("ZEN_HOST_BENCH") {
        return host_bench(&rt, kind == "js");
    }
    if std::env::var_os("ZEN_RANGE_BENCH").is_some() {
        switches(&rt);
        return;
    }
    repeats(&rt);
    if std::env::var_os("ZEN_SWITCH_BENCH").is_some() {
        switches(&rt);
        return;
    }
    println!("case,child,rows,trace,prepare_ns,run_ns_row,materialize_ns_row,e2e_ns_row,v1_ns_row,allocs_run,widths");
    for depth in 0..=3 {
        for child in [false, true] {
            let engine = workload(depth, child);
            let prep = sample(|| {
                black_box(rt.block_on(engine.prepare("main", &[])).unwrap());
            });
            let p = rt.block_on(engine.prepare("main", &[])).unwrap();
            for n in [1, 512, 1024] {
                let leaves = if depth == 3 { n } else { n << depth };
                let price: Vec<i64> = (1..=leaves as i64).collect();
                let qty = vec![2; leaves];
                let flat = Columns::new(leaves)
                    .with("price", Column::I64(&price))
                    .with("qty", Column::I64(&qty));
                let items = Column::Struct(&flat);
                let offsets: Vec<_> = (0..=leaves / 2).map(|i| i * 2).collect();
                let inner = Columns::new(leaves / 2).with("items", Column::List(&offsets, &items));
                let nested = Column::Struct(&inner);
                let outer = Columns::new(n).with(
                    "items",
                    Column::List(&offsets[..=n.min(leaves / 2)], &nested),
                );
                let order = Columns::new(n).with("order", items);
                let view = View::from(match depth {
                    0 => &flat,
                    1 => &inner,
                    2 => &outer,
                    _ => &order,
                });
                let inputs: Vec<_> = (0..n).map(|i| view.at(i).materialize()).collect();
                for trace in [false, true] {
                    let opts = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let mut run = p.session();
                    run.enable_diagnostics(true);
                    rt.block_on(run.run(view, opts));
                    let widths = run.diagnostics().unwrap().widths.clone();
                    for (i, v) in inputs.iter().enumerate() {
                        let expected = rt
                            .block_on(engine.evaluate_with_opts("main", v.deep_clone(), opts))
                            .unwrap()
                            .result;
                        assert_eq!(json!(run.result(i).unwrap()), json!(expected));
                    }
                    run.enable_diagnostics(false);
                    let warm = sample(|| {
                        rt.block_on(run.run(view, opts));
                        black_box(run.output());
                    });
                    let before = ALLOCS.load(Ordering::Relaxed);
                    rt.block_on(run.run(view, opts));
                    let allocs = ALLOCS.load(Ordering::Relaxed) - before;
                    let emit = |run: &zen_engine::compiled::Session<'_>| {
                        for i in 0..n {
                            black_box(run.result(i).unwrap());
                            if let Some(t) = run.trace(i) {
                                black_box(serde_json::to_vec(t).unwrap());
                            }
                        }
                    };
                    let mat = sample(|| emit(&run));
                    let total = sample(|| {
                        let plan = rt.block_on(engine.prepare("main", &[])).unwrap();
                        let mut fresh = plan.session();
                        rt.block_on(fresh.run(view, opts));
                        emit(&fresh);
                    });
                    let v1 = sample(|| {
                        for input in &inputs {
                            let r = rt
                                .block_on(engine.evaluate_with_opts("main", input.clone(), opts))
                                .unwrap();
                            if trace {
                                black_box(serde_json::to_vec(&r.trace).unwrap());
                            }
                            black_box(r);
                        }
                    });
                    let denom = n as f64;
                    println!("{},{child},{n},{trace},{prep:.1},{:.2},{:.2},{:.2},{:.2},{allocs},\"{widths:?}\"",["flat","loop","nested","policy"][depth],warm/denom,mat/denom,total/denom,v1/denom)
                }
            }
        }
    }
}

fn repeats(rt: &tokio::runtime::Runtime) {
    for (name, kind, content) in [
        (
            "predicates",
            "decisionTableNode",
            json!({"hitPolicy":"first","inputs":[{"id":"i"}],"outputs":[{"id":"v","field":"v"}],"rules":(0..2000).map(|i|json!({"_id":format!("r{i}"),"i":"x > 0","v":"7"})).collect::<Vec<_>>()}),
        ),
        (
            "changing",
            "expressionNode",
            json!({"expressions":(0..480).map(|i|json!({"id":format!("a{i}"),"key":"c","value":if i%2==0{"($.c ?? 0) + 1"}else{"($.c ?? 0) + 2"}})).collect::<Vec<_>>()}),
        ),
    ] {
        let mut m = graph(None, false);
        m["nodes"][1]["type"] = json!(kind);
        m["nodes"][1]["content"] = content;
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "main",
            serde_json::from_value::<DecisionContent>(m).unwrap(),
        );
        let engine = DecisionEngine::default().with_loader(loader);
        let prep = sample(|| {
            black_box(rt.block_on(engine.prepare("main", &[])).unwrap());
        });
        let p = rt.block_on(engine.prepare("main", &[])).unwrap();
        for n in [1, 512, 1024] {
            let x = vec![0; n];
            let data = Columns::new(n).with("x", Column::I64(&x));
            let mut run = p.session();
            run.enable_diagnostics(true);
            rt.block_on(run.run(&data, Default::default()));
            assert_eq!(
                json!(run.result(n - 1).unwrap()),
                if name == "changing" {
                    json!({"c":720})
                } else {
                    json!({})
                }
            );
            let d = run.diagnostics().unwrap();
            let (count, reused, skips) = (d.widths.len(), d.reused_tests, d.skipped_rules);
            let compatible = d
                .submissions
                .iter()
                .enumerate()
                .filter(|(i, s)| {
                    !s.ordered
                        && d.submissions[..*i]
                            .iter()
                            .any(|t| s.domain == t.domain && s.id == t.id && s.reads == t.reads)
                })
                .count();
            run.enable_diagnostics(false);
            let warm = sample(|| {
                rt.block_on(run.run(&data, Default::default()));
                black_box(run.output());
            });
            println!(
                "repeat,{name},{n},{},{},{prep:.0},{:.1},{count},{reused},{compatible},{skips}",
                p.expression_sites(),
                p.unique_expressions(),
                warm / n as f64
            )
        }
    }
}
fn switches(rt: &tokio::runtime::Runtime) {
    println!("shape,rules,load,rows,prepare_ns,run_ns_row,emit_ns_row,e2e_ns_row,allocs,checks,candidates,submissions,total_width,min_width,max_width,exceptional,lookups,trace_cells");
    let sizes = std::env::var_os("ZEN_RANGE_BENCH").is_some();
    let shapes = if sizes {
        [1, 2, 4, 8, 16, 128]
            .into_iter()
            .flat_map(|n| {
                [
                    ("constant", n),
                    ("range", n),
                    ("irregular", n),
                    ("route", n),
                    ("policyTrace", n),
                ]
            })
            .collect::<Vec<_>>()
    } else {
        vec![
            ("constant", 512),
            ("computed", 512),
            ("sparse", 512),
            ("route", 512),
            ("constant", 4),
            ("route", 4),
            ("policyTable", 128),
            ("policyMatch", 128),
        ]
    };
    for (shape, len) in shapes {
        let step = if shape == "sparse" { 100003 } else { 1 };
        let policy = shape.starts_with("policy");
        let field = if policy { "order.x" } else { "x" };
        let result = if policy { "order.v" } else { "v" };
        let value = |i: usize| {
            if shape == "computed" {
                "x + 1".to_string()
            } else {
                (i + 1).to_string()
            }
        };
        let mut main = graph(None, false);
        let condition = |i: usize| {
            if matches!(shape, "range" | "irregular" | "policyTrace") {
                format!("[{i}..{})", i + 1)
            } else {
                (i * step).to_string()
            }
        };
        let table = || json!({"hitPolicy":"first","inputs":[{"id":"i","field":field}],"outputs":[{"id":"v","field":result}],"rules":(0..len).map(|i|json!({"_id":format!("r{i}"),"i":condition(i),"v":value(i)})).collect::<Vec<_>>()});
        if policy {
            let block = if shape == "policyMatch" {
                json!({"id":"t","type":"match","props":{"data":{"key":result,"arms":(0..len).map(|i|json!({"id":format!("a{i}"),"condition":format!("{field} == {i}"),"value":value(i)})).chain([json!({"id":"default","condition":"","value":"0"})]).collect::<Vec<_>>()}}})
            } else {
                json!({"id":"t","type":"decisionTable","props":{"data":table()}})
            };
            main = json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"order","scope":"entity","properties":[{"name":"x","id":"x","type":"number","optional":false,"array":false}]}}},block]});
        } else if shape == "route" {
            main["nodes"][1] = json!({"id":"op","name":"op","type":"switchNode","content":{"hitPolicy":"first","statements":(0..len).map(|i|json!({"id":format!("s{i}"),"condition":format!("x == {i}")})).collect::<Vec<_>>()}});
            let nodes = main["nodes"].as_array_mut().unwrap();
            for k in 0..len.min(2) {
                nodes.push(json!({"id":format!("b{k}"),"name":format!("b{k}"),"type":"expressionNode","content":{"expressions":[{"id":"e","key":"v","value":format!("x + {k}")}]}}));
            }
            let edges = main["edges"].as_array_mut().unwrap();
            edges.truncate(1);
            for i in 0..len {
                edges.push(json!({"id":format!("r{i}"),"sourceId":"op","targetId":format!("b{}",i%2),"sourceHandle":format!("s{i}")}));
            }
            for i in 0..len.min(2) {
                edges.push(json!({"id":format!("e{i}"),"sourceId":format!("b{i}"),"targetId":"o"}));
            }
        } else {
            main["nodes"][1]["type"] = json!("decisionTableNode");
            main["nodes"][1]["content"] = table();
        }
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "main",
            serde_json::from_value::<DecisionContent>(main).unwrap(),
        );
        let engine = DecisionEngine::default().with_loader(loader);
        let p = rt.block_on(engine.prepare("main", &[])).unwrap();
        let prep = sample(|| {
            black_box(rt.block_on(engine.prepare("main", &[])).unwrap());
        });
        let opts = EvaluationOptions {
            trace: shape == "policyTrace",
            ..Default::default()
        };
        for &load in if sizes {
            &["mixed"][..]
        } else {
            &["hit", "miss", "mixed"][..]
        } {
            for n in [1, 512, 1024] {
                let x: Vec<_> = (0..n)
                    .map(|r| {
                        if load == "miss" || load == "mixed" && r % 3 == 1 {
                            -1i64
                        } else {
                            ((len - 1 - r % len) * step) as i64
                        }
                    })
                    .collect();
                let exceptional = shape == "irregular";
                let mut irregular: Vec<_> = x.iter().map(|v| json!(v)).collect();
                if exceptional {
                    irregular[n / 2] = json!("bad")
                }
                let fields = Columns::new(n).with(
                    "x",
                    if exceptional {
                        Column::Json(&irregular)
                    } else {
                        Column::I64(&x)
                    },
                );
                let order = Columns::new(n).with("order", Column::Struct(&fields));
                let view = View::from(if policy { &order } else { &fields });
                let mut run = p.session();
                run.enable_diagnostics(true);
                rt.block_on(run.run(view, opts));
                let d = run.diagnostics().unwrap().clone();
                for (r, &key) in x.iter().enumerate() {
                    let v = run.result(r).unwrap();
                    let expected = if exceptional && r == n / 2 {
                        Value::Null
                    } else if key < 0 && shape == "policyMatch" {
                        json!(0)
                    } else if key < 0 {
                        Value::Null
                    } else if shape == "route" {
                        json!(key + key % 2)
                    } else {
                        json!(key / step as i64 + 1)
                    };
                    assert_eq!(json!(v.dot(result)), expected, "{shape}/{load} row {r}");
                }
                run.enable_diagnostics(false);
                let warm = sample(|| {
                    rt.block_on(run.run(view, opts));
                    black_box(run.output());
                });
                let before = ALLOCS.load(Ordering::Relaxed);
                rt.block_on(run.run(view, opts));
                let allocs = ALLOCS.load(Ordering::Relaxed) - before;
                let emit = sample(|| {
                    for r in 0..n {
                        black_box(run.result(r).unwrap());
                        if opts.trace {
                            black_box(run.trace(r).unwrap().document(false));
                        }
                    }
                });
                let e2e = sample(|| {
                    let plan = rt.block_on(engine.prepare("main", &[])).unwrap();
                    let mut fresh = plan.session();
                    rt.block_on(fresh.run(view, opts));
                    for r in 0..n {
                        black_box(fresh.result(r).unwrap());
                        if opts.trace {
                            black_box(fresh.trace(r).unwrap().document(false));
                        }
                    }
                });
                let denom = n as f64;
                println!("{shape},{len},{load},{n},{prep:.0},{:.2},{:.2},{:.2},{allocs},{},{},{},{},{},{},{},{},{}",warm/denom,emit/denom,e2e/denom,d.rule_checks,d.candidates,d.widths.len(),d.widths.iter().sum::<usize>(),d.widths.iter().min().unwrap_or(&0),d.widths.iter().max().unwrap_or(&0),d.exceptional,d.lookups,d.trace_cells);
            }
        }
    }
}

#[derive(Debug)]
struct Echo;
impl zen_engine::nodes::custom::CustomNodeAdapter for Echo {
    fn handle(
        &self,
        req: zen_engine::nodes::custom::CustomNodeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = zen_engine::nodes::NodeResult> + '_>>
    {
        Box::pin(async move {
            Ok(zen_engine::nodes::NodeResponse {
                output: req.input,
                trace_data: None,
            })
        })
    }
}
fn host_bench(rt: &tokio::runtime::Runtime, js: bool) {
    let modes: &[&str] = if js {
        &["sync", "async", "loop", "stateful", "locals", "mixed"]
    } else {
        &["one", "two"]
    };
    println!("mode,rows,trace,prepare_ns,run_ns_row,emit_ns_row,e2e_ns_row,allocs,submissions,min_width,max_width,records,histories,hosts,runtimes,contexts,modules,handlers,wrappers,fresh_ns_row,bytecode_loads,isolated_rows");
    for &mode in modes {
        let source = match mode {
            "locals"=>"export const handler = async input => { const unit = input.v ?? 0; return { v: unit > 1 ? unit + 1 : 0 }; };",
            "mixed"=>"export const handler = input => ({v:input.v * 1 + 1});",
            "async" => "export const handler = async (input) => ({ v: input.v + 1 });",
            "stateful" => {
                "let count = 0; export const handler = (input) => ({ v: input.v + (++count) });"
            }
            _ => "export const handler = (input) => ({ v: input.v + 1 });",
        };
        let mut nodes = vec![
            json!({"id":"i","name":"i","type":"inputNode"}),
            json!({"id":"a","name":"a","type":"expressionNode","content":{"expressions":[{"id":"x","key":"v","value":"x+1"}]}}),
        ];
        if mode == "mixed" {
            nodes[1]["content"]["expressions"][0]["value"] = json!("x")
        }
        for &id in if mode == "two" {
            &["A", "B"][..]
        } else {
            &["A"][..]
        } {
            nodes.push(if js {
                json!({"id":id,"name":id,"type":"functionNode","content":{"source":source}})
            } else {
                json!({"id":id,"name":id,"type":"customNode","content":{"kind":"echo","config":{}}})
            });
        }
        nodes.extend([json!({"id":"b","name":"b","type":"expressionNode","content":{"expressions":[{"id":"v","key":"total","value":"v*2"}]}}),json!({"id":"o","name":"o","type":"outputNode"})]);
        let edges: Vec<_> = nodes
            .windows(2)
            .map(|a| json!({"id":a[0]["id"],"sourceId":a[0]["id"],"targetId":a[1]["id"]}))
            .collect();
        let loader = Arc::new(MemoryLoader::default());
        let add =
            |key: &str, v| loader.add(key, serde_json::from_value::<DecisionContent>(v).unwrap());
        let body = json!({"nodes":nodes,"edges":edges});
        if mode == "loop" {
            add("leaf", body);
            add("main", graph(Some("leaf"), true))
        } else {
            add("main", body)
        }
        let engine = DecisionEngine::default()
            .with_loader(loader)
            .with_adapter(Arc::new(Echo));
        let p = rt.block_on(engine.prepare("main", &[])).unwrap();
        let prep = sample(|| {
            black_box(rt.block_on(engine.prepare("main", &[])).unwrap());
        });
        for n in [1usize, 512, 1024] {
            let x = vec![2i64; 4 * n];
            let mut mixed = vec![json!(3); n];
            mixed[n / 2] = json!([]);
            let batch = Columns::new(n).with(
                "x",
                if mode == "mixed" {
                    Column::Json(&mixed)
                } else {
                    Column::I64(&x[..n])
                },
            );
            let items = Columns::new(4 * n).with("x", Column::I64(&x));
            let item = Column::Struct(&items);
            let offsets: Vec<_> = (0..=n).map(|i| 4 * i).collect();
            let parents = Columns::new(n).with("items", Column::List(&offsets, &item));
            let data = if mode == "loop" { &parents } else { &batch };
            for trace in [false, true] {
                let opts = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let mut run = p.session();
                run.enable_diagnostics(true);
                rt.block_on(run.run(data, opts));
                let d = run.diagnostics().unwrap().clone();
                let result = json!(run.result(n - 1).unwrap());
                assert_eq!(
                    if mode == "loop" {
                        &result["items"][3]["total"]
                    } else {
                        &result["total"]
                    },
                    if mode == "mixed" && n == 1 {
                        2
                    } else if js {
                        8
                    } else {
                        6
                    }
                );
                run.enable_diagnostics(false);
                let warm = sample(|| {
                    rt.block_on(run.run(data, opts));
                    black_box(run.output());
                });
                ALLOCS.store(0, Ordering::Relaxed);
                rt.block_on(run.run(data, opts));
                let allocs = ALLOCS.load(Ordering::Relaxed);
                let emit = |run: &zen_engine::compiled::Session| {
                    for r in 0..n {
                        black_box(run.result(r).unwrap());
                        if trace {
                            black_box(run.trace(r).unwrap().document(false));
                        }
                    }
                };
                if mode == "mixed" {
                    assert_eq!(json!(run.result(n / 2).unwrap())["total"], 2)
                }
                let fresh = sample(|| {
                    let mut r = p.session();
                    rt.block_on(r.run(data, opts));
                    black_box(r.output());
                });
                let mat = sample(|| emit(&run));
                let all = sample(|| {
                    let p = rt.block_on(engine.prepare("main", &[])).unwrap();
                    let mut run = p.session();
                    rt.block_on(run.run(data, opts));
                    emit(&run)
                });
                let denom = n as f64;
                println!("{mode},{n},{trace},{prep:.0},{:.2},{:.2},{:.2},{allocs},{},{},{},{},{},{},{},{},{},{},{},{:.2},{},{}",warm/denom,mat/denom,all/denom,d.widths.len(),d.widths.iter().min().unwrap_or(&0),d.widths.iter().max().unwrap_or(&0),d.records,d.histories,d.hosts,d.runtimes,d.contexts,d.modules,d.handlers,d.wrappers,fresh/denom,d.bytecode_loads,d.isolated_rows)
            }
        }
    }
}
