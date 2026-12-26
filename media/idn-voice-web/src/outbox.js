// Commands kept until the server has them, as the native client library keeps them: a
// command is sent once the session is online and kept until a `pong` after it confirms
// it (the server handles a connection's messages in order), or until its answer comes
// for one that has an answer. After a drop, what wasn't confirmed or answered is sent
// again on the next session. Not for ever: one not yet sent after its hold (30 s; a text
// message 600 s; an SOS 3600 s) is dropped, and past the most kept waiting the oldest
// goes (an SOS only when no other is left). Joins and leaves are never dropped and don't
// count, nor does a command sent, until a drop puts it back among those waiting.
// Pure: time comes in as arguments.

import { VoiceError } from './error.js';

export const HOLD_CMD_MS = 30_000;
export const HOLD_MESSAGE_MS = 600_000;
export const HOLD_SOS_MS = 3_600_000;
export const HOLD_CMDS = 100;

const KEEP = new Set(['join', 'leave']);

/** Whether the count limit counts `e` and may drop it: not sent, and no join or leave. */
const droppable = (e) => e.conn === null && !KEEP.has(e.msg.t);

/**
 * @typedef {object} Entry
 * @property {object} msg the command
 * @property {number} addedAt
 * @property {number | null} conn the connection it was sent on, or null
 * @property {number} cover the ping whose pong confirms it (0: none sent after it yet)
 * @property {boolean} confirmed
 * @property {((m: object) => boolean) | null} answer what answers it
 * @property {(v: unknown) => void} resolve
 * @property {(e: Error) => void} reject
 */

export class Outbox {
  constructor(limits = {}) {
    this.holdCmdMs = limits.holdCmdMs ?? HOLD_CMD_MS;
    this.holdMessageMs = limits.holdMessageMs ?? HOLD_MESSAGE_MS;
    this.holdSosMs = limits.holdSosMs ?? HOLD_SOS_MS;
    this.max = Math.max(1, limits.max ?? HOLD_CMDS);
    /** @type {Entry[]} */
    this.entries = [];
  }

  /** The hold of a command, ms (Infinity: never dropped). */
  hold(msg) {
    if (KEEP.has(msg.t)) return Infinity;
    if (msg.t === 'message') return this.holdMessageMs;
    if (msg.t === 'sos') return this.holdSosMs;
    return this.holdCmdMs;
  }

  /**
   * A command to send. Returns the entry, and those the count limit dropped.
   * @returns {{entry: Entry, dropped: Entry[]}}
   */
  add(msg, now, answer = null, resolve = () => {}, reject = () => {}) {
    const entry = { msg, addedAt: now, conn: null, cover: 0, confirmed: false, answer, resolve, reject };
    this.entries.push(entry);
    return { entry, dropped: this._limit() };
  }

  /**
   * Past the most waiting, the oldest go; returns them. (Joins counted too: a page with many
   * channels to join again after a drop threw a waiting SOS out. Those sent counted too: one
   * the server carried out was told as not sent.)
   */
  _limit() {
    const dropped = [];
    let waiting = this.entries.filter(droppable).length;
    for (; waiting > this.max; waiting--) dropped.push(...this.entries.splice(this._oldestDroppable(), 1));
    return dropped;
  }

  /** Where the oldest waiting command that may go is; an SOS only when nothing else can (-1: none). */
  _oldestDroppable() {
    let sos = -1;
    for (let i = 0; i < this.entries.length; i++) {
      if (!droppable(this.entries[i])) continue;
      if (this.entries[i].msg.t === 'sos') {
        if (sos < 0) sos = i;
        continue;
      }
      return i;
    }
    return sos;
  }

  /** When the first command not sent has waited past its hold (Infinity: none will). */
  nextExpiry() {
    let at = Infinity;
    for (const e of this.entries) if (e.conn === null) at = Math.min(at, e.addedAt + this.hold(e.msg) + 1);
    return at;
  }

  /** Commands not sent before their hold ran out (removed). */
  expire(now) {
    const dropped = [];
    this.entries = this.entries.filter((e) => {
      if (e.conn !== null || now - e.addedAt <= this.hold(e.msg)) return true;
      dropped.push(e);
      return false;
    });
    return dropped;
  }

  /** What to send on connection `conn` now: every entry not yet sent on it, in order. */
  toSend(conn) {
    return this.entries.filter((e) => e.conn !== conn);
  }

  /** `e` was sent on `conn`; `ping` is the number the next ping will have. */
  sent(e, conn, ping) {
    e.conn = conn;
    e.cover = ping;
    e.confirmed = false;
  }

  /**
   * The connection is gone: unconfirmed or unanswered commands wait again, to go on the next
   * one. Returns those the count limit dropped then.
   */
  dropped() {
    for (const e of this.entries) {
      e.conn = null;
      e.cover = 0;
      e.confirmed = false;
    }
    return this._limit();
  }

  /** The pong of ping `k` came: commands sent before it are confirmed; those with no answer are done. */
  pong(k) {
    this.entries = this.entries.filter((e) => {
      if (e.conn === null || e.cover === 0 || e.cover > k) return true;
      e.confirmed = true;
      if (e.answer) return true;
      e.resolve(undefined);
      return false;
    });
  }

  /** A server message: the first entry it answers is done. Returns whether one was. */
  answer(m) {
    const i = this.entries.findIndex((e) => e.conn !== null && e.answer && e.answer(m));
    if (i < 0) return false;
    const [e] = this.entries.splice(i, 1);
    e.resolve(m);
    return true;
  }

  /**
   * An `error` of the server: the command it names by its `ref` is refused; without one, the
   * oldest sent one of `what` (a join's: of that channel, where it is named). It is final:
   * not sent again. Returns it, or null.
   */
  refuse(m) {
    const byRef = m.ref !== undefined && m.ref !== null;
    const i = this.entries.findIndex((e) => {
      if (e.conn === null) return false;
      if (byRef) return e.msg.ref === m.ref;
      return e.msg.t === m.what && (m.what !== 'join' || m.channel === undefined || m.channel === e.msg.channel);
    });
    if (i < 0) return null;
    const [e] = this.entries.splice(i, 1);
    e.reject(new VoiceError(m.error, m.code || 'refused', { error: m.error, what: m.what || e.msg.t }));
    return e;
  }

  /** Every entry refused with `err` (the client closed). */
  clear(err) {
    const all = this.entries;
    this.entries = [];
    for (const e of all) e.reject(err);
  }
}
