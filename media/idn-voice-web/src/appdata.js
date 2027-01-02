// App data (docs/VOICE-CLIENT.md): small texts between the application and the site's program
// on Voice's connection. The pure parts: limits, the shapes of a topic and an id, sizes in
// UTF-8 bytes, and a long message cut into `data_part` pieces and joined again.

import { LINK_SETTINGS } from './protocol.js';

/** A payload's most bytes where the server hasn't said. */
export const DATA_MAX_BYTES = LINK_SETTINGS.data_max_bytes.default;
/** A piece's most bytes where the server hasn't said. */
export const DATA_PIECE_BYTES = LINK_SETTINGS.data_piece_bytes.default;
/** How long requestData() waits for the answer, ms. */
export const DATA_TIMEOUT_MS = 15_000;
/** The longest message joined from pieces, characters (the largest payload, every byte escaped). */
export const DATA_JOINED_MAX = 512 * 1024;
/** An application's own id is this long at most, bytes. */
const DATA_ID_BYTES = 64;

const TOPIC = /^[A-Za-z0-9._/-]{1,64}$/;
const LONE_SURROGATE = /\p{Surrogate}/u;

/** Whether `topic` is 1 to 64 of the characters a topic may have. */
export function validTopic(topic) {
  return typeof topic === 'string' && TOPIC.test(topic);
}

/** Whether `payload` is a text that has a UTF-8 form (no half of a surrogate pair). */
export function validPayload(payload) {
  return typeof payload === 'string' && !LONE_SURROGATE.test(payload);
}

/** Whether `id` can be a request's own id: a text of 1 to 64 bytes. */
export function validId(id) {
  return validPayload(id) && id.length > 0 && utf8Length(id) <= DATA_ID_BYTES;
}

/** A character's bytes in UTF-8. */
function width(ch) {
  const c = ch.codePointAt(0);
  return c < 0x80 ? 1 : c < 0x800 ? 2 : c < 0x10000 ? 3 : 4;
}

/** A text's size in bytes of UTF-8. */
export function utf8Length(text) {
  let n = 0;
  for (const ch of text) n += width(ch);
  return n;
}

/** `text` in slices of `max` bytes of UTF-8 at most, cut between characters. */
export function cutPieces(text, max) {
  const pieces = [];
  let start = 0;
  let end = 0;
  let bytes = 0;
  for (const ch of text) {
    const w = width(ch);
    if (bytes + w > max && end > start) {
      pieces.push(text.slice(start, end));
      start = end;
      bytes = 0;
    }
    bytes += w;
    end += ch.length;
  }
  pieces.push(text.slice(start));
  return pieces;
}

/** Pushes acknowledged in one message at most. */
export const DATA_ACKS_EACH = 256;
/** How far back pushes are told apart by their numbers; the server keeps fewer. */
const HAD = 1024;

/** The pushes the application has had, by their numbers in the stream `hello` names. */
export class PushesHad {
  constructor() {
    /** The stream's name (`data_from`), told at the next connection; null: none. */
    this.from = null;
    this._top = 0;
    this._seqs = new Set();
  }

  /**
   * A `hello` names the stream `from`; one that isn't the connection's `first` may leave it
   * out, which changes nothing.
   */
  stream(from, first) {
    const name = typeof from === 'string' ? from : null;
    if ((!first && name === null) || name === this.from) return;
    this.from = name;
    this._top = 0;
    this._seqs.clear();
  }

  /** Whether push `seq` is new to the application; it is had from now on. */
  fresh(seq) {
    if (seq <= this._top - HAD || this._seqs.has(seq)) return false;
    this._seqs.add(seq);
    if (seq > this._top) {
      this._top = seq;
      for (const s of this._seqs) if (s <= seq - HAD) this._seqs.delete(s);
    }
    return true;
  }
}

/** Joins one connection's incoming `data_part` pieces. */
export class PieceJoiner {
  constructor() {
    this._set = null;
  }

  /**
   * One piece: the whole message's text once its last piece came, else null. A piece out of
   * order, or a new `n` before the last was complete, drops the unfinished one.
   */
  add({ n, i, of, s }) {
    if (i === 0) this._set = { n, of, chunks: [], length: 0 };
    const set = this._set;
    if (!set || set.n !== n || set.of !== of || i !== set.chunks.length || !(i < of) || typeof s !== 'string') {
      this._set = null;
      return null;
    }
    set.chunks.push(s);
    set.length += s.length;
    if (set.length > DATA_JOINED_MAX) {
      this._set = null;
      return null;
    }
    if (set.chunks.length < of) return null;
    this._set = null;
    return set.chunks.join('');
  }
}

/**
 * Runs `fn` as a task of its own, after what waits (sound, other messages). (Not a timer
 * where it can be helped: a hidden page's chained timers are held back.)
 */
export function nextTask(fn) {
  if (typeof MessageChannel !== 'function') {
    setTimeout(fn, 0);
    return;
  }
  const c = new MessageChannel();
  c.port1.onmessage = () => {
    c.port1.close();
    c.port2.close();
    fn();
  };
  c.port2.postMessage(0);
}
