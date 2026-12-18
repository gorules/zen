# Compiled evaluation

`EngineVersion` selects the V1 walker or the V2 compiler. The default remains V1. A caller can select V2 with `.with_version(EngineVersion::V2)`. The shapes of an input and the choice to trace are evaluation details. They must not select a different set of language rules.

The same flag applies to single, batch and native column calls. A bulk caller that previously relied on automatic compilation must now select V2 explicitly. V1 evaluates each row in input order and adapts its results and legacy traces to the requested output. V2 resolves a dynamic policy and its imports once per nonempty batch. A later invocation can see updated documents.

## Execution model

Both frontends build [bodies of typed steps](runtime/mod.rs). The [linker](runtime/link.rs) makes one function table. A step reads a slot, join or set of endings, optionally selects a field or opens a mapped domain, executes an operation and publishes its result. A slot contains a row domain and fields. A field can be borrowed, selected, sparse, computed or already materialized.

| Stage | Graph | Policy |
| --- | --- | --- |
| Resolve | [Bind child keys](graph/link.rs) to function IDs and external sites. A failed load faults when that site executes. | [Resolve imports](policy/artifact.rs) and map property reads to their writers in the current snapshot. |
| Lower | [Emit operands](graph/lower.rs) with ranked edges, branch masks, selectors, history reads and publication modes. | [Emit operands](policy/lower.rs) in dependency order. Conditional reads demand functions only for the selected rows. |
| Link | Compute effects through calls, bind output slots, fuse compatible Lane stages and retire dead slots. | Same linker. Writer visits are tracked per request when a writer can be reached through multiple demands. |
| Execute | [Enter a function](runtime/execute.rs) with a row selection. A child returns its result slot, per-row errors and observations. | Same frame and kernels. A synchronous invocation has no external host services. |
| Observe | [Graph traces](trace/collect.rs) use the input, output and facts for each visited site. | [Policy traces](policy/observe.rs) use ordered facts and writes. Enhanced traces additionally retain projected operands. |

A [frame](runtime/execute.rs) owns local slots and maps selections back to request coordinates. A failed row leaves the active set. [Control flow](runtime/flow.rs) respects activated edges and their ordering, including late sinks. Dense execution can retire a slot after its last use. Other groups still using a slot must finish before it can be released.

The linker allocates [column registers](runtime/registers.rs) for straight-line computations after Lane fusion. Both frontends share the allocator. An external field is bound once, each write defines a new register, and an instruction releases its last reads. A replacement hides prior fields. A patch merges the previous version before a dependent read. Escaping versions, insertion order and untouched columns form a record at the next boundary. Guards run before issuing a block. Overlapping object receivers, history, observations, dynamic scopes and competing routes can require individual publication points.

At a [branch](runtime/registers/branches.rs), a slot names an edge mask and a set of field versions. The VM issues the same Lane operands in the original row coordinates. A join merges only differing versions in incoming edge order. It keeps the first live value intact, applies later patches and tracks insertion positions for changed keys. Competing arms can share this schedule when pruning preserves instruction order through a common sink. Otherwise the route scheduler retains each cohort's execution order. Mixed replacement and pass-through schemas, history, observable writes and opaque receivers can require record publication.

Selectors, predicates and lookup cells use the same indexed Lane arguments. Their register file belongs to the current selection. A table header replaces the local `$` reference, and a demand or an ordered write can introduce a new set of bindings.

[Lane](../../../expression/src/lane/mod.rs) owns expression semantics. The [kernel](runtime/kernel.rs) binds input sites to columns or row scopes and maps faults back to source stages. Each expression owns its private local variables. Shared object mutations remain visible within one request. A fused region uses Lane wires for intermediate results and keeps its source operations for tracing and cases where forwarding would bypass observable publication.

[Lookup](runtime/lookup.rs) handles first-hit records, all matching records and ordered column assignments. Rule order, empty cells, repeated outputs and the point at which a write becomes visible are part of the operand. A match or table may need selected writers before committing its values. A runtime error never triggers a second evaluation.

## Storage and identity

[Input](input.rs) carries columns, presence information, original coordinates and context. The [row adapter](shred.rs) can project compatible objects into columns. A missing field differs from an explicit null. [Data](runtime/data.rs) preserves field presence and insertion order separately from validity. Selections retain their mapping to the source. Disjoint waves share a location map when they return compatible layouts.

Use a [leaf](leaf/column.rs) to carry physical values. Use `borrowed()` to inspect an existing buffer, `lane_column()` for a Lane input and `column()` when a consumer needs contiguous values. Index arrays, offsets and masks can still allocate. Public row consumption, host calls, dynamic scopes and identity-sensitive writes can require object materialization.

The input boundary isolates mutable handles across requests while preserving aliases within one request. A patch may retain a shared object or delete a null field in a distinct object of the same shape. Preserve the relevant receiver before splitting the input between a child and its caller, multiple readers or history. Graph table outputs take independent snapshots. [Merge](merge.rs) handles overlapping values and representation-sensitive equality.

## Nested execution

A [domain](runtime/domain.rs) connects each item to its immediate owner and ordinal. Repeated offsets can denote an empty list. The selection, evaluation context, failures, trace and output must all use the same coordinates. Nested calls use the same function table. Depth and history travel with the call. A pure repeated call may reuse a result with identical bindings and selection, retaining a trace event for each call.

The [call linker](runtime/bindings.rs) propagates field reads through nested calls and tracks which inherited fields a caller uses. A selector translates input paths into caller coordinates. A return maps fields through its output path after child execution. Reused calls keep the union of their consumers’ inputs and retain the original result before each caller applies its own projection. Every child instruction still executes, including computations whose outputs cannot escape.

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
