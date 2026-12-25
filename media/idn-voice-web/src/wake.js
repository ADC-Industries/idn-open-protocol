// A page that slept (a phone's screen off, a tab in the background, a laptop closed) loses
// its connection without a word. The browser says when it is back: `visibilitychange` (seen
// again), `pageshow` (also from the back-forward cache) and `online` (a network again).

/**
 * Calls `woke(reason)` whenever the page may have slept; `reason` is the event's name.
 * Returns a function that stops it. Without a document or window (Node.js, a worker) only
 * what is there is listened to.
 * @param {(reason: string) => void} woke
 * @param {{document?: EventTarget & {visibilityState?: string}, window?: EventTarget}} [targets]
 */
export function watchWake(woke, targets = {}) {
  const doc = targets.document ?? globalThis.document;
  const win = targets.window ?? globalThis.window ?? globalThis;
  const undo = [];
  const listen = (target, name, fn) => {
    if (!target || typeof target.addEventListener !== 'function') return;
    target.addEventListener(name, fn);
    undo.push(() => target.removeEventListener(name, fn));
  };
  listen(doc, 'visibilitychange', () => {
    if (doc.visibilityState === 'visible') woke('visibilitychange');
  });
  listen(win, 'pageshow', () => woke('pageshow'));
  listen(win, 'online', () => woke('online'));
  return () => {
    for (const f of undo.splice(0)) f();
  };
}
