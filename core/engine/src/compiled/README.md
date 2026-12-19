# Compiled evaluation

`EngineVersion` selects the V1 walker or the V2 compiler. The default remains V1. A caller can select V2 with `.with_version(EngineVersion::V2)`. The shapes of an input and the choice to trace are evaluation details. They must not select a different set of language rules.

The same flag applies to single, batch and native column calls. A bulk caller that previously relied on automatic compilation must now select V2 explicitly. V1 evaluates each row in input order and adapts its results and legacy traces to the requested output. V2 resolves a dynamic policy and its imports once per nonempty batch. A later invocation can see updated documents.

## Execution model

Both frontends emit [logical steps](runtime/mod.rs) with an action, source observation and identity requirements. Graph lowering uses a local target key until the loader resolves the function. The [linker](runtime/link.rs) consumes those steps and makes one table of physical instructions. Function IDs, source sites, slots and field registers are distinct types. An instruction reads a slot, join or set of endings, optionally selects a field or opens a mapped domain, executes an operation and publishes its result.

| Stage | Graph | Policy |
| --- | --- | --- |
| Resolve | [Bind child keys](graph/link.rs) to function IDs and external sites. A failed load faults when that site executes. | [Resolve imports](policy/artifact.rs) and map property reads to their writers in the current snapshot. |
| Lower | [Emit operands](graph/lower.rs) with ranked edges, branch masks, selectors, history reads and publication modes. | [Emit operands](policy/lower.rs) in dependency order. Conditional reads demand functions only for the selected rows. |
| Link | Compute effects through calls, bind output slots, fuse compatible Lane stages and retire dead slots. | Same linker. Writer visits are tracked per request when a writer can be reached through multiple demands. |
| Execute | [Enter a function](runtime/execute.rs) with a row selection. A child returns its result slot, per-row errors and observations. | Same frame and kernels. A synchronous invocation has no external host services. |
| Observe | [Graph traces](trace/collect.rs) use the input, output and facts for each visited site. | [Policy traces](policy/observe.rs) use ordered facts and writes. Enhanced traces additionally retain projected operands. |

The [dependency and effect analysis](runtime/effects.rs) visits callees and demanded writers before their consumers. It follows receivers through aliases and records the source of each possible write. Cycles get conservative summaries. [Operation proofs](runtime/proof.rs) establish which instructions can use independent fields. The [execution plan](runtime/plan.rs) specifies input ownership, protection, wave order, history and publication. A rejected guard selects its general schedule before the first issue.

[Dynamic loading](prepared.rs) rechecks the required keys in loader order. A stable source identity reuses the linked closure. On replacement, resolution resumes with the answers already received and discovers the new successors. Graph links depend on remaining depth and history settings. Each graph with dictionary references checks its own imports and binds a fresh validation snapshot on change. A recorded trace retains the source coordinates from its own invocation.

A [frame](runtime/execute.rs) owns local slots and maps selections back to request coordinates. A failed row leaves the active set. [Control flow](runtime/flow.rs) respects activated edges and their ordering, including late sinks. Dense execution can retire a slot after its last use. Other groups still using a slot must finish before it can be released.

The [scratch plan](runtime/scratch.rs) sizes frame slots, saved results and the widest register file during linking. One VM reuses register storage across straight blocks, masked branches and bound selectors or table cells. Nested frames borrow separate storage while a parent is live. A completed activation clears its slots, observations and errors before lending its capacity to the next wave. Scratch with borrowed inputs stays inside one evaluation.

The linker allocates [column registers](runtime/registers.rs) for straight-line computations after Lane fusion. Both frontends share the allocator. An external field is bound once, each write defines a new register, and an instruction releases its last reads. A replacement hides prior fields. A patch merges the previous version before a dependent read. Escaping versions, insertion order and untouched columns form a record at the next boundary. Guards run before issuing a block. Overlapping object receivers, history, observations, dynamic scopes and competing routes can require individual publication points.

At a [branch](runtime/registers/branches.rs), a slot names an edge mask and a set of field versions. The VM issues the same Lane operands in the original row coordinates. A join merges only differing versions in incoming edge order. It keeps the first live value intact, applies later patches and tracks insertion positions for changed keys. Competing arms can share this schedule when pruning preserves instruction order through a common sink. Otherwise the route scheduler retains each cohort's execution order. Mixed replacement and pass-through schemas, history, observable writes and opaque receivers can require record publication.

Selectors, predicates and lookup cells use the same indexed Lane arguments. Their register file belongs to the current selection. A table header replaces the local `$` reference, and a demand or an ordered write can introduce a new set of bindings.

[Lane](../../../expression/src/lane/mod.rs) owns expression semantics. The [kernel](runtime/kernel.rs) binds input sites to columns or row scopes and maps faults back to source stages. Each expression owns its private local variables. Shared object mutations remain visible within one request. A fused region uses Lane wires for intermediate results and keeps its source operations for tracing and cases where forwarding would bypass observable publication.

[Lookup](runtime/lookup.rs) handles first-hit records, all matching records and ordered column assignments. Rule order, empty cells, repeated outputs and the point at which a write becomes visible are part of the operand. A match or table may need selected writers before committing its values. Ordinary indexed selection intersects candidates, including fallback rules, before running predicates. Enhanced observation can inspect skipped cells in a private header context. It must preserve the live header and avoid extra draws. [Faults](runtime/faults.rs) count newly failed rows so successful issues can keep their selection. A runtime error never triggers a second evaluation.

## Layout binding

An [expression](runtime/expression.rs) assigns each Lane read site its operand and records which lists need only offsets. A [layout](runtime/layout.rs) binds ordered field names to positions, including duplicate declarations and physical ancestors. Selections share the layout. Reordering or removing fields invalidates it. Appending a field advances the layout identity while retaining proven prefix positions. Small records use direct comparisons. Larger records use bounded worker caches. A hash match still requires equality of the ordered names.

A name match does not establish a type. [Lane hints](runtime/expression/shape.rs) come from the current physical columns. Wide list hints live on the immutable input or packed list descriptor. The program cache uses the complete kind signature. Row masks, actual offsets, values, aliases and demand visits stay local to the invocation.

A [policy program](policy/requirements.rs) links its goal dependencies and validation requirements together. The [input guard](runtime/layout/input.rs) distinguishes raw columns from the expanded execution layout. It checks nested names and wrappers when schema positions depend on them. Scalar kinds, dictionary codes, list windows, reference pools and date text stay local to the input. An opaque or layered row takes the full validation path before it can issue work.

Repeated predicates share the outer shape of each active receiver until the kernel changes the root or refreshes its input. [History projection](runtime/plan.rs) selects only the required snapshots before broadcasting values to children. Missing or non-object snapshots retain their full Lane semantics. Record export and JSON encoding can reuse field names and positions. Current cells, presence masks and row-specific insertion order always come from the live result.

## Storage and identity

[Input](input.rs) carries columns, presence information, original coordinates and context. The [row adapter](shred.rs) can project compatible objects into columns. A missing field differs from an explicit null. [Data](runtime/data.rs) preserves field presence and insertion order separately from validity. Selections retain their mapping to the source. Disjoint waves share a location map when they return compatible layouts.

Use [borrowed probes](leaf/access.rs) for shape and presence. `Leaf::read` and `Data::read` expose neither a Lane buffer nor an interior-mutable handle. A value consumer explicitly requests `materialize`, `materialize_field` or `materialize_row`. Lane uses `materialize_lane_column` to prefer a projected view. A contiguous consumer uses `materialize_column`. The census records row, object, list and item reconstruction separately from view selection.

[Block admission](runtime/registers.rs) binds an actual selection and layout or borrows a guarded writer index. Only the resulting live block can issue and publish its registers. A masked interval owns the corresponding branch guard. [Call bindings](runtime/bindings.rs) distinguish borrowed arguments, writable arguments with redirects and mapped receivers protected by their owner. [Member writes](runtime/domain.rs) open the precise selected receiver with the linked member proof. Only independent item shells can omit owner injection and write fields together. Repeated or observed shells use mutable receiver access after isolation.

The input boundary isolates mutable handles across requests while preserving aliases within one request. A patch may retain a shared object or delete a null field in a distinct object of the same shape. Preserve the relevant receiver before splitting the input between a child and its caller, multiple readers or history. Graph table outputs take independent snapshots. [Merge](merge.rs) handles overlapping values and representation-sensitive equality.

## Nested execution

A [domain](runtime/domain.rs) connects each item to its immediate owner and ordinal. Repeated offsets can denote an empty list. The selection, evaluation context, failures, trace and output must all use the same coordinates. Nested calls use the same function table. Depth and history travel with the call. A pure repeated call may reuse a result with identical bindings and selection, retaining a trace event for each call.

The [call linker](runtime/bindings.rs) propagates field reads through nested calls and tracks which inherited fields a caller uses. A selector translates input paths into caller coordinates. For an eligible replacement the call maps return demand through output paths and sole endings. The register file can then publish only required versions. A mapped list with a sole consumer can project its item fields independently of its offsets. Reused calls retain the union of their consumers’ inputs and keep the original result for each caller to project. Narrowing publication preserves computations that may fail or have effects.

The [register call proof](runtime/proof.rs) identifies a complete child interval with optional graph entry and ending copies. After the depth check, selection and normalization, its actual argument must pass the ordinary block guard. The caller can then issue the interval synchronously with the same column kernel as an inline block. The terminal observes surviving rows before the silent ending removes null fields. The census distinguishes `register child`, `register child shape rejected` and `general child`, and records allocated and reused storage separately from frame entries.

The general frame also serves conditional writers. A closed activation can finish synchronously when the remaining chain fits both the depth and stack budgets. Validation, host calls, recursion and deeper chains keep a resumable future. Code chooses the calling convention before execution. A suspended operation resumes in its original frame.

A conditional demand shares writer visits with its activation. It selects the bound paths before gathering rows and returns only changed destinations. An assignment through a shared object returns the receiver without repeating the write. Whole-record consumers, full graph observations, inherited history, opaque services and alias-sensitive shapes can require complete views. A direct mapped call starts a fresh set of visits for each item.

A named domain binds an item alongside its enclosing scope. An anonymous domain passes the item as the argument. Independent items execute together. If a later item can see a previous write, waves preserve ordinal order within each parent. Map results use [record columns](leaf/records.rs) where possible. Incompatible shapes can require assembling result objects. Decide the execution order before running any item.

[Output](output.rs) joins compatible tiles by position and rebases list offsets. A row adapter, columnar consumer or trace encoder can request a different physical representation of the same execution. Trace encoding uses recorded facts and does not rerun expressions. [JavaScript reuse](host/function/purity.rs) requires a separate check of lexical state and observable effects.

## Checking a change

* [Instruction tests](runtime/tests.rs), [normalized plans](equivalence.rs) and [composition tests](composition.rs) assert the executed paths as well as results, including dynamic loaders, observed calls, conditional imports, nested lists and tile boundaries.
* [Compiled API tests](../../tests/compiled_api.rs) cover version routing, dynamic imports and irregular columns. [Subdecision tests](../../tests/columnar_subdecisions.rs) cover child calls with tracing on and off.
* [Test controls](controls.rs) compare physical paths against the same logical answers. They are thread-local and test-only. Poll the full evaluation future on the same thread.
* [Version parity](../../tests/version_parity.rs) and [policy parity](../../tests/policy_parity.rs) exercise public entry points. Check equivalent inputs, neighboring failures, repeated calls, trace settings and mask boundaries. Compare arrays in order and distinguish missing from null. A success on only one side is a finding.
* For warm columns, run the ignored [matrix](../../tests/bench_matrix.rs) with `BENCH_STREAM=1`, select cases with `BENCH_CASE` and choose rows with `BENCH_ROWS`. The timed kernel includes dropping the returned columns. Packing, first execution, full row consumption and trace encoding are separate. Inspect skipped layouts and row errors before comparing times.
* Use separate passes with `BENCH_ALLOC=1`, `BENCH_TRACE=1` or `ZEN_CENSUS=1`. The allocator reports requested bytes and incremental peak live bytes on the calling thread. The census counts work at selected operators. Its byte counts cover the named buffers and exclude heap descendants.
