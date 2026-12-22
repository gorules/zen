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
    vm.run_into(&line, &a, &mut data, total);
    assert!((0..data.len()).all(|i| vm.error(i).is_none()));
    vm.run_into(&quote, &b, &mut data, result);
    assert!((0..data.len()).all(|i| vm.error(i).is_none()));
    assert!(matches!(data.column(result), Some(Column::I64([9, 25]))));
    Ok(())
}
```

- `program.dependencies()` records source evaluation order. `reads()` and `writes()` filter this slice. Each dependency carries its lexical scope, conditionality, preceding store count and original-root flag. A version is a conservative ordering marker. A guarded store may never execute.
- Index a mapping with a local `Slot` to obtain its enclosing address. `link_at(scope, program.slots())` rebases the outer scope. Lexical item scopes get fresh addresses. Use `field(parent, key)` for literal keys containing dots and `element(parent, index)` for array positions. Dynamic accesses retain their base and key dependencies.
- Bind `$` for unary programs. `run_into` publishes the result after consuming all inputs, even when an address overlaps. Assignments inside an expression are local. Read `Runner::error(i)` before reusing the runner. Errors are indexed by logical row and do not automatically stop the next program.
- For ordinary inputs use `program.bind(View::from(&input))` then `runner.one(&bound)` or `runner.run(&bound, &mut output)`. Use `program.link(&mapping, &storage)` to bind caller slots without publishing. `program.evaluate(&input)` materializes one result.
- `View::from(&output)` borrows the result. A selection addresses physical rows and preserves duplicates. Invalid indices yield missing cells. `ValueRef::materialize()` converts missing to language null. Short columns and optional ancestors use checked projection.

## Execution boundaries

Dense integer addition, subtraction and multiplication use exact-length slices. An overflow reduction triggers a check of the original numeric operands and decimal widening only for rows that need it. Decimal operations use the same checked arithmetic as scalar execution. Input validity, branch selection and errors have distinct representations. Only the first error for each logical row is retained.

`Output::column()` and `View::from(&output)` include exceptions. Consumers matching column variants should handle `Column::Overlay` through `at(i)`. A consumer using `Output::base()` must check `exception(i)` before reading a physical cell. A masked fault exports as missing. The runner owns its diagnostic until the next evaluation.

Record projections check key positions on every row. Adjacent identical reads can share a register. Complete one-level parent projections can be reused within a run. A dynamic column is checked as it is read. Assignments and time or random calls retain ordered execution. The shared registry supplies signatures and scalar implementations.

Independent `sum(map(...))` bodies borrow complete contiguous child buffers when possible. Record batches and selected lists gather item handles in logical order and reuse the same child block and segmented reduction. Inactive and faulted parents contribute no items. Correlated closures use the block interpreter and reusable item scopes. Escaping containers, overlapping alias mutations, whole patched parents and some registry arguments still require materialization.

## Paired expression measurements

Apple M4, arm64, rustc 1.98.1. The same `benches/slots.rs` ran with LTO, one codegen unit and symbols retained on both revisions. Run `CARGO_PROFILE_BENCH_STRIP=none cargo bench --locked -p zen-expression --bench slots`. Each process takes the median of five samples of at least 12 ms after warmup. Figures average two process medians per revision, in baseline, candidate, candidate, baseline order. Small differences can reflect run variation.

Every pair shows **afcdfe00 → candidate**. Compilation creates a new program in a warm process. Binding creates a column binding. Both setup costs are ns per call. Warm execution uses prebound inputs and reusable scratch. Single traverses a set of separately bound records. Record batch and column runs retain an output. All three modes check values or error strings against V1 at every logical row before timing. Input creation, verification and explicit output materialization are outside the timers.

Flat uses varying integer prices. Repeated uses equal values in distinct records. Mixed uses `Column::Any` with every 31st price null. Nullable uses the same nulls over integers. Hetero includes numbers, strings, booleans, nulls and objects. Decimal prices use scale two. Selected repeats reversed physical indices in columns and uses the corresponding logical records in row modes. Nested sums four items per parent. Guard evaluates `quantity > 2 ? price * quantity : 0`. Prefix reads two fields under `customer` and reads price twice. Double adds price to itself. Shape evaluates `type(orders)`.

### Setup and warm records at 512 rows

| Case | Compile | Bind | Single ns/row | Batch ns/row |
|---|---:|---:|---:|---:|
| field | 135.30 → 135.65 | 17.50 → 18.20 | 37.20 → 32.79 | 12.66 → 15.00 |
| flat | 312.40 → 308.05 | 22.40 → 22.50 | 77.80 → 89.12 | 28.96 → 36.93 |
| repeated | 317.25 → 312.15 | 22.25 → 22.25 | 77.31 → 89.50 | 30.54 → 37.69 |
| double | 192.70 → 187.60 | 18.05 → 17.90 | 59.08 → 49.53 | 27.07 → 17.09 |
| add | 312.60 → 309.10 | 22.25 → 22.80 | 76.53 → 88.91 | 29.44 → 36.78 |
| prefix | 405.55 → 403.40 | 31.55 → 32.80 | 145.82 → 155.14 | 243.81 → 44.36 |
| decimal | 316.20 → 308.65 | 22.35 → 22.60 | 77.81 → 90.00 | 30.82 → 37.58 |
| mixed | 317.45 → 312.45 | 22.35 → 22.80 | 78.80 → 89.18 | 45.80 → 47.32 |
| nullable | 311.15 → 310.05 | 22.90 → 24.40 | 78.56 → 89.56 | 46.22 → 48.17 |
| hetero | 316.95 → 311.75 | 22.55 → 22.45 | 81.78 → 90.81 | 60.53 → 52.92 |
| selected | 314.30 → 307.20 | 22.25 → 22.70 | 78.45 → 88.19 | 30.94 → 36.96 |
| nested | 535.65 → 531.60 | 30.90 → 31.05 | 366.21 → 317.26 | 346.19 → 149.16 |
| guard | 446.55 → 439.40 | 21.70 → 22.60 | 112.31 → 112.48 | 71.15 → 52.58 |
| shape | 272.90 → 269.75 | 17.10 → 18.05 | 65.48 → 42.11 | 39.41 → 28.66 |

### Warm columns in ns/row

| Case | 1 | 32 | 512 | 8,192 |
|---|---:|---:|---:|---:|
| field | 16.71 → 16.88 | 1.10 → 0.64 | 0.42 → 0.11 | 0.38 → 0.08 |
| flat | 34.31 → 43.70 | 3.52 → 1.91 | 2.42 → 0.65 | 2.97 → 0.57 |
| repeated | 34.38 → 43.47 | 3.52 → 1.85 | 2.54 → 0.64 | 2.92 → 0.57 |
| double | 24.67 → 29.96 | 1.91 → 1.10 | 1.38 → 0.22 | 1.58 → 0.16 |
| add | 34.30 → 43.48 | 3.47 → 1.75 | 2.54 → 0.40 | 3.02 → 0.37 |
| prefix | 33.95 → 41.17 | 3.22 → 1.85 | 2.44 → 0.66 | 2.92 → 0.57 |
| decimal | 39.83 → 48.20 | 5.69 → 6.18 | 4.42 → 4.80 | 4.33 → 4.72 |
| mixed | 62.69 → 49.05 | 30.96 → 12.27 | 27.75 → 10.22 | 27.14 → 10.08 |
| nullable | 64.29 → 46.50 | 32.30 → 8.98 | 28.87 → 6.40 | 28.38 → 6.33 |
| hetero | 112.46 → 84.78 | 41.94 → 13.33 | 41.08 → 10.41 | 40.89 → 10.46 |
| selected | 32.44 → 41.60 | 5.82 → 4.46 | 4.66 → 3.13 | 5.67 → 3.05 |
| nested | 81.69 → 98.69 | 11.07 → 6.86 | 8.64 → 3.75 | 9.93 → 3.48 |
| guard | 75.38 → 94.89 | 5.59 → 5.50 | 3.63 → 3.26 | 3.83 → 3.08 |
| shape | 354.63 → 38.10 | 329.58 → 12.52 | 317.76 → 11.78 | 320.26 → 11.96 |

### Tradeoffs and secondary reference

At 512 rows the candidate cut column time by 73% for flat arithmetic, 63% for mixed prices, 78% for nullable prices and 57% for nested sums. It also reduced shared-prefix batch time by 82%. Decimal columns cost 9% more at both 512 and 8,192 rows. A flat record took 15% longer alone and 27% longer in a 512-row batch. A batch of field reads took 18% longer despite the faster single and column field results. Most one-row dense column cases also regressed. Tiny setup differences are sensitive to measurement noise.

The historical `753a5609` measurements in `afcdfe00` used a separate adapter, specialized programs and a batch callback that counted successes. The current batch retains an output. These numbers give context only. Earlier setup and selection modes have no direct comparison. The single field comparison includes binding on the candidate to match the prior measurement convention.

| 512-row workload, ns/row | Historical 753a5609 | Candidate |
|---|---:|---:|
| Mixed column | 9.14 | 10.22 |
| Decimal column | 3.92 | 4.80 |
| Nested column | 16.09 | 3.75 |
| Guard column | 5.68 | 3.26 |
| Nested record batch | 146.36 | 149.16 |
| Guard record batch | 23.55 | 52.58 |
| Single field, including binding | 29.03 | 38.59 |

### Generated code and allocations

The linked arm64 benchmark disassembly shows four two-lane `add.2d` or `sub.2d` operations per unrolled iteration, vector XOR, AND and OR for the overflow reduction, and a scalar tail. The baseline column executor contained no such vector add or subtract loop. Checked i64 multiplication still uses scalar high-half products. Decimal arithmetic retains rust_decimal semantics.

An isolated `stats_alloc` harness counted 100 warmed calls over 512 rows, independently of the timers. Both builds recorded zero allocations and reallocations on field reads, flat integer arithmetic, decimal arithmetic, conditional arithmetic, nested sums in records and columns, and borrowed list reads. Binding, single and batch runs for the flat and field workloads were also allocation-free after warmup.

| Operation | Allocations | Allocated bytes |
|---|---:|---:|
| Mixed or nullable arithmetic, each | 4,800 → 200 | 128,000 → 2,400 |
| `type(orders)` | 307,200 → 0 | 108,953,600 → 0 |
| `len(keys(orders))` | 409,600 → 102,400 | 117,964,800 → 9,011,200 |
| Returning `map(orders, #.price)` | 102,400 → 102,400 | 9,011,200 → 9,011,200 |
| Materializing one four-item list per call | 600 → 600 | 212,800 → 212,800 |

Mixed and nullable inputs still allocate diagnostic strings once per failing instruction per run. Repeated type faults share that diagnostic. All rows retain their own error lookup. The first exception also needs reusable index and value storage. Allocation counts exclude initial capacity growth.

Production Rust lines excluding blanks and comment-only lines increased from 1,933 to 2,317 in `src/lane` and from 713 to 851 in `core/types/src/view`. This counts the changed production modules and excludes tests and the benchmark.

## Validation

- `cargo test --locked -p zen-expression -p zen-types` passed 145 tests and doctests. The Lane integration suite includes 865 existing CSV comparisons, signed widening and tail lengths through 513, layered validity, mixed addition, ordered draws and segmented fault checks. It also passed with `--no-default-features --features regex-lite,arbitrary_precision`.
- A separate differential harness read 28,828 expression cases from `753a5609` with UTC and a fixed clock. It compared exact values, dynamic renderings and error strings to this checkout's V1. There were 28,769 exact matches, including the first logical result of selected batches for compilable programs. 27,780 compatible cases also matched the first column result. Dedicated tests and the benchmark verify other rows and repeated selections.
- On 29 large-map cases, two V1 runs also disagreed on iteration order. Lane returned the same multiset. V1 panicked during evaluation or rendering on 30 cases. Lane shared 23 panics involving invalid date formatting, extreme time zones, empty medians and negative random bounds. Seven empty-template cases completed in Lane. Panic counts are debug-profile observations.
- Clippy across all targets needs `-A clippy::approx_constant` for three pre-existing literals in `tests/isolate.rs`. Clippy reported existing warnings outside the changed files. No engine tests or engine workloads are included.
