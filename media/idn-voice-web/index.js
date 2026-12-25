// IDN Voice in the browser: a client library with no user interface
// (docs/VOICE-CLIENT.md). MIT OR Apache-2.0, ADC Industries.

export { VoiceClient, VoiceError } from './src/client.js';
export { DATA_MAX_BYTES, DATA_PIECE_BYTES, DATA_TIMEOUT_MS } from './src/appdata.js';
export { BrowserAudio, createBrowserAudio, detectCapabilities } from './src/audio.js';
export { Emitter } from './src/events.js';
export { LEVEL_DEFAULTS, levelGain, measureLevel, parsePeaks, peakOf } from './src/level.js';
export { GAIN_MAX_DB, RECORDING_DEFAULTS, RecordingPlayer, mixGains } from './src/recording.js';
export { SPEED_MAX, SPEED_MIN, Stretcher, stretch } from './src/stretch.js';
export { RecordingTimeline, TIMELINE_DEFAULTS, markersQuery, recordingsQuery } from './src/timeline.js';
export { TimeMap } from './src/timemap.js';
export { Jitter } from './src/jitter.js';
export { Mixer, StreamPlayer } from './src/player.js';
export {
  HEADER,
  KIND_IEM,
  KIND_REPLAY,
  KIND_TALK,
  backoffMs,
  buildFrame,
  nextTalkNumber,
  opusPacketDurationUs,
  opusPacketSamples,
  parseFrame,
  socketUrl,
  talkTarget,
  uplinkFrame,
} from './src/protocol.js';
