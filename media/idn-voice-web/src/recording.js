// A multi-track recording player with no user interface: the application draws the
// transport, the mixer and the waveforms; this loads, mixes and reports. It plays a
// studio recording in one of two ways, the application's choice at `load`:
//
// - `mix`: one long stream, mono or stereo (a preview or mixdown of the recording).
// - `tracks`: every track at once (built for 32–64, each mono or stereo, all the same
//   length and start), with gain, mute, solo and pan per track and a master gain.
//
// An hour of 64 tracks cannot be decoded into memory, so the sound comes in segments on
// a fixed grid (`segmentMs`, 10 s by default, whole milliseconds): the application's
// `sound(trackId, fromMs, toMs, {signal, index})` gives one segment of one track, encoded
// (decoded here by the context) or already decoded. Only a window around the playhead is
// kept decoded (`behindMs` back, `aheadMs` ahead, under `maxDecodedMb`); what the
// playhead will reach first is fetched first, `fetchConcurrency` at a time; what falls
// out of the window is let go, and a fetch for it is cancelled (its `signal` aborts).
//
// Playing is the audio thread's (src/recording-engine.js in the AudioWorklet that the
// clips timeline uses too): one clock for every track, so they stay sample-locked
// through seeks, speed changes and waits for sound; the stretcher runs after the tracks
// are summed. This class is a sibling of RecordingTimeline rather than a kind of it: a
// timeline is clips scattered over real time (listed in pages, packed, followed live),
// a recording is parallel tracks of one length through a mixer; they share the engine
// core, the stretcher, the worklet, the waveform helpers and the context handling.

import { VoiceError } from './client.js';
import { Emitter } from './events.js';
import { parsePeaks, summarize, summaryRange } from './level.js';
import { PCM_SCALE, segmentLength } from './recording-engine.js';
import { Resampler } from './resample.js';
import { clampSpeed } from './stretch.js';
import { WorkletHost, decode, errText, toArrayBuffer } from './worklet-host.js';

export const RECORDING_DEFAULTS = Object.freeze({
  segmentMs: 10_000,
  aheadMs: 15_000,
  behindMs: 3_000,
  maxDecodedMb: 256,
  fetchConcurrency: 6,
  fetchInaudible: true,
  rampMs: 8,
  scrubPreviewMs: 0,
  positionEveryMs: 100,
  reportEveryMs: 20,
  waveformPerS: 100,
  stretchFrameMs: 20,
  stretchSearchMs: 7,
  unlockTimeoutMs: 3000,
  speed: 1,
});

/** A track's or the master's gain at most, dB: a slip of a slider must not deafen. */
export const GAIN_MAX_DB = 24;

/** Segment keys: track index × this + segment index (an hour is 360 segments of 10 s). */
const KEY_STRIDE = 1 << 22;

/**
 * The playback just past the playhead whose segments come whatever the memory cap, ms:
 * the player stops before reading into sound it lacks, and its look-ahead (the
 * stretcher's frames, the report's delay) is well under this, so a playhead just before
 * a segment's end never waits for a segment the cap would never let come.
 */
const MUST_MS = 250;

function dbToGain(db) {
  if (db === -Infinity) return 0;
  return 10 ** (db / 20);
}

function clampDb(db, what) {
  const v = Number(db);
  if (v === -Infinity) return v;
  if (!Number.isFinite(v)) throw new TypeError(`${what} is a number of dB`);
  return Math.min(GAIN_MAX_DB, v);
}

function clampPan(p) {
  const v = Number(p);
  return Number.isFinite(v) ? Math.min(1, Math.max(-1, v)) : 0;
}

/** A gain so small it is a rounding error of cos(π/2): exactly nothing. */
const snap = (g) => (Math.abs(g) < 1e-12 ? 0 : g);

/**
 * Each track's left and right gain from its settings (pure).
 * - Solo: while any track is soloed only soloed tracks are heard. Mute always wins.
 * - Gain: the track's dB plus the master's.
 * - Pan, a mono track: constant power (centre −3 dB a side, hard left 0 dB left only).
 *   A stereo track: a balance (centre both sides at full gain, one side turned down).
 * - `panLaw: false` (one mix stream): no pan law, the gain on both sides.
 * @param {Array<{id: unknown, channels?: number, gainDb?: number, mute?: boolean, solo?: boolean, pan?: number}>} tracks
 * @param {{masterGainDb?: number, panLaw?: boolean}} [o]
 * @returns {Array<{id: unknown, audible: boolean, gl: number, gr: number}>}
 */
export function mixGains(tracks, { masterGainDb = 0, panLaw = true } = {}) {
  const soloing = tracks.some((t) => t.solo);
  return tracks.map((t) => {
    const audible = !t.mute && (!soloing || !!t.solo);
    if (!audible) return { id: t.id, audible, gl: 0, gr: 0 };
    const g = dbToGain((t.gainDb ?? 0) + masterGainDb);
    const pan = clampPan(t.pan);
    if (!panLaw) return { id: t.id, audible, gl: g, gr: g };
    if ((t.channels || 1) === 1) {
      const th = ((pan + 1) * Math.PI) / 4;
      return { id: t.id, audible, gl: snap(g * Math.cos(th)), gr: snap(g * Math.sin(th)) };
    }
    return { id: t.id, audible, gl: g * Math.min(1, 1 - pan), gr: g * Math.min(1, 1 + pan) };
  });
}

/** Float samples as 16-bit integers at the engine's scale. */
function toInt16(f) {
  const out = new Int16Array(f.length);
  for (let i = 0; i < f.length; i++) {
    const v = Math.round(f[i] * PCM_SCALE);
    out[i] = v > 32767 ? 32767 : v < -32768 ? -32768 : v;
  }
  return out;
}

/**
 * Planes made to a track's channel count and its segment's exact length: `skip` samples
 * of pre-roll dropped from the start, the rest cut or padded with silence. The length is
 * the grid's, not the decoder's, so a decoder that gives a few samples more or less
 * never shifts a track against the others.
 */
function fitPlanes(src, channels, len, skip) {
  const take = (p) => {
    const out = new Float32Array(len);
    const from = Math.min(p.length, skip);
    out.set(p.subarray(from, Math.min(p.length, from + len)));
    return out;
  };
  if (src.length === 0) return Array.from({ length: channels }, () => new Float32Array(len));
  if (channels === 1) {
    if (src.length === 1) return [take(src[0])];
    const a = take(src[0]);
    const b = take(src[1]);
    for (let i = 0; i < len; i++) a[i] = (a[i] + b[i]) / 2;
    return [a];
  }
  if (src.length === 1) {
    const a = take(src[0]);
    return [a, Float32Array.from(a)];
  }
  return [take(src[0]), take(src[1])];
}

/** A waveform summary of planes: per step the lowest and highest of any channel. */
function summarizePlanes(planes, rate, perS) {
  let sum = null;
  for (const p of planes) {
    const s = summarize(p, rate, perS);
    if (!sum) sum = s;
    else {
      for (let i = 0; i < s.min.length; i++) {
        if (s.min[i] < sum.min[i]) sum.min[i] = s.min[i];
        if (s.max[i] > sum.max[i]) sum.max[i] = s.max[i];
      }
    }
  }
  return sum;
}

/** Whole segment indices [a, b] as merged ms ranges. */
function rangesOf(ks, segMs, durationMs) {
  const sorted = [...ks].sort((x, y) => x - y);
  const out = [];
  for (const k of sorted) {
    const a = k * segMs;
    const b = Math.min(durationMs, (k + 1) * segMs);
    const last = out[out.length - 1];
    if (last && last[1] === a) last[1] = b;
    else out.push([a, b]);
  }
  return out;
}

function markerKey(m) {
  return m.id !== undefined && m.id !== null ? `id:${m.id}` : `${m.kind}:${m.atMs}`;
}

export class RecordingPlayer extends Emitter {
  /**
   * @param {import('../index').RecordingPlayerOptions} opts
   */
  constructor(opts) {
    super();
    if (!opts || typeof opts.sound !== 'function') throw new TypeError('RecordingPlayer needs { sound }');
    this._soundFn = opts.sound;
    this.options = { ...RECORDING_DEFAULTS, ...(opts.options || {}) };
    this._host = new WorkletHost({
      audioContext: opts.audioContext,
      contextOptions: opts.contextOptions,
      destination: opts.destination,
      workletUrl: opts.workletUrl ?? new URL('./timeline-worklet.js', import.meta.url).href,
      processor: 'idn-voice-recording',
      outputChannels: 2,
      processorOptions: () => ({ settings: this._engineSettings() }),
      onMessage: (m) => this._fromEngine(m),
      onReady: () => {
        this._syncEngine();
        this._schedule();
      },
      onError: (e) => this.emit('error', e),
    });
    this._state = 'stopped';
    this._playing = false;
    this._speed = clampSpeed(this.options.speed);
    /** The recording loaded: mode, length, grid, tracks. */
    this._rec = null;
    this._tracks = [];
    this._byId = new Map();
    this._mixPeaks = null;
    this._markers = [];
    this._masterDb = 0;
    this._pos = 0;
    this._holding = null;
    this._waiting = [];
    this._seq = 0;
    this._gen = 0;
    /** @type {Map<number, {key: number, t: object, k: number, state: string, ctrl: AbortController | null, bytes: number, summary: object | null, cancelled: boolean, error?: string}>} */
    this._segs = new Map();
    this._decodedBytes = 0;
    this._fetching = 0;
    this._lastPosClock = -Infinity;
    this._lastSchedClock = -Infinity;
    this._rangesQueued = false;
    this._rangesSig = '';
    this._closed = false;
  }

  // ------------------------------------------------------------------ state to read

  /** `playing`, `paused`, `stopped` or `buffering`. */
  get state() {
    return this._state;
  }

  /** `mix` or `tracks`, or null before a load. */
  get mode() {
    return this._rec ? this._rec.mode : null;
  }

  get speed() {
    return this._speed;
  }

  /** The playhead, ms from the recording's start. */
  get positionMs() {
    return this._pos;
  }

  get durationMs() {
    return this._rec ? this._rec.durationMs : 0;
  }

  get segmentMs() {
    return this._rec ? this._rec.segMs : this.options.segmentMs;
  }

  /** Each track's settings and whether it is heard now. */
  get tracks() {
    return this._tracks.map((t) => this._trackState(t));
  }

  get masterGainDb() {
    return this._masterDb;
  }

  /** The markers, by time. */
  get markers() {
    return this._markers.slice();
  }

  /** While buffering: the tracks the playhead waits for. */
  get waiting() {
    return this._waiting.slice();
  }

  /** Decoded sound held now, bytes. */
  get decodedBytes() {
    return this._decodedBytes;
  }

  /** The AudioContext played through (the page's, or one made here), or null before there is one. */
  get audioContext() {
    return this._host.ctx;
  }

  // ------------------------------------------------------------------ helpers

  _checkOpen() {
    if (this._closed) throw new VoiceError('this player was closed', 'closed');
  }

  _setState(s, detail = {}) {
    if (this._state === s) return;
    this._state = s;
    this.emit('state', s, detail);
  }

  _post(m, transfer) {
    this._host.post(m, transfer);
  }

  _engineSettings() {
    const o = this.options;
    return { rampMs: o.rampMs, reportEveryMs: o.reportEveryMs, stretchFrameMs: o.stretchFrameMs, stretchSearchMs: o.stretchSearchMs };
  }

  _trackState(t) {
    return { id: t.id, name: t.name, channels: t.channels, gainDb: t.gainDb, mute: t.mute, solo: t.solo, pan: t.pan, audible: t.audible };
  }

  _track(id) {
    this._checkOpen();
    const t = this._byId.get(id);
    if (!t) throw new RangeError(`no track ${String(id)}`);
    return t;
  }

  _rate() {
    return (this._host.ctx && this._host.ctx.sampleRate) || 48000;
  }

  /** The output's channels: two for tracks (pan), the stream's own for a mix. */
  _outChannels() {
    if (!this._rec) return 2;
    return this._rec.mode === 'tracks' ? 2 : this._tracks[0].channels;
  }

  _recomputeGains() {
    const panLaw = !!this._rec && this._rec.mode === 'tracks';
    const gs = mixGains(this._tracks, { masterGainDb: this._masterDb, panLaw });
    gs.forEach((g, i) => {
      const t = this._tracks[i];
      t.audible = g.audible;
      t.gl = g.gl;
      t.gr = g.gr;
    });
  }

  _gainsMsg() {
    return this._tracks.map((t) => ({ id: t.id, channels: t.channels, gl: t.gl, gr: t.gr, hold: t.audible }));
  }

  // ------------------------------------------------------------------ the engine

  /** Everything the player must know, sent again (a new player). */
  _syncEngine() {
    this._post({ type: 'speed', speed: this._speed });
    if (this._rec) {
      this._post({
        type: 'reset',
        gen: this._gen,
        seq: this._seq,
        segMs: this._rec.segMs,
        durationMs: this._rec.durationMs,
        channels: this._outChannels(),
        tracks: this._gainsMsg(),
      });
      this._post({ type: 'seek', seq: this._seq, posMs: this._pos });
    }
    if (this._playing) this._post({ type: 'play' });
  }

  _fromEngine(m) {
    if (!m || this._closed) return;
    switch (m.type) {
      case 'pos':
        if (m.gen === this._gen && m.seq === this._seq) this._onPos(m);
        break;
      case 'end':
        if (m.gen === this._gen && m.seq === this._seq && this._playing) {
          this._playing = false;
          this._setState('paused', { why: 'end' });
        }
        break;
      default:
        break;
    }
  }

  _onPos(m) {
    const prev = this._pos;
    this._pos = Math.min(Math.max(0, m.posMs), this.durationMs);
    this._holding = m.holding || null;
    this._waiting = this._holding === 'buffer' ? m.waiting || [] : [];
    if (this._playing) {
      if (this._holding === 'buffer') this._setState('buffering', { waiting: this._waiting.slice() });
      else this._setState('playing');
    }
    if (this._playing && this._pos > prev) this._crossMarkers(prev, this._pos);
    if (!m.playing || m.clockMs - this._lastPosClock >= this.options.positionEveryMs) {
      this._lastPosClock = m.clockMs;
      this._emitPosition();
    }
    if (!m.playing || m.clockMs - this._lastSchedClock >= 100) {
      this._lastSchedClock = m.clockMs;
      this._schedule();
    }
  }

  _emitPosition() {
    this.emit('position', { ms: this._pos, durationMs: this.durationMs, speed: this._speed });
  }

  _crossMarkers(a, b) {
    for (const mk of this._markers) {
      if (mk.atMs > b) break;
      if (mk.atMs > a) this.emit('marker', mk);
    }
  }

  // ------------------------------------------------------------------ loading

  /**
   * Takes a recording: its mode, length, grid, tracks (or mix stream) and markers. The
   * playhead goes to its start, stopped; sound is fetched as the window needs it.
   * @param {import('../index').RecordingDescription} desc
   */
  load(desc) {
    this._checkOpen();
    if (!desc || typeof desc !== 'object') throw new TypeError('load needs a description');
    const mode = desc.mode;
    if (mode !== 'mix' && mode !== 'tracks') throw new RangeError('mode is mix or tracks');
    const durationMs = Number(desc.durationMs);
    if (!Number.isFinite(durationMs) || durationMs <= 0) throw new RangeError('durationMs is a positive number');
    const segMs = desc.segmentMs ?? this.options.segmentMs;
    if (!Number.isInteger(segMs) || segMs < 100) throw new RangeError('segmentMs is a whole number of ms, 100 at least');
    const list = mode === 'mix' ? [{ ...(desc.mix || {}), id: 'mix' }] : desc.tracks;
    if (!Array.isArray(list) || list.length === 0) throw new RangeError('a tracks recording needs tracks');
    const seen = new Set();
    const tracks = list.map((d, index) => {
      if (!d || d.id === undefined || d.id === null) throw new TypeError('each track needs an id');
      if (mode === 'tracks' && d.id === 'mix') throw new RangeError('"mix" names the mix, not a track');
      if (seen.has(d.id)) throw new RangeError(`track ${String(d.id)} twice`);
      seen.add(d.id);
      return {
        id: d.id,
        index,
        name: d.name ?? String(d.id),
        channels: d.channels === 2 ? 2 : 1,
        gainDb: d.gainDb === undefined ? 0 : clampDb(d.gainDb, 'gainDb'),
        mute: !!d.mute,
        solo: !!d.solo,
        pan: clampPan(d.pan ?? 0),
        peaks: parsePeaks(d.peaks),
        audible: true,
        gl: 0,
        gr: 0,
      };
    });

    if (Math.ceil(durationMs / segMs) >= KEY_STRIDE) throw new RangeError('too many segments: a longer segmentMs');
    this._cancelAll();
    this._gen++;
    this._seq++;
    this._rec = { mode, durationMs, segMs, segments: Math.ceil(durationMs / segMs) };
    this._tracks = tracks;
    this._byId = new Map(tracks.map((t) => [t.id, t]));
    this._mixPeaks = mode === 'tracks' ? parsePeaks(desc.mix && desc.mix.peaks) : null;
    this._markers = [];
    const keys = new Set();
    for (const m of Array.isArray(desc.markers) ? desc.markers : []) {
      if (!m || !Number.isFinite(m.atMs) || keys.has(markerKey(m))) continue;
      keys.add(markerKey(m));
      this._markers.push(m);
    }
    this._markers.sort((a, b) => a.atMs - b.atMs);
    this._masterDb = desc.masterGainDb === undefined ? 0 : clampDb(desc.masterGainDb, 'masterGainDb');
    this._recomputeGains();
    this._pos = 0;
    this._holding = null;
    this._waiting = [];
    this._rangesSig = '';
    if (this._playing) {
      this._playing = false;
      this._post({ type: 'pause' });
    }
    if (this._host.node) this._syncEngine();
    else if (!this._host.noAudio) this._host.start().catch(() => {});
    this._setState('stopped');
    const info = {
      mode,
      durationMs,
      segmentMs: segMs,
      segments: this._rec.segments,
      tracks: tracks.length,
      markers: this._markers.length,
    };
    this.emit('loaded', info);
    this._emitPosition();
    this._schedule();
    this._rangesChanged();
    return info;
  }

  // ------------------------------------------------------------------ the window of decoded sound

  /** A segment's decoded size, bytes (16-bit samples). */
  _segBytes(t, k) {
    return segmentLength(k, this._rec.segMs, this._rec.durationMs, this._rate()) * t.channels * 2;
  }

  /**
   * The segments wanted now, the most needed first: the playhead's own, then those ahead
   * in order, then those behind; tracks heard before tracks not heard. Under the memory
   * cap a prefix of that order: what is cut is never fetched and, if held, let go. The
   * heard tracks' segments at the playhead (and just past it, `MUST_MS`) are always
   * wanted, or it could not play.
   */
  _plan() {
    const o = this.options;
    const r = this._rec;
    const last = r.segments - 1;
    const pos = Math.min(this._pos, r.durationMs);
    const kNow = Math.min(last, Math.floor(pos / r.segMs));
    const kMust = Math.min(last, Math.floor(Math.min(r.durationMs, pos + MUST_MS * Math.max(1, this._speed)) / r.segMs));
    const aheadEnd = Math.min(r.durationMs, pos + Math.max(0, o.aheadMs) * Math.max(1, this._speed));
    const kAhead = Math.max(kNow, Math.min(last, Math.ceil(aheadEnd / r.segMs) - 1));
    const kBehind = Math.min(kNow, Math.max(0, Math.floor(Math.max(0, pos - Math.max(0, o.behindMs)) / r.segMs)));
    const rows = [];
    for (let k = kNow; k <= kAhead; k++) rows.push(k);
    for (let k = kNow - 1; k >= kBehind; k--) rows.push(k);
    const heard = this._tracks.filter((t) => t.audible);
    const rest = o.fetchInaudible ? this._tracks.filter((t) => !t.audible) : [];
    const cap = Math.max(0, o.maxDecodedMb) * 1024 * 1024;
    const plan = [];
    let bytes = 0;
    for (const group of [heard, rest]) {
      for (const k of rows) {
        for (const t of group) {
          const b = this._segBytes(t, k);
          const must = k <= kMust && k >= kNow && t.audible;
          if (!must && bytes + b > cap) return plan;
          bytes += b;
          plan.push({ key: t.index * KEY_STRIDE + k, t, k });
        }
      }
    }
    return plan;
  }

  /** Fetches what the window needs, lets go of what it no longer does. */
  _schedule() {
    if (!this._host.node || this._closed || !this._rec) return;
    const plan = this._plan();
    const keys = new Set(plan.map((p) => p.key));
    let dropped = false;
    for (const [key, e] of this._segs) {
      if (keys.has(key)) continue;
      this._forget(e);
      dropped = true;
    }
    for (const p of plan) {
      if (this._fetching >= Math.max(1, this.options.fetchConcurrency)) break;
      if (this._segs.has(p.key)) continue;
      this._fetch(p);
    }
    if (dropped) this._rangesChanged();
  }

  /** A segment let go: its fetch cancelled, or its sound dropped in the player too. */
  _forget(e) {
    if (e.state === 'loading') {
      e.cancelled = true;
      this._fetching--;
      if (e.ctrl) e.ctrl.abort();
    } else if (e.state === 'ready') {
      this._post({ type: 'drop', gen: this._gen, id: e.t.id, k: e.k });
      this._decodedBytes -= e.bytes;
    }
    this._segs.delete(e.key);
  }

  _cancelAll() {
    for (const e of [...this._segs.values()]) this._forget(e);
    this._segs.clear();
    this._decodedBytes = 0;
  }

  async _fetch({ key, t, k }) {
    const gen = this._gen;
    const r = this._rec;
    const ctrl = typeof AbortController === 'function' ? new AbortController() : null;
    const e = { key, t, k, state: 'loading', ctrl, bytes: 0, summary: null, cancelled: false };
    this._segs.set(key, e);
    this._fetching++;
    const fromMs = k * r.segMs;
    const toMs = Math.min(r.durationMs, (k + 1) * r.segMs);
    const gone = () => e.cancelled || gen !== this._gen || this._closed;
    let stage = 'fetch-failed';
    try {
      const got = await this._soundFn(t.id, fromMs, toMs, { signal: ctrl ? ctrl.signal : undefined, index: k });
      if (gone()) return;
      stage = 'decode-failed';
      const rate = this._rate();
      const planes = await this._decodeSegment(got, t.channels, segmentLength(k, r.segMs, r.durationMs, rate), rate);
      if (gone()) return;
      e.summary = planes ? summarizePlanes(planes, rate, this.options.waveformPerS) : null;
      const ints = planes ? planes.map(toInt16) : null;
      e.bytes = ints ? ints.reduce((s, p) => s + p.byteLength, 0) : 0;
      this._decodedBytes += e.bytes;
      e.state = 'ready';
      e.ctrl = null;
      if (ints) {
        this._post(
          { type: 'seg', gen, id: t.id, k, planes: ints },
          ints.map((p) => p.buffer),
        );
      } else {
        this._post({ type: 'seg', gen, id: t.id, k, planes: null });
      }
    } catch (err) {
      if (gone()) return;
      e.state = 'failed';
      e.ctrl = null;
      e.error = errText(err);
      // Silence there, so the playhead never waits for a segment that will not come.
      this._post({ type: 'seg', gen, id: t.id, k, planes: null });
      const what = stage === 'fetch-failed' ? 'fetched' : 'decoded';
      this.emit(
        'error',
        new VoiceError(`track ${String(t.id)} at ${fromMs}–${toMs} ms could not be ${what}: ${errText(err)}`, stage, {
          trackId: t.id,
          fromMs,
          toMs,
          cause: err,
        }),
      );
    } finally {
      if (!e.cancelled) this._fetching--;
      if (gen === this._gen && !this._closed) {
        this._rangesChanged();
        this._schedule();
      }
    }
  }

  /**
   * What `sound` gave, as the track's planes at the context's rate and the segment's
   * exact length; null for silence.
   */
  async _decodeSegment(got, channels, len, rate) {
    if (got === null || got === undefined) return null;
    let planes;
    let from;
    let prerollMs = 0;
    if (typeof got === 'object' && Array.isArray(got.channels)) {
      // Decoded already: Float32 planes at `sampleRate`.
      planes = got.channels.map((p) => (p instanceof Float32Array ? p : Float32Array.from(p)));
      from = Number(got.sampleRate) || rate;
      prerollMs = Number(got.prerollMs) || 0;
    } else {
      let data = got;
      if (typeof got === 'object' && !(got instanceof ArrayBuffer) && !ArrayBuffer.isView(got) && 'data' in got) {
        data = got.data;
        prerollMs = Number(got.prerollMs) || 0;
      }
      const buf = await toArrayBuffer(data);
      const audio = await decode(this._host.ctx, buf);
      planes = [];
      for (let c = 0; c < (audio.numberOfChannels || 1); c++) planes.push(audio.getChannelData(c));
      from = audio.sampleRate || rate;
    }
    if (from !== rate) planes = planes.map((p) => Float32Array.from(new Resampler(from, rate).process(p)));
    return fitPlanes(planes, channels, len, Math.round((Math.max(0, prerollMs) * rate) / 1000));
  }

  /**
   * The ranges decoded now: per track, and `playable`, where every track heard is there
   * (a failed segment counts: it plays as silence), so playing there will not wait.
   */
  loadedRanges() {
    const r = this._rec;
    if (!r) return { playable: [], tracks: [] };
    const ready = new Map(this._tracks.map((t) => [t, new Set()]));
    const done = new Map(this._tracks.map((t) => [t, new Set()]));
    for (const e of this._segs.values()) {
      if (e.state === 'ready') ready.get(e.t).add(e.k);
      if (e.state === 'ready' || e.state === 'failed') done.get(e.t).add(e.k);
    }
    const heard = this._tracks.filter((t) => t.audible);
    let playable;
    if (heard.length === 0) playable = [[0, r.durationMs]];
    else {
      const common = [...done.get(heard[0])].filter((k) => heard.every((t) => done.get(t).has(k)));
      playable = rangesOf(common, r.segMs, r.durationMs);
    }
    return {
      playable,
      tracks: this._tracks.map((t) => ({ id: t.id, ranges: rangesOf(ready.get(t), r.segMs, r.durationMs) })),
    };
  }

  /** A `ranges` event once the current task is done, if anything changed. */
  _rangesChanged() {
    if (this._rangesQueued) return;
    this._rangesQueued = true;
    queueMicrotask(() => {
      this._rangesQueued = false;
      if (this._closed || !this._rec) return;
      const lr = this.loadedRanges();
      const sig = JSON.stringify(lr);
      if (sig === this._rangesSig) return;
      this._rangesSig = sig;
      this.emit('ranges', lr);
    });
  }

  // ------------------------------------------------------------------ the transport

  /**
   * Call from a user's click or key press: starts the sound output (made now if none
   * was given). Rejects with code `audio-locked` when the browser keeps it stopped.
   */
  unlock() {
    if (this._closed) return Promise.reject(new VoiceError('this player was closed', 'closed'));
    return this._host.unlock(this.options.unlockTimeoutMs);
  }

  /** Plays from the playhead (from the start when at the end). Call it from a click the first time. */
  play() {
    if (this._closed) return Promise.reject(new VoiceError('this player was closed', 'closed'));
    if (!this._rec) return Promise.reject(new VoiceError('nothing is loaded', 'not-loaded'));
    const unlocked = this.unlock();
    return (async () => {
      await unlocked;
      if (this._closed || !this._rec) return;
      if (this._pos >= this._rec.durationMs) this._seekTo(0, false);
      this._playing = true;
      this._post({ type: 'play' });
      this._setState('playing');
      this._schedule();
    })();
  }

  pause() {
    if (this._closed) return;
    this._playing = false;
    this._post({ type: 'pause' });
    this._holding = null;
    this._waiting = [];
    this._setState('paused');
  }

  /** Pauses and goes back to the start. */
  stop() {
    if (this._closed) return;
    this._playing = false;
    this._post({ type: 'pause' });
    if (this._rec) this._seekTo(0, false);
    this._setState('stopped');
  }

  _seekTo(ms, preview) {
    this._pos = ms;
    this._holding = null;
    this._waiting = [];
    this._seq++;
    const previewMs = preview && !this._playing ? this.options.scrubPreviewMs : 0;
    this._post({ type: 'seek', seq: this._seq, posMs: ms, previewMs });
    this._emitPosition();
    // The fetches for the old place that the new window doesn't need are cancelled here.
    this._schedule();
  }

  /** Moves the playhead (ms from the recording's start; held to the recording). */
  seek(ms) {
    this._checkOpen();
    if (!Number.isFinite(ms) || !this._rec) return;
    this._seekTo(Math.min(Math.max(0, ms), this._rec.durationMs), true);
  }

  /** 0.5–2.0, the pitch kept (held to the range); every track the same. */
  setSpeed(x) {
    this._checkOpen();
    const s = clampSpeed(x);
    if (s === this._speed) return;
    this._speed = s;
    this._post({ type: 'speed', speed: s });
    this._emitPosition();
    this._schedule();
  }

  // ------------------------------------------------------------------ the mixer

  _mixerChanged(t) {
    this._recomputeGains();
    this._post({ type: 'mixer', gen: this._gen, tracks: this._gainsMsg() });
    const tracks = this.tracks;
    this.emit('track', { track: t ? this._trackState(t) : null, tracks, masterGainDb: this._masterDb });
    this._rangesChanged();
    this._schedule();
  }

  /** A track's gain, dB (−Infinity: silent; at most GAIN_MAX_DB). */
  setTrackGain(id, db) {
    const t = this._track(id);
    t.gainDb = clampDb(db, 'gainDb');
    this._mixerChanged(t);
  }

  setTrackMute(id, on) {
    const t = this._track(id);
    t.mute = !!on;
    this._mixerChanged(t);
  }

  /** While any track is soloed, only soloed tracks are heard. */
  setTrackSolo(id, on) {
    const t = this._track(id);
    t.solo = !!on;
    this._mixerChanged(t);
  }

  /** −1 (left) … 1 (right): a mono track panned at constant power, a stereo one balanced. */
  setTrackPan(id, pan) {
    const t = this._track(id);
    t.pan = clampPan(pan);
    this._mixerChanged(t);
  }

  /** The whole mix's gain, dB. */
  setMasterGain(db) {
    this._checkOpen();
    this._masterDb = clampDb(db, 'masterGainDb');
    this._mixerChanged(null);
  }

  // ------------------------------------------------------------------ waveforms and markers

  /** A track's (or the mix's) waveform peaks, given later than `load` or replaced. */
  setPeaks(trackId, peaks) {
    this._checkOpen();
    if (trackId === 'mix' && this._rec && this._rec.mode === 'tracks') {
      this._mixPeaks = parsePeaks(peaks);
      return;
    }
    this._track(trackId).peaks = parsePeaks(peaks);
  }

  _trackWave(t, fromMs, width, n) {
    const r = this._rec;
    const min = new Array(n).fill(0);
    const max = new Array(n).fill(0);
    const known = new Array(n).fill(true);
    for (let b = 0; b < n; b++) {
      const a = Math.max(0, fromMs + b * width);
      const z = Math.min(r.durationMs, fromMs + (b + 1) * width);
      if (z <= a) continue;
      if (t.peaks) {
        [min[b], max[b]] = summaryRange(t.peaks, a, z);
        continue;
      }
      for (let k = Math.floor(a / r.segMs); k * r.segMs < z; k++) {
        const e = this._segs.get(t.index * KEY_STRIDE + k);
        if (!e || e.state !== 'ready') {
          if (!e || e.state !== 'failed') known[b] = false;
          continue;
        }
        if (!e.summary) continue;
        const s = k * r.segMs;
        const [lo, hi] = summaryRange(e.summary, Math.max(a, s) - s, Math.min(z, s + r.segMs) - s);
        if (lo < min[b]) min[b] = lo;
        if (hi > max[b]) max[b] = hi;
      }
    }
    return { min, max, known };
  }

  /**
   * A waveform for drawing: `points` buckets over [fromMs, toMs), per bucket the lowest
   * and highest sample (−1..1) and whether it is known. From the peaks the application
   * gave; without them, from the decoded segments held now (`known` false elsewhere).
   * `'mix'` in the tracks mode: the mix's peaks if given, else the widest of all tracks.
   */
  waveform(trackId, fromMs, toMs, points) {
    this._checkOpen();
    const n = Math.max(1, Math.floor(points || 1));
    const out = { trackId, fromMs, toMs, points: n, min: new Array(n).fill(0), max: new Array(n).fill(0), known: new Array(n).fill(false) };
    if (!this._rec || !Number.isFinite(fromMs) || !Number.isFinite(toMs) || toMs <= fromMs) return out;
    const width = (toMs - fromMs) / n;
    if (trackId === 'mix' && this._rec.mode === 'tracks') {
      if (this._mixPeaks) return { ...out, ...this._trackWave({ peaks: this._mixPeaks }, fromMs, width, n) };
      out.known.fill(true);
      for (const t of this._tracks) {
        const w = this._trackWave(t, fromMs, width, n);
        for (let b = 0; b < n; b++) {
          if (w.min[b] < out.min[b]) out.min[b] = w.min[b];
          if (w.max[b] > out.max[b]) out.max[b] = w.max[b];
          if (!w.known[b]) out.known[b] = false;
        }
      }
      return out;
    }
    return { ...out, ...this._trackWave(this._track(trackId), fromMs, width, n) };
  }

  /** The markers in [fromMs, toMs) (or spanning into it). */
  markersIn(fromMs, toMs) {
    return this._markers.filter((m) => {
      const end = Number.isFinite(m.endMs) ? m.endMs : m.atMs;
      return m.atMs < toMs && (m.atMs >= fromMs || end > fromMs);
    });
  }

  // ------------------------------------------------------------------ the end

  /** Lets go of everything: fetches cancelled, the player, the decoded sound (and a context it made). */
  close() {
    if (this._closed) return;
    this._cancelAll();
    this._host.close();
    this._closed = true;
    this._playing = false;
    this._tracks = [];
    this._byId = new Map();
    this._markers = [];
    this._setState('stopped', { why: 'closed' });
  }
}
