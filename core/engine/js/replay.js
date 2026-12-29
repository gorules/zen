(pinned) => {
  const { construct } = Reflect;
  const live = Date.now;
  const now = () => pinned() ?? live();
  const Replayed = new Proxy(Date, {
    apply: () => new Replayed().toString(),
    construct: (target, args, as) => construct(target, args.length ? args : [now()], as),
  });
  const replace = (object, key, value) =>
    Object.defineProperty(object, key, { value, writable: true, configurable: true });
  replace(Date, 'now', now);
  replace(Date.prototype, 'constructor', Replayed);
  replace(globalThis, 'Date', Replayed);
}
