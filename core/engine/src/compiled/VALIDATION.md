# Compiled engine review and measurements

This worktree started at `93df5df4` on `rewrite/zen-columnar`. The comparison uses a clean archive of that revision and the uncommitted worktree. Both used Rust 1.98.1 on the same ARM64 Mac.

## What executes

The graph compiler and policy compiler produce `Program<B>`. Each step carries the same instruction type, a frontend binding, an effect label and version information. Graph flow schedules edges. Policy demand schedules dependencies, including imported writers and conditional reads. Both use Lane for expressions. A switch selects rules for routing, emitting objects, choosing an arm or choosing a value per field. Rule indexes and route links are compiled. Iteration belongs to the binding so the same body can run once, across items, or in order when member writes are observable.

`View::from` borrows JSON, variables, columns and prior outputs. A JSON value containing an array is one document. A slice of values is a batch. `View::select` checks bounds and retains the order and duplicates of selected indices. For example, with a compiled decision and a batch of at least three rows, this evaluates the third row twice.

```rust
let view = View::from(&input);
let selection = view.select(Selection::Indices(&[2, 0, 2])).unwrap();
let output = decision.evaluate_view(selection, options).await;
let next = View::from(&output);
```

Both decision and workspace adapters retain the configured engine version. A plan caches one primary layout and up to seven others. It retains paths, field types and sites. Data, list offsets, selections and validity come from each call. A changed signature binds independently. Unrelated dynamic fields do not disqualify typed operands.

Each producer has a version. Disjoint joins borrow producer columns. The last unconditional reader releases a temporary unless history, mutation, control flow or a consumer can still observe it. Policy stores retain published writes. A child consumes a view or borrows a mutable receiver from the caller. The loader still determines which child is current when a graph changes. Within a mutable request an identity map preserves shared containers during isolation.

Trace facts and snapshots are typed separately from route decisions. Graph and policy events serialize at the wire boundary. Child graphs hand their event lists to the parent. Legacy error envelopes that expose JSON still require immediate encoding.

## Source review and size

The source review followed the public adapters, both compilers, scheduler and demand order, Lane binding and submission, alias isolation, host calls, output and trace encoding. Serena ran against this worktree with automatic builds off. The scoped jscpd scan analyzed 38 Rust files at eight lines and 70 tokens and found no clones.

| Production Rust | 93df5df4 | Worktree |
| --- | ---: | ---: |
| Physical lines under `src/compiled` | 7,086 | 8,746 |
| Excluding blanks and full-line comments | 6,974 | 8,603 |
| Physical lines including `src/lib.rs` and `src/workspace/mod.rs` | 7,703 | 9,374 |
| Free functions in `src/compiled` | 76 | 0 |

The counts exclude tests. The increase of 1,660 lines includes the public view and selection APIs, typed access and execution state, and typed observation and serialization. The policy directory shrank from 1,615 to 1,315 lines. The hidden diagnostics module keeps the existing call paths through function-pointer aliases to associated functions. There are no standalone helper exceptions.

## Correctness

| Suite | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Engine, arbitrary precision | 1007 | 0 | 23 |
| Engine, default features | 991 | 2 | 27 |
| Wide fixtures and Lane census, separately enabled | 2 | 0 | 0 |

The suites overlap. The same two default-feature tests failed in the starting implementation. They use the V1 interpreter. `engine_graph_tests` expects a rounded environmental compliance percentage and `engine_snapshot_tests` expects arbitrary-precision JSON number wrappers. Both pass with `arbitrary_precision`. The interpreter, Lane, fixtures, expected values and snapshots are unchanged.

Golden replay covered graph and policy outcomes, traces, specifications, fixtures, generated policies and the anchor policy. The trace suite covers 14,837 graph cases across seven variants and 8,427 policy cases across three variants. Of those policies, 7,200 also exercise three engine entry points. The 150,740 comparisons normalize performance fields. The final mismatch file was empty.

All 115 wide fixtures matched at 256 generated requests each. The independent Lane census reported zero compile and runtime differences across 834,252 runs and skipped 311 nondeterministic comparisons. Added checks exercise borrowed JSON and variables, reusing prior outputs, dynamic unrelated columns, selection bounds, repeated and reordered nested list items, and passing a selected graph result into an imported policy. Nested selections submitted nine leaves together. The unselected case borrowed offsets at both depths and submitted six leaves together.

## Paired fat-LTO measurements

Both builds used the locked dependencies, arbitrary precision, fat LTO, one codegen unit and line tables. Each revision ran three times. The order was baseline, worktree, worktree, baseline, baseline, worktree. Each distribution case used eight warmups and 101 timed samples per run. Tables show the median of the three p50s and the median of the three p95s, in microseconds per call, including result disposal. An arrow compares starting and final values. Single values in comparison columns were unchanged. Allocation counts and bytes use the median of three separate allocator probes. Input construction and diagnostics are outside timed calls. Traced calls include collection. JSON cases also write the trace documents.

### Native columns with 256 rows

| Workload | Trace | 93df5df4 | Worktree | Δ p50 | Allocations | Bytes | Lane calls / rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inline graph | off | 1.833 / 1.875 | 1.833 / 1.875 | 0.0% | 10 | 5424 → 5440 | 1 / 256 |
| Inline graph | on | 196.959 / 198.125 | 55.667 / 56 | -71.7% | 7700 → 1044 | 771286 → 316968 | 1 / 256 |
| Child graph | off | 2.083 / 2.125 | 2.083 / 2.125 | 0.0% | 10 | 5424 → 5440 | 1 / 256 |
| Child graph | on | 500.292 / 505.833 | 158 / 159.334 | -68.4% | 18716 → 3612 | 2317990 → 943144 | 1 / 256 |
| Policy | off | 1.708 / 1.75 | 1.75 / 1.834 | +2.5% | 10 | 6744 → 6784 | 1 / 256 |
| Policy | on | 166.709 / 170 | 40.708 / 40.958 | -75.6% | 6669 → 1293 | 752448 → 172904 | 1 / 256 |
| Imported policy | off | 1.708 / 1.75 | 1.75 / 1.792 | +2.5% | 10 | 6744 → 6784 | 1 / 256 |
| Imported policy | on | 193.458 / 195 | 40.667 / 41.041 | -79.0% | 7693 → 1293 | 756032 → 172904 | 1 / 256 |
| Conditional graph | off | 2.708 / 2.75 | 2.709 / 2.75 | 0.0% | 10 | 5424 → 5440 | 1 / 256 |
| Conditional graph | on | 202.792 / 207.375 | 57.416 / 57.916 | -71.7% | 7700 → 1044 | 771449 → 316968 | 1 / 256 |
| Identity | off | 0.292 / 0.334 | 0.333 / 0.334 | +14.0% | 2 | 2928 → 2944 | 0 / 0 |
| Identity | on | 207.625 / 211.334 | 61.084 / 61.792 | -70.6% | 8204 → 1292 | 771176 → 316520 | 0 / 0 |

The inline graph calculates a status from three integers and compares it with 100. Its child variant loads that same computation. The imported policy has no local blocks. The conditional graph uses different arithmetic. Identity aliases two buffers.

At all four batch sizes, each inline, nested, policy and import calculation on dense and wide columns used one Lane submission, zero input or result records and zero exported value-buffer bytes, with tracing on or off. Across all four batch sizes, the matched untraced dense and wide calls retained all allocated blocks and bytes in the returned result. These checks measure explicit engine movements and allocator activity. They cannot count processor copies, writes inside Lane or JSON scalar conversions.

### Batch size and irregular inputs

| Workload | Trace | 1 row | 17 rows | 256 rows | 1,025 rows |
| --- | --- | ---: | ---: | ---: | ---: |
| Inline graph | off | 0.583 | 0.625 | 1.833 | 4.791 → 4.625 |
| Inline graph | on | 1.542 → 1 | 14.166 → 4.542 | 196.959 → 55.667 | 784.458 → 218.584 |
| Child graph | off | 0.625 → 0.666 | 0.708 → 0.709 | 2.083 | 5.375 → 5.334 |
| Child graph | on | 2.875 → 1.5 | 34.291 → 11.542 | 500.292 → 158 | 1972.875 → 618.375 |
| Policy | off | 0.458 → 0.5 | 0.5 → 0.541 | 1.708 → 1.75 | 4.375 → 4.417 |
| Policy | on | 1.25 → 0.792 | 11.583 → 3.208 | 166.709 → 40.708 | 659.792 → 158.666 |
| Imported policy | off | 0.458 → 0.459 | 0.5 → 0.541 | 1.708 → 1.75 | 4.375 → 4.416 |
| Imported policy | on | 1.333 → 0.75 | 13.292 → 3.208 | 193.458 → 40.667 | 757.875 → 157.75 |

The scaling table shows p50 only. The wide layout adds 17 unrelated fields including nullable text. The nullable layout masks one required operand starting at index 3 and then every 23 rows. Each comparison below uses 256 rows.

| Workload | Trace | Wide p50 | Nullable p50 | Nullable p95 | Checks on individual rows |
| --- | --- | ---: | ---: | ---: | ---: |
| Inline graph | off | 1.917 | 3.792 | 3.834 | 0 |
| Inline graph | on | 197.583 → 55.75 | 212.042 → 74.959 | 217.417 → 76.208 | 0 |
| Child graph | off | 2.125 → 2.167 | 4.583 | 4.625 | 0 |
| Child graph | on | 519.083 → 186.792 | 536.25 → 211.75 | 543.042 → 212.75 | 0 |
| Policy | off | 1.875 → 1.916 | 7.959 → 7.792 | 8.042 → 7.917 | 11 |
| Policy | on | 166.375 → 40.875 | 166.459 → 45.334 | 167.959 → 45.667 | 11 |
| Imported policy | off | 1.875 → 1.916 | 7.959 → 7.792 | 8.083 → 7.875 | 11 |
| Imported policy | on | 194 → 40.75 | 191.875 → 45.625 | 193.125 → 45.834 | 11 |

### Single requests

| Workload | Trace | 93df5df4 | Worktree | Δ p50 | Allocations | Bytes | Lane calls / rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inline graph | off | 1.292 / 1.334 | 1.292 / 1.334 | 0.0% | 28 | 3375 → 3391 | 1 / 1 |
| Inline graph | on | 2.292 / 2.334 | 1.666 / 1.709 | -27.3% | 61 → 35 | 6435 → 4678 | 1 / 1 |
| Child graph | off | 1.375 / 1.417 | 1.334 / 1.417 | -3.0% | 28 | 3375 → 3391 | 1 / 1 |
| Child graph | on | 3.667 / 3.75 | 2.209 / 2.292 | -39.8% | 106 → 47 | 12498 → 7148 | 1 / 1 |
| Policy | off | 1.125 / 1.292 | 1.083 / 1.208 | -3.7% | 24 | 3071 → 3087 | 1 / 1 |
| Policy | on | 1.875 / 1.917 | 1.333 / 1.375 | -28.9% | 51 → 30 | 6023 → 3775 | 1 / 1 |
| Imported policy | off | 1.125 / 1.166 | 1.042 / 1.084 | -7.4% | 24 | 3071 → 3087 | 1 / 1 |
| Imported policy | on | 2 / 2.042 | 1.333 / 1.375 | -33.4% | 55 → 30 | 6037 → 3775 | 1 / 1 |
| Conditional graph | off | 1.333 / 1.375 | 1.333 / 1.375 | 0.0% | 28 | 3375 → 3391 | 1 / 1 |
| Conditional graph | on | 2.333 / 2.375 | 1.708 / 1.791 | -26.8% | 61 → 35 | 6433 → 4679 | 1 / 1 |
| Identity | off | 1.25 / 1.333 | 1.25 / 1.292 | 0.0% | 29 | 3503 → 3519 | 1 / 1 |
| Identity | on | 2.292 / 2.375 | 1.625 / 1.75 | -29.1% | 64 → 37 | 6571 → 4815 | 1 / 1 |

### Batches of 256 records

| Workload | Trace | 93df5df4 | Worktree | Δ p50 | Allocations | Bytes | Lane calls / rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inline graph | off | 93.5 / 95.667 | 88.542 / 90.75 | -5.3% | 1292 | 292848 → 292864 | 1 / 256 |
| Inline graph | on | 293.042 / 296.959 | 142.25 / 144.25 | -51.5% | 8981 → 2325 | 1058814 → 604208 | 1 / 256 |
| Child graph | off | 94.041 / 96.458 | 88.75 / 90.209 | -5.6% | 1292 | 292848 → 292864 | 1 / 256 |
| Child graph | on | 579.917 / 587.083 | 245.333 / 248.917 | -57.7% | 19997 → 4893 | 2605519 → 1230640 | 1 / 256 |
| Policy | off | 112.833 / 115.333 | 115.125 / 118.042 | +2.0% | 1301 | 292584 → 292600 | 1 / 256 |
| Policy | on | 282.375 / 285.375 | 155.833 / 158.584 | -44.8% | 7958 → 2582 | 1036056 → 456488 | 1 / 256 |
| Imported policy | off | 112.875 / 114.042 | 115 / 117.666 | +1.9% | 1301 | 292584 → 292600 | 1 / 256 |
| Imported policy | on | 308.583 / 313.25 | 155.917 / 158.333 | -49.5% | 8982 → 2582 | 1039640 → 456488 | 1 / 256 |
| Conditional graph | off | 96.917 / 99.667 | 91.333 / 93.667 | -5.8% | 1292 | 292848 → 292864 | 1 / 256 |
| Conditional graph | on | 296.25 / 301.292 | 146.625 / 150.125 | -50.5% | 8981 → 2325 | 1058992 → 604208 | 1 / 256 |
| Identity | off | 81.333 / 82.792 | 75.667 / 76.959 | -7.0% | 1293 | 301040 → 301056 | 1 / 256 |
| Identity | on | 297.917 / 301.667 | 139.583 / 141.917 | -53.1% | 9494 → 2582 | 1069400 → 614448 | 1 / 256 |

### Column execution and trace JSON for 256 rows

| Workload | Trace | 93df5df4 | Worktree | Δ p50 | Allocations | Bytes | Lane calls / rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inline graph | on | 285.416 / 289.917 | 240.209 / 246 | -15.8% | 8479 → 5407 | 1059028 → 974072 | 1 / 256 |
| Child graph | on | 640.167 / 649.208 | 621.417 / 626.583 | -2.9% | 19495 → 16934 | 2700974 → 2719655 | 1 / 256 |
| Conditional graph | on | 294 / 297.666 | 245.458 / 246.875 | -16.5% | 8479 → 5407 | 1058173 → 973385 | 1 / 256 |
| Identity | on | 296.75 / 300.208 | 254.792 / 257 | -14.1% | 8983 → 6167 | 1056360 → 971744 | 0 / 0 |

The V1 single-request medians in the same run were inline graph 2.958 / 4.167, child graph 5.125 / 8.584, conditional graph 3.042 / 4.292, identity 2.5 / 3.667 µs (trace off / on).

### Composition

The independent composition checks alternate direct and nested evaluation and compare their outputs. Values are medians in microseconds per call.

| Program | Rows | Items / row | Inline | Child or import |
| --- | ---: | ---: | ---: | ---: |
| Graph | 128 | 1 | 0.667 | 0.833 |
| Graph | 128 | 20 | 7.208 → 7 | 8.75 → 8.583 |
| Graph | 1024 | 1 | 1.959 → 1.958 | 2.708 → 2.625 |
| Graph | 1024 | 20 | 54.958 → 55.334 | 66.916 → 67.209 |
| Policy | 128 | 1 | 0.667 → 0.791 | 0.667 → 0.792 |
| Policy | 1024 | 1 | 1.958 | 1.958 → 1.917 |

### Distribution and regressions

The matched harness produced 200 cases per build, including 192 compiled cases. For each mode, the table summarizes the change in each case’s median and tail. The last column counts cases whose p50 increased by more than 10% and at least 0.1 µs.

| Mode | Trace | Cases | Median Δ p50 | Median Δ p95 | Slower |
| --- | --- | ---: | ---: | ---: | ---: |
| columns | off | 24 | +0.6% | 0.0% | 0 |
| columns | on | 24 | -69.3% | -69.4% | 0 |
| wide | off | 16 | 0.0% | +0.1% | 0 |
| wide | on | 16 | -69.5% | -69.3% | 0 |
| nullable | off | 24 | 0.0% | 0.0% | 0 |
| nullable | on | 24 | -64.7% | -65.0% | 0 |
| single | off | 6 | -1.5% | -1.5% | 0 |
| single | on | 6 | -29.0% | -27.5% | 0 |
| batch | off | 24 | -4.4% | -2.6% | 0 |
| batch | on | 24 | -49.4% | -48.8% | 0 |
| json | on | 4 | -15.0% | -14.8% | 0 |
| v1 | off | 4 | +1.5% | +1.4% | 0 |
| v1 | on | 4 | +0.5% | +0.5% | 0 |

Largest relative increases in p50 and p95, including short calls where timer resolution matters. The paired counts compare the corresponding runs.

| Case | 93df5df4 | Worktree | Δ p50 | Δ p95 | Slower p50 pairs |
| --- | ---: | ---: | ---: | ---: | ---: |
| identity/nullable/false/256 | 0.292 / 0.334 | 0.333 / 0.334 | +14.0% | 0.0% | 2 |
| identity/columns/false/256 | 0.292 / 0.334 | 0.333 / 0.334 | +14.0% | 0.0% | 2 |
| policy/columns/false/1 | 0.458 / 0.5 | 0.5 / 0.542 | +9.2% | +8.4% | 3 |
| policy/nullable/false/1 | 0.458 / 0.5 | 0.5 / 0.542 | +9.2% | +8.4% | 3 |
| imported/nullable/false/1 | 0.459 / 0.5 | 0.5 / 0.5 | +8.9% | 0.0% | 2 |
| policy/wide/false/1 | 0.625 / 0.666 | 0.666 / 0.708 | +6.6% | +6.3% | 2 |
| inline/wide/false/1 | 0.666 / 0.667 | 0.667 / 0.708 | +0.2% | +6.1% | 2 |
| nested/nullable/false/1 | 0.625 / 0.667 | 0.666 / 0.708 | +6.6% | +6.1% | 3 |

### Streaming holdouts

The separate streaming matrix uses 64 rows and 19 repetitions per case. Execution excludes packing and consuming the result. The p95 here is across case medians. Both builds reported the same fault counts for all cases. Some fixtures deliberately return errors.

| Corpus | Cases | With faults | Median | p95 | Median Δ | Allocated bytes (median) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| fixtures | 117 | 64 | 162.833 → 156.792 | 26999.833 → 26420 | -2.6% | 592929 → 589535 |
| generated-policy | 40 | 2 | 459.125 → 436.833 | 615.875 → 584.208 | -5.3% | 1040607 → 1030179 |
| anchor-policy | 1 | 0 | 594.5 → 554.667 | 594.5 → 554.667 | -6.7% | 1643352 → 1578104 |

Largest holdout regressions by relative and absolute p50 increase

| Case | 93df5df4 | Worktree | Δ p50 | Allocated bytes | Slower pairs |
| --- | ---: | ---: | ---: | ---: | ---: |
| 8k.json | 8807.292 | 9103.042 | +3.4% | 12484780 → 4241308 | 3 |
| custom.json | 37.458 | 38.541 | +2.9% | 198576 → 198144 | 3 |
| error-missing-output.json | 8.334 | 8.542 | +2.5% | 25800 → 25832 | 2 |
| table-loop.json | 44.084 | 45.084 | +2.3% | 264696 → 259690 | 3 |
| decision-table-shipping.json | 103.625 | 105.875 | +2.2% | 311768 → 320144 | 3 |
| company-analysis.json | 28673.667 | 28893.625 | +0.8% | 30768156 → 30773508 | 2 |
| credit-analysis.json | 28709.417 | 28862.083 | +0.5% | 30639084 → 30638380 | 2 |
| function.json | 27237.125 | 27381.75 | +0.5% | 28843904 → 28843984 | 2 |
| warehouse-cross-docking.json | 167.833 | 170.75 | +1.7% | 580389 → 589535 | 3 |

## What changed in the profiles

Sampling the nested trace writer showed the serializer turning an already encoded list of child events back into a JSON tree. The writer now collects the child values once and streams empty event headers. At 256 rows, collecting the child trace took 158 µs, down from 500.292 µs. Writing the complete trace still took 621.417 µs including execution. The latter allocated 18,681 more bytes than the starting version despite making 2,561 fewer allocations.

A second sample found the recursive isolation routine on the scalar validation path. Row assembly now moves owned scalars and copies only mutable containers through the identity map. The compiler shares each prepared destination with the corresponding assignment and result. The two nullable policies each validated 11 rows out of 256. Their median time fell from 7.959 to 7.792 µs.

Across untraced dense column cases the median p50 change was +0.6%. At 256 rows both untraced graphs matched the starting median, while the two policy medians rose by 42 ns. The largest relative increase in this group was the identity projection, up 41 ns. The returned column descriptors cost eight additional bytes per field. This accounts for 16 extra bytes for the graph and 40 for the policy. The independent 128-row composition check also showed a slowdown of about 0.125 µs for both policy variants. The 1,024-row variants were flat or slightly faster.

Among the streaming workloads, `8k.json` slowed down in all three pairs by a median of about 0.30 ms per 64 rows while allocated bytes dropped from 12.48 MB to 4.24 MB. The data does not establish a cause for the time increase. No fixture-specific execution path was added.

## Costs and limits

- Ordered effects, schema checks, history, mutable aliases, host calls, dynamic dependencies and overlapping field writes can require private records. The scheduler still submits expressions to Lane with active rows. It processes record work in windows of up to 1,024 requests. Individual lists and outputs require storage proportional to their contents.
- JSON operands require conversion to Lane-compatible values. Projection can limit conversion to the required roots. A record result, an overlay with corrected values or a nonborrowable intermediate can require materialization. Selected passthrough fields retain a source and indices until requested as standalone columns. Exporting a grouped result as a flat dynamic column also materializes its values.
- List layouts borrow offsets for the full domain. Reordered parents need a new offset vector and child indices. Field versions can be reused across statically disjoint joins. Traced branching graphs and graphs requiring mutable receivers use the scope scheduler. Invalid expressions retain a compiled failure that is raised when their branch runs.
- Schema validation observes declared fields even if a rule does not read them. Complex schemas can require checking every row. Date conversion can rebind an individual row. Native graph schema failures follow physical field order. Record inputs and date-converting schemas resolve competing errors in path order, which can change the first diagnostic across representations.
- Timings are local observations. The assertion about temporary allocations applies only to warmed dense and wide untraced arithmetic.

## Reproduction

Run from each source root with the locked dependencies available locally. Use separate target directories. Build both releases with the same flags. Run the three benchmark commands in each source root in the paired order above, retaining the output of each run separately.

~~~sh
export RUSTC_WRAPPER=""
export CARGO_TARGET_DIR="$PWD/target"
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_OPT_LEVEL=1
cargo test --locked --offline -p zen-engine --tests --no-fail-fast
cargo test --locked --offline -p zen-engine --features arbitrary_precision --tests --no-fail-fast
cargo test --locked --offline -p zen-engine --features arbitrary_precision \
  --test compiled --test lane_census -- --ignored wide_inputs_match_the_walker lane_census_matches_the_vm --nocapture

export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none
cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
  --test distributions --test columnar_composition --test policy_parity --test bench_matrix --no-run

REPS=101 cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
  --test distributions -- --ignored --exact distributions --nocapture
cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
  --test columnar_composition --test policy_parity -- --ignored inline_vs_ --nocapture
BENCH_STREAM=1 BENCH_ALLOC=1 BENCH_ONLY=generated,fixtures BENCH_ROWS=64 BENCH_REPS=19 \
  BENCH_OUT="$PWD/target/stream-results.jsonl" cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
  --test bench_matrix -- --ignored --exact bench_matrix --nocapture
~~~

The distribution test prints one JSON object per case with nanosecond timings, allocation counts, retained blocks, materialization counters and actual Lane submissions. FILTER restricts it to a case substring. The full runs here used an optimized test profile with debug symbols disabled. The timing measurements used the separate release profile above.
