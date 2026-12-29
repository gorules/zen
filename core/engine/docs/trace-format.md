# Trace format, version 2

A trace is one JSON document per row. Together with the request it gives the
input and output of every graph node and everything a policy wrote and read.
`tests/support/replay.rs` is a complete reader of these rules, and
`tests/compiled_trace.rs` checks it against random graphs and policies.

A short form is only used where it is exact. Everything else is a plain value.

## Values

- An object with a key that starts with `$` is wrapped: `{"$literal": {...}}`.
  Unwrap one level, then read its fields as values. This also holds for objects
  whose keys are names, such as `inputs`, `cells`, `references` and `keys`.
- An unwrapped object with a `$` key is a marker of this format.
- Paths are JSON pointers: `/basket/items`, with `~0` for `~` and `~1` for `/`.
- Values can nest deeper than 128 levels. Readers need a parser without that limit.

## Envelope

`version`, `kind` (`graph` or `policy`), `engine` (its version), `at`, `timezone`
and `seed`, then `nodes` or `executions`.

`at`, `timezone` and `seed` are the ones the evaluation used, also if the caller
gave none. Given as the options `now`, `timezone` and `seed` they repeat it, also
for one row of a batch. `at` is an RFC 3339 instant, `timezone` an IANA name and
`seed` a whole number up to 2^64 - 1, written as text because JSON readers round
large numbers. Without a given `now`, `Date` in a function node is the clock of
the host, a little later than `at`.

`requires` lists features a reader must know: `result-rows`, `steps`,
`absent-default`, `redacted`, `truncated`, `documents`. Refuse unknown ones.

## Merging

`merge(a, b)` puts `b` over `a`:

- a list replaces `a`; a scalar changes nothing;
- in records, `null` removes the key, two records merge, and anything else
  replaces the value. A key that `a` does not have takes the value as it is.

The merge can have origins, records which `a` and `b` started from. A record
in `b` which is equal to the ones at its place in `a` and in its origin changes
nothing, so its nulls stay. The origin of `b` itself is the first one, and that
of anything in it comes from the first one which has a record at that key of
`b`.

## Graph nodes

Nodes are in the order they ran. Each has `id`, `perf` (nanoseconds), `type`,
and `name` if it differs from the id.

`input`:

| Text | Meaning |
| --- | --- |
| absent | The output of the node before it, or the request for the first node |
| `{"$merge": ["a", "b"]}` | The outputs of these nodes, merged in this order |
| `{"$merge": ["a", "b"], "$origins": [["o"]]}` | As above, and `b` is merged with the output of `o` as origin. There is a list for every node after the first |
| a value | That value |

The first output counts as `{}` if it is neither a record nor a list.

A transform that works on part of its input says so in `scope`, or in `items`
if it is a loop: `{"$at": "/path"}` within the input, otherwise the value itself.
A missing `scope` is the whole input.

`output`:

| Text | Meaning |
| --- | --- |
| absent | The placed results of an expression node; the input of any other node |
| `{"$from": "input+results"}` | The placed results merged over the input |
| `{"$from": "input+items+results"}` | As above, with every result first merged over its item |
| `{"$set": {path: value}, "$delete": [path]}` | The input with these changes |
| a value | That value |

"Placed" means put at `resultsAt` in an empty record, if there is one.

A node with `failed` has an `error` and no output. In a loop `failedItem` is the
index of the item that failed; in an expression node `failedKey` is the key.

### Expression nodes

`results` is `{key: value}`. Keys are dotted: `a.b` writes `b` in the record `a`.
If keys overlap or start with `$` it is a list of `{id, key, value}`, written in
that order, where a path through something other than a record is ignored.

A loop has one entry per item in `results`, or `resultColumns` with one list per
key. Columns are only used for two or more items, none of which failed, and at
least one key, so their length is always the number of items.

### Other nodes

- Tables: `inputs` maps input ids to fields. `rule`, or `rules` when several can
  match, holds the matched rules with `id`, `index`, `cells` and `references`.
  A loop has `rules`, one per item, or `rulesPerItem`, a list per item.
- Switches: `branches` holds the ids of the statements taken.
- Decisions: `sub.nodes` is the run of the sub-decision, whose request is the
  scope. A loop has `loop`, a list with one `{"nodes": [...]}` per item. If at
  least two items have run, it is an object where `iterationPaths` gives for
  every item the index of its run in `paths`, and `timings` holds the times.
- Functions: `log`. Custom nodes: `details`.

## Policy executions

Each has `block`, `kind`, and `policy` if the block was imported.

- `member` is the path of the list member it ran on. `members` is the path of a
  list whose members share the execution. `items` gives their indices, and
  without it they are all members of the list. With neither it ran once.
- `writes` is `{path: value}`, or an ordered list of `{path, value}`. With
  `members` each value is a list with one entry per member (`values` in the
  ordered form). The path starts with the entity: for the member
  `/customer/companies/1`, `/company/fee` is `/customer/companies/1/fee`.
- `reads` lists the fields the execution depends on. Members only share an
  execution if they took the same conditional cells and had the same operands.
- The operands are the fields that had a value: `reads`, without
  `operandKeys.remove` and with `operandKeys.add`.
- `readsAbsent` and `operandsAbsent` mark an empty list. A document-level
  `absent` says this for every execution.

A record or list that a later block changed is shown as it was at the end of the
run. Apply the writes in order to the request to get the result.
