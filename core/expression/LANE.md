# Lane expression VM

Lane runs alongside the existing VM. All examples use `zen_expression::lane`, which re-exports the shared `zen_types::view` types.

## Compile and link

`Program::standard` and `Program::unary` own the instructions and ordered dependency metadata. A binding borrows a program. Create another binding to change input type, layout or selection. The program never owns input buffers or a specialized copy of its code.

```rust
use zen_expression::lane::{Column, Program, Runner, Slots, Storage};

fn example() -> Result<(), zen_expression::IsolateError> {
    let line = Program::standard("customer.price * customer.quantity")?;
    let quote = Program::standard("customer.total + customer.price")?;

    let mut slots = Slots::new();
    let a = slots.link(line.slots());
    let b = slots.link(quote.slots());
    let price = slots.intern("customer.price");
    let qty = slots.intern("customer.quantity");
    let total = slots.intern("customer.total");
    let result = slots.intern("quote");

    let mut data = Storage::new(&slots, 2);
    data.bind(price, Column::I64(&[3, 5]));
    data.bind(qty, Column::I64(&[2, 4]));
    let mut vm = Runner::new();
    let mut out = data.buffer();
    vm.run(&line.link(&a, &data), &mut out);
    data.set(total, out);
    assert!((0..data.len()).all(|i| vm.error(i).is_none()));
    let mut out = data.buffer();
    vm.run(&quote.link(&b, &data), &mut out);
    data.set(result, out);
    assert!((0..data.len()).all(|i| vm.error(i).is_none()));
    assert!(matches!(data.column(result), Some(Column::I64([9, 25]))));
    Ok(())
}
```

- `program.dependencies()` records source evaluation order. `reads()` and `writes()` filter this slice. Each dependency carries its lexical scope, conditionality, preceding store count and original-root flag. A version is a conservative ordering marker. A guarded store may never execute.
- Index a mapping with a local `Slot` to obtain its enclosing address. `link_at(scope, program.slots())` rebases the outer scope. Lexical item scopes get fresh addresses. Use `field(parent, key)` for literal keys containing dots and `element(parent, index)` for array positions. Dynamic accesses retain their base and key dependencies.
- Bind `$` for unary programs. `Storage::set` publishes the result after the run has consumed all inputs, even when an address overlaps. Assignments inside an expression are local. Read `Runner::error(i)` before reusing the runner. Errors are indexed by logical row and do not automatically stop the next program.
- For ordinary inputs use `program.bind(View::from(&input))` then `runner.one(&bound)` or `runner.run(&bound, &mut output)`. Use `program.link(&mapping, &storage)` to bind caller slots without publishing. `program.evaluate(&input)` materializes one result.
- `View::from(&output)` borrows the result. A selection addresses physical rows and preserves duplicates. Invalid indices yield missing cells. `ValueRef::materialize()` converts missing to language null. Short columns and optional ancestors use checked projection.

## Execution boundaries

Dense integer addition, subtraction and multiplication use exact-length slices. An overflow reduction triggers a check of the original numeric operands and decimal widening only for rows that need it. The dynamic integer guard accepts only exactly representable scale-zero values. Incompatible cells use the language operation and retain their own result in the overlay. `Column::Decimal` and actual decimal arithmetic use rust_decimal 1.43.0 with the same checked operations as scalar execution. Input validity, branch selection and errors have distinct representations. Only the first error for each logical row is retained.

The integer kernels can compute over initialized physical buffers under a presence or validity mask. They inspect masks in groups of 16 and handle the tail. Only active exceptional rows need the language operation. No expression or effect is replayed. Nested masks use guarded reads. The runner records failing logical indices during execution and visits that list for publication and reset. An exception index can still require zero-initializing storage through the last exceptional row. Reading an existing overlay can also traverse that index.

`Output::column()` and `View::from(&output)` include exceptions. Consumers matching column variants should handle `Column::Overlay` through `at(i)`. A consumer using `Output::base()` must check `exception(i)` before reading a physical cell. A masked fault exports as missing. The runner owns its diagnostic until the next evaluation.

Record projections check key positions on every row. Adjacent identical reads can share a register. Complete one-level parent projections can be reused within a run. A dynamic column is checked as it is read. Assignments and time or random calls retain ordered execution. The shared registry supplies signatures and scalar implementations.

Independent `sum(map(...))` bodies borrow complete contiguous child buffers when possible. Record batches and selected lists gather item handles in logical order and reuse the same child block and segmented reduction. Inactive and faulted parents contribute no items. Correlated closures use the block interpreter and reusable item scopes. Escaping containers, overlapping alias mutations, whole patched parents and some registry arguments still require materialization.

## Paired expression measurements

The baseline is the verified snapshot that became `fab877f5`. The targeted lockfile update keeps the existing `rust_decimal = "1"` requirement and features. All three builds ran the same `benches/slots.rs` on Apple M4, arm64, rustc 1.98.1 with LTO, one codegen unit and symbols retained. The command is `CARGO_PROFILE_BENCH_STRIP=none cargo bench --locked -p zen-expression --bench slots`.

- A uses the checkpoint with rust_decimal 1.42.0.
- B uses identical checkpoint source with rust_decimal 1.43.0.
- C uses `d60c0563` with rust_decimal 1.43.0.

The execution order was A, B, C, C, B, A. Each process takes the median of five samples of at least 12 ms after warmup. Figures average the two process medians per build. Small differences are sensitive to run variation. In the tables, each pair shows **A → C**. Triples show **A → B → C**, so the dependency-only comparison is A to B and the Lane comparison at the same crate version is B to C. Earlier measurements against `afcdfe00` and `753a5609` are in `git show fab877f5:core/expression/LANE.md`.

Flat uses varying integer prices. Repeated uses equal values in distinct records. Mixed uses `Column::Any` with every 31st price null. Nullable uses the same nulls over integers. Sparse and dense_nulls invalidate every 509th and every second integer respectively. With fewer rows than the period these cases contain no invalid row. Hetero includes numbers, strings, booleans, nulls and objects. Decimal prices use scale two. Selected repeats reversed physical indices in columns and uses the corresponding logical records in row modes. Nested sums four items per parent. Guard evaluates `quantity > 2 ? price * quantity : 0`. Prefix reads two fields under `customer` and reads price twice. Double adds price to itself. Shape evaluates `type(orders)`.

### Warm column execution in ns/row

All modes use the original input representation. There is no batch scan or conversion step before execution. Numeric guards and selected gathers are included in the timings. Every single, record batch and column result is checked against V1 by logical row for value or error. Input creation, validation and explicit output materialization are outside the timers.

| Case | 1, A → C | 32, A → C | 512, A → B → C | 8,192, A → B → C |
|---|---:|---:|---:|---:|
| field | 16.648 → 16.032 | 0.637 → 0.595 | 0.114 → 0.116 → 0.114 | 0.072 → 0.082 → 0.084 |
| flat | 43.691 → 46.024 | 1.908 → 1.980 | 0.642 → 0.649 → 0.678 | 0.570 → 0.569 → 0.594 |
| repeated | 43.642 → 46.685 | 1.865 → 1.927 | 0.643 → 0.647 → 0.671 | 0.569 → 0.582 → 0.583 |
| double | 29.617 → 30.727 | 1.099 → 1.151 | 0.217 → 0.213 → 0.217 | 0.161 → 0.161 → 0.161 |
| add | 43.669 → 45.731 | 1.707 → 1.792 | 0.398 → 0.402 → 0.407 | 0.374 → 0.386 → 0.382 |
| prefix | 41.956 → 45.453 | 1.907 → 1.973 | 0.655 → 0.652 → 0.676 | 0.569 → 0.568 → 0.581 |
| decimal | 47.710 → 45.453 | 6.075 → 6.174 | 4.800 → 4.806 → 4.793 | 4.719 → 4.721 → 4.730 |
| mixed | 48.763 → 49.176 | 12.465 → 5.848 | 10.395 → 10.438 → 3.737 | 10.389 → 10.259 → 3.610 |
| nullable | 46.952 → 48.849 | 8.982 → 3.630 | 6.861 → 6.558 → 1.494 | 6.684 → 6.696 → 1.365 |
| sparse | 48.133 → 48.982 | 4.380 → 1.970 | 5.858 → 5.990 → 0.896 | 5.771 → 6.006 → 0.776 |
| dense_nulls | 46.658 → 48.645 | 14.726 → 10.435 | 11.895 → 11.358 → 8.073 | 11.704 → 11.598 → 7.886 |
| hetero | 86.544 → 86.236 | 13.230 → 8.665 | 10.616 → 10.546 → 6.529 | 10.581 → 10.546 → 6.337 |
| selected | 41.402 → 45.020 | 4.492 → 4.157 | 3.133 → 2.662 → 2.662 | 3.117 → 2.603 → 2.627 |
| nested | 97.341 → 100.968 | 6.818 → 7.031 | 3.686 → 4.792 → 3.788 | 3.477 → 4.595 → 3.549 |
| guard | 95.344 → 94.613 | 5.585 → 4.710 | 3.222 → 3.355 → 2.150 | 3.096 → 3.125 → 1.942 |
| shape | 38.523 → 35.799 | 12.674 → 12.474 | 11.966 → 12.070 → 11.770 | 12.000 → 12.082 → 11.928 |

At 512 and 8,192 rows, warm mixed execution took 64–65% less time, nullable took 78–80% less and heterogeneous took 39–40% less. Invalidating one row in 509 saved 85–87% while invalidating every other row saved 32–33%. Most of these gains appear between B and C. Updating the dependency alone made little difference for mixed or decimal inputs in this workload.

Flat integer columns took 4–6% longer and nested columns took 2–3% longer than A at those sizes. At 512 rows the guard improved by 33% on columns but took 25% longer on record batches. Mixed record batches took 15% longer. Single flat records and binding also regressed by about 6% and 5% respectively.

### Setup and warm records at 512 rows

Compilation creates a fresh program in a warm process. Binding creates a column binding. Both costs are ns per call. Warm runs use prebound inputs and retain scratch. Single traverses separately bound records. The record batch retains the result buffer.

| Case | Compile | Bind | Single ns/row | Batch ns/row |
|---|---:|---:|---:|---:|
| field | 138.70 → 138.75 | 17.40 → 19.15 | 32.34 → 34.02 | 14.95 → 14.69 |
| flat | 310.10 → 313.00 | 23.35 → 24.50 | 88.64 → 93.88 | 36.71 → 35.52 |
| repeated | 308.30 → 315.80 | 23.60 → 25.00 | 88.87 → 92.80 | 37.34 → 34.98 |
| double | 188.55 → 192.65 | 17.65 → 19.20 | 49.22 → 49.88 | 16.94 → 16.61 |
| add | 303.55 → 313.00 | 23.10 → 24.95 | 88.42 → 93.60 | 36.37 → 35.78 |
| prefix | 399.05 → 409.75 | 33.20 → 34.70 | 157.90 → 159.99 | 45.53 → 44.80 |
| decimal | 309.15 → 317.45 | 23.20 → 25.10 | 90.68 → 92.17 | 36.76 → 35.30 |
| mixed | 308.70 → 314.60 | 23.75 → 25.20 | 89.00 → 92.09 | 46.94 → 53.77 |
| nullable | 308.55 → 312.95 | 23.85 → 25.40 | 88.71 → 93.30 | 47.70 → 54.70 |
| sparse | 305.15 → 309.30 | 23.80 → 25.45 | 88.78 → 91.78 | 45.39 → 53.73 |
| dense_nulls | 307.20 → 314.30 | 23.85 → 26.10 | 86.55 → 89.20 | 49.39 → 55.55 |
| hetero | 309.75 → 319.30 | 23.20 → 24.55 | 90.25 → 92.05 | 50.77 → 55.66 |
| selected | 309.10 → 314.05 | 23.70 → 24.85 | 88.94 → 92.55 | 37.36 → 35.70 |
| nested | 537.30 → 550.95 | 32.70 → 32.05 | 309.39 → 337.68 | 150.39 → 150.69 |
| guard | 438.15 → 437.05 | 23.55 → 24.80 | 111.15 → 115.25 | 52.84 → 66.22 |
| shape | 293.85 → 270.70 | 18.45 → 19.20 | 41.05 → 44.69 | 29.30 → 29.28 |

### One-use columns in ns/row

The program is already compiled. Each call binds the view, creates a runner and output, executes once and drops both. This includes initial scratch allocation. The warm column table isolates subsequent execution.

| Case | 1 | 32 | 512 | 8,192 |
|---|---:|---:|---:|---:|
| field | 124.34 → 120.98 | 3.88 → 3.73 | 0.32 → 0.31 | 0.12 → 0.11 |
| flat | 196.74 → 205.49 | 6.60 → 6.97 | 1.06 → 1.10 | 0.73 → 0.72 |
| repeated | 188.61 → 194.88 | 6.49 → 6.88 | 1.06 → 1.08 | 0.72 → 0.73 |
| double | 138.88 → 140.94 | 4.77 → 4.82 | 0.49 → 0.50 | 0.24 → 0.24 |
| add | 189.06 → 196.47 | 6.62 → 6.77 | 0.80 → 0.81 | 0.55 → 0.56 |
| prefix | 195.38 → 201.39 | 6.79 → 7.17 | 1.08 → 1.10 | 0.76 → 0.74 |
| decimal | 206.12 → 202.84 | 11.41 → 40.41 | 5.38 → 35.57 | 4.95 → 35.39 |
| mixed | 203.81 → 194.88 | 19.45 → 13.55 | 11.96 → 5.14 | 11.04 → 4.17 |
| nullable | 193.80 → 196.64 | 15.66 → 11.29 | 8.20 → 3.03 | 7.13 → 2.01 |
| sparse | 189.18 → 199.97 | 9.09 → 6.97 | 6.22 → 1.54 | 6.28 → 1.38 |
| dense_nulls | 187.88 → 196.13 | 29.30 → 28.40 | 14.30 → 11.99 | 12.56 → 9.68 |
| hetero | 294.22 → 326.61 | 28.50 → 26.27 | 13.45 → 9.47 | 11.39 → 7.34 |
| selected | 206.52 → 216.17 | 10.25 → 10.25 | 3.63 → 3.21 | 3.26 → 2.72 |
| nested | 253.41 → 262.53 | 12.46 → 12.75 | 4.37 → 4.34 | 3.76 → 3.77 |
| guard | 258.22 → 259.51 | 11.04 → 10.04 | 3.65 → 2.58 | 3.23 → 2.08 |
| shape | 153.10 → 147.03 | 16.91 → 16.81 | 12.25 → 12.05 | 12.09 → 11.91 |

One-use decimal execution regressed sharply in both C runs. At 512 rows A, B and C took 5.38, 5.39 and 35.57 ns/row. At 8,192 they took 4.95, 5.01 and 35.39 ns/row. The dependency-only build did not reproduce the slowdown. The follow-up below isolates a stack placement effect in these timings.

### Allocation, code generation and size

A separate `stats_alloc` harness counted 100 warmed calls at 512 rows. Counts were identical on A and C. Field reads, flat arithmetic, decimal arithmetic, conditional arithmetic, nested sums in records and columns, `type(orders)` and borrowed list reads had zero allocations and reallocations. The mixed, heterogeneous, nullable, sparse and dense-null cases each allocated 200 times for 2,400 bytes. Repeated type errors in a single instruction share the diagnostic. Returning `map(orders, #.price)` or evaluating `len(keys(orders))` still allocated 102,400 times for 9,011,200 bytes each. Explicitly materializing 100 four-item lists allocated 600 times for 212,800 bytes. Counts exclude capacity growth during warmup.

A second run counted fresh calls with the same 512-row inputs. Decimal execution allocated four times for 17,184 bytes per call on both builds with no reallocations. Mixed went from 10 allocations and 10 reallocations to 11 and 12 per call, with bytes falling from 25,880 to 17,816. The extra vector records failing rows. With every second row null, allocation and reallocation counts went from 10 and 20 to 11 and 26, with bytes rising from 25,624 to 27,672.

The linked arm64 executable retains vectorized integer add/subtract and the vector overflow reduction. Checked i64 multiplication remains scalar. Production Rust lines excluding blanks and comment-only lines grew from 2,317 to 2,409 in `core/expression/src/lane` and 851 to 857 in `core/types/src/view`, a net increase of 98 lines. Counts exclude tests and benchmarks.

### Decimal output follow-up

The large timing difference at `d60c0563` depends on stack placement. On the same M4 executable, changing only an unused launch argument moved 8,192-row execution from 4.72 warm and 35.22 fresh to 35.00 warm and 4.89 fresh ns/row. A third placement gave 4.72 and 4.96. Disassembly and measured stack offsets matched 16-byte decimal temporaries crossing a 16 KiB page boundary. The checkpoint with rust_decimal 1.42.0 was also sensitive to placement.

`Output::collect_checked_decimals` now writes checked numbers into the retained buffer and constructs a cell only on failure. Guarded decimal rows return numbers directly to the collector. Integer repairs convert widened numbers into overlay cells. The existing checked operators still determine precision, rounding and overflow.

A focused LTO probe evaluated `price * quantity + 1` over 512 rows with varying scale-two prices. It used a prebound input, measured both reused and new runner/output pairs, and varied launch argument length to cover all 1,024 stack offsets aligned to 16 bytes. Median ns/row across offsets changed from 4.92 to 3.81 with reuse and 5.44 to 4.05 with fresh storage. The slowest observed position took 32.68 ns/row before and 20.36 after with reuse. One placement remains sensitive in checked addition. In 17 repeated measurements at each affected offset, the original worst position went from 35.06 to 3.81 ns/row warm. The remaining slow position went from 4.79 to 18.76. Multiplication alone stayed fast there.

Both updated `slots` runs passed all row checks. At 8,192 rows the decimal column took 3.73–3.78 ns/row warm and 3.76 with a new binding, runner and output. One baseline run was slow across unrelated workloads too, so the focused probes provide the comparison.

In a separate alternating 512-row record probe, the mixed batch median fell from 54.92 to 50.18 ns/row. Flat records rose from 33.37 to 35.19 and guarded records moved from 51.52 to 51.09 ns/row. Warm decimal execution still allocated nothing. Fresh decimal execution still allocated four times for 17,184 bytes per 512 rows. The change adds 16 production lines excluding comments and blank lines.

## Validation

- `cargo test --locked -p zen-expression -p zen-types` passed 149 tests and doctests. The 17-test Lane integration suite includes 865 existing CSV comparisons, signed widening and tail lengths through 513, layered validity, mixed addition, decimal rendering, reuse after nulls and arithmetic faults, linked dynamic results, repeated mask changes, ordered draws and segmented fault checks. It also passed with `--no-default-features --features regex-lite,arbitrary_precision`.
- A separate differential harness read 28,828 expression cases from `753a5609` with UTC and a fixed clock. It compared exact values, dynamic renderings and error strings to this checkout's V1. There were 28,769 exact matches, including the first logical result of selected batches for compilable programs. 27,780 compatible cases also matched the first column result. Dedicated tests and the benchmark verify other rows and repeated selections.
- On 29 large-map cases, two V1 runs also disagreed on iteration order. Lane returned the same multiset. V1 panicked during evaluation or rendering on 30 cases. Lane shared 23 panics involving invalid date formatting, extreme time zones, empty medians and negative random bounds. Seven empty-template cases completed in Lane. Panic counts are debug-profile observations.
- Clippy across all targets needs `-A clippy::approx_constant` for three pre-existing literals in `tests/isolate.rs`. Clippy reported existing warnings outside the changed files. No engine tests or engine workloads are included.

## Replaying time and random draws

A single evaluation, including any number of rows, uses one UTC instant. Set the instant, time zone and seed with `RuntimeOptions`. Call `start()` to create an `EvaluationContext`. Share that context across bindings to continue its draws, or start again to reproduce them. Every row draws from its own stream: row `i` uses the seed `seed + i`, so evaluating that row alone with `seed + i` repeats its draws. Invalid bounds fail before consuming a draw.

```rust
use zen_expression::lane::{RuntimeOptions, Program, Runner, Output};

let settings = RuntimeOptions {
    now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
    timezone: Some("Europe/Berlin".parse().unwrap()),
    seed: Some(42),
};
let expr = Program::standard("d().timestamp() + rand(99)").unwrap();
let row = serde_json::json!({});
let value = expr.evaluate_with(&row, settings).unwrap();
let evaluation = settings.start();
let rows = vec![row.clone(), row];
let mut runner = Runner::new();
let mut out = Output::new();
runner.run(&expr.bind(&rows).with_context(&evaluation), &mut out);
```

The engine takes the same three values as `now`, `timezone` and `seed` in `EvaluationOptions`. They reach child decisions, loop items, policies and declared input dates. Draws in a child belong to the row that called it. In function nodes `now` also fixes `Date` and dayjs, and `seed` fixes `Math.random`.

Omitting an option preserves the usual source. V1 ignores all three. Local-time functions of JavaScript use the zone of the host, `zen.evaluate` inside a function runs without these options, and custom nodes, HTTP and measured trace durations remain independent.

## Native columns

`Column::Native` borrows a `Float64`, `Decimal128`, `Date32` or `Timestamp` buffer in Arrow's layout. The buffer is converted once, when a program first reads the column, and later runs over the same `Native` reuse it. Create it for each batch rather than for a whole file, because a selection of one row still converts the full buffer.

```rust
use zen_expression::lane::{Buffer, Column, Columns, Native};

let price = Native::from(Buffer::Float64(&[12.5, 0.1]));
let due = Native::from(Buffer::Date32(&[19783, 19784]));
let columns = Columns::new(2)
    .with("price", Column::Native(&price))
    .with("due", Column::Native(&due));
```

Floats read as the same number in JSON, with NaN and infinity as null. Scaled integers are rounded to the digits a decimal holds. Dates and timestamps read as ISO text, and years outside 0 to 9999 as null. `ValueRef::float`, `date` and `timestamp` convert result cells back.

## Results as columns

`Session::columns()` reads the results of a run as a `Series`, one level at a time. A field that only passes through is the buffer of the input. A written field is the typed buffer of the run. Cells are collected only where rows hold records or lists of their own.

```rust,ignore
session.enable_journal(true);
session.run(&input, options).await;
for (name, field) in session.columns().fields() {
    match field.column() {
        Column::I64(values) => writer.integers(&name, values),
        _ if field.kinds().has(Kinds::LIST) => {
            let (offsets, items) = field.items();
            writer.list(&name, &offsets, &items)
        }
        _ => writer.cells(&name, (0..session.len()).map(|row| field.at(row))),
    }
}
for entry in session.journal().unwrap().entries() {
    writer.steps(entry.caller, &entry.id, &entry.rows, &entry.matched, &entry.rules);
}
```

The fields of a record and the items of a list only count on rows where the level above holds one, as in Arrow. Skip rows with an `error(row)`. `at(row)` tells missing from null in the same way as `result(row)`, while the buffer of `column()` can hold a null where a merged result leaves the field out.

The journal has one entry for each node and call path, with the rows that reached it, the matched rules and the failed rows. Inside a loop a row repeats for each item, without the item's index. When an item fails, items that ran in the same batch are listed too. The full trace of row `i` comes from running that row alone with the same `now` and `timezone`, and with `seed + i`.
