//! The Rust API: [`Client::connect`], the commands, the microphone in and the speaker out.

use crate::LockOk as _;
use crate::config::{Config, Latency, ResumeState};
use crate::data::DataAnswer;
use crate::event::{Event, Transport};
use crate::mic::to_f32;
use crate::outbox::{Cmd, Item};
use crate::session::{self, Shared};
use idn_common::code::Refusal;
use serde_json::{Value, json};
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Who a talk or a message is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A channel, by id.
    Channel(u32),
    /// A person, by key (`driver:…`, `handset:…`, or a site user's name): instant talk, a
    /// direct message.
    User(String),
    /// One driver of a dispatch line, by key (dispatch): that driver and the line's other
    /// dispatchers. (A line's `Channel` is all its members from a dispatcher, dispatch
    /// alone from a driver.)
    Driver { channel: u32, key: String },
    /// Every channel this session may talk in (dispatch).
    All,
    /// A call, by id.
    Call(u64),
}

impl From<u32> for Target {
    fn from(c: u32) -> Target {
        Target::Channel(c)
    }
}

impl From<&str> for Target {
    fn from(u: &str) -> Target {
        Target::User(u.to_owned())
    }
}

impl Target {
    fn put(&self, v: &mut Value) {
        match self {
            Target::Channel(c) => v["channel"] = json!(c),
            Target::User(u) => v["user"] = json!(u),
            Target::Driver { channel, key } => {
                v["channel"] = json!(channel);
                v["user"] = json!(key);
            }
            Target::All => v["all"] = json!(true),
            Target::Call(c) => v["call"] = json!(c),
        }
    }
}

/// How the client is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// The connection's transport (none while connecting again).
    pub transport: Option<Transport>,
    /// The app holds a talk (the microphone is sent).
    pub talking: bool,
    /// Talkers' streams being played, and the sound frames received.
    pub streams: usize,
    pub packets: u64,
    /// The longest delay of a talker, ms: as it is played, and as it is wanted.
    pub buffered_ms: u32,
    pub target_ms: u32,
    /// Microphone packets held (the link down, or sent and not yet confirmed), and
    /// dropped past `hold_mic_s` (or with the talk refused or taken).
    pub mic_held: usize,
    pub mic_dropped: u64,
    /// Frames lost (concealed), stalls (packets came after their time), frames late, again,
    /// dropped.
    pub lost: u64,
    pub stalls: u64,
    pub late: u64,
    pub duplicates: u64,
    pub dropped: u64,
    /// Talkers whose packets come later, again and again, than the most their channel
    /// allows for (its longest jitter setting): the delay stays at that most, and what
    /// comes later is missing.
    pub at_most: usize,
    /// Pulls of the speaker that found it held by another thread (the machine busy): the
    /// sound faded out for them.
    pub speaker_held: u64,
    /// The site's latency mode and frame length now, ms (`hello`, `settings`): the
    /// default of channels without their own ([`Client::channel_latency`] has a
    /// channel's).
    pub latency: Latency,
    pub frame_ms: u32,
    /// Sound messages sent and received as QUIC datagrams (`datagram` talks on QUIC).
    pub datagrams_out: u64,
    pub datagrams_in: u64,
}

/// A Voice client: one session with the server, kept across dropped links.
///
/// Every method takes `&self` and may be called from any thread. [`Client::pull_speaker_f32`]
/// (or `_i16`) is for the app's audio output thread: it plays and mixes there what the
/// library's threads decoded as it came, never waiting for another thread or the network.
/// Events come on the library's own threads, one at a time.
pub struct Client {
    sh: Arc<Shared>,
    handle: tokio::runtime::Handle,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
    done: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Client {
    /// Starts the session in the background and returns at once: [`Event::Connected`]
    /// and [`Event::Hello`] follow, or [`Event::Reconnecting`] while it can't connect.
    /// `events` runs on the library's threads; it must not block for long (hand the event
    /// to the app's own thread). An error only for a configuration that can't work.
    pub fn connect(
        mut config: Config,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> io::Result<Client> {
        config
            .check()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // Two workers (the session, its connection's reader and writer, QUIC's driver),
        // two more at most for name lookups: a handset's small processor.
        let rt = idn_common::runtime::Builder::workers(2)
            .max_blocking(2)
            .name("idn-voice-client")
            .build()?;
        let (close_tx, close_rx) = watch::channel(false);
        let sh = Arc::new(Shared::new(config, Box::new(events), close_tx));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let s2 = sh.clone();
        rt.spawn(async move {
            session::run(s2, close_rx).await;
            let _ = done_tx.send(());
        });
        Ok(Client {
            sh,
            handle: rt.handle().clone(),
            rt: Mutex::new(Some(rt)),
            done: Mutex::new(Some(done_rx)),
        })
    }

    /// A command, in order with the talk; kept until confirmed and sent again after a
    /// drop (a command sent in the second before a silent drop may arrive twice). Held
    /// within the configuration's limits (`hold_cmd_s`, `hold_message_s`, `hold_sos_s`,
    /// `hold_cmds`): one dropped is told as an [`Event::Error`], on the library's threads.
    fn send(&self, v: Value) {
        let dropped = self.sh.outbox.lock_ok().push_cmd(Cmd::new(v.to_string()));
        self.sh.out_ready.notify_one();
        if dropped {
            // (Never from the app's own call: its callback may be running it.)
            let sh = self.sh.clone();
            self.handle.spawn(async move { sh.report_dropped_cmds() });
        }
    }

    /// Joins a channel (`password` for a password channel). The channel is remembered
    /// once the server says `joined` ([`Event::Joined`]; one refused is not): a session
    /// that has to start afresh (its resume window over) joins it again before anything
    /// else, a held talk included. One deleted, or no longer the session's to join, is
    /// forgotten.
    pub fn join(&self, channel: u32, password: Option<&str>) {
        let mut v = json!({"t": "join", "channel": channel});
        if let Some(p) = password {
            v["password"] = json!(p);
        }
        self.sh.join(channel, &v);
    }

    pub fn leave(&self, channel: u32) {
        self.sh.left(channel);
        self.send(json!({"t": "leave", "channel": channel}));
    }

    /// The channels this session may see now (`hello`'s and `channels`' lists): id and
    /// name.
    pub fn channels(&self) -> Vec<(u32, String)> {
        self.sh.state.lock_ok().channels.clone()
    }

    /// A channel's latency mode and frame length, ms, as its entry in the channel list
    /// says (its own, else the site's): a talk into it is coded so. `None` for a channel
    /// not listed.
    pub fn channel_latency(&self, channel: u32) -> Option<(Latency, u32)> {
        let st = self.sh.state.lock_ok();
        st.channels
            .iter()
            .any(|(id, _)| *id == channel)
            .then(|| st.sound_for(&json!({"channel": channel})))
    }

    /// A channel's id by its name (as the Site Manager's `GET /api/v1/voice` lists
    /// talkback channels), once `hello` has come; the first of that name.
    pub fn channel_id(&self, name: &str) -> Option<u32> {
        self.sh
            .state
            .lock_ok()
            .channels
            .iter()
            .find(|(_, n)| n == name)
            .map(|(id, _)| *id)
    }

    /// Starts talking to `to` (a channel id, or a [`Target`]): the microphone is sent
    /// from now on, in frames of the talk's length (its channel's `frame_ms`, else the
    /// site's, taken now; the server's `talking` has the last word),
    /// until [`Client::talk_stop`] or the server ends the talk ([`Event::Talk`] off).
    /// Through a dead zone the talk goes on: its packets are held (`hold_mic_s`; not on QUIC
    /// in a `datagram` talk) and sent after the reconnect, the talk started again first (after
    /// the channels joined, on a fresh session).
    pub fn talk_start(&self, to: impl Into<Target>) {
        let mut v = json!({"t": "talk", "on": true});
        to.into().put(&mut v);
        self.talk(v);
    }

    /// A talk command, in order with the microphone's packets (the outbox), numbered.
    /// (Under the microphone's lock: no packet of the talk before goes after it.) The
    /// frame length of its channel (else the site's) now is the talk's: the microphone's
    /// and the outbox's (its hold and pace), a change during the talk applying from the
    /// next one.
    fn talk(&self, v: Value) {
        let mut mic = self.sh.mic.lock_ok();
        mic.clear();
        let (latency, frame_ms) = self.sh.state.lock_ok().sound_for(&v);
        mic.set_frame_ms(frame_ms);
        let json = v.to_string();
        let mut ob = self.sh.outbox.lock_ok();
        ob.set_frame_ms(frame_ms);
        let id = ob.new_talk(&json);
        self.sh.state.lock_ok().talk = Some((id, v));
        self.sh.path.lock_ok().datagram = latency == Latency::Datagram;
        ob.push(Item::Talk { id, json, on: true });
        drop(ob);
        drop(mic);
        self.sh.out_ready.notify_one();
    }

    /// Stops talking: the last part of a frame is sent, then the talk ends (after what
    /// is held, if the link is down). (The server's talk has no channel: it ends
    /// whichever is on.)
    pub fn talk_stop(&self) {
        let mut mic = self.sh.mic.lock_ok();
        let held = self.sh.state.lock_ok().talk.take().map(|(id, _)| id);
        let sh = &self.sh;
        match held {
            Some(talk) => mic.finish(|p| sh.send_mic(talk, p)),
            None => mic.clear(),
        }
        let json = json!({"t": "talk", "on": false}).to_string();
        sh.outbox.lock_ok().push(Item::Talk {
            id: held.unwrap_or(0),
            json,
            on: false,
        });
        drop(mic);
        self.sh.out_ready.notify_one();
    }

    /// A text message to a channel or a person (1–2,000 characters).
    pub fn message(&self, to: impl Into<Target>, text: &str) {
        let mut v = json!({"t": "message", "text": text});
        to.into().put(&mut v);
        self.send(v);
    }

    /// The SOS button: `position` (latitude, longitude in degrees) and `text` if known.
    pub fn sos(&self, position: Option<(f64, f64)>, text: Option<&str>) {
        let mut v = json!({"t": "sos"});
        if let Some((lat, lon)) = position {
            v["position"] = json!({"lat": lat, "lon": lon});
        }
        if let Some(t) = text {
            v["text"] = json!(t);
        }
        self.send(v);
    }

    /// Calls a person (by key).
    pub fn call(&self, user: &str) {
        self.send(json!({"t": "call", "user": user}));
    }

    /// Answers a call (`accept` false: declines it).
    pub fn answer(&self, call: u64, accept: bool) {
        self.send(json!({"t": "answer", "call": call, "accept": accept}));
    }

    pub fn hangup(&self, call: u64) {
        self.send(json!({"t": "hangup", "call": call}));
    }

    /// Asks the site's program (app data): `payload`, a text only the app and the program
    /// know the meaning of, under `topic` (1–64 of `A-Z a-z 0-9 . _ / -`). `done` gets the
    /// program's answer, or why there is none, once, on the library's threads, as events
    /// come (never inside this call; it must not block for long).
    ///
    /// At most once: the request goes on the connection there is now, is never held nor sent
    /// again, and ends with it. The refusal's code: `machine_offline` (not connected, or
    /// the link lost before the answer), `timeout` (no answer within `timeout`, or the
    /// program gave none in the site's time), `turned_off` ([`Client::data_on`]),
    /// `too_large`, `too_many`, `bad_request`, `not_running` (no program listens). After
    /// `timeout` or a lost link the program may have handled it: to try again, give the same
    /// `id`, by which the program knows it.
    ///
    /// `id`: the request's, 1–64 bytes, told to the program; refused (`bad_request`) while
    /// another with it waits. `None`: the library makes one. Once the client is closed from
    /// inside a callback, `done` is dropped, not run.
    pub fn request_data(
        &self,
        topic: &str,
        payload: &str,
        id: Option<&str>,
        timeout: Duration,
        done: impl FnOnce(Result<DataAnswer, Refusal>) + Send + 'static,
    ) {
        self.sh
            .request_data(&self.handle, (topic, payload), id, timeout, Box::new(done));
    }

    /// Whether app data is on at this site (`features.data` of `hello`, and as it changes;
    /// true until told otherwise).
    pub fn data_on(&self) -> bool {
        self.sh.data_on()
    }

    /// Any command as JSON (VOICE-CLIENT.md §4.3): an object with `t`. A `talk` goes as
    /// [`Client::talk_start`]/[`Client::talk_stop`] do (the microphone follows it); a
    /// `talk` on needs its target (`channel`, `user`, `all` or `call`). `bye` is refused:
    /// use [`Client::close`]; so is `data` (it would be sent again after a drop): use
    /// [`Client::request_data`]. A `ping` is ignored: the library pings (its pongs confirm
    /// what was sent). Commands are kept until confirmed and sent again after a drop,
    /// within the configuration's limits (`hold_cmd_s` and the others: one dropped is
    /// told as an [`Event::Error`]).
    pub fn send_json(&self, raw: &str) -> io::Result<()> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_owned());
        let v: Value = serde_json::from_str(raw).map_err(|e| bad(&format!("not JSON: {e}")))?;
        let Some(t) = v["t"].as_str() else {
            return Err(bad("a JSON object with \"t\""));
        };
        if raw.len() > crate::MAX_FRAME - 1 {
            return Err(bad("more than 64 KiB"));
        }
        if t == "bye" {
            return Err(bad("sign off with close, not bye"));
        }
        if matches!(t, "data" | "data_part" | "data_stream" | "data_ack") {
            return Err(bad("app data goes by request_data"));
        }
        let targeted = talk_target_ok(&v);
        match (t, v["on"].as_bool()) {
            ("talk", Some(true)) if !targeted => {
                return Err(bad(
                    "a talk needs channel (a number; with user, one driver of a dispatch line), user (text), all (true) or call (a number)",
                ));
            }
            ("talk", Some(true)) => self.talk(v),
            ("talk", _) => self.talk_stop(),
            ("ping", _) => {}
            ("join", _) => match v["channel"].as_u64().and_then(|c| u32::try_from(c).ok()) {
                Some(c) => self.sh.join(c, &v),
                None => self.send(v),
            },
            ("leave", _) => {
                if let Some(c) = v["channel"].as_u64().and_then(|c| u32::try_from(c).ok()) {
                    self.sh.left(c);
                }
                self.send(v)
            }
            _ => self.send(v),
        }
        Ok(())
    }

    /// The microphone: `pcm` mono at `rate` (any: 8000, 12000, 16000, 24000 and 48000 are
    /// coded as they come, another such as 44100 converted to 48 kHz first), any length.
    /// Coded and sent in frames of the talk's length (20 or 10 ms) while talking;
    /// dropped otherwise. While the link is down the packets are held (`hold_mic_s`, the
    /// oldest dropped past it, counted in [`Stats`]) and sent when it is back; on QUIC in a
    /// `datagram` talk they go as QUIC datagrams (once the server confirmed the talk) and
    /// are dropped, counted, while the link is down. Call it from the app's recording thread as samples come.
    pub fn push_mic_f32(&self, pcm: &[f32], rate: u32) -> io::Result<()> {
        if rate == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a microphone at 0 Hz",
            ));
        }
        // (The talk read under the microphone's lock: a talk_stop can't come between.)
        let mut mic = self.sh.mic.lock_ok();
        let talk = self.sh.state.lock_ok().talk.as_ref().map(|(id, _)| *id);
        let Some(talk) = talk else {
            mic.clear();
            return Ok(());
        };
        let sh = &self.sh;
        let mut made = false;
        let r = mic.push(pcm, rate, |p| {
            made = true;
            sh.send_mic(talk, p);
        });
        drop(mic);
        // The session woken only when a packet was made: nothing else came for it here.
        if made {
            self.sh.out_ready.notify_one();
        }
        r
    }

    /// As [`Client::push_mic_f32`], 16-bit samples.
    pub fn push_mic_i16(&self, pcm: &[i16], rate: u32) -> io::Result<()> {
        // In pieces through a buffer on the stack: nothing allocated on the recording
        // thread. (The microphone takes pieces of any length.)
        if pcm.is_empty() {
            return self.push_mic_f32(&[], rate);
        }
        let mut f = [0f32; 480];
        for piece in pcm.chunks(f.len()) {
            let f = &mut f[..piece.len()];
            to_f32(piece, f);
            self.push_mic_f32(f, rate)?;
        }
        Ok(())
    }

    /// The speaker: fills `out` with the next samples, 48 kHz mono (−1…+1), every
    /// talker heard mixed. Silence when nobody talks. For the audio output callback: it
    /// never waits for another thread (while one keeps the speaker, the sound fades out
    /// and then goes on where it would be by now: [`Stats::speaker_held`]).
    pub fn pull_speaker_f32(&self, out: &mut [f32]) {
        self.pull_speaker_f32_at(out, 0);
    }

    /// As [`Client::pull_speaker_f32`], from an app that knows how long its output holds the
    /// sound: `held_ns` from this call until the first sample is heard. It is part of
    /// the delay said ([`Stats::target_ms`], [`Stats::buffered_ms`]). Give it with every pull
    /// or with none.
    pub fn pull_speaker_f32_at(&self, out: &mut [f32], held_ns: i64) {
        self.sh
            .ear
            .pull(&self.sh.speaker.playing, out, held_ns.max(0));
    }

    /// As [`Client::pull_speaker_f32`], 16-bit samples.
    pub fn pull_speaker_i16(&self, out: &mut [i16]) {
        self.pull_speaker_i16_at(out, 0);
    }

    /// As [`Client::pull_speaker_f32_at`], 16-bit samples.
    pub fn pull_speaker_i16_at(&self, out: &mut [i16], held_ns: i64) {
        let mut f = [0.0f32; 480];
        for (k, chunk) in out.chunks_mut(f.len()).enumerate() {
            // (All pieces are asked for now; each is heard after the ones before it.)
            let held = held_ns.max(0).saturating_add(k as i64 * 10_000_000);
            let f = &mut f[..chunk.len()];
            self.pull_speaker_f32_at(f, held);
            for (o, v) in chunk.iter_mut().zip(f.iter()) {
                *o = idn_common::pcm::to_i16(*v);
            }
        }
    }

    /// The app's output ran empty (an underrun: Android's `AAudioStream_getXRunCount` went
    /// up): from the next pull on each talker is back at its delay at once. Without it that
    /// is found out within a second or two. From any thread; it never waits.
    pub fn speaker_fault(&self) {
        self.sh.speaker.card_fault();
    }

    /// A channel's volume (1 as it comes, 0 silent, up to 4).
    pub fn set_channel_volume(&self, channel: u32, gain: f32) {
        self.sh.speaker.set_volume(channel, gain);
    }

    /// The device's network changed (Android's `ConnectivityManager` callback): QUIC
    /// moves to a fresh socket and goes on (connection migration); a WebSocket on the old
    /// network is given up and the session resumed on the new one at once. Whether QUIC did
    /// move is asked at once too: with no answer the session is resumed on a new connection.
    pub fn network_changed(&self) {
        // (A socket is made inside the runtime: tokio's needs its reactor.)
        {
            let _in = self.handle.enter();
            self.sh.endpoints.lock_ok().rebind();
        }
        self.sh.net_gen.fetch_add(1, Ordering::SeqCst);
        self.sh.net.notify_one();
        self.sh.net_drive.notify_one();
    }

    /// The app runs again after it was stopped for a while (the phone's screen was off, the
    /// app in the background): the link is checked now. The library's clocks may have stood
    /// still with the app, so it can't know by itself that the link is long gone.
    ///
    /// The server answers: nothing changes and no event comes. No answer within
    /// [`Config::awake_ms`]: the link is given up and the session resumed on a new connection
    /// at once, with the usual events ([`Event::Reconnecting`], [`Event::Connected`],
    /// [`Event::Hello`]); a request of app data still waiting ends as at any lost link. Not
    /// connected: tried again at once, not at the back-off's next time. If the network
    /// changed too, call [`Client::network_changed`] as well.
    pub fn awake(&self) {
        self.sh.wake_gen.fetch_add(1, Ordering::SeqCst);
        self.sh.net.notify_one();
        self.sh.wake_drive.notify_one();
    }

    /// The transport now (none while connecting).
    pub fn transport(&self) -> Option<Transport> {
        self.sh.state.lock_ok().transport
    }

    /// What to keep to come back to this session after the app restarts (within the
    /// site's `resume_s`): give it as `resume` and `have` in the next configuration.
    pub fn resume_state(&self) -> Option<ResumeState> {
        self.sh.state.lock_ok().resume()
    }

    pub fn stats(&self) -> Stats {
        let (transport, talking, latency, frame_ms) = {
            let st = self.sh.state.lock_ok();
            (st.transport, st.talk.is_some(), st.latency, st.frame_ms)
        };
        let s = self.sh.speaker.stats();
        let (mic_held, mic_dropped) = {
            let ob = self.sh.outbox.lock_ok();
            (ob.held(), ob.dropped)
        };
        Stats {
            transport,
            talking,
            mic_held,
            mic_dropped,
            streams: s.streams,
            packets: s.packets,
            buffered_ms: s.buffered_ms,
            target_ms: s.target_ms,
            lost: s.lost,
            stalls: s.stalls,
            late: s.late,
            duplicates: s.duplicates,
            dropped: s.dropped,
            at_most: s.at_most,
            speaker_held: self.sh.ear.held(),
            latency,
            frame_ms,
            datagrams_out: self.sh.datagrams_out.load(Ordering::Relaxed),
            datagrams_in: self.sh.datagrams_in.load(Ordering::Relaxed),
        }
    }

    /// Signs off (`bye`: the session ends now, not waiting for a resume) and stops the
    /// library's threads. No event comes after it returns. It waits up to a second or
    /// two for the `bye` to go; from inside the event callback it doesn't wait (the `bye`
    /// still goes, the threads stopped after it).
    pub fn close(&self) {
        if self.sh.close.send_replace(true) {
            return;
        }
        let inside = session::in_callback(&self.sh);
        if !inside && let Some(done) = self.done.lock_ok().take() {
            let _ = done.recv_timeout(Duration::from_secs(2));
        }
        // From here no event starts; one under way (on another thread) is waited for.
        self.sh.closed.store(true, Ordering::SeqCst);
        if !inside {
            drop(self.sh.cb.lock_ok());
        }
        // The runtime stops on a thread of its own: this may be one of its threads (the
        // callback), or a thread inside another runtime, where it can't be dropped. From
        // the callback, that thread waits for the `bye` first (stopped at once, the
        // session was cut before it).
        let done = self.done.lock_ok().take();
        if let Some(rt) = self.rt.lock_ok().take() {
            let _ = std::thread::Builder::new()
                .name("idn-voice-client-stop".into())
                .spawn(move || {
                    if let Some(done) = done {
                        let _ = done.recv_timeout(Duration::from_secs(2));
                    }
                    rt.shutdown_timeout(Duration::from_secs(1))
                });
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

/// A talk's target as the server reads it: an integer channel (alone, or with a text user:
/// one driver of a dispatch line), a text user, `all` true or an integer call. (One it can't read is never answered: its talk would stay awaited and
/// every later answer go to the talk before.)
fn talk_target_ok(v: &Value) -> bool {
    if v["channel"].as_u64().is_some() {
        return v["user"].is_null() || v["user"].is_string();
    }
    v["user"].is_string() || v["all"].as_bool() == Some(true) || v["call"].as_u64().is_some()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// A talk's target is checked as the server reads it.
    #[test]
    fn a_talk_target_the_server_cant_read_is_refused() {
        use super::talk_target_ok as ok;
        assert!(ok(&json!({"channel": 3})));
        assert!(ok(&json!({"user": "driver:7"})));
        assert!(ok(&json!({"all": true})));
        assert!(ok(&json!({"call": 9})));
        assert!(ok(&json!({"channel": 3, "user": "driver:7"})));
        assert!(ok(&json!({"channel": 3, "user": null})));
        for bad in [
            json!({"channel": "3"}),
            json!({"channel": 3.0}),
            json!({"channel": -1}),
            json!({"all": false}),
            json!({"user": 7}),
            json!({"channel": 3, "user": 7}),
            json!({"call": "9"}),
            json!({}),
        ] {
            assert!(!ok(&bad), "{bad}");
        }
    }

    /// One driver of a dispatch line goes as `channel` and `user` together.
    #[test]
    fn a_driver_of_a_line_is_a_channel_and_a_user() {
        let mut v = json!({"t": "talk"});
        let key = "driver:7".to_owned();
        super::Target::Driver { channel: 3, key }.put(&mut v);
        assert_eq!(v, json!({"t": "talk", "channel": 3, "user": "driver:7"}));
        assert!(super::talk_target_ok(&v));
    }

    /// [`Client::message`](super::Client::message)'s "1–2,000 characters" is the server's
    /// limit (idn-voice's `MAX_MESSAGE_CHARS`).
    #[test]
    fn the_message_limit_said_is_the_servers() {
        assert_eq!(idn_voice::model::MAX_MESSAGE_CHARS, 2000);
    }
}
