// What the two recording players (src/timeline.js and src/recording.js) do alike, one copy
// for both: their state, speed, sound output, the markers crossed, and how often a report of
// the playhead is passed on. Where the playhead is, and what a seek or a stop does, is each
// player's own: it has `_emitPosition` and `_schedule`, and sets `options`, `_host` and
// `_speed`.

import { VoiceError } from './client.js';
import { Emitter } from './events.js';
import { clampSpeed } from './stretch.js';

/** What makes a marker the same one given again: its id, or its kind and time. */
export function markerKey(m) {
  return m.id !== undefined && m.id !== null ? `id:${m.id}` : `${m.kind}:${m.atMs}`;
}

export class Transport extends Emitter {
  /** @param {string} what what it is called in its errors (`player`, `timeline`) */
  constructor(what) {
    super();
    this._what = what;
    this._state = 'stopped';
    this._playing = false;
    this._closed = false;
    /** The markers, by time. */
    this._markers = [];
    this._holding = null;
    this._seq = 0;
    this._gen = 0;
    this._lastPosClock = -Infinity;
    this._lastSchedClock = -Infinity;
  }

  /** `playing`, `paused`, `stopped` or `buffering`. */
  get state() {
    return this._state;
  }

  get speed() {
    return this._speed;
  }

  /** The markers, by time. */
  get markers() {
    return this._markers.slice();
  }

  /** The AudioContext played through (the page's, or one made here), or null before there is one. */
  get audioContext() {
    return this._host.ctx;
  }

  /**
   * Call from a user's click or key press: starts the sound output (made now if none
   * was given). Rejects with code `audio-locked` when the browser keeps it stopped.
   */
  unlock() {
    if (this._closed) return Promise.reject(this._closedError());
    return this._host.unlock(this.options.unlockTimeoutMs);
  }

  /** 0.5–2.0, the pitch kept (held to the range); everything played the same. */
  setSpeed(x) {
    this._checkOpen();
    const s = clampSpeed(x);
    if (s === this._speed) return;
    this._speed = s;
    this._post({ type: 'speed', speed: s });
    this._emitPosition();
    this._schedule();
  }

  _closedError() {
    return new VoiceError(`this ${this._what} was closed`, 'closed');
  }

  _checkOpen() {
    if (this._closed) throw this._closedError();
  }

  _setState(s, detail = {}) {
    if (this._state === s) return;
    this._state = s;
    this.emit('state', s, detail);
  }

  _post(m, transfer) {
    this._host.post(m, transfer);
  }

  /** A `marker` event for each one after `a`, up to `b`. */
  _crossMarkers(a, b) {
    for (const mk of this._markers) {
      if (mk.atMs > b) break;
      if (mk.atMs > a) this.emit('marker', mk);
    }
  }

  /**
   * After the engine's report `m` is taken in: the position told and the sound looked after,
   * each only now and then while it plays, at once when it doesn't.
   */
  _reported(m) {
    if (!m.playing || m.clockMs - this._lastPosClock >= this.options.positionEveryMs) {
      this._lastPosClock = m.clockMs;
      this._emitPosition();
    }
    if (!m.playing || m.clockMs - this._lastSchedClock >= 100) {
      this._lastSchedClock = m.clockMs;
      this._schedule();
    }
  }
}
