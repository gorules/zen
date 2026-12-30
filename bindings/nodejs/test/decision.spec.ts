import {
  ZenEngine,
  evaluateExpression,
  evaluateUnaryExpression,
  renderTemplate,
  evaluateExpressionSync,
  evaluateUnaryExpressionSync, renderTemplateSync, ZenDecisionContent, ZenTrace,
} from '../index';
import fs from 'fs/promises';
import path from 'path';
import { describe, expect, it, jest } from '@jest/globals';
import assert from 'assert';

const testDataRoot = path.join(__dirname, '../../../', 'test-data');

const loader = async (key: string) => fs.readFile(path.join(testDataRoot, key));

jest.useRealTimers();

describe('ZenEngine', () => {
  it('Evaluates decisions using loader', async () => {
    const engine = new ZenEngine({
      loader,
    });

    const r1 = await engine.evaluate('function.json', { input: 5 });
    const r2 = await engine.evaluate('table.json', { input: 2 });
    const r3 = await engine.evaluate('table.json', { input: 12 });

    expect(r1.result.output).toEqual(10);
    expect(r2.result.output).toEqual(0);
    expect(r3.result.output).toEqual(10);

  }, 10000);

  it('Evaluates decisions using getDecision', async () => {
    const engine = new ZenEngine({
      loader,
    });

    const functionDecision = await engine.getDecision('function.json');
    const tableDecision = await engine.getDecision('table.json');

    const r1 = await functionDecision.evaluate({ input: 10 });
    const r2 = await tableDecision.evaluate({ input: 5 });
    const r3 = await tableDecision.evaluate({ input: 12 });

    expect(r1.result.output).toEqual(20);
    expect(r2.result.output).toEqual(0);
    expect(r3.result.output).toEqual(10);

  }, 10000);

  it('Evaluates decisions returned as ZenDecisionContent from the loader', async () => {
    const contents = new Map<string, ZenDecisionContent>();
    const engine = new ZenEngine({
      loader: async (key) => {
        if (!contents.has(key)) {
          contents.set(key, new ZenDecisionContent(await fs.readFile(path.join(testDataRoot, key))));
        }
        return contents.get(key)!;
      },
    });

    const r1 = await engine.evaluate('table.json', { input: 12 });
    const r2 = await engine.evaluate('function.json', { input: 5 });
    const r3 = await new ZenEngine({ loader: async (key) => contents.get(key)! }).evaluate('table.json', { input: 2 });

    expect(r1.result.output).toEqual(10);
    expect(r2.result.output).toEqual(10);
    expect(r3.result.output).toEqual(0);
  }, 10000);

  it('Creates a decision from contents', async () => {
    const engine = new ZenEngine();
    const functionContent = await fs.readFile(path.join(testDataRoot, 'function.json'));
    const functionDecision = engine.createDecision(functionContent);

    const r = await functionDecision.evaluate({ input: 15 });
    expect(r.result.output).toEqual(30);
  }, 10000);

  it('Evaluate custom nodes with a handler', async () => {
    const engine = new ZenEngine({
      loader,
      customHandler: async (request) => {
        const prop1 = request.getField('prop1') as number;
        const prop1Raw = request.getFieldRaw('prop1');

        expect(prop1).toEqual(15);
        expect(prop1Raw).toEqual('{{ a + 10 }}');
        expect(request.node).toMatchObject({
          id: '138b3b11-ff46-450f-9704-3f3c712067b2',
          name: 'customNode1',
          kind: 'sum',
          config: {
            prop1: '{{ a + 10 }}',
          },
        });
        return { output: { data: prop1 + 10 } };
      },
    });

    const r = await engine.evaluate('custom.json', { a: 5 });
    expect(r.result.data).toEqual(25);

  });

  it('Parses ZenDecisionContent', async () => {
    const decisionContent = new ZenDecisionContent(await loader('table.json'));

    expect(decisionContent).toBeDefined();
    expect(decisionContent.toBuffer()).toBeDefined();
  });

  it('Passes graph tests', async () => {
    type TestCase = {
      input: Record<string, unknown>;
      output: Record<string, unknown>;
    }

    type Graph = {
      tests: TestCase[];
    }

    const graphsRoot = path.join(testDataRoot, 'graphs');
    const loader = async (key: string) => fs.readFile(path.join(graphsRoot, key));

    const engines = [1, 2].map((version) => new ZenEngine({ loader, version: version as 1 | 2 }));

    const entries = await fs.readdir(graphsRoot);
    for (const [engine, entry] of engines.flatMap((engine) => entries.map((entry) => [engine, entry] as const))) {
      if (!entry.endsWith('.json')) continue;

      const fileContents = await fs.readFile(path.join(graphsRoot, entry));
      const fileData: Graph = JSON.parse(fileContents.toString('utf8'));

      for (const testCase of fileData.tests) {
        const engineResponse = await engine.safeEvaluate(entry, testCase.input);

        const decision = await engine.safeGetDecision(entry);
        assert.ok(decision.success, 'Decision must exist');

        const decisionResponse = await decision.data.safeEvaluate(testCase.input);

        assert.ok(engineResponse.success, 'Engine response must be ok');
        assert.ok(decisionResponse.success, 'Decision response must be ok');

        expect(engineResponse.data.result).toMatchObject(testCase.output);
        expect(decisionResponse.data.result).toMatchObject(testCase.output);
      }
    }

  });
});

describe('Engine version 2', () => {
  const engine = new ZenEngine({ loader, version: 2 });
  const traceOf = ({ trace }: { trace?: unknown }) => trace as ZenTrace;

  it('Uses the given clock, time zone and seed', async () => {
    const now = '2025-08-19T23:30:00Z';
    const options = { now, timezone: 'Europe/Berlin', seed: 7 };
    const decision = await engine.getDecision('clock.json');
    const [first] = await engine.evaluateBatch([{ key: 'clock.json', context: {} }], options);
    assert.ok(first.success);

    expect(first.data.result.at).toEqual('2025-08-20 01:30');
    for (const same of [options, { ...options, now: Date.parse(now), seed: '7' }]) {
      expect((await engine.evaluate('clock.json', {}, same)).result).toEqual(first.data.result);
      expect((await decision.evaluate({}, same)).result).toEqual(first.data.result);
    }
    const other = await engine.evaluate('clock.json', {}, { ...options, seed: '18446744073709551615' });
    expect(other.result.draw).not.toEqual(first.data.result.draw);
  });

  it('Says in the trace how to repeat the evaluation', async () => {
    const { result, trace } = await engine.evaluate('clock.json', {}, { trace: true });
    const { at, timezone, seed } = traceOf({ trace });
    expect((await engine.evaluate('clock.json', {}, { now: at, timezone, seed })).result).toEqual(result);
  });

  it('Refuses options it cannot read', async () => {
    const wrong = [{ now: 'today' }, { now: 1.5 }, { now: 1e15 }, { timezone: 'Mars' }, { seed: -1 }, { seed: 'x' }];
    for (const options of wrong) {
      await expect(engine.evaluate('clock.json', {}, options)).rejects.toThrow(/invalid (now|timezone|seed)/);
    }
    expect(() => new ZenEngine({ version: 3 as 2 })).toThrow('unknown engine version 3, expected 1 or 2');
  });

  it('Writes the trace as an object or as text', async () => {
    const trace = traceOf(await engine.evaluate('table.json', { input: 12 }, { trace: true }));
    assert.ok(trace.kind === 'graph');
    expect(trace.version).toEqual(2);
    expect(trace.nodes.find((node) => node.type === 'table')).toMatchObject({ rule: { index: 0 } });

    const text = await engine.evaluate('table.json', { input: 12 }, { trace: 'string' });
    expect(JSON.parse(String(text.trace))).toMatchObject({ version: 2, kind: 'graph' });
    expect((await engine.evaluate('table.json', { input: 12 })).trace).toBeUndefined();
  });
});

const graphOf = (expressions: Record<string, string>) => {
  const position = { x: 0, y: 0 };
  const entries = Object.entries(expressions).map(([key, value]) => ({ id: key, key, value }));
  return Buffer.from(JSON.stringify({
    nodes: [
      { id: 'in', name: 'in', type: 'inputNode', position },
      { id: 'node', name: 'node', type: 'expressionNode', position, content: { expressions: entries } },
    ],
    edges: [{ id: 'edge', type: 'edge', sourceId: 'in', targetId: 'node' }],
  }));
};

it.each([1, 2] as const)('Returns numbers above 63 bits on version %i', async (version) => {
  const content = graphOf({
    safe: '9007199254740991',
    whole: '9223372036854775807',
    large: '12345678901234567890',
    huge: '123456789012345678901234',
    below: '-12345678901234567890',
    part: '12345678901234567890.5',
  });
  const engine = new ZenEngine({ loader: async () => content, version });
  const same = { safe: 9007199254740991, whole: 9223372036854775807, part: 12345678901234567890.5 };
  const exact = {
    ...same,
    large: '12345678901234567890',
    huge: '123456789012345678901234',
    below: '-12345678901234567890',
  };
  const rounded = { ...same, large: 12345678901234567890, huge: 1.2345678901234568e23, below: -12345678901234567890 };
  const decisions = [engine.createDecision(content), await engine.getDecision('any')];
  for (const trace of [false, true, 'string', 'reference', 'referenceString'] as const) {
    const responses = [await engine.evaluate('any', {}, { trace })];
    expect(responses[0]?.result).toEqual(rounded);
    for (const decision of decisions) {
      const response = await decision.evaluate({}, { trace });
      expect(response.result).toEqual(exact);
      responses.push(response);
    }
    for (const response of responses) {
      const text = JSON.stringify(response.trace ?? '');
      expect(text).toEqual(trace ? expect.stringContaining('huge') : '""');
      if (trace === 'reference') expect(text).toContain('"12345678901234567890"');
    }
  }
});

it.each([1, 2] as const)('Returns separate objects from a decision on version %i', async (version) => {
  const content = graphOf({ z: 'obj', a: 'obj' });
  const engine = new ZenEngine({ loader: async () => content, version });
  for (const decision of [engine.createDecision(content), await engine.getDecision('any')]) {
    const { result, trace } = await decision.evaluate({ obj: { q: 1 } }, { trace: true });
    const before = JSON.stringify(trace);
    result.z.q = 99;
    expect(result).toEqual({ z: { q: 99 }, a: { q: 1 } });
    expect(JSON.stringify(trace)).toEqual(before);
  }
});

describe('Expressions', () => {
  it('Evaluates standard expressions', async () => {
    const expressions = [
      { expression: '1 + 1', result: 2 },
      { expression: 'a > b', context: { a: 5, b: 3 }, result: true },
      { expression: 'sum(a)', context: { a: [1, 2, 3, 4] }, result: 10 },
      { expression: 'contains("some", "none")', result: false },
      { expression: 'matches("test@email.com", "\\w+@\\w+\\.com")', result: true },
    ];

    for (const { expression, result, context } of expressions) {
      expect(await evaluateExpression(expression, context)).toEqual(result);
      expect(evaluateExpressionSync(expression, context)).toEqual(result);
    }
  });

  it('Evaluates unary expressions', async () => {
    const expressions = [
      { expression: '>= 5', context: { $: 5 }, result: true },
      { expression: '< 5', context: { $: 5 }, result: false },
      { expression: '"FR", "ES"', context: { $: 'GB' }, result: false },
      { expression: 'contains($, "some")', context: { $: 'some-string' }, result: true },
    ];

    for (const { expression, result, context } of expressions) {
      expect(await evaluateUnaryExpression(expression, context)).toEqual(result);
      expect(evaluateUnaryExpressionSync(expression, context)).toEqual(result);
    }
  });

  it('Renders templates', async () => {
    const templateCases = [
      { template: '{{ a + 10 }}', context: { a: 10 }, result: 20 },
      { template: '{{ a + 10 }}', context: { a: 15 }, result: 25 },
      { template: '{{ a + 10 }}', context: { a: 20 }, result: 30 },
      { template: '{{ a + 10 }}', context: { a: 25 }, result: 35 },
    ];

    for (const { template, context, result } of templateCases) {
      expect(await renderTemplate(template, context)).toEqual(result);
      expect(renderTemplateSync(template, context)).toEqual(result);
    }
  });
});