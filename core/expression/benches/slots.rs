//! Run with cargo bench -p zen-expression --bench slots
use rust_decimal::Decimal;
use serde_json::json;
use std::hint::black_box;
use std::time::{Duration, Instant};
use zen_expression::lane::rows::ByRow;
use zen_expression::lane::{Column, Columns, Output, Program, Runner, View};
use zen_expression::{compile_expression, vm::VM, Scope, Variable};

fn median(mut f: impl FnMut()) -> f64 {
    for _ in 0..5 {
        f()
    }
    let mut samples = [0.; 5];
    for sample in &mut samples {
        let t = Instant::now();
        let mut n = 0;
        while t.elapsed() < Duration::from_millis(12) {
            for _ in 0..8 {
                f()
            }
            n += 8;
        }
        *sample = t.elapsed().as_nanos() as f64 / n as f64;
    }
    samples.sort_by(f64::total_cmp);
    samples[2]
}

fn main() {
    println!("case,rows,compile_ns,bind_ns,one_ns,batch_ns,column_ns,v1_ns,bind_one_ns,fresh_ns");
    for n in [1usize, 32, 512, 8192] {
        for (case, source) in [
            ("flat", "price * quantity + 1"),
            ("field", "price"),
            ("decimal", "price * quantity + 1"),
            ("repeated", "price * quantity + 1"),
            ("selected", "price * quantity + 1"),
            ("mixed", "price * quantity + 1"),
            ("nested", "sum(map(orders, #.price * #.quantity))"),
            ("nullable", "price * quantity + 1"),
            ("sparse", "price * quantity + 1"),
            ("dense_nulls", "price * quantity + 1"),
            ("hetero", "price * quantity + 1"),
            ("add", "price + quantity - 1"),
            (
                "prefix",
                "customer.price * customer.quantity + customer.price",
            ),
            ("double", "price + price"),
            ("shape", "type(orders)"),
            ("guard", "quantity > 2 ? price * quantity : 0"),
        ] {
            let price: Vec<_> = (0..n)
                .map(|i| if case == "repeated" { 8 } else { i as i64 + 1 })
                .collect();
            let qty: Vec<_> = (0..n)
                .map(|i| {
                    if case == "repeated" {
                        2
                    } else {
                        (i % 7 + 1) as i64
                    }
                })
                .collect();
            let decimals: Vec<_> = price.iter().map(|i| Decimal::new(*i, 2)).collect();
            let mixed: Vec<_> = price
                .iter()
                .map(|i| {
                    if i % match case {
                        "sparse" => 509,
                        "dense_nulls" => 2,
                        _ => 31,
                    } == 0
                    {
                        Variable::Null
                    } else {
                        Variable::Number((*i).into())
                    }
                })
                .collect();
            let valid: Vec<_> = mixed.iter().map(|v| !matches!(v, Variable::Null)).collect();
            let hetero: Vec<_> = price
                .iter()
                .map(|&p| match p % 11 {
                    0 => Variable::Null,
                    1 => Variable::Bool(false),
                    2 => Variable::String("3".into()),
                    3 => Variable::empty_object(),
                    _ => Variable::Number(p.into()),
                })
                .collect();
            let offsets: Vec<_> = (0..=n).map(|i| 4 * i).collect();
            let p: Vec<_> = (1..=(4 * n) as i64).collect();
            let q = vec![2i64; n * 4];
            let select: Vec<_> = (0..n).map(|i| n - 1 - (i / 2)).collect();
            let rows: Vec<_> = (0..n)
                .map(|i| {
                    if matches!(case, "nested" | "shape") {
                        let orders: Vec<_> = (i * 4..i * 4 + 4)
                            .map(|j| json!({"price":p[j],"quantity":q[j]}))
                            .collect();
                        return Variable::from(json!({"orders":orders}));
                    }
                    let i = if case == "selected" { select[i] } else { i };
                    let v = Variable::from(json!({"price":price[i],"quantity":qty[i]}));
                    if case == "prefix" {
                        return Variable::from(
                            json!({"customer":{"price":price[i],"quantity":qty[i]}}),
                        );
                    }
                    if case == "hetero" {
                        v.dot_insert("price", hetero[i].clone());
                    }
                    if matches!(case, "mixed" | "nullable" | "sparse" | "dense_nulls") {
                        v.dot_insert("price", mixed[i].clone());
                    }
                    if case == "decimal" {
                        v.dot_insert("price", Variable::Number(decimals[i]));
                    }
                    v
                })
                .collect();
            let scopes: Vec<_> = rows.iter().cloned().map(Scope::new).collect();
            let size = n as f64;
            let expression = compile_expression(source).unwrap();
            let mut vm = VM::new();
            let v1 = median(|| {
                for scope in &scopes {
                    black_box(expression.evaluate_with_scope(scope, &mut vm).is_ok());
                }
            }) / size;
            let children = Columns::new(p.len())
                .with("price", Column::I64(&p))
                .with("quantity", Column::I64(&q));
            let child = Column::Struct(&children);
            let prices = Column::I64(&price);
            let column = match case {
                "nullable" | "sparse" | "dense_nulls" => Column::Nullable(&prices, &valid),
                "hetero" => Column::Any(&hetero),
                "decimal" => Column::Decimal(&decimals),
                "mixed" => Column::Any(&mixed),
                _ => Column::I64(&price),
            };
            let customer = Columns::new(n)
                .with("price", prices)
                .with("quantity", Column::I64(&qty));
            let cols = Columns::new(n)
                .with("price", column)
                .with("quantity", Column::I64(&qty))
                .with("orders", Column::List(&offsets, &child));
            let cols = if case == "prefix" {
                Columns::new(n).with("customer", Column::Struct(&customer))
            } else {
                cols
            };
            let view = if case == "selected" {
                View::from(&cols).select(&select)
            } else {
                View::from(&cols)
            };
            let compile = median(|| {
                black_box(Program::standard(black_box(source)).unwrap());
            });
            let prog = Program::standard(source).unwrap();
            let bind = median(|| {
                black_box(prog.bind(black_box(view)));
            });
            let mut runner = Runner::new();
            let mut out = Output::new();
            let singles: Vec<_> = rows.iter().map(|row| prog.bind(row)).collect();
            let records = prog.bind(&rows);
            let bound = prog.bind(view);
            let expected: Vec<_> = rows
                .iter()
                .map(|row| expression.evaluate(row.clone()).map_err(|e| e.to_string()))
                .collect();
            for (i, single) in singles.iter().enumerate() {
                let actual = runner
                    .one(single)
                    .map(|v| v.materialize())
                    .map_err(|e| e.to_string());
                assert_eq!(actual, expected[i], "single {case} at {i}");
            }
            for binding in [&records, &bound] {
                runner.run(binding, &mut out);
                assert_eq!(out.len(), n);
                for (i, want) in expected.iter().enumerate() {
                    let actual = runner
                        .error(i)
                        .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string()));
                    assert_eq!(&actual, want, "{case} at {i}");
                }
            }
            let bind_one = median(|| {
                for row in &rows {
                    black_box(runner.one(&prog.bind(row)).is_ok());
                }
            }) / size;
            let one = median(|| {
                for binding in &singles {
                    black_box(runner.one(binding).is_ok());
                }
            }) / size;
            let batch = median(|| {
                runner.run(&records, &mut out);
                black_box(&out);
            }) / size;
            let column = median(|| {
                runner.run(&bound, &mut out);
                black_box(&out);
            }) / size;
            // A compiled expression, one new binding, and no retained buffers.
            let fresh = median(|| {
                let mut result = Output::new();
                let mut fresh_runner = Runner::new();
                fresh_runner.run(&prog.bind(black_box(view)), &mut result);
                black_box((&fresh_runner, &result));
            }) / size;
            println!("{case},{n},{compile:.1},{bind:.1},{one:.2},{batch:.2},{column:.3},{v1:.2},{bind_one:.2},{fresh:.2}");
        }
    }
}
