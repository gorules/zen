// The realm hides these once a script runs.
const { Proxy, Reflect } = globalThis;
const { isExtensible } = Object;

let load = () => __getNodesData();
let log = [];
let start = 0;
const write = (lines) => log.push({ msSinceRun: Date.now() - start, lines });

const console = {
  log: (...args) => {
    try {
      write(args.map((arg) => JSON.stringify(arg)));
    } catch {
      write([JSON.stringify('failed to parse logging line')]);
    }
  },
};

// What a script finds as `this`. A shared realm has no room for more globals.
const realm = (libraries) => {
  if (isExtensible(globalThis)) {
    load = globalThis.__getNodesData;
    for (const name of ['config', '__evaluate', '__getNodesData']) delete globalThis[name];
    Object.assign(globalThis, { ...libraries, console, log: [], now: Date.now() });
  }
  return globalThis;
};

// Call a handler and give its result as text. The nodes are loaded once the
// script looks into them. If it only hands them on, `kept` stands for them.
const run = (input, call) => {
  let nodes, loaded;
  if (Array.isArray(input)) {
    delete input.$nodes;
  } else if (input?.$nodes) {
    const all = () => (loaded ??= load());
    const get = (_, trap) => (_, ...args) => Reflect[trap](all(), ...args);
    nodes = input.$nodes = new Proxy({}, new Proxy({}, { get }));
  }
  log = [];
  start = Date.now();
  const output = call(input);
  const kept =
    nodes !== undefined &&
    loaded === undefined &&
    output?.$nodes === nodes &&
    Object.getPrototypeOf(output) === Object.prototype &&
    !('toJSON' in output);
  return JSON.stringify({ output: kept ? { ...output, $nodes: 0 } : output, trace: { log }, kept });
};

export { console, realm, run };
export default { console, realm, run };
