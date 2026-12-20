// A small event emitter. A listener that throws doesn't stop the others; its error goes
// to the `listenerError` handler (by default the console).

export class Emitter {
  constructor() {
    /** @type {Map<string, Set<Function>>} */
    this._handlers = new Map();
    this.listenerError = (e) => {
      if (typeof console !== 'undefined') console.error(e);
    };
  }

  /** Calls `fn` for each `name` event; returns a function that stops it. */
  on(name, fn) {
    if (typeof fn !== 'function') throw new TypeError('a listener is a function');
    let set = this._handlers.get(name);
    if (!set) this._handlers.set(name, (set = new Set()));
    set.add(fn);
    return () => this.off(name, fn);
  }

  /** Calls `fn` for the next `name` event only. */
  once(name, fn) {
    const off = this.on(name, (...a) => {
      off();
      fn(...a);
    });
    return off;
  }

  off(name, fn) {
    const set = this._handlers.get(name);
    if (set) {
      set.delete(fn);
      if (set.size === 0) this._handlers.delete(name);
    }
  }

  emit(name, ...args) {
    const set = this._handlers.get(name);
    if (!set) return false;
    for (const fn of [...set]) {
      try {
        fn(...args);
      } catch (e) {
        this.listenerError(e);
      }
    }
    return true;
  }
}
