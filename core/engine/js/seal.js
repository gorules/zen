(refuse) => {
  const { defineProperty, freeze, getOwnPropertyDescriptor, getPrototypeOf } = Object;
  const { ownKeys } = Reflect;
  const trap = { get: refuse, set: refuse };
  const kinds = [() => {}, function* () {}, async () => {}, async function* () {}];
  const live = new Set(['config', 'console', '__getNodesData']);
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
  Error.prepareStackTrace = refuse;
  defineProperty(Error, 'prepareStackTrace', trap);
  for (const key of Object.keys(globalThis)) {
    let value = globalThis[key];
    const set = (next) => refuse() || (value = next);
    defineProperty(globalThis, key, live.has(key) ? { get: () => value, set } : trap);
  }
  const share = (roots) => {
    const found = new Set(roots);
    const visit = (value) => Object(value) === value && !shared.has(value) && found.add(value);
    for (const object of found) {
      shared.add(object);
      visit(getPrototypeOf(object));
      for (const key of ownKeys(object)) {
        const { value, get, set, enumerable, configurable } = getOwnPropertyDescriptor(object, key);
        if (hidden.has(value)) {
          defineProperty(object, key, trap);
          continue;
        }
        visit(value);
        visit(get);
        if (object === globalThis) continue;
        if (set) defineProperty(object, key, { set: refuse });
        if (enumerable && configurable && !get) {
          const read = function () {
            return this === object ? refuse() : value;
          };
          defineProperty(object, key, { get: read, set: refuse });
        }
      }
      freeze(object);
    }
  };
  share(roots);
  const handlers = new Map();
  return (id, handler) => {
    if (handler) {
      share([handler]);
      handlers.set(id, handler);
    }
    return handlers.get(id);
  };
}
