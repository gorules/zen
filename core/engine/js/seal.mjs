export default (refuse, guard) => {
  const { defineProperty, freeze, getOwnPropertyDescriptor, getPrototypeOf } = Object;
  const { ownKeys } = Reflect;
  const { parse } = JSON;
  const trap = (value) => ({ get: () => refuse() || value, set: refuse });
  const kinds = [() => {}, function* () {}, async () => {}, async function* () {}];
  const live = new Set(['config', 'console', '__getNodesData']);
  const inherited = new Set(['constructor', 'message', 'name', 'toString', 'valueOf']);
  const hidden = new Set([
    eval,
    ...kinds.map((kind) => kind.constructor),
    Reflect,
    Proxy,
    Object.isExtensible,
    Object.isFrozen,
    Object.isSealed,
    Object.getOwnPropertyDescriptor,
    Object.getOwnPropertyDescriptors,
    Object.prototype.__lookupGetter__,
    Object.prototype.__lookupSetter__,
    FinalizationRegistry,
    WeakRef,
    performance,
  ]);
  const shared = new Set();
  let native = true;
  const roots = [
    globalThis,
    console,
    ...kinds,
    [].values(),
    ''[Symbol.iterator](),
    ''.matchAll(/a/g),
    new Map().values(),
    new Set().values(),
    [].values().map(refuse),
    Iterator.from({ next: refuse }),
    Iterator.concat(),
  ];
  const here = new Set(['eval_script', 'seal']);
  const usual = /^(cannot (read|set) property|not a function|value is not iterable|cannot convert undefined)/i;
  const frame = (site) => {
    const place = [site.getFileName(), site.getLineNumber(), site.getColumnNumber()];
    return `    at ${site.getFunctionName() || '<anonymous>'} (${site.isNative() ? 'native' : place.join(':')})\n`;
  };
  const judge = (error, sites) => {
    if (shared.has(error)) return;
    if (getPrototypeOf(error) !== TypeError.prototype || usual.test(error.message)) {
      return sites.filter((site) => !here.has(site.getFileName())).map(frame).join('');
    }
  };
  Error.prepareStackTrace = guard;
  defineProperty(Error, 'prepareStackTrace', trap());
  JSON.parse = { parse: (text, reviver) => parse(text, reviver && refuse()) }.parse;
  for (const key of Object.keys(globalThis)) {
    let value = globalThis[key];
    const set = (next) => refuse() || (value = next);
    defineProperty(globalThis, key, live.has(key) ? { get: () => value, set } : trap(value));
  }
  const inherit = (object, key, value) => {
    const set = function (value) {
      if (this === object) return refuse();
      defineProperty(this, key, { value, writable: true, enumerable: true, configurable: true });
    };
    defineProperty(object, key, { get: () => value, set });
  };
  const share = (object, library) => {
    if (library?.locale) hidden.add(library.locale);
    const found = new Set();
    const visit = (value) => Object(value) === value && !shared.has(value) && found.add(value);
    [object].flat().forEach(visit);
    for (const object of found) {
      shared.add(object);
      visit(getPrototypeOf(object));
      const heirs = object === Object.prototype || object instanceof Error || object === Error.prototype;
      const keys = ownKeys(object);
      // The length and the name of a function lead nowhere.
      if (native && keys.length === 2 && typeof object === 'function') {
        freeze(object);
        continue;
      }
      for (const key of keys) {
        const { value, get, set } = getOwnPropertyDescriptor(object, key);
        if (hidden.has(value)) {
          defineProperty(object, key, trap(value));
          continue;
        }
        visit(value ?? get);
        if (object === globalThis) continue;
        if (set) defineProperty(object, key, { set: refuse });
        if (heirs && inherited.has(key)) inherit(object, key, value);
      }
      freeze(object);
    }
  };
  share(roots);
  native = false;
  return [share, judge];
};
