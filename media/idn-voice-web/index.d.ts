// IDN Voice in the browser (docs/VOICE-CLIENT.md). Field names in messages are the
// protocol's own (snake_case); the options are camelCase.

// ---------------------------------------------------------------- the protocol's shapes

export type Latency = 'standard' | 'low' | 'datagram';
export type FrameMs = 10 | 20;
export type InstantFrom = 'anyone' | 'dispatch' | 'never';

/** `hello.link`, and the `link` block of a site-wide `settings` or a `link` message. */
export interface LinkSettings {
  ping_s: number;
  idle_timeout_s: number;
  resume_s?: number;
  jitter_start_ms: number;
  jitter_max_ms: number;
  link_connect_ms: number;
  link_retry_s?: number;
  link_keepalive_ms?: number;
  /** Where IDN's link (QUIC) is; browsers stay on the WebSocket. */
  quic?: { port: number; addrs: string[]; cert_sha256?: string } | null;
}

export interface Me {
  name: string;
  /** Who this session is for calls and direct messages: a user's name, `driver:…`, `handset:…`, `person:…`. */
  key?: string;
  user?: boolean;
  admin?: boolean;
  dispatch?: boolean;
  roles?: string[];
  handset?: { id: string; name: string } | null;
  driver?: { id: string; name: string } | null;
  person?: { id: string; name: string } | null;
  /** The default talk channel's id, or null. */
  talk_default?: number | null;
}

export interface Channel {
  id: number;
  name: string;
  description?: string;
  kind: 'walkie' | 'iem';
  half_duplex?: boolean;
  limit_s?: number;
  source?: string;
  access?: 'guest' | 'open' | 'password' | 'auth';
  allow?: Array<{ user?: string; role?: string; talk?: boolean }>;
  record?: boolean;
  as_source?: boolean;
  talkback?: boolean;
  latency: Latency;
  frame_ms: FrameMs;
  jitter_start_ms: number;
  jitter_max_ms: number;
  may_talk: boolean;
  needs_password: boolean;
  talk_source?: string;
  store_forward_s?: number;
}

export interface Talker {
  sid: number;
  name: string;
  /** Who talks for good; null for a guest or a program. */
  key: string | null;
}

export interface TextMessage {
  seq: number;
  /** `c:3` (a channel) or `d:A\nB` (two keys, sorted). */
  conv: string;
  from: string;
  text: string;
  time_ms: number;
  handset?: string;
  from_id?: string;
}

export interface Transmission {
  id: number;
  channel?: number;
  to?: string[];
  from: string;
  from_id?: string;
  start_ms: number;
  end_ms: number;
  frames: number;
  handset?: string;
}

export interface Sos {
  id: number;
  handset?: { id: string; name: string };
  from: string;
  driver?: string;
  first_ms: number;
  time_ms: number;
  position?: { lat: number; lon: number } | null;
  text?: string;
  count: number;
}

export type TalkEndReason =
  | 'released'
  | 'replaced'
  | 'time limit'
  | 'too long'
  | 'no sound'
  | 'taken'
  | 'left'
  | 'access changed'
  | 'your role changed'
  | 'driver changed'
  | 'talk switched off'
  | 'link lost'
  | 'a new recording';

// ---------------------------------------------------------------- server messages

export interface HelloMessage {
  t: 'hello';
  sid: number;
  me: Me;
  channels: Channel[];
  joined: Array<{ channel: number; may_talk: boolean }>;
  users: string[];
  settings: { instant_from: InstantFrom; instant_fixed?: boolean };
  latency: Latency;
  frame_ms: FrameMs;
  link: LinkSettings;
  resume?: string;
  resumed?: boolean;
  backlog?: number;
}
export interface ChannelsMessage { t: 'channels'; channels: Channel[]; talk_default?: number | null }
export interface PresenceMessage {
  t: 'presence';
  users: string[];
  handsets: Array<{ id: string; name: string; key: string; driver: { id: string; name: string } | null; state: 'on' | 'reconnecting' }>;
  people?: Array<{ id: string; name: string; key: string }>;
}
export interface JoinedMessage { t: 'joined'; channel: number; may_talk: boolean }
export interface LeftMessage { t: 'left'; channel: number; why: string }
export interface RejoinedMessage { t: 'rejoined'; channels: number[] }
export interface MembersMessage { t: 'members'; channel: number; members: string[] }
export interface TalkersMessage { t: 'talkers'; channel: number; talkers: Talker[] }
export interface TalkingMessage { t: 'talking'; on: boolean; n: number; latency?: Latency; frame_ms?: FrameMs; why?: TalkEndReason | string }
export interface BusyMessage { t: 'busy'; channel: number; by: string }
export interface TakenMessage { t: 'taken'; channel: number; by: string }
export interface InstantMessage { t: 'instant'; from: string; name: string; on: boolean }
export interface RingMessage { t: 'ring'; call: number; from: string; name: string }
export interface CallMessage {
  t: 'call';
  call: number;
  state: 'ringing' | 'answered' | 'answered elsewhere' | 'ended';
  with: string;
  why?: 'hung up' | 'declined' | 'no answer' | 'link lost' | 'driver changed' | string;
  missed?: boolean;
}
export interface MessageMessage { t: 'message'; message: TextMessage }
export interface HistoryMessage { t: 'history'; to: { channel?: number | null; user?: string | null }; messages: TextMessage[] }
export interface MissedMessage { t: 'missed'; transmissions: Transmission[] }
export interface ReplayEndMessage { t: 'replay_end'; id: number }
/** The answer to the session's own `settings`. */
export interface SettingsAnswer { t: 'settings'; settings: { instant_from: InstantFrom; instant_fixed?: boolean } }
/** The site's sound settings changed (no `settings` field). */
export interface SiteSettingsMessage { t: 'settings'; settings?: undefined; latency: Latency; frame_ms: FrameMs; link: LinkSettings }
export type SettingsMessage = SettingsAnswer | SiteSettingsMessage;
export interface UsersMessage { t: 'users'; all: string[] }
export interface SosMessage { t: 'sos'; sos: Sos; realert?: boolean }
export interface SosSentMessage { t: 'sos_sent'; id: number }
export interface SosAckMessage { t: 'sos_ack'; id: number; by: string; time_ms: number }
export interface ErrorMessage { t: 'error'; what: string; error: string }
export interface ByeMessage { t: 'bye'; why: string }
export interface PongMessage { t: 'pong' }
export interface LinkMessage { t: 'link'; link: LinkSettings }

export type ServerMessage =
  | HelloMessage
  | ChannelsMessage
  | PresenceMessage
  | JoinedMessage
  | LeftMessage
  | RejoinedMessage
  | MembersMessage
  | TalkersMessage
  | TalkingMessage
  | BusyMessage
  | TakenMessage
  | InstantMessage
  | RingMessage
  | CallMessage
  | MessageMessage
  | HistoryMessage
  | MissedMessage
  | ReplayEndMessage
  | SettingsMessage
  | UsersMessage
  | SosMessage
  | SosSentMessage
  | SosAckMessage
  | ErrorMessage
  | ByeMessage
  | PongMessage
  | LinkMessage;

// ---------------------------------------------------------------- client messages

export type TalkTarget = { channel: number } | { user: string } | { all: true } | { call: number };
export type MessageTarget = { channel: number } | { user: string };

export type ClientCommand =
  | { t: 'join'; channel: number; password?: string }
  | { t: 'leave'; channel: number }
  | { t: 'call'; user: string }
  | { t: 'answer'; call: number; accept?: boolean }
  | { t: 'hangup'; call: number }
  | ({ t: 'message'; text: string } & MessageTarget)
  | ({ t: 'history' } & MessageTarget)
  | { t: 'missed'; since_ms: number }
  | { t: 'replay'; id: number }
  | { t: 'settings'; settings: { instant_from: InstantFrom } }
  | { t: 'users' }
  | { t: 'sos'; position?: { lat: number; lon: number }; text?: string }
  | { t: 'sos_ack'; id: number };

// ---------------------------------------------------------------- the client

export type ConnectionState = 'connecting' | 'online' | 'reconnecting' | 'closed';
export type AudioState = 'locked' | 'running' | 'unavailable' | 'closed';

/** How to sign in: exactly one. */
export type SignIn =
  /** `?auth=first`, then the credential as the first message. A function is asked again at each reconnect. */
  | { credential: string | (() => string | Promise<string>) }
  /** `?guest=NAME` (Guest and password channels only). */
  | { guest: string }
  /** The browser's own session cookie (a page of the same site). */
  | { cookie: true };

export interface VoiceClientOptions {
  /** The WebSocket address (`wss://HOST/voice/ws`) or the base (`https://HOST/voice`). */
  url: string;
  /** Default `{ cookie: true }`. */
  signIn?: SignIn;
  /** Play what is heard (default true). False: a talk-only client; sound that comes is dropped. */
  listen?: boolean;
  /** Allow a credential over plain `ws://` to another machine (default false). */
  allowPlain?: boolean;
  /** Connect again after a drop (default true). */
  reconnect?: boolean;
  /** The wait before reconnect try number `failures` (0: the connection had lived), ms. Default 0, 1, 2, 4, 8, 10, 10… s. */
  reconnectDelay?: (failures: number) => number;
  /** A try with no `hello` after this is given up, ms (default 10000). */
  connectTimeoutMs?: number;
  /** Microphone packets held while a talk waits for the server or the link, at most, s (default 30). */
  holdMicS?: number;
  /** A command not sent after this is dropped, s (default 30). */
  holdCmdS?: number;
  /** ... a text message (default 600). */
  holdMessageS?: number;
  /** ... an SOS (default 3600). */
  holdSosS?: number;
  /** Commands waiting at most (default 100). */
  holdCmds?: number;
  /** The WebSocket class (default the browser's). */
  WebSocket?: new (url: string) => WebSocketLike;
  /** The sound backend (default a BrowserAudio where Web Audio exists); null: control only. */
  audio?: AudioBackend | null;
  /** Options for the default BrowserAudio. */
  audioOptions?: BrowserAudioOptions;
  /** The clock, Unix ms (tests). */
  now?: () => number;
}

/** What the client needs of a WebSocket. */
export interface WebSocketLike {
  readonly readyState: number;
  binaryType: string;
  send(data: string | ArrayBufferView | ArrayBuffer): void;
  close(code?: number, reason?: string): void;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: string | ArrayBuffer }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null;
}

export interface Capabilities {
  /** A microphone, an Opus encoder and an AudioWorklet: this browser can talk. */
  talk: boolean;
  /** An Opus decoder and an AudioWorklet: this browser can hear. */
  listen: boolean;
}

export interface StateDetail {
  why?: string;
  /** Reconnecting: tries that failed in a row (0: the connection had lived). */
  attempt?: number;
  /** Reconnecting: the wait before the next try, ms. */
  delayMs?: number;
}

/** The client's own summary of its talk. */
export interface TalkEvent {
  on: boolean;
  n: number;
  target: TalkTarget;
  latency?: Latency;
  frame_ms?: FrameMs;
  /** Off: why (the server's `talking` reason, or `busy`, `refused`, `microphone`, `link lost`, `closed`). */
  why?: string;
  /** Off: the button is still held (the talk starts again by itself). */
  held?: boolean;
}

export interface TalkStarted {
  n: number;
  latency: Latency;
  frame_ms: FrameMs;
}

export interface MixerStats {
  streams: number;
  bufferedMs: number;
  targetMs: number;
  lost: number;
  stalls: number;
  late: number;
  duplicates: number;
  dropped: number;
  skipped: number;
  spliced: number;
}

export interface VoiceEvents {
  state: [state: ConnectionState, detail: StateDetail];
  /** Channels joined again on a new session after a reconnect. */
  rejoin: [{ channels: number[] }];
  talk: [TalkEvent];
  audio: [AudioState];
  audio_error: [unknown];
  stats: [MixerStats];
  hello: [HelloMessage];
  channels: [ChannelsMessage];
  presence: [PresenceMessage];
  joined: [JoinedMessage];
  left: [LeftMessage];
  rejoined: [RejoinedMessage];
  members: [MembersMessage];
  talkers: [TalkersMessage];
  talking: [TalkingMessage];
  busy: [BusyMessage];
  taken: [TakenMessage];
  instant: [InstantMessage];
  ring: [RingMessage];
  call: [CallMessage];
  message: [MessageMessage];
  history: [HistoryMessage];
  missed: [MissedMessage];
  replay_end: [ReplayEndMessage];
  settings: [SettingsMessage];
  users: [UsersMessage];
  sos: [SosMessage];
  sos_sent: [SosSentMessage];
  sos_ack: [SosAckMessage];
  /** A command refused by the server, or dropped unsent (`error` starts "not sent"). */
  error: [ErrorMessage];
  bye: [ByeMessage];
  pong: [PongMessage];
  link: [LinkMessage];
}

export class Emitter<E extends { [K in keyof E]: unknown[] } = Record<string, unknown[]>> {
  on<K extends keyof E & string>(name: K, fn: (...args: E[K]) => void): () => void;
  once<K extends keyof E & string>(name: K, fn: (...args: E[K]) => void): () => void;
  off<K extends keyof E & string>(name: K, fn: (...args: E[K]) => void): void;
  emit<K extends keyof E & string>(name: K, ...args: E[K]): boolean;
  /** Where a listener's error goes (default the console). */
  listenerError: (e: unknown) => void;
}

export class VoiceError extends Error {
  /**
   * `auth`, `credential`, `unreachable`, `closed`, `bye`, `refused`, `not-sent`, `busy`,
   * `ended`, `released`, `replaced`, `no-target`, `bad-target`, `no-audio`, `mic-refused`,
   * `no-mic`, `mic-busy`, `mic-failed`.
   */
  code: string;
  /** The command an error is about. */
  what?: string;
  /** busy: who has the floor. */
  by?: string;
  channel?: number;
  why?: string;
}

export class VoiceClient extends Emitter<VoiceEvents> {
  constructor(options: VoiceClientOptions);

  readonly state: ConnectionState;
  readonly me: Me | null;
  readonly sid: number | null;
  readonly channels: Channel[];
  /** Channels this session is in now. */
  readonly joined: Map<number, { may_talk: boolean }>;
  /** Who is on (the latest `hello` or `presence`). */
  readonly users: string[];
  readonly presence: PresenceMessage | null;
  readonly link: LinkSettings;
  /** The site's mode and frame length (for talks to a person, calls, all-calls). */
  readonly latency: Latency;
  readonly frameMs: FrameMs;
  readonly instantFrom: InstantFrom | null;
  /** The assignment sets `instantFrom`: show it, don't offer to change it. */
  readonly instantFixed: boolean;
  /** The default talk channel's id (`hello.me.talk_default`, then `channels`), or null. */
  readonly talkDefault: number | null;
  readonly talkers: Map<number, Talker[]>;
  readonly members: Map<number, string[]>;
  /** Filled by connect() or checkCapabilities(). */
  readonly capabilities: Capabilities;
  readonly audioState: AudioState;
  /** The current talk, or null. */
  readonly talk: { n: number; target: TalkTarget; on: boolean; held: boolean } | null;
  readonly audio: AudioBackend | null;
  readonly stats: { micDropped: number; soundDropped: number; commandsDropped: number };

  /** Connects and signs in; resolves with the first `hello`. */
  connect(): Promise<HelloMessage>;
  checkCapabilities(): Promise<Capabilities>;
  /** Call from a user's click or key press: starts the sound output (and asks for the microphone with `{microphone: true}`). */
  unlockAudio(opts?: { microphone?: boolean }): Promise<void>;
  /** Signs off and stops for good. */
  close(): void;

  join(channel: number, opts?: { password?: string }): Promise<JoinedMessage>;
  leave(channel: number): Promise<LeftMessage>;
  /** Push-to-talk down. No target: `talkDefault`. Resolves at the server's `talking` on. */
  startTalk(target?: TalkTarget): Promise<TalkStarted>;
  /** Push-to-talk up. */
  stopTalk(): void;
  call(user: string): Promise<CallMessage>;
  answer(call: number, accept?: boolean): Promise<CallMessage>;
  hangup(call: number): Promise<CallMessage>;
  sendMessage(to: MessageTarget, text: string): Promise<void>;
  history(to: MessageTarget): Promise<HistoryMessage>;
  missed(sinceMs: number): Promise<MissedMessage>;
  replay(id: number): Promise<ReplayEndMessage>;
  setInstantFrom(value: InstantFrom): Promise<SettingsAnswer>;
  listUsers(): Promise<UsersMessage>;
  sos(opts?: { position?: { lat: number; lon: number }; text?: string }): Promise<SosSentMessage>;
  ackSos(id: number): Promise<SosAckMessage>;
  /** Any other command of the protocol, kept until the server has it. */
  send(msg: ClientCommand): Promise<unknown>;
  /** A channel's volume, 0–1 (up to 4 amplifies); channel 0 is calls and talk to you. */
  setVolume(channel: number, value: number): void;
  /** Silences everything heard (or not). */
  setMuted(muted: boolean): void;
}

// ---------------------------------------------------------------- sound

/** One sound frame from the server. */
export interface SoundFrame {
  /** 1 talk, 2 replay, 3 IEM (stereo). */
  kind: 1 | 2 | 3;
  talker: number;
  channel: number;
  seq: number;
  packet: Uint8Array;
}

export interface JitterLimits {
  startMs: number;
  maxMs: number;
}

/** What the client needs of a sound backend (BrowserAudio, or one of the application's). */
export interface AudioBackend {
  attach?(hooks: { state(s: AudioState): void; error(e: unknown): void; stats(s: MixerStats): void }): void;
  capabilities?(): Promise<Capabilities>;
  unlock?(opts?: { microphone?: boolean }): Promise<void>;
  /** Called first thing in startTalk, inside the user's gesture. */
  resumeNow?(): unknown;
  /** Starts coding the microphone; each Opus packet to `onPacket`. Rejects with the browser's error. */
  startMic(opts: { frameMs: number; onPacket(packet: Uint8Array): void }): Promise<void>;
  stopMic(): void;
  setFrameMs?(frameMs: number): void;
  receive(frame: SoundFrame): void;
  replayEnded?(): void;
  setLimits?(site: JitterLimits, channels: Map<number, JitterLimits>): void;
  setVolume?(channel: number, value: number): void;
  setMuted?(muted: boolean): void;
  close?(): void;
}

export interface BrowserAudioOptions {
  /** Where src/worklet.js is served (default next to src/audio.js). */
  workletUrl?: string;
  /** unlockAudio() gives up when the browser hasn't started the sound output after this, ms (default 3000): it rejects with code `audio-locked`. */
  unlockTimeoutMs?: number;
  /** The microphone is let go this long after a talk, ms (default 30000). */
  releaseMicAfterMs?: number;
  /** getUserMedia audio constraints added to the defaults (echo cancellation, noise suppression, gain control, mono). */
  microphone?: MediaTrackConstraints;
  /** An output device (AudioContext.setSinkId where the browser has it). */
  sinkId?: string;
  /** Added to the AudioContext's options (default 48 kHz, interactive). */
  contextOptions?: AudioContextOptions;
}

export class BrowserAudio implements AudioBackend {
  constructor(opts?: BrowserAudioOptions);
  readonly state: AudioState;
  readonly lastStats: MixerStats | null;
  attach(hooks: { state(s: AudioState): void; error(e: unknown): void; stats(s: MixerStats): void }): void;
  capabilities(): Promise<Capabilities>;
  unlock(opts?: { microphone?: boolean }): Promise<void>;
  resumeNow(): Promise<void> | null;
  startMic(opts: { frameMs: number; onPacket(packet: Uint8Array): void }): Promise<void>;
  stopMic(): void;
  setFrameMs(frameMs: number): Promise<void>;
  receive(frame: SoundFrame): void;
  replayEnded(): void;
  setLimits(site: JitterLimits, channels: Map<number, JitterLimits>): void;
  setVolume(channel: number, value: number): void;
  setMuted(muted: boolean): void;
  close(): void;
}

/** A BrowserAudio, or null where there is no Web Audio. */
export function createBrowserAudio(opts?: BrowserAudioOptions): BrowserAudio | null;
export function detectCapabilities(): Promise<Capabilities>;

export type JitterPop =
  | { type: 'silence' }
  | { type: 'play'; payload: unknown; samples: number }
  | { type: 'lost'; next: unknown }
  | { type: 'stall'; n: number };

/** One talker's jitter buffer (pure). */
export class Jitter {
  constructor(startMs: number, maxMs: number, opts?: { maxWaitMs?: number; shrinkEveryMs?: number });
  counters: { packets: number; duplicates: number; late: number; lost: number; stalls: number; dropped: number };
  setLimits(startMs: number, maxMs: number): void;
  push(seq: number, payload: unknown, samples?: number): void;
  pop(): JitterPop;
  end(): void;
  excess(): number;
  excessMs(): number;
  waiting(): number;
  waitingMs(): number;
  targetMs(): number;
  idle(): boolean;
}

export class StreamPlayer {
  constructor(limits: JitterLimits, channels?: 1 | 2);
  readonly jitter: Jitter;
  push(seq: number, planes: Float32Array[]): void;
  mixInto(out: Float32Array[], gain: number): void;
  idle(): boolean;
}

/** Every stream heard, mixed at 48 kHz into stereo (pure; runs in the AudioWorklet). */
export class Mixer {
  muted: boolean;
  volume: number;
  setLimits(site: JitterLimits | null, channels: Iterable<[number, JitterLimits]> | null): void;
  setVolume(channel: number, value: number): void;
  replayEnded(): void;
  push(kind: number, talker: number, channel: number, seq: number, planes: Float32Array[]): void;
  pull(out: Float32Array[]): void;
  stats(): MixerStats;
}

// ---------------------------------------------------------------- pure helpers

export const HEADER: 13;
export const KIND_TALK: 1;
export const KIND_REPLAY: 2;
export const KIND_IEM: 3;
export function parseFrame(data: ArrayBuffer | ArrayBufferView): SoundFrame | null;
export function buildFrame(frame: { kind: number; talker: number; channel: number; seq: number; packet: ArrayLike<number> }): Uint8Array;
/** The client's sound message: a 1 and the packet. */
export function uplinkFrame(packet: ArrayLike<number> | ArrayBuffer): Uint8Array;
/** An Opus packet's length in samples at 48 kHz, from its TOC byte; null if not valid. */
export function opusPacketSamples(packet: ArrayLike<number>): number | null;
export function opusPacketDurationUs(packet: ArrayLike<number>): number | null;
/** The next talk start number: nonzero, wrapping past 0xFFFFFFFF to 1. */
export function nextTalkNumber(n: number): number;
/** The reconnect wait after `failures` failed tries, ms. */
export function backoffMs(failures: number): number;
/** The talk command's target fields; throws TypeError for one the server could not read. */
export function talkTarget(target: TalkTarget): TalkTarget;
/** The WebSocket address for a way of signing in. */
export function socketUrl(url: string, signIn: SignIn, opts?: { allowPlain?: boolean }): string;
