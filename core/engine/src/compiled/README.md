# Compiled evaluation

`EngineVersion` selects the V1 walker or the V2 compiler. The default remains V1. A caller can select V2 with `.with_version(EngineVersion::V2)`. The shapes of an input and the choice to trace are evaluation details. They must not select a different set of language rules.

The same flag applies to single, batch and native column calls. A bulk caller that previously relied on automatic compilation must now select V2 explicitly. V1 evaluates each row in input order and adapts its results and legacy traces to the requested output. V2 resolves a dynamic policy and its imports once per nonempty batch. A later invocation can see updated documents.

## From input to output

[Input](input.rs) borrows columns, their presence masks, the evaluation context and any original rows. Row adapters can specialize for a single input. A nested graph takes its layout from the current call so that a previous caller cannot change the order of its fields. A null policy request denotes an empty record.

A selection maps compact rows to their original positions. Use that mapping both to pick the evaluation context, including random streams, and to place results, failures and traces. The graph and policy schedules share this contract while keeping their own traversal rules.

## Executable program

The [VM](vm.rs) dispatches an array of instructions indexed into typed operand pools. It enters a frame with a row selection, advances the program counter, retires registers after their last read and transfers control at a branch or return. A failed row leaves the active set. Graph and policy compilers decide which instruction to emit. The storage bindings implement individual instructions.

| Producer | Execution state | Control transfer |
|---|---|---|
| [Graph linker](graph/plan/run/tape.rs) | [Registers, masks and prior results](graph/plan/run/machine.rs) | Switch outcomes select successor blocks. Calls return result slots to the caller. |
| [Policy compiler](policy/schedule.rs) | [Columns and member offsets](policy/columnar/bytecode.rs) | A selected arm or rule demands a set of writers before publication. |
| The same policy compiler | [Identity-preserving receivers](policy/columnar/records.rs) | A pending selection stays with its receiver during a demand. The shared program counter issues each instruction for the remaining receivers. |

An unobserved graph can embed stable Lane code across a direct call. [Last uses](graph/plan/run/liveness.rs) include reads through masks and outputs visible to the caller. Tracing or a tighter depth limit can require separate instructions. The frame selects its code before starting. A compilation refusal can change the physical representation. A runtime error cannot restart the block.

The input adapter can split independent work into aligned tiles. Every tile carries its original random-stream coordinates. [Output assembly](output.rs) joins compatible tiles by position and rebases offsets for lists of records. Different layouts preserve the distinction between an omitted field and a retained null.

## Where a change belongs

| Concern | Owner |
|---|---|
| Expression reads, scope, calls, stability and output kinds | Lane program queries in `zen-expression` |
| A borrowed input, a generated column, a mask or a list | [Leaf storage](leaf/) and [list mappings](core/list.rs) |
| Traversing the active edges of a graph | [Graph schedule](graph/schedule.rs) |
| Choosing the policy writers required for a goal | [Policy schedule](policy/schedule.rs) and the artifact's read plans |
| Evaluating rules | [Table compiler](table/) with a [dialect profile](table/profile.rs) |
| Specializing programs and remembering continuations | [Specializations](core/special.rs) and [branch admission](core/segments.rs) |
| Calls into the host | [Host boundary](host/) |
| Turning execution facts into a document | [Trace formats](trace/) |

Prefer an operation on a selection of columns. When a consumer needs an object, materialize the smallest scope it can observe. Keep the same logical row number through projection, validation, calculation, failure and trace recording. A row adapter can change physical layout without changing those decisions.

## Graphs

The graph compiler holds an immutable source graph and a cursor over reachable edges. It emits steps and their immediate predecessors until a switch requires a choice. Rows with the same choice can share a continuation. [Exclusive branches](graph/plan/diamonds.rs) can reconverge through masked instructions when their continuation cannot distinguish the branch histories. Multi-hit, observable history and ordered effects retain separate paths. The visible history is a prefix of the execution order. Storing each step's entire prefix would retain 499,500 preceding IDs for 1,000 straight-line steps.

[Views](graph/plan/view.rs) describe the object the next node can read. The [store](graph/plan/run/store.rs) supplies values and masks. A nullable column alone cannot distinguish a missing path, an explicit null and a present object with no surviving leaves. Keep structural presence when projecting a child or flattening a record. Field insertion order can affect `keys()` and must survive joins even when serialized object order is irrelevant.

| Event | Required behavior |
|---|---|
| Inactive branch or skipped rule | Make no write for that row. |
| First-hit table miss with pass-through | Preserve the input. A missing write contributes no empty replacement object. |
| Hit with a null | Record that the cell ran. Apply the enclosing patch or merge rule. A null value by itself is insufficient to infer a miss. |
| Overlapping paths | Resolve writes in declaration order. Preserve observable failures in a shadowed cell. |
| Empty object or list | Keep the container's presence independently of its children. |
| Collect | Keep matched rule order and item positions, including equal values. |
| Failure | Apply the dialect's failure policy. Propagate a terminal fault to the owning row. |

Keep pass-through patches, joins, nested merges and final reserved-key cleanup distinct. The graph table profile resolves rows and writes objects. The policy profile resolves fields and has stricter error handling. A fast path must implement the corresponding profile.

## Policy layouts and aliases

[Layout grouping](policy/layout.rs) separates rows whose member paths would
change the meaning of a read. Dense native columns stay together. On sparse
input the sheet can keep a nullable leaf in the same run when its enclosing
record is present throughout. A group carries its original indices through
evaluation, failure reporting and trace placement.

For irregular native columns, partition the rows by structural presence and
shape. Project plain fields from the original buffers and gather typed leaves
only for a subset. Repack complex fields where necessary and preserve an empty
record even when every child is missing. Overlapping or escaped paths use the
row adapter so path resolution retains its original order.

A policy member commit is visible to earlier references to that member.
Invalidate projected lists when a materialized member changes. A committed
null remains enumerable, even in a condition returning a scalar.

## Graph and expression writes

A dotted write through an expression alias is visible to subsequent reads of
the same object in that row. The graph plan owns writable containers at the
input boundary, including when a child decision writes. A standalone expression
owns its own scope. Neither path should modify another row or the caller's data.
Overlapping graph outputs use the object assembled by the VM in source order.
When loop items refer to the same writable object, the later item starts a
new batch so it can see earlier writes.

## Nested evaluation

A `Frame` maps a parent to source offsets and validity. `Kin` carries explicit child and owner indices when a kernel needs them. `Spans` maps compact evaluation ranges to original parent rows. A repeated offset can represent an empty list. An absent range means the row did not participate. A repeated value or ID has no bearing on ownership.

Dense graph loops reuse the source order. A gap requires a gather, and a consumer that needs per-item coordinates can expand the ranges. Use the same mapping for a child result, its error and its trace. See [loops](graph/plan/run/loops.rs) and [decisions](graph/plan/run/child.rs).

A pass-through loop can insert a key at different positions in different items. [Records](leaf/records.rs) shares one logical value column per key. Ordered output slots carry disjoint masks so a later insertion can appear after a different key. The graph merge can reuse the patched list when writing back to its source if every field already preserves equal values, including their decimal scales. A different source list or a row-based result still requires comparison.

### Borrowing across calls

[Resolution](graph/plan/subgraphs.rs) binds each reachable decision key once per invocation. A failed lookup faults only a call that reaches it. A recursive definition cannot own a cache entry that points back to itself. `Call` passes bound columns, `MapCall` adds item offsets, and `Invoke` adapts a dynamic receiver. All three carry the enclosing program's definitions into the child. A dynamic receiver can need owned rows and a new layout specialization.

A compiled child binds the parent’s leaf handles and presence masks to its input slots. Returned leaves have the same lifetime as the caller. A projection of an unchanged field can therefore return the input buffer directly. The child owns its execution state, errors and trace events. Bind parent history only when a child can read it.

Within one activation, two calls can share a result when they bind the same immutable slots and the entire child is deterministic and independent of caller history. Tracing keeps an event for each call. With identical row selections, the second event references the first child observation and reports zero additional time for its descendants. Draws, mutable receivers, different selections and failures retain independent execution.

An immutable chain of direct and mapped calls can carry the date normalization state through unchanged input slots. Derived columns must go through the child boundary again. Reading a statically known field of the local input snapshot needs only the child's slots. Returning the snapshot itself can expose the caller's history.

[Scalar projections](leaf/projection.rs) pass dictionary indices and compact validity to Lane for supported encodings. A kernel computing selection flags receives a consuming view with private storage. It cannot get a row or a dense buffer through that view. Use `borrowed()` to inspect an existing buffer, `lane_column()` for a Lane input, and `column()` when a consumer needs contiguous values. An indexed view can still allocate indices and masks. A host call, an unsupported encoding or an observable shared write can still require owned values.

[Looped decisions](graph/plan/run/child/items.rs) bind one child plan to the selected list items. The child receives the item columns, while offsets map the result, first error and trace back to each original parent. Empty lists have valid empty ranges. Choose any ordered fallback before executing the child. A dynamic result shape may require assembling output objects after the child runs. Never evaluate twice to obtain the required representation.

Use the isolated `columnar_composition` test for movement assertions. The ignored `inline_vs_compiled_children` and `inline_vs_imported_columns` measurements compare warmed plans on equivalent 128-row and 1,024-row inputs. Record timings separately from movement counters.

## Policies

Single calls, batches, imports and column calls reuse the policy artifact validated for the current database snapshot. A different snapshot must validate the import closure again. A homogeneous batch borrows its original requests. A mixed batch keeps first-seen policy order and maps results to original positions.

For a single request with private expression locals, the [receiver](policy/columnar/records.rs) can run the linked plan without first converting the object into columns. Member loops retain their vector of items even with one parent. A split match can use a Lane selector that returns the arm index and preserves each predicate's fault location. A complete match with no outstanding dependencies can commit directly when no observer needs those indices.

The compiler resolves imported names and longest-prefix dependencies to local writer indices. The read plan expands unconditional dependencies. A `Match` or `Lookup` determines which arm or cells apply. Their conditional dependencies become eligible only after that choice. `Commit` or `Write` publishes the selected units. A read of a reference can observe an update to the target without demanding every writer that could later change that target.

[Access](policy/columnar/access.rs) combines the scheduler's dependencies with owner, member and reference effects to decide which events may cross each other. Overlapping writes and reads preserve their order. Gates, draws, unknown scopes and unresolved member sharing constrain movement. [Fusion](policy/columnar/fuse.rs) checks whether a group can execute together. Adjacent fusion and movement have different preconditions. A rejected optimization leaves the original schedule available on columns.

[Sheet](policy/columnar/sheet.rs) owns field versions and overlapping writes. Merge two small, ordered selections by row, with the later write winning an overlap. Use the dense path for wide or unordered selections. A member's offset belongs to its original parent even if neighboring parents have no items.

## Observation and lifetime

The running graph or policy owns an optional typed recorder. Use
[`self.trace.record(|recorder| …)`](trace/record.rs) to build an event only
when capture is enabled. Keep trace-only copies and timing inside the enabled
path. Subdecisions use the same child calls and loop spans with tracing on or
off. A failed loop reports the first failing child. A host function can still
observe its trace configuration or the clock.

Exclusive branches use the same execution masks for trace capture and evaluation. Only the selected arm emits an event for each row. Its trace can refer to the original input plus the fields it wrote. A join with one active parent reads that parent directly. A true merge still checks its projection against the committed input. The [trace index](trace/batch.rs) shares one event order for straight-line execution and stores the event and local position of each visit on sparse paths. Nested observations and document encoding use that same order.

Tracing consumes the chosen events and values. In a mixed batch, [policy capture](policy/columnar/trace.rs) selects commits and condition results for the requested rows and keeps their original identifiers. Rendering must not rerun a rule or change the result. Keep independent assertions on rule, value and ownership alongside golden comparisons.

[JavaScript reuse](host/function/purity.rs) is conservative. A binding is local only in its lexical scope. Handlers that can carry shared state between calls require fresh execution state. Treat external effects, time and host integrations separately from row isolation.

Graph layout caches and continuation trees have admission limits. A full budget still permits evaluation on a miss. Descendants share a branch budget with the root. Specializations rotate between two bounded generations. These limits count entries. Bytes vary with the program and layout.

## Checking a change

* [Instruction tests](vm/tests.rs) assert the executed paths as well as results, including dynamic loaders, observed calls, conditional imports, nested lists and tile boundaries.
* [Compiled API tests](../../tests/compiled_api.rs) cover version routing, dynamic imports and irregular columns. [Subdecision tests](../../tests/columnar_subdecisions.rs) cover child calls with tracing on and off.
* [Test controls](controls.rs) compare physical paths against the same logical answers. They are thread-local and test-only. Poll the full evaluation future on the same thread.
* [Version parity](../../tests/version_parity.rs) and [policy parity](../../tests/policy_parity.rs) exercise public entry points. Check equivalent inputs, neighboring failures, repeated calls, trace settings and mask boundaries. Compare arrays in order and distinguish missing from null. A success on only one side is a finding.
* For warm columns, run the ignored [matrix](../../tests/bench_matrix.rs) with `BENCH_STREAM=1`, select cases with `BENCH_CASE` and choose rows with `BENCH_ROWS`. The timed kernel includes dropping the returned columns. Packing, first execution, full row consumption and trace encoding are separate. Inspect skipped layouts and row errors before comparing times.
* Use separate passes with `BENCH_ALLOC=1`, `BENCH_TRACE=1` or `ZEN_CENSUS=1`. The allocator reports requested bytes and incremental peak live bytes on the calling thread. The census counts work at selected operators. Its byte counts cover the named buffers and exclude heap descendants.
