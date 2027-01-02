# idn-voice-web: IDN Voice in the browser

A JavaScript library that makes a web page a Voice client: channels, presence, talk
(push to talk), calls, text messages, history, replay and SOS, with the sound coded in
the browser (Opus through WebCodecs) and played through an AudioWorklet; a recordings
timeline player (scrubbing, speed with the pitch kept, live follow); and a multi-track
recording player (one mix stream, or every track at once through a mixer). It has **no
user interface**: the application draws its own and calls the library.

The protocol is docs/VOICE-CLIENT.md (§1–§7, §9; the recordings: §10). The library behaves like the native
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
The recording players' worklet, `src/timeline-worklet.js` (one file for both: the
recordings timeline and the multi-track player), is loaded the same way (next to
`src/timeline.js` and `src/recording.js`); a bundler must serve it with
`src/engine-core.js`, `src/timeline-engine.js`, `src/recording-engine.js`,
`src/stretch.js` and `src/timemap.js` and give its address as `workletUrl`
(`@adc-industries/idn-voice-web/timeline-worklet.js`).

**One file each.** The packed library also has each worklet with all it imports in one
file, for a bundler or a server that hands files out one at a time:

| File | In place of | Exported as | Given to |
|---|---|---|---|
| `dist/worklet.bundle.js` | `src/worklet.js` | `@adc-industries/idn-voice-web/worklet.bundle.js` | `VoiceClient`'s `audioOptions.workletUrl` |
| `dist/timeline-worklet.bundle.js` | `src/timeline-worklet.js` | `@adc-industries/idn-voice-web/timeline-worklet.bundle.js` | `RecordingTimeline`'s and `RecordingPlayer`'s `workletUrl` |

Copy the file to where the page can load it (or let the bundler give its address) and
name that address; nothing else changes, and without it the files in `src/` are loaded as
before:

```js
const voice = new VoiceClient({ url, signIn, audioOptions: { workletUrl: '/static/worklet.bundle.js' } });
const tl = new RecordingTimeline({ list, sound, workletUrl: '/static/timeline-worklet.bundle.js' });
```

Players that share one `AudioContext` must be given the same address: a context takes each
worklet's names once. `dist/` is made when the library is
packed, not kept in the source: in a copy of the source folder run `npm run bundle` first
(Node.js, nothing to install).

## Example

```js
import { VoiceClient } from '@adc-industries/idn-voice-web';

const voice = new VoiceClient({
  url: 'wss://app.example.com/voice/ws',
  // The application's own server hands the credential to the page; asked again at each reconnect.
  signIn: {
    credential: async () => {
      const r = await fetch('/my-app/voice-credential');
      if (!r.ok) throw new Error(`the credential: HTTP ${r.status}`); // (an error page is no credential)
      return r.text();
    },
  },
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
  voice.startTalk().catch((e) => {
    if (e.code === 'released' || e.code === 'replaced') return; // let go early: no fault
    show(e.code === 'mic-refused' ? 'Allow the microphone' : e.message);
  });
talkButton.onpointerup = talkButton.onpointercancel = () => voice.stopTalk();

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

## Voice and messaging switched on or off

A site can switch voice (talk, calls, sound) and messaging (texts and their history) on and
off, for everyone, a channel, a role or a person. `voice.features` is `{voice, messaging, data}` for
this person, from `hello.features` and each live change (a `features` event, also after the
first `hello`); a `hello` without it means both are on. Each entry of `voice.channels` has
`voice` and `messaging` of its own.

- **With voice off the library makes no sound and never asks for the microphone.** The sound
  is made once a `hello` or a live change says that voice is on (unless `audio: null`), so
  `voice.audio` is null and `audioState` is `unavailable` until then; `startTalk()` and
  `unlockAudio()` reject with code `turned_off`. `startTalk()` to a channel whose `voice` is
  false does too.
- **Switched off live**: a talk ends (`why`: `voice switched off`), the microphone and the
  sound are let go; the connection, the channels and presence stay. Switched on again, `audio`
  says `locked` until `unlockAudio()` is called from a click, and a `capabilities` event says
  what the browser can do now. A backend the application gave as `audio` is not closed: its
  `stopMic` is called, and it is used again.
- **With messaging off** the server refuses texts and history with code `turned_off`. Such a
  refusal is final: the library does not send them again.

## App data

The application and the site's program (the one that embeds Voice) can exchange small texts
on the connection Voice already has. Voice stores none of them and reads none of them.

```js
voice.onData((topic, payload) => show(topic, JSON.parse(payload)));   // or the `data` event
const { status, payload } = await voice.requestData('orders/open', JSON.stringify({ day: 1 }));
```

- `requestData(topic, payload, {id, timeoutMs})` resolves with the program's answer: its own
  `status` word and `payload` (null where it gave none). `topic` is 1 to 64 of
  `A-Z a-z 0-9 . _ / -`; `payload` is a text, 16384 bytes of UTF-8 at most unless the server
  says another limit (`data_max_bytes`).
- It rejects with a `code`: `turned_off` (`features.data` is false), `too_large`, `too_many`,
  `bad_request`, `not_running` (no program is listening), `timeout` (no answer from the
  program in the server's time, or none within `timeoutMs`, default 15000), `machine_offline` (not
  connected, or the connection dropped before the answer), `closed`.
- **At most once**: the library never sends a request again. After `machine_offline` or `timeout`
  the program may or may not have had it. To try again, give both tries the same `id` (a text
  of 1 to 64 bytes, told to the program); Voice does not remove repeats. An `id` still
  waiting for its answer is refused here (`bad_request`).
- **Pushes** are acknowledged by the library once the listeners have run, and the program can
  learn that. One that wasn't (the link lost, the computer asleep) is kept by the server for 60 s
  unless the site says otherwise (`data_keep_s`), and comes after the reconnect, in order;
  the library drops one it has had. A page loaded again starts afresh: what was kept for the
  one before is lost, as is what is kept past that time, so ask the program for the present
  state after the first `hello`, and after one that comes later than that.
- A long message goes in pieces (`data_part`), with sound and other commands (an SOS) between
  them; the library cuts and joins them. One goes at a time, the others in order.

App data does not depend on voice or messaging being on; it has its own site switch.

## Connecting and reconnecting

`connect()` resolves with the first `hello`, or rejects if that first try fails (the
sign-in refused, the server not reached). Once online, a dropped link is followed by
reconnecting: at once after a connection that lived 5 s, then after 1, 2, 4, 8, 10, 10… s,
each wait up to 30 % shorter at random (so a site's pages don't all come back at once).
`state` events say `connecting`, `online`, `reconnecting` (with `attempt`, `delayMs`,
`why`) and `closed` (with `why`).

Sessions signed in this way are **not resumed**: after a reconnect the session is new.
The library joins again the channels it had joined (with their passwords, kept in memory
only) before anything else, and says so with a `rejoin` event (`{channels}`); then the
commands still waiting go, then a talk still held starts again. A `bye` ends the client
(`closed`), except "too far behind" (reconnect) and, with a credential function, an
expired or replaced sign-in (reconnect with a fresh credential). After a `closed` that the
page didn't ask for, `connect()` may be called again.

A credential function that rejects, or gives no text, makes the first `connect()` reject
(`credential`). At a reconnect it is a failed try as any other: `reconnecting` says `why`, and
it is asked again after the wait. Call `close()` when your server says for good that this
person may not sign in.

A command given while the link is down waits for it, for its hold at most (`holdCmdS` 30 s, a
text `holdMessageS` 600 s, an SOS `holdSosS` 3600 s); its promise then rejects with `not-sent`
and an `error` event says so, link or no link. Past `holdCmds` (100) waiting, the oldest goes
the same way, an SOS only when no other is left. Joins, leaves and commands already sent
don't count.

Keep-alive: a `ping` every `hello.link.ping_s`; a ping unanswered for `link_connect_ms`
(2 s at least), with nothing else from the server, is a dead link: closed and connected
again. While others are still heard it is given three times as long, no more (the way up may
be dead alone), and a ping behind a burst of held sound the time that takes at 32 kbit/s.
Nothing at all for `idle_timeout_s` is a dead link too. The values of `hello.link` are held
within the server's own ranges.

**After a sleep.** A phone with its screen off loses its connection without a word. When the
page is seen or shown again, or the network is back (`visibilitychange`, `pageshow`,
`online`), the library sends a ping at once, and without its pong within 3 s
(`wakePongMs`) opens a new connection; if it was waiting for the next try, it tries now.
`wake: false` turns this off.

## Events

Every server message comes as an event of its own type with the message as its
argument: `hello`, `channels`, `presence`, `joined`, `left`, `rejoined`, `members`,
`talkers`, `talking`, `busy`, `taken`, `instant`, `ring`, `call`, `message`, `history`,
`missed`, `replay_end`, `settings` (two shapes: the answer to `setInstantFrom` has a
`settings` object; the site-wide one has `latency`, `frame_ms` and `link` instead),
`users`, `sos`, `sos_sent`, `sos_ack`, `error`, `bye`, `pong`, `link`. (App data's answers and
pieces are not events.) The library's own:

| Event | Argument | When |
|---|---|---|
| `state` | `state`, `{why, attempt, delayMs}` | the connection changed |
| `rejoin` | `{channels}` | channels joined again on a new session |
| `features` | `{voice, messaging, data}` | what is on for this person: after the first `hello`, then at each change |
| `capabilities` | `{talk, listen}` | what the browser can do, after voice was switched on or off |
| `data` | `{topic, payload}` | a push of the site's program |
| `talk` | `{on, n, target, latency, frame_ms, why, held}` | this client's talk started or ended (`held`: the button is still down, it starts again by itself) |
| `audio` | `locked`, `running`, `unavailable`, `closed` | the sound output; `locked` needs `unlockAudio()` from a click |
| `audio_error` | the error | the browser's sound failed |
| `stats` | `{streams, bufferedMs, targetMs, lost, stalls, late, duplicates, dropped, skipped, spliced}` | about once a second while sound plays |

A refused `join` changes nothing of the channels joined already (also where it names one of
them again): they stay in `joined`, and are joined again after a reconnect with the password
that got in. One refused while being joined again is not tried again, unless its `code` is
`busy` or `too_many`: the library then tries it 4 times more, waiting longer each time. Each
refusal comes as an `error` event, and `joined` tells when it is in. Your own `join()` is
never tried again by the library: its promise rejects.

A command the server refuses also rejects its promise, with the server's `code` (`refused`
where it gave none), its text as `error` and the command as `what`. Each command carries a
`ref` (a number) which the server's `error` gives back, so the right one is refused when
several wait; the answers themselves are the messages above. One dropped unsent (it waited
past its hold: 30 s, a text message 600 s, an SOS 3600 s) comes as an `error` event
whose `error` starts "not sent" (`code` `not-sent`).

State to read at any time: `state`, `me`, `sid`, `channels`, `joined`, `users`,
`presence`, `talkers`, `members`, `link`, `latency`, `frameMs`, `instantFrom`,
`instantFixed`, `talkDefault`, `features`, `capabilities`, `audioState`, `talk`.

## Talking

`startTalk(target?)` with `{channel}`, `{user}` (a key: talk straight to someone),
`{all: true}` (dispatch), `{call}` or `{channel, user}` (one driver of a dispatch line, see
below); with none, `talkDefault` (the assignment's default
talk channel, from `hello.me.talk_default` and `channels`). It starts the microphone,
sends `talk` with a new number `n`, and resolves once the server's `talking` on has come:
no sound goes before it (what was said meanwhile is held, then sent). The frame length
is the channel's `frame_ms`, and the one `talking` gives wins. It rejects with `code`:
`mic-refused`, `no-mic`, `mic-busy`, `mic-failed`, `no-audio` (this client has no sound),
`turned_off` (voice is switched off), `no-target`, `bad-target`, `busy` (half duplex: someone has the floor; `e.by`), `refused`
(the server's `error`, or the `code` it came with), `ended`, `released` (`stopTalk()` came
before the talk started: not a fault, show nothing), `replaced` (by a newer `startTalk()`),
`closed`. `mic-failed`: the microphone could not start for a reason
the other codes don't name, most often a browser with no WebCodecs Opus encoder
(`capabilities.talk` is false there); `e.cause` is the browser's error.

`stopTalk()` ends it; what was recorded and not yet sent still goes first. If the link
drops while the button is held, the microphone keeps recording (up to `holdMicS`, 30 s, and 5 s more for the reconnect itself),
and on the new session the talk starts again and the held sound goes at up to 4× real
time. What was sent just before the drop and not confirmed goes again first (a `ping` goes
every second while you talk; its `pong` confirms), so nothing said between the cut and its
detection is lost; at worst about a second is heard twice.

## A dispatch line

A channel with `dispatch_line` true (docs/VOICE-CLIENT.md §4.4): drivers and the dispatchers
who cover them. What a driver says there only the dispatchers hear; a dispatcher answers
one driver, heard by them and the other dispatchers, or talks to the whole line. No driver
hears, or is told of, another's conversation. The site's program gives each driver the line
of their site, and each dispatcher the lines they cover.

A driver's page is one button; the line is the assignment's default talk channel:

```js
const line = voice.channels.find((c) => c.dispatch_line);
button.onpointerdown = () => voice.startTalk({ channel: line.id }).catch(showWhy); // `busy`: dispatch talks to you
button.onpointerup = () => voice.stopTalk();
```

A dispatcher's page groups what it is told by `conversation` (the driver's key; null: an
announcement) and answers by it:

```js
voice.on('talkers', ({ channel, talkers }) => {
  for (const t of talkers) showTalker(channel, t.conversation, t.conversation_name, t.name);
});
answer.onpointerdown = () => {
  const d = voice.lastDriver(line.id); // who talked last there, or the driver picked in the page
  if (d) voice.startTalk({ channel: line.id, user: d.key }).catch(showWhy);
};
answer.onpointerup = () => voice.stopTalk();
announce.onpointerdown = () => voice.startTalk({ channel: line.id }).catch(showWhy); // every driver hears
announce.onpointerup = () => voice.stopTalk();
voice.sendMessage({ channel: line.id, user: 'driver:D1042' }, 'gate 2');
const { messages } = await voice.history({ channel: line.id, user: 'driver:D1042' });
```

`lastDriver(channel)` is this client's own note, from `talkers`: `{key, name}` of the driver
who started talking last while it was in the line, or null. Take it when the button goes
down: another driver may talk while you answer. A dispatcher's talk to a driver who leaves
the line ends with `why` `driver left`. `talkers`, `talking`, `busy`, `taken`, messages and
transmissions carry `conversation` and `conversation_name` in a line.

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

## Recordings timeline

`RecordingTimeline` plays the site's recorded talks (docs/VOICE-CLIENT.md §10) on a
timeline: a whole shift, a channel, a person. It has no user interface either: the page
draws the timeline, the waveform and who talks; the player loads, schedules, mixes and
reports. It never calls the recordings API itself: an administrator's key must not be in
a browser, so the page gives it two functions its own backend answers (and a third for
markers):

```js
import { RecordingTimeline, markersQuery, recordingsQuery } from '@adc-industries/idn-voice-web';

// fetch() doesn't fail on an HTTP error by itself: without this an error's body is taken for
// the answer, and the timeline can't say what went wrong.
const ok = (r) => {
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  return r;
};

const tl = new RecordingTimeline({
  // GET BASE/api/recordings?since_ms&until_ms&limit&before_id, through the page's backend.
  list: (q) => fetch(`/my-app/recordings?${recordingsQuery(q)}`).then(ok).then((r) => r.json()),
  // GET BASE/api/recordings/{id}/sound: the Ogg Opus file.
  sound: (entry, { signal }) => fetch(`/my-app/recordings/${entry.id}/sound`, { signal }).then(ok).then((r) => r.arrayBuffer()),
  // GET BASE/api/markers?since_ms&until_ms: SOS alerts, messages, notes; the page's own too.
  markers: (q) => fetch(`/my-app/markers?${markersQuery(q)}`).then(ok).then((r) => r.json()),
  // The page reports it to its listened-to log.
  onListened: (entry, { ms }) => fetch(`/my-app/recordings/${entry.id}/listened`, { method: 'POST' }).then(ok),
  options: { mode: 'packed' },
});

tl.on('loaded', () => drawTimeline(tl.waveform({ sinceMs, untilMs, buckets: canvas.width })));
tl.on('position', (p) => drawPlayhead(p.realMs));
tl.on('clip', (c) => showTalking(c.active)); // several can talk at once
tl.on('marker', (m) => m.kind === 'sos' && flash(m));
tl.on('error', (e) => e.entry && markBroken(e.entry.id));

await tl.load({ sinceMs: shiftStart, untilMs: shiftEnd, filter: (e) => e.channel !== 9 });
playButton.onclick = () => tl.play(); // from a click: browsers start sound only then
canvas.onpointermove = (ev) => ev.buttons && tl.seek(xToTime(ev.offsetX));
speedSlider.oninput = () => tl.setSpeed(+speedSlider.value);
tl.setSolo({ people: ['driver:D1042'] });
liveButton.onclick = () => tl.goLive();
```

- **Names.** The library asks `list` with `{sinceMs, untilMs, limit, beforeId}` and
  `markers` with `{sinceMs, untilMs}`; the recordings API takes `since_ms`, `until_ms`,
  `limit` and `before_id`, and ignores a name it doesn't know. `recordingsQuery(q)` and
  `markersQuery(q)` give the API's names as a `URLSearchParams` (add to it what the page
  wants: `.set('peaks', '1')`). Entries go to the library as the API writes them
  (`start_ms`, `end_ms`, …). A marker may have its times as the API writes them (`at_ms`,
  `end_ms`) or as `atMs`, `endMs`; read back from the library (`markers`, `markersIn`, the
  `marker` event) it always has `atMs`, and `endMs` when it has an end. One without a
  number for its time is left out, and an `error` `marker-ignored` says so once a load
  (`e.marker` the first, `e.count` how many). The API gives a range's oldest 1000 markers
  unless `limit` asks for more (10000 at most): `markersQuery({ ...q, limit: 10000 })`.
- **Loading.** `load({sinceMs, untilMs, filter?})` asks `list` page by page (`limit`, then
  `beforeId` back), keeps what `filter` takes, sorts by start, and asks `markers`. Sound
  is fetched only near the playhead (`aheadMs` ahead, `fetchConcurrency` at once),
  decoded with the context's `decodeAudioData`, and let go again when the playhead is
  more than `keepDecodedMs` away or decoded sound passes `maxDecodedMb` (the least
  recently near first). `sound(entry, {signal})` gets a signal that aborts when the sound
  is no longer wanted (another `load`, `close`) or didn't come within `fetchTimeoutMs`. A
  clip whose fetch or decode fails, or takes too long, is `failed`, an `error` names it
  (`e.entry`) and playback goes on through it as silence.
- **Two modes**, switched at any time, the playhead keeping its real time: `real` (clips
  at their real times, silence kept, clips that overlapped mixed as they were heard) and
  `packed` (every silence shortened to `packedGapMs`; clips that overlapped still overlap
  by as much; with `packedSkipsInaudible`, muted clips are left out too). `positionMs` is
  the playhead's real time; `toPlayback(ms)` and `toReal(pos)` map between real time and
  the playback position (ms from the window's start) in the current mode; `durationMs`,
  `durationOf(mode)`.
- **Transport.** `play()`, `pause()`, `stop()` (back to the start), `seek(realMs)`
  (anywhere, inside a clip too; while paused a `scrubPreviewMs` blip if set), `next()` and
  `previous()` (clip starts among the clips heard). Seeks, mode changes, pause and play
  are short gain ramps (`rampMs`), never a click.
- **Speed** `setSpeed(0.5–2)`, the pitch kept: the library's own time-stretcher
  (`src/stretch.js`: overlap-add of 20 ms Hann frames at half-frame hops, each frame's
  start moved by up to 7 ms to where its waveform best continues the previous one). It
  runs on the audio thread on the mix, ahead of what is heard, asking the timeline for
  input as it needs it: a speed change takes effect within a frame and clips stay on the
  audio clock. At 1.0 it is bypassed: the clips come out bit for bit.
- **Mute and solo** `setMuted({channels, people})`, `setSolo({channels, people})`:
  channels by id or by name (an entry matches on its `channel` or its `channel_name`, so
  `['Yard', 3]` takes both forms), people by `from_id` or `from`; each call replaces the
  last; ramped at once; `next()`/`previous()` skip what is not heard. The recordings
  list gives a channel's id only: to mute or solo by name, add `channel_name` to each
  entry from your channel list before `load` (ids work as they come).
- **Level matching** `setLevelMatch(on)` (on by default): each clip's level is brought
  toward `levelTargetDb` (−20), by `levelMaxGainDb` (12 dB) at most either way, its peak
  kept under `levelCeilingDb` (−1 dBFS). The level is the entry's `loudness_db` (the
  server's integrated loudness, LUFS) when it is a number, else the library's gated RMS of
  the decoded sound; `loudness_db` that comes later (a poll while following) changes the
  gain in place. `clips` gives each decoded clip's `levelDb`, `levelFrom` (`server` or
  `measured`) and `gainDb`.
- **Waveform** `waveform({sinceMs, untilMs, buckets, axis?})`: per bucket `min` and `max`
  (−1..1; overlapping clips: the widest) and `known`, on the current mode's axis or the
  one asked for. From the entry's `peaks` when the server sent them (`{per_s, pairs}`:
  base64 of signed bytes low, high per step, full scale ±127; or `{per_s, values}`:
  magnitudes 0..1), else from the decoded sound once fetched, else zeros with `known`
  false. `clipWaveform(id, buckets)` for one clip.
- **Markers** come with the window (`markersIn({sinceMs, untilMs})`); a `marker` event
  fires when the playhead crosses one while playing (not when a seek jumps over it).
- **Live** `follow(true)`: every `followPollMs` new entries (and markers) are asked for
  and added, the window's end kept at now. A talk is listed once it has ended: each poll
  looks a minute back past the newest entry seen, and every `followLookBackEveryMs` as far
  as a talk may last (`followLookBackMs`), so a long talk that later, shorter ones overlap
  comes too. Within `liveEdgeMs` of the newest sound's end
  the playhead is live: it waits at the end, plays each new clip as it comes and skips
  silence; `goLive()` jumps there; seeking back leaves live and loses nothing.
- **Listened** `onListened(entry, {ms})`: once per clip per load, when `listenedAfterMs`
  of it (or all of a shorter clip) has been heard.
- `close()` lets go of the player, the decoded sound, the timers, and a context it made
  (not one it was given as `audioContext`).

The sound: `audioContext` (one the page has, e.g. `voice.audio.ctx` once unlocked), or
one is made at the first `load` (it starts suspended) and started by `unlock()` or
`play()` from a click, like `unlockAudio()` (code `audio-locked` after
`unlockTimeoutMs`). `destination` routes the output elsewhere (an analyser, a gain).

Settings (`options`; defaults in `TIMELINE_DEFAULTS`): `aheadMs` 30000, `keepDecodedMs`
120000, `fetchConcurrency` 3, `fetchTimeoutMs` 60000, `maxDecodedMb` 64, `packedGapMs` 250,
`packedSkipsInaudible` true, `rampMs` 8, `scrubPreviewMs` 0, `levelMatch` true,
`levelTargetDb` −20, `levelMaxGainDb` 12, `levelCeilingDb` −1, `levelGateDb` −50,
`levelRelativeGateDb` −15, `followPollMs` 2000, `followLookBackMs` 660000,
`followLookBackEveryMs` 10000, `liveEdgeMs` 1500, `positionEveryMs` 100,
`listenedAfterMs` 1000, `previousGraceMs` 1000, `pageLimit` 500 (1000 at most), `maxEntries` 50000,
`waveformPerS` 100, `reportEveryMs` 20, `stretchFrameMs` 20, `stretchSearchMs` 7,
`unlockTimeoutMs` 3000, `mode` `real`, `speed` 1.

| Event | Argument | When |
|---|---|---|
| `state` | `playing`, `paused`, `stopped`, `buffering`; `{why}` (`end`, `closed`) | the transport changed; `buffering`: a clip's sound hasn't come, the playhead waits at its start |
| `position` | `{realMs, playbackMs, speed, mode, live}` | every `positionEveryMs` while playing, and at each seek or change |
| `clip` | `{entry, on, active}` | a clip started or stopped sounding (`active`: all sounding now) |
| `loaded` | `{reason, sinceMs, untilMs, count, markers, durationMs: {real, packed}, added?}` | `load`, `follow` (a poll), `audible` (mute or solo changed the packed axis) |
| `marker` | the marker | the playhead crossed it |
| `live` | `{live}` | at the live edge or not |
| `error` | the error (`code`; `entry` for a clip) | `list-failed`, `markers-failed`, `fetch-failed`, `decode-failed`, `listened-failed`, `filter-failed`, `marker-ignored` (`marker`, `count`), `no-audio`, `engine-failed` |

State to read: `state`, `mode`, `speed`, `positionMs`, `durationMs`, `window`, `clips`
(each entry with its `state`: `idle`, `loading`, `ready`, `failed`), `active`, `markers`,
`live`, `following`, `levelMatch`, `audioContext`.

## Multi-track recordings

`RecordingPlayer` plays a studio recording in the browser, in one of two ways the
application picks at `load`:

- `mix`: one long stream, mono or stereo (a preview or mixdown of the recording), with
  seek, speed 0.5–2×, its waveform and markers.
- `tracks`: every track at once (built for 32–64, each mono or stereo, all the same
  length and start), with gain (dB), mute, solo and pan per track, a master gain, seek,
  speed and a waveform per track. The tracks stay sample-locked through seeks, speed
  changes and loading: one clock on the audio thread, and a heard track whose sound
  hasn't come at the playhead makes all of them wait (`buffering`) rather than drift.

It is a sibling of `RecordingTimeline`, not a mode of it: a timeline is clips scattered
over real time (listed in pages, packed, followed live), a recording is parallel tracks
of one length through a mixer. They share the engine core (readers, crossfades, the
stretcher, position reports), the worklet file, the waveform helpers and the context
handling. The stretcher runs once, after the tracks are summed, with one search for both
channels: every track is stretched the same way.

A known limit of speeds other than 1.0: the stretcher is made for speech, so one track
or one voice keeps its pitch exactly, while a dense mix drifts slightly (at 2× a low
tone of a many-tone mix came out about a third of a semitone sharp, the rest under
0.3 %). At 1.0 it is bypassed and the sound is untouched.

```js
import { RecordingPlayer } from '@adc-industries/idn-voice-web';

const rec = new RecordingPlayer({
  // One segment of one track ('mix' for the mix stream), through the page's backend.
  sound: (trackId, fromMs, toMs, { signal }) =>
    fetch(`/my-app/sessions/42/tracks/${trackId}/segments/${fromMs}`, { signal }).then((r) => {
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      return r.arrayBuffer();
    }),
  options: { aheadMs: 15000, maxDecodedMb: 256 },
});

rec.on('state', (s, d) => showTransport(s, d.waiting)); // buffering: d.waiting names the tracks
rec.on('position', (p) => drawPlayhead(p.ms));
rec.on('ranges', (r) => drawLoaded(r.playable, r.tracks));
rec.on('track', (t) => drawMixer(t.tracks, t.masterGainDb));
rec.on('error', (e) => e.trackId !== undefined && markGap(e.trackId, e.fromMs, e.toMs));

rec.load({
  mode: 'tracks',
  durationMs: session.durationMs,
  segmentMs: 10000,
  tracks: session.tracks.map((t) => ({ id: t.id, name: t.name, channels: t.channels, peaks: t.peaks })),
  markers: session.markers, // [{id, kind, atMs, endMs?, text?}], ms from the start
});
playButton.onclick = () => rec.play(); // from a click: browsers start sound only then
rec.setTrackSolo(3, true);
rec.setTrackPan(5, -0.4);
rec.setTrackGain(7, -6);
drawWave(rec.waveform(3, viewFrom, viewTo, canvas.width));
```

**The `sound` contract.** `sound(trackId, fromMs, toMs, {signal, index})` gives the
sound of one track (`'mix'` for the mix stream) for [fromMs, toMs) of the recording,
where `fromMs = index × segmentMs` and `toMs` is the next grid line or the recording's
end. The grid is fixed and in whole milliseconds (`segmentMs`, 10 s by default), so a
segment's answer never changes and may be cached anywhere (HTTP caches included), and
each segment is decoded on its own. It is asked again if it was let go of and is needed
again; `signal` aborts when it is no longer wanted (a seek elsewhere, `load`, `close`);
an answer that comes after that is ignored. It resolves to one of:

- the encoded bytes (an `ArrayBuffer`, a typed array, a `Blob` or a `Response`): an Ogg
  Opus file the context's `decodeAudioData` decodes to exactly [fromMs, toMs);
- `{data, prerollMs}`: the same with `prerollMs` of sound before `fromMs` at its start,
  dropped after decoding;
- `{sampleRate, channels: [Float32Array, …], prerollMs?}`: sound decoded already (resampled
  here if its rate is not the context's);
- `null`: silence (nothing recorded there).

One or two channels: a mono track takes a stereo answer averaged, a stereo track a mono
one on both sides. Whatever the decoder gives is cut or padded to the segment's exact
length on the grid (`round(ms × rate / 1000)` boundaries), so a decoder a few samples
long or short never shifts one track against another. `sound` gets a signal (`o.signal`)
that aborts when the segment is no longer wanted (a seek, another `load`, `close`) or
didn't come within `fetchTimeoutMs`. A fetch or decode that fails, or takes too long, is an
`error` (with `trackId`, `fromMs`, `toMs`) and plays as silence: the playhead never waits
for a segment that will not come.

**What the server must offer.** Per track (and for the mix) and per grid segment, sound
that decodes on its own to exactly that stretch of time. For Ogg Opus: each segment its
own Ogg stream (its own `OpusHead` and `OpusTags`), cut from the recording on the grid.
For gapless joins it should carry pre-roll: either encode from 80 ms or more before
`fromMs` and put the encoder delay plus that pre-roll in the header's pre-skip (the
decoder drops it), or say how much to drop with `{data, prerollMs}`. The end should be
trimmed with the last page's granule position. Alternatively the backend may decode and
give PCM. Peaks for drawing come separately (`peaks` per track in the description, the
same `{per_s, pairs}` or `{per_s, values}` forms as the clips', or `setPeaks` later). How
the URLs look is the application's business.

**The decoded window.** Only segments around the playhead are decoded and held: the
playhead's own, then up to `aheadMs` ahead (times the speed past 1×), then `behindMs`
behind; within those, heard tracks before muted ones. They are held as 16-bit samples (6
dB of room over full scale), under `maxDecodedMb`: past the cap the least needed are not
fetched, or let go, except the playhead's own segments of the heard tracks. A rough
size: tracks × channels × rate × 2 bytes a second; 64 mono tracks at 48 kHz are 6 MB a
second, so 256 MB hold about 40 s: the playhead's 10 s segment and the next three. At
most `fetchConcurrency` segments are fetched at once; a seek cancels the fetches the new
window doesn't need. With `fetchInaudible` (the default) muted tracks are fetched too,
after the heard ones, so unmuting doesn't wait; off, they are not, and unmuting one waits
for its sound.

**The mixer.** `setTrackGain(id, dB)` (−Infinity silent, at most +24), `setTrackMute`,
`setTrackSolo` (while any track is soloed only soloed tracks are heard; mute wins),
`setTrackPan(id, −1…1)` (a mono track at constant power: −3 dB a side at the centre, 0 dB
on one side hard over; a stereo track as a balance: the other side turned down),
`setMasterGain(dB)`. Every change ramps over `rampMs`. `mixGains(tracks, {masterGainDb})`
is the same arithmetic, exported. In `mix` mode the stream is heard as it is (no pan law;
`'mix'` takes the track calls).

**Transport.** `load(description)` (synchronous; stopped at the start), `play()`,
`pause()`, `stop()`, `seek(ms)` (ms from the recording's start; while paused a
`scrubPreviewMs` blip if set), `setSpeed(0.5–2)`. The description: `{mode, durationMs,
segmentMs?, mix?: {channels, peaks?, gainDb?}, tracks?: [{id, name?, channels?, gainDb?,
mute?, solo?, pan?, peaks?}], markers?: [{id?, kind?, atMs, endMs?, text?}],
masterGainDb?}`.

**Waveforms and markers.** `waveform(trackId | 'mix', fromMs, toMs, points)`: per bucket
`min`, `max` (−1..1) and `known`; from the track's peaks, else from the decoded segments
held now (`known` false elsewhere). `'mix'` in the tracks mode: the mix's peaks if given,
else the widest of all tracks. `markersIn(fromMs, toMs)`; a `marker` event when the
playhead crosses one while playing. `loadedRanges()`: `{playable, tracks}`.

Settings (`options`; defaults in `RECORDING_DEFAULTS`): `segmentMs` 10000, `aheadMs`
15000, `behindMs` 3000, `maxDecodedMb` 256, `fetchConcurrency` 6, `fetchTimeoutMs` 60000
(0: waited for without end), `fetchInaudible` true,
`rampMs` 8, `scrubPreviewMs` 0, `positionEveryMs` 100, `reportEveryMs` 20, `waveformPerS`
100, `stretchFrameMs` 20, `stretchSearchMs` 7, `unlockTimeoutMs` 3000, `speed` 1.

| Event | Argument | When |
|---|---|---|
| `state` | `playing`, `paused`, `stopped`, `buffering`; `{why, waiting}` (`end`, `closed`; the tracks waited for) | the transport changed; `buffering`: a heard track's sound hasn't come at the playhead, all tracks wait |
| `position` | `{ms, durationMs, speed}` | every `positionEveryMs` while playing, and at each seek or change |
| `loaded` | `{mode, durationMs, segmentMs, segments, tracks, markers}` | `load` |
| `ranges` | `{playable, tracks: [{id, ranges}]}` | the decoded ranges changed |
| `track` | `{track, tracks, masterGainDb}` | a track's settings (`track` null: the master's) changed |
| `marker` | the marker | the playhead crossed it |
| `error` | the error (`code`; `trackId`, `fromMs`, `toMs` for a segment) | `fetch-failed`, `decode-failed`, `no-audio`, `engine-failed` |

State to read: `state`, `mode`, `speed`, `positionMs`, `durationMs`, `segmentMs`,
`tracks` (`{id, name, channels, gainDb, mute, solo, pan, audible}`), `masterGainDb`,
`markers`, `waiting`, `decodedBytes`, `audioContext`. The sound output works as the
timeline's: `audioContext`, `destination` (two channels), `unlock()` and `play()` from a
click, `close()`.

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
both straight from the event handler, before any `await` of your own, and after the first
`hello`: before it there is no sound to unlock (`no-audio`). Called outside a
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

Node.js 22 or later, nothing to install. Covered: the sound frame header (built, read,
and against bytes written out by hand), the client's sound message, Opus packet lengths
from the TOC byte, the talk number's wrap, the back-off, the talk target and address
checks; the jitter buffer (start, growth after an underrun, slow shrink, concealment on a
gap, late frames and duplicates, wrapping seq, a new talk counting from 0) and the
player (catching up a burst, mixing at each channel's volume, stereo, 10 and 20 ms
frames, a lost frame concealed); the rate converters; the recordings timeline (the
real and packed axes with overlaps, paging, lazy loading and the memory bound, a seek into
a clip without a click, mixing, mute and solo with next and previous, level matching and
its ceiling, the server's `loudness_db` used and updated, mute and solo by channel id and
name, waveforms from both peak forms and from decoded sound, markers crossed and taken in
both spellings, the queries in the API's names, live
following, the listened report, failed clips, sounds given up by a load, a close or the
time limit, buffering, a scrub preview) with its player
run block by block in Node; the multi-track player (the mixer's arithmetic, the segment
grid, loading a window and dropping it behind a seek, the memory cap, fetches cancelled
by a seek, two tracks kept sample-locked while one waits for the other and through seeks
and speed changes, buffering at a late segment, pan, balance, gain, master, solo and
mute in the player, a mix stream with markers, speed and its end, every shape `sound`
may give and its failures, waveforms, close); the time-stretcher (length, a 220 Hz sine's
frequency at 0.5×, 1.5× and 2×, 1.0 bit for bit, no NaN, two channels locked to each
other, how far ahead it reads); the single-file worklets (made from the sources, run alone, and
what the script that makes them must refuse); and the control side against a
fake server (an injected WebSocket class): each way of signing in, keep-alive, a dead
link noticed, reconnect and joining again, commands kept until confirmed, a second
`hello`, both `settings` shapes, SOS and its acknowledgement, a talk's start and end,
`busy`, `taken`, a talk held through a drop, the default talk channel, a refused
microphone, voice and messaging switched on and off, refusals by `ref` and `code`, waking
after a sleep; app data (answers, refusals, time-out, a dropped link, pushes, pieces both
ways). The back-off, the `bye` and `talking` reasons and the answers to joins are also
checked against `core/idn-voice-client/tests/client-rules.json`, the same cases as the
native client library's tests; the jitter buffer against its own cases there (the native
library plays each talker by time instead).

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

With voice switched off for the site, on a phone: the page connects and sends texts, and the
browser never asks for the microphone. Lock the phone for a few minutes and unlock it: the
page is online again within about 4 s.

The recordings timeline, against a site with recordings in two channels (some talks
overlapping), in each browser:

12. Load an hour; `play()` from a click: clips play at their times, overlapping talks
    mixed, no clicks between clips; `clip` events name who talks. The waveform draws
    before playing where the server sends `peaks`.
13. Scrub by dragging across the timeline while playing and while paused (with
    `scrubPreviewMs` 150): no clicks, no stuck sound; land inside a clip and it plays
    from there.
14. Speed 0.5×, 1.25×, 2× while playing, moved slowly and quickly: voices keep their
    pitch, no warble or stutter; back to 1×: unchanged sound. Switch real ↔ packed while
    playing: the playhead keeps its real time, no click.
15. Throttle the network (slow 3G): `buffering` while a clip's sound comes, then it plays
    from its start; a recording deleted on the server: `error` names it, playback goes on.
16. `follow(true)` and `goLive()`, then talk from a handset: the new clip plays within a
    poll or two of its end; scrub back an hour and forward again; leave it live for 30
    minutes (memory stays under `maxDecodedMb`).
17. Safari (macOS and iOS): `decodeAudioData` takes the Ogg Opus files.
18. Recordings with `loudness_db` from the server: a quiet talker and a loud one come out
    at about the same loudness; `clips` says `levelFrom: 'server'`. Mute a channel by its
    name: its clips go silent.

19. With `workletUrl` (and `audioOptions.workletUrl`) naming the single-file worklets and
    the `src/` ones not served: steps 4 and 12 work the same.

The multi-track player, against a backend serving a recording's segments (64 tracks of
an hour, some stereo; and its mix), in each browser:

20. `mix` mode: play from a click, seek across the hour, speed 0.5×, 1.25×, 2×: no
    clicks, pitch kept; the segment joins (every 10 s) are inaudible on a sustained note
    (this checks the server's pre-roll and the browser's pre-skip and end trimming).
21. `tracks` mode, 64 tracks: plays without dropouts; the browser's task manager shows the
    tab under about `maxDecodedMb` plus 100 MB; the audio thread keeps up (no crackle)
    at 2× on a modest laptop.
22. Phase lock: two tracks recorded from one source (or a track and its copy inverted
    with the pan the same): silence when both are heard, through seeks, speed changes
    and a throttled network that makes it buffer.
23. Solo, mute, gain, pan and the master while playing: each change is smooth (no click)
    and immediate; pan a mono track hard left and right on headphones.
24. Throttle the network (slow 3G): `buffering` names the tracks it waits for, the
    playhead stops, then all go on together; seek repeatedly and quickly: the network
    panel shows the old segment requests cancelled.
25. Leave it playing for the whole hour: memory stays flat; `decodedBytes` stays under
    the cap.
26. Safari (macOS and iOS): `decodeAudioData` takes the segment files (Ogg Opus), and
    the pre-skip is honoured (else give `prerollMs` from the backend).
