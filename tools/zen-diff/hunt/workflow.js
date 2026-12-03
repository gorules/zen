export const meta = {
  name: 'zen-parity-hunt',
  description: 'Hunt V1-vs-V2 engine differences with zen-diff across four areas, then oracle-verify and rate each candidate',
  phases: [
    { title: 'Hunt', detail: 'one hunter per area writes small cases and runs zen-diff' },
    { title: 'Verify', detail: 'one oracle per area reproduces, shrinks, dedupes and rates severity' },
  ],
}

const { hunt, bin, repo, out, run, date } = args

const KNOWN = `Already known (do NOT report again; the oracle will discard them):
K1. graph batch.traced applies an aliased write twice (expression node writes a.x and b.x where a and b both = item): n+2 instead of n+1. Only batch with tracing on.
K2. policy columns (typed and lane), structs layout: per-member computed values and resolved references are written into the caller's input columns (fingerprint input-mutated). Cause: Values::Any nested in Values::Struct handed out Rc-shared.
K3. graph columns return object keys in sorted order instead of column order (fingerprint kind "order", e.g. Object.keys in a function node).
K4. graph columns, structs layout: one input object reached through two keys is one JS object in V1 but two copies in V2 (spec 42-functions-data "data: one input object reached through two keys is one JS object").
K1-K4 are already in the findings folder as known-k1..known-k4.
Also ignore anything a spec suite documents under \`engines: {modes, intended, why}\` (zen-diff reports those as "documented").`

const TOOL = `Tool: ${bin} (prebuilt; do not rebuild). Repo (read-only for you): ${repo}.
Read ${repo}/tools/zen-diff/README.md first: commands (check, shrink, paths, modes), flags, case format, modes, report fields.
Case shorthand for graphs and policies is in ${repo}/core/engine/tests/spec/README.md; hundreds of worked examples live in ${repo}/core/engine/tests/spec/graph/*.json5 and ${repo}/core/engine/tests/spec/policy/*.json5. A case can also be raw JDM / policy JSON under {raw: ...}. Real-world graphs: ${repo}/benchmark/fixtures.
How it judges: V1 (interpreted walker for graphs, workspace driver for policies) is the reference. Every V2 path is compared against V1 on the same input. Columns modes rebuild each row from columns and run V1 on that rebuilt row, comparing leniently (null == missing). Exit 0 match/documented, 1 diverge, 2 invalid/gated, 3 timeout.
Useful: \`check case.json5 --format text\`, \`--modes columns.typed,batch\` (prefix filter), \`--sizes 1,1025,4097\`, \`--depth full\` (adds arrow/native encodings and 1025/4097 rows; slow, use with --modes), \`paths case.json5\` (which tier ran: typed/laned/hosted and census reasons; use it to make sure your case actually reaches the tier you are targeting), \`shrink case.json5 --out min.json\`.
Shrinker caveat: shrink output has object keys sorted, so hand-trim key-order (kind "order") repros instead.
Rules: never edit files under ${repo}, no git commands, no cargo. Run only the binary above, one process at a time. Write case files only under your own folder. Keep cases small (a few nodes/blocks, 3-20 rows) so one check takes well under a few seconds.`

const AREAS = [
  {
    key: 'graph-nodes',
    brief: `Area: graph nodes and the expression language as compiled by V2. Decision tables (first and collect hit policies, input/output fields with dots, empty cells, unary cells like "> 5", ranges "[1..5]", "'a','b'" lists, null/missing inputs, output types mixing), expression nodes (passThrough, chained fields reading $, nested write paths), switch nodes (first/collect statements). Expression edge cases: decimal precision and scale (0.1+0.2, 1e30, very small, negative zero, rounding fns), integer vs decimal formatting, number/string coercions, string fns (len, upper, contains, startsWith, matches/regex, extract), date/time fns (d(), date arithmetic, timezones, dayOfWeek, startOf/endOf, duration), comparisons across types, null propagation and ?? , ternaries, closures (map/filter/some/all/count/sum/avg/min/max/flatMap/keys/values), ranges and intervals, array indexing including negative and out of range, object literals, $ and $root access. Target the typed and lane tiers (columns.typed / columns.lane) as well as single/compiled/batch: a case that compiles to the typed tier but returns a different value is the jackpot. Use paths to confirm tiers.`,
  },
  {
    key: 'graph-structure',
    brief: `Area: graph structure and hosted features. Sub-decisions (decision node loading another document: put it under \`decisions\` in the suite), loops / ForEach over arrays (decision node with loop settings, see spec chapters), function nodes (QuickJS: returning objects, mutating input, throwing, async, large numbers, dates), custom nodes (the tool registers echo/config/render/fail adapters, see spec examples), inputField/outputPath/executionMode settings on nodes, passThrough chains, multiple paths merging into output, nodes with no outgoing edge, error propagation (which error kind and when), traced modes (traced, traced.legacy, batch.traced, columns.traced compare results only), cold vs compiled (first call vs later), engine mode via loader, and batch sizes around thresholds (16, 64, 1024, 4096 rows: use --sizes) where V2 switches strategies (sampling, speculation, thaw). Also aliasing and write ordering: copies of one object written in several places, writes into nested paths of passthrough objects.`,
  },
  {
    key: 'columns',
    brief: `Area: the columnar engine for graphs AND policies (modes columns.typed, columns.lane, columns.traced; layouts flat/lists/nested/structs; encodings plain/arrow/native via --depth full). Probe: nulls and validity bitmaps in every column kind, all-null columns, empty strings, empty lists, lists with nulls, lists of structs with missing fields, deep struct nesting, mixed-type columns that fall back to Any, dictionary text with repeated values, ISO dates and RFC 3339 timestamps (arrow encodes them as Temporal date32 / ms timestamps: check date fns and comparisons on those), decimals with mixed scales (arrow Decimal128 common scale), integers that only fit i64, huge row counts crossing chunk and sampling thresholds (--sizes 63,64,65,1023,1024,1025,4095,4096,4097), rows where only some lanes take a branch, typed-tier refusal and fallback (use paths to see census reasons). Also check input mutation in graph columns (V2 writing into caller columns shows as input-mutated) and errors on a single row inside a batch (does one bad row poison others?). Use --modes columns and --depth full together to keep runs short.`,
  },
  {
    key: 'policies',
    brief: `Area: policies on V2 (modes single, traced, enhanced, engine, batch, columns.typed, columns.lane). Block types: expression, match (arms, default, discriminated unions, enums), assertion (conditions, depth), table (first/collect, inputs/outputs). Data model: entities, relationships (arrays of members, per-member blocks, nested relationships), references (&entity, &entity[]: pool lookup, missing ids, null ids), globals, dictionaries/enums, optional vs required inputs, input validation errors, goals (subset evaluation; cases with goals skip engine mode), imports across several policies (put them under \`policies\` in the suite), computed values read by later blocks, nullability and ?? guards, dates and decimals inside policies. The policy shorthand and many examples are in the spec README and spec/policy chapters. Suites with \`diagnostics: [...]\` run despite errors; otherwise a policy with error diagnostics is "gated" and not run (fix the policy instead). Note K2 below: input-mutated on policy columns structs layout is already known, ignore it.`,
  },
]

const CANDIDATES = {
  type: 'object',
  properties: {
    cases_run: { type: 'integer' },
    coverage: { type: 'array', items: { type: 'string' }, description: 'topics probed, one line each, with how many cases and the outcome' },
    candidates: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          id: { type: 'string', description: 'short kebab-case slug' },
          title: { type: 'string' },
          case_file: { type: 'string', description: 'absolute path of the smallest case that reproduces it' },
          fingerprint: { type: 'string', description: 'zen-diff fingerprint id, e.g. columns.typed|value' },
          modes: { type: 'array', items: { type: 'string' } },
          summary: { type: 'string', description: 'input, V1 result, V2 result, in one or two sentences' },
          severity_hint: { type: 'string' },
        },
        required: ['id', 'title', 'case_file', 'fingerprint', 'modes', 'summary', 'severity_hint'],
      },
    },
  },
  required: ['cases_run', 'coverage', 'candidates'],
}

const VERDICTS = {
  type: 'object',
  properties: {
    verdicts: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          id: { type: 'string' },
          title: { type: 'string', description: 'one line: what V2 does differently, in plain words' },
          verdict: { type: 'string', enum: ['confirmed', 'known', 'artifact', 'not-reproduced'] },
          known_as: { type: 'string', description: 'K1..K4 or another candidate id when verdict is known' },
          severity: { type: 'string', enum: ['critical', 'high', 'medium', 'low'] },
          severity_rationale: { type: 'string' },
          v1_bug: { type: 'boolean', description: 'true when V2 looks right and V1 is the one misbehaving' },
          cluster: { type: 'string', description: 'short key shared by candidates with the same root cause' },
          modes: { type: 'array', items: { type: 'string' } },
          case_file: { type: 'string', description: 'absolute path of the shrunk case written by the oracle' },
          repro: { type: 'string', description: 'exact zen-diff command' },
          input: { type: 'string', description: 'minimal input JSON' },
          v1: { type: 'string', description: 'V1 result excerpt' },
          v2: { type: 'string', description: 'V2 result excerpt' },
          root_cause: { type: 'string', description: 'best guess with file paths under core/, or empty' },
          reason: { type: 'string', description: 'why this verdict' },
        },
        required: ['id', 'title', 'verdict', 'severity', 'severity_rationale', 'v1_bug', 'cluster', 'modes', 'case_file', 'repro', 'input', 'v1', 'v2', 'root_cause', 'reason'],
      },
    },
    hunter_quality: { type: 'string', description: 'did the hunter probe its area well; what it missed' },
  },
  required: ['verdicts', 'hunter_quality'],
}

const SEVERITY = `Severity rubric:
- critical: a wrong result (value, missing/extra field, or success where V1 errors) on a path bindings expose: single, cold, compiled, engine, batch (Node/Python/JVM call evaluate and evaluate_batch with version 2); any panic on any path; caller input mutated on an exposed path.
- high: a wrong result on columns.* or traced paths (Rust API, opt-in); V2 errors where V1 succeeds on an exposed path; caller input mutated on columns.
- medium: V2 accepts input V1 rejects on columns/traced, error kind changes, null-vs-missing on exposed paths, order differences.
- low: number formatting, error message text only, cosmetic.
Still rate V1-only bugs (V2 right, V1 wrong): mark v1_bug true and rate by how much behaviour changes for users moving from V1 to V2.`

phase('Hunt')
const results = await pipeline(
  AREAS,
  area => agent(
    `You are a bug hunter comparing the GoRules ZEN decision engine's V2 execution paths against V1 (the reference). Goal: find inputs where any V2 path gives a different result from V1.

${TOOL}

Your folder: ${hunt}/${area.key}/ (write all case files there). Two working examples: ${repo}/tools/zen-diff/hunt/examples/indexed.json5 (graph) and ${repo}/tools/zen-diff/hunt/examples/refs.json5 (policy).

${area.brief}

${KNOWN}

Method: read the area's spec chapters and the README, form hypotheses about where V2's compiler, typed/lane tiers or batch logic could drift from V1, write small targeted cases (vary inputs heavily: nulls, missing keys, types, boundaries, many rows), run check, and when something diverges shrink it and make sure it is not one of the known items. Prefer breadth first, then dig into anything that diverges. Aim for roughly 40-80 cases; stop when new probes keep matching. Do not report harness problems as engine bugs: if a result looks like a zen-diff artifact (case could not load, gated, rows dropped), say so in coverage instead.

Return every distinct divergence you could reproduce as a candidate (at most 12, most severe first), plus coverage lines for everything you probed, including probes that matched.`,
    { label: `hunt:${area.key}`, phase: 'Hunt', schema: CANDIDATES },
  ),
  (found, area) => {
    if (!found) return null
    if (!found.candidates.length) {
      log(`${area.key}: no candidates after ${found.cases_run} cases`)
      return { area: area.key, found, verdicts: { verdicts: [], hunter_quality: 'no candidates to verify' } }
    }
    log(`${area.key}: ${found.candidates.length} candidates from ${found.cases_run} cases`)
    return agent(
      `You are the oracle for a parity bug hunt on the GoRules ZEN engine (V2 paths vs V1 reference). A hunter in area "${area.key}" reported the candidates below. Your job: decide which are real, independent V2-vs-V1 differences and how serious each one is. Be skeptical: default to "artifact" or "not-reproduced" when you cannot reproduce it yourself.

${TOOL}

Write shrunk cases under ${hunt}/${area.key}/verified/.

For each candidate:
1. Re-run the case yourself with ${bin} check (narrow --modes to the reported family). If it does not diverge, verdict not-reproduced.
2. Rule out harness artifacts: rows dropped by a layout, lenient columns comparison, V1 run on a rebuilt columns row that differs from the original input, nondeterminism (rand, clock), traced-vs-untraced reference mismatches, gated policies. Read the case and the report carefully. If it is the harness, verdict artifact and explain.
3. Compare with the known list and with the other candidates; a candidate with the same root cause as a known item is "known".
4. Shrink it (${bin} shrink case --out ${hunt}/${area.key}/verified/<id>.json), then hand-trim further if possible, and re-check the trimmed file still diverges.
5. Rate severity with the rubric. Look at the engine source under ${repo}/core (read-only) for a root-cause guess when it is quick to find; leave root_cause empty otherwise.
6. Give a cluster key so candidates with one root cause can be merged.
7. Write the result into the findings folder (below) as soon as each verdict is settled, one candidate at a time.

Findings folder: ${out}. The triage web app (zen-diff serve) reads it live and the user marks each finding "fix" or "won't fix" there, so every candidate must land in it, whatever the verdict (confirmed, known, artifact, not-reproduced). For each candidate:
- ${out}/cases/${area.key}-<id>.json: the shrunk case (for not-reproduced or artifact, the hunter's case), copied unchanged.
- ${out}/findings/${area.key}-<id>.json: one JSON object holding every field of your verdict, with id "${area.key}-<id>", area "${area.key}", case_file "cases/${area.key}-<id>.json" (relative to ${out}), hunt "${run}", found "${date}", and a repro command that points at ${out}/cases/${area.key}-<id>.json. Produce it with a JSON serializer (python3 json.dump), never by hand; write to a .tmp name, then mv it into place so the web app never sees half a file.
Do not touch triage.json, known-*.json or files of other areas. The case_file in your returned verdict is the ${out}/cases/ path.

Shrinker caveat: zen-diff shrink writes JSON with object keys sorted, which destroys key-order repros (kind "order"). For those, hand-trim the case and keep the original key order.

${SEVERITY}

${KNOWN}

Hunter coverage:
${found.coverage.join('\n')}

Candidates:
${JSON.stringify(found.candidates, null, 2)}

Also say in hunter_quality whether the hunter probed its area well and what it missed.`,
      { label: `oracle:${area.key}`, phase: 'Verify', schema: VERDICTS },
    ).then(verdicts => ({ area: area.key, found, verdicts }))
  },
)

const done = results.filter(Boolean)
const all = done.flatMap(r => (r.verdicts ? r.verdicts.verdicts.map(v => ({ ...v, area: r.area })) : []))
const confirmed = all.filter(v => v.verdict === 'confirmed')
log(`${confirmed.length} confirmed of ${all.length} candidates across ${done.length}/${AREAS.length} areas`)
return {
  areas: done.map(r => ({
    area: r.area,
    cases_run: r.found.cases_run,
    coverage: r.found.coverage,
    hunter_quality: r.verdicts ? r.verdicts.hunter_quality : 'oracle did not run',
    candidates: r.found.candidates.length,
  })),
  verdicts: all,
}
