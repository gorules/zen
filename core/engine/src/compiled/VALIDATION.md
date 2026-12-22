# Compiled execution verification

Measurements used Rust 1.98.1 on ARM64 macOS in the isolated worktree. The baseline is an earlier measurement of this new implementation in the same worktree. The V1 rows use the supplied interpreter.

## Checks

| Suite | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Engine, default features | 988 | 2 | 27 |
| Engine, arbitrary precision | 1004 | 0 | 23 |

The totals overlap. Ignored diagnostics and benchmarks below were run separately. No reference data was regenerated.

The two default-feature failures are in the existing V1 tests in `tests/engine.rs`. Both construct `DecisionEngine::default()`, which selects the interpreter. Calling `compile()` on that decision prepares the content without switching engine versions.

- `engine_graph_tests` expects `23.33333333333333` for `percentOverThreshold` in the environmental compliance fixture. The interpreter returns `23.333333333333333333333333330`.
- `engine_snapshot_tests` expects the arbitrary-precision JSON number wrapper for the insurance commission example. Default-feature serialization emits ordinary JSON numbers.

Both checks pass with `arbitrary_precision`. The interpreter, Lane, expected values and snapshots were left unchanged.

- Golden outcome replay covers graph and policy specifications, graph fixtures, policy fixtures, generated policies and the anchor policy. The live walker and driver supply additional comparisons.
- Golden trace replay covers 14,837 graph cases across seven variants and 8,427 policy cases across workspace, batch and enhanced evaluation. Of the policy cases, 7,200 also exercise three engine entry points. This gives 150,740 variant comparisons. Performance fields are normalized by the supplied harness.
- The wide-input interpreter replay used 256 generated requests per fixture. All 115 fixtures matched, including the physical layouts the test could build. The Lane census reported no compilation or execution differences across 834,252 runs. It reported 311 nondeterministic skips.
- The access tests change buffers, widths and validity on warmed layouts. They check borrowed scalar and bitmap identity, offsets at two list depths, six leaves in one submission, and three submissions across a two-parent join without input or join records.
- Source review covered dependencies, ordered effects, ownership, release points, host boundaries and trace snapshots. Serena navigation was scoped to this worktree. The final jscpd scan of 32 Rust files found no clones at eight lines and 70 tokens.

## Warm measurements

Release builds used fat LTO, one codegen unit and line tables. Each cell shows **p50 / p95 in microseconds per call**. For each of three runs, the harness took eight warmups then 101 timed samples. The table reports the median of the three p50s and the median of the three p95s. Calls include disposal of the result. Building inputs, collecting diagnostic counters and measuring allocations take place outside the timed samples. Trace construction is included when selected. The JSON rows include writing all trace documents.

The graph calculates a status from three integers and tests it for eligibility. The nested graph calls the same calculation through a loader. The policy performs equivalent writes and its importer has no local blocks. The conditional holdout uses a different expression. The wide layout adds 17 unrelated columns, including nullable text. The nullable layout removes one required operand starting at index 3 and every 23 rows thereafter.

### Columnar requests with 256 rows

| Workload | Trace | p50 / p95 (µs) | Allocations | Allocated bytes | Lane calls / rows |
| --- | ---: | ---: | ---: | ---: | ---: |
| Inline graph | off | 1.834 / 1.875 | 10 | 5424 | 1 / 256 |
| Inline graph | on | 199.958 / 201.417 | 7700 | 771281 | 1 / 256 |
| Child graph | off | 2.083 / 2.125 | 10 | 5424 | 1 / 256 |
| Child graph | on | 502.667 / 509.917 | 18716 | 2318003 | 1 / 256 |
| Policy | off | 1.75 / 1.792 | 10 | 6744 | 1 / 256 |
| Policy | on | 167.125 / 169.625 | 6669 | 752448 | 1 / 256 |
| Imported policy | off | 1.75 / 1.792 | 10 | 6744 | 1 / 256 |
| Imported policy | on | 191.833 / 193.458 | 7693 | 756032 | 1 / 256 |
| Conditional holdout | off | 2.708 / 2.75 | 10 | 5424 | 1 / 256 |
| Conditional holdout | on | 200.541 / 201.584 | 7700 | 771451 | 1 / 256 |
| Borrowed identity | off | 0.292 / 0.334 | 2 | 2928 | 0 / 0 |
| Borrowed identity | on | 208.167 / 209.209 | 8204 | 771174 | 0 / 0 |

The fused arithmetic and comparison use one actual Lane submission. The identity projection borrows both buffers and skips Lane. Each matched columnar case above and its wide counterpart recorded zero input or result records and zero exported value-buffer bytes. These counters cover explicit engine operations. They do not count every processor memory move, Lane register write or JSON scalar conversion.

The thread-local test allocator measures allocations and reallocations, with bytes counted as positive growth. For dense and wide untraced matched calculations at 1, 17, 256 and 1,025 rows, the harness asserts that all allocated blocks and bytes remain live when the result is returned. The result owns the buffers, column descriptors and row error slots. This check does not establish allocation-free execution for arbitrary programs, row results, traced runs, validation, host calls or dynamic scopes.

### Input width and validity

| Workload | Wide | Wide traced | Nullable | Nullable traced | Nullable row checks |
| --- | ---: | ---: | ---: | ---: | ---: |
| Inline graph | 1.958 / 2 | 200.833 / 202.334 | 3.792 / 3.834 | 215.709 / 218.167 | 0 |
| Child graph | 2.167 / 2.209 | 527.625 / 533.333 | 4.583 / 4.666 | 542.5 / 550.875 | 0 |
| Policy | 1.917 / 1.959 | 166.375 / 169.209 | 8.042 / 8.167 | 164.875 / 169.583 | 11 |
| Imported policy | 1.917 / 2 | 191.917 / 192.917 | 8 / 8.084 | 189.75 / 192.208 | 11 |

### Scaling, one batch per call

| Native columns | 1 row | 17 rows | 256 rows | 1,025 rows |
| --- | ---: | ---: | ---: | ---: |
| Inline graph | 0.583 / 0.625 | 0.625 / 0.667 | 1.834 / 1.875 | 4.625 / 4.709 |
| Inline graph traced | 1.542 / 1.584 | 14.25 / 14.5 | 199.958 / 201.417 | 784.458 / 789.834 |
| Child graph | 0.666 / 0.708 | 0.708 / 0.75 | 2.083 / 2.125 | 5.333 / 5.417 |
| Child graph traced | 2.875 / 2.917 | 34.25 / 34.917 | 502.667 / 509.917 | 1978.291 / 1991.334 |
| Policy | 0.458 / 0.5 | 0.5 / 0.542 | 1.75 / 1.792 | 4.458 / 4.625 |
| Policy traced | 1.25 / 1.292 | 11.625 / 11.709 | 167.125 / 169.625 | 668.333 / 675.334 |
| Imported policy | 0.458 / 0.5 | 0.5 / 0.542 | 1.75 / 1.792 | 4.375 / 4.458 |
| Imported policy traced | 1.375 / 1.667 | 13.333 / 13.417 | 191.833 / 193.458 | 761.875 / 769.584 |

### Record inputs and serialization

| Workload | Single V1 | Single compiled | 256 records | 256 columns + trace JSON |
| --- | ---: | ---: | ---: | ---: |
| Inline graph | 3.042 / 3.167 | 1.292 / 1.375 | 93.666 / 95.375 | — |
| Inline graph traced | 4.25 / 4.375 | 2.292 / 2.375 | 289.833 / 293.791 | 288.084 / 296.375 |
| Child graph | 5.208 / 5.417 | 1.375 / 1.417 | 93.75 / 94.584 | — |
| Child graph traced | 8.625 / 8.875 | 3.708 / 3.792 | 592.292 / 600.375 | 651.667 / 656.458 |
| Policy | — | 1.042 / 1.167 | 114.25 / 116.792 | — |
| Policy traced | — | 1.875 / 1.917 | 283.083 / 287.167 | — |
| Imported policy | — | 1.125 / 1.166 | 113.041 / 114.792 | — |
| Imported policy traced | — | 2 / 2.042 | 308.041 / 311.916 | — |
| Conditional holdout | 3.125 / 3.25 | 1.333 / 1.375 | 96.875 / 98.459 | — |
| Conditional holdout traced | 4.417 / 4.541 | 2.333 / 2.375 | 294.208 / 297.333 | 288.708 / 291.625 |
| Borrowed identity | 2.542 / 2.667 | 1.25 / 1.333 | 81.25 / 82.625 | — |
| Borrowed identity traced | 3.709 / 3.833 | 2.333 / 2.375 | 294.625 / 298.042 | 296.083 / 299.875 |

A dash indicates an unmeasured combination. The record API returns objects for every successful request. Trace JSON is serialized on demand.

### Profile and regression review

The initial CPU samples showed request construction around child calls. After layout binding, Lane execution accounted for most samples under the arithmetic projection. Traced profiles also exposed nested document cloning and JSON patch construction. The final code transfers owned child events to the parent and defers serializing trace metadata. An allocation probe then isolated a request context, import traversal and an extra policy output vector. Only context-independent expressions can reuse the inert context. Clock reads, random draws, explicit pins and traces initialize a request context.

The table compares the first fat-LTO measurement with this revision at 256 rows. Timing can vary with scheduling, processor frequency and allocator state. These are local observations.

| Native columns | Baseline p50 (µs) | Final p50 (µs) | Baseline allocations | Final allocations |
| --- | ---: | ---: | ---: | ---: |
| Inline graph | 1.875 | 1.834 | 13 | 10 |
| Inline graph traced | 460.125 | 199.958 | 14646 | 7700 |
| Child graph | 258.917 | 2.083 | 3681 | 10 |
| Child graph traced | 1572.792 | 502.667 | 57961 | 18716 |
| Policy | 88.625 | 1.75 | 1298 | 10 |
| Policy traced | 436.292 | 167.125 | 13150 | 6669 |
| Conditional holdout | 2.792 | 2.708 | 13 | 10 |
| Conditional holdout traced | 465.542 | 200.541 | 14646 | 7700 |
| Borrowed identity | 1.25 | 0.292 | 15 | 2 |
| Borrowed identity traced | 457.667 | 208.167 | 15158 | 8204 |

Across 90 comparable compiled cases, the median of the three p50 measurements and the median of the three p95 measurements each matched or improved on the first baseline. V1 is excluded from that count. The first run was slower in several small workloads. The table shows individual regressions even where the median of three runs improved.

Looking at individual runs, 19 cases exceeded the baseline median at least once, and 20 exceeded the baseline p95 at least once. The table contains the four largest relative increases on each metric, with duplicates removed.

| Workload | Mode | Trace | Rows | Initial p50 / p95 | Run 1 | Run 2 | Run 3 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| policy | single | false | 1 | 1.542 / 2.5 | 2.625 / 3.25 | 1.041 / 1.167 | 1.042 / 1.125 |
| policy | batch | false | 1 | 1.625 / 1.792 | 2.75 / 2.875 | 1.167 / 1.25 | 1.083 / 1.125 |
| inline | single | false | 1 | 1.75 / 1.917 | 2.958 / 3.584 | 1.292 / 1.334 | 1.292 / 1.375 |
| inline | batch | false | 1 | 1.375 / 1.458 | 2.167 / 2.25 | 0.958 / 1 | 0.959 / 1 |
| identity | single | false | 1 | 1.625 / 1.708 | 2.416 / 2.459 | 1.25 / 1.291 | 1.25 / 1.333 |

The inline graph at 1,025 rows was particularly close to the baseline. Its untraced p50 was 4.625 µs initially and 4.625 µs in the final measurements. Sub-microsecond differences should be interpreted cautiously. A child boundary still increases trace work because the caller retains both the nested path and its own output event.

### Independent composition and fixture checks

The supplied composition benchmarks alternate the order of direct and nested evaluation and compare outputs before measuring. Here the graph uses a scalar or a list of 20 items per row. The policy computes a charge from a cart amount. Units are median microseconds per call.

| Program | Rows | Items / row | Inline | Child or import |
| --- | ---: | ---: | ---: | ---: |
| Graph | 128 | 1 | 1.75 | 2.042 |
| Graph | 128 | 20 | 19.125 | 23.292 |
| Graph | 1024 | 1 | 4.25 | 5.708 |
| Graph | 1024 | 20 | 80.417 | 96.708 |
| Policy | 128 | 1 | 1.625 | 1.667 |
| Policy | 1024 | 1 | 4.417 | 4.375 |

The supplied streaming benchmark used 64 rows and 19 repetitions per case. It times evaluation separately from packing and row consumption. The figures below summarize per-case medians across the corpus, so each fixture carries equal weight. A case with faults has at least one row returning an error. These corpora include invalid inputs and their timing results alone do not verify the outputs.

| Corpus | Cases | With faults | Median (µs) | p95 (µs) | Slowest | Time (µs) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| fixtures | 117 | 64 | 162.209 | 27108.542 | aml.json | 32496.125 |
| generated-policy | 40 | 2 | 451.062 | 727.958 | seed-27 | 857.834 |
| anchor-policy | 1 | 0 | 593.625 | 593.625 | anchor | 593.625 |

## Execution boundaries

- A compiled layout retains the names, types, site numbers and validation dependencies. Every evaluation borrows fresh operands. A first layout stays resident while up to seven other signatures share a bounded cache. Rebinding after eviction is possible.
- Pure field stages publish typed results into named destinations. Static disjoint joins use producer columns. Child decisions receive a view and nested list frames borrow offsets. A later stage can release the previous version after its last read. Trace snapshots and mutable references can extend those lifetimes.
- Ordered writes, dynamic demand, host code and unsupported physical layouts can require private records. These paths still submit expressions to Lane with the active rows. Record work runs in windows of up to 1,024 requests. Large individual lists and returned outputs still need storage proportional to their contents.
- A native batch keeps the field order of its physical layout for ordinary graph schema failures. Record inputs and schemas that convert dates resolve competing errors in path order. Several invalid fields can therefore produce a different first diagnostic when changing input representations.
- Policy validation checks declared fields even if no rule reads them. In the 256-row nullable arithmetic workloads, only the 11 affected rows need individual validation. More complex schemas can still require checking every row. Date conversion can rebind an individual row. The typed path does not guarantee zero allocations for these exceptions.

## Reproduction

Run from the worktree root with the locked dependencies available locally.

~~~sh
export CARGO_TARGET_DIR="$PWD/target"
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_OPT_LEVEL=1
cargo test --locked --offline -p zen-engine --tests --no-fail-fast
cargo test --locked --offline -p zen-engine --features arbitrary_precision --tests --no-fail-fast
cargo test --locked --offline -p zen-engine --features arbitrary_precision \
  --test compiled --test lane_census -- --ignored wide_inputs_match_the_walker lane_census_matches_the_vm --nocapture

export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none
for run in 1 2 3
do
  REPS=101 cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
    --test distributions -- --ignored --nocapture
done
cargo test --locked --offline --release -p zen-engine --features arbitrary_precision \
  --test columnar_composition --test policy_parity -- --ignored inline_vs_ --nocapture
BENCH_STREAM=1 BENCH_ALLOC=1 BENCH_ONLY=generated,fixtures BENCH_ROWS=64 BENCH_REPS=19 \
  BENCH_OUT="$PWD/target/stream-results.jsonl" cargo test --locked --offline --release   -p zen-engine --features arbitrary_precision \
  --test bench_matrix -- --ignored --exact bench_matrix --nocapture
~~~

The distribution test prints one JSON object per case with nanosecond timings, allocation counts, retained blocks, materialization counters and actual Lane submissions. FILTER restricts it to a case substring. The full runs here used an optimized test profile with debug symbols disabled. The timing measurements used the separate release profile above.
