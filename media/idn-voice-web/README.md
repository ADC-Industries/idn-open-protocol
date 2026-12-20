# idn-voice-web: IDN Voice in the browser

A JavaScript library that makes a web page a Voice client: channels, presence, talk
(push to talk), calls, text messages, history, replay and SOS, with the sound coded in
the browser (Opus through WebCodecs) and played through an AudioWorklet. It has **no user
interface**: the application draws its own and calls the library.

The protocol is docs/VOICE-CLIENT.md (§1–§7, §9). The library behaves like the native
client library (core/idn-voice-client) where a browser can: the same jitter buffer rules,
the same reconnect back-off, commands kept until the server has them, and a talk held
through a dropped link.

MIT OR Apache-2.0, © ADC Industries. Plain ES modules with no dependencies and no build
step; types in `index.d.ts`.

## Install

The package is not published. Copy the folder into the application (or point a
workspace or a `file:` dependency at it) and import it as an ES module:

```js
import { VoiceClient } from '@adc-industries/idn-voice-web';
// or, without a bundler: import { VoiceClient } from '/static/idn-voice-web/index.js';
```

`src/worklet.js` is loaded by the browser at run time (`audioWorklet.addModule`), next to
`src/audio.js` by default. A bundler that moves files must serve `src/worklet.js`,
`src/player.js`, `src/jitter.js`, `src/resample.js` and `src/protocol.js` together and
give its address as `audioOptions.workletUrl` (the package exports it as
`@adc-industries/idn-voice-web/worklet.js`).

## Example

```js
import { VoiceClient } from '@adc-industries/idn-voice-web';

const voice = new VoiceClient({
  url: 'wss://app.example.com/voice/ws',
  // The application's own server hands the credential to the page; asked again at each reconnect.
  signIn: { credential: () => fetch('/my-app/voice-credential').then((r) => r.text()) },
});

voice.on('state', (state, d) => show(`Voice: ${state}${d.why ? ` (${d.why})` : ''}`));
voice.on('hello', (h) => drawChannels(h.channels, voice.joined, voice.talkDefault));
voice.on('channels', () => drawChannels(voice.channels, voice.joined, voice.talkDefault));
voice.on('talkers', (m) => drawTalkers(m.channel, m.talkers));
voice.on('talk', (t) => setButtonLit(t.on));
voice.on('busy', (m) => flash(`${m.by} is talking`));
voice.on('message', (m) => addMessage(m.message));
voice.on('sos', (m) => raiseAlarm(m.sos));
voice.on('audio', (s) => showSoundButton(s === 'locked'));

const hello = await voice.connect();
if (!voice.capabilities.talk) show('This browser cannot talk; it can still listen and message.');

// Browsers start sound only from a click or key press.
soundButton.onclick = () => voice.unlockAudio({ microphone: true });

// Push to talk: the button down and up. No target: the session's default talk channel.
talkButton.onpointerdown = () =>
  voice.startTalk().catch((e) => show(e.code === 'mic-refused' ? 'Allow the microphone' : e.message));
talkButton.onpointerup = () => voice.stopTalk();

await voice.join(3);
voice.setVolume(3, 0.8);
await voice.sendMessage({ channel: 3 }, 'On my way');
```

## Signing in

A browser cannot set an `Authorization` header on a WebSocket, and a credential must
never go in a URL. `signIn` is exactly one of:

- `{ credential }`: the main way. The library opens `BASE/ws?auth=first` and sends the
  credential as the first message (`{"t": "auth", "credential": …}`); nothing else is sent
  before the server's `hello`. A person's credential (`idnp1.…`), a handset's
  (`idnv1.…`) or a site token (`idn1.…`), as the application hands it over: a text, or
  a function (sync or async) the library calls at each connection, so a fresh one can be
  given after a reconnect. An `error` answer rejects `connect()` with its text
  (`e.code === 'auth'`). The library never makes, keeps or stores credentials. Over plain
  `ws://` to another machine it refuses to send one unless `allowPlain: true`.
- `{ guest: 'Name' }`: `BASE/ws?guest=Name` (Guest and password channels only).
- `{ cookie: true }` (the default): the browser's own session cookie (a page served by
  the same site as Voice).

Everything after `hello` is the same in all three.

## Connecting and reconnecting

`connect()` resolves with the first `hello`, or rejects if that first try fails (the
sign-in refused, the server not reached). Once online, a dropped link is followed by
reconnecting: at once after a connection that lived 5 s, then after 1, 2, 4, 8, 10, 10… s.
`state` events say `connecting`, `online`, `reconnecting` (with `attempt`, `delayMs`,
`why`) and `closed` (with `why`).

Sessions signed in this way are **not resumed**: after a reconnect the session is new.
The library joins again the channels it had joined (with their passwords, kept in memory
only) before anything else, and says so with a `rejoin` event (`{channels}`); then the
commands still waiting go, then a talk still held starts again. A `bye` ends the client
(`closed`), except "too far behind" (reconnect) and, with a credential function, an
expired or replaced sign-in (reconnect with a fresh credential).

Keep-alive: a `ping` every `hello.link.ping_s`; a ping unanswered for `link_connect_ms`
(2 s at least) with nothing else from the server, or nothing at all for
`idle_timeout_s`, is a dead link: closed and connected again.

## Events

Every server message comes as an event of its own type with the message as its
argument: `hello`, `channels`, `presence`, `joined`, `left`, `rejoined`, `members`,
`talkers`, `talking`, `busy`, `taken`, `instant`, `ring`, `call`, `message`, `history`,
`missed`, `replay_end`, `settings` (two shapes: the answer to `setInstantFrom` has a
`settings` object; the site-wide one has `latency`, `frame_ms` and `link` instead),
`users`, `sos`, `sos_sent`, `sos_ack`, `error`, `bye`, `pong`, `link`. The library's own:

| Event | Argument | When |
|---|---|---|
| `state` | `state`, `{why, attempt, delayMs}` | the connection changed |
| `rejoin` | `{channels}` | channels joined again on a new session |
| `talk` | `{on, n, target, latency, frame_ms, why, held}` | this client's talk started or ended (`held`: the button is still down, it starts again by itself) |
| `audio` | `locked`, `running`, `unavailable`, `closed` | the sound output; `locked` needs `unlockAudio()` from a click |
| `audio_error` | the error | the browser's sound failed |
| `stats` | `{streams, bufferedMs, targetMs, lost, stalls, late, duplicates, dropped, skipped, spliced}` | about once a second while sound plays |

A command the server refuses also rejects its promise; one dropped unsent (it waited
past its hold: 30 s, a text message 600 s, an SOS 3600 s) comes as an `error` event
whose `error` starts "not sent".

State to read at any time: `state`, `me`, `sid`, `channels`, `joined`, `users`,
`presence`, `talkers`, `members`, `link`, `latency`, `frameMs`, `instantFrom`,
`instantFixed`, `talkDefault`, `capabilities`, `audioState`, `talk`.

## Talking

`startTalk(target?)` with `{channel}`, `{user}` (a key: talk straight to someone),
`{all: true}` (dispatch) or `{call}`; with none, `talkDefault` (the assignment's default
talk channel, from `hello.me.talk_default` and `channels`). It starts the microphone,
sends `talk` with a new number `n`, and resolves once the server's `talking` on has come:
no sound goes before it (what was said meanwhile is held, then sent). The frame length
is the channel's `frame_ms`, and the one `talking` gives wins. It rejects with `code`:
`mic-refused`, `no-mic`, `mic-busy`, `no-audio` (this client has no sound), `no-target`,
`bad-target`, `busy` (half duplex: someone has the floor; `e.by`), `refused` (the
server's `error`), `ended`.

`stopTalk()` ends it; what was recorded and not yet sent still goes first. If the link
drops while the button is held, the microphone keeps recording (up to `holdMicS`, 30 s),
and on the new session the talk starts again and the held sound goes at up to 4× real
time.

## Hearing

Sound frames are decoded per (kind, talker, channel), each packet at its own length (10
or 20 ms), and played through an adaptive jitter buffer per stream with the native
library's rules: it starts at the channel's `jitter_start_ms`, grows after an underrun
(by the wait, 100 ms at most a stall) up to `jitter_max_ms`, shrinks a frame every 5 s
while steady, jumps a gap the server will never fill (concealing it), drops late frames
and duplicates, and catches up a burst by skipping silence and playing speech at up to
1.25×. `setVolume(channel, 0..1)` (channel 0: calls and talk to you), `setMuted(bool)`
for everything. `listen: false` makes a talk-only client (sound that comes is dropped).
IEM channels are played in stereo.

## Browser requirements

- A secure page (https, or localhost): WebCodecs and the microphone need it.
- Talking: `getUserMedia`, WebCodecs `AudioEncoder` with Opus, `AudioWorklet`.
- Listening: WebCodecs `AudioDecoder` with Opus, `AudioWorklet`.
- `voice.capabilities` (after `connect()`, or `await voice.checkCapabilities()`) says
  `{talk, listen}` for this browser, so a page can say "this browser cannot talk".
  Without them the control side (presence, messages, SOS, calls' signalling) still works.
- Current Chrome and Edge have all of it. Firefox and Safari: check `capabilities`; their
  WebCodecs audio support varies by version.

**User gestures.** Browsers start sound and may ask for the microphone only from a
user's click or key press. Call `voice.unlockAudio()` (with `{microphone: true}` to ask
for the microphone at the same time) from a click before relying on sound: until then
the `audio` state is `locked` and sound that comes is dropped, not queued. `startTalk()`
also starts the sound output first thing, so a talk button press unlocks it too. Call
both straight from the event handler, before any `await` of your own. Called outside a
user's gesture, `unlockAudio()` rejects with code `audio-locked` after 3 s
(`audioOptions.unlockTimeoutMs`): the state stays `locked`; call it again from a click.

A background tab may slow its timers; a page that plays sound is usually spared, one
that doesn't may miss its pings and be dropped (it reconnects when it can).

## What it does not do

- No user interface: no buttons, lists, tones or styles.
- No QUIC (IDN's link, §12): browsers stay on the WebSocket.
- No enrolment, no certificate pinning (the browser checks certificates its own way).
- No credential making or storage: the application hands the credential over.
- No resume of a session (`?resume`, `have`): a reconnect is a new session.
- No WebRTC (Voice has none).

## Tests

```sh
node --test "tests/*.test.js"     # or: npm test
```

Node.js 20 or later, nothing to install. Covered: the sound frame header (built, read,
and against bytes written out by hand), the client's sound message, Opus packet lengths
from the TOC byte, the talk number's wrap, the back-off, the talk target and address
checks; the jitter buffer (start, growth after an underrun, slow shrink, concealment on a
gap, late frames and duplicates, wrapping seq, a new talk counting from 0) and the
player (catching up a burst, mixing at each channel's volume, stereo, 10 and 20 ms
frames, a lost frame concealed); the rate converters; and the control side against a
fake server (an injected WebSocket class): each way of signing in, keep-alive, a dead
link noticed, reconnect and joining again, commands kept until confirmed, a second
`hello`, both `settings` shapes, SOS and its acknowledgement, a talk's start and end,
`busy`, `taken`, a talk held through a drop, the default talk channel, a refused
microphone.

**Not covered: real microphones and speakers.** The browser's sound (getUserMedia,
WebCodecs, the AudioWorklet) has no stand-in in these tests and needs a person at a
browser. Checks for each browser (Chrome, Edge, Firefox, Safari on macOS and iOS),
against a Voice server with two clients in one channel:

1. `capabilities` is what the browser can do (Safari and Firefox: note which are false).
2. Before any click the `audio` state is `locked`; a click on a button calling
   `unlockAudio({microphone: true})` asks for the microphone once and the state becomes
   `running`.
3. Refuse the microphone: `startTalk` rejects with `mic-refused`, the control side goes on.
4. Talk for 10 s: the other client hears it clearly, about 200 ms late at the default
   start, with no clicks; the browser's recording indicator goes off about 30 s after.
5. A channel in the `low` mode (10 ms frames): talk and hear; `talking` says 10 ms.
6. Hear two talkers at once in two channels; each channel's volume and `setMuted` work.
7. Turn the network off for 5 s while talking with the button held, then on: the client
   reconnects, joins its channels again, and the other side hears the whole talk late.
8. A device whose output runs at 44.1 kHz (some Bluetooth headsets, some Macs): no pitch
   change, no growing delay over a minute.
9. An IEM channel is heard in stereo.
10. A replay (`missed`, then `replay`) plays at normal speed.
11. Leave the tab in the background for 5 minutes, listening and not: it stays online or
    reconnects by itself.
