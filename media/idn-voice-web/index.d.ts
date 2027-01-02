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
  data_max_bytes?: number;
  data_piece_bytes?: number;
  /** Where IDN's link (QUIC) is; browsers stay on the WebSocket. */
  quic?: { port: number; addrs: string[]; cert_sha256?: string; server_name?: string } | null;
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
  /**
   * A dispatch line: a driver's talk is heard by the dispatchers in it alone; a dispatcher
   * answers one driver (`{channel, user}`) or talks to everyone in it (`{channel}`).
   */
  dispatch_line?: boolean;
  latency: Latency;
  frame_ms: FrameMs;
  jitter_start_ms: number;
  jitter_max_ms: number;
  may_talk: boolean;
  needs_password: boolean;
  talk_source?: string;
  store_forward_s?: number;
  /** Whether voice is on here for you (absent: on). */
  voice?: boolean;
  /** Whether messaging is on here for you (absent: on). */
  messaging?: boolean;
}

/** What is switched on for this person, whatever the channel. */
export interface Features {
  /** Talk, calls and sound. */
  voice: boolean;
  /** Texts and their history. */
  messaging: boolean;
  /** App data between the application and the site's program. */
  data: boolean;
}

/** The site's program's answer to requestData(). */
export interface DataAnswer {
  /** The program's own word. */
  status: string;
  payload: string | null;
}

/** A push of the site's program. */
export interface DataPush {
  topic: string;
  payload: string;
}

/** A payload's most bytes and a WebSocket piece's, where the server doesn't say; requestData()'s wait, ms. */
export const DATA_MAX_BYTES: number;
export const DATA_PIECE_BYTES: number;
export const DATA_TIMEOUT_MS: number;

/**
 * In a dispatch line, whose conversation something is in: the driver's key and name, or
 * null for an announcement to the whole line. Absent in any other channel.
 */
export interface InConversation {
  conversation?: string | null;
  conversation_name?: string | null;
}

export interface Talker extends InConversation {
  sid: number;
  name: string;
  /** Who talks for good; null for a guest or a program, and for everyone when you are a guest. */
  key: string | null;
}

export interface TextMessage extends InConversation {
  seq: number;
  /** `c:3` (a channel) or `d:A\nB` (two keys, sorted). */
  conv: string;
  from: string;
  text: string;
  time_ms: number;
  handset?: string;
  from_id?: string;
}

export interface Transmission extends InConversation {
  id: number;
  channel?: number;
  to?: string[];
  from: string;
  from_id?: string;
  start_ms: number;
  end_ms: number;
  frames: number;
  handset?: string;
  /** The recording's sound ends before the talk did (a full disk, the server killed during the talk); left out otherwise. `end_ms` is where the sound ends. */
  cut_short?: boolean;
}

export interface Sos {
  id: number;
  /** The handset it came from; null for a person's. */
  handset: { id: string; name: string } | null;
  /** The person it came from (signed in by the site's program); null for a handset's. */
  person: { id: string; name: string; key: string } | null;
  /** The name to show: the handset's driver's (or the handset's), or the person's. */
  from: string;
  /** The handset's driver's id. */
  driver?: string | null;
  first_ms: number;
  time_ms: number;
  position?: { lat: number; lon: number } | null;
  text?: string;
  count: number;
}

/** `driver changed` is told to a handset; a person whose assignment changed is told `access changed`. */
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
  | 'voice switched off'
  | 'link lost'
  | 'driver left'
  | 'call ended'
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
  /** Absent: both are on. */
  features?: Features;
  resume?: string;
  resumed?: boolean;
  backlog?: number;
  /** The stream of app data pushes this client is on; the library names it at the next connection. */
  data_from?: string;
}
export interface ChannelsMessage { t: 'channels'; channels: Channel[]; talk_default?: number | null }
export interface PresenceMessage {
  t: 'presence';
  users: string[];
  handsets: Array<{ id: string; name: string; key: string; driver: { id: string; name: string } | null; dispatch: boolean; state: 'on' | 'reconnecting' }>;
  /** `dispatch`: whether they have the dispatch permission. */
  people: Array<{ id: string; name: string; key: string; dispatch: boolean }>;
}
export interface JoinedMessage { t: 'joined'; channel: number; may_talk: boolean }
export type LeftReason = 'left' | 'access changed' | 'channel removed' | 'your role changed' | 'driver changed';
export interface LeftMessage { t: 'left'; channel: number; why: LeftReason | string }
export interface RejoinedMessage { t: 'rejoined'; channels: number[] }
export interface Member {
  name: string;
  /** Who it is for good; null for a guest, and for everyone when you are a guest. */
  key: string | null;
  /** Whether it has the dispatch permission; absent when you are a guest. */
  dispatch?: boolean;
}
/** `members`: the names; `who`: the same sessions, in the same order. */
export interface MembersMessage { t: 'members'; channel: number; members: string[]; who: Member[] }
export interface TalkersMessage { t: 'talkers'; channel: number; talkers: Talker[] }
export interface TalkingMessage extends InConversation {
  t: 'talking';
  on: boolean;
  n: number;
  latency?: Latency;
  frame_ms?: FrameMs;
  /** On, an all-call: channels it doesn't reach, another dispatcher talking there (the site's `dispatch_waits_for_dispatch`). */
  left_out?: Array<{ channel: number; by: string }>;
  why?: TalkEndReason | string;
}
export interface BusyMessage extends InConversation { t: 'busy'; channel: number; by: string }
export interface TakenMessage extends InConversation { t: 'taken'; channel: number; by: string }
export interface InstantMessage { t: 'instant'; from: string; name: string; on: boolean }
export interface RingMessage { t: 'ring'; call: number; from: string; name: string }
export interface CallMessage {
  t: 'call';
  call: number;
  state: 'ringing' | 'answered' | 'answered elsewhere' | 'ended';
  with: string;
  why?: 'hung up' | 'declined' | 'no answer' | 'link lost' | 'driver changed' | 'access changed' | 'voice switched off' | string;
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
export interface ErrorMessage {
  t: 'error';
  what: string;
  error: string;
  /** Why, as a word to act on (`turned_off`, `not_allowed`, …; `not-sent` is the library's own). */
  code?: string;
  /** The `ref` of the command refused. */
  ref?: number | string;
  /** A join: the channel. */
  channel?: number;
}
/** A switch changed. */
export interface FeaturesMessage extends Features { t: 'features' }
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
  | FeaturesMessage
  | LinkMessage;

// ---------------------------------------------------------------- client messages

/** One driver of a dispatch line, by key (dispatch only). */
export type DriverTarget = { channel: number; user: string };
export type TalkTarget = { channel: number } | { user: string } | { all: true } | { call: number } | DriverTarget;
export type MessageTarget = { channel: number } | { user: string } | DriverTarget;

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
  /** `?auth=first`, then the credential as the first message. A function is asked again at each reconnect; one that rejects (or gives no text) then is asked again after the reconnect's wait, at the first connect() it rejects that. */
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
  /** The wait before reconnect try number `failures` (0: the connection had lived), ms. Default 0, 1, 2, 4, 8, 10, 10… s, each up to 30 % shorter at random. */
  reconnectDelay?: (failures: number) => number;
  /** A try with no `hello` after this is given up, ms (default 10000). */
  connectTimeoutMs?: number;
  /** Microphone packets held while a talk waits for the server or the link, at most, s (default 30; 5 s more are kept, so an outage of that length loses none). */
  holdMicS?: number;
  /** A command not sent after this is dropped, s (default 30). */
  holdCmdS?: number;
  /** ... a text message (default 600). */
  holdMessageS?: number;
  /** ... an SOS (default 3600). */
  holdSosS?: number;
  /** Commands waiting at most (default 100); joins, leaves and those sent don't count. */
  holdCmds?: number;
  /** The WebSocket class (default the browser's). */
  WebSocket?: new (url: string) => WebSocketLike;
  /** The sound backend (default a BrowserAudio where Web Audio exists), used only while voice is on; null: control only. */
  audio?: AudioBackend | null;
  /** Options for the default BrowserAudio. */
  audioOptions?: BrowserAudioOptions;
  /** Ask the link at once when the page may have slept (default true). */
  wake?: boolean;
  /** ... and connect again without a pong after this, ms (default 3000). */
  wakePongMs?: number;
  /** Where `visibilitychange` (document), `pageshow` and `online` (window) are listened for (tests). */
  wakeTargets?: { document?: EventTarget & { visibilityState?: string }; window?: EventTarget };
  /** Take `hello.link`'s values as sent, not held within their ranges (tests). */
  linkAsSent?: boolean;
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
  /** What is on for this person: after the first `hello`, then at each change. */
  features: [Features];
  /** What the browser can do, after voice was switched on or off. */
  capabilities: [Capabilities];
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
  /** A push of the site's program. */
  data: [DataPush];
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
   * `no-mic`, `mic-busy`, `mic-failed`, `audio-locked`; of app data `timeout`, `machine_offline`, `too_large`,
   * `bad_request`; or the server's own (`turned_off`, `not_allowed`, …).
   */
  code: string;
  /** A refusal: the server's text (also `message`). */
  error?: string;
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
  /** The sound backend; null before the first `hello`, while voice is off, and without audio. */
  readonly audio: AudioBackend | null;
  /** What is on for this person; null before the first `hello`. */
  readonly features: Features | null;
  readonly stats: { micDropped: number; soundDropped: number; commandsDropped: number };

  /** Connects and signs in; resolves with the first `hello`. */
  connect(): Promise<HelloMessage>;
  checkCapabilities(): Promise<Capabilities>;
  /** Call from a user's click or key press: starts the sound output (and asks for the microphone with `{microphone: true}`). After the first `hello`; `turned_off` while voice is off. */
  unlockAudio(opts?: { microphone?: boolean }): Promise<void>;
  /** Signs off and stops for good. */
  close(): void;

  join(channel: number, opts?: { password?: string }): Promise<JoinedMessage>;
  leave(channel: number): Promise<LeftMessage>;
  /**
   * Push-to-talk down. No target: `talkDefault`. Resolves at the server's `talking` on.
   * Rejects with `released` when the button went up before that: no fault, show nothing.
   */
  startTalk(target?: TalkTarget): Promise<TalkStarted>;
  /** The driver who talked last in a dispatch line, as this client heard it (to answer them), or null. */
  lastDriver(channel: number): { key: string; name: string } | null;
  /** Push-to-talk up. */
  stopTalk(): void;
  call(user: string): Promise<CallMessage>;
  answer(call: number, accept?: boolean): Promise<CallMessage>;
  /** Rejects with `not_found` when there is no such call of yours any more. */
  hangup(call: number): Promise<CallMessage>;
  sendMessage(to: MessageTarget, text: string): Promise<void>;
  history(to: MessageTarget): Promise<HistoryMessage>;
  missed(sinceMs: number): Promise<MissedMessage>;
  replay(id: number): Promise<ReplayEndMessage>;
  setInstantFrom(value: InstantFrom): Promise<SettingsAnswer>;
  listUsers(): Promise<UsersMessage>;
  /** Raises an SOS: a handset, or a person signed in by the site's program. */
  sos(opts?: { position?: { lat: number; lon: number }; text?: string }): Promise<SosSentMessage>;
  /** Acknowledges an SOS (dispatch), or clears your own (a person): the id `sos()` gave. */
  ackSos(id: number): Promise<SosAckMessage>;
  /** Any other command of the protocol, kept until the server has it. */
  send(msg: ClientCommand): Promise<unknown>;
  /** A channel's volume, 0–1 (up to 4 amplifies); channel 0 is calls and talk to you. */
  setVolume(channel: number, value: number): void;
  /** Silences everything heard (or not). */
  setMuted(muted: boolean): void;
  /**
   * A request to the site's program, sent at most once. `id`: your own (1–64 bytes, the same
   * again for a retry; the server does not remove repeats). Rejects with a VoiceError: the
   * server's `code` (`turned_off`, `too_large`, `too_many`, `bad_request`, `not_running`,
   * `timeout`), or `timeout`, `machine_offline`, `closed`.
   */
  requestData(topic: string, payload: string, opts?: { id?: string; timeoutMs?: number }): Promise<DataAnswer>;
  /**
   * Each push of the site's program, once; returns a function that stops it. The library
   * acknowledges a push once its listeners have run. One made while the link was lost comes
   * after it, within the site's `data_keep_s` (60 s).
   */
  onData(handler: (topic: string, payload: string) => void): () => void;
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
export function backoffMs(failures: number, random?: () => number): number;
/** The talk command's target fields; throws TypeError for one the server could not read. */
export function talkTarget(target: TalkTarget): TalkTarget;
/** The WebSocket address for a way of signing in. */
export function socketUrl(url: string, signIn: SignIn, opts?: { allowPlain?: boolean }): string;

// ---------------------------------------------------------------- the recordings timeline

/** A recording as `GET BASE/api/recordings` lists it (§10), and what the page adds. */
export interface RecordingEntry {
  id: number;
  /** The channel's id (absent for talk to people, a call, an all-call). */
  channel?: number;
  /** The channel's name (mute and solo by channel match it as well as `channel`). */
  channel_name?: string;
  to?: string[];
  /** Who talked, by name. */
  from: string;
  /** Who talked for good: `driver:…`, `handset:…`, `person:…` or a user's name. */
  from_id?: string;
  handset?: string;
  /** In a dispatch line: the driver's key whose conversation it is in, and their name; null for an announcement, and in any other channel. */
  conversation?: string | null;
  conversation_name?: string | null;
  start_ms: number;
  end_ms: number;
  duration_ms?: number;
  frames?: number;
  /** The recording's sound ends before the talk did (a full disk, the server killed during the talk); left out otherwise. `end_ms` is where the sound ends. */
  cut_short?: boolean;
  /** The sound file's size, while it is there. */
  bytes?: number;
  /** A waveform summary for drawing before the sound is fetched. */
  peaks?: RecordingPeaks;
  /** The recording's integrated loudness, LUFS, when the server has measured it: level matching uses it instead of its own measurement. */
  loudness_db?: number | null;
  /** Where the sound is kept: the storage location's id and the folder in it; null for the server's own store and for a recording that noted none. */
  place?: { location: string; folder: string } | null;
  [key: string]: unknown;
}

/**
 * A recording's waveform summary: `pairs`, base64 of signed bytes (low0, high0, low1,
 * high1, …; full scale ±127), `per_s` pairs a second; or `values`, magnitudes 0..1.
 */
export type RecordingPeaks = { per_s: number; pairs: string } | { per_s: number; values: number[] };

export interface TimelineMarker {
  id?: string | number;
  /** `sos`, `message`, or the page's own kinds. */
  kind: 'sos' | 'message' | string;
  atMs: number;
  endMs?: number;
  from?: string;
  channel?: number | string;
  text?: string;
  [key: string]: unknown;
}

/** A marker as `GET BASE/api/markers` writes it: `at_ms`, `end_ms` in place of `atMs`, `endMs`. */
export interface ApiTimelineMarker {
  id?: string | number;
  kind: 'sos' | 'message' | string;
  at_ms: number;
  end_ms?: number | null;
  from?: string | null;
  channel?: number | string | null;
  text?: string | null;
  [key: string]: unknown;
}

/** What `list` was asked, as the query of `GET BASE/api/recordings` (`since_ms`, `until_ms`, `limit`, `before_id`). */
export function recordingsQuery(q: { sinceMs?: number; untilMs?: number; limit?: number; beforeId?: number }): URLSearchParams;
/** What `markers` was asked, as the query of `GET BASE/api/markers` (`since_ms`, `until_ms`, `limit`). */
export function markersQuery(q: { sinceMs?: number; untilMs?: number; limit?: number }): URLSearchParams;

export type TimelineMode = 'real' | 'packed';
export type TimelineState = 'playing' | 'paused' | 'stopped' | 'buffering';
export type ClipState = 'idle' | 'loading' | 'ready' | 'failed';

export interface TimelineSettings {
  /** Sound fetched this far ahead of the playhead (playback ms, times the speed past 1×). Default 30000. */
  aheadMs: number;
  /** Decoded sound kept while this near the playhead, ms. Default 120000. */
  keepDecodedMs: number;
  /** Sounds fetched at once at most. Default 3. */
  fetchConcurrency: number;
  /** A sound that doesn't come within this has failed, ms (0: waited for without end). Default 60000. */
  fetchTimeoutMs: number;
  /** Decoded sound held at most, MB (the least recently near let go first). Default 64. */
  maxDecodedMb: number;
  /** The packed mode's longest silence, ms. Default 250. */
  packedGapMs: number;
  /** The packed mode leaves out muted and unsoloed clips too (their time shortened like silence). Default true. */
  packedSkipsInaudible: boolean;
  /** Seeks, mode changes, pause/play and mute ramps, ms. Default 8. */
  rampMs: number;
  /** A seek while paused plays this much as a preview, ms (0: none). Default 0. */
  scrubPreviewMs: number;
  /** Each clip brought toward a common loudness. Default true. */
  levelMatch: boolean;
  /** dBFS. Default −20. */
  levelTargetDb: number;
  /** Gain at most up or down, dB. Default 12. */
  levelMaxGainDb: number;
  /** A clip's peak never past this, dBFS. Default −1. */
  levelCeilingDb: number;
  /** Blocks quieter than this are left out of the level, dBFS. Default −50. */
  levelGateDb: number;
  /** ... and blocks this far below the mean of the rest, dB. Default −15. */
  levelRelativeGateDb: number;
  /** Following: a poll for new entries this often, ms. Default 2000. */
  followPollMs: number;
  /** Following: how far back a talk that ended only now is looked for, past the newest entry seen (as long as a talk may be, ms). Default 660000. */
  followLookBackMs: number;
  /** ... this often (every poll looks a minute back), ms. Default 10000. */
  followLookBackEveryMs: number;
  /** Following: within this of the newest sound's end is live, ms. Default 1500. */
  liveEdgeMs: number;
  /** `position` events at most this often while playing (audio time), ms. Default 100. */
  positionEveryMs: number;
  /** A clip counts as listened to after this much of it was heard (or all of a shorter one), ms. Default 1000. */
  listenedAfterMs: number;
  /** `previous()` within this of a clip's start goes to the clip before, ms. Default 1000. */
  previousGraceMs: number;
  /** Entries asked for a page, 1000 at most (what the server gives). Default 500. */
  pageLimit: number;
  /** Entries in one window at most. Default 50000. */
  maxEntries: number;
  /** Waveform values a second kept from decoded sound. Default 100. */
  waveformPerS: number;
  /** The player reports the playhead this often, ms. Default 20. */
  reportEveryMs: number;
  /** The stretcher's frame, ms. Default 20. */
  stretchFrameMs: number;
  /** The stretcher's search either way, ms. Default 7. */
  stretchSearchMs: number;
  /** unlock()/play() give up when the browser keeps the sound stopped this long, ms (code `audio-locked`). Default 3000. */
  unlockTimeoutMs: number;
  /** Default `real`. */
  mode: TimelineMode;
  /** Default 1. */
  speed: number;
}

export interface RecordingTimelineOptions {
  /** The entries of a time range (the page's backend asks `GET BASE/api/recordings`; `recordingsQuery(q)` writes its query): the newest `limit` that started in [sinceMs, untilMs), oldest first; with `beforeId`, ids below it, newest first. */
  list(q: { sinceMs: number; untilMs: number; beforeId?: number; limit?: number }): Promise<RecordingEntry[]>;
  /**
   * One entry's sound, the Ogg Opus file (`GET BASE/api/recordings/{id}/sound`). `signal`
   * aborts when it is no longer wanted (another `load`, `close`) or took `fetchTimeoutMs`:
   * give it to `fetch`.
   */
  sound(entry: RecordingEntry, o: { signal?: AbortSignal }): Promise<ArrayBuffer | ArrayBufferView | { arrayBuffer(): Promise<ArrayBuffer> }>;
  /**
   * Markers of a time range (SOS alerts, messages, the page's own), as the API writes them
   * (`at_ms`, `end_ms`) or with `atMs`, `endMs`; read back they have `atMs` and `endMs`.
   * `markersQuery(q)` writes the query of `GET BASE/api/markers`.
   */
  markers?(q: { sinceMs: number; untilMs: number }): Promise<Array<TimelineMarker | ApiTimelineMarker>>;
  /** Called once per clip per load when it has been heard for `listenedAfterMs` (`ms`: how much). */
  onListened?(entry: RecordingEntry, info: { ms: number }): void | Promise<unknown>;
  /** An AudioContext the page already has (not closed by close()); default: one made here (48 kHz). */
  audioContext?: BaseAudioContext;
  /** Added to a context made here. */
  contextOptions?: AudioContextOptions;
  /** Where the sound goes (default the context's destination). */
  destination?: AudioNode;
  /** Where src/timeline-worklet.js is served (default next to src/timeline.js). */
  workletUrl?: string;
  /** The clock, Unix ms (tests). */
  now?: () => number;
  options?: Partial<TimelineSettings>;
}

/** An entry as `clips` gives it: with its sound's state, and once decoded its level and the gain level matching gives it. */
export type TimelineClip = RecordingEntry & {
  state: ClipState;
  error?: string;
  /** The level matched from: `loudness_db` (`levelFrom` `server`) or the decoded sound's gated RMS (`measured`). */
  levelDb?: number | null;
  levelFrom?: 'server' | 'measured';
  /** The level-matching gain, dB. */
  gainDb?: number;
};

export interface TimelineLoaded {
  /** `load`, `follow` (new entries polled), `audible` (mute or solo changed the packed axis). */
  reason: 'load' | 'follow' | 'audible';
  sinceMs: number;
  untilMs: number;
  count: number;
  markers: number;
  durationMs: { real: number; packed: number };
  added?: number;
  addedMarkers?: number;
}

export interface TimelinePosition {
  realMs: number;
  playbackMs: number;
  speed: number;
  mode: TimelineMode;
  live: boolean;
}

export interface TimelineWaveform {
  sinceMs: number;
  untilMs: number;
  axis: TimelineMode;
  buckets: number;
  /** The lowest sample per bucket, −1..0. */
  min: number[];
  /** The highest sample per bucket, 0..1. */
  max: number[];
  /** False where a clip has neither the server's peaks nor decoded sound yet. */
  known: boolean[];
}

export interface TimelineEvents {
  state: [state: TimelineState, detail: { why?: 'end' | 'closed' }];
  position: [TimelinePosition];
  /** A clip started or ended sounding; `active`: all sounding now. */
  clip: [{ entry: RecordingEntry; on: boolean; active: RecordingEntry[] }];
  loaded: [TimelineLoaded];
  marker: [TimelineMarker];
  live: [{ live: boolean }];
  /**
   * `list-failed`, `markers-failed`, `fetch-failed`, `decode-failed` (with `entry`),
   * `listened-failed`, `filter-failed`, `marker-ignored` (once a load: `marker`, the first
   * without a time, and `count`), `no-audio`, `engine-failed`.
   */
  error: [VoiceError & { entry?: RecordingEntry; marker?: unknown; count?: number; cause?: unknown }];
}

export const TIMELINE_DEFAULTS: Readonly<TimelineSettings>;

/** A recordings timeline player with no user interface: the page draws. */
export class RecordingTimeline extends Emitter<TimelineEvents> {
  constructor(options: RecordingTimelineOptions);
  readonly options: TimelineSettings;

  readonly state: TimelineState;
  readonly mode: TimelineMode;
  readonly speed: number;
  /** The playhead's real time, Unix ms. */
  readonly positionMs: number;
  /** The window's playback length in the current mode, ms. */
  readonly durationMs: number;
  readonly window: { sinceMs: number; untilMs: number } | null;
  readonly clips: TimelineClip[];
  /** The entries sounding now. */
  readonly active: RecordingEntry[];
  readonly markers: TimelineMarker[];
  readonly live: boolean;
  readonly following: boolean;
  readonly levelMatch: boolean;
  /** The AudioContext played through, or null before there is one. */
  readonly audioContext: BaseAudioContext | null;

  durationOf(mode: TimelineMode): number;
  /** A real time's playback position in the current mode (ms from the window's start). */
  toPlayback(ms: number): number;
  toReal(pos: number): number;

  /** Lists a time range (every page) and its markers; the playhead to its start. Rejects with `list-failed`, or `replaced` by a newer load. */
  load(range: { sinceMs: number; untilMs: number; filter?: (entry: RecordingEntry) => boolean }): Promise<TimelineLoaded>;
  /** From a click: starts the sound output. Rejects with `audio-locked` or `no-audio`. */
  unlock(): Promise<void>;
  /** From a click the first time. From the start when at the window's end. */
  play(): Promise<void>;
  pause(): void;
  /** Pauses and goes back to the window's start. */
  stop(): void;
  /** To a real time, inside a clip too; while paused, a preview of `scrubPreviewMs`. */
  seek(realMs: number): void;
  /** To the next heard clip's start; null at the last. */
  next(): RecordingEntry | null;
  /** To the previous heard clip's start (the current one's within `previousGraceMs` of its start goes to the one before). */
  previous(): RecordingEntry | null;
  setMode(mode: TimelineMode): void;
  /** 0.5–2.0 with the pitch kept (held to the range). */
  setSpeed(x: number): void;
  /** Channels (id or name) and people (`from_id` or `from`) silenced; replaces the last call's. */
  setMuted(sel?: { channels?: Array<number | string>; people?: string[] }): void;
  /** Only these heard (none: everyone); replaces the last call's. */
  setSolo(sel?: { channels?: Array<number | string>; people?: string[] }): void;
  setLevelMatch(on: boolean): void;
  /** Keeps the window's end at now, polling for new entries and markers. */
  follow(on?: boolean): void;
  /** To the newest sound's end, following. */
  goLive(): void;
  markersIn(range: { sinceMs: number; untilMs: number }): TimelineMarker[];
  waveform(q: { sinceMs: number; untilMs: number; buckets: number; axis?: TimelineMode }): TimelineWaveform;
  clipWaveform(id: number, buckets: number): { id: number; buckets: number; min: number[]; max: number[]; known: boolean } | null;
  /** Lets go of the player, the decoded sound and the timers (and a context made here). */
  close(): void;
}

/** A timeline's two axes: piecewise linear knots (real ms, playback ms). */
export class TimeMap {
  constructor(real: ArrayLike<number>, pos: ArrayLike<number>);
  static build(o: { intervals?: Array<[number, number]>; sinceMs: number; untilMs: number; gapMs?: number }): TimeMap;
  static from(k: { real: number[]; pos: number[] }): TimeMap;
  knots(): { real: number[]; pos: number[] };
  readonly sinceMs: number;
  readonly untilMs: number;
  readonly durationMs: number;
  toPlayback(ms: number): number;
  toReal(pos: number): number;
}

export const SPEED_MIN: 0.5;
export const SPEED_MAX: 2;

/**
 * Overlap-add time-stretching with a waveform similarity search (pitch kept). Several
 * channels share one search (on their sum), so they stay locked to each other.
 */
export class Stretcher {
  constructor(sampleRate: number, opts?: { speed?: number; frameMs?: number; searchMs?: number; block?: number; channels?: number });
  readonly speed: number;
  readonly channels: number;
  /** The input sample the next output sample stands for. */
  readonly heard: number;
  setSpeed(x: number): void;
  /** The input sample before which everything the next `n` output samples may read lies. */
  reach(n: number): number;
  /** Fills `out` (one channel); `source` fills a zeroed block with the next input. */
  pull(out: Float32Array, source: (block: Float32Array) => void): void;
  /** Fills one plane a channel; `source` fills zeroed blocks, one a channel. */
  pull(out: Float32Array[], source: (blocks: Float32Array[]) => void): void;
}

/** A whole buffer at `speed` (about `length / speed` samples); 1.0 is a copy bit for bit. */
export function stretch(input: Float32Array, speed: number, sampleRate: number, opts?: { frameMs?: number; searchMs?: number }): Float32Array;

export interface LevelSettings {
  targetDb: number;
  maxGainDb: number;
  ceilingDb: number;
  gateDb: number;
  relativeGateDb: number;
  blockMs: number;
}
export const LEVEL_DEFAULTS: Readonly<LevelSettings>;
/** A clip's gated RMS (null: nothing above the gate) and peak. */
export function measureLevel(samples: Float32Array, sampleRate: number, opts?: Partial<LevelSettings>): { rmsDb: number | null; peak: number };
/** The largest magnitude of a block of samples. */
export function peakOf(samples: Float32Array): number;
/** The linear gain toward the target, within ±maxGainDb and under the ceiling. */
export function levelGain(level: { rmsDb: number | null; peak: number }, opts?: Partial<LevelSettings>): number;
/** An entry's `peaks` as lows and highs (−1..1), or null. */
export function parsePeaks(peaks: unknown): { perS: number; min: Float32Array; max: Float32Array } | null;

// ---------------------------------------------------------------- the multi-track recording player

export type RecordingPlayerMode = 'mix' | 'tracks';
export type RecordingPlayerState = 'playing' | 'paused' | 'stopped' | 'buffering';

/**
 * One segment of one track as `sound()` may give it:
 * - encoded bytes the context's decodeAudioData takes (an independently decodable Ogg
 *   Opus file of exactly [fromMs, toMs)), as an ArrayBuffer, a typed array, or anything
 *   with `arrayBuffer()` (a Blob, a Response);
 * - `{data, prerollMs}`: the same with `prerollMs` of sound before `fromMs` at its start,
 *   dropped after decoding (the decoder's warm-up, so segments join without a seam);
 * - `{sampleRate, channels}`: decoded already, one Float32Array a channel (resampled when
 *   the rate is not the context's), optionally with `prerollMs`;
 * - null or undefined: silence (nothing recorded there).
 * One channel or two; a mono track takes a stereo segment averaged, a stereo track a mono
 * one on both sides. The result is cut or padded to the segment's exact length on the grid.
 */
export type RecordingSegment =
  | ArrayBuffer
  | ArrayBufferView
  | { arrayBuffer(): Promise<ArrayBuffer> }
  | { data: ArrayBuffer | ArrayBufferView | { arrayBuffer(): Promise<ArrayBuffer> }; prerollMs?: number }
  | { sampleRate?: number; channels: Array<Float32Array | ArrayLike<number>>; prerollMs?: number }
  | null
  | undefined;

export interface RecordingPlayerSettings {
  /** The grid segments are cut on, whole ms, when the description gives none. Default 10000. */
  segmentMs: number;
  /** Sound decoded this far ahead of the playhead (times the speed past 1×), ms. Default 15000. */
  aheadMs: number;
  /** ... and kept this far behind it, ms. Default 3000. */
  behindMs: number;
  /** Decoded sound held at most (16-bit), MB; the playhead's own segments of the heard tracks come even past it. Default 256. */
  maxDecodedMb: number;
  /** Segments fetched at once at most. Default 6. */
  fetchConcurrency: number;
  /** A sound that doesn't come within this has failed, ms (0: waited for without end). Default 60000. */
  fetchTimeoutMs: number;
  /** Muted and unsoloed tracks are fetched too (after the heard ones), so unmuting doesn't wait. Default true. */
  fetchInaudible: boolean;
  /** Seeks, pause/play and mixer changes ramp this long, ms. Default 8. */
  rampMs: number;
  /** A seek while paused plays this much as a preview, ms (0: none). Default 0. */
  scrubPreviewMs: number;
  /** `position` events at most this often while playing (audio time), ms. Default 100. */
  positionEveryMs: number;
  /** The player reports the playhead this often, ms. Default 20. */
  reportEveryMs: number;
  /** Waveform values a second kept from decoded segments. Default 100. */
  waveformPerS: number;
  /** The stretcher's frame, ms. Default 20. */
  stretchFrameMs: number;
  /** The stretcher's search either way, ms. Default 7. */
  stretchSearchMs: number;
  /** unlock()/play() give up when the browser keeps the sound stopped this long, ms. Default 3000. */
  unlockTimeoutMs: number;
  /** Default 1. */
  speed: number;
}

export interface RecordingPlayerOptions {
  /**
   * One segment of one track (`'mix'` for the mix stream): [fromMs, toMs) of the
   * recording, on the grid (fromMs = index × segmentMs; toMs the next boundary or the
   * recording's end). Called again for a segment let go of and needed again: the answer
   * may be cached. `signal` aborts when the segment is no longer wanted (a seek, close) or
   * took `fetchTimeoutMs`: give it to `fetch`.
   */
  sound(trackId: string | number, fromMs: number, toMs: number, o: { signal?: AbortSignal; index: number }): RecordingSegment | Promise<RecordingSegment>;
  /** An AudioContext the page already has (not closed by close()); default: one made here (48 kHz). */
  audioContext?: BaseAudioContext;
  contextOptions?: AudioContextOptions;
  /** Where the sound goes (default the context's destination). Two channels. */
  destination?: AudioNode;
  /** Where src/timeline-worklet.js is served (default next to src/recording.js). */
  workletUrl?: string;
  options?: Partial<RecordingPlayerSettings>;
}

export interface RecordingTrackDescription {
  id: string | number;
  name?: string;
  /** Default 1. */
  channels?: 1 | 2;
  gainDb?: number;
  mute?: boolean;
  solo?: boolean;
  /** −1 (left) … 1 (right). */
  pan?: number;
  /** The track's waveform for drawing, the whole recording. */
  peaks?: RecordingPeaks;
}

export interface RecordingMarker {
  id?: string | number;
  kind?: string;
  /** ms from the recording's start. */
  atMs: number;
  endMs?: number;
  text?: string;
  [key: string]: unknown;
}

export interface RecordingDescription {
  mode: RecordingPlayerMode;
  durationMs: number;
  /** The grid the server cuts segments on, whole ms (default the setting, 10000). */
  segmentMs?: number;
  /** The mix stream (`mix` mode; in `tracks` mode only its `peaks`, for an overview). */
  mix?: { channels?: 1 | 2; peaks?: RecordingPeaks; gainDb?: number };
  /** Every track (`tracks` mode): same length and start. `mix` is not a track's id. */
  tracks?: RecordingTrackDescription[];
  markers?: RecordingMarker[];
  masterGainDb?: number;
}

export interface RecordingTrackState {
  id: string | number;
  name: string;
  channels: 1 | 2;
  gainDb: number;
  mute: boolean;
  solo: boolean;
  pan: number;
  /** Heard now (not muted, and soloed if anything is). */
  audible: boolean;
}

export interface RecordingLoaded {
  mode: RecordingPlayerMode;
  durationMs: number;
  segmentMs: number;
  segments: number;
  tracks: number;
  markers: number;
}

export interface RecordingRanges {
  /** Where every heard track is decoded (a failed segment counts: it plays as silence), [fromMs, toMs) ranges. */
  playable: Array<[number, number]>;
  /** Each track's decoded ranges. */
  tracks: Array<{ id: string | number; ranges: Array<[number, number]> }>;
}

export interface RecordingWaveform {
  trackId: string | number;
  fromMs: number;
  toMs: number;
  points: number;
  min: number[];
  max: number[];
  /** False where neither peaks were given nor the segment is decoded now. */
  known: boolean[];
}

export interface RecordingPlayerEvents {
  /** `buffering`: a heard track's sound hasn't come at the playhead; all tracks wait (`waiting`: which). */
  state: [state: RecordingPlayerState, detail: { why?: 'end' | 'closed'; waiting?: Array<string | number> }];
  position: [{ ms: number; durationMs: number; speed: number }];
  loaded: [RecordingLoaded];
  /** The decoded ranges changed. */
  ranges: [RecordingRanges];
  /** A track's (or, `track` null, the master's) settings changed; `tracks`: all of them now. */
  track: [{ track: RecordingTrackState | null; tracks: RecordingTrackState[]; masterGainDb: number }];
  marker: [RecordingMarker];
  /** `fetch-failed`, `decode-failed` (with `trackId`, `fromMs`, `toMs`; the segment plays as silence), `no-audio`, `engine-failed`. */
  error: [VoiceError & { trackId?: string | number; fromMs?: number; toMs?: number; cause?: unknown }];
}

export const RECORDING_DEFAULTS: Readonly<RecordingPlayerSettings>;
/** A gain's most, dB. */
export const GAIN_MAX_DB: 24;

/**
 * Each track's left and right gain from its settings: solo (mute wins), gain plus master,
 * constant-power pan for a mono track, balance for a stereo one; `panLaw: false` for one
 * mix stream (the gain on both sides).
 */
export function mixGains(
  tracks: Array<{ id: unknown; channels?: number; gainDb?: number; mute?: boolean; solo?: boolean; pan?: number }>,
  o?: { masterGainDb?: number; panLaw?: boolean },
): Array<{ id: unknown; audible: boolean; gl: number; gr: number }>;

/** A multi-track recording player with no user interface: one mix stream, or every track through a mixer. */
export class RecordingPlayer extends Emitter<RecordingPlayerEvents> {
  constructor(options: RecordingPlayerOptions);
  readonly options: RecordingPlayerSettings;

  readonly state: RecordingPlayerState;
  readonly mode: RecordingPlayerMode | null;
  readonly speed: number;
  /** ms from the recording's start. */
  readonly positionMs: number;
  readonly durationMs: number;
  readonly segmentMs: number;
  readonly tracks: RecordingTrackState[];
  readonly masterGainDb: number;
  readonly markers: RecordingMarker[];
  /** While buffering: the tracks waited for. */
  readonly waiting: Array<string | number>;
  /** Decoded sound held now, bytes. */
  readonly decodedBytes: number;
  readonly audioContext: BaseAudioContext | null;

  /** Takes a recording (stopped at its start); throws RangeError or TypeError for a description it cannot use. */
  load(description: RecordingDescription): RecordingLoaded;
  /** From a click: starts the sound output. Rejects with `audio-locked` or `no-audio`. */
  unlock(): Promise<void>;
  /** From a click the first time; from the start when at the end. Rejects with `not-loaded` before a load. */
  play(): Promise<void>;
  pause(): void;
  /** Pauses and goes back to the start. */
  stop(): void;
  /** ms from the recording's start; fetches the old place no longer needs are cancelled. */
  seek(ms: number): void;
  /** 0.5–2.0 with the pitch kept; every track the same. */
  setSpeed(x: number): void;
  /** dB (−Infinity: silent; at most GAIN_MAX_DB). RangeError for an unknown track. */
  setTrackGain(id: string | number, db: number): void;
  setTrackMute(id: string | number, on: boolean): void;
  setTrackSolo(id: string | number, on: boolean): void;
  /** −1 … 1: constant power for a mono track, balance for a stereo one. */
  setTrackPan(id: string | number, pan: number): void;
  setMasterGain(db: number): void;
  /** A track's (or `'mix'`'s) peaks, given later or replaced. */
  setPeaks(trackId: string | number, peaks: RecordingPeaks | null): void;
  /** `points` buckets over [fromMs, toMs): lowest and highest sample, known or not. `'mix'` in tracks mode: the mix's peaks, else the widest of all tracks. */
  waveform(trackId: string | number, fromMs: number, toMs: number, points: number): RecordingWaveform;
  markersIn(fromMs: number, toMs: number): RecordingMarker[];
  loadedRanges(): RecordingRanges;
  /** Cancels the fetches and lets go of the player, the decoded sound (and a context made here). */
  close(): void;
}
