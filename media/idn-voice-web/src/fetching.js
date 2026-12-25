// Sounds fetched, decoded and kept, for both recording players (src/timeline.js: a clip's
// file; src/recording.js: a segment of a track). Which sounds are wanted and which are let
// go is the player's; here is what the two do alike with each one:
//
// - It is asked for with a signal that aborts once it is no longer wanted, and, with a
//   time limit, given up when it doesn't come: a request that never ends would hold one
//   of the few places for ever.
// - An answer that comes after that is ignored. A sound given up or cancelled frees its
//   place at once, whether or not the page's function heeds the signal.
// - The bytes held decoded are counted.
//
// A sound is any object of the player's; its `state` (`idle`, `loading`, `ready`,
// `failed`), `bytes` and `error` are kept here.

import { errText } from './worklet-host.js';

/** The longest a browser's timer waits, ms. */
const TIMER_MAX_MS = 2 ** 31 - 1;

export class SoundStore {
  /**
   * @param {{
   *   limitMs?: () => number,
   *   dropped: (sound: any) => void,
   * }} o `limitMs`: how long a sound may take to come (0: for ever), asked at each fetch;
   *   `dropped`: a sound held was let go (the player's thread must let go of it too)
   */
  constructor({ limitMs = () => 0, dropped }) {
    this._limitMs = limitMs;
    this._dropped = dropped;
    /** The sounds on their way: each one's `{ctrl, timer}`. */
    this._jobs = new Map();
    /** The sounds held decoded. */
    this.ready = new Set();
    /** Decoded sound held, bytes. */
    this.bytes = 0;
  }

  /** Sounds on their way now. */
  get fetching() {
    return this._jobs.size;
  }

  /**
   * Fetches and decodes a sound. Nothing of `how` is called once it was cancelled.
   * @param {any} sound
   * @param {{
   *   get: (signal: AbortSignal | undefined) => any,
   *   decode: (got: any) => any,
   *   take: (decoded: any) => {bytes: number, post: () => void} | null,
   *   failed: (e: unknown, stage: 'fetch-failed' | 'decode-failed') => void,
   *   after: () => void,
   * }} how `get`: asks the page; `decode`: its answer decoded; `take`: what is kept of it
   *   (its size, and its handing to the player's thread), or null for one out of date
   *   already (idle again); `failed`: it couldn't be had; `after`: it is no longer on its
   *   way, however it ended
   */
  async fetch(sound, how) {
    const job = { ctrl: typeof AbortController === 'function' ? new AbortController() : null, timer: null };
    const gone = () => this._jobs.get(sound) !== job;
    this._jobs.set(sound, job);
    sound.state = 'loading';
    sound.error = null;
    let stage = 'fetch-failed';
    try {
      const got = await this._within(job, how.get(job.ctrl ? job.ctrl.signal : undefined));
      if (gone()) return;
      stage = 'decode-failed';
      const decoded = await how.decode(got);
      if (gone()) return;
      const kept = how.take(decoded);
      if (!kept) {
        sound.state = 'idle';
        return;
      }
      sound.bytes = kept.bytes;
      sound.state = 'ready';
      this.ready.add(sound);
      this.bytes += kept.bytes;
      kept.post();
    } catch (e) {
      if (gone()) return;
      sound.state = 'failed';
      sound.error = errText(e);
      how.failed(e, stage);
    } finally {
      if (!gone()) {
        this._jobs.delete(sound);
        how.after();
      }
    }
  }

  /** `answer`, or a failure (and the signal aborted) once the time limit is over. */
  _within(job, answer) {
    const ms = Number(this._limitMs());
    if (!(ms > 0) || ms === Infinity) return answer;
    return new Promise((resolve, reject) => {
      job.timer = setTimeout(() => {
        reject(new Error(`no answer in ${ms / 1000} s`));
        if (job.ctrl) job.ctrl.abort();
      }, Math.min(ms, TIMER_MAX_MS));
      Promise.resolve(answer)
        .then(resolve, reject)
        .finally(() => clearTimeout(job.timer));
    });
  }

  /** A sound on its way given up: its signal aborted, its place free. Whether it was. */
  cancel(sound) {
    const job = this._jobs.get(sound);
    if (!job) return false;
    this._jobs.delete(sound);
    clearTimeout(job.timer);
    sound.state = 'idle';
    if (job.ctrl) job.ctrl.abort();
    return true;
  }

  /** A sound held let go. */
  evict(sound) {
    if (!this.ready.delete(sound)) return;
    this._dropped(sound);
    this.bytes -= sound.bytes;
    sound.bytes = 0;
    sound.state = 'idle';
  }

  /** Everything given up and forgotten, `dropped` not told (the player starts afresh). */
  clear() {
    this.ready.clear();
    this.bytes = 0;
    for (const sound of [...this._jobs.keys()]) this.cancel(sound);
  }
}
