# zen-diff

Runs a decision graph or policy on engine V1 (the reference) and on every V2 path, then
reports each row where V2 differs.

```bash
cargo build -p zen-diff --profile tool
```

The binary lands in `target/tool/zen-diff`.

## Commands

| command | does |
|---|---|
| `zen-diff check <case>...` | runs every mode and prints a JSON summary; exit 0 match, 1 difference, 2 case could not run or was gated, 3 timeout |
| `zen-diff paths <case>` | same run with the census on: typed, lane and hosted row counts per mode, census reasons, compile and plan verdicts |
| `zen-diff shrink <case>` | cuts a diverging case down to the fewest rows that still give the same fingerprint, and prints the smaller case |
| `zen-diff modes` | lists the mode families, layouts, encodings and sizes |
| `zen-diff serve [dir] --host 127.0.0.1 --port 4780` | serves the findings in `dir` (default `../zen-parity`); each finding can be flagged for fixing or marked won't fix; `--host 0.0.0.0` opens it to the LAN |

Common flags:

- `--rows FILE`: rows from `.jsonl`, `.json` (array), `.json5` or `.csv` (dotted headers, cells read as JSON when they parse)
- `--depth quick|full`: quick runs sizes 17 and 65 with plain columns; full adds 1025 and 4097 rows and the `arrow` and `native` encodings
- `--modes batch,columns.typed:nested`: only modes whose name starts with one of these
- `--sizes 1,64,4097`: replaces the size list (the case's own row count always runs)
- `--goals a,b`: policy goals for every row
- `--now`, `--tz`: evaluation instant and zone (default `2025-03-20T10:15:30Z`, `UTC`)
- `--format text`: short human summary instead of JSON
- `--out FILE`: also write the JSON there
- `--budget 60`: seconds per case; once a mode has run, its cost per row predicts the larger sizes, and modes that would not finish inside what is left are skipped and listed in `notes` (`0` turns it off)
- `--timeout 120`: hard stop per mode; the process exits with code 3
- `--ungated`: run policies even when they have blocking diagnostics (the `engine` mode is still skipped, since `DecisionEngine` refuses them)

## Case files

A case is a JSON5 file in the conformance suite format, or a raw JDM graph or policy JSON with `--rows`.

```json5
{
  name: "discount by tier",
  graph: {nodes: [
    {table: "tiers", hit: "collect", inputs: ["customer.tier"], outputs: ["discount"], rules: [
      ["'gold'", "0.2"],
      ["", "0"],
    ]},
  ]},
  rows: [{customer: {tier: "gold"}}, {customer: {tier: null}}, {}],
}
```

- `graph` or `policy` uses the shorthand from `core/engine/tests/spec/README.md`, or `{raw: ...}` for full content.
- `decisions` (graphs) or `policies` (policies) holds the other documents by key.
- `rows` is a list or a file name next to the case. `cases` from spec chapters also work; their expected outputs are checked against V1 and reported under `expectations`.
- A file can hold several suites; `--suite` picks by name.
- A policy with error diagnostics reports `gated`, because `DecisionEngine` refuses it. A suite that lists `diagnostics: [...]` runs anyway through the workspace, like the spec runners do.

## Modes

`family[:layout:encoding][@size]`, for example `columns.typed:nested:arrow@4097`.

Graph families: `single`, `cold`, `compiled`, `engine`, `traced`, `traced.legacy`, `batch`,
`batch.traced`, `columns.typed`, `columns.lane`, `columns.traced`.
Policy families: `single`, `traced`, `enhanced`, `engine`, `batch`, `columns.typed`, `columns.lane`.

Traced modes compare results only. Trace payloads (the graph error `trace` and the policy
`partial_trace`) are dropped before comparing, since the trace has its own contract.

Layouts: `flat` (one column per dotted leaf path), `lists` (scalar lists as list columns),
`nested` (lists of objects as list-of-struct columns), `structs` (objects as struct columns).

Columns modes rebuild each row from the columns and run V1 on that row, so V1 and V2 read
the same input. Those comparisons treat a null and a missing key as equal, because columns
can't tell them apart. Every columns mode gets freshly built columns, and the rows are read
again after V2 runs: a change there is reported as `input-mutated`.

## Reading a report

- `fingerprints`: one entry per `family|kinds`, with a severity hint, the count and the first rows and modes.
- `divergences`: samples with the input, both outcomes and the differing paths.
- Difference kinds: `panic`, `value`, `type`, `missing`, `extra`, `length`, `order` (same items, different order), `v2-error` (V1 succeeded),
  `v2-ok` (V1 failed), `error-kind`, `null-vs-missing`, `number-format`, `error-message`, `v1-panic`,
  `input-mutated` (V2 wrote into the caller's columns).
- Severity hints: a wrong value on `single`, `cold`, `compiled`, `engine` or `batch` is critical;
  on columns or traced it is high. Error-only and format-only differences rank lower.
- `notes` flags content that uses `rand()` or the host clock: V1 is not seeded, so those
  differences may be noise.

## Findings folder

`serve` reads a folder laid out as:

- `findings/<id>.json`: one finding with `id`, `title`, `area`, `verdict` (confirmed, known, artifact,
  not-reproduced; missing means confirmed), `known_as`, `severity` (critical, high, medium, low),
  `severity_rationale`, `v1_bug`, `cluster`, `modes`, `input`, `v1`, `v2`, `repro`, `root_cause`, `reason`,
  `case_file` (relative to the folder), `hunt` and `found`; `case` is optional, the page inlines `case_file`
- `cases/<id>.json`: the case, runnable with `zen-diff check`
- `hunts/<run>.json`: the raw return value of a hunt run
- `triage.json`: decisions by finding id, `{status: open | fix | wont-fix, note, updated}`, written by the page

The page refreshes every 10 seconds, so findings show up while a hunt is still running. It filters by
oracle verdict (confirmed by default; known and rejected candidates stay one click away), triage status,
severity, area and text. Files it cannot parse are listed in the header instead of failing the page.

## Hunting

`hunt/workflow.js` is a Claude Code workflow: four hunters (graph-nodes, graph-structure, columns,
policies) write small cases and run `zen-diff check`; each hunter's candidates go to an oracle that
re-runs them, rules out harness artifacts, shrinks them, rates severity with the rubric in the script,
and writes every verdict into the findings folder. `hunt/known/` holds K1-K4, the issues found before
the first hunt.

1. Build and pin a binary so rebuilds do not disturb a running hunt:
   `cargo build -p zen-diff --profile tool && cp target/tool/zen-diff $HUNT/zen-diff`
2. Seed the findings folder: `mkdir -p ../zen-parity && cp -Rn tools/zen-diff/hunt/known/. ../zen-parity/`
3. Start the page: `$HUNT/zen-diff serve ../zen-parity` (add `--host 0.0.0.0` to open it from another machine)
4. Ask Claude Code to run the workflow with `scriptPath: tools/zen-diff/hunt/workflow.js` and
   `args: {hunt, bin, repo, out, run, date}`: `hunt` a scratch folder with one subfolder per area,
   `bin` the pinned binary, `repo` this checkout, `out` the findings folder, `run` a label such as
   `hunt-1`, `date` the day; all paths absolute
5. Save the workflow's return value to `../zen-parity/hunts/<run>.json`, triage in the page, then fix
   the findings flagged for fixing in later rounds
