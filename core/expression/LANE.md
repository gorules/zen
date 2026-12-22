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

Dense arithmetic and comparisons operate on typed slices. Overflow widens checked integer arithmetic to decimal. A mixed operation can fall back at that instruction. Static row positions are guarded by the key on each read. No batch scan infers types. Boolean conditions can mask branch instructions. Assignments and time or random calls use ordered execution. The shared registry supplies signatures and scalar implementations.

Independent `sum(map(...))` bodies use complete contiguous child domains and offsets. Selected, irregular or correlated lists traverse the selected segments in order. Other closures use the same block interpreter and reusable item scopes. Escaping arrays and objects, overlapping alias mutations, whole patched parents and general registry arguments may require materialization. The existing parser permits property writes and indexed or dynamic reads. This branch adds no new syntax.

## Expression-only measurements

Apple M4, arm64, rustc 1.98.1. Run `cargo bench --locked -p zen-expression --bench slots`. Numbers below are medians of five timed samples of at least 12 ms, after warmup. Both release builds used LTO and one codegen unit. Input preparation was outside timing. The previous comparison used revision `753a56092f4584e917486c56caf9a390781c45e3` built separately with the same generated inputs and an adapter for its public benchmark API. Earlier Lane used specialized row and column programs. Its batch callback counted successes. Current batch runs retain an output buffer. Its specialization cost and current binding cost measure different work. No equivalent selection measurement was made for the earlier revision.

Flat evaluates `price * quantity + 1` with varying integer prices. Repeated uses the same values in distinct records. Decimal uses scale-two prices. Mixed uses a dynamic price column with null every 31st row. Selected repeats reversed indices. Nested sums four line items per record. Guard evaluates `quantity > 2 ? price * quantity : 0`.

Each pair is **current / previous** in ns. Compilation creates a new program per call in a warm process. Bind measures one full column binding. Execution columns are ns per row with 512 rows. Single loops over individual records. The V1 column reports the existing VM on this branch.

| Case | Compile | Bind | Single | Batch | Column | V1 single |
|---|---:|---:|---:|---:|---:|---:|
| field | 139.8 / 334.2 | 18.1 / 282.1 | 43.04 / 29.03 | 12.40 / 11.23 | 0.42 / 0.66 | 20.62 |
| flat | 312.5 / 621.6 | 22.9 / 423.1 | 85.87 / 82.54 | 27.68 / 18.96 | 2.64 / 2.51 | 45.52 |
| decimal | 332.5 / 610.6 | 23.0 / 424.6 | 87.89 / 82.67 | 29.50 / 19.61 | 4.67 / 3.92 | 45.70 |
| repeated | 315.9 / 613.6 | 22.9 / 424.4 | 85.45 / 82.22 | 28.33 / 18.86 | 2.63 / 2.48 | 44.76 |
| selected | 322.9 / — | 23.0 / — | 86.01 / — | 27.82 / — | 4.64 / — | 44.65 |
| mixed | 312.2 / 609.7 | 22.6 / 2136.0 | 87.28 / 82.90 | 46.25 / 22.30 | 30.08 / 9.14 | 46.25 |
| nested | 561.9 / 1448.1 | 31.6 / 1089.8 | 373.33 / 269.74 | 349.65 / 146.36 | 8.60 / 16.09 | 354.06 |
| guard | 458.8 / 946.3 | 22.5 / 620.8 | 120.97 / 94.97 | 67.45 / 23.55 | 3.69 / 5.68 | 56.11 |

Column execution in ns per row at different logical batch sizes follows the same pair order.

| Case | 1 | 32 | 512 | 8,192 |
|---|---:|---:|---:|---:|
| field | 17.07 / 169.18 | 0.89 / 5.53 | 0.42 / 0.66 | 0.37 / 0.55 |
| flat | 34.32 / 502.88 | 3.61 / 17.41 | 2.64 / 2.51 | 2.98 / 2.06 |
| decimal | 40.08 / 500.58 | 5.88 / 18.54 | 4.67 / 3.92 | 4.56 / 3.44 |
| repeated | 34.12 / 500.82 | 3.57 / 17.44 | 2.63 / 2.48 | 2.98 / 2.01 |
| selected | 32.17 / — | 5.67 / — | 4.64 / — | 5.71 / — |
| mixed | 62.07 / 508.74 | 31.58 / 24.41 | 30.08 / 9.14 | 29.18 / 8.71 |
| nested | 81.82 / 707.47 | 11.23 / 36.52 | 8.60 / 16.09 | 10.14 / 16.29 |
| guard | 75.34 / 559.96 | 5.57 / 27.97 | 3.69 / 5.68 | 3.55 / 5.04 |

At 512 rows Lane improved nested sums, guarded columns and field projection. Previous Lane was faster for flat, mixed and decimal columns and for the row batches. Single-record runs generally trailed V1. Small timing differences are sensitive to host load.

An isolated `stats_alloc` harness counted 100 warmed calls over 512 rows. Field reads, flat arithmetic, binding those columns, single and batch row evaluations, borrowed list reads and the nested sum had zero allocations and reallocations. Returning `map(orders, #.price)` made 102,400 allocations totaling 9,011,200 bytes. Explicitly materializing 100 four-item lists made 600 allocations totaling 212,800 bytes. The harness was separate from timing.

## Validation

- `cargo test --locked -p zen-expression -p zen-types` passed 141 tests and doctests. The Lane integration suite includes 865 existing CSV comparisons. It also passed with `--no-default-features --features regex-lite,arbitrary_precision`.
- A separate differential harness read 28,828 expression cases from the comparison revision with UTC and a fixed clock. It compared exact values, dynamic renderings and error strings to this checkout's V1. There were 28,769 exact matches, including the first logical result of selected batches for compilable programs. 27,780 compatible cases also matched the first column result. Dedicated tests and the benchmark verify other rows and repeated selections.
- On 29 large-map cases, two V1 runs also disagreed on iteration order. Lane returned the same multiset. V1 panicked during evaluation or rendering on 30 cases. Lane shared 23 panics involving invalid date formatting, extreme time zones, empty medians and negative random bounds. Seven empty-template cases completed in Lane. Panic counts are debug-profile observations.
- Clippy across all targets needs `-A clippy::approx_constant` for three pre-existing literals in `tests/isolate.rs`. No engine tests or engine workloads are included.
