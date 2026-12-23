(pinned, drawn) => {
  const { construct } = Reflect;
  const live = { now: Date.now, random: Math.random };
  const now = () => pinned() ?? live.now();
  const random = () => drawn() ?? live.random();
  const Replayed = new Proxy(Date, {
    apply: () => new Replayed().toString(),
    construct: (target, args, as) => construct(target, args.length ? args : [now()], as),
  });
  const replace = (object, key, value) =>
    Object.defineProperty(object, key, { value, writable: true, configurable: true });
  replace(Date, 'now', now);
  replace(Date.prototype, 'constructor', Replayed);
  replace(globalThis, 'Date', Replayed);
  replace(Math, 'random', random);
}
