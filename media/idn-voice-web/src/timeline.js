// A recordings timeline player with no user interface (docs/VOICE-CLIENT.md §10): the
// page draws; this loads, schedules, mixes and reports. The page gives it the data
// through its own functions (its backend asks the recordings API with its key; the
// browser never holds it): `list` for the entries of a time range, `sound` for one
// entry's Ogg Opus file, `markers` for SOS alerts, messages and the like.
//
// - The entries of a window are listed (page by page), sorted by start; each clip's
//   sound is fetched only when the playhead comes near it (`aheadMs`), decoded with the
//   context's decodeAudioData, and let go again when the playhead is far from it
//   (`keepDecodedMs`) or decoded sound passes `maxDecodedMb` (the least recently near
//   goes first). A sound that doesn't come within `fetchTimeoutMs` has failed; a load of
//   another window, or closing, gives up those on their way (src/fetching.js).
// - Playing, mixing and the speed are the audio thread's (src/timeline-engine.js in an
//   AudioWorklet): the page posts each clip's sound there and the clips start on the
//   audio clock, not on a timer. The playhead is reported back about every 20 ms.
// - Two axes (src/timemap.js): `real` (clips at their real times) and `packed` (silence
//   shortened to `packedGapMs`, overlaps kept).

import { VoiceError } from './client.js';
import { Emitter } from './events.js';
import { SoundStore } from './fetching.js';
import { levelGain, measureLevel, parsePeaks, peakOf, summarize, summaryRange } from './level.js';
import { clampSpeed } from './stretch.js';
import { TimeMap } from './timemap.js';
import { WorkletHost, decode, errText, toArrayBuffer } from './worklet-host.js';

/** The most entries the server gives a page, whatever is asked for. */
const PAGE_MOST = 1000;

export const TIMELINE_DEFAULTS = Object.freeze({
  aheadMs: 30_000,
  keepDecodedMs: 120_000,
  fetchConcurrency: 3,
  fetchTimeoutMs: 60_000,
  maxDecodedMb: 64,
  packedGapMs: 250,
  packedSkipsInaudible: true,
  rampMs: 8,
  scrubPreviewMs: 0,
  levelMatch: true,
  levelTargetDb: -20,
  levelMaxGainDb: 12,
  levelCeilingDb: -1,
  levelGateDb: -50,
  levelRelativeGateDb: -15,
  followPollMs: 2000,
  followLookBackMs: 660_000,
  followLookBackEveryMs: 10_000,
  liveEdgeMs: 1500,
  positionEveryMs: 100,
  listenedAfterMs: 1000,
  previousGraceMs: 1000,
  pageLimit: 500,
  maxEntries: 50_000,
  waveformPerS: 100,
  reportEveryMs: 20,
  stretchFrameMs: 20,
  stretchSearchMs: 7,
  unlockTimeoutMs: 3000,
  mode: 'real',
  speed: 1,
});

/** Entries and markers already seen are asked for again this far back at every poll while following (late ones). */
const OVERLAP_MS = 60_000;

/** An AudioBuffer as one plane (its channels averaged), a copy the page may give away. */
function mono(audio) {
  const n = audio.length;
  const k = audio.numberOfChannels || 1;
  if (k === 1) return Float32Array.from(audio.getChannelData(0));
  const out = new Float32Array(n);
  for (let c = 0; c < k; c++) {
    const d = audio.getChannelData(c);
    for (let i = 0; i < n; i++) out[i] += d[i] / k;
  }
  return out;
}

function entryTimes(e) {
  if (!e || e.id === undefined || e.id === null || !Number.isFinite(e.start_ms)) return null;
  let end = Number.isFinite(e.end_ms) ? e.end_ms : e.start_ms + (Number.isFinite(e.duration_ms) ? e.duration_ms : 0);
  if (end < e.start_ms) end = e.start_ms;
  return [e.start_ms, end];
}

function names(list) {
  const s = new Set();
  for (const v of list || []) if (v !== undefined && v !== null) s.add(String(v));
  return s;
}

/** `{since_ms, until_ms, limit, before_id}` as a URL's query, what isn't a number left out. */
function apiQuery({ sinceMs, untilMs, limit, beforeId } = {}) {
  const p = new URLSearchParams();
  // (The API takes whole numbers: the range is never made smaller.)
  if (Number.isFinite(sinceMs)) p.set('since_ms', String(Math.floor(sinceMs)));
  if (Number.isFinite(untilMs)) p.set('until_ms', String(Math.ceil(untilMs)));
  if (Number.isFinite(limit)) p.set('limit', String(Math.floor(limit)));
  if (Number.isFinite(beforeId)) p.set('before_id', String(beforeId));
  return p;
}

/**
 * What `list` was asked (`{sinceMs, untilMs, limit, beforeId}`) as the query of
 * `GET BASE/api/recordings` (`since_ms`, `until_ms`, `limit`, `before_id`).
 */
export function recordingsQuery(q) {
  return apiQuery(q);
}

/**
 * What `markers` was asked (`{sinceMs, untilMs}`, and a `limit` of the page's) as the
 * query of `GET BASE/api/markers` (`since_ms`, `until_ms`, `limit`).
 */
export function markersQuery(q) {
  return apiQuery({ ...q, beforeId: undefined });
}

/**
 * A marker with its times as `atMs` and `endMs`, given so or as the API writes them
 * (`at_ms`, `end_ms`); null for one with no usable time.
 */
function markerOf(m) {
  if (!m || typeof m !== 'object') return null;
  if (Number.isFinite(m.atMs) && (Number.isFinite(m.endMs) || !Number.isFinite(m.end_ms))) return m;
  const atMs = Number.isFinite(m.atMs) ? m.atMs : m.at_ms;
  if (!Number.isFinite(atMs)) return null;
  const out = { ...m, atMs };
  if (!Number.isFinite(m.endMs) && Number.isFinite(m.end_ms)) out.endMs = m.end_ms;
  return out;
}

function markerKey(m) {
  return m.id !== undefined && m.id !== null ? `id:${m.id}` : `${m.kind}:${m.atMs}`;
}

export class RecordingTimeline extends Emitter {
  /**
   * @param {import('../index').RecordingTimelineOptions} opts
   */
  constructor(opts) {
    super();
    if (!opts || typeof opts.list !== 'function' || typeof opts.sound !== 'function') {
      throw new TypeError('RecordingTimeline needs { list, sound }');
    }
    this._listFn = opts.list;
    this._soundFn = opts.sound;
    this._markersFn = typeof opts.markers === 'function' ? opts.markers : null;
    this._onListened = typeof opts.onListened === 'function' ? opts.onListened : null;
    this.options = { ...TIMELINE_DEFAULTS, ...(opts.options || {}) };
    if (this.options.mode !== 'real' && this.options.mode !== 'packed') throw new RangeError('mode is real or packed');
    this._host = new WorkletHost({
      audioContext: opts.audioContext,
      contextOptions: opts.contextOptions,
      destination: opts.destination,
      workletUrl: opts.workletUrl ?? new URL('./timeline-worklet.js', import.meta.url).href,
      processor: 'idn-voice-timeline',
      outputChannels: 1,
      processorOptions: () => ({ settings: this._engineSettings() }),
      onMessage: (m) => this._fromEngine(m),
      onReady: () => {
        this._syncEngine();
        this._schedule();
      },
      onError: (e) => this.emit('error', e),
    });
    this._now = opts.now ?? (() => Date.now());

    this._state = 'stopped';
    this._playing = false;
    this._mode = this.options.mode;
    this._speed = clampSpeed(this.options.speed);
    this._levelMatch = !!this.options.levelMatch;
    this._muted = { channels: new Set(), people: new Set() };
    this._solo = { channels: new Set(), people: new Set() };
    this._window = null;
    this._filter = null;
    /** Clips in start order. */
    this._clips = [];
    this._byId = new Map();
    this._maxDurMs = 0;
    this._markers = [];
    this._markerKeys = new Set();
    this._maps = { real: TimeMap.build({ sinceMs: 0, untilMs: 0 }), packed: TimeMap.build({ sinceMs: 0, untilMs: 0 }) };
    this._realPos = 0;
    this._holding = null;
    this._seq = 0;
    this._gen = 0;
    this._loadSeq = 0;
    this._active = new Set();
    /** The clips' sounds: on their way, and held decoded. */
    this._sounds = new SoundStore({
      limitMs: () => this.options.fetchTimeoutMs,
      dropped: (c) => this._post({ type: 'drop', gen: this._gen, id: c.id }),
    });
    /** The newest end among the clips heard (null: none); undefined: to be worked out again. */
    this._newest = null;
    this._tick = 0;
    this._follow = false;
    this._followTimer = null;
    this._polling = false;
    this._live = false;
    this._newestStartSeen = 0;
    this._lookedBackAt = null;
    this._markersUntil = 0;
    this._markerTold = false;
    this._lastPosClock = -Infinity;
    this._lastSchedClock = -Infinity;
    this._closed = false;
  }

  // ------------------------------------------------------------------ state to read

  /** `playing`, `paused`, `stopped` or `buffering`. */
  get state() {
    return this._state;
  }

  get mode() {
    return this._mode;
  }

  get speed() {
    return this._speed;
  }

  /** The playhead's real time (Unix ms). */
  get positionMs() {
    return this._realPos;
  }

  /** The window's playback length in the current mode, ms. */
  get durationMs() {
    return this._maps[this._mode].durationMs;
  }

  /** The window's playback length in a mode, ms. */
  durationOf(mode) {
    return (this._maps[mode] || this._maps.real).durationMs;
  }

  /** The window loaded: `{sinceMs, untilMs}` (the end moves while following), or null. */
  get window() {
    return this._window ? { ...this._window } : null;
  }

  /** The entries of the window, each with its `state`: idle, loading, ready or failed. */
  get clips() {
    return this._clips.map((c) => ({
      ...c.entry,
      state: c.state,
      ...(c.level ? { levelDb: c.level.rmsDb, levelFrom: c.level.from, gainDb: 20 * Math.log10(c.gain) } : {}),
      ...(c.error ? { error: c.error } : {}),
    }));
  }

  /** The entries sounding now. */
  get active() {
    return [...this._active].map((c) => c.entry);
  }

  /** The markers of the window, by time. */
  get markers() {
    return this._markers.slice();
  }

  get live() {
    return this._live;
  }

  get following() {
    return this._follow;
  }

  /** The AudioContext played through (the page's, or one made here), or null before there is one. */
  get audioContext() {
    return this._host.ctx;
  }

  get _node() {
    return this._host.node;
  }

  /** A real time's playback position in the current mode (ms from the window's start). */
  toPlayback(ms) {
    return this._maps[this._mode].toPlayback(ms);
  }

  /** A playback position's real time in the current mode. */
  toReal(pos) {
    return this._maps[this._mode].toReal(pos);
  }

  // ------------------------------------------------------------------ helpers

  _checkOpen() {
    if (this._closed) throw new VoiceError('this timeline was closed', 'closed');
  }

  _setState(s, detail = {}) {
    if (this._state === s) return;
    this._state = s;
    this.emit('state', s, detail);
  }

  _post(m, transfer) {
    this._host.post(m, transfer);
  }

  _matches(sets, e) {
    if (sets.channels.size && e.channel !== undefined && e.channel !== null && sets.channels.has(String(e.channel))) return true;
    if (sets.channels.size && e.channel_name !== undefined && e.channel_name !== null && sets.channels.has(String(e.channel_name))) return true;
    if (sets.people.size && e.from_id !== undefined && e.from_id !== null && sets.people.has(String(e.from_id))) return true;
    if (sets.people.size && e.from !== undefined && e.from !== null && sets.people.has(String(e.from))) return true;
    return false;
  }

  /** Whether a clip is heard (mute and solo). */
  _audible(c) {
    const soloing = this._solo.channels.size > 0 || this._solo.people.size > 0;
    if (soloing && !this._matches(this._solo, c.entry)) return false;
    return !this._matches(this._muted, c.entry);
  }

  _heardOk(c) {
    return c.state !== 'failed' && this._audible(c);
  }

  /** The first clip index whose start is past `ms`. */
  _after(ms) {
    let lo = 0;
    let hi = this._clips.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this._clips[mid].startMs <= ms) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  /** Clips overlapping [a, b) of real time. */
  _overlapping(a, b) {
    const out = [];
    for (let i = this._after(b - 1e-9) - 1; i >= 0; i--) {
      const c = this._clips[i];
      if (c.startMs < a - this._maxDurMs) break;
      if (c.endMs > a || (c.endMs === c.startMs && c.startMs >= a)) out.push(c);
    }
    return out.reverse();
  }

  _newClip(e) {
    const t = entryTimes(e);
    if (!t) return null;
    return {
      entry: e,
      id: e.id,
      startMs: t[0],
      endMs: t[1],
      state: 'idle',
      error: null,
      bytes: 0,
      summary: null,
      serverPeaks: undefined,
      level: null,
      gain: 1,
      lastUsed: 0,
      listened: false,
      reload: false,
      inPacked: true,
    };
  }

  _sortClips() {
    this._clips.sort((a, b) => a.startMs - b.startMs || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
    this._maxDurMs = 0;
    for (const c of this._clips) this._maxDurMs = Math.max(this._maxDurMs, c.endMs - c.startMs);
  }

  _rebuildMaps() {
    const w = this._window;
    if (!w) return;
    const skip = this.options.packedSkipsInaudible;
    const intervals = [];
    // A clip that began before the window's end plays to its own end.
    let end = w.untilMs;
    for (const c of this._clips) {
      c.inPacked = !skip || this._audible(c);
      if (c.inPacked) intervals.push([c.startMs, c.endMs]);
      if (c.endMs > end) end = c.endMs;
    }
    this._maps = {
      real: TimeMap.build({ sinceMs: w.sinceMs, untilMs: end }),
      packed: TimeMap.build({ intervals, sinceMs: w.sinceMs, untilMs: w.untilMs, gapMs: this.options.packedGapMs }),
    };
  }

  _postTable() {
    this._post({
      type: 'table',
      gen: this._gen,
      clips: this._clips.map((c) => ({
        id: c.id,
        startMs: c.startMs,
        endMs: c.endMs,
        audible: this._audible(c),
        failed: c.state === 'failed',
      })),
      real: this._maps.real.knots(),
      packed: this._maps.packed.knots(),
    });
  }

  _engineSettings() {
    const o = this.options;
    return {
      rampMs: o.rampMs,
      reportEveryMs: o.reportEveryMs,
      listenedAfterMs: o.listenedAfterMs,
      gapMs: o.packedGapMs,
      stretchFrameMs: o.stretchFrameMs,
      stretchSearchMs: o.stretchSearchMs,
    };
  }

  _levelOpts() {
    const o = this.options;
    return {
      targetDb: o.levelTargetDb,
      maxGainDb: o.levelMaxGainDb,
      ceilingDb: o.levelCeilingDb,
      gateDb: o.levelGateDb,
      relativeGateDb: o.levelRelativeGateDb,
    };
  }

  /**
   * A clip's level for matching: the server's integrated loudness (`loudness_db`, LUFS)
   * when the entry has it, as it measures the whole recording the way people hear it;
   * else the library's own gated RMS of the decoded sound. The peak is always the decoded
   * sound's, so the ceiling holds either way.
   */
  _levelOf(entry, pcm, rate) {
    const lufs = entry ? entry.loudness_db : null;
    if (typeof lufs === 'number' && Number.isFinite(lufs)) return { rmsDb: lufs, peak: peakOf(pcm), from: 'server' };
    return { ...measureLevel(pcm, rate, this._levelOpts()), from: 'measured' };
  }

  _info(reason, extra = {}) {
    const w = this._window || { sinceMs: 0, untilMs: 0 };
    return {
      reason,
      sinceMs: w.sinceMs,
      untilMs: w.untilMs,
      count: this._clips.length,
      markers: this._markers.length,
      durationMs: { real: this._maps.real.durationMs, packed: this._maps.packed.durationMs },
      ...extra,
    };
  }

  // ------------------------------------------------------------------ the sound

  /** Everything the player must know, sent again (a new player). */
  _syncEngine() {
    this._post({ type: 'reset', gen: this._gen, seq: this._seq });
    this._post({ type: 'levelMatch', on: this._levelMatch });
    this._post({ type: 'follow', on: this._follow });
    this._post({ type: 'live', on: this._live });
    this._post({ type: 'mode', mode: this._mode, seq: this._seq });
    this._post({ type: 'speed', speed: this._speed });
    if (this._window) {
      this._postTable();
      this._post({ type: 'seek', seq: this._seq, posMs: this.toPlayback(this._realPos) });
    }
    if (this._playing) this._post({ type: 'play' });
  }

  _fromEngine(m) {
    if (!m || this._closed) return;
    switch (m.type) {
      case 'pos':
        if (m.gen === this._gen && m.seq === this._seq) this._onPos(m);
        break;
      case 'listened': {
        if (m.gen !== this._gen) break;
        const c = this._byId.get(m.id);
        if (c && !c.listened) {
          c.listened = true;
          this._callListened(c, m.ms);
        }
        break;
      }
      case 'end':
        if (m.gen === this._gen && m.seq === this._seq && this._playing) {
          this._playing = false;
          this._updateActive();
          this._setState('paused', { why: 'end' });
        }
        break;
      default:
        break;
    }
  }

  _callListened(c, ms) {
    if (!this._onListened) return;
    try {
      const r = this._onListened(c.entry, { ms });
      if (r && typeof r.then === 'function') {
        r.then(null, (e) =>
          this.emit('error', new VoiceError(`a listened report failed: ${errText(e)}`, 'listened-failed', { entry: c.entry, cause: e })),
        );
      }
    } catch (e) {
      this.emit('error', new VoiceError(`a listened report failed: ${errText(e)}`, 'listened-failed', { entry: c.entry, cause: e }));
    }
  }

  _onPos(m) {
    const prev = this._realPos;
    this._realPos = m.realMs;
    this._holding = m.holding || null;
    if (this._playing) this._setState(this._holding === 'buffer' ? 'buffering' : 'playing');
    if (this._playing && m.realMs > prev) this._crossMarkers(prev, m.realMs);
    this._updateActive();
    this._checkLive();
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
    this.emit('position', {
      realMs: this._realPos,
      playbackMs: this.toPlayback(this._realPos),
      speed: this._speed,
      mode: this._mode,
      live: this._live,
    });
  }

  _updateActive() {
    const now = new Set();
    if (this._playing && this._holding !== 'buffer') {
      const r = this._realPos;
      for (let i = this._after(r) - 1; i >= 0; i--) {
        const c = this._clips[i];
        if (c.startMs < r - this._maxDurMs) break;
        if (c.endMs > r && c.state !== 'failed' && this._audible(c)) now.add(c);
      }
    }
    const ended = [...this._active].filter((c) => !now.has(c));
    const started = [...now].filter((c) => !this._active.has(c)).sort((a, b) => a.startMs - b.startMs);
    this._active = now;
    for (const c of ended) this.emit('clip', { entry: c.entry, on: false, active: this.active });
    for (const c of started) this.emit('clip', { entry: c.entry, on: true, active: this.active });
  }

  _crossMarkers(a, b) {
    for (const mk of this._markers) {
      if (mk.atMs > b) break;
      if (mk.atMs > a) this.emit('marker', mk);
    }
  }

  // ------------------------------------------------------------------ loading

  async _listAll(sinceMs, untilMs) {
    // (A page asked for longer than the server gives came back "short" and was taken for the
    // last: older recordings were missing.)
    const limit = Math.min(PAGE_MOST, Math.max(1, Math.floor(this.options.pageLimit)));
    const all = new Map();
    let before;
    for (;;) {
      const q = { sinceMs, untilMs, limit };
      if (before !== undefined) q.beforeId = before;
      const page = await this._listFn(q);
      if (!Array.isArray(page)) throw new TypeError('list() gave no array');
      let minId;
      for (const e of page) {
        if (!e || e.id === undefined || e.id === null) continue;
        all.set(e.id, e);
        if (minId === undefined || e.id < minId) minId = e.id;
      }
      if (page.length < limit || all.size >= this.options.maxEntries || minId === undefined) break;
      if (before !== undefined && minId >= before) break;
      before = minId;
    }
    return [...all.values()];
  }

  async _listMarkers(sinceMs, untilMs) {
    if (!this._markersFn) return [];
    const got = await this._markersFn({ sinceMs, untilMs });
    if (!Array.isArray(got)) throw new TypeError('markers() gave no array');
    const out = [];
    let ignored = 0;
    let first;
    for (const m of got) {
      const mk = markerOf(m);
      if (mk) out.push(mk);
      else if (ignored++ === 0) first = m;
    }
    // (Once a load: a poll every few seconds would say it again and again.)
    if (ignored && !this._markerTold) {
      this._markerTold = true;
      const what = `${ignored} marker${ignored === 1 ? '' : 's'} without a time left out: atMs (or at_ms) must be a number`;
      this.emit('error', new VoiceError(what, 'marker-ignored', { marker: first, count: ignored }));
    }
    return out;
  }

  _addMarkers(list) {
    let n = 0;
    for (const m of list) {
      const k = markerKey(m);
      if (this._markerKeys.has(k)) continue;
      this._markerKeys.add(k);
      this._markers.push(m);
      n++;
    }
    if (n) this._markers.sort((a, b) => a.atMs - b.atMs);
    return n;
  }

  /**
   * Builds the timeline of a time range: its entries (every page) and markers. Keeps
   * playing or paused as it was; the playhead goes to the range's start.
   * @param {{sinceMs: number, untilMs: number, filter?: (entry: object) => boolean}} range
   */
  async load({ sinceMs, untilMs, filter } = {}) {
    this._checkOpen();
    if (!Number.isFinite(sinceMs) || !Number.isFinite(untilMs) || untilMs <= sinceMs) {
      throw new RangeError('load needs sinceMs before untilMs');
    }
    const seq = ++this._loadSeq;
    this._markerTold = false;
    let entries;
    try {
      entries = await this._listAll(sinceMs, untilMs);
    } catch (e) {
      const err = new VoiceError(`the recordings could not be listed: ${errText(e)}`, 'list-failed', { cause: e });
      this.emit('error', err);
      throw err;
    }
    let markers = [];
    try {
      markers = await this._listMarkers(sinceMs, untilMs);
    } catch (e) {
      this.emit('error', new VoiceError(`the markers could not be listed: ${errText(e)}`, 'markers-failed', { cause: e }));
    }
    if (this._closed) throw new VoiceError('this timeline was closed', 'closed');
    if (seq !== this._loadSeq) throw new VoiceError('a newer load replaced this one', 'replaced');

    this._gen++;
    this._seq++;
    this._window = { sinceMs, untilMs };
    this._filter = typeof filter === 'function' ? filter : null;
    this._clips = [];
    this._byId = new Map();
    this._newest = undefined;
    this._newestStartSeen = sinceMs;
    for (const e of entries) this._take(e);
    this._sortClips();
    this._markers = [];
    this._markerKeys = new Set();
    this._addMarkers(markers);
    this._markersUntil = untilMs;
    this._realPos = sinceMs;
    this._holding = null;
    this._rebuildMaps();
    // (The old window's sounds still on their way are given up, their places free.)
    this._sounds.clear();
    this._updateActive();
    if (this._node) {
      this._post({ type: 'reset', gen: this._gen, seq: this._seq });
      this._postTable();
      this._post({ type: 'seek', seq: this._seq, posMs: 0 });
    } else if (!this._host.noAudio) {
      this._host.start().catch(() => {});
    }
    if (this._follow) this._checkLive();
    const info = this._info('load');
    this.emit('loaded', info);
    this._emitPosition();
    this._schedule();
    return info;
  }

  /** An entry listed: added (if the filter takes it) or, already there, brought up to date. Returns the new clip. */
  _take(e) {
    const t = entryTimes(e);
    if (!t) return null;
    if (t[0] > this._newestStartSeen) this._newestStartSeen = t[0];
    const had = this._byId.get(e.id);
    if (had) {
      // (Its `bytes` alone say nothing where `frames` is given: they change as its sound
      // moves to the site's bucket, the same sound.)
      const resized = e.frames === undefined && had.entry.bytes !== e.bytes;
      const grew = had.endMs !== t[1] || had.entry.frames !== e.frames || resized;
      const old = had.entry;
      had.entry = e;
      had.startMs = t[0];
      had.endMs = t[1];
      this._newest = undefined;
      had.serverPeaks = undefined;
      if (grew) {
        if (had.state === 'ready') this._sounds.evict(had);
        else if (had.state === 'loading') had.reload = true;
        had.summary = null;
      } else if (had.state === 'ready' && had.level && (e.loudness_db ?? null) !== (old.loudness_db ?? null)) {
        // The server's loudness came (or changed) after the sound: the gain follows it.
        const lufs = e.loudness_db;
        if (typeof lufs === 'number' && Number.isFinite(lufs)) had.level = { rmsDb: lufs, peak: had.level.peak, from: 'server' };
        had.gain = levelGain(had.level, this._levelOpts());
        this._post({ type: 'gain', gen: this._gen, id: had.id, level: had.gain });
      }
      return null;
    }
    if (this._filter) {
      let keep = false;
      try {
        keep = !!this._filter(e);
      } catch (err) {
        this.emit('error', new VoiceError(`the filter failed: ${errText(err)}`, 'filter-failed', { entry: e, cause: err }));
      }
      if (!keep) return null;
    }
    const c = this._newClip(e);
    this._clips.push(c);
    this._byId.set(c.id, c);
    this._newest = undefined;
    return c;
  }

  // ------------------------------------------------------------------ fetching and memory

  _estimateBytes(c) {
    const rate = (this._host.ctx && this._host.ctx.sampleRate) || 48000;
    return Math.ceil(((c.endMs - c.startMs) * rate) / 1000) * 4;
  }

  /** Fetches what the playhead will need, lets go of what it is far from. */
  _schedule() {
    if (!this._node || this._closed || !this._window) return;
    const o = this.options;
    const map = this._maps[this._mode];
    const r = this._realPos;
    const pos = map.toPlayback(r);
    const aheadReal = map.toReal(pos + o.aheadMs * Math.max(1, this._speed));
    const tick = ++this._tick;
    const wanted = [];
    for (let i = this._after(r - this._maxDurMs - 1); i < this._clips.length; i++) {
      const c = this._clips[i];
      if (c.startMs > aheadReal) break;
      if (c.endMs <= r && !(c.startMs === c.endMs && c.startMs === r)) continue;
      if (!this._heardOk(c)) continue;
      c.lastUsed = tick;
      wanted.push(c);
    }
    // Far from the playhead: let go. (Only the decoded ones are looked at: a window may
    // have thousands of clips, and this runs ten times a second.)
    for (const c of this._sounds.ready) {
      if (this._active.has(c)) continue;
      const ps = map.toPlayback(c.startMs);
      const pe = map.toPlayback(c.endMs);
      const dist = ps > pos ? ps - pos : pe < pos ? pos - pe : 0;
      if (dist > o.keepDecodedMs) this._sounds.evict(c);
    }
    const cap = o.maxDecodedMb * 1024 * 1024;
    const protect = new Set(wanted);
    for (const c of wanted) {
      if (this._sounds.fetching >= o.fetchConcurrency) break;
      if (c.state !== 'idle') continue;
      const need = this._estimateBytes(c);
      if (this._sounds.bytes + need > cap) this._evictFor(need, protect, cap);
      // Over the cap even so: only the clip nearest the playhead may still come.
      if (this._sounds.bytes + need > cap && (this._sounds.fetching > 0 || c !== wanted.find((x) => x.state !== 'ready'))) break;
      this._fetch(c);
    }
  }

  /** The least recently near clips let go until `need` more bytes fit. */
  _evictFor(need, protect, cap) {
    const xs = [...this._sounds.ready]
      .filter((c) => !protect.has(c) && !this._active.has(c))
      .sort((a, b) => a.lastUsed - b.lastUsed || a.startMs - b.startMs);
    for (const c of xs) {
      if (this._sounds.bytes + need <= cap) break;
      this._sounds.evict(c);
    }
  }

  _fetch(c) {
    const gen = this._gen;
    this._sounds.fetch(c, {
      get: async (signal) => toArrayBuffer(await this._soundFn(c.entry, { signal })),
      decode: (data) => decode(this._host.ctx, data),
      take: (audio) => {
        if (c.reload) {
          c.reload = false;
          return null;
        }
        const pcm = mono(audio);
        const rate = audio.sampleRate || this._host.ctx.sampleRate;
        c.summary = summarize(pcm, rate, this.options.waveformPerS);
        c.level = this._levelOf(c.entry, pcm, rate);
        c.gain = levelGain(c.level, this._levelOpts());
        return {
          bytes: pcm.byteLength,
          post: () => this._post({ type: 'pcm', gen, id: c.id, pcm, level: c.gain }, [pcm.buffer]),
        };
      },
      failed: (e, stage) => {
        this._newest = undefined;
        // It keeps its place on both axes; the player plays silence there.
        this._post({ type: 'failed', gen, id: c.id });
        const what = stage === 'fetch-failed' ? 'fetched' : 'decoded';
        this.emit('error', new VoiceError(`recording ${c.id} could not be ${what}: ${errText(e)}`, stage, { entry: c.entry, cause: e }));
        this._updateActive();
      },
      after: () => this._schedule(),
    });
  }

  // ------------------------------------------------------------------ the transport

  /**
   * Call from a user's click or key press: starts the sound output (made now if none
   * was given). Rejects with code `audio-locked` when the browser keeps it stopped.
   */
  unlock() {
    if (this._closed) return Promise.reject(new VoiceError('this timeline was closed', 'closed'));
    return this._host.unlock(this.options.unlockTimeoutMs);
  }

  /** Plays from the playhead (from the start when it is at the window's end). Call it from a click the first time. */
  play() {
    if (this._closed) return Promise.reject(new VoiceError('this timeline was closed', 'closed'));
    const unlocked = this.unlock();
    return (async () => {
      await unlocked;
      if (this._closed) return;
      const w = this._window;
      if (w && !this._follow && this._realPos >= this._maps.real.untilMs) this._seekReal(w.sinceMs);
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
    this._updateActive();
    this._setState('paused');
  }

  /** Pauses and goes back to the window's start. */
  stop() {
    if (this._closed) return;
    this._playing = false;
    this._post({ type: 'pause' });
    if (this._window) this._seekReal(this._window.sinceMs);
    this._updateActive();
    if (this._follow) this._setLive(false);
    this._setState('stopped');
  }

  _seekReal(t, preview = false) {
    this._realPos = t;
    this._holding = null;
    this._seq++;
    const previewMs = preview && !this._playing ? this.options.scrubPreviewMs : 0;
    this._post({ type: 'seek', seq: this._seq, posMs: this.toPlayback(t), previewMs });
    this._updateActive();
    this._emitPosition();
    this._schedule();
  }

  /** Moves the playhead to a real time (scrubbing: anywhere, inside a clip too). */
  seek(realMs) {
    this._checkOpen();
    if (!Number.isFinite(realMs) || !this._window) return;
    const w = this._window;
    const t = Math.min(Math.max(realMs, w.sinceMs), Math.max(w.untilMs, this._maps.real.untilMs));
    this._seekReal(t, true);
    if (this._follow) this._checkLive();
  }

  /** To the next heard clip's start; the entry, or null at the last. */
  next() {
    this._checkOpen();
    for (let i = this._after(this._realPos + 1); i < this._clips.length; i++) {
      const c = this._clips[i];
      if (this._heardOk(c)) {
        this.seek(c.startMs);
        return c.entry;
      }
    }
    return null;
  }

  /**
   * To the previous heard clip's start: the one playing when it began more than
   * `previousGraceMs` ago, else the one before. The entry, or null before the first.
   */
  previous() {
    this._checkOpen();
    const limit = this._realPos - this.options.previousGraceMs;
    for (let i = this._after(limit) - 1; i >= 0; i--) {
      const c = this._clips[i];
      if (c.startMs < limit && this._heardOk(c)) {
        this.seek(c.startMs);
        return c.entry;
      }
    }
    return null;
  }

  /** `real` (clips at their real times) or `packed` (silence shortened); the playhead keeps its real time. */
  setMode(mode) {
    this._checkOpen();
    if (mode !== 'real' && mode !== 'packed') throw new RangeError('mode is real or packed');
    if (mode === this._mode) return;
    this._mode = mode;
    this._seq++;
    this._post({ type: 'mode', mode, seq: this._seq });
    this._emitPosition();
    this._schedule();
  }

  /** 0.5–2.0, the pitch kept (clamped to the range). */
  setSpeed(x) {
    this._checkOpen();
    const s = clampSpeed(x);
    if (s === this._speed) return;
    this._speed = s;
    this._post({ type: 'speed', speed: s });
    this._emitPosition();
    this._schedule();
  }

  /** Channels (id or name) and people (`from_id` or `from`) silenced; replaces the last call's. */
  setMuted({ channels = [], people = [] } = {}) {
    this._checkOpen();
    this._muted = { channels: names(channels), people: names(people) };
    this._audibilityChanged();
  }

  /** Only these channels and people heard (none given: everyone); replaces the last call's. */
  setSolo({ channels = [], people = [] } = {}) {
    this._checkOpen();
    this._solo = { channels: names(channels), people: names(people) };
    this._audibilityChanged();
  }

  _audibilityChanged() {
    this._newest = undefined;
    if (!this._window) return;
    this._rebuildMaps();
    this._postTable();
    this._updateActive();
    if (this.options.packedSkipsInaudible) this.emit('loaded', this._info('audible'));
    this._emitPosition();
    this._schedule();
  }

  /** Each clip brought toward a common loudness (on by default). */
  setLevelMatch(on) {
    this._checkOpen();
    this._levelMatch = !!on;
    this._post({ type: 'levelMatch', on: this._levelMatch });
  }

  get levelMatch() {
    return this._levelMatch;
  }

  // ------------------------------------------------------------------ following the live end

  /**
   * The newest end among the clips heard, or null. Kept: every report of the playhead asks
   * for it, and it only changes with the clips, what is muted, or a sound that failed.
   */
  _newestEnd() {
    if (this._newest === undefined) {
      let e = null;
      for (const c of this._clips) if (this._heardOk(c) && (e === null || c.endMs > e)) e = c.endMs;
      this._newest = e;
    }
    return this._newest;
  }

  _setLive(v) {
    if (v === this._live) return;
    this._live = v;
    this._post({ type: 'live', on: v });
    this.emit('live', { live: v });
  }

  _checkLive() {
    if (!this._follow) return;
    const ne = this._newestEnd();
    this._setLive(this._holding === 'live' || ne === null || this._realPos >= ne - this.options.liveEdgeMs);
  }

  /** Keeps the window's end at now: new entries are added as they come. */
  follow(on = true) {
    this._checkOpen();
    const v = !!on;
    if (v === this._follow) return;
    this._follow = v;
    this._post({ type: 'follow', on: v });
    if (v) {
      if (!this._window) {
        const now = this._now();
        this._window = { sinceMs: now, untilMs: now };
        this._newestStartSeen = now;
        this._markersUntil = now;
        this._rebuildMaps();
        this._postTable();
      }
      this._lookedBackAt = null;
      this._followTimer = setInterval(() => this._poll(), this.options.followPollMs);
      this._checkLive();
      this._poll();
    } else {
      clearInterval(this._followTimer);
      this._followTimer = null;
      this._setLive(false);
    }
  }

  /** To the newest sound's end, following; the next clip that comes plays at once. */
  goLive() {
    this._checkOpen();
    if (!this._follow) this.follow(true);
    const w = this._window;
    const ne = this._newestEnd();
    this._seekReal(ne === null ? w.untilMs : Math.max(ne, w.sinceMs));
    this._setLive(true);
  }

  /**
   * From when on a poll at `now` asks for entries. A talk is listed once it has ended, by
   * its start: one that began before others already seen comes late, and is only found by
   * looking back past them. A short way at every poll; every `followLookBackEveryMs` as far
   * as the longest talk reaches (`followLookBackMs`). Never before the window.
   */
  _pollFrom(now) {
    const o = this.options;
    let from = this._newestStartSeen - OVERLAP_MS;
    const since = this._lookedBackAt === null ? Infinity : Math.abs(now - this._lookedBackAt);
    if (since >= o.followLookBackEveryMs) {
      this._lookedBackAt = now;
      from = Math.min(from, this._newestStartSeen, now) - o.followLookBackMs;
    }
    return Math.max(this._window.sinceMs, from);
  }

  async _poll() {
    if (this._polling || !this._follow || this._closed || !this._window) return;
    this._polling = true;
    const gen = this._gen;
    try {
      const now = this._now();
      let entries;
      try {
        entries = await this._listAll(this._pollFrom(now), now + 1);
      } catch (e) {
        this._lookedBackAt = null; // (Looked back again at the next poll.)
        this.emit('error', new VoiceError(`the recordings could not be listed: ${errText(e)}`, 'list-failed', { cause: e }));
        return;
      }
      let markers = [];
      try {
        markers = await this._listMarkers(this._markersUntil - OVERLAP_MS, now + 1);
      } catch (e) {
        this.emit('error', new VoiceError(`the markers could not be listed: ${errText(e)}`, 'markers-failed', { cause: e }));
      }
      if (gen !== this._gen || !this._follow || this._closed) return;
      const added = [];
      for (const e of entries) {
        const c = this._take(e);
        if (c) added.push(c);
      }
      this._sortClips();
      const newMarkers = this._addMarkers(markers);
      this._markersUntil = Math.max(this._markersUntil, now);
      const w = this._window;
      w.untilMs = added.reduce((m, c) => Math.max(m, c.endMs), Math.max(w.untilMs, now));
      this._rebuildMaps();
      this._postTable();
      // At the live end, a clip that came late but began before the playhead: from its start.
      if (this._live) {
        const first = added.filter((c) => this._heardOk(c)).reduce((m, c) => Math.min(m, c.startMs), Infinity);
        if (first < this._realPos) this._seekReal(first);
      }
      this._checkLive();
      this.emit('loaded', this._info('follow', { added: added.length, addedMarkers: newMarkers }));
      this._schedule();
    } finally {
      this._polling = false;
    }
  }

  // ------------------------------------------------------------------ markers and waveforms

  /** The markers in [sinceMs, untilMs) (or spanning into it). */
  markersIn({ sinceMs, untilMs } = {}) {
    return this._markers.filter((m) => {
      const end = Number.isFinite(m.endMs) ? m.endMs : m.atMs;
      return m.atMs < untilMs && (m.atMs >= sinceMs || end > sinceMs);
    });
  }

  _summaryOf(c) {
    if (c.serverPeaks === undefined) c.serverPeaks = parsePeaks(c.entry.peaks);
    return c.serverPeaks || c.summary || null;
  }

  /**
   * The waveform of a time range for drawing: per bucket the lowest and highest sample
   * (−1..1) of the clips there (overlapping clips: the widest), and whether it is known
   * (false where a clip has neither the server's peaks nor decoded sound yet).
   * @param {{sinceMs: number, untilMs: number, buckets: number, axis?: 'real' | 'packed'}} q
   */
  waveform({ sinceMs, untilMs, buckets, axis } = {}) {
    const ax = axis === 'real' || axis === 'packed' ? axis : this._mode;
    const n = Math.max(1, Math.floor(buckets || 1));
    const min = new Array(n).fill(0);
    const max = new Array(n).fill(0);
    const known = new Array(n).fill(true);
    const out = { sinceMs, untilMs, axis: ax, buckets: n, min, max, known };
    if (!Number.isFinite(sinceMs) || !Number.isFinite(untilMs) || untilMs <= sinceMs) return out;
    const map = this._maps[ax];
    const p0 = map.toPlayback(sinceMs);
    const width = (map.toPlayback(untilMs) - p0) / n;
    if (!(width > 0)) return out;
    for (const c of this._overlapping(sinceMs, untilMs)) {
      if (ax === 'packed' && !c.inPacked) continue;
      const ps = map.toPlayback(c.startMs);
      const pe = ps + (c.endMs - c.startMs);
      const sum = this._summaryOf(c);
      const b0 = Math.max(0, Math.floor((ps - p0) / width));
      const b1 = Math.min(n, Math.ceil((pe - p0) / width));
      for (let b = b0; b < b1; b++) {
        const lo = Math.max(p0 + b * width, ps);
        const hi = Math.min(p0 + (b + 1) * width, pe);
        if (hi <= lo) continue;
        if (!sum) {
          known[b] = false;
          continue;
        }
        const [a, z] = summaryRange(sum, lo - ps, hi - ps);
        if (a < min[b]) min[b] = a;
        if (z > max[b]) max[b] = z;
      }
    }
    return out;
  }

  /** One clip's waveform over its own length: `{min, max, known}`, or null for an id not loaded. */
  clipWaveform(id, buckets) {
    const c = this._byId.get(id);
    if (!c) return null;
    const n = Math.max(1, Math.floor(buckets || 1));
    const min = new Array(n).fill(0);
    const max = new Array(n).fill(0);
    const sum = this._summaryOf(c);
    const len = c.endMs - c.startMs;
    if (sum && len > 0) {
      for (let b = 0; b < n; b++) {
        const [a, z] = summaryRange(sum, (b * len) / n, ((b + 1) * len) / n);
        min[b] = a;
        max[b] = z;
      }
    }
    return { id, buckets: n, min, max, known: !!sum };
  }

  // ------------------------------------------------------------------ the end

  /** Lets go of everything: fetches cancelled, the player, the decoded sound, the timers (and a context it made). */
  close() {
    if (this._closed) return;
    this._host.close();
    this._closed = true;
    this._sounds.clear();
    this._newest = null;
    clearInterval(this._followTimer);
    this._followTimer = null;
    this._clips = [];
    this._byId = new Map();
    this._active = new Set();
    this._markers = [];
    this._playing = false;
    this._setState('stopped', { why: 'closed' });
  }
}
